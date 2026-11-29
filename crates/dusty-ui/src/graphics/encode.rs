use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::{cursor::MoveTo, queue, style::Attribute, style::SetAttribute};
use flate2::{Compression, write::ZlibEncoder};

use super::{
    GraphicsProtocol, GraphicsSupport, ImageId, Picture, Placement, Rect, cells, kitty, passthrough,
};
use crate::{CellGrid, Frame, Style};

/// Bytes and transfer resources prepared for one picture and terminal protocol.
#[derive(Debug)]
pub struct EncodedPicture {
    data: Data,
}

#[derive(Debug)]
enum Data {
    Kitty {
        width: u32,
        height: u32,
        compressed: String,
        temporary: Option<Temporary>,
        local: bool,
    },
    Sixel(String),
    Iterm(String),
}

#[derive(Debug)]
struct Temporary {
    file: tempfile::TempPath,
    // The terminal consumes temporary files. Each encoding can use this path only once.
    sent: AtomicBool,
}

impl EncodedPicture {
    /// Prepare a picture on the caller's worker, not on the terminal drawing thread.
    /// Blocks need no encoding and return None.
    ///
    /// # Errors
    /// Returns an error for invalid pixels or when the encoder cannot prepare the image.
    pub fn prepare(picture: &Picture, support: GraphicsSupport) -> io::Result<Option<Self>> {
        if support.protocol == GraphicsProtocol::Blocks {
            return Ok(None);
        }
        if !picture.valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid picture dimensions",
            ));
        }
        let data = match support.protocol {
            GraphicsProtocol::Blocks => return Ok(None),
            GraphicsProtocol::KittyDirect | GraphicsProtocol::KittyPlaceholders => {
                let (width, height, compressed) = compress(picture, support.local)?;
                // /dev/shm is local to its mount namespace; prefer inline transfer over tmux.
                let temporary = (support.local && !support.tmux)
                    .then(|| temporary(picture).ok())
                    .flatten();
                Data::Kitty {
                    width,
                    height,
                    compressed,
                    temporary,
                    local: support.local,
                }
            }
            GraphicsProtocol::Sixel => Data::Sixel(sixel(picture)?),
            GraphicsProtocol::Iterm => Data::Iterm(STANDARD.encode(png(picture)?)),
        };
        Ok(Some(Self { data }))
    }

    pub(super) fn matches(&self, support: GraphicsSupport) -> bool {
        match &self.data {
            Data::Kitty { local, .. } => support.protocol.is_kitty() && *local == support.local,
            Data::Sixel(_) => support.protocol == GraphicsProtocol::Sixel,
            Data::Iterm(_) => support.protocol == GraphicsProtocol::Iterm,
        }
    }
}

fn compress(picture: &Picture, local: bool) -> io::Result<(u32, u32, String)> {
    // Leave room for base64 expansion within the remote frame budget.
    const MAX_REMOTE_ZLIB: usize = 150_000;
    let (mut width, mut height) = (picture.width, picture.height);
    let mut scaled = Vec::new();
    loop {
        let pixels = if scaled.is_empty() {
            &picture.rgba
        } else {
            scaled.as_slice()
        };
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(pixels)?;
        let bytes = encoder.finish()?;
        if local || bytes.len() <= MAX_REMOTE_ZLIB {
            return Ok((width, height, STANDARD.encode(bytes)));
        }
        width = (width / 2).max(1);
        height = (height / 2).max(1);
        scaled.clear();
        for y in 0..height {
            let row = u64::from(y) * u64::from(picture.height) / u64::from(height);
            for x in 0..width {
                let col = u64::from(x) * u64::from(picture.width) / u64::from(width);
                let offset = ((row * u64::from(picture.width) + col) * 4) as usize;
                scaled.extend_from_slice(&picture.rgba[offset..offset + 4]);
            }
        }
    }
}

