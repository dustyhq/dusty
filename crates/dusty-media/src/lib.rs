//! Decoding for Dusty's media viewer: still images, animations (GIF, APNG, animated WebP),
//! SVG, video through an installed `ffmpeg`, and audio with sound output.
//!
//! Decoder handles send finished frames (`Picture`) and errors from worker threads. The
//! standalone video probe and still extraction helpers must also be called off the editor thread.

pub mod clock;
mod detect;
mod image;
mod pixels;
pub mod video;

pub use detect::detect;
pub use image::{ImageEvent, ImageInfo, ImageJob, cover, crop};

mod audio;

pub use audio::{
    AudioError, AudioInfo, AudioOutput, AudioPlayer, CoverArt, PcmCallback, PcmFeed, Sink,
    WAVEFORM_BUCKETS,
};
pub use clock::Clock;

use std::sync::Arc;
use std::time::Duration;

/// One decoded frame, already scaled to the size it will be drawn at: tightly packed RGBA
/// rows, `width * height * 4` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

/// What kind of media a file holds, decided from its first bytes (not its name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Animation,
    Vector,
    Video,
    Audio,
}

/// How long to show a frame of an animation.
pub type FrameDelay = Duration;
