//! Pure, platform-neutral silence-supervision policy for desktop idle/DPMS inhibition across
//! `1..N` monitor streams inside one ephemeral `g3d-desk` worker.
//!
//! Model:
//! - On stream start, inhibition is acquired immediately so an active viewer never loses capture
//!   to idle auto-lock or DPMS sleep.
//! - Brief workspace switches (`Visibility(false)` shorter than [`IdleInhibitGrace::hidden`]) stay
//!   inhibited so monitors do not bounce into DPMS sleep and force multi-second DisplayPort wake
//!   stalls on return.
//! - After continuous silence across **every** connected monitor — either hidden for
//!   [`IdleInhibitGrace::hidden`] (default 10 min) or visible with zero remote user input for
//!   [`IdleInhibitGrace::visible_idle`] (default 30 min) — inhibition is released so monitors can
//!   sleep and run hardware panel refresh normally.
//! - Returning to the pane (`Visibility(true)`) or interacting with a visible pane (`Input`,
//!   `PointerDelta`, `PointerMode`) immediately marks inhibition needed again so the host wakes
//!   and re-acquires cookies.

use std::time::{Duration, Instant};

/// Default grace window (10 minutes) before releasing desktop idle/DPMS inhibition once all
/// monitor streams are hidden (`Visibility(false)`).
pub const DEFAULT_HIDDEN_INHIBIT_GRACE_SECS: u64 = 10 * 60;

/// Default silence window (30 minutes) before releasing desktop idle/DPMS inhibition when a
/// monitor stream remains visible (`Visibility(true)`) with zero remote user input.
pub const DEFAULT_VISIBLE_IDLE_GRACE_SECS: u64 = 30 * 60;

/// Silence-supervision grace windows for `g3d-desk`'s desktop idle/DPMS inhibitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleInhibitGrace {
    /// Time all streams may remain `Visibility(false)` before releasing inhibition (`Duration::ZERO`
    /// releases immediately on `Visibility(false)`).
    pub hidden: Duration,
    /// Time a visible stream may remain without remote user input before releasing inhibition
    /// (`None` holds inhibition indefinitely while visible).
    pub visible_idle: Option<Duration>,
}

impl Default for IdleInhibitGrace {
    fn default() -> Self {
        Self::from_secs(
            DEFAULT_HIDDEN_INHIBIT_GRACE_SECS,
            DEFAULT_VISIBLE_IDLE_GRACE_SECS,
        )
    }
}

impl IdleInhibitGrace {
    /// Construct grace windows from CLI second counts (`visible_idle_secs == 0` disables the
    /// visible-idle cutoff; `hidden_secs == 0` releases immediately when hidden).
    #[must_use]
    pub const fn from_secs(hidden_secs: u64, visible_idle_secs: u64) -> Self {
        Self {
            hidden: Duration::from_secs(hidden_secs),
            visible_idle: if visible_idle_secs == 0 {
                None
            } else {
                Some(Duration::from_secs(visible_idle_secs))
            },
        }
    }
}

/// Platform-neutral sink notified by `run_desk_session` / `run_multi_monitor_desk_worker` when
/// per-monitor connection, visibility, or remote user input events occur.
pub trait ActivityObserver: Send + Sync {
    /// Monitor stream `monitor_idx` became active (connected to a viewer).
    fn on_monitor_connected(&self, monitor_idx: usize);
    /// Monitor stream `monitor_idx` ended.
    fn on_monitor_disconnected(&self, monitor_idx: usize);
    /// Viewer reported pane visibility change for `monitor_idx`.
    fn on_visibility(&self, monitor_idx: usize, visible: bool);
    /// Viewer delivered genuine remote user input for `monitor_idx`.
    fn on_input(&self, monitor_idx: usize);
}

#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "platform-neutral silence-supervision state machine (wired on Linux; macOS inhibitor lands in Phase 3)"
    )
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldDeadline {
    Until(Instant),
    Indefinite,
}

impl HoldDeadline {
    fn max(self, other: Self) -> Self {
        match (self, other) {
            (Self::Indefinite, _) | (_, Self::Indefinite) => Self::Indefinite,
            (Self::Until(a), Self::Until(b)) => Self::Until(a.max(b)),
        }
    }
}

