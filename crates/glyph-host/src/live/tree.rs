//! Stage's own source as the live system.
//!
//! When Stage runs as a Relax live session (`tools/stage-relax.sh`), Relax watches Stage's
//! source files and applies each saved edit as one all-or-nothing transaction: it type-checks
//! and borrow-checks the change against the running program, then installs it, refuses it, or
//! asks for a restart when it cannot land in place. This file is Stage's side of that:
//!
//! - **Redraw on a patch.** Relax calls the wake given to `std::relax::on_patch` after each
//!   install; the next tick marks every output for redraw, so patched drawing code shows
//!   without an input event.
//! - **Verdicts as data.** Relax appends one JSON line per edit to its session log
//!   (`RELAX_LIVE_LOG`). Stage watches that file and keeps the latest [`TreeVerdict`]s for
//!   `stagectl live list` and the control socket's event stream. Nothing reads stderr.
//! - **Restart with state.** An edit that needs a fresh process (a layout change with live
//!   values, code still on a stack) is only offered by Relax; Stage takes the offer at once
//!   ([`tick`] reports `restart_due`). It leaves through
//!   its normal exit, which saves the layout, and [`restart_if_due`] then replaces the process.
//!   Terminals live in `g3d-termd`, so they are still there when Stage is back.
//!
//! - **A patch over the control socket.** [`patch`] hands Relax a new text for one of Stage's
//!   source files without touching the file: the running Stage changes, the tree does not.
//!   With `keep` the text is also written to the file, and the tree is the edit. [`revert`]
//!   puts the file's own text back. So a change to Stage itself is persistent only if asked.
//!   A text that needs a restart lands only when kept: a restart reads the files, so an
//!   unkept one is dropped and Stage keeps running.
//!
//! Under a rustc build none of this runs: [`start`] does nothing and [`tick`] reports nothing.
//! The code under `cfg(relax)` is compiled only by Relax; check it with
//! `relax check --allow-c glyph-host`.

#[cfg(any(relax, test))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(any(relax, test))]
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;

/// How many verdicts [`status`] keeps.
pub const MAX_VERDICTS: usize = 32;

/// How Relax settled one edit, in the words of its session log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rung {
    /// Installed whole.
    Patch,
    /// A streamed text: its complete items were installed, the rest kept their version.
    Partial,
    /// A streamed text of which nothing applied. Relax reports it again, with the compiler's
    /// reasons, once the text has stood still for about a second.
    Incomplete,
    /// The saved text compiles to what is already running.
    Unchanged,
    /// It cannot land in place; a restart applies it.
    Restart,
    /// Not applied: the reasons are the compiler's diagnostics.
    Refuse,
    /// A rung this Stage does not know.
    Unknown,
}

impl Rung {
    #[cfg(any(relax, test))]
    fn parse(word: &str) -> Self {
        match word {
            "patch" => Self::Patch,
            "partial" => Self::Partial,
            "incomplete" => Self::Incomplete,
            "unchanged" => Self::Unchanged,
            "restart" => Self::Restart,
            "refuse" => Self::Refuse,
            _ => Self::Unknown,
        }
    }

    /// The word Relax's session log and the control socket use.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Partial => "partial",
            Self::Incomplete => "incomplete",
            Self::Unchanged => "unchanged",
            Self::Restart => "restart",
            Self::Refuse => "refuse",
            Self::Unknown => "unknown",
        }
    }
}

/// One edit of Stage's own source and what became of it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TreeVerdict {
    /// Counts this process's verdicts from 1.
    pub seq: u64,
    /// When Relax settled it (Unix ms).
    pub at_ms: u64,
    pub rung: Rung,
    /// After this verdict the running code is the edit's text: it was installed, or it
    /// already ran. False while items of a streamed text are held back, and for a text that
    /// was refused or waits for a restart.
    pub applied: bool,
    /// The edited files.
    pub files: Vec<String>,
    /// The items whose code changed (`glyph_ui::dock::sections::workspaces`).
    pub items: Vec<String>,
    /// Why it was refused or needs a restart: compiler diagnostics with `file:line:col`.
    pub reasons: Vec<String>,
    /// Functions installed.
    pub fns: u64,
    /// Parse + check + compile + install.
    pub work_ms: f64,
    /// From the save being noticed to the install.
    pub total_ms: f64,
    /// The borrow checker passed the installed functions. It runs after the install, so this
    /// is false in the event a verdict is announced with and true later in `live list`.
    pub verified: bool,
    /// Not the last word on this text: a streamed text of which items were held back. Relax
    /// reports it again once it has stood still for about a second, and that verdict carries
    /// the compiler's reasons. Whoever waits for a patch's outcome waits past these.
    pub interim: bool,
}

/// What `stagectl live list` says about the tree.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TreeStatus {
    /// Stage runs under Relax with live edits on.
    pub live: bool,
    /// Relax's session log this Stage follows.
    pub log: Option<String>,
    /// Why a restart is due (the edit and the reason it could not land in place).
    pub restart_pending: Option<String>,
    /// This process is the restart an edit asked for: that edit's reason.
    pub restarted_for: Option<String>,
    /// For such a restart: from the save to this process's start (ms).
    pub restart_ms: Option<f64>,
    /// Files whose running text came through [`patch`] and is not in the tree: a restart
    /// loses these edits.
    pub in_memory: Vec<String>,
    /// The latest verdicts, oldest first, at most [`MAX_VERDICTS`].
    pub verdicts: Vec<TreeVerdict>,
}

