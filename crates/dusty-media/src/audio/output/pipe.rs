use std::io::{self, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use nix::fcntl::{self, FcntlArg, OFlag};

use super::Sink;
use crate::audio::frame_time;

const DELAY: Duration = Duration::from_millis(100);
const LEAD: Duration = Duration::from_millis(15);
// Writes up to POSIX PIPE_BUF's minimum (512 bytes) are all-or-nothing in nonblocking mode.
const MAX_FRAMES: usize = 128;

const PROGRAMS: &[(&str, &[&str])] = &[
    (
        "pw-cat",
        &[
            "--playback",
            "--raw",
            "--format",
            "s16",
            "--rate",
            "48000",
            "--channels",
            "2",
            "-",
        ],
    ),
    (
        "paplay",
        &["--raw", "--format=s16le", "--rate=48000", "--channels=2"],
    ),
    (
        "aplay",
        &["-q", "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2"],
    ),
];

pub(super) fn open() -> Option<Box<dyn Sink>> {
    let mut programs = PROGRAMS.iter();
    let child = programs.find_map(|&(name, args)| Pipe::open(name, args))?;
    Some(Box::new(Output { child, programs }))
}

struct Output {
    child: Pipe,
    programs: std::slice::Iter<'static, (&'static str, &'static [&'static str])>,
}

impl Sink for Output {
    fn write(&mut self, samples: &[i16]) -> io::Result<usize> {
        loop {
            match self.child.write(samples) {
                Err(err)
                    if !matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    self.child = self
                        .programs
                        .find_map(|&(name, args)| Pipe::open(name, args))
                        .ok_or(err)?;
                }
                result => return result,
            }
        }
    }

    fn delay(&self) -> Duration {
        self.child.until.map_or(Duration::ZERO, |until| {
            until.saturating_duration_since(Instant::now())
        })
    }
}

struct Pipe {
    child: Child,
    input: Option<ChildStdin>,
    until: Option<Instant>,
}

impl Pipe {
    fn open(name: &str, args: &[&str]) -> Option<Self> {
        let child = Command::new(name)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut pipe = Self {
            child,
            input: None,
            until: None,
        };
        let input = pipe.child.stdin.take()?;
        let flags = fcntl::fcntl(&input, FcntlArg::F_GETFL).ok()?;
        fcntl::fcntl(
            &input,
            FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
        )
        .ok()?;
        pipe.input = Some(input);
        Some(pipe)
    }

    fn write(&mut self, samples: &[i16]) -> io::Result<usize> {
        if self.child.try_wait()?.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let now = Instant::now();
        if self.until.is_some_and(|until| until > now + DELAY + LEAD) {
            return Ok(0);
        }
        let frames = (samples.len() / 2).min(MAX_FRAMES);
        if frames == 0 {
            return Ok(0);
        }
        let mut bytes = [0; MAX_FRAMES * 4];
        for (sample, target) in samples.iter().zip(bytes[..frames * 4].chunks_exact_mut(2)) {
            target.copy_from_slice(&sample.to_le_bytes());
        }
        let input = self.input.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        let written = input.write(&bytes[..frames * 4])?;
        if written != frames * 4 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let until = self.until.unwrap_or(now + DELAY).max(now + DELAY);
        self.until = Some(until + frame_time(frames as u64));
        Ok(frames)
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
