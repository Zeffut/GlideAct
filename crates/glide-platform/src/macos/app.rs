//! Running-application metadata through AppKit (`NSRunningApplication`,
//! `NSWorkspace`), via raw Objective-C messages.

use super::ffi::{
    kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
    CGSessionCopyCurrentDictionary, CGWindowListCopyWindowInfo,
};
use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use glide_core::observation::{AppInfo, Rect, WindowInfo};
use objc2::msg_send;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

extern "C" {
    /// libproc, part of libSystem.
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, size: u32) -> c_int;
}

/// App names with the spaces people type: macOS writes "Réglages Système" with
/// a no-break space.
fn plain_spaces(name: &str) -> String {
    name.replace(['\u{a0}', '\u{202f}'], " ")
}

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
            .map(|n| plain_spaces(&n))
            .unwrap_or_else(|| format!("pid {pid}")),
        bundle_id,
        pid,
    }
}

/// pid of the frontmost application.
///
/// AppKit reports pid -1 for some running apps (seen with Discord on macOS 27),
/// so the window list is the fallback.
pub fn frontmost_pid() -> Option<i32> {
    workspace_frontmost_pid().or_else(front_window_pid)
}

/// Names of the applications that have a window, frontmost first, including
/// hidden and minimised ones and those in other Spaces.
pub fn open_apps() -> Vec<String> {
    desktop().0
}

/// The applications that have a window (see `open_apps`) and their windows,
/// front to back.
pub fn desktop() -> (Vec<String>, Vec<WindowInfo>) {
    let mut regular: HashMap<i32, bool> = HashMap::new();
    let own_pid = std::process::id() as i32;
    // Only the list of what is on screen is in the order seen by the user.
    let mut windows =
        normal_windows(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements);
    let all = normal_windows(kCGWindowListExcludeDesktopElements);
    windows.extend(all.into_iter().filter(|w| !w.on_screen));
    windows.retain(|w| {
        w.pid != own_pid
            && *regular
                .entry(w.pid)
                .or_insert_with(|| is_regular_app(w.pid))
    });
    let mut seen = HashSet::new();
    let apps = windows
        .iter()
        .filter(|w| seen.insert(w.pid))
        .map(|w| w.app.clone())
        .collect();
    let mut in_front: Vec<Rect> = Vec::new();
    let windows = windows
        .into_iter()
        .filter_map(|w| {
            let visible = w.on_screen && !in_front.iter().any(|f| covers(f, &w.frame));
            if w.on_screen {
                in_front.push(w.frame);
            }
            // Apps keep many small or nameless windows of their own out of sight.
            let real = w.frame.w >= 100.0 && w.frame.h >= 60.0;
            (real && (visible || w.title.is_some())).then_some(WindowInfo {
                app: w.app,
                title: w.title,
                frame: w.frame,
                visible,
            })
        })
        .collect();
    (apps, windows)
}

fn covers(front: &Rect, back: &Rect) -> bool {
    front.x <= back.x
        && front.y <= back.y
        && front.x + front.w >= back.x + back.w
        && front.y + front.h >= back.y + back.h
}

/// Date, time and home folder, none of which a window tells reliably.
pub fn surroundings() -> Option<String> {
    let now = std::process::Command::new("/bin/date")
        .arg("+%A %-d %B %Y, %H:%M")
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let mut s = format!("Now: {}.", String::from_utf8_lossy(&now.stdout).trim());
    if let Ok(home) = std::env::var("HOME") {
        s.push_str(&format!(" Home folder: {home}"));
    }
    Some(s)
}

/// Open apps, the default browser, then everything installed.
pub fn app_names() -> Vec<String> {
    let mut names = open_apps();
    names.extend(default_browser());
    for dir in ["/Applications", "/System/Applications"] {
        let mut installed: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|f| Some(f.ok()?.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "app"))
            .filter_map(|p| Some(p.file_stem()?.to_string_lossy().into_owned()))
            .collect();
        installed.sort();
        names.extend(installed);
    }
    let mut seen = HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
    names
}

/// Bundle path of the running app called `name`.
pub fn running_bundle(name: &str) -> Option<String> {
    let wanted = plain_spaces(name.trim().trim_end_matches(".app")).to_lowercase();
    let (pid, _) = window_owners(kCGWindowListExcludeDesktopElements)
        .into_iter()
        .find(|(pid, n)| n.to_lowercase() == wanted && is_regular_app(*pid))?;
    executable_path(pid)?
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))?
        .to_str()
        .map(str::to_string)
}

