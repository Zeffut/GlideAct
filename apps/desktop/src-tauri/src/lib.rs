//! GlideAct desktop shell.
//!
//! * a global shortcut summons a small always-on-top overlay at the top of the
//!   screen and (optionally) starts listening;
//! * a final transcript, or text typed in the overlay, starts a task — or
//!   redirects the running one;
//! * agent and voice events are forwarded to the overlay as Tauri events.

mod secrets;

use glide_core::agent::Agent;
use glide_core::config::Config;
use glide_core::events::{AgentEvent, UserCommand};
use glide_core::judge::FastJudge;
use glide_core::platform::Permissions;
use glide_voice::{Mode, OpenAiCompatibleStt, VoiceEvent, VoiceSession};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{
    AppHandle, Emitter, LogicalPosition, Manager, State, WebviewUrl, WebviewWindowBuilder,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

const OVERLAY: &str = "overlay";
const OVERLAY_WIDTH: f64 = 640.0;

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
    /// App that was frontmost when the overlay was summoned; gets focus back
    /// when a task starts so the agent acts on it, not on the overlay.
    target_app: Mutex<Option<i32>>,
}

type CmdResult<T = ()> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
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
    let planner = glide_models::build_model(&cfg.planner)?;
    let judge =
        glide_jev::JevClient::from_config(&cfg.fast)?.map(|j| Arc::new(j) as Arc<dyn FastJudge>);
    let p = platform();
    Ok(Arc::new(Agent::new(
        planner,
        judge,
        p.perception,
        p.actuator,
        Arc::new(cfg.clone()),
    )))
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
    if let Some(pid) = *state.target_app.lock().unwrap() {
        glide_platform::activate_app(pid);
    }
}

/// Start a task, or redirect the running one.
fn start_or_redirect(app: &AppHandle, goal: String) -> anyhow::Result<()> {
    let state = app.state::<AppState>();
    if let Some(t) = state.task.lock().unwrap().as_ref() {
        let _ = t.commands.send(UserCommand::Redirect { text: goal });
        return Ok(());
    }
    let agent = agent(&state)?;
    give_focus_back(&state);
    let handle = agent.start(goal);
    let glide_core::agent::TaskHandle {
        mut events,
        commands,
        cancel,
        ..
    } = handle;
    *state.task.lock().unwrap() = Some(TaskCtl { commands, cancel });
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(ev) = events.recv().await {
            let terminal = matches!(
                ev,
                AgentEvent::Finished { .. } | AgentEvent::Failed { .. } | AgentEvent::Stopped
            );
            let _ = app.emit("agent", &ev);
            if terminal {
                app.state::<AppState>().task.lock().unwrap().take();
            }
        }
        app.state::<AppState>().task.lock().unwrap().take();
    });
    Ok(())
}

fn start_voice(app: &AppHandle) -> anyhow::Result<()> {
    let state = app.state::<AppState>();
    if state.voice.lock().unwrap().is_some() {
        return Ok(());
    }
    let cfg = state.cfg.lock().unwrap().clone();
    let stt = Arc::new(OpenAiCompatibleStt::from_config(&cfg.voice.stt)?);
    let mode = if cfg.ui.push_to_talk {
        Mode::PushToTalk
    } else {
        Mode::HandsFree
    };
    let (session, mut events) = VoiceSession::start(&cfg.voice, stt.clone(), mode)?;
    tauri::async_runtime::spawn(async move {
        use glide_voice::SpeechToText;
        stt.warm_up().await;
    });
    *state.voice.lock().unwrap() = Some(session);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(ev) = events.recv().await {
            let ui = match ev {
                VoiceEvent::Level(value) => VoiceUiEvent::Level { value },
                VoiceEvent::SpeechStarted => {
                    // The user is talking: get the connections hot now.
                    if let Ok(a) = agent(&app.state::<AppState>()) {
                        a.warm_up();
                    }
                    VoiceUiEvent::SpeechStarted
                }
                VoiceEvent::Partial { text } => VoiceUiEvent::Partial { text },
                VoiceEvent::Final { text } => {
                    if let Err(e) = start_or_redirect(&app, text.clone()) {
                        let _ = app.emit(
                            "voice",
                            VoiceUiEvent::Error {
                                message: e.to_string(),
                            },
                        );
                    }
                    VoiceUiEvent::Final { text }
                }
                VoiceEvent::NoSpeech | VoiceEvent::Stopped => VoiceUiEvent::Stopped,
                VoiceEvent::Error(message) => VoiceUiEvent::Error { message },
            };
            let _ = app.emit("voice", ui);
        }
        app.state::<AppState>().voice.lock().unwrap().take();
    });
    Ok(())
}

fn stop_voice(state: &AppState) {
    if let Some(mut v) = state.voice.lock().unwrap().take() {
        v.stop();
    }
}

fn position_overlay(win: &tauri::WebviewWindow) {
    if let Ok(Some(m)) = win.primary_monitor() {
        let scale = m.scale_factor();
        let width = m.size().width as f64 / scale;
        let _ = win.set_position(LogicalPosition::new((width - OVERLAY_WIDTH) / 2.0, 36.0));
    }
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
    if visible && !busy && !push_to_talk {
        // Second press hides the overlay.
        stop_voice(&state);
        let _ = win.hide();
        return;
    }
    position_overlay(&win);
    // Shown without taking focus: the user's app stays frontmost.
    let _ = win.show();
    let _ = app.emit("summoned", ());
    if let Ok(a) = agent(&state) {
        a.warm_up();
    }
    if voice_enabled {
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
    Ok(())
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
fn set_secret(name: String, value: String) -> CmdResult {
    secrets::set(&name, &value).map_err(err)
}

#[tauri::command]
fn has_secret(name: String) -> bool {
    secrets::is_set(&name)
}

#[tauri::command]
fn hide_overlay(app: AppHandle, state: State<'_, AppState>) {
    stop_voice(&state);
    if let Some(w) = app.get_webview_window(OVERLAY) {
        let _ = w.hide();
    }
}

/// Typing mode needs keyboard focus in the overlay.
#[tauri::command]
fn focus_overlay(app: AppHandle) {
    if let Some(w) = app.get_webview_window(OVERLAY) {
        let _ = w.set_focus();
    }
}

#[tauri::command]
fn open_settings(app: AppHandle) -> CmdResult {
    if let Some(w) = app.get_webview_window("settings") {
        return w.set_focus().map_err(err);
    }
    WebviewWindowBuilder::new(
        &app,
        "settings",
        WebviewUrl::App("index.html?view=settings".into()),
    )
    .title("GlideAct Settings")
    .inner_size(680.0, 760.0)
    .build()
    .map(|_| ())
    .map_err(err)
}

pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = Config::load_or_default().unwrap_or_else(|e| {
        tracing::error!("config: {e}; using defaults");
        Config::default()
    });
    // Before any thread starts reading the environment.
    secrets::load_into_env(&cfg);
    let hotkey = cfg.ui.hotkey.clone();

    tauri::Builder::default()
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
            permissions,
            request_permissions,
            set_secret,
            has_secret,
            hide_overlay,
            focus_overlay,
            open_settings,
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            app.handle().plugin(
                tauri_plugin_global_shortcut::Builder::new()
                    .with_handler(|app, _shortcut, event| match event.state() {
                        ShortcutState::Pressed => summon(app),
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
            let mut tray = TrayIconBuilder::new()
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
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running GlideAct");
}
