use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use super::resample::RATE;

/// A bounded input for interleaved 48 kHz stereo samples from a video decoder.
#[derive(Clone, Debug, Default)]
pub struct PcmFeed {
    inner: Arc<Queue>,
}

#[derive(Debug, Default)]
struct Queue {
    state: Mutex<State>,
    drained: Condvar,
}

#[derive(Debug, Default)]
struct State {
    samples: VecDeque<i16>,
    active: bool,
    generation: u64,
}

/// PCM callback consumed by the video decoder.
pub type PcmCallback = Box<dyn FnMut(&[i16]) + Send>;

impl PcmFeed {
    // At most 200 ms of audio can be buffered upstream of the output.
    const CAPACITY: usize = RATE as usize * 2 / 5;

    /// Submit complete stereo frames. Call this only on a decoder worker; it waits for
    /// room in the queue. Pausing, seeking or dropping the player releases waiting writers.
    pub fn write(&self, samples: &[i16]) {
        let mut state = self.inner.state.lock().expect("PCM queue lock poisoned");
        let generation = state.generation;
        let samples = &samples[..samples.len() / 2 * 2];
        let mut offset = 0;
        while offset < samples.len() && state.active && state.generation == generation {
            let count = (Self::CAPACITY - state.samples.len()).min(samples.len() - offset);
            if count == 0 {
                state = self
                    .inner
                    .drained
                    .wait(state)
                    .expect("PCM queue lock poisoned");
            } else {
                state.samples.extend(&samples[offset..offset + count]);
                offset += count;
            }
        }
    }

    /// Adapt the feed to a video worker's PCM callback. Start the player before the producer.
    pub fn into_callback(self) -> PcmCallback {
        Box::new(move |samples| self.write(samples))
    }

    pub(super) fn reset(&self, active: bool) {
        {
            let mut state = self.inner.state.lock().expect("PCM queue lock poisoned");
            state.samples.clear();
            state.active = active;
            state.generation = state.generation.wrapping_add(1);
        }
        self.inner.drained.notify_all();
    }

    pub(super) fn activate(&self) {
        self.inner
            .state
            .lock()
            .expect("PCM queue lock poisoned")
            .active = true;
    }

    pub(super) fn take(&self, out: &mut Vec<i16>, limit: usize) {
        let count = {
            let mut state = self.inner.state.lock().expect("PCM queue lock poisoned");
            let count = state.samples.len().min(limit);
            out.extend(state.samples.drain(..count));
            count
        };
        if count != 0 {
            self.inner.drained.notify_all();
        }
    }

    pub(super) fn flush(&self) {
        {
            let mut state = self.inner.state.lock().expect("PCM queue lock poisoned");
            state.samples.clear();
            state.generation = state.generation.wrapping_add(1);
        }
        self.inner.drained.notify_all();
    }
}
