//! GlideAct OS integration.
//!
//! * [`native()`] returns the backend for the current OS (macOS today);
//! * [`mock::MockPlatform`] is a scripted backend for tests and dry runs;
//! * [`keys`] and [`roles`] hold the platform-independent tables the native
//!   backends are built on.

use glide_core::platform::{Actuator, Perception, PermissionProbe};
use std::sync::Arc;

pub mod keys;
pub mod mock;
pub mod pace;
pub mod pixels;
pub mod roles;

#[cfg(target_os = "macos")]
mod macos;

/// The three halves of an OS backend, ready to hand to the agent.
#[derive(Clone)]
pub struct Platform {
    pub perception: Arc<dyn Perception>,
    pub actuator: Arc<dyn Actuator>,
    pub permissions: Arc<dyn PermissionProbe>,
}

/// Backend for the operating system this binary runs on.
#[cfg(target_os = "macos")]
pub fn native() -> glide_core::Result<Platform> {
    macos::platform()
}

/// Backend for the operating system this binary runs on.
#[cfg(not(target_os = "macos"))]
pub fn native() -> glide_core::Result<Platform> {
    Err(glide_core::Error::Unsupported(
        "native screen control is only implemented on macOS for now",
    ))
}

/// Register how the caller's own floating window gets out of the way of a click.
///
/// Called with the points about to be pressed: make the window let clicks
/// through if it covers one of them, and return whether it did. Called with no
/// point once done: take clicks again.
pub fn on_step_aside(f: impl Fn(&[glide_core::Point]) -> bool + Send + Sync + 'static) {
    #[cfg(target_os = "macos")]
    macos::input::on_step_aside(Box::new(f));
    #[cfg(not(target_os = "macos"))]
    let _ = f;
}

/// Process id of the frontmost application, if known.
pub fn frontmost_app_pid() -> Option<i32> {
    #[cfg(target_os = "macos")]
    {
        macos::app::frontmost_pid()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Process id of the app whose window is on top, this one left aside.
pub fn front_window_pid() -> Option<i32> {
    #[cfg(target_os = "macos")]
    {
        macos::app::front_window_pid()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Names of the user's apps, the most likely to be mentioned first: those
/// open, then those installed.
pub fn app_names() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        macos::app::app_names()
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![]
    }
}

/// Give keyboard focus back to application `pid`. Returns false if unsupported.
pub fn activate_app(pid: i32) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::app::activate(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        false
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    #[test]
    fn native_is_unsupported_off_macos() {
        assert!(matches!(
            super::native(),
            Err(glide_core::Error::Unsupported(_))
        ));
    }
}
