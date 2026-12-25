//! Relax tree-edit verdict matching and `patch` / `revert` event settlement for `stagectl live`.

use std::io::Write;
use std::time::{Duration, Instant};

use glyph_port::{ControlCommand, LiveCommand};
use serde_json::Value;

use super::format::{flag, printable, text_of};
use super::transport::{Events, LiveSession, OpenEvents};

/// How long `patch` and `revert` wait for Relax's reasons after a text did not land. Relax
/// reports a text that does not compile once it has stood still for about a second.
const TREE_VERDICT_WAIT: Duration = Duration::from_secs(4);

/// Matching predicate identifying `live_tree_edit` verdict events belonging to a specific patch.
struct PatchVerdictFilter<'a> {
    path: &'a str,
    sent_ms: u64,
}

impl<'a> PatchVerdictFilter<'a> {
    fn new(path: &'a str, sent_ms: u64) -> Self {
        Self { path, sent_ms }
    }

    fn is_about_path(&self, event: &Value) -> bool {
        let about_path = event
            .get("files")
            .and_then(Value::as_array)
            .is_some_and(|files| files.iter().any(|f| f.as_str() == Some(self.path)));
        text_of(event, "event") == Some("live_tree_edit") && about_path
    }

    /// Written before this text was sent: the verdict of an earlier one.
    fn is_stale(&self, event: &Value) -> bool {
        event
            .get("at_ms")
            .and_then(Value::as_u64)
            .is_some_and(|at| at < self.sent_ms)
    }

    fn is_settled(event: &Value) -> bool {
        is_of_a_fed_text(event) || matches!(text_of(event, "rung"), Some("refuse" | "restart"))
    }
}

/// `patch` and `revert`: send, print the reply and, when the text did not land at once, wait
/// for Relax's verdict on Stage's event stream and print what it says.
pub(super) fn patch_exchange<W: Write>(
    session: &mut LiveSession<'_, W>,
    events: OpenEvents<'_>,
    cmd: LiveCommand,
) -> Result<bool, String> {
    // Subscribed before the text is sent, so its verdict cannot pass unseen. Without a
    // stream the reply still stands; only the reasons are missing.
    let mut stream = events().ok();
    let keep = matches!(cmd, LiveCommand::Patch { keep: true, .. });
    // Stage reads Relax's records a tick after they are written, so the verdict of the patch
    // before this one can still arrive on this stream. Relax stamps each record when it
    // writes it: only records from now on are about this text.
    let sent_ms = unix_ms_now();
    let (took, result) = session.exchange(cmd)?;
    // `not_applied`: the reasons follow. `pending`: Relax queued the text behind another one
    // for the same file and has not settled it. Either way the verdict is the answer.
    if !matches!(text_of(&result, "status"), Some("not_applied" | "pending")) {
        return Ok(took);
    }
    let path = text_of(&result, "path").map(str::to_owned);
    let verdict = match (stream.as_mut(), path.as_deref()) {
        (Some(stream), Some(path)) => {
            await_tree_verdict(stream.as_mut(), path, sent_ms, TREE_VERDICT_WAIT)?
        }
        _ => None,
    };
    // A text Relax queued is applied a moment later, and the verdict says so.
    let landed_later = verdict.as_ref().is_some_and(runs_the_text);
    // Stage writes a queued kept text when its verdict lands. Its reply came before that, so
    // whether the file holds the text is asked now.
    let kept_later = match path.as_deref() {
        Some(path) if keep && landed_later => file_holds_running_text(session, path)?,
        _ => false,
    };
    let raw_json = session.raw_json();
    let stdout = session.stdout();
    match verdict {
        Some(event) if raw_json => {
            let _ = writeln!(stdout, "{event}");
        }
        Some(_) if kept_later => {
            let _ = writeln!(stdout, "it landed a moment later, and it is in the file");
        }
        Some(_) if landed_later => {
            let _ = writeln!(
                stdout,
                "it landed a moment later: Relax had held it behind the feed before it"
            );
            if keep {
                let _ = writeln!(
                    stdout,
                    "not kept: the file was not written; send it again with --keep"
                );
            }
        }
        Some(event) => {
            let reasons: Vec<&str> = event
                .get("reasons")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if reasons.is_empty() {
                let _ = writeln!(stdout, "(the verdict gave no reasons)");
            }
            for reason in reasons {
                let _ = writeln!(stdout, "{}", printable(reason));
            }
        }
        None if raw_json => {}
        None => {
            let _ = writeln!(
                stdout,
                "(no tree verdict arrived within {} s; 'stagectl live list' shows it when it does)",
                TREE_VERDICT_WAIT.as_secs()
            );
        }
    }
    let _ = stdout.flush();
    Ok(took || (landed_later && (!keep || kept_later)))
}

