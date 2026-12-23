//! What the agent sees.
//!
//! An [`Observation`] is primarily a *text* snapshot of the screen built from
//! the OS accessibility tree: it is cheap to capture, cheap to send, works with
//! text-only models and with Jev (which reasons over structured text state).
//! Pixels are optional and only attached when the planner needs them.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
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

    pub fn contains(&self, p: Point) -> bool {
        (self.x..self.x + self.w).contains(&p.x) && (self.y..self.y + self.h).contains(&p.y)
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
    /// What it acts on, when others bear the same name: the text of its row
    /// ("Cordon bleu" for one of many "+"). See [`Observation::name_rows`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    pub frame: Rect,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub focused: bool,
    /// Selected in its list, such as a file in Finder.
    #[serde(default)]
    pub selected: bool,
}

/// Elements wider or taller than this get their size in the listing: a
/// point says little about where a big area ends.
pub const BIG_W: f64 = 300.0;
pub const BIG_H: f64 = 100.0;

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

    /// Plain text that only says what an element around it already says.
    fn repeats_an_ancestor(
        &self,
        text: &str,
        says: &HashMap<ElementId, String>,
        parents: &HashMap<ElementId, Option<ElementId>>,
    ) -> bool {
        if self.is_interactive() || !matches!(self.role.as_str(), "text" | "statictext") {
            return false;
        }
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        let mut up = self.parent;
        for _ in 0..4 {
            let Some(id) = up else { return false };
            if says.get(&id).is_some_and(|s| s.contains(text)) {
                return true;
            }
            up = parents.get(&id).copied().flatten();
        }
        false
    }

    /// Whether the text rendering shows it.
    fn is_listed(&self) -> bool {
        let says = |t: &Option<String>| t.as_deref().is_some_and(|t| !t.trim().is_empty());
        let named = says(&self.name) || says(&self.value);
        (self.is_interactive() || (named && self.role != "group")) && !self.frame.is_empty()
    }

    /// Its name and value, to compare with those around it.
    fn said(&self) -> String {
        format!(
            "{} {}",
            self.name.as_deref().unwrap_or_default(),
            self.value.as_deref().unwrap_or_default()
        )
        .to_lowercase()
    }

    /// Short human/LLM readable label, e.g. `button "Send"`.
    pub fn label(&self) -> String {
        self.label_of(80)
    }

    /// The label in a listing: a paragraph is there to be read.
    fn listing_label(&self) -> String {
        let text = matches!(self.role.as_str(), "text" | "statictext");
        self.label_of(if text { 300 } else { 80 })
    }

    fn label_of(&self, longest_name: usize) -> String {
        let mut s = self.role.clone();
        if let Some(n) = self.name.as_deref().filter(|n| !n.is_empty()) {
            let _ = write!(s, " \"{}\"", truncate(n, longest_name));
        }
        if let Some(v) = self.value.as_deref().filter(|v| !v.is_empty()) {
            let _ = write!(s, " value=\"{}\"", truncate(v, 80));
        }
        if let Some(a) = &self.about {
            let _ = write!(s, " for \"{}\"", truncate(a, 60));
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

/// A window of any application.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub frame: Rect,
    /// On this Space and not entirely behind another window.
    pub visible: bool,
}

impl WindowInfo {
    fn label(&self) -> String {
        match &self.title {
            Some(t) => format!("{} \"{}\"", self.app, truncate(t, 60)),
            None => self.app.clone(),
        }
    }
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
    /// What the web page holds above and below the part in sight. Their ids
    /// follow those of `elements`; [`crate::platform::Actuator::locate`]
    /// scrolls to them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub beyond: Vec<UiElement>,
    /// Tells the captures apart, to find an element again. 0: not kept.
    #[serde(default)]
    pub serial: u64,
    /// A dialog of the page that has to be dealt with first. What it covers is
    /// left out of `elements` and `beyond`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog: Option<ElementId>,
    /// Titles in the frontmost app's menu bar, usable with `select_menu`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub menus: Vec<String>,
    /// Titles of the frontmost app's other windows, usable with `focus_window`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_windows: Vec<String>,
    /// Address of the web page, or of the file, shown in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Text selected where the keyboard focus is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
    /// There is more on screen than `elements` holds.
    #[serde(default)]
    pub partial: bool,
    /// Windows of every application, front to back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowInfo>,
    /// Names of the applications that are open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running_apps: Vec<String>,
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
            .or_else(|| self.beyond.iter().find(|e| e.id == id))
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

    /// Whether the element is in the page but out of sight.
    pub fn is_beyond(&self, id: ElementId) -> bool {
        self.beyond.iter().any(|e| e.id == id)
    }

    /// Whether the element is part of a web page.
    pub fn is_in_page(&self, id: ElementId) -> bool {
        let mut at = self.element(id);
        while let Some(e) = at {
            if e.role == "webarea" {
                return true;
            }
            at = e.parent.filter(|p| *p < e.id).and_then(|p| self.element(p));
        }
        false
    }

    /// The same screen with elements where they are now.
    pub fn with_moved(&self, moved: &[(ElementId, Rect)]) -> Observation {
        let mut now = self.clone();
        for e in now.elements.iter_mut().chain(&mut now.beyond) {
            if let Some((_, frame)) = moved.iter().find(|(id, _)| *id == e.id) {
                e.frame = *frame;
            }
        }
        now
    }

    /// Say what each control acts on when several bear the same name. A listing
    /// gives them one after the other, and the text of a row may come before or
    /// after its buttons: "+", "Tenders", "+", "Cordon bleu" cannot be read.
    pub fn name_rows(&mut self) {
        let all: Vec<&UiElement> = self.elements.iter().chain(&self.beyond).collect();
        let name = |e: &UiElement| e.name.clone().unwrap_or_default();
        let control = |e: &UiElement| {
            matches!(
                e.role.as_str(),
                "button" | "checkbox" | "radio" | "switch" | "textfield" | "popupbutton" | "link"
            ) && e.frame.h > 1.0
                && e.frame.w > 0.0
        };
        let readable = |t: &str| t.chars().filter(|c| c.is_alphabetic()).count() >= 2;
        let texts: Vec<&UiElement> = all
            .iter()
            .copied()
            .filter(|e| matches!(e.role.as_str(), "text" | "statictext" | "heading"))
            .filter(|e| e.frame.h > 1.0 && e.frame.w > 0.0 && readable(&name(e)))
            .collect();
        // The nearest text on the same line, on the left if there is one.
        let beside = |e: &UiElement| {
            let c = e.frame.center();
            let near = (e.frame.h / 2.0).clamp(12.0, 24.0);
            texts
                .iter()
                .filter(|t| (t.frame.center().y - c.y).abs() <= near)
                .filter(|t| !t.frame.contains(c) && name(t) != name(e))
                .min_by_key(|t| {
                    let left = c.x - (t.frame.x + t.frame.w);
                    let right = t.frame.x - c.x;
                    (left < 0.0, left.max(right) as i64)
                })
        };
        let mut same: HashMap<(&str, String), Vec<&UiElement>> = HashMap::new();
        for e in all.iter().copied().filter(|e| control(e)) {
            same.entry((&e.role, name(e))).or_default().push(e);
        }
        same.retain(|_, v| v.len() > 1);
        let mut about: HashMap<ElementId, String> = HashMap::new();
        // Lines found, to name the other controls on them: their height, from
        // the end of the text to the control.
        let mut rows: Vec<(f64, f64, f64, String)> = Vec::new();
        for group in same.values() {
            let mut columns: HashMap<i64, Vec<&UiElement>> = HashMap::new();
            for e in group {
                let x = (e.frame.center().x / 4.0).round() as i64;
                columns.entry(x).or_default().push(e);
            }
            for column in columns.values().filter(|c| c.len() > 1) {
                let found: Vec<_> = column
                    .iter()
                    .filter_map(|e| beside(e).map(|t| (*e, *t)))
                    .collect();
                // A list has one text per control, all at the same place.
                let mut names: Vec<_> = found.iter().map(|(_, t)| name(t)).collect();
                names.sort();
                names.dedup();
                let aligned = |t: &UiElement, u: &UiElement| {
                    (t.frame.x - u.frame.x).abs() < 4.0
                        || (t.frame.x + t.frame.w - u.frame.x - u.frame.w).abs() < 4.0
                };
                if names.len() < 2
                    || names.len() != found.len()
                    || !found.iter().all(|(_, t)| aligned(t, found[0].1))
                {
                    continue;
                }
                for (e, t) in found {
                    let c = e.frame.center();
                    let (from, to) = (t.frame.x.min(c.x), (t.frame.x + t.frame.w).max(c.x));
                    rows.push((c.y, from, to, name(t)));
                    about.insert(e.id, name(t));
                }
            }
        }
        for e in all.iter().filter(|e| control(e)) {
            let c = e.frame.center();
            let row = rows
                .iter()
                .find(|(y, from, to, _)| (y - c.y).abs() < 6.0 && c.x > *from && c.x < *to);
            if let Some((_, _, _, text)) = row.filter(|r| r.3 != name(e)) {
                about.entry(e.id).or_insert_with(|| text.clone());
            }
        }
        // The rest take the name of the card they are in.
        for e in same.values().flatten() {
            if about.contains_key(&e.id) {
                continue;
            }
            let mut up = e.parent;
            for _ in 0..4 {
                let Some(p) = up.and_then(|p| self.element(p)) else {
                    break;
                };
                let card = matches!(p.role.as_str(), "link" | "cell" | "row" | "listitem");
                if card && readable(&name(p)) && name(p) != name(e) {
                    about.insert(e.id, name(p));
                    break;
                }
                up = p.parent.filter(|q| *q < p.id);
            }
        }
        for e in self.elements.iter_mut().chain(&mut self.beyond) {
            e.about = about.remove(&e.id);
        }
        // Out of sight and squeezed, ten "+" of unknown rows are only noise:
        // their texts say what there is, and the rows are named once there.
        let squeezed = |e: &UiElement| e.role == "button" && e.frame.h <= 1.0;
        let mut times: HashMap<Option<String>, usize> = HashMap::new();
        for e in self.beyond.iter().filter(|e| squeezed(e)) {
            *times.entry(e.name.clone()).or_default() += 1;
        }
        self.beyond
            .retain(|e| !squeezed(e) || times.get(&e.name).is_none_or(|n| *n < 2));
    }

    /// Browsers give the choices of a list twice or more: where they are once it
    /// is open, and all piled up on the list itself, where a click chooses
    /// nothing. Keep the real ones, once.
    pub fn tidy_lists(&mut self) {
        let mut seen = std::collections::HashSet::new();
        let extra: std::collections::HashSet<ElementId> = self
            .elements
            .iter()
            .filter(|e| e.role == "menuitem")
            .filter(|e| {
                let f = e.frame;
                let at = [f.x, f.y, f.w, f.h].map(|v| v as i64);
                let on_its_list = e.parent.and_then(|p| self.element(p)).is_some_and(|p| {
                    p.role == "popupbutton" && !f.is_empty() && p.frame.contains(f.center())
                });
                on_its_list || !seen.insert((e.name.clone(), at))
            })
            .map(|e| e.id)
            .collect();
        self.elements.retain(|e| !extra.contains(&e.id));
        self.finder_names();
    }

    /// The Finder gives the name of every file as a text field, which reads as
    /// a name being typed. It is one only while it has the keyboard.
    fn finder_names(&mut self) {
        let app = self.app.as_ref().and_then(|a| a.bundle_id.as_deref());
        if app != Some("com.apple.finder") {
            return;
        }
        let listed: Vec<ElementId> = self
            .elements
            .iter()
            .chain(&self.beyond)
            .filter(|e| matches!(e.role.as_str(), "cell" | "row"))
            .map(|e| e.id)
            .collect();
        for e in self.elements.iter_mut().chain(&mut self.beyond) {
            let in_list = e.parent.is_some_and(|p| listed.contains(&p));
            if e.role == "textfield" && !e.focused && in_list && e.name.is_none() {
                e.role = "text".into();
                e.name = e.value.take();
            }
        }
    }

    /// Leave out what is behind a dialog that has to be dealt with first.
    pub fn keep_dialog(&mut self, dialog: ElementId) {
        let mut inside = std::collections::HashSet::from([dialog]);
        for e in self.elements.iter().chain(&self.beyond) {
            if e.parent.is_some_and(|p| inside.contains(&p)) {
                inside.insert(e.id);
            }
        }
        let behind: std::collections::HashSet<ElementId> = self
            .elements
            .iter()
            .chain(&self.beyond)
            .filter(|e| e.role != "webarea" && !inside.contains(&e.id) && self.is_in_page(e.id))
            .map(|e| e.id)
            .collect();
        self.elements.retain(|e| !behind.contains(&e.id));
        self.beyond.retain(|e| !behind.contains(&e.id));
        self.dialog = Some(dialog);
    }

    /// Short names on the screen that the user may well say, the likeliest first.
    pub fn words(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut add = |t: &Option<String>| {
            let t = t.as_deref().unwrap_or_default().trim();
            let letters = t.chars().filter(|c| c.is_alphabetic()).count();
            let short = t.chars().count() <= 28 && t.split_whitespace().count() <= 4;
            if short && letters >= 3 && !out.iter().any(|o| o == t) {
                out.push(t.to_string());
            }
        };
        let all = || self.elements.iter().chain(&self.beyond);
        all().for_each(|e| add(&e.about));
        for roles in [
            &["heading", "radio", "checkbox", "link"][..],
            &["text", "button"],
        ] {
            all()
                .filter(|e| roles.contains(&e.role.as_str()) && self.is_in_page(e.id))
                .for_each(|e| add(&e.name));
        }
        out
    }

    /// What the page holds out of sight, one element per line, without the
    /// positions: they are reached by their number.
    pub fn beyond_text(&self, max_lines: usize) -> String {
        let mut out = String::new();
        let parents = self.beyond.iter().map(|e| (e.id, e.parent)).collect();
        let mut says: HashMap<ElementId, String> = HashMap::new();
        let mut shown = 0;
        let mut side = None;
        for e in self.beyond.iter().filter(|e| e.is_listed()) {
            let text = e.said();
            if e.repeats_an_ancestor(&text, &says, &parents) {
                continue;
            }
            says.insert(e.id, text);
            if shown == max_lines {
                out.push_str("… and more\n");
                break;
            }
            let below = e.frame.y > 0.0;
            if side.replace(below) != Some(below) {
                let _ = writeln!(
                    out,
                    "{} on the page, out of sight:",
                    if below { "further down" } else { "further up" }
                );
            }
            let _ = write!(out, " [{}] {}", e.id, e.listing_label());
            out.push_str(if e.enabled { "\n" } else { " (disabled)\n" });
            shown += 1;
        }
        out
    }

    /// Stable fingerprint of what is on screen (ignores pixels, ids and timings).
    /// Used to detect "nothing changed" cheaply.
    pub fn fingerprint(&self) -> u64 {
        self.hash_of(true)
    }

    /// Whether all that changed since `before` is which button or link has the
    /// keyboard: that a click landed, not yet what it does. In a text field,
    /// it is what the click was for.
    pub fn only_focus_moved(&self, before: &Observation) -> bool {
        self.fingerprint() != before.fingerprint()
            && self.hash_of(false) == before.hash_of(false)
            && !self.elements.iter().any(|e| {
                e.focused
                    && matches!(
                        e.role.as_str(),
                        "textfield" | "textarea" | "searchfield" | "combobox"
                    )
            })
    }

    /// The button that adds one of what the text `id` names: in a list of
    /// options with a "+" each, a click on the name does nothing.
    pub fn adds(&self, id: ElementId) -> Option<ElementId> {
        const ADD: &[&str] = &["+", "augmenter", "increment", "increase", "plus"];
        let text = self.element(id).filter(|e| e.role == "text")?;
        let y = text.frame.center().y;
        let mut found = self.elements.iter().filter(|e| {
            let name = e.name.as_deref().unwrap_or_default().trim().to_lowercase();
            e.role == "button"
                && e.enabled
                && e.about.is_some()
                && e.about == text.name
                && ADD.contains(&name.as_str())
                && (e.frame.center().y - y).abs() < 30.0
        });
        found
            .next()
            .filter(|_| found.next().is_none())
            .map(|e| e.id)
    }

    /// Clicks of the screen `before` that landed without doing what one would
    /// think: on the label of a row that kept its state, or on a button of a
    /// dialog that is still there.
    pub fn without_effect(&self, clicked: &[ElementId], before: &Observation) -> Vec<String> {
        let row = |o: &Observation, name: &str| -> Vec<UiElement> {
            let of_row = |e: &&UiElement| e.is_interactive() && e.about.as_deref() == Some(name);
            o.elements.iter().filter(of_row).cloned().collect()
        };
        let state = |row: &[UiElement]| -> Vec<_> {
            let of = |e: &UiElement| (e.name.clone(), e.value.clone(), e.enabled);
            row.iter().map(of).collect()
        };
        let mut notes = Vec::new();
        for e in clicked.iter().filter_map(|id| before.element(*id)) {
            let Some(name) = e.name.as_deref() else {
                continue;
            };
            if e.role == "text" {
                let (was, now) = (row(before, name), row(self, name));
                if now.is_empty() || (!was.is_empty() && state(&was) != state(&now)) {
                    continue;
                }
                let did = match was.is_empty() {
                    true => "brought it in sight",
                    false => "changed nothing in its row",
                };
                let act: Vec<String> = now
                    .iter()
                    .map(|b| format!("[{}] {}", b.id, b.label()))
                    .collect();
                notes.push(format!(
                    "clicking the text \"{}\" {did}; what works its row is {}",
                    truncate(name, 60),
                    act.join(", ")
                ));
            }
        }
        let last = clicked.last().and_then(|id| before.element(*id));
        // Not always known to cover the page: nothing in it had the focus yet.
        let shown = |o: &Observation, holds: Option<ElementId>| {
            let mut all = o.elements.iter().rev().filter(|e| e.role == "dialog");
            o.dialog.or_else(|| {
                all.find(|d| holds.is_none_or(|id| o.is_within(id, d.id)))
                    .map(|d| d.id)
            })
        };
        let was = last.and_then(|e| shown(before, Some(e.id)));
        if let (Some(e), Some(d), Some(now)) = (last, was, shown(self, None)) {
            let same = |a: &UiElement, b: &UiElement| a.role == b.role && a.name == b.name;
            let same_dialog = before
                .element(d)
                .zip(self.element(now))
                .is_some_and(|(a, b)| same(a, b));
            if e.role == "button"
                && e.about.is_none()
                && before.is_within(e.id, d)
                && same_dialog
                && self.elements.iter().any(|b| same(b, e))
            {
                notes.push(format!(
                    "the dialog is still open after {}: most likely that was not done, for want of \
                     a choice it asks for. Make that choice and click again; do not close it",
                    e.label()
                ));
            }
        }
        notes
    }

    /// The browser already shows another address than `before`, and the page is
    /// still the same: what was clicked is on its way. Clicking again would
    /// often close it as soon as it opens.
    pub fn page_is_late(&self, before: &Observation) -> bool {
        let bare = |s: &str| {
            let s = s.split_once("://").map_or(s, |(_, rest)| rest);
            let s = s.strip_prefix("www.").unwrap_or(s);
            s.trim_end_matches('/').to_string()
        };
        let (Some(url), Some(was)) = (self.url.as_deref(), before.url.as_deref()) else {
            return false;
        };
        let in_page = |o: &Observation, id| {
            let mut areas = o.elements.iter().filter(|e| e.role == "webarea");
            areas.any(|a| o.is_within(id, a.id))
        };
        if url != was {
            // Another address for the same content, more than a jump in it.
            let place = |s: &str| s.split('#').next().unwrap_or_default().to_string();
            let content = |o: &Observation| -> Vec<_> {
                let inside = o.elements.iter().filter(|e| in_page(o, e.id));
                inside
                    .map(|e| (e.role.clone(), e.name.clone(), e.value.clone()))
                    .collect()
            };
            return place(url) != place(was) && content(self) == content(before);
        }
        let url = bare(url);
        let host = url.split('/').next().unwrap_or_default();
        let field = |e: &&UiElement| matches!(e.role.as_str(), "textfield" | "combobox");
        let old = before.elements.iter().filter(field).find(|e| {
            let value = bare(e.value.as_deref().unwrap_or_default());
            !host.is_empty() && value.starts_with(host) && !in_page(before, e.id)
        });
        let new = old.and_then(|old| {
            let same = |e: &&UiElement| e.name == old.name && !in_page(self, e.id);
            self.elements.iter().filter(field).find(same)
        });
        let (Some(old), Some(new)) = (old, new) else {
            return false;
        };
        let value = new.value.as_deref().unwrap_or_default();
        // An address, not what is being typed there.
        !new.focused
            && new.value != old.value
            && value.contains(['.', ':'])
            && !value.contains(' ')
            && bare(value) != url
    }

    fn is_within(&self, id: ElementId, container: ElementId) -> bool {
        let mut at = Some(id);
        while let Some(id) = at {
            if id == container {
                return true;
            }
            at = self
                .element(id)
                .and_then(|e| e.parent.filter(|p| *p < e.id));
        }
        false
    }

    fn hash_of(&self, focus: bool) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.app.as_ref().map(|a| &a.name).hash(&mut h);
        self.window_title.hash(&mut h);
        for e in &self.elements {
            e.role.hash(&mut h);
            e.name.hash(&mut h);
            e.value.hash(&mut h);
            (focus && e.focused).hash(&mut h);
            e.selected.hash(&mut h);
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
    /// [3] button "Send" @1250,102
    ///   [4] textfield "To:" value="bob@example.com" @… *focused*
    ///
    /// The point is the element's centre; areas larger than
    /// [`BIG_W`]x[`BIG_H`] also give their size.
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
        if let Some(u) = &self.url {
            let _ = writeln!(out, "page: {}", truncate(u, 200));
        }
        if let Some(e) = self.focused() {
            let _ = writeln!(out, "keyboard focus: [{}] {}", e.id, e.label());
        }
        if let Some(d) = self.dialog.and_then(|d| self.element(d)) {
            let _ = writeln!(
                out,
                "in front of the page: [{}] {}. The page behind it is left out: close it to get there.",
                d.id,
                d.label()
            );
        }
        if let Some(t) = &self.selection {
            let _ = writeln!(out, "selected text: \"{}\"", truncate(t, 500));
        }
        let _ = writeln!(
            out,
            "screen: {}x{}",
            self.screen.width as i64, self.screen.height as i64
        );
        let mut line = |label: &str, items: &[String], max: usize| {
            if !items.is_empty() {
                let shown: Vec<_> = items.iter().take(max).map(|i| truncate(i, 120)).collect();
                let _ = writeln!(out, "{label}: {}", shown.join(" | "));
            }
        };
        line("menus", &self.menus, 30);
        line("other windows", &self.other_windows, 30);
        if self.windows.is_empty() {
            line("open apps", &self.running_apps, 30);
        } else {
            let (visible, hidden) = self.desktop();
            line("visible behind or beside, front to back", &visible, 10);
            line("open but out of sight", &hidden, 25);
        }
        let mut lines = 0usize;
        let mut omitted = 0usize;
        // What each listed element says, to leave out the text inside a link
        // or a button that only repeats its name: a third of a web page.
        let mut says: HashMap<ElementId, String> = HashMap::new();
        let parents: HashMap<ElementId, Option<ElementId>> =
            self.elements.iter().map(|e| (e.id, e.parent)).collect();
        for e in &self.elements {
            if !e.is_listed() {
                continue;
            }
            let text = e.said();
            if e.repeats_an_ancestor(&text, &says, &parents) {
                continue;
            }
            // The icon beside a name in a list of files or places.
            let small = e.frame.w <= 32.0 && e.frame.h <= 32.0;
            if e.role == "image" && small {
                let up = e.parent.and_then(|p| self.element(p));
                if up.is_some_and(|p| p.role == "cell") && !self.is_in_page(e.id) {
                    continue;
                }
            }
            says.insert(e.id, text);
            if lines >= max_lines {
                omitted += 1;
                continue;
            }
            let indent = e.depth.min(12) as usize;
            let (cx, cy) = (e.frame.x + e.frame.w / 2.0, e.frame.y + e.frame.h / 2.0);
            let _ = write!(
                out,
                "{:indent$}[{}] {} @{},{}",
                "",
                e.id,
                e.listing_label(),
                cx as i64,
                cy as i64,
                indent = indent
            );
            if e.frame.w > BIG_W || e.frame.h > BIG_H {
                let _ = write!(out, " {}x{}", e.frame.w as i64, e.frame.h as i64);
            }
            if e.focused {
                out.push_str(" *focused*");
            }
            if e.selected {
                out.push_str(" *selected*");
            }
            if !e.enabled {
                out.push_str(" (disabled)");
            }
            out.push('\n');
            lines += 1;
        }
        if omitted > 0 {
            let _ = writeln!(out, "… {omitted} more elements omitted");
        } else if self.partial {
            out.push_str("… the listing is incomplete, there is more on screen\n");
        }
        out
    }

    /// The rest of the desktop: windows in sight, then everything else that is
    /// open. The window in front, described by the rest of the listing, is left out.
    fn desktop(&self) -> (Vec<String>, Vec<String>) {
        let front = self.app.as_ref().map(|a| a.name.as_str());
        let mut skipped = false;
        let (mut visible, mut hidden) = (Vec::new(), Vec::new());
        for w in &self.windows {
            if !skipped && w.visible && Some(w.app.as_str()) == front {
                skipped = true;
                continue;
            }
            if w.visible {
                let f = &w.frame;
                visible.push(format!(
                    "{} @({},{} {}x{})",
                    w.label(),
                    f.x as i64,
                    f.y as i64,
                    f.w as i64,
                    f.h as i64
                ));
            } else if !hidden.contains(&w.label()) {
                hidden.push(w.label());
            }
        }
        for app in &self.running_apps {
            let known = Some(app.as_str()) == front || self.windows.iter().any(|w| w.app == *app);
            if !known {
                hidden.push(app.clone());
            }
        }
        (visible, hidden)
    }

    /// What is different from `before`, in a few lines; `None` if nothing
    /// worth telling is.
    pub fn changes_since(&self, before: &Observation) -> Option<String> {
        const SHOWN: usize = 8;
        let mut out = Vec::new();
        let name = |o: &Observation| o.app.as_ref().map(|a| a.name.clone()).unwrap_or_default();
        let window = |o: &Observation| {
            let t = o.window_title.as_deref().unwrap_or_default();
            format!("\"{}\"", truncate(t, 80))
        };
        let moved = name(self) != name(before);
        if moved {
            out.push(format!(
                "in front: {} {} (was {} {})",
                name(self),
                window(self),
                name(before),
                window(before)
            ));
        } else if self.window_title != before.window_title {
            out.push(format!("window: {} (was {})", window(self), window(before)));
        }
        if self.url != before.url {
            if let Some(u) = &self.url {
                out.push(format!("page: {}", truncate(u, 200)));
            }
        }
        if !moved {
            type Seen<'a> = BTreeMap<(&'a str, &'a str), Vec<&'a UiElement>>;
            // A file in a list has its name as the value of its field.
            fn called<'a>(o: &'a Observation, e: &'a UiElement) -> &'a str {
                let name = e.name.as_deref().unwrap_or_default();
                let listed = |p| {
                    o.element(p)
                        .is_some_and(|p| matches!(p.role.as_str(), "cell" | "row"))
                };
                if name.is_empty() && e.role == "textfield" && e.parent.is_some_and(listed) {
                    return e.value.as_deref().unwrap_or_default();
                }
                name
            }
            fn index(o: &Observation) -> Seen<'_> {
                let mut m = Seen::new();
                for e in o.elements.iter().filter(|e| e.is_listed()) {
                    m.entry((&e.role, called(o, e))).or_default().push(e);
                }
                m
            }
            let (old, new) = (index(before), index(self));
            // In reading order, which the maps lose.
            let only_in = |o: &Observation, other: &Seen<'_>| -> Vec<String> {
                o.elements
                    .iter()
                    .filter(|e| e.is_listed())
                    .filter_map(|e| {
                        let name = Some(called(o, e)).filter(|n| !n.is_empty())?;
                        (!other.contains_key(&(e.role.as_str(), name)))
                            .then(|| format!("{} \"{}\"", e.role, truncate(name, 60)))
                    })
                    .collect()
            };
            let mut tell = |label: &str, items: Vec<String>| {
                if !items.is_empty() {
                    let more = items.len().saturating_sub(SHOWN);
                    let shown = items[..items.len().min(SHOWN)].join(", ");
                    let more = (more > 0).then(|| format!(" and {more} more"));
                    out.push(format!("{label}: {shown}{}", more.unwrap_or_default()));
                }
            };
            tell("appeared", only_in(self, &old));
            tell("gone", only_in(before, &new));
            let values = new.iter().filter_map(|(key, now)| {
                // Only when it is certain which one it was.
                let ([now], [was]) = (now.as_slice(), old.get(key)?.as_slice()) else {
                    return None;
                };
                (now.value != was.value).then(|| now.label())
            });
            tell("now", values.collect());
        }
        (!out.is_empty()).then(|| out.join("\n"))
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
            about: None,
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
            selected: false,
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

    /// A sheet over a page, as delivery sites make them: the button of a row
    /// comes before its text.
    fn sheet() -> Observation {
        let at = |x: f64, y: f64, w: f64| Rect { x, y, w, h: 24.0 };
        let mut obs = Observation::default();
        let mut add = |parent: Option<u32>, role: &str, name: &str, frame| {
            let id = obs.elements.len() as u32;
            let mut e = el(id, role, name, frame);
            e.parent = parent;
            obs.elements.push(e);
            id
        };
        add(None, "toolbar", "", at(0.0, 0.0, 900.0));
        let page = add(None, "webarea", "Shop", at(0.0, 40.0, 900.0));
        let card = add(Some(page), "link", "Otacos M €9.20", at(10.0, 60.0, 200.0));
        add(Some(card), "button", "Quick Add", at(180.0, 60.0, 24.0));
        let card = add(
            Some(page),
            "link",
            "Otacos L €11.70",
            at(400.0, 60.0, 200.0),
        );
        add(Some(card), "button", "Quick Add", at(570.0, 60.0, 24.0));
        let dialog = add(Some(page), "dialog", "Otacos L", at(100.0, 80.0, 700.0));
        for (i, row) in ["Tenders", "Cordon bleu", "Nuggets"].iter().enumerate() {
            let y = 200.0 + 70.0 * i as f64;
            if i == 1 {
                add(Some(dialog), "button", "Decrement", at(640.0, y, 24.0));
                add(Some(dialog), "text", "1", at(680.0, y, 10.0));
            }
            add(Some(dialog), "button", "Increment", at(700.0, y, 24.0));
            let long = 9.0 * row.len() as f64;
            add(Some(dialog), "text", row, at(120.0, y - 8.0, long));
        }
        obs
    }

    #[test]
    fn buttons_of_the_same_name_say_their_row() {
        let mut obs = sheet();
        obs.name_rows();
        let about = |name: &str| -> Vec<&str> {
            let named = obs
                .elements
                .iter()
                .filter(|e| e.name.as_deref() == Some(name));
            named.map(|e| e.about.as_deref().unwrap_or("-")).collect()
        };
        assert_eq!(about("Increment"), ["Tenders", "Cordon bleu", "Nuggets"]);
        assert_eq!(about("Decrement"), ["Cordon bleu"], "alone of its name");
        assert_eq!(about("Quick Add"), ["Otacos M €9.20", "Otacos L €11.70"]);
        assert_eq!(about("Otacos M €9.20"), ["-"]);
        assert!(obs
            .to_compact_text(100)
            .contains("button \"Increment\" for \"Cordon bleu\""));
        let words = obs.words();
        assert!(["Tenders", "Cordon bleu"]
            .iter()
            .all(|w| words.contains(&w.to_string())));
    }

    #[test]
    fn rows_squeezed_out_of_sight_keep_their_texts_only() {
        let mut o = Observation::default();
        let mut push = |beyond: bool, role: &str, name: &str, x: f64, y: f64, h: f64| {
            let list = if beyond {
                &mut o.beyond
            } else {
                &mut o.elements
            };
            let id = (x + y) as u32 + list.len() as u32 * 10_000 + u32::from(beyond);
            list.push(el(id, role, name, Rect { x, y, w: 60.0, h }));
        };
        for (i, text) in ["Tenders", "Falafels"].into_iter().enumerate() {
            push(false, "button", "+", 600.0, 100.0 + 50.0 * i as f64, 30.0);
            push(false, "text", text, 100.0, 105.0 + 50.0 * i as f64, 20.0);
        }
        for text in ["Burger", "Harissa"] {
            push(true, "button", "+", 600.0, 190.0, 1.0);
            push(true, "text", text, 100.0, 190.0, 1.0);
        }
        o.name_rows();
        assert_eq!(o.elements[0].about.as_deref(), Some("Tenders"));
        assert_eq!(o.elements[2].about.as_deref(), Some("Falafels"));
        let left: Vec<_> = o.beyond.iter().filter_map(|e| e.name.as_deref()).collect();
        assert_eq!(left, ["Burger", "Harissa"]);
    }

    #[test]
    fn a_page_behind_its_address_is_late() {
        let frame = Rect {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 20.0,
        };
        let page = |url: &str, bar: &str| {
            let mut obs = Observation {
                url: Some(url.into()),
                ..Default::default()
            };
            let mut field = el(0, "textfield", "Address", frame);
            field.value = Some(bar.into());
            obs.elements = vec![field, el(1, "webarea", "Shop", frame)];
            obs
        };
        let before = page("https://www.shop.com/store?a=1", "shop.com/store?a=1");
        let clicked = "shop.com/store?a=1&mod=quickView";
        let late = page("https://www.shop.com/store?a=1", clicked);
        assert!(late.page_is_late(&before));
        assert!(!before.page_is_late(&before));
        let mut there = page(&format!("https://www.{clicked}"), clicked);
        assert!(there.page_is_late(&before), "same content");
        there.elements.push(el(2, "dialog", "Tacos L", frame));
        there.elements[2].parent = Some(1);
        assert!(!there.page_is_late(&before));
        let jump = page(
            "https://www.shop.com/store?a=1#menu",
            "shop.com/store?a=1#menu",
        );
        assert!(!jump.page_is_late(&before));
        // Being typed in, or a search.
        let mut typing = late.clone();
        typing.elements[0].focused = true;
        assert!(!typing.page_is_late(&before));
        let words = page("https://www.shop.com/store?a=1", "best tacos");
        assert!(!words.page_is_late(&before));
    }

    #[test]
    fn files_that_leave_a_list_are_named() {
        let frame = Rect {
            x: 500.0,
            y: 300.0,
            w: 200.0,
            h: 20.0,
        };
        let list = |files: &[&str]| {
            let mut obs = Observation::default();
            for (i, file) in files.iter().enumerate() {
                let row = i as u32 * 2;
                obs.elements.push(el(row, "row", "", frame));
                let mut name = el(row + 1, "textfield", "", frame);
                name.name = None;
                name.value = Some(file.to_string());
                name.parent = Some(row);
                obs.elements.push(name);
            }
            obs
        };
        let mut now = list(&["Factures", "notes.txt"]);
        assert_eq!(
            now.changes_since(&list(&["mars.pdf", "notes.txt"]))
                .unwrap(),
            "appeared: textfield \"Factures\"\ngone: textfield \"mars.pdf\""
        );
        let before = now.clone();
        now.elements[0].selected = true;
        assert_ne!(now.hash_of(false), before.hash_of(false));
        assert!(now.to_compact_text(50).contains("*selected*"));
    }

    #[test]
    fn the_choices_of_a_list_are_given_once() {
        let at = |y: f64| Rect {
            x: 490.0,
            y,
            w: 80.0,
            h: 20.0,
        };
        let mut obs = Observation::default();
        let list = el(0, "popupbutton", "Pays", at(300.0));
        let mut piled = el(1, "menuitem", "Belgique", at(296.0));
        piled.parent = Some(0);
        let real = el(2, "menuitem", "Belgique", at(341.0));
        let again = el(3, "menuitem", "Belgique", at(341.0));
        let other = el(4, "menuitem", "Suisse", at(365.0));
        obs.elements = vec![list, piled, real, again, other];
        obs.tidy_lists();
        let left: Vec<_> = obs.elements.iter().map(|e| e.id).collect();
        assert_eq!(left, [0, 2, 4]);
        assert_eq!(obs.element(4).unwrap().name.as_deref(), Some("Suisse"));
    }

    #[test]
    fn clicks_that_did_nothing_are_told() {
        let screen = |nuggets: Option<&str>| {
            let mut o = sheet();
            o.keep_dialog(6);
            let add = |o: &mut Observation, role: &str, name: &str, y| {
                let id = o.elements.last().unwrap().id + 1;
                let (x, w, h) = (130.0, 60.0, 24.0);
                let mut e = el(id, role, name, Rect { x, y, w, h });
                e.parent = o.dialog;
                o.elements.push(e);
                id
            };
            let order = add(&mut o, "button", "Add to order", 500.0);
            o.name_rows();
            for e in o.elements.iter_mut() {
                if e.role == "button" && e.about.as_deref() == Some("Nuggets") {
                    e.value = nuggets.map(Into::into);
                }
            }
            let text = |n: &str| {
                let is = |e: &&UiElement| e.role == "text" && e.name.as_deref() == Some(n);
                o.elements.iter().find(is).unwrap().id
            };
            let nuggets = text("Nuggets");
            (o, nuggets, order)
        };
        let (before, nuggets, order) = screen(None);
        let notes = screen(None).0.without_effect(&[nuggets], &before);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("button \"Increment\" for \"Nuggets\""));
        let mut far = screen(None).0;
        far.elements
            .retain(|e| e.about.as_deref() != Some("Nuggets"));
        let notes = screen(None).0.without_effect(&[nuggets], &far);
        assert!(notes[0].contains("in sight"), "{notes:?}");
        let notes = screen(Some("1")).0.without_effect(&[nuggets], &before);
        assert!(notes.is_empty(), "it was chosen: {notes:?}");

        let notes = screen(None).0.without_effect(&[order], &before);
        assert!(notes[0].contains("still open after button \"Add to order\""));
        let notes = sample().without_effect(&[order], &before);
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn what_a_dialog_covers_is_left_out() {
        let mut obs = sheet();
        obs.keep_dialog(6);
        assert!(obs.element(2).is_none() && obs.element(5).is_none());
        assert!(obs.element(0).is_some(), "the browser itself stays");
        assert_eq!(obs.element(7).unwrap().name.as_deref(), Some("Increment"));
        assert!(obs
            .to_compact_text(100)
            .contains("in front of the page: [6] dialog"));
    }

    #[test]
    fn a_dialog_that_stays_is_said_even_if_it_was_not_known_to_cover() {
        let mut before = sheet();
        let dialog = before.elements.iter().find(|e| e.role == "dialog");
        let (dialog, frame) = dialog.map(|d| (d.id, d.frame)).unwrap();
        let mut add = el(90, "button", "Add to order", frame);
        add.parent = Some(dialog);
        before.elements.push(add);
        let mut after = before.clone();
        after.keep_dialog(dialog);
        let notes = after.without_effect(&[90], &before);
        assert!(notes[0].contains("do not close it"), "{notes:?}");
        // A button of the page, or a dialog that closed.
        assert!(after.without_effect(&[2], &before).is_empty());
        let mut closed = before.clone();
        closed.elements.retain(|e| e.id < dialog);
        assert!(closed.without_effect(&[90], &before).is_empty());
    }

    #[test]
    fn a_finder_name_is_a_field_only_while_it_is_typed() {
        let frame = Rect {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 20.0,
        };
        let mut obs = Observation {
            app: Some(AppInfo {
                name: "Finder".into(),
                bundle_id: Some("com.apple.finder".into()),
                pid: 1,
            }),
            ..Default::default()
        };
        obs.elements.push(el(0, "cell", "", frame));
        for (id, focused) in [(1, false), (2, true)] {
            let mut file = el(id, "textfield", "", frame);
            (file.name, file.value) = (None, Some("Factures".into()));
            (file.parent, file.focused) = (Some(0), focused);
            obs.elements.push(file);
        }
        obs.tidy_lists();
        assert_eq!(obs.elements[1].label(), "text \"Factures\"");
        assert_eq!(obs.elements[2].label(), "textfield value=\"Factures\"");
    }

    #[test]
    fn text_repeating_its_link_is_left_out() {
        let r = |y| Rect {
            x: 10.0,
            y,
            w: 200.0,
            h: 20.0,
        };
        let child = |mut e: UiElement, parent| {
            e.parent = Some(parent);
            e.depth = 1;
            e
        };
        let obs = Observation {
            elements: vec![
                el(1, "link", "Pantalon de jogging - noir", r(10.0)),
                child(el(2, "text", "Pantalon de jogging - noir", r(10.0)), 1),
                child(el(3, "text", "29,99 €", r(30.0)), 1),
                el(
                    4,
                    "webarea",
                    "Celio",
                    Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 1400.0,
                        h: 900.0,
                    },
                ),
            ],
            ..Default::default()
        };
        let txt = obs.to_compact_text(100);
        assert!(
            txt.contains("[1] link \"Pantalon de jogging - noir\" @110,20\n"),
            "{txt}"
        );
        assert!(!txt.contains("[2]"), "{txt}");
        assert!(txt.contains("[3] text \"29,99 €\" @110,40\n"), "{txt}");
        assert!(
            txt.contains("[4] webarea \"Celio\" @700,450 1400x900"),
            "{txt}"
        );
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
    fn the_keyboard_moving_to_a_button_is_not_yet_an_effect() {
        let before = sample();
        let focus = |role: &str| {
            let mut o = sample();
            let e = o.elements.iter_mut().find(|e| e.role == role).unwrap();
            e.focused = true;
            o
        };
        assert!(focus("button").only_focus_moved(&before));
        assert!(!focus("textfield").only_focus_moved(&before));
        assert!(!before.only_focus_moved(&before));
        let mut opened = focus("button");
        opened.window_title = Some("Sheet".into());
        assert!(!opened.only_focus_moved(&before));
    }

    #[test]
    fn compact_text_shows_what_is_beyond_the_window() {
        let mut o = sample();
        o.menus = vec!["Fichier".into(), "Édition".into()];
        o.running_apps = vec!["Mail".into(), "Finder".into()];
        let txt = o.to_compact_text(100);
        assert!(txt.contains("menus: Fichier | Édition\n"));
        assert!(txt.contains("open apps: Mail | Finder\n"));
        assert!(!txt.contains("other windows"));
    }

    #[test]
    fn compact_text_tells_where_the_user_is() {
        let win = |app: &str, title: &str, visible| WindowInfo {
            app: app.into(),
            title: (!title.is_empty()).then(|| title.into()),
            frame: Rect {
                x: 0.0,
                y: 33.0,
                w: 700.0,
                h: 900.0,
            },
            visible,
        };
        let mut o = sample();
        o.url = Some("https://mail.example.com/inbox".into());
        o.selection = Some("see you Friday".into());
        o.partial = true;
        o.elements[4].focused = true;
        o.windows = vec![
            win("Mail", "Inbox", true),
            win("Notes", "Shopping", true),
            win("Mail", "Draft", false),
            win("Zen", "News", false),
            win("Zen", "News", false),
        ];
        o.running_apps = vec!["Mail".into(), "Zen".into(), "Finder".into()];
        let txt = o.to_compact_text(100);
        for line in [
            "page: https://mail.example.com/inbox\n",
            "keyboard focus: [4] textfield \"To:\"\n",
            "selected text: \"see you Friday\"\n",
            "visible behind or beside, front to back: Notes \"Shopping\" @(0,33 700x900)\n",
            "open but out of sight: Mail \"Draft\" | Zen \"News\" | Finder\n",
            "the listing is incomplete",
        ] {
            assert!(txt.contains(line), "{line} in {txt}");
        }
        assert!(!txt.contains("open apps"));
    }

    #[test]
    fn changes_are_told_in_a_few_words() {
        let before = sample();
        assert_eq!(sample().changes_since(&before), None);

        let mut after = sample();
        after.elements[3].name = Some("Undo".into());
        after.elements[4].value = Some("bob".into());
        let told = after.changes_since(&before).unwrap();
        assert_eq!(
            told,
            "appeared: button \"Undo\"\ngone: button \"Delete\"\nnow: textfield \"To:\" value=\"bob\""
        );

        // Another app: its whole content is new, the listing shows it.
        after.app.as_mut().unwrap().name = "Notes".into();
        after.window_title = Some("Shopping".into());
        let told = after.changes_since(&before).unwrap();
        assert_eq!(told, "in front: Notes \"Shopping\" (was Mail \"Inbox\")");
    }

    #[test]
    fn element_lookup() {
        let o = sample();
        assert_eq!(o.element(3).unwrap().name.as_deref(), Some("Delete"));
        assert!(o.element(42).is_none());
    }

    #[test]
    fn what_is_out_of_sight_is_listed_apart_and_found_by_id() {
        let mut o = sample();
        let id = o.elements.len() as u32;
        let below = Rect {
            x: 10.0,
            y: 2000.0,
            w: 80.0,
            h: 20.0,
        };
        o.beyond = vec![
            el(id, "button", "Rouleau L", below),
            el(id + 1, "text", &"mot ".repeat(60), below),
            el(id + 2, "link", "Accueil", Rect { y: -500.0, ..below }),
        ];
        let text = o.beyond_text(10);
        let at = |t: &str| text.find(t).unwrap_or_else(|| panic!("{t} in {text}"));
        assert!(at("further down") < at("Rouleau L"));
        assert!(at("Rouleau L") < at("further up") && at("further up") < at("Accueil"));
        assert!(!text.contains('@'), "no position to click: {text}");
        assert!(text.contains(&"mot ".repeat(59)), "a paragraph is whole");
        assert!(o.beyond_text(1).ends_with("… and more\n"));
        assert!(!o.to_compact_text(100).contains("Rouleau L"));
        assert!(o.is_beyond(id) && !o.is_beyond(0));
        assert!(o.interactive().all(|e| e.id < id));

        let now = Rect { y: 400.0, ..below };
        let moved = o.with_moved(&[(id, now)]);
        assert_eq!(moved.element(id).unwrap().frame, now);
        assert_eq!(moved.element(0), o.element(0));
    }

    #[test]
    fn icons_beside_a_name_are_left_out_of_native_lists_only() {
        let at = |x: f64, w: f64| Rect {
            x,
            y: 50.0,
            w,
            h: 20.0,
        };
        let mut o = Observation {
            elements: vec![
                el(0, "window", "Finder", at(0.0, 400.0)),
                el(1, "cell", "", at(0.0, 200.0)),
                el(2, "image", "horloge", at(0.0, 16.0)),
                el(3, "text", "Récents", at(20.0, 80.0)),
            ],
            ..Default::default()
        };
        for (i, up) in [(1, 0), (2, 1), (3, 1)] {
            o.elements[i].parent = Some(up);
        }
        assert!(!o.is_in_page(2));
        let text = o.to_compact_text(20);
        assert!(
            text.contains("Récents") && !text.contains("horloge"),
            "{text}"
        );
        o.elements[0].role = "webarea".into();
        assert!(o.is_in_page(2));
        assert!(o.to_compact_text(20).contains("horloge"));
    }
}