/// What became of one [`patch`] or [`revert`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchStatus {
    /// The running Stage executes the new text.
    Applied,
    /// Nothing was applied. When the text does not compile, Relax's reasons follow as a tree
    /// verdict about a second later.
    NotApplied,
    /// The text needs a fresh process. Kept, it is in the file and Stage restarts into it;
    /// not kept, it is dropped and Stage keeps running what it ran.
    NeedsRestart,
    /// Relax took the text but has not settled it: it arrived within a few milliseconds of
    /// another text for the same file. Its verdict follows as a [`TreeVerdict`].
    Pending,
    /// Not a source file of the running Stage, or not inside its tree.
    Refused,
    /// This Stage is not a live session.
    NotLive,
}

/// The answer to one [`patch`] or [`revert`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatchReply {
    pub status: PatchStatus,
    /// The file, as Relax names it.
    pub path: String,
    /// The text is in the file now.
    pub kept: bool,
    /// Why it was refused here; Relax's own reasons arrive as a [`TreeVerdict`].
    pub note: Option<String>,
}

/// `path` as a source file inside `root`: relative paths are the tree's, an absolute one must
/// lie in it. The file must exist (a patch changes a file Stage runs, it adds none).
fn resolve_source(root: &std::path::Path, path: &str) -> Result<std::path::PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("the source tree {}: {e}", root.display()))?;
    let asked = std::path::Path::new(path);
    let joined = if asked.is_absolute() {
        asked.to_path_buf()
    } else {
        root.join(asked)
    };
    let file = joined
        .canonicalize()
        .map_err(|e| format!("{}: {e}", joined.display()))?;
    if !file.starts_with(&root) {
        return Err(format!(
            "{} is outside the source tree {}",
            file.display(),
            root.display()
        ));
    }
    if file.extension().and_then(|e| e.to_str()) != Some("rs") || !file.is_file() {
        return Err(format!("{} is not a Rust source file", file.display()));
    }
    Ok(file)
}

/// Read a bounded Rust source file strictly inside Stage's own source tree (reusing the same
/// canonical in-tree `.rs` path guard as `live patch`). Used by Stage's live 3D code gallery
/// so sandboxed guests can display Stage's own running source without filesystem access.
pub(crate) fn read_tree_source(rel_path: &str) -> Result<String, String> {
    const MAX_TREE_READ_BYTES: u64 = 512 * 1024;
    let root = glyph_text::checkout_root()
        .ok_or_else(|| format!("{rel_path}: this build has no source tree to read"))?;
    let file = resolve_source(&root, rel_path)?;
    let meta = std::fs::metadata(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    if meta.len() > MAX_TREE_READ_BYTES {
        return Err(format!(
            "{} exceeds live gallery read bound ({} bytes)",
            file.display(),
            MAX_TREE_READ_BYTES
        ));
    }
    std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))
}

/// What one tick found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tick {
    /// Code was patched: draw every output again.
    pub redraw: bool,
    /// An edit needs a fresh process: exit the event loop; [`restart_if_due`] does the rest.
    pub restart_due: bool,
    /// Verdicts that arrived since the last tick.
    pub verdicts: Vec<TreeVerdict>,
}

/// A record of Relax's session log that concerns Stage.
#[cfg(any(relax, test))]
#[derive(Clone, Debug, PartialEq)]
enum Record {
    Edit(TreeVerdict),
    /// The borrow checker passed the install of the edit with this file label.
    Verified {
        edit: String,
    },
}

/// One session-log line, or `None` for a line that is not an edit or its verification.
/// `seq` is left 0 for the caller to number.
#[cfg(any(relax, test))]
fn parse_record(line: &str) -> Option<Record> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let strings = |key: &str| -> Vec<String> {
        v.get(key)
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    match v.get("event")?.as_str()? {
        "edit" => {
            let rung = Rung::parse(v.get("rung")?.as_str()?);
            let items = v
                .get("items")
                .and_then(|a| a.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|i| i.get("path")?.as_str())
                        // Relax spells an impl's method `a::b::::name`.
                        .map(|p| p.replace("::::", "::"))
                        .collect()
                })
                .unwrap_or_default();
            let reasons = strings("reasons");
            let fns = v
                .get("fns")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let ms = |key: &str| {
                v.get("ms")
                    .and_then(|m| m.get(key))
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0)
            };
            Some(Record::Edit(TreeVerdict {
                seq: 0,
                at_ms: v.get("t").and_then(serde_json::Value::as_u64).unwrap_or(0),
                rung,
                applied: match rung {
                    Rung::Patch | Rung::Unchanged => true,
                    // A streamed text runs once none of its items is held back, whether this
                    // feed installed them or they ran already.
                    Rung::Partial => held_back(&reasons) == Some(0),
                    _ => false,
                },
                files: strings("paths"),
                items,
                fns,
                work_ms: ms("work"),
                total_ms: ms("total"),
                verified: false,
                interim: matches!(rung, Rung::Partial | Rung::Incomplete)
                    && held_back(&reasons).is_some_and(|n| n > 0),
                reasons,
            }))
        }
        "patch_verified" => Some(Record::Verified {
            edit: v.get("edit")?.as_str()?.to_owned(),
        }),
        _ => None,
    }
}

/// Reads what Relax appends to its session log, whole lines only.
#[cfg(any(relax, test))]
struct SessionLog {
    path: PathBuf,
    /// Bytes consumed so far.
    offset: u64,
    /// The bytes after the last newline read: a line still being written.
    tail: Vec<u8>,
}

#[cfg(any(relax, test))]
impl SessionLog {
    /// Follows `path` from its current end: what is in it already belongs to earlier runs of
    /// the session.
    fn at_end(path: PathBuf) -> Self {
        let offset = std::fs::metadata(&path).map_or(0, |m| m.len());
        Self {
            path,
            offset,
            tail: Vec::new(),
        }
    }

