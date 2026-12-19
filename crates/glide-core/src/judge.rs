//! "System 1": fast typed decisions.
//!
//! A [`FastJudge`] answers batches of snap-judgement questions about a text
//! state in tens to hundreds of milliseconds — an order of magnitude faster
//! than a generative planner. GlideAct uses it on the hot path for:
//!
//! * the fast path (single-step commands executed without calling the planner),
//! * the safety gate (is this action irreversible?),
//! * completion checks (is the goal already reached?),
//! * action verification (did the click do anything?).
//!
//! `glide-jev` implements it on top of TypeSafe's Jev model. The question kinds
//! map 1:1 to Jev's `noul` / `choice` / `score` primitives but the trait is
//! vendor-neutral.

use crate::Result;
use async_trait::async_trait;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    /// Yes/no. Answer is a probability of "yes".
    YesNo { instructions: String },
    /// Pick one key among `options` (key → description). At most 255 options.
    Choice {
        instructions: String,
        options: Vec<(String, String)>,
    },
    /// Ordered levels, lowest first. At most 10 levels.
    Score {
        instructions: String,
        levels: Vec<String>,
    },
}

impl Question {
    pub fn yes_no(instructions: impl Into<String>) -> Self {
        Question::YesNo {
            instructions: instructions.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    YesNo { p_yes: f32 },
    Choice { key: String, confidence: f32 },
    Score { score: f32, confidence: f32 },
}

impl Answer {
    pub fn p_yes(&self) -> Option<f32> {
        match self {
            Answer::YesNo { p_yes } => Some(*p_yes),
            _ => None,
        }
    }

    pub fn choice(&self) -> Option<(&str, f32)> {
        match self {
            Answer::Choice { key, confidence } => Some((key.as_str(), *confidence)),
            _ => None,
        }
    }
}

/// Maximum number of options in a [`Question::Choice`].
pub const MAX_CHOICE_OPTIONS: usize = 255;

#[async_trait]
pub trait FastJudge: Send + Sync {
    /// Answer independent questions about `state` in one round-trip.
    /// Keys of the returned map are the keys of `questions`.
    async fn judge(
        &self,
        state: &str,
        questions: BTreeMap<String, Question>,
    ) -> Result<BTreeMap<String, Answer>>;

    async fn warm_up(&self) {}
}