/// Result of evaluating [`MultiMonitorIdlePolicy::evaluate`] at timestamp `now`.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "platform-neutral silence-supervision state machine (wired on Linux; macOS inhibitor lands in Phase 3)"
    )
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleEval {
    /// Whether desktop idle/DPMS inhibition should currently be held.
    pub should_inhibit: bool,
    /// Next instant at which [`Self::should_inhibit`] may flip to `false` (`None` when either
    /// already uninhibited or held indefinitely while visible).
    pub next_deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct MonitorActivity {
    connected: bool,
    visible: bool,
    hidden_since: Option<Instant>,
    last_activity: Instant,
}

/// Pure multi-monitor silence-supervision state machine (explicit `Instant` inputs, zero timers).
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "platform-neutral silence-supervision state machine (wired on Linux; macOS inhibitor lands in Phase 3)"
    )
)]
#[derive(Debug)]
pub struct MultiMonitorIdlePolicy {
    grace: IdleInhibitGrace,
    monitors: Vec<MonitorActivity>,
    inhibited: bool,
}

#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "platform-neutral silence-supervision state machine (wired on Linux; macOS inhibitor lands in Phase 3)"
    )
)]
impl MultiMonitorIdlePolicy {
    /// Create a policy starting with Monitor `0` connected, visible, and inhibited at `now`.
    #[must_use]
    pub fn new(grace: IdleInhibitGrace, now: Instant) -> Self {
        Self {
            grace,
            monitors: vec![MonitorActivity {
                connected: true,
                visible: true,
                hidden_since: None,
                last_activity: now,
            }],
            inhibited: true,
        }
    }

    fn ensure_monitor(&mut self, idx: usize, now: Instant) -> &mut MonitorActivity {
        if idx >= self.monitors.len() {
            self.monitors.resize(
                idx + 1,
                MonitorActivity {
                    connected: false,
                    visible: false,
                    hidden_since: None,
                    last_activity: now,
                },
            );
        }
        &mut self.monitors[idx]
    }

    /// Record whether the concrete inhibitor backend currently holds (or last applied) inhibition.
    pub fn set_inhibited(&mut self, inhibited: bool) {
        self.inhibited = inhibited;
    }

    /// Last inhibition state applied by the concrete backend.
    #[cfg(test)]
    #[must_use]
    pub const fn is_inhibited(&self) -> bool {
        self.inhibited
    }

    /// Mark `idx` connected and visible at `now`. Returns `true` when the supervisor should wake.
    pub fn on_monitor_connected(&mut self, idx: usize, now: Instant) -> bool {
        let m = self.ensure_monitor(idx, now);
        m.connected = true;
        m.visible = true;
        m.hidden_since = None;
        m.last_activity = now;
        !self.inhibited
    }

    /// Mark `idx` disconnected at `now`. Returns `true` when the supervisor should wake (removing
    /// an active monitor may bring the remaining silence deadline earlier or make it due now).
    pub fn on_monitor_disconnected(&mut self, idx: usize, _now: Instant) -> bool {
        if let Some(m) = self.monitors.get_mut(idx) {
            m.connected = false;
            m.visible = false;
            m.hidden_since = None;
        }
        self.inhibited
    }

    /// Record a viewer `Visibility { visible }` update for `idx` at `now`. Returns `true` when the
    /// supervisor should wake (either to immediately re-acquire on reveal or to arm the shorter
    /// hidden grace deadline).
    ///
    /// Callers join the session's control-reader thread before calling
    /// [`Self::on_monitor_disconnected`], so a late `on_visibility` cannot resurrect a closed
    /// monitor.
    pub fn on_visibility(&mut self, idx: usize, visible: bool, now: Instant) -> bool {
        let m = self.ensure_monitor(idx, now);
        m.connected = true;
        if visible {
            m.visible = true;
            m.hidden_since = None;
            m.last_activity = now;
            !self.inhibited
        } else {
            if m.visible || m.hidden_since.is_none() {
                m.hidden_since = Some(now);
            }
            m.visible = false;
            self.inhibited
        }
    }

    /// Record remote user input for `idx` at `now`.
    ///
    /// Returns `true` strictly when the supervisor must wake immediately (visible pane waking from
    /// an expired visible-idle release). While already inhibited, returns `false` so high-rate
    /// pointer/key traffic triggers zero condvar wakeups.
    pub fn on_input(&mut self, idx: usize, now: Instant) -> bool {
        let m = self.ensure_monitor(idx, now);
        if !m.connected || !m.visible {
            return false;
        }
        m.last_activity = now;
        !self.inhibited
    }

