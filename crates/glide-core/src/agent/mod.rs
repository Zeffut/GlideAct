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
mod reflex;

use crate::action::{Action, MouseButton, Target};
use crate::config::{Config, ScreenshotPolicy};
use crate::events::{AgentEvent, Phase, Route, StepMetrics, UserCommand};
use crate::judge::FastJudge;
use crate::model::{ChatMessage, ContentPart, LanguageModel, ModelEvent, ModelRequest, Role};
use crate::observation::{ElementId, Observation, ObserveOptions, UiElement};
use crate::platform::{Actuator, Perception};
use crate::preferences::{letters, Noted, Preference, PreferenceStore};
use crate::purchase;
use crate::safety::{SafetyGate, Verdict};
use crate::tools::{
    mark_from, parse_tool_call, target_from, tool_specs, wrong_id, CLEAR_MARKS, LOOK, POINT_OUT,
    REMEMBER,
};
use crate::vault::Vault;
use crate::{Error, Result};
use futures::stream::BoxStream;
use futures::StreamExt;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Marker that prefixes observation text so older ones can be elided from history.
const SCREEN_MARKER: &str = "<screen>";
/// Steps left to the model to ask the user, once over the step limit.
const LIMIT_GRACE: u32 = 3;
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
const LISTEN_GATHER: Duration = Duration::from_millis(60);
/// How many of the last words the fast model looks for on the screen.
const LATEST_WORDS: usize = 5;
/// How long a `wait` can last while the user talks: their next words end it.
const WAIT_FOR_WORDS_MS: u64 = 3000;
/// How long the planner's instructions stay in its provider's cache, nearly.
const CACHE_KEPT: Duration = Duration::from_secs(270);
/// How long an action planned on a pause waits for the end of the sentence.
const PAUSE_PATIENCE: Duration = Duration::from_secs(3);
/// How young a request to the planner must be to drop it only because it was
/// told that the user was still talking.
const WORTH_ASKING_ANEW: Duration = Duration::from_millis(700);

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
    /// Marks drawn with `point_out` still on the user's screen: their labels.
    marks: Mutex<Vec<String>>,
    /// Names on the last screen seen.
    on_screen: Mutex<Vec<String>>,
    /// When the planner was last sent its instructions.
    asked: Mutex<Option<Instant>>,
}

