//! Synthetic mouse/keyboard input with CGEvents.

use super::capture::cursor_position;
use super::ffi::*;
use super::tap;
use super::{app, ax, layout};
use crate::keys::{
    chunk_text, implicit_flags, parse_chord, Chord, TextPiece, KEY_ESCAPE, KEY_RETURN,
    MAX_UNITS_PER_EVENT,
};
use crate::pace::{interpolate, pace, scroll_events, Pace};
use async_trait::async_trait;
use glide_core::action::{Action, MouseButton, Target};
use glide_core::observation::{ElementId, Observation, Point, Rect};
use glide_core::platform::{ActionSpeed, Actuator};
use glide_core::{Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// A text field that has to get the keyboard: its app, capture and id.
type Field = (i32, u64, u32);

fn field_of(target: &Target, obs: &Observation) -> Option<Field> {
    let Target::Element { element } = target else {
        return None;
    };
    let e = obs.element(*element)?;
    // Other steppers never take the keyboard.
    let of_a_date = || {
        let parent = e.parent.and_then(|p| obs.element(p));
        parent.is_some_and(|p| p.role == "datefield")
    };
    let typed_in = match e.role.as_str() {
        "textfield" | "textarea" | "searchfield" | "combobox" => true,
        "stepper" => of_a_date(),
        _ => false,
    };
    typed_in.then_some((obs.app.as_ref()?.pid, obs.serial, *element))
}

/// A date is typed from its first part on: a click in the middle would leave
/// the first ones empty.
fn first_part(target: Target, obs: &Observation) -> Target {
    let Target::Element { element } = target else {
        return target;
    };
    if obs.element(element).is_none_or(|e| e.role != "datefield") {
        return target;
    }
    let part =
        |e: &&glide_core::observation::UiElement| e.role == "stepper" && e.parent == Some(element);
    let first = obs.elements.iter().find(part);
    first.map_or(target, |e| Target::Element { element: e.id })
}

/// Menus that stay whatever is done, not to be waited for again.
static STUCK: Mutex<Vec<(i32, Rect)>> = Mutex::new(Vec::new());

/// What pops up over an app takes the click meant for something else: a menu
/// that has not finished closing, anywhere; what a browser suggests under a
/// field, when it covers the target.
fn clear_the_way(poster: &mut Poster, pid: i32, at: Point, open: bool) -> Result<()> {
    let stuck = |m: &Rect| {
        let known = STUCK.lock().unwrap_or_else(|e| e.into_inner());
        known.contains(&(pid, *m))
    };
    let start = Instant::now();
    let mut open = open;
    loop {
        let menus: Vec<Rect> = app::menus(pid).into_iter().filter(|m| !stuck(m)).collect();
        if menus.is_empty() {
            break;
        }
        // Seen open and not closing: it would take the click, and the text.
        if open && start.elapsed() > Duration::from_millis(250) {
            open = false;
            poster.tap_key(KEY_ESCAPE, 0)?;
        }
        if start.elapsed() > Duration::from_millis(600) {
            let mut known = STUCK.lock().unwrap_or_else(|e| e.into_inner());
            known.extend(menus.into_iter().map(|m| (pid, m)));
            break;
        }
        sleep(Duration::from_millis(12));
    }
    let covers = || app::bubbles(pid).into_iter().find(|b| b.contains(at));
    let (Some(bubble), Some(field)) = (covers(), ax::text_focus_frame(pid)) else {
        return Ok(());
    };
    // Escape closes the suggestions of the field being typed in, but would
    // close a dialog under anything else.
    if bubble.x < field.x + field.w && field.x < bubble.x + bubble.w {
        poster.tap_key(KEY_ESCAPE, 0)?;
        let start = Instant::now();
        while covers().is_some() && start.elapsed() < Duration::from_millis(300) {
            sleep(Duration::from_millis(12));
        }
    }
    Ok(())
}

fn confirm_focus(field: Option<Field>) -> Result<()> {
    match field {
        Some((pid, serial, id)) if !ax::confirm_focus(pid, serial, id) => Err(Error::Platform(
            "another field still has the keyboard, something may cover this one: look before typing"
                .into(),
        )),
        _ => Ok(()),
    }
}

/// An action with every target resolved to a screen point, ready to run on a
/// blocking thread.
enum Op {
    Click {
        at: Point,
        button: MouseButton,
        count: u8,
        with: Option<Chord>,
        field: Option<Field>,
    },
    Type {
        pid: Option<i32>,
        focus: Option<Point>,
        field: Option<Field>,
        text: String,
        submit: bool,
        /// A field of one line, given by name: the text takes the place of what
        /// it holds.
        replace: bool,
        /// The app has buttons and no field: it reads the keys (Calculator).
        keypad: bool,
    },
    Keys(Chord),
    Scroll {
        at: Option<Point>,
        dx: f64,
        dy: f64,
    },
    Drag {
        from: Point,
        to: Point,
    },
}

impl Op {
    /// Where the pointer is going to press or scroll.
    fn points(&self) -> Vec<Point> {
        match self {
            Op::Click { at, .. } => vec![*at],
            Op::Type { focus, .. } => focus.iter().copied().collect(),
            Op::Scroll { at, .. } => at.iter().copied().collect(),
            Op::Drag { from, to } => vec![*from, *to],
            Op::Keys(_) => vec![],
        }
    }
}

type StepAside = Box<dyn Fn(&[Point]) -> bool + Send + Sync>;
static STEP_ASIDE: OnceLock<StepAside> = OnceLock::new();

pub fn on_step_aside(f: StepAside) {
    let _ = STEP_ASIDE.set(f);
}

/// Keeps our own floating window out of the pointer's way until dropped.
struct Aside;

impl Aside {
    fn step(points: &[Point]) -> Option<Self> {
        let moved = !points.is_empty() && STEP_ASIDE.get().is_some_and(|f| f(points));
        moved.then(|| {
            // The window server applies it a moment later.
            sleep(Duration::from_millis(30));
            Aside
        })
    }
}

impl Drop for Aside {
    fn drop(&mut self) {
        // The last event has to reach the app underneath first.
        sleep(Duration::from_millis(30));
        if let Some(f) = STEP_ASIDE.get() {
            f(&[]);
        }
    }
}

pub struct MacActuator {
    /// Where we last left the pointer (fallback takeover detection).
    last_pointer: Mutex<Option<Point>>,
}

impl MacActuator {
    pub fn new() -> Self {
        Self {
            last_pointer: Mutex::new(None),
        }
    }
}

/// Least pause after each press and release that carries text. TextEdit still
/// loses a 20-character chunk now and then (1 text of 1140 characters in 25),
/// at the same place each time, so long texts are inserted or checked instead.
const TEXT_GAP: Duration = Duration::from_millis(4);

/// Longest text typed one character at a time, at about 8 ms each.
const MAX_KEYED_CHARS: usize = 60;

/// Longest wait for a part of a long text to show up in its field.
const ECHO_PATIENCE: Duration = Duration::from_millis(80);

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Event source + pacing for one action. Created per action: CGEventSource is
/// cheap and this keeps the actuator `Send + Sync` without shared raw pointers.
struct Poster {
    /// Set when the action must stop: the task was cancelled.
    cancelled: Arc<AtomicBool>,
    source: Owned,
    pace: Pace,
    last: Option<Point>,
    /// Modifiers held down during a click.
    held: u64,
}

impl Poster {
    fn new(speed: ActionSpeed, cancelled: Arc<AtomicBool>) -> Result<Self> {
        // SAFETY: returns a +1 source or null.
        let source =
            unsafe { Owned::from_create(CGEventSourceCreate(kCGEventSourceStatePrivate) as _) }
                .ok_or_else(|| Error::Platform("CGEventSourceCreate failed".into()))?;
        // SAFETY: valid source.
        unsafe {
            CGEventSourceSetUserData(source.as_mut_ptr(), tap::MARKER);
            // Don't suppress the user's real input after our events.
            CGEventSourceSetLocalEventsSuppressionInterval(source.as_mut_ptr(), 0.0);
        }
        Ok(Self {
            cancelled,
            source,
            pace: pace(speed),
            last: None,
            held: 0,
        })
    }

    /// Checked between the steps of long actions, only where no key or button
    /// is held down.
    fn check_stop(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if tap::human_input_pending() {
            return Err(Error::Platform(
                "interrupted: the user took control, only part of this was done".into(),
            ));
        }
        Ok(())
    }

    /// Tag and post an owned event.
    fn post(&self, event: CGEventRef) -> Result<()> {
        // SAFETY: `event` is +1 from a CGEventCreate* call; Owned releases it.
        let ev = unsafe { Owned::from_create(event as _) }
            .ok_or_else(|| Error::Platform("CGEvent creation failed".into()))?;
        unsafe {
            CGEventSetIntegerValueField(ev.as_mut_ptr(), kCGEventSourceUserData, tap::MARKER);
            CGEventPost(kCGHIDEventTap, ev.as_mut_ptr());
        }
        Ok(())
    }

    fn mouse(&mut self, kind: u32, at: Point, button: u32, click_state: i64) -> Result<()> {
        // SAFETY: valid source; returns +1 or null (checked in post).
        let ev = unsafe {
            CGEventCreateMouseEvent(
                self.source.as_mut_ptr(),
                kind,
                CGPoint { x: at.x, y: at.y },
                button,
            )
        };
        if self.held != 0 && !ev.is_null() {
            // SAFETY: valid event.
            unsafe { CGEventSetFlags(ev, self.held) };
        }
        if click_state > 0 && !ev.is_null() {
            unsafe { CGEventSetIntegerValueField(ev, kCGMouseEventClickState, click_state) };
        }
        self.post(ev)?;
        self.last = Some(at);
        Ok(())
    }

    fn move_to(&mut self, to: Point) -> Result<()> {
        let from = self.last.or_else(cursor_position).unwrap_or(to);
        let steps = self.pace.move_steps;
        for p in interpolate(from, to, steps) {
            self.mouse(kCGEventMouseMoved, p, kCGMouseButtonLeft, 0)?;
            if steps > 1 {
                sleep(self.pace.move_step_delay);
            }
        }
        sleep(self.pace.hover);
        Ok(())
    }

    fn click(&mut self, at: Point, button: MouseButton, count: u8) -> Result<()> {
        let (down, up, btn) = match button {
            MouseButton::Left => (
                kCGEventLeftMouseDown,
                kCGEventLeftMouseUp,
                kCGMouseButtonLeft,
            ),
            MouseButton::Right => (
                kCGEventRightMouseDown,
                kCGEventRightMouseUp,
                kCGMouseButtonRight,
            ),
            MouseButton::Middle => (
                kCGEventOtherMouseDown,
                kCGEventOtherMouseUp,
                kCGMouseButtonCenter,
            ),
        };
        self.move_to(at)?;
        for n in 1..=count.clamp(1, 3) as i64 {
            self.mouse(down, at, btn, n)?;
            sleep(self.pace.gap);
            self.mouse(up, at, btn, n)?;
            sleep(self.pace.gap);
        }
        Ok(())
    }

    fn key(&mut self, keycode: u16, down: bool, flags: u64) -> Result<()> {
        // SAFETY: valid source; returns +1 or null (checked in post).
        let ev = unsafe { CGEventCreateKeyboardEvent(self.source.as_mut_ptr(), keycode, down) };
        if !ev.is_null() {
            unsafe { CGEventSetFlags(ev, flags | implicit_flags(keycode)) };
        }
        self.post(ev)
    }

    fn tap_key(&mut self, keycode: u16, flags: u64) -> Result<()> {
        self.key(keycode, true, flags)?;
        sleep(self.pace.gap);
        self.key(keycode, false, flags)?;
        sleep(self.pace.gap);
        Ok(())
    }

    fn chord(&mut self, chord: &Chord) -> Result<()> {
        // Resolve every key before pressing anything, so that a failure cannot
        // leave a modifier held down.
        let layout = if chord.keys.iter().any(|k| k.ch.is_some()) {
            layout::current()
        } else {
            Default::default()
        };
        let strokes = chord
            .keys
            .iter()
            .map(|k| {
                k.resolve(chord.flags(), |c| layout.get(&c).copied())
                    .ok_or_else(|| {
                        Error::Platform(format!(
                            "the current keyboard layout has no key for `{}`",
                            k.ch.unwrap_or('?')
                        ))
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut flags = 0;
        for m in &chord.modifiers {
            flags |= m.flag;
            self.key(m.keycode, true, flags)?;
            sleep(self.pace.gap);
        }
        for s in strokes {
            self.tap_key(s.code, flags | s.flags)?;
        }
        for m in chord.modifiers.iter().rev() {
            flags &= !m.flag;
            self.key(m.keycode, false, flags)?;
            sleep(self.pace.gap);
        }
        Ok(())
    }

    fn unicode(&mut self, units: &[u16]) -> Result<()> {
        for down in [true, false] {
            // SAFETY: valid source; the unicode buffer outlives the call.
            let ev = unsafe { CGEventCreateKeyboardEvent(self.source.as_mut_ptr(), 0, down) };
            if !ev.is_null() {
                unsafe {
                    CGEventSetFlags(ev, 0);
                    CGEventKeyboardSetUnicodeString(ev, units.len(), units.as_ptr());
                }
            }
            self.post(ev)?;
            sleep(self.pace.gap.max(TEXT_GAP));
        }
        Ok(())
    }

    /// Typing has nowhere to go while a window is being created (a first cmd+N
    /// takes TextEdit 700 ms): wait for a field to have the focus. Some apps
    /// never tell; they are only waited for once.
    fn wait_for_text_focus(&self, keypad: bool) -> Result<()> {
        static SILENT: Mutex<Option<i32>> = Mutex::new(None);
        let Some(pid) = ax::front_pid() else {
            return Ok(());
        };
        let silent = || SILENT.lock().unwrap_or_else(|e| e.into_inner());
        let patience = if keypad || *silent() == Some(pid) {
            100
        } else {
            1000
        };
        let give_up = Instant::now() + Duration::from_millis(patience);
        while !ax::has_text_focus(pid) {
            self.check_stop()?;
            if Instant::now() > give_up {
                *silent() = Some(pid);
                return Ok(());
            }
            sleep(Duration::from_millis(15));
        }
        *silent() = None;
        Ok(())
    }

    /// `pid`: the app to follow as the text goes in, for long texts.
    fn type_text(&mut self, text: &str, pid: Option<i32>) -> Result<()> {
        let mut echo = pid.and_then(ax::Echo::of_focus);
        let mut silences = 0;
        // Without a text field, an app may be reading keys: Calculator only
        // takes the first character of an event. Long texts are meant for a
        // field that does not tell, which takes them whole.
        let one_by_one = text.chars().count() <= MAX_KEYED_CHARS
            && ax::front_pid().is_some_and(|pid| !ax::has_text_focus(pid));
        for piece in chunk_text(text) {
            self.check_stop()?;
            match piece {
                TextPiece::Unicode(units) if one_by_one => {
                    for c in char::decode_utf16(units).flatten() {
                        self.check_stop()?;
                        self.unicode(c.encode_utf16(&mut [0; 2]))?;
                    }
                }
                TextPiece::Unicode(units) => self.unicode(&units)?,
                TextPiece::Key(k) => {
                    self.tap_key(k, 0)?;
                    if k != KEY_RETURN {
                        // Tab: the rest goes to the next field.
                        sleep(Duration::from_millis(20));
                        echo = pid.and_then(ax::Echo::of_focus);
                        continue;
                    }
                }
            }
            if let Some(e) = &mut echo {
                if !e.wait(ECHO_PATIENCE) {
                    silences += 1;
                    if silences > 2 {
                        // This field does not tell: carry on with pauses only.
                        echo = None;
                    }
                }
            }
        }
        Ok(())
    }

    fn scroll(&mut self, at: Option<Point>, dx: f64, dy: f64) -> Result<()> {
        if let Some(p) = at {
            self.move_to(p)?;
        }
        for (vertical, horizontal) in scroll_events(dx, dy) {
            self.check_stop()?;
            // SAFETY: valid source; non-variadic scroll constructor (macOS 10.13+).
            let ev = unsafe {
                CGEventCreateScrollWheelEvent2(
                    self.source.as_mut_ptr(),
                    kCGScrollEventUnitPixel,
                    2,
                    vertical,
                    horizontal,
                    0,
                )
            };
            self.post(ev)?;
            sleep(self.pace.gap.max(Duration::from_millis(4)));
        }
        Ok(())
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<()> {
        self.move_to(from)?;
        self.mouse(kCGEventLeftMouseDown, from, kCGMouseButtonLeft, 1)?;
        sleep(self.pace.drag_step_delay);
        for p in interpolate(from, to, self.pace.drag_steps) {
            self.mouse(kCGEventLeftMouseDragged, p, kCGMouseButtonLeft, 1)?;
            sleep(self.pace.drag_step_delay);
        }
        self.mouse(kCGEventLeftMouseUp, to, kCGMouseButtonLeft, 1)?;
        sleep(self.pace.gap);
        Ok(())
    }

    fn run(&mut self, op: Op) -> Result<()> {
        match op {
            Op::Click {
                at,
                button,
                count,
                with,
                field,
            } => {
                let held = with.map(|c| c.modifiers).unwrap_or_default();
                for m in &held {
                    self.held |= m.flag;
                    self.key(m.keycode, true, self.held)?;
                    sleep(self.pace.gap);
                }
                let clicked = self.click(at, button, count);
                // Let go of them even if the click was stopped.
                for m in held.iter().rev() {
                    self.held &= !m.flag;
                    self.key(m.keycode, false, self.held)?;
                }
                clicked?;
                confirm_focus(field)
            }
            Op::Type {
                pid,
                focus,
                field,
                text,
                submit,
                replace,
                keypad,
            } => {
                // One event carries a short text whole; longer ones can lose a part.
                let long = text.encode_utf16().count() > MAX_UNITS_PER_EVENT;
                let pid = pid.filter(|_| long);
                if let Some(p) = focus {
                    self.click(p, MouseButton::Left, 1)?;
                    sleep(self.pace.hover);
                    confirm_focus(field)?;
                    if replace {
                        self.wait_for_text_focus(false)?;
                        if ax::front_pid().is_some_and(ax::has_text_focus) {
                            self.chord(
                                &parse_chord(&["cmd".into(), "a".into()])
                                    .map_err(Error::Platform)?,
                            )?;
                        }
                    }
                } else {
                    self.wait_for_text_focus(keypad)?;
                }
                let inserted = match (pid, focus) {
                    (Some(pid), Some(at)) => {
                        self.check_stop()?;
                        ax::insert_text(pid, at, &text)
                    }
                    _ => false,
                };
                if !inserted {
                    self.type_text(&text, pid)?;
                    let what = match pid.and_then(|pid| ax::check_typed(pid, &text)) {
                        None => None,
                        Some(ax::Fault::Missing(lost)) => Some(format!("`{lost}` is missing from")),
                        Some(ax::Fault::Disordered) => Some("parts are out of order in".into()),
                    };
                    if let Some(what) = what {
                        return Err(Error::Platform(format!(
                            "the text was typed but {what} the field: fix it before going on"
                        )));
                    }
                }
                if submit {
                    self.tap_key(KEY_RETURN, 0)?;
                }
                Ok(())
            }
            Op::Keys(chord) => self.chord(&chord),
            Op::Scroll { at, dx, dy } => self.scroll(at, dx, dy),
            Op::Drag { from, to } => self.drag(from, to),
        }
    }
}

/// Run `open` with arguments and report a readable error.
fn open(args: Vec<String>) -> Result<()> {
    let out = std::process::Command::new("/usr/bin/open")
        .args(&args)
        .output()
        .map_err(|e| Error::Platform(format!("failed to run open: {e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(Error::Platform(if msg.is_empty() {
            format!("open {args:?} failed")
        } else {
            msg
        }))
    }
}

/// Open an app by name. `open -a` only knows bundle names ("System Settings"),
/// so fall back to the name the user sees ("Réglages Système").
fn open_app(name: String) -> Result<()> {
    // Already open: go to that copy, whichever one is installed elsewhere.
    if let Some(bundle) = app::running_bundle(&name) {
        return open(vec![bundle]);
    }
    open(vec!["-a".into(), name.clone()]).or_else(|e| match app::find_by_display_name(&name) {
        Some(path) => open(vec![path]),
        None => Err(e),
    })
}

/// If the user clicked one of our own windows, give the keyboard back to the
/// app being driven: keys would go to our window.
fn leave_keyboard_to(target: Option<i32>) -> Result<()> {
    if !ax::own_window_in_front() {
        return Ok(());
    }
    if let Some(pid) = target {
        app::activate(pid);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            sleep(Duration::from_millis(10));
            if !ax::own_window_in_front() {
                return Ok(());
            }
        }
    }
    Err(Error::Platform(
        "GlideAct's own window has the keyboard: open the app to use first".into(),
    ))
}

/// The other app that has the only window of this title.
fn other_app_with(obs: &Observation, title: &str) -> Option<String> {
    let wanted = title.trim().to_lowercase();
    let front = obs.app.as_ref().map(|a| a.name.as_str());
    let mut hits = obs.windows.iter().filter(|w| {
        let named = w.title.as_ref().map(|t| t.to_lowercase());
        !wanted.is_empty()
            && Some(w.app.as_str()) != front
            && named.is_some_and(|t| t.contains(&wanted))
    });
    let hit = hits.next()?;
    hits.next().is_none().then(|| hit.app.clone())
}

/// A field of one line that already holds something.
fn holds_a_line(target: &Target, obs: &Observation) -> bool {
    let Target::Element { element } = target else {
        return false;
    };
    obs.element(*element).is_some_and(|e| {
        matches!(e.role.as_str(), "textfield" | "searchfield" | "combobox")
            && e.value.as_ref().is_some_and(|v| !v.is_empty())
    })
}

/// Many buttons and nowhere to write.
fn is_keypad(obs: &Observation) -> bool {
    let count = |roles: &[&str]| {
        let of = |e: &&glide_core::observation::UiElement| roles.contains(&e.role.as_str());
        obs.elements.iter().filter(of).count()
    };
    count(&[
        "textfield",
        "textarea",
        "searchfield",
        "combobox",
        "webarea",
    ]) == 0
        && count(&["button"]) >= 10
}

fn front_pid(obs: &Observation) -> Result<i32> {
    obs.app
        .as_ref()
        .map(|a| a.pid)
        .ok_or_else(|| Error::Platform("no frontmost application".into()))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Platform(format!("input thread failed: {e}")))?
}

#[async_trait]
impl Actuator for MacActuator {
    async fn locate(&self, element: ElementId, obs: &Observation) -> Result<Option<Rect>> {
        let (serial, hidden) = (obs.serial, obs.is_beyond(element));
        let in_page = obs.is_in_page(element);
        if serial == 0 {
            return Ok(None);
        }
        let (found, covered, behind) = blocking(move || {
            let found = ax::find_again(serial, element, hidden, in_page);
            let covered = hidden && found.as_ref().is_some_and(|f| f.is_covered());
            let behind = found
                .as_ref()
                .filter(|_| in_page && !covered)
                .and_then(|f| f.behind());
            Ok((found, covered, behind))
        })
        .await?;
        if let Some(dialog) = behind {
            return Err(Error::Platform(format!(
                "it is behind the dialog \"{dialog}\": use the dialog, or close it first"
            )));
        }
        let Some(mut found) = found else {
            return Ok(None);
        };
        // Apps scroll no further than needed, which can leave it under a bar
        // that stays at the edge of the page: bring it to the middle.
        if covered {
            let at = found.frame.center();
            let (x, y) = (at.x, obs.screen.height / 2.0);
            let to_middle = Action::Scroll {
                target: Some(Target::Point { x, y }),
                dx: 0.0,
                dy: at.y - y,
            };
            self.perform(&to_middle, obs, ActionSpeed::Fast).await?;
            found = blocking(move || {
                found.settle();
                Ok(found)
            })
            .await?;
        }
        Ok(Some(found.frame))
    }

    async fn perform(&self, action: &Action, obs: &Observation, speed: ActionSpeed) -> Result<()> {
        // Keys would go to the password field of the login window.
        let idle = matches!(
            action,
            Action::Wait { .. } | Action::Done { .. } | Action::AskUser { .. }
        );
        if !idle && app::screen_is_locked() {
            return Err(Error::Platform(
                "the screen is locked: only the user can unlock it, stop here".into(),
            ));
        }
        if let Action::TypeText {
            text,
            target: Some(Target::Element { element }),
            ..
        } = action
        {
            if obs.element(*element).is_some_and(|e| e.role == "slider") {
                let number = text.trim().trim_end_matches('%').trim_end();
                let value: f64 = number.replace(',', ".").parse().map_err(|_| {
                    Error::Platform(format!("a slider takes a number, not `{text}`"))
                })?;
                let (serial, id) = (obs.serial, *element);
                return blocking(move || match ax::set_slider(serial, id, value) {
                    true => Ok(()),
                    false => Err(Error::Platform(
                        "this slider cannot be set directly: click it and use the arrow keys, or drag it"
                            .into(),
                    )),
                })
                .await;
            }
        }
        let selected = match action {
            Action::TypeText {
                target: Some(Target::Element { element }),
                ..
            } => {
                let (serial, id) = (obs.serial, *element);
                blocking(move || Ok(ax::has_selection(serial, id))).await?
            }
            _ => false,
        };
        let op = match action {
            Action::Click {
                target,
                button,
                count,
                with,
            } => Op::Click {
                at: first_part(*target, obs).resolve(obs)?,
                button: *button,
                count: *count,
                with: match with.is_empty() {
                    true => None,
                    false => Some(parse_chord(with).map_err(Error::Platform)?),
                },
                field: field_of(&first_part(*target, obs), obs)
                    .filter(|_| *button == MouseButton::Left && with.is_empty()),
            },
            Action::TypeText {
                text,
                target,
                submit,
            } => Op::Type {
                pid: obs.app.as_ref().map(|a| a.pid),
                focus: target
                    .filter(|_| !selected)
                    .map(|t| first_part(t, obs).resolve(obs))
                    .transpose()?,
                field: target
                    .filter(|_| !selected)
                    .and_then(|t| field_of(&first_part(t, obs), obs)),
                text: text.clone(),
                submit: *submit,
                replace: target.is_some_and(|t| holds_a_line(&t, obs)),
                keypad: is_keypad(obs),
            },
            Action::PressKeys { keys } => Op::Keys(parse_chord(keys).map_err(Error::Platform)?),
            Action::Scroll { target, dx, dy } => Op::Scroll {
                at: target.map(|t| t.resolve(obs)).transpose()?,
                dx: *dx,
                dy: *dy,
            },
            Action::Drag { from, to } => Op::Drag {
                from: from.resolve(obs)?,
                to: to.resolve(obs)?,
            },
            Action::OpenApp { name } => {
                let name = name.clone();
                return blocking(move || open_app(name)).await;
            }
            Action::SelectMenu { path } => {
                let (pid, path) = (front_pid(obs)?, path.clone());
                return blocking(move || ax::select_menu(pid, &path)).await;
            }
            Action::FocusWindow { title } => {
                let (pid, title) = (front_pid(obs)?, title.clone());
                let elsewhere = other_app_with(obs, &title);
                return blocking(move || {
                    let here = ax::focus_window(pid, &title);
                    match elsewhere {
                        Some(app) if here.is_err() => open_app(app),
                        _ => here,
                    }
                })
                .await;
            }
            Action::OpenUrl { url } => {
                let url = url.trim().to_string();
                if url.starts_with('-') || url.is_empty() {
                    return Err(Error::Platform(format!("refusing to open `{url}`")));
                }
                return blocking(move || open(vec![url])).await;
            }
            Action::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis(*ms)).await;
                return Ok(());
            }
            Action::Done { .. } | Action::AskUser { .. } => return Ok(()),
        };
        let points = op.points();
        let asked = obs
            .app
            .as_ref()
            .is_some_and(|a| app::is_system_prompt(&a.name))
            || (!points.is_empty()
                && app::system_prompts()
                    .iter()
                    .any(|w| points.iter().any(|p| w.contains(*p))));
        if asked {
            return Err(Error::Platform(
                "a macOS window asks the user for a permission there: only they can answer it; \
                 act beside it, or tell them"
                    .into(),
            ));
        }
        // Make sure the takeover tap exists before we start posting events.
        tap::ensure_installed();
        // Dropping this future (the task was stopped) does not stop the blocking
        // thread by itself, so tell it.
        let cancelled = Arc::new(AtomicBool::new(false));
        let _stop = StopOnDrop(cancelled.clone());
        let target = obs.app.as_ref().map(|a| a.pid);
        // A choice in an open menu is what the click is for.
        let in_menu = action.targets().iter().any(|t| match t {
            Target::Element { element } => obs
                .element(*element)
                .is_some_and(|e| e.role.starts_with("menu")),
            Target::Point { x, y } => target.is_some_and(|pid| {
                let at = Point { x: *x, y: *y };
                app::menus(pid).iter().any(|m| m.contains(at))
            }),
        });
        let menu_open = obs.elements.iter().any(|e| e.role == "menuitem");
        let last = blocking(move || {
            if matches!(op, Op::Keys(_) | Op::Type { focus: None, .. }) {
                leave_keyboard_to(target)?;
            }
            let _aside = Aside::step(&op.points());
            let mut poster = Poster::new(speed, cancelled)?;
            if let (Some(pid), Some(at), false) = (target, op.points().first(), in_menu) {
                clear_the_way(&mut poster, pid, *at, menu_open)?;
            }
            poster.run(op)?;
            Ok(poster.last)
        })
        .await?;
        if let Some(p) = last {
            *self.last_pointer.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
        }
        Ok(())
    }

    fn user_took_over(&self) -> bool {
        if tap::ensure_installed() {
            return tap::take_human_input();
        }
        // Fallback: did the pointer move away from where we left it?
        let mut last = self.last_pointer.lock().unwrap_or_else(|e| e.into_inner());
        match (*last, cursor_position()) {
            (Some(prev), Some(now)) if (prev.x - now.x).hypot(prev.y - now.y) > 4.0 => {
                *last = Some(now);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// To run with the screen locked: nothing may be sent to the login window.
    #[tokio::test]
    #[ignore = "needs a locked screen"]
    async fn live_locked_screen_gets_nothing() {
        assert!(app::screen_is_locked(), "lock the screen first");
        let actuator = MacActuator::new();
        let keys = Action::PressKeys {
            keys: vec!["f20".into()],
        };
        let before = tap::own_events();
        let e = actuator
            .perform(&keys, &Observation::default(), ActionSpeed::Fast)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("locked"), "{e}");
        assert_eq!(tap::own_events(), before);
        let wait = Action::Wait { ms: 1 };
        actuator
            .perform(&wait, &Observation::default(), ActionSpeed::Fast)
            .await
            .unwrap();
    }

    /// Presses F20, which no app uses, to check that the takeover tap tells our
    /// events from the user's. Do not touch the mouse or keyboard meanwhile.
    #[test]
    #[ignore = "posts key events; needs Accessibility permission"]
    fn live_own_events_are_not_a_takeover() {
        const F20: u16 = 0x5A;
        println!("tap installed: {}", tap::ensure_installed());
        let mut poster = Poster::new(ActionSpeed::Fast, Default::default()).unwrap();
        let mut quiet_rounds = 0;
        for _ in 0..20 {
            tap::take_human_input();
            let before = tap::own_events();
            poster.tap_key(F20, 0).unwrap();
            sleep(Duration::from_millis(50));
            let ours = tap::own_events() - before;
            let human = tap::take_human_input();
            println!("recognised as ours: {ours}, human input: {human}");
            // The tap listens to key presses, not releases.
            quiet_rounds += (ours == 1 && !human) as u32;
        }
        assert!(quiet_rounds > 0, "our own events look like a takeover");
    }
}