/// Whether `pid` is an app with a Dock icon rather than a background helper.
/// Apps AppKit cannot look up by pid (Discord) are judged by their location.
fn is_regular_app(pid: i32) -> bool {
    autoreleasepool(|_| {
        let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
            return true;
        };
        // SAFETY: documented class method (nullable) and NSInteger property;
        // NSApplicationActivationPolicyRegular = 0.
        unsafe {
            let app: Option<Retained<AnyObject>> =
                msg_send![cls, runningApplicationWithProcessIdentifier: pid];
            match app {
                Some(a) => {
                    let policy: isize = msg_send![&*a, activationPolicy];
                    policy == 0
                }
                None => executable_path(pid).is_some_and(|p| is_main_executable(&p)),
            }
        }
    })
}

/// Path of the installed app the user calls `name`, in their language
/// ("Calendrier" is Calendar.app), found through the Spotlight index.
pub fn find_by_display_name(name: &str) -> Option<String> {
    // Quotes, backslashes and wildcards would change the meaning of the query.
    let name = name.trim().trim_end_matches(".app");
    if name.is_empty() || name.contains(['"', '\\', '*']) {
        return None;
    }
    let search = |pattern: &str| -> Vec<String> {
        let query = format!(
            "kMDItemContentType == \"com.apple.application-bundle\" && \
             (kMDItemDisplayName == \"{pattern}\"cd || kMDItemAlternateNames == \"{pattern}\"cd)"
        );
        std::process::Command::new("/usr/bin/mdfind")
            .arg(query)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|p| !p.contains(".app/")) // helpers inside another app
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let installed = |p: &String| p.starts_with("/Applications/") || p.starts_with("/System/");
    // Finder names may contain non-breaking spaces ("Réglages Système").
    let name = &name.replace(' ', "*");
    let exact = search(name);
    if let Some(p) = exact.iter().find(|p| installed(p)).or(exact.first()) {
        return Some(p.clone());
    }
    // "Réglages Système" for "Réglages": accept a longer name if only one fits.
    let mut close = search(&format!("{name}*")).into_iter().filter(installed);
    close.next().filter(|_| close.next().is_none())
}

/// pid owning the topmost normal window, from the window server. Always fresh,
/// unlike `NSWorkspace` in a process without a main run loop, but blind to an
/// active app that has no window.
pub fn front_window_pid() -> Option<i32> {
    let own_pid = std::process::id() as i32;
    window_owners(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements)
        .into_iter()
        .map(|(pid, _)| pid)
        .find(|&pid| pid != own_pid)
}

/// Whether the login window covers the screen, waiting for the password.
pub fn screen_is_locked() -> bool {
    // SAFETY: returns a +1 dictionary, or null outside a login session.
    let session: CFDictionary<CFString, CFType> = unsafe {
        let raw = CGSessionCopyCurrentDictionary();
        if raw.is_null() {
            return false;
        }
        CFDictionary::wrap_under_create_rule(raw)
    };
    // The key is only there while the screen is locked.
    session
        .find(CFString::from_static_string("CGSSessionScreenIsLocked"))
        .is_some_and(|v| {
            v.downcast::<CFBoolean>()
                .map(bool::from)
                .or_else(|| {
                    v.downcast::<CFNumber>()
                        .and_then(|n| n.to_i32())
                        .map(|n| n != 0)
                })
                .unwrap_or(false)
        })
}

struct Window {
    pid: i32,
    app: String,
    /// Needs the screen recording permission.
    title: Option<String>,
    frame: Rect,
    on_screen: bool,
    alpha: f64,
}

/// Layer of the windows menus are drawn in.
const MENU_LAYER: i32 = 101;

/// Menus of an app on the screen, those fading out included: until they are
/// gone, a click anywhere else only closes them.
pub fn menus(pid: i32) -> Vec<Rect> {
    popups(pid, |layer| layer == MENU_LAYER, 0.0)
}

/// What an app shows above its windows and its menus, such as the suggestions
/// of a browser under a field.
pub fn bubbles(pid: i32) -> Vec<Rect> {
    popups(pid, |layer| layer > MENU_LAYER, 0.9)
}

fn popups(pid: i32, layer: impl Fn(i32) -> bool, alpha: f64) -> Vec<Rect> {
    windows(kCGWindowListOptionOnScreenOnly, |_, l| layer(l))
        .into_iter()
        .filter(|w| w.pid == pid && w.alpha > alpha)
        .map(|w| w.frame)
        .collect()
}

/// pid and name of the owner of every normal window, front to back.
fn window_owners(options: u32) -> Vec<(i32, String)> {
    let windows = normal_windows(options).into_iter();
    windows.map(|w| (w.pid, w.app)).collect()
}

