//! FFmpeg-backed video probing, still extraction, and timed playback.

#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use thiserror::Error;

use crate::Picture;
use crate::clock::{Clock, WallClock};
use crate::pixels::{self, Size};

const FRAME_RATE_CAP: f64 = 30.0;
const PCM_RATE: u32 = 48_000;
const PCM_CHANNELS: u32 = 2;
const PCM_CHUNK_BYTES: u64 = 3_840; // 20 ms of stereo s16le.
const AUDIO_LEAD: Duration = Duration::from_millis(150);
const CLOCK_POLL: Duration = Duration::from_millis(5);
const PROCESS_POLL: Duration = Duration::from_millis(20);

/// Details read from the first video stream and the container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoInfo {
    /// Playback length, if the container reports it.
    pub duration: Option<Duration>,
    /// Display width before scaling.
    pub width: u32,
    /// Display height before scaling.
    pub height: u32,
    /// Average frames per second before applying a playback cap.
    pub frame_rate: f64,
    /// Whether an audio stream was found.
    pub has_audio: bool,
}

/// A display-safe failure from probing or decoding a video.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum VideoError {
    /// One of the two FFmpeg programs is missing.
    #[error("Install ffmpeg to play videos")]
    NoFfmpeg,
    /// The file could not be opened or playback stopped unexpectedly.
    #[error("Couldn't open this video")]
    Decode,
}

/// Probes a local video. Call from a worker, not the editor thread.
///
/// # Errors
/// Returns [VideoError::NoFfmpeg] if the probe tool is missing, or a decode
/// error if the file has no readable video stream.
pub fn probe(path: &Path) -> Result<VideoInfo, VideoError> {
    probe_until(path, || false)
}

/// A probe owned by a tab or preview. Dropping it stops the child on the worker.
#[derive(Debug)]
pub struct ProbeJob {
    cancel: Sender<()>,
    result: Receiver<Result<VideoInfo, VideoError>>,
}

impl ProbeJob {
    pub fn open(path: PathBuf) -> Self {
        let (cancel, cancelled) = mpsc::channel();
        let (send, result) = mpsc::channel();
        thread::spawn(move || {
            let info = probe_until(&path, || {
                !matches!(cancelled.try_recv(), Err(TryRecvError::Empty))
            });
            let _ = send.send(info);
        });
        Self { cancel, result }
    }

    pub fn try_recv(&self) -> Option<Result<VideoInfo, VideoError>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Disconnected) => Some(Err(VideoError::Decode)),
            Err(TryRecvError::Empty) => None,
        }
    }
}

impl Drop for ProbeJob {
    fn drop(&mut self) {
        let _ = self.cancel.send(());
    }
}

fn probe_until(path: &Path, cancelled: impl Fn() -> bool) -> Result<VideoInfo, VideoError> {
    let path = local_path(path)?;
    let mut child = Process(Command::new("ffprobe")
        .args([
            "-v", "error", "-of", "json", "-show_entries",
            "format=duration:stream=codec_type,width,height,duration,avg_frame_rate,r_frame_rate:stream_side_data=rotation:stream_tags=rotate",
            "-i",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(program_error)?);
    let stdout = child.0.stdout.take().ok_or(VideoError::Decode)?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(1024 * 1024).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    });
    loop {
        if cancelled() {
            return Err(VideoError::Decode);
        }
        if process_status(&mut child)?.is_some() {
            break;
        }
        thread::sleep(PROCESS_POLL);
    }
    reader
        .join()
        .ok()
        .flatten()
        .as_deref()
        .and_then(parse_probe)
        .ok_or(VideoError::Decode)
}

/// Extracts one display-sized frame at the start. Call from a worker.
///
/// # Errors
/// Returns a display-safe error if probing or decoding fails.
pub fn first_frame(path: &Path, target_px: (u32, u32)) -> Result<Picture, VideoError> {
    frame_at(path, target_px, Duration::ZERO)
}

