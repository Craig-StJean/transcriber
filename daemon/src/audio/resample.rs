/// Streaming linear-interpolation resampler.
///
/// Speech models are trained on far worse than linear interpolation's
/// aliasing, so this trades fidelity for having no dependency. State carries
/// across chunks so their boundaries don't click.
pub struct Resampler {
    /// Input samples advanced per output sample.
    step: f64,
    /// Read position, in input samples, relative to `prev` at index 0.
    pos:  f64,
    /// Last sample of the previous chunk.
    prev: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { step: f64::from(from) / f64::from(to.max(1)), pos: 1.0, prev: 0.0 }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let Some(&last) = input.last() else { return Vec::new() };
        let mut out = Vec::with_capacity((input.len() as f64 / self.step) as usize + 1);
        // Index 0 is the carried-over `prev`, 1..=len the new chunk.
        let prev = self.prev;
        let at   = |i: usize| if i == 0 { prev } else { input[i - 1] };
        let len  = input.len() as f64;
        while self.pos < len {
            let i    = self.pos as usize;
            let frac = (self.pos - i as f64) as f32;
            out.push(at(i) * (1.0 - frac) + at(i + 1) * frac);
            self.pos += self.step;
        }
        self.pos -= len;
        self.prev = last;
        out
    }
}

/// Convert a whole clip.
pub fn resample(samples: &[i16], from: u32, to: u32) -> Vec<i16> {
    if from == to {
        return samples.to_vec();
    }
    let input: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32_768.0).collect();
    Resampler::new(from, to).process(&input).into_iter().map(super::to_i16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_the_rate_across_chunks() {
        let mut r = Resampler::new(32_000, 16_000);
        let input: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let out: Vec<f32> = input.chunks(37).flat_map(|c| r.process(c)).collect();
        assert_eq!(out.len(), 500);
        // Every output lands on an even input index, chunk boundaries included.
        for (k, s) in out.iter().enumerate() {
            assert!((s - (2 * k) as f32).abs() < 1e-3, "sample {k} = {s}");
        }
    }

    #[test]
    fn upsamples_by_interpolating() {
        // The last input sample needs its successor before it can be emitted.
        assert_eq!(Resampler::new(8_000, 16_000).process(&[0.0, 1.0, 2.0]), [0.0, 0.5, 1.0, 1.5]);
    }
}
