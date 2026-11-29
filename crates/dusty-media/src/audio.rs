mod decode;
mod output;
mod pcm;
mod player;
mod resample;

pub use pcm::{PcmCallback, PcmFeed};
pub use player::AudioPlayer;

use std::io;
use std::sync::Arc;
use std::time::Duration;

/// The number of peak values in a complete track's waveform.
pub const WAVEFORM_BUCKETS: usize = 2_000;

/// Tags, artwork, duration and waveform of a single playable stream.
#[derive(Clone, Debug, Default)]
pub struct AudioInfo {
    /// The track name, if tagged.
    pub title: Option<String>,
    /// The performing artist, if tagged.
    pub artist: Option<String>,
    /// The album name, if tagged.
    pub album: Option<String>,
    /// The decoded track length.
    pub duration: Duration,
    /// The embedded picture, if present.
    pub cover: Option<CoverArt>,
    /// Peak amplitudes between zero and one, in order from the start to the end.
    pub waveform: Vec<f32>,
}

/// Embedded artwork in its original encoding, ready for the image decoder.
#[derive(Clone, Debug)]
pub struct CoverArt {
    /// The media type provided by the tag reader.
    pub media_type: String,
    /// The encoded image.
    pub encoded: Arc<[u8]>,
}

/// A media file could not be opened or played.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AudioError {
    /// The file was inaccessible.
    #[error("Could not open this audio file")]
    Open,
    /// No playable audio could be read.
    #[error("Could not read this audio file")]
    Decode,
}

/// Sound availability for the current player.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioOutput {
    /// No playback attempt has been made yet.
    #[default]
    Pending,
    /// A sound output is in use.
    Available,
    /// Playback is silent; the time bar still runs.
    None,
}

/// An output for interleaved 48 kHz stereo s16 PCM, owned exclusively by the playback worker.
///
/// Dropping the sink must stop playback and discard buffered samples. The player creates a
/// fresh sink when it plays or seeks.
pub trait Sink {
    /// Accept some or all of the samples, returning a count of complete stereo frames
    /// (not individual samples). Return zero or WouldBlock when temporarily full.
    ///
    /// # Errors
    ///
    /// A permanent error causes playback to carry on without this output.
    fn write(&mut self, samples: &[i16]) -> io::Result<usize>;

    /// How much submitted audio still has to play.
    fn delay(&self) -> Duration;
}

fn frame_time(frames: u64) -> Duration {
    let rate = u64::from(resample::RATE);
    Duration::new(
        frames / rate,
        ((frames % rate) * 1_000_000_000 / rate) as u32,
    )
}
