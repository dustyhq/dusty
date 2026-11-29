use std::f64::consts::TAU;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dusty_media::{AudioOutput, AudioPlayer, Clock, Sink, WAVEFORM_BUCKETS};

const TIMEOUT: Duration = Duration::from_secs(5);

fn sine_wav(path: &Path) {
    const RATE: u32 = 24_000;
    const FRAMES: u32 = RATE / 2;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + FRAMES * 2).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16_u32.to_le_bytes());
    data.extend(1_u16.to_le_bytes()); // PCM
    data.extend(1_u16.to_le_bytes()); // mono
    data.extend(RATE.to_le_bytes());
    data.extend((RATE * 2).to_le_bytes());
    data.extend(2_u16.to_le_bytes());
    data.extend(16_u16.to_le_bytes());
    data.extend(b"data");
    data.extend((FRAMES * 2).to_le_bytes());
    for n in 0..FRAMES {
        // 3 kHz, with separate quiet and loud halves to test bucket ordering.
        let angle = TAU * f64::from(n % 8) / 8.0;
        let amplitude = if n < FRAMES / 2 { 8192.0 } else { 24576.0 };
        data.extend(((angle.sin() * amplitude).round() as i16).to_le_bytes());
    }
    fs::write(path, data).expect("write generated WAV");
}

#[test]
fn wav_waveform_preserves_peaks_and_duration() {
    let dir = tempfile::tempdir().expect("create temp directory");
    let path = dir.path().join("sine.wav");
    sine_wav(&path);
    let info = AudioPlayer::inspect(path)
        .recv_timeout(TIMEOUT)
        .expect("WAV scan completed")
        .expect("WAV decoded");
    assert_eq!(info.duration, Duration::from_millis(500));
    assert_eq!(info.waveform.len(), WAVEFORM_BUCKETS);
    assert_eq!(info.waveform[111], 0.25);
    assert_eq!(info.waveform[1_111], 0.75);
    assert!(info.cover.is_none());
}

#[test]
fn flac_recovers_tags_and_the_same_peaks_as_wav() {
    let dir = tempfile::tempdir().expect("create temp directory");
    let wav = dir.path().join("sine.wav");
    let flac = dir.path().join("sine.flac");
    sine_wav(&wav);
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-i"])
        .arg(wav)
        .args([
            "-c:a",
            "flac",
            "-metadata",
            "title=Test track",
            "-metadata",
            "artist=Test artist",
            "-metadata",
            "album=Test album",
        ])
        .arg(&flac)
        .stdin(Stdio::null())
        .status();
    match status {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!("Skipping FLAC generation: no encoder on PATH");
            return;
        }
        status => assert!(status.expect("start FLAC encoder").success()),
    }
    let info = AudioPlayer::inspect(flac)
        .recv_timeout(TIMEOUT)
        .expect("FLAC scan completed")
        .expect("FLAC decoded");
    assert_eq!(info.duration, Duration::from_millis(500));
    assert_eq!(info.waveform[111], 0.25);
    assert_eq!(info.waveform[1_111], 0.75);
    assert_eq!(info.title.as_deref(), Some("Test track"));
    assert_eq!(info.artist.as_deref(), Some("Test artist"));
    assert_eq!(info.album.as_deref(), Some("Test album"));
}

#[derive(Default)]
struct Recorded {
    streams: usize,
    stopped: usize,
    samples: Vec<i16>,
}

struct Recording(Arc<Mutex<Recorded>>);

impl Sink for Recording {
    fn write(&mut self, samples: &[i16]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("recording lock")
            .samples
            .extend(samples);
        Ok(samples.len() / 2)
    }

    fn delay(&self) -> Duration {
        Duration::from_millis(5)
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.0.lock().expect("recording lock").stopped += 1;
    }
}

fn until(condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < TIMEOUT,
            "playback worker did not reach the expected state"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn fake_sink_observes_gain_mute_stop_and_seek() {
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let capture = Arc::clone(&recorded);
    let (player, feed) = AudioPlayer::with_sink(Duration::from_secs(2), move || {
        capture.lock().expect("recording lock").streams += 1;
        Some(Box::new(Recording(Arc::clone(&capture))))
    });

    player.set_volume(0.25);
    player.play();
    feed.write(&[8000, -12_000].repeat(480));
    until(|| player.position() == Duration::from_millis(5));
    assert_eq!(
        recorded.lock().expect("recording lock").samples,
        [2000, -3000].repeat(480)
    );

    player.set_muted(true);
    // The command and the next buffer can race if the worker was already handling PCM.
    // Restart the sink to acknowledge that the new gain is installed.
    player.seek(Duration::from_millis(350));
    until(|| player.position() == Duration::from_millis(350));
    assert_eq!(recorded.lock().expect("recording lock").streams, 2);
    feed.write(&[8000, -12_000].repeat(480));
    until(|| player.position() == Duration::from_millis(355));
    assert_eq!(
        &recorded.lock().expect("recording lock").samples[960..],
        &[0; 960]
    );

    player.pause();
    until(|| !player.is_playing());
    feed.write(&[8000, -12_000].repeat(480));
    assert_eq!(recorded.lock().expect("recording lock").stopped, 2);
    assert_eq!(Clock::now(&player), Duration::from_millis(355));
    assert_eq!(recorded.lock().expect("recording lock").samples.len(), 1920);
    player.seek(Duration::from_millis(700));
    until(|| player.position() == Duration::from_millis(700));
    assert!(!player.is_playing());

    player.set_muted(false);
    player.play();
    feed.write(&[8000, -12_000].repeat(480));
    until(|| player.position() == Duration::from_millis(705));
    assert_eq!(
        &recorded.lock().expect("recording lock").samples[1920..],
        [2000, -3000].repeat(480)
    );
}

#[test]
fn no_sink_still_advances_the_clock_without_pcm() {
    let length = Duration::from_millis(50);
    let (player, _) = AudioPlayer::with_sink(length, || None);
    assert_eq!(player.position(), Duration::ZERO);
    assert!(!player.is_playing());
    player.play();
    until(|| player.position() == length && !player.is_playing());
    assert_eq!(player.output(), AudioOutput::None);
}
