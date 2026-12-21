//! Energy-based voice activity detection with hysteresis and pre-roll.
//!
//! * Speech **starts** once the frame RMS stays at or above `threshold` for
//!   `start_ms` (≈60 ms) in a row.
//! * While in speech, a frame only counts as silence below a *lower* level
//!   (`threshold * release_ratio`), so soft syllables don't split an utterance.
//! * Speech **ends** after `end_ms` of consecutive silence.
//! * On start, the last `preroll_ms` of audio before the trigger (plus the
//!   trigger frames themselves) is returned so the first syllable isn't cut.

use crate::audio::{frames_for_ms, rms};
use glide_core::config::VoiceConfig;
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VadConfig {
    pub threshold: f32,
    /// Fraction of `threshold` under which a frame counts as silence during speech.
    pub release_ratio: f32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub preroll_ms: u64,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            threshold: 0.015,
            release_ratio: 0.5,
            start_ms: 60,
            end_ms: 600,
            preroll_ms: 200,
        }
    }
}

impl VadConfig {
    pub fn from_voice(cfg: &VoiceConfig) -> Self {
        Self {
            threshold: cfg.vad_threshold,
            end_ms: cfg.end_of_speech_ms,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VadOutput {
    /// No speech; the frame was only kept for pre-roll.
    Silence,
    /// Speech started. `audio` = pre-roll + the frames that triggered the start
    /// (including the current one). The caller starts its utterance with it.
    Start { audio: Vec<f32> },
    /// Inside an utterance: the caller appends the current frame.
    Speech,
    /// The utterance ended on this frame (the frame is trailing silence, the
    /// caller may append or drop it). `trailing_silence_frames` frames at the
    /// end of the utterance (including this one) were silence.
    End { trailing_silence_frames: usize },
}

#[derive(Debug, Clone)]
pub struct Vad {
    cfg: VadConfig,
    start_frames: usize,
    end_frames: usize,
    history: VecDeque<Vec<f32>>,
    history_cap: usize,
    in_speech: bool,
    above_run: usize,
    below_run: usize,
}

impl Vad {
    pub fn new(cfg: VadConfig) -> Self {
        let start_frames = frames_for_ms(cfg.start_ms).max(1);
        let end_frames = frames_for_ms(cfg.end_ms).max(1);
        let history_cap = frames_for_ms(cfg.preroll_ms) + start_frames;
        Self {
            cfg,
            start_frames,
            end_frames,
            history: VecDeque::with_capacity(history_cap + 1),
            history_cap,
            in_speech: false,
            above_run: 0,
            below_run: 0,
        }
    }

    pub fn config(&self) -> &VadConfig {
        &self.cfg
    }

    pub fn in_speech(&self) -> bool {
        self.in_speech
    }

    /// How long a silence ends the utterance from now on: longer while the
    /// sentence sounds unfinished.
    pub fn set_end_ms(&mut self, ms: u64) {
        self.end_frames = frames_for_ms(ms).max(1);
    }

    /// Silent frames in a row at the end of the current utterance.
    pub fn silent_frames(&self) -> usize {
        self.below_run
    }

    /// Forget any state (e.g. after push-to-talk took over).
    pub fn reset(&mut self) {
        self.history.clear();
        self.in_speech = false;
        self.above_run = 0;
        self.below_run = 0;
    }

    /// Feed one frame.
    pub fn push(&mut self, frame: &[f32]) -> VadOutput {
        let level = rms(frame);
        if self.in_speech {
            if level < self.cfg.threshold * self.cfg.release_ratio {
                self.below_run += 1;
                if self.below_run >= self.end_frames {
                    let trailing = self.below_run;
                    self.in_speech = false;
                    self.below_run = 0;
                    self.above_run = 0;
                    self.history.clear();
                    return VadOutput::End {
                        trailing_silence_frames: trailing,
                    };
                }
            } else {
                self.below_run = 0;
            }
            return VadOutput::Speech;
        }

        self.history.push_back(frame.to_vec());
        while self.history.len() > self.history_cap {
            self.history.pop_front();
        }
        if level >= self.cfg.threshold {
            self.above_run += 1;
            if self.above_run >= self.start_frames {
                self.in_speech = true;
                self.above_run = 0;
                self.below_run = 0;
                let audio = self.history.drain(..).flatten().collect();
                return VadOutput::Start { audio };
            }
        } else {
            self.above_run = 0;
        }
        VadOutput::Silence
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::FRAME_LEN;

    fn frame(level: f32) -> Vec<f32> {
        // Square wave: RMS == level.
        (0..FRAME_LEN)
            .map(|i| if i % 2 == 0 { level } else { -level })
            .collect()
    }

    fn vad() -> Vad {
        Vad::new(VadConfig {
            threshold: 0.1,
            release_ratio: 0.5,
            start_ms: 60,
            end_ms: 200,
            preroll_ms: 100,
        })
    }

    #[test]
    fn needs_sustained_energy_to_start() {
        let mut v = vad();
        assert_eq!(v.push(&frame(0.5)), VadOutput::Silence);
        assert_eq!(v.push(&frame(0.5)), VadOutput::Silence);
        assert_eq!(v.push(&frame(0.0)), VadOutput::Silence); // run broken
        assert_eq!(v.push(&frame(0.5)), VadOutput::Silence);
        assert_eq!(v.push(&frame(0.5)), VadOutput::Silence);
        assert!(matches!(v.push(&frame(0.5)), VadOutput::Start { .. }));
        assert!(v.in_speech());
    }

    #[test]
    fn start_includes_preroll() {
        let mut v = vad();
        // 10 silent frames carrying a marker value, then speech.
        for i in 0..10 {
            let mut f = frame(0.0);
            f[0] = i as f32 * 0.001;
            v.push(&f);
        }
        v.push(&frame(0.5));
        v.push(&frame(0.5));
        let VadOutput::Start { audio } = v.push(&frame(0.5)) else {
            panic!("no start")
        };
        // 100 ms pre-roll (5 frames) + 3 trigger frames.
        assert_eq!(audio.len(), 8 * FRAME_LEN);
        // Oldest pre-roll frame is silent frame #5.
        assert!((audio[0] - 0.005).abs() < 1e-6);
        assert_eq!(audio[7 * FRAME_LEN], 0.5);
    }

    #[test]
    fn ends_after_silence_with_hysteresis() {
        let mut v = vad();
        for _ in 0..3 {
            v.push(&frame(0.5));
        }
        assert!(v.in_speech());
        // 0.07 is below the start threshold but above the release level (0.05):
        // still speech, no matter how long.
        for _ in 0..50 {
            assert_eq!(v.push(&frame(0.07)), VadOutput::Speech);
        }
        // 200 ms of real silence (10 frames) ends it.
        for _ in 0..9 {
            assert_eq!(v.push(&frame(0.01)), VadOutput::Speech);
        }
        assert_eq!(
            v.push(&frame(0.01)),
            VadOutput::End {
                trailing_silence_frames: 10
            }
        );
        assert!(!v.in_speech());
    }

    #[test]
    fn short_dip_does_not_end_speech() {
        let mut v = vad();
        for _ in 0..3 {
            v.push(&frame(0.5));
        }
        for _ in 0..9 {
            v.push(&frame(0.0));
        }
        assert_eq!(v.push(&frame(0.5)), VadOutput::Speech); // resets the silence run
        for _ in 0..9 {
            assert_eq!(v.push(&frame(0.0)), VadOutput::Speech);
        }
        assert!(matches!(v.push(&frame(0.0)), VadOutput::End { .. }));
    }

    #[test]
    fn restarts_after_end() {
        let mut v = vad();
        for _ in 0..3 {
            v.push(&frame(0.5));
        }
        for _ in 0..10 {
            v.push(&frame(0.0));
        }
        assert!(!v.in_speech());
        v.push(&frame(0.5));
        v.push(&frame(0.5));
        let VadOutput::Start { audio } = v.push(&frame(0.5)) else {
            panic!()
        };
        // History was cleared on end: only the 3 trigger frames are available.
        assert_eq!(audio.len(), 3 * FRAME_LEN);
    }

    #[test]
    fn from_voice_config() {
        let c = VadConfig::from_voice(&VoiceConfig::default());
        assert_eq!(c.threshold, 0.015);
        assert_eq!(c.end_ms, 600);
        assert_eq!(c.preroll_ms, 200);
    }
}
