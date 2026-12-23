//! GlideAct desktop shell.
//!
//! * a global shortcut summons a small always-on-top overlay at the top of the
//!   screen and (optionally) starts listening;
//! * a final transcript, or text typed in the overlay, starts a task — or
//!   redirects the running one;
//! * agent and voice events are forwarded to the overlay as Tauri events.

#[cfg(feature = "bench")]
mod bench;
mod redact;
mod secrets;

use glide_core::agent::Agent;
use glide_core::config::{Config, SttConfig, SttEngine};
use glide_core::events::{AgentEvent, Mark, UserCommand};
use glide_core::judge::FastJudge;
use glide_core::platform::Permissions;
use glide_core::preferences::{Preference, PreferenceStore};
use glide_voice::{Mode, OpenAiCompatibleStt, SpeechToText, Stabilizer, VoiceEvent, VoiceSession};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State, WebviewUrl,
    WebviewWindowBuilder,
};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, ShortcutState};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

const OVERLAY: &str = "overlay";
/// Transparent window over a whole screen, where the agent draws its marks.
const MARKS: &str = "marks";

struct TaskCtl {
    commands: UnboundedSender<UserCommand>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct AppState {
    cfg: Mutex<Config>,
    /// Built lazily, rebuilt when the config changes.
    agent: Mutex<Option<Arc<Agent>>>,
    task: Mutex<Option<TaskCtl>>,
    voice: Mutex<Option<VoiceSession>>,
    /// Kept between sessions: loading the model takes seconds.
    #[cfg(target_os = "macos")]
    whisper: Mutex<Option<(SttConfig, Arc<glide_voice::LocalWhisper>)>>,
    /// App that was frontmost when the overlay was summoned; gets focus back
    /// when a task starts so the agent acts on it, not on the overlay.
    target_app: Mutex<Option<i32>>,
    /// Whether Escape is currently ours, see `sync_escape`.
    escape_taken: Mutex<bool>,
    /// Marks on screen, until when, and the id the next one gets.
    marks: Mutex<(Vec<(Instant, ShownMark)>, u64)>,
    /// Last time the shortcut went down, to tell a press from a key held down.
    last_press: Mutex<Option<Instant>>,
}

/// Presses closer together than this are one press held down (or hammered):
/// they must not stop a task and then summon again.
const PRESS_REPEAT: Duration = Duration::from_millis(500);
/// How long a mark meant to stay until cleared stays at most.
const LASTING_MARK: Duration = Duration::from_secs(15 * 60);

/// A [`Mark`] as the marks window draws it: placed in that window.
#[derive(Clone, Debug, Serialize)]
struct ShownMark {
    id: u64,
    #[serde(flatten)]
    mark: Mark,
}

type CmdResult<T = ()> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Names of the API keys still to be entered, if any.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct MissingKeys {
    planner: Option<String>,
    voice: Option<String>,
}

fn missing_keys(cfg: &Config, is_set: impl Fn(&str) -> bool) -> MissingKeys {
    // A server on this Mac needs no key.
    let local = |url: &str| {
        ["://localhost", "://127.0.0.1", "://[::1]"]
            .iter()
            .any(|h| url.contains(h))
    };
    let missing = |key: &Option<String>, url: &str| {
        key.clone()
            .filter(|k| !k.is_empty() && !is_set(k) && !local(url))
    };
    let planner_url = cfg.planner.base_url.as_deref().unwrap_or_default();
    MissingKeys {
        planner: missing(&cfg.planner.api_key_env, planner_url),
        voice: missing(
            &cfg.voice.stt.key_name().map(String::from),
            &cfg.voice.stt.base_url,
        ),
    }
}

/// Keys missing now: those saved were copied to the environment.
fn missing_now(state: &AppState) -> MissingKeys {
    let cfg = state.cfg.lock().unwrap();
    missing_keys(&cfg, |k| std::env::var(k).is_ok_and(|v| !v.is_empty()))
}

/// Voice events as sent to the frontend (`{type: ...}`).
#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum VoiceUiEvent {
    Level { value: f32 },
    SpeechStarted,
    Partial { text: String },
    Final { text: String },
    Error { message: String },
    Stopped,
}

fn platform() -> glide_platform::Platform {
    match glide_platform::native() {
        Ok(p) => p,
        Err(e) => {
            // Development on Linux/Windows: drive a recorded screen so the UI
            // and the model plumbing can be exercised end to end.
            tracing::warn!("{e}; using the mock platform with fixtures/mail.json");
            let obs = serde_json::from_str(include_str!("../../../../fixtures/mail.json"))
                .expect("fixture parses");
            glide_platform::Platform::from_mock(Arc::new(glide_platform::mock::MockPlatform::new(
                [obs],
            )))
        }
    }
}

fn build_agent(cfg: &Config) -> anyhow::Result<Arc<Agent>> {
    build_agent_with(cfg, PreferenceStore::beside_config())
}

