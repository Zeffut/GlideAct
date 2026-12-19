//! GlideAct voice input.
//!
//! Pipeline: microphone ([`mic`], cpal on a dedicated thread) → mono 16 kHz
//! 20 ms frames ([`audio`]) → energy VAD with pre-roll ([`vad`]) → in-memory
//! WAV ([`wav`]) → speech-to-text ([`stt`]), orchestrated by [`session`].
//!
//! Latency trick: while the user is still talking, the audio captured so far
//! is transcribed every ~700 ms and emitted as [`VoiceEvent::Partial`], so the
//! app can observe the screen and warm up models before the utterance ends.

pub mod audio;
#[cfg(feature = "mic")]
pub mod mic;
pub mod session;
pub mod stt;
pub mod vad;
pub mod wav;

pub use session::{Mode, VoiceEvent, VoiceSession};
pub use stt::{clean_transcript, OpenAiCompatibleStt, SpeechToText};
