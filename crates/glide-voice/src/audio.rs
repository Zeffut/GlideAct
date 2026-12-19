//! Pure DSP helpers: downmix, streaming linear resampler, 20 ms framer, RMS.

/// Sample rate of every frame handed to the VAD and the STT.
pub const SAMPLE_RATE: u32 = 16_000;
/// Frame duration.
pub const FRAME_MS: u32 = 20;
/// Samples per frame at [`SAMPLE_RATE`].
pub const FRAME_LEN: usize = (SAMPLE_RATE * FRAME_MS / 1000) as usize;

/// Number of whole frames covering `ms` milliseconds (rounded up).
pub fn frames_for_ms(ms: u64) -> usize {
    ms.div_ceil(FRAME_MS as u64) as usize
}

/// Root mean square level of a block of samples (0 for an empty block).
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    (sum / samples.len() as f32).sqrt()
}

/// Average interleaved channels into mono, appending to `out`.
pub fn downmix(interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
    match channels {
        0 => {}
        1 => out.extend_from_slice(interleaved),
        n => out.extend(
            interleaved
                .chunks_exact(n)
                .map(|c| c.iter().sum::<f32>() / n as f32),
        ),
    }
}

/// Streaming linear-interpolation resampler. Good enough for speech going to
/// an ASR model, and allocation-free per call apart from the output vector.
#[derive(Debug, Clone)]
pub struct LinearResampler {
    /// Input samples per output sample.
    step: f64,
    /// Read position in the virtual buffer `[last, input...]`.
    pos: f64,
    last: f32,
    primed: bool,
}

impl LinearResampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        assert!(
            input_rate > 0 && output_rate > 0,
            "sample rates must be > 0"
        );
        Self {
            step: input_rate as f64 / output_rate as f64,
            pos: 0.0,
            last: 0.0,
            primed: false,
        }
    }

    /// Resample `input`, appending to `out`. State carries across calls so
    /// chunk boundaries are seamless.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let Some(&tail) = input.last() else { return };
        if !self.primed {
            self.primed = true;
            self.last = input[0];
            self.pos = 1.0; // first output sample is input[0]
        }
        let n = input.len();
        let at = |i: usize| if i == 0 { self.last } else { input[i - 1] };
        out.reserve(((n as f64) / self.step) as usize + 1);
        while self.pos < n as f64 {
            let i = self.pos as usize;
            let frac = (self.pos - i as f64) as f32;
            let (a, b) = (at(i), at(i + 1));
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.last = tail;
    }
}

/// Cuts a continuous sample stream into fixed [`FRAME_LEN`] frames.
#[derive(Debug, Default, Clone)]
pub struct Framer {
    pending: Vec<f32>,
}

impl Framer {
    pub fn new() -> Self {
        Self {
            pending: Vec::with_capacity(FRAME_LEN * 2),
        }
    }

    /// Push samples; calls `emit` for every complete frame.
    pub fn push(&mut self, samples: &[f32], mut emit: impl FnMut(Vec<f32>)) {
        self.pending.extend_from_slice(samples);
        let full = self.pending.len() / FRAME_LEN * FRAME_LEN;
        if full == 0 {
            return;
        }
        for chunk in self.pending[..full].as_chunks::<FRAME_LEN>().0 {
            emit(chunk.to_vec());
        }
        self.pending.drain(..full);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn frame_constants() {
        assert_eq!(FRAME_LEN, 320);
        assert_eq!(frames_for_ms(60), 3);
        assert_eq!(frames_for_ms(61), 4);
        assert_eq!(frames_for_ms(0), 0);
    }

    #[test]
    fn rms_of_constant_and_empty() {
        assert_eq!(rms(&[]), 0.0);
        assert!((rms(&[0.5; 100]) - 0.5).abs() < 1e-6);
        assert!((rms(&[0.5, -0.5]) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn downmix_stereo() {
        let mut out = vec![];
        downmix(&[1.0, 0.0, 0.5, 0.5, -1.0, 1.0], 2, &mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.0]);
        let mut mono = vec![];
        downmix(&[0.1, 0.2], 1, &mut mono);
        assert_eq!(mono, vec![0.1, 0.2]);
    }

    #[test]
    fn resampler_passthrough_is_identity() {
        let input: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let mut r = LinearResampler::new(16_000, 16_000);
        let mut out = vec![];
        for chunk in input.chunks(37) {
            r.process(chunk, &mut out);
        }
        // The very last sample is held back until more input arrives.
        assert_eq!(out.len(), input.len() - 1);
        assert_eq!(out[..], input[..input.len() - 1]);
    }

    #[test]
    fn resampler_48k_to_16k_tracks_a_sine_across_chunks() {
        let freq = 440.0f32;
        let sine = |t: f32| (2.0 * PI * freq * t).sin();
        let input: Vec<f32> = (0..48_000).map(|i| sine(i as f32 / 48_000.0)).collect();
        let mut r = LinearResampler::new(48_000, 16_000);
        let mut out = vec![];
        for chunk in input.chunks(480) {
            r.process(chunk, &mut out);
        }
        assert!((out.len() as i64 - 16_000).abs() <= 1, "len {}", out.len());
        for (k, s) in out.iter().enumerate() {
            let expected = sine(k as f32 / 16_000.0);
            assert!((s - expected).abs() < 0.01, "sample {k}: {s} vs {expected}");
        }
    }

    #[test]
    fn resampler_44100_to_16k_length() {
        let mut r = LinearResampler::new(44_100, 16_000);
        let mut out = vec![];
        for _ in 0..100 {
            r.process(&[0.0; 441], &mut out);
        }
        assert!((out.len() as i64 - 16_000).abs() <= 1, "len {}", out.len());
    }

    #[test]
    fn framer_emits_exact_frames_and_keeps_remainder() {
        let mut f = Framer::new();
        let mut frames = vec![];
        f.push(&vec![1.0; FRAME_LEN + 10], |fr| frames.push(fr));
        assert_eq!(frames.len(), 1);
        f.push(&vec![2.0; FRAME_LEN - 10], |fr| frames.push(fr));
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|fr| fr.len() == FRAME_LEN));
        assert_eq!(frames[1][9], 1.0);
        assert_eq!(frames[1][10], 2.0);
    }
}