fn build_agent_with(
    cfg: &Config,
    preferences: Option<PreferenceStore>,
) -> anyhow::Result<Arc<Agent>> {
    build_agent_on(cfg, preferences, |p| p)
}

/// The same, on the platform as `wrap` gives it.
fn build_agent_on(
    cfg: &Config,
    preferences: Option<PreferenceStore>,
    wrap: impl FnOnce(glide_platform::Platform) -> glide_platform::Platform,
) -> anyhow::Result<Arc<Agent>> {
    let planner = glide_models::build_model(&cfg.planner)?;
    let judge =
        glide_jev::JevClient::from_config(&cfg.fast)?.map(|j| Arc::new(j) as Arc<dyn FastJudge>);
    let p = wrap(platform());
    let agent = Agent::new(
        planner,
        judge,
        p.perception,
        p.actuator,
        Arc::new(cfg.clone()),
    );
    Ok(Arc::new(agent.with_preferences(preferences)))
}

fn agent(state: &AppState) -> anyhow::Result<Arc<Agent>> {
    let mut slot = state.agent.lock().unwrap();
    if let Some(a) = slot.as_ref() {
        return Ok(a.clone());
    }
    let a = build_agent(&state.cfg.lock().unwrap())?;
    *slot = Some(a.clone());
    Ok(a)
}

fn give_focus_back(state: &AppState) {
    // The app under the overlay, which the last task may have changed since the
    // overlay opened.
    let under = glide_platform::front_window_pid();
    if let Some(pid) = under.or(*state.target_app.lock().unwrap()) {
        glide_platform::activate_app(pid);
    }
}

/// Start a task, or redirect the running one.
fn start_or_redirect(app: &AppHandle, goal: String) -> anyhow::Result<()> {
    let state = app.state::<AppState>();
    if let Some(t) = state.task.lock().unwrap().as_ref() {
        tracing::info!("new instructions for the running task: {goal:?}");
        let _ = t.commands.send(UserCommand::Redirect { text: goal });
        return Ok(());
    }
    launch(app, goal, None)
}

/// Pass what the user is saying to the running task. Returns `false` when no
/// task runs.
fn tell_task(state: &AppState, text: String, done: bool, pause: bool) -> bool {
    match state.task.lock().unwrap().as_ref() {
        Some(t) => t
            .commands
            .send(UserCommand::Speech { text, done, pause })
            .is_ok(),
        None => false,
    }
}

/// The user is finished with the agent: once they had time to read its last
/// words, stop listening and close, unless they started something new.
fn hang_up_soon(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(HANG_UP_DELAY).await;
        let state = app.state::<AppState>();
        if state.task.lock().unwrap().is_some() {
            return;
        }
        tracing::info!("hanging up");
        close_overlay(&app);
    });
}

const HANG_UP_DELAY: Duration = Duration::from_millis(2500);

/// Words of a sentence in progress worth starting a task on: one word is
/// rarely a request ("est-ce"), two often are ("ouvre Safari"); little words
/// at the end ("ouvre le") do not count.
const LIVE_MIN_WORDS: usize = 2;

/// What the user said so far, as they say it: start working on it, or tell
/// the running task.
/// `pause`: they have just gone quiet, it is most likely all of it.
fn heard_so_far(app: &AppHandle, words: String, pause: bool) -> anyhow::Result<()> {
    let state = app.state::<AppState>();
    if tell_task(&state, words.clone(), false, pause) {
        return Ok(());
    }
    // "Tu peux", "à la place de ce": what they want is still to come.
    // "Descends": said on its own, one word can be the whole request.
    let least = if pause { 1 } else { LIVE_MIN_WORDS };
    if glide_voice::meaningful_words(&words) < least || glide_voice::sounds_unfinished(&words) {
        return Ok(());
    }
    tracing::info!(pause, "starting on the first words: {words:?}");
    launch(app, words, Some(pause))
}

/// Start a task. `live`: `goal` is what the user is saying, still to be
/// confirmed, and whether they have just gone quiet.
fn launch(app: &AppHandle, goal: String, live: Option<bool>) -> anyhow::Result<()> {
    let state = app.state::<AppState>();
    if let Some(key) = missing_now(&state).planner {
        anyhow::bail!("{key} is missing: add it in the settings");
    }
    let agent = agent(&state)?;
    // Only when typing in the overlay took the focus. Otherwise the user, or
    // the last task, is in the right app already: going back to the one in
    // front when the overlay opened would undo what the last task did.
    let own_pid = std::process::id() as i32;
    if glide_platform::frontmost_app_pid() == Some(own_pid) {
        give_focus_back(&state);
    }
    let handle = match live {
        Some(false) => agent.start_listening(goal),
        Some(true) => agent.start_at_pause(goal),
        None => agent.start(goal),
    };
    let glide_core::agent::TaskHandle {
        mut events,
        commands,
        cancel,
        ..
    } = handle;
    *state.task.lock().unwrap() = Some(TaskCtl { commands, cancel });
    sync_escape(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(ev) = events.recv().await {
            let terminal = matches!(
                ev,
                AgentEvent::Finished { .. } | AgentEvent::Failed { .. } | AgentEvent::Stopped
            );
            if let AgentEvent::PointOut { mark } = &ev {
                show_mark(&app, mark.clone());
            }
            if let AgentEvent::ClearMarks = &ev {
                clear_marks(&app);
            }
            if let AgentEvent::Finished { hang_up: true, .. } = &ev {
                hang_up_soon(&app);
            }
            log_event(&ev);
            #[cfg(target_os = "macos")]
            if let AgentEvent::Metrics { .. } = &ev {
                refresh_hints(&app);
            }
            let _ = app.emit("agent", &ev);
            if terminal {
                app.state::<AppState>().task.lock().unwrap().take();
            }
        }
        app.state::<AppState>().task.lock().unwrap().take();
        sync_escape(&app);
    });
    Ok(())
}

