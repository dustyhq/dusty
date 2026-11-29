use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::decode::{self, Decode};
use super::{AudioError, AudioInfo, AudioOutput, PcmFeed, Sink, frame_time, output};
use crate::Clock;

const TICK: Duration = Duration::from_millis(5);
const CHUNK: usize = 960; // 10 ms of interleaved stereo samples.

/// A paused audio file or video sound track, with nonblocking playback controls.
#[derive(Debug)]
pub struct AudioPlayer {
    commands: Sender<Command>,
    status: Arc<Mutex<Status>>,
    cancelled: Arc<AtomicBool>,
    feed: Option<PcmFeed>,
}

type InfoReceiver = Receiver<Result<AudioInfo, AudioError>>;

#[derive(Debug, Default)]
struct Status {
    duration: Option<Duration>,
    position: Duration,
    playing: bool,
    output: AudioOutput,
    error: Option<AudioError>,
}

enum Command {
    Play,
    Pause,
    Seek(Duration),
    Volume(f32),
    Mute(bool),
    Loop(bool),
}

enum Source {
    File(PathBuf),
    Feed(PcmFeed),
}

impl AudioPlayer {
    /// Start reading tags and waveform in the background and return a paused player.
    ///
    /// The receiver reports when the complete waveform is ready; playback does not wait for it.
    pub fn open(path: impl AsRef<Path>) -> (Self, InfoReceiver) {
        let path = path.as_ref().to_owned();
        let player = Self::start(Source::File(path.clone()), None, output::open);
        let status = Arc::clone(&player.status);
        let cancelled = Arc::clone(&player.cancelled);
        let info = inspect(
            path,
            move |duration| {
                if !duration.is_zero() {
                    status.lock().expect("audio status lock poisoned").duration = Some(duration);
                }
            },
            move || cancelled.load(Ordering::Relaxed),
        );
        (player, info)
    }

    /// Read the tags and waveform without creating a player or opening sound output.
    pub fn inspect(path: impl AsRef<Path>) -> InfoReceiver {
        inspect(path.as_ref().to_owned(), |_| {}, || false)
    }

    /// Inspect without opening sound output, with cancellation owned by the caller.
    pub fn inspect_until(path: &Path, cancelled: Arc<AtomicBool>) -> InfoReceiver {
        inspect(
            path.to_owned(),
            |_| {},
            move || cancelled.load(Ordering::Relaxed),
        )
    }

    /// Make a paused player and a feed for an external PCM decoder.
    ///
    /// Call play before starting the producer. Stop the old producer before seeking
    /// or pausing; the player discards pending samples on those commands.
    pub fn pcm(duration: Duration) -> (Self, PcmFeed) {
        Self::with_sink(duration, output::open)
    }

    /// Make a PCM player with an alternate sink factory, e.g. for tests or recording.
    ///
    /// The factory runs on the playback worker and returns a new sink for each play or seek.
    /// Returning no sink keeps playback timing active.
    pub fn with_sink(
        duration: Duration,
        factory: impl FnMut() -> Option<Box<dyn Sink>> + Send + 'static,
    ) -> (Self, PcmFeed) {
        let feed = PcmFeed::default();
        let player = Self::start(Source::Feed(feed.clone()), Some(duration), factory);
        (player, feed)
    }

