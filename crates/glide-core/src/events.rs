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
    /// Done with what is clear so far: waiting for the user to finish talking.
    Listening,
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

/// How to draw a [`Mark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkShape {
    /// A ring around the thing.
    Circle,
    /// An arrow pointing at it.
    Arrow,
    /// A pin on it.
    Marker,
    /// A frame around an area.
    Box,
    /// A line drawn under it, as with a pen.
    Underline,
    /// A short handwritten note next to it: the label is the text.
    Note,
}

/// Something drawn over the user's screen to show them where a thing is.
/// The rectangle is in screen points, like element frames; it fades by itself
/// and lets clicks through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mark {
    pub shape: MarkShape,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// How long it stays; `0` until the user or the agent clears the marks.
    pub seconds: f64,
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
        /// An order or a payment: only a deliberate yes will do.
        #[serde(default)]
        purchase: bool,
    },
    Paused {
        reason: String,
    },
    Resumed,
    Question {
        question: String,
    },
    /// Draw on the screen for the user (`point_out`).
    PointOut {
        mark: Mark,
    },
    /// Take every mark off the screen (`clear_marks`).
    ClearMarks,
    /// The user corrected this often enough: it is now followed on its own.
    PreferenceLearned {
        rule: String,
    },
    Metrics {
        metrics: StepMetrics,
    },
    Finished {
        summary: String,
        steps: u32,
        elapsed_ms: u64,
        /// The user is finished altogether: stop listening.
        #[serde(default)]
        hang_up: bool,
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
    /// What the user is saying, while they say it. `done: false`: the words
    /// so far (possibly none yet), more will come; `done: true`: the complete
    /// utterance (empty when nothing usable was heard). `pause`: they have just
    /// gone quiet, so that `text` is most likely all of it.
    Speech {
        text: String,
        done: bool,
        #[serde(default)]
        pause: bool,
    },
    /// Answer to an [`AgentEvent::Question`].
    Answer {
        text: String,
    },
    Pause,
    Resume,
    Stop,
    /// From the agent to itself: the words the user is saying name this
    /// element of the screen.
    #[doc(hidden)]
    #[serde(skip)]
    Named {
        element: u32,
        name: String,
        words: String,
    },
}
