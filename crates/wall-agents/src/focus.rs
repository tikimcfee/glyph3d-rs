//! Publishing the wall's focus over the bus's `control.sock` (`wall.focus.publish`; the model
//! is `wall_core::focus_publish`).
//!
//! The window thread says what it wants on every pump ([`WallAgents::publish_focus`]) and hands
//! changes to the worker, so a wedged bus never blocks the window; the
//! [`ControlClient`](crate::control::ControlClient) sends it with one request in flight, newest
//! wins, so a lasso sweeping focus across terminals publishes the first and the last, with no
//! timer. The bus clears the wall's focus when the wall's connection closes (quit or crash), so
//! there is nothing to do at shutdown, and a successor wall that already set its own focus is
//! never clobbered.
//!
//! Failures are said once: the first failure after a success (or the start) posts one notice,
//! later ones stay quiet until one succeeds. Setting `wall.focus.publish` again (on, off and on,
//! another bot) sends the current focus afresh, retrying one the bus refused.

use wall_core::focus_publish::{focus_record, FocusRecord};
use wall_core::wall::Wall;

use crate::control::FocusOutcome;
use crate::{worker, WallAgents};

/// The window-thread side of focus publishing.
#[derive(Default)]
pub(crate) struct FocusPublish {
    seen_epoch: u64,
    seen_gen: u64,
    /// The last failure was already said.
    failing: bool,
    /// The last want handed to the worker (`None` before any).
    handed: Option<Option<FocusRecord>>,
}

fn describe(outcome: &FocusOutcome) -> String {
    let what = match &outcome.sent {
        Some(rec) => format!("focus_set {}", rec.describe()),
        None => "focus_clear".to_string(),
    };
    match &outcome.result {
        Ok(()) => format!("{what} · ok"),
        Err(why) => format!("{what} · failed: {why}"),
    }
}

impl WallAgents {
    /// Says what is focused now for termd namespace `ns` (when `wall.focus.publish` is on),
    /// posts a failure's one notice, and refreshes `wall.focus.publish`'s report. Never blocks:
    /// a change goes to the worker, which sends it (or the client sends it when it reconnects).
    /// Returns `true` if the report changed.
    pub fn publish_focus(&mut self, wall: &mut Wall, ns: &str) -> bool {
        let Some(bus) = self.bus.clone() else {
            return false;
        };
        let on = wall.config().focus_publish;
        let mut resend = false;
        if wall.focus_epoch() != self.focus.seen_epoch {
            self.focus.seen_epoch = wall.focus_epoch();
            resend = on;
        }
        let want: Option<FocusRecord> = if on {
            focus_record(&wall.focus_target(), ns, &wall.config().focus_for_bot)
        } else {
            None
        };
        // The worker sends it: a wedged bus can block a write, never the window thread.
        if resend || self.focus.handed.as_ref() != Some(&want) {
            self.focus.handed = Some(want.clone());
            self.send_worker(worker::WorkerCmd::Focus { want, resend });
        }

        let (answers, outcome) = bus.focus_outcome();
        if answers == self.focus.seen_gen {
            return false;
        }
        self.focus.seen_gen = answers;
        let Some(outcome) = outcome else {
            return false;
        };
        match &outcome.result {
            Ok(()) => self.focus.failing = false,
            Err(why) => {
                if !self.focus.failing {
                    wall.notify(&format!(
                        "focus publishing failed: {why} (said once; wall.focus.publish shows the latest)"
                    ));
                }
                self.focus.failing = true;
            }
        }
        wall.set_focus_report(Some(describe(&outcome)));
        true
    }

    /// The line `app.where` prints: whether it is on, for which bot, the bus connection, and
    /// how the last focus request went.
    pub fn focus_where_line(&self, wall: &Wall) -> String {
        let cfg = wall.config();
        let (state, last) = match &self.bus {
            None => ("no-bus", String::new()),
            Some(bus) => match bus.focus_outcome().1 {
                Some(o) => (if o.result.is_ok() { "ok" } else { "failed" }, describe(&o)),
                None if bus.is_up() => ("idle", String::new()),
                None => ("bus-down", String::new()),
            },
        };
        format!(
            "focus_publish on={} for_bot={} state={state} last={last:?}",
            cfg.focus_publish,
            if cfg.focus_for_bot.is_empty() {
                "-"
            } else {
                cfg.focus_for_bot.as_str()
            },
        )
    }
}
