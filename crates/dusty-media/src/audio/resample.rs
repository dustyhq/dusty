pub(super) const RATE: u32 = 48_000;

pub(super) fn interpolate(a: i16, b: i16, phase: u64, denominator: u32) -> i16 {
    let delta = i64::from(b) - i64::from(a);
    (i64::from(a) + delta * phase as i64 / i64::from(denominator)) as i16
}

pub(super) fn to_sample(value: f32) -> i16 {
    (value * 32_768.0).round() as i16
}

/// Keeps the previous input frame and the fractional sample position across packets.
#[derive(Default)]
pub(super) struct Resampler {
    rate: u32,
    previous: Option<[i16; 2]>,
    phase: u64,
}

impl Resampler {
    pub(super) fn push(&mut self, frames: &[[f32; 2]], rate: u32, output: &mut Vec<i16>) {
        if self.rate != rate {
            self.finish(output);
            self.rate = rate;
            self.phase = 0;
        }
        for &frame in frames {
            self.step(frame.map(to_sample), output);
        }
    }

    fn step(&mut self, frame: [i16; 2], output: &mut Vec<i16>) {
        if let Some(previous) = self.previous.replace(frame) {
            let interval = u64::from(RATE);
            while self.phase < interval {
                output.extend([
                    interpolate(previous[0], frame[0], self.phase, RATE),
                    interpolate(previous[1], frame[1], self.phase, RATE),
                ]);
                self.phase += u64::from(self.rate);
            }
            self.phase -= interval;
        }
    }

    pub(super) fn finish(&mut self, output: &mut Vec<i16>) {
        if let Some(last) = self.previous {
            self.step(last, output);
            self.previous = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates_stereo_across_packets_and_keeps_the_last_sample() {
        let mut resampler = Resampler::default();
        let mut output = Vec::new();
        resampler.push(&[[0.0, 0.5]], 24_000, &mut output);
        resampler.push(&[[0.5, -0.5]], 24_000, &mut output);
        resampler.finish(&mut output);
        assert_eq!(
            output,
            [0, 16_384, 8_192, 0, 16_384, -16_384, 16_384, -16_384]
        );
    }

    #[test]
    fn downsampling_carries_the_fraction_and_does_not_duplicate_frames() {
        let mut resampler = Resampler::default();
        let mut output = Vec::new();
        for sample in [0.0, 0.25, 0.5, 0.75] {
            resampler.push(&[[sample; 2]], 96_000, &mut output);
        }
        resampler.finish(&mut output);
        assert_eq!(output, [0, 0, 16_384, 16_384]);
    }
}
