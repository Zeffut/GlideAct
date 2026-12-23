//! Operating-system integration traits, implemented by `glide-platform`.

use crate::action::Action;
use crate::observation::{ElementId, Observation, ObserveOptions, Rect};
use crate::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Reads the screen: accessibility tree of the frontmost app + optional pixels.
#[async_trait]
pub trait Perception: Send + Sync {
    async fn observe(&self, opts: ObserveOptions) -> Result<Observation>;

    /// What does not show on the screen but matters to a request, such as the
    /// date and time.
    fn surroundings(&self) -> Option<String> {
        None
    }

    /// Names of the apps that can be opened.
    fn apps(&self) -> Vec<String> {
        Vec::new()
    }

    /// Name of the app that opens web links, if known.
    fn default_browser(&self) -> Option<String> {
        None
    }
}

/// How fast synthetic input is played. Mirrors the "action speed" setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionSpeed {
    /// Human-like pacing, smooth pointer movement; easy to follow.
    Deliberate,
    /// Short pauses between input events.
    Balanced,
    /// No artificial delays beyond what apps need to register events.
    #[default]
    Fast,
}

/// Drives the mouse and keyboard and launches apps.
#[async_trait]
pub trait Actuator: Send + Sync {
    /// Execute one UI action. `obs` is the observation the action's element ids refer to.
    async fn perform(&self, action: &Action, obs: &Observation, speed: ActionSpeed) -> Result<()>;

    /// Where the element is right now, once brought into sight if the page has
    /// to be scrolled for it. `None`: it cannot be told, go by `obs`. An error:
    /// it cannot be reached, and acting there would hit something else.
    async fn locate(&self, _element: ElementId, _obs: &Observation) -> Result<Option<Rect>> {
        Ok(None)
    }

    /// True if the human touched the mouse or keyboard since the last call.
    /// The agent pauses when this happens (the user always has priority).
    fn user_took_over(&self) -> bool {
        false
    }
}

/// Status of the OS permissions GlideAct needs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    pub accessibility: bool,
    pub screen_recording: bool,
    pub microphone: bool,
}

pub trait PermissionProbe: Send + Sync {
    fn check(&self) -> Permissions;
    /// Ask the OS to show its permission prompts / open the settings panes.
    fn request(&self);
}
