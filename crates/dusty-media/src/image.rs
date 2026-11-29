use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{PixelType, Resizer};
use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
use image::{
    AnimationDecoder, DynamicImage, Frames, ImageDecoder, ImageFormat, ImageReader, Limits,
};
use resvg::{tiny_skia, usvg};

use crate::detect::{self, Format};
use crate::pixels::{self, MAX_PIXELS, Size};
use crate::{FrameDelay, MediaKind, Picture};

// The raster decoders can require a full canvas before they can reduce it.
// Bound that scratch space separately from the retained 64 MP original.
const MAX_DECODE_PIXELS: u64 = 128_000_000;
const MAX_DECODE_BYTES: u64 = MAX_DECODE_PIXELS * 4;
const MAX_SVG_BYTES: u64 = 16 * 1024 * 1024;
const MIN_FRAME_DELAY: FrameDelay = Duration::from_millis(10);
const IMAGE_FAILED: &str = "Couldn't open this image";

/// Source information, unchanged when the display size changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    /// Intrinsic width in pixels.
    pub width: u32,
    /// Intrinsic height in pixels.
    pub height: u32,
    /// Still, animated, or vector.
    pub kind: MediaKind,
    /// Size of the encoded file.
    pub byte_len: u64,
}

/// A completed decode or a display-safe error from an image worker.
#[derive(Debug)]
pub enum ImageEvent {
    /// A frame ready to paint. The worker sends one frame at a time.
    Ready {
        /// Details of the encoded image.
        info: ImageInfo,
        /// The display-sized frames and their respective delays.
        frames: Vec<(Picture, FrameDelay)>,
    },
    /// The image could not be opened or decoding could not continue.
    Failed(String),
}

/// Controls a worker that keeps the current frame available for resizing.
#[derive(Debug)]
pub struct ImageJob {
    commands: Sender<Request>,
}

enum Request {
    Resize(Size),
    Advance,
}

impl ImageJob {
    /// Starts decoding and returns immediately; the first frame is unsolicited.
    ///
    /// Keep the handle with the receiver. Dropping either stops the worker after
    /// any in-flight decode. Request each subsequent frame with [Self::advance].
    pub fn open(path: impl Into<PathBuf>, target_px: (u32, u32)) -> (Self, Receiver<ImageEvent>) {
        let path = path.into();
        let (commands, requests) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        let errors = events.clone();
        if thread::Builder::new()
            .name("image decoder".into())
            .spawn(move || {
                if decode(&path, target_px, &requests, &events).is_none() {
                    let _ = events.send(ImageEvent::Failed(IMAGE_FAILED.into()));
                }
            })
            .is_err()
        {
            let _ = errors.send(ImageEvent::Failed(IMAGE_FAILED.into()));
        }
        (Self { commands }, receiver)
    }

    /// Rescales the current frame without reopening or decoding the file.
    pub fn resize(&self, target_px: (u32, u32)) {
        let _ = self.commands.send(Request::Resize(target_px));
    }

    /// Decodes the next animation frame, looping back to the first at EOF.
    ///
    /// Request at most one frame ahead; the worker doesn't cache the whole animation.
    /// Does nothing for still images.
    pub fn advance(&self) {
        let _ = self.commands.send(Request::Advance);
    }
}

fn decode(
    path: &Path,
    mut target: Size,
    requests: &Receiver<Request>,
    events: &Sender<ImageEvent>,
) -> Option<()> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let byte_len = reader.get_ref().metadata().ok()?.len();
    let mut head = Vec::new();
    (&mut reader).take(4096).read_to_end(&mut head).ok()?;
    let format = detect::format(path, &head)?;
    reader.rewind().ok()?;
    let (mut source, kind, (width, height)) = match format {
        Format::Svg => load_svg(reader)?,
        Format::Raster(format, _) => load_raster(reader, format)?,
        Format::Video | Format::Audio => return None,
    };
    let info = ImageInfo {
        width,
        height,
        kind,
        byte_len,
    };
    loop {
        let (picture, delay) = source.render(target)?;
        if events
            .send(ImageEvent::Ready {
                info,
                frames: vec![(picture, delay)],
            })
            .is_err()
        {
            break;
        }
        loop {
            let Ok(request) = requests.recv() else {
                return Some(());
            };
            match request {
                Request::Resize(size) => target = size,
                Request::Advance => {
                    let Source::Animation(animation) = &mut source else {
                        continue;
                    };
                    animation.advance(path)?;
                }
            }
            break;
        }
    }
    Some(())
}

