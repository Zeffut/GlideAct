//! Accessibility-tree capture of the frontmost application.
//!
//! Speed matters more than completeness: one `AXUIElementCopyMultipleAttributeValues`
//! IPC per node, a node budget, a time budget, a short messaging timeout and
//! pruning of off-screen subtrees.

use super::app;
use super::ffi::*;
use crate::keys::{missing_chunk, out_of_order};
use crate::roles::normalize_role;
use core_foundation::array::CFArray;
use core_foundation::base::{CFGetTypeID, CFRange, CFRetain, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation::url::CFURL;
use glide_core::observation::{AppInfo, Point, Rect, UiElement};
use glide_core::{Error, Result};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Per-call IPC timeout so a hung app cannot freeze the agent.
const MESSAGING_TIMEOUT_S: f32 = 0.25;
/// Chromium/Electron build their tree asynchronously the first time it is
/// requested (~350 ms on Discord). Until then only a small shell is visible.
const WEB_TREE_TIMEOUT: Duration = Duration::from_millis(1000);
const WEB_TREE_POLL: Duration = Duration::from_millis(40);
/// Upper bound on children visited per node (huge tables/lists).
const MAX_CHILDREN_PER_NODE: usize = 400;

// Order matters: indices below refer to it.
const ATTRS: [&str; 12] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXValue",
    "AXHelp",
    "AXPlaceholderValue",
    "AXPosition",
    "AXSize",
    "AXEnabled",
    "AXFocused",
    "AXChildren",
];
const I_ROLE: usize = 0;
const I_SUBROLE: usize = 1;
const I_TITLE: usize = 2;
const I_DESC: usize = 3;
const I_VALUE: usize = 4;
const I_HELP: usize = 5;
const I_PLACEHOLDER: usize = 6;
const I_POS: usize = 7;
const I_SIZE: usize = 8;
const I_ENABLED: usize = 9;
const I_FOCUSED: usize = 10;
const I_CHILDREN: usize = 11;

#[derive(Default)]
pub struct AxSnapshot {
    pub app: Option<AppInfo>,
    pub window_title: Option<String>,
    pub elements: Vec<UiElement>,
    pub menus: Vec<String>,
    pub other_windows: Vec<String>,
    pub url: Option<String>,
    pub selection: Option<String>,
    pub partial: bool,
}

/// Capture the frontmost app and (if `tree`) its focused window's tree.
pub fn snapshot(tree: bool, max_elements: usize, budget: Duration, screens: &[Rect]) -> AxSnapshot {
    let Some((app_el, pid)) = focused_application() else {
        return AxSnapshot::default();
    };
    snapshot_app(app_el, pid, tree, max_elements, budget, screens)
}

fn snapshot_app(
    app_el: El,
    pid: i32,
    tree: bool,
    max_elements: usize,
    budget: Duration,
    screens: &[Rect],
) -> AxSnapshot {
    let deadline = Instant::now() + budget;
    // SAFETY: valid AX element; failure is harmless.
    unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), MESSAGING_TIMEOUT_S) };
    let ax_name = copy_attr(&app_el, "AXTitle").and_then(|v| cf_to_string(&v));
    let app = app::running_app_info(pid, ax_name);
    let web = request_web_tree(&app_el, pid, app.bundle_id.as_deref());

    let window_el: Option<El> = copy_attr(&app_el, "AXFocusedWindow")
        .or_else(|| copy_attr(&app_el, "AXMainWindow"))
        .and_then(|v| retain(v.as_CFTypeRef()))
        .or_else(|| {
            copy_attr(&app_el, "AXWindows")
                .and_then(|v| v.downcast::<CFArray>())
                .and_then(|a| a.get_all_values().first().copied().and_then(retain))
        });
    let window_title = window_el
        .as_ref()
        .and_then(|w| copy_attr(w, "AXTitle"))
        .and_then(|v| cf_to_string(&v))
        .filter(|t| !t.is_empty());

    let (menus, other_windows) = if tree {
        let current = window_title.as_deref();
        let mut seen_current = false;
        (
            menu_bar(&app_el).iter().filter_map(title).collect(),
            list_attr(&app_el, "AXWindows")
                .iter()
                .filter_map(title)
                // Leave out the current window, not others of the same title.
                .filter(|t| {
                    seen_current || Some(t.as_str()) != current || {
                        seen_current = true;
                        false
                    }
                })
                .collect(),
        )
    } else {
        Default::default()
    };
    let selection = tree.then(|| selected_text(&app_el)).flatten();
    let mut url = window_el
        .as_ref()
        .filter(|_| tree)
        .and_then(|w| string_attr(w, "AXDocument"));
    let (elements, partial) = if tree && max_elements > 0 {
        let root = window_el.unwrap_or(app_el);
        let mut found = walk(&root, max_elements, deadline, screens);
        if let Some(asked_at) = web {
            while web_tree_pending(&found.elements) && asked_at.elapsed() < WEB_TREE_TIMEOUT {
                std::thread::sleep(WEB_TREE_POLL);
                found = walk(&root, max_elements, Instant::now() + budget, screens);
            }
        }
        url = found.url.or(url);
        (found.elements, found.cut)
    } else {
        Default::default()
    };
    AxSnapshot {
        app: Some(app),
        window_title,
        elements,
        menus,
        other_windows,
        url: url.filter(|u| !u.is_empty()),
        selection,
        partial,
    }
}

