//! `stagectl live …`: guest modules of a Stage that runs as a Relax live session.
//!
//! `load` and `stream` carry source text, so they are run here rather than turned into one
//! command up front: `stream` sends the whole text so far each time more of it arrives on
//! stdin, and once more, marked done, at the end.
//!
//! `patch` and `revert` change Stage's own source. Stage answers at once whether the text
//! landed; when it did not, the compiler's reasons come about a second later as an event, so
//! these two verbs subscribe to Stage's events before they send and wait for that verdict.
//! A patch succeeds when Stage runs the new text and, with `--keep`, the file holds it too;
//! a kept text that needs a fresh process succeeds as well, since Stage restarts into it.
//!
//! A reply has two levels. The transport's `ok` says Stage handled the command. The verdict's
//! own `ok`, inside `result`, says whether the guest's code was taken: a refused load is a
//! handled command whose verdict carries the compiler's text. The exit code follows the verdict.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use glyph_port::{
    validate_live_hook, validate_live_name, validate_live_path, ControlCommand, ControlResponse,
    LiveCommand, MAX_LIVE_SOURCE_BYTES,
};
use serde_json::Value;

use crate::{read_bounded_utf8, EXIT_ERR, EXIT_OK};

/// Input source for `stagectl live eval`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EvalInput {
    /// Read snippet from stdin (`-`).
    Stdin,
    /// Explicit file path (`--file PATH`).
    File(String),
    /// Inline Rust snippet or path to an existing file on disk (checked at run time).
    CodeOrFile(String),
}

/// One parsed `live` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LiveAction {
    /// `live load NAME [FILE|-] [--keep]`: the source is FILE, or stdin for `-` or no FILE.
    Load {
        name: String,
        file: String,
        keep: bool,
    },
    /// `live stream NAME`: stdin, sent as it arrives.
    Stream { name: String },
    /// `live patch PATH [FILE|-] [--keep]`: a new text for one of Stage's own source files.
    Patch {
        path: String,
        file: String,
        keep: bool,
    },
    /// `live eval <CODE|FILE|->` (or `--file PATH`): one-shot sandboxed Rust REPL evaluation.
    Eval { input: EvalInput },
    /// `unload`, `keep`, `drop`, `list`, `enable`, `disable`, `call`, `send`, `revert`: one command.
    Send(LiveCommand),
}

/// How long `patch` and `revert` wait for Relax's reasons after a text did not land. Relax
/// reports a text that does not compile once it has stood still for about a second.
const TREE_VERDICT_WAIT: Duration = Duration::from_secs(4);

/// Stage's event stream, one event at a time.
trait Events {
    /// The next event, or `None` when `wait` passes or the stream ends first.
    fn next(&mut self, wait: Duration) -> Result<Option<Value>, String>;
}

type OpenEvents<'a> = &'a mut dyn FnMut() -> Result<Box<dyn Events>, String>;

const USAGE: &str = "live <load NAME [FILE|-] [--keep] | stream NAME | unload NAME | \
     enable NAME [--hook HOOK] | disable NAME [--hook HOOK] | eval <CODE|FILE|-> | \
     send NAME TOPIC [PAYLOAD] | keep NAME | drop NAME | list | call NAME [PAYLOAD] | \
     patch PATH [FILE|-] [--keep] | revert PATH>";

/// Parse the arguments after `live` (all arguments before `--` treated as option-eligible).
#[cfg(test)]
pub(crate) fn parse(args: &[String]) -> Result<LiveAction, String> {
    parse_with_literal(args, usize::MAX)
}

/// Parse the arguments after `live`, treating arguments at index `>= literal_from` as literal.
pub(crate) fn parse_with_literal(
    args: &[String],
    literal_from: usize,
) -> Result<LiveAction, String> {
    let (verb, rest) = args
        .split_first()
        .ok_or_else(|| format!("missing live subcommand (usage: {USAGE})"))?;
    let rest_literal = literal_from.saturating_sub(1);
    if verb == "call" {
        // Everything after the name is the payload, whatever it looks like.
        let (name, words) = rest
            .split_first()
            .ok_or_else(|| format!("'live call' needs a NAME (usage: {USAGE})"))?;
        let cmd = LiveCommand::Call {
            name: name.clone(),
            payload: words.join(" "),
        };
        cmd.validate()?;
        return Ok(LiveAction::Send(cmd));
    }
    if verb == "send" {
        let Some((name, after_name)) = rest.split_first() else {
            return Err(format!("'live send' needs NAME and TOPIC (usage: {USAGE})"));
        };
        let Some((topic, words)) = after_name.split_first() else {
            return Err(format!(
                "'live send' needs a TOPIC after '{name}' (usage: {USAGE})"
            ));
        };
        if rest_literal > 1 && topic.starts_with('-') {
            return Err(format!("unknown option '{topic}' for 'live send'"));
        }
        let cmd = LiveCommand::Send {
            name: name.clone(),
            topic: topic.clone(),
            payload: words.join(" "),
        };
        cmd.validate()?;
        return Ok(LiveAction::Send(cmd));
    }
    if verb == "eval" {
        return parse_eval(rest, rest_literal);
    }
    if verb == "enable" || verb == "disable" {
        return parse_toggle(verb, rest, rest_literal);
    }
    let mut keep = false;
    let mut positional: Vec<&str> = Vec::new();
    for (idx, arg) in rest.iter().enumerate() {
        let is_lit = idx >= rest_literal;
        match arg.as_str() {
            "--keep" if !is_lit && (verb == "load" || verb == "patch") => keep = true,
            "-" => positional.push("-"),
            flag if !is_lit && flag.starts_with('-') => {
                return Err(format!("unknown option '{flag}' for 'live {verb}'"));
            }
            value => positional.push(value),
        }
    }
    let named = |max: usize| -> Result<String, String> {
        let name = positional
            .first()
            .ok_or_else(|| format!("'live {verb}' needs a NAME (usage: {USAGE})"))?;
        if let Some(extra) = positional.get(max) {
            return Err(format!("unexpected argument '{extra}' for 'live {verb}'"));
        }
        validate_live_name(name)?;
        Ok((*name).to_owned())
    };
    // A source path of Stage's own tree, for `patch` and `revert`: any shape but an empty one.
    let pathed = |max: usize| -> Result<String, String> {
        let path = positional
            .first()
            .ok_or_else(|| format!("'live {verb}' needs a PATH (usage: {USAGE})"))?;
        if let Some(extra) = positional.get(max) {
            return Err(format!("unexpected argument '{extra}' for 'live {verb}'"));
        }
        validate_live_path(path)?;
        Ok((*path).to_owned())
    };
    match verb.as_str() {
        "patch" => Ok(LiveAction::Patch {
            path: pathed(2)?,
            file: positional.get(1).copied().unwrap_or("-").to_owned(),
            keep,
        }),
        "revert" => Ok(LiveAction::Send(LiveCommand::Revert { path: pathed(1)? })),
        "load" => Ok(LiveAction::Load {
            name: named(2)?,
            file: positional.get(1).copied().unwrap_or("-").to_owned(),
            keep,
        }),
        "stream" => Ok(LiveAction::Stream { name: named(1)? }),
        "unload" => Ok(LiveAction::Send(LiveCommand::Unload { name: named(1)? })),
        "keep" => Ok(LiveAction::Send(LiveCommand::Keep { name: named(1)? })),
        "drop" => Ok(LiveAction::Send(LiveCommand::Drop { name: named(1)? })),
        "list" => match positional.first() {
            Some(extra) => Err(format!("unexpected argument '{extra}' for 'live list'")),
            None => Ok(LiveAction::Send(LiveCommand::List)),
        },
        other => Err(format!(
            "unknown live subcommand '{other}' (usage: {USAGE})"
        )),
    }
}

fn parse_toggle(verb: &str, rest: &[String], literal_from: usize) -> Result<LiveAction, String> {
    let mut name: Option<String> = None;
    let mut hook: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        let is_lit = i >= literal_from;
        if !is_lit && arg == "--hook" {
            if hook.is_some() {
                return Err(format!("--hook given more than once for 'live {verb}'"));
            }
            let val = rest
                .get(i + 1)
                .ok_or_else(|| format!("--hook requires a hook name for 'live {verb}'"))?;
            validate_live_hook(val)?;
            hook = Some(val.trim().to_owned());
            i += 2;
        } else if !is_lit && arg.starts_with("--hook=") {
            if hook.is_some() {
                return Err(format!("--hook given more than once for 'live {verb}'"));
            }
            let val = arg.strip_prefix("--hook=").unwrap_or("");
            validate_live_hook(val)?;
            hook = Some(val.trim().to_owned());
            i += 1;
        } else if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'live {verb}'"));
        } else if name.is_none() {
            validate_live_name(arg)?;
            name = Some(arg.clone());
            i += 1;
        } else {
            return Err(format!("unexpected argument '{arg}' for 'live {verb}'"));
        }
    }
    let name = name.ok_or_else(|| format!("'live {verb}' needs a NAME (usage: {USAGE})"))?;
    let cmd = if verb == "enable" {
        LiveCommand::Enable { name, hook }
    } else {
        LiveCommand::Disable { name, hook }
    };
    cmd.validate()?;
    Ok(LiveAction::Send(cmd))
}

fn parse_eval(rest: &[String], literal_from: usize) -> Result<LiveAction, String> {
    let mut file_flag: Option<String> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        let is_lit = i >= literal_from;
        if !is_lit && arg == "--file" {
            if file_flag.is_some() {
                return Err("--file given more than once for 'live eval'".to_owned());
            }
            let val = rest
                .get(i + 1)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "--file requires a path (or '-') for 'live eval'".to_owned())?;
            file_flag = Some(val.clone());
            i += 2;
        } else if !is_lit && arg.starts_with("--file=") {
            if file_flag.is_some() {
                return Err("--file given more than once for 'live eval'".to_owned());
            }
            let val = arg.strip_prefix("--file=").unwrap_or("");
            if val.trim().is_empty() {
                return Err("--file requires a path (or '-') for 'live eval'".to_owned());
            }
            file_flag = Some(val.to_owned());
            i += 1;
        } else if !is_lit && arg == "-" {
            positional.push("-");
            i += 1;
        } else if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'live eval'"));
        } else {
            positional.push(arg.as_str());
            i += 1;
        }
    }
    if let Some(path) = file_flag {
        if let Some(extra) = positional.first() {
            return Err(format!("unexpected argument '{extra}' for 'live eval'"));
        }
        let input = if path == "-" {
            EvalInput::Stdin
        } else {
            EvalInput::File(path)
        };
        return Ok(LiveAction::Eval { input });
    }
    match positional.as_slice() {
        [] => Err(format!(
            "'live eval' needs code, a file path, or '-' (usage: {USAGE})"
        )),
        ["-"] => Ok(LiveAction::Eval {
            input: EvalInput::Stdin,
        }),
        [raw] => {
            if raw.trim().is_empty() {
                return Err("eval snippet must not be empty".to_owned());
            }
            Ok(LiveAction::Eval {
                input: EvalInput::CodeOrFile((*raw).to_owned()),
            })
        }
        [_, extra, ..] => Err(format!(
            "unexpected argument '{extra}' for 'live eval' (quote multi-word Rust code as a single argument)"
        )),
    }
}

