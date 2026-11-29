//! Render the shared media tab and picker thumbnail projection.

use std::sync::Arc;

use crate::config::Config;
use crate::graphics::{GraphicsSupport, ImageId, Placement, Rect, paint_cells};
use crate::{Frame, Style};

#[derive(Clone, Debug, Default)]
pub struct MediaPane {
    pub picture: Option<Arc<Placement>>,
    pub support: GraphicsSupport,
    pub info: String,
    pub details: Vec<String>,
    pub waveform: Option<Arc<[u8]>>,
    pub progress: u8,
    pub hint: Option<&'static str>,
}

impl PartialEq for MediaPane {
    fn eq(&self, other: &Self) -> bool {
        let picture = |picture: &Placement| (picture.id, picture.generation);
        self.picture.as_deref().map(picture) == other.picture.as_deref().map(picture)
            && self.support == other.support
            && self.info == other.info
            && self.details == other.details
            && self.waveform == other.waveform
            && self.progress == other.progress
            && self.hint == other.hint
    }
}

impl Eq for MediaPane {}

/// Leave room for the status, metadata and waveform before fitting the picture.
pub fn picture_area(mut rect: Rect, details: usize, waveform: bool) -> Rect {
    let reserved = 1 + details.min(3) as u16 + if waveform { 4 } else { 0 };
    rect.height = rect.height.saturating_sub(reserved);
    rect
}

pub(super) fn render(frame: &mut Frame, rect: Rect, pane: &MediaPane, config: &Config) {
    let right = rect.x.saturating_add(rect.width).min(frame.grid.width());
    let bottom = rect.y.saturating_add(rect.height).min(frame.grid.height());
    if right <= rect.x || bottom <= rect.y {
        return;
    }
    for y in rect.y..bottom {
        for x in rect.x..right {
            frame.grid.set_cell(x, y, " ", Style::Default);
        }
    }
    let area = picture_area(rect, pane.details.len(), pane.waveform.is_some());
    if let Some(picture) = &pane.picture
        && area.width > 0
        && area.height > 0
    {
        let mut picture = (**picture).clone();
        let (cw, ch) = pane.support.cell_px;
        let pw = f64::from(picture.picture.width);
        let ph = f64::from(picture.picture.height);
        let scale = (f64::from(area.width) * f64::from(cw) / pw)
            .min(f64::from(area.height) * f64::from(ch) / ph);
        let width = ((pw * scale / f64::from(cw)).round() as u16).clamp(1, area.width);
        let height = ((ph * scale / f64::from(ch)).round() as u16).clamp(1, area.height);
        let cells = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        // Native images need their prepared physical size. Keep the old pixels on resize;
        // blocks can fill the new area immediately, even while a native image is prepared.
        let native = picture.cells.width == width && picture.cells.height == height;
        picture.cells = cells;
        if !native {
            picture.encoded = None;
        }
        if paint_cells(
            &mut frame.grid,
            cells,
            &picture,
            pane.support,
            config.media.blocks,
        ) {
            // One content can be visible in more than one split. Use native graphics once;
            // the other split still has a picture, painted in blocks.
            if frame.graphics.iter().any(|placed| placed.id == picture.id) {
                picture.encoded = None;
                let _ = paint_cells(
                    &mut frame.grid,
                    cells,
                    &picture,
                    pane.support,
                    config.media.blocks,
                );
            } else {
                frame.graphics.push(picture);
            }
        }
    }
    let mut y = (area.y + area.height).min(bottom - 1);
    for detail in &pane.details {
        if y >= bottom - 1 {
            break;
        }
        frame
            .grid
            .put_text_clipped(rect.x, y, detail, Style::Default, right);
        y += 1;
    }
    if let Some(peaks) = pane.waveform.as_deref().filter(|peaks| !peaks.is_empty()) {
        let rows = (bottom - 1 - y).min(4);
        let width = usize::from(right - rect.x);
        for column in 0..width {
            let start = column * peaks.len() / width;
            let end = ((column + 1) * peaks.len() / width).max(start + 1);
            let peak = peaks[start..end].iter().copied().max().unwrap_or(0);
            let style = if column * 100 < width * usize::from(pane.progress) {
                Style::Accent
            } else {
                Style::Muted
            };
            let level = u16::from(peak) * rows * 8 / 100;
            for row in 0..rows {
                let part = level.saturating_sub(row * 8).min(8);
                let glyph = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"][usize::from(part)];
                frame
                    .grid
                    .set_cell(rect.x + column as u16, y + rows - row - 1, glyph, style);
            }
        }
    }
    let status = bottom - 1;
    for x in rect.x..right {
        frame.grid.set_cell(x, status, " ", Style::Status);
    }
    frame
        .grid
        .put_text_clipped(rect.x, status, &pane.info, Style::Status, right);
    if let Some(hint) = pane.hint {
        let (row, style) = if pane.picture.is_some() {
            (status, Style::Status)
        } else {
            (rect.y, Style::Muted)
        };
        let x = if row == status {
            right
                .saturating_sub(hint.chars().count() as u16)
                .max(rect.x)
        } else {
            rect.x
        };
        frame.grid.put_text_clipped(x, row, hint, style, right);
    }
}

/// Assign a fresh image id; 31 is reserved for the startup query.
pub fn image_id() -> ImageId {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(32);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id >= 32
            && let Some(id) = ImageId::new(id)
        {
            return id;
        }
    }
}
