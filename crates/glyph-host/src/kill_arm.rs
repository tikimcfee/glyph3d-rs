//! Two-step permanent-kill confirmation state machine (`Mod+X` twice within 3 seconds, or
//! clicking a hidden terminal's kill button twice within 3 seconds).
//!
//! Pure, deterministic time-parameterized state (zero background threads, zero polling timers):
//! callers supply `Instant` and drive `ControlFlow::WaitUntil` / redraws strictly while armed.

use std::time::{Duration, Instant};

use glyph_wm::WindowId;
use term_session::Target;

/// Confirmation window during which a second kill trigger permanently kills the armed target.
pub const KILL_ARM_DURATION: Duration = Duration::from_secs(3);

/// What a two-step permanent-kill confirmation is armed against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArmedKillTarget {
    /// An open Stage window that shows no terminal (focused via `Mod+X`).
    Window(WindowId),
    /// Terminal `id` in group `target`, armed from its window (`Mod+X`) or its dock row alike.
    Terminal(Target, String),
    /// A whole group, as it was when armed: `live_since` is the snapshot version at which it
    /// last went live, so a restart in between disarms. Only the caller that armed it (`by`)
    /// can confirm it.
    Group {
        target: Target,
        live_since: u64,
        by: ArmedBy,
    },
}

/// Who asked to stop a group: Stage's own UI (dock or palette) or a ControlPort client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmedBy {
    Ui,
    Control,
}

/// Result of triggering a two-step kill action on `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KillArmOutcome {
    /// First press (or switching targets / after expiry): target is now armed for 3 seconds.
    Armed(ArmedKillTarget),
    /// Second press on the same armed target within 3 seconds: execute permanent kill now.
    Confirmed(ArmedKillTarget),
}

#[derive(Clone, Debug)]
struct ArmedEntry {
    target: ArmedKillTarget,
    expires_at: Instant,
    duration: Duration,
}

/// Pure two-step permanent-kill confirmation state.
#[derive(Clone, Debug, Default)]
pub struct ArmedKillState {
    armed: Option<ArmedEntry>,
}

impl ArmedKillState {
    /// Create an unarmed state.
    #[must_use]
    pub const fn new() -> Self {
        Self { armed: None }
    }

    /// Process a kill trigger on `target` at instant `now`.
    ///
    /// - If `target` is already armed and unexpired, clears state and returns
    ///   [`KillArmOutcome::Confirmed`].
    /// - Otherwise arms `target` for [`KILL_ARM_DURATION`] (3 s) and returns
    ///   [`KillArmOutcome::Armed`].
    pub fn trigger(&mut self, target: ArmedKillTarget, now: Instant) -> KillArmOutcome {
        self.trigger_with_duration(target, now, KILL_ARM_DURATION)
    }

    /// Parameterized counterpart to [`Self::trigger`] for custom durations / deterministic tests.
    pub fn trigger_with_duration(
        &mut self,
        target: ArmedKillTarget,
        now: Instant,
        duration: Duration,
    ) -> KillArmOutcome {
        let _ = self.expire_if_due(now);
        if self
            .armed
            .as_ref()
            .is_some_and(|e| e.target == target && now < e.expires_at)
        {
            self.armed = None;
            return KillArmOutcome::Confirmed(target);
        }
        self.armed = Some(ArmedEntry {
            target: target.clone(),
            expires_at: now + duration,
            duration,
        });
        KillArmOutcome::Armed(target)
    }

    /// Clear armed state if `now >= expires_at`. Returns `true` when an active arm just expired.
    pub fn expire_if_due(&mut self, now: Instant) -> bool {
        if self.armed.as_ref().is_some_and(|e| now >= e.expires_at) {
            self.armed = None;
            return true;
        }
        false
    }

    /// Unconditionally disarm (e.g. on `Escape` or OS window blur). Returns `true` if previously armed.
    pub fn cancel(&mut self) -> bool {
        self.armed.take().is_some()
    }

    /// Disarm if currently armed on `target` (e.g. when its window closes or loses focus).
    pub fn cancel_target(&mut self, target: &ArmedKillTarget) -> bool {
        if self.armed.as_ref().is_some_and(|e| e.target == *target) {
            self.armed = None;
            return true;
        }
        false
    }

    /// Disarm when keyboard focus moves away from an armed open window.
    pub fn cancel_if_focus_changed(&mut self, focused: Option<WindowId>) -> bool {
        if matches!(
            self.armed.as_ref().map(|e| &e.target),
            Some(ArmedKillTarget::Window(w)) if focused != Some(*w)
        ) {
            self.armed = None;
            return true;
        }
        false
    }

