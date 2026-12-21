//! Pure DSP helpers: downmix, streaming band-limited resampler, 20 ms framer, RMS.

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

/// Streaming band-limited resampler (windowed sinc). Before going down from
/// 48 kHz, everything above the new Nyquist frequency is filtered out: kept, it
/// would fold back over the voice as noise (aliasing) and blur the consonants
/// Whisper relies on. Holds back about 1 ms of input to look ahead.
#[derive(Debug, Clone)]
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// The filter, sampled every 1/[`TABLE_STEPS`] input sample from `-half`.
    table: Vec<f32>,
    /// Half the kernel's width, in input samples.
    half: usize,
    /// Input not yet used up, preceded at first by `half` zeros.
    buf: Vec<f32>,
    /// Where the next output sample sits in `buf`.
    pos: f64,
}

/// Zero crossings of the filter on each side: sharper with more.
const SINC_ZEROS: f64 = 16.0;
/// Steps per input sample of the filter table.
const TABLE_STEPS: usize = 64;

impl Resampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        assert!(
            input_rate > 0 && output_rate > 0,
            "sample rates must be > 0"
        );
        let step = input_rate as f64 / output_rate as f64;
        // A little under the new Nyquist frequency when going down.
        let cutoff = if step > 1.0 { 0.45 / step } else { 0.5 };
        let half = (SINC_ZEROS / (2.0 * cutoff)).ceil() as usize;
        let points = 2 * half * TABLE_STEPS + 2;
        let table = (0..points)
            .map(|i| {
                let t = i as f64 / TABLE_STEPS as f64 - half as f64;
                kernel(t, cutoff, half as f64) as f32
            })
            .collect();
        Self {
            step,
            table,
            half,
            buf: vec![0.0; half],
            pos: half as f64,
        }
    }

    /// Resample `input`, appending to `out`. State carries across calls so
    /// chunk boundaries are seamless.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.step == 1.0 {
            out.extend_from_slice(input);
            return;
        }
        self.buf.extend_from_slice(input);
        let half = self.half as f64;
        while self.pos + half < self.buf.len() as f64 {
            let first = (self.pos - half).ceil().max(0.0) as usize;
            let last = (self.pos + half).floor() as usize;
            let (mut acc, mut weight) = (0.0f32, 0.0f32);
            // Position of `first` in the table, then one input sample per tap.
            let at = ((first as f64 - self.pos + half) * TABLE_STEPS as f64) as f32;
            for (k, &x) in self.buf[first..=last].iter().enumerate() {
                let p = at + (k * TABLE_STEPS) as f32;
                let (i, fr) = (p as usize, p.fract());
                let w = self.table[i] + (self.table[i + 1] - self.table[i]) * fr;
                acc += w * x;
                weight += w;
            }
            out.push(if weight.abs() > 1e-6 {
                acc / weight
            } else {
                0.0
            });
            self.pos += self.step;
        }
        // Drop what no later output sample reaches.
        let keep_from = ((self.pos - half).floor().max(0.0) as usize).min(self.buf.len());
        self.buf.drain(..keep_from);
        self.pos -= keep_from as f64;
    }
}

/// Low-pass sinc at `fc` (cycles per sample), Blackman window of half-width `half`.
fn kernel(t: f64, fc: f64, half: f64) -> f64 {
    use std::f64::consts::PI;
    let x = 2.0 * fc * t;
    let sinc = if x.abs() < 1e-12 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    };
    let r = (t / half + 1.0) / 2.0;
    let window = 0.42 - 0.5 * (2.0 * PI * r).cos() + 0.08 * (4.0 * PI * r).cos();
    sinc * window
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
        let mut r = Resampler::new(16_000, 16_000);
        let mut out = vec![];
        for chunk in input.chunks(37) {
            r.process(chunk, &mut out);
        }
        assert_eq!(out, input);
    }

    fn resample(from: u32, to: u32, input: &[f32]) -> Vec<f32> {
        let mut r = Resampler::new(from, to);
        let mut out = vec![];
        for chunk in input.chunks(480) {
            r.process(chunk, &mut out);
        }
        out
    }

    #[test]
    fn resampler_48k_to_16k_tracks_a_sine_across_chunks() {
        let freq = 440.0f32;
        let sine = |t: f32| (2.0 * PI * freq * t).sin();
        let input: Vec<f32> = (0..48_000).map(|i| sine(i as f32 / 48_000.0)).collect();
        let out = resample(48_000, 16_000, &input);
        // About 1 ms is held back to look ahead.
        assert!((16_000 - out.len() as i64) <= 20, "len {}", out.len());
        // Away from the very start, where the input was silence.
        for (k, s) in out.iter().enumerate().skip(20) {
            let expected = sine(k as f32 / 16_000.0);
            assert!((s - expected).abs() < 0.01, "sample {k}: {s} vs {expected}");
        }
    }

    #[test]
    fn resampler_removes_what_would_fold_over_the_voice() {
        // 12 kHz cannot exist at 16 kHz: kept, it would come back as 4 kHz.
        let input: Vec<f32> = (0..48_000)
            .map(|i| (2.0 * PI * 12_000.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();
        let out = resample(48_000, 16_000, &input);
        assert!(rms(&out[100..]) < 0.005, "rms {}", rms(&out[100..]));
        // While the voice band goes through.
        let voice: Vec<f32> = (0..48_000)
            .map(|i| (2.0 * PI * 3_000.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();
        let out = resample(48_000, 16_000, &voice);
        assert!((rms(&out[100..]) - 0.5 / 2f32.sqrt()).abs() < 0.01);
    }

    #[test]
    fn resampler_44100_to_16k_length() {
        let out = resample(44_100, 16_000, &[0.0; 44_100]);
        assert!((16_000 - out.len() as i64) <= 20, "len {}", out.len());
        // And up from a low-rate microphone.
        let out = resample(8_000, 16_000, &[0.0; 8_000]);
        assert!((16_000 - out.len() as i64) <= 40, "len {}", out.len());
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