/// Run a parsed `live` invocation against the Stage at `socket`.
pub(crate) fn run<W1: Write, W2: Write>(
    socket: &Path,
    action: LiveAction,
    raw_json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    let mut send = |cmd: ControlCommand| send_to(socket, cmd);
    let mut events = || open_events(socket);
    let mut stdin = io::stdin().lock();
    let code = run_with(
        &mut send,
        &mut events,
        &mut stdin,
        action,
        raw_json,
        stdout,
        stderr,
    );
    ExitCode::from(code)
}

#[cfg(unix)]
struct SocketEvents {
    reader: io::BufReader<std::os::unix::net::UnixStream>,
    /// What has arrived of the line being read: a wait that ends inside a line leaves it here
    /// for the next call.
    pending: Vec<u8>,
}

#[cfg(unix)]
impl Events for SocketEvents {
    fn next(&mut self, wait: Duration) -> Result<Option<Value>, String> {
        use std::io::BufRead;
        if wait.is_zero() {
            return Ok(None);
        }
        self.reader
            .get_ref()
            .set_read_timeout(Some(wait))
            .map_err(|e| format!("event stream: {e}"))?;
        let limit = glyph_port::control::MAX_CONTROL_RESPONSE_BYTES as u64 + 1;
        let room = limit.saturating_sub(self.pending.len() as u64);
        match (&mut self.reader)
            .take(room)
            .read_until(b'\n', &mut self.pending)
        {
            Ok(_) if self.pending.last() == Some(&b'\n') => {
                let line = std::mem::take(&mut self.pending);
                serde_json::from_slice(&line)
                    .map(Some)
                    .map_err(|e| format!("invalid event from Stage: {e}"))
            }
            // The stream ended, or the line is over the limit: no more events.
            Ok(_) => Ok(None),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(format!("reading Stage's events: {e}")),
        }
    }
}

#[cfg(unix)]
fn open_events(socket: &Path) -> Result<Box<dyn Events>, String> {
    let reader = crate::stagectl_tour::open_event_stream(socket)?;
    Ok(Box::new(SocketEvents {
        reader,
        pending: Vec::new(),
    }))
}

#[cfg(not(unix))]
fn open_events(_socket: &Path) -> Result<Box<dyn Events>, String> {
    Err("stagectl requires Unix domain sockets (unsupported on this platform)".to_owned())
}

#[cfg(unix)]
fn send_to(socket: &Path, cmd: ControlCommand) -> Result<ControlResponse, String> {
    crate::send_one_request(socket, cmd)
}

#[cfg(not(unix))]
fn send_to(_socket: &Path, _cmd: ControlCommand) -> Result<ControlResponse, String> {
    Err("stagectl requires Unix domain sockets (unsupported on this platform)".to_owned())
}

type Send<'a> = &'a mut dyn FnMut(ControlCommand) -> Result<ControlResponse, String>;

/// [`run`] over any transport and any input, returning the exit code.
fn run_with<W1: Write, W2: Write>(
    send: Send<'_>,
    events: OpenEvents<'_>,
    input: &mut dyn Read,
    action: LiveAction,
    raw_json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> u8 {
    let outcome = match action {
        LiveAction::Load { name, file, keep } => read_source(&file, input).and_then(|source| {
            let cmd = LiveCommand::Load { name, source, keep };
            exchange(send, cmd, raw_json, stdout).map(|(took, _)| took)
        }),
        LiveAction::Stream { name } => stream(send, input, &name, raw_json, stdout),
        LiveAction::Patch { path, file, keep } => read_source(&file, input).and_then(|text| {
            let cmd = LiveCommand::Patch { path, text, keep };
            patch_exchange(send, events, cmd, raw_json, stdout)
        }),
        LiveAction::Eval { input: eval_input } => {
            read_eval_source(&eval_input, input).and_then(|source| {
                let cmd = LiveCommand::Eval { source };
                exchange(send, cmd, raw_json, stdout).map(|(took, _)| took)
            })
        }
        LiveAction::Send(cmd @ LiveCommand::Revert { .. }) => {
            patch_exchange(send, events, cmd, raw_json, stdout)
        }
        LiveAction::Send(cmd) => exchange(send, cmd, raw_json, stdout).map(|(took, _)| took),
    };
    match outcome {
        Ok(true) => EXIT_OK,
        Ok(false) => EXIT_ERR,
        Err(msg) => {
            let _ = writeln!(stderr, "error: {}", printable(&msg));
            EXIT_ERR
        }
    }
}

/// The source of a `load`: `file`, or `input` when `file` is `-`.
fn read_source(file: &str, input: &mut dyn Read) -> Result<String, String> {
    let max = MAX_LIVE_SOURCE_BYTES as u64;
    if file == "-" {
        return read_bounded_utf8(input, max, "stdin live source");
    }
    let f =
        std::fs::File::open(file).map_err(|e| format!("failed opening live source {file}: {e}"))?;
    read_bounded_utf8(f, max, file)
}

/// Resolve the Rust snippet for `live eval`: stdin (`-`), explicit file (`--file`), an existing
/// file on disk, or inline Rust code.
fn read_eval_source(eval_input: &EvalInput, input: &mut dyn Read) -> Result<String, String> {
    let max = MAX_LIVE_SOURCE_BYTES as u64;
    match eval_input {
        EvalInput::Stdin => read_bounded_utf8(input, max, "stdin live eval"),
        EvalInput::File(file) => read_source(file, input),
        EvalInput::CodeOrFile(raw) => {
            if !raw.contains('\n') && !raw.contains('\0') {
                let p = Path::new(raw);
                if p.is_file() {
                    return read_source(raw, input);
                }
                if p.is_dir() {
                    return Err(format!("eval path '{raw}' is a directory"));
                }
            }
            if raw.len() > MAX_LIVE_SOURCE_BYTES {
                return Err(format!(
                    "eval snippet is {} bytes; the limit is {MAX_LIVE_SOURCE_BYTES}",
                    raw.len()
                ));
            }
            if raw.trim().is_empty() {
                return Err("eval snippet must not be empty".to_owned());
            }
            Ok(raw.clone())
        }
    }
}

/// `patch` and `revert`: send, print the reply and, when the text did not land at once, wait
/// for Relax's verdict on Stage's event stream and print what it says.
fn patch_exchange<W: Write>(
    send: Send<'_>,
    events: OpenEvents<'_>,
    cmd: LiveCommand,
    raw_json: bool,
    stdout: &mut W,
) -> Result<bool, String> {
    // Subscribed before the text is sent, so its verdict cannot pass unseen. Without a
    // stream the reply still stands; only the reasons are missing.
    let mut stream = events().ok();
    let keep = matches!(cmd, LiveCommand::Patch { keep: true, .. });
    // Stage reads Relax's records a tick after they are written, so the verdict of the patch
    // before this one can still arrive on this stream. Relax stamps each record when it
    // writes it: only records from now on are about this text.
    let sent_ms = unix_ms_now();
    let (took, result) = exchange(send, cmd, raw_json, stdout)?;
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
        Some(path) if keep && landed_later => file_holds_running_text(send, path)?,
        _ => false,
    };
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
fn file_holds_running_text(send: Send<'_>, path: &str) -> Result<bool, String> {
    let resp = send(ControlCommand::Live {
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
fn runs_the_text(event: &Value) -> bool {
    !is_interim(event) && flag(event, "applied")
}

/// Whether a tree verdict is one Relax wrote while the text still held items back, so its
/// refusal is yet to come. Stage decides that (`live::tree`) and says it in the event: the
/// reasons alone do not tell, since a text that landed whole is logged as "incomplete: 0
/// item(s) kept at their running version".
fn is_interim(event: &Value) -> bool {
    flag(event, "interim")
}

/// Whether a tree verdict is the record of a text that was fed to Relax (a patch), not of a
/// file that was saved: a fed text's record always carries an `incomplete:` line, which says
/// how many of its items were held back, none included.
fn is_of_a_fed_text(event: &Value) -> bool {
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
fn await_tree_verdict(
    events: &mut dyn Events,
    path: &str,
    sent_ms: u64,
    wait: Duration,
) -> Result<Option<Value>, String> {
    let deadline = Instant::now() + wait;
    let mut interim = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Some(event) = events.next(left)? else {
            return Ok(interim);
        };
        let about_path = event
            .get("files")
            .and_then(Value::as_array)
            .is_some_and(|files| files.iter().any(|f| f.as_str() == Some(path)));
        if text_of(&event, "event") != Some("live_tree_edit") || !about_path {
            continue;
        }
        // Written before this text was sent: the verdict of an earlier one.
        if event
            .get("at_ms")
            .and_then(Value::as_u64)
            .is_some_and(|at| at < sent_ms)
        {
            continue;
        }
        if is_interim(&event) {
            interim = Some(event);
        } else if is_of_a_fed_text(&event)
            || matches!(text_of(&event, "rung"), Some("refuse" | "restart"))
        {
            return Ok(Some(event));
        }
    }
}

/// Send one command and print its verdict: whether it took, and the reply's `result`.
fn exchange<W: Write>(
    send: Send<'_>,
    cmd: LiveCommand,
    raw_json: bool,
    stdout: &mut W,
) -> Result<(bool, Value), String> {
    cmd.validate()?;
    let resp = send(ControlCommand::Live {
        command: cmd.clone(),
    })?;
    let result = resp.result.clone().unwrap_or(Value::Null);
    if raw_json {
        let line = serde_json::to_string(&resp).map_err(|e| format!("encoding the reply: {e}"))?;
        let _ = writeln!(stdout, "{line}");
    } else {
        let _ = writeln!(stdout, "{}", printable(&describe(&cmd, &result)));
    }
    let _ = stdout.flush();
    let took = match cmd {
        // A patch took when the running Stage executes the new text and, when keeping was
        // asked, the file holds it. A kept text that needs a fresh process took too: it is in
        // the file and Stage restarts into it.
        LiveCommand::Patch { keep, .. } => match text_of(&result, "status") {
            Some("applied") => !keep || flag(&result, "kept"),
            Some("needs_restart") => keep && flag(&result, "kept"),
            _ => false,
        },
        LiveCommand::Revert { .. } => text_of(&result, "status") == Some("applied"),
        // A `load --keep` whose code was taken but could not be written did half of what was
        // asked: not a success.
        _ => verdict_ok(&result) && result.get("keep_error").is_none_or(Value::is_null),
    };
    Ok((took, result))
}

/// Whether the guest's code was taken. A verdict with no `ok` field (`unload`, `keep`, `drop`,
/// `list`) took by being answered.
fn verdict_ok(result: &Value) -> bool {
    result.get("ok").and_then(Value::as_bool).unwrap_or(true)
}

/// `live stream`: send the whole valid text so far after every read, then the final text.
fn stream<W: Write>(
    send: Send<'_>,
    input: &mut dyn Read,
    name: &str,
    raw_json: bool,
    stdout: &mut W,
) -> Result<bool, String> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut sent = 0usize;
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("failed reading stdin live source: {e}")),
        };
        bytes.extend_from_slice(&buf[..n]);
        if bytes.len() > MAX_LIVE_SOURCE_BYTES {
            return Err(format!(
                "stdin live source exceeds {MAX_LIVE_SOURCE_BYTES}-byte limit"
            ));
        }
        // A read can end inside a UTF-8 character: send up to the last whole one.
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()])
                .map_err(|e| format!("stdin live source is not valid UTF-8: {e}"))?,
            Err(e) => return Err(format!("stdin live source is not valid UTF-8: {e}")),
        };
        if text.len() > sent {
            sent = text.len();
            let cmd = LiveCommand::Stream {
                name: name.to_owned(),
                text: text.to_owned(),
                done: false,
            };
            // A part's verdict is progress; only the final text decides the outcome.
            exchange(send, cmd, raw_json, stdout)?;
        }
    }
    let text = String::from_utf8(bytes)
        .map_err(|e| format!("stdin live source is not valid UTF-8: {e}"))?;
    let cmd = LiveCommand::Stream {
        name: name.to_owned(),
        text,
        done: true,
    };
    exchange(send, cmd, raw_json, stdout).map(|(took, _)| took)
}