/// The terminal gets the main events (`RUST_LOG` changes that); the file in
/// ~/Library/Logs/GlideAct gets every detail: what the microphone heard and
/// when, each screen seen, each turn sent to the model and its answer. The
/// file stays on this Mac; past 20 MB it starts over, the previous one kept as
/// glideact.old.log. Card numbers, codes and phone numbers are masked in both.
fn init_logging() {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};
    let terminal = tracing_subscriber::fmt::layer()
        .with_writer(|| redact::Redacting(std::io::stdout()))
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")));
    let file = dirs_log().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join("glideact.log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
            let _ = std::fs::rename(&path, dir.join("glideact.old.log"));
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()?;
        // What the user said is in it: theirs to read only.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        Some(file)
    });
    let file = file.map(|f| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(Mutex::new(redact::Redacting(f)))
            .with_filter(EnvFilter::new(
                "info,glide_core=debug,glide_voice=debug,glide_models=debug,\
                 glide_platform=debug,glide_jev=debug,glideact_desktop_lib=debug",
            ))
    });
    tracing_subscriber::registry()
        .with(terminal)
        .with(file)
        .init();
    tracing::info!(
        "GlideAct {} started; detailed log in ~/Library/Logs/GlideAct/glideact.log",
        env!("CARGO_PKG_VERSION")
    );
}

const LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;

fn dirs_log() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(std::path::PathBuf::from(home).join("Library/Logs/GlideAct"))
}

/// What each task did, in the log: enough to tell afterwards why one stopped.
fn log_event(ev: &AgentEvent) {
    match ev {
        AgentEvent::Started { goal } => tracing::info!("task: {goal}"),
        AgentEvent::Action {
            step, description, ..
        } => {
            tracing::info!("  {step}. {description}")
        }
        AgentEvent::ActionFailed { description, error } => {
            tracing::warn!("  failed: {description}: {error}")
        }
        AgentEvent::ConfirmationRequired {
            description,
            reason,
            ..
        } => {
            tracing::info!("  asks to confirm {description} ({reason})")
        }
        AgentEvent::Question { question } => tracing::info!("  asks: {question}"),
        AgentEvent::Paused { reason } => tracing::info!("  paused: {reason}"),
        AgentEvent::PreferenceLearned { rule } => tracing::info!("  learned: {rule}"),
        AgentEvent::Finished {
            summary,
            steps,
            elapsed_ms,
            hang_up,
        } => tracing::info!(hang_up, "done in {steps} steps, {elapsed_ms} ms: {summary}"),
        AgentEvent::Failed { error } => tracing::warn!("task failed: {error}"),
        AgentEvent::Stopped => tracing::info!("task stopped"),
        _ => {}
    }
}

fn speech_to_text(state: &AppState, cfg: &SttConfig) -> anyhow::Result<Arc<dyn SpeechToText>> {
    if cfg.engine == SttEngine::Api {
        return Ok(Arc::new(OpenAiCompatibleStt::from_config(cfg)?));
    }
    #[cfg(target_os = "macos")]
    {
        let mut slot = state.whisper.lock().unwrap();
        if let Some((_, w)) = slot.as_ref().filter(|(c, _)| c == cfg) {
            return Ok(w.clone());
        }
        let path = cfg
            .model_file()
            .ok_or_else(|| anyhow::anyhow!("no home directory"))?;
        let w = Arc::new(glide_voice::LocalWhisper::new(&path, &cfg.language)?);
        *slot = Some((cfg.clone(), w.clone()));
        Ok(w)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
        anyhow::bail!("local speech-to-text needs macOS: set voice.stt.engine to \"api\"")
    }
}

/// Load the local speech model ahead of the first request.
fn preload_speech(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let voice = state.cfg.lock().unwrap().voice.clone();
        if !voice.enabled || voice.stt.engine != SttEngine::Local {
            return;
        }
        match speech_to_text(&state, &voice.stt) {
            Ok(stt) => stt.warm_up().await,
            Err(e) => tracing::warn!("{e}"),
        }
    });
}

