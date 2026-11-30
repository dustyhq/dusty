use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::Duration;

use dusty_media::{FrameDelay, ImageEvent, ImageInfo, ImageJob, MediaKind, Picture, detect};
use image::codecs::gif::GifEncoder;
use image::codecs::pnm::{PnmEncoder, PnmSubtype, SampleEncoding};
use image::{Delay, DynamicImage, Frame, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use tempfile::TempDir;

fn file(name: &str, bytes: &[u8]) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join(name);
    fs::write(&path, bytes).expect("write tiny fixture");
    (dir, path)
}

fn pixels(events: &Receiver<ImageEvent>) -> (ImageInfo, Picture, FrameDelay) {
    match events
        .recv_timeout(Duration::from_secs(10))
        .expect("image worker replied")
    {
        ImageEvent::Ready { info, mut frames } => {
            assert_eq!(frames.len(), 1);
            let (picture, delay) = frames.pop().expect("one ready frame");
            (info, picture, delay)
        }
        ImageEvent::Failed(message) => panic!("image could not be decoded: {message}"),
    }
}

fn encoded(format: ImageFormat, color: [u8; 3]) -> Vec<u8> {
    let source = RgbImage::from_pixel(4, 2, Rgb(color));
    let mut out = Cursor::new(Vec::new());
    if format == ImageFormat::Pnm {
        PnmEncoder::new(out.get_mut())
            .with_subtype(PnmSubtype::Pixmap(SampleEncoding::Binary))
            .encode(
                source.as_raw().as_slice(),
                4,
                2,
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode PPM");
    } else if format == ImageFormat::Ico {
        // PNG frames embedded in ICO files must have an alpha channel.
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            4,
            2,
            Rgba([color[0], color[1], color[2], 255]),
        ))
        .write_to(&mut out, format)
        .expect("encode tiny icon");
    } else {
        DynamicImage::ImageRgb8(source)
            .write_to(&mut out, format)
            .expect("encode tiny raster");
    }
    out.into_inner()
}

#[test]
fn raster_decoders_fit_a_tiny_image_and_return_opaque_pixels() {
    for (format, name) in [
        (ImageFormat::Png, "png"),
        (ImageFormat::Jpeg, "jpeg"),
        (ImageFormat::Gif, "gif"),
        (ImageFormat::WebP, "webp"),
        (ImageFormat::Bmp, "bmp"),
        (ImageFormat::Ico, "ico"),
        (ImageFormat::Tiff, "tiff"),
        (ImageFormat::Tga, "tga"),
        (ImageFormat::Qoi, "qoi"),
        (ImageFormat::Pnm, "pnm"),
    ] {
        let bytes = encoded(format, [248, 32, 8]);
        let (_dir, path) = file(&format!("tiny.{name}"), &bytes);
        assert_eq!(detect(&path, &bytes), Some(MediaKind::Image), "{name}");
        let (_job, events) = ImageJob::open(path, (2, 2));
        let (info, picture, delay) = pixels(&events);
        assert_eq!(
            (info.width, info.height, info.kind),
            (4, 2, MediaKind::Image),
            "{name}"
        );
        assert_eq!(
            (picture.width, picture.height, delay),
            (2, 1, Duration::ZERO),
            "{name}"
        );
        assert_eq!(picture.rgba.len(), 8, "{name}");
        for px in picture.rgba.chunks_exact(4) {
            if format == ImageFormat::Jpeg {
                assert!(
                    px[0].abs_diff(248) < 5 && px[1].abs_diff(32) < 5 && px[2].abs_diff(8) < 5,
                    "{name}: {px:?}"
                );
                assert_eq!(px[3], 255);
            } else {
                assert_eq!(px, [248, 32, 8, 255], "{name}");
            }
        }
    }
}

#[test]
fn resize_reuses_the_original_instead_of_opening_the_file_or_upscaling_the_thumbnail() {
    let mut out = Cursor::new(Vec::new());
    let img = RgbImage::from_fn(4, 2, |x, _| {
        if x % 2 == 0 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 0, 255])
        }
    });
    DynamicImage::ImageRgb8(img)
        .write_to(&mut out, ImageFormat::Png)
        .expect("encode striped PNG");
    let (_dir, path) = file("stripes", out.get_ref());
    let (job, events) = ImageJob::open(&path, (2, 1));
    assert_eq!(pixels(&events).1.rgba.len(), 8);
    fs::remove_file(&path).expect("worker no longer needs the PNG");
    job.resize((4, 2));
    let (info, original, _) = pixels(&events);
    assert_eq!(info.byte_len, out.get_ref().len() as u64);
    assert_eq!(
        original.rgba.as_ref(),
        &[255, 0, 0, 255, 0, 0, 255, 255].repeat(4)
    );
}

