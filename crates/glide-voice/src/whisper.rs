//! Speech-to-text on this Mac: Whisper (whisper.cpp) on the GPU, in-process.
//!
//! Nothing leaves the machine and no key is needed. The model is told the
//! names of the user's apps, which it would otherwise write as it hears them.

use crate::audio::SAMPLE_RATE;
use crate::stt::{stt_error, SpeechToText};
use async_trait::async_trait;
use glide_core::{Error, Result};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

/// Whisper reads audio in 20 ms units, 1500 for its full 30 s window.
const UNITS_PER_SECOND: usize = 50;
const FULL_WINDOW: usize = 1500;
/// Encoding only the start of the window is faster, but below this the
/// model starts to repeat itself.
#[cfg(test)]
const MIN_WINDOW: usize = 768;
/// Final transcripts read at least this much (20 s): on noisy French test
/// commands, 34.5 % of words wrong instead of 36.6 % at 768, for about 40 %
/// more time; the whole window gains one more point for twice the time.
const FINAL_WINDOW: usize = 1024;
const MIN_WINDOW_PARTIAL: usize = 512;
/// The hints share the decoder's small context with the transcript.
const MAX_HINT_CHARS: usize = 500;

pub struct LocalWhisper {
    path: PathBuf,
    /// Loaded at first use, and kept: loading takes about half a second.
    state: Arc<Mutex<Option<WhisperState>>>,
    hints: Mutex<String>,
    /// Two-letter code used when the caller gives none.
    default_language: String,
    /// The least of the 30 s window that final transcripts read: more is
    /// slower but more accurate.
    final_window: AtomicUsize,
}

impl std::fmt::Debug for LocalWhisper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalWhisper")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `fr-FR` → `fr`.
fn language_code(tag: &str) -> Option<String> {
    let code = tag.trim().split(['-', '_']).next()?.to_lowercase();
    if code.is_empty() {
        return None;
    }
    whisper_rs::get_lang_id(&code).map(|_| code)
}

impl LocalWhisper {
    /// `language`: BCP-47 hint; empty = the language of the Mac.
    pub fn new(path: &Path, language: &str) -> Result<Self> {
        if !path.is_file() {
            return Err(Error::Config(format!(
                "the speech model is missing: put it at {}",
                path.display()
            )));
        }
        let system = || language_code(&sys_locale::get_locale()?);
        Ok(Self {
            path: path.to_path_buf(),
            state: Arc::default(),
            hints: Mutex::default(),
            default_language: language_code(language)
                .or_else(system)
                .unwrap_or_else(|| "auto".into()),
            final_window: AtomicUsize::new(FINAL_WINDOW),
        })
    }

    /// Words likely to be said, such as the names of the user's apps. The
    /// first ones matter most.
    pub fn set_hints(&self, words: &[String]) {
        *lock(&self.hints) = hint_prompt(words);
    }

    async fn run(&self, wav: Vec<u8>, language: Option<&str>, partial: bool) -> Result<String> {
        let job = Job {
            samples: decode_wav(&wav),
            language: language
                .and_then(language_code)
                .unwrap_or_else(|| self.default_language.clone()),
            hints: lock(&self.hints).clone(),
            partial,
            least_window: match partial {
                true => MIN_WINDOW_PARTIAL,
                false => self.final_window.load(Ordering::Relaxed),
            },
            cancelled: Arc::default(),
        };
        // When the caller gives up, so does the GPU.
        let _cancel = CancelOnDrop(job.cancelled.clone());
        let (state, path) = (self.state.clone(), self.path.clone());
        tokio::task::spawn_blocking(move || {
            let mut state = lock(&state);
            let state = match &mut *state {
                Some(s) => s,
                empty => empty.insert(load(&path)?),
            };
            job.transcribe(state)
        })
        .await
        .map_err(stt_error)?
    }
}

#[async_trait]
impl SpeechToText for LocalWhisper {
    async fn transcribe(&self, wav: Vec<u8>, language: Option<&str>) -> Result<String> {
        self.run(wav, language, false).await
    }

    async fn transcribe_partial(&self, wav: Vec<u8>, language: Option<&str>) -> Result<String> {
        self.run(wav, language, true).await
    }