    /// Whether any target is currently armed and unexpired at `now`.
    #[must_use]
    pub fn is_active(&self, now: Instant) -> bool {
        self.armed.as_ref().is_some_and(|e| now < e.expires_at)
    }

    /// Whether an open window is currently armed (drives the 3D hazard-stripe shader animation).
    /// Hidden terminals and group stops stay on the 30 Hz countdown timer instead of polling.
    #[must_use]
    pub fn is_window_armed(
        &self,
        now: Instant,
        has_terminal_window: impl FnOnce(&Target, &str) -> bool,
    ) -> bool {
        let Some(entry) = self.armed.as_ref().filter(|e| now < e.expires_at) else {
            return false;
        };
        match &entry.target {
            ArmedKillTarget::Window(_) => true,
            ArmedKillTarget::Terminal(target, id) => has_terminal_window(target, id),
            ArmedKillTarget::Group { .. } => false,
        }
    }

    /// Currently armed target at `now`, if unexpired.
    #[must_use]
    pub fn armed_target(&self, now: Instant) -> Option<&ArmedKillTarget> {
        self.armed
            .as_ref()
            .filter(|e| now < e.expires_at)
            .map(|e| &e.target)
    }

    /// Remaining fraction in `0.0..=1.0` (`1.0` = freshly armed, smoothly depleting to `0.0`)
    /// matching `glyph_compose::WindowDraw::kill_arm_progress`. Returns `0.0` when unarmed.
    #[must_use]
    pub fn window_progress(&self, window_id: WindowId, now: Instant) -> f32 {
        self.progress(&ArmedKillTarget::Window(window_id), now)
    }

    /// Remaining fraction in `0.0..=1.0` for exactly `target` (`0.0` when something else, or
    /// nothing, is armed).
    #[must_use]
    pub fn progress(&self, target: &ArmedKillTarget, now: Instant) -> f32 {
        match self.armed.as_ref() {
            Some(e) if e.target == *target => e.remaining_fraction(now),
            _ => 0.0,
        }
    }

    /// Remaining fraction in `0.0..=1.0` for terminal `id` in `target` (`0.0` when unarmed).
    #[must_use]
    pub fn terminal_progress(&self, target: &Target, id: &str, now: Instant) -> f32 {
        match self.armed.as_ref() {
            Some(e) if matches!(&e.target, ArmedKillTarget::Terminal(t, i) if t == target && i == id) => {
                e.remaining_fraction(now)
            }
            _ => 0.0,
        }
    }

    /// Remaining fraction in `0.0..=1.0` for a stop of group `target` (`0.0` when unarmed).
    #[must_use]
    pub fn group_progress(&self, target: &Target, now: Instant) -> f32 {
        match self.armed.as_ref() {
            Some(e) if matches!(&e.target, ArmedKillTarget::Group { target: t, .. } if t == target) => {
                e.remaining_fraction(now)
            }
            _ => 0.0,
        }
    }

    /// Whole seconds remaining (rounded up, `1..=3`) for concise HUD warning text.
    #[must_use]
    pub fn remaining_secs_ceil(&self, now: Instant) -> Option<u64> {
        let entry = self.armed.as_ref()?;
        if now >= entry.expires_at {
            return None;
        }
        let rem = entry.expires_at.saturating_duration_since(now);
        Some(rem.as_secs_f64().ceil().max(1.0) as u64)
    }

    /// Exact expiration deadline while armed (`None` when unarmed, so idle loops use `Wait`).
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.armed.as_ref().map(|e| e.expires_at)
    }
}

