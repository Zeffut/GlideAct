//! Messages between a running task and the UI.

use serde::{Deserialize, Serialize};

/// Which brain decided an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// Decided by the fast judge alone (no generative model call).
    FastPath,
    /// Decided by the planner model.
    Planner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Observing,
    Deciding,
    Thinking,
    Acting,
}

/// Timings of one agent step, all in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepMetrics {
    pub step: u32,
    pub observe_ms: u64,
    pub judge_ms: u64,
    /// Time from request to the first executable action (planner only).
    pub first_action_ms: u64,
    pub model_ms: u64,
    pub act_ms: u64,
    pub actions: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Started {
        goal: String,
    },
    Phase {
        phase: Phase,
    },
    /// Text streamed by the planner (kept short by the system prompt).
    Thinking {
        delta: String,
    },
    Action {
        step: u32,
        description: String,
        route: Route,
    },
    ActionFailed {
        description: String,
        error: String,
    },
    ConfirmationRequired {
        request_id: u64,
        description: String,
        reason: String,
    },
    Paused {
        reason: String,
    },
    Resumed,
    Question {
        question: String,
    },
    Metrics {
        metrics: StepMetrics,
    },
    Finished {
        summary: String,
        steps: u32,
        elapsed_ms: u64,
    },
    Failed {
        error: String,
    },
    Stopped,
}

/// Commands from the UI to a running task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserCommand {
    Confirm {
        request_id: u64,
        approved: bool,
    },
    /// New instruction while the task runs ("actually, use Gmail").
    Redirect {
        text: String,
    },
    /// Answer to an [`AgentEvent::Question`].
    Answer {
        text: String,
    },
    Pause,
    Resume,
    Stop,
}