    /// The complete lines appended since the last call. A missing file has none; a file shorter
    /// than what was read was replaced and is read from its start.
    fn drain_lines(&mut self) -> Vec<String> {
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        let len = file.metadata().map_or(0, |m| m.len());
        if len < self.offset {
            self.offset = 0;
            self.tail.clear();
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut fresh = Vec::new();
        let Ok(read) = file.read_to_end(&mut fresh) else {
            return Vec::new();
        };
        self.offset += read as u64;
        self.tail.extend_from_slice(&fresh);
        let Some(last_newline) = self.tail.iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        let rest = self.tail.split_off(last_newline + 1);
        let whole = std::mem::replace(&mut self.tail, rest);
        String::from_utf8_lossy(&whole)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// Whether an edit record is about Stage's own source: one of its files lies in `root`.
/// Relax writes guest module edits to the same log, under the names the guests were loaded
/// with (`ticker.rs`, `memory/orbit.rs`); those are the runtime's to report, not the tree's.
#[cfg(any(relax, test))]
fn is_tree_edit(root: &std::path::Path, verdict: &TreeVerdict) -> bool {
    verdict
        .files
        .iter()
        .any(|f| std::path::Path::new(f).starts_with(root))
}

/// For a streamed text's record: how many items Relax left at their running version
/// (`incomplete: 2 item(s) kept at their running version`), `u64::MAX` when it says nothing
/// applied. `None` for a record that is not a streamed text's: a save, or the report Relax
/// makes once a streamed text has stood still.
#[cfg(any(relax, test))]
fn held_back(reasons: &[String]) -> Option<u64> {
    let line = reasons.iter().find_map(|r| r.strip_prefix("incomplete:"))?;
    let count = line
        .trim_start()
        .split_once(" item(s) kept")
        .and_then(|(n, _)| n.parse::<u64>().ok());
    Some(count.unwrap_or(u64::MAX))
}

/// What one feed of a text came to: `code` is `std::relax::live_stream`'s answer (0 applied,
/// 1 nothing applied, 2 needs a restart, 3 not a file of the program) and `own` the record
/// Relax logged for that feed, if it logged one.
#[cfg(any(relax, test))]
fn feed_status(code: u32, own: Option<&TreeVerdict>) -> PatchStatus {
    match (code, own) {
        (0, _) => PatchStatus::Applied,
        (2, _) => PatchStatus::NeedsRestart,
        // Every feed is logged; a text Relax only queued behind another has no record yet.
        (1, None) => PatchStatus::Pending,
        // Nothing to install and nothing held back: the text is what already runs.
        (1, Some(v)) if v.fns == 0 && held_back(&v.reasons) == Some(0) => PatchStatus::Applied,
        (1, Some(_)) => PatchStatus::NotApplied,
        _ => PatchStatus::Refused,
    }
}

/// Writes `text` over `file`, keeping the file's permissions: a kept patch is an edit of a
/// tracked source file, and the atomic write alone would leave it private.
#[cfg(any(relax, test))]
fn write_kept(file: &std::path::Path, text: &str) -> std::io::Result<()> {
    let permissions = std::fs::metadata(file).map(|m| m.permissions());
    local_sock::write_atomic(file, text.as_bytes())?;
    if let Ok(permissions) = permissions {
        std::fs::set_permissions(file, permissions)?;
    }
    Ok(())
}

/// Numbers a parsed record and folds it into `kept`; returns the verdict when it is a new one.
#[cfg(any(relax, test))]
fn fold_record(
    kept: &mut std::collections::VecDeque<TreeVerdict>,
    next_seq: &mut u64,
    record: Record,
) -> Option<TreeVerdict> {
    match record {
        Record::Edit(mut verdict) => {
            verdict.seq = *next_seq;
            *next_seq += 1;
            if kept.len() == MAX_VERDICTS {
                kept.pop_front();
            }
            kept.push_back(verdict.clone());
            Some(verdict)
        }
        Record::Verified { edit } => {
            // The label is the edit's file names (`sections.rs`, `a.rs, b.rs`): the newest
            // applied verdict naming one of them is the install that was verified.
            let hit = kept.iter_mut().rev().find(|v| {
                v.fns > 0
                    && v.applied
                    && !v.verified
                    && v.files.iter().any(|f| {
                        let file = std::path::Path::new(f).file_name();
                        edit.split(", ")
                            .any(|name| file == Some(std::ffi::OsStr::new(name)))
                    })
            });
            if let Some(v) = hit {
                v.verified = true;
            }
            None
        }
    }
}

#[cfg(relax)]
mod session {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use super::{
        feed_status, fold_record, held_back, is_tree_edit, parse_record, resolve_source,
        write_kept, PatchReply, PatchStatus, Record, Rung, SessionLog, Tick, TreeStatus,
        TreeVerdict,
    };

    struct Session {
        log: SessionLog,
        verdicts: VecDeque<TreeVerdict>,
        next_seq: u64,
        /// `std::relax::patched`'s cursor.
        seen: u64,
        restart_pending: Option<String>,
        /// `restart_pending` was reported by a tick (it is reported once).
        restart_announced: bool,
        restarted_for: Option<String>,
        restart_ms: Option<f64>,
        /// Files running a text that [`patch`] gave them and their file does not hold, with
        /// that text.
        in_memory: Vec<(String, String)>,
        /// Texts Relax queued behind another text of the same file ([`PatchStatus::Pending`]).
        pending: Vec<Queued>,
        /// Verdicts read while a patch was fed; the next tick announces them.
        undelivered: Vec<TreeVerdict>,
        /// The source tree this Stage was compiled from, as Relax names its files.
        root: std::path::PathBuf,
        watcher: Option<local_sock::PathWatcher>,
    }

    /// The tree this Stage was compiled from: Relax compiled it in place, and a build made in
    /// its checkout always has one ([`glyph_text::checkout_root`]).
    fn source_root() -> std::path::PathBuf {
        glyph_text::checkout_root().expect("a Stage under Relax runs from its checkout")
    }

    /// Reads what Relax appended to its log and folds it into the session; returns the new
    /// verdicts. `own_feed` names the file whose text this thread has just fed: its records
    /// are that feed's, and [`patch`] settles what they mean.
    fn absorb(session: &mut Session, own_feed: Option<&str>) -> Vec<TreeVerdict> {
        let mut fresh = Vec::new();
        for line in session.log.drain_lines() {
            let Some(record) = parse_record(&line) else {
                continue;
            };
            if matches!(&record, Record::Edit(v) if !is_tree_edit(&session.root, v)) {
                continue;
            }
            let Some(verdict) = fold_record(&mut session.verdicts, &mut session.next_seq, record)
            else {
                continue;
            };
            let own = own_feed.is_some_and(|f| verdict.files.iter().any(|p| p == f));
            if !own {
                settle_foreign(session, &verdict);
            }
            fresh.push(verdict);
        }
        fresh
    }

    /// A verdict this thread's feed did not cause: a save Relax's watcher read, a text it fed
    /// late, or its report on a text that stood still.
    fn settle_foreign(session: &mut Session, verdict: &TreeVerdict) {
        let streamed = held_back(&verdict.reasons);
        // A restart Relax offers for a text that is in no file would bring back the old text.
        let mut restart_reads_it = true;
        for file in &verdict.files {
            // A text that was queued has been fed now, and this is its verdict: a fed text's
            // record, or a restart. A save's record is not it. Relax also reads the file a
            // kept patch has just written, and that record can arrive first.
            let queued = (streamed.is_some() || verdict.rung == Rung::Restart)
                .then(|| session.pending.iter().position(|q| &q.file == file))
                .flatten()
                .map(|at| session.pending.remove(at));
            if let Some(queued) = queued {
                if verdict.applied {
                    let kept = queued.keep && keep_text(file, &queued.text);
                    runs_now(session, file, &queued.text, kept);
                } else if verdict.rung == Rung::Restart
                    && !(queued.keep && keep_text(file, &queued.text))
                {
                    drop_text(session, file);
                    restart_reads_it = false;
                }
                continue;
            }
            // A save that landed (or changed nothing): the file's own text is what runs.
            if streamed.is_none() && matches!(verdict.rung, Rung::Patch | Rung::Unchanged) {
                session.in_memory.retain(|(p, _)| p != file);
            }
        }
        // Relax only offers the restart and keeps the old code running. Stage takes it at
        // once: it holds nothing a restart loses, and a saved edit lands no other way.
        if verdict.rung == Rung::Restart && restart_reads_it && session.restart_pending.is_none() {
            session.restart_pending = Some(restart_reason(verdict));
        }
    }

    /// Writes a text that landed into its file; false (and a warning) when it could not.
    fn keep_text(file: &str, text: &str) -> bool {
        match write_kept(std::path::Path::new(file), text) {
            Ok(()) => true,
            Err(e) => {
                log::warn!(
                    "glyph-host: a kept live patch of {file} runs but is not in the file: {e}"
                );
                false
            }
        }
    }

    /// Takes a text that needs a restart and is in no file out of Relax's hands: feeds back
    /// what the file runs, so Relax does not report the text again when it has stood still.
    fn drop_text(session: &mut Session, file: &str) {
        let running = session
            .in_memory
            .iter()
            .find(|(p, _)| p == file)
            .map(|(_, t)| t.clone())
            .or_else(|| std::fs::read_to_string(file).ok());
        if let Some(running) = running {
            let _ = std::relax::live_stream(file, &running);
        }
    }

    fn restart_reason(verdict: &TreeVerdict) -> String {
        verdict
            .reasons
            .first()
            .cloned()
            .unwrap_or_else(|| "an edit that cannot land in place".to_owned())
    }

    /// `file` runs `text` now: it is "in memory" while its file holds another text.
    fn runs_now(session: &mut Session, file: &str, text: &str, in_file: bool) {
        session.in_memory.retain(|(p, _)| p != file);
        if !in_file && !std::fs::read_to_string(file).is_ok_and(|disk| disk == text) {
            session.in_memory.push((file.to_owned(), text.to_owned()));
        }
    }

    pub(super) fn patch(path: &str, text: &str, keep: bool) -> PatchReply {
        let reply = |status, path: String, kept, note| PatchReply {
            status,
            path,
            kept,
            note,
        };
        let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_mut() else {
            return reply(PatchStatus::NotLive, path.to_owned(), false, None);
        };
        let file = match resolve_source(&source_root(), path) {
            Ok(file) => file,
            Err(why) => return reply(PatchStatus::Refused, path.to_owned(), false, Some(why)),
        };
        let name = file.display().to_string();
        // What the log holds before the feed is not this feed's.
        let mut seen = absorb(session, None);
        let code = std::relax::live_stream(&name, text);
        // Relax logs a feed before it returns, so the feed's own record is in the log now.
        let fed = absorb(session, Some(&name));
        let own = fed
            .iter()
            .rev()
            .find(|v| v.files.iter().any(|f| f == &name));
        let status = feed_status(code, own);
        let why_restart = own.map(restart_reason);
        seen.extend(fed);
        session.undelivered.append(&mut seen);

        let mut kept = false;
        let mut note = None;
        let lands = matches!(status, PatchStatus::Applied | PatchStatus::NeedsRestart);
        if keep && lands {
            match write_kept(&file, text) {
                Ok(()) => kept = true,
                Err(e) => note = Some(format!("not written to the file: {e}")),
            }
        }
        session.pending.retain(|q| q.file != name);
        match status {
            PatchStatus::Applied => runs_now(session, &name, text, kept),
            PatchStatus::NeedsRestart if kept => {
                // The file holds the text, so a restart applies it.
                if session.restart_pending.is_none() {
                    session.restart_pending = why_restart;
                }
            }
            PatchStatus::NeedsRestart => {
                // A restart reads the files, and this text is in none: drop it.
                drop_text(session, &name);
                let mut dropped = absorb(session, Some(&name));
                session.undelivered.append(&mut dropped);
                if note.is_none() {
                    note = Some(
                        "needs a restart, which reads the files: not kept, so it was dropped"
                            .to_owned(),
                    );
                }
            }
            PatchStatus::Pending => session.pending.push(Queued {
                file: name.clone(),
                text: text.to_owned(),
                keep,
            }),
            PatchStatus::Refused => {
                note = Some("not a source file the running Stage was compiled from".to_owned());
            }
            PatchStatus::NotApplied | PatchStatus::NotLive => {}
        }
        reply(status, name, kept, note)
    }

    pub(super) fn revert(path: &str) -> PatchReply {
        let file = match resolve_source(&source_root(), path) {
            Ok(file) => file,
            Err(why) => {
                return PatchReply {
                    status: PatchStatus::Refused,
                    path: path.to_owned(),
                    kept: false,
                    note: Some(why),
                }
            }
        };
        match std::fs::read_to_string(&file) {
            Ok(disk) => patch(&file.display().to_string(), &disk, false),
            Err(e) => PatchReply {
                status: PatchStatus::Refused,
                path: file.display().to_string(),
                kept: false,
                note: Some(format!("reading the file: {e}")),
            },
        }
    }

    /// A text whose verdict is still to come, and whether it is to be kept when it lands.
    struct Queued {
        file: String,
        text: String,
        keep: bool,
    }

    static SESSION: Mutex<Option<Session>> = Mutex::new(None);
    /// Set by Relax's watcher thread after an install; taken by the next tick.
    static PATCHED: AtomicBool = AtomicBool::new(false);
    static WAKE: OnceLock<Arc<dyn Fn() + Send + Sync>> = OnceLock::new();
    /// Set by the session log's file watch; a tick reads the log only when it is set.
    static LOG_CHANGED: AtomicBool = AtomicBool::new(true);

    extern "C" fn patch_installed() {
        PATCHED.store(true, Ordering::Release);
        if let Some(wake) = WAKE.get() {
            wake();
        }
    }

    /// Relax's session log: the path it was given, else the name it picks itself.
    fn log_path() -> std::path::PathBuf {
        match std::env::var_os("RELAX_LIVE_LOG").filter(|p| !p.is_empty()) {
            Some(p) => p.into(),
            None => std::env::temp_dir().join(format!("relax-live-{}.jsonl", std::process::id())),
        }
    }

    pub(super) fn start(wake: Arc<dyn Fn() + Send + Sync>) {
        if !std::relax::live_edit_enabled() {
            log::info!(
                "glyph-host: under Relax without a live session; source edits are not patched in"
            );
            return;
        }
        let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return;
        }
        let _ = WAKE.set(Arc::clone(&wake));
        std::relax::on_patch(patch_installed);
        // From here on an edit that cannot land in place asks Stage to restart with its state.
        std::relax::restart_supported();
        let restarted_for = std::relax::restored_state();
        let restart_ms = std::relax::restart_saved_ms().map(|saved| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64() * 1e3);
            (now - saved).max(0.0)
        });
        if let Some(why) = &restarted_for {
            log::info!(
                "glyph-host: this is the restart a live edit asked for ({why}), {:.0} ms after the save",
                restart_ms.unwrap_or(0.0)
            );
        }
        let path = log_path();
        let log_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            LOG_CHANGED.store(true, Ordering::Release);
            wake();
        });
        let watcher =
            local_sock::PathWatcher::start("stage-live-log", vec![path.clone()], log_changed);
        if watcher.is_none() {
            log::warn!(
                "glyph-host: cannot watch Relax's session log {}; live verdicts arrive with the next wake",
                path.display()
            );
        }
        log::info!(
            "glyph-host: live tree on; edits to Stage's source patch this process (verdicts from {})",
            path.display()
        );
        *guard = Some(Session {
            log: SessionLog::at_end(path),
            verdicts: VecDeque::new(),
            next_seq: 1,
            seen: 0,
            restart_pending: None,
            restart_announced: false,
            restarted_for,
            restart_ms,
            in_memory: Vec::new(),
            pending: Vec::new(),
            undelivered: Vec::new(),
            root: source_root()
                .canonicalize()
                .unwrap_or_else(|_| source_root()),
            watcher,
        });
    }

    pub(super) fn tick() -> Tick {
        let mut out = Tick::default();
        let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_mut() else {
            return out;
        };
        if PATCHED.swap(false, Ordering::AcqRel) {
            // Advances the cursor; patched functions run their new code at their next call.
            let _ = std::relax::patched(&mut session.seen);
            out.redraw = true;
        }
        out.verdicts.append(&mut session.undelivered);
        // Without a watch every tick looks; with one, only a tick the log's change woke.
        if session.watcher.is_none() || LOG_CHANGED.swap(false, Ordering::AcqRel) {
            let mut fresh = absorb(session, None);
            out.verdicts.append(&mut fresh);
        }
        // A person's or an agent's `relax inspect <pid> session relaunch` asks the same way.
        if session.restart_pending.is_none() && std::relax::restart_requested() {
            session.restart_pending = Some(std::relax::restart_reason());
        }
        if !session.restart_announced {
            if let Some(why) = &session.restart_pending {
                log::info!("glyph-host: a live edit needs a restart: {why}");
                session.restart_announced = true;
                out.restart_due = true;
            }
        }
        out
    }

    pub(super) fn status() -> TreeStatus {
        let guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(session) => TreeStatus {
                live: true,
                log: Some(session.log.path.display().to_string()),
                restart_pending: session.restart_pending.clone(),
                restarted_for: session.restarted_for.clone(),
                restart_ms: session.restart_ms,
                in_memory: session.in_memory.iter().map(|(p, _)| p.clone()).collect(),
                verdicts: session.verdicts.iter().cloned().collect(),
            },
            None => TreeStatus::default(),
        }
    }

    pub(super) fn restart_if_due() {
        let why = {
            let guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|s| s.restart_pending.clone())
        };
        let Some(why) = why else {
            return;
        };
        log::info!("glyph-host: restarting to apply a live edit: {why}");
        // Replaces this process with a fresh run of the same command line; the new run reads
        // `why` back with `restored_state`. Returns only when the restart failed.
        std::relax::restart_now(&why);
        log::error!("glyph-host: the restart for a live edit failed; Stage has exited");
    }
}