/// Services people name out loud, that a speech model writes as it hears them.
#[cfg(target_os = "macos")]
const SERVICES: &[&str] = &[
    "Uber Eats",
    "Deliveroo",
    "YouTube",
    "Netflix",
    "Gmail",
    "Google Maps",
    "Amazon",
    "Leboncoin",
    "Doctolib",
    "Instagram",
    "TikTok",
    "ChatGPT",
];

/// Words the user is likely to say: what is in front of them, then their apps.
/// They stay on this Mac, with the local speech model. Names only: given the
/// question just asked, it hears an answer to it in any noise.
#[cfg(target_os = "macos")]
fn hints(on_screen: &[String]) -> Vec<String> {
    let mut words = Vec::new();
    let mut room = MAX_SCREEN_HINTS;
    for w in on_screen {
        if w.len() + 2 > room {
            break;
        }
        room -= w.len() + 2;
        words.push(w.clone());
    }
    words.extend(SERVICES.iter().map(|s| s.to_string()));
    words.extend(glide_platform::app_names());
    words
}

/// Characters of hints given to the screen, to leave some to the rest.
#[cfg(target_os = "macos")]
const MAX_SCREEN_HINTS: usize = 160;

#[cfg(target_os = "macos")]
fn refresh_hints(app: &AppHandle) {
    let state = app.state::<AppState>();
    let agent = state.agent.lock().unwrap().clone();
    let on_screen = agent.map(|a| a.words_on_screen()).unwrap_or_default();
    let whisper = state.whisper.lock().unwrap().clone();
    if let Some((_, w)) = whisper {
        w.set_hints(&hints(&on_screen));
    }
}

fn start_voice(app: &AppHandle) -> anyhow::Result<()> {
    let state = app.state::<AppState>();
    if state.voice.lock().unwrap().is_some() {
        return Ok(());
    }
    // Without a key nothing would be understood: do not record for nothing.
    if let Some(key) = missing_now(&state).voice {
        anyhow::bail!("{key} is missing: add it in the settings to use your voice");
    }
    let cfg = state.cfg.lock().unwrap().clone();
    let stt = speech_to_text(&state, &cfg.voice.stt)?;
    #[cfg(target_os = "macos")]
    if let Some((_, w)) = state.whisper.lock().unwrap().as_ref() {
        w.set_hints(&hints(&[]));
    }
    let mode = if cfg.ui.push_to_talk {
        Mode::PushToTalk
    } else {
        Mode::HandsFree
    };
    let (session, mut events) = VoiceSession::start(&cfg.voice, stt.clone(), mode)?;
    tauri::async_runtime::spawn(async move {
        stt.warm_up().await;
    });
    *state.voice.lock().unwrap() = Some(session);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let fail = |app: &AppHandle, e: anyhow::Error| {
            let message = e.to_string();
            let _ = app.emit("voice", VoiceUiEvent::Error { message });
        };
        // The words of the sentence in progress that will not change any more:
        // the task starts on them while the user goes on talking.
        let mut stable = Stabilizer::new();
        // The sentence in progress stopped the task: its end is no request.
        let mut stopped = false;
        while let Some(ev) = events.recv().await {
            let state = app.state::<AppState>();
            let ui = match ev {
                VoiceEvent::Level(value) => VoiceUiEvent::Level { value },
                VoiceEvent::SpeechStarted => {
                    stable.reset();
                    stopped = false;
                    // The user is talking: get the connections hot now…
                    if let Ok(a) = agent(&state) {
                        a.warm_up();
                    }
                    // …and a running task should not end before they finish.
                    tell_task(&state, String::new(), false, false);
                    VoiceUiEvent::SpeechStarted
                }
                VoiceEvent::Partial { text } => {
                    if let Some(words) = stable.push(&text) {
                        tracing::debug!("stable words: {words:?}");
                        if let Err(e) = heard_so_far(&app, words, false) {
                            fail(&app, e);
                        }
                    }
                    VoiceUiEvent::Partial { text }
                }
                VoiceEvent::Resumed => {
                    tell_task(&state, String::new(), false, false);
                    continue;
                }
                VoiceEvent::Pause { text } => {
                    stable.push(&text);
                    // "Stop" stops at once: no model needs to read it.
                    if is_stop(&text) {
                        if stop_task(&state) {
                            tracing::info!("task stopped by voice");
                            stopped = true;
                        }
                    } else if let Err(e) = heard_so_far(&app, text.clone(), true) {
                        fail(&app, e);
                    }
                    VoiceUiEvent::Partial { text }
                }
                VoiceEvent::Final { text } => {
                    tracing::info!("heard: {text}");
                    stable.reset();
                    let stops = is_stop(&text);
                    if stops && std::mem::take(&mut stopped) {
                        // Done already, at the pause.
                    } else if stops && stop_task(&state) {
                        tracing::info!("task stopped by voice");
                    } else if !tell_task(&state, text.clone(), true, false) {
                        if let Err(e) = launch(&app, text.clone(), None) {
                            fail(&app, e);
                        }
                    }
                    VoiceUiEvent::Final { text }
                }
                VoiceEvent::NoSpeech | VoiceEvent::Stopped => {
                    stable.reset();
                    tell_task(&state, String::new(), true, false);
                    VoiceUiEvent::Stopped
                }
                VoiceEvent::Error(message) => VoiceUiEvent::Error { message },
            };
            let _ = app.emit("voice", ui);
        }
        app.state::<AppState>().voice.lock().unwrap().take();
    });
    Ok(())
}