/// Processes whose windows ask the user to allow something, unlock or open a
/// downloaded app. The answer is theirs alone.
const SYSTEM_PROMPTS: [&str; 4] = [
    "UserNotificationCenter",
    "SecurityAgent",
    "coreautha",
    "CoreServicesUIAgent",
];

pub fn is_system_prompt(app: &str) -> bool {
    SYSTEM_PROMPTS.contains(&app)
}

/// Where the system is asking the user something on the screen.
pub fn system_prompts() -> Vec<Rect> {
    windows(kCGWindowListOptionOnScreenOnly, |app, _| {
        is_system_prompt(app)
    })
    .into_iter()
    .map(|w| w.frame)
    .collect()
}

/// Every normal window, front to back.
fn normal_windows(options: u32) -> Vec<Window> {
    // Layer 0 = normal windows; menus, the Dock and overlays sit above.
    windows(options, |_, layer| layer == 0)
}

/// The windows whose app and layer are wanted, front to back.
fn windows(options: u32, wanted: impl Fn(&str, i32) -> bool) -> Vec<Window> {
    // SAFETY: returns a +1 array of dictionaries (or null), front to back.
    let windows: CFArray<CFDictionary<CFString, CFType>> = unsafe {
        let raw = CGWindowListCopyWindowInfo(options, kCGNullWindowID);
        if raw.is_null() {
            return Vec::new();
        }
        CFArray::wrap_under_create_rule(raw)
    };
    let pid_key = CFString::from_static_string("kCGWindowOwnerPID");
    let name_key = CFString::from_static_string("kCGWindowOwnerName");
    let layer_key = CFString::from_static_string("kCGWindowLayer");
    let title_key = CFString::from_static_string("kCGWindowName");
    let bounds_key = CFString::from_static_string("kCGWindowBounds");
    let alpha_key = CFString::from_static_string("kCGWindowAlpha");
    // Only there for the windows on this Space that are not hidden.
    let on_screen_key = CFString::from_static_string("kCGWindowIsOnscreen");
    let sides = ["X", "Y", "Width", "Height"].map(CFString::from_static_string);
    let number = |w: &CFDictionary<CFString, CFType>, key: &CFString| {
        w.find(key)?.downcast::<CFNumber>()?.to_i32()
    };
    let frame = |w: &CFDictionary<CFString, CFType>| {
        let bounds = w.find(&bounds_key)?.downcast::<CFDictionary>()?;
        let side = |i: usize| {
            let v = *bounds.find(sides[i].as_CFTypeRef())?;
            // SAFETY: a value of the dictionary, retained by the wrapper.
            let v = unsafe { CFType::wrap_under_get_rule(v) };
            v.downcast::<CFNumber>()?.to_f64()
        };
        Some(Rect {
            x: side(0)?,
            y: side(1)?,
            w: side(2)?,
            h: side(3)?,
        })
    };
    windows
        .iter()
        .filter_map(|w| {
            let layer = number(&w, &layer_key)?;
            let name = w.find(&name_key)?.downcast::<CFString>()?.to_string();
            if !wanted(&name, layer) {
                return None;
            }
            let pid = number(&w, &pid_key).filter(|&pid| pid > 0)?;
            let title = w
                .find(&title_key)
                .and_then(|t| t.downcast::<CFString>())
                .map(|t| t.to_string().trim().to_string());
            Some(Window {
                pid,
                app: plain_spaces(&name),
                title: title.filter(|t| !t.is_empty()),
                frame: frame(&w).unwrap_or_default(),
                alpha: w
                    .find(&alpha_key)
                    .and_then(|v| v.downcast::<CFNumber>()?.to_f64())
                    .unwrap_or(1.0),
                on_screen: w
                    .find(&on_screen_key)
                    .and_then(|v| v.downcast::<CFBoolean>())
                    .is_some_and(bool::from),
            })
        })
        .collect()
}

static BROWSER: Mutex<Option<String>> = Mutex::new(None);

/// Name of the app that opens web links. The first lookup takes macOS about
/// 260 ms, so it is made ahead by `refresh_default_browser` and each call only
/// starts the next one.
pub fn default_browser() -> Option<String> {
    let known = BROWSER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if known.is_some() {
        refresh_default_browser();
        return known;
    }
    look_up_default_browser()
}

pub fn refresh_default_browser() {
    std::thread::spawn(|| {
        let found = look_up_default_browser();
        *BROWSER.lock().unwrap_or_else(|e| e.into_inner()) = found;
    });
}

