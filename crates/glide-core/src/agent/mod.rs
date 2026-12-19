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

pub mod fastpath;
pub mod prompt;

use crate::action::Action;
use crate::config::{Config, ScreenshotPolicy};
use crate::events::{AgentEvent, Phase, Route, StepMetrics, UserCommand};
use crate::judge::FastJudge;
use crate::model::{ChatMessage, ContentPart, LanguageModel, ModelEvent, ModelRequest, Role};
use crate::observation::{Observation, ObserveOptions};
use crate::platform::{Actuator, Perception};
use crate::safety::{SafetyGate, Verdict};
use crate::tools::{parse_tool_call, tool_specs};
use crate::{Error, Result};
use futures::StreamExt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Marker that prefixes observation text so older ones can be elided from history.
const SCREEN_MARKER: &str = "<screen>";

pub struct Agent {
    planner: Arc<dyn LanguageModel>,
    judge: Option<Arc<dyn FastJudge>>,
    perception: Arc<dyn Perception>,
    actuator: Arc<dyn Actuator>,
    cfg: Arc<Config>,
    safety: SafetyGate,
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
        }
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

    /// Start a task in the background.
    pub fn start(self: &Arc<Self>, goal: impl Into<String>) -> TaskHandle {
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let agent = self.clone();
        let goal = goal.into();
        let token = cancel.clone();
        let join = tokio::spawn(async move {
            let mut run = Run::new(&agent, goal, ev_tx, cmd_rx, token);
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

/// What happened while checking for user input between actions.
enum Interrupt {
    None,
    Redirect,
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
    /// User messages received mid-task, delivered to the planner on its next turn.
    pending_user_text: Vec<String>,
    next_request_id: u64,
}

impl<'a> Run<'a> {
    fn new(
        agent: &'a Agent,
        goal: String,
        events: mpsc::UnboundedSender<AgentEvent>,
        commands: mpsc::UnboundedReceiver<UserCommand>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            agent,
            goal,
            events,
            commands,
            cancel,
            started: Instant::now(),
            step: 0,
            history: Vec::new(),
            pending_user_text: Vec::new(),
            next_request_id: 1,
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
        match result {
            Ok(summary) => self.emit(AgentEvent::Finished {
                summary,
                steps: self.step,
                elapsed_ms,
            }),
            Err(Error::Cancelled) => self.emit(AgentEvent::Stopped),
            Err(e) => self.emit(AgentEvent::Failed {
                error: e.to_string(),
            }),
        }
    }

    fn cfg(&self) -> &'a Config {
        &self.agent.cfg
    }

    async fn observe(&self, screenshot: bool) -> Result<Observation> {
        self.emit(AgentEvent::Phase {
            phase: Phase::Observing,
        });
        let a = &self.cfg().agent;
        self.agent
            .perception
            .observe(ObserveOptions {
                accessibility: true,
                screenshot,
                max_screenshot_side: a.max_screenshot_side,
                ..ObserveOptions::default()
            })
            .await
    }

    fn wants_screenshot(&self, obs: &Observation, screen_unchanged: bool) -> bool {
        if !self.agent.planner.supports_vision() {
            return false;
        }
        match self.cfg().agent.screenshots {
            ScreenshotPolicy::Always => true,
            ScreenshotPolicy::Never => false,
            // A poor accessibility tree (games, canvas apps, some Electron apps)
            // or an action that had no visible effect: look at the pixels.
            ScreenshotPolicy::Auto => obs.interactive().count() < 8 || screen_unchanged,
        }
    }

    async fn run(&mut self) -> Result<String> {
        // Discard input that happened before the task (the user typing the
        // request), so it is not mistaken for a takeover.
        let _ = self.agent.actuator.user_took_over();
        let t = Instant::now();
        let mut obs = self.observe(false).await?;
        let observe_ms = t.elapsed().as_millis() as u64;

        // ── Fast path ────────────────────────────────────────────────────────
        if let Some(judge) = self.agent.judge.clone() {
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
                    match self
                        .perform(&d.action, &obs, Route::FastPath, d.p_irreversible)
                        .await?
                    {
                        Exec::Executed => {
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
                        // Declined or blocked: let the planner handle it with full context.
                        Exec::Declined => self.history.push(format!("(declined by user) {desc}")),
                        Exec::Blocked(r) => self.history.push(format!("(blocked: {r}) {desc}")),
                    }
                }
                Ok(Ok(None)) => tracing::debug!(judge_ms, "fast path deferred to planner"),
                Ok(Err(e)) => tracing::warn!("fast path failed: {e}"),
                Err(_) => tracing::warn!(judge_ms, "fast path timed out"),
            }
        }

        // ── Planner loop ─────────────────────────────────────────────────────
        if self.wants_screenshot(&obs, false) {
            obs = self.observe(true).await?;
        }
        let mut messages = vec![self.user_turn(Vec::new(), &obs, false, true)];
        let system = prompt::system_prompt(&self.cfg().agent);
        let tools = tool_specs();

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

            let t_model = Instant::now();
            let req = ModelRequest {
                system: system.clone(),
                messages: elide_old_screens(&messages),
                tools: tools.clone(),
                max_tokens: self.cfg().planner.max_tokens,
                temperature: None,
            };
            let mut stream = self.agent.planner.stream(req).await?;

            let mut text = String::new();
            let mut calls: Vec<ContentPart> = Vec::new();
            let mut results: Vec<ContentPart> = Vec::new();
            let mut finished: Option<String> = None;
            let mut question: Option<String> = None;
            let mut skip_rest: Option<&'static str> = None;
            let mut ui_actions = 0u32;
            let mut launched = false;
            let mut act_ms = 0u64;

            while let Some(ev) = stream.next().await {
                match ev? {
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
                        if let Some(why) = skip_rest {
                            results.push(result(format!("not executed: {why}"), true));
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
                            Action::Done { summary } => {
                                finished = Some(summary);
                                results.push(result("ok".into(), false));
                            }
                            Action::AskUser { question: q } => {
                                question = Some(q);
                                results.push(result("asked".into(), false));
                            }
                            action => {
                                if let Interrupt::Redirect = self.check_interrupts().await? {
                                    results.push(result(
                                        "not executed: the user gave new instructions".into(),
                                        true,
                                    ));
                                    skip_rest = Some("the user gave new instructions");
                                    continue;
                                }
                                self.emit(AgentEvent::Phase {
                                    phase: Phase::Acting,
                                });
                                let t_act = Instant::now();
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
                                        results.push(result("ok".into(), false));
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
                                    Err(Error::Cancelled) => return Err(Error::Cancelled),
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
                    ModelEvent::Done { .. } => break,
                }
            }
            drop(stream);
            metrics.model_ms = t_model.elapsed().as_millis() as u64;
            metrics.act_ms = act_ms;
            metrics.actions = ui_actions;

            let mut assistant = Vec::new();
            if !text.trim().is_empty() {
                assistant.push(ContentPart::Text { text: text.clone() });
            }
            let had_calls = !calls.is_empty();
            assistant.extend(calls);
            if !assistant.is_empty() {
                messages.push(ChatMessage {
                    role: Role::Assistant,
                    content: assistant,
                });
            }

            if let Some(summary) = finished {
                self.emit_metrics(metrics);
                return Ok(summary);
            }
            if !had_calls {
                // Plain-text answer (e.g. a question about the screen).
                self.emit_metrics(metrics);
                let answer = text.trim();
                return Ok(if answer.is_empty() {
                    "Done.".into()
                } else {
                    answer.to_string()
                });
            }
            if let Some(q) = question {
                self.emit(AgentEvent::Question { question: q });
                let answer = self.wait_for_answer().await?;
                self.pending_user_text.push(answer);
            }

            // Re-observe.
            if ui_actions > 0 {
                // Launching an app or a page takes longer to settle than a click.
                let settle = if launched {
                    self.cfg().agent.settle_ms.max(600)
                } else {
                    self.cfg().agent.settle_ms
                };
                tokio::time::sleep(Duration::from_millis(settle)).await;
            }
            let t_obs = Instant::now();
            let prev_fp = obs.fingerprint();
            let mut new_obs = self.observe(false).await?;
            let unchanged = ui_actions > 0 && new_obs.fingerprint() == prev_fp;
            if self.wants_screenshot(&new_obs, unchanged) {
                new_obs = self.observe(true).await?;
            }
            metrics.observe_ms = t_obs.elapsed().as_millis() as u64;

            // Early stop: let Jev check completion instead of paying for a planner turn.
            if ui_actions > 0 && self.pending_user_text.is_empty() {
                if let Some(judge) = self.agent.judge.clone() {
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
                            let summary = if text.trim().is_empty() {
                                self.history
                                    .last()
                                    .cloned()
                                    .unwrap_or_else(|| "Done.".into())
                            } else {
                                text.trim().to_string()
                            };
                            return Ok(summary);
                        }
                    }
                }
            }
            self.emit_metrics(metrics);

            obs = new_obs;
            messages.push(self.user_turn(results, &obs, unchanged, false));
        }
    }

    /// Build the user message carrying tool results, user updates and the new screen.
    fn user_turn(
        &mut self,
        results: Vec<ContentPart>,
        obs: &Observation,
        unchanged: bool,
        first: bool,
    ) -> ChatMessage {
        let mut content = results;
        let mut text = String::new();
        if first {
            text.push_str(&format!("Request: {}\n\n", self.goal));
        }
        for u in self.pending_user_text.drain(..) {
            text.push_str(&format!("User update: {u}\n\n"));
        }
        if unchanged {
            text.push_str("Note: the screen did not change after your last actions.\n\n");
        }
        if !text.is_empty() {
            content.push(ContentPart::Text {
                text: text.trim_end().to_string(),
            });
        }
        content.push(ContentPart::Text {
            text: format!(
                "{SCREEN_MARKER}\n{}",
                obs.to_compact_text(self.cfg().agent.max_observation_lines)
            ),
        });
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
        let verdict = match p_irreversible {
            Some(p) => self.agent.safety.assess_with_prior(action, obs, p),
            None => self.agent.safety.assess(&self.goal, action, obs).await,
        };
        let desc = action.describe(Some(obs));
        match verdict {
            Verdict::Block(r) => return Ok(Exec::Blocked(r)),
            Verdict::Confirm(reason) => {
                let request_id = self.next_request_id;
                self.next_request_id += 1;
                self.emit(AgentEvent::ConfirmationRequired {
                    request_id,
                    description: desc.clone(),
                    reason,
                });
                if !self.wait_for_confirmation(request_id).await? {
                    return Ok(Exec::Declined);
                }
            }
            Verdict::Allow => {}
        }
        self.emit(AgentEvent::Action {
            step: self.step,
            description: desc.clone(),
            route,
        });
        self.agent
            .actuator
            .perform(action, obs, self.cfg().agent.action_speed)
            .await?;
        self.history.push(desc);
        Ok(Exec::Executed)
    }

    /// Between actions: apply queued commands and yield to the user if they grabbed the mouse.
    async fn check_interrupts(&mut self) -> Result<Interrupt> {
        let mut interrupt = Interrupt::None;
        while let Ok(cmd) = self.commands.try_recv() {
            match cmd {
                UserCommand::Stop => return Err(Error::Cancelled),
                UserCommand::Redirect { text } | UserCommand::Answer { text } => {
                    self.pending_user_text.push(text);
                    interrupt = Interrupt::Redirect;
                }
                UserCommand::Pause => {
                    self.emit(AgentEvent::Paused {
                        reason: "paused".into(),
                    });
                    if let Interrupt::Redirect = self.wait_resume().await? {
                        interrupt = Interrupt::Redirect;
                    }
                }
                UserCommand::Resume | UserCommand::Confirm { .. } => {}
            }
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
                        Some(UserCommand::Stop) | None => return Err(Error::Cancelled),
                        Some(UserCommand::Redirect { text }) | Some(UserCommand::Answer { text }) => {
                            self.pending_user_text.push(text);
                            interrupt = Interrupt::Redirect;
                            break;
                        }
                        Some(UserCommand::Resume) => break,
                        Some(_) => {}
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
                    self.pending_user_text.push(text);
                    self.emit(AgentEvent::Resumed);
                    return Ok(Interrupt::Redirect);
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
                    self.pending_user_text.push(text);
                    return Ok(false);
                }
                Some(UserCommand::Stop) | None => return Err(Error::Cancelled),
                Some(_) => {}
            }
        }
    }

    async fn wait_for_answer(&mut self) -> Result<String> {
        loop {
            match self.commands.recv().await {
                Some(UserCommand::Answer { text }) | Some(UserCommand::Redirect { text }) => {
                    return Ok(text)
                }
                Some(UserCommand::Stop) | None => return Err(Error::Cancelled),
                Some(_) => {}
            }
        }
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
                        ContentPart::Text { text: "[earlier screen omitted]".into() }
                    }
                    other => other.clone(),
                })
                .collect();
            ChatMessage { role: m.role, content }
        })
        .collect()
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
