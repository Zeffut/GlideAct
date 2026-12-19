//! Running-application metadata through AppKit (`NSRunningApplication`,
//! `NSWorkspace`), via raw Objective-C messages.

use glide_core::observation::AppInfo;
use objc2::msg_send;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use std::ffi::{c_char, CStr};

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

/// Copy an `NSString` into a Rust `String`.
///
/// # Safety
/// `s` must be an `NSString` instance.
unsafe fn ns_string(s: &AnyObject) -> Option<String> {
    let p: *const c_char = msg_send![s, UTF8String];
    (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
}

/// Name and bundle id of process `pid`. `fallback_name` (the AX title of the
/// app element) is used when AppKit has no localized name.
pub fn running_app_info(pid: i32, fallback_name: Option<String>) -> AppInfo {
    let (name, bundle_id) = autoreleasepool(|_| {
        let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
            return (None, None);
        };
        // SAFETY: documented class method returning an autoreleased instance or nil.
        let app: Option<Retained<AnyObject>> =
            unsafe { msg_send![cls, runningApplicationWithProcessIdentifier: pid] };
        let Some(app) = app else { return (None, None) };
        // SAFETY: both properties are `NSString *` (nullable).
        unsafe {
            let name: Option<Retained<AnyObject>> = msg_send![&*app, localizedName];
            let bid: Option<Retained<AnyObject>> = msg_send![&*app, bundleIdentifier];
            (
                name.and_then(|n| ns_string(&n)),
                bid.and_then(|b| ns_string(&b)),
            )
        }
    });
    AppInfo {
        name: name
            .or(fallback_name)
            .unwrap_or_else(|| format!("pid {pid}")),
        bundle_id,
        pid,
    }
}

/// pid of `NSWorkspace.frontmostApplication`.
pub fn frontmost_pid() -> Option<i32> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"NSWorkspace")?;
        // SAFETY: documented AppKit API; `frontmostApplication` is nullable.
        unsafe {
            let ws: Option<Retained<AnyObject>> = msg_send![cls, sharedWorkspace];
            let app: Option<Retained<AnyObject>> = msg_send![&*ws?, frontmostApplication];
            let pid: i32 = msg_send![&*app?, processIdentifier];
            (pid > 0).then_some(pid)
        }
    })
}

/// Bring the application `pid` to the front (gives it keyboard focus).
/// Used by the desktop app to hand focus back to the user's app after the
/// overlay took it for typing.
pub fn activate(pid: i32) -> bool {
    autoreleasepool(|_| {
        let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
            return false;
        };
        // SAFETY: documented class method returning an autoreleased instance or nil.
        let app: Option<Retained<AnyObject>> =
            unsafe { msg_send![cls, runningApplicationWithProcessIdentifier: pid] };
        let Some(app) = app else { return false };
        // NSApplicationActivateIgnoringOtherApps = 1 << 1. Deprecated (no-op
        // flag) on macOS 14+, where plain activation from the active app works.
        // SAFETY: `activateWithOptions:` takes an NSUInteger and returns BOOL.
        unsafe { msg_send![&*app, activateWithOptions: 2usize] }
    })
}