    fn monitor_deadline(&self, m: &MonitorActivity, now: Instant) -> HoldDeadline {
        let checked_until = |base: Instant, dur: Duration| -> HoldDeadline {
            base.checked_add(dur)
                .map_or(HoldDeadline::Indefinite, HoldDeadline::Until)
        };
        if m.visible {
            match self.grace.visible_idle {
                Some(idle) => checked_until(m.last_activity, idle),
                None => HoldDeadline::Indefinite,
            }
        } else {
            let hidden_until = checked_until(m.hidden_since.unwrap_or(now), self.grace.hidden);
            match self.grace.visible_idle {
                Some(idle) => {
                    let idle_until = checked_until(m.last_activity, idle);
                    match (hidden_until, idle_until) {
                        (HoldDeadline::Until(a), HoldDeadline::Until(b)) => {
                            HoldDeadline::Until(a.min(b))
                        }
                        (HoldDeadline::Until(t), HoldDeadline::Indefinite)
                        | (HoldDeadline::Indefinite, HoldDeadline::Until(t)) => {
                            HoldDeadline::Until(t)
                        }
                        (HoldDeadline::Indefinite, HoldDeadline::Indefinite) => {
                            HoldDeadline::Indefinite
                        }
                    }
                }
                None => hidden_until,
            }
        }
    }