/// Text selected where the keyboard focus is, passwords excluded.
fn selected_text(app_el: &El) -> Option<String> {
    let el = copy_attr(app_el, "AXFocusedUIElement").and_then(|v| retain(v.as_CFTypeRef()))?;
    if string_attr(&el, "AXSubrole").as_deref() == Some("AXSecureTextField") {
        return None;
    }
    non_empty(string_attr(&el, "AXSelectedText"))
}

/// Address of a web page element.
fn page_url(el: &El) -> Option<String> {
    let v = copy_attr(el, "AXURL")?;
    let url = v.downcast::<CFURL>().map(|u| u.get_string().to_string());
    url.or_else(|| cf_to_string(&v))
        .filter(|u| u.starts_with("http") || u.starts_with("file:"))
}

/// Owned AX element (+1 reference).
struct El(Owned);

impl El {
    fn as_ptr(&self) -> CFTypeRef {
        self.0.as_ptr()
    }
}

/// Retain a borrowed CF pointer into an owned [`El`].
fn retain(ptr: CFTypeRef) -> Option<El> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is a live CF object borrowed from a container we hold; the
    // retain gives us our own reference, released by `Owned::drop`.
    unsafe {
        CFRetain(ptr);
        Owned::from_create(ptr).map(El)
    }
}

/// pid of the app that gets the keys.
pub fn front_pid() -> Option<i32> {
    focused_application().map(|(_, pid)| pid)
}

/// Whether `pid` is GlideAct. Accessibility calls on our own process are not
/// sent to its main thread but run on the calling one, where AppKit's menus and
/// windows raise an exception that ends the app.
fn is_self(pid: i32) -> bool {
    pid == std::process::id() as i32
}

/// Whether one of our own windows has the keyboard.
pub fn own_window_in_front() -> bool {
    keyboard_application().is_some_and(|(_, pid)| is_self(pid))
}

/// The app that has the keyboard, GlideAct included.
fn keyboard_application() -> Option<(El, i32)> {
    // SAFETY: plain constructor, returns +1.
    let system = unsafe { Owned::from_create(AXUIElementCreateSystemWide()) }.map(El)?;
    // SAFETY: valid AX element.
    unsafe { AXUIElementSetMessagingTimeout(system.as_ptr(), MESSAGING_TIMEOUT_S) };
    let el = retain(copy_attr(&system, "AXFocusedApplication")?.as_CFTypeRef())?;
    let mut pid = 0;
    // SAFETY: `el` is an AXUIElement (value of AXFocusedApplication).
    let err = unsafe { AXUIElementGetPid(el.as_ptr(), &mut pid) };
    (err == kAXErrorSuccess && pid > 0).then_some((el, pid))
}

/// The app to look at and act on: the front one, or the one behind our windows.
fn focused_application() -> Option<(El, i32)> {
    if let Some(front) = keyboard_application().filter(|(_, pid)| !is_self(*pid)) {
        return Some(front);
    }
    // The system-wide query fails for some apps (seen with Discord). Ask the
    // window server first: NSWorkspace may be stale without a main run loop.
    let pid = app::front_window_pid()
        .or_else(app::frontmost_pid)
        .filter(|&pid| !is_self(pid))?;
    // SAFETY: constructor returning +1.
    let el = unsafe { Owned::from_create(AXUIElementCreateApplication(pid)) }.map(El)?;
    Some((el, pid))
}

/// Whether a browser-engine window is still an empty shell: the page itself
/// (`AXWebArea`) only appears once the engine has built its tree.
fn web_tree_pending(elements: &[UiElement]) -> bool {
    !elements
        .iter()
        .filter(|e| e.role == "webarea")
        .any(|page| elements.iter().any(|e| e.parent == Some(page.id)))
}

/// Browser engines only build their AX tree when asked to: Electron through
/// `AXManualAccessibility`, Gecko and the Chromium browsers through
/// `AXEnhancedUserInterface`. Returns when `pid` was first asked, or `None` for
/// an app that isn't a browser engine.
fn request_web_tree(app_el: &El, pid: i32, bundle_id: Option<&str>) -> Option<Instant> {
    static ASKED: OnceLock<Mutex<HashMap<i32, Option<Instant>>>> = OnceLock::new();
    let asked = ASKED.get_or_init(Default::default);
    let mut asked = asked.lock().unwrap_or_else(|e| e.into_inner());
    *asked.entry(pid).or_insert_with(|| {
        let is_web = set_true(app_el, "AXManualAccessibility") == kAXErrorSuccess || {
            // Not sent to other native apps: it changes how AppKit animates windows.
            let browser = bundle_id.is_some_and(is_chromium_browser) || app::is_gecko(pid);
            if browser {
                // Gecko returns an error here yet does build its tree.
                set_true(app_el, "AXEnhancedUserInterface");
            }
            browser
        };
        is_web.then(Instant::now)
    })
}

fn is_chromium_browser(bundle_id: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "com.google.Chrome",
        "org.chromium.Chromium",
        "com.brave.Browser",
        "com.microsoft.edgemac",
        "company.thebrowser.",
        "com.vivaldi.Vivaldi",
        "com.operasoftware.Opera",
    ];
    PREFIXES.iter().any(|p| bundle_id.starts_with(p))
}

