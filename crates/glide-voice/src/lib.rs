//! GlideAct voice input.
//!
//! Pipeline: microphone ([`mic`], cpal on a dedicated thread) → mono 16 kHz
//! 20 ms frames ([`audio`]) → energy VAD with pre-roll ([`vad`]) → in-memory
//! WAV ([`wav`]) → speech-to-text ([`stt`]), orchestrated by [`session`].
//!
//! Latency trick: while the user is still talking, the audio captured so far
//! is transcribed every ~700 ms and emitted as [`VoiceEvent::Partial`], so the
//! app can observe the screen and warm up models before the utterance ends,
//! and [`Stabilizer`] tells which of those words are safe to start acting on.

pub mod audio;
#[cfg(feature = "mic")]
pub mod mic;
pub mod session;
pub mod stable;
pub mod stt;
pub mod vad;
pub mod wav;
#[cfg(target_os = "macos")]
pub mod whisper;

pub use session::{Mode, VoiceEvent, VoiceSession};
pub use stable::{meaningful_words, sounds_unfinished, Stabilizer};
pub use stt::{clean_transcript, OpenAiCompatibleStt, SpeechToText};
#[cfg(target_os = "macos")]
pub use whisper::LocalWhisper;
