//! Synthetic mouse/keyboard input with CGEvents.

use super::capture::cursor_position;
use super::ffi::*;
use super::tap;
use crate::keys::{chunk_text, parse_chord, Chord, TextPiece, KEY_RETURN};
use crate::pace::{interpolate, pace, scroll_events, Pace};
use async_trait::async_trait;
use glide_core::action::{Action, MouseButton};
use glide_core::observation::{Observation, Point};
use glide_core::platform::{ActionSpeed, Actuator};
use glide_core::{Error, Result};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

/// An action with every target resolved to a screen point, ready to run on a
/// blocking thread.
enum Op {
    Click {
        at: Point,
        button: MouseButton,
        count: u8,
    },
    Type {
        focus: Option<Point>,
        text: String,
        submit: bool,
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

/// Event source + pacing for one action. Created per action: CGEventSource is
/// cheap and this keeps the actuator `Send + Sync` without shared raw pointers.
struct Poster {
    source: Owned,
    pace: Pace,
    last: Option<Point>,
}

impl Poster {
    fn new(speed: ActionSpeed) -> Result<Self> {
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
            source,
            pace: pace(speed),
            last: None,
        })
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
            unsafe { CGEventSetFlags(ev, flags) };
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
        let mut flags = 0;
        for m in &chord.modifiers {
            flags |= m.flag;
            self.key(m.keycode, true, flags)?;
            sleep(self.pace.gap);
        }
        for &k in &chord.keys {
            self.tap_key(k, flags)?;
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
        }
        sleep(self.pace.gap);
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        for piece in chunk_text(text) {
            match piece {
                TextPiece::Unicode(units) => self.unicode(&units)?,
                TextPiece::Key(k) => self.tap_key(k, 0)?,
            }
        }
        Ok(())
    }

    fn scroll(&mut self, at: Option<Point>, dx: f64, dy: f64) -> Result<()> {
        if let Some(p) = at {
            self.move_to(p)?;
        }
        for (vertical, horizontal) in scroll_events(dx, dy) {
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
            Op::Click { at, button, count } => self.click(at, button, count),
            Op::Type {
                focus,
                text,
                submit,
            } => {
                if let Some(p) = focus {
                    self.click(p, MouseButton::Left, 1)?;
                    sleep(self.pace.hover);
                }
                self.type_text(&text)?;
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

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Platform(format!("input thread failed: {e}")))?
}

#[async_trait]
impl Actuator for MacActuator {
    async fn perform(&self, action: &Action, obs: &Observation, speed: ActionSpeed) -> Result<()> {
        let op = match action {
            Action::Click {
                target,
                button,
                count,
            } => Op::Click {
                at: target.resolve(obs)?,
                button: *button,
                count: *count,
            },
            Action::TypeText {
                text,
                target,
                submit,
            } => Op::Type {
                focus: target.map(|t| t.resolve(obs)).transpose()?,
                text: text.clone(),
                submit: *submit,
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
                return blocking(move || open(vec!["-a".into(), name])).await;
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
        // Make sure the takeover tap exists before we start posting events.
        tap::ensure_installed();
        let last = blocking(move || {
            let mut poster = Poster::new(speed)?;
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
