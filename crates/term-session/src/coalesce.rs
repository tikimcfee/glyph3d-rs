//! Frame-aware screen publication coalescing and mode-2026 synchronized-output gating.
//!
//! Leading-edge coalescing:
//! - Output arriving after a quiet spell (`>= interval` since the previous publish, or on the
//!   very first update) publishes **immediately** so a keystroke's echo never waits on a timer.
//! - While output continues within `interval` (default `16 ms`, ~62.5 Hz), bytes feed into `Vt`
//!   in slices of at most `feed_quantum_bytes` (`16 KiB`) and publish once at each `interval`
//!   boundary, keeping the publish rate strictly bounded under `yes` or build-log floods.
//! - While DEC mode 2026 (`CSI ? 2026 h`, synchronized output) is active, publication waits for
//!   `CSI ? 2026 l` so partial mid-redraw frames never tear, bounded by `sync_timeout` (`1 s`)
//!   so a program killed mid-frame cannot freeze its display.
//! - After a resize, a program that redraws on `SIGWINCH` by clearing the screen in one write
//!   and repainting in a later one would show its cleared screen until the repaint lands (the
//!   text "flashes"). For `resize_redraw_max` after a resize, output is published only
//!   once it has been quiet for `resize_redraw_quiet`, and (the session's half,
//!   [`Coalescer::resize_hold_until`]) never while the screen is blank when it was not before
//!   the resize, so the last whole screen stays up until the redraw is done.

use std::time::{Duration, Instant};

/// Default minimum interval between two flood-time screen publications (~62.5 Hz).
pub const DEFAULT_COALESCE_INTERVAL: Duration = Duration::from_millis(16);

/// Maximum bytes fed into `Vt` under a single mutex lock before re-checking the coalescer clock
/// and letting `text()` readers step in (16 KiB, matching `attach_unix.go`).
pub const DEFAULT_FEED_QUANTUM_BYTES: usize = 16 * 1024;

/// Maximum time DEC mode 2026 (`SynchronizedOutput`) may hold back a dirty screen without seeing
/// `CSI ? 2026 l` (1 s, matching the DEC 2026 / Ghostty / kitty synchronized-update spec).
pub const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(1);

/// Settle window after a primary-screen resize that grew `cols` or `rows` before asking
/// `g3d-termd` for a single `REPAINT` to pull scrollback rows onto the enlarged screen (`35 ms`).
pub const DEFAULT_GROW_REPAINT_SETTLE: Duration = Duration::from_millis(35);

/// Quiet time after the last output, within [`DEFAULT_RESIZE_REDRAW_MAX`] of a resize, before a
/// redraw is taken as done and published (`20 ms`).
pub const DEFAULT_RESIZE_REDRAW_QUIET: Duration = Duration::from_millis(20);

/// How long after a resize output is held for quiet ([`DEFAULT_RESIZE_REDRAW_QUIET`]) at most:
/// past it, publication is the usual coalescing (`300 ms`: an agent's TUI can take that long to
/// repaint after clearing).
pub const DEFAULT_RESIZE_REDRAW_MAX: Duration = Duration::from_millis(300);

/// Per-terminal unread event-queue ceiling before backpressure pushes back to the socket (2 MiB).
pub const DEFAULT_INBOX_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Who tells a terminal's session that the screen it last handed over has been used, which is
/// what lets it hand over the next. There is no default: whoever makes a hub says which.
///
/// A screen moves from the program to the glass at most once per frame that shows it. The
/// session cannot know when that is; its consumer can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishPace {
    /// The host says so: it calls [`TerminalSession::frame_presented`] for each terminal a
    /// frame it presented has drawn. For hosts with a frame loop.
    ///
    /// [`TerminalSession::frame_presented`]: crate::TerminalSession::frame_presented
    Frames,
    /// Taking the news says so: [`TerminalSession::pump`] does it when it takes a screen. For
    /// consumers with no frame loop (tests, tools), whose pace is how fast they take.
    ///
    /// [`TerminalSession::pump`]: crate::TerminalSession::pump
    Taken,
}

/// Tunable parameters for per-session coalescing and queue bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoalescePolicy {
    pub interval: Duration,
    pub feed_quantum_bytes: usize,
    pub sync_timeout: Duration,
    pub grow_repaint_settle: Duration,
    pub inbox_max_bytes: usize,
    /// Quiet after output that ends a post-resize redraw hold (zero turns the hold off).
    pub resize_redraw_quiet: Duration,
    /// How long after a resize the redraw hold lasts at most.
    pub resize_redraw_max: Duration,
}