    /// Load the model and compile the GPU code.
    async fn warm_up(&self) {
        if lock(&self.state).is_some() {
            return;
        }
        let silence = crate::wav::encode_wav(&[0.0; SAMPLE_RATE as usize], SAMPLE_RATE);
        if let Err(e) = self.run(silence, None, true).await {
            tracing::warn!("{e}");
        }
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn load(path: &Path) -> Result<WhisperState> {
    let start = Instant::now();
    // whisper.cpp writes pages of details to stderr.
    whisper_rs::install_logging_hooks();
    let mut params = WhisperContextParameters::default();
    params.flash_attn(true);
    let state = WhisperContext::new_with_params(path, params)
        .and_then(|ctx| ctx.create_state())
        .map_err(|e| stt_error(format!("cannot load {}: {e}", path.display())))?;
    tracing::info!("speech model loaded in {} ms", start.elapsed().as_millis());
    Ok(state)
}

struct Job {
    samples: Vec<f32>,
    language: String,
    hints: String,
    partial: bool,
    least_window: usize,
    cancelled: Arc<AtomicBool>,
}

unsafe extern "C" fn is_cancelled(flag: *mut c_void) -> bool {
    // SAFETY: `transcribe` passes a flag that outlives the whole run.
    unsafe { &*flag.cast::<AtomicBool>() }.load(Ordering::Acquire)
}

impl Job {
    fn transcribe(mut self, state: &mut WhisperState) -> Result<String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        let start = Instant::now();
        let seconds = self.samples.len() as f32 / SAMPLE_RATE as f32;
        let window = audio_window(self.samples.len(), self.least_window);
        // Whisper ignores audio shorter than a second.
        let least = SAMPLE_RATE as usize * 11 / 10;
        if self.samples.len() < least {
            self.samples.resize(least, 0.0);
        }
        let mut params = FullParams::new(if self.partial {
            SamplingStrategy::Greedy { best_of: 1 }
        } else {
            SamplingStrategy::BeamSearch {
                beam_size: 5,
                patience: -1.0,
            }
        });
        params.set_language(Some(&self.language));
        params.set_initial_prompt(&self.hints);
        params.set_audio_ctx(window as i32);
        params.set_no_context(true);
        params.set_no_timestamps(true);
        params.set_single_segment(self.partial);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        // Nobody says more than about 8 tokens per second: ends a repetition.
        params.set_max_tokens((seconds * 8.0) as i32 + 16);
        // SAFETY: the flag lives in `self`, which outlives `full`. The crate's
        // safe variant calls the closure through the wrong type (0.16).
        unsafe {
            params.set_abort_callback(Some(is_cancelled));
            params.set_abort_callback_user_data(Arc::as_ptr(&self.cancelled) as *mut c_void);
        }
        let done = state.full(params, &self.samples);
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        done.map_err(stt_error)?;
        let text: String = state
            .as_iter()
            .filter_map(|s| s.to_str_lossy().ok().map(|t| t.into_owned()))
            .collect();
        tracing::debug!(
            "transcribed {seconds:.1} s of speech in {} ms",
            start.elapsed().as_millis()
        );
        Ok(text.trim().to_string())
    }
}

/// How much of the 30 s window to encode for `samples`, in Whisper's units.
fn audio_window(samples: usize, least: usize) -> usize {
    let needed = samples * UNITS_PER_SECOND / SAMPLE_RATE as usize + UNITS_PER_SECOND;
    // Whole multiples of 64 suit the GPU.
    needed.next_multiple_of(64).clamp(least, FULL_WINDOW)
}

fn hint_prompt(words: &[String]) -> String {
    let mut kept: Vec<&str> = vec![];
    let mut len = 0;
    for w in words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        // whisper.cpp takes C strings.
        if w.contains('\0') || kept.contains(&w) {
            continue;
        }
        len += w.len() + 2;
        if len > MAX_HINT_CHARS {
            break;
        }
        kept.push(w);
    }
    if kept.is_empty() {
        return String::new();
    }
    // The end of the prompt weighs most.
    kept.reverse();
    format!("{}.", kept.join(", "))
}

