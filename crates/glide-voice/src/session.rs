//! Voice session: frames in, [`VoiceEvent`]s out.
//!
//! The session logic only consumes a channel of 16 kHz mono 20 ms frames, so
//! it runs identically on the real microphone ([`VoiceSession::start`], feature
//! `mic`) and on any other source ([`VoiceSession::with_source`], used by tests).
//!
//! Two modes:
//! * [`Mode::HandsFree`]: the VAD decides where utterances start and end.
//! * [`Mode::PushToTalk`]: [`VoiceSession::begin`] / [`VoiceSession::end`]
//!   (driven by the hotkey) delimit the utterance.
//!
//! While an utterance is in progress, the audio so far is transcribed every
//! `partial_interval_ms` in the background and emitted as
//! [`VoiceEvent::Partial`]. At most one partial request is in flight; results
//! for an utterance that already ended are discarded.
//!
//! Hands-free, the final transcription starts at the first short silence
//! instead of waiting for the one that ends the utterance. If the user goes
//! on talking it is dropped, otherwise it is ready when the utterance ends.

use crate::audio::{frames_for_ms, rms, FRAME_LEN, SAMPLE_RATE};

/// Extra silence before ending an utterance that sounds cut short.
const UNFINISHED_EXTRA_MS: u64 = 900;
use crate::stt::{clean_transcript, SpeechToText};
use crate::vad::{Vad, VadConfig, VadOutput};
use crate::wav::encode_wav;
use glide_core::config::VoiceConfig;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    HandsFree,
    PushToTalk,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VoiceEvent {
    /// Input level (RMS, 0..1), ~25 times per second. Dropped if the consumer lags.
    Level(f32),
    SpeechStarted,
    /// Transcript of the utterance so far (may still change).
    Partial {
        text: String,
    },
    /// The user has just gone quiet: a quick transcript of all they said. Most
    /// often it is the whole sentence; `Final` follows with the careful one,
    /// or `Partial`s if they go on.
    Pause {
        text: String,
    },
    /// The user goes on after a `Pause`, in the same sentence.
    Resumed,
    /// Transcript of a complete utterance.
    Final {
        text: String,
    },
    /// The utterance ended but contained no usable speech (too short, empty or
    /// a known hallucination). Lets the UI leave its "listening" state.
    NoSpeech,
    Error(String),
    /// The session ended; no more events follow.
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionOptions {
    pub mode: Mode,
    pub vad: VadConfig,
    /// Language hint for the STT (`None` = backend default).
    pub language: Option<String>,
    pub partial_interval_ms: u64,
    /// Emit [`VoiceEvent::Pause`]: one more transcription per silence.
    pub quick_pause: bool,
    /// Utterances shorter than this are dropped without calling the STT.
    pub min_utterance_ms: u64,
    /// Utterances are force-ended after this long.
    pub max_utterance_ms: u64,
    /// Silence kept at the end of a hands-free utterance (the rest is trimmed
    /// to upload less audio).
    pub keep_trailing_silence_ms: u64,
    /// Emit a `Level` event every N frames.
    pub level_every_frames: usize,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            mode: Mode::HandsFree,
            vad: VadConfig::default(),
            language: None,
            partial_interval_ms: 700,
            quick_pause: false,
            min_utterance_ms: 250,
            max_utterance_ms: 30_000,
            keep_trailing_silence_ms: 200,
            level_every_frames: 2,
        }
    }
}

impl SessionOptions {
    pub fn from_config(cfg: &VoiceConfig, mode: Mode) -> Self {
        let lang = cfg.stt.language.trim();
        Self {
            mode,
            vad: VadConfig::from_voice(cfg),
            language: (!lang.is_empty()).then(|| lang.to_string()),
            // On this Mac a partial costs nothing but time, and the sooner the
            // first words are known, the sooner the agent starts on them.
            partial_interval_ms: match cfg.stt.engine {
                glide_core::config::SttEngine::Local => 400,
                glide_core::config::SttEngine::Api => 700,
            },
            quick_pause: cfg.stt.engine == glide_core::config::SttEngine::Local,
            // The sooner the silence counts, the sooner the agent starts.
            keep_trailing_silence_ms: 160,
            ..Self::default()
        }
    }
}

#[derive(Debug)]
enum Control {
    Begin,
    End,
    Stop,
}

/// A running voice session. Dropping it stops the session and releases the mic.
pub struct VoiceSession {
    ctrl: mpsc::UnboundedSender<Control>,
    task: Option<JoinHandle<()>>,
    #[cfg(feature = "mic")]
    mic: Option<crate::mic::MicCapture>,
}

impl std::fmt::Debug for VoiceSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceSession").finish_non_exhaustive()
    }
}