impl Default for CoalescePolicy {
    fn default() -> Self {
        Self {
            interval: DEFAULT_COALESCE_INTERVAL,
            feed_quantum_bytes: DEFAULT_FEED_QUANTUM_BYTES,
            sync_timeout: DEFAULT_SYNC_TIMEOUT,
            grow_repaint_settle: DEFAULT_GROW_REPAINT_SETTLE,
            inbox_max_bytes: DEFAULT_INBOX_MAX_BYTES,
            resize_redraw_quiet: DEFAULT_RESIZE_REDRAW_QUIET,
            resize_redraw_max: DEFAULT_RESIZE_REDRAW_MAX,
        }
    }
}

/// Decision returned by [`Coalescer::poll`] for the session worker loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishDecision {
    /// Nothing un-published; block indefinitely until new events arrive.
    Idle,
    /// Publish the current screen and metadata immediately.
    PublishNow,
    /// Hold publication and wake at `deadline` if no decisive event arrives sooner.
    WaitUntil(Instant),
}

/// Pure clock state machine deciding when a session thread publishes its `Screen`.
#[derive(Debug)]
pub struct Coalescer {
    policy: CoalescePolicy,
    dirty: bool,
    immediate: bool,
    last_publish: Option<Instant>,
    sync_deadline: Option<Instant>,
    /// End of the redraw hold a resize started, while it lasts.
    resize_hold_until: Option<Instant>,
    /// The last output not yet published, inside the redraw hold.
    held_output_at: Option<Instant>,
}

impl Coalescer {
    pub fn new(policy: CoalescePolicy) -> Self {
        Self {
            policy,
            dirty: false,
            immediate: false,
            last_publish: None,
            sync_deadline: None,
            resize_hold_until: None,
            held_output_at: None,
        }
    }

    pub fn policy(&self) -> CoalescePolicy {
        self.policy
    }

    /// Marks that terminal bytes or metadata changed since the last publish.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// The terminal was resized at `now`: the program's redraw is held until it goes quiet.
    pub fn note_resize(&mut self, now: Instant) {
        self.dirty = true;
        self.immediate = false;
        if !self.policy.resize_redraw_quiet.is_zero() {
            self.resize_hold_until = Some(now + self.policy.resize_redraw_max);
            self.held_output_at = None;
        }
    }

    /// While a resize's redraw hold lasts, its end: the session holds a screen the program has
    /// cleared (and not yet repainted) until then, whatever the quiet says.
    pub fn resize_hold_until(&self, now: Instant) -> Option<Instant> {
        self.resize_hold_until.filter(|&until| now < until)
    }

    /// The program wrote output at `now`.
    pub fn note_output(&mut self, now: Instant) {
        self.dirty = true;
        // Once live program output arrives after a `Repaint`/`Role`/`Theme`, the screen is no
        // longer that clean snapshot and must obey synchronized-output and resize holds.
        self.immediate = false;
        if self.resize_hold_until.is_some_and(|until| now < until) {
            self.held_output_at = Some(now);
        }
    }

    /// Marks an urgent boundary (`Exit`, `Closed`, or explicit view `Repaint`) that bypasses the
    /// normal 16 ms coalescing hold and mode-2026 hold.
    pub fn mark_immediate(&mut self) {
        self.dirty = true;
        self.immediate = true;
    }

    /// Evaluates whether the session should publish at `now`, given whether the emulator is
    /// currently inside DEC mode 2026 (`sync_output`).
    pub fn poll(&mut self, now: Instant, sync_output: bool) -> PublishDecision {
        if !self.dirty {
            self.sync_deadline = None;
            return PublishDecision::Idle;
        }

        if self.immediate {
            return PublishDecision::PublishNow;
        }

        if let Some(until) = self.resize_hold_until {
            if now >= until {
                self.resize_hold_until = None;
                self.held_output_at = None;
            }
        }

        if sync_output && !self.policy.sync_timeout.is_zero() {
            let deadline = *self
                .sync_deadline
                .get_or_insert_with(|| now + self.policy.sync_timeout);
            if now < deadline {
                return PublishDecision::WaitUntil(deadline);
            }
            // Safety timeout elapsed while `?2026h` stayed set: flush anyway and re-arm if more
            // bytes arrive under `?2026h`.
        } else {
            self.sync_deadline = None;
        }

        // A redraw after a resize: publish once its output has gone quiet, not mid-way (where
        // a program that clears first would show a blank screen). Checked after `sync_output` so
        // quiet time never tears open an active DEC 2026 frame or post-clear hold.
        if let Some(until) = self.resize_hold_until {
            if let Some(last) = self.held_output_at {
                let quiet_at = last + self.policy.resize_redraw_quiet;
                if now < quiet_at {
                    return PublishDecision::WaitUntil(quiet_at.min(until));
                }
                return PublishDecision::PublishNow;
            }
        }

        match self.last_publish {
            None => PublishDecision::PublishNow,
            Some(prev) => {
                let next_due = prev + self.policy.interval;
                if now >= next_due {
                    PublishDecision::PublishNow
                } else {
                    PublishDecision::WaitUntil(next_due)
                }
            }
        }
    }

