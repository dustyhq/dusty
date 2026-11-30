use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use crate::ui::graphics::{EncodedPicture, GraphicsSupport, ImageId, Picture, Placement, Rect};
use crate::ui::render::media::{self, MediaPane};
use dusty_media::video::{ProbeJob, VideoError, VideoEvent, VideoOutput, VideoPlayer};
use dusty_media::{
    AudioError, AudioInfo, AudioOutput, AudioPlayer, CoverArt, ImageEvent, ImageJob, MediaKind,
};

pub(super) const LOADING: &str = "Loading…";
const DELAY: Duration = Duration::from_millis(300);
const WORK_POLL: Duration = Duration::from_millis(16);
const AUDIO_POLL: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Toggle,
    Zoom(f64),
    Fit,
    Move(i8, i8),
    Pan(i8),
    Jump(u8),
    Mute,
    Loop,
}

#[derive(Clone, Copy, PartialEq)]
pub(in crate::app) enum Surface {
    Tab,
    Preview,
    Restored,
}

enum Decoder {
    Image(ImageJob, Receiver<ImageEvent>),
    Probe(ProbeJob),
    Video(VideoPlayer, Option<Arc<AudioPlayer>>),
    Audio(
        Option<Arc<AudioPlayer>>,
        Receiver<Result<AudioInfo, AudioError>>,
    ),
    Done,
}

#[derive(Clone, Copy, PartialEq)]
struct Target {
    px: (u32, u32),
    support: GraphicsSupport,
    zoom: f64,
    pan: (f64, f64),
}

enum Source {
    Frame(dusty_media::Picture),
    Cover(CoverArt),
}

struct Work {
    source: Source,
    target: Target,
    id: ImageId,
    generation: u64,
}

type Prepared = (Target, Option<Arc<Placement>>, Option<String>);

pub(in crate::app) struct MediaView {
    pub path: PathBuf,
    kind: MediaKind,
    surface: Surface,
    decoder: Decoder,
    cancel: Arc<AtomicBool>,
    publisher: SyncSender<Work>,
    prepared: Receiver<Prepared>,
    pub pane: MediaPane,
    id: ImageId,
    generation: u64,
    target: Target,
    drawn_target: Option<Target>,
    requested_px: (u32, u32),
    raw: Option<dusty_media::Picture>,
    cover: Option<CoverArt>,
    pending: Option<Instant>,
    decoding: bool,
    encoding: bool,
    dimensions: Option<(u32, u32)>,
    byte_len: u64,
    duration: Duration,
    delay: Duration,
    next: Option<Instant>,
    pub playing: bool,
    audio_started: bool,
    muted: bool,
    looping: bool,
    volume: u8,
    failed: Option<&'static str>,
    pub zoom: f64,
    pan: (f64, f64),
    #[cfg(test)]
    hold_resize: bool,
}