/// Extracts one display-sized frame at a given time. Call from a worker.
///
/// # Errors
/// Returns a display-safe error if probing fails or there is no frame at that time.
pub fn frame_at(
    path: &Path,
    target_px: (u32, u32),
    position: Duration,
) -> Result<Picture, VideoError> {
    let info = probe(path)?;
    let path = local_path(path)?;
    let size = pixels::fit((info.width, info.height), target_px);
    let (mut child, mut stdout) = spawn_video(&path, size, position, None)?;
    let frame = read_picture(&mut stdout, size).map_err(|_| VideoError::Decode)?;
    // Reap normally so truncated output and an unsuccessful exit cannot look ready.
    let status = child.0.wait().map_err(|_| VideoError::Decode)?;
    if !status.success() {
        return Err(VideoError::Decode);
    }
    frame.ok_or(VideoError::Decode)
}

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
    format: Option<Container>,
}

#[derive(Deserialize)]
struct Stream {
    codec_type: String,
    width: Option<u32>,
    height: Option<u32>,
    duration: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    #[serde(default)]
    side_data_list: Vec<SideData>,
    tags: Option<Tags>,
}

#[derive(Deserialize)]
struct SideData {
    rotation: Option<i32>,
}

#[derive(Deserialize)]
struct Tags {
    rotate: Option<String>,
}

#[derive(Deserialize)]
struct Container {
    duration: Option<String>,
}

fn parse_probe(json: &[u8]) -> Option<VideoInfo> {
    let result: Probe = serde_json::from_slice(json).ok()?;
    let video = result.streams.iter().find(|s| s.codec_type == "video")?;
    let (mut width, mut height) = (video.width?, video.height?);
    if width == 0 || height == 0 {
        return None;
    }
    let rotation = video
        .side_data_list
        .iter()
        .find_map(|s| s.rotation)
        .or_else(|| video.tags.as_ref()?.rotate.as_deref()?.parse().ok());
    if rotation.is_some_and(|r| r.rem_euclid(180) == 90) {
        std::mem::swap(&mut width, &mut height);
    }

    let duration = |s: &str| Duration::try_from_secs_f64(s.parse().ok()?).ok();
    let frame_rate = video
        .avg_frame_rate
        .as_deref()
        .and_then(rate)
        .or_else(|| video.r_frame_rate.as_deref().and_then(rate))
        .unwrap_or(FRAME_RATE_CAP);

    Some(VideoInfo {
        duration: result
            .format
            .as_ref()
            .and_then(|c| c.duration.as_deref())
            .and_then(duration)
            .or_else(|| video.duration.as_deref().and_then(duration)),
        width,
        height,
        frame_rate,
        has_audio: result.streams.iter().any(|s| s.codec_type == "audio"),
    })
}

fn rate(text: &str) -> Option<f64> {
    let (num, den) = text.split_once('/')?;
    let fps = num.parse::<f64>().ok()? / den.parse::<f64>().ok()?;
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

/// Receives interleaved 48 kHz stereo signed samples in playback order.
pub type PcmOutput = Box<dyn FnMut(&[i16]) + Send>;

/// Optional audio integration for video.
#[derive(Default)]
pub struct VideoOutput {
    /// An audio playhead in absolute media time. Reset it on seek alongside
    /// [VideoPlayer::seek]. Without it, video follows a monotonic wall clock.
    pub clock: Option<Arc<dyn Clock>>,
    /// Runs off the editor thread. Return promptly so a restart can send the
    /// new samples; use the sink's own controls to flush old buffered audio.
    pub pcm: Option<PcmOutput>,
}

impl std::fmt::Debug for VideoOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoOutput")
            .field("has_clock", &self.clock.is_some())
            .field("has_pcm", &self.pcm.is_some())
            .finish()
    }
}

/// The timestamp and pixels of a video frame ready to display.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    /// Absolute media position on the playback timeline.
    pub position: Duration,
    /// The display-sized pixels.
    pub picture: Picture,
}

/// Nonblocking results for the current playback or still request.
#[derive(Debug)]
pub enum VideoEvent {
    /// Draw this frame.
    Frame(VideoFrame),
    /// Playback reached the end.
    Ended,
    /// Playback or still extraction failed.
    Failed(VideoError),
}

/// Owns a video request and its subprocesses without blocking the caller.
///
/// Provide the info from [probe]. A new player is paused; use [Self::seek] to
/// request a still, or [Self::play] to begin playback. Poll with [Self::try_recv].
#[derive(Debug)]
pub struct VideoPlayer {
    commands: Sender<Request>,
    clock: Option<ArcClock>,
    offset: Duration,
    target: Size,
    duration: Option<Duration>,
    cap: f64,
    current: Option<Current>,
    #[cfg(all(test, target_os = "linux"))]
    spawned: Receiver<u32>,
}