impl ArmedEntry {
    fn remaining_fraction(&self, now: Instant) -> f32 {
        if now >= self.expires_at {
            return 0.0;
        }
        let total = self.duration.as_secs_f32();
        if total <= 0.0 || !total.is_finite() {
            return 0.0;
        }
        let rem = self.expires_at.saturating_duration_since(now).as_secs_f32();
        (rem / total).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A group stop armed by one caller is confirmed only by the same caller: a dock click and
    /// a `stagectl stop-group` are two first steps, not one confirmation.
    #[test]
    fn only_the_caller_that_armed_a_group_stop_confirms_it() {
        let group = |by| ArmedKillTarget::Group {
            target: Target::namespace("g"),
            live_since: 1,
            by,
        };
        let now = Instant::now();
        let mut arm = ArmedKillState::new();
        assert!(matches!(
            arm.trigger(group(ArmedBy::Ui), now),
            KillArmOutcome::Armed(_)
        ));
        assert!(matches!(
            arm.trigger(group(ArmedBy::Control), now),
            KillArmOutcome::Armed(_)
        ));
        assert!(matches!(
            arm.trigger(group(ArmedBy::Control), now),
            KillArmOutcome::Confirmed(_)
        ));
    }

    #[test]
    fn arm_confirm_expiry_rearm_and_cancel_lifecycle() {
        let t0 = Instant::now();
        let mut state = ArmedKillState::new();
        assert!(!state.is_active(t0));
        assert_eq!(state.window_progress(WindowId(1), t0), 0.0);
        assert_eq!(state.next_deadline(), None);

        // First press arms window 1 with full progress (1.0 -> depleting over 3s).
        assert_eq!(
            state.trigger(ArmedKillTarget::Window(WindowId(1)), t0),
            KillArmOutcome::Armed(ArmedKillTarget::Window(WindowId(1)))
        );
        assert!(state.is_active(t0));
        assert!(state.is_window_armed(t0, |_, _| false));
        assert!((state.window_progress(WindowId(1), t0) - 1.0).abs() < 1e-4);
        assert_eq!(state.window_progress(WindowId(2), t0), 0.0);
        assert_eq!(state.remaining_secs_ceil(t0), Some(3));

        // Halfway through 3s window: progress ~0.5, remaining ceil = 2s.
        let t_mid = t0 + Duration::from_millis(1500);
        assert!((state.window_progress(WindowId(1), t_mid) - 0.5).abs() < 1e-3);
        assert_eq!(state.remaining_secs_ceil(t_mid), Some(2));
        assert!(!state.expire_if_due(t_mid));

        // Switching trigger to a different window re-arms the new target instead of confirming.
        assert_eq!(
            state.trigger(ArmedKillTarget::Window(WindowId(2)), t_mid),
            KillArmOutcome::Armed(ArmedKillTarget::Window(WindowId(2)))
        );
        assert_eq!(state.window_progress(WindowId(1), t_mid), 0.0);
        assert!((state.window_progress(WindowId(2), t_mid) - 1.0).abs() < 1e-4);

        // Second press on the same armed window within 3s confirms and disarms.
        let t_confirm = t_mid + Duration::from_millis(500);
        assert_eq!(
            state.trigger(ArmedKillTarget::Window(WindowId(2)), t_confirm),
            KillArmOutcome::Confirmed(ArmedKillTarget::Window(WindowId(2)))
        );
        assert!(!state.is_active(t_confirm));
        assert_eq!(state.next_deadline(), None);

        // Expiry past 3s clears armed state cleanly; pressing after expiry re-arms instead of confirming.
        let t1 = t_confirm + Duration::from_secs(1);
        assert_eq!(
            state.trigger(ArmedKillTarget::Window(WindowId(3)), t1),
            KillArmOutcome::Armed(ArmedKillTarget::Window(WindowId(3)))
        );
        let t_expired = t1 + KILL_ARM_DURATION;
        assert_eq!(state.window_progress(WindowId(3), t_expired), 0.0);
        assert!(state.expire_if_due(t_expired));
        assert!(!state.expire_if_due(t_expired));
        assert_eq!(
            state.trigger(ArmedKillTarget::Window(WindowId(3)), t_expired),
            KillArmOutcome::Armed(ArmedKillTarget::Window(WindowId(3)))
        );

        // Focus change cancels armed window; hidden terminal target is unaffected by window focus.
        assert!(!state.cancel_if_focus_changed(Some(WindowId(3))));
        assert!(state.cancel_if_focus_changed(Some(WindowId(4))));
        assert!(!state.is_active(t_expired));

        let a = Target::namespace("a");
        let b = Target::namespace("b");
        let row = ArmedKillTarget::Terminal(a.clone(), "term-1".into());
        assert_eq!(
            state.trigger(row.clone(), t_expired),
            KillArmOutcome::Armed(row)
        );
        // Only an open terminal window drives the 3D slab animation; a hidden terminal stays on
        // the bounded countdown timer.
        assert!(state.is_window_armed(t_expired, |t, id| *t == a && id == "term-1"));
        assert!(!state.is_window_armed(t_expired, |_, _| false));
        assert!((state.terminal_progress(&a, "term-1", t_expired) - 1.0).abs() < 1e-4);
        // The same id in another group is a different terminal.
        assert_eq!(state.terminal_progress(&b, "term-1", t_expired), 0.0);
        assert_eq!(
            state.trigger(
                ArmedKillTarget::Terminal(b.clone(), "term-1".into()),
                t_expired
            ),
            KillArmOutcome::Armed(ArmedKillTarget::Terminal(b.clone(), "term-1".into()))
        );
        assert!(!state.cancel_if_focus_changed(Some(WindowId(9))));
        assert!(!state.cancel_target(&ArmedKillTarget::Terminal(a, "term-1".into())));
        assert!(state.cancel_target(&ArmedKillTarget::Terminal(b, "term-1".into())));
        assert!(!state.is_active(t_expired));
    }
}