fn set_true(el: &El, name: &'static str) -> AXError {
    let attr = CFString::from_static_string(name);
    // SAFETY: valid element, attribute and value.
    unsafe {
        AXUIElementSetAttributeValue(
            el.as_ptr(),
            attr.as_concrete_TypeRef(),
            CFBoolean::true_value().as_CFTypeRef(),
        )
    }
}

fn copy_attr(el: &El, name: &'static str) -> Option<CFType> {
    let attr = CFString::from_static_string(name);
    let mut value: CFTypeRef = std::ptr::null();
    // SAFETY: valid element and attribute; on success `value` is +1.
    let err = unsafe {
        AXUIElementCopyAttributeValue(el.as_ptr(), attr.as_concrete_TypeRef(), &mut value)
    };
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    // SAFETY: we own the returned reference.
    Some(unsafe { CFType::wrap_under_create_rule(value) })
}

/// Elements held by an array attribute such as `AXChildren`.
fn list_attr(el: &El, name: &'static str) -> Vec<El> {
    copy_attr(el, name)
        .and_then(|v| v.downcast::<CFArray>())
        .map(|a| a.get_all_values().into_iter().filter_map(retain).collect())
        .unwrap_or_default()
}

fn title(el: &El) -> Option<String> {
    non_empty(copy_attr(el, "AXTitle").and_then(|v| cf_to_string(&v)))
}

/// Top-level entries of the app's menu bar.
fn menu_bar(app_el: &El) -> Vec<El> {
    copy_attr(app_el, "AXMenuBar")
        .and_then(|v| retain(v.as_CFTypeRef()))
        .map(|bar| list_attr(&bar, "AXChildren"))
        .unwrap_or_default()
}

/// Items of the submenu an entry opens (empty for a plain command).
fn submenu(item: &El) -> Vec<El> {
    list_attr(item, "AXChildren")
        .iter()
        .flat_map(|menu| list_attr(menu, "AXChildren"))
        .collect()
}

fn perform(el: &El, action: &'static str) -> Result<()> {
    let name = CFString::from_static_string(action);
    // SAFETY: valid element and action name.
    let err = unsafe { AXUIElementPerformAction(el.as_ptr(), name.as_concrete_TypeRef()) };
    // "Cannot complete" = no answer in time, which is what a command that opens
    // a modal dialog gives: it did run.
    if err == kAXErrorSuccess || err == kAXErrorCannotComplete {
        Ok(())
    } else {
        Err(Error::Platform(format!("{action} failed (AX error {err})")))
    }
}

fn application(pid: i32) -> Result<El> {
    if is_self(pid) {
        return Err(Error::Platform("GlideAct does not act on itself".into()));
    }
    // SAFETY: constructor returning +1.
    let el = unsafe { Owned::from_create(AXUIElementCreateApplication(pid)) }
        .map(El)
        .ok_or_else(|| Error::Platform(format!("no accessibility element for pid {pid}")))?;
    // SAFETY: valid element.
    unsafe { AXUIElementSetMessagingTimeout(el.as_ptr(), MESSAGING_TIMEOUT_S) };
    Ok(el)
}

/// Run a menu bar command by its titles, without opening the menu.
pub fn select_menu(pid: i32, path: &[String]) -> Result<()> {
    let mut items = menu_bar(&application(pid)?);
    let mut entry = None;
    for wanted in path {
        let titles: Vec<String> = items.iter().map(|i| title(i).unwrap_or_default()).collect();
        let Some(i) = match_title(&titles, wanted) else {
            return Err(Error::Platform(format!(
                "no menu entry `{wanted}`; available: {}",
                describe_items(&items)
            )));
        };
        let item = items.swap_remove(i);
        items = submenu(&item);
        entry = Some(item);
    }
    let entry = entry.ok_or_else(|| Error::Platform("empty menu path".into()))?;
    if !items.is_empty() {
        return Err(Error::Platform(format!(
            "`{}` is a menu, pick one of its items: {}",
            path.join(" > "),
            describe_items(&items)
        )));
    }
    if copy_attr(&entry, "AXEnabled").and_then(|v| cf_to_bool(&v)) == Some(false) {
        return Err(Error::Platform(format!(
            "`{}` is disabled right now",
            path.join(" > ")
        )));
    }
    perform(&entry, "AXPress")
}

