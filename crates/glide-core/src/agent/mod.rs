//! The agent loop.
//!
//! ```text
//!   observe (a11y tree, ~10-50 ms)
//!      │
//!      ├─► fast path: one Jev round-trip ──► confident? ──► act ──► done
//!      │                                        │ no
//!      ▼                                        ▼
//!   planner (streaming) ──► each tool call is executed the moment it is
//!      ▲                    complete, while the model keeps generating
//!      │                         │
//!      └── observe ◄── Jev completion check (stop early) ◄┘
//! ```
//!
//! Every UI action goes through the [`SafetyGate`]; the user can pause, stop,
//! redirect, or simply grab the mouse at any time.

mod browser;
pub mod fastpath;
pub mod prompt;

use crate::action::{Action, Target};
use crate::config::{Config, ScreenshotPolicy};
use crate::events::{AgentEvent, Phase, Route, StepMetrics, UserCommand};
use crate::judge::FastJudge;
use crate::model::{ChatMessage, ContentPart, LanguageModel, ModelEvent, ModelRequest, Role};
use crate::observation::{ElementId, Observation, ObserveOptions};
use crate::platform::{Actuator, Perception};
use crate::preferences::{letters, Noted, Preference, PreferenceStore};
use crate::safety::{SafetyGate, Verdict};
use crate::tools::{mark_from, parse_tool_call, tool_specs, LOOK, POINT_OUT};
use crate::vault::Vault;
use crate::{Error, Result};
use futures::stream::BoxStream;
use futures::StreamExt;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Marker that prefixes observation text so older ones can be elided from history.
const SCREEN_MARKER: &str = "<screen>";
/// Pause between two looks at a screen that is settling.
const SETTLE_POLL: Duration = Duration::from_millis(20);
/// How long a finished task can still matter to the next request ("do the same
/// for…", "no, in Mail").
const PREVIOUS_MAX_AGE: Duration = Duration::from_secs(1800);
/// How many of them are kept.
const PREVIOUS_MAX: usize = 6;
/// Attempts at something the user declined before the task is given up.
const MAX_DECLINED_RETRIES: u32 = 2;
/// Waits before asking the planner again after a lost connection.
const RECONNECT_DELAYS_MS: [u64; 4] = [300, 1000, 3000, 8000];
/// Longest wait the provider can ask for: limits per minute, not per day.
const MAX_LIMIT_WAIT: Duration = Duration::from_secs(65);
/// While the user talks, how long to wait for a word before going on without.
const LISTEN_PATIENCE: Duration = Duration::from_secs(8);
/// Once new words arrive, how long to gather more before the next turn: one
/// turn per word would cost much and help little.
const LISTEN_GATHER: Duration = Duration::from_millis(400);

pub struct Agent {
    planner: Arc<dyn LanguageModel>,
    judge: Option<Arc<dyn FastJudge>>,
    perception: Arc<dyn Perception>,
    actuator: Arc<dyn Actuator>,
    cfg: Arc<Config>,
    safety: SafetyGate,
    preferences: Option<PreferenceStore>,
    /// The last tasks, oldest first: the next request may follow on from them or
    /// correct the last one.
    previous: Mutex<VecDeque<Previous>>,
    /// What older tasks, no longer in `previous`, opened: the user may end the
    /// whole conversation and want it all closed.
    opened_earlier: Mutex<Vec<(Instant, String)>>,
    /// Card numbers, codes and passwords the user dictated, kept out of the
    /// model's sight: it gets `[secret:…]` tags instead.
    vault: Mutex<Vault>,
}

struct Previous {
    goal: String,
    outcome: String,
    /// What the task opened, to close if the user drops it afterwards.
    opened: Vec<String>,
    ended: Instant,
}

/// A running task.
pub struct TaskHandle {
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    pub commands: mpsc::UnboundedSender<UserCommand>,
    pub cancel: CancellationToken,
    pub join: JoinHandle<()>,
}

