//! Scripted in-memory platform for tests and `--dry-run`.
//!
//! * `observe` pops scripted observations in order and keeps returning the
//!   last one once the queue is empty;
//! * `perform` records actions instead of touching the OS;
//! * takeover and failures can be injected.

use async_trait::async_trait;
use glide_core::action::Action;
use glide_core::observation::{Observation, ObserveOptions};
use glide_core::platform::{ActionSpeed, Actuator, Perception, PermissionProbe, Permissions};
use glide_core::{Error, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    queue: VecDeque<Observation>,
    last: Option<Observation>,
    actions: Vec<Action>,
    observe_calls: usize,
    fail_next_observe: Option<String>,
    fail_next_action: Option<String>,
}

/// In-memory [`Perception`] + [`Actuator`] + [`PermissionProbe`].
pub struct MockPlatform {
    state: Mutex<State>,
    took_over: AtomicBool,
    permissions: Mutex<Permissions>,
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl MockPlatform {
    /// Create a mock that returns `observations` in order (then repeats the last one).
    /// With no observations, `observe` returns `Observation::default()`.
    pub fn new(observations: impl IntoIterator<Item = Observation>) -> Self {
        Self {
            state: Mutex::new(State {
                queue: observations.into_iter().collect(),
                ..Default::default()
            }),
            took_over: AtomicBool::new(false),
            permissions: Mutex::new(Permissions {
                accessibility: true,
                screen_recording: true,
                microphone: true,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panicking test thread must not poison every later assertion.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue another observation.
    pub fn push_observation(&self, obs: Observation) {
        self.lock().queue.push_back(obs);
    }

    /// Actions performed so far, in order.
    pub fn actions(&self) -> Vec<Action> {
        self.lock().actions.clone()
    }

    /// Number of `observe` calls so far (including failed ones).
    pub fn observe_calls(&self) -> usize {
        self.lock().observe_calls
    }

    /// Simulate the human touching the mouse/keyboard. Reported once by
    /// [`Actuator::user_took_over`].
    pub fn set_took_over(&self, value: bool) {
        self.took_over.store(value, Ordering::SeqCst);
    }

    /// Make the next `observe` call fail with a platform error.
    pub fn fail_next_observe(&self, message: impl Into<String>) {
        self.lock().fail_next_observe = Some(message.into());
    }

    /// Make the next `perform` call fail with a platform error (the action is not recorded).
    pub fn fail_next_action(&self, message: impl Into<String>) {
        self.lock().fail_next_action = Some(message.into());
    }

    pub fn set_permissions(&self, p: Permissions) {
        *self.permissions.lock().unwrap_or_else(|e| e.into_inner()) = p;
    }
}

#[async_trait]
impl Perception for MockPlatform {
    async fn observe(&self, opts: ObserveOptions) -> Result<Observation> {
        let mut st = self.lock();
        st.observe_calls += 1;
        if let Some(msg) = st.fail_next_observe.take() {
            return Err(Error::Platform(msg));
        }
        let mut obs = match st.queue.pop_front() {
            Some(o) => {
                st.last = Some(o.clone());
                o
            }
            None => st.last.clone().unwrap_or_default(),
        };
        if !opts.screenshot {
            obs.screenshot = None;
        }
        if !opts.accessibility {
            obs.elements.clear();
        } else if obs.elements.len() > opts.max_elements {
            obs.elements.truncate(opts.max_elements);
        }
        Ok(obs)
    }
}

#[async_trait]
impl Actuator for MockPlatform {
    async fn perform(&self, action: &Action, obs: &Observation, _speed: ActionSpeed) -> Result<()> {
        let mut st = self.lock();
        if let Some(msg) = st.fail_next_action.take() {
            return Err(Error::Platform(msg));
        }
        // Validate element targets like the real backend would.
        for t in action.targets() {
            t.resolve(obs)?;
        }
        st.actions.push(action.clone());
        Ok(())
    }

    fn user_took_over(&self) -> bool {
        self.took_over.swap(false, Ordering::SeqCst)
    }
}

impl PermissionProbe for MockPlatform {
    fn check(&self) -> Permissions {
        *self.permissions.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request(&self) {}
}

impl crate::Platform {
    /// Wrap a mock into a [`crate::Platform`]; keep the `Arc` to inspect it.
    pub fn from_mock(mock: Arc<MockPlatform>) -> Self {
        Self {
            perception: mock.clone(),
            actuator: mock.clone(),
            permissions: mock,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glide_core::action::{MouseButton, Target};
    use glide_core::observation::{Rect, UiElement};

    fn obs(title: &str) -> Observation {
        Observation {
            window_title: Some(title.into()),
            elements: vec![UiElement {
                about: None,
                id: 0,
                parent: None,
                depth: 0,
                role: "button".into(),
                name: Some("OK".into()),
                value: None,
                description: None,
                frame: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 10.0,
                    h: 10.0,
                },
                enabled: true,
                focused: false,
                selected: false,
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn scripted_observations_then_repeat_last() {
        let m = MockPlatform::new([obs("a"), obs("b")]);
        let o = ObserveOptions::default();
        assert_eq!(
            m.observe(o).await.unwrap().window_title.as_deref(),
            Some("a")
        );
        assert_eq!(
            m.observe(o).await.unwrap().window_title.as_deref(),
            Some("b")
        );
        assert_eq!(
            m.observe(o).await.unwrap().window_title.as_deref(),
            Some("b")
        );
        m.push_observation(obs("c"));
        assert_eq!(
            m.observe(o).await.unwrap().window_title.as_deref(),
            Some("c")
        );
        assert_eq!(m.observe_calls(), 4);
        let empty = MockPlatform::default();
        assert!(empty.observe(o).await.unwrap().elements.is_empty());
    }

    #[tokio::test]
    async fn records_actions_and_injects_failures() {
        let m = MockPlatform::new([obs("a")]);
        let o = m.observe(ObserveOptions::default()).await.unwrap();
        let click = Action::Click {
            target: Target::Element { element: 0 },
            button: MouseButton::Left,
            count: 1,
            with: vec![],
        };
        m.perform(&click, &o, ActionSpeed::Fast).await.unwrap();
        let bad = Action::Click {
            target: Target::Element { element: 9 },
            button: MouseButton::Left,
            count: 1,
            with: vec![],
        };
        assert!(m.perform(&bad, &o, ActionSpeed::Fast).await.is_err());
        m.fail_next_action("boom");
        assert!(m.perform(&click, &o, ActionSpeed::Fast).await.is_err());
        m.perform(&click, &o, ActionSpeed::Fast).await.unwrap();
        assert_eq!(m.actions(), vec![click.clone(), click]);

        m.fail_next_observe("nope");
        assert!(m.observe(ObserveOptions::default()).await.is_err());
        assert!(m.observe(ObserveOptions::default()).await.is_ok());
    }

    #[tokio::test]
    async fn takeover_is_reported_once() {
        let m = Arc::new(MockPlatform::default());
        let p = crate::Platform::from_mock(m.clone());
        assert!(!p.actuator.user_took_over());
        m.set_took_over(true);
        assert!(p.actuator.user_took_over());
        assert!(!p.actuator.user_took_over());
        assert!(p.permissions.check().accessibility);
    }
}