    /// Evaluate desired inhibition state and next supervision deadline at `now`.
    #[must_use]
    pub fn evaluate(&self, now: Instant) -> IdleEval {
        let mut combined: Option<HoldDeadline> = None;
        for m in self.monitors.iter().filter(|m| m.connected) {
            let d = self.monitor_deadline(m, now);
            combined = Some(match combined {
                Some(cur) => cur.max(d),
                None => d,
            });
        }
        match combined {
            None => IdleEval {
                should_inhibit: false,
                next_deadline: None,
            },
            Some(HoldDeadline::Indefinite) => IdleEval {
                should_inhibit: true,
                next_deadline: None,
            },
            Some(HoldDeadline::Until(until)) => {
                if now < until {
                    IdleEval {
                        should_inhibit: true,
                        next_deadline: Some(until),
                    }
                } else {
                    IdleEval {
                        should_inhibit: false,
                        next_deadline: None,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn short_workspace_hide_does_not_bounce_and_long_hide_releases_then_wakes_on_reveal() {
        let t0 = Instant::now();
        let mut policy = MultiMonitorIdlePolicy::new(IdleInhibitGrace::from_secs(600, 1800), t0);

        // Fresh connect holds until t0 + 30m.
        let ev0 = policy.evaluate(t0);
        assert!(ev0.should_inhibit);
        assert_eq!(ev0.next_deadline, Some(t0 + secs(1800)));

        // Typing at t+5m while inhibited does NOT wake the condvar, but extends deadline to t+35m.
        assert!(!policy.on_input(0, t0 + secs(300)));
        assert_eq!(
            policy.evaluate(t0 + secs(300)).next_deadline,
            Some(t0 + secs(2100))
        );

        // Hide at t+6m -> wakes supervisor once to arm shorter 10m hidden deadline (t+16m).
        assert!(policy.on_visibility(0, false, t0 + secs(360)));
        let ev_short = policy.evaluate(t0 + secs(600)); // 4m hidden (< 10m)
        assert!(ev_short.should_inhibit);
        assert_eq!(ev_short.next_deadline, Some(t0 + secs(960)));

        // Returning before 10m (t+9m) keeps inhibition continuous with zero release/re-acquire.
        assert!(!policy.on_visibility(0, true, t0 + secs(540)));
        assert!(policy.evaluate(t0 + secs(540)).should_inhibit);

        // Hide again at t+10m and forget -> releases cleanly at t+20m.
        assert!(policy.on_visibility(0, false, t0 + secs(600)));
        assert!(policy.evaluate(t0 + secs(1199)).should_inhibit);
        let ev_rel = policy.evaluate(t0 + secs(1200));
        assert!(!ev_rel.should_inhibit);
        assert_eq!(ev_rel.next_deadline, None);
        policy.set_inhibited(false);

        // Stray input while hidden does NOT wake.
        assert!(!policy.on_input(0, t0 + secs(1500)));
        assert!(!policy.evaluate(t0 + secs(1500)).should_inhibit);

        // Returning 2 hours later immediately wakes and re-inhibits for another 30m.
        let t_ret = t0 + secs(7200);
        assert!(policy.on_visibility(0, true, t_ret));
        let ev_back = policy.evaluate(t_ret);
        assert!(ev_back.should_inhibit);
        assert_eq!(ev_back.next_deadline, Some(t_ret + secs(1800)));
    }

    #[test]
    fn visible_idle_releases_after_grace_and_wakes_immediately_on_remote_input() {
        let t0 = Instant::now();
        let mut policy = MultiMonitorIdlePolicy::new(IdleInhibitGrace::from_secs(600, 1800), t0);

        // No input for 29m59s: still inhibited.
        assert!(policy.evaluate(t0 + secs(1799)).should_inhibit);
        // At 30m: releases.
        assert!(!policy.evaluate(t0 + secs(1800)).should_inhibit);
        policy.set_inhibited(false);

        // Input at 45m wakes immediately and extends to 75m.
        let t_in = t0 + secs(2700);
        assert!(policy.on_input(0, t_in));
        let ev = policy.evaluate(t_in);
        assert!(ev.should_inhibit);
        assert_eq!(ev.next_deadline, Some(t_in + secs(1800)));
    }

    #[test]
    fn hiding_near_visible_idle_ceiling_does_not_extend_past_visible_idle_limit() {
        let t0 = Instant::now();
        let mut policy = MultiMonitorIdlePolicy::new(IdleInhibitGrace::from_secs(600, 1800), t0);

        // Visible idle for 28m, then hidden: only 2m remain (not 10m).
        assert!(policy.on_visibility(0, false, t0 + secs(1680)));
        assert_eq!(
            policy.evaluate(t0 + secs(1680)).next_deadline,
            Some(t0 + secs(1800))
        );
        assert!(!policy.evaluate(t0 + secs(1800)).should_inhibit);
    }

    #[test]
    fn zero_grace_flags_support_immediate_hidden_release_and_indefinite_visible_hold() {
        let t0 = Instant::now();
        let mut policy = MultiMonitorIdlePolicy::new(IdleInhibitGrace::from_secs(0, 0), t0);

        // Indefinite hold while visible (no deadline).
        let ev_vis = policy.evaluate(t0 + secs(86_400));
        assert!(ev_vis.should_inhibit);
        assert_eq!(ev_vis.next_deadline, None);

        // Immediate release when hidden (`hidden_secs == 0`).
        assert!(policy.on_visibility(0, false, t0 + secs(86_400)));
        assert!(!policy.evaluate(t0 + secs(86_400)).should_inhibit);
    }

    #[test]
    fn multi_monitor_holds_while_any_monitor_is_active_and_releases_when_it_disconnects() {
        let t0 = Instant::now();
        let mut policy = MultiMonitorIdlePolicy::new(IdleInhibitGrace::from_secs(600, 1800), t0);
        assert!(!policy.on_monitor_connected(1, t0));

        // Monitor 0 hides at t0 (deadline t0+10m), Monitor 1 stays active at t0+8m (deadline t0+38m).
        assert!(policy.on_visibility(0, false, t0));
        assert!(!policy.on_input(1, t0 + secs(480)));
        let ev = policy.evaluate(t0 + secs(720)); // past mon[0]'s 10m hidden grace!
        assert!(ev.should_inhibit);
        assert_eq!(ev.next_deadline, Some(t0 + secs(2280)));

        // Monitor 1 disconnects at t0+12m -> mon[0] is already past its 10m hidden grace, so release now!
        assert!(policy.on_monitor_disconnected(1, t0 + secs(720)));
        assert!(!policy.evaluate(t0 + secs(720)).should_inhibit);
        assert!(policy.is_inhibited()); // until supervisor applies release
    }

    #[test]
    fn huge_grace_durations_never_overflow_instant() {
        let t0 = Instant::now();
        let mut policy =
            MultiMonitorIdlePolicy::new(IdleInhibitGrace::from_secs(u64::MAX, u64::MAX), t0);
        let ev_vis = policy.evaluate(t0);
        assert!(ev_vis.should_inhibit);
        assert_eq!(ev_vis.next_deadline, None);

        assert!(policy.on_visibility(0, false, t0));
        let ev_hid = policy.evaluate(t0);
        assert!(ev_hid.should_inhibit);
        assert_eq!(ev_hid.next_deadline, None);
    }
}