#[derive(Clone)]
struct ArcClock(Arc<dyn Clock>);

impl std::fmt::Debug for ArcClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("external clock")
    }
}

#[derive(Debug)]
struct Current {
    timeline: Option<Arc<Timeline>>,
    frames: Receiver<TimedFrame>,
    completion: Receiver<Result<(), VideoError>>,
}

struct TimedFrame {
    frame: VideoFrame,
    until: Option<Duration>,
}

impl std::fmt::Debug for TimedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimedFrame")
            .field("position", &self.frame.position)
            .finish()
    }
}

impl VideoPlayer {
    /// Creates a paused player. Construction does not probe or start FFmpeg.
    ///
    /// # Errors
    /// Returns a decode error if the supervisor thread cannot be started.
    pub fn new(
        path: impl Into<PathBuf>,
        info: VideoInfo,
        target_px: (u32, u32),
        output: VideoOutput,
    ) -> Result<Self, VideoError> {
        let path = path.into();
        let (commands, requests) = mpsc::channel();
        let clock = output.clock.map(ArcClock);
        let pcm = output
            .pcm
            .filter(|_| info.has_audio)
            .map(|pcm| Arc::new(Mutex::new(pcm)));
        #[cfg(all(test, target_os = "linux"))]
        let (pids, spawned) = mpsc::channel();
        thread::Builder::new()
            .name("video supervisor".into())
            .spawn(move || {
                supervise(
                    &path,
                    info,
                    &requests,
                    pcm.as_ref(),
                    #[cfg(all(test, target_os = "linux"))]
                    &pids,
                );
            })
            .map_err(|_| VideoError::Decode)?;
        Ok(Self {
            commands,
            clock,
            offset: Duration::ZERO,
            target: target_px,
            duration: info.duration,
            cap: FRAME_RATE_CAP,
            current: None,
            #[cfg(all(test, target_os = "linux"))]
            spawned,
        })
    }

    /// Starts (or resumes) playback from the current position.
    pub fn play(&mut self) {
        if self.is_playing() {
            return;
        }
        if self
            .duration
            .is_some_and(|duration| self.offset >= duration)
        {
            self.offset = Duration::ZERO;
        }
        self.start(Mode::Play(self.cap));
    }

    /// Stops both processes and keeps the last picture and playback position.
    pub fn pause(&mut self) {
        if self.is_playing() {
            self.offset = self.position();
            self.current = None;
            let _ = self.commands.send(Request::Stop);
        }
    }

    /// Changes the current position, preserving the play/pause state.
    pub fn seek(&mut self, position: Duration) {
        self.offset = self
            .duration
            .map_or(position, |length| position.min(length));
        self.restart();
    }

    /// Changes the target bounds, preserving the current playback position.
    pub fn resize(&mut self, target_px: (u32, u32)) {
        if self.target != target_px {
            self.offset = self.position();
            self.target = target_px;
            self.restart();
        }
    }

    /// Limits video delivery to the terminal's frame rate, at most 30 fps.
    pub fn set_frame_rate_cap(&mut self, frames_per_second: u32) {
        let cap = f64::from(frames_per_second).clamp(1.0, FRAME_RATE_CAP);
        if cap != self.cap {
            self.cap = cap;
            if self.is_playing() {
                self.offset = self.position();
                self.start(Mode::Play(cap));
            }
        }
    }