/// Words that only say to stop ("stop", "arrête", "arrête-toi", "stop stop").
fn is_stop(text: &str) -> bool {
    const STOP: &[&str] = &[
        "stop", "stoppe", "arrête", "arrete", "arrêtes", "arretes", "halte",
    ];
    const ALSO: &[&str] = &[
        "toi",
        "tout",
        "ça",
        "ca",
        "stp",
        "là",
        "la",
        "maintenant",
        "oh",
        "eh",
        "non",
    ];
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.iter().any(|w| STOP.contains(&w.as_str()))
        && words
            .iter()
            .all(|w| STOP.contains(&w.as_str()) || ALSO.contains(&w.as_str()))
}

/// Take every mark off the screen.
fn clear_marks(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.marks.lock().unwrap().0.clear();
    if let Some(a) = state.agent.lock().unwrap().as_ref() {
        a.marks_cleared();
    }
    let _ = app.emit_to(MARKS, "clear_marks", ());
    if let Some(w) = app.get_webview_window(MARKS) {
        let _ = w.hide();
    }
}

fn stop_voice(state: &AppState) {
    if let Some(mut v) = state.voice.lock().unwrap().take() {
        v.stop();
    }
}

/// The screen a point is on: its top-left corner and size, in points.
fn screen_at(app: &AppHandle, x: f64, y: f64) -> Option<((f64, f64), (f64, f64))> {
    let monitors = app.available_monitors().ok()?;
    let rect = |m: &tauri::Monitor| {
        let s = m.scale_factor();
        let p = m.position().to_logical::<f64>(s);
        let z = m.size().to_logical::<f64>(s);
        ((p.x, p.y), (z.width, z.height))
    };
    monitors
        .iter()
        .map(rect)
        .find(|((mx, my), (w, h))| x >= *mx && x < mx + w && y >= *my && y < my + h)
        .or_else(|| app.primary_monitor().ok().flatten().as_ref().map(rect))
}

/// Draw a mark over the screen, in a window that lets every click through.
fn show_mark(app: &AppHandle, mut mark: Mark) {
    let (cx, cy) = (mark.x + mark.width / 2.0, mark.y + mark.height / 2.0);
    let Some(((ox, oy), (w, h))) = screen_at(app, cx, cy) else {
        return;
    };
    let win = match app.get_webview_window(MARKS) {
        Some(w) => w,
        None => match WebviewWindowBuilder::new(
            app,
            MARKS,
            WebviewUrl::App("index.html?view=marks".into()),
        )
        .title("GlideAct")
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .build()
        {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("marks window: {e}");
                return;
            }
        },
    };
    let _ = win.set_position(LogicalPosition::new(ox, oy));
    let _ = win.set_size(LogicalSize::new(w, h));
    let _ = win.set_ignore_cursor_events(true);
    let _ = win.show();
    mark.x -= ox;
    mark.y -= oy;
    // A mark that stays until cleared still goes after a while: nobody is
    // left with a circle on their screen for the day.
    let lasts = match mark.seconds {
        s if s > 0.0 => Duration::from_secs_f64(s),
        _ => LASTING_MARK,
    };
    let until = Instant::now() + lasts;
    let shown = {
        let state = app.state::<AppState>();
        let mut marks = state.marks.lock().unwrap();
        marks.1 += 1;
        let shown = ShownMark { id: marks.1, mark };
        marks.0.push((until, shown.clone()));
        shown
    };
    let _ = app.emit_to(MARKS, "mark", &shown);
    // Out of the way once the last mark has faded.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(until - Instant::now() + Duration::from_millis(400)).await;
        let state = app.state::<AppState>();
        let mut marks = state.marks.lock().unwrap();
        marks.0.retain(|(t, _)| *t > Instant::now());
        if marks.0.is_empty() {
            if let Some(w) = app.get_webview_window(MARKS) {
                let _ = w.hide();
            }
        }
    });
}

fn overlay_visible(app: &AppHandle) -> bool {
    app.get_webview_window(OVERLAY)
        .is_some_and(|w| w.is_visible().unwrap_or(false))
}

/// Escape closes the overlay even though the overlay does not have the focus.
/// It is only taken from the other apps while the overlay is open and idle:
/// during a task, the agent itself may have to press it.
fn sync_escape(app: &AppHandle) {
    let app = app.clone();
    // In the background: the window must not wait for this.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut taken = state.escape_taken.lock().unwrap();
        let wanted = overlay_visible(&app) && state.task.lock().unwrap().is_none();
        if wanted == *taken {
            return;
        }
        let gs = app.global_shortcut();
        let done = if wanted {
            gs.register("Escape")
        } else {
            gs.unregister("Escape")
        };
        match done {
            Ok(()) => *taken = wanted,
            Err(e) => tracing::warn!("Escape shortcut: {e}"),
        }
    });
}

