//! Native server-side kinetic smooth scrolling for pane scrollback.
//!
//! Converts multi-line mouse wheel notches into a closed-form, frame-rate-independent
//! exponential ease-out trajectory (`dR/dt = -(R / tau + v_min)`):
//! - Stepping from rest emits 1 line immediately (`0 ms` added first-frame latency).
//! - Remaining lines glide 1+ rows per 6 ms tick (~166 Hz) with exact total distance
//!   preservation and finite termination (no asymptotic tail hang).
//! - Direction reversals, keypresses, clicks, scrollbar drags, and boundary hits
//!   cancel immediately with zero overshoot.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Tick cadence while a smooth-scroll glide is active (~166 Hz; idle uses zero timers).
pub(crate) const SMOOTH_SCROLL_TICK: Duration = Duration::from_millis(6);

/// Exponential ease-out time constant (seconds).
const SMOOTH_SCROLL_TAU_SECS: f64 = 0.065;

/// Minimum tail speed (lines/sec) so the final row eases cleanly to rest without hanging.
const SMOOTH_SCROLL_MIN_LINES_PER_SEC: f64 = 18.0;

/// Cap elapsed `dt` per tick so suspend/stall does not inject extreme steps.
const SMOOTH_SCROLL_MAX_DT_SECS: f64 = 0.1;

/// Bound accumulated pending lines under sustained free-spin flicks.
const SMOOTH_SCROLL_MAX_PENDING_LINES: f64 = 400.0;

#[derive(Debug, Clone)]
struct PaneScrollAnim {
    /// Signed lines remaining on the smooth curve (`+` = up/older, `-` = down/newer).
    remaining: f64,
    /// Signed fractional lines already traversed on the curve awaiting whole-line emission.
    carry: f64,
    last_tick: Instant,
    next_tick: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct SmoothScrollAnimator {
    panes: HashMap<String, PaneScrollAnim>,
}

impl SmoothScrollAnimator {
    /// Queue a wheel scroll impulse (`+N` = scroll up, `-N` = scroll down).
    ///
    /// Returns the immediate whole-line step to apply right now so starting from
    /// rest has zero added latency. A 1-line impulse completes immediately with
    /// no scheduled timer.
    pub(crate) fn push(&mut self, pane_id: &str, delta: i32, now: Instant) -> i32 {
        if delta == 0 {
            return 0;
        }
        let sign = delta.signum();

        if let Some(anim) = self.panes.get_mut(pane_id) {
            let pending_total = anim.remaining + anim.carry;
            let same_direction =
                (pending_total > 0.0 && sign > 0) || (pending_total < 0.0 && sign < 0);
            if same_direction {
                anim.remaining = (anim.remaining + f64::from(delta)).clamp(
                    -SMOOTH_SCROLL_MAX_PENDING_LINES,
                    SMOOTH_SCROLL_MAX_PENDING_LINES,
                );
                return 0;
            }
            // Instant reversal: drop opposing momentum immediately and start fresh.
            self.panes.remove(pane_id);
        }

        // Starting from rest: emit 1 line immediately for zero first-frame lag.
        let immediate = sign;
        let leftover = delta - immediate;
        if leftover != 0 {
            self.panes.insert(
                pane_id.to_owned(),
                PaneScrollAnim {
                    remaining: f64::from(leftover).clamp(
                        -SMOOTH_SCROLL_MAX_PENDING_LINES,
                        SMOOTH_SCROLL_MAX_PENDING_LINES,
                    ),
                    carry: 0.0,
                    last_tick: now,
                    next_tick: now + SMOOTH_SCROLL_TICK,
                },
            );
        }
        immediate
    }

    pub(crate) fn cancel(&mut self, pane_id: &str) {
        self.panes.remove(pane_id);
    }

    pub(crate) fn clear(&mut self) {
        self.panes.clear();
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        !self.panes.is_empty()
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.panes.values().map(|anim| anim.next_tick).min()
    }

