//! GlideAct core.
//!
//! Everything that is independent of the operating system and of any model
//! vendor lives here:
//!
//! * [`observation`] — what the agent sees (accessibility tree + optional pixels),
//! * [`action`] — what the agent can do,
//! * [`model`] — the vendor-neutral chat/tool-calling interface implemented by `glide-models`,
//! * [`judge`] — the "System 1" fast-decision interface implemented by `glide-jev`,
//! * [`platform`] — perception/actuation traits implemented by `glide-platform`,
//! * [`agent`] — the agent loop that ties them together,
//! * [`preferences`] — what the user had to correct more than once,
//! * [`safety`] — the confirmation policy for irreversible actions.

pub mod action;
pub mod agent;
pub mod config;
pub mod error;
pub mod events;
pub mod judge;
pub mod model;
pub mod observation;
pub mod platform;
pub mod preferences;
pub mod purchase;
pub mod safety;
pub mod tools;
pub mod vault;

pub use action::{Action, MouseButton, Target};
pub use error::{Error, Result};
pub use observation::{AppInfo, Observation, Point, Rect, Screenshot, UiElement, WindowInfo};