#[test]
fn svg_returns_straight_alpha_and_can_rerender_at_a_new_scale() {
    let (_dir, path) = file("vector", br##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2"><path d="M0 0h4v2H0z" fill="#ff0000" fill-opacity=".5"/></svg>"##);
    let (job, events) = ImageJob::open(path, (4, 2));
    let (info, picture, _) = pixels(&events);
    assert_eq!(info.kind, MediaKind::Vector);
    assert_eq!(picture.rgba.as_ref(), &[255, 0, 0, 128].repeat(8));
    job.resize((8, 4));
    let (_, picture, _) = pixels(&events);
    assert_eq!(picture.rgba.as_ref(), &[255, 0, 0, 128].repeat(32));
}

fn assert_animation(bytes: &[u8]) {
    let (_dir, path) = file("animated", bytes);
    assert_eq!(
        detect(Path::new("animated"), bytes),
        Some(MediaKind::Animation)
    );
    let (job, events) = ImageJob::open(path, (4, 2));
    let (info, first, delay) = pixels(&events);
    assert_eq!(info.kind, MediaKind::Animation);
    assert_eq!(first.rgba.as_ref(), &[255, 0, 0, 255].repeat(8));
    assert_eq!(delay, Duration::from_millis(80));
    job.advance();
    let (_, second, delay) = pixels(&events);
    assert_eq!(second.rgba.as_ref(), &[0, 0, 255, 255].repeat(8));
    assert_eq!(delay, Duration::from_millis(120));
    job.resize((2, 1));
    assert_eq!(pixels(&events).1.rgba.as_ref(), &[0, 0, 255, 255].repeat(2));
    job.advance();
    assert_eq!(pixels(&events).1.rgba.as_ref(), &[255, 0, 0, 255].repeat(2));
}

#[test]
fn gif_streams_frames_in_order_with_delays_and_loops() {
    let mut bytes = Vec::new();
    let mut encoder = GifEncoder::new(&mut bytes);
    for (color, ms) in [([255, 0, 0, 255], 80), ([0, 0, 255, 255], 120)] {
        encoder
            .encode_frame(Frame::from_parts(
                RgbaImage::from_pixel(4, 2, Rgba(color)),
                0,
                0,
                Delay::from_numer_denom_ms(ms, 1),
            ))
            .expect("encode a GIF frame");
    }
    drop(encoder);
    assert_animation(&bytes);
}

#[test]
fn apng_streams_frames_in_order_with_delays_and_loops() {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(data);
        let crc = kind.iter().chain(data).fold(!0_u32, |crc, &b| {
            (0..8).fold(crc ^ u32::from(b), |crc, _| {
                if crc & 1 == 0 {
                    crc >> 1
                } else {
                    (crc >> 1) ^ 0xedb8_8320
                }
            })
        });
        out.extend((!crc).to_be_bytes());
    }
    fn control(seq: u32, ms: u16) -> Vec<u8> {
        let mut bytes = Vec::from(seq.to_be_bytes());
        for value in [4_u32, 2, 0, 0] {
            bytes.extend(value.to_be_bytes());
        }
        bytes.extend(ms.to_be_bytes());
        bytes.extend(1000_u16.to_be_bytes());
        bytes.extend([0, 0]); // keep previous pixels, replace without blending
        bytes
    }
    fn idat(png: &[u8]) -> Vec<u8> {
        let mut chunks = &png[8..];
        let mut data = Vec::new();
        while chunks.len() >= 12 {
            let size =
                u32::from_be_bytes(chunks[..4].try_into().expect("PNG chunk length")) as usize;
            if &chunks[4..8] == b"IDAT" {
                data.extend(&chunks[8..8 + size]);
            }
            chunks = &chunks[size + 12..];
        }
        data
    }

    let red = encoded(ImageFormat::Png, [255, 0, 0]);
    let blue = encoded(ImageFormat::Png, [0, 0, 255]);
    let mut bytes = red[..33].to_vec(); // signature and IHDR
    chunk(&mut bytes, b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]);
    chunk(&mut bytes, b"fcTL", &control(0, 80));
    chunk(&mut bytes, b"IDAT", &idat(&red));
    chunk(&mut bytes, b"fcTL", &control(1, 120));
    let mut data = Vec::from(2_u32.to_be_bytes());
    data.extend(idat(&blue));
    chunk(&mut bytes, b"fdAT", &data);
    chunk(&mut bytes, b"IEND", &[]);
    assert_animation(&bytes);
}

#[test]
fn animated_webp_streams_frames_in_order_with_delays_and_loops() {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend(kind);
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        if !data.len().is_multiple_of(2) {
            out.push(0);
        }
    }

    let mut body = b"WEBP".to_vec();
    chunk(&mut body, b"VP8X", &[2, 0, 0, 0, 3, 0, 0, 1, 0, 0]);
    chunk(&mut body, b"ANIM", &[0; 6]);
    for (rgb, ms) in [([255, 0, 0], 80), ([0, 0, 255], 120)] {
        let still = encoded(ImageFormat::WebP, rgb);
        let mut frame = vec![0, 0, 0, 0, 0, 0, 3, 0, 0, 1, 0, 0, ms, 0, 0, 2];
        frame.extend(&still[12..]);
        chunk(&mut body, b"ANMF", &frame);
    }
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((body.len() as u32).to_le_bytes());
    bytes.extend(body);
    assert_animation(&bytes);
}