    /// Reports whether playback is active (rather than decoding a still).
    pub fn is_playing(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|run| run.timeline.is_some())
    }

    /// Reports the current playback position.
    pub fn position(&self) -> Duration {
        let position = self
            .current
            .as_ref()
            .and_then(|r| r.timeline.as_ref())
            .map_or(self.offset, |clock| clock.now());
        self.duration
            .map_or(position, |length| position.min(length))
    }

    /// Returns the next frame or completion notice, without waiting for I/O.
    pub fn try_recv(&mut self) -> Option<VideoEvent> {
        let current = self.current.as_ref()?;
        if let Ok(ready) = current.frames.try_recv()
            && ready.until.is_none_or(|until| self.position() < until)
        {
            return Some(VideoEvent::Frame(ready.frame));
        }
        match current.completion.try_recv() {
            Ok(Ok(())) if self.is_playing() => {
                self.offset = self.duration.unwrap_or_else(|| self.position());
                self.current = None;
                Some(VideoEvent::Ended)
            }
            Ok(Err(err)) => {
                self.offset = self.position();
                self.current = None;
                Some(VideoEvent::Failed(err))
            }
            Ok(Ok(())) => {
                self.current = None;
                None
            }
            Err(_) => None,
        }
    }

    fn restart(&mut self) {
        let mode = if self.is_playing() {
            Mode::Play(self.cap)
        } else {
            Mode::Still
        };
        self.start(mode);
    }

    fn start(&mut self, mode: Mode) {
        let timeline = match mode {
            Mode::Still => None,
            Mode::Play(_) => Some(Arc::new(Timeline::new(self.offset, self.clock.clone()))),
        };
        let (frames, picture_rx) = mpsc::sync_channel(1);
        let (completion, completion_rx) = mpsc::channel();
        let run = Run {
            position: self.offset,
            target: self.target,
            mode,
            timeline: timeline.clone(),
            frames,
            completion,
        };
        let _ = self.commands.send(Request::Run(run));
        self.current = Some(Current {
            timeline,
            frames: picture_rx,
            completion: completion_rx,
        });
    }
}

// Dropping the sole command sender wakes the supervisor and destroys Running,
// even when one of its decoder threads is blocked in a read or in the PCM sink.
enum Request {
    Stop,
    Run(Run),
}

#[derive(Clone, Copy)]
enum Mode {
    Still,
    Play(f64),
}

struct Run {
    position: Duration,
    target: Size,
    mode: Mode,
    timeline: Option<Arc<Timeline>>,
    frames: SyncSender<TimedFrame>,
    completion: Sender<Result<(), VideoError>>,
}

#[derive(Debug)]
struct Timeline {
    start: Duration,
    wall: WallClock,
    external: Option<ArcClock>,
    audio_end: Mutex<Option<(Duration, Instant)>>,
}

impl Timeline {
    fn new(start: Duration, external: Option<ArcClock>) -> Self {
        let wall = WallClock::new();
        wall.seek(start);
        Self {
            start,
            wall,
            external,
            audio_end: Mutex::new(None),
        }
    }
}

