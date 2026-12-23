//! What the agent can do.

use crate::observation::{ElementId, Observation, Point};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

/// Where an action applies. Element ids are preferred (robust to layout, tiny
/// model output); raw points are the fallback for pixel-only UIs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Target {
    Element { element: ElementId },
    Point { x: f64, y: f64 },
}

impl Target {
    /// Resolve the target to a screen point using the observation it refers to.
    pub fn resolve(&self, obs: &Observation) -> Result<Point> {
        match *self {
            Target::Point { x, y } => Ok(Point { x, y }),
            Target::Element { element } => obs
                .element(element)
                .map(|e| e.frame.center())
                .ok_or(Error::UnknownElement(element)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Click (or double/triple click) a target.
    Click {
        target: Target,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "one")]
        count: u8,
        /// Modifier keys held down during the click, such as `cmd`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        with: Vec<String>,
    },
    /// Type text, optionally clicking a target first to focus it.
    TypeText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        /// Press Return after typing.
        #[serde(default)]
        submit: bool,
    },
    /// Press a key chord, e.g. `["cmd", "shift", "t"]` or `["return"]`.
    PressKeys { keys: Vec<String> },
    /// Scroll at a target (or at the pointer). Positive `dy` scrolls down.
    Scroll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
    },
    /// Drag from one target to another.
    Drag { from: Target, to: Target },
    /// Launch or focus an application by name.
    OpenApp { name: String },
    /// Run a command of the frontmost app's menu bar, e.g. `["File", "Export…"]`,
    /// without the pointer.
    SelectMenu { path: Vec<String> },
    /// Bring another window of the frontmost app to the front, by title.
    FocusWindow { title: String },
    /// Open a URL in the default browser.
    OpenUrl { url: String },
    /// Wait for the UI to settle.
    Wait { ms: u64 },
    /// The task is complete. `hang_up`: the user is finished with the agent
    /// altogether, so it stops listening.
    Done {
        summary: String,
        #[serde(default)]
        hang_up: bool,
    },
    /// The agent needs information from the user to continue.
    AskUser { question: String },
}

fn one() -> u8 {
    1
}

impl Action {
    /// Actions that end the current turn rather than touching the UI.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Action::Done { .. } | Action::AskUser { .. })
    }

    /// Does the action change the UI? (`Wait`, `Done`, `AskUser` do not.)
    pub fn mutates_ui(&self) -> bool {
        !matches!(
            self,
            Action::Wait { .. } | Action::Done { .. } | Action::AskUser { .. }
        )
    }

    /// One-line description used in logs, the overlay and safety prompts.
    pub fn describe(&self, obs: Option<&Observation>) -> String {
        let t = |t: &Target| match (t, obs) {
            (Target::Element { element }, Some(o)) => match o.element(*element) {
                Some(e) => e.label(),
                None => format!("element #{element}"),
            },
            (Target::Element { element }, None) => format!("element #{element}"),
            (Target::Point { x, y }, _) => format!("({x:.0},{y:.0})"),
        };
        match self {
            Action::Click {
                target,
                button,
                count,
                with,
            } => {
                let held: String = with.iter().map(|k| format!("{k}+")).collect();
                let kind = match (count, button) {
                    (2, _) => "double-click",
                    (3, _) => "triple-click",
                    (_, MouseButton::Right) => "right-click",
                    (_, MouseButton::Middle) => "middle-click",
                    _ => "click",
                };
                format!("{held}{kind} {}", t(target))
            }
            Action::TypeText {
                text,
                target,
                submit,
            } => {
                let mut s = format!("type \"{}\"", crate::observation::truncate(text, 60));
                if let Some(tg) = target {
                    s.push_str(&format!(" into {}", t(tg)));
                }
                if *submit {
                    s.push_str(" + return");
                }
                s
            }
            Action::PressKeys { keys } => format!("press {}", keys.join("+")),
            Action::Scroll { target, dx, dy } => match target {
                Some(tg) => format!("scroll ({dx:.0},{dy:.0}) at {}", t(tg)),
                None => format!("scroll ({dx:.0},{dy:.0})"),
            },
            Action::Drag { from, to } => format!("drag {} → {}", t(from), t(to)),
            Action::OpenApp { name } => format!("open app {name}"),
            Action::SelectMenu { path } => format!("menu {}", path.join(" > ")),
            Action::FocusWindow { title } => format!("focus window \"{title}\""),
            Action::OpenUrl { url } => format!("open {url}"),
            Action::Wait { ms } => format!("wait {ms}ms"),
            Action::Done { summary, .. } => format!("done: {summary}"),
            Action::AskUser { question } => format!("ask: {question}"),
        }
    }

    /// Element ids referenced by the action.
    pub fn targets(&self) -> Vec<Target> {
        match self {
            Action::Click { target, .. } => vec![*target],
            Action::TypeText { target, .. } | Action::Scroll { target, .. } => {
                target.iter().copied().collect()
            }
            Action::Drag { from, to } => vec![*from, *to],
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::tests::sample;

    #[test]
    fn serde_roundtrip_and_defaults() {
        let a: Action =
            serde_json::from_str(r#"{"action":"click","target":{"element":2}}"#).unwrap();
        assert_eq!(
            a,
            Action::Click {
                target: Target::Element { element: 2 },
                button: MouseButton::Left,
                count: 1,
                with: vec![],
            }
        );
        let p: Action =
            serde_json::from_str(r#"{"action":"click","target":{"x":1,"y":2},"count":2}"#).unwrap();
        assert!(matches!(
            p,
            Action::Click {
                target: Target::Point { .. },
                count: 2,
                ..
            }
        ));
    }

    #[test]
    fn resolve_and_describe() {
        let obs = sample();
        let a = Action::Click {
            target: Target::Element { element: 2 },
            button: MouseButton::Left,
            count: 1,
            with: vec![],
        };
        assert_eq!(a.describe(Some(&obs)), "click button \"Send\"");
        let p = Target::Element { element: 2 }.resolve(&obs).unwrap();
        assert_eq!((p.x, p.y), (125.0, 20.0));
        assert!(Target::Element { element: 99 }.resolve(&obs).is_err());
    }
}
