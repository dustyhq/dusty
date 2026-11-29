//! Terminal picture placement, encoding and text-cell fallbacks.

mod blocks;
mod encode;
mod kitty;
mod probe;

use std::num::NonZeroU32;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{CellGrid, Style};

pub use dusty_core::windows::WindowRect as Rect;
pub use encode::EncodedPicture;
pub(crate) use encode::{GraphicsOutput, clear_images, queue_images};
pub(crate) use probe::Capabilities;
#[cfg(unix)]
pub(crate) use probe::{ReplayInput, read_tty};

/// A terminal image number; zero is reserved by the graphics protocol.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ImageId(NonZeroU32);

impl ImageId {
    /// Create an image id if the number is nonzero.
    #[must_use]
    pub const fn new(id: u32) -> Option<Self> {
        match NonZeroU32::new(id) {
            Some(id) => Some(Self(id)),
            None => None,
        }
    }

    /// Return the raw number sent to the terminal.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// How Dusty should choose to display pictures.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphicsMode {
    /// Use the best supported method.
    #[default]
    Auto,
    /// Prefer Kitty graphics, including placeholders when supported.
    Kitty,
    /// Use Sixel graphics.
    Sixel,
    /// Use iTerm2 inline pictures.
    Iterm,
    /// Use colored text blocks.
    Blocks,
}

/// How many samples to put in each text cell in the fallback renderer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BlocksMode {
    /// One sample across, two down.
    Half,
    /// Two samples across and down.
    #[default]
    Quadrant,
    /// Two samples across, three down.
    Sextant,
}

/// Settings for displaying pictures in the terminal.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    /// Preferred way of showing pictures.
    pub graphics: GraphicsMode,
    /// Text character set used for the fallback.
    pub blocks: BlocksMode,
}

/// Picture protocol selected for a terminal session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GraphicsProtocol {
    /// Kitty graphics placed by Unicode text cells.
    KittyPlaceholders,
    /// Kitty graphics placed at the terminal cursor.
    KittyDirect,
    /// Sixel graphics.
    Sixel,
    /// iTerm2 inline pictures.
    Iterm,
    /// Colored text cells.
    #[default]
    Blocks,
}

impl GraphicsProtocol {
    pub(crate) const fn is_kitty(self) -> bool {
        matches!(self, Self::KittyPlaceholders | Self::KittyDirect)
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::KittyPlaceholders => "kitty-placeholders",
            Self::KittyDirect => "kitty-direct",
            Self::Sixel => "sixel",
            Self::Iterm => "iterm",
            Self::Blocks => "blocks",
        }
    }
}

/// What the renderer may send and the nominal dimensions of a terminal cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GraphicsSupport {
    /// Selected output protocol.
    pub protocol: GraphicsProtocol,
    /// Cell width and height, in pixels.
    pub cell_px: (u16, u16),
    /// Escape sequences must pass through tmux.
    pub tmux: bool,
    /// The terminal is not connected through SSH.
    pub local: bool,
}

impl Default for GraphicsSupport {
    fn default() -> Self {
        Self {
            protocol: GraphicsProtocol::Blocks,
            cell_px: (8, 16),
            tmux: false,
            local: true,
        }
    }
}

impl GraphicsSupport {
    /// Maximum number of animation or video frames to present per second.
    #[must_use]
    pub const fn max_fps(self) -> u32 {
        match self.protocol {
            GraphicsProtocol::KittyPlaceholders | GraphicsProtocol::KittyDirect => {
                if self.local {
                    30
                } else {
                    12
                }
            }
            GraphicsProtocol::Sixel => 15,
            GraphicsProtocol::Iterm => 10,
            GraphicsProtocol::Blocks => 30,
        }
    }
}

/// Row-major, straight-alpha RGBA pixels.
#[derive(Clone, Debug)]
pub struct Picture {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Four bytes per pixel; storage can be shared with the decoder.
    pub rgba: Arc<[u8]>,
}

impl Picture {
    fn valid(&self) -> bool {
        self.width != 0
            && self.height != 0
            && (u64::from(self.width) * u64::from(self.height)).checked_mul(4)
                == Some(self.rgba.len() as u64)
    }
}

/// A picture and its destination. Prepare its encoding on a worker before rendering.
#[derive(Clone, Debug)]
pub struct Placement {
    /// Stable within the session and unique among placements in a frame.
    pub id: ImageId,
    /// Destination in terminal cells.
    pub cells: Rect,
    /// Pixels scaled to the destination; Sixel needs physical pixel dimensions.
    pub picture: Arc<Picture>,
    /// Changes whenever the pixels or encoding change.
    pub generation: u64,
    /// Worker-prepared payload; without one the painter uses text cells.
    pub encoded: Option<Arc<EncodedPicture>>,
}

impl Placement {
    pub(crate) fn same_position_and_generation(&self, other: &Self) -> bool {
        self.id == other.id && self.cells == other.cells && self.generation == other.generation
    }

    pub(crate) fn encoding(&self, support: GraphicsSupport) -> Option<&Arc<EncodedPicture>> {
        self.encoded.as_ref().filter(|image| image.matches(support))
    }
}

/// Paint the picture's cells, returning whether the placement belongs in the frame.
/// Draw popups afterwards so their cells replace picture cells.
#[must_use]
pub fn paint_cells(
    grid: &mut CellGrid,
    rect: Rect,
    placement: &Placement,
    support: GraphicsSupport,
    blocks: BlocksMode,
) -> bool {
    let fits = rect == placement.cells
        && rect.width != 0
        && rect.height != 0
        && u32::from(rect.x) + u32::from(rect.width) <= u32::from(grid.width())
        && u32::from(rect.y) + u32::from(rect.height) <= u32::from(grid.height());
    if support.protocol == GraphicsProtocol::Blocks
        || placement.encoding(support).is_none()
        || !fits
        || (support.protocol == GraphicsProtocol::KittyPlaceholders
            && !kitty::fits_placeholders(rect))
    {
        blocks::paint(grid, rect, &placement.picture, blocks);
        return false;
    }
    for (x, y) in cells(rect) {
        let style = Style::Image(placement.id);
        if support.protocol == GraphicsProtocol::KittyPlaceholders {
            let symbol = kitty::placeholder(placement.id, y - rect.y, x - rect.x);
            grid.set_cell_with_width(x, y, &symbol, style, 1);
        } else {
            grid.set_cell_with_width(x, y, " ", style, 1);
        }
    }
    true
}

pub(crate) fn cells(rect: Rect) -> impl Iterator<Item = (u16, u16)> {
    (rect.y..rect.y.saturating_add(rect.height))
        .flat_map(move |y| (rect.x..rect.x.saturating_add(rect.width)).map(move |x| (x, y)))
}

/// Wrap one or more escape sequences for tmux, escaping every embedded ESC.
fn passthrough(writer: &mut impl std::io::Write, bytes: &[u8], tmux: bool) -> std::io::Result<()> {
    if !tmux {
        return writer.write_all(bytes);
    }
    writer.write_all(b"\x1bPtmux;")?;
    let mut start = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == 0x1b {
            writer.write_all(&bytes[start..=index])?;
            start = index;
        }
    }
    writer.write_all(&bytes[start..])?;
    writer.write_all(b"\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_doubles_every_escape() {
        let mut output = Vec::new();
        passthrough(&mut output, b"\x1b_G;a\x1b\\", true).unwrap();
        assert_eq!(output, b"\x1bPtmux;\x1b\x1b_G;a\x1b\x1b\\\x1b\\");
    }
}