/// Whether the file at `path` holds the text Stage runs for it: it is not among the files
/// whose running text is only in memory (`tree.in_memory` of `live list`).
fn file_holds_running_text<W: Write>(
    session: &mut LiveSession<'_, W>,
    path: &str,
) -> Result<bool, String> {
    let resp = session.send_raw(ControlCommand::Live {
        command: LiveCommand::List,
    })?;
    let result = resp.result.unwrap_or(Value::Null);
    let Some(in_memory) = result
        .get("tree")
        .and_then(|tree| tree.get("in_memory"))
        .and_then(Value::as_array)
    else {
        return Ok(false);
    };
    Ok(!in_memory.iter().any(|p| p.as_str() == Some(path)))
}

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Whether a settled verdict says Stage runs the text it is about. Stage decides that
/// (`live::tree`): `applied` is true when the text was installed or already ran.
pub(super) fn runs_the_text(event: &Value) -> bool {
    !is_interim(event) && flag(event, "applied")
}

/// Whether a tree verdict is one Relax wrote while the text still held items back, so its
/// refusal is yet to come. Stage decides that (`live::tree`) and says it in the event: the
/// reasons alone do not tell, since a text that landed whole is logged as "incomplete: 0
/// item(s) kept at their running version".
pub(super) fn is_interim(event: &Value) -> bool {
    flag(event, "interim")
}

/// Whether a tree verdict is the record of a text that was fed to Relax (a patch), not of a
/// file that was saved: a fed text's record always carries an `incomplete:` line, which says
/// how many of its items were held back, none included.
pub(super) fn is_of_a_fed_text(event: &Value) -> bool {
    event
        .get("reasons")
        .and_then(Value::as_array)
        .is_some_and(|reasons| {
            reasons
                .iter()
                .any(|r| r.as_str().is_some_and(|r| r.starts_with("incomplete:")))
        })
}

/// Relax's verdict on the text sent for `path` at `sent_ms`: the first `live_tree_edit` event
/// about it, written at or after that moment, that settles it. That is a fed text's record
/// with nothing held back (it runs), a refusal with the compiler's lines, or a restart.
///
/// Passed over on the way: interim records ([`is_interim`]; a text that does not compile
/// draws one at once and its refusal about a second later), and the records of saves. When
/// Stage writes a kept patch, Relax's watcher reads that file and logs the save as
/// `unchanged`; it is about the same file and says nothing about this text.
///
/// When `wait` passes first, the last interim record seen is the answer, or `None`. Two texts
/// for one file sent by two callers at the same moment cannot be told apart here: a record
/// names its file, not the text.
pub(super) fn await_tree_verdict(
    events: &mut dyn Events,
    path: &str,
    sent_ms: u64,
    wait: Duration,
) -> Result<Option<Value>, String> {
    let filter = PatchVerdictFilter::new(path, sent_ms);
    let deadline = Instant::now() + wait;
    let mut interim = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Some(event) = events.next(left)? else {
            return Ok(interim);
        };
        if !filter.is_about_path(&event) || filter.is_stale(&event) {
            continue;
        }
        if is_interim(&event) {
            interim = Some(event);
        } else if PatchVerdictFilter::is_settled(&event) {
            return Ok(Some(event));
        }
    }
}

/// Whether the guest's code was taken. A verdict with no `ok` field (`unload`, `keep`, `drop`,
/// `list`) took by being answered.
pub(super) fn verdict_ok(result: &Value) -> bool {
    result.get("ok").and_then(Value::as_bool).unwrap_or(true)
}