const EVENT_CAPACITY: usize = 64;

impl VoiceSession {
    /// Capture the default microphone. Must be called within a tokio runtime.
    #[cfg(feature = "mic")]
    pub fn start(
        cfg: &VoiceConfig,
        stt: Arc<dyn SpeechToText>,
        mode: Mode,
    ) -> glide_core::Result<(Self, mpsc::Receiver<VoiceEvent>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mic = crate::mic::MicCapture::start(tx)?;
        let (mut session, events) =
            Self::with_source(rx, SessionOptions::from_config(cfg, mode), stt);
        session.mic = Some(mic);
        Ok((session, events))
    }

    /// Run a session over an arbitrary source of 16 kHz mono frames of
    /// [`FRAME_LEN`] samples. When the source closes, the current utterance is
    /// finalised, pending transcriptions complete, then `Stopped` is emitted.
    /// Must be called within a tokio runtime.
    pub fn with_source(
        frames: mpsc::UnboundedReceiver<Vec<f32>>,
        opts: SessionOptions,
        stt: Arc<dyn SpeechToText>,
    ) -> (Self, mpsc::Receiver<VoiceEvent>) {
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::channel(EVENT_CAPACITY);
        let task = tokio::spawn(run(Core::new(opts, stt, ev_tx), frames, ctrl_rx));
        let session = Self {
            ctrl: ctrl_tx,
            task: Some(task),
            #[cfg(feature = "mic")]
            mic: None,
        };
        (session, ev_rx)
    }

    /// Push-to-talk: start an utterance (hotkey pressed). Ignored in hands-free mode.
    pub fn begin(&self) {
        let _ = self.ctrl.send(Control::Begin);
    }

    /// Push-to-talk: end the utterance and transcribe it (hotkey released).
    /// In hands-free mode, ends the current utterance now instead of waiting
    /// for the VAD.
    pub fn end(&self) {
        let _ = self.ctrl.send(Control::End);
    }

    /// Current microphone level, if capturing from the real microphone.
    pub fn mic_level(&self) -> Option<f32> {
        #[cfg(feature = "mic")]
        if let Some(m) = &self.mic {
            return Some(m.level());
        }
        None
    }

    /// Stop the session: releases the mic, cancels in-flight transcriptions and
    /// emits `Stopped`. Idempotent.
    pub fn stop(&mut self) {
        #[cfg(feature = "mic")]
        if let Some(mut m) = self.mic.take() {
            m.stop();
        }
        let _ = self.ctrl.send(Control::Stop);
    }

    /// Stop and wait for the session task to finish.
    pub async fn shutdown(mut self) {
        self.stop();
        if let Some(t) = self.task.take() {
            let _ = t.await;
        }
    }
}

impl Drop for VoiceSession {
    fn drop(&mut self) {
        self.stop();
    }
}

enum SttResult {
    Partial {
        id: u64,
        text: glide_core::Result<String>,
    },
    Pause {
        id: u64,
        text: String,
    },
    Final {
        text: glide_core::Result<String>,
    },
}

struct Utterance {
    id: u64,
    samples: Vec<f32>,
    last_partial_launch: usize,
    last_partial_text: Option<String>,
    /// Transcription started at a silence, and the number of samples it covers.
    early: Option<(usize, JoinHandle<glide_core::Result<String>>)>,
    /// A `Pause` was sent and nothing was said since.
    paused: bool,
}

impl Drop for Utterance {
    fn drop(&mut self) {
        if let Some((_, t)) = self.early.take() {
            t.abort();
        }
    }
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Core {
    opts: SessionOptions,
    stt: Arc<dyn SpeechToText>,
    events: mpsc::Sender<VoiceEvent>,
    results_tx: mpsc::UnboundedSender<SttResult>,
    results_rx: mpsc::UnboundedReceiver<SttResult>,
    vad: Vad,
    ptt_preroll: VecDeque<Vec<f32>>,
    preroll_frames: usize,
    utt: Option<Utterance>,
    next_id: u64,
    partial_task: Option<JoinHandle<()>>,
    final_tasks: Vec<JoinHandle<()>>,
    pending_finals: usize,
    level_max: f32,
    level_count: usize,
}

impl Core {
    fn new(
        opts: SessionOptions,
        stt: Arc<dyn SpeechToText>,
        events: mpsc::Sender<VoiceEvent>,
    ) -> Self {
        let (results_tx, results_rx) = mpsc::unbounded_channel();
        Self {
            vad: Vad::new(opts.vad),
            preroll_frames: frames_for_ms(opts.vad.preroll_ms),
            opts,
            stt,
            events,
            results_tx,
            results_rx,
            ptt_preroll: VecDeque::new(),
            utt: None,
            next_id: 0,
            partial_task: None,
            final_tasks: Vec::new(),
            pending_finals: 0,
            level_max: 0.0,
            level_count: 0,
        }
    }