    fn start(
        source: Source,
        duration: Option<Duration>,
        factory: impl FnMut() -> Option<Box<dyn Sink>> + Send + 'static,
    ) -> Self {
        let (commands, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status {
            duration,
            ..Status::default()
        }));
        let worker_status = Arc::clone(&status);
        let feed = match &source {
            Source::Feed(feed) => Some(feed.clone()),
            Source::File(_) => None,
        };
        thread::spawn(move || Worker::new(source, worker_status).run(rx, factory));
        Self {
            commands,
            status,
            cancelled: Arc::new(AtomicBool::new(false)),
            feed,
        }
    }

    /// Start or resume at the current position.
    pub fn play(&self) {
        if let Some(feed) = &self.feed {
            feed.activate();
        }
        let _ = self.commands.send(Command::Play);
    }

    /// Stop output and retain the audible position.
    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
        if let Some(feed) = &self.feed {
            feed.reset(false);
        }
    }

    /// Move the position and replace any queued output.
    pub fn seek(&self, position: Duration) {
        if let Some(feed) = &self.feed {
            feed.flush();
        }
        let _ = self.commands.send(Command::Seek(position));
    }

    /// Set a linear gain between zero and one, clamping values outside that range.
    pub fn set_volume(&self, volume: f32) {
        let volume = if volume.is_nan() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        let _ = self.commands.send(Command::Volume(volume));
    }

    /// Change mute without losing the volume setting.
    pub fn set_muted(&self, muted: bool) {
        let _ = self.commands.send(Command::Mute(muted));
    }

    /// Restart at the beginning after the last sample when looping is enabled.
    pub fn set_looping(&self, looping: bool) {
        let _ = self.commands.send(Command::Loop(looping));
    }

    /// The latest audible position, after subtracting queued output.
    pub fn position(&self) -> Duration {
        self.status
            .lock()
            .expect("audio status lock poisoned")
            .position
    }

    /// The length of the stream, or zero while an unknown duration is being read.
    pub fn duration(&self) -> Duration {
        self.status
            .lock()
            .expect("audio status lock poisoned")
            .duration
            .unwrap_or_default()
    }

    /// Whether the worker is advancing playback.
    pub fn is_playing(&self) -> bool {
        self.status
            .lock()
            .expect("audio status lock poisoned")
            .playing
    }

    /// Whether a sound output was found.
    pub fn output(&self) -> AudioOutput {
        self.status
            .lock()
            .expect("audio status lock poisoned")
            .output
    }

    /// A failure encountered during playback, if any. Metadata errors are reported separately.
    pub fn error(&self) -> Option<AudioError> {
        self.status
            .lock()
            .expect("audio status lock poisoned")
            .error
    }
}

impl Clock for AudioPlayer {
    fn now(&self) -> Duration {
        self.position()
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(feed) = &self.feed {
            feed.reset(false);
        }
    }
}

fn inspect(
    path: PathBuf,
    duration: impl FnMut(Duration) + Send + 'static,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> InfoReceiver {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(decode::scan(&path, duration, cancelled));
    });
    rx
}

struct Worker {
    source: Source,
    status: Arc<Mutex<Status>>,
    running: Option<Running>,
    position: Duration,
    volume: f32,
    muted: bool,
    looping: bool,
    at_end: bool,
}

struct Running {
    sink: Option<Box<dyn Sink>>,
    decode: Option<Decode>,
    pending: Vec<i16>,
    offset: usize,
    base: Duration,
    started: Instant,
    written: u64,
    eof: bool,
}

enum Step {
    More,
    Wait,
    End,
}

impl Worker {
    fn new(source: Source, status: Arc<Mutex<Status>>) -> Self {
        Self {
            source,
            status,
            running: None,
            position: Duration::ZERO,
            volume: 1.0,
            muted: false,
            looping: false,
            at_end: false,
        }
    }

