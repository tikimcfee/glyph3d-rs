//! When a session publishes its latest screen into the mailbox slot, and the holds that keep a
//! half-drawn screen back.
//!
//! - Latest-wins mailbox: whenever no hold applies, the session publishes its latest screen
//!   directly into the shared slot, overwriting any un-pumped screen without waiting for a
//!   renderer present callback. Pacing is handled upstream by `g3d-termd` protocol 1.15's
//!   leading-edge `pace_hz` token bucket + IO sliding window (`FRAME_ACK`), and downstream by the
//!   compositor's per-output VSync loop.
//! - What is not screen content (a bell, a title, the terminal's state, a clipboard write)
//!   publishes immediately even while a hold keeps the screen back.
//! - Holds that keep a half-drawn screen back:
//!   - While DEC mode 2026 (`CSI ? 2026 h`, synchronized output) is active, the screen waits
//!     for `CSI ? 2026 l` so partial mid-redraw frames never tear, bounded by `sync_timeout`
//!     (`1 s`) so a program killed mid-frame cannot freeze its display.
//!   - After a resize, a program that redraws on `SIGWINCH` by clearing the screen in one write
//!     and repainting in a later one would show its cleared screen until the repaint lands
//!     (the text "flashes"). For `resize_redraw_max` after a resize, unframed output is published
//!     only once output has been quiet for `resize_redraw_quiet`, and never while it is blank
//!     when it was not before the resize (the session says so at each [`Coalescer::poll`]), so
//!     the last whole screen stays up until the redraw is done. A completed atomic DEC mode 2026
//!     synchronized update (`?2026h ... ?2026l`) already declares a whole frame boundary, so it
//!     skips the `resize_redraw_quiet` wait while still honoring `blank_since_resize` and
//!     `clear_awaits_frame`.

use std::time::{Duration, Instant};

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

/// Tunable parameters for per-session coalescing and queue bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoalescePolicy {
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
    /// Publish only non-screen metadata now while the screen remains held (or unchanged).
    PublishMeta,
    /// Hold screen publication and wake at `deadline` if no decisive event arrives sooner.
    WaitUntil(Instant),
}

