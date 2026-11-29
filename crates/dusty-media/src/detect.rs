use std::io::{self, Cursor, Read, Seek};
use std::path::Path;

use image::ImageFormat;

use crate::MediaKind;

#[derive(Clone, Copy)]
pub(crate) enum Format {
    Raster(ImageFormat, bool),
    Svg,
    Video,
    Audio,
}

/// Classifies a file from its first bytes; a name alone is never enough.
///
/// Pass up to the first 4 KiB. A GIF whose second frame isn't in the prefix
/// may initially be classified as a still; the decoder checks the full file.
pub fn detect(path: &Path, head: &[u8]) -> Option<MediaKind> {
    Some(match format(path, head)? {
        Format::Raster(_, false) => MediaKind::Image,
        Format::Raster(_, true) => MediaKind::Animation,
        Format::Svg => MediaKind::Vector,
        Format::Video => MediaKind::Video,
        Format::Audio => MediaKind::Audio,
    })
}

pub(crate) fn format(path: &Path, head: &[u8]) -> Option<Format> {
    use ImageFormat as I;

    let raster = |image| Some(Format::Raster(image, false));
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Format::Raster(I::Png, png_animation(head)))
    } else if head.starts_with(b"\xff\xd8\xff") {
        raster(I::Jpeg)
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some(Format::Raster(I::Gif, gif_animation(Cursor::new(head))))
    } else if head.starts_with(b"RIFF") {
        match head.get(8..12)? {
            b"WEBP" => Some(Format::Raster(I::WebP, webp_animation(head))),
            b"AVI " => Some(Format::Video),
            b"WAVE" => Some(Format::Audio),
            _ => None,
        }
    } else if head.starts_with(b"BM") && head.get(6..10) == Some(&[0; 4]) {
        raster(I::Bmp)
    } else if head.starts_with(b"\0\0\x01\0") {
        raster(I::Ico)
    } else if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") {
        raster(I::Tiff)
    } else if head.starts_with(b"qoif") && head.get(12).is_some_and(|c| matches!(c, 3 | 4)) {
        raster(I::Qoi)
    } else if pnm(head) {
        raster(I::Pnm)
    } else if svg(head) {
        Some(Format::Svg)
    } else if head.get(4..8) == Some(b"ftyp") {
        iso_media(head)
    } else if head.starts_with(b"\x1a\x45\xdf\xa3")
        || matches!(head, [b'F', b'L', b'V', 1, flags, ..] if flags & !5 == 0)
        || transport_stream(head)
    {
        Some(Format::Video)
    } else if mp3(head)
        || head.starts_with(b"fLaC")
        || ogg_audio(head)
        || (head.starts_with(b"FORM") && matches!(head.get(8..12), Some(b"AIFF" | b"AIFC")))
    {
        Some(Format::Audio)
    } else if tga(path, head) {
        raster(I::Tga)
    } else {
        None
    }
}

fn png_animation(head: &[u8]) -> bool {
    let mut chunks = &head[8..];
    while let [a, b, c, d, kind @ ..] = chunks.get(..8).unwrap_or_default() {
        let len = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        match kind {
            b"acTL" => {
                return len == 8
                    && matches!(chunks.get(8..12), Some([a, b, c, d])
                    if u32::from_be_bytes([*a, *b, *c, *d]) > 0);
            }
            b"IDAT" | b"IEND" => break,
            _ => {}
        }
        let Some(rest) = len.checked_add(12).and_then(|n| chunks.get(n..)) else {
            break;
        };
        chunks = rest;
    }
    false
}

fn webp_animation(head: &[u8]) -> bool {
    let mut chunks = &head[12..];
    while let [kind @ .., a, b, c, d] = chunks.get(..8).unwrap_or_default() {
        let len = u32::from_le_bytes([*a, *b, *c, *d]) as usize;
        if kind == b"ANIM" {
            return len == 6 && chunks.len() >= 14;
        }
        let Some(rest) = len.checked_add(8 + len % 2).and_then(|n| chunks.get(n..)) else {
            break;
        };
        chunks = rest;
    }
    false
}

pub(crate) fn gif_animation(mut reader: impl Read + Seek) -> bool {
    fn byte(reader: &mut impl Read) -> io::Result<u8> {
        let mut buf = [0];
        reader.read_exact(&mut buf)?;
        Ok(buf[0])
    }

    fn skip_palette(reader: &mut impl Seek, flags: u8) -> io::Result<()> {
        if flags & 0x80 != 0 {
            reader.seek_relative(3 * (2 << (flags & 7)))?;
        }
        Ok(())
    }

    fn has_second_frame(reader: &mut (impl Read + Seek)) -> io::Result<bool> {
        let mut header = [0; 13];
        reader.read_exact(&mut header)?;
        skip_palette(reader, header[10])?;
        let mut first = true;
        loop {
            match byte(reader)? {
                0x2c => {
                    let mut descriptor = [0; 9];
                    reader.read_exact(&mut descriptor)?;
                    if !first {
                        return Ok(true);
                    }
                    first = false;
                    skip_palette(reader, descriptor[8])?;
                    let _code_size = byte(reader)?;
                }
                0x21 => {
                    let _extension = byte(reader)?;
                }
                _ => return Ok(false),
            }
            loop {
                let size = byte(reader)?;
                if size == 0 {
                    break;
                }
                reader.seek_relative(i64::from(size))?;
            }
        }
    }

    has_second_frame(&mut reader).unwrap_or(false)
}