impl Clock for Timeline {
    fn now(&self) -> Duration {
        let Some(external) = &self.external else {
            return self.wall.now();
        };
        let drained = *self.audio_end.lock().expect("audio clock lock poisoned");
        let time = external.0.now().max(self.start);
        drained.map_or(time, |(end, instant)| {
            time.max(end.saturating_add(instant.elapsed()))
        })
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Running {
    cancelled: Arc<AtomicBool>,
    video: Process,
    audio: Option<Process>,
    reader: Option<JoinHandle<io::Result<()>>>,
    sound: Option<JoinHandle<()>>,
    completion: Sender<Result<(), VideoError>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        // Process drops kill and reap both children. Do not join a PCM
        // callback here: the owner of the sink controls its backpressure.
        if let Some(audio) = &mut self.audio {
            let _ = audio.0.kill();
        }
    }
}

impl Running {
    fn poll(&mut self) -> Option<Result<(), VideoError>> {
        let video_done = match process_status(&mut self.video) {
            Ok(status) => status.is_some(),
            Err(err) => return Some(Err(err)),
        };
        if let Some(audio) = &mut self.audio
            && let Err(err) = process_status(audio)
        {
            return Some(Err(err));
        }
        if self.reader.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(reader) = self.reader.take()
            && !reader.join().is_ok_and(|result| result.is_ok())
        {
            return Some(Err(VideoError::Decode));
        }
        (video_done
            && self.reader.is_none()
            && self.sound.as_ref().is_none_or(JoinHandle::is_finished))
        .then_some(Ok(()))
    }
}

type SharedPcm = Arc<Mutex<PcmOutput>>;

fn supervise(
    path: &Path,
    info: VideoInfo,
    requests: &Receiver<Request>,
    pcm: Option<&SharedPcm>,
    #[cfg(all(test, target_os = "linux"))] pids: &Sender<u32>,
) {
    let mut running: Option<Running> = None;
    loop {
        let command = if running.is_some() {
            match requests.recv_timeout(PROCESS_POLL) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            let Ok(command) = requests.recv() else { return };
            Some(command)
        };
        if let Some(mut command) = command {
            drop(running.take());
            // Panes can resize repeatedly within one process startup. Skip
            // obsolete requests rather than launching FFmpeg for each one.
            loop {
                match requests.try_recv() {
                    Ok(next) => command = next,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if let Request::Run(run) = command {
                let completion = run.completion.clone();
                match launch(path, info, run, pcm) {
                    Ok(process) => {
                        #[cfg(all(test, target_os = "linux"))]
                        let _ = pids.send(process.video.0.id());
                        running = Some(process);
                    }
                    Err(err) => {
                        let _ = completion.send(Err(err));
                    }
                }
            }
        } else if let Some(process) = &mut running
            && let Some(result) = process.poll()
        {
            let completion = process.completion.clone();
            drop(running.take());
            let _ = completion.send(result);
        }
    }
}

fn process_status(process: &mut Process) -> Result<Option<ExitStatus>, VideoError> {
    let status = process.0.try_wait().map_err(|_| VideoError::Decode)?;
    if status.is_some_and(|status| !status.success()) {
        Err(VideoError::Decode)
    } else {
        Ok(status)
    }
}

fn launch(
    path: &Path,
    info: VideoInfo,
    run: Run,
    pcm: Option<&SharedPcm>,
) -> Result<Running, VideoError> {
    let path = local_path(path)?;
    let size = pixels::fit((info.width, info.height), run.target);
    let fps = match run.mode {
        Mode::Still => None,
        Mode::Play(cap) => Some(if info.frame_rate.is_finite() {
            info.frame_rate.clamp(0.01, cap)
        } else {
            cap
        }),
    };
    let (video, stdout) = spawn_video(&path, size, run.position, fps)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&cancelled);
    let completion = run.completion.clone();
    let timeline = run.timeline.clone();
    let position = run.position;
    let reader = thread::Builder::new()
        .name("video frames".into())
        .spawn(move || read_frames(stdout, size, fps, &run, &stop))
        .map_err(|_| VideoError::Decode)?;
    let mut running = Running {
        cancelled,
        video,
        audio: None,
        reader: Some(reader),
        sound: None,
        completion,
    };
    if let (Some(timeline), Some(pcm)) = (timeline, pcm) {
        let (process, pipe) = spawn_audio(&path, position)?;
        running.audio = Some(process);
        let pcm = Arc::clone(pcm);
        let stop = Arc::clone(&running.cancelled);
        running.sound = Some(
            thread::Builder::new()
                .name("video sound".into())
                .spawn(move || {
                    read_audio(pipe, &timeline, &pcm, &stop);
                })
                .map_err(|_| VideoError::Decode)?,
        );
    }
    Ok(running)
}

fn read_frames(
    mut reader: ChildStdout,
    size: Size,
    fps: Option<f64>,
    run: &Run,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    let (Some(clock), Some(fps)) = (run.timeline.as_deref(), fps) else {
        let picture = read_picture(&mut reader, size)?.ok_or(io::ErrorKind::UnexpectedEof)?;
        let frame = VideoFrame {
            position: run.position,
            picture,
        };
        let _ = run.frames.try_send(TimedFrame { frame, until: None });
        return Ok(());
    };
    let mut next_time = run.position;
    for seq in 0..u64::MAX {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(picture) = read_picture(&mut reader, size)? else {
            wait_until(clock, next_time, cancelled);
            return Ok(());
        };
        clock.wall.resume();
        let position = next_time;
        next_time = run
            .position
            .saturating_add(Duration::from_secs_f64((seq + 1) as f64 / fps));
        if !wait_until(clock, position, cancelled) {
            break;
        }
        if clock.now() < next_time {
            let frame = VideoFrame { position, picture };
            let _ = run.frames.try_send(TimedFrame {
                frame,
                until: Some(next_time),
            });
        }
    }
    Ok(())
}

fn read_picture(reader: &mut impl Read, (width, height): Size) -> io::Result<Option<Picture>> {
    let mut bytes = vec![0; width as usize * height as usize * 4];
    if reader.read(&mut bytes[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut bytes[1..])?;
    Ok(Some(Picture {
        width,
        height,
        rgba: bytes.into(),
    }))
}

fn read_audio(pipe: ChildStdout, clock: &Timeline, pcm: &SharedPcm, cancelled: &AtomicBool) {
    let mut reader = BufReader::new(pipe);
    let mut bytes = Vec::with_capacity(PCM_CHUNK_BYTES as usize);
    let mut samples = Vec::with_capacity(PCM_CHUNK_BYTES as usize / 2);
    let mut frames = 0_u64;
    loop {
        let sent = clock
            .start
            .saturating_add(Duration::from_secs_f64(frames as f64 / f64::from(PCM_RATE)));
        if !wait_until(clock, sent.saturating_sub(AUDIO_LEAD), cancelled) {
            break;
        }
        bytes.clear();
        match (&mut reader).take(PCM_CHUNK_BYTES).read_to_end(&mut bytes) {
            Ok(n) if n > 0 => {}
            _ => break,
        }
        samples.clear();
        samples.extend(
            bytes
                .chunks_exact(2)
                .map(|s| i16::from_le_bytes([s[0], s[1]])),
        );
        frames += samples.len() as u64 / u64::from(PCM_CHANNELS);
        let mut pcm = pcm.lock().expect("video sound sink lock poisoned");
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        pcm(&samples);
    }
    let now = clock.now();
    *clock.audio_end.lock().expect("audio clock lock poisoned") = Some((now, Instant::now()));
    let end = clock
        .start
        .saturating_add(Duration::from_secs_f64(frames as f64 / f64::from(PCM_RATE)));
    wait_until(clock, end, cancelled);
}

fn wait_until(clock: &dyn Clock, position: Duration, cancelled: &AtomicBool) -> bool {
    while !cancelled.load(Ordering::Relaxed) {
        let wait = position.saturating_sub(clock.now());
        if wait.is_zero() {
            return true;
        }
        thread::sleep(wait.min(CLOCK_POLL));
    }
    false
}

fn spawn_video(
    path: &Path,
    (width, height): Size,
    position: Duration,
    fps: Option<f64>,
) -> Result<(Process, ChildStdout), VideoError> {
    let mut command = ffmpeg(path, position);
    let mut filter = format!("scale={width}:{height}:flags=bilinear");
    if let Some(fps) = fps {
        use std::fmt::Write;
        let _ = write!(filter, ",fps={fps}");
    } else {
        command.args(["-frames:v", "1"]);
    }
    command.args([
        "-map",
        "0:v:0",
        "-vf",
        &filter,
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "pipe:1",
    ]);
    spawn_pipe(&mut command)
}

fn spawn_audio(path: &Path, position: Duration) -> Result<(Process, ChildStdout), VideoError> {
    spawn_pipe(ffmpeg(path, position).args([
        "-map",
        "0:a:0",
        "-f",
        "s16le",
        "-ac",
        &PCM_CHANNELS.to_string(),
        "-ar",
        &PCM_RATE.to_string(),
        "pipe:1",
    ]))
}

fn ffmpeg(path: &Path, position: Duration) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-filter_threads",
            "1",
            "-threads",
            "1",
            "-ss",
        ])
        .arg(format!("{:.6}", position.as_secs_f64()))
        .arg("-i")
        .arg(path);
    command
}

fn spawn_pipe(command: &mut Command) -> Result<(Process, ChildStdout), VideoError> {
    let mut child = Process(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(program_error)?,
    );
    let pipe = child.0.stdout.take().ok_or(VideoError::Decode)?;
    Ok((child, pipe))
}

fn local_path(path: &Path) -> Result<PathBuf, VideoError> {
    // Passing an ordinary absolute path prevents FFmpeg interpreting a
    // relative filename starting with a protocol name or a dash as an input.
    let path = std::path::absolute(path).map_err(|_| VideoError::Decode)?;
    if fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
        Ok(path)
    } else {
        Err(VideoError::Decode)
    }
}

fn program_error(err: io::Error) -> VideoError {
    if err.kind() == io::ErrorKind::NotFound {
        VideoError::NoFfmpeg
    } else {
        VideoError::Decode
    }
}