/// At boot: start following Relax's live session. `wake` wakes the event loop.
pub fn start(wake: Arc<dyn Fn() + Send + Sync>) {
    #[cfg(relax)]
    session::start(wake);
    #[cfg(not(relax))]
    drop(wake);
}

/// Once per event-loop tick.
#[must_use]
pub fn tick() -> Tick {
    #[cfg(relax)]
    return session::tick();
    #[cfg(not(relax))]
    Tick::default()
}

/// The tree's state for `stagectl live list`.
#[must_use]
pub fn status() -> TreeStatus {
    #[cfg(relax)]
    return session::status();
    #[cfg(not(relax))]
    TreeStatus::default()
}

/// Give the running Stage a new text for one of its own source files (`path` relative to the
/// source tree, or absolute inside it). The file is not touched unless `keep`: then a text that
/// lands is also written to it, and the tree is the edit. Relax's verdict (what changed, the
/// compiler's reasons, the timings) follows as a [`TreeVerdict`].
#[must_use]
pub fn patch(path: &str, text: &str, keep: bool) -> PatchReply {
    #[cfg(relax)]
    return session::patch(path, text, keep);
    #[cfg(not(relax))]
    {
        let _ = (text, keep);
        PatchReply {
            status: PatchStatus::NotLive,
            path: path.to_owned(),
            kept: false,
            note: None,
        }
    }
}

