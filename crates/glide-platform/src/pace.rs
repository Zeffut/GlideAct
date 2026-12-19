//! Input pacing and motion helpers (pure, shared by native actuators).

use glide_core::observation::Point;
use glide_core::platform::ActionSpeed;
use std::time::Duration;

/// Timing profile for synthetic input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    /// Pause between consecutive input events (down/up, keys, chunks).
    pub gap: Duration,
    /// Pause after moving the pointer before pressing, so hover states settle.
    pub hover: Duration,
    /// Intermediate pointer positions for a move (1 = jump).
    pub move_steps: u32,
    pub move_step_delay: Duration,
    /// Intermediate positions for a drag (apps need several drag events).
    pub drag_steps: u32,
    pub drag_step_delay: Duration,
}

pub fn pace(speed: ActionSpeed) -> Pace {
    let ms = Duration::from_millis;
    match speed {
        ActionSpeed::Fast => Pace {
            gap: ms(2),
            hover: ms(8),
            move_steps: 1,
            move_step_delay: ms(0),
            drag_steps: 12,
            drag_step_delay: ms(8),
        },
        ActionSpeed::Balanced => Pace {
            gap: ms(30),
            hover: ms(30),
            move_steps: 1,
            move_step_delay: ms(0),
            drag_steps: 16,
            drag_step_delay: ms(12),
        },
        ActionSpeed::Deliberate => Pace {
            gap: ms(80),
            hover: ms(80),
            move_steps: 24,
            move_step_delay: ms(12),
            drag_steps: 30,
            drag_step_delay: ms(16),
        },
    }
}

/// Points from `from` (exclusive) to `to` (inclusive) along an ease-in-out curve.
pub fn interpolate(from: Point, to: Point, steps: u32) -> Vec<Point> {
    let steps = steps.max(1);
    (1..=steps)
        .map(|i| {
            let t = i as f64 / steps as f64;
            let e = t * t * (3.0 - 2.0 * t); // smoothstep
            Point {
                x: from.x + (to.x - from.x) * e,
                y: from.y + (to.y - from.y) * e,
            }
        })
        .collect()
}

/// Maximum pixels per scroll-wheel event; larger scrolls are split so apps
/// with momentum/virtualised lists keep up.
pub const SCROLL_CHUNK: f64 = 120.0;
/// Upper bound on scroll events for one action.
pub const MAX_SCROLL_EVENTS: usize = 40;

/// Split a scroll of (dx, dy) points into per-event wheel deltas
/// `(vertical, horizontal)` in CoreGraphics sign convention (positive = up/left),
/// whereas the agent's positive `dy` means "scroll down".
pub fn scroll_events(dx: f64, dy: f64) -> Vec<(i32, i32)> {
    let longest = dx.abs().max(dy.abs());
    if longest < 0.5 {
        return Vec::new();
    }
    let n = ((longest / SCROLL_CHUNK).ceil() as usize).clamp(1, MAX_SCROLL_EVENTS);
    let (sx, sy) = (dx / n as f64, dy / n as f64);
    let mut out = Vec::with_capacity(n);
    let (mut acc_x, mut acc_y) = (0.0f64, 0.0f64);
    let (mut sent_x, mut sent_y) = (0i32, 0i32);
    for _ in 0..n {
        acc_x += sx;
        acc_y += sy;
        // Distribute rounding error so the total matches exactly.
        let ex = acc_x.round() as i32 - sent_x;
        let ey = acc_y.round() as i32 - sent_y;
        sent_x += ex;
        sent_y += ey;
        out.push((-ey, -ex));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_are_ordered() {
        let f = pace(ActionSpeed::Fast);
        let b = pace(ActionSpeed::Balanced);
        let d = pace(ActionSpeed::Deliberate);
        assert!(f.gap < b.gap && b.gap < d.gap);
        assert!(f.gap <= Duration::from_millis(8));
        assert_eq!(f.move_steps, 1);
        assert!(d.move_steps > 1);
    }

    #[test]
    fn interpolation_ends_on_target() {
        let a = Point { x: 0.0, y: 0.0 };
        let b = Point { x: 100.0, y: -50.0 };
        let pts = interpolate(a, b, 10);
        assert_eq!(pts.len(), 10);
        assert_eq!(*pts.last().unwrap(), b);
        assert!(pts.windows(2).all(|w| w[1].x >= w[0].x));
        assert_eq!(interpolate(a, b, 0), vec![b]);
    }

    #[test]
    fn scroll_sign_and_totals() {
        let ev = scroll_events(0.0, 300.0);
        assert_eq!(ev.len(), 3);
        assert_eq!(ev.iter().map(|e| e.0).sum::<i32>(), -300);
        assert!(ev.iter().all(|e| e.1 == 0));
        let ev = scroll_events(-50.0, 0.0);
        assert_eq!(ev, vec![(0, 50)]);
        let ev = scroll_events(0.0, 1_000_000.0);
        assert_eq!(ev.len(), MAX_SCROLL_EVENTS);
        assert_eq!(ev.iter().map(|e| e.0 as i64).sum::<i64>(), -1_000_000);
        assert!(scroll_events(0.1, 0.2).is_empty());
    }
}
