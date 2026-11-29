use super::{GraphicsMode, GraphicsProtocol, GraphicsSupport};

#[derive(Debug, Default)]
pub(crate) struct Capabilities {
    replies: Replies,
    term_program: String,
    term: String,
    tmux: bool,
    local: bool,
    window_cell_px: Option<(u16, u16)>,
}

impl Capabilities {
    pub(crate) fn environment() -> Self {
        Self {
            term_program: std::env::var("TERM_PROGRAM")
                .unwrap_or_default()
                .to_ascii_lowercase(),
            term: std::env::var("TERM")
                .unwrap_or_default()
                .to_ascii_lowercase(),
            tmux: std::env::var_os("TMUX").is_some(),
            local: std::env::var_os("SSH_CONNECTION").is_none()
                && std::env::var_os("SSH_TTY").is_none(),
            ..Self::default()
        }
    }

    pub(crate) fn read_window_cell_size(&mut self) {
        self.window_cell_px = crossterm::terminal::window_size().ok().and_then(|size| {
            let w = size.width.checked_div(size.columns)?;
            let h = size.height.checked_div(size.rows)?;
            (w > 0 && h > 0).then_some((w, h))
        });
    }

    pub(crate) fn support(&self, mode: GraphicsMode) -> GraphicsSupport {
        let replies = &self.replies;
        let name = replies.version.as_deref().unwrap_or_default();
        let placeholders = name.starts_with("kitty")
            || name.starts_with("ghostty")
            || self.term_program == "ghostty"
            || self.term_program == "kitty"
            || self.term == "xterm-kitty";
        let kitty = if placeholders {
            GraphicsProtocol::KittyPlaceholders
        } else {
            GraphicsProtocol::KittyDirect
        };
        let iterm = name.starts_with("iterm2") || self.term_program == "iterm.app";
        let protocol = if self.tmux && !replies.seen {
            GraphicsProtocol::Blocks
        } else {
            match mode {
                GraphicsMode::Auto if replies.kitty => kitty,
                GraphicsMode::Auto if iterm => GraphicsProtocol::Iterm,
                GraphicsMode::Auto if replies.sixel => GraphicsProtocol::Sixel,
                GraphicsMode::Auto | GraphicsMode::Blocks => GraphicsProtocol::Blocks,
                GraphicsMode::Kitty => kitty,
                GraphicsMode::Sixel => GraphicsProtocol::Sixel,
                GraphicsMode::Iterm => GraphicsProtocol::Iterm,
            }
        };
        GraphicsSupport {
            protocol,
            cell_px: replies.cell_px.or(self.window_cell_px).unwrap_or((8, 16)),
            tmux: self.tmux,
            local: self.local,
        }
    }
}

#[cfg(any(unix, test))]
const QUERY: &[u8] = b"\x1b[?u\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[>0q\x1b[16t\x1b[c";

#[derive(Debug, Default)]
struct Replies {
    #[cfg(any(unix, test))]
    keyboard: bool,
    kitty: bool,
    sixel: bool,
    seen: bool,
    version: Option<String>,
    cell_px: Option<(u16, u16)>,
}

#[cfg(any(unix, test))]
#[derive(Debug, Default)]
struct Probe {
    replies: Replies,
    end: bool,
    pending: Vec<u8>,
    user: Vec<u8>,
}

#[cfg(any(unix, test))]
impl Probe {
    fn push(&mut self, bytes: &[u8]) {
        self.pending.extend(bytes);
        let mut consumed = 0;
        while consumed < self.pending.len() {
            let tail = &self.pending[consumed..];
            match reply_len(tail) {
                Some(len) => {
                    if !self.accept(consumed, len) {
                        self.user.extend(&self.pending[consumed..consumed + len]);
                    }
                    consumed += len;
                }
                None => break,
            }
        }
        self.pending.drain(..consumed);
    }