/// Put a file's own text back into the running Stage, undoing every [`patch`] of it that was
/// not kept.
#[must_use]
pub fn revert(path: &str) -> PatchReply {
    #[cfg(relax)]
    return session::revert(path);
    #[cfg(not(relax))]
    PatchReply {
        status: PatchStatus::NotLive,
        path: path.to_owned(),
        kept: false,
        note: None,
    }
}

/// After the event loop has returned: when an edit asked for a restart, replace this process
/// with a fresh run of the same command line. Returns when no restart is due.
pub fn restart_if_due() {
    #[cfg(relax)]
    session::restart_if_due();
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Write;

    use super::*;

    const PATCH: &str = r#"{"event":"edit","t":1797565877534,"pid":7,"files":"sections.rs","paths":["/src/crates/glyph-ui/src/dock/sections.rs"],"items":[{"path":"glyph_ui::dock::sections::::workspaces","file":"/src/crates/glyph-ui/src/dock/sections.rs","line":120,"first_code_ms":1,"linked":"ahead"},{"path":"glyph_ui::dock::sections::::controls","file":"/src/x.rs","line":165,"first_code_ms":1,"linked":"ahead"}],"rung":"patch","changed":2,"fns":2,"rebuilt":2,"ms":{"detect":0.0,"parse":43.9,"check":65.8,"compile":4.2,"install":0.1,"work":114.0,"total":229.8},"reasons":[]}"#;
    const VERIFIED: &str = r#"{"event":"patch_verified","edit":"sections.rs","group":1,"fns":2,"unchecked":0,"ms":5.0}"#;
    const REFUSE: &str = r#"{"event":"edit","t":1797565879389,"pid":7,"files":"sections.rs","paths":["/src/crates/glyph-ui/src/dock/sections.rs"],"items":[],"rung":"refuse","changed":1,"fns":0,"ms":{"work":59.2,"total":178.2},"reasons":["/src/crates/glyph-ui/src/dock/sections.rs:169:19: E0308: mismatched types: expected `u8`, found `&str`"]}"#;

    fn scratch_file(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "glyph-live-tree-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir scratch");
        dir.join("session.jsonl")
    }

    fn append(path: &PathBuf, bytes: &str) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open log");
        f.write_all(bytes.as_bytes()).expect("append");
    }

    #[test]
    fn a_patch_record_becomes_an_applied_verdict() {
        let Some(Record::Edit(v)) = parse_record(PATCH) else {
            panic!("not an edit");
        };
        assert_eq!(v.rung, Rung::Patch);
        assert!(v.applied);
        assert_eq!(v.files, ["/src/crates/glyph-ui/src/dock/sections.rs"]);
        assert_eq!(
            v.items,
            [
                "glyph_ui::dock::sections::workspaces",
                "glyph_ui::dock::sections::controls"
            ]
        );
        assert_eq!(v.fns, 2);
        assert!((v.work_ms - 114.0).abs() < 1e-9 && (v.total_ms - 229.8).abs() < 1e-9);
        assert!(v.reasons.is_empty() && !v.verified);
    }

    #[test]
    fn a_refusal_keeps_the_compilers_reasons() {
        let Some(Record::Edit(v)) = parse_record(REFUSE) else {
            panic!("not an edit");
        };
        assert_eq!(v.rung, Rung::Refuse);
        assert!(!v.applied);
        assert_eq!(v.reasons.len(), 1);
        assert!(v.reasons[0].contains("sections.rs:169:19: E0308"));
    }

    #[test]
    fn every_rung_word_is_known() {
        for (word, rung) in [
            ("patch", Rung::Patch),
            ("partial", Rung::Partial),
            ("incomplete", Rung::Incomplete),
            ("unchanged", Rung::Unchanged),
            ("restart", Rung::Restart),
            ("refuse", Rung::Refuse),
        ] {
            assert_eq!(Rung::parse(word), rung, "{word}");
            assert_eq!(rung.as_str(), word);
        }
        assert_eq!(Rung::parse("something-new"), Rung::Unknown);
    }

    #[test]
    fn applied_means_the_running_code_is_the_text() {
        const NONE: &str = "incomplete: 0 item(s) kept at their running version";
        const ONE: &str = "incomplete: 1 item(s) kept at their running version";
        for (rung, fns, reason, applied) in [
            ("patch", 2, "", true),
            ("patch", 0, "", true),
            ("unchanged", 0, "", true),
            ("partial", 1, NONE, true),
            // A text that already ran: nothing to install, nothing held back.
            ("partial", 0, NONE, true),
            ("partial", 0, ONE, false),
            // Some of it runs, some is held back: not the text yet.
            ("partial", 2, ONE, false),
            ("incomplete", 0, "incomplete: no item applied", false),
            ("restart", 0, "/src/a.rs:1:2: const fn `new` changed", false),
            ("refuse", 0, "/src/a.rs:1:2: E0308: mismatched types", false),
        ] {
            assert_eq!(
                streamed(rung, fns, reason).applied,
                applied,
                "{rung} with {fns} fn(s): {reason}"
            );
        }
    }

    #[test]
    fn other_lines_are_not_records() {
        assert_eq!(parse_record(""), None);
        assert_eq!(parse_record("not json"), None);
        assert_eq!(parse_record(r#"{"event":"restart","ok":true}"#), None);
        assert_eq!(parse_record(r#"{"event":"edit"}"#), None);
    }

    #[test]
    fn verification_marks_the_newest_applied_verdict_of_that_file() {
        let mut kept = VecDeque::new();
        let mut seq = 1;
        let first = fold_record(&mut kept, &mut seq, parse_record(PATCH).unwrap()).unwrap();
        assert_eq!(first.seq, 1);
        let refused = fold_record(&mut kept, &mut seq, parse_record(REFUSE).unwrap()).unwrap();
        assert_eq!(refused.seq, 2);
        assert_eq!(
            fold_record(&mut kept, &mut seq, parse_record(VERIFIED).unwrap()),
            None
        );
        assert!(kept[0].verified, "the patch is verified");
        assert!(!kept[1].verified, "a refusal is never verified");
        // A verification naming another file marks nothing, nor one whose name only ends
        // the same way.
        kept[0].verified = false;
        let suffix = Record::Verified {
            edit: "ions.rs".to_owned(),
        };
        assert_eq!(fold_record(&mut kept, &mut seq, suffix), None);
        assert!(!kept[0].verified);
        let other = Record::Verified {
            edit: "chrome.rs".to_owned(),
        };
        assert_eq!(fold_record(&mut kept, &mut seq, other), None);
        assert!(!kept[0].verified);
    }

    #[test]
    fn only_the_latest_verdicts_are_kept() {
        let mut kept = VecDeque::new();
        let mut seq = 1;
        for _ in 0..MAX_VERDICTS + 5 {
            let _ = fold_record(&mut kept, &mut seq, parse_record(PATCH).unwrap());
        }
        assert_eq!(kept.len(), MAX_VERDICTS);
        assert_eq!(kept.front().unwrap().seq, 6);
        assert_eq!(kept.back().unwrap().seq, (MAX_VERDICTS + 5) as u64);
    }

    #[test]
    fn the_log_is_followed_from_its_end_in_whole_lines() {
        let path = scratch_file("follow");
        append(&path, "{\"event\":\"edit\",\"old\":true}\n");
        let mut log = SessionLog::at_end(path.clone());
        assert!(
            log.drain_lines().is_empty(),
            "earlier runs' lines are skipped"
        );

        let (head, rest) = PATCH.split_at(40);
        append(&path, head);
        assert!(log.drain_lines().is_empty(), "half a line is not a line");
        append(&path, rest);
        append(&path, "\n");
        append(&path, REFUSE);
        append(&path, "\n\n");
        let lines = log.drain_lines();
        assert_eq!(lines, [PATCH, REFUSE]);
        assert!(log.drain_lines().is_empty());
    }

    #[test]
    fn a_missing_or_replaced_log_reads_from_its_start() {
        let path = scratch_file("replace");
        let mut log = SessionLog::at_end(path.clone());
        assert!(log.drain_lines().is_empty(), "no file yet");
        append(&path, &format!("{PATCH}\n{REFUSE}\n"));
        assert_eq!(log.drain_lines().len(), 2);
        std::fs::write(&path, format!("{VERIFIED}\n")).expect("replace");
        assert_eq!(log.drain_lines(), [VERIFIED]);
    }

    fn streamed(rung: &str, fns: u32, reason: &str) -> TreeVerdict {
        let line = format!(
            r#"{{"event":"edit","t":1,"paths":["/src/a.rs"],"rung":"{rung}","fns":{fns},"reasons":["{reason}"]}}"#
        );
        let Some(Record::Edit(v)) = parse_record(&line) else {
            panic!("{rung} is not an edit");
        };
        v
    }

    #[test]
    fn a_streamed_text_says_how_many_items_it_held_back() {
        let reasons = |r: &str| vec![r.to_owned()];
        assert_eq!(
            held_back(&reasons(
                "incomplete: 0 item(s) kept at their running version"
            )),
            Some(0)
        );
        assert_eq!(
            held_back(&reasons(
                "incomplete: 3 item(s) kept at their running version"
            )),
            Some(3)
        );
        assert_eq!(
            held_back(&reasons("incomplete: no item applied")),
            Some(u64::MAX)
        );
        assert_eq!(
            held_back(&reasons("/src/a.rs:1:2: E0308: mismatched types")),
            None
        );
        assert_eq!(held_back(&[]), None);
    }

    #[test]
    fn a_verdict_with_items_held_back_is_interim() {
        const NONE: &str = "incomplete: 0 item(s) kept at their running version";
        const ONE: &str = "incomplete: 1 item(s) kept at their running version";
        for (rung, fns, reason, interim) in [
            ("partial", 1, NONE, false),
            ("partial", 0, NONE, false),
            ("partial", 0, ONE, true),
            ("partial", 2, ONE, true),
            ("incomplete", 0, "incomplete: no item applied", true),
            ("refuse", 0, "/src/a.rs:1:2: E0308: mismatched types", false),
            ("restart", 0, "/src/a.rs:1:2: const fn `new` changed", false),
            ("unchanged", 0, "", false),
        ] {
            let v = streamed(rung, fns, reason);
            assert_eq!(v.interim, interim, "{rung} {fns} {reason}");
            assert!(
                !(v.interim && v.applied),
                "never both: {rung} {fns} {reason}"
            );
        }
    }

    #[test]
    fn a_feed_is_judged_by_relaxs_answer_and_its_own_record() {
        const NONE: &str = "incomplete: 0 item(s) kept at their running version";
        const ONE: &str = "incomplete: 1 item(s) kept at their running version";
        let installed = streamed("partial", 1, NONE);
        let same_text = streamed("partial", 0, NONE);
        let bad_text = streamed("partial", 0, ONE);
        let nothing = streamed("incomplete", 0, "incomplete: no item applied");
        assert_eq!(feed_status(0, Some(&installed)), PatchStatus::Applied);
        assert_eq!(feed_status(0, None), PatchStatus::Applied);
        assert_eq!(
            feed_status(1, Some(&same_text)),
            PatchStatus::Applied,
            "nothing to install and nothing held back: it already runs"
        );
        assert_eq!(feed_status(1, Some(&bad_text)), PatchStatus::NotApplied);
        assert_eq!(feed_status(1, Some(&nothing)), PatchStatus::NotApplied);
        assert_eq!(
            feed_status(1, None),
            PatchStatus::Pending,
            "no record: Relax queued the text behind another"
        );
        assert_eq!(feed_status(2, Some(&bad_text)), PatchStatus::NeedsRestart);
        assert_eq!(feed_status(3, None), PatchStatus::Refused);
        assert_eq!(feed_status(9, Some(&installed)), PatchStatus::Refused);
    }

    #[test]
    fn a_guests_edit_record_is_not_a_tree_edit() {
        let root = std::path::Path::new("/src");
        let Some(Record::Edit(tree)) = parse_record(PATCH) else {
            panic!("not an edit");
        };
        assert!(is_tree_edit(root, &tree));
        assert!(!is_tree_edit(std::path::Path::new("/elsewhere"), &tree));
        // A streamed guest: Relax names it as it was loaded, never by a path in the tree.
        let guest = r#"{"event":"edit","t":1,"pid":7,"files":"ticker.rs","paths":["ticker.rs"],"items":[],"rung":"partial","fns":1,"ms":{"work":1.8,"total":1.8},"reasons":["incomplete: 0 item(s) kept at their running version"]}"#;
        let Some(Record::Edit(guest)) = parse_record(guest) else {
            panic!("not an edit");
        };
        assert_eq!(guest.rung, Rung::Partial);
        assert!(
            guest.applied,
            "a partial edit that installed a function is applied"
        );
        assert!(!is_tree_edit(root, &guest));
        // Nothing of a streamed text was complete: partial, and nothing runs it.
        let empty = r#"{"event":"edit","t":1,"paths":["/src/a.rs"],"items":[],"rung":"partial","fns":0,"ms":{},"reasons":["incomplete: 1 item(s) kept at their running version"]}"#;
        let Some(Record::Edit(empty)) = parse_record(empty) else {
            panic!("not an edit");
        };
        assert_eq!(empty.rung, Rung::Partial);
        assert!(!empty.applied);
    }

    #[test]
    fn a_patch_names_only_rust_files_inside_the_tree() {
        let root = scratch_file("resolve");
        let root = root.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("crates/a/src/lib.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("notes.md"), "x").unwrap();
        let outside = scratch_file("outside");
        std::fs::write(outside.with_extension("rs"), "fn b() {}\n").unwrap();

        let inside = resolve_source(&root, "crates/a/src/lib.rs").unwrap();
        assert!(inside.is_absolute() && inside.ends_with("crates/a/src/lib.rs"));
        assert_eq!(
            resolve_source(&root, &inside.display().to_string()).unwrap(),
            inside,
            "an absolute path inside the tree is the same file"
        );
        assert!(resolve_source(&root, "crates/a/src/../src/lib.rs").is_ok());
        for bad in [
            "crates/a/src/missing.rs",
            "notes.md",
            "crates/a/src",
            "../../../../etc/hostname",
        ] {
            assert!(resolve_source(&root, bad).is_err(), "{bad}");
        }
        let escape = outside.with_extension("rs").display().to_string();
        let err = resolve_source(&root, &escape).unwrap_err();
        assert!(err.contains("outside the source tree"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_patch_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let file = scratch_file("mode").with_extension("rs");
        std::fs::write(&file, "fn a() {}\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        // What the atomic write does by itself, so this test can fail: the file turns private.
        local_sock::write_atomic(&file, b"fn b() {}\n").unwrap();
        assert_eq!(mode(&file), 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_kept(&file, "fn c() {}\n").unwrap();
        assert_eq!(mode(&file), 0o644);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn c() {}\n");
    }

    #[test]
    fn a_rustc_build_has_no_live_tree() {
        if cfg!(relax) {
            return;
        }
        start(Arc::new(|| {}));
        assert_eq!(tick(), Tick::default());
        assert_eq!(status(), TreeStatus::default());
        assert!(!status().live);
        assert_eq!(
            patch("crates/x.rs", "fn x() {}", true).status,
            PatchStatus::NotLive
        );
        assert_eq!(revert("crates/x.rs").status, PatchStatus::NotLive);
        restart_if_due();
    }
}