/// Stop the running task, if any. Returns whether there was one.
fn stop_task(state: &AppState) -> bool {
    match state.task.lock().unwrap().as_ref() {
        Some(t) => {
            t.cancel.cancel();
            let _ = t.commands.send(UserCommand::Stop);
            true
        }
        None => false,
    }
}

fn close_overlay(app: &AppHandle) {
    let state = app.state::<AppState>();
    // Out of sight, the agent must not go on acting.
    if stop_task(&state) {
        tracing::info!("task stopped: the overlay was closed");
    }
    stop_voice(&state);
    // The conversation is over: what the user dictated is forgotten.
    if let Some(a) = state.agent.lock().unwrap().as_ref() {
        a.forget_secrets();
    }
    if let Some(w) = app.get_webview_window(OVERLAY) {
        // Typing in the overlay took the focus from the user's app.
        if w.is_focused().unwrap_or(false) {
            give_focus_back(&state);
        }
        let _ = w.hide();
    }
    sync_escape(app);
}

fn position_overlay(win: &tauri::WebviewWindow) {
    if let Ok(Some(m)) = win.primary_monitor() {
        let scale = m.scale_factor();
        let width = m.size().width as f64 / scale;
        let own = win.outer_size().map_or(0.0, |s| s.width as f64 / scale);
        let _ = win.set_position(LogicalPosition::new((width - own) / 2.0, 36.0));
    }
}

/// The agent must be able to click what is under the overlay, and must never
/// press the overlay's own buttons.
fn step_aside(app: &AppHandle, points: &[glide_core::Point]) -> bool {
    let Some(w) = app.get_webview_window(OVERLAY) else {
        return false;
    };
    let covers = || {
        let scale = w.scale_factor().ok()?;
        let at = w.outer_position().ok()?.to_logical::<f64>(scale);
        let size = w.outer_size().ok()?.to_logical::<f64>(scale);
        Some(points.iter().any(|p| {
            (at.x..at.x + size.width).contains(&p.x) && (at.y..at.y + size.height).contains(&p.y)
        }))
    };
    let aside = overlay_visible(app) && covers().unwrap_or(false);
    if aside || points.is_empty() {
        let _ = w.set_ignore_cursor_events(aside);
    }
    aside
}

fn summon(app: &AppHandle) {
    let state = app.state::<AppState>();
    let Some(win) = app.get_webview_window(OVERLAY) else {
        return;
    };
    let own_pid = std::process::id() as i32;
    if let Some(pid) = glide_platform::frontmost_app_pid().filter(|p| *p != own_pid) {
        *state.target_app.lock().unwrap() = Some(pid);
    }
    let (push_to_talk, voice_enabled) = {
        let c = state.cfg.lock().unwrap();
        (c.ui.push_to_talk, c.voice.enabled)
    };
    let visible = win.is_visible().unwrap_or(false);
    let busy = state.task.lock().unwrap().is_some();
    if visible && busy && !push_to_talk {
        // The shortcut is the quickest way to stop the agent.
        if stop_task(&state) {
            tracing::info!("task stopped with the shortcut");
        }
        return;
    }
    if visible && !push_to_talk {
        // Second press hides the overlay.
        close_overlay(app);
        return;
    }
    position_overlay(&win);
    // Shown without taking focus: the user's app stays frontmost.
    let _ = win.show();
    sync_escape(app);
    let missing = missing_now(&state);
    let can_listen = voice_enabled && missing == MissingKeys::default();
    let _ = app.emit("summoned", missing);
    if let Ok(a) = agent(&state) {
        // Shortcut and tray handlers run outside the async runtime, where
        // `warm_up` could not spawn its tasks.
        tauri::async_runtime::spawn(async move {
            a.warm_up();
            a.prime_perception().await;
        });
    }
    if can_listen {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = start_voice(&app) {
                let _ = app.emit(
                    "voice",
                    VoiceUiEvent::Error {
                        message: e.to_string(),
                    },
                );
            } else if push_to_talk {
                if let Some(v) = app.state::<AppState>().voice.lock().unwrap().as_ref() {
                    v.begin();
                }
            }
        });
    }
}

fn released(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.cfg.lock().unwrap().ui.push_to_talk {
        if let Some(v) = state.voice.lock().unwrap().as_ref() {
            v.end();
        }
    }
}

// ── Commands ────────────────────────────────────────────────────────────────

#[tauri::command]
fn clear_screen_marks(app: AppHandle) {
    clear_marks(&app);
}

#[tauri::command]
async fn start_task(app: AppHandle, goal: String) -> CmdResult {
    start_or_redirect(&app, goal).map_err(err)
}

