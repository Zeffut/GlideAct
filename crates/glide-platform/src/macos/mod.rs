//! macOS backend: Accessibility API + CoreGraphics events + display capture.

pub(crate) mod app;
mod ax;
mod capture;
mod ffi;
mod input;
mod perms;
mod tap;

use crate::Platform;
use async_trait::async_trait;
use glide_core::observation::{Observation, ObserveOptions};
use glide_core::platform::Perception;
use glide_core::{Error, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Time budget for one accessibility traversal.
const AX_BUDGET: Duration = Duration::from_millis(150);

pub struct MacPerception;

#[async_trait]
impl Perception for MacPerception {
    async fn observe(&self, opts: ObserveOptions) -> Result<Observation> {
        let start = Instant::now();
        let join_err =
            |e: tokio::task::JoinError| Error::Platform(format!("capture thread failed: {e}"));

        // Accessibility tree and pixels are captured concurrently.
        let ax_task = tokio::task::spawn_blocking(move || {
            let screens = capture::display_bounds();
            ax::snapshot(opts.accessibility, opts.max_elements, AX_BUDGET, &screens)
        });
        let shot_task = opts.screenshot.then(|| {
            tokio::task::spawn_blocking(move || capture::screenshot(opts.max_screenshot_side))
        });

        let screen = capture::screen_info();
        let cursor = capture::cursor_position();
        let snap = ax_task.await.map_err(join_err)?;
        let screenshot = match shot_task {
            Some(t) => match t.await.map_err(join_err)? {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!("screenshot unavailable: {e}");
                    None
                }
            },
            None => None,
        };
        Ok(Observation {
            screen,
            app: snap.app,
            window_title: snap.window_title,
            elements: snap.elements,
            screenshot,
            cursor,
            capture_ms: start.elapsed().as_millis() as u64,
        })
    }
}

pub fn platform() -> Result<Platform> {
    Ok(Platform {
        perception: Arc::new(MacPerception),
        actuator: Arc::new(input::MacActuator::new()),
        permissions: Arc::new(perms::MacPermissions),
    })
}
