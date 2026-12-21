//! Current keyboard layout: which key produces which character.

use crate::keys::{flags, KeyStroke};
use core_foundation::base::TCFType;
use core_foundation::base::{CFRelease, CFTypeRef};
use core_foundation::data::{CFData, CFDataRef};
use core_foundation::string::CFStringRef;
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};
use std::collections::HashMap;
use std::ffi::{c_int, c_void};

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISGetInputSourceProperty(source: CFTypeRef, key: CFStringRef) -> CFTypeRef;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        keycode: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_key_state: *mut u32,
        max_length: usize,
        actual_length: *mut usize,
        string: *mut u16,
    ) -> i32;
}

extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_sync_f(
        queue: *const c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
    fn pthread_main_np() -> c_int;
}

/// Virtual keycodes of the main block; the keypad (0x41 and above) would
/// shadow its digits and operators.
const MAIN_KEYCODES: u16 = 0x33;
const ACTION_DOWN: u16 = 0;
const NO_DEAD_KEYS: u32 = 1;

/// Character → key map of the layout in use now. Takes well under a
/// millisecond, so it is rebuilt for every chord and follows layout switches.
pub fn current() -> HashMap<char, KeyStroke> {
    let mut map = HashMap::new();
    let Some(layout) = layout_data() else {
        return map;
    };
    // SAFETY: plain query.
    let keyboard = unsafe { LMGetKbdType() } as u32;
    // Fewest modifiers first: the first way to get a character wins. The second
    // value is the Carbon modifier state (shift = 2, option = 8).
    for (mods, carbon) in [
        (0, 0),
        (flags::SHIFT, 2),
        (flags::OPTION, 8),
        (flags::SHIFT | flags::OPTION, 10),
    ] {
        for code in 0..MAIN_KEYCODES {
            if let Some(c) = translate(&layout, keyboard, code, carbon) {
                map.entry(c).or_insert(KeyStroke { code, flags: mods });
            }
        }
    }
    map
}

fn translate(layout: &CFData, keyboard: u32, code: u16, carbon: u32) -> Option<char> {
    let mut buf = [0u16; 4];
    let (mut len, mut dead) = (0usize, 0u32);
    // SAFETY: `layout` is the UCKeyboardLayout blob; the buffer size is given.
    let err = unsafe {
        UCKeyTranslate(
            layout.bytes().as_ptr().cast(),
            code,
            ACTION_DOWN,
            carbon,
            keyboard,
            NO_DEAD_KEYS,
            &mut dead,
            buf.len(),
            &mut len,
            buf.as_mut_ptr(),
        )
    };
    if err != 0 {
        return None;
    }
    let s = String::from_utf16(buf.get(..len)?).ok()?;
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_control() && !c.is_whitespace() => Some(c),
        _ => None,
    }
}

/// `UCKeyboardLayout` data of the current input source.
///
/// The Text Input Source API asserts that it runs on the main thread once an
/// AppKit event loop is up (the desktop app), so hop there in that case. The
/// CLI has no event loop to hop to, and calls it directly.
fn layout_data() -> Option<CFData> {
    unsafe extern "C" fn read(out: *mut c_void) {
        let out = &mut *(out as *mut Option<CFData>);
        let source = TISCopyCurrentKeyboardLayoutInputSource();
        if source.is_null() {
            return;
        }
        let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
        if !data.is_null() {
            *out = Some(CFData::wrap_under_get_rule(data as CFDataRef));
        }
        CFRelease(source);
    }
    let mut out: Option<CFData> = None;
    let ctx = (&mut out as *mut Option<CFData>).cast::<c_void>();
    // SAFETY: `read` gets a pointer to `out`, which outlives both synchronous
    // calls; the main queue is drained because the event loop is running.
    unsafe {
        if pthread_main_np() == 0 && event_loop_running() {
            dispatch_sync_f(&raw const _dispatch_main_q, ctx, read);
        } else {
            read(ctx);
        }
    }
    out
}

/// Whether this process runs an AppKit event loop, without creating an
/// `NSApplication` when there is none.
fn event_loop_running() -> bool {
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSApp: *const AnyObject;
    }
    // SAFETY: `NSApp` is null until `sharedApplication` is first called;
    // `isRunning` is a BOOL property.
    unsafe {
        AnyClass::get(c"NSApplication").is_some()
            && NSApp.as_ref().is_some_and(|app| msg_send![app, isRunning])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_letter_is_reachable_on_the_current_layout() {
        let t = std::time::Instant::now();
        let map = current();
        println!("layout map: {} characters in {:?}", map.len(), t.elapsed());
        for c in "aqzw1,.[".chars() {
            println!("{c}: {:?}", map.get(&c));
        }
        assert!(!map.is_empty(), "no layout data");
        // Latin layouts only: the Mac running this may use another script.
        if map.contains_key(&'a') {
            for c in 'a'..='z' {
                assert!(map.contains_key(&c), "{c} not found");
            }
        }
    }
}