struct Previous {
    goal: String,
    /// What else the user said during it: answers, details, corrections.
    said: Vec<String>,
    /// Its only action, when "encore" may do it again (a scroll, an arrow key).
    repeat: Option<Action>,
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
            marks: Mutex::default(),
            on_screen: Mutex::default(),
            asked: Mutex::default(),
        }
    }

    /// Names on the last screen seen, which the user may say next.
    pub fn words_on_screen(&self) -> Vec<String> {
        self.on_screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
        // The instructions are half of what the first turn has to read: have
        // them in the provider's cache, which forgets them after five minutes.
        let stale = {
            let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
            let stale = asked.is_none_or(|t| t.elapsed() > CACHE_KEPT);
            if stale {
                *asked = Some(Instant::now());
            }
            stale
        };
        let request = stale.then(|| {
            let preferences = self.known_preferences();
            let browser = self.perception.default_browser();
            self.instructions(browser.as_deref(), &preferences)
        });
        tokio::spawn(async move {
            planner.warm_up().await;
            let Some(mut request) = request else { return };
            request.max_tokens = 1;
            request.messages.push(ChatMessage {
                role: Role::User,
                content: vec![ContentPart::Text { text: "-".into() }],
            });
            if let Ok(mut answer) = planner.stream(request).await {
                // Read by now, and so kept: the answer itself is of no use.
                let _ = answer.next().await;
            }
        });
        if let Some(judge) = self.judge.clone() {
            tokio::spawn(async move { judge.warm_up().await });
        }
    }

    fn known_preferences(&self) -> Vec<Preference> {
        match self.preferences.as_ref().map(PreferenceStore::load) {
            Some(Ok(p)) => p,
            Some(Err(e)) => {
                tracing::warn!("preferences ignored: {e}");
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    fn just_asked(&self) {
        *self.asked.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    fn can_see(&self) -> bool {
        self.planner.supports_vision() && self.cfg.agent.screenshots != ScreenshotPolicy::Never
    }

    /// What every request to the planner starts with.
    fn instructions(&self, browser: Option<&str>, preferences: &[Preference]) -> ModelRequest {
        let mut tools = tool_specs();
        tools.retain(|t| t.name != LOOK || self.can_see());
        ModelRequest {
            system: prompt::system_prompt(&self.cfg.agent, browser, preferences),
            messages: Vec::new(),
            tools,
            max_tokens: self.cfg.planner.max_tokens,
            temperature: None,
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
            UserCommand::Speech { text, done, pause } => UserCommand::Speech {
                text: self.conceal(&text),
                done,
                pause,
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

    /// The only action of the last request, if it was a minute ago at most
    /// and "encore" can do it again.
    fn last_repeatable(&self) -> Option<Action> {
        let previous = self.previous.lock().unwrap_or_else(|e| e.into_inner());
        let last = previous.back()?;
        (last.ended.elapsed() < AGAIN_WITHIN)
            .then(|| last.repeat.clone())
            .flatten()
    }

    /// The user took the marks off the screen themselves.
    pub fn marks_cleared(&self) {
        self.marks.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Forget the secrets the user dictated.
    pub fn forget_secrets(&self) {
        self.vault.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Start a task in the background.
    pub fn start(self: &Arc<Self>, goal: impl Into<String>) -> TaskHandle {
        self.spawn(goal.into(), None)
    }

    /// Start a task on the first words of a request the user is still saying.
    /// Send the following words, then the whole utterance, as
    /// [`UserCommand::Speech`]: the task does what is already clear and waits
    /// for the rest instead of finishing.
    pub fn start_listening(self: &Arc<Self>, first_words: impl Into<String>) -> TaskHandle {
        self.spawn(first_words.into(), Some(false))
    }

    /// The same when the user has just gone quiet: `words` are most likely the
    /// whole request, to be confirmed by the `done` that follows.
    pub fn start_at_pause(self: &Arc<Self>, words: impl Into<String>) -> TaskHandle {
        self.spawn(words.into(), Some(true))
    }

    /// `listening`: the user may still be talking, and whether they paused.
    fn spawn(self: &Arc<Self>, goal: String, listening: Option<bool>) -> TaskHandle {
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let agent = self.clone();
        let token = cancel.clone();
        let own = Some(cmd_tx.downgrade());
        let join = tokio::spawn(async move {
            let mut run = Run::new(&agent, goal, ev_tx, cmd_rx, token);
            run.to_self = own;
            if let Some(pause) = listening {
                run.listening = true;
                run.paused = pause;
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
    /// Asked to confirm, the user said something that is neither yes nor no.
    Unconfirmed,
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
    /// They have just gone quiet: `heard` is most likely all they had to say.
    paused: bool,
    /// The planner acts on words heard at a pause, still to be confirmed.
    on_trust: bool,
    /// The sentence ended with nothing more than the planner had been given.
    nothing_more: bool,
    /// The planner was last told that the user was still talking: it may have
    /// answered only that it waits.
    told_talking: bool,
    /// …and that turn brought no word that says something.
    asked_idle: bool,
    /// When the planner was last asked.
    asked_at: Instant,
    /// What the words just heard ask to open, to be done at once.
    leap: Option<reflex::Leap>,
    /// Looked for once per sentence.
    leapt: bool,
    /// Apps that can be opened, read when first needed.
    apps: Option<Vec<String>>,
    /// The request itself is still being said: `goal` holds its first words.
    live: bool,
    /// Tabs and apps this task opened, so that it can close them if the user
    /// changes their mind.
    opened: Vec<String>,
    /// What was clicked on the last screen shown to the model.
    clicked: Vec<ElementId>,
    /// What the last action did, when it was not on the element it named.
    instead: Option<String>,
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
    /// The model's latest note on what it is doing.
    last_note: String,
    /// The actions carried out, as the model gave them.
    performed: Vec<Action>,
    /// The last question asked, until something is done with its answer.
    unanswered: Option<String>,
    /// How many times it was asked again after talk that did not answer it.
    asked_again: u32,
    /// Steps allowed before the agent must check with the user…
    limit: u32,
    /// …which it was told to do.
    over_limit: bool,
    /// Corrections already counted: message of `said` and rule.
    noted: Vec<(usize, String)>,
    /// As they were when the task started.
    preferences: Vec<Preference>,
    default_browser: Option<String>,
    /// Where a fast answer about words being said comes back.
    to_self: Option<mpsc::WeakUnboundedSender<UserCommand>>,
    /// The screen the planner has, for the fast model to look words up in.
    seen: Option<Arc<Observation>>,
    /// The words it was last asked about.
    looked_up: String,
    /// What it found that the user names: element, name, words.
    named: Option<(ElementId, String, String)>,
    /// What was pressed already, by its own name or the one it stands for:
    /// the fast model presses nothing twice.
    tapped: Vec<String>,
    /// What the user refused, with how often it was tried again since.
    declined: Vec<(String, u32)>,
    /// Orders and payments tried since the user last spoke: site and button.
    bought: Vec<(String, String)>,
    /// Told to go on after a noise, and nothing done since.
    resumed: bool,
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
        let preferences = agent.known_preferences();
        let goal = agent.conceal(&goal);
        Self {
            agent,
            said: vec![goal.clone()],
            last_note: String::new(),
            performed: Vec::new(),
            unanswered: None,
            asked_again: 0,
            limit: agent.cfg.agent.max_steps,
            over_limit: false,
            noted: Vec::new(),
            to_self: None,
            seen: None,
            looked_up: String::new(),
            named: None,
            tapped: Vec::new(),
            declined: Vec::new(),
            bought: Vec::new(),
            resumed: false,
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
            paused: false,
            on_trust: false,
            nothing_more: false,
            told_talking: false,
            asked_idle: false,
            asked_at: Instant::now(),
            leap: None,
            leapt: false,
            apps: None,
            live: false,
            opened: Vec::new(),
            clicked: Vec::new(),
            instead: None,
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
            // Nothing to say, as after a quick scroll: the planner still needs
            // to know what was done.
            Ok(summary) if summary.is_empty() && !self.history.is_empty() => {
                let last = self.history.len().saturating_sub(3);
                format!("done, nothing said: {}", self.history[last..].join("; "))
            }
            Ok(summary) => summary.clone(),
            Err(Error::Cancelled) => "stopped by the user".into(),
            Err(e) => format!("failed: {e}"),
        };
        // Where it was, for a task that ended without its own summary.
        let outcome = match (&result, self.last_note.is_empty()) {
            (Err(_), false) => format!("{outcome} (its last note: {})", self.last_note),
            _ => outcome,
        };
        // Still waiting for an answer: the next request may well be it.
        let outcome = match &self.unanswered {
            Some(q) => format!("{outcome}; not finished, its question had no answer yet: {q}"),
            None => outcome,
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
                said: self.said.iter().skip(1).cloned().collect(),
                repeat: match (&result, self.performed.as_slice()) {
                    (Ok(_), [only]) if repeatable(only) => Some(only.clone()),
                    _ => None,
                },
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

    /// The next step is the last one allowed. A long task may be going round
    /// in circles: rather than stop dead and lose its place, the model is told
    /// to check with the user, and given a few steps to do it.
    fn check_in_if_due(&mut self) {
        if self.over_limit || self.step + 1 < self.limit {
            return;
        }
        self.over_limit = true;
        self.limit += LIMIT_GRACE;
        tracing::info!(step = self.step, "step limit reached: asking the user");
        self.pending_user_text.push(format!(
            "(From GlideAct: that is {} steps. Unless your very next action finishes the task, call ask_user now: say in one sentence where you are and what is in the way, and ask whether to go on.)",
            self.step
        ));
    }

    /// Take in what the user said mid-task.
    fn hear(&mut self, text: String) {
        // They are in the loop: the task gets a new allowance of steps.
        self.over_limit = false;
        self.limit = self.limit.max(self.step + self.cfg().agent.max_steps);
        // A new instruction can make a refused action welcome again.
        self.declined.clear();
        self.bought.clear();
        self.said.push(text.clone());
        self.pending_user_text.push(format!("User update: {text}"));
    }

    /// Take in [`UserCommand::Speech`]. Returns whether it changes what the
    /// planner was told, rather than adding to it: then the actions it planned
    /// should not run.
    fn speech(&mut self, text: String, done: bool, pause: bool) -> bool {
        let text = text.trim().to_string();
        match done {
            true => tracing::info!(live = self.live, "speech ended: {text:?}"),
            false => tracing::debug!(pause, "speech so far: {text:?}"),
        }
        if !done {
            self.listening = true;
            self.paused = pause && !text.is_empty();
            if self.live && self.paused {
                self.goal = text.clone();
            }
            if text.is_empty() || words_equal(&text, &self.heard) {
                return false;
            }
            let changed = !extends(&self.shown, &text);
            if changed {
                self.declined.clear();
            }
            self.heard = text;
            self.find_leap(&self.heard.clone(), self.paused);
            self.look_up();
            return changed;
        }
        self.listening = false;
        self.paused = false;
        self.heard.clear();
        let shown = std::mem::take(&mut self.shown);
        if text.is_empty() {
            if self.on_trust && !shown.is_empty() {
                // The careful transcript found no words where the quick one,
                // at the pause, had found some.
                self.on_trust = false;
                self.pending_user_text.push(format!(
                    "\"{shown}\" was most likely only a noise, not said by the user: do \
                     nothing more for it, and undo what you did for it."
                ));
                return true;
            }
            return false;
        }
        // The careful transcript often only spells a name otherwise ("Nanci",
        // "Nancy"): nothing to start over for.
        let same = same_words(&shown, &text);
        self.nothing_more = !self.on_trust && same;
        let changed = !same && !extends(&shown, &text);
        if !same {
            self.find_leap(&text, true);
        }
        self.leapt = false;
        if self.live {
            self.live = false;
            self.goal = text.clone();
            self.said[0] = text.clone();
            if !same {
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
        self.bought.clear();
        // An answer taken at a pause is there already.
        if self.said.last().is_some_and(|s| same_words(s, &shown)) && self.said.len() > 1 {
            self.said.pop();
        }
        self.said.push(text.clone());
        self.over_limit = false;
        self.limit = self.limit.max(self.step + self.cfg().agent.max_steps);
        if !same {
            self.pending_user_text
                .push(format!("The user finished saying: {text}"));
        }
        changed
    }

    /// Something the user said is not handled yet, or they are still talking.
    fn awaiting_user(&self) -> bool {
        self.listening
            || self.heard != self.shown
            || !self.pending_user_text.is_empty()
            || self.leap.is_some()
            || self.named.is_some()
    }

    /// In the middle of a sentence, new words that say something: a turn read
    /// on "avec de la" would only make the next word wait.
    fn grown(&self) -> bool {
        telling_words(&self.heard) > telling_words(&self.shown)
            || !extends(&self.shown, &self.heard)
    }

    /// The planner has something new to hear, rather than go on waiting.
    fn said_more(&self) -> bool {
        // Told that they were talking, it was waiting for the end.
        let over = self.told_talking && !self.listening;
        over || self.has_news() || (self.listening && self.grown())
    }

    /// The planner thinks it is done but the user is still talking: wait for
    /// their words. `Ok(true)`: there is more to do; `Ok(false)`: they ended
    /// without asking more, or went quiet for too long.
    async fn wait_for_more(&mut self) -> Result<bool> {
        let new = |r: &Self| {
            let midway = r.listening && !r.paused;
            (r.heard != r.shown && (!midway || r.grown())) || !r.pending_user_text.is_empty()
        };
        let mut gathering: Option<Instant> = None;
        loop {
            if self.leap.is_some() || self.named.is_some() {
                return Ok(true);
            }
            if new(self) {
                let since = *gathering.get_or_insert_with(Instant::now);
                if !self.listening || self.paused || since.elapsed() >= LISTEN_GATHER {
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
            UserCommand::Speech { text, done, pause } => Ok(self.speech(text, done, pause)),
            UserCommand::Pause => {
                self.emit(AgentEvent::Paused {
                    reason: "paused".into(),
                });
                Ok(matches!(self.wait_resume().await?, Interrupt::Redirect))
            }
            UserCommand::Named {
                element,
                name,
                words,
            } => {
                // Taken back since, or done already.
                let current = extends(&words, &self.heard) && self.listening;
                let new = self.seen.as_ref().is_some_and(|o| {
                    let what = stands_for(o, element);
                    what.is_some_and(|w| !self.tapped.contains(&w))
                        && crate::safety::is_light_click(&click_on(element), o)
                });
                if current && new {
                    self.named = Some((element, name, words));
                }
                Ok(false)
            }
            UserCommand::Resume | UserCommand::Confirm { .. } => Ok(false),
        }
    }

    /// Words the planner should have had before it answered: the end of the
    /// sentence, or all of it up to a pause.
    fn has_news(&self) -> bool {
        let same = same_words(&self.heard, &self.shown);
        // Told that they were still talking, it would only answer that it waits.
        let misled = self.told_talking && self.asked_at.elapsed() < WORTH_ASKING_ANEW;
        let quiet = self.listening && self.paused && (!same || misled);
        // Asked with nothing new to say, just before a word that matters.
        let midway = self.listening && !self.paused && self.asked_idle && self.grown();
        let found = self.leap.is_some() || self.named.is_some();
        quiet || midway || found || !self.pending_user_text.is_empty()
    }

    /// Ask the fast model whether the words just said name something on the
    /// screen: it answers in a tenth of the time the planner needs.
    fn look_up(&mut self) {
        let (Some(judge), Some(obs), Some(back)) = (
            self.agent.judge.clone(),
            self.seen.clone(),
            self.to_self.clone(),
        ) else {
            return;
        };
        if !extends(&self.looked_up, &self.heard) {
            self.looked_up.clear();
        }
        if self.leap.is_some() || telling_words(&self.heard) <= telling_words(&self.looked_up) {
            return;
        }
        self.looked_up = self.heard.clone();
        let words = self.heard.clone();
        let tapped = self.tapped.clone();
        let fast = &self.cfg().fast;
        let limit = Duration::from_millis(fast.timeout_ms);
        let sure = fast.fast_path_min_confidence.min(fastpath::MIN_NAMED);
        tokio::spawn(async move {
            let said: Vec<&str> = words.split_whitespace().collect();
            let done = |id| stands_for(&obs, id).is_some_and(|w| tapped.contains(&w));
            let latest = said[said.len().saturating_sub(LATEST_WORDS)..].join(" ");
            let asked = fastpath::named(judge.as_ref(), &words, &latest, done, &obs, sure);
            let Ok(Ok(Some(element))) = tokio::time::timeout(limit, asked).await else {
                return;
            };
            let all = || obs.elements.iter().chain(&obs.beyond);
            let name = all().find(|e| e.id == element).and_then(|e| e.name.clone());
            if let (Some(name), Some(back)) = (name, back.upgrade()) {
                let _ = back.send(UserCommand::Named {
                    element,
                    name,
                    words,
                });
            }
        });
    }

    /// Look in what was heard for something to open at once.
    fn find_leap(&mut self, words: &str, complete: bool) {
        if self.leapt {
            return;
        }
        let perception = self.agent.perception.clone();
        let apps = self.apps.get_or_insert_with(|| perception.apps());
        let Some(leap) = reflex::find(words, complete, apps) else {
            return;
        };
        self.leapt = true;
        // The user may want it opened elsewhere, or otherwise.
        let name = letters(&leap.name);
        let custom = self.cfg().agent.custom_instructions.clone();
        let mut rules = self.preferences.iter().map(|p| p.rule.as_str());
        let ruled = rules.any(|r| letters(r).contains(&name)) || letters(&custom).contains(&name);
        // Open already in another window: the planner knows how to get there.
        let elsewhere = matches!(leap.action, Action::OpenUrl { .. })
            && (self.agent.perception.surroundings()).is_some_and(|s| letters(&s).contains(&name));
        if !ruled && !elsewhere {
            self.leap = Some(leap);
        }
    }

    /// Open what the words asked for. `Some(only)`: done, and whether it was
    /// all they asked.
    async fn take_leap(&mut self, obs: &Observation) -> Result<Option<bool>> {
        let Some(leap) = self.leap.take() else {
            return Ok(None);
        };
        self.step += 1;
        if reflex::already_there(&leap, obs) {
            return Ok(None);
        }
        let done = self
            .perform(&leap.action, obs, Route::FastPath, Some(0.0))
            .await;
        match done {
            Ok(Exec::Executed) => {}
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            _ => return Ok(None),
        }
        tracing::info!("opened as soon as it was heard: {}", leap.name);
        if let Action::OpenUrl { url } = &leap.action {
            self.opened.push(match &self.default_browser {
                Some(b) => format!("a tab with {url} in {b}"),
                None => format!("a tab with {url}"),
            });
        }
        Ok(Some(leap.only))
    }

    /// Press what the user has just named. `Some`: done, and what to tell the
    /// planner.
    async fn press_named(&mut self, obs: &Observation) -> Result<Option<String>> {
        let Some((element, name, words)) = self.named.take() else {
            return Ok(None);
        };
        let action = click_on(element);
        // The screen may have changed since: the same thing must still be there.
        let mut all = obs.elements.iter().chain(&obs.beyond);
        let there = all.any(|e| e.id == element && e.name.as_deref() == Some(name.as_str()));
        if !there || !crate::safety::is_light_click(&action, obs) {
            return Ok(None);
        }
        self.tapped.extend(stands_for(obs, element));
        let done = self.perform(&action, obs, Route::FastPath, Some(0.0)).await;
        let what = self.instead.take();
        match done {
            Ok(Exec::Executed) => {}
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            _ => return Ok(None),
        }
        self.clicked.push(element);
        let what = what.unwrap_or_else(|| action.describe(Some(obs)));
        tracing::info!("done as soon as it was heard: {what}");
        Ok(Some(format!(
            "Just done for you when they said \"{words}\": {what}. Do not do it again; if it is \
             not what they meant, undo it. Go on with the rest."
        )))
    }

    /// The same once the planner has a turn to read: with the new screen.
    async fn leap_and_look(
        &mut self,
        obs: &mut Observation,
        messages: &mut Vec<ChatMessage>,
    ) -> Result<()> {
        let (note, after) = if let Some(name) = self.leap.as_ref().map(|l| l.name.clone()) {
            self.named = None;
            if self.take_leap(obs).await?.is_none() {
                return Ok(());
            }
            (just_opened(&name), After::Launch)
        } else if let Some(note) = self.press_named(obs).await? {
            (note, After::Command)
        } else {
            return Ok(());
        };
        let mut new = self.observe_settled(obs, after).await?;
        if let Some(app) = new_app(obs, &new) {
            self.opened
                .push(format!("the app {app}, which had no window before"));
        }
        if self.wants_screenshot(&new, false) {
            self.add_screenshot(&mut new).await?;
        }
        if messages.len() <= 1 {
            messages.clear();
            messages.push(self.user_turn(Vec::new(), &new, None));
        } else if let Some(mut last) = messages.pop() {
            last.content.retain(|p| match p {
                ContentPart::Text { text } => !of_the_screen(text),
                ContentPart::Image { .. } => false,
                _ => true,
            });
            let turn = self.user_turn(last.content, &new, Some((obs, false)));
            messages.push(turn);
        }
        if let Some(turn) = messages.last_mut() {
            turn.content.push(ContentPart::Text { text: note });
        }
        self.seen = Some(Arc::new(new.clone()));
        *obs = new;
        Ok(())
    }

    /// Before ending on words that are not confirmed yet: whether the user
    /// really said nothing else. Otherwise the end of their sentence would
    /// start the same task again.
    async fn sentence_over(&mut self) -> Result<bool> {
        // They go on: what comes next is for now, not for the end.
        while self.listening && (self.paused || !self.grown()) && self.named.is_none() {
            match tokio::time::timeout(PAUSE_PATIENCE, self.commands.recv()).await {
                Ok(Some(cmd)) => {
                    self.apply_command(cmd).await?;
                }
                Ok(None) => return Err(Error::Cancelled),
                Err(_) => self.listening = false,
            }
        }
        Ok(!self.awaiting_user())
    }

    /// Wait for the planner without going deaf. `None`: the user said
    /// something that makes this answer useless.
    async fn unless_news<T>(&mut self, answer: impl Future<Output = T>) -> Result<Option<T>> {
        tokio::pin!(answer);
        let mut open = true;
        loop {
            tokio::select! {
                biased;
                a = &mut answer => return Ok(Some(a)),
                cmd = self.commands.recv(), if open => match cmd {
                    Some(cmd) => {
                        self.apply_command(cmd).await?;
                        if self.has_news() {
                            return Ok(None);
                        }
                    }
                    None => open = false,
                },
            }
        }
    }

    /// Before an action planned on words heard at a pause, or in the middle of
    /// a sentence: whether they were all of it. What only moves around does not
    /// wait to know, nor does a click that can be undone. While the user goes
    /// on talking, what can be typed over does not either: they expect to see
    /// it done as they speak, and their next words correct it.
    async fn trust_confirmed(&mut self, action: &Action, obs: &Observation) -> Result<bool> {
        let harmless = matches!(
            action,
            Action::OpenApp { .. }
                | Action::OpenUrl { .. }
                | Action::FocusWindow { .. }
                | Action::Scroll { .. }
                | Action::Wait { .. }
        );
        let midway = self.told_talking;
        if !(self.on_trust || midway) || harmless {
            return Ok(true);
        }
        let mut changed = self.drain_commands().await?;
        let light = match midway {
            true => crate::safety::is_reversible(action, obs),
            false => crate::safety::is_light_click(action, obs) && self.listening && self.paused,
        };
        if light && !changed {
            return Ok(true);
        }
        let deadline = tokio::time::Instant::now() + PAUSE_PATIENCE;
        while !changed && self.listening && same_words(&self.heard, &self.shown) {
            match tokio::time::timeout_at(deadline, self.commands.recv()).await {
                Ok(Some(cmd)) => changed = self.apply_command(cmd).await?,
                Ok(None) => return Err(Error::Cancelled),
                Err(_) if !self.paused => return Ok(false),
                // The voice side never said that the sentence ended.
                Err(_) => {
                    self.listening = false;
                    self.paused = false;
                }
            }
        }
        let confirmed = !changed && !self.listening && self.pending_user_text.is_empty();
        if confirmed {
            self.on_trust = false;
        }
        Ok(confirmed)
    }

    /// What the user said since the planner was last told, for it to read.
    /// `more`: this is not the start of the task.
    fn news(&mut self, more: bool) -> String {
        let mut text = String::new();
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
        self.on_trust = self.listening && self.paused;
        self.told_talking = self.listening && !self.paused;
        self.asked_idle = match more {
            true => !self.grown(),
            false => telling_words(&self.heard) == 0,
        };
        if !self.listening {
            return text;
        }
        if self.heard != self.shown && !self.heard.is_empty() {
            text.push_str(&match self.paused {
                true => format!(
                    "The user has just stopped talking. What they said, most likely complete: \
                     {}\n\n",
                    self.heard
                ),
                false => format!(
                    "The user is still talking. What they said so far: {}\n\
                     Do now all that these words already ask for.\n\n",
                    self.heard
                ),
            });
            self.shown = self.heard.clone();
        } else if more && !self.live && self.heard.is_empty() {
            // Often a noise, or them talking to nobody.
            text.push_str(
                "A sound was heard, the user may be about to speak. \
                 Meanwhile go on with their request.\n\n",
            );
        } else if more && !self.paused {
            text.push_str("The user is still talking.\n\n");
        }
        text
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
                max_screenshot_side: shot_side(&obs.screen, self.cfg().agent.max_screenshot_side),
                ..ObserveOptions::default()
            })
            .await?;
        obs.screenshot = shot.screenshot;
        Ok(())
    }

    /// Observe once the UI has reacted to the last actions and stopped moving,
    /// rather than after a fixed delay: quick apps cost little, slow ones get
    /// the time they need.
    async fn observe_settled(&self, before: &Observation, after: After) -> Result<Observation> {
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
        let before_fp = before.fingerprint();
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
            // A click gives the button the keyboard at once; the sheet it opens
            // comes later.
            let effect = fp != before_fp
                && !(matches!(after, After::Command) && obs.only_focus_moved(before));
            if obs.page_is_late(before) && waited < PAGE_PATIENCE {
                continue;
            }
            if (still && (effect || waited >= patience)) || waited >= cap {
                return Ok(obs);
            }
        }
    }

    /// Wait for the screen to change from `before` and settle, `ms` at most.
    /// The user's next words end it too: then `true`.
    async fn wait_for_change(&mut self, before: &Observation, ms: u64) -> Result<bool> {
        let start = Instant::now();
        let limit = Duration::from_millis(match self.told_talking && self.listening {
            true => ms.max(WAIT_FOR_WORDS_MS),
            false => ms,
        });
        let quiet = self.cfg().agent.settle_ms.max(150);
        let mut last = before.fingerprint();
        let mut since: Option<Instant> = None;
        while start.elapsed() < limit {
            tokio::time::sleep(SETTLE_POLL).await;
            self.drain_commands().await?;
            if self.said_more() {
                return Ok(true);
            }
            let fp = self.observe().await?.fingerprint();
            if fp != last {
                last = fp;
                since = Some(Instant::now());
            } else if since.is_some_and(|t| t.elapsed() >= Duration::from_millis(quiet)) {
                break;
            }
        }
        Ok(false)
    }

    fn can_see(&self) -> bool {
        self.agent.can_see()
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

        // ── Reflex ───────────────────────────────────────────────────────────
        // Open what is named before anyone has read the rest.
        self.drain_commands().await?;
        if self.leap.is_none() {
            self.find_leap(&self.goal.clone(), !self.live || self.paused);
        }
        let opening = self.leap.as_ref().map(|l| l.name.clone());
        let leapt = self.take_leap(&obs).await?;
        if leapt == Some(true) && self.sentence_over().await? {
            self.unseen_launch = Some(obs);
            return Ok(String::new());
        }
        if leapt.is_some() {
            obs = self.observe_settled(&obs, After::Launch).await?;
        }

        if self.wants_screenshot(&obs, true) {
            self.add_screenshot(&mut obs).await?;
        }
        let instructions = self
            .agent
            .instructions(self.default_browser.as_deref(), &self.preferences);
        let request = |messages: &[ChatMessage]| ModelRequest {
            messages: elide_old_screens(messages),
            ..instructions.clone()
        };
        let mut messages = vec![self.user_turn(Vec::new(), &obs, None)];
        if let (Some(_), Some(name)) = (leapt, &opening) {
            messages[0].content.push(ContentPart::Text {
                text: just_opened(name),
            });
        }
        // The next planner request, when already under way.
        let mut early: Option<EarlyStream> = None;

        // ── "Encore" ─────────────────────────────────────────────────────────
        // Once more what the last request did, a scroll or a key: no model
        // can say it faster, and the fast judge alone cannot tell what "it" is.
        if (!self.live || self.paused) && says_again(&self.goal) {
            if let Some(again) = self.agent.last_repeatable() {
                self.step += 1;
                let t = Instant::now();
                if let Ok(Exec::Executed) = self.perform(&again, &obs, Route::FastPath, None).await
                {
                    tracing::info!(ms = t.elapsed().as_millis() as u64, "done again");
                    if self.sentence_over().await? {
                        return Ok(String::new());
                    }
                }
            }
        }

        // ── Fast path ────────────────────────────────────────────────────────
        if let Some(judge) = self.agent.judge.clone().filter(|_| leapt.is_none()) {
            self.asked_at = Instant::now();
            self.agent.just_asked();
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
            let decision = match decision {
                // The rest of the sentence makes it another request.
                Ok(Ok(Some(d))) if !self.trust_confirmed(&d.action, &obs).await? => Ok(Ok(None)),
                d => d,
            };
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
                            tracing::debug!("fast path did: {desc}");
                            let click = matches!(d.action, Action::Click { .. });
                            if !click || asks_for_a_click(&self.goal) {
                                // The screen shows it: nothing to read.
                                if self.sentence_over().await? {
                                    return Ok(String::new());
                                }
                            } else {
                                // "Add the burger": the click may only have opened it.
                                let now = self.observe_settled(&obs, After::Input).await?;
                                self.history.push(desc.clone());
                                let check = fastpath::goal_reached(
                                    judge.as_ref(),
                                    &self.goal,
                                    &self.history,
                                    &now,
                                );
                                let limit = Duration::from_millis(fast.timeout_ms);
                                let done = tokio::time::timeout(limit, check).await;
                                if matches!(done, Ok(Ok(p)) if p >= fast.completion_threshold)
                                    && self.sentence_over().await?
                                {
                                    return Ok(String::new());
                                }
                            }
                            tracing::debug!("not finished by that click: on to the planner");
                            String::new()
                        }
                        // Anything else: let the planner handle it, knowing what happened.
                        Ok(Exec::Declined) => "declined by the user".to_string(),
                        Ok(Exec::Unconfirmed) => "not confirmed by the user".to_string(),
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
                    let note = if problem.is_empty() {
                        format!(
                            "Just done for this request: {desc}. Do not do it again. If this \
                             finished the request, call `done`; if not, go on from here."
                        )
                    } else {
                        self.history.push(format!("({problem}) {desc}"));
                        format!("Already tried, {problem}: {desc}")
                    };
                    early = None;
                    obs = self.observe().await?;
                    if self.wants_screenshot(&obs, true) {
                        self.add_screenshot(&mut obs).await?;
                    }
                    let mut turn = self.user_turn(Vec::new(), &obs, None);
                    turn.content.push(ContentPart::Text { text: note });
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
            if self.step >= self.limit {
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
            self.seen = Some(Arc::new(obs.clone()));
            self.drain_commands().await?;
            if self.listening {
                self.look_up();
            }
            if self.has_news() {
                // Said while the screen was read or the fast model decided.
                early = None;
                self.leap_and_look(&mut obs, &mut messages).await?;
                self.tell(&mut messages);
            }
            self.agent.just_asked();
            if early.is_none() {
                self.asked_at = Instant::now();
            }
            let asked = match early.take() {
                Some(e) => e,
                None => {
                    let (planner, request) = (self.agent.planner.clone(), request(&messages));
                    EarlyStream(tokio::spawn(async move { planner.stream(request).await }))
                }
            };
            let mut stream = match self.unless_news(asked.stream()).await? {
                None => {
                    self.leap_and_look(&mut obs, &mut messages).await?;
                    self.ask_anew(&mut messages, t_model);
                    continue;
                }
                Some(Ok(s)) => s,
                Some(Err(e)) => {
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
            // A click opened a list of choices, not on the screen the model saw.
            let mut list_open = false;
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
            let mut first_token_ms: Option<u64> = None;
            let mut overtaken = false;

            loop {
                // Until it has called a tool, an answer can still be dropped
                // for a better one.
                let ev = match calls.is_empty() {
                    false => stream.next().await,
                    true => match self.unless_news(stream.next()).await? {
                        Some(ev) => ev,
                        None => {
                            overtaken = true;
                            break;
                        }
                    },
                };
                let Some(ev) = ev else { break };
                let ev = match ev {
                    Ok(ev) => ev,
                    Err(e) => {
                        dropped = Some(e);
                        break;
                    }
                };
                first_token_ms.get_or_insert_with(|| t_model.elapsed().as_millis() as u64);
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
                                let target: Vec<_> = target_from(&input, "").into_iter().collect();
                                let mark = match self.in_place(&target, &obs).await {
                                    Ok(now) => mark_from(&input, now.as_ref().unwrap_or(&obs)),
                                    Err(e) => Err(e),
                                };
                                match mark {
                                    Ok(mark) => {
                                        let what = format!("{:?}", mark.shape).to_lowercase();
                                        if mark.seconds == 0.0 {
                                            self.agent
                                                .marks
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .push(match &mark.label {
                                                    Some(l) => format!("{what} \"{l}\""),
                                                    None => what.clone(),
                                                });
                                        }
                                        self.emit(AgentEvent::PointOut { mark });
                                        result(format!("shown to the user ({what})"), false)
                                    }
                                    Err(e) => result(format!("not shown: {e}"), true),
                                }
                            });
                            continue;
                        }
                        if name == CLEAR_MARKS {
                            self.agent.marks_cleared();
                            self.emit(AgentEvent::ClearMarks);
                            results.push(result("the marks are gone".into(), false));
                            continue;
                        }
                        if name == REMEMBER {
                            let note = input.get("text").and_then(|t| t.as_str());
                            if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
                                self.last_note =
                                    crate::observation::truncate(note, 300).into_owned();
                            }
                            results.push(result("ok".into(), false));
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
                        if let (Action::Click { .. }, false, false) = (&action, launched, moved) {
                            if let Some(why) = wrong_id(&input, &obs) {
                                tracing::info!("{why}");
                                results.push(result(why, true));
                                skip_rest = Some("the previous click had the wrong id");
                                continue;
                            }
                        }
                        // Open, a list takes the next click only to close.
                        if list_open && !action.targets().is_empty() {
                            let why = "a list may have opened; choose in it first";
                            results.push(result(format!("not executed: {why}"), true));
                            skip_rest = Some(why);
                            continue;
                        }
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
                                if !self.trust_confirmed(&action, &obs).await? {
                                    let why = "the user said more, or something else";
                                    results.push(result(format!("not executed: {why}"), true));
                                    skip_rest = Some(why);
                                    continue;
                                }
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
                                // A pause for the last action to take effect: the
                                // screen tells when it has, often much sooner.
                                if matches!(action, Action::Wait { ms } if ms <= SHORT_WAIT_MS)
                                    && (launched || ui_actions > 0)
                                {
                                    if !launched {
                                        self.observe_settled(&obs, After::Command).await?;
                                    }
                                    act_ms += t_act.elapsed().as_millis() as u64;
                                    // Left out of the conversation: seeing them
                                    // there, the model adds one to each turn.
                                    calls.pop();
                                    continue;
                                }
                                if let (Action::Wait { ms }, false) = (&action, launched) {
                                    // Until something happens, `ms` at most.
                                    if self.wait_for_change(&obs, *ms).await? {
                                        skip_rest = Some("the user said more");
                                    }
                                    act_ms += t_act.elapsed().as_millis() as u64;
                                    results.push(result("ok".into(), false));
                                    continue;
                                }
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
                                    let new = self.observe_settled(&obs, After::Launch).await?;
                                    answered.get_or_insert(std::mem::replace(&mut obs, new));
                                    launched = false;
                                    moved = true;
                                }
                                if commanded
                                    && matches!(action, Action::TypeText { target: None, .. })
                                {
                                    // Let the new window, tab or field take the focus.
                                    self.observe_settled(&obs, After::Input).await?;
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
                                if ui_actions > 0 && self.may_buy(&action, &obs) {
                                    // The total may have just changed, or the
                                    // keyboard moved to the button.
                                    let why = "this may place an order: look at the screen \
                                               first, then do it alone";
                                    results.push(result(format!("not executed: {why}"), true));
                                    skip_rest = Some("an order needs a look at the screen first");
                                    continue;
                                }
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
                                        if let Action::Click {
                                            target: Target::Element { element },
                                            ..
                                        } = &action
                                        {
                                            self.tapped.extend(stands_for(&obs, *element));
                                            if self.instead.is_none() {
                                                self.clicked.push(*element);
                                            }
                                            list_open = obs
                                                .element(*element)
                                                .is_some_and(|e| e.role == "popupbutton");
                                        }
                                        let done = match on_element {
                                            _ if self.instead.is_some() => format!(
                                                "ok: {}",
                                                self.instead.take().unwrap_or_default()
                                            ),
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
                                    Ok(Exec::Unconfirmed) => {
                                        results.push(result(
                                            "not done: asked to confirm it, the user said \
                                             something else. If that refuses or changes the \
                                             request, follow it. If it has nothing to do with \
                                             it, do this again: they will be asked again"
                                                .into(),
                                            true,
                                        ));
                                        skip_rest = Some("the previous action was not confirmed");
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
                            first_token_ms,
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
            if overtaken {
                self.leap_and_look(&mut obs, &mut messages).await?;
                self.ask_anew(&mut messages, t_model);
                continue;
            }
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
            if ui_actions > 0 {
                // It acts on the answer.
                self.unanswered = None;
                self.asked_again = 0;
                self.resumed = false;
            }

            let mut assistant = Vec::new();
            if !text.trim().is_empty() {
                assistant.push(ContentPart::Text { text: text.clone() });
            }
            log_answer(self.step, metrics.model_ms, &text, &calls, &results);
            if !text.trim().is_empty() {
                self.last_note = crate::observation::truncate(text.trim(), 300).into_owned();
            }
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
                // What they said did not answer the question: it still stands.
                let quiet =
                    ui_actions == 0 && finished.as_deref().is_some_and(|f| f.trim().is_empty());
                let more = more || (quiet && self.ask_again().await?);
                // It stopped for a noise it took for the user: their request
                // may be half done.
                // Told at a pause what was all of the sentence, it knew enough.
                let knew = self.on_trust;
                let noise = awaiting && !more && quiet && !knew && !self.live && !self.resumed;
                if noise {
                    self.resumed = true;
                    self.pending_user_text.push(
                        match self.nothing_more {
                            true => {
                                "The user has finished talking: that was all of it. If it asks \
                                 for something not done yet, do it now; if not, call `done` again."
                            }
                            false => {
                                "It was only a noise, the user said nothing more. If their \
                                 request is not finished, go on with it now; if it is, call \
                                 `done` again."
                            }
                        }
                        .into(),
                    );
                }
                // Told that the user was still talking, it only said that it
                // waits, and meanwhile their sentence ended.
                let waited = quiet && self.told_talking && !awaiting && !self.resumed;
                if waited {
                    self.resumed = true;
                    self.pending_user_text.push(
                        "The user has finished talking: that was all of it. If it asks for \
                         something not done yet, do it now; if not, call `done` again."
                            .into(),
                    );
                }
                let more = more || noise || waited;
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
                    self.unanswered = Some(q.clone());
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
                self.observe_settled(&obs, after).await?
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
            self.check_in_if_due();
            messages.push(self.user_turn(results, &new_obs, Some((before, unchanged))));

            // Early stop: let Jev check completion instead of waiting for a planner turn.
            if check_completion {
                if let Some(judge) = self.agent.judge.clone() {
                    self.asked_at = Instant::now();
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
                            // The screen shows it. Not `text`: next to
                            // actions, it is the model's own note.
                            return Ok(String::new());
                        }
                    }
                }
            }
            self.emit_metrics(metrics);

            obs = new_obs;
        }
    }

    /// Add what the user said since to the turn the planner is about to read.
    fn tell(&mut self, messages: &mut [ChatMessage]) {
        let text = self.news(true);
        if let (Some(turn), false) = (messages.last_mut(), text.is_empty()) {
            turn.content.push(ContentPart::Text {
                text: text.trim_end().into(),
            });
        }
    }

    /// The user said more before the planner did anything: ask again at once
    /// with their words, rather than let it finish on the old ones.
    fn ask_anew(&mut self, messages: &mut [ChatMessage], since: Instant) {
        let lost_ms = since.elapsed().as_millis() as u64;
        tracing::debug!(lost_ms, "the user said more: asking the model anew");
        self.tell(messages);
        self.step -= 1;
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
        *self
            .agent
            .on_screen
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = obs.words();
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
                    if let Some(said) = also_said(&p.said) {
                        text.push_str(&format!("  (the user also said: {said})\n"));
                    }
                    if !p.opened.is_empty() {
                        text.push_str(&format!("  (it opened {})\n", p.opened.join("; ")));
                    }
                }
                text.push_str(&format!("Just before, the user asked: {}\n", last.goal));
                if let Some(said) = also_said(&last.said) {
                    text.push_str(&format!("During it they also said: {said}\n"));
                }
                text.push_str(&format!("Outcome: {}\n", last.outcome));
                if !last.opened.is_empty() {
                    text.push_str(&format!("It opened: {}\n", last.opened.join("; ")));
                }
                text.push('\n');
            }
            if self.live && self.paused {
                text.push_str(&format!(
                    "Request (they have just stopped talking, it is most likely complete): {}\n\n",
                    self.goal
                ));
            } else if self.live {
                text.push_str(&format!(
                    "Request, still being said (their first words): {}\n\n",
                    self.goal
                ));
            } else {
                text.push_str(&format!("Request: {}\n\n", self.goal));
            }
        }
        text.push_str(&self.news(since.is_some()));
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
        let clicked = std::mem::take(&mut self.clicked);
        if let Some((before, _)) = since {
            if obs.page_is_late(before) {
                text.push_str(
                    "Note: the page is still loading what you clicked, its address has changed \
                     already. Wait for it: a second click could close it.\n\n",
                );
            }
            for note in obs.without_effect(&clicked, before) {
                text.push_str(&format!("Note: {note}.\n\n"));
            }
        }
        {
            let marks = self.agent.marks.lock().unwrap_or_else(|e| e.into_inner());
            if !marks.is_empty() {
                text.push_str(&format!(
                    "Your marks still on the user's screen: {}.\n\n",
                    marks.join(", ")
                ));
            }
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
                hide(&format!(
                    "{}{}",
                    obs.to_compact_text(self.cfg().agent.max_observation_lines),
                    obs.beyond_text(MAX_BEYOND_LINES)
                ))
            ),
        });
        if std::mem::take(&mut self.shot_withheld) {
            content.push(ContentPart::Text {
                text: "(No screenshot: card details are filled in on this screen.)".into(),
            });
        }
        // Far behind by now, and the details of an order are easily lost.
        if since.is_some() && !(self.live && self.heard != self.shown) {
            const LAST: usize = 5;
            let from = self.said.len().saturating_sub(LAST);
            if let Some(said) = also_said(&self.said[from..]) {
                content.push(ContentPart::Text {
                    text: format!("{REMINDER} {said})"),
                });
            }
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

    /// Whether this places an order, or might if the keyboard has moved to
    /// the button since `obs`.
    fn may_buy(&self, action: &Action, obs: &Observation) -> bool {
        let focus = self.focus.and_then(|id| obs.element(id));
        purchase::of(action, obs, focus).is_some()
            || (matches!(action, Action::PressKeys { .. })
                && purchase::validates(action)
                && purchase::has_order_button(obs))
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
        // Whatever the settings and the judge say.
        let buys = purchase::of(action, obs, focus);
        let verdict = match (&buys, verdict) {
            (_, Verdict::Block(r)) => return Ok(Exec::Blocked(r)),
            (Some(_), _) if !secrets.is_empty() => {
                return Ok(Exec::Blocked(
                    "type the secret without submit; the order is a step of its own".into(),
                ))
            }
            (Some(p), _) => {
                let tried = (site.clone(), p.label.clone());
                if self.bought.contains(&tried) {
                    return Ok(Exec::Blocked(format!(
                        "\"{}\" was already pressed on {site} and may have gone through: never \
                         press it twice. Tell the user what the page says now, and let them decide",
                        p.label
                    )));
                }
                Verdict::Confirm(match &p.total {
                    Some(sum) => format!("real order or payment on {site}, total {sum}"),
                    None => format!(
                        "real order or payment on {site}; no total found, check it on the screen"
                    ),
                })
            }
            (None, v) => v,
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
                    purchase: buys.is_some(),
                });
                let heard = self.said.len();
                if !self.wait_for_confirmation(request_id).await? {
                    if self.said.len() != heard {
                        return Ok(Exec::Unconfirmed);
                    }
                    self.declined.push((desc, 0));
                    return Ok(Exec::Declined);
                }
                if let Some(p) = &buys {
                    // They agreed to that sum on that site, nothing else.
                    let options = ObserveOptions::default();
                    let now = self.agent.perception.observe(options).await?;
                    let same_sum =
                        p.total.is_none() || purchase::total_due(&now) == purchase::total_due(obs);
                    if site_of(&now) != site || !same_sum {
                        return Ok(Exec::Blocked(
                            "the page or its total changed since the user agreed: look again, \
                             then ask again by doing it"
                                .into(),
                        ));
                    }
                    self.bought.push((site.clone(), p.label.clone()));
                }
                let mut vault = self.agent.vault.lock().unwrap_or_else(|e| e.into_inner());
                for l in &secrets {
                    vault.approve(l, &site);
                }
            }
            Verdict::Allow => {}
        }
        let moved = self.in_place(&action.targets(), obs).await?;
        let obs = moved.as_ref().unwrap_or(obs);
        // The name of an option stands for its "+", which the listing cannot
        // tell apart from the others while it is out of sight.
        let instead = match action {
            Action::Click {
                target: Target::Element { element },
                button: MouseButton::Left,
                count: 1,
                with,
            } if with.is_empty() => self.adds_instead(*element, obs).await?,
            _ => None,
        };
        let (action, obs, desc) = match &instead {
            Some((a, o)) => (a, o, a.describe(Some(o))),
            None => (action, obs, desc),
        };
        self.instead = instead.is_some().then(|| desc.clone());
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
        if instead.is_some() {
            // Its id is of another capture.
            self.focus = None;
        } else if let Action::Click { .. } | Action::TypeText { .. } = action {
            if let Some(Target::Element { element }) = action.targets().first() {
                self.focus = Some(*element);
            }
        }
        self.history.push(desc);
        self.performed.push(action.clone());
        Ok(Exec::Executed)
    }

    /// The click on the "+" of the option that the text `element` names, if it
    /// has one, and the screen to do it on.
    async fn adds_instead(
        &self,
        element: ElementId,
        obs: &Observation,
    ) -> Result<Option<(Action, Observation)>> {
        let Some(text) = obs.element(element).filter(|e| e.role == "text") else {
            return Ok(None);
        };
        let found = if obs.is_beyond(element) {
            // Just scrolled to: its row can only be read now.
            let now = self.observe().await?;
            let y = text.frame.center().y;
            let same = |e: &&UiElement| e.role == "text" && e.name == text.name;
            let away = |e: &&UiElement| (e.frame.center().y - y).abs() as i64;
            let there = now.elements.iter().filter(same).min_by_key(away);
            let near = there.filter(|e| away(e) < 40).map(|e| e.id);
            near.and_then(|id| now.adds(id)).map(|id| (id, now))
        } else {
            obs.adds(element).map(|id| (id, obs.clone()))
        };
        Ok(found.and_then(|(id, on)| {
            let click = Action::Click {
                target: Target::Element { element: id },
                button: MouseButton::Left,
                count: 1,
                with: Vec::new(),
            };
            let safe = crate::safety::is_light_click(&click, &on);
            safe.then_some((click, on))
        }))
    }

    /// The screen with these targets where they are now, scrolled to if they
    /// were out of sight. `None` if they have not moved.
    async fn in_place(&self, targets: &[Target], obs: &Observation) -> Result<Option<Observation>> {
        let mut moved = Vec::new();
        for t in targets {
            let Target::Element { element } = t else {
                continue;
            };
            let Some(e) = obs.element(*element) else {
                continue;
            };
            match self.agent.actuator.locate(*element, obs).await? {
                Some(now) if now != e.frame => moved.push((*element, now)),
                None if obs.is_beyond(*element) => {
                    return Err(Error::Platform(
                        "could not scroll to it: scroll there first".into(),
                    ))
                }
                _ => {}
            }
        }
        Ok((!moved.is_empty()).then(|| obs.with_moved(&moved)))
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
                Some(UserCommand::Speech { text, done, pause }) => {
                    if self.speech(text, done, pause) || (done && self.awaiting_user()) {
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
                Some(UserCommand::Speech { text, done, pause }) => {
                    let empty = text.trim().is_empty();
                    self.speech(text, done, pause);
                    if done && !empty {
                        return Ok(false);
                    }
                }
                Some(UserCommand::Stop) | None => return Err(Error::Cancelled),
                Some(_) => {}
            }
        }
    }

    /// The model let pass what the user said while its question waits for an
    /// answer: ask it again rather than end the task and lose its place.
    /// `Ok(true)`: an answer came, there is more to do.
    async fn ask_again(&mut self) -> Result<bool> {
        let Some(q) = self.unanswered.clone() else {
            return Ok(false);
        };
        if self.asked_again >= ASK_AGAIN_MAX {
            return Ok(false);
        }
        self.asked_again += 1;
        tracing::info!("not an answer: the question still stands: {q:?}");
        self.emit(AgentEvent::Question { question: q });
        let answer = self.wait_for_answer().await?;
        self.hear(answer);
        Ok(true)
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
                Some(UserCommand::Speech { text, done, pause }) => {
                    if !done {
                        self.listening = true;
                        if pause && !text.trim().is_empty() {
                            // Most likely all of the answer: go on with it,
                            // the end of the sentence will confirm it.
                            let text = text.trim().to_string();
                            self.paused = true;
                            self.heard = text.clone();
                            self.shown = text.clone();
                            return Ok(text);
                        }
                    } else {
                        self.listening = false;
                        self.paused = false;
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

/// How long to wait for a page whose address has changed already.
const PAGE_PATIENCE: Duration = Duration::from_secs(4);

/// Longest pause after an action that is cut short once the screen is still.
const SHORT_WAIT_MS: u64 = 3000;

/// Most lines given to what the page holds out of sight.
const MAX_BEYOND_LINES: usize = 120;

/// The longest side to capture: the screen's own size in points when the
/// model can take it whole, so that a pixel of the screenshot is a point to
/// click and no coordinate needs converting.
fn shot_side(screen: &crate::observation::ScreenInfo, configured: u32) -> u32 {
    const MODEL_MAX: u32 = 1568;
    let points = screen.width.max(screen.height).round() as u32;
    match points {
        p if p > configured && p <= MODEL_MAX => p,
        _ => configured,
    }
}

/// How many times a question is asked again after talk that did not answer it.
const ASK_AGAIN_MAX: u32 = 3;

/// How long after a request "encore" still means it.
const AGAIN_WITHIN: Duration = Duration::from_secs(90);

/// Actions that "encore" may repeat: they move around, change nothing.
fn repeatable(a: &Action) -> bool {
    const MOVES: &[&str] = &[
        "up",
        "down",
        "left",
        "right",
        "pageup",
        "page_up",
        "pagedown",
        "page_down",
        "space",
        "home",
        "end",
        "tab",
    ];
    match a {
        Action::Scroll { .. } => true,
        Action::PressKeys { keys } => keys.iter().all(|k| {
            let k = k.to_lowercase();
            MOVES.contains(&k.as_str()) || k == "shift" || k == "ctrl" || k == "control"
        }),
        _ => false,
    }
}

/// Whether a click is all they ask for ("clique sur Partager", "ouvre le
/// premier"), not what it should lead to ("ajoute le burger").
fn asks_for_a_click(goal: &str) -> bool {
    const CLICKS: &[&str] = &[
        "clic",
        "cliqu",
        "click",
        "ouvre",
        "ouvrir",
        "open",
        "appui",
        "press",
        "tap",
        "coche",
        "décoche",
        "check",
        "uncheck",
        "tick",
        "sélectionne",
        "select",
        "va",
        "go",
        "affiche",
        "montre",
        "show",
        "ferme",
        "close",
    ];
    let whole = |w: &str| w.chars().count() <= 3;
    goal.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(6)
        .map(str::to_lowercase)
        .any(|w| {
            let mut all = CLICKS.iter();
            all.any(|c| w == *c || (!whole(c) && w.starts_with(c)))
        })
        // "Ouvre le burger et ajoute-le".
        && !goal
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| matches!(w.to_lowercase().as_str(), "et" | "puis" | "and" | "then"))
}

/// "Encore", "encore un peu", "continue", "plus", "again", "a bit more".
fn says_again(goal: &str) -> bool {
    const AGAIN: &[&str] = &[
        "encore",
        "continue",
        "continues",
        "refais",
        "redescends",
        "remonte",
        "again",
        "more",
        "plus",
    ];
    const ALSO: &[&str] = &[
        "un", "une", "peu", "petit", "fois", "la", "même", "chose", "pareil", "comme", "ça", "ca",
        "stp", "plait", "plaît", "s", "il", "te", "vous", "oui", "ouais", "vas", "y", "va", "a",
        "bit", "little", "once", "please", "and", "et", "de", "the", "same",
    ];
    let words: Vec<String> = goal
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    !words.is_empty()
        && words.len() <= 8
        && words.iter().any(|w| AGAIN.contains(&w.as_str()))
        && words
            .iter()
            .all(|w| AGAIN.contains(&w.as_str()) || ALSO.contains(&w.as_str()))
}

/// What the user said during an earlier task, the latest last, in one line:
/// what they asked for and answered must not be asked again.
fn also_said(said: &[String]) -> Option<String> {
    const KEEP: usize = 8;
    let said: Vec<String> = said
        .iter()
        .filter(|s| !s.trim().is_empty())
        .skip(said.len().saturating_sub(KEEP))
        .map(|s| {
            format!(
                "\"{}\"",
                crate::observation::truncate(s.trim(), 200).into_owned()
            )
        })
        .collect();
    (!said.is_empty()).then(|| said.join(" | "))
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

fn click_on(element: ElementId) -> Action {
    Action::Click {
        target: Target::Element { element },
        button: MouseButton::Left,
        count: 1,
        with: Vec::new(),
    }
}

/// What a click on it is about: "Tenders" for its name as for its "+".
fn stands_for(obs: &Observation, id: ElementId) -> Option<String> {
    let mut all = obs.elements.iter().chain(&obs.beyond);
    let e = all.find(|e| e.id == id)?;
    e.about.as_ref().or(e.name.as_ref()).map(|n| letters(n))
}

/// How many of the words say something of what is asked, rather than lead on
/// to it: none in "alors je veux avec de la".
fn telling_words(text: &str) -> usize {
    const LEADING: &[&str] = &[
        "le",
        "la",
        "les",
        "l",
        "un",
        "une",
        "des",
        "du",
        "de",
        "d",
        "au",
        "aux",
        "à",
        "a",
        "en",
        "dans",
        "sur",
        "sous",
        "pour",
        "par",
        "avec",
        "et",
        "ou",
        "puis",
        "après",
        "aussi",
        "ensuite",
        "mon",
        "ma",
        "mes",
        "ton",
        "ta",
        "tes",
        "son",
        "sa",
        "ses",
        "ce",
        "cette",
        "ces",
        "ça",
        "c",
        "est",
        "cest",
        "jai",
        "sil",
        "dun",
        "dune",
        "quil",
        "jaimerais",
        "qui",
        "que",
        "qu",
        "je",
        "j",
        "tu",
        "il",
        "elle",
        "on",
        "me",
        "m",
        "te",
        "t",
        "moi",
        "toi",
        "s",
        "y",
        "sans",
        "alors",
        "donc",
        "ok",
        "bon",
        "bah",
        "ben",
        "euh",
        "heu",
        "hum",
        "genre",
        "voilà",
        "plaît",
        "peux",
        "peut",
        "veux",
        "voudrais",
        "aimerais",
        "faudrait",
        "faut",
        "ai",
        "the",
        "an",
        "to",
        "in",
        "of",
        "for",
        "with",
        "and",
        "or",
        "then",
        "my",
        "your",
        "this",
        "that",
        "i",
        "you",
        "also",
        "so",
        "um",
        "uh",
        "can",
        "could",
        "want",
        "would",
        "like",
        "please",
    ];
    let words = word_keys(text);
    words
        .iter()
        .filter(|w| !LEADING.contains(&w.as_str()))
        .count()
}

/// The same words, give or take the spelling of a name: "Nancy" and "Nanci",
/// "Ananci" and "à Nanci". Not when a number or a word that turns the meaning
/// differs.
fn same_words(a: &str, b: &str) -> bool {
    const TURNS: &[&str] = &[
        "non", "no", "not", "pas", "ne", "sans", "avec", "plus", "moins", "ni", "oui", "yes",
        "stop", "un", "une", "deux", "trois", "quatre", "cinq", "six", "sept", "huit", "neuf",
        "dix", "bon", "mon", "ton", "son",
    ];
    let (a, b) = (word_keys(a), word_keys(b));
    if a == b {
        return true;
    }
    let telling = |words: &[String]| -> Vec<String> {
        let tells =
            |w: &&String| TURNS.contains(&w.as_str()) || w.chars().any(|c| c.is_ascii_digit());
        words.iter().filter(tells).cloned().collect()
    };
    let plain = |words: &[String]| -> String {
        let bare = |c| match c {
            'à' | 'â' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'î' | 'ï' => 'i',
            'ô' => 'o',
            'ù' | 'û' => 'u',
            'ç' => 'c',
            c => c,
        };
        words.concat().chars().map(bare).collect()
    };
    let (la, lb) = (plain(&a), plain(&b));
    let len = la.chars().count().min(lb.chars().count());
    telling(&a) == telling(&b) && len >= 10 && edits(&la, &lb) <= (len / 10).min(2)
}

/// Letters to add, take out or replace to go from one to the other.
fn edits(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let here = (before + usize::from(x != y))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            before = std::mem::replace(&mut row[j + 1], here);
        }
    }
    row[b.len()]
}

/// Repeats what the user said, at the end of each turn.
const REMINDER: &str = "(Their own words, to check against:";

/// Whether a part of a turn describes the screen it was made with.
fn of_the_screen(text: &str) -> bool {
    [SCREEN_MARKER, REMINDER, "(screenshot is", "(No screenshot"]
        .iter()
        .any(|m| text.starts_with(m))
}

fn just_opened(name: &str) -> String {
    format!(
        "Just done for this request, as soon as it was heard: opened {name}. Do not open it \
         again; go on from here with the rest of what they said."
    )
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
                .filter(|p| !matches!(p, ContentPart::Text { text } if text.starts_with("(screenshot is") || text.starts_with(REMINDER)))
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