fn look_up_default_browser() -> Option<String> {
    autoreleasepool(|_| {
        let ws_class = AnyClass::get(c"NSWorkspace")?;
        let url_class = AnyClass::get(c"NSURL")?;
        let https = CFString::from_static_string("https://example.com");
        // SAFETY: documented AppKit API, every result is nullable; CFString and
        // NSString are the same object.
        let path = unsafe {
            let string: *const AnyObject = https.as_concrete_TypeRef().cast();
            let url: Option<Retained<AnyObject>> = msg_send![url_class, URLWithString: string];
            let ws: Option<Retained<AnyObject>> = msg_send![ws_class, sharedWorkspace];
            let app: Option<Retained<AnyObject>> =
                msg_send![&*ws?, URLForApplicationToOpenURL: &*url?];
            let path: Option<Retained<AnyObject>> = msg_send![&*app?, path];
            ns_string(&*path?)?
        };
        let name = Path::new(&path).file_stem()?.to_str()?;
        Some(plain_spaces(name))
    })
}

fn workspace_frontmost_pid() -> Option<i32> {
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

fn executable_path(pid: i32) -> Option<PathBuf> {
    let mut buf = [0u8; 4096];
    // SAFETY: the buffer is writable for the length given.
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let path = buf.get(..usize::try_from(len).ok()?)?;
    (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
}

/// `…/X.app/Contents/MacOS/x`, not an extension nor a helper nested in an app.
fn is_main_executable(path: &Path) -> bool {
    let bundles = |ext: &str| {
        path.ancestors()
            .filter(|p| p.extension().is_some_and(|e| e == ext))
            .count()
    };
    bundles("app") == 1 && bundles("appex") == 0 && bundles("xpc") == 0
}

/// Whether `pid` is a Gecko browser (Firefox, Zen...): they ship the `XUL`
/// library next to their executable.
pub fn is_gecko(pid: i32) -> bool {
    executable_path(pid)
        .as_deref()
        .and_then(Path::parent)
        .is_some_and(|dir| dir.join("XUL").exists())
}

/// Whether `pid` is a browser built on Chromium, whatever its name: they all
/// ship Chromium's crash reporter inside their framework.
pub fn is_chromium(pid: i32) -> bool {
    executable_path(pid)
        .as_deref()
        .and_then(|exe| exe.parent()?.parent())
        .is_some_and(has_chromium)
}

fn has_chromium(contents: &Path) -> bool {
    std::fs::read_dir(contents.join("Frameworks")).is_ok_and(|dir| {
        dir.flatten().any(|f| {
            f.path()
                .join("Versions/Current/Helpers/chrome_crashpad_handler")
                .exists()
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chromium_browser_is_known_by_what_it_ships() {
        let contents = std::env::temp_dir().join(format!("glide-chromium-{}", std::process::id()));
        let helpers = contents.join("Frameworks/Some Framework.framework/Versions/Current/Helpers");
        std::fs::create_dir_all(&helpers).unwrap();
        assert!(!has_chromium(&contents));
        std::fs::write(helpers.join("chrome_crashpad_handler"), "").unwrap();
        assert!(has_chromium(&contents));
        std::fs::remove_dir_all(&contents).unwrap();
    }

    #[test]
    #[ignore = "depends on this Mac"]
    fn live_system_prompts() {
        for _ in 0..5 {
            let t = std::time::Instant::now();
            println!("{:?} in {} µs", system_prompts(), t.elapsed().as_micros());
        }
    }

    #[test]
    #[ignore = "depends on this Mac"]
    fn live_default_browser() {
        refresh_default_browser();
        std::thread::sleep(std::time::Duration::from_millis(600));
        let t = std::time::Instant::now();
        let found = default_browser();
        println!("{found:?} in {} µs", t.elapsed().as_micros());
        assert!(found.is_some() && t.elapsed().as_millis() < 5);
    }

    #[test]
    fn helpers_are_not_apps() {
        let main = |p: &str| is_main_executable(Path::new(p));
        assert!(main("/Applications/Discord.app/Contents/MacOS/Discord"));
        assert!(!main(
            "/Applications/Discord.app/Contents/Frameworks/Discord Helper.app/Contents/MacOS/Discord Helper"
        ));
        assert!(!main(
            "/System/Library/ExtensionKit/Extensions/W.appex/Contents/MacOS/W"
        ));
        assert!(!main("/usr/libexec/thing"));
    }

    #[test]
    #[ignore = "depends on the apps and language of this Mac"]
    fn live_app_lookup() {
        let t = std::time::Instant::now();
        println!("open apps: {:?} in {:?}", open_apps(), t.elapsed());
        println!("running Finder: {:?}", running_bundle("finder"));
        for name in std::env::var("GLIDE_TEST_APPS")
            .unwrap_or_default()
            .split(',')
        {
            let t = std::time::Instant::now();
            println!(
                "{name}: {:?} in {:?}",
                find_by_display_name(name),
                t.elapsed()
            );
        }
    }
}