    async fn emit(&self, ev: VoiceEvent) {
        let _ = self.events.send(ev).await;
    }

    fn samples_for_ms(ms: u64) -> usize {
        frames_for_ms(ms) * FRAME_LEN
    }

    async fn on_frame(&mut self, frame: Vec<f32>) {
        self.level_max = self.level_max.max(rms(&frame));
        self.level_count += 1;
        if self.level_count >= self.opts.level_every_frames.max(1) {
            // Never block the audio path on a slow consumer.
            let _ = self.events.try_send(VoiceEvent::Level(self.level_max));
            self.level_max = 0.0;
            self.level_count = 0;
        }

        match self.opts.mode {
            Mode::HandsFree => match self.vad.push(&frame) {
                VadOutput::Silence => {}
                VadOutput::Start { audio } => {
                    tracing::debug!("voice: speech started");
                    if self.utt.is_none() {
                        self.start_utterance(audio).await;
                    }
                }
                VadOutput::Speech => {
                    self.append(&frame).await;
                    let quiet = self.vad.silent_frames() > 0;
                    let paused = self.utt.as_mut().map(|u| &mut u.paused);
                    if !quiet && paused.is_some_and(std::mem::take) {
                        self.emit(VoiceEvent::Resumed).await;
                    }
                    self.maybe_early_final();
                }
                VadOutput::End {
                    trailing_silence_frames,
                } => {
                    tracing::debug!(
                        silence_ms = trailing_silence_frames as u64 * crate::audio::FRAME_MS as u64,
                        "voice: speech ended"
                    );
                    if let Some(u) = self.utt.as_mut() {
                        // Frames appended as speech include trailing - 1 silent ones.
                        let keep = frames_for_ms(self.opts.keep_trailing_silence_ms);
                        let drop_frames = trailing_silence_frames
                            .saturating_sub(1)
                            .saturating_sub(keep);
                        let new_len = u.samples.len().saturating_sub(drop_frames * FRAME_LEN);
                        u.samples.truncate(new_len);
                    }
                    self.finalize().await;
                }
            },
            Mode::PushToTalk => {
                if self.utt.is_some() {
                    self.append(&frame).await;
                } else {
                    self.ptt_preroll.push_back(frame);
                    while self.ptt_preroll.len() > self.preroll_frames {
                        self.ptt_preroll.pop_front();
                    }
                }
            }
        }
    }

    async fn start_utterance(&mut self, initial: Vec<f32>) {
        let id = self.next_id;
        self.next_id += 1;
        self.vad.set_end_ms(self.opts.vad.end_ms);
        let mut samples = Vec::with_capacity(SAMPLE_RATE as usize * 5);
        samples.extend_from_slice(&initial);
        self.utt = Some(Utterance {
            id,
            samples,
            last_partial_launch: 0,
            last_partial_text: None,
            early: None,
            paused: false,
        });
        self.emit(VoiceEvent::SpeechStarted).await;
        self.maybe_partial();
    }

    async fn append(&mut self, frame: &[f32]) {
        let Some(u) = self.utt.as_mut() else { return };
        u.samples.extend_from_slice(frame);
        if u.samples.len() >= Self::samples_for_ms(self.opts.max_utterance_ms) {
            tracing::debug!("utterance reached max length, finalising");
            self.finalize().await;
            self.vad.reset();
            return;
        }
        self.maybe_partial();
    }

    fn maybe_partial(&mut self) {
        let interval = Self::samples_for_ms(self.opts.partial_interval_ms);
        let Some(u) = self.utt.as_mut() else { return };
        let final_started = u.early.is_some();
        if interval == 0 || final_started || u.samples.len() < u.last_partial_launch + interval {
            return;
        }
        if self.partial_task.as_ref().is_some_and(|t| !t.is_finished()) {
            return; // one partial in flight at a time; try again next frame
        }
        u.last_partial_launch = u.samples.len();
        let (id, wav) = (u.id, encode_wav(&u.samples, SAMPLE_RATE));
        let (stt, tx, lang) = (
            self.stt.clone(),
            self.results_tx.clone(),
            self.opts.language.clone(),
        );
        let audio_ms = u.samples.len() as u64 * 1000 / SAMPLE_RATE as u64;
        self.partial_task = Some(tokio::spawn(async move {
            let t = std::time::Instant::now();
            let text = stt.transcribe_partial(wav, lang.as_deref()).await;
            let ms = t.elapsed().as_millis() as u64;
            match &text {
                Ok(text) => tracing::debug!(audio_ms, ms, "voice: partial {text:?}"),
                Err(e) => tracing::debug!(audio_ms, ms, "voice: partial failed: {e}"),
            }
            let _ = tx.send(SttResult::Partial { id, text });
        }));
    }