    fn accept(&mut self, start: usize, len: usize) -> bool {
        let bytes = &self.pending[start..start + len];
        let Ok(reply) = std::str::from_utf8(bytes) else {
            return false;
        };
        if let Some(flags) = reply
            .strip_prefix("\x1b[?")
            .and_then(|s| s.strip_suffix('u'))
            && flags.parse::<u16>().is_ok()
        {
            self.replies.keyboard = true;
        } else if let Some(status) = reply
            .strip_prefix("\x1b_Gi=31;")
            .and_then(|s| s.strip_suffix("\x1b\\"))
        {
            self.replies.kitty = status == "OK";
        } else if let Some(name) = reply
            .strip_prefix("\x1bP>|")
            .and_then(|s| s.strip_suffix("\x1b\\"))
        {
            self.replies.version = Some(name.to_ascii_lowercase());
        } else if let Some(params) = reply
            .strip_prefix("\x1b[6;")
            .and_then(|s| s.strip_suffix('t'))
            && let Some((h, w)) = params.split_once(';')
            && let (Ok(h), Ok(w)) = (h.parse::<u16>(), w.parse::<u16>())
            && w > 0
            && h > 0
        {
            self.replies.cell_px = Some((w, h));
        } else if let Some(params) = reply
            .strip_prefix("\x1b[?")
            .and_then(|s| s.strip_suffix('c'))
            && params
                .split(';')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            self.replies.sixel = params.split(';').any(|param| param == "4");
            self.end = true;
        } else {
            return false;
        }
        self.replies.seen = true;
        true
    }

    fn finish(mut self) -> (Replies, Vec<u8>) {
        self.user.append(&mut self.pending);
        (self.replies, self.user)
    }
}

// Recognize only complete sequences. Unmatched bytes, including a partial escape at
// the deadline, go back through the same key normalization as crossterm events.
#[cfg(any(unix, test))]
fn reply_len(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [0x1b] => None,
        [0x1b, b'[', rest @ ..] => {
            for (i, &b) in rest.iter().enumerate() {
                if (0x40..=0x7e).contains(&b) {
                    return Some(i + 3);
                }
                if !(0x20..=0x3f).contains(&b) {
                    return Some(i + 2);
                }
            }
            (bytes.len() > 64).then_some(1)
        }
        [0x1b, b'_' | b'P', rest @ ..] => {
            let prefix = if bytes[1] == b'_' {
                b"Gi=31;".as_slice()
            } else {
                b">|"
            };
            if !prefix.starts_with(rest) && !rest.starts_with(prefix) {
                return Some(1);
            }
            for (i, pair) in rest.windows(2).enumerate() {
                if pair == b"\x1b\\" {
                    return Some(i + 4);
                }
                if pair[0] == 0x1b {
                    return Some(i + 2);
                }
            }
            (bytes.len() > 512).then_some(1)
        }
        _ => Some(1),
    }
}

#[cfg(unix)]
use std::{
    collections::VecDeque,
    io::{self, Write},
    os::fd::BorrowedFd,
    time::{Duration, Instant},
};

#[cfg(unix)]
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    unistd,
};

#[cfg(unix)]
impl Capabilities {
    pub(crate) fn probe(
        &mut self,
        writer: &mut impl Write,
        fd: BorrowedFd<'_>,
    ) -> io::Result<ReplayInput> {
        let mut output = Vec::new();
        // Ask the outer terminal, not tmux's emulated DA1. Replies are delivered as input.
        super::passthrough(&mut output, QUERY, self.tmux)?;
        writer.write_all(&output)?;
        writer.flush()?;
        let deadline = Instant::now() + Duration::from_millis(150);
        let mut probe = Probe::default();
        while !probe.end && Instant::now() < deadline {
            let mut bytes = [0; 1024];
            let n = read_tty(
                fd,
                deadline.saturating_duration_since(Instant::now()),
                &mut bytes,
            )?;
            if n == 0 {
                break;
            }
            probe.push(&bytes[..n]);
        }
        let (replies, input) = probe.finish();
        self.replies = replies;
        let mut replay = ReplayInput::default();
        replay.push(&input);
        Ok(replay)
    }

    pub(crate) fn enhanced_keyboard(&self) -> bool {
        self.replies.keyboard
    }
}

