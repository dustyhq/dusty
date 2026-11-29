use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use symphonia::core::audio::{Channels, SampleBuffer};
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey, StandardVisualKey};
use symphonia::core::probe::Hint;
use symphonia::core::units::TimeBase;

use super::resample::{RATE, Resampler};
use super::{AudioError, AudioInfo, CoverArt, WAVEFORM_BUCKETS};

pub(super) struct Decode {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track: u32,
    start: u64,
    time_base: Option<TimeBase>,
    cursor: Duration,
    skip_until: Duration,
    samples: Option<SampleBuffer<f32>>,
    stereo: Vec<[f32; 2]>,
    resampler: Resampler,
}

impl Decode {
    pub(super) fn open(path: &Path, info: &mut AudioInfo) -> Result<Self, AudioError> {
        let file = File::open(path).map_err(|_| AudioError::Open)?;
        let stream = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
            hint.with_extension(ext);
        }
        let mut probed = symphonia::default::get_probe()
            .format(
                &hint,
                stream,
                &FormatOptions {
                    enable_gapless: true,
                    ..FormatOptions::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|_| AudioError::Decode)?;
        if let Some(mut metadata) = probed.metadata.get()
            && let Some(revision) = metadata.skip_to_latest()
        {
            read_metadata(info, revision);
        }
        let mut format = probed.format;
        let codecs = symphonia::default::get_codecs();
        let (track, decoder) = format
            .default_track()
            .into_iter()
            .chain(format.tracks())
            .find_map(|track| {
                codecs
                    .make(&track.codec_params, &DecoderOptions::default())
                    .ok()
                    .map(|decoder| (track, decoder))
            })
            .ok_or(AudioError::Decode)?;
        let params = &track.codec_params;
        let time_base = params.time_base.or_else(|| {
            params
                .sample_rate
                .filter(|&r| r != 0)
                .map(|r| TimeBase::new(1, r))
        });
        info.duration = params
            .n_frames
            .zip(time_base)
            .map(|(frames, base)| base.calc_time(frames).into())
            .unwrap_or_default();
        let track = track.id;
        let start = params.start_ts;
        if let Some(revision) = format.metadata().skip_to_latest() {
            read_metadata(info, revision);
        }
        Ok(Self {
            format,
            decoder,
            track,
            start,
            time_base,
            cursor: Duration::ZERO,
            skip_until: Duration::ZERO,
            samples: None,
            stereo: Vec::new(),
            resampler: Resampler::default(),
        })
    }

    pub(super) fn at(path: &Path, position: Duration) -> Result<Self, AudioError> {
        let mut source = Self::open(path, &mut AudioInfo::default())?;
        if !position.is_zero()
            && let Some(base) = source.time_base
        {
            let ts = base
                .calc_timestamp(position.into())
                .saturating_add(source.start);
            if source
                .format
                .seek(
                    SeekMode::Accurate,
                    SeekTo::TimeStamp {
                        ts,
                        track_id: source.track,
                    },
                )
                .is_err()
            {
                // Readers need not support seeking. Decode forward without keeping the skipped audio.
                source = Self::open(path, &mut AudioInfo::default())?;
            } else {
                source.decoder.reset();
            }
        }
        source.skip_until = position;
        Ok(source)
    }

    /// Read one packet, including empty returns for non-audio or skipped packets.
    fn next(&mut self) -> Result<Option<u32>, AudioError> {
        self.stereo.clear();
        let packet = match self.format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(_) => return Err(AudioError::Decode),
        };
        if packet.track_id() != self.track {
            return Ok(Some(RATE));
        }
        let start = self
            .time_base
            .map(|base| Duration::from(base.calc_time(packet.ts().saturating_sub(self.start))))
            .unwrap_or(self.cursor);
        let audio = match self.decoder.decode(&packet) {
            Ok(audio) => audio,
            Err(Error::DecodeError(_)) => return Ok(Some(RATE)),
            Err(_) => return Err(AudioError::Decode),
        };
        let spec = *audio.spec();
        let channels = spec.channels.count();
        if spec.rate == 0 || channels == 0 {
            return Err(AudioError::Decode);
        }
        let needed = audio.capacity() * channels;
        let buffer = self
            .samples
            .get_or_insert_with(|| SampleBuffer::new(0, spec));
        if buffer.capacity() < needed {
            *buffer = SampleBuffer::new(audio.capacity() as u64, spec);
        }
        buffer.copy_interleaved_ref(audio);
        self.cursor = start
            + Duration::from_secs_f64(
                (buffer.samples().len() / channels) as f64 / f64::from(spec.rate),
            );
        let skip = (self.skip_until.saturating_sub(start).as_secs_f64() * f64::from(spec.rate))
            .round() as usize;
        let mix = Mixer::new(spec.channels);
        self.stereo.extend(
            buffer
                .samples()
                .chunks_exact(channels)
                .skip(skip)
                .map(|frame| mix.stereo(frame)),
        );
        Ok(Some(spec.rate))
    }

    /// Return false at end of stream, possibly with the last resampled frame.
    pub(super) fn pcm(&mut self, out: &mut Vec<i16>) -> Result<bool, AudioError> {
        out.clear();
        if let Some(rate) = self.next()? {
            if !self.stereo.is_empty() {
                self.resampler.push(&self.stereo, rate, out);
            }
            Ok(true)
        } else {
            self.resampler.finish(out);
            Ok(false)
        }
    }
}