/// `Save ⌘S | Export… | Share ▸`, so the planner can pick an item or a shortcut.
fn describe_items(items: &[El]) -> String {
    items
        .iter()
        .filter_map(|i| {
            let mut s = title(i)?;
            if !list_attr(i, "AXChildren").is_empty() {
                s.push_str(" ▸");
            } else if let Some(key) =
                non_empty(copy_attr(i, "AXMenuItemCmdChar").and_then(|v| cf_to_string(&v)))
            {
                let mods = copy_attr(i, "AXMenuItemCmdModifiers")
                    .and_then(|v| v.downcast::<CFNumber>())
                    .and_then(|n| n.to_i64())
                    .unwrap_or(0);
                s.push_str(&format!(" {}{key}", menu_modifiers(mods)));
            }
            Some(s)
        })
        .take(60)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// `AXMenuItemCmdModifiers` as symbols. Command is implied unless bit 3 is set.
fn menu_modifiers(bits: i64) -> String {
    [(4, "⌃"), (2, "⌥"), (1, "⇧")]
        .iter()
        .filter(|(bit, _)| bits & bit != 0)
        .map(|(_, s)| *s)
        .chain((bits & 8 == 0).then_some("⌘"))
        .collect()
}

/// Bring the window called `wanted` to the front of its app.
pub fn focus_window(pid: i32, wanted: &str) -> Result<()> {
    let windows = list_attr(&application(pid)?, "AXWindows");
    let titles: Vec<String> = windows
        .iter()
        .map(|w| title(w).unwrap_or_default())
        .collect();
    let Some(i) = match_title(&titles, wanted) else {
        return Err(Error::Platform(format!(
            "no window `{wanted}`; available: {}",
            titles.join(" | ")
        )));
    };
    let window = &windows[i];
    if copy_attr(window, "AXMinimized").and_then(|v| cf_to_bool(&v)) == Some(true) {
        let attr = CFString::from_static_string("AXMinimized");
        // SAFETY: valid element, attribute and value.
        unsafe {
            AXUIElementSetAttributeValue(
                window.as_ptr(),
                attr.as_concrete_TypeRef(),
                CFBoolean::false_value().as_CFTypeRef(),
            )
        };
    }
    set_true(window, "AXMain");
    perform(window, "AXRaise")
}

/// The element that takes typed text, if the focus is in one.
fn text_focus(pid: i32) -> Option<El> {
    let el = copy_attr(&application(pid).ok()?, "AXFocusedUIElement")
        .and_then(|v| retain(v.as_CFTypeRef()))?;
    let role = string_attr(&el, "AXRole")?;
    matches!(
        role.as_str(),
        "AXTextArea" | "AXTextField" | "AXSearchField" | "AXComboBox"
    )
    .then_some(el)
}

pub fn has_text_focus(pid: i32) -> bool {
    text_focus(pid).is_some()
}

/// The text field that has the keyboard focus, passwords excluded.
fn focused_field(pid: i32) -> Option<El> {
    text_focus(pid)
        .filter(|el| string_attr(el, "AXSubrole").as_deref() != Some("AXSecureTextField"))
}

fn string_attr(el: &El, name: &'static str) -> Option<String> {
    copy_attr(el, name).and_then(|v| cf_to_string(&v))
}

fn frame(el: &El) -> Option<Rect> {
    let pos = copy_attr(el, "AXPosition").and_then(|v| ax_point(&v))?;
    let size = copy_attr(el, "AXSize").and_then(|v| ax_size(&v))?;
    Some(Rect {
        x: pos.x,
        y: pos.y,
        w: size.width,
        h: size.height,
    })
}

/// Whether `el` is part of a web page, where setting text through
/// accessibility is unreliable and bypasses the page's scripts.
fn in_web_page(el: &El) -> bool {
    let mut parent = copy_attr(el, "AXParent").and_then(|v| retain(v.as_CFTypeRef()));
    for _ in 0..60 {
        let Some(p) = parent else { return false };
        match string_attr(&p, "AXRole").as_deref() {
            Some("AXWebArea") => return true,
            Some("AXWindow" | "AXApplication") => return false,
            _ => parent = copy_attr(&p, "AXParent").and_then(|v| retain(v.as_CFTypeRef())),
        }
    }
    true
}

/// Put `text` at the caret of the field just clicked at `at`, in one go: exact
/// and immediate whatever its length, where typing takes time and goes through
/// autocorrection. False if this field does not take it; nothing was entered then.
pub fn insert_text(pid: i32, at: Point, text: &str) -> bool {
    // The click is still on its way: wait for the focus to get there.
    let give_up = Instant::now() + Duration::from_millis(150);
    let field = loop {
        std::thread::sleep(Duration::from_millis(15));
        let hit = focused_field(pid).filter(|f| {
            frame(f).is_some_and(|r| {
                (r.x..=r.x + r.w).contains(&at.x) && (r.y..=r.y + r.h).contains(&at.y)
            })
        });
        match hit {
            Some(f) => break f,
            None if Instant::now() > give_up => return false,
            None => {}
        }
    };
    // In a one-line field a newline means "submit", which only a key does.
    let multiline = string_attr(&field, "AXRole").as_deref() == Some("AXTextArea");
    if (!multiline && text.contains(['\n', '\r', '\t'])) || in_web_page(&field) {
        return false;
    }
    let attr = CFString::from_static_string("AXSelectedText");
    let value = CFString::new(text);
    // Without a readable content there is no telling whether the text went in,
    // and typing it again would double it.
    let before = string_attr(&field, "AXValue");
    // (An empty field may have no value, but still counts its characters.)
    if before.is_none() && copy_attr(&field, "AXNumberOfCharacters").is_none() {
        return false;
    }
    // SAFETY: valid element, attribute, out-pointer and value.
    unsafe {
        let mut settable = 0;
        let err = AXUIElementIsAttributeSettable(
            field.as_ptr(),
            attr.as_concrete_TypeRef(),
            &mut settable,
        );
        if err != kAXErrorSuccess || settable == 0 {
            return false;
        }
        AXUIElementSetMessagingTimeout(field.as_ptr(), 2.0);
        AXUIElementSetAttributeValue(
            field.as_ptr(),
            attr.as_concrete_TypeRef(),
            value.as_CFTypeRef(),
        );
    }
    // Some apps accept and do nothing: only the content tells.
    string_attr(&field, "AXValue") != before
}

/// What is wrong with a text that was typed, and could not be repaired.
pub enum Fault {
    Missing(String),
    Disordered,
}

/// Compare the focused field with the `text` just typed into it.
pub fn check_typed(pid: i32, text: &str) -> Option<Fault> {
    let mut fault = None;
    // Leave the app the time to take in the last events.
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(25));
        let field = focused_field(pid)?;
        let value = string_attr(&field, "AXValue")?;
        let missing = missing_chunk(text, &value);
        let disordered = missing.is_none() && out_of_order(text, &value);
        if missing.is_none() && !disordered {
            return None;
        }
        fault = Some((field, missing));
    }
    let (field, Some((chunk, at))) = fault? else {
        return Some(Fault::Disordered);
    };
    if !in_web_page(&field) {
        put_back(&field, &chunk, at);
    }
    let value = string_attr(&field, "AXValue")?;
    missing_chunk(text, &value).map(|(chunk, _)| Fault::Missing(chunk))
}