fn svg(head: &[u8]) -> bool {
    let head = &head[..head.len().min(1024)];
    let mut head = head
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(head)
        .trim_ascii_start();
    if head.starts_with(b"<?xml") {
        let Some(end) = head.windows(2).position(|s| s == b"?>") else {
            return false;
        };
        head = head[end + 2..].trim_ascii_start();
    }
    while head.starts_with(b"<!--") {
        let Some(end) = head.windows(3).position(|s| s == b"-->") else {
            return false;
        };
        head = head[end + 3..].trim_ascii_start();
    }
    matches!(
        head,
        [
            b'<',
            b's',
            b'v',
            b'g',
            b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n',
            ..
        ]
    )
}

fn pnm(head: &[u8]) -> bool {
    let [b'P', kind @ b'1'..=b'7', ws, rest @ ..] = head else {
        return false;
    };
    if !ws.is_ascii_whitespace() {
        return false;
    }
    if *kind == b'7' {
        return rest.trim_ascii_start().starts_with(b"WIDTH");
    }

    let mut rest = rest;
    for _ in 0..if matches!(kind, b'1' | b'4') { 2 } else { 3 } {
        loop {
            rest = rest.trim_ascii_start();
            if !rest.starts_with(b"#") {
                break;
            }
            let Some(end) = rest.iter().position(|&b| b == b'\n') else {
                return false;
            };
            rest = &rest[end + 1..];
        }
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        if !rest[..digits].iter().any(|&b| b != b'0')
            || !rest
                .get(digits)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'#')
        {
            return false;
        }
        rest = &rest[digits..];
    }
    true
}

fn tga(path: &Path, head: &[u8]) -> bool {
    let suffix = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tga"));
    if !suffix && !head.ends_with(b"TRUEVISION-XFILE.\0") {
        return false;
    }
    let [
        id,
        palette,
        kind,
        _,
        _,
        _,
        _,
        _,
        _,
        _,
        _,
        _,
        w0,
        w1,
        h0,
        h1,
        depth,
        flags,
        ..,
    ] = head
    else {
        return false;
    };
    matches!(
        (palette, kind, depth),
        (1, 1 | 9, 8 | 16) | (0, 2 | 10, 15 | 16 | 24 | 32) | (0, 3 | 11, 8 | 16)
    ) && (*w0 != 0 || *w1 != 0)
        && (*h0 != 0 || *h1 != 0)
        && flags & 0xc0 == 0
        && head.len() >= 18 + usize::from(*id)
}

fn iso_media(head: &[u8]) -> Option<Format> {
    let size = u32::from_be_bytes(head[..4].try_into().ok()?) as usize;
    let (size, offset) = if size == 1 {
        let size = u64::from_be_bytes(head.get(8..16)?.try_into().ok()?);
        (usize::try_from(size).ok()?, 16)
    } else {
        (size, 8)
    };
    let end = if size == 0 {
        head.len()
    } else {
        size.min(head.len())
    };
    let brands = head.get(offset..end)?;
    let major = brands.get(..4)?;
    let is_audio = |b: &[u8]| matches!(b, b"M4A " | b"M4B " | b"M4P " | b"F4A " | b"F4B ");
    if is_audio(major)
        || (matches!(major, b"isom" | b"iso2" | b"mp41" | b"mp42")
            && brands
                .get(8..)
                .is_some_and(|b| b.chunks_exact(4).any(is_audio)))
    {
        Some(Format::Audio)
    } else if brands.len() >= 8 {
        Some(Format::Video)
    } else {
        None
    }
}

fn transport_stream(head: &[u8]) -> bool {
    [(0, 188), (4, 192), (0, 204)]
        .into_iter()
        .any(|(offset, stride)| (0..3).all(|i| head.get(offset + i * stride) == Some(&0x47)))
}

fn mp3(head: &[u8]) -> bool {
    matches!(head, [b'I', b'D', b'3', 2..=4, revision, _, a, b, c, d, ..]
        if *revision != 0xff && (a | b | c | d) < 128)
        || matches!(head, [0xff, b, c, _, ..]
            if b & 0xe0 == 0xe0 && b & 0x18 != 0x08 && b & 0x06 != 0
            && c & 0xf0 != 0xf0 && c & 0x0c != 0x0c)
}

fn ogg_audio(head: &[u8]) -> bool {
    if !head.starts_with(b"OggS\0") {
        return false;
    }
    let Some(&segments) = head.get(26) else {
        return false;
    };
    let start = 27 + usize::from(segments);
    segments != 0
        && head.get(start..).is_some_and(|packet| {
            packet.starts_with(b"\x01vorbis") || packet.starts_with(b"OpusHead")
        })
}
