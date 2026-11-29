use std::sync::atomic::AtomicUsize;

use super::*;

fn clip(sound: bool) -> Option<(tempfile::TempDir, PathBuf)> {
    for tool in ["ffmpeg", "ffprobe"] {
        if !Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("skipping video test: {tool} is not available on PATH");
            return None;
        }
    }

    let dir = tempfile::tempdir().expect("create video test directory");
    let path = dir.path().join("test.mp4");
    let mut command = Command::new("ffmpeg");
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=64x48:rate=10",
    ]);
    if sound {
        command.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-c:a",
            "aac",
            "-b:a",
            "16k",
        ]);
    }
    let output = command
        .args(["-t", "1", "-threads:v", "1", "-c:v", "mpeg4", "-q:v", "10"])
        .arg(&path)
        .output()
        .expect("run the FFmpeg fixture generator");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some((dir, path))
}

fn next_frame(player: &mut VideoPlayer) -> VideoFrame {
    let start = Instant::now();
    loop {
        match player.try_recv() {
            Some(VideoEvent::Frame(frame)) => return frame,
            Some(other) => panic!("expected a video frame, got {other:?}"),
            None => {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "video frame did not arrive"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

#[test]
fn parses_probe_output_with_rotated_video_and_audio() {
    let json = br#"{"streams":[
        {"codec_type":"audio","duration":"2.000000"},
        {"codec_type":"video","width":64,"height":48,"avg_frame_rate":"0/0",
         "r_frame_rate":"30000/1001","side_data_list":[{"rotation":-90}]}
        ],"format":{"duration":"2.123000"}}"#;
    let info = parse_probe(json).expect("parse valid probe JSON");
    assert_eq!((info.width, info.height), (48, 64));
    assert_eq!(info.duration, Some(Duration::from_millis(2123)));
    assert!((info.frame_rate - 29.97).abs() < 0.001);
    assert!(info.has_audio);
    assert_eq!(
        program_error(io::ErrorKind::NotFound.into()),
        VideoError::NoFfmpeg
    );
}

#[test]
fn probes_and_decodes_a_still() {
    let Some((_dir, path)) = clip(false) else {
        return;
    };
    let info = probe(&path).expect("probe the generated MP4");
    assert_eq!((info.width, info.height), (64, 48));
    assert_eq!(info.duration, Some(Duration::from_secs(1)));
    assert!((info.frame_rate - 10.0).abs() < f64::EPSILON);
    assert!(!info.has_audio);

    let frame = first_frame(&path, (32, 32)).expect("read first frame");
    assert_eq!((frame.width, frame.height), (32, 24));
    assert_eq!(frame.rgba.len(), 32 * 24 * 4);
    assert!(frame.rgba.chunks_exact(4).all(|pixel| pixel[3] == 255));
    assert!(
        frame
            .rgba
            .chunks_exact(4)
            .any(|pixel| pixel[0] > 200 && pixel[1] < 50)
    );
}

#[test]
fn follows_the_given_clock_drops_late_frames_and_seeks_when_paused() {
    let Some((_dir, path)) = clip(false) else {
        return;
    };
    let info = probe(&path).expect("read video info");
    let clock = Arc::new(WallClock::new());
    let output = VideoOutput {
        clock: Some(clock.clone()),
        pcm: None,
    };
    let mut player = VideoPlayer::new(path, info, (32, 32), output).expect("create player");
    player.play();
    assert_eq!(next_frame(&mut player).position, Duration::ZERO);
    assert!(
        player.try_recv().is_none(),
        "clock is still at the first frame"
    );
    clock.seek(Duration::from_millis(450));
    assert_eq!(next_frame(&mut player).position, Duration::from_millis(400));
    player.pause();
    assert_eq!(player.position(), Duration::from_millis(450));
    player.seek(Duration::from_millis(300));
    let still = next_frame(&mut player);
    assert_eq!(still.position, Duration::from_millis(300));
    assert!(!player.is_playing());
    player.resize((16, 16));
    let picture = next_frame(&mut player).picture;
    assert_eq!((picture.width, picture.height), (16, 12));
}

#[test]
fn hands_stereo_pcm_to_the_sink() {
    let Some((_dir, path)) = clip(true) else {
        return;
    };
    let info = probe(&path).expect("probe video with sound");
    assert!(info.has_audio);
    let count = Arc::new(AtomicUsize::new(0));
    let samples = count.clone();
    let pcm = Box::new(move |buf: &[i16]| {
        assert_eq!(buf.len() % 2, 0);
        assert!(buf.chunks_exact(2).all(|pair| pair[0] == pair[1]));
        if buf.iter().any(|&sample| sample != 0) {
            samples.fetch_add(buf.len(), Ordering::Relaxed);
        }
    });
    let mut player = VideoPlayer::new(
        path,
        info,
        (32, 24),
        VideoOutput {
            clock: None,
            pcm: Some(pcm),
        },
    )
    .expect("create player");
    player.play();
    let start = Instant::now();
    loop {
        match player.try_recv() {
            Some(VideoEvent::Ended) => break,
            Some(VideoEvent::Failed(error)) => panic!("playback failed: {error}"),
            _ => {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "video did not end"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
    assert!(
        count.load(Ordering::Relaxed) >= 90_000,
        "did not get approximately one second of stereo audio"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn seek_and_drop_kill_and_reap_a_running_process() {
    fn wait_for_exit(pid: u32) {
        let path = PathBuf::from(format!("/proc/{pid}"));
        let start = Instant::now();
        while path.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "FFmpeg process {pid} still exists"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    let Some((_dir, path)) = clip(false) else {
        return;
    };
    let info = probe(&path).expect("read video info");
    let output = VideoOutput {
        clock: Some(Arc::new(WallClock::new())),
        pcm: None,
    };
    let mut player = VideoPlayer::new(path, info, (640, 480), output).expect("create player");
    player.play();
    let first = player
        .spawned
        .recv_timeout(Duration::from_secs(10))
        .expect("start first FFmpeg process");
    assert!(
        PathBuf::from(format!("/proc/{first}")).exists(),
        "first process must be running"
    );
    player.seek(Duration::from_millis(200));
    let second = player
        .spawned
        .recv_timeout(Duration::from_secs(10))
        .expect("start replacement FFmpeg process");
    assert_ne!(first, second);
    wait_for_exit(first);
    assert!(
        PathBuf::from(format!("/proc/{second}")).exists(),
        "replacement process must be running"
    );
    drop(player);
    wait_for_exit(second);
}