/// The state machine deciding when a session thread publishes its `Screen`: what is
/// unpublished and which anti-tear holds currently apply.
#[derive(Debug)]
pub struct Coalescer {
    policy: CoalescePolicy,
    /// The screen changed since it was last published.
    dirty_screen: bool,
    /// Something that is not screen content changed since it was last published.
    dirty_meta: bool,
    immediate: bool,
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
            dirty_screen: false,
            dirty_meta: false,
            immediate: false,
            sync_deadline: None,
            resize_hold_until: None,
            held_output_at: None,
        }
    }

    pub fn policy(&self) -> CoalescePolicy {
        self.policy
    }

    /// Something that is not screen content changed since the last publish (a bell, a title,
    /// the terminal's state, a clipboard write, who owns the terminal): it is published at
    /// once, whatever holds the screen back, and without the screen.
    pub fn mark_dirty(&mut self) {
        self.dirty_meta = true;
    }

    /// The terminal was resized at `now`: the program's redraw is held until it goes quiet.
    pub fn note_resize(&mut self, now: Instant) {
        self.dirty_screen = true;
        self.immediate = false;
        if !self.policy.resize_redraw_quiet.is_zero() {
            self.resize_hold_until = Some(now + self.policy.resize_redraw_max);
            self.held_output_at = None;
        }
    }

    /// The screen changed for a reason that is not output and not a boundary (the terminal is
    /// shown again): it is handed over when there is room, like output.
    pub fn mark_screen_dirty(&mut self) {
        self.dirty_screen = true;
    }

    /// The program wrote output at `now`.
    pub fn note_output(&mut self, now: Instant) {
        self.dirty_screen = true;
        // Once live program output arrives after a `Repaint`/`Role`/`Theme`, the screen is no
        // longer that clean snapshot and must obey synchronized-output and resize holds. (What
        // was marked with it that is not screen content stays unpublished and goes out without
        // room: `dirty_meta`.)
        self.immediate = false;
        if self.resize_hold_until.is_some_and(|until| now < until) {
            self.held_output_at = Some(now);
        }
    }

    /// The program completed an atomic DEC mode 2026 synchronized update (`?2026h ... ?2026l`).
    ///
    /// Because a closed synchronized update already marks a complete frame boundary, it does not
    /// arm the post-resize quiet delay (`resize_redraw_quiet`) and clears any pending quiet delay
    /// from earlier unframed output. Active synchronized updates, `clear_awaits_frame`, and
    /// `blank_since_resize` (while `resize_hold_until` remains active) still apply as usual.
    pub fn note_sync_frame_completed(&mut self) {
        self.dirty_screen = true;
        self.immediate = false;
        self.held_output_at = None;
    }

    /// Marks a boundary of the screen itself (a whole screen from the daemon, the end of the
    /// program, the terminal closing, the connection going or coming back, a new theme): the
    /// screen goes now, waiting for no hold. Not for news that is not screen content, however
    /// urgent: that is [`Self::mark_dirty`], which nothing holds back either.
    pub fn mark_immediate(&mut self) {
        self.dirty_screen = true;
        self.dirty_meta = true;
        self.immediate = true;
    }

    /// Evaluates whether the session should publish at `now`, given whether the emulator is
    /// currently inside DEC mode 2026 (`sync_output`). `blank_since_resize` is asked only inside
    /// the hold a resize started: whether the screen is blank now when it was not before the
    /// resize.
    pub fn poll(
        &mut self,
        now: Instant,
        sync_output: bool,
        blank_since_resize: impl FnOnce() -> bool,
    ) -> PublishDecision {
        if !self.dirty_screen && !self.dirty_meta {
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

        // Only what is not screen content is unpublished: it goes, alone. It waits for
        // nothing, and the screen is not touched.
        if !self.dirty_screen {
            return PublishDecision::PublishMeta;
        }

        match self.held_until(now, sync_output, blank_since_resize) {
            None => PublishDecision::PublishNow,
            Some(until) => {
                if self.dirty_meta {
                    PublishDecision::PublishMeta
                } else {
                    PublishDecision::WaitUntil(until)
                }
            }
        }
    }

    /// For a terminal that is not shown: whatever is unpublished is published now. What is
    /// not screen content goes to the host; the screen is handed to nobody (the session
    /// publishes none for a hidden terminal) and goes when it is shown again. No hold is
    /// started or kept: its bound would run out waiting for a redraw nobody is sent, and
    /// running out says something about the program that is not true.
    pub fn poll_unshown(&mut self) -> PublishDecision {
        self.sync_deadline = None;
        if self.dirty_screen || self.dirty_meta {
            PublishDecision::PublishNow
        } else {
            PublishDecision::Idle
        }
    }

    /// With room for the screen: until when a hold keeps it back, if one does.
    fn held_until(
        &mut self,
        now: Instant,
        sync_output: bool,
        blank_since_resize: impl FnOnce() -> bool,
    ) -> Option<Instant> {
        if sync_output && !self.policy.sync_timeout.is_zero() {
            let deadline = *self
                .sync_deadline
                .get_or_insert_with(|| now + self.policy.sync_timeout);
            if now < deadline {
                return Some(deadline);
            }
            // Safety timeout elapsed while `?2026h` stayed set: flush anyway and re-arm if more
            // bytes arrive under `?2026h`.
        } else {
            self.sync_deadline = None;
        }

        // A redraw after a resize: publish once its output has gone quiet, not mid-way (where
        // a program that clears first would show a blank screen), and not a screen the program
        // has cleared and not yet repainted. Checked after `sync_output` so quiet time never
        // tears open an active DEC 2026 frame or post-clear hold.
        let until = self.resize_hold_until?;
        if let Some(last) = self.held_output_at {
            let quiet_at = last + self.policy.resize_redraw_quiet;
            if now < quiet_at {
                return Some(quiet_at.min(until));
            }
        }
        blank_since_resize().then_some(until)
    }

    /// Whether an active synchronized-output hold has hit its `sync_timeout` safety ceiling at `now`.
    pub fn sync_timed_out(&self, now: Instant) -> bool {
        self.sync_deadline.is_some_and(|d| now >= d)
    }

    /// Records that a publish occurred (or was checked and found clean).
    pub fn record_published(&mut self) {
        self.dirty_screen = false;
        self.dirty_meta = false;
        self.immediate = false;
        self.sync_deadline = None;
        self.held_output_at = None;
    }

    /// Records that what is not screen content was published ([`PublishDecision::PublishMeta`]):
    /// the screen is still to come.
    pub fn record_meta_published(&mut self) {
        self.dirty_meta = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unheld_output_publishes_immediately_as_latest_wins_mailbox() {
        let mut c = Coalescer::new(CoalescePolicy::default());
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        assert_eq!(c.poll(t0, false, || false), PublishDecision::Idle);

        // Output publishes immediately (latest-wins: no consumer room gate).
        c.note_output(t0);
        assert_eq!(c.poll(t0, false, || false), PublishDecision::PublishNow);
        c.record_published();

        // Back-to-back output also publishes immediately without waiting on a frame present.
        c.note_output(ms(3));
        assert_eq!(c.poll(ms(3), false, || false), PublishDecision::PublishNow);
        c.record_published();
        assert_eq!(c.poll(ms(3), false, || false), PublishDecision::Idle);
    }

    /// No hold keeps back what is not screen content.
    #[test]
    fn a_hold_does_not_keep_back_what_is_not_screen_content() {
        let policy = CoalescePolicy::default();
        let t0 = Instant::now();
        let held = PublishDecision::WaitUntil(t0 + policy.sync_timeout);

        // A bell inside a synchronized update, with the screen held: the bell goes.
        let mut c = Coalescer::new(policy);
        c.note_output(t0);
        assert_eq!(c.poll(t0, true, || false), held);
        c.mark_dirty();
        assert_eq!(c.poll(t0, true, || false), PublishDecision::PublishMeta);
        c.record_meta_published();
        assert_eq!(c.poll(t0, true, || false), held);

        // A bell alone inside a synchronized update: nothing of the screen is waiting.
        let mut c = Coalescer::new(policy);
        c.mark_dirty();
        assert_eq!(c.poll(t0, true, || false), PublishDecision::PublishMeta);

        // A revealed terminal marks its screen dirty and publishes immediately when unheld.
        let mut c = Coalescer::new(policy);
        c.mark_screen_dirty();
        assert_eq!(c.poll(t0, false, || false), PublishDecision::PublishNow);
    }

    /// After a resize, a redraw that clears in one write and repaints in a later one is
    /// published once its output goes quiet, not between the two; the resized screen itself
    /// goes out at once, and past the hold window output publishes immediately again.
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
        assert_eq!(c.poll(t0, false, || false), PublishDecision::PublishNow);
        c.record_published();

        // The program clears at 30 ms and repaints at 40 ms: held until 20 ms after the repaint.
        c.note_output(ms(30));
        assert_eq!(
            c.poll(ms(30), false, || false),
            PublishDecision::WaitUntil(ms(30) + quiet)
        );
        c.note_output(ms(40));
        assert_eq!(
            c.poll(ms(45), false, || false),
            PublishDecision::WaitUntil(ms(40) + quiet)
        );
        assert_eq!(
            c.poll(ms(40) + quiet, false, || true),
            PublishDecision::WaitUntil(ms(150))
        );
        assert_eq!(
            c.poll(ms(40) + quiet, false, || false),
            PublishDecision::PublishNow
        );
        c.record_published();

        // Output that never goes quiet is published at the hold's end at the latest.
        for n in (70..150).step_by(10) {
            c.note_output(ms(n));
        }
        assert_eq!(
            c.poll(ms(145), false, || false),
            PublishDecision::WaitUntil(ms(150))
        );
        assert_eq!(
            c.poll(ms(150), false, || panic!("past hold: not asked")),
            PublishDecision::PublishNow
        );
        c.record_published();

        // Past the hold: a keystroke's echo publishes at once again.
        c.note_output(ms(300));
        assert_eq!(
            c.poll(ms(300), false, || false),
            PublishDecision::PublishNow
        );
    }

    #[test]
    fn synchronized_output_holds_mid_frame_until_end_or_timeout() {
        let policy = CoalescePolicy::default();
        let mut coalescer = Coalescer::new(policy);
        let t0 = Instant::now();

        // Program starts `?2026h` and clears screen: held!
        coalescer.note_output(t0);
        assert_eq!(
            coalescer.poll(t0, true, || false),
            PublishDecision::WaitUntil(t0 + policy.sync_timeout)
        );

        // 4 ms later program finishes drawing and sends `?2026l` -> publishes whole frame at once!
        let t_done = t0 + Duration::from_millis(4);
        assert_eq!(
            coalescer.poll(t_done, false, || false),
            PublishDecision::PublishNow
        );
        coalescer.record_published();

        // If a program hangs with `?2026h` left on past `sync_timeout`, safety timeout flushes.
        let t_hang = t_done + Duration::from_millis(30);
        coalescer.note_output(t_hang);
        assert_eq!(
            coalescer.poll(t_hang, true, || false),
            PublishDecision::WaitUntil(t_hang + policy.sync_timeout)
        );
        assert!(!coalescer.sync_timed_out(t_hang));
        assert_eq!(
            coalescer.poll(t_hang + policy.sync_timeout, true, || false),
            PublishDecision::PublishNow
        );
        assert!(coalescer.sync_timed_out(t_hang + policy.sync_timeout));
        coalescer.record_published();
        assert!(!coalescer.sync_timed_out(t_hang + policy.sync_timeout));
    }

    #[test]
    fn repaint_followed_by_output_clears_immediate_so_sync_frame_holds() {
        let policy = CoalescePolicy::default();
        let mut c = Coalescer::new(policy);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        c.note_resize(t0);
        assert_eq!(c.poll(ms(3), false, || false), PublishDecision::PublishNow);
        c.record_published();

        c.mark_immediate();
        c.note_output(ms(5));

        let t_sync = t0 + policy.resize_redraw_max + Duration::from_millis(3);
        c.note_output(t_sync);
        assert_eq!(c.poll(t_sync, true, || false), PublishDecision::PublishMeta);
        c.record_meta_published();
        assert_eq!(
            c.poll(t_sync, true, || false),
            PublishDecision::WaitUntil(t_sync + policy.sync_timeout),
            "stale immediate from earlier Repaint must not bypass active DEC 2026 sync frame"
        );
    }

    #[test]
    fn resize_quiet_never_bypasses_active_sync_output() {
        let policy = CoalescePolicy::default();
        let mut c = Coalescer::new(policy);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        c.note_resize(t0);
        assert_eq!(c.poll(t0, false, || false), PublishDecision::PublishNow);
        c.record_published();

        c.note_output(ms(10));
        let past_quiet = ms(10) + policy.resize_redraw_quiet + Duration::from_millis(5);
        assert_eq!(
            c.poll(past_quiet, true, || false),
            PublishDecision::WaitUntil(past_quiet + policy.sync_timeout),
            "resize_redraw_quiet must not publish mid-sync-frame"
        );

        assert_eq!(
            c.poll(past_quiet, false, || false),
            PublishDecision::PublishNow
        );
    }

    /// Continuous live drag: 8 consecutive resizes arriving 10 ms apart (`< resize_redraw_quiet`
    /// = 20 ms) with `mark_immediate()` on each resized `CELLS (FULL)` publish immediately at
    /// every step instead of sliding `resize_hold_until` / `held_output_at` into a freeze.
    #[test]
    fn continuous_drag_immediate_resizes_never_freeze_inside_resize_hold() {
        let policy = CoalescePolicy::default();
        let quiet = policy.resize_redraw_quiet;
        let mut c = Coalescer::new(policy);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        for step in 1u64..=8 {
            let t = ms(step * 10);
            c.note_resize(t);
            c.mark_immediate();
            assert_eq!(
                c.poll(t, false, || false),
                PublishDecision::PublishNow,
                "resized FULL at drag step {step} must publish immediately"
            );
            c.record_published();

            let t_delta = ms(step * 10 + 5);
            c.note_output(t_delta);
            assert_eq!(
                c.poll(t_delta, false, || false),
                PublishDecision::WaitUntil(t_delta + quiet)
            );
        }
    }

    /// After an immediate resized screen publishes, subsequent non-lifecycle output still honors
    /// `blank_since_resize` and DEC 2026 synchronized output (`sync_output`).
    #[test]
    fn post_resize_non_lifecycle_output_still_honors_blank_and_sync_holds() {
        let policy = CoalescePolicy::default();
        let quiet = policy.resize_redraw_quiet;
        let max = policy.resize_redraw_max;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        let mut c = Coalescer::new(policy);
        c.note_resize(t0);
        c.mark_immediate();
        assert_eq!(c.poll(t0, false, || false), PublishDecision::PublishNow);
        c.record_published();

        c.note_output(ms(5));
        assert_eq!(
            c.poll(ms(5) + quiet, false, || true),
            PublishDecision::WaitUntil(t0 + max)
        );
        let past_max = t0 + max + Duration::from_millis(50);
        assert_eq!(
            c.poll(past_max, true, || false),
            PublishDecision::WaitUntil(past_max + policy.sync_timeout)
        );
        assert_eq!(
            c.poll(past_max, false, || false),
            PublishDecision::PublishNow
        );
    }

    /// Inside `resize_hold_until`, a completed atomic DEC 2026 sync frame skips the 20 ms
    /// `resize_redraw_quiet` delay (`held_until == None`), while mid-sync (`sync_output == true`),
    /// blank (`blank_since_resize == true`), and plain unframed `note_output` frames keep their
    /// existing hold rules.
    #[test]
    fn completed_atomic_sync_frame_skips_resize_quiet_while_blank_mid_sync_and_plain_hold() {
        let policy = CoalescePolicy::default();
        let quiet = policy.resize_redraw_quiet;
        let max = policy.resize_redraw_max;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        let mut c = Coalescer::new(policy);
        c.note_resize(t0);
        c.mark_immediate();
        assert_eq!(c.poll(t0, false, || false), PublishDecision::PublishNow);
        c.record_published();

        // Plain output at +3 ms arms the 20 ms quiet hold.
        c.note_output(ms(3));
        assert_eq!(
            c.poll(ms(3), false, || false),
            PublishDecision::WaitUntil(ms(3) + quiet)
        );

        // Completed atomic DEC 2026 frame at +5 ms clears the quiet hold and publishes at once.
        c.note_sync_frame_completed();
        assert_eq!(
            c.held_until(ms(5), false, || false),
            None,
            "completed atomic DEC 2026 redraw inside resize_hold_until must not be held for quiet"
        );
        assert_eq!(c.poll(ms(5), false, || false), PublishDecision::PublishNow);
        c.record_published();

        // Multiple rapid completed atomic DEC 2026 frames inside the 300 ms window publish at 0 ms.
        for &offset in &[15u64, 25, 35] {
            c.note_sync_frame_completed();
            assert_eq!(c.held_until(ms(offset), false, || false), None);
            assert_eq!(
                c.poll(ms(offset), false, || false),
                PublishDecision::PublishNow
            );
            c.record_published();
        }

        // Blank cleared screen still holds until `resize_redraw_max` even on `note_sync_frame_completed`.
        c.note_sync_frame_completed();
        assert_eq!(
            c.held_until(ms(45), false, || true),
            Some(t0 + max),
            "blank screen inside resize hold must stay held until resize_redraw_max"
        );
        assert_eq!(
            c.poll(ms(45), false, || true),
            PublishDecision::WaitUntil(t0 + max)
        );

        // Active mid-sync (`sync_output == true`) still holds for `sync_timeout`.
        assert_eq!(
            c.held_until(ms(50), true, || false),
            Some(ms(50) + policy.sync_timeout)
        );
        assert_eq!(
            c.poll(ms(50), true, || false),
            PublishDecision::WaitUntil(ms(50) + policy.sync_timeout)
        );

        // Because `resize_hold_until` stays benignly armed until `t0 + max`, subsequent plain
        // unframed output inside the window still observes the 20 ms quiet hold.
        c.note_output(ms(70));
        assert_eq!(
            c.poll(ms(70), false, || false),
            PublishDecision::WaitUntil(ms(70) + quiet)
        );
    }
}