/// Follows a field as it fills up, to send the next part of a long text only
/// once the last one is in: apps fed faster than that drop or swap parts.
pub struct Echo {
    field: El,
    length: usize,
}

impl Echo {
    pub fn of_focus(pid: i32) -> Option<Self> {
        let field = focused_field(pid)?;
        let length = field_length(&field)?;
        Some(Self { field, length })
    }

    /// Wait for the field to change. False if it did not in time.
    pub fn wait(&mut self, patience: Duration) -> bool {
        let give_up = Instant::now() + patience;
        loop {
            match field_length(&self.field) {
                Some(n) if n != self.length => {
                    self.length = n;
                    return true;
                }
                Some(_) if Instant::now() < give_up => std::thread::sleep(Duration::from_millis(1)),
                _ => return false,
            }
        }
    }
}

fn field_length(field: &El) -> Option<usize> {
    if let Some(n) = string_attr(field, "AXNumberOfCharacters") {
        return n.parse().ok();
    }
    string_attr(field, "AXValue").map(|v| v.len())
}

/// Insert `chunk` at `at` (UTF-16 units) and leave the caret where it was in
/// the text.
fn put_back(field: &El, chunk: &str, at: usize) {
    let caret = copy_attr(field, "AXSelectedTextRange").and_then(|v| ax_range(&v));
    let len = chunk.encode_utf16().count() as isize;
    if !set_caret(field, at as isize) {
        return;
    }
    let attr = CFString::from_static_string("AXSelectedText");
    let value = CFString::new(chunk);
    // SAFETY: valid element, attribute and value.
    unsafe {
        AXUIElementSetAttributeValue(
            field.as_ptr(),
            attr.as_concrete_TypeRef(),
            value.as_CFTypeRef(),
        );
    }
    if let Some(caret) = caret {
        let shift = if caret.location >= at as isize {
            len
        } else {
            0
        };
        set_caret(field, caret.location + shift);
    }
}

fn ax_range(v: &CFType) -> Option<CFRange> {
    let mut r = CFRange {
        location: 0,
        length: 0,
    };
    // SAFETY: `v` is checked to be an AXValue holding a CFRange.
    let ok = is_ax_value(v)
        && unsafe {
            AXValueGetType(v.as_CFTypeRef()) == kAXValueTypeCFRange
                && AXValueGetValue(
                    v.as_CFTypeRef(),
                    kAXValueTypeCFRange,
                    (&mut r as *mut CFRange).cast(),
                ) != 0
        };
    ok.then_some(r)
}

fn set_caret(field: &El, location: isize) -> bool {
    let range = CFRange {
        location,
        length: 0,
    };
    let attr = CFString::from_static_string("AXSelectedTextRange");
    // SAFETY: `range` outlives the call that copies it; the value is +1.
    unsafe {
        let value = AXValueCreate(kAXValueTypeCFRange, (&range as *const CFRange).cast());
        if value.is_null() {
            return false;
        }
        let value = CFType::wrap_under_create_rule(value);
        AXUIElementSetAttributeValue(
            field.as_ptr(),
            attr.as_concrete_TypeRef(),
            value.as_CFTypeRef(),
        ) == kAXErrorSuccess
    }
}

/// Index of the title meant by `wanted`: the same title give or take case,
/// ellipsis and spaces, else the only one that contains it.
fn match_title(titles: &[String], wanted: &str) -> Option<usize> {
    let norm = |s: &str| {
        s.replace(['\u{a0}', '\u{202f}'], " ")
            .replace('’', "'")
            .trim()
            .trim_end_matches('…')
            .trim_end_matches("...")
            .trim()
            .to_lowercase()
    };
    let wanted = norm(wanted);
    if wanted.is_empty() {
        return None;
    }
    let titles: Vec<String> = titles.iter().map(|t| norm(t)).collect();
    titles.iter().position(|t| *t == wanted).or_else(|| {
        let mut hits = (0..titles.len()).filter(|&i| titles[i].contains(&wanted));
        hits.next().filter(|_| hits.next().is_none())
    })
}