impl MediaView {
    pub fn open(
        path: PathBuf,
        kind: MediaKind,
        surface: Surface,
        support: GraphicsSupport,
        size: (u16, u16),
        now: Instant,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let target = Target {
            px: target_px(support, size, 0, false),
            support,
            zoom: 1.0,
            pan: (0.5, 0.5),
        };
        let decoder = match kind {
            MediaKind::Video => Decoder::Probe(ProbeJob::open(path.clone())),
            MediaKind::Audio if surface == Surface::Preview => {
                Decoder::Audio(None, AudioPlayer::inspect_until(&path, cancel.clone()))
            }
            MediaKind::Audio => {
                let (player, events) = AudioPlayer::open(&path);
                Decoder::Audio(Some(Arc::new(player)), events)
            }
            _ => {
                let (job, events) = ImageJob::open(path.clone(), target.px);
                Decoder::Image(job, events)
            }
        };
        let (publisher, requests) = mpsc::sync_channel::<Work>(1);
        let (send, prepared) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(work) = requests.recv() {
                let target = work.target;
                let (picture, error) = prepare(work);
                if send.send((target, picture, error)).is_err() {
                    break;
                }
            }
        });
        Self {
            path,
            kind,
            surface,
            decoder,
            cancel,
            publisher,
            prepared,
            pane: MediaPane {
                support,
                ..MediaPane::default()
            },
            id: media::image_id(),
            generation: 0,
            target,
            drawn_target: None,
            requested_px: target.px,
            raw: None,
            cover: None,
            pending: Some(now),
            decoding: true,
            encoding: false,
            dimensions: None,
            byte_len: 0,
            duration: Duration::ZERO,
            delay: Duration::ZERO,
            next: None,
            playing: kind == MediaKind::Animation && surface != Surface::Restored,
            audio_started: false,
            muted: false,
            looping: false,
            volume: 100,
            #[cfg(test)]
            hold_resize: false,
            failed: None,
            zoom: 1.0,
            pan: (0.5, 0.5),
        }
    }

    pub fn ready(&self) -> bool {
        self.pane.picture.is_some()
            || self.failed.is_some()
            || (self.pane.waveform.is_some() && self.cover.is_none())
    }

    fn is_av(&self) -> bool {
        matches!(self.kind, MediaKind::Audio | MediaKind::Video)
    }

    fn audio(&self) -> Option<&AudioPlayer> {
        match &self.decoder {
            Decoder::Audio(audio, _) | Decoder::Video(_, audio) => audio.as_deref(),
            _ => None,
        }
    }

    fn position(&self) -> Duration {
        match &self.decoder {
            Decoder::Video(player, _) => player.position(),
            _ => self.audio().map_or(Duration::ZERO, AudioPlayer::position),
        }
    }

    pub fn action(&mut self, action: Action, now: Instant) {
        if self.failed.is_some() {
            return;
        }
        match action {
            Action::Toggle => match &mut self.decoder {
                Decoder::Image(..) if self.kind == MediaKind::Animation => {
                    self.playing = !self.playing;
                    self.next = self.playing.then_some(now);
                }
                Decoder::Audio(Some(audio), _) => {
                    self.playing = !self.playing;
                    self.audio_started = false;
                    if self.playing {
                        audio.play();
                    } else {
                        audio.pause();
                    }
                }
                Decoder::Video(video, audio) => {
                    self.playing = !self.playing;
                    if self.playing {
                        if let Some(audio) = audio {
                            let position = video.position();
                            audio.seek(if position >= self.duration {
                                Duration::ZERO
                            } else {
                                position
                            });
                            audio.play();
                        }
                        video.play();
                    } else {
                        video.pause();
                        if let Some(audio) = audio {
                            audio.pause();
                        }
                    }
                }
                _ => {}
            },
            Action::Fit if self.is_av() => self.seek(Duration::ZERO, now),
            Action::Fit if !self.is_av() => {
                self.zoom = 1.0;
                self.pan = (0.5, 0.5);
            }
            Action::Jump(percent) if self.is_av() && !self.duration.is_zero() => {
                self.seek(self.duration.mul_f64(f64::from(percent) / 100.0), now);
            }
            Action::Zoom(scale) if !self.is_av() => {
                self.zoom = (self.zoom * scale).clamp(1.0, 8.0);
                if self.zoom == 1.0 {
                    self.pan = (0.5, 0.5);
                }
            }
            Action::Move(x, y) if self.is_av() => {
                if x != 0 {
                    let position = self.position();
                    let step = Duration::from_secs(5);
                    self.seek(
                        if x > 0 {
                            position.saturating_add(step)
                        } else {
                            position.saturating_sub(step)
                        },
                        now,
                    );
                } else {
                    self.volume = (i16::from(self.volume) - i16::from(y) * 10).clamp(0, 100) as u8;
                    if let Some(audio) = self.audio() {
                        audio.set_volume(f32::from(self.volume) / 100.0);
                    }
                }
            }
            Action::Pan(y) if self.zoom > 1.0 => {
                self.pan.1 = (self.pan.1 + f64::from(y) * 0.125).clamp(0.0, 1.0);
            }
            Action::Move(x, y) if self.zoom > 1.0 => {
                self.pan.0 = (self.pan.0 + f64::from(x) * 0.125).clamp(0.0, 1.0);
                self.pan.1 = (self.pan.1 + f64::from(y) * 0.125).clamp(0.0, 1.0);
            }
            Action::Mute if self.is_av() => {
                self.muted = !self.muted;
                if let Some(audio) = self.audio() {
                    audio.set_muted(self.muted);
                }
            }
            Action::Loop if self.is_av() => {
                self.looping = !self.looping;
                if let Decoder::Audio(Some(audio), _) = &self.decoder {
                    audio.set_looping(self.looping);
                }
            }
            _ => {}
        }
    }

    fn seek(&mut self, position: Duration, now: Instant) {
        let position = if self.duration.is_zero() {
            position
        } else {
            position.min(self.duration.saturating_sub(Duration::from_millis(20)))
        };
        if let Some(audio) = self.audio() {
            audio.seek(position);
        }
        if let Decoder::Video(video, _) = &mut self.decoder {
            video.seek(position);
            self.decoding = true;
            self.pending = Some(now);
        }
    }

    pub fn tick(
        &mut self,
        now: Instant,
        support: GraphicsSupport,
        size: (u16, u16),
    ) -> Option<String> {
        let mut error = None;
        let px = target_px(
            support,
            size,
            self.pane.details.len(),
            self.pane.waveform.is_some(),
        );
        let target = Target {
            px,
            support,
            zoom: self.zoom,
            pan: self.pan,
        };
        if self.target != target {
            self.target = target;
            if self.kind != MediaKind::Audio || self.cover.is_some() {
                self.pending.get_or_insert(now);
            }
        }
        if let Decoder::Probe(probe) = &self.decoder
            && let Some(info) = probe.try_recv()
        {
            let result = info.and_then(|info| {
                self.dimensions = Some((info.width, info.height));
                self.duration = info.duration.unwrap_or_default();
                let (audio, output) = if self.surface != Surface::Preview && info.has_audio {
                    // Unknown duration must not stop an external PCM clock at t=0.
                    let (audio, feed) = AudioPlayer::pcm(info.duration.unwrap_or(Duration::MAX));
                    let audio = Arc::new(audio);
                    (
                        Some(audio.clone()),
                        VideoOutput {
                            clock: Some(audio),
                            pcm: Some(feed.into_callback()),
                        },
                    )
                } else {
                    (None, VideoOutput::default())
                };
                let mut player = VideoPlayer::new(self.path.clone(), info, target.px, output)?;
                self.requested_px = target.px;
                player.set_frame_rate_cap(support.max_fps());
                player.seek(if self.surface == Surface::Preview {
                    self.duration / 10
                } else {
                    Duration::ZERO
                });
                Ok(Decoder::Video(player, audio))
            });
            match result {
                Ok(decoder) => self.decoder = decoder,
                Err(failure) => error = Some(self.video_failure(failure)),
            }
        }
        if let Decoder::Image(_, events) = &self.decoder {
            match events.try_recv() {
                Ok(ImageEvent::Ready { info, mut frames }) => {
                    self.dimensions = Some((info.width, info.height));
                    self.byte_len = info.byte_len;
                    if info.kind == MediaKind::Animation && self.kind != info.kind {
                        self.playing = self.surface != Surface::Restored;
                    }
                    self.kind = info.kind;
                    if let Some((picture, delay)) = frames.pop() {
                        self.raw = Some(picture);
                        self.drawn_target = None;
                        self.delay = delay;
                    }
                    self.decoding = false;
                }
                Ok(ImageEvent::Failed(failure)) => error = Some(self.fail(failure)),
                Err(TryRecvError::Disconnected) => {
                    error = Some(self.fail("image worker stopped".into()))
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Decoder::Video(player, audio) = &mut self.decoder {
            match player.try_recv() {
                Some(VideoEvent::Frame(frame)) => {
                    self.raw = Some(frame.picture);
                    self.drawn_target = None;
                    self.decoding = false;
                }
                Some(VideoEvent::Ended) => {
                    if self.looping {
                        if let Some(audio) = audio {
                            audio.seek(Duration::ZERO);
                            audio.play();
                        }
                        player.play();
                    } else {
                        if let Some(audio) = audio {
                            audio.pause();
                        }
                        self.playing = false;
                    }
                }
                Some(VideoEvent::Failed(failure)) => error = Some(self.video_failure(failure)),
                None => {}
            }
        }
        if let Decoder::Audio(_, events) = &self.decoder {
            match events.try_recv() {
                Ok(Ok(info)) => {
                    self.accept_audio(info);
                    self.decoding = false;
                }
                Ok(Err(failure)) => error = Some(self.fail(failure.to_string())),
                Err(TryRecvError::Disconnected) if self.decoding => {
                    error = Some(self.fail("audio worker stopped".into()));
                }
                _ => {}
            }
        }
        if self.playing
            && matches!(self.decoder, Decoder::Audio(..))
            && let Some(audio) = self.audio()
        {
            if let Some(failure) = audio.error() {
                error = Some(self.fail(failure.to_string()));
            } else if audio.is_playing() {
                self.audio_started = true;
            } else if self.audio_started {
                self.playing = false;
            }
        }

        if let Ok((encoded_target, picture, failure)) = self.prepared.try_recv() {
            self.encoding = false;
            error = error.or(failure);
            if let Some(picture) = picture {
                self.pane.picture = Some(picture);
                self.pane.support = encoded_target.support;
                self.next = Some(now + self.delay.max(frame_interval(support)));
            } else if self.pane.picture.is_none() && self.kind == MediaKind::Audio {
                self.cover = None;
            }
        }

        if self.failed.is_none() {
            self.resize_or_advance(now);
            if !self.encoding && self.drawn_target != Some(target) {
                // Do not replace an old picture with intermediate-size pixels.
                let source = if self.requested_px == px || self.kind == MediaKind::Audio {
                    self.raw
                        .take()
                        .map(Source::Frame)
                        .or_else(|| self.cover.clone().map(Source::Cover))
                } else {
                    None
                };
                if let Some(source) = source {
                    self.generation += 1;
                    // Retain an Arc to the last raw frame for changes that only affect pan or encoding.
                    if let Source::Frame(picture) = &source {
                        self.raw = Some(picture.clone());
                    }
                    self.encoding = self
                        .publisher
                        .try_send(Work {
                            source,
                            target,
                            id: self.id,
                            generation: self.generation,
                        })
                        .is_ok();
                    self.drawn_target = Some(target);
                }
            }
        }
        if !self.decoding
            && !self.encoding
            && (self.drawn_target == Some(target) || self.kind == MediaKind::Audio)
        {
            self.pending = None;
        }
        self.project(now);
        error
    }

    fn resize_or_advance(&mut self, now: Instant) {
        #[cfg(test)]
        if self.hold_resize {
            return;
        }
        let size_changed = self.requested_px != self.target.px;
        match &mut self.decoder {
            Decoder::Image(job, _) if !self.decoding => {
                if size_changed {
                    job.resize(self.target.px);
                    self.requested_px = self.target.px;
                    self.decoding = true;
                    self.raw = None;
                } else if self.playing
                    && !self.encoding
                    && self.drawn_target == Some(self.target)
                    && self.next.is_some_and(|next| now >= next)
                {
                    job.advance();
                    self.decoding = true;
                    self.next = None;
                }
            }
            Decoder::Video(video, audio) if size_changed => {
                if let Some(audio) = audio {
                    audio.seek(video.position());
                }
                video.resize(self.target.px);
                self.requested_px = self.target.px;
                self.decoding = true;
                self.raw = None;
            }
            _ => {}
        }
    }

    fn accept_audio(&mut self, info: AudioInfo) {
        self.duration = info.duration;
        self.pane.details = [info.title, info.artist, info.album]
            .into_iter()
            .flatten()
            .map(|line| crate::ui::geometry::sanitize_file_name(&line).into_owned())
            .collect();
        self.pane.waveform = Some(
            info.waveform
                .into_iter()
                .map(|peak| (peak.clamp(0.0, 1.0) * 100.0) as u8)
                .collect(),
        );
        self.cover = info.cover;
    }

    fn video_failure(&mut self, failure: VideoError) -> String {
        let detail = self.fail(format!("{failure:?}"));
        if failure == VideoError::NoFfmpeg {
            self.failed = Some("Install ffmpeg to play videos");
        }
        detail
    }

    fn fail(&mut self, error: String) -> String {
        self.decoder = Decoder::Done;
        self.playing = false;
        self.pending = None;
        self.failed = Some("Couldn't open this file");
        error
    }

    fn project(&mut self, now: Instant) {
        let name = self
            .path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy();
        let name = crate::ui::geometry::sanitize_file_name(&name).into_owned();
        let position = self.position();
        self.pane.progress = if self.duration.is_zero() {
            0
        } else {
            (position.div_duration_f64(self.duration).clamp(0.0, 1.0) * 100.0) as u8
        };
        let sound_missing = self
            .audio()
            .is_some_and(|audio| audio.output() == AudioOutput::None);
        // A playing tab's seek bar is drawn by the renderer, which knows the row's width.
        self.pane.transport =
            (self.is_av() && self.failed.is_none() && self.surface != Surface::Preview)
                .then(|| format!("vol {}%", if self.muted { 0 } else { self.volume }));
        self.pane.info = if self.is_av() && self.failed.is_none() {
            if self.surface == Surface::Preview {
                time(self.duration)
            } else {
                format!(
                    "{} {} / {}",
                    // The button shows what pressing it does: pause while playing.
                    if self.playing { "⏸" } else { "▶" },
                    time(position),
                    time(self.duration),
                )
            }
        } else if let Some((w, h)) = self.dimensions
            && !self.is_av()
        {
            format!(
                "{name} · {w}×{h} · {} · {}",
                format_name(&self.path),
                file_size(self.byte_len)
            )
        } else if self.byte_len > 0 {
            format!("{name} · {}", file_size(self.byte_len))
        } else {
            name
        };
        self.pane.hint = self
            .failed
            .or(sound_missing.then_some("No sound output found"))
            .or(self
                .pending
                .filter(|start| now.saturating_duration_since(*start) >= DELAY)
                .map(|_| LOADING));
    }

    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let working = self.failed.is_none() && (self.decoding || self.encoding);
        if working {
            return Some(WORK_POLL);
        }
        if !self.playing {
            return None;
        }
        Some(match self.kind {
            MediaKind::Video => frame_interval(self.target.support),
            MediaKind::Audio => AUDIO_POLL,
            _ => self
                .next
                .map_or(WORK_POLL, |next| next.saturating_duration_since(now)),
        })
    }

    #[cfg(test)]
    pub(super) fn hold_resize(&mut self) {
        self.hold_resize = true;
    }

    #[cfg(test)]
    pub(super) fn use_fake_audio(&mut self) {
        let (audio, _) = AudioPlayer::with_sink(Duration::from_secs(1), || None);
        let (_, events) = mpsc::channel();
        self.decoder = Decoder::Audio(Some(Arc::new(audio)), events);
        self.decoding = false;
    }

    pub fn set_byte_len(&mut self, bytes: u64) {
        self.byte_len = bytes;
    }
}

impl Drop for MediaView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn frame_interval(support: GraphicsSupport) -> Duration {
    Duration::from_secs(1) / support.max_fps()
}

fn target_px(
    support: GraphicsSupport,
    size: (u16, u16),
    details: usize,
    waveform: bool,
) -> (u32, u32) {
    let area = media::picture_area(
        Rect {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        },
        details,
        waveform,
    );
    (
        u32::from(area.width.max(1)) * u32::from(support.cell_px.0),
        u32::from(area.height.max(1)) * u32::from(support.cell_px.1),
    )
}

fn prepare(work: Work) -> (Option<Arc<Placement>>, Option<String>) {
    let Work {
        source,
        target,
        id,
        generation,
    } = work;
    let picture = match source {
        Source::Frame(frame) if target.zoom > 1.0 => {
            dusty_media::crop(frame, target.px, target.zoom, target.pan)
        }
        Source::Frame(frame) => Some(frame),
        Source::Cover(cover) => dusty_media::cover(&cover.encoded, target.px),
    };
    let Some(picture) = picture else {
        return (None, Some("could not prepare picture".into()));
    };
    let picture = Arc::new(Picture {
        width: picture.width,
        height: picture.height,
        rgba: picture.rgba,
    });
    let (cw, ch) = target.support.cell_px;
    let cells = Rect {
        x: 0,
        y: 0,
        width: (f64::from(picture.width) / f64::from(cw)).round().max(1.0) as u16,
        height: (f64::from(picture.height) / f64::from(ch)).round().max(1.0) as u16,
    };
    let (encoded, error) = match EncodedPicture::prepare(&picture, target.support) {
        Ok(encoded) => (encoded.map(Arc::new), None),
        Err(error) => (None, Some(error.to_string())),
    };
    (
        Some(Arc::new(Placement {
            id,
            cells,
            picture,
            generation,
            encoded,
        })),
        error,
    )
}

fn time(time: Duration) -> String {
    let seconds = time.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn file_size(bytes: u64) -> String {
    match bytes {
        0..1000 => format!("{bytes} B"),
        1000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1000.0),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
        _ => format!("{:.1} GB", bytes as f64 / 1_000_000_000.0),
    }
}

fn format_name(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png" | "apng") => "PNG",
        Some("jpg" | "jpeg") => "JPEG",
        Some("gif") => "GIF",
        Some("webp") => "WebP",
        Some("bmp") => "BMP",
        Some("ico") => "ICO",
        Some("tif" | "tiff") => "TIFF",
        Some("tga") => "TGA",
        Some("qoi") => "QOI",
        Some("pnm" | "ppm" | "pgm" | "pbm" | "pam") => "PNM",
        Some("svg") => "SVG",
        _ => "Image",
    }
}