fn temporary(picture: &Picture) -> io::Result<Temporary> {
    // Kitty will only unlink paths under its temporary directories that contain this marker.
    let mut builder = tempfile::Builder::new();
    builder.prefix("tty-graphics-protocol-dusty-");
    let mut file = builder
        .tempfile_in("/dev/shm")
        .or_else(|_| builder.tempfile())?;
    file.write_all(&picture.rgba)?;
    Ok(Temporary {
        file: file.into_temp_path(),
        sent: AtomicBool::new(false),
    })
}

fn temp_command(id: ImageId, width: u32, height: u32, path: &[u8]) -> String {
    format!(
        "a=t,i={},f=32,s={width},v={height},q=2,t=t;{}",
        id.get(),
        STANDARD.encode(path)
    )
}

fn png(picture: &Picture) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, picture.width, picture.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&picture.rgba)?;
    Ok(bytes)
}

fn sixel(picture: &Picture) -> io::Result<String> {
    let mut encoded = icy_sixel::sixel_encode(
        &picture.rgba,
        picture.width as usize,
        picture.height as usize,
        &icy_sixel::EncodeOptions {
            quality: 80,
            ..icy_sixel::EncodeOptions::default()
        },
    )
    .map_err(|error| io::Error::other(error.to_string()))?;
    // Avoid advancing a band past the picture, particularly at the bottom of the screen.
    if encoded.ends_with("$-\x1b\\") {
        let end = encoded.len();
        encoded.replace_range(end - 4..end - 2, "");
    }
    // icy_sixel 0.3 omits raster attributes, so its final six-pixel band can extend past
    // the requested rectangle. Declare both the raster size and a 1:1 pixel aspect ratio.
    if let Some(q) = encoded.find('q') {
        encoded.insert_str(
            q + 1,
            &format!("\"1;1;{};{}", picture.width, picture.height),
        );
    }
    Ok(encoded)
}

fn iterm(writer: &mut impl Write, rect: Rect, base64: &str, tmux: bool) -> io::Result<()> {
    passthrough(
        writer,
        format!(
            "\x1b]1337;File=inline=1;width={};height={};preserveAspectRatio=1:{base64}\x07",
            rect.width, rect.height
        )
        .as_bytes(),
        tmux,
    )
}

#[derive(Default)]
pub(crate) struct GraphicsOutput {
    support: GraphicsSupport,
    sent: BTreeMap<ImageId, (u64, Arc<EncodedPicture>)>,
}

pub(crate) fn clear_images(writer: &mut impl Write, output: &mut GraphicsOutput) -> io::Result<()> {
    let support = output.support;
    if support.protocol.is_kitty() {
        for &id in output.sent.keys() {
            kitty::command(writer, &kitty::delete(id, true), support.tmux)?;
        }
    }
    output.sent.clear();
    Ok(())
}