fn is_ax_value(v: &CFType) -> bool {
    // SAFETY: type-id queries on a live CF object.
    unsafe { CFGetTypeID(v.as_CFTypeRef()) == AXValueGetTypeID() }
}

fn is_ax_error(v: &CFType) -> bool {
    // SAFETY: AXValueGetType only on AXValue instances.
    is_ax_value(v) && unsafe { AXValueGetType(v.as_CFTypeRef()) } == kAXValueTypeAXError
}

fn ax_point(v: &CFType) -> Option<CGPoint> {
    if !is_ax_value(v) {
        return None;
    }
    let mut p = CGPoint::default();
    // SAFETY: AXValue of type CGPoint writes exactly one CGPoint.
    let ok = unsafe {
        AXValueGetType(v.as_CFTypeRef()) == kAXValueTypeCGPoint
            && AXValueGetValue(
                v.as_CFTypeRef(),
                kAXValueTypeCGPoint,
                &mut p as *mut _ as *mut _,
            ) != 0
    };
    ok.then_some(p)
}

fn ax_size(v: &CFType) -> Option<CGSize> {
    if !is_ax_value(v) {
        return None;
    }
    let mut s = CGSize::default();
    // SAFETY: AXValue of type CGSize writes exactly one CGSize.
    let ok = unsafe {
        AXValueGetType(v.as_CFTypeRef()) == kAXValueTypeCGSize
            && AXValueGetValue(
                v.as_CFTypeRef(),
                kAXValueTypeCGSize,
                &mut s as *mut _ as *mut _,
            ) != 0
    };
    ok.then_some(s)
}

fn cf_to_string(v: &CFType) -> Option<String> {
    if let Some(s) = v.downcast::<CFString>() {
        return Some(s.to_string());
    }
    if let Some(b) = v.downcast::<CFBoolean>() {
        return Some(bool::from(b).to_string());
    }
    if let Some(n) = v.downcast::<CFNumber>() {
        if let Some(i) = n.to_i64() {
            return Some(i.to_string());
        }
        return n.to_f64().map(|f| {
            format!("{f:.3}")
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        });
    }
    None
}

fn cf_to_bool(v: &CFType) -> Option<bool> {
    if let Some(b) = v.downcast::<CFBoolean>() {
        return Some(b.into());
    }
    v.downcast::<CFNumber>()
        .and_then(|n| n.to_i64())
        .map(|i| i != 0)
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

struct Node {
    role: String,
    name: Option<String>,
    value: Option<String>,
    description: Option<String>,
    frame: Rect,
    enabled: bool,
    focused: bool,
    children: Vec<El>,
}

fn fetch(el: &El, attrs: &CFArray<CFString>, child_budget: usize) -> Option<Node> {
    let mut out: core_foundation::array::CFArrayRef = std::ptr::null();
    // SAFETY: valid element and attribute array; on success `out` is +1.
    let err = unsafe {
        AXUIElementCopyMultipleAttributeValues(
            el.as_ptr(),
            attrs.as_concrete_TypeRef(),
            0,
            &mut out,
        )
    };
    if err != kAXErrorSuccess || out.is_null() {
        return None;
    }
    // SAFETY: we own `out`.
    let values: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(out) };
    let get = |i: usize| -> Option<CFType> {
        let v: CFType = (*values.get(i as isize)?).clone();
        (!is_ax_error(&v)).then_some(v)
    };
    let s = |i: usize| non_empty(get(i).and_then(|v| cf_to_string(&v)));

    let ax_role = s(I_ROLE).unwrap_or_default();
    let subrole = s(I_SUBROLE);
    let role = normalize_role(&ax_role, subrole.as_deref());
    let title = s(I_TITLE);
    let desc = s(I_DESC);
    let help = s(I_HELP);
    let placeholder = s(I_PLACEHOLDER);
    let mut value = s(I_VALUE);

    // name: title, else AX description; description: help/placeholder/leftover desc.
    let (mut name, extra_desc) = match title {
        Some(t) => (Some(t), desc),
        None => (desc, None),
    };
    // Static text carries its content in AXValue: surface it as the name.
    if role == "text" && name.is_none() {
        name = value.take();
    }
    let description = help
        .or(placeholder)
        .or(extra_desc)
        .filter(|d| Some(d) != name.as_ref());

    let pos = get(I_POS).and_then(|v| ax_point(&v)).unwrap_or_default();
    let size = get(I_SIZE).and_then(|v| ax_size(&v)).unwrap_or_default();
    let enabled = get(I_ENABLED).and_then(|v| cf_to_bool(&v)).unwrap_or(true);
    let focused = get(I_FOCUSED).and_then(|v| cf_to_bool(&v)).unwrap_or(false);

    let children = get(I_CHILDREN)
        .and_then(|v| v.downcast::<CFArray>())
        .map(|arr| {
            arr.get_all_values()
                .into_iter()
                .take(child_budget.min(MAX_CHILDREN_PER_NODE))
                .filter_map(retain)
                .collect()
        })
        .unwrap_or_default();

    Some(Node {
        role,
        name,
        value,
        description,
        frame: Rect {
            x: pos.x,
            y: pos.y,
            w: size.width,
            h: size.height,
        },
        enabled,
        focused,
        children,
    })
}

