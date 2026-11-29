//! The timeline shared by video frames and sound output.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Reports the current absolute position in the media timeline.
pub trait Clock: Send + Sync {
    /// Returns the position of the media currently being played.
    fn now(&self) -> Duration;
}

/// A monotonic clock for media without sound, initially paused.
#[derive(Debug, Default)]
pub struct WallClock {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    offset: Duration,
    started: Option<Instant>,
}

impl State {
    fn now(&self) -> Duration {
        self.offset
            .saturating_add(self.started.map_or(Duration::ZERO, |i| i.elapsed()))
    }
}

impl WallClock {
    /// Starts at zero, paused.
    pub fn new() -> Self {
        Self::default()
    }

    /// Freezes the current position.
    pub fn pause(&self) {
        let mut state = self.state.lock().expect("wall clock lock poisoned");
        state.offset = state.now();
        state.started = None;
    }

    /// Advances from the current position.
    pub fn resume(&self) {
        let mut state = self.state.lock().expect("wall clock lock poisoned");
        state.started.get_or_insert_with(Instant::now);
    }

    /// Sets the position without changing whether the clock is running.
    pub fn seek(&self, position: Duration) {
        let mut state = self.state.lock().expect("wall clock lock poisoned");
        state.offset = position;
        state.started = state.started.map(|_| Instant::now());
    }
}

impl Clock for WallClock {
    fn now(&self) -> Duration {
        self.state.lock().expect("wall clock lock poisoned").now()
    }
}
