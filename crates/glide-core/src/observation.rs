//! What the agent sees.
//!
//! An [`Observation`] is primarily a *text* snapshot of the screen built from
//! the OS accessibility tree: it is cheap to capture, cheap to send, works with
//! text-only models and with Jev (which reasons over structured text state).
//! Pixels are optional and only attached when the planner needs them.

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};

/// Identifier of an element inside one observation. Ids are only meaningful for
/// the observation that produced them.
pub type ElementId = u32;

/// A point in screen coordinates (logical points, origin top-left of the main display).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// A rectangle in screen coordinates (logical points).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn center(&self) -> Point {
        Point {
            x: self.x + self.w / 2.0,
            y: self.y + self.h / 2.0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }
}

/// One node of the (flattened) accessibility tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiElement {
    pub id: ElementId,
    pub parent: Option<ElementId>,
    pub depth: u16,
    /// Normalised role, e.g. `button`, `textfield`, `link`, `menuitem`, `checkbox`.
    pub role: String,
    /// Accessible name / title / label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Current value (text field content, checkbox state, slider value...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Extra description / help text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub frame: Rect,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub focused: bool,
}

fn default_true() -> bool {
    true
}

impl UiElement {
    /// Roles a user can act on directly. Used to build candidate lists for the
    /// fast path and to keep the text rendering small.
    pub fn is_interactive(&self) -> bool {
        matches!(
            self.role.as_str(),
            "button"
                | "link"
                | "textfield"
                | "textarea"
                | "searchfield"
                | "checkbox"
                | "radio"
                | "menuitem"
                | "menubaritem"
                | "tab"
                | "popupbutton"
                | "combobox"
                | "slider"
                | "cell"
                | "row"
                | "image"
                | "listitem"
                | "disclosure"
                | "switch"
        )
    }

    /// Short human/LLM readable label, e.g. `button "Send"`.
    pub fn label(&self) -> String {
        let mut s = self.role.clone();
        if let Some(n) = self.name.as_deref().filter(|n| !n.is_empty()) {
            let _ = write!(s, " \"{}\"", truncate(n, 80));
        }
        if let Some(v) = self.value.as_deref().filter(|v| !v.is_empty()) {
            let _ = write!(s, " value=\"{}\"", truncate(v, 80));
        }
        s
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    pub pid: i32,
}

/// Encoded screenshot. `data` is PNG or JPEG bytes.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Screenshot {
    pub media_type: String,
    /// Raw image bytes. Not serialized: events sent to the UI only carry metadata.
    #[serde(skip)]
    pub data: Vec<u8>,
    /// Pixel size of the encoded image.
    pub width: u32,
    pub height: u32,
    /// Logical screen points per image pixel (used to map model coordinates back to the screen).
    pub points_per_pixel: f64,
}

impl std::fmt::Debug for Screenshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Screenshot")
            .field("media_type", &self.media_type)
            .field("bytes", &self.data.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScreenInfo {
    /// Main display size in logical points.
    pub width: f64,
    pub height: f64,
    /// Backing scale factor (2.0 on Retina displays).
    pub scale: f64,
}

/// Options for a single capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObserveOptions {
    /// Capture the accessibility tree of the frontmost application.
    pub accessibility: bool,
    /// Capture a screenshot.
    pub screenshot: bool,
    /// Longest side of the screenshot in pixels (downscaled for speed/cost).
    pub max_screenshot_side: u32,
    /// Maximum number of accessibility nodes to keep.
    pub max_elements: usize,
}