struct Walked {
    elements: Vec<UiElement>,
    /// Address of the page, if there is one.
    url: Option<String>,
    /// Stopped before the end.
    cut: bool,
}

fn walk(root: &El, max_elements: usize, deadline: Instant, screens: &[Rect]) -> Walked {
    let names: Vec<CFString> = ATTRS
        .iter()
        .map(|a| CFString::from_static_string(a))
        .collect();
    let attrs = CFArray::from_CFTypes(&names);
    let mut out: Vec<UiElement> = Vec::with_capacity(max_elements.min(1024));
    // (element, parent id, depth)
    let mut stack: Vec<(El, Option<u32>, u16)> = Vec::new();
    stack.extend(retain(root.as_ptr()).map(|el| (el, None, 0)));
    // The first page found holds the others (frames).
    let (mut url, mut cut) = (None, false);
    while let Some((el, parent, depth)) = stack.pop() {
        if out.len() >= max_elements || Instant::now() >= deadline {
            cut = true;
            break;
        }
        let remaining = max_elements - out.len();
        let Some(node) = fetch(&el, &attrs, remaining) else {
            continue;
        };
        let has_size = !node.frame.is_empty();
        let on_screen = screens.is_empty() || screens.iter().any(|s| s.intersects(&node.frame));
        // Prune visible-size but off-screen subtrees (scrolled-away content,
        // hidden windows). Zero-size containers are kept: many report no frame
        // but have visible children. The root is always kept.
        if parent.is_some() && has_size && !on_screen {
            continue;
        }
        if node.role == "webarea" && url.is_none() {
            url = page_url(&el);
        }
        // Anonymous layout groups carry nothing the models can use, and web pages
        // nest them by the hundreds: give their children to the nearest kept
        // ancestor so they don't eat the element budget.
        let bare_group = parent.is_some()
            && node.role == "group"
            && !node.focused
            && node.name.is_none()
            && node.value.is_none()
            && node.description.is_none();
        let (child_parent, child_depth) = if bare_group {
            (parent, depth)
        } else {
            let id = out.len() as u32;
            out.push(UiElement {
                id,
                parent,
                depth,
                role: node.role,
                name: node.name,
                value: node.value,
                description: node.description,
                frame: node.frame,
                enabled: node.enabled,
                focused: node.focused,
            });
            (Some(id), depth.saturating_add(1))
        };
        // Reverse so the first child is visited first (pre-order ids).
        for child in node.children.into_iter().rev() {
            stack.push((child, child_parent, child_depth));
        }
    }
    Walked {
        elements: out,
        url,
        cut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_inspects_itself() {
        let own = std::process::id() as i32;
        assert!(application(own).is_err());
        assert!(select_menu(own, &["File".into()]).is_err());
        assert!(!has_text_focus(own));
        assert_ne!(front_pid(), Some(own));
    }

    #[test]
    fn chromium_browsers_are_recognised() {
        assert!(is_chromium_browser("com.google.Chrome.canary"));
        assert!(!is_chromium_browser("com.apple.Safari"));
    }

    #[test]
    fn titles_match_loosely_but_not_ambiguously() {
        let t: Vec<String> = ["Nouvel onglet", "Exporter…", "Exporter au format PDF…", ""]
            .map(String::from)
            .to_vec();
        assert_eq!(match_title(&t, "exporter"), Some(1));
        assert_eq!(match_title(&t, "Exporter..."), Some(1));
        assert_eq!(match_title(&t, "PDF"), Some(2));
        assert_eq!(match_title(&t, "export"), None, "two candidates");
        assert_eq!(match_title(&t, " "), None);
    }

    #[test]
    fn menu_shortcut_symbols() {
        assert_eq!(menu_modifiers(0), "⌘");
        assert_eq!(menu_modifiers(1 | 2), "⌥⇧⌘");
        assert_eq!(menu_modifiers(4 | 8), "⌃");
    }

    /// Inserts text in the focused field of an app, in the background.
    /// `GLIDE_TEST_PID=123 GLIDE_TEST_AT=100,200 cargo test -p glide-platform -- --ignored --nocapture live_insert`
    #[test]
    #[ignore = "acts on a running app"]
    fn live_insert_text() {
        let pid = std::env::var("GLIDE_TEST_PID").unwrap().parse().unwrap();
        let at = std::env::var("GLIDE_TEST_AT").unwrap();
        let (x, y) = at.split_once(',').unwrap();
        let at = Point {
            x: x.parse().unwrap(),
            y: y.parse().unwrap(),
        };
        let text = "le vif zéphyr « jubile » sur l'été 😀\nligne 2\t! ".repeat(25);
        let mut exact = 0;
        let t = Instant::now();
        for i in 1..=50 {
            assert!(insert_text(pid, at, &text), "refused at round {i}");
            let value = string_attr(&focused_field(pid).unwrap(), "AXValue").unwrap();
            exact += (value == text.repeat(i)) as u32;
        }
        println!(
            "{exact}/50 exact, {} characters each, {} ms per insertion",
            text.chars().count(),
            t.elapsed().as_millis() / 50
        );
        assert!(!insert_text(pid, Point { x: -5000.0, y: 0.0 }, &text));
        assert_eq!(exact, 50);
    }

    /// Puts back a chunk taken out of the focused field of an app.
    /// Same variables as `live_insert_text`, with an empty field.
    #[test]
    #[ignore = "acts on a running app"]
    fn live_put_back_lost_chunk() {
        let pid = std::env::var("GLIDE_TEST_PID").unwrap().parse().unwrap();
        let at = std::env::var("GLIDE_TEST_AT").unwrap();
        let (x, y) = at.split_once(',').unwrap();
        let at = Point {
            x: x.parse().unwrap(),
            y: y.parse().unwrap(),
        };
        let text = "Le vif zéphyr jubile sur les kumquats du clown gracieux. ".repeat(20);
        let chars: Vec<char> = text.chars().collect();
        let short: String = chars[..700].iter().chain(&chars[720..]).collect();
        assert!(insert_text(pid, at, &short));
        assert!(check_typed(pid, &text).is_none());
        let field = focused_field(pid).unwrap();
        assert_eq!(string_attr(&field, "AXValue").unwrap(), text);
        let caret = ax_range(&copy_attr(&field, "AXSelectedTextRange").unwrap()).unwrap();
        assert_eq!(caret.location as usize, text.encode_utf16().count());
    }

    /// Runs menu commands in an app you point it at; prints the outcome.
    /// `GLIDE_TEST_PID=123 GLIDE_TEST_MENUS='File;File>New' cargo test -p glide-platform -- --ignored --nocapture live_menu`
    #[test]
    #[ignore = "acts on a running app"]
    fn live_menu_commands() {
        let pid = std::env::var("GLIDE_TEST_PID").unwrap().parse().unwrap();
        for path in std::env::var("GLIDE_TEST_MENUS").unwrap().split(';') {
            let parts: Vec<String> = path.split('>').map(|s| s.trim().to_string()).collect();
            let windows = || list_attr(&application(pid).unwrap(), "AXWindows").len();
            let before = windows();
            let t = Instant::now();
            let r = select_menu(pid, &parts);
            let ms = t.elapsed().as_millis();
            std::thread::sleep(Duration::from_millis(500));
            println!("[{path}] {ms} ms, windows {before} -> {}: {r:?}", windows());
        }
    }

    /// Where a warm observation spends its time, per app (release build):
    /// `GLIDE_TEST_PIDS=672 cargo test --release -p glide-platform -- --ignored --nocapture live_profile`
    #[test]
    #[ignore = "needs a Mac session with Accessibility permission"]
    fn live_profile_by_pid() {
        let pids = std::env::var("GLIDE_TEST_PIDS").expect("GLIDE_TEST_PIDS");
        let screens = super::super::capture::display_bounds();
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        let median = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let focus: Vec<f64> = (0..10)
            .map(|_| {
                let t = Instant::now();
                focused_application();
                ms(t)
            })
            .collect();
        println!("focused_application: {:.1} ms", median(focus));
        for pid in pids.split(',').map(|p| p.trim().parse::<i32>().unwrap()) {
            let (mut info, mut total, mut count) = (vec![], vec![], 0);
            for _ in 0..15 {
                let t = Instant::now();
                app::running_app_info(pid, None);
                info.push(ms(t));
                // SAFETY: constructor returning +1.
                let el = unsafe { Owned::from_create(AXUIElementCreateApplication(pid)) }
                    .map(El)
                    .unwrap();
                let t = Instant::now();
                let s = snapshot_app(el, pid, true, 600, Duration::from_millis(1500), &screens);
                total.push(ms(t));
                count = s.elements.len();
            }
            println!(
                "pid {pid}: app info {:.1} ms, snapshot {:.1} ms, {count} elements",
                median(info),
                median(total)
            );
        }
    }

    /// Reads a running app without bringing it to the front. Prints counts only:
    /// `GLIDE_TEST_PIDS=672,703 cargo test -p glide-platform -- --ignored --nocapture live_tree`
    #[test]
    #[ignore = "needs a Mac session with Accessibility permission"]
    fn live_tree_by_pid() {
        let pids = std::env::var("GLIDE_TEST_PIDS").expect("GLIDE_TEST_PIDS");
        let screens = super::super::capture::display_bounds();
        for pid in pids.split(',').map(|p| p.trim().parse::<i32>().unwrap()) {
            for (label, max, budget_ms) in [("default", 600, 150), ("full", 20_000, 5_000)] {
                // SAFETY: constructor returning +1.
                let el = unsafe { Owned::from_create(AXUIElementCreateApplication(pid)) }
                    .map(El)
                    .unwrap();
                let t = Instant::now();
                let s = snapshot_app(
                    el,
                    pid,
                    true,
                    max,
                    Duration::from_millis(budget_ms),
                    &screens,
                );
                let e = &s.elements;
                println!(
                    "{:?} {label}: {} elements, {} named, {} interactive, {} text fields, {} bare groups, {} ms",
                    s.app.map(|a| a.name),
                    e.len(),
                    e.iter().filter(|e| e.name.is_some()).count(),
                    e.iter().filter(|e| e.is_interactive()).count(),
                    e.iter().filter(|e| e.role.contains("field") || e.role.contains("textarea")).count(),
                    e.iter().filter(|e| e.role == "group" && e.name.is_none() && e.value.is_none()).count(),
                    t.elapsed().as_millis()
                );
            }
        }
    }
}