fn text_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool) == Some(true)
}

/// ` (gen 3; hooks: hud, arrange)` from a verdict or a list row.
fn gen_and_hooks(v: &Value) -> String {
    let generation = v.get("gen").and_then(Value::as_u64).unwrap_or(0);
    let hooks: Vec<&str> = v
        .get("hooks")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if hooks.is_empty() {
        format!("(gen {generation}; no hooks)")
    } else {
        format!("(gen {generation}; hooks: {})", hooks.join(", "))
    }
}

fn millis(v: &Value, key: &str) -> String {
    match v.get(key).and_then(Value::as_f64) {
        Some(ms) => format!(" in {ms:.2} ms"),
        None => String::new(),
    }
}

/// The human line (or lines) for one verdict.
fn describe(cmd: &LiveCommand, result: &Value) -> String {
    let pretty = || serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    let name = cmd.name().unwrap_or("");
    match cmd {
        LiveCommand::Load { .. } => {
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                let generation = result.get("gen").and_then(Value::as_u64).unwrap_or(0);
                let running = if generation == 0 {
                    "nothing is loaded under that name".to_owned()
                } else {
                    format!("gen {generation} keeps running")
                };
                return format!("refused {name} ({running}):\n{why}");
            }
            let Some(action) = text_of(result, "action") else {
                return pretty();
            };
            let kept = if flag(result, "kept") { ", kept" } else { "" };
            let mut line = format!(
                "{action} {name} {}{kept}{}",
                gen_and_hooks(result),
                millis(result, "compile_ms")
            );
            if let Some(why) = text_of(result, "keep_error") {
                line.push_str("\nnot kept: ");
                line.push_str(why);
            }
            line
        }
        LiveCommand::Stream { done, .. } => {
            let Some(status) = text_of(result, "status") else {
                return pretty();
            };
            let part = if *done { "final" } else { "part" };
            let mut line = format!(
                "stream {name} {part}: {status} {}{}",
                gen_and_hooks(result),
                millis(result, "elapsed_ms")
            );
            if let Some(why) = text_of(result, "error") {
                line.push_str(":\n");
                line.push_str(why);
            }
            line
        }
        LiveCommand::Unload { .. } => {
            if flag(result, "unloaded") {
                format!("unloaded {name}")
            } else {
                format!("{name} was not loaded")
            }
        }
        LiveCommand::Keep { .. } => match text_of(result, "path") {
            Some(path) => format!("kept {name} at {path}"),
            None => pretty(),
        },
        LiveCommand::Drop { .. } => {
            let still = if flag(result, "loaded") {
                " (it keeps running until unload or restart)"
            } else {
                ""
            };
            if flag(result, "removed") {
                format!("dropped {name}{still}")
            } else {
                format!("{name} was not kept{still}")
            }
        }
        LiveCommand::List => describe_list(result).unwrap_or_else(pretty),
        LiveCommand::Call { .. } => {
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                return format!("call to {name} failed:\n{why}");
            }
            let effects = result
                .get("applied_effects")
                .or_else(|| result.get("effects"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ipc = result
                .get("ipc_delivered")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let did = format_effect_summary(effects, ipc);
            match text_of(result, "reply") {
                Some(reply) => format!("{name}: {reply}{did}"),
                None => format!("called {name}{did}"),
            }
        }
        LiveCommand::Enable { hook, .. } | LiveCommand::Disable { hook, .. } => {
            let enabling = matches!(cmd, LiveCommand::Enable { .. });
            let verb = if enabling { "enable" } else { "disable" };
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                return format!("{verb} {name} failed: {why}");
            }
            let persisted = if flag(result, "persisted") {
                ", persisted"
            } else {
                ""
            };
            let target_hook = text_of(result, "hook").or(hook.as_deref());
            let mut line = match (enabling, target_hook) {
                (true, Some(h)) => {
                    format!(
                        "unmuted hook {h} on {name} {}{persisted}",
                        gen_and_hooks(result)
                    )
                }
                (false, Some(h)) => {
                    format!(
                        "muted hook {h} on {name} {}{persisted}",
                        gen_and_hooks(result)
                    )
                }
                (true, None) => format!("enabled {name} {}{persisted}", gen_and_hooks(result)),
                (false, None) => format!("disabled {name} {}{persisted}", gen_and_hooks(result)),
            };
            if let Some(why) = text_of(result, "persist_error") {
                line.push_str("\nnot persisted: ");
                line.push_str(why);
            }
            line
        }
        LiveCommand::Eval { .. } => {
            let timing = format_eval_timing(result);
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                let suffix = if timing.is_empty() {
                    String::new()
                } else {
                    format!(" ({timing})")
                };
                return format!("eval failed{suffix}:\n{why}");
            }
            let applied = result
                .get("applied_effects")
                .or_else(|| result.get("effects_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ipc = result
                .get("ipc_delivered")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut parts: Vec<String> = Vec::new();
            if applied > 0 {
                parts.push(format!("{applied} effect(s) applied"));
            }
            if ipc > 0 {
                parts.push(format!("{ipc} ipc"));
            }
            let fx_part = parts.join(", ");
            let meta = match (fx_part.is_empty(), timing.is_empty()) {
                (true, true) => String::new(),
                (false, true) => format!(" [{fx_part}]"),
                (true, false) => format!(" [{timing}]"),
                (false, false) => format!(" [{fx_part}; {timing}]"),
            };
            match text_of(result, "reply") {
                Some(reply) => format!("eval: {reply}{meta}"),
                None => format!("eval ok{meta}"),
            }
        }
        LiveCommand::Send { topic, .. } => {
            let topic = text_of(result, "topic").unwrap_or(topic);
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                return format!("send {name} ({topic}) failed:\n{why}");
            }
            let applied = result
                .get("applied_effects")
                .or_else(|| result.get("effects"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ipc = result
                .get("ipc_delivered")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let did = format_effect_summary(applied, ipc);
            match text_of(result, "reply") {
                Some(reply) => format!("{name} ({topic}): {reply}{did}"),
                None => format!("sent {topic} to {name}{did}"),
            }
        }
        LiveCommand::Patch { path, .. } | LiveCommand::Revert { path } => {
            let Some(status) = text_of(result, "status") else {
                return pretty();
            };
            let path = text_of(result, "path").unwrap_or(path);
            let reverting = matches!(cmd, LiveCommand::Revert { .. });
            let keep_asked = matches!(cmd, LiveCommand::Patch { keep: true, .. });
            let kept = flag(result, "kept");
            let mut line = match status {
                "applied" if reverting => {
                    format!("reverted {path}: Stage runs the file's own text")
                }
                "applied" if kept => {
                    format!("patched {path}: Stage runs the new text, and it is in the file")
                }
                "applied" if keep_asked => format!(
                    "patched {path} in memory: Stage runs the new text, but it was NOT written to the file"
                ),
                "applied" => format!(
                    "patched {path} in memory: Stage runs the new text, the file is untouched"
                ),
                "not_applied" => format!("not applied: {path} (Stage runs what it ran)"),
                "pending" => {
                    format!("queued: {path} (Relax holds it behind another text for this file)")
                }
                "needs_restart" if kept => format!(
                    "kept {path}: the text needs a fresh process, and Stage restarts into it"
                ),
                "needs_restart" => {
                    format!("needs a restart: {path} (not kept, so it was dropped)")
                }
                "refused" => format!("refused: {path}"),
                "not_live" => format!("not live: {path}"),
                other => format!("{other}: {path}"),
            };
            if let Some(note) = text_of(result, "note") {
                line.push('\n');
                line.push_str(note);
            }
            line
        }
    }
}

fn format_effect_summary(effects: u64, ipc: u64) -> String {
    let mut parts = Vec::new();
    if effects > 0 {
        parts.push(format!("{effects} effect(s) applied"));
    }
    if ipc > 0 {
        parts.push(format!("{ipc} ipc"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(", "))
    }
}

fn format_eval_timing(v: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(c) = v.get("compile_ms").and_then(Value::as_f64) {
        parts.push(format!("compile {c:.2} ms"));
    }
    if let Some(r) = v.get("run_ms").and_then(Value::as_f64) {
        parts.push(format!("run {r:.2} ms"));
    }
    if let Some(f) = v.get("fuel").and_then(Value::as_u64) {
        if f > 0 {
            parts.push(format!("{f} fuel"));
        }
    }
    parts.join(", ")
}

fn string_list(v: &Value, key: &str) -> String {
    let items: Vec<&str> = v
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if items.is_empty() {
        "-".to_owned()
    } else {
        items.join(",")
    }
}

fn format_hook_stats(v: &Value) -> Option<String> {
    let map = v.get("hook_stats").and_then(Value::as_object)?;
    if map.is_empty() {
        return None;
    }
    let parts: Vec<String> = map
        .iter()
        .map(|(hook, st)| {
            let calls = st.get("calls").and_then(Value::as_u64).unwrap_or(0);
            let fuel = st.get("last_fuel").and_then(Value::as_u64).unwrap_or(0);
            let alloc = st
                .get("last_alloc_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("{hook}(calls={calls}, fuel={fuel}, alloc={alloc}B)")
        })
        .collect();
    Some(parts.join(", "))
}

fn describe_list(result: &Value) -> Option<String> {
    let live = result.get("live")?.as_bool()?;
    let mut out = String::new();
    out.push_str(if live {
        "live: yes"
    } else {
        "live: no (this Stage is not a Relax live session)"
    });
    if result.get("isolated").and_then(Value::as_bool) == Some(true) {
        out.push_str(" (isolated)");
    }
    if let Some(cfg) = text_of(result, "config_path") {
        out.push_str(&format!("\nconfig: {cfg}"));
    }
    if let Some(dir) = text_of(result, "live_dir").or_else(|| text_of(result, "dir")) {
        out.push_str(&format!("\nkept in: {dir}"));
    }
    if let Some(owners) = result.get("owners").and_then(Value::as_object) {
        let world = owners
            .get("world")
            .and_then(Value::as_str)
            .unwrap_or("none");
        let arrange = owners
            .get("arrange")
            .and_then(Value::as_str)
            .unwrap_or("none");
        out.push_str(&format!("\nowners: world={world}  arrange={arrange}"));
    }
    let modules = result.get("modules").and_then(Value::as_array);
    match modules {
        Some(rows) if !rows.is_empty() => {
            struct RowView {
                name: String,
                state: &'static str,
                gen: String,
                pri: String,
                stateful: &'static str,
                owner: String,
                hooks: String,
                muted: String,
                kept: &'static str,
                stats: Option<String>,
                fault_line: Option<String>,
            }
            let views: Vec<RowView> = rows
                .iter()
                .map(|row| {
                    let enabled = row.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    let faulted = flag(row, "faulted");
                    let state = match (enabled, faulted) {
                        (true, false) => "running",
                        (false, false) => "paused",
                        (true, true) => "faulted",
                        (false, true) => "paused/faulted",
                    };
                    let mut owned = Vec::new();
                    if flag(row, "world_owner") {
                        owned.push("world");
                    }
                    if flag(row, "arrange_owner") {
                        owned.push("arrange");
                    }
                    let owner = if owned.is_empty() {
                        "-".to_owned()
                    } else {
                        owned.join(",")
                    };
                    let behind = row.get("kept_current").and_then(Value::as_bool) == Some(false);
                    let kept = match (flag(row, "kept"), behind) {
                        (true, true) => "behind",
                        (true, false) => "yes",
                        (false, _) => "no",
                    };
                    let fault_line = if faulted {
                        let why = text_of(row, "last_error").unwrap_or("no reason given");
                        Some(first_line(why).to_owned())
                    } else {
                        None
                    };
                    RowView {
                        name: text_of(row, "name").unwrap_or("?").to_owned(),
                        state,
                        gen: row
                            .get("gen")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .to_string(),
                        pri: row
                            .get("priority")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .to_string(),
                        stateful: if flag(row, "has_state") { "yes" } else { "no" },
                        owner,
                        hooks: string_list(row, "hooks"),
                        muted: string_list(row, "muted_hooks"),
                        kept,
                        stats: format_hook_stats(row),
                        fault_line,
                    }
                })
                .collect();

            let w_name = views.iter().map(|r| r.name.len()).max().unwrap_or(0).max(4);
            let w_state = views
                .iter()
                .map(|r| r.state.len())
                .max()
                .unwrap_or(0)
                .max(5);
            let w_gen = views.iter().map(|r| r.gen.len()).max().unwrap_or(0).max(3);
            let w_pri = views.iter().map(|r| r.pri.len()).max().unwrap_or(0).max(3);
            let w_stf = 8usize; // "STATEFUL"
            let w_own = views
                .iter()
                .map(|r| r.owner.len())
                .max()
                .unwrap_or(0)
                .max(5);
            let w_hks = views
                .iter()
                .map(|r| r.hooks.len())
                .max()
                .unwrap_or(0)
                .max(5);
            let w_mut = views
                .iter()
                .map(|r| r.muted.len())
                .max()
                .unwrap_or(0)
                .max(5);

            out.push_str("\nloaded:");
            out.push_str(&format!(
                "\n  {:<w_name$}  {:<w_state$}  {:>w_gen$}  {:>w_pri$}  {:<w_stf$}  {:<w_own$}  {:<w_hks$}  {:<w_mut$}  KEPT",
                "NAME", "STATE", "GEN", "PRI", "STATEFUL", "OWNER", "HOOKS", "MUTED"
            ));
            for r in &views {
                out.push_str(&format!(
                    "\n  {:<w_name$}  {:<w_state$}  {:>w_gen$}  {:>w_pri$}  {:<w_stf$}  {:<w_own$}  {:<w_hks$}  {:<w_mut$}  {}",
                    r.name, r.state, r.gen, r.pri, r.stateful, r.owner, r.hooks, r.muted, r.kept
                ));
                if let Some(stats) = &r.stats {
                    out.push_str(&format!("\n    stats: {stats}"));
                }
                if let Some(why) = &r.fault_line {
                    out.push_str(&format!("\n    FAULTED: {why}"));
                }
            }
        }
        _ => out.push_str("\nloaded: none"),
    }
    if let Some(rows) = result.get("kept_not_loaded").and_then(Value::as_array) {
        if !rows.is_empty() {
            out.push_str("\nkept, not loaded:");
            for row in rows {
                let name = text_of(row, "name").unwrap_or("?");
                match text_of(row, "error") {
                    Some(why) => out.push_str(&format!("\n  {name}: {}", first_line(why))),
                    None => out.push_str(&format!("\n  {name}")),
                }
            }
        }
    }
    if let Some(tree) = result.get("tree").filter(|t| !t.is_null()) {
        let text = serde_json::to_string(tree).unwrap_or_else(|_| tree.to_string());
        out.push_str(&format!("\ntree: {text}"));
    }
    Some(out)
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// `text` as a terminal may show it: compiler text can quote the guest's own source, so every
/// control character but a newline or a tab becomes `?`.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '?'
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A transport that records what it was sent and answers from a queue.
    struct Fake {
        sent: Vec<LiveCommand>,
        replies: Vec<Result<Value, String>>,
    }

    impl Fake {
        fn new(replies: Vec<Result<Value, String>>) -> Self {
            Self {
                sent: Vec::new(),
                replies,
            }
        }

        fn send(&mut self, cmd: ControlCommand) -> Result<ControlResponse, String> {
            let ControlCommand::Live { command } = cmd else {
                return Err("not a live command".to_owned());
            };
            self.sent.push(command);
            assert!(!self.replies.is_empty(), "more sends than replies");
            self.replies
                .remove(0)
                .map(|result| ControlResponse::ok(1, result))
        }
    }

    /// A reader that hands out its input in the given pieces, one per `read`.
    struct Pieces(Vec<Vec<u8>>);

    impl Read for Pieces {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let piece = self.0.remove(0);
            buf[..piece.len()].copy_from_slice(&piece);
            Ok(piece.len())
        }
    }

    /// An event stream that hands out a fixed list, then ends.
    struct Queue(Vec<Value>);

    impl Events for Queue {
        fn next(&mut self, _wait: Duration) -> Result<Option<Value>, String> {
            Ok(if self.0.is_empty() {
                None
            } else {
                Some(self.0.remove(0))
            })
        }
    }

    fn run_fake(
        fake: &mut Fake,
        input: &mut dyn Read,
        action: LiveAction,
        raw_json: bool,
    ) -> (u8, String, String) {
        run_fake_with_events(fake, Vec::new(), input, action, raw_json)
    }

    fn run_fake_with_events(
        fake: &mut Fake,
        events: Vec<Value>,
        input: &mut dyn Read,
        action: LiveAction,
        raw_json: bool,
    ) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut send = |cmd: ControlCommand| fake.send(cmd);
        let mut open = || Ok(Box::new(Queue(events.clone())) as Box<dyn Events>);
        let code = run_with(
            &mut send, &mut open, input, action, raw_json, &mut out, &mut err,
        );
        (
            code,
            String::from_utf8(out).expect("stdout utf8"),
            String::from_utf8(err).expect("stderr utf8"),
        )
    }

    #[test]
    fn parse_reads_every_verb() {
        assert_eq!(
            parse(&args(&["load", "clock", "clock.rs", "--keep"])),
            Ok(LiveAction::Load {
                name: "clock".to_owned(),
                file: "clock.rs".to_owned(),
                keep: true,
            })
        );
        assert_eq!(
            parse(&args(&["load", "--keep", "clock"])),
            Ok(LiveAction::Load {
                name: "clock".to_owned(),
                file: "-".to_owned(),
                keep: true,
            })
        );
        assert_eq!(
            parse(&args(&["load", "clock", "-"])),
            Ok(LiveAction::Load {
                name: "clock".to_owned(),
                file: "-".to_owned(),
                keep: false,
            })
        );
        assert_eq!(
            parse(&args(&["stream", "clock"])),
            Ok(LiveAction::Stream {
                name: "clock".to_owned()
            })
        );
        for (verb, cmd) in [
            (
                "unload",
                LiveCommand::Unload {
                    name: "a".to_owned(),
                },
            ),
            (
                "keep",
                LiveCommand::Keep {
                    name: "a".to_owned(),
                },
            ),
            (
                "drop",
                LiveCommand::Drop {
                    name: "a".to_owned(),
                },
            ),
        ] {
            assert_eq!(parse(&args(&[verb, "a"])), Ok(LiveAction::Send(cmd)));
        }
        assert_eq!(
            parse(&args(&["list"])),
            Ok(LiveAction::Send(LiveCommand::List))
        );
        assert_eq!(
            parse(&args(&[
                "patch",
                "crates/glyph-ui/src/theme.rs",
                "new.rs",
                "--keep"
            ])),
            Ok(LiveAction::Patch {
                path: "crates/glyph-ui/src/theme.rs".to_owned(),
                file: "new.rs".to_owned(),
                keep: true,
            })
        );
        assert_eq!(
            parse(&args(&["patch", "crates/glyph-ui/src/theme.rs"])),
            Ok(LiveAction::Patch {
                path: "crates/glyph-ui/src/theme.rs".to_owned(),
                file: "-".to_owned(),
                keep: false,
            })
        );
        assert_eq!(
            parse(&args(&["call", "arc", "widen", "--by", "2"])),
            Ok(LiveAction::Send(LiveCommand::Call {
                name: "arc".to_owned(),
                payload: "widen --by 2".to_owned(),
            }))
        );
        assert_eq!(
            parse(&args(&["call", "arc"])),
            Ok(LiveAction::Send(LiveCommand::Call {
                name: "arc".to_owned(),
                payload: String::new(),
            }))
        );
        assert_eq!(
            parse(&args(&["revert", "crates/glyph-ui/src/theme.rs"])),
            Ok(LiveAction::Send(LiveCommand::Revert {
                path: "crates/glyph-ui/src/theme.rs".to_owned(),
            }))
        );
        assert_eq!(
            parse(&args(&["enable", "arc_stage"])),
            Ok(LiveAction::Send(LiveCommand::Enable {
                name: "arc_stage".to_owned(),
                hook: None,
            }))
        );
        assert_eq!(
            parse(&args(&["enable", "arc_stage", "--hook", "arrange"])),
            Ok(LiveAction::Send(LiveCommand::Enable {
                name: "arc_stage".to_owned(),
                hook: Some("arrange".to_owned()),
            }))
        );
        assert_eq!(
            parse(&args(&["disable", "--hook=on_event", "os_procman"])),
            Ok(LiveAction::Send(LiveCommand::Disable {
                name: "os_procman".to_owned(),
                hook: Some("on_event".to_owned()),
            }))
        );
        assert_eq!(
            parse(&args(&["eval", "-"])),
            Ok(LiveAction::Eval {
                input: EvalInput::Stdin,
            })
        );
        assert_eq!(
            parse(&args(&["eval", "live::reply(h, \"ok\");"])),
            Ok(LiveAction::Eval {
                input: EvalInput::CodeOrFile("live::reply(h, \"ok\");".to_owned()),
            })
        );
        assert_eq!(
            parse(&args(&["eval", "--file", "snippet.rs"])),
            Ok(LiveAction::Eval {
                input: EvalInput::File("snippet.rs".to_owned()),
            })
        );
        assert_eq!(
            parse(&args(&["eval", "--file=-"])),
            Ok(LiveAction::Eval {
                input: EvalInput::Stdin,
            })
        );
        assert_eq!(
            parse(&args(&["send", "os_procman", "ping"])),
            Ok(LiveAction::Send(LiveCommand::Send {
                name: "os_procman".to_owned(),
                topic: "ping".to_owned(),
                payload: String::new(),
            }))
        );
        assert_eq!(
            parse(&args(&[
                "send",
                "os_procman",
                "term.spawned",
                "id=t1",
                "ok"
            ])),
            Ok(LiveAction::Send(LiveCommand::Send {
                name: "os_procman".to_owned(),
                topic: "term.spawned".to_owned(),
                payload: "id=t1 ok".to_owned(),
            }))
        );
    }

    #[test]
    fn parse_refuses_what_it_does_not_know() {
        for bad in [
            &[][..],
            &["load"][..],
            &["load", "Clock"][..],
            &["load", "a", "f.rs", "extra"][..],
            &["stream", "a", "f.rs"][..],
            &["stream", "a", "--keep"][..],
            &["unload"][..],
            &["keep", "../x"][..],
            &["list", "a"][..],
            &["frobnicate", "a"][..],
            &["load", "a", "--force"][..],
            &["patch"][..],
            &["patch", "a.rs", "f.rs", "extra"][..],
            &["revert"][..],
            &["revert", "a.rs", "--keep"][..],
            &["revert", "a.rs", "b.rs"][..],
            &["call"][..],
            &["call", "Arc", "x"][..],
            &["enable"][..],
            &["enable", "Arc"][..],
            &["enable", "arc", "--hook"][..],
            &["enable", "arc", "--hook", "bogus"][..],
            &["enable", "arc", "--hook", "hud", "--hook", "world"][..],
            &["enable", "arc", "extra"][..],
            &["disable"][..],
            &["disable", "arc", "--keep"][..],
            &["disable", "arc", "--hook="][..],
            &["eval"][..],
            &["eval", "   "][..],
            &["eval", "--bogus"][..],
            &["eval", "--file"][..],
            &["eval", "--file", "a.rs", "b.rs"][..],
            &["eval", "one", "two"][..],
            &["send"][..],
            &["send", "os_procman"][..],
            &["send", "BadName", "ping"][..],
            &["send", "os_procman", "--bogus"][..],
            &["send", "os_procman", "   "][..],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_taken_load_prints_one_line_and_exits_zero() {
        let mut fake = Fake::new(vec![Ok(json!({
            "ok": true, "name": "clock", "action": "loaded", "gen": 1,
            "hooks": ["hud"], "has_state": false, "compile_ms": 12.345, "error": null,
            "kept": true,
        }))]);
        let action = LiveAction::Load {
            name: "clock".to_owned(),
            file: "-".to_owned(),
            keep: true,
        };
        let mut input: &[u8] = b"pub fn hud() {}";
        let (code, out, err) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_OK, "{err}");
        assert_eq!(out, "loaded clock (gen 1; hooks: hud), kept in 12.35 ms\n");
        assert_eq!(
            fake.sent,
            vec![LiveCommand::Load {
                name: "clock".to_owned(),
                source: "pub fn hud() {}".to_owned(),
                keep: true,
            }]
        );
    }

    #[test]
    fn a_load_that_was_taken_but_not_kept_says_so_and_exits_one() {
        let mut fake = Fake::new(vec![Ok(json!({
            "ok": true, "name": "clock", "action": "loaded", "gen": 1, "hooks": ["hud"],
            "compile_ms": 10.0, "error": null,
            "kept": false, "keep_error": "live directory: not private",
        }))]);
        let action = LiveAction::Load {
            name: "clock".to_owned(),
            file: "-".to_owned(),
            keep: true,
        };
        let mut input: &[u8] = b"pub fn hud() {}";
        let (code, out, _) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "loaded clock (gen 1; hooks: hud) in 10.00 ms\nnot kept: live directory: not private\n"
        );
    }

    #[test]
    fn a_refused_load_prints_the_compiler_text_and_exits_one() {
        let mut fake = Fake::new(vec![Ok(json!({
            "ok": false, "name": "clock", "action": "refused", "gen": 2, "hooks": ["hud"],
            "error": "memory/clock.rs:1:9: E0308: mismatched types\nmemory/clock.rs:2:1: E0425: x",
        }))]);
        let action = LiveAction::Load {
            name: "clock".to_owned(),
            file: "-".to_owned(),
            keep: false,
        };
        let mut input: &[u8] = b"pub fn hud() { 1 + true }";
        let (code, out, _) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "refused clock (gen 2 keeps running):\n\
             memory/clock.rs:1:9: E0308: mismatched types\nmemory/clock.rs:2:1: E0425: x\n"
        );
    }

    #[test]
    fn json_mode_prints_the_whole_reply() {
        let mut fake = Fake::new(vec![Ok(json!({"name": "a", "unloaded": true}))]);
        let action = LiveAction::Send(LiveCommand::Unload {
            name: "a".to_owned(),
        });
        let mut input: &[u8] = b"";
        let (code, out, _) = run_fake(&mut fake, &mut input, action, true);
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            out,
            "{\"id\":1,\"ok\":true,\"result\":{\"name\":\"a\",\"unloaded\":true}}\n"
        );
    }

    #[test]
    fn a_transport_error_goes_to_stderr() {
        let mut fake = Fake::new(vec![Err("this Stage is not live".to_owned())]);
        let action = LiveAction::Send(LiveCommand::Keep {
            name: "a".to_owned(),
        });
        let mut input: &[u8] = b"";
        let (code, out, err) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(out, "");
        assert_eq!(err, "error: this Stage is not live\n");
    }

    #[test]
    fn stream_sends_the_text_so_far_then_the_final_text() {
        let applied = |generation: u64| {
            Ok(json!({
                "ok": true, "name": "a", "status": "applied", "kept_items": 0, "gen": generation,
                "hooks": ["hud"], "elapsed_ms": 0.9, "error": null,
            }))
        };
        let mut fake = Fake::new(vec![applied(1), applied(2), applied(3)]);
        let mut input = Pieces(vec![
            b"pub fn a() {}\n".to_vec(),
            b"pub fn b() {}\n".to_vec(),
        ]);
        let action = LiveAction::Stream {
            name: "a".to_owned(),
        };
        let (code, out, err) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_OK, "{err}");
        let stream = |text: &str, done: bool| LiveCommand::Stream {
            name: "a".to_owned(),
            text: text.to_owned(),
            done,
        };
        assert_eq!(
            fake.sent,
            vec![
                stream("pub fn a() {}\n", false),
                stream("pub fn a() {}\npub fn b() {}\n", false),
                stream("pub fn a() {}\npub fn b() {}\n", true),
            ]
        );
        assert_eq!(
            out,
            "stream a part: applied (gen 1; hooks: hud) in 0.90 ms\n\
             stream a part: applied (gen 2; hooks: hud) in 0.90 ms\n\
             stream a final: applied (gen 3; hooks: hud) in 0.90 ms\n"
        );
    }

    #[test]
    fn stream_never_sends_half_a_character() {
        let ok = || Ok(json!({"ok": true, "status": "incomplete", "gen": 0, "hooks": []}));
        let mut fake = Fake::new(vec![ok(), ok(), ok()]);
        // "é" is 0xC3 0xA9: the first read ends between its two bytes.
        let mut input = Pieces(vec![b"// caf\xC3".to_vec(), b"\xA9\n".to_vec()]);
        let action = LiveAction::Stream {
            name: "a".to_owned(),
        };
        let (code, _, err) = run_fake(&mut fake, &mut input, action, true);
        assert_eq!(code, EXIT_OK, "{err}");
        let texts: Vec<&str> = fake.sent.iter().filter_map(LiveCommand::text).collect();
        assert_eq!(texts, vec!["// caf", "// café\n", "// café\n"]);
    }

    #[test]
    fn stream_refuses_bytes_that_are_not_utf8() {
        let mut fake = Fake::new(Vec::new());
        let mut input = Pieces(vec![b"ok \xFF\xFE".to_vec()]);
        let action = LiveAction::Stream {
            name: "a".to_owned(),
        };
        let (code, _, err) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_ERR);
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert!(fake.sent.is_empty());
    }

    #[test]
    fn the_final_verdict_decides_a_stream() {
        let mut fake = Fake::new(vec![
            Ok(json!({"ok": true, "status": "applied", "gen": 1, "hooks": ["hud"]})),
            Ok(json!({
                "ok": false, "status": "refused", "gen": 1, "hooks": ["hud"],
                "error": "memory/a.rs:2:1: E0425: cannot find value `y`",
            })),
        ]);
        let mut input = Pieces(vec![b"pub fn hud() {}\nfn z() { y }".to_vec()]);
        let action = LiveAction::Stream {
            name: "a".to_owned(),
        };
        let (code, out, _) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_ERR);
        assert!(
            out.ends_with(
                "stream a final: refused (gen 1; hooks: hud):\n\
                 memory/a.rs:2:1: E0425: cannot find value `y`\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn list_shows_loaded_kept_and_faulted() {
        let result = json!({
            "live": true,
            "dir": "/cfg/glyph3d/live",
            "owners": {"world": null, "arrange": "arc"},
            "modules": [
                {
                    "name": "arc",
                    "gen": 4,
                    "enabled": true,
                    "hooks": ["arrange", "hud"],
                    "muted_hooks": ["hud"],
                    "priority": 10,
                    "world_owner": false,
                    "arrange_owner": true,
                    "has_state": true,
                    "kept": true,
                    "kept_current": true,
                    "faulted": false,
                    "hook_stats": {
                        "arrange": {"calls": 120, "last_fuel": 3100, "last_alloc_bytes": 0}
                    }
                },
                {
                    "name": "band",
                    "gen": 2,
                    "enabled": false,
                    "hooks": ["hud"],
                    "muted_hooks": [],
                    "priority": 0,
                    "world_owner": false,
                    "arrange_owner": false,
                    "has_state": false,
                    "kept": true,
                    "kept_current": false,
                    "faulted": false,
                    "hook_stats": {}
                },
                {
                    "name": "clock",
                    "gen": 1,
                    "enabled": true,
                    "hooks": ["hud"],
                    "muted_hooks": [],
                    "priority": 0,
                    "world_owner": false,
                    "arrange_owner": false,
                    "has_state": false,
                    "kept": false,
                    "faulted": true,
                    "last_error": "fuel exhausted\nmore",
                    "hook_stats": {}
                },
            ],
            "kept_not_loaded": [{"name": "old", "error": "memory/old.rs:1:1: E0432\nmore"}],
            "tree": null,
        });
        let rendered = describe(&LiveCommand::List, &result);
        assert!(
            rendered.starts_with(
                "live: yes\nkept in: /cfg/glyph3d/live\nowners: world=none  arrange=arc\nloaded:\n"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("NAME"), "{rendered}");
        assert!(rendered.contains("STATE"), "{rendered}");
        assert!(rendered.contains("PRI"), "{rendered}");
        assert!(rendered.contains("STATEFUL"), "{rendered}");
        assert!(rendered.contains("OWNER"), "{rendered}");
        assert!(rendered.contains("MUTED"), "{rendered}");
        assert!(rendered.contains("arc"), "{rendered}");
        assert!(rendered.contains("running"), "{rendered}");
        assert!(rendered.contains("arrange,hud"), "{rendered}");
        assert!(
            rendered.contains("stats: arrange(calls=120, fuel=3100, alloc=0B)"),
            "{rendered}"
        );
        assert!(rendered.contains("paused"), "{rendered}");
        assert!(rendered.contains("behind"), "{rendered}");
        assert!(rendered.contains("faulted"), "{rendered}");
        assert!(rendered.contains("FAULTED: fuel exhausted"), "{rendered}");
        assert!(
            rendered.contains("kept, not loaded:\n  old: memory/old.rs:1:1: E0432"),
            "{rendered}"
        );
        let not_live = json!({"live": false, "dir": "/cfg/glyph3d/live", "modules": []});
        assert_eq!(
            describe(&LiveCommand::List, &not_live),
            "live: no (this Stage is not a Relax live session)\n\
             kept in: /cfg/glyph3d/live\nloaded: none"
        );
    }

    #[test]
    fn enable_disable_eval_and_send_format_and_exit_codes() {
        // enable / disable program & hook
        let mut fake = Fake::new(vec![
            Ok(json!({
                "ok": true, "name": "arc_stage", "action": "disabled", "hook": null,
                "gen": 2, "hooks": ["arrange", "hud"], "persisted": true,
            })),
            Ok(json!({
                "ok": true, "name": "arc_stage", "action": "hook_unmuted", "hook": "hud",
                "gen": 2, "hooks": ["arrange", "hud"], "persisted": false,
            })),
            Ok(json!({
                "ok": false, "name": "ghost", "action": "enabled",
                "error": "live program 'ghost' is not loaded",
            })),
        ]);
        let mut input: &[u8] = b"";
        let (code, out, _) = run_fake(
            &mut fake,
            &mut input,
            LiveAction::Send(LiveCommand::Disable {
                name: "arc_stage".to_owned(),
                hook: None,
            }),
            false,
        );
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            out,
            "disabled arc_stage (gen 2; hooks: arrange, hud), persisted\n"
        );

        let (code, out, _) = run_fake(
            &mut fake,
            &mut input,
            LiveAction::Send(LiveCommand::Enable {
                name: "arc_stage".to_owned(),
                hook: Some("hud".to_owned()),
            }),
            false,
        );
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            out,
            "unmuted hook hud on arc_stage (gen 2; hooks: arrange, hud)\n"
        );

        let (code, out, _) = run_fake(
            &mut fake,
            &mut input,
            LiveAction::Send(LiveCommand::Enable {
                name: "ghost".to_owned(),
                hook: None,
            }),
            false,
        );
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "enable ghost failed: live program 'ghost' is not loaded\n"
        );

        // eval (inline, stdin, and file on disk, plus compile failure)
        let mut fake = Fake::new(vec![
            Ok(json!({
                "ok": true, "reply": "42", "effects_count": 2, "applied_effects": 2,
                "ipc_delivered": 1, "fuel": 310, "alloc_bytes": 64,
                "compile_ms": 14.5, "run_ms": 0.12, "error": null,
            })),
            Ok(json!({
                "ok": false, "reply": null, "effects_count": 0, "applied_effects": 0,
                "ipc_delivered": 0, "fuel": 0, "alloc_bytes": 0,
                "compile_ms": 9.0, "run_ms": 0.0, "error": "<eval>.rs:1:1: E0425",
            })),
        ]);
        let mut stdin_buf: &[u8] = b"live::reply(h, \"42\");";
        let (code, out, _) = run_fake(
            &mut fake,
            &mut stdin_buf,
            LiveAction::Eval {
                input: EvalInput::Stdin,
            },
            false,
        );
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            out,
            "eval: 42 [2 effect(s) applied, 1 ipc; compile 14.50 ms, run 0.12 ms, 310 fuel]\n"
        );
        assert_eq!(
            fake.sent[0],
            LiveCommand::Eval {
                source: "live::reply(h, \"42\");".to_owned(),
            }
        );

        let (code, out, _) = run_fake(
            &mut fake,
            &mut input,
            LiveAction::Eval {
                input: EvalInput::CodeOrFile("missing_ident".to_owned()),
            },
            false,
        );
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "eval failed (compile 9.00 ms, run 0.00 ms):\n<eval>.rs:1:1: E0425\n"
        );

        // eval from an existing file on disk via CodeOrFile
        let tmp_file =
            std::env::temp_dir().join(format!("stagectl-live-eval-test-{}.rs", std::process::id()));
        std::fs::write(&tmp_file, "live::redraw(h);\n").expect("write tmp eval file");
        let mut fake = Fake::new(vec![Ok(json!({
            "ok": true, "reply": null, "effects_count": 1, "applied_effects": 1,
            "ipc_delivered": 0, "fuel": 90, "alloc_bytes": 0,
            "compile_ms": 11.2, "run_ms": 0.05, "error": null,
        }))]);
        let (code, out, _) = run_fake(
            &mut fake,
            &mut input,
            LiveAction::Eval {
                input: EvalInput::CodeOrFile(tmp_file.display().to_string()),
            },
            false,
        );
        let _ = std::fs::remove_file(&tmp_file);
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            out,
            "eval ok [1 effect(s) applied; compile 11.20 ms, run 0.05 ms, 90 fuel]\n"
        );
        assert_eq!(
            fake.sent[0],
            LiveCommand::Eval {
                source: "live::redraw(h);\n".to_owned(),
            }
        );

        // send (ok + fail)
        let mut fake = Fake::new(vec![
            Ok(json!({
                "ok": true, "name": "os_procman", "topic": "ping", "reply": "pong",
                "effects": 2, "applied_effects": 2, "ipc_delivered": 1, "passes": 2,
            })),
            Ok(json!({
                "ok": false, "name": "os_procman", "topic": "ping",
                "error": "live program 'os_procman' is disabled",
            })),
        ]);
        let send_cmd = LiveCommand::Send {
            name: "os_procman".to_owned(),
            topic: "ping".to_owned(),
            payload: "hello".to_owned(),
        };
        let (code, out, _) = run_fake(
            &mut fake,
            &mut input,
            LiveAction::Send(send_cmd.clone()),
            false,
        );
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            out,
            "os_procman (ping): pong [2 effect(s) applied, 1 ipc]\n"
        );
        let (code, out, _) = run_fake(&mut fake, &mut input, LiveAction::Send(send_cmd), false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "send os_procman (ping) failed:\nlive program 'os_procman' is disabled\n"
        );
    }

    #[test]
    fn keep_drop_and_unload_say_what_happened() {
        let keep = LiveCommand::Keep {
            name: "a".to_owned(),
        };
        assert_eq!(
            describe(
                &keep,
                &json!({"name": "a", "kept": true, "path": "/d/a.rs"})
            ),
            "kept a at /d/a.rs"
        );
        let drop = LiveCommand::Drop {
            name: "a".to_owned(),
        };
        assert_eq!(
            describe(&drop, &json!({"removed": true, "loaded": true})),
            "dropped a (it keeps running until unload or restart)"
        );
        assert_eq!(
            describe(&drop, &json!({"removed": false, "loaded": false})),
            "a was not kept"
        );
        let unload = LiveCommand::Unload {
            name: "a".to_owned(),
        };
        assert_eq!(
            describe(&unload, &json!({"unloaded": false})),
            "a was not loaded"
        );
    }

    #[test]
    fn a_patch_takes_only_when_stage_runs_the_new_text() {
        let patch = || LiveAction::Patch {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
            file: "-".to_owned(),
            keep: false,
        };
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "applied", "path": "/src/crates/glyph-ui/src/theme.rs", "kept": false,
            "note": null,
        }))]);
        let mut input: &[u8] = b"pub fn accent() {}";
        let (code, out, err) = run_fake(&mut fake, &mut input, patch(), false);
        assert_eq!(code, EXIT_OK, "{err}");
        assert_eq!(
            out,
            "patched /src/crates/glyph-ui/src/theme.rs in memory: Stage runs the new text, the file is untouched\n"
        );
        assert_eq!(
            fake.sent,
            vec![LiveCommand::Patch {
                path: "crates/glyph-ui/src/theme.rs".to_owned(),
                text: "pub fn accent() {}".to_owned(),
                keep: false,
            }]
        );

        let mut fake = Fake::new(vec![Ok(json!({
            "status": "not_applied", "path": "/src/crates/glyph-ui/src/theme.rs", "kept": false,
            "note": null,
        }))]);
        let mut input: &[u8] = b"pub fn accent() { 1 + true }";
        let (code, out, _) = run_fake(&mut fake, &mut input, patch(), false);
        assert_eq!(code, EXIT_ERR, "a text that did not land is not a success");
        assert_eq!(
            out,
            "not applied: /src/crates/glyph-ui/src/theme.rs (Stage runs what it ran)\n\
             (no tree verdict arrived within 4 s; 'stagectl live list' shows it when it does)\n"
        );

        let mut fake = Fake::new(vec![Ok(json!({
            "status": "refused", "path": "../outside.rs", "kept": false,
            "note": "not a source file of the running Stage",
        }))]);
        let mut input: &[u8] = b"x";
        let (code, out, _) = run_fake(&mut fake, &mut input, patch(), false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "refused: ../outside.rs\nnot a source file of the running Stage\n"
        );
    }

    #[test]
    fn a_patch_that_did_not_land_prints_the_compilers_reasons() {
        let reply = || {
            Ok(json!({
                "status": "not_applied", "path": "/src/crates/glyph-ui/src/theme.rs",
                "kept": false, "note": null,
            }))
        };
        let events = vec![
            // Not a tree verdict, and a tree verdict about another file: both are passed over.
            json!({"event": "live_changed", "name": "clock", "what": "loaded", "gen": 1}),
            json!({"event": "live_tree_edit", "files": ["/src/other.rs"], "reasons": ["no"]}),
            json!({
                "event": "live_tree_edit", "rung": "refuse", "applied": false,
                "files": ["/src/crates/glyph-ui/src/theme.rs"],
                "reasons": [
                    "/src/crates/glyph-ui/src/theme.rs:7:5: E0308: mismatched types",
                    "/src/crates/glyph-ui/src/theme.rs:9:1: E0425: cannot find value `y`",
                ],
            }),
        ];
        let action = || LiveAction::Patch {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
            file: "-".to_owned(),
            keep: true,
        };
        let mut fake = Fake::new(vec![reply()]);
        let mut input: &[u8] = b"pub fn accent() { 1 + true }";
        let (code, out, err) =
            run_fake_with_events(&mut fake, events.clone(), &mut input, action(), false);
        assert_eq!(code, EXIT_ERR, "{err}");
        assert_eq!(
            out,
            "not applied: /src/crates/glyph-ui/src/theme.rs (Stage runs what it ran)\n\
             /src/crates/glyph-ui/src/theme.rs:7:5: E0308: mismatched types\n\
             /src/crates/glyph-ui/src/theme.rs:9:1: E0425: cannot find value `y`\n"
        );

        // --json: the reply, then the verdict event, one line each.
        let mut fake = Fake::new(vec![reply()]);
        let mut input: &[u8] = b"pub fn accent() { 1 + true }";
        let (code, out, _) = run_fake_with_events(&mut fake, events, &mut input, action(), true);
        assert_eq!(code, EXIT_ERR);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(lines[0].contains("\"status\":\"not_applied\""), "{out}");
        assert!(lines[1].contains("\"event\":\"live_tree_edit\""), "{out}");
        assert!(lines[1].contains("E0425"), "{out}");
    }

    #[test]
    fn the_wait_is_for_the_refusal_not_the_interim_record() {
        let file = "/src/crates/glyph-ui/src/theme.rs";
        let interim = json!({
            "event": "live_tree_edit", "rung": "partial", "applied": false, "files": [file],
            "reasons": ["incomplete: 1 item(s) kept at their running version"],
            "interim": true,
        });
        let refusal = json!({
            "event": "live_tree_edit", "rung": "refuse", "applied": false, "files": [file],
            "reasons": ["/src/crates/glyph-ui/src/theme.rs:7:5: E0308: mismatched types"],
        });
        let mut both = Queue(vec![interim.clone(), refusal.clone()]);
        assert_eq!(
            await_tree_verdict(&mut both, file, 0, Duration::from_secs(1)),
            Ok(Some(refusal.clone()))
        );
        // Stage's flag decides, whatever the rung or the reasons say.
        let early = json!({
            "event": "live_tree_edit", "rung": "incomplete", "applied": false, "files": [file],
            "reasons": ["incomplete: no item applied"], "interim": true,
        });
        let mut stream = Queue(vec![early, refusal.clone()]);
        assert_eq!(
            await_tree_verdict(&mut stream, file, 0, Duration::from_secs(1)),
            Ok(Some(refusal.clone()))
        );
        assert!(!is_interim(&refusal));
        // A text that landed whole reads "incomplete: 0 item(s) kept": final, not interim.
        let landed = json!({
            "event": "live_tree_edit", "rung": "partial", "applied": true, "files": [file],
            "reasons": ["incomplete: 0 item(s) kept at their running version"],
            "interim": false,
        });
        assert!(!is_interim(&landed));
        let mut stream = Queue(vec![landed.clone(), refusal.clone()]);
        assert_eq!(
            await_tree_verdict(&mut stream, file, 0, Duration::from_secs(1)),
            Ok(Some(landed))
        );
        // When the refusal never comes, the interim record is still an answer.
        let mut only_interim = Queue(vec![interim.clone()]);
        assert_eq!(
            await_tree_verdict(&mut only_interim, file, 0, Duration::from_secs(1)),
            Ok(Some(interim))
        );
        let mut nothing = Queue(Vec::new());
        assert_eq!(
            await_tree_verdict(&mut nothing, file, 0, Duration::from_secs(1)),
            Ok(None)
        );
    }

    #[test]
    fn a_kept_patch_succeeds_only_when_the_file_holds_it() {
        let keep = || LiveAction::Patch {
            path: "a.rs".to_owned(),
            file: "-".to_owned(),
            keep: true,
        };
        // Stage runs the text but the write failed: half of what was asked.
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "applied", "path": "/src/a.rs", "kept": false,
            "note": "applied, but not written to the file: Permission denied",
        }))]);
        let mut input: &[u8] = b"pub fn a() {}";
        let (code, out, _) = run_fake(&mut fake, &mut input, keep(), false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "patched /src/a.rs in memory: Stage runs the new text, but it was NOT written to the file\n\
             applied, but not written to the file: Permission denied\n"
        );
        // Written and running.
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "applied", "path": "/src/a.rs", "kept": true, "note": null,
        }))]);
        let mut input: &[u8] = b"pub fn a() {}";
        let (code, _, _) = run_fake(&mut fake, &mut input, keep(), false);
        assert_eq!(code, EXIT_OK);
        // Written, and Stage restarts into it.
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "needs_restart", "path": "/src/a.rs", "kept": true, "note": null,
        }))]);
        let mut input: &[u8] = b"pub struct A { b: u8 }";
        let (code, out, _) = run_fake(&mut fake, &mut input, keep(), false);
        assert_eq!(code, EXIT_OK);
        assert!(
            out.starts_with("kept /src/a.rs: the text needs a fresh process"),
            "{out}"
        );
        // Not kept, a text that needs a restart is dropped.
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "needs_restart", "path": "/src/a.rs", "kept": false, "note": null,
        }))]);
        let mut input: &[u8] = b"pub struct A { b: u8 }";
        let unkept = LiveAction::Patch {
            path: "a.rs".to_owned(),
            file: "-".to_owned(),
            keep: false,
        };
        let (code, out, _) = run_fake(&mut fake, &mut input, unkept, false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "needs a restart: /src/a.rs (not kept, so it was dropped)\n"
        );
    }

    #[test]
    fn a_text_relax_held_back_counts_once_its_verdict_says_it_landed() {
        let reply =
            || Ok(json!({"status": "pending", "path": "/src/a.rs", "kept": false, "note": null}));
        // As seen from a live Stage: the queued text's own record reads "incomplete: 0 item(s)
        // kept", applied, not interim.
        let events = vec![
            json!({
                "event": "live_tree_edit", "rung": "partial", "applied": false,
                "files": ["/src/a.rs"], "interim": true,
                "reasons": ["incomplete: 1 item(s) kept at their running version"],
            }),
            json!({
                "event": "live_tree_edit", "rung": "partial", "applied": true,
                "files": ["/src/a.rs"], "fns": 1, "interim": false,
                "reasons": ["incomplete: 0 item(s) kept at their running version"],
            }),
        ];
        let mut fake = Fake::new(vec![reply()]);
        let mut input: &[u8] = b"";
        let revert = LiveAction::Send(LiveCommand::Revert {
            path: "a.rs".to_owned(),
        });
        let (code, out, _) =
            run_fake_with_events(&mut fake, events.clone(), &mut input, revert, false);
        assert_eq!(code, EXIT_OK, "the verdict says the text runs");
        assert_eq!(
            out,
            "queued: /src/a.rs (Relax holds it behind another text for this file)\n\
             it landed a moment later: Relax had held it behind the feed before it\n"
        );
        assert_eq!(fake.sent.len(), 1, "without --keep nothing more is asked");

        // With --keep, Stage writes the queued text when its verdict lands: the file is asked
        // about afterwards, and it holds the text when it is not listed as in memory only.
        let keep = || LiveAction::Patch {
            path: "a.rs".to_owned(),
            file: "-".to_owned(),
            keep: true,
        };
        let list = |in_memory: Value| Ok(json!({"live": true, "tree": {"in_memory": in_memory}}));
        let mut fake = Fake::new(vec![reply(), list(json!([]))]);
        let mut input: &[u8] = b"pub fn a() {}";
        let (code, out, _) =
            run_fake_with_events(&mut fake, events.clone(), &mut input, keep(), false);
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            out,
            "queued: /src/a.rs (Relax holds it behind another text for this file)\n\
             it landed a moment later, and it is in the file\n"
        );
        assert_eq!(fake.sent.last(), Some(&LiveCommand::List));

        // Still in memory only: it runs, it was not written, and that is not what was asked.
        let mut fake = Fake::new(vec![reply(), list(json!(["/src/other.rs", "/src/a.rs"]))]);
        let mut input: &[u8] = b"pub fn a() {}";
        let (code, out, _) = run_fake_with_events(&mut fake, events, &mut input, keep(), false);
        assert_eq!(code, EXIT_ERR);
        assert!(
            out.ends_with("not kept: the file was not written; send it again with --keep\n"),
            "{out}"
        );

        // A queued text whose verdict is a refusal is a failure with the compiler's line.
        let mut fake = Fake::new(vec![reply()]);
        let mut input: &[u8] = b"";
        let refused = vec![json!({
            "event": "live_tree_edit", "rung": "refuse", "applied": false,
            "files": ["/src/a.rs"], "interim": false,
            "reasons": ["/src/a.rs:3:1: E0425: cannot find value `y`"],
        })];
        let revert = LiveAction::Send(LiveCommand::Revert {
            path: "a.rs".to_owned(),
        });
        let (code, out, _) = run_fake_with_events(&mut fake, refused, &mut input, revert, false);
        assert_eq!(code, EXIT_ERR);
        assert!(
            out.ends_with("/src/a.rs:3:1: E0425: cannot find value `y`\n"),
            "{out}"
        );
    }

    #[test]
    fn a_verdict_written_before_the_text_was_sent_is_not_its_verdict() {
        // Seen on a live Stage: the applied verdict of the patch before arrived on the next
        // command's stream, and a text that did not compile was reported as landed.
        let file = "/src/a.rs";
        let earlier = json!({
            "event": "live_tree_edit", "rung": "partial", "applied": true, "files": [file],
            "reasons": ["incomplete: 0 item(s) kept at their running version"],
            "interim": false, "at_ms": 1_000,
        });
        let held = json!({
            "event": "live_tree_edit", "rung": "partial", "applied": false, "files": [file],
            "reasons": ["incomplete: 1 item(s) kept at their running version"],
            "interim": true, "at_ms": 2_010,
        });
        let refusal = json!({
            "event": "live_tree_edit", "rung": "refuse", "applied": false, "files": [file],
            "reasons": ["/src/a.rs:3:1: E0308: mismatched types"], "interim": false,
            "at_ms": 3_020,
        });
        let mut stream = Queue(vec![earlier.clone(), held, refusal.clone()]);
        assert_eq!(
            await_tree_verdict(&mut stream, file, 2_000, Duration::from_secs(1)),
            Ok(Some(refusal))
        );
        // Sent before that record was written, it is this text's own.
        let mut stream = Queue(vec![earlier.clone()]);
        assert_eq!(
            await_tree_verdict(&mut stream, file, 1_000, Duration::from_secs(1)),
            Ok(Some(earlier))
        );

        // End to end: the stale verdict carries a time long past, the reply says not applied.
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "not_applied", "path": file, "kept": false, "note": null,
        }))]);
        let stale = json!({
            "event": "live_tree_edit", "rung": "partial", "applied": true, "files": [file],
            "reasons": ["incomplete: 0 item(s) kept at their running version"],
            "interim": false, "at_ms": 1,
        });
        let mut input: &[u8] = b"pub fn a() { 1 + true }";
        let action = LiveAction::Patch {
            path: "a.rs".to_owned(),
            file: "-".to_owned(),
            keep: false,
        };
        let (code, out, _) =
            run_fake_with_events(&mut fake, vec![stale], &mut input, action, false);
        assert_eq!(
            code, EXIT_ERR,
            "a stale verdict must not turn a failure into a success"
        );
        assert!(out.contains("no tree verdict arrived"), "{out}");
    }

    #[test]
    fn a_saves_record_is_not_a_patchs_verdict() {
        // Seen on a live Stage: after a kept patch Stage writes the file, Relax's watcher
        // reads it and logs that save as `unchanged`. The record is about the same file,
        // written after the next text was sent, and says nothing about that text.
        let file = "/src/a.rs";
        let save = json!({
            "event": "live_tree_edit", "rung": "unchanged", "applied": true, "files": [file],
            "reasons": [], "interim": false, "fns": 0,
        });
        let saved_edit = json!({
            "event": "live_tree_edit", "rung": "patch", "applied": true, "files": [file],
            "reasons": [], "interim": false, "fns": 2,
        });
        assert!(!is_of_a_fed_text(&save));
        assert!(!is_of_a_fed_text(&saved_edit));
        let refusal = json!({
            "event": "live_tree_edit", "rung": "refuse", "applied": false, "files": [file],
            "reasons": ["/src/a.rs:3:1: E0308: mismatched types"], "interim": false,
        });
        let mut stream = Queue(vec![save.clone(), saved_edit, refusal.clone()]);
        assert_eq!(
            await_tree_verdict(&mut stream, file, 0, Duration::from_secs(1)),
            Ok(Some(refusal))
        );

        // End to end: a text that does not compile, sent right after a kept patch.
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "not_applied", "path": file, "kept": false, "note": null,
        }))]);
        let mut input: &[u8] = b"pub fn a() { 1 + true }";
        let action = LiveAction::Patch {
            path: "a.rs".to_owned(),
            file: "-".to_owned(),
            keep: false,
        };
        let (code, out, _) = run_fake_with_events(&mut fake, vec![save], &mut input, action, false);
        assert_eq!(
            code, EXIT_ERR,
            "a save's record must not read as this text landing"
        );
        assert!(out.contains("no tree verdict arrived"), "{out}");
    }

    #[test]
    fn a_text_equal_to_what_runs_counts_as_running() {
        // A revert when the file's text already runs: Relax installs nothing, and Stage's
        // verdict says the running code is the text all the same.
        let verdict = json!({
            "event": "live_tree_edit", "rung": "partial", "applied": true, "fns": 0,
            "files": ["/src/a.rs"], "interim": false,
            "reasons": ["incomplete: 0 item(s) kept at their running version"],
        });
        assert!(runs_the_text(&verdict));
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "pending", "path": "/src/a.rs", "kept": false, "note": null,
        }))]);
        let mut input: &[u8] = b"";
        let revert = LiveAction::Send(LiveCommand::Revert {
            path: "a.rs".to_owned(),
        });
        let (code, _, _) =
            run_fake_with_events(&mut fake, vec![verdict], &mut input, revert, false);
        assert_eq!(code, EXIT_OK);
        // Held back, or refused, it does not run.
        assert!(!runs_the_text(
            &json!({"rung": "partial", "interim": true, "applied": false})
        ));
        assert!(!runs_the_text(
            &json!({"rung": "refuse", "interim": false, "applied": false})
        ));
    }

    #[test]
    fn a_patch_that_landed_does_not_wait_for_a_verdict() {
        // The stream holds a verdict about this very file: an applied patch must not read it.
        let events = vec![json!({
            "event": "live_tree_edit", "files": ["/src/a.rs"], "reasons": ["stale reason"],
        })];
        let mut fake = Fake::new(vec![Ok(json!({
            "status": "applied", "path": "/src/a.rs", "kept": false, "note": null,
        }))]);
        let mut input: &[u8] = b"";
        let action = LiveAction::Send(LiveCommand::Revert {
            path: "a.rs".to_owned(),
        });
        let (code, out, _) = run_fake_with_events(&mut fake, events, &mut input, action, false);
        assert_eq!(code, EXIT_OK);
        assert_eq!(out, "reverted /src/a.rs: Stage runs the file's own text\n");
    }

    #[test]
    fn a_call_prints_the_guests_reply_and_fails_when_the_guest_does() {
        let call = LiveCommand::Call {
            name: "arc".to_owned(),
            payload: "widen".to_owned(),
        };
        assert_eq!(
            describe(
                &call,
                &json!({"ok": true, "name": "arc", "reply": "arc=0.40", "effects": 2})
            ),
            "arc: arc=0.40 [2 effect(s) applied]"
        );
        assert_eq!(
            describe(
                &call,
                &json!({"ok": true, "name": "arc", "reply": null, "effects": 0})
            ),
            "called arc"
        );
        let mut fake = Fake::new(vec![Ok(json!({
            "ok": false, "name": "arc", "error": "module 'arc' has no on_event hook",
        }))]);
        let mut input: &[u8] = b"";
        let (code, out, _) = run_fake(&mut fake, &mut input, LiveAction::Send(call), false);
        assert_eq!(code, EXIT_ERR);
        assert_eq!(
            out,
            "call to arc failed:\nmodule 'arc' has no on_event hook\n"
        );
    }

    #[test]
    fn a_revert_and_a_kept_patch_say_where_the_text_is() {
        let revert = LiveCommand::Revert {
            path: "a.rs".to_owned(),
        };
        assert_eq!(
            describe(
                &revert,
                &json!({"status": "applied", "path": "/src/a.rs", "kept": false})
            ),
            "reverted /src/a.rs: Stage runs the file's own text"
        );
        let patch = LiveCommand::Patch {
            path: "a.rs".to_owned(),
            text: String::new(),
            keep: true,
        };
        assert_eq!(
            describe(
                &patch,
                &json!({"status": "applied", "path": "/src/a.rs", "kept": true})
            ),
            "patched /src/a.rs: Stage runs the new text, and it is in the file"
        );
        assert_eq!(
            describe(
                &patch,
                &json!({"status": "needs_restart", "path": "/src/a.rs"})
            ),
            "needs a restart: /src/a.rs (not kept, so it was dropped)"
        );
        assert_eq!(
            describe(
                &patch,
                &json!({"status": "needs_restart", "path": "/src/a.rs", "kept": true})
            ),
            "kept /src/a.rs: the text needs a fresh process, and Stage restarts into it"
        );
    }

    #[test]
    fn printed_text_carries_no_terminal_control_bytes() {
        let mut fake = Fake::new(vec![Ok(json!({
            "ok": false, "action": "refused", "gen": 0,
            "error": "memory/a.rs:1:1: unknown token \u{1b}[2J\n\tnote",
        }))]);
        let action = LiveAction::Load {
            name: "a".to_owned(),
            file: "-".to_owned(),
            keep: false,
        };
        let mut input: &[u8] = b"x";
        let (_, out, _) = run_fake(&mut fake, &mut input, action, false);
        assert!(!out.contains('\u{1b}'), "{out:?}");
        assert!(out.contains("?[2J\n\tnote"), "{out:?}");
        assert!(out.starts_with("refused a (nothing is loaded under that name):\n"));
    }

    #[test]
    fn an_oversized_source_is_refused_before_it_is_sent() {
        let mut fake = Fake::new(Vec::new());
        let big = vec![b'x'; MAX_LIVE_SOURCE_BYTES + 1];
        let mut input: &[u8] = &big;
        let action = LiveAction::Load {
            name: "a".to_owned(),
            file: "-".to_owned(),
            keep: false,
        };
        let (code, _, err) = run_fake(&mut fake, &mut input, action, false);
        assert_eq!(code, EXIT_ERR);
        assert!(err.contains("limit"), "{err}");
        assert!(fake.sent.is_empty());
    }
}