enum Source {
    Raster(Picture),
    Animation(Animation),
    Svg(Box<usvg::Tree>),
}

impl Source {
    fn render(&self, target: Size) -> Option<(Picture, FrameDelay)> {
        Some(match self {
            Self::Raster(original) => (scale(original, target)?, Duration::ZERO),
            Self::Animation(animation) => (scale(&animation.current, target)?, animation.delay),
            Self::Svg(tree) => (render_svg(tree, target)?, Duration::ZERO),
        })
    }
}

struct Animation {
    format: ImageFormat,
    frames: Frames<'static>,
    current: Picture,
    delay: FrameDelay,
}

impl Animation {
    fn advance(&mut self, path: &Path) -> Option<()> {
        let next = match self.frames.next() {
            Some(frame) => frame,
            None => {
                let reader = BufReader::new(File::open(path).ok()?);
                self.frames = animation_frames(reader, self.format)?;
                self.frames.next()?
            }
        };
        (self.current, self.delay) = unpack_frame(next.ok()?)?;
        Some(())
    }
}

fn unpack_frame(frame: image::Frame) -> Option<(Picture, FrameDelay)> {
    let (num, den) = frame.delay().numer_denom_ms();
    let delay = Duration::from_secs_f64(f64::from(num) / f64::from(den) / 1000.0);
    Some((
        cap_original(frame.into_buffer())?,
        delay.max(MIN_FRAME_DELAY),
    ))
}

fn animation_frames(reader: BufReader<File>, format: ImageFormat) -> Option<Frames<'static>> {
    Some(match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(reader).ok()?;
            dimensions_ok(&decoder)?;
            decoder.set_limits(limits()).ok()?;
            decoder.into_frames()
        }
        ImageFormat::Png => {
            let decoder = PngDecoder::with_limits(reader, limits()).ok()?;
            dimensions_ok(&decoder)?;
            decoder.apng().ok()?.into_frames()
        }
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(reader).ok()?;
            dimensions_ok(&decoder)?;
            decoder.into_frames()
        }
        _ => return None,
    })
}

fn load_raster(
    mut reader: BufReader<File>,
    format: ImageFormat,
) -> Option<(Source, MediaKind, Size)> {
    let animated = match format {
        ImageFormat::Gif => {
            let animated = detect::gif_animation(&mut reader);
            reader.rewind().ok()?;
            animated
        }
        ImageFormat::Png => {
            let decoder = PngDecoder::with_limits(&mut reader, limits()).ok()?;
            // image's APNG iterator currently accepts only 8-bit channels.
            decoder.is_apng().ok()?
                && decoder.color_type().bits_per_pixel()
                    <= 8 * u16::from(decoder.color_type().channel_count())
        }
        ImageFormat::WebP => WebPDecoder::new(&mut reader).ok()?.has_animation(),
        _ => false,
    };
    reader.rewind().ok()?;
    if animated {
        let mut frames = animation_frames(reader, format)?;
        let frame = frames.next()?.ok()?;
        let size = frame.buffer().dimensions();
        let (current, delay) = unpack_frame(frame)?;
        return Some((
            Source::Animation(Animation {
                format,
                frames,
                current,
                delay,
            }),
            MediaKind::Animation,
            size,
        ));
    }

    let mut reader = ImageReader::with_format(reader, format);
    reader.limits(limits());
    let mut decoder = reader.into_decoder().ok()?;
    dimensions_ok(&decoder)?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orientation) = orientation {
        img.apply_orientation(orientation);
    }
    let rgba = img.into_rgba8();
    let size = rgba.dimensions();
    Some((Source::Raster(cap_original(rgba)?), MediaKind::Image, size))
}