    /// Start the final transcription as soon as the audio it would get is
    /// complete, without waiting for the end of the silence.
    fn maybe_early_final(&mut self) {
        let silent = self.vad.silent_frames();
        let least = Self::samples_for_ms(self.opts.min_utterance_ms);
        let Some(u) = self.utt.as_mut() else { return };
        if silent == 0 {
            if let Some((_, t)) = u.early.take() {
                t.abort();
            }
        }
        let keep = frames_for_ms(self.opts.keep_trailing_silence_ms).max(1);
        if silent != keep || u.samples.len() < least {
            return;
        }
        if let Some(t) = self.partial_task.take() {
            t.abort();
        }
        let wav = encode_wav(&u.samples, SAMPLE_RATE);
        let (stt, lang) = (self.stt.clone(), self.opts.language.clone());
        let quick = self
            .opts
            .quick_pause
            .then(|| (u.id, self.results_tx.clone()));
        let task = tokio::spawn(async move {
            if let Some((id, tx)) = quick {
                let t = std::time::Instant::now();
                if let Ok(text) = stt.transcribe_partial(wav.clone(), lang.as_deref()).await {
                    let ms = t.elapsed().as_millis() as u64;
                    tracing::debug!(ms, "voice: pause {text:?}");
                    let _ = tx.send(SttResult::Pause { id, text });
                }
            }
            stt.transcribe(wav, lang.as_deref()).await
        });
        u.early = Some((u.samples.len(), task));
    }

    async fn finalize(&mut self) {
        let Some(mut u) = self.utt.take() else { return };
        if let Some(t) = self.partial_task.take() {
            t.abort();
        }
        if u.samples.len() < Self::samples_for_ms(self.opts.min_utterance_ms) {
            tracing::debug!("voice: too short to be speech");
            self.emit(VoiceEvent::NoSpeech).await;
            return;
        }
        let early = u.early.take().and_then(|(len, task)| {
            if len == u.samples.len() {
                return Some(AbortOnDrop(task));
            }
            task.abort();
            None
        });
        let wav = encode_wav(&u.samples, SAMPLE_RATE);
        let (stt, tx, lang) = (
            self.stt.clone(),
            self.results_tx.clone(),
            self.opts.language.clone(),
        );
        self.pending_finals += 1;
        self.final_tasks.retain(|t| !t.is_finished());
        let audio_ms = u.samples.len() as u64 * 1000 / SAMPLE_RATE as u64;
        self.final_tasks.push(tokio::spawn(async move {
            let t = std::time::Instant::now();
            let early_used = early.is_some();
            let ready = match early {
                Some(mut t) => (&mut t.0).await.ok(),
                None => None,
            };
            let text = match ready {
                Some(Ok(text)) => Ok(text),
                _ => stt.transcribe(wav, lang.as_deref()).await,
            };
            let ms = t.elapsed().as_millis() as u64;
            match &text {
                Ok(text) => tracing::info!(audio_ms, ms, early_used, "voice: final {text:?}"),
                Err(e) => tracing::warn!(audio_ms, ms, "voice: final failed: {e}"),
            }
            let _ = tx.send(SttResult::Final { text });
        }));
    }