    /// Whether an active synchronized-output hold has hit its `sync_timeout` safety ceiling at `now`.
    pub fn sync_timed_out(&self, now: Instant) -> bool {
        self.sync_deadline.is_some_and(|d| now >= d)
    }

    /// Records that a publish occurred (or was checked and found clean) at `now`.
    pub fn record_published(&mut self, now: Instant) {
        self.dirty = false;
        self.immediate = false;
        self.sync_deadline = None;
        self.held_output_at = None;
        self.last_publish = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_edge_fires_immediately_after_quiet_spell_and_coalesces_bursts() {
        let policy = CoalescePolicy::default();
        let mut coalescer = Coalescer::new(policy);
        let t0 = Instant::now();

        assert_eq!(coalescer.poll(t0, false), PublishDecision::Idle);

        // First byte after creation -> immediate leading-edge publish.
        coalescer.mark_dirty();
        assert_eq!(coalescer.poll(t0, false), PublishDecision::PublishNow);
        coalescer.record_published(t0);

        // Byte 3 ms later -> held until t0 + 16 ms.
        coalescer.mark_dirty();
        assert_eq!(
            coalescer.poll(t0 + Duration::from_millis(3), false),
            PublishDecision::WaitUntil(t0 + Duration::from_millis(16))
        );

        // At t0 + 16 ms -> trailing-edge publish fires.
        let t1 = t0 + Duration::from_millis(16);
        assert_eq!(coalescer.poll(t1, false), PublishDecision::PublishNow);
        coalescer.record_published(t1);

        // Quiet spell of 50 ms, then a keystroke echo -> immediate leading-edge publish!
        let t2 = t1 + Duration::from_millis(50);
        coalescer.mark_dirty();
        assert_eq!(coalescer.poll(t2, false), PublishDecision::PublishNow);
    }

    /// After a resize, a redraw that clears in one write and repaints in a later one is
    /// published once its output goes quiet, not between the two; the resized screen itself
    /// goes out at once, and past the hold window output coalesces as usual.
    #[test]
    fn a_redraw_after_a_resize_is_published_once_quiet_not_half_done() {
        let policy = CoalescePolicy {
            resize_redraw_max: Duration::from_millis(150),
            ..CoalescePolicy::default()
        };
        let quiet = policy.resize_redraw_quiet;
        let mut c = Coalescer::new(policy);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        // The resize itself: the resized screen (still the old text) publishes at once.
        c.note_resize(t0);
        assert_eq!(c.poll(t0, false), PublishDecision::PublishNow);
        c.record_published(t0);

        // The program clears at 30 ms (past the usual 16 ms interval, so it would go out
        // at once) and repaints at 40 ms: held until 20 ms after the repaint.
        c.note_output(ms(30));
        assert_eq!(
            c.poll(ms(30), false),
            PublishDecision::WaitUntil(ms(30) + quiet)
        );
        c.note_output(ms(40));
        assert_eq!(
            c.poll(ms(45), false),
            PublishDecision::WaitUntil(ms(40) + quiet)
        );
        assert_eq!(c.poll(ms(40) + quiet, false), PublishDecision::PublishNow);
        c.record_published(ms(60));

        // Output that never goes quiet is published at the hold's end at the latest.
        for n in (70..150).step_by(10) {
            c.note_output(ms(n));
        }
        assert_eq!(c.poll(ms(145), false), PublishDecision::WaitUntil(ms(150)));
        assert_eq!(c.poll(ms(150), false), PublishDecision::PublishNow);
        c.record_published(ms(150));

        // Past the hold: a keystroke's echo after a quiet spell publishes at once again.
        c.note_output(ms(300));
        assert_eq!(c.poll(ms(300), false), PublishDecision::PublishNow);
    }

    #[test]
    fn synchronized_output_holds_mid_frame_until_end_or_timeout() {
        let policy = CoalescePolicy::default();
        let mut coalescer = Coalescer::new(policy);
        let t0 = Instant::now();

        // Program starts `?2026h` and clears screen: held even though we were quiet!
        coalescer.mark_dirty();
        assert_eq!(
            coalescer.poll(t0, true),
            PublishDecision::WaitUntil(t0 + policy.sync_timeout)
        );

        // 4 ms later program finishes drawing and sends `?2026l` -> publishes whole frame at once!
        let t_done = t0 + Duration::from_millis(4);
        assert_eq!(coalescer.poll(t_done, false), PublishDecision::PublishNow);
        coalescer.record_published(t_done);

        // If a program hangs with `?2026h` left on past `sync_timeout`, safety timeout flushes.
        let t_hang = t_done + Duration::from_millis(30);
        coalescer.mark_dirty();
        assert_eq!(
            coalescer.poll(t_hang, true),
            PublishDecision::WaitUntil(t_hang + policy.sync_timeout)
        );
        assert!(!coalescer.sync_timed_out(t_hang));
        assert_eq!(
            coalescer.poll(t_hang + policy.sync_timeout, true),
            PublishDecision::PublishNow
        );
        assert!(coalescer.sync_timed_out(t_hang + policy.sync_timeout));
        coalescer.record_published(t_hang + policy.sync_timeout);
        assert!(!coalescer.sync_timed_out(t_hang + policy.sync_timeout));
    }

    /// Reproduces the live `agy` fullscreen flash (`app.trace`): `termd` pushes a
    /// primary-grow `Event::Repaint` (`mark_immediate`) right after `Event::Size`,
    /// and program output arrives in the same batch (clearing the screen so the
    /// worker holds publication until the resize hold ends without calling
    /// `record_published`). The stale `immediate` flag must NOT survive
    /// `note_output` and bypass an open DEC 2026 sync frame once the resize hold
    /// expires.
    #[test]
    fn repaint_followed_by_output_clears_immediate_so_sync_frame_holds() {
        let policy = CoalescePolicy::default();
        let mut c = Coalescer::new(policy);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        c.note_resize(t0);
        assert_eq!(c.poll(ms(3), false), PublishDecision::PublishNow);
        c.record_published(ms(3));

        // Same-batch post-resize Repaint followed immediately by program Output:
        // session holds because screen text dropped < 40%, so record_published is
        // not called.
        c.mark_immediate();
        c.note_output(ms(5));

        // Just after resize_redraw_max expires, program starts a DEC 2026 sync
        // frame (`sync_output = true`). Publication must wait for `?2026l`.
        let t_sync = t0 + policy.resize_redraw_max + Duration::from_millis(3);
        c.note_output(t_sync);
        assert_eq!(
            c.poll(t_sync, true),
            PublishDecision::WaitUntil(t_sync + policy.sync_timeout),
            "stale immediate from earlier Repaint must not bypass active DEC 2026 sync frame"
        );
    }

    /// Reaching `resize_redraw_quiet` inside a resize hold must never bypass an
    /// active DEC 2026 sync frame or `clear_awaits_frame` hold.
    #[test]
    fn resize_quiet_never_bypasses_active_sync_output() {
        let policy = CoalescePolicy::default();
        let mut c = Coalescer::new(policy);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        c.note_resize(t0);
        assert_eq!(c.poll(t0, false), PublishDecision::PublishNow);
        c.record_published(t0);

        // Output arrives with sync_output active and stays quiet longer than
        // resize_redraw_quiet (20 ms) while still inside resize_redraw_max.
        c.note_output(ms(10));
        let past_quiet = ms(10) + policy.resize_redraw_quiet + Duration::from_millis(5);
        assert_eq!(
            c.poll(past_quiet, true),
            PublishDecision::WaitUntil(past_quiet + policy.sync_timeout),
            "resize_redraw_quiet must not publish mid-sync-frame"
        );

        // Once the sync frame ends (`sync_output = false`), quiet has elapsed so it publishes.
        assert_eq!(c.poll(past_quiet, false), PublishDecision::PublishNow);
    }
}