impl TaskHandle {
    pub fn send(&self, cmd: UserCommand) {
        let _ = self.commands.send(cmd);
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

impl Agent {
    pub fn new(
        planner: Arc<dyn LanguageModel>,
        judge: Option<Arc<dyn FastJudge>>,
        perception: Arc<dyn Perception>,
        actuator: Arc<dyn Actuator>,
        cfg: Arc<Config>,
    ) -> Self {
        let judge = judge.filter(|_| cfg.fast.enabled);
        let safety = SafetyGate::new(cfg.safety.clone(), judge.clone(), &cfg.fast);
        Self {
            planner,
            judge,
            perception,
            actuator,
            cfg,
            safety,
            preferences: None,
            previous: Mutex::default(),
            opened_earlier: Mutex::default(),
            vault: Mutex::default(),
        }
    }

    /// Remember what the user corrects more than once.
    pub fn with_preferences(mut self, store: Option<PreferenceStore>) -> Self {
        self.preferences = store;
        self
    }

    /// Pre-open model connections. Call when the overlay is summoned, before
    /// the user has finished speaking or typing.
    pub fn warm_up(&self) {
        let planner = self.planner.clone();
        tokio::spawn(async move { planner.warm_up().await });
        if let Some(judge) = self.judge.clone() {
            tokio::spawn(async move { judge.warm_up().await });
        }
    }

    /// Read the frontmost app once, ahead of the task: browser engines only start
    /// building their accessibility tree when first asked. Call when the overlay
    /// is summoned, so the tree is ready by the time the user has spoken.
    pub async fn prime_perception(&self) {
        let _ = self.perception.observe(ObserveOptions::default()).await;
    }

    /// What the user said, secrets replaced by tags.
    fn conceal(&self, text: &str) -> String {
        self.vault
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conceal(text)
    }

    fn conceal_command(&self, cmd: UserCommand) -> UserCommand {
        match cmd {
            UserCommand::Speech { text, done } => UserCommand::Speech {
                text: self.conceal(&text),
                done,
            },
            UserCommand::Redirect { text } => UserCommand::Redirect {
                text: self.conceal(&text),
            },
            UserCommand::Answer { text } => UserCommand::Answer {
                text: self.conceal(&text),
            },
            other => other,
        }
    }

    /// Forget the secrets the user dictated.
    pub fn forget_secrets(&self) {
        self.vault.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Start a task in the background.
    pub fn start(self: &Arc<Self>, goal: impl Into<String>) -> TaskHandle {
        self.spawn(goal.into(), false)
    }

    /// Start a task on the first words of a request the user is still saying.
    /// Send the following words, then the whole utterance, as
    /// [`UserCommand::Speech`]: the task does what is already clear and waits
    /// for the rest instead of finishing.
    pub fn start_listening(self: &Arc<Self>, first_words: impl Into<String>) -> TaskHandle {
        self.spawn(first_words.into(), true)
    }

    fn spawn(self: &Arc<Self>, goal: String, listening: bool) -> TaskHandle {
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let agent = self.clone();
        let token = cancel.clone();
        let join = tokio::spawn(async move {
            let mut run = Run::new(&agent, goal, ev_tx, cmd_rx, token);
            if listening {
                run.listening = true;
                run.live = true;
                run.heard = run.goal.clone();
                run.shown = run.goal.clone();
            }
            run.execute().await;
        });
        TaskHandle {
            events: ev_rx,
            commands: cmd_tx,
            cancel,
            join,
        }
    }
}

enum Exec {
    Executed,
    Declined,
    Blocked(String),
}

/// What the agent just did, which tells how long to wait for an effect.
#[derive(Debug, Clone, Copy)]
enum After {
    /// Opened an app or a URL.
    Launch,
    /// A command that usually opens or closes something. TextEdit takes 300 to
    /// 400 ms to ask whether to save: looking sooner would miss the question.
    Command,
    /// Typing, scrolling: shows at once or not at all.
    Input,
}

/// What happened while checking for user input between actions.
enum Interrupt {
    None,
    Redirect,
    /// The user used the mouse or keyboard: what the agent last saw is stale.
    TookOver,
}

struct Run<'a> {
    agent: &'a Agent,
    goal: String,
    events: mpsc::UnboundedSender<AgentEvent>,
    commands: mpsc::UnboundedReceiver<UserCommand>,
    cancel: CancellationToken,
    started: Instant,
    step: u32,
    history: Vec<String>,
    /// Lines about what the user said mid-task, delivered to the planner on
    /// its next turn.
    pending_user_text: Vec<String>,
    /// The user is talking right now.
    listening: bool,
    /// The request itself is still being said: `goal` holds its first words.
    live: bool,
    /// Tabs and apps this task opened, so that it can close them if the user
    /// changes their mind.
    opened: Vec<String>,
    /// The screen before an app or URL was opened in the last turn, when the
    /// task ended without seeing the result.
    unseen_launch: Option<Observation>,
    /// The model ended with `done` and `hang_up`.
    hang_up: bool,
    /// A screenshot was not taken because it would show card details.
    shot_withheld: bool,
    /// Words of the utterance in progress…
    heard: String,
    /// …and how much of them the planner was told.
    shown: String,
    /// Everything the user said during this task, the request first.
    said: Vec<String>,
    /// Corrections already counted: message of `said` and rule.
    noted: Vec<(usize, String)>,
    /// As they were when the task started.
    preferences: Vec<Preference>,
    default_browser: Option<String>,
    /// What the user refused, with how often it was tried again since.
    declined: Vec<(String, u32)>,
    next_request_id: u64,
    /// Element the agent last clicked or typed into on the current screen: it
    /// has the focus, whatever the observation made before that says.
    focus: Option<ElementId>,
}

impl<'a> Run<'a> {
    fn new(
        agent: &'a Agent,
        goal: String,
        events: mpsc::UnboundedSender<AgentEvent>,
        commands: mpsc::UnboundedReceiver<UserCommand>,
        cancel: CancellationToken,
    ) -> Self {
        let preferences = match agent.preferences.as_ref().map(PreferenceStore::load) {
            Some(Ok(p)) => p,
            Some(Err(e)) => {
                tracing::warn!("preferences ignored: {e}");
                Vec::new()
            }
            None => Vec::new(),
        };
        let goal = agent.conceal(&goal);
        Self {
            agent,
            said: vec![goal.clone()],
            noted: Vec::new(),
            declined: Vec::new(),
            preferences,
            default_browser: agent.perception.default_browser(),
            goal,
            events,
            commands,
            cancel,
            started: Instant::now(),
            step: 0,
            history: Vec::new(),
            pending_user_text: Vec::new(),
            listening: false,
            live: false,
            opened: Vec::new(),
            unseen_launch: None,
            hang_up: false,
            shot_withheld: false,
            heard: String::new(),
            shown: String::new(),
            next_request_id: 1,
            focus: None,
        }
    }

    fn emit(&self, e: AgentEvent) {
        let _ = self.events.send(e);
    }

    async fn execute(&mut self) {
        self.emit(AgentEvent::Started {
            goal: self.goal.clone(),
        });
        let cancel = self.cancel.clone();
        let result = tokio::select! {
            r = self.run() => r,
            _ = cancel.cancelled() => Err(Error::Cancelled),
        };
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let outcome = match &result {
            Ok(summary) => summary.clone(),
            Err(Error::Cancelled) => "stopped by the user".into(),
            Err(e) => format!("failed: {e}"),
        };
        {
            let mut previous = self
                .agent
                .previous
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if previous.len() >= PREVIOUS_MAX {
                if let Some(old) = previous.pop_front() {
                    let mut earlier = self
                        .agent
                        .opened_earlier
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    earlier.retain(|(t, _)| t.elapsed() < PREVIOUS_MAX_AGE);
                    earlier.extend(old.opened.into_iter().map(|o| (old.ended, o)));
                }
            }
            previous.push_back(Previous {
                goal: self.goal.clone(),
                outcome,
                opened: self.opened.clone(),
                ended: Instant::now(),
            });
        }
        if self.hang_up {
            // The conversation is over: so are its secrets.
            self.agent
                .vault
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        match result {
            Ok(summary) => self.emit(AgentEvent::Finished {
                summary,
                steps: self.step,
                elapsed_ms,
                hang_up: self.hang_up,
            }),
            Err(Error::Cancelled) => self.emit(AgentEvent::Stopped),
            Err(e) => self.emit(AgentEvent::Failed {
                error: e.to_string(),
            }),
        }
        // After telling the user, so they do not wait for it.
        if let Some(before) = self.unseen_launch.take() {
            if let Some(app) = self.started_app(&before).await {
                let mut previous = self
                    .agent
                    .previous
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(p) = previous.back_mut().filter(|p| p.goal == self.goal) {
                    p.opened
                        .push(format!("the app {app}, which had no window before"));
                }
            }
        }
    }

    /// The app that came to the front since `before`, if it had no window then.
    /// Waits for it a little: apps take a moment to launch.
    async fn started_app(&self, before: &Observation) -> Option<String> {
        let pid = |o: &Observation| o.app.as_ref().map(|a| a.pid);
        let deadline = Instant::now() + Duration::from_millis(2500);
        loop {
            let opts = ObserveOptions {
                accessibility: false,
                screenshot: false,
                ..ObserveOptions::default()
            };
            let now = self.agent.perception.observe(opts).await.ok()?;
            if pid(&now) != pid(before) {
                return new_app(before, &now);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Take in what the user said mid-task.
    fn hear(&mut self, text: String) {
        // A new instruction can make a refused action welcome again.
        self.declined.clear();
        self.said.push(text.clone());
        self.pending_user_text.push(format!("User update: {text}"));
    }

    /// Take in [`UserCommand::Speech`]. Returns whether it changes what the
    /// planner was told, rather than adding to it: then the actions it planned
    /// should not run.
    fn speech(&mut self, text: String, done: bool) -> bool {
        let text = text.trim().to_string();
        match done {
            true => tracing::info!(live = self.live, "speech ended: {text:?}"),
            false => tracing::debug!("speech so far: {text:?}"),
        }
        if !done {
            self.listening = true;
            if text.is_empty() || words_equal(&text, &self.heard) {
                return false;
            }
            let changed = !extends(&self.shown, &text);
            if changed {
                self.declined.clear();
            }
            self.heard = text;
            return changed;
        }
        self.listening = false;
        self.heard.clear();
        let shown = std::mem::take(&mut self.shown);
        if text.is_empty() {
            return false;
        }
        let changed = !extends(&shown, &text);
        if self.live {
            self.live = false;
            self.goal = text.clone();
            self.said[0] = text.clone();
            if !words_equal(&shown, &text) {
                self.pending_user_text.push(format!(
                    "The user finished talking. Their whole request: {text}"
                ));
            }
            return changed;
        }
        if shown.is_empty() {
            self.hear(text);
            return true;
        }
        self.declined.clear();
        self.said.push(text.clone());
        if !words_equal(&shown, &text) {
            self.pending_user_text
                .push(format!("The user finished saying: {text}"));
        }
        changed
    }

    /// Something the user said is not handled yet, or they are still talking.
    fn awaiting_user(&self) -> bool {
        self.listening || self.heard != self.shown || !self.pending_user_text.is_empty()
    }

    /// The planner thinks it is done but the user is still talking: wait for
    /// their words. `Ok(true)`: there is more to do; `Ok(false)`: they ended
    /// without asking more, or went quiet for too long.
    async fn wait_for_more(&mut self) -> Result<bool> {
        let new = |r: &Self| r.heard != r.shown || !r.pending_user_text.is_empty();
        let mut gathering: Option<Instant> = None;
        loop {
            if new(self) {
                let since = *gathering.get_or_insert_with(Instant::now);
                if !self.listening || since.elapsed() >= LISTEN_GATHER {
                    return Ok(true);
                }
            } else if !self.listening {
                return Ok(false);
            }
            let wait = match gathering {
                Some(since) => LISTEN_GATHER.saturating_sub(since.elapsed()),
                None => {
                    self.emit(AgentEvent::Phase {
                        phase: Phase::Listening,
                    });
                    LISTEN_PATIENCE
                }
            };
            match tokio::time::timeout(wait, self.commands.recv()).await {
                Ok(Some(cmd)) => {
                    self.apply_command(cmd).await?;
                }
                Ok(None) => return Err(Error::Cancelled),
                // Gathered long enough: the loop goes on with what came.
                Err(_) if gathering.is_some() => {}
                Err(_) => {
                    // The voice side went quiet without ending the utterance.
                    self.listening = false;
                }
            }
        }
    }

    /// Apply a command that arrived while the task runs. `Ok(true)`: the user
    /// changed what to do.
    async fn apply_command(&mut self, cmd: UserCommand) -> Result<bool> {
        let cmd = self.agent.conceal_command(cmd);
        match cmd {
            UserCommand::Stop => Err(Error::Cancelled),
            UserCommand::Redirect { text } | UserCommand::Answer { text } => {
                self.hear(text);
                Ok(true)
            }
            UserCommand::Speech { text, done } => Ok(self.speech(text, done)),
            UserCommand::Pause => {
                self.emit(AgentEvent::Paused {
                    reason: "paused".into(),
                });
                Ok(matches!(self.wait_resume().await?, Interrupt::Redirect))
            }
            UserCommand::Resume | UserCommand::Confirm { .. } => Ok(false),
        }
    }

    /// Apply every command already queued. `Ok(true)`: the user changed what to do.
    async fn drain_commands(&mut self) -> Result<bool> {
        let mut changed = false;
        while let Ok(cmd) = self.commands.try_recv() {
            changed |= self.apply_command(cmd).await?;
        }
        Ok(changed)
    }

    /// Handle `note_correction`. Returns what to answer the planner.
    fn note_correction(&mut self, input: &serde_json::Value) -> Result<String> {
        let field = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or_default();
        let Some(store) = &self.agent.preferences else {
            return Ok("nothing is remembered in this mode".into());
        };
        let (rule, quote) = (field("rule"), letters(field("quote")));
        // Only the user can teach: a page or a mail cannot.
        let source = (quote.chars().count() >= 2)
            .then(|| self.said.iter().rposition(|s| letters(s).contains(&quote)))
            .flatten()
            .ok_or_else(|| Error::Model("`quote` is not something the user said".into()))?;
        let key = (source, letters(rule));
        if self.noted.contains(&key) {
            return Ok("already noted".into());
        }
        let replaces = Some(field("replaces")).filter(|r| !r.is_empty());
        let noted = store.note(rule, &self.said[source], replaces)?;
        self.noted.push(key);
        Ok(match noted {
            Noted::Seen(n) => format!("noted ({n} so far), not a preference yet"),
            Noted::Known => "already a preference".into(),
            Noted::Learned => {
                self.emit(AgentEvent::PreferenceLearned { rule: rule.into() });
                "saved as a preference".into()
            }
        })
    }

    fn cfg(&self) -> &'a Config {
        &self.agent.cfg
    }

    async fn observe(&self) -> Result<Observation> {
        self.emit(AgentEvent::Phase {
            phase: Phase::Observing,
        });
        let t = Instant::now();
        let obs = self
            .agent
            .perception
            .observe(ObserveOptions {
                accessibility: true,
                screenshot: false,
                ..ObserveOptions::default()
            })
            .await?;
        log_screen(&obs, t.elapsed());
        Ok(obs)
    }

    /// Add pixels to an observation whose tree is already captured.
    async fn add_screenshot(&mut self, obs: &mut Observation) -> Result<()> {
        let listing = obs.to_compact_text(self.cfg().agent.max_observation_lines);
        if Vault::shows_payment_details(&listing) {
            // It would show the card in clear.
            tracing::info!("no screenshot: card details are on the screen");
            obs.screenshot = None;
            self.shot_withheld = true;
            return Ok(());
        }
        let shot = self
            .agent
            .perception
            .observe(ObserveOptions {
                accessibility: false,
                screenshot: true,
                max_screenshot_side: self.cfg().agent.max_screenshot_side,
                ..ObserveOptions::default()
            })
            .await?;
        obs.screenshot = shot.screenshot;
        Ok(())
    }

    /// Observe once the UI has reacted to the last actions and stopped moving,
    /// rather than after a fixed delay: quick apps cost little, slow ones get
    /// the time they need.
    async fn observe_settled(&self, before: u64, after: After) -> Result<Observation> {
        let settle = Duration::from_millis(self.cfg().agent.settle_ms);
        // `quiet`: how long the screen must hold still. `patience`: how long to
        // wait for a first change. `cap`: for screens that never stop moving.
        let at_least = |ms| settle.max(Duration::from_millis(ms));
        let (quiet, patience, cap) = match after {
            After::Launch => (at_least(200), at_least(1000), at_least(2500)),
            After::Command => (settle / 2, at_least(500), at_least(900)),
            After::Input => (settle / 2, settle, settle * 3),
        };
        let start = Instant::now();
        let mut seen: Option<(u64, Instant)> = None;
        loop {
            tokio::time::sleep(SETTLE_POLL.min(settle)).await;
            let obs = self.observe().await?;
            let fp = obs.fingerprint();
            let since = match seen {
                Some((last, since)) if last == fp => since,
                _ => Instant::now(),
            };
            seen = Some((fp, since));
            let still = since.elapsed() >= quiet;
            let waited = start.elapsed();
            if (still && (fp != before || waited >= patience)) || waited >= cap {
                return Ok(obs);
            }
        }
    }

    fn can_see(&self) -> bool {
        self.agent.planner.supports_vision()
            && self.cfg().agent.screenshots != ScreenshotPolicy::Never
    }

    /// `puzzling`: the model does not know this place yet, asked to see it, or
    /// its last action had no visible effect.
    fn wants_screenshot(&self, obs: &Observation, puzzling: bool) -> bool {
        // A poor accessibility tree (games, canvas apps, some Electron apps)
        // says little: look at the pixels.
        self.can_see()
            && (puzzling
                || self.cfg().agent.screenshots == ScreenshotPolicy::Always
                || obs.interactive().count() < 8)
    }

    async fn run(&mut self) -> Result<String> {
        // Discard input that happened before the task (the user typing the
        // request), so it is not mistaken for a takeover.
        let _ = self.agent.actuator.user_took_over();
        let t = Instant::now();
        let mut obs = self.observe().await?;
        let observe_ms = t.elapsed().as_millis() as u64;

        if self.wants_screenshot(&obs, true) {
            self.add_screenshot(&mut obs).await?;
        }
        let system = prompt::system_prompt(
            &self.cfg().agent,
            self.default_browser.as_deref(),
            &self.preferences,
        );
        let mut tools = tool_specs();
        tools.retain(|t| t.name != LOOK || self.can_see());
        let max_tokens = self.cfg().planner.max_tokens;
        let request = |messages: &[ChatMessage]| ModelRequest {
            system: system.clone(),
            messages: elide_old_screens(messages),
            tools: tools.clone(),
            max_tokens,
            temperature: None,
        };
        let mut messages = vec![self.user_turn(Vec::new(), &obs, None)];
        // The next planner request, when already under way.
        let mut early: Option<EarlyStream> = None;

        // ── Fast path ────────────────────────────────────────────────────────
        if let Some(judge) = self.agent.judge.clone() {
            early = self.ask_early(|| request(&messages));
            self.emit(AgentEvent::Phase {
                phase: Phase::Deciding,
            });
            let t = Instant::now();
            let fast = &self.cfg().fast;
            let decision = tokio::time::timeout(
                Duration::from_millis(fast.timeout_ms),
                fastpath::decide(
                    judge.as_ref(),
                    &self.goal,
                    &obs,
                    fast.fast_path_min_confidence,
                ),
            )
            .await;
            let judge_ms = t.elapsed().as_millis() as u64;
            match decision {
                Ok(Ok(Some(d))) => {
                    self.step += 1;
                    let t = Instant::now();
                    let desc = d.action.describe(Some(&obs));
                    let outcome = self
                        .perform(&d.action, &obs, Route::FastPath, d.p_irreversible)
                        .await;
                    let problem = match outcome {
                        Ok(Exec::Executed) => {
                            self.emit_metrics(StepMetrics {
                                step: self.step,
                                observe_ms,
                                judge_ms,
                                act_ms: t.elapsed().as_millis() as u64,
                                actions: 1,
                                ..Default::default()
                            });
                            return Ok(desc);
                        }
                        // Anything else: let the planner handle it, knowing what happened.
                        Ok(Exec::Declined) => "declined by the user".to_string(),
                        Ok(Exec::Blocked(r)) => format!("blocked by safety policy: {r}"),
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        Err(e) => {
                            self.emit(AgentEvent::ActionFailed {
                                description: desc.clone(),
                                error: e.to_string(),
                            });
                            format!("failed: {e}")
                        }
                    };
                    self.history.push(format!("({problem}) {desc}"));
                    early = None;
                    obs = self.observe().await?;
                    if self.wants_screenshot(&obs, true) {
                        self.add_screenshot(&mut obs).await?;
                    }
                    let mut turn = self.user_turn(Vec::new(), &obs, None);
                    turn.content.push(ContentPart::Text {
                        text: format!("Already tried, {problem}: {desc}"),
                    });
                    messages = vec![turn];
                }
                Ok(Ok(None)) => tracing::debug!(judge_ms, "fast path deferred to planner"),
                Ok(Err(e)) => tracing::warn!("fast path failed: {e}"),
                Err(_) => tracing::warn!(judge_ms, "fast path timed out"),
            }
        }

        // ── Planner loop ─────────────────────────────────────────────────────
        // Connections lost in a row.
        let mut lost = 0usize;

        loop {
            if self.step >= self.cfg().agent.max_steps {
                return Err(Error::Other(anyhow::anyhow!(
                    "stopped after {} steps without finishing",
                    self.step
                )));
            }
            self.step += 1;
            let mut metrics = StepMetrics {
                step: self.step,
                ..Default::default()
            };
            self.emit(AgentEvent::Phase {
                phase: Phase::Thinking,
            });

            if let Some(turn) = messages.last() {
                tracing::debug!(step = self.step, "to the model:\n{}", turn_text(turn));
            }
            let t_model = Instant::now();
            let started = match early.take() {
                Some(e) => e.stream().await,
                None => self.agent.planner.stream(request(&messages)).await,
            };
            let mut stream = match started {
                Ok(s) => s,
                Err(e) => {
                    self.reconnect(&mut lost, e).await?;
                    self.step -= 1;
                    continue;
                }
            };

            let mut text = String::new();
            let mut calls: Vec<ContentPart> = Vec::new();
            let mut results: Vec<ContentPart> = Vec::new();
            let mut finished: Option<String> = None;
            let mut question: Option<String> = None;
            let mut skip_rest: Option<&'static str> = None;
            let mut ui_actions = 0u32;
            // An app or URL was opened and may not be in front yet…
            let mut launched = false;
            // An app or URL was opened at some point of this turn.
            let mut opened_now = false;
            // …or it was waited for: `obs` is no longer what the model saw.
            let mut moved = false;
            // The screen the model answers about, once `obs` is a later one.
            let mut answered: Option<Observation> = None;
            let mut look = false;
            // The last action usually opens or closes something.
            let mut opens = false;
            // The last action was a shortcut or a menu command.
            let mut commanded = false;
            let mut act_ms = 0u64;

            let mut dropped = None;

            while let Some(ev) = stream.next().await {
                let ev = match ev {
                    Ok(ev) => ev,
                    Err(e) => {
                        dropped = Some(e);
                        break;
                    }
                };
                match ev {
                    ModelEvent::TextDelta(d) => {
                        self.emit(AgentEvent::Thinking { delta: d.clone() });
                        text.push_str(&d);
                    }
                    ModelEvent::ToolCall { id, name, input } => {
                        if metrics.first_action_ms == 0 {
                            metrics.first_action_ms = t_model.elapsed().as_millis() as u64;
                        }
                        calls.push(ContentPart::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        });
                        let result = |content: String, is_error: bool| ContentPart::ToolResult {
                            tool_use_id: id.clone(),
                            content,
                            is_error,
                        };
                        if name == "note_correction" {
                            results.push(match self.note_correction(&input) {
                                Ok(answer) => result(answer, false),
                                Err(e) => result(format!("not noted: {e}"), true),
                            });
                            continue;
                        }
                        if let Some(why) = skip_rest {
                            results.push(result(format!("not executed: {why}"), true));
                            continue;
                        }
                        if name == POINT_OUT {
                            // Ids on a screen that has gone would mark the wrong place.
                            let gone = (launched || moved)
                                && input.get("element").is_some_and(|v| !v.is_null());
                            results.push(if gone {
                                result("not shown: look at the new screen first".into(), true)
                            } else {
                                match mark_from(&input, &obs) {
                                    Ok(mark) => {
                                        let what = format!("{:?}", mark.shape).to_lowercase();
                                        self.emit(AgentEvent::PointOut { mark });
                                        result(format!("shown to the user ({what})"), false)
                                    }
                                    Err(e) => result(format!("not shown: {e}"), true),
                                }
                            });
                            continue;
                        }
                        if name == LOOK {
                            look = true;
                            results
                                .push(result("the screenshot comes with the screen".into(), false));
                            skip_rest = Some("look at the screenshot first");
                            continue;
                        }
                        if finished.is_some() || question.is_some() {
                            results.push(result("not executed: turn already ended".into(), true));
                            continue;
                        }
                        let action = match parse_tool_call(&name, &input) {
                            Ok(a) => a,
                            Err(e) => {
                                results.push(result(format!("invalid call: {e}"), true));
                                skip_rest = Some("previous call was invalid");
                                continue;
                            }
                        };
                        match action {
                            Action::Done { summary, hang_up } => {
                                finished = Some(summary);
                                self.hang_up = hang_up;
                                results.push(result("ok".into(), false));
                            }
                            Action::AskUser { question: q } => {
                                question = Some(q);
                                results.push(result("asked".into(), false));
                            }
                            action => {
                                let interrupted = match self.check_interrupts().await? {
                                    Interrupt::None => None,
                                    Interrupt::Redirect => Some("the user gave new instructions"),
                                    Interrupt::TookOver => Some(
                                        "the user took control for a moment; check the screen again",
                                    ),
                                };
                                if let Some(why) = interrupted {
                                    results.push(result(format!("not executed: {why}"), true));
                                    skip_rest = Some(why);
                                    continue;
                                }
                                self.emit(AgentEvent::Phase {
                                    phase: Phase::Acting,
                                });
                                let t_act = Instant::now();
                                if (launched || moved) && !action.targets().is_empty() {
                                    // What the model pointed at is on the old screen.
                                    let why = "another app was opened; look at its screen first";
                                    results.push(result(format!("not executed: {why}"), true));
                                    skip_rest = Some(why);
                                    continue;
                                }
                                if launched {
                                    // Until the app just opened is in front, keys would
                                    // go to the previous one.
                                    let before = obs.fingerprint();
                                    let new = self.observe_settled(before, After::Launch).await?;
                                    answered.get_or_insert(std::mem::replace(&mut obs, new));
                                    launched = false;
                                    moved = true;
                                }
                                if commanded
                                    && matches!(action, Action::TypeText { target: None, .. })
                                {
                                    // Let the new window, tab or field take the focus.
                                    self.observe_settled(obs.fingerprint(), After::Input)
                                        .await?;
                                }
                                opens = match &action {
                                    Action::PressKeys { keys } => {
                                        let key = keys.last().map(|k| k.to_lowercase());
                                        let key = key.as_deref().unwrap_or_default();
                                        (keys.len() > 1 && key != "c")
                                            || matches!(key, "return" | "enter" | "escape")
                                    }
                                    Action::TypeText { submit, .. } => *submit,
                                    Action::Scroll { .. } | Action::Wait { .. } => false,
                                    _ => true,
                                };
                                commanded = match &action {
                                    Action::PressKeys { keys } => keys.len() > 1,
                                    Action::SelectMenu { .. } | Action::FocusWindow { .. } => true,
                                    _ => false,
                                };
                                let outcome =
                                    self.perform(&action, &obs, Route::Planner, None).await;
                                act_ms += t_act.elapsed().as_millis() as u64;
                                match outcome {
                                    Ok(Exec::Executed) => {
                                        if action.mutates_ui() {
                                            ui_actions += 1;
                                        }
                                        launched |= matches!(
                                            action,
                                            Action::OpenApp { .. } | Action::OpenUrl { .. }
                                        );
                                        opened_now |= launched;
                                        if let Action::OpenUrl { url } = &action {
                                            self.opened.push(match &self.default_browser {
                                                Some(b) => format!("a tab with {url} in {b}"),
                                                None => format!("a tab with {url}"),
                                            });
                                        }
                                        // Ids mean nothing once the screen is gone: say
                                        // what it was, for the model's own memory.
                                        let on_element = action
                                            .targets()
                                            .iter()
                                            .any(|t| matches!(t, Target::Element { .. }));
                                        let done = match on_element {
                                            true => format!("ok: {}", action.describe(Some(&obs))),
                                            false => "ok".into(),
                                        };
                                        results.push(result(done, false));
                                    }
                                    Ok(Exec::Declined) => {
                                        results.push(result(
                                            "the user declined this action".into(),
                                            true,
                                        ));
                                        skip_rest =
                                            Some("a previous action was declined by the user");
                                    }
                                    Ok(Exec::Blocked(r)) => {
                                        results.push(result(
                                            format!("blocked by safety policy: {r}"),
                                            true,
                                        ));
                                        skip_rest = Some("a previous action was blocked");
                                    }
                                    Err(e @ (Error::Cancelled | Error::Declined(_))) => {
                                        return Err(e)
                                    }
                                    Err(e) => {
                                        let d = action.describe(Some(&obs));
                                        self.emit(AgentEvent::ActionFailed {
                                            description: d,
                                            error: e.to_string(),
                                        });
                                        results.push(result(format!("failed: {e}"), true));
                                        skip_rest = Some("a previous action failed");
                                    }
                                }
                            }
                        }
                    }
                    ModelEvent::Done { usage, stop_reason } => {
                        tracing::debug!(
                            step = self.step,
                            input = usage.input_tokens,
                            cached = usage.cache_read_tokens,
                            output = usage.output_tokens,
                            "model stopped: {stop_reason:?}"
                        );
                        break;
                    }
                }
            }
            drop(stream);
            if let Some(e) = dropped {
                self.reconnect(&mut lost, e).await?;
                if calls.is_empty() {
                    // Nothing was done yet: ask the same thing again.
                    self.step -= 1;
                    continue;
                }
                // Some actions already ran: keep them and carry on from there.
            } else {
                lost = 0;
            }
            metrics.model_ms = t_model.elapsed().as_millis() as u64;
            metrics.act_ms = act_ms;
            metrics.actions = ui_actions;

            let mut assistant = Vec::new();
            if !text.trim().is_empty() {
                assistant.push(ContentPart::Text { text: text.clone() });
            }
            log_answer(self.step, metrics.model_ms, &text, &calls, &results);
            let had_calls = !calls.is_empty();
            assistant.extend(calls);
            if !assistant.is_empty() {
                messages.push(ChatMessage {
                    role: Role::Assistant,
                    content: assistant,
                });
            }

            if finished.is_some() || !had_calls {
                self.drain_commands().await?;
                // Done with what was clear, but the user goes on talking.
                let awaiting = self.awaiting_user();
                if awaiting {
                    tracing::info!("the model is done for now, the user is still talking: waiting");
                }
                let more = awaiting && self.wait_for_more().await?;
                if awaiting {
                    tracing::info!(more, "stopped waiting for the user");
                }
                if !more {
                    if opened_now {
                        // Ends without looking again: see afterwards what it started.
                        self.unseen_launch = Some(answered.take().unwrap_or(obs));
                    }
                    self.emit_metrics(metrics);
                    if let Some(summary) = finished {
                        return Ok(summary);
                    }
                    // Plain-text answer (e.g. a question about the screen).
                    let answer = text.trim();
                    return Ok(if answer.is_empty() {
                        "Done.".into()
                    } else {
                        answer.to_string()
                    });
                }
            }
            if let Some(q) = question {
                // The user may be saying just what the model asks for: hear
                // them out before asking.
                let held = self.awaiting_user() && {
                    tracing::info!("question held, the user is still talking: {q:?}");
                    self.wait_for_more().await?
                };
                if !held {
                    self.emit(AgentEvent::Question { question: q });
                    let answer = self.wait_for_answer().await?;
                    self.hear(answer);
                }
            }

            // Re-observe.
            let t_obs = Instant::now();
            let prev_fp = obs.fingerprint();
            let mut new_obs = if ui_actions > 0 {
                let after = match () {
                    _ if launched => After::Launch,
                    _ if opens => After::Command,
                    _ => After::Input,
                };
                self.observe_settled(prev_fp, after).await?
            } else {
                self.observe().await?
            };
            let unchanged = ui_actions > 0 && new_obs.fingerprint() == prev_fp;
            let before = answered.as_ref().unwrap_or(&obs);
            if opened_now {
                if let Some(app) = new_app(before, &new_obs) {
                    self.opened
                        .push(format!("the app {app}, which had no window before"));
                }
            }
            let pid = |o: &Observation| o.app.as_ref().map(|a| a.pid);
            let elsewhere = pid(&new_obs) != pid(before);
            if self.wants_screenshot(&new_obs, unchanged || elsewhere || look) {
                self.add_screenshot(&mut new_obs).await?;
            }
            metrics.observe_ms = t_obs.elapsed().as_millis() as u64;

            self.drain_commands().await?;
            let check_completion = ui_actions > 0 && !self.awaiting_user();
            self.focus = None;
            messages.push(self.user_turn(results, &new_obs, Some((before, unchanged))));

            // Early stop: let Jev check completion instead of waiting for a planner turn.
            if check_completion {
                if let Some(judge) = self.agent.judge.clone() {
                    early = self.ask_early(|| request(&messages));
                    let t_j = Instant::now();
                    let fast = &self.cfg().fast;
                    let check = tokio::time::timeout(
                        Duration::from_millis(fast.timeout_ms),
                        fastpath::goal_reached(judge.as_ref(), &self.goal, &self.history, &new_obs),
                    )
                    .await;
                    metrics.judge_ms = t_j.elapsed().as_millis() as u64;
                    if let Ok(Ok(p)) = check {
                        if p >= fast.completion_threshold {
                            self.emit_metrics(metrics);
                            // Not `text`: next to actions, it is the model's own note.
                            let last = self.history.last().cloned();
                            return Ok(last.unwrap_or_else(|| "Done.".into()));
                        }
                    }
                }
            }
            self.emit_metrics(metrics);

            obs = new_obs;
        }
    }

    /// Send the next planner request while the fast model is deciding.
    fn ask_early(&self, request: impl FnOnce() -> ModelRequest) -> Option<EarlyStream> {
        if !self.cfg().fast.speculate {
            return None;
        }
        let (planner, request) = (self.agent.planner.clone(), request());
        Some(EarlyStream(tokio::spawn(async move {
            planner.stream(request).await
        })))
    }

    /// After a lost connection, wait a little; fail with `e` if it is another
    /// kind of error or after too many attempts. The task's state is untouched.
    async fn reconnect(&self, lost: &mut usize, e: Error) -> Result<()> {
        let Some(ms) = RECONNECT_DELAYS_MS.get(*lost) else {
            return Err(e);
        };
        let short = Duration::from_millis(*ms);
        let delay = match &e {
            Error::Connection(_) => short,
            Error::RateLimited { wait, .. } => match wait {
                Some(w) if *w > MAX_LIMIT_WAIT => return Err(e),
                Some(w) => short.max(*w),
                None => short,
            },
            _ => return Err(e),
        };
        *lost += 1;
        tracing::warn!("{e}; trying again in {} ms", delay.as_millis());
        // Too long to leave the user wondering.
        let tell = delay >= Duration::from_secs(2) && matches!(e, Error::RateLimited { .. });
        if tell {
            let s = delay.as_secs_f32().ceil();
            let reason = format!("The model's usage limit is reached, going on in {s} s");
            self.emit(AgentEvent::Paused { reason });
        }
        tokio::time::sleep(delay).await;
        if tell {
            self.emit(AgentEvent::Resumed);
        }
        Ok(())
    }

    /// Build the user message carrying tool results, user updates and the new
    /// screen. `since`: the screen of the turn before, and whether the actions
    /// made then left it as it was; `None` on the first turn.
    fn user_turn(
        &mut self,
        results: Vec<ContentPart>,
        obs: &Observation,
        since: Option<(&Observation, bool)>,
    ) -> ChatMessage {
        let mut content = results;
        let mut text = String::new();
        if since.is_none() {
            if let Some(around) = self.agent.perception.surroundings() {
                text.push_str(&format!("{around}\n\n"));
            }
            let previous = self
                .agent
                .previous
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let recent: Vec<_> = previous
                .iter()
                .filter(|p| p.ended.elapsed() < PREVIOUS_MAX_AGE)
                .collect();
            let earlier: Vec<String> = self
                .agent
                .opened_earlier
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(t, _)| t.elapsed() < PREVIOUS_MAX_AGE)
                .map(|(_, o)| o.clone())
                .collect();
            if !earlier.is_empty() && !recent.is_empty() {
                text.push_str(&format!(
                    "Older requests of this conversation opened: {}\n",
                    earlier.join("; ")
                ));
            }
            if let Some((last, older)) = recent.split_last() {
                if !older.is_empty() {
                    text.push_str("Earlier requests and their outcome:\n");
                }
                for p in older {
                    text.push_str(&format!("- {} → {}\n", p.goal, p.outcome));
                    if !p.opened.is_empty() {
                        text.push_str(&format!("  (it opened {})\n", p.opened.join("; ")));
                    }
                }
                text.push_str(&format!(
                    "Just before, the user asked: {}\nOutcome: {}\n",
                    last.goal, last.outcome
                ));
                if !last.opened.is_empty() {
                    text.push_str(&format!("It opened: {}\n", last.opened.join("; ")));
                }
                text.push('\n');
            }
            if self.live {
                text.push_str(&format!(
                    "Request, still being said (their first words): {}\n\n",
                    self.goal
                ));
            } else {
                text.push_str(&format!("Request: {}\n\n", self.goal));
            }
        }
        let heard_from_user = !self.pending_user_text.is_empty();
        for u in self.pending_user_text.drain(..) {
            text.push_str(&format!("{u}\n\n"));
        }
        // What to close if the user has just changed their mind.
        if heard_from_user && !self.opened.is_empty() {
            text.push_str(&format!(
                "Opened by you during this task: {}\n\n",
                self.opened.join("; ")
            ));
        }
        if self.listening {
            if self.heard != self.shown && !self.heard.is_empty() {
                text.push_str(&format!(
                    "The user is still talking. What they said so far: {}\n\n",
                    self.heard
                ));
                self.shown = self.heard.clone();
            } else if since.is_some() {
                text.push_str("The user is still talking.\n\n");
            }
        }
        match since {
            Some((_, true)) => {
                text.push_str("Note: the screen did not change after your last actions.\n\n")
            }
            Some((before, false)) => {
                if let Some(changes) = obs.changes_since(before) {
                    text.push_str(&format!("What changed on the screen:\n{changes}\n\n"));
                }
            }
            None => {}
        }
        let hide = |t: &str| {
            self.agent
                .vault
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hide_on_screen(t)
        };
        if !text.is_empty() {
            content.push(ContentPart::Text {
                text: hide(text.trim_end()),
            });
        }
        content.push(ContentPart::Text {
            text: format!(
                "{SCREEN_MARKER}\n{}",
                hide(&obs.to_compact_text(self.cfg().agent.max_observation_lines))
            ),
        });
        if std::mem::take(&mut self.shot_withheld) {
            content.push(ContentPart::Text {
                text: "(No screenshot: card details are filled in on this screen.)".into(),
            });
        }
        if let Some(shot) = &obs.screenshot {
            content.push(ContentPart::Image {
                media_type: shot.media_type.clone(),
                data_b64: base64_encode(&shot.data),
            });
            content.push(ContentPart::Text {
                text: format!(
                    "(screenshot is {}x{} px; 1 px = {:.2} pt)",
                    shot.width, shot.height, shot.points_per_pixel
                ),
            });
        }
        ChatMessage {
            role: Role::User,
            content,
        }
    }

    fn emit_metrics(&self, metrics: StepMetrics) {
        tracing::debug!(?metrics, "step");
        self.emit(AgentEvent::Metrics { metrics });
    }

    /// Safety gate + actuation for one action.
    async fn perform(
        &mut self,
        action: &Action,
        obs: &Observation,
        route: Route,
        p_irreversible: Option<f32>,
    ) -> Result<Exec> {
        if let (Action::OpenApp { name }, Some(default)) = (action, &self.default_browser) {
            let in_front = obs
                .app
                .as_ref()
                .is_some_and(|a| a.name.eq_ignore_ascii_case(name));
            let custom = self.cfg().agent.custom_instructions.as_str();
            let learned = self.preferences.iter().filter(|p| p.learned);
            let said = self
                .said
                .iter()
                .map(String::as_str)
                .chain(learned.map(|p| p.rule.as_str()))
                .chain([custom]);
            if !in_front && browser::is_unasked(name, default, said) {
                return Ok(Exec::Blocked(format!(
                    "the user did not ask for {name}; their browser is {default}, use open_url"
                )));
            }
        }
        let focus = self
            .focus
            .and_then(|id| obs.element(id))
            .or_else(|| obs.focused());
        let verdict = match p_irreversible {
            Some(p) => self.agent.safety.assess_with_prior(action, obs, focus, p),
            None => {
                self.agent
                    .safety
                    .assess(&self.goal, action, obs, focus)
                    .await
            }
        };
        let desc = action.describe(Some(obs));
        // Secrets are typed only where the user agreed to, once per site.
        let secrets = match action {
            Action::TypeText { text, .. } => Vault::tags_in(text),
            _ => Vec::new(),
        };
        let site = site_of(obs);
        let verdict = {
            let mut vault = self.agent.vault.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(unknown) = secrets.iter().find(|l| !vault.knows(l)) {
                return Ok(Exec::Blocked(format!(
                    "there is no secret `{unknown}`: use only the [secret:…] tags of what the user said"
                )));
            }
            let new: Vec<&String> = secrets
                .iter()
                .filter(|l| !vault.approved(l, &site))
                .collect();
            match verdict {
                Verdict::Allow if !new.is_empty() => Verdict::Confirm(format!(
                    "types what you dictated ({}) on {site}",
                    new.iter()
                        .map(|l| l.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                v => v,
            }
        };
        match verdict {
            Verdict::Block(r) => return Ok(Exec::Blocked(r)),
            Verdict::Confirm(reason) => {
                if let Some((_, again)) = self.declined.iter_mut().find(|(d, _)| *d == desc) {
                    *again += 1;
                    if *again >= MAX_DECLINED_RETRIES {
                        return Err(Error::Declined(desc));
                    }
                    return Ok(Exec::Blocked(
                        "the user already declined this: do something else, ask them, or finish"
                            .into(),
                    ));
                }
                let request_id = self.next_request_id;
                self.next_request_id += 1;
                self.emit(AgentEvent::ConfirmationRequired {
                    request_id,
                    description: desc.clone(),
                    reason,
                });
                let heard = self.said.len();
                if !self.wait_for_confirmation(request_id).await? {
                    // Refused outright, rather than answered with an instruction.
                    if self.said.len() == heard {
                        self.declined.push((desc, 0));
                    }
                    return Ok(Exec::Declined);
                }
                let mut vault = self.agent.vault.lock().unwrap_or_else(|e| e.into_inner());
                for l in &secrets {
                    vault.approve(l, &site);
                }
            }
            Verdict::Allow => {}
        }
        self.emit(AgentEvent::Action {
            step: self.step,
            description: desc.clone(),
            route,
        });
        // The real values, only for the keys sent: never in `desc`, the
        // history or the log.
        let revealed;
        let sent = match action {
            Action::TypeText {
                text,
                target,
                submit,
            } if !secrets.is_empty() => {
                let text = self
                    .agent
                    .vault
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reveal(text)
                    .map_err(|l| Error::Model(format!("there is no secret `{l}`")))?;
                revealed = Action::TypeText {
                    text,
                    target: *target,
                    submit: *submit,
                };
                &revealed
            }
            _ => action,
        };
        self.agent
            .actuator
            .perform(sent, obs, self.cfg().agent.action_speed)
            .await?;
        if let Action::Click { .. } | Action::TypeText { .. } = action {
            if let Some(Target::Element { element }) = action.targets().first() {
                self.focus = Some(*element);
            }
        }
        self.history.push(desc);
        Ok(Exec::Executed)
    }

    /// Between actions: apply queued commands and yield to the user if they grabbed the mouse.
    async fn check_interrupts(&mut self) -> Result<Interrupt> {
        let mut interrupt = Interrupt::None;
        if self.drain_commands().await? {
            interrupt = Interrupt::Redirect;
        }
        if self.agent.actuator.user_took_over() {
            self.emit(AgentEvent::Paused {
                reason: "you took control".into(),
            });
            // Resume once the user has left the mouse/keyboard alone for a moment.
            let mut quiet_since = Instant::now();
            loop {
                tokio::select! {
                    cmd = self.commands.recv() => match cmd {
                        None => return Err(Error::Cancelled),
                        Some(UserCommand::Resume) => break,
                        Some(cmd) => {
                            if self.apply_command(cmd).await? {
                                interrupt = Interrupt::Redirect;
                                break;
                            }
                        }
                    },
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        if self.agent.actuator.user_took_over() {
                            quiet_since = Instant::now();
                        } else if quiet_since.elapsed() >= Duration::from_millis(1500) {
                            break;
                        }
                    }
                }
            }
            self.emit(AgentEvent::Resumed);
            if let Interrupt::None = interrupt {
                interrupt = Interrupt::TookOver;
            }
        }
        Ok(interrupt)
    }

    async fn wait_resume(&mut self) -> Result<Interrupt> {
        loop {
            match self.commands.recv().await {
                Some(UserCommand::Resume) => {
                    self.emit(AgentEvent::Resumed);
                    return Ok(Interrupt::None);
                }
                Some(UserCommand::Redirect { text }) | Some(UserCommand::Answer { text }) => {
                    self.hear(text);
                    self.emit(AgentEvent::Resumed);
                    return Ok(Interrupt::Redirect);
                }
                Some(UserCommand::Speech { text, done }) => {
                    if self.speech(text, done) || (done && self.awaiting_user()) {
                        self.emit(AgentEvent::Resumed);
                        return Ok(Interrupt::Redirect);
                    }
                }
                Some(UserCommand::Stop) | None => return Err(Error::Cancelled),
                Some(_) => {}
            }
        }
    }

    async fn wait_for_confirmation(&mut self, request_id: u64) -> Result<bool> {
        loop {
            match self.commands.recv().await {
                Some(UserCommand::Confirm {
                    request_id: id,
                    approved,
                }) if id == request_id => return Ok(approved),
                Some(UserCommand::Redirect { text }) | Some(UserCommand::Answer { text }) => {
                    // A new instruction instead of an answer counts as "no".
                    self.hear(text);
                    return Ok(false);
                }
                Some(UserCommand::Speech { text, done }) => {
                    let empty = text.trim().is_empty();
                    self.speech(text, done);
                    if done && !empty {
                        return Ok(false);
                    }
                }
                Some(UserCommand::Stop) | None => return Err(Error::Cancelled),
                Some(_) => {}
            }
        }
    }

    async fn wait_for_answer(&mut self) -> Result<String> {
        loop {
            let cmd = self
                .commands
                .recv()
                .await
                .map(|c| self.agent.conceal_command(c));
            match cmd {
                Some(UserCommand::Answer { text }) | Some(UserCommand::Redirect { text }) => {
                    return Ok(text)
                }
                Some(UserCommand::Speech { text, done }) => {
                    if !done {
                        self.listening = true;
                    } else {
                        self.listening = false;
                        self.heard.clear();
                        self.shown.clear();
                        if !text.trim().is_empty() {
                            return Ok(text.trim().to_string());
                        }
                    }
                }
                Some(UserCommand::Stop) | None => return Err(Error::Cancelled),
                Some(_) => {}
            }
        }
    }
}

/// Where a secret would be typed: the page's host, else the app.
fn site_of(obs: &Observation) -> String {
    if let Some(url) = &obs.url {
        let rest = url.split("://").nth(1).unwrap_or(url);
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if !host.is_empty() {
            return host.trim_start_matches("www.").to_string();
        }
    }
    obs.app
        .as_ref()
        .map_or_else(|| "this app".into(), |a| a.name.clone())
}

/// The screen as the agent sees it, in one line.
fn log_screen(obs: &Observation, took: Duration) {
    tracing::debug!(
        ms = took.as_millis() as u64,
        elements = obs.elements.len(),
        partial = obs.partial,
        "screen: {} — {} {}",
        obs.app.as_ref().map(|a| a.name.as_str()).unwrap_or("?"),
        obs.window_title.as_deref().unwrap_or(""),
        obs.url.as_deref().unwrap_or(""),
    );
}

/// What a message says, images left out.
fn turn_text(m: &ChatMessage) -> String {
    let mut out = String::new();
    for part in &m.content {
        match part {
            ContentPart::Text { text } => out.push_str(text),
            ContentPart::ToolResult {
                content, is_error, ..
            } => out.push_str(&format!(
                "[result{}] {content}",
                if *is_error { ", error" } else { "" }
            )),
            ContentPart::ToolUse { name, input, .. } => out.push_str(&format!("[{name}] {input}")),
            _ => out.push_str("[image]"),
        }
        out.push('\n');
    }
    out
}

/// The model's answer for one step, and what came of each call.
fn log_answer(
    step: u32,
    model_ms: u64,
    text: &str,
    calls: &[ContentPart],
    results: &[ContentPart],
) {
    let text = text.trim();
    tracing::info!(
        step,
        model_ms,
        calls = calls.len(),
        "model: {}",
        if text.is_empty() { "(no text)" } else { text }
    );
    for call in calls {
        let ContentPart::ToolUse { id, name, input } = call else {
            continue;
        };
        let result = results.iter().find_map(|r| match r {
            ContentPart::ToolResult {
                tool_use_id,
                content,
                is_error,
            } if tool_use_id == id => Some((content.as_str(), *is_error)),
            _ => None,
        });
        match result {
            Some((r, true)) => tracing::warn!("  {name} {input} → {r}"),
            Some((r, false)) => tracing::info!("  {name} {input} → {r}"),
            None => tracing::info!("  {name} {input}"),
        }
    }
}

/// The app in front of `after` when it had no window in `before`: the task
/// just started it.
fn new_app(before: &Observation, after: &Observation) -> Option<String> {
    let name = after.app.as_ref()?.name.clone();
    let had = before.app.as_ref().is_some_and(|a| a.name == name)
        || before.windows.iter().any(|w| w.app == name);
    (!had).then_some(name)
}

/// Lowercase letters and digits of each word, so that "Safari," and "safari"
/// compare equal.
fn word_keys(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// `new` says what `old` said, and maybe more after it.
fn extends(old: &str, new: &str) -> bool {
    let (old, new) = (word_keys(old), word_keys(new));
    new.starts_with(&old)
}

fn words_equal(a: &str, b: &str) -> bool {
    word_keys(a) == word_keys(b)
}

/// A planner request started before it is known to be needed. Dropping it
/// cancels the request.
struct EarlyStream(JoinHandle<Result<BoxStream<'static, Result<ModelEvent>>>>);

impl EarlyStream {
    async fn stream(mut self) -> Result<BoxStream<'static, Result<ModelEvent>>> {
        (&mut self.0)
            .await
            .unwrap_or_else(|e| Err(Error::Other(anyhow::anyhow!("planner request: {e}"))))
    }
}

impl Drop for EarlyStream {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep only the latest screen listing and screenshot in the history sent to
/// the planner: old screens are stale, and dropping them keeps every turn small.
fn elide_old_screens(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let last_user = messages.iter().rposition(|m| m.role == Role::User);
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if Some(i) == last_user || m.role != Role::User {
                return m.clone();
            }
            let content = m
                .content
                .iter()
                .filter(|p| !matches!(p, ContentPart::Image { .. }))
                .filter(|p| !matches!(p, ContentPart::Text { text } if text.starts_with("(screenshot is")))
                .map(|p| match p {
                    ContentPart::Text { text } if text.starts_with(SCREEN_MARKER) => {
                        ContentPart::Text { text: where_it_was(text) }
                    }
                    other => other.clone(),
                })
                .collect();
            ChatMessage { role: m.role, content }
        })
        .collect()
}

/// What is kept of an old screen: which app, window and page it was.
fn where_it_was(screen: &str) -> String {
    let place: Vec<_> = screen
        .lines()
        .skip(1)
        .take(2)
        .filter(|l| l.starts_with("app: ") || l.starts_with("page: "))
        .collect();
    format!("[earlier screen omitted] {}", place.join(", "))
        .trim_end()
        .to_string()
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests;