fn read_metadata(info: &mut AudioInfo, revision: &MetadataRevision) {
    for tag in revision.tags() {
        let field = match tag.std_key {
            Some(StandardTagKey::TrackTitle) => &mut info.title,
            Some(StandardTagKey::Artist) => &mut info.artist,
            Some(StandardTagKey::Album) => &mut info.album,
            _ => continue,
        };
        let value = tag.value.to_string();
        if field.is_none() && !value.trim().is_empty() {
            *field = Some(value);
        }
    }
    if info.cover.is_none() {
        let visuals = revision.visuals();
        if let Some(cover) = visuals
            .iter()
            .find(|visual| visual.usage == Some(StandardVisualKey::FrontCover))
            .or(visuals.first())
        {
            info.cover = Some(CoverArt {
                media_type: cover.media_type.clone(),
                encoded: (&*cover.data).into(),
            });
        }
    }
}

struct Mixer {
    weights: Vec<[f32; 2]>,
    gain: [f32; 2],
}

impl Mixer {
    fn new(channels: Channels) -> Self {
        let weights: Vec<_> = channels
            .iter()
            .map(|channel| match channel {
                Channels::FRONT_LEFT => [1.0, 0.0],
                Channels::FRONT_RIGHT => [0.0, 1.0],
                Channels::REAR_LEFT
                | Channels::SIDE_LEFT
                | Channels::FRONT_LEFT_CENTRE
                | Channels::TOP_FRONT_LEFT
                | Channels::TOP_REAR_LEFT
                | Channels::REAR_LEFT_CENTRE
                | Channels::FRONT_LEFT_WIDE
                | Channels::FRONT_LEFT_HIGH => [0.707, 0.0],
                Channels::REAR_RIGHT
                | Channels::SIDE_RIGHT
                | Channels::FRONT_RIGHT_CENTRE
                | Channels::TOP_FRONT_RIGHT
                | Channels::TOP_REAR_RIGHT
                | Channels::REAR_RIGHT_CENTRE
                | Channels::FRONT_RIGHT_WIDE
                | Channels::FRONT_RIGHT_HIGH => [0.0, 0.707],
                Channels::LFE1 | Channels::LFE2 => [0.0, 0.0],
                _ => [0.707; 2],
            })
            .collect();
        let totals = weights
            .iter()
            .fold([0.0; 2], |[l, r], &[a, b]| [l + a, r + b]);
        Self {
            weights,
            gain: totals.map(|value: f32| value.max(1.0).recip()),
        }
    }

    fn stereo(&self, frame: &[f32]) -> [f32; 2] {
        match frame {
            [mono] => [*mono; 2],
            [left, right] if self.weights.as_slice() == [[1.0, 0.0], [0.0, 1.0]] => [*left, *right],
            _ => {
                let [left, right] = frame
                    .iter()
                    .zip(&self.weights)
                    .fold([0.0; 2], |[l, r], (sample, [a, b])| {
                        [l + sample * a, r + sample * b]
                    });
                [left * self.gain[0], right * self.gain[1]]
            }
        }
    }
}

pub(super) fn scan(
    path: &Path,
    mut report_duration: impl FnMut(Duration),
    cancelled: impl Fn() -> bool,
) -> Result<AudioInfo, AudioError> {
    let mut info = AudioInfo::default();
    let mut source = Decode::open(path, &mut info)?;
    report_duration(info.duration);
    let mut waveform = Waveform::default();
    let mut position = Duration::ZERO;
    let mut segment_rate = RATE;
    let mut segment_frames = 0;
    while !cancelled() {
        let Some(rate) = source.next()? else { break };
        if source.stereo.is_empty() {
            continue;
        }
        if rate != segment_rate {
            position += Duration::from_secs_f64(segment_frames as f64 / f64::from(segment_rate));
            segment_rate = rate;
            segment_frames = 0;
        }
        segment_frames += source.stereo.len();
        for frame in &source.stereo {
            waveform.add(frame[0].abs().max(frame[1].abs()).min(1.0));
        }
    }
    position += Duration::from_secs_f64(segment_frames as f64 / f64::from(segment_rate));
    if waveform.frames == 0 || cancelled() {
        return Err(AudioError::Decode);
    }
    if let Some(revision) = source.format.metadata().skip_to_latest() {
        read_metadata(&mut info, revision);
    }
    info.duration = position;
    info.waveform = waveform.finish();
    report_duration(info.duration);
    Ok(info)
}

// Sound files need not declare a duration. Keep a bounded running envelope, merging
// adjacent peaks when it fills, then map the envelope into display buckets at EOF.
#[derive(Default)]
struct Waveform {
    peaks: Vec<f32>,
    frames: usize,
    level: u32,
}

impl Waveform {
    const CAPACITY: usize = WAVEFORM_BUCKETS * 16;

    fn add(&mut self, peak: f32) {
        let mut index = self.frames >> self.level;
        if index == Self::CAPACITY {
            for i in 0..(Self::CAPACITY / 2) {
                self.peaks[i] = self.peaks[2 * i].max(self.peaks[2 * i + 1]);
            }
            self.peaks.truncate(Self::CAPACITY / 2);
            self.level += 1;
            index /= 2;
        }
        if let Some(bucket) = self.peaks.get_mut(index) {
            *bucket = bucket.max(peak);
        } else {
            self.peaks.push(peak);
        }
        self.frames += 1;
    }

    fn finish(self) -> Vec<f32> {
        (0..WAVEFORM_BUCKETS)
            .map(|i| {
                let start = (i * self.frames / WAVEFORM_BUCKETS) >> self.level;
                let end =
                    ((i + 1) * self.frames / WAVEFORM_BUCKETS).saturating_sub(1) >> self.level;
                self.peaks[start..=start.max(end)]
                    .iter()
                    .copied()
                    .fold(0.0, f32::max)
            })
            .collect()
    }
}
