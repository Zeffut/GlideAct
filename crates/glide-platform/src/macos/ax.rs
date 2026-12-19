//! Accessibility-tree capture of the frontmost application.
//!
//! Speed matters more than completeness: one `AXUIElementCopyMultipleAttributeValues`
//! IPC per node, a node budget, a time budget, a short messaging timeout and
//! pruning of off-screen subtrees.

use super::app;
use super::ffi::*;
use crate::roles::normalize_role;
use core_foundation::array::CFArray;
use core_foundation::base::{CFGetTypeID, CFRetain, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use glide_core::observation::{AppInfo, Rect, UiElement};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Per-call IPC timeout so a hung app cannot freeze the agent.
const MESSAGING_TIMEOUT_S: f32 = 0.25;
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

pub struct AxSnapshot {
    pub app: Option<AppInfo>,
    pub window_title: Option<String>,
    pub elements: Vec<UiElement>,
}

/// Capture the frontmost app and (if `tree`) its focused window's tree.
pub fn snapshot(tree: bool, max_elements: usize, budget: Duration, screens: &[Rect]) -> AxSnapshot {
    let deadline = Instant::now() + budget;
    let Some((app_el, pid)) = focused_application() else {
        return AxSnapshot {
            app: None,
            window_title: None,
            elements: Vec::new(),
        };
    };
    // SAFETY: valid AX element; failure is harmless.
    unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), MESSAGING_TIMEOUT_S) };
    enable_manual_accessibility(&app_el, pid);

    let ax_name = copy_attr(&app_el, "AXTitle").and_then(|v| cf_to_string(&v));
    let app = app::running_app_info(pid, ax_name);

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

    let elements = if tree && max_elements > 0 {
        let root = window_el.unwrap_or(app_el);
        walk(root, max_elements, deadline, screens)
    } else {
        Vec::new()
    };
    AxSnapshot {
        app: Some(app),
        window_title,
        elements,
    }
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

fn focused_application() -> Option<(El, i32)> {
    // SAFETY: plain constructor, returns +1.
    let system = unsafe { Owned::from_create(AXUIElementCreateSystemWide()) }.map(El)?;
    unsafe { AXUIElementSetMessagingTimeout(system.as_ptr(), MESSAGING_TIMEOUT_S) };
    if let Some(v) = copy_attr(&system, "AXFocusedApplication") {
        let el = retain(v.as_CFTypeRef())?;
        let mut pid = 0;
        // SAFETY: `el` is an AXUIElement (value of AXFocusedApplication).
        if unsafe { AXUIElementGetPid(el.as_ptr(), &mut pid) } == kAXErrorSuccess && pid > 0 {
            return Some((el, pid));
        }
    }
    // Fallback: NSWorkspace (may be stale without a running main run loop).
    let pid = app::frontmost_pid()?;
    // SAFETY: constructor returning +1.
    let el = unsafe { Owned::from_create(AXUIElementCreateApplication(pid)) }.map(El)?;
    Some((el, pid))
}

/// Chromium/Electron apps only build their AX tree when asked to.
fn enable_manual_accessibility(app_el: &El, pid: i32) {
    static DONE: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    let done = DONE.get_or_init(Default::default);
    let mut set = done.lock().unwrap_or_else(|e| e.into_inner());
    if set.insert(pid) {
        let attr = CFString::from_static_string("AXManualAccessibility");
        // SAFETY: valid element/attribute/value; errors (non-Chromium apps) are ignored.
        unsafe {
            AXUIElementSetAttributeValue(
                app_el.as_ptr(),
                attr.as_concrete_TypeRef(),
                CFBoolean::true_value().as_CFTypeRef(),
            )
        };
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

fn walk(root: El, max_elements: usize, deadline: Instant, screens: &[Rect]) -> Vec<UiElement> {
    let names: Vec<CFString> = ATTRS
        .iter()
        .map(|a| CFString::from_static_string(a))
        .collect();
    let attrs = CFArray::from_CFTypes(&names);
    let mut out: Vec<UiElement> = Vec::with_capacity(max_elements.min(1024));
    // (element, parent id, depth)
    let mut stack: Vec<(El, Option<u32>, u16)> = vec![(root, None, 0)];
    while let Some((el, parent, depth)) = stack.pop() {
        if out.len() >= max_elements || Instant::now() >= deadline {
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
        // Reverse so the first child is visited first (pre-order ids).
        for child in node.children.into_iter().rev() {
            stack.push((child, Some(id), depth.saturating_add(1)));
        }
    }
    out
}