    async fn on_result(&mut self, res: SttResult) {
        match res {
            SttResult::Partial { id, text } => {
                let Some(u) = self.utt.as_mut().filter(|u| u.id == id) else {
                    return;
                };
                match text {
                    Ok(t) => {
                        if let Some(t) = clean_transcript(&t) {
                            if u.last_partial_text.as_deref() != Some(t.as_str()) {
                                // "Va sur le Discord de…" — a pause there is
                                // the user thinking, not the end.
                                let base = self.opts.vad.end_ms;
                                let unfinished = crate::sounds_unfinished(&t);
                                if unfinished {
                                    tracing::debug!("voice: sounds unfinished, waiting longer");
                                }
                                self.vad.set_end_ms(match unfinished {
                                    true => base + UNFINISHED_EXTRA_MS,
                                    false => base,
                                });
                                u.last_partial_text = Some(t.clone());
                                self.emit(VoiceEvent::Partial { text: t }).await;
                            }
                        }
                    }
                    Err(e) => tracing::debug!("partial transcription failed: {e}"),
                }
            }
            SttResult::Pause { id, text } => {
                let Some(text) = clean_transcript(&text) else {
                    return;
                };
                let unfinished = crate::sounds_unfinished(&text);
                let quiet = match self.utt.as_mut().filter(|u| u.id == id) {
                    Some(u) => {
                        u.last_partial_text = Some(text.clone());
                        let extra = if unfinished { UNFINISHED_EXTRA_MS } else { 0 };
                        self.vad.set_end_ms(self.opts.vad.end_ms + extra);
                        self.vad.silent_frames() > 0
                    }
                    // Ended meanwhile, and its final transcript is on its way.
                    None => self.utt.is_none() && self.pending_finals > 0 && id + 1 == self.next_id,
                };
                if quiet && !unfinished {
                    if let Some(u) = self.utt.as_mut() {
                        u.paused = true;
                    }
                    self.emit(VoiceEvent::Pause { text }).await;
                } else if self.utt.is_some() {
                    self.emit(VoiceEvent::Partial { text }).await;
                }
            }
            SttResult::Final { text } => {
                self.pending_finals = self.pending_finals.saturating_sub(1);
                let ev = match text {
                    Ok(t) => match clean_transcript(&t) {
                        Some(text) => VoiceEvent::Final { text },
                        None => {
                            tracing::info!("voice: dropped as noise or hallucination: {t:?}");
                            VoiceEvent::NoSpeech
                        }
                    },
                    Err(e) => VoiceEvent::Error(e.to_string()),
                };
                self.emit(ev).await;
            }
        }
    }

    async fn on_control(&mut self, c: Control) {
        match (c, self.opts.mode) {
            (Control::Begin, Mode::PushToTalk) => {
                if self.utt.is_none() {
                    let preroll: Vec<f32> = self.ptt_preroll.drain(..).flatten().collect();
                    self.start_utterance(preroll).await;
                }
            }
            (Control::Begin, Mode::HandsFree) => {}
            (Control::End, _) => {
                self.finalize().await;
                self.vad.reset();
            }
            (Control::Stop, _) => {}
        }
    }

    fn abort_all(&mut self) {
        if let Some(t) = self.partial_task.take() {
            t.abort();
        }
        for t in self.final_tasks.drain(..) {
            t.abort();
        }
    }
}

async fn run(
    mut core: Core,
    mut frames: mpsc::UnboundedReceiver<Vec<f32>>,
    mut ctrl: mpsc::UnboundedReceiver<Control>,
) {
    let mut source_open = true;
    loop {
        tokio::select! {
            biased;
            c = ctrl.recv() => match c {
                None | Some(Control::Stop) => {
                    core.abort_all();
                    break;
                }
                Some(c) => core.on_control(c).await,
            },
            Some(r) = core.results_rx.recv() => core.on_result(r).await,
            f = frames.recv(), if source_open => match f {
                Some(f) => core.on_frame(f).await,
                None => {
                    source_open = false;
                    core.finalize().await;
                }
            },
        }
        if !source_open && core.pending_finals == 0 {
            break;
        }
    }
    core.emit(VoiceEvent::Stopped).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Fake STT: records the number of samples of every request and answers
    /// with `reply(call_index, samples)` after `delay(call_index)`.
    struct FakeStt {
        calls: Mutex<Vec<usize>>,
        reply: Box<dyn Fn(usize, usize) -> glide_core::Result<String> + Send + Sync>,
        delay: Box<dyn Fn(usize) -> Duration + Send + Sync>,
    }

    impl FakeStt {
        fn new(
            reply: impl Fn(usize, usize) -> glide_core::Result<String> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(vec![]),
                reply: Box::new(reply),
                delay: Box::new(|_| Duration::ZERO),
            })
        }