impl Default for ObserveOptions {
    fn default() -> Self {
        Self {
            accessibility: true,
            screenshot: false,
            max_screenshot_side: 1280,
            max_elements: 600,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Observation {
    pub screen: ScreenInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<AppInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    pub elements: Vec<UiElement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<Screenshot>,
    /// Pointer position at capture time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Point>,
    /// Wall-clock time spent capturing, for metrics.
    #[serde(default)]
    pub capture_ms: u64,
}

impl Observation {
    pub fn element(&self, id: ElementId) -> Option<&UiElement> {
        // Ids are assigned densely in traversal order by every backend, so try
        // the direct index first.
        self.elements
            .get(id as usize)
            .filter(|e| e.id == id)
            .or_else(|| self.elements.iter().find(|e| e.id == id))
    }

    pub fn focused(&self) -> Option<&UiElement> {
        self.elements.iter().find(|e| e.focused)
    }

    /// Interactive, enabled, visible elements: the candidate set for fast decisions.
    pub fn interactive(&self) -> impl Iterator<Item = &UiElement> {
        self.elements
            .iter()
            .filter(|e| e.is_interactive() && e.enabled && !e.frame.is_empty())
    }

    /// Stable fingerprint of what is on screen (ignores pixels, ids and timings).
    /// Used to detect "nothing changed" cheaply.
    pub fn fingerprint(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.app.as_ref().map(|a| &a.name).hash(&mut h);
        self.window_title.hash(&mut h);
        for e in &self.elements {
            e.role.hash(&mut h);
            e.name.hash(&mut h);
            e.value.hash(&mut h);
            e.focused.hash(&mut h);
            (
                e.frame.x as i64,
                e.frame.y as i64,
                e.frame.w as i64,
                e.frame.h as i64,
            )
                .hash(&mut h);
        }
        h.finish()
    }

    /// Compact, token-efficient text rendering of the observation.
    ///
    /// Format (one element per line, indented by depth):
    /// ```text
    /// app: Mail — window: "Inbox"
    /// screen: 1512x982
    /// [3] button "Send" @(1220,88 60x28)
    ///   [4] textfield "To:" value="bob@example.com" @(...) *focused*
    /// ```
    /// Non-interactive containers without a name are skipped (their children
    /// are kept), which typically shrinks the tree by 60-80%.
    pub fn to_compact_text(&self, max_lines: usize) -> String {
        let mut out = String::with_capacity(4096);
        match (&self.app, &self.window_title) {
            (Some(a), Some(w)) => {
                let _ = writeln!(out, "app: {} — window: \"{}\"", a.name, truncate(w, 120));
            }
            (Some(a), None) => {
                let _ = writeln!(out, "app: {}", a.name);
            }
            _ => {}
        }
        let _ = writeln!(
            out,
            "screen: {}x{}",
            self.screen.width as i64, self.screen.height as i64
        );
        let mut lines = 0usize;
        let mut omitted = 0usize;
        for e in &self.elements {
            let named = e.name.as_deref().is_some_and(|n| !n.trim().is_empty())
                || e.value.as_deref().is_some_and(|v| !v.trim().is_empty());
            let keep = e.is_interactive() || (named && e.role != "group");
            if !keep || e.frame.is_empty() {
                continue;
            }
            if lines >= max_lines {
                omitted += 1;
                continue;
            }
            let indent = e.depth.min(12) as usize;
            let _ = write!(
                out,
                "{:indent$}[{}] {} @({},{} {}x{})",
                "",
                e.id,
                e.label(),
                e.frame.x as i64,
                e.frame.y as i64,
                e.frame.w as i64,
                e.frame.h as i64,
                indent = indent
            );
            if e.focused {
                out.push_str(" *focused*");
            }
            if !e.enabled {
                out.push_str(" (disabled)");
            }
            out.push('\n');
            lines += 1;
        }
        if omitted > 0 {
            let _ = writeln!(out, "… {omitted} more elements omitted");
        }
        out
    }
}

pub(crate) fn truncate(s: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    if s.chars().count() <= max_chars {
        std::borrow::Cow::Borrowed(s)
    } else {
        let t: String = s.chars().take(max_chars).collect();
        std::borrow::Cow::Owned(format!("{t}…"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn el(id: u32, role: &str, name: &str, frame: Rect) -> UiElement {
        UiElement {
            id,
            parent: None,
            depth: 0,
            role: role.into(),
            name: (!name.is_empty()).then(|| name.to_string()),
            value: None,
            description: None,
            frame,
            enabled: true,
            focused: false,
        }
    }

    pub fn sample() -> Observation {
        let r = |x| Rect {
            x,
            y: 10.0,
            w: 50.0,
            h: 20.0,
        };
        Observation {
            screen: ScreenInfo {
                width: 1512.0,
                height: 982.0,
                scale: 2.0,
            },
            app: Some(AppInfo {
                name: "Mail".into(),
                bundle_id: None,
                pid: 1,
            }),
            window_title: Some("Inbox".into()),
            elements: vec![
                el(
                    0,
                    "window",
                    "Inbox",
                    Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 1000.0,
                        h: 800.0,
                    },
                ),
                el(1, "group", "", r(0.0)),
                el(2, "button", "Send", r(100.0)),
                el(3, "button", "Delete", r(200.0)),
                el(4, "textfield", "To:", r(300.0)),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn compact_text_skips_unnamed_groups() {
        let txt = sample().to_compact_text(100);
        assert!(txt.contains("[2] button \"Send\""));
        assert!(!txt.contains("[1]"));
        assert!(txt.starts_with("app: Mail — window: \"Inbox\""));
    }

    #[test]
    fn compact_text_respects_limit() {
        let txt = sample().to_compact_text(1);
        assert!(txt.contains("more elements omitted"));
    }

    #[test]
    fn fingerprint_changes_with_values() {
        let a = sample();
        let mut b = sample();
        assert_eq!(a.fingerprint(), b.fingerprint());
        b.elements[4].value = Some("x".into());
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn element_lookup() {
        let o = sample();
        assert_eq!(o.element(3).unwrap().name.as_deref(), Some("Delete"));
        assert!(o.element(42).is_none());
    }
}
