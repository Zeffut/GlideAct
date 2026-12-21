//! Detection of real human input (user takeover).
//!
//! A listen-only session event tap runs on its own thread with its own run
//! loop. Every event that is *not* ours — ours carry [`MARKER`] in
//! `kCGEventSourceUserData` and our pid in `kCGEventSourceUnixProcessID` —
//! raises a flag that the actuator reads (and clears).

use super::ffi::*;
use core_foundation::base::TCFType;
use core_foundation::mach_port::{CFMachPort, CFMachPortRef};
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

/// "GLID" — tag carried by every synthetic event we post.
pub const MARKER: i64 = 0x474C_4944;

static HUMAN_INPUT: AtomicBool = AtomicBool::new(false);
/// Events recognised as ours, to check that the marker survives the trip.
static OWN_EVENTS: AtomicU64 = AtomicU64::new(0);
static TAP_PORT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static OUR_PID: AtomicI64 = AtomicI64::new(0);
static INSTALLED: OnceLock<bool> = OnceLock::new();

const fn bit(t: u32) -> u64 {
    1u64 << t
}

const MASK: u64 = bit(kCGEventLeftMouseDown)
    | bit(kCGEventLeftMouseUp)
    | bit(kCGEventRightMouseDown)
    | bit(kCGEventRightMouseUp)
    | bit(kCGEventMouseMoved)
    | bit(kCGEventLeftMouseDragged)
    | bit(kCGEventRightMouseDragged)
    | bit(kCGEventKeyDown)
    | bit(kCGEventFlagsChanged)
    | bit(kCGEventScrollWheel)
    | bit(kCGEventOtherMouseDown)
    | bit(kCGEventOtherMouseUp)
    | bit(kCGEventOtherMouseDragged);

unsafe extern "C" fn on_event(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    if event_type == kCGEventTapDisabledByTimeout || event_type == kCGEventTapDisabledByUserInput {
        let port = TAP_PORT.load(Ordering::Acquire);
        if !port.is_null() {
            // SAFETY: the port lives for the whole process (the tap thread never exits).
            CGEventTapEnable(port as CFMachPortRef, true);
        }
        return event;
    }
    if event.is_null() {
        return event;
    }
    // SAFETY: `event` is the live event handed to the callback.
    let user_data = CGEventGetIntegerValueField(event, kCGEventSourceUserData);
    let source_pid = CGEventGetIntegerValueField(event, kCGEventSourceUnixProcessID);
    if user_data != MARKER && source_pid != OUR_PID.load(Ordering::Relaxed) {
        HUMAN_INPUT.store(true, Ordering::Release);
    } else {
        OWN_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
    event
}

/// Install the tap once. Returns false when it cannot be created (missing
/// Accessibility / Input Monitoring permission); callers then fall back to
/// cursor-position comparison.
pub fn ensure_installed() -> bool {
    *INSTALLED.get_or_init(|| {
        OUR_PID.store(std::process::id() as i64, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let spawned = std::thread::Builder::new()
            .name("glide-takeover-tap".into())
            .spawn(move || {
                // SAFETY: standard event-tap setup; the port, source and run loop
                // stay alive for the lifetime of this thread (the process).
                unsafe {
                    let raw = CGEventTapCreate(
                        kCGSessionEventTap,
                        kCGHeadInsertEventTap,
                        kCGEventTapOptionListenOnly,
                        MASK,
                        on_event,
                        std::ptr::null_mut(),
                    );
                    if raw.is_null() {
                        let _ = tx.send(false);
                        return;
                    }
                    let port = CFMachPort::wrap_under_create_rule(raw);
                    let Ok(source) = port.create_runloop_source(0) else {
                        let _ = tx.send(false);
                        return;
                    };
                    TAP_PORT.store(raw as *mut c_void, Ordering::Release);
                    CFRunLoop::get_current().add_source(&source, kCFRunLoopCommonModes);
                    CGEventTapEnable(raw, true);
                    let _ = tx.send(true);
                    CFRunLoop::run_current();
                    // Keep the CF objects alive while the run loop runs.
                    drop((source, port));
                }
            });
        if spawned.is_err() {
            return false;
        }
        let ok = rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false);
        if !ok {
            tracing::warn!("takeover event tap unavailable; falling back to cursor tracking");
        }
        ok
    })
}

/// Whether real input is waiting to be noticed (does not clear the flag).
pub fn human_input_pending() -> bool {
    HUMAN_INPUT.load(Ordering::Acquire)
}

/// Whether real input arrived since the last call (clears the flag).
pub fn take_human_input() -> bool {
    HUMAN_INPUT.swap(false, Ordering::AcqRel)
}

#[cfg(test)]
pub fn own_events() -> u64 {
    OWN_EVENTS.load(Ordering::Relaxed)
}
