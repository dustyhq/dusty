use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SampleRate, SizedSample, Stream, StreamConfig};

use super::Sink;
use crate::audio::frame_time;
use crate::audio::resample::{RATE, interpolate};

const CAPACITY: usize = RATE as usize / 8;

pub(super) fn open() -> Option<Box<dyn Sink>> {
    let device = cpal::default_host().default_output_device()?;
    let preferred = device
        .supported_output_configs()
        .ok()
        .and_then(|mut configs| {
            configs.find_map(|config| {
                if config.channels() != 2 {
                    return None;
                }
                config.try_with_sample_rate(SampleRate(RATE))
            })
        });
    preferred
        .and_then(|config| Native::open(&device, &config.config(), config.sample_format()))
        .or_else(|| {
            let config = device.default_output_config().ok()?;
            Native::open(&device, &config.config(), config.sample_format())
        })
        .map(|output| Box::new(output) as Box<dyn Sink>)
}

struct Native {
    _stream: Stream,
    queue: Arc<Mutex<Queue>>,
    failed: Arc<AtomicBool>,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<[i16; 2]>,
    // Fractional offset into the first input frame, in units of the device sample rate.
    phase: u64,
    until: Option<Instant>,
}

impl Native {
    fn open(device: &Device, config: &StreamConfig, format: SampleFormat) -> Option<Self> {
        let queue = Arc::new(Mutex::new(Queue {
            frames: VecDeque::with_capacity(CAPACITY),
            ..Queue::default()
        }));
        let failed = Arc::new(AtomicBool::new(false));
        let stream = match format {
            SampleFormat::I8 => build::<i8>,
            SampleFormat::I16 => build::<i16>,
            SampleFormat::I24 => build::<cpal::I24>,
            SampleFormat::I32 => build::<i32>,
            SampleFormat::I64 => build::<i64>,
            SampleFormat::U8 => build::<u8>,
            SampleFormat::U16 => build::<u16>,
            SampleFormat::U32 => build::<u32>,
            SampleFormat::U64 => build::<u64>,
            SampleFormat::F32 => build::<f32>,
            SampleFormat::F64 => build::<f64>,
            _ => return None,
        }(device, config, Arc::clone(&queue), Arc::clone(&failed))?;
        stream.play().ok()?;
        Some(Self {
            _stream: stream,
            queue,
            failed,
        })
    }
}

fn build<T: SizedSample + FromSample<i16>>(
    device: &Device,
    config: &StreamConfig,
    queue: Arc<Mutex<Queue>>,
    failed: Arc<AtomicBool>,
) -> Option<Stream> {
    let channels = usize::from(config.channels);
    let rate = config.sample_rate.0;
    device
        .build_output_stream::<T, _, _>(
            config,
            move |output, info| {
                let mut queue = queue.lock().expect("audio output lock poisoned");
                let mut rendered = 0;
                for (index, frame) in output.chunks_exact_mut(channels).enumerate() {
                    let [left, right] = queue.next_frame(rate).map_or([0; 2], |samples| {
                        rendered = index + 1;
                        samples
                    });
                    if let [mono] = frame {
                        *mono = T::from_sample(((i32::from(left) + i32::from(right)) / 2) as i16);
                    } else {
                        frame[0] = T::from_sample(left);
                        frame[1] = T::from_sample(right);
                        frame[2..].fill(T::from_sample(0));
                    }
                }
                if rendered != 0 {
                    let stamp = info.timestamp();
                    let latency = stamp
                        .playback
                        .duration_since(&stamp.callback)
                        .unwrap_or_default();
                    let played = Duration::from_secs_f64(rendered as f64 / f64::from(rate));
                    queue.until = Some(Instant::now() + latency + played);
                }
            },
            move |_| failed.store(true, Ordering::Relaxed),
            None,
        )
        .ok()
}

impl Queue {
    fn next_frame(&mut self, rate: u32) -> Option<[i16; 2]> {
        let interval = u64::from(rate);
        while self.phase >= interval {
            self.frames.pop_front()?;
            self.phase -= interval;
        }
        let [left, right] = *self.frames.front()?;
        let output = if let Some(&[next_left, next_right]) = self.frames.get(1) {
            [
                interpolate(left, next_left, self.phase, rate),
                interpolate(right, next_right, self.phase, rate),
            ]
        } else {
            [left, right]
        };
        self.phase += u64::from(RATE);
        while self.phase >= interval && self.frames.pop_front().is_some() {
            self.phase -= interval;
        }
        // After an underrun the next packet is a new lead-in, not input to discard.
        if self.frames.is_empty() {
            self.phase = 0;
        }
        Some(output)
    }
}

impl Sink for Native {
    fn write(&mut self, samples: &[i16]) -> io::Result<usize> {
        if self.failed.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let mut queue = self.queue.lock().expect("audio output lock poisoned");
        let count = (CAPACITY - queue.frames.len()).min(samples.len() / 2);
        queue.frames.extend(
            samples[..count * 2]
                .chunks_exact(2)
                .map(|pair| [pair[0], pair[1]]),
        );
        Ok(count)
    }

    fn delay(&self) -> Duration {
        let queue = self.queue.lock().expect("audio output lock poisoned");
        let device_delay = queue.until.map_or(Duration::ZERO, |until| {
            until.saturating_duration_since(Instant::now())
        });
        device_delay + frame_time(queue.frames.len() as u64)
    }
}