    fn run(mut self, rx: Receiver<Command>, mut factory: impl FnMut() -> Option<Box<dyn Sink>>) {
        loop {
            if self.running.is_none() {
                let Ok(command) = rx.recv() else { break };
                self.command(command, &mut factory);
                continue;
            }
            match rx.try_recv() {
                Ok(command) => {
                    self.command(command, &mut factory);
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match self.tick() {
                Ok(Step::More) => continue,
                Ok(Step::End) => {
                    self.running = None;
                    if self.looping && !self.position.is_zero() {
                        self.position = Duration::ZERO;
                        if let Source::Feed(feed) = &self.source {
                            feed.flush();
                        }
                        self.resume(&mut factory);
                    } else {
                        self.at_end = true;
                        if let Source::Feed(feed) = &self.source {
                            feed.reset(false);
                        }
                        self.publish();
                    }
                }
                Err(error) => self.fail(error),
                Ok(Step::Wait) => match rx.recv_timeout(TICK) {
                    Ok(command) => self.command(command, &mut factory),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                },
            }
        }
    }

    fn command(&mut self, command: Command, factory: &mut impl FnMut() -> Option<Box<dyn Sink>>) {
        match command {
            Command::Play if self.running.is_none() => {
                if self.at_end {
                    self.position = Duration::ZERO;
                }
                self.resume(factory);
            }
            Command::Play => {}
            Command::Pause => {
                self.refresh_position();
                self.running = None;
                self.publish();
            }
            Command::Seek(position) => {
                let playing = self.running.take().is_some();
                let duration = self
                    .status
                    .lock()
                    .expect("audio status lock poisoned")
                    .duration;
                self.position = duration.map_or(position, |end| position.min(end));
                self.at_end = duration == Some(self.position);
                if playing && !self.at_end {
                    self.resume(factory);
                } else {
                    self.publish();
                }
            }
            Command::Volume(volume) => self.volume = volume,
            Command::Mute(muted) => self.muted = muted,
            Command::Loop(looping) => self.looping = looping,
        }
    }

    fn resume(&mut self, factory: &mut impl FnMut() -> Option<Box<dyn Sink>>) {
        let decode = match &self.source {
            Source::File(path) => match Decode::at(path, self.position) {
                Ok(decode) => Some(decode),
                Err(error) => {
                    self.fail(error);
                    return;
                }
            },
            Source::Feed(_) => None,
        };
        let sink = factory();
        let mut status = self.status.lock().expect("audio status lock poisoned");
        status.output = if sink.is_some() {
            AudioOutput::Available
        } else {
            AudioOutput::None
        };
        status.error = None;
        self.running = Some(Running {
            sink,
            decode,
            pending: Vec::new(),
            offset: 0,
            base: self.position,
            started: Instant::now(),
            written: 0,
            eof: false,
        });
        self.at_end = false;
        status.position = self.position;
        status.playing = true;
    }

    fn fail(&mut self, error: AudioError) {
        self.running = None;
        self.status
            .lock()
            .expect("audio status lock poisoned")
            .error = Some(error);
        self.publish();
    }

    fn refresh_position(&mut self) {
        if let Some(run) = &self.running {
            let position = if let Some(sink) = &run.sink {
                frame_time(run.written).saturating_sub(sink.delay())
            } else if run.decode.is_some() {
                run.started.elapsed().min(frame_time(run.written))
            } else {
                run.started.elapsed()
            };
            let end = self
                .status
                .lock()
                .expect("audio status lock poisoned")
                .duration;
            let position = run.base.saturating_add(position);
            self.position = self
                .position
                .max(end.map_or(position, |end| position.min(end)));
        }
    }

    fn publish(&self) {
        let mut status = self.status.lock().expect("audio status lock poisoned");
        status.position = self.position;
        status.playing = self.running.is_some();
    }

    fn tick(&mut self) -> Result<Step, AudioError> {
        self.refresh_position();
        self.publish();
        let Some(run) = &mut self.running else {
            return Ok(Step::End);
        };
        let end = self
            .status
            .lock()
            .expect("audio status lock poisoned")
            .duration;
        if run.decode.is_none() && end.is_some_and(|end| self.position >= end) {
            return Ok(Step::End);
        }
        if run.offset == run.pending.len() {
            run.pending.clear();
            run.offset = 0;
            if !run.eof {
                if let Some(decode) = &mut run.decode {
                    run.eof = !decode.pcm(&mut run.pending)?;
                } else if let Source::Feed(feed) = &self.source {
                    feed.take(&mut run.pending, CHUNK);
                }
            }
            if run.pending.is_empty() {
                let drained = run.sink.as_ref().map_or_else(
                    || run.started.elapsed() >= frame_time(run.written),
                    |sink| sink.delay().is_zero(),
                );
                return Ok(if run.eof && drained {
                    Step::End
                } else if run.eof || run.decode.is_none() {
                    Step::Wait
                } else {
                    Step::More
                });
            }
        }

        let count = (run.pending.len() - run.offset).min(CHUNK);
        let frames = if let Some(sink) = &mut run.sink {
            let gain = if self.muted { 0.0 } else { self.volume };
            let mut scaled = [0; CHUNK];
            for (sample, output) in run.pending[run.offset..][..count].iter().zip(&mut scaled) {
                *output = (f32::from(*sample) * gain).round() as i16;
            }
            match sink.write(&scaled[..count]) {
                Ok(frames) => frames.min(count / 2),
                Err(err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    0
                }
                Err(_) => {
                    run.sink = None;
                    run.started = Instant::now()
                        .checked_sub(self.position.saturating_sub(run.base))
                        .unwrap_or_else(Instant::now);
                    self.status
                        .lock()
                        .expect("audio status lock poisoned")
                        .output = AudioOutput::None;
                    0
                }
            }
        } else if frame_time(run.written) <= run.started.elapsed() {
            count / 2
        } else {
            0
        };
        run.offset += frames * 2;
        run.written += frames as u64;
        Ok(if frames == 0 { Step::Wait } else { Step::More })
    }
}