    /// Advance all due pane animations and return `(pane_id, signed_line_delta)` steps.
    pub(crate) fn advance_due(&mut self, now: Instant) -> Vec<(String, i32)> {
        if self.panes.is_empty() {
            return Vec::new();
        }
        let b_over_a = SMOOTH_SCROLL_MIN_LINES_PER_SEC * SMOOTH_SCROLL_TAU_SECS;
        let mut steps = Vec::new();
        let mut finished = Vec::new();

        for (pane_id, anim) in &mut self.panes {
            if now < anim.next_tick {
                continue;
            }
            let dt = now
                .duration_since(anim.last_tick)
                .as_secs_f64()
                .min(SMOOTH_SCROLL_MAX_DT_SECS);
            anim.last_tick = now;
            anim.next_tick = now + SMOOTH_SCROLL_TICK;

            let r = anim.remaining.abs();
            if r > 0.0 {
                let sign = anim.remaining.signum();
                let r_next =
                    ((r + b_over_a) * (-dt / SMOOTH_SCROLL_TAU_SECS).exp() - b_over_a).max(0.0);
                let moved = r - r_next;
                anim.remaining = if r_next == 0.0 { 0.0 } else { sign * r_next };
                anim.carry += sign * moved;
            }

            if anim.remaining == 0.0 {
                let final_step = anim.carry.round() as i32;
                anim.carry = 0.0;
                if final_step != 0 {
                    steps.push((pane_id.clone(), final_step));
                }
                finished.push(pane_id.clone());
            } else {
                let whole = anim.carry.trunc() as i32;
                if whole != 0 {
                    anim.carry -= f64::from(whole);
                    steps.push((pane_id.clone(), whole));
                }
            }
        }

        for pane_id in finished {
            self.panes.remove(&pane_id);
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_scroll_executes_immediately_without_scheduling_timer() {
        let mut anim = SmoothScrollAnimator::default();
        let t0 = Instant::now();
        assert_eq!(anim.push("w1:p1", 1, t0), 1);
        assert!(!anim.is_active());
        assert!(anim.next_deadline().is_none());

        assert_eq!(anim.push("w1:p1", -1, t0), -1);
        assert!(!anim.is_active());
    }

    #[test]
    fn three_line_notch_steps_one_line_immediately_and_preserves_exact_distance() {
        let mut anim = SmoothScrollAnimator::default();
        let t0 = Instant::now();

        let immediate = anim.push("w1:p1", 3, t0);
        assert_eq!(immediate, 1);
        assert!(anim.is_active());

        let mut total = immediate;
        let mut step_times_ms = vec![0u128];
        for _ in 0..100 {
            let Some(next) = anim.next_deadline() else {
                break;
            };
            for (pane_id, delta) in anim.advance_due(next) {
                assert_eq!(pane_id, "w1:p1");
                assert!(delta > 0);
                total += delta;
                step_times_ms.push(next.duration_since(t0).as_millis());
            }
        }

        assert_eq!(total, 3);
        assert!(!anim.is_active());
        assert!(anim.next_deadline().is_none());
        // Steps should spread smoothly across multiple ticks (not teleport in 1 frame)
        // and finish crisply under 120 ms.
        assert_eq!(step_times_ms.len(), 3);
        assert!(*step_times_ms.last().unwrap() <= 120);
        // Ease-out: second gap >= first gap.
        let gap1 = step_times_ms[1] - step_times_ms[0];
        let gap2 = step_times_ms[2] - step_times_ms[1];
        assert!(
            gap2 >= gap1,
            "expected ease-out deceleration: gaps {gap1}ms then {gap2}ms ({step_times_ms:?})"
        );
    }

    #[test]
    fn rapid_burst_preserves_exact_distance_and_eases_to_stop() {
        let mut anim = SmoothScrollAnimator::default();
        let t0 = Instant::now();
        let mut total = 0i32;

        // 6 notches of 3 lines each, spaced 24ms apart = 18 lines down.
        for i in 0..6 {
            let notch_at = t0 + Duration::from_millis(i * 24);
            while let Some(next) = anim.next_deadline() {
                if next > notch_at {
                    break;
                }
                for (_, d) in anim.advance_due(next) {
                    total += d;
                }
            }
            total += anim.push("w1:p1", -3, notch_at);
        }

        while let Some(next) = anim.next_deadline() {
            for (_, d) in anim.advance_due(next) {
                assert!(d < 0);
                total += d;
            }
        }

        assert_eq!(total, -18);
        assert!(!anim.is_active());
    }

    #[test]
    fn direction_reversal_cancels_remaining_momentum_immediately() {
        let mut anim = SmoothScrollAnimator::default();
        let t0 = Instant::now();
        assert_eq!(anim.push("w1:p1", 10, t0), 1);
        assert!(anim.is_active());

        // Reverse immediately: old +9 is dropped, -1 steps right away, -2 remains.
        let t1 = t0 + Duration::from_millis(12);
        assert_eq!(anim.push("w1:p1", -3, t1), -1);

        let mut reverse_total = -1;
        while let Some(next) = anim.next_deadline() {
            for (_, d) in anim.advance_due(next) {
                assert!(d < 0, "must never step in stale direction after reverse");
                reverse_total += d;
            }
        }
        assert_eq!(reverse_total, -3);
    }

    #[test]
    fn cancel_and_clear_stop_animation_immediately() {
        let mut anim = SmoothScrollAnimator::default();
        let t0 = Instant::now();
        assert_eq!(anim.push("w1:p1", 5, t0), 1);
        assert_eq!(anim.push("w1:p2", 5, t0), 1);
        anim.cancel("w1:p1");
        assert!(anim.is_active());
        let steps = anim.advance_due(t0 + Duration::from_millis(200));
        assert!(steps.iter().all(|(id, _)| id == "w1:p2"));
        assert!(!anim.is_active());

        assert_eq!(anim.push("w1:p1", 5, t0), 1);
        anim.clear();
        assert!(!anim.is_active());
    }
}