        fn with_delay(
            reply: impl Fn(usize, usize) -> glide_core::Result<String> + Send + Sync + 'static,
            delay: impl Fn(usize) -> Duration + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(vec![]),
                reply: Box::new(reply),
                delay: Box::new(delay),
            })
        }

        fn calls(&self) -> Vec<usize> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SpeechToText for FakeStt {
        async fn transcribe(
            &self,
            wav: Vec<u8>,
            _language: Option<&str>,
        ) -> glide_core::Result<String> {
            let samples = (wav.len() - 44) / 2;
            let idx = {
                let mut c = self.calls.lock().unwrap();
                c.push(samples);
                c.len() - 1
            };
            let d = (self.delay)(idx);
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
            (self.reply)(idx, samples)
        }
    }

    fn frame(level: f32) -> Vec<f32> {
        (0..FRAME_LEN)
            .map(|i| if i % 2 == 0 { level } else { -level })
            .collect()
    }

    fn opts(mode: Mode) -> SessionOptions {
        SessionOptions {
            mode,
            vad: VadConfig {
                threshold: 0.1,
                release_ratio: 0.5,
                start_ms: 60,
                end_ms: 600,
                preroll_ms: 200,
            },
            ..SessionOptions::default()
        }
    }

    /// Feed frames in real-time steps (paused clock: instant, deterministic).
    async fn feed(tx: &mpsc::UnboundedSender<Vec<f32>>, level: f32, n: usize) {
        for _ in 0..n {
            tx.send(frame(level)).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn collect(mut rx: mpsc::Receiver<VoiceEvent>) -> Vec<VoiceEvent> {
        let mut out = vec![];
        while let Some(ev) = rx.recv().await {
            let stop = ev == VoiceEvent::Stopped;
            if !matches!(ev, VoiceEvent::Level(_)) {
                out.push(ev);
            }
            if stop {
                break;
            }
        }
        out
    }

    #[tokio::test(start_paused = true)]
    async fn hands_free_partials_then_final_with_trimmed_tail() {
        let stt = FakeStt::new(|i, n| {
            Ok(if i == 0 {
                "ouvre".into()
            } else {
                format!("ouvre safari {n}")
            })
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let (_s, events) = VoiceSession::with_source(rx, opts(Mode::HandsFree), stt.clone());
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.0, 20).await;
        feed(&tx, 0.5, 60).await; // 1.2 s of speech
        feed(&tx, 0.0, 40).await; // > 600 ms silence ends it
        drop(tx);
        let evs = collector.await.unwrap();

        // Utterance = 10 pre-roll + 60 speech + 10 kept trailing silence frames.
        let final_samples = (10 + 60 + 10) * FRAME_LEN;
        let calls = stt.calls();
        assert_eq!(*calls.last().unwrap(), final_samples, "calls: {calls:?}");
        assert!(calls.len() >= 2, "expected at least one partial: {calls:?}");
        assert_eq!(
            calls[0],
            35 * FRAME_LEN,
            "first partial after 700 ms of audio"
        );

        assert_eq!(evs[0], VoiceEvent::SpeechStarted);
        assert_eq!(
            evs[1],
            VoiceEvent::Partial {
                text: "ouvre".into()
            }
        );
        let fin = evs
            .iter()
            .position(|e| matches!(e, VoiceEvent::Final { .. }))
            .unwrap();
        assert_eq!(
            evs[fin],
            VoiceEvent::Final {
                text: format!("ouvre safari {final_samples}")
            }
        );
        assert!(!evs[fin..]
            .iter()
            .any(|e| matches!(e, VoiceEvent::Partial { .. })));
        assert_eq!(evs.last(), Some(&VoiceEvent::Stopped));
    }

    /// A one-second pause: the end of a sentence, or the user thinking of
    /// what comes next ("va sur le Discord de Celeste SMP, … et dis-moi").
    async fn finals_around_a_pause(heard: &'static str) -> usize {
        let stt = FakeStt::new(move |_, _| Ok(heard.into()));
        let (tx, rx) = mpsc::unbounded_channel();
        let (_s, events) = VoiceSession::with_source(rx, opts(Mode::HandsFree), stt);
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.0, 20).await;
        feed(&tx, 0.5, 60).await;
        feed(&tx, 0.0, 50).await; // 1 s
        feed(&tx, 0.5, 50).await;
        feed(&tx, 0.0, 100).await;
        drop(tx);
        let evs = collector.await.unwrap();
        evs.iter()
            .filter(|e| matches!(e, VoiceEvent::Final { .. }))
            .count()
    }

    #[tokio::test(start_paused = true)]
    async fn waits_longer_when_the_sentence_is_cut_short() {
        assert_eq!(
            finals_around_a_pause("va sur le Discord de Celeste SMP,").await,
            1
        );
        assert_eq!(finals_around_a_pause("ouvre Safari.").await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn final_is_ready_when_the_silence_ends() {
        // 300 ms per transcription, less than the 400 ms of silence left.
        let stt = FakeStt::with_delay(
            |_, n| Ok(format!("phrase {n}")),
            |_| Duration::from_millis(300),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            ..opts(Mode::HandsFree)
        };
        let (_s, mut events) = VoiceSession::with_source(rx, o, stt.clone());
        feed(&tx, 0.5, 30).await;
        feed(&tx, 0.0, 15).await; // a pause, long enough to start on
        feed(&tx, 0.5, 30).await; // but the user goes on
        let quiet = tokio::time::Instant::now();
        feed(&tx, 0.0, 30).await;
        let text = loop {
            match events.recv().await {
                Some(VoiceEvent::Final { text }) => break text,
                Some(VoiceEvent::Stopped) | None => panic!("no transcript"),
                _ => {}
            }
        };
        assert!(
            quiet.elapsed() <= Duration::from_millis(620),
            "{:?}",
            quiet.elapsed()
        );
        // The pause kept its full length, the end only its first 200 ms.
        let whole = (30 + 15 + 30 + 10) * FRAME_LEN;
        assert_eq!(text, format!("phrase {whole}"));
        assert_eq!(stt.calls().len(), 2, "one for the pause, one for the end");
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_gives_the_words_before_the_end() {
        let stt = FakeStt::with_delay(
            |_, _| Ok("ouvre Safari".into()),
            |_| Duration::from_millis(300),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            quick_pause: true,
            ..opts(Mode::HandsFree)
        };
        let (_s, mut events) = VoiceSession::with_source(rx, o, stt);
        feed(&tx, 0.5, 30).await;
        let quiet = tokio::time::Instant::now();
        tokio::spawn(async move { feed(&tx, 0.0, 60).await });
        let mut at = vec![];
        while let Some(e) = events.recv().await {
            match e {
                VoiceEvent::Pause { text } | VoiceEvent::Final { text } => {
                    assert_eq!(text, "ouvre Safari");
                    at.push(quiet.elapsed().as_millis());
                }
                VoiceEvent::Partial { .. } => panic!("not a pause"),
                _ => {}
            }
        }
        // 200 ms of silence and one transcription, then the careful one.
        assert!(at.len() == 2 && at[0] <= 520 && at[1] <= 820, "{at:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn going_on_after_a_pause_is_told_at_once() {
        let stt = FakeStt::new(|_, _| Ok("ouvre Safari".into()));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            quick_pause: true,
            ..opts(Mode::HandsFree)
        };
        let (_s, events) = VoiceSession::with_source(rx, o, stt);
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 30).await;
        feed(&tx, 0.0, 20).await;
        feed(&tx, 0.5, 30).await;
        feed(&tx, 0.0, 60).await;
        drop(tx);
        let evs = collector.await.unwrap();
        let kinds: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                VoiceEvent::Pause { .. } => Some("pause"),
                VoiceEvent::Resumed => Some("resumed"),
                VoiceEvent::Final { .. } => Some("final"),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["pause", "resumed", "pause", "final"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_sentence_cut_short_is_no_pause() {
        let stt = FakeStt::new(|_, _| Ok("va sur le".into()));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            quick_pause: true,
            ..opts(Mode::HandsFree)
        };
        let (_s, events) = VoiceSession::with_source(rx, o, stt);
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 30).await;
        feed(&tx, 0.0, 90).await;
        drop(tx);
        let evs = collector.await.unwrap();
        assert!(!evs.iter().any(|e| matches!(e, VoiceEvent::Pause { .. })));
    }

    #[tokio::test(start_paused = true)]
    async fn levels_are_reported() {
        let stt = FakeStt::new(|_, _| Ok("x".into()));
        let (tx, rx) = mpsc::unbounded_channel();
        let (_s, mut events) = VoiceSession::with_source(rx, opts(Mode::HandsFree), stt);
        feed(&tx, 0.05, 4).await;
        for _ in 0..2 {
            match events.recv().await {
                Some(VoiceEvent::Level(l)) => assert!((l - 0.05).abs() < 1e-4, "{l}"),
                other => panic!("expected a level, got {other:?}"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hallucination_becomes_no_speech() {
        let stt = FakeStt::new(|_, _| Ok(" Thank you. ".into()));
        let (tx, rx) = mpsc::unbounded_channel();
        let (_s, events) = VoiceSession::with_source(rx, opts(Mode::HandsFree), stt);
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 20).await;
        feed(&tx, 0.0, 40).await;
        drop(tx);
        let evs = collector.await.unwrap();
        assert_eq!(
            evs,
            vec![
                VoiceEvent::SpeechStarted,
                VoiceEvent::NoSpeech,
                VoiceEvent::Stopped
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn push_to_talk_uses_preroll_and_ignores_vad() {
        let stt = FakeStt::new(|_, n| Ok(format!("ferme l'onglet {n}")));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            ..opts(Mode::PushToTalk)
        };
        let (s, events) = VoiceSession::with_source(rx, o, stt.clone());
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 30).await; // loud but not talking: only pre-roll is kept
        s.begin();
        feed(&tx, 0.0, 50).await; // silence does not end a PTT utterance
        feed(&tx, 0.5, 20).await;
        s.end();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);
        let evs = collector.await.unwrap();
        let n = (10 + 50 + 20) * FRAME_LEN;
        assert_eq!(stt.calls(), vec![n]);
        assert_eq!(
            evs,
            vec![
                VoiceEvent::SpeechStarted,
                VoiceEvent::Final {
                    text: format!("ferme l'onglet {n}")
                },
                VoiceEvent::Stopped
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn too_short_push_to_talk_skips_stt() {
        let stt = FakeStt::new(|_, _| Ok("x".into()));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            vad: VadConfig {
                preroll_ms: 0,
                ..opts(Mode::PushToTalk).vad
            },
            ..opts(Mode::PushToTalk)
        };
        let (s, events) = VoiceSession::with_source(rx, o, stt.clone());
        let collector = tokio::spawn(collect(events));
        s.begin();
        feed(&tx, 0.5, 5).await; // 100 ms < 250 ms minimum
        s.end();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);
        let evs = collector.await.unwrap();
        assert!(stt.calls().is_empty());
        assert_eq!(
            evs,
            vec![
                VoiceEvent::SpeechStarted,
                VoiceEvent::NoSpeech,
                VoiceEvent::Stopped
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_partial_is_ignored_after_final() {
        // First call (the partial) is slow; the final is instant.
        let stt = FakeStt::with_delay(
            |i, _| {
                Ok(if i == 0 {
                    "stale".into()
                } else {
                    "fresh".into()
                })
            },
            |i| {
                if i == 0 {
                    Duration::from_secs(3)
                } else {
                    Duration::ZERO
                }
            },
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let (_s, events) = VoiceSession::with_source(rx, opts(Mode::HandsFree), stt.clone());
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 40).await;
        feed(&tx, 0.0, 40).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(tx);
        let evs = collector.await.unwrap();
        assert!(
            !evs.iter().any(|e| matches!(e, VoiceEvent::Partial { .. })),
            "{evs:?}"
        );
        assert!(evs.contains(&VoiceEvent::Final {
            text: "fresh".into()
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn stt_error_is_reported() {
        let stt = FakeStt::new(|_, _| Err(glide_core::Error::Model("boom".into())));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            ..opts(Mode::HandsFree)
        };
        let (_s, events) = VoiceSession::with_source(rx, o, stt);
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 20).await;
        feed(&tx, 0.0, 40).await;
        drop(tx);
        let evs = collector.await.unwrap();
        assert!(
            matches!(&evs[1], VoiceEvent::Error(e) if e.contains("boom")),
            "{evs:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn max_length_forces_final_and_source_close_flushes() {
        let stt = FakeStt::new(|i, _| Ok(format!("part {i}")));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            max_utterance_ms: 1000,
            ..opts(Mode::HandsFree)
        };
        let (_s, events) = VoiceSession::with_source(rx, o, stt.clone());
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 70).await; // 1.4 s continuous speech
        drop(tx); // source closes mid-utterance: flushed as a final
        let evs = collector.await.unwrap();
        let finals = evs
            .iter()
            .filter(|e| matches!(e, VoiceEvent::Final { .. }))
            .count();
        assert_eq!(finals, 2, "{evs:?}");
        assert_eq!(stt.calls()[0], 50 * FRAME_LEN);
        assert_eq!(evs.last(), Some(&VoiceEvent::Stopped));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_cancels_and_emits_stopped() {
        let stt = FakeStt::with_delay(|_, _| Ok("late".into()), |_| Duration::from_secs(10));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            ..opts(Mode::HandsFree)
        };
        let (mut s, events) = VoiceSession::with_source(rx, o, stt);
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 20).await;
        feed(&tx, 0.0, 40).await; // final request in flight (10 s)
        s.stop();
        let evs = collector.await.unwrap();
        assert_eq!(evs, vec![VoiceEvent::SpeechStarted, VoiceEvent::Stopped]);
        s.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn hands_free_end_forces_finalize() {
        let stt = FakeStt::new(|_, _| Ok("go".into()));
        let (tx, rx) = mpsc::unbounded_channel();
        let o = SessionOptions {
            partial_interval_ms: 0,
            ..opts(Mode::HandsFree)
        };
        let (s, events) = VoiceSession::with_source(rx, o, stt);
        let collector = tokio::spawn(collect(events));
        feed(&tx, 0.5, 20).await;
        s.end();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);
        let evs = collector.await.unwrap();
        assert_eq!(
            evs,
            vec![
                VoiceEvent::SpeechStarted,
                VoiceEvent::Final { text: "go".into() },
                VoiceEvent::Stopped
            ]
        );
    }

    #[test]
    fn options_from_config() {
        let mut cfg = VoiceConfig::default();
        cfg.stt.language = " fr ".into();
        let o = SessionOptions::from_config(&cfg, Mode::PushToTalk);
        assert_eq!(o.language.as_deref(), Some("fr"));
        assert_eq!(o.mode, Mode::PushToTalk);
        assert_eq!(o.vad.end_ms, cfg.end_of_speech_ms);
        assert_eq!(
            SessionOptions::from_config(&VoiceConfig::default(), Mode::HandsFree).language,
            None
        );
    }
}