/// Samples of a WAV file made by `encode_wav`.
fn decode_wav(wav: &[u8]) -> Vec<f32> {
    wav.get(44..)
        .unwrap_or_default()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b) as f32 / i16::MAX as f32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_round_trip() {
        let wav = crate::wav::encode_wav(&[0.0, 0.5, -1.0], SAMPLE_RATE);
        let back = decode_wav(&wav);
        assert_eq!(back.len(), 3);
        assert!((back[1] - 0.5).abs() < 1e-3 && (back[2] + 1.0).abs() < 1e-3);
        assert!(decode_wav(b"short").is_empty());
    }

    #[test]
    fn window_follows_the_length() {
        let s = |seconds: usize| seconds * SAMPLE_RATE as usize;
        assert_eq!(audio_window(s(2), MIN_WINDOW), MIN_WINDOW);
        assert_eq!(audio_window(s(2), MIN_WINDOW_PARTIAL), MIN_WINDOW_PARTIAL);
        let long = audio_window(s(20), MIN_WINDOW);
        assert!((1050..1150).contains(&long), "{long}");
        assert_eq!(audio_window(s(30), MIN_WINDOW), FULL_WINDOW);
    }

    #[test]
    fn hints_are_bounded_and_unique() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            hint_prompt(&words(&["Zen", "Xcode", "Zen", " "])),
            "Xcode, Zen."
        );
        assert_eq!(hint_prompt(&[]), "");
        let many: Vec<String> = (0..500).map(|i| format!("App {i}")).collect();
        let prompt = hint_prompt(&many);
        assert!(prompt.len() <= MAX_HINT_CHARS + 2 && prompt.ends_with("App 0."));
    }

    #[test]
    fn languages() {
        assert_eq!(language_code("fr-FR").as_deref(), Some("fr"));
        assert_eq!(language_code("en_US").as_deref(), Some("en"));
        assert_eq!(language_code(""), None);
        assert_eq!(language_code("xx"), None);
    }

    #[test]
    fn missing_model_is_explained() {
        let e = LocalWhisper::new(Path::new("/nowhere/m.bin"), "fr").unwrap_err();
        assert!(e.to_string().contains("/nowhere/m.bin"));
    }

    /// `GLIDE_TEST_WAVS=dir GLIDE_TEST_HINTS=a,b cargo test … live_ -- --ignored`
    #[tokio::test]
    #[ignore = "needs the speech model and recordings"]
    async fn live_transcribes_recordings() {
        let path = glide_core::config::SttConfig::default()
            .model_file()
            .unwrap();
        let stt = LocalWhisper::new(&path, "fr").unwrap();
        let hints = std::env::var("GLIDE_TEST_HINTS").unwrap_or_default();
        stt.set_hints(&hints.split(',').map(String::from).collect::<Vec<_>>());
        let t = Instant::now();
        stt.warm_up().await;
        println!("warm-up {} ms", t.elapsed().as_millis());
        let dir = std::env::var("GLIDE_TEST_WAVS").unwrap();
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|f| f.unwrap().path())
            .collect();
        files.sort();
        for f in files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "wav"))
        {
            // Files from other tools have longer headers: find the samples.
            let bytes = std::fs::read(f).unwrap();
            let at = bytes.windows(4).position(|w| w == b"data").unwrap() + 8 - 44;
            let wav = bytes[at..].to_vec();
            let t = Instant::now();
            let partial = stt.transcribe_partial(wav.clone(), None).await.unwrap();
            let ms = t.elapsed().as_millis();
            let t = Instant::now();
            let text = stt.transcribe(wav, None).await.unwrap();
            let name = f.file_name().unwrap().to_string_lossy();
            println!(
                "{name} | {} ms | {text} | partial {ms} ms | {partial}",
                t.elapsed().as_millis()
            );
        }
    }

    /// Word error rate on recordings `NAME.noisy.wav` (any rate) with the
    /// expected words in `NAME.txt`:
    /// `GLIDE_TEST_ACC=dir GLIDE_TEST_MODEL=file [GLIDE_TEST_LINEAR=1]
    /// [GLIDE_TEST_WINDOW=768…1500] [GLIDE_TEST_QUICK=1] cargo test --release … live_accuracy -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs a speech model and recordings"]
    async fn live_accuracy() {
        use crate::audio::Resampler;
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let path = env("GLIDE_TEST_MODEL")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                glide_core::config::SttConfig::default()
                    .model_file()
                    .unwrap()
            });
        let stt = LocalWhisper::new(&path, "fr").unwrap();
        stt.set_hints(
            &env("GLIDE_TEST_HINTS")
                .unwrap_or_default()
                .split(',')
                .map(String::from)
                .collect::<Vec<_>>(),
        );
        if let Some(w) = env("GLIDE_TEST_WINDOW") {
            stt.final_window
                .store(w.parse().unwrap(), Ordering::Relaxed);
        }
        let linear = env("GLIDE_TEST_LINEAR").is_some();
        stt.warm_up().await;
        let dir = PathBuf::from(env("GLIDE_TEST_ACC").unwrap());
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|f| f.unwrap().path())
            .filter(|f| f.to_string_lossy().ends_with(".noisy.wav"))
            .collect();
        files.sort();
        let words = |s: &str| -> Vec<String> {
            s.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(String::from)
                .collect()
        };
        let (mut errors, mut total, mut ms) = (0, 0, 0);
        for f in &files {
            let bytes = std::fs::read(f).unwrap();
            let rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
            let at = bytes.windows(4).position(|w| w == b"data").unwrap() + 8 - 44;
            let input = decode_wav(&bytes[at..]);
            let samples: Vec<f32> = if linear {
                // What the microphone path did before: no filtering.
                let step = rate as f64 / SAMPLE_RATE as f64;
                (0..(input.len() as f64 / step) as usize)
                    .map(|j| {
                        let p = j as f64 * step;
                        let (i, fr) = (p as usize, (p - p.floor()) as f32);
                        let b = input.get(i + 1).copied().unwrap_or(input[i]);
                        input[i] + (b - input[i]) * fr
                    })
                    .collect()
            } else {
                let mut r = Resampler::new(rate, SAMPLE_RATE);
                let mut out = vec![];
                r.process(&input, &mut out);
                out
            };
            let wav = crate::wav::encode_wav(&samples, SAMPLE_RATE);
            let t = Instant::now();
            let text = match env("GLIDE_TEST_QUICK") {
                Some(_) => stt.transcribe_partial(wav, None).await.unwrap(),
                None => stt.transcribe(wav, None).await.unwrap(),
            };
            ms += t.elapsed().as_millis();
            let name = f
                .file_name()
                .unwrap()
                .to_string_lossy()
                .replace(".noisy.wav", "");
            let expected = std::fs::read_to_string(dir.join(format!("{name}.txt"))).unwrap();
            let (want, got) = (words(&expected), words(&text));
            let e = edit_distance(&want, &got);
            errors += e;
            total += want.len();
            if e > 0 {
                println!("{name} ({e}) | {text}");
            }
        }
        println!(
            "WER {:.1}% ({errors}/{total} words) | {} ms per sentence",
            100.0 * errors as f64 / total as f64,
            ms / files.len() as u128
        );
    }

    fn edit_distance(a: &[String], b: &[String]) -> usize {
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, x) in a.iter().enumerate() {
            let mut prev = row[0];
            row[0] = i + 1;
            for (j, y) in b.iter().enumerate() {
                let cur = row[j + 1];
                row[j + 1] = (prev + usize::from(x != y)).min(row[j] + 1).min(cur + 1);
                prev = cur;
            }
        }
        row[b.len()]
    }

    /// The same recordings, through a hands-free session and in real time:
    /// prints the wait between the last word and the transcript.
    #[tokio::test]
    #[ignore = "needs the speech model and recordings"]
    async fn live_session_latency() {
        use crate::audio::FRAME_LEN;
        use crate::session::{Mode, SessionOptions, VoiceEvent, VoiceSession};
        use std::time::Duration;
        let path = glide_core::config::SttConfig::default()
            .model_file()
            .unwrap();
        let stt = Arc::new(LocalWhisper::new(&path, "fr").unwrap());
        stt.set_hints(&["Zen", "TextEdit", "Google Chrome", "Xcode"].map(String::from));
        stt.warm_up().await;
        let mut cfg = glide_core::config::VoiceConfig::default();
        cfg.stt.engine = glide_core::config::SttEngine::Local;
        let mut opts = SessionOptions::from_config(&cfg, Mode::HandsFree);
        opts.quick_pause = std::env::var("GLIDE_TEST_NO_PAUSE").is_err();
        if let Ok(ms) = std::env::var("GLIDE_TEST_PARTIAL_MS") {
            opts.partial_interval_ms = ms.parse().unwrap();
        }
        for f in std::env::var("GLIDE_TEST_WAVS").unwrap().split(',') {
            let bytes = std::fs::read(f).unwrap();
            let at = bytes.windows(4).position(|w| w == b"data").unwrap() + 8 - 44;
            let mut samples = decode_wav(&bytes[at..]);
            let last_word = samples.iter().rposition(|s| s.abs() > 0.02).unwrap();
            samples.truncate(last_word);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (_s, mut events) = VoiceSession::with_source(rx, opts.clone(), stt.clone());
            let started = Instant::now();
            let feeder = tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(20));
                for frame in samples.chunks(FRAME_LEN) {
                    tick.tick().await;
                    let mut frame = frame.to_vec();
                    frame.resize(FRAME_LEN, 0.0);
                    let _ = tx.send(frame);
                }
                let spoken = Instant::now();
                for _ in 0..100 {
                    tick.tick().await;
                    let _ = tx.send(vec![0.0; FRAME_LEN]);
                }
                spoken
            });
            let mut partials = 0;
            let mut pauses = vec![];
            // When the agent would get words to start on, and which.
            let mut stable = crate::Stabilizer::new();
            let mut first: Option<(u128, String)> = None;
            let (text, heard) = loop {
                match events.recv().await.unwrap() {
                    VoiceEvent::Partial { text } => {
                        partials += 1;
                        if let Some(words) = stable.push(&text) {
                            if first.is_none() && words.split_whitespace().count() >= 2 {
                                first = Some((started.elapsed().as_millis(), words));
                            }
                        }
                    }
                    VoiceEvent::Pause { text } => pauses.push((Instant::now(), text)),
                    VoiceEvent::Final { text } => break (text, Instant::now()),
                    VoiceEvent::Stopped => panic!("no transcript"),
                    _ => {}
                }
            };
            let spoken = feeder.await.unwrap();
            for (at, words) in &pauses {
                match at.checked_duration_since(spoken) {
                    Some(d) => println!("  at the pause, {} ms after: {words}", d.as_millis()),
                    None => println!("  at a pause while speaking: {words}"),
                }
            }
            let wait = heard - spoken;
            let spoke_ms = (heard - started).as_millis() - wait.as_millis();
            println!(
                "{} ms after the last word | {partials} partials | {text}",
                wait.as_millis()
            );
            if let Some((ms, words)) = first {
                println!("  first words to act on at {ms} ms of {spoke_ms} ms of speech: {words}");
            }
        }
    }

    /// What the hints change, on 16 kHz mono WAV files:
    /// `say -v Thomas -o a.wav --data-format=LEI16@16000 "un tacos L"` then
    /// `GLIDE_TEST_WAVS=a.wav,b.wav GLIDE_TEST_HINTS='Tenders;Cordon bleu' GLIDE_TEST_MODEL=… cargo test -p glide-voice -- --ignored --nocapture live_hints`
    #[tokio::test]
    #[ignore = "needs the speech model"]
    async fn live_hints() {
        let var = |v: &str| std::env::var(v).unwrap_or_else(|_| panic!("{v} is not set"));
        let whisper = LocalWhisper::new(var("GLIDE_TEST_MODEL").as_ref(), "fr").unwrap();
        let hints: Vec<String> = var("GLIDE_TEST_HINTS")
            .split(';')
            .map(String::from)
            .collect();
        for path in var("GLIDE_TEST_WAVS").split(',') {
            let wav = std::fs::read(path).unwrap();
            println!("{path}");
            for (label, words) in [("without", &[][..]), ("with", &hints[..])] {
                whisper.set_hints(words);
                let start = Instant::now();
                let text = whisper.run(wav.clone(), None, false).await;
                println!(
                    "  {label:<8}{:>5} ms  {text:?}",
                    start.elapsed().as_millis()
                );
            }
        }
    }
}