fn dimensions_ok(decoder: &impl ImageDecoder) -> Option<()> {
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    (pixels != 0 && pixels <= MAX_DECODE_PIXELS && decoder.total_bytes() <= MAX_DECODE_BYTES)
        .then_some(())
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits
}

fn cap_original(rgba: image::RgbaImage) -> Option<Picture> {
    let size @ (width, height) = rgba.dimensions();
    let bytes = rgba.into_raw();
    if u64::from(width) * u64::from(height) <= u64::from(MAX_PIXELS) {
        return Some(Picture {
            width,
            height,
            rgba: bytes.into(),
        });
    }
    resize_rgba(&bytes, size, pixels::fit(size, size))
}

/// Decode the embedded cover of an audio track. Call on a worker.
pub fn cover(bytes: &[u8], target: (u32, u32)) -> Option<Picture> {
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let rgba = reader.decode().ok()?.into_rgba8();
    let size = rgba.dimensions();
    resize_rgba(rgba.as_raw(), size, pixels::fit(size, target))
}

/// Crop the visible part of a zoomed frame. Call on a worker.
pub fn crop(picture: Picture, target: (u32, u32), zoom: f64, pan: (f64, f64)) -> Option<Picture> {
    let width = (f64::from(picture.width) / zoom).round().max(1.0) as u32;
    let height = (f64::from(picture.height) / zoom).round().max(1.0) as u32;
    let x = (f64::from(picture.width - width) * pan.0).round() as usize;
    let y = (f64::from(picture.height - height) * pan.1).round() as usize;
    let stride = picture.width as usize * 4;
    let mut bytes = Vec::with_capacity(width as usize * height as usize * 4);
    for row in picture
        .rgba
        .chunks_exact(stride)
        .skip(y)
        .take(height as usize)
    {
        bytes.extend_from_slice(row.get(x * 4..(x + width as usize) * 4)?);
    }
    resize_rgba(
        &bytes,
        (width, height),
        pixels::fit((width, height), target),
    )
}

fn scale(original: &Picture, target: Size) -> Option<Picture> {
    let size = (original.width, original.height);
    let target = pixels::fit(size, target);
    if size == target {
        return Some(original.clone());
    }
    resize_rgba(&original.rgba, size, target)
}

fn resize_rgba(bytes: &[u8], size: Size, (width, height): Size) -> Option<Picture> {
    let src = ImageRef::new(size.0, size.1, bytes, PixelType::U8x4).ok()?;
    let mut dst = Image::new(width, height, PixelType::U8x4);
    Resizer::new().resize(&src, &mut dst, None).ok()?;
    Some(Picture {
        width,
        height,
        rgba: dst.into_vec().into(),
    })
}

fn load_svg(reader: BufReader<File>) -> Option<(Source, MediaKind, Size)> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_SVG_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_SVG_BYTES {
        return None;
    }

    let mut options = usvg::Options::default();
    // File previews must not open paths referenced by untrusted SVGs. Embedded
    // data URLs still go through usvg's default data resolver.
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_data(&bytes, &options).ok()?;
    let size = tree.size().to_int_size();
    Some((
        Source::Svg(Box::new(tree)),
        MediaKind::Vector,
        (size.width(), size.height()),
    ))
}

fn render_svg(tree: &usvg::Tree, target: Size) -> Option<Picture> {
    let size = tree.size();
    let rounded = size.to_int_size();
    let (width, height) = pixels::fit((rounded.width(), rounded.height()), target);
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    let transform = tiny_skia::Transform::from_scale(
        width as f32 / size.width(),
        height as f32 / size.height(),
    );
    resvg::render(tree, transform, &mut pixmap.as_mut());
    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        let alpha = u32::from(px[3]);
        if (1..255).contains(&alpha) {
            for channel in &mut px[..3] {
                *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Some(Picture {
        width,
        height,
        rgba: rgba.into(),
    })
}