#[tauri::command]
fn send_command(state: State<'_, AppState>, command: UserCommand) -> CmdResult {
    if let Some(t) = state.task.lock().unwrap().as_ref() {
        if matches!(command, UserCommand::Stop) {
            t.cancel.cancel();
        }
        let _ = t.commands.send(command);
    }
    Ok(())
}

#[tauri::command]
async fn voice_start(app: AppHandle) -> CmdResult {
    start_voice(&app).map_err(err)
}

#[tauri::command]
fn voice_stop(state: State<'_, AppState>) {
    stop_voice(&state);
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Config {
    state.cfg.lock().unwrap().clone()
}

#[tauri::command]
fn save_config(app: AppHandle, state: State<'_, AppState>, config: Config) -> CmdResult {
    let path = Config::default_path().ok_or("no home directory")?;
    config.save(&path).map_err(err)?;
    let old_hotkey = state.cfg.lock().unwrap().ui.hotkey.clone();
    if old_hotkey != config.ui.hotkey {
        let gs = app.global_shortcut();
        let _ = gs.unregister(old_hotkey.as_str());
        gs.register(config.ui.hotkey.as_str()).map_err(err)?;
    }
    secrets::load_into_env(&config);
    *state.cfg.lock().unwrap() = config;
    state.agent.lock().unwrap().take();
    stop_voice(&state);
    preload_speech(&app);
    Ok(())
}

fn preference_store() -> CmdResult<PreferenceStore> {
    PreferenceStore::beside_config().ok_or_else(|| "no home directory".into())
}

/// What was learned from the user's corrections.
#[tauri::command]
fn preferences() -> CmdResult<Vec<Preference>> {
    preference_store()?.load().map_err(err)
}

#[tauri::command]
fn forget_preference(rule: String) -> CmdResult<bool> {
    preference_store()?.forget(&rule).map_err(err)
}

#[tauri::command]
fn permissions() -> Permissions {
    glide_platform::native()
        .map(|p| p.permissions.check())
        .unwrap_or_default()
}

#[tauri::command]
fn request_permissions() {
    if let Ok(p) = glide_platform::native() {
        p.permissions.request();
    }
}

#[tauri::command]
fn set_secret(state: State<'_, AppState>, name: String, value: String) -> CmdResult {
    secrets::set(&name, &value).map_err(err)?;
    // The providers read their keys when the agent is built: build it again,
    // between tasks, so that the new key counts from the next one.
    if state.task.lock().unwrap().is_none() {
        state.agent.lock().unwrap().take();
    }
    tracing::info!("key {name} saved in the Keychain");
    Ok(())
}

#[tauri::command]
fn missing_api_keys(state: State<'_, AppState>) -> MissingKeys {
    missing_now(&state)
}

#[tauri::command]
fn has_secret(name: String) -> bool {
    secrets::is_set(&name)
}

#[tauri::command]
fn hide_overlay(app: AppHandle) {
    close_overlay(&app);
}

/// Make the overlay window as big as its content, so that it never covers (and
/// takes the clicks of) more of the screen than what it shows. It stays
/// centred where it is.
#[tauri::command]
fn fit_overlay(app: AppHandle, width: f64, height: f64) -> CmdResult {
    let Some(w) = app.get_webview_window(OVERLAY) else {
        return Ok(());
    };
    let scale = w.scale_factor().map_err(err)?;
    let old = w.outer_size().map_err(err)?.to_logical::<f64>(scale);
    let at = w.outer_position().map_err(err)?.to_logical::<f64>(scale);
    w.set_size(LogicalSize::new(width, height)).map_err(err)?;
    w.set_position(LogicalPosition::new(at.x + (old.width - width) / 2.0, at.y))
        .map_err(err)
}

/// Typing mode needs keyboard focus in the overlay.
#[tauri::command]
fn focus_overlay(app: AppHandle) {
    if let Some(w) = app.get_webview_window(OVERLAY) {
        let _ = w.set_focus();
    }
}

/// Marks still on screen, for a marks window that has just loaded.
#[tauri::command]
fn marks(state: State<'_, AppState>) -> Vec<ShownMark> {
    let marks = state.marks.lock().unwrap();
    let now = Instant::now();
    marks
        .0
        .iter()
        .filter(|(t, _)| *t > now)
        .map(|(t, m)| {
            let mut m = m.clone();
            if m.mark.seconds > 0.0 {
                m.mark.seconds = (*t - now).as_secs_f64();
            }
            m
        })
        .collect()
}

#[tauri::command]
fn open_settings(app: AppHandle) -> CmdResult {
    // The overlay would cover the settings; keep it only to follow a task.
    let state = app.state::<AppState>();
    let busy = state.task.lock().unwrap().is_some();
    if let Some(w) = app.get_webview_window(OVERLAY).filter(|_| !busy) {
        stop_voice(&state);
        let _ = w.hide();
        sync_escape(&app);
    }
    if let Some(w) = app.get_webview_window("settings") {
        return w.set_focus().map_err(err);
    }
    WebviewWindowBuilder::new(
        &app,
        "settings",
        WebviewUrl::App("index.html?view=settings".into()),
    )
    .title("GlideAct")
    .inner_size(520.0, 700.0)
    .build()
    // This app has no Dock icon: its windows open behind the others.
    .and_then(|w| w.set_focus())
    .map_err(err)
}

pub fn run() {
    #[cfg(feature = "bench")]
    {
        let args: Vec<String> = std::env::args().collect();
        if let [_, mode, log] = args.as_slice() {
            if mode == "--bench" {
                if let Err(e) = bench::run(log) {
                    eprintln!("bench: {e:#}");
                    std::process::exit(1);
                }
                return;
            }
        }
    }
    init_logging();
    let cfg = Config::load_or_default().unwrap_or_else(|e| {
        tracing::error!("config: {e}; using defaults");
        Config::default()
    });
    // Before any thread starts reading the environment.
    secrets::load_into_env(&cfg);
    let hotkey = cfg.ui.hotkey.clone();

    tauri::Builder::default()
        // Registered first: a second launch quits at once, and the running app
        // shows its overlay instead, so two never listen to the same shortcut.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            summon(app)
        }))
        .manage(AppState {
            cfg: Mutex::new(cfg),
            ..Default::default()
        })
        .invoke_handler(tauri::generate_handler![
            start_task,
            send_command,
            voice_start,
            voice_stop,
            get_config,
            save_config,
            preferences,
            forget_preference,
            permissions,
            request_permissions,
            set_secret,
            has_secret,
            missing_api_keys,
            hide_overlay,
            fit_overlay,
            focus_overlay,
            open_settings,
            marks,
            clear_screen_marks,
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            app.handle().plugin(
                tauri_plugin_global_shortcut::Builder::new()
                    .with_handler(|app, shortcut, event| match event.state() {
                        state if shortcut.matches(Modifiers::empty(), Code::Escape) => {
                            if state == ShortcutState::Pressed {
                                tracing::debug!("overlay closed with Escape");
                                close_overlay(app);
                            }
                        }
                        ShortcutState::Pressed => {
                            let state = app.state::<AppState>();
                            let now = Instant::now();
                            let repeat = state
                                .last_press
                                .lock()
                                .unwrap()
                                .replace(now)
                                .is_some_and(|t| now - t < PRESS_REPEAT);
                            let push_to_talk = state.cfg.lock().unwrap().ui.push_to_talk;
                            tracing::debug!(repeat, "shortcut pressed");
                            if !repeat || push_to_talk {
                                summon(app)
                            }
                        }
                        ShortcutState::Released => released(app),
                    })
                    .build(),
            )?;
            if let Err(e) = app.global_shortcut().register(hotkey.as_str()) {
                tracing::error!("cannot register shortcut {hotkey}: {e}");
            }

            let show = MenuItem::with_id(
                app,
                "show",
                format!("Summon ({hotkey})"),
                true,
                None::<&str>,
            )?;
            let settings = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit GlideAct", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &settings, &quit])?;
            let tray = TrayIconBuilder::new()
                .icon_templated(tauri::include_image!("icons/tray.png"))
                .menu(&menu)
                .tooltip("GlideAct")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => summon(app),
                    "settings" => {
                        let _ = open_settings(app.clone());
                    }
                    "quit" => app.exit(0),
                    _ => {}
                });
            tray.build(app)?;
            let handle = app.handle().clone();
            glide_platform::on_step_aside(move |points| step_aside(&handle, points));
            preload_speech(app.handle());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running GlideAct");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stop_stops() {
        for t in [
            "Stop.",
            "stop stop",
            "Arrête !",
            "Arrête-toi.",
            "Arrête tout",
            "non stop",
            "STOP",
        ] {
            assert!(is_stop(t), "{t}");
        }
        for t in [
            "Arrête de cliquer",
            "stop le son",
            "Attends",
            "",
            "ça marche",
        ] {
            assert!(!is_stop(t), "{t}");
        }
    }

    #[test]
    fn tells_which_keys_are_missing() {
        let mut cfg = Config::default();
        let none = missing_keys(&cfg, |_| false);
        assert_eq!(none.planner.as_deref(), Some("ANTHROPIC_API_KEY"));
        assert_eq!(none.voice, None, "speech is recognised on this Mac");
        cfg.voice.stt.engine = SttEngine::Api;
        let api = missing_keys(&cfg, |_| false);
        assert_eq!(api.voice.as_deref(), Some("GROQ_API_KEY"));
        assert_eq!(missing_keys(&cfg, |_| true), MissingKeys::default());

        // A local model needs none.
        cfg.planner.base_url = Some("http://localhost:11434/v1".into());
        assert_eq!(missing_keys(&cfg, |_| false).planner, None);
        cfg.planner.base_url = None;
        cfg.planner.api_key_env = None;
        assert_eq!(missing_keys(&cfg, |_| false).planner, None);
    }
}