pub(crate) fn queue_images<W: Write>(
    writer: &mut W,
    frame: &Frame,
    previous: Option<&Frame>,
    support: GraphicsSupport,
    output: &mut GraphicsOutput,
    mut repaint: impl FnMut(&mut W, u16, u16) -> io::Result<()>,
) -> io::Result<()> {
    if output.support != support {
        clear_images(writer, output)?;
        output.support = support;
    }
    if support.protocol == GraphicsProtocol::Blocks {
        return Ok(());
    }
    let mut stale = Vec::new();
    for &id in output.sent.keys() {
        if !frame
            .graphics
            .iter()
            .any(|p| p.id == id && p.encoding(support).is_some())
        {
            if support.protocol.is_kitty() {
                kitty::command(writer, &kitty::delete(id, true), support.tmux)?;
            }
            stale.push(id);
        }
    }
    for id in stale {
        output.sent.remove(&id);
    }
    for placement in &frame.graphics {
        let Some(encoded) = placement.encoding(support) else {
            continue;
        };
        let id = placement.id;
        let rect = placement.cells;
        let old = previous.and_then(|f| f.graphics.iter().find(|p| p.id == id));
        let moved = old.is_none_or(|old| old.cells != rect);
        let retransmit = previous.is_none()
            || output
                .sent
                .get(&id)
                .is_none_or(|(generation, _)| *generation != placement.generation);
        // Keep the cached payload on cursor or popup changes; no encoder runs here.
        let (_, cached) = if retransmit {
            output
                .sent
                .insert(id, (placement.generation, Arc::clone(encoded)));
            output.sent.get(&id).expect("inserted picture")
        } else {
            output.sent.get(&id).expect("previously sent picture")
        };
        match &cached.data {
            Data::Kitty {
                width,
                height,
                compressed,
                temporary,
                ..
            } => {
                if retransmit {
                    // Replacing an id also deletes its virtual and direct placements.
                    if let Some(path) = temporary
                        .as_ref()
                        .filter(|_| !support.tmux)
                        .filter(|temp| !temp.sent.swap(true, Ordering::Relaxed))
                        .and_then(|temp| temp.file.as_os_str().to_str())
                    {
                        let path = path.as_bytes();
                        kitty::command(
                            writer,
                            &temp_command(id, *width, *height, path),
                            support.tmux,
                        )?;
                    } else {
                        let header =
                            format!("a=t,i={},f=32,s={width},v={height},q=2,o=z,", id.get());
                        kitty::direct_data(writer, &header, compressed, support.tmux)?;
                    }
                }
                if support.protocol == GraphicsProtocol::KittyPlaceholders {
                    if retransmit
                        || old.is_none_or(|p| {
                            p.cells.width != rect.width || p.cells.height != rect.height
                        })
                    {
                        kitty::command(writer, &kitty::virtual_placement(id, rect), support.tmux)?;
                    }
                } else if retransmit
                    || moved
                    || previous.is_some_and(|f| mask_changed(&f.grid, &frame.grid, placement))
                {
                    if !retransmit {
                        kitty::command(writer, &kitty::delete(id, false), support.tmux)?;
                    }
                    direct(
                        writer,
                        &frame.grid,
                        placement,
                        (*width, *height),
                        support.tmux,
                    )?;
                }
            }
            Data::Sixel(_) | Data::Iterm(_) => {
                let changed = previous.is_some_and(|old| {
                    cells(rect).any(|(x, y)| old.grid.get(x, y) != frame.grid.get(x, y))
                });
                if !retransmit && !moved && !changed {
                    continue;
                }
                if !cells(rect).any(|(x, y)| image_cell(&frame.grid, id, x, y)) {
                    continue;
                }
                queue!(
                    writer,
                    SetAttribute(Attribute::Reset),
                    MoveTo(rect.x, rect.y)
                )?;
                match &cached.data {
                    Data::Sixel(sixel) => passthrough(writer, sixel.as_bytes(), support.tmux)?,
                    Data::Iterm(png) => iterm(writer, rect, png, support.tmux)?,
                    Data::Kitty { .. } => unreachable!("raster protocol"),
                }
                for (x, y) in cells(rect) {
                    if !image_cell(&frame.grid, id, x, y) {
                        repaint(writer, x, y)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn image_cell(grid: &CellGrid, id: ImageId, x: u16, y: u16) -> bool {
    grid.get(x, y)
        .is_some_and(|cell| cell.style == Style::Image(id))
}

fn mask_changed(old: &CellGrid, new: &CellGrid, placement: &Placement) -> bool {
    cells(placement.cells)
        .any(|(x, y)| image_cell(old, placement.id, x, y) != image_cell(new, placement.id, x, y))
}

fn direct(
    writer: &mut impl Write,
    grid: &CellGrid,
    placement: &Placement,
    pixels: (u32, u32),
    tmux: bool,
) -> io::Result<()> {
    let rect = placement.cells;
    let id = placement.id;
    if cells(rect).all(|(x, y)| image_cell(grid, id, x, y)) {
        queue!(writer, MoveTo(rect.x, rect.y))?;
        return kitty::command(writer, &kitty::direct_placement(id, rect, None), tmux);
    }
    // A low z-index is under text, but not necessarily under its background in every
    // terminal. Crop out covered cells so even a popup's empty spaces stay opaque.
    let end = rect.x.saturating_add(rect.width);
    let (pw, ph) = pixels;
    let pixel = |offset: u16, extent: u16, size: u32| {
        (u64::from(offset) * u64::from(size) / u64::from(extent)) as u32
    };
    for row in 0..rect.height {
        let y = rect.y.saturating_add(row);
        let mut x = rect.x;
        let sy = pixel(row, rect.height, ph);
        let h = (pixel(row + 1, rect.height, ph) - sy).max(1);
        while x < end {
            if !image_cell(grid, id, x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < end && image_cell(grid, id, x, y) {
                x += 1;
            }
            let sx = pixel(start - rect.x, rect.width, pw);
            let w = (pixel(x - rect.x, rect.width, pw) - sx).max(1);
            let run = Rect {
                x: start,
                y,
                width: x - start,
                height: 1,
            };
            queue!(writer, MoveTo(start, y))?;
            kitty::command(
                writer,
                &kitty::direct_placement(id, run, Some([sx, sy, w, h])),
                tmux,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    fn red() -> Picture {
        Picture {
            width: 1,
            height: 1,
            rgba: Arc::from([255, 0, 0, 255]),
        }
    }

    #[test]
    fn sixel_wire_bytes() {
        assert_eq!(
            sixel(&red()).unwrap().as_bytes(),
            b"\x1bPq\"1;1;1;1#0;2;100;0;0#0@\x1b\\"
        );
    }

    #[test]
    fn iterm_wire_bytes_and_png_pixels() {
        let rect = Rect {
            x: 2,
            y: 3,
            width: 4,
            height: 5,
        };
        let mut output = Vec::new();
        iterm(&mut output, rect, "iVBORw0KGgo=", false).unwrap();
        assert_eq!(
            output,
            b"\x1b]1337;File=inline=1;width=4;height=5;preserveAspectRatio=1:iVBORw0KGgo=\x07"
        );
        let bytes = png(&red()).unwrap();
        let mut reader = png::Decoder::new(io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut rgba = [0; 4];
        reader.next_frame(&mut rgba).unwrap();
        assert_eq!(rgba, [255, 0, 0, 255]);
    }

    #[test]
    fn kitty_temp_wire_bytes_and_zlib_pixels() {
        let mut output = Vec::new();
        kitty::command(
            &mut output,
            &temp_command(ImageId::new(3).unwrap(), 1, 1, b"/tmp/p"),
            false,
        )
        .unwrap();
        assert_eq!(output, b"\x1b_Ga=t,i=3,f=32,s=1,v=1,q=2,t=t;L3RtcC9w\x1b\\");
        let (width, height, compressed) = compress(&red(), false).unwrap();
        assert_eq!((width, height), (1, 1));
        let compressed = STANDARD.decode(compressed).unwrap();
        let mut pixels = Vec::new();
        flate2::read::ZlibDecoder::new(compressed.as_slice())
            .read_to_end(&mut pixels)
            .unwrap();
        assert_eq!(pixels, [255, 0, 0, 255]);
    }

    #[test]
    fn remote_kitty_stays_within_budget() {
        let mut random = 7u32;
        let picture = Picture {
            width: 320,
            height: 240,
            rgba: (0..320 * 240 * 4)
                .map(|_| {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    random as u8
                })
                .collect::<Vec<_>>()
                .into(),
        };
        let (width, height, base64) = compress(&picture, false).unwrap();
        assert_eq!((width, height), (160, 120));
        assert!(base64.len() <= 200_000);
    }
}