#[cfg(unix)]
pub(crate) fn read_tty(
    fd: BorrowedFd<'_>,
    timeout: Duration,
    bytes: &mut [u8],
) -> io::Result<usize> {
    let timeout = PollTimeout::try_from(timeout.as_millis()).unwrap_or(PollTimeout::MAX);
    match poll(&mut [PollFd::new(fd, PollFlags::POLLIN)], timeout) {
        Ok(0) | Err(Errno::EINTR) => Ok(0),
        Ok(_) => match unistd::read(fd, bytes) {
            Ok(n) => Ok(n),
            Err(Errno::EINTR | Errno::EAGAIN | Errno::EIO) => Ok(0),
            Err(error) => Err(error.into()),
        },
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ReplayInput {
    events: VecDeque<crossterm::event::Event>,
    partial: Vec<u8>,
}

#[cfg(unix)]
impl ReplayInput {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        for (index, &byte) in bytes.iter().enumerate() {
            self.partial.push(byte);
            // The parser otherwise treats a one-byte prefix as a standalone Escape.
            if self.partial == b"\x1b" && index + 1 < bytes.len() {
                continue;
            }
            match terminput::Event::parse_from(&self.partial) {
                Ok(Some(event)) => {
                    if let Ok(event) = terminput_crossterm::to_crossterm(event) {
                        self.events.push_back(event);
                    }
                    self.partial.clear();
                }
                Ok(None) => {}
                Err(_) => self.partial.clear(), // Not a valid terminal event.
            }
        }
    }

    pub(crate) fn next(&mut self) -> Option<crossterm::event::Event> {
        self.events.pop_front()
    }

    pub(crate) fn has_partial(&self) -> bool {
        !self.partial.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_query_bytes() {
        assert_eq!(
            QUERY,
            b"\x1b[?u\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[>0q\x1b[16t\x1b[c"
        );
    }

    #[test]
    fn terminal_reply_transcripts_even_when_split_across_reads() {
        for (bytes, protocol, cell_px, keyboard) in [
            (b"\x1b[?0u\x1b_Gi=31;OK\x1b\\\x1bP>|kitty(0.41.1)\x1b\\\x1b[6;20;10t\x1b[?62c".as_slice(), GraphicsProtocol::KittyPlaceholders, (10, 20), true),
            (b"\x1b[?0u\x1bP>|foot(1.20.2)\x1b\\\x1b[6;17;8t\x1b[?62;4;6;22c", GraphicsProtocol::Sixel, (8, 17), true),
            (b"\x1b_Gi=31;OK\x1b\\\x1bP>|WezTerm 20240203-110809-5046fc22\x1b\\\x1b[6;18;9t\x1b[?64;1;2;4;6;17;22c", GraphicsProtocol::KittyDirect, (9, 18), false),
            (b"\x1bP>|XTerm(390)\x1b\\\x1b[6;13;6t\x1b[?63;1;2;4;6;9;15;22c", GraphicsProtocol::Sixel, (6, 13), false),
            (b"\x1b[?1;2c", GraphicsProtocol::Blocks, (8, 16), false),
        ] {
            let mut probe = Probe::default();
            for chunk in bytes.chunks(3) {
                probe.push(chunk);
            }
            let label = String::from_utf8_lossy(bytes);
            assert!(probe.end, "{label}");
            let (replies, user) = probe.finish();
            assert!(user.is_empty(), "{label}: {user:?}");
            assert_eq!(replies.keyboard, keyboard, "{label}");
            let support = Capabilities { replies, ..Capabilities::default() }.support(GraphicsMode::Auto);
            assert_eq!(support.protocol, protocol, "{label}");
            assert_eq!(support.cell_px, cell_px, "{label}");
        }
    }

    #[test]
    fn only_recognized_replies_are_removed() {
        let mut probe = Probe::default();
        for chunk in [
            b"a\x1b[?".as_slice(),
            b"0u\x1b[D\xc3",
            b"\xa9\x1b[?1;2cj\x1b[",
        ] {
            probe.push(chunk);
        }
        let (_, user) = probe.finish();
        assert_eq!(user, b"a\x1b[D\xc3\xa9j\x1b[");
        #[cfg(unix)]
        {
            use crossterm::event::{Event, KeyCode, KeyModifiers};
            let mut replay = ReplayInput::default();
            replay.push(&user);
            replay.push(b"A");
            for key in [
                KeyCode::Char('a'),
                KeyCode::Left,
                KeyCode::Char('é'),
                KeyCode::Char('j'),
                KeyCode::Up,
            ] {
                assert_eq!(
                    replay.next(),
                    Some(Event::Key(crossterm::event::KeyEvent::new(
                        key,
                        KeyModifiers::NONE
                    )))
                );
            }
            assert_eq!(replay.next(), None);
        }
    }
}
