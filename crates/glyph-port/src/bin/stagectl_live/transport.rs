//! Control-socket transport, event stream reader, source materialization, and `live` session
//! execution for `stagectl live …`.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use glyph_port::{ControlCommand, ControlResponse, LiveCommand, MAX_LIVE_SOURCE_BYTES};
use serde_json::Value;

use crate::{read_bounded_utf8, EXIT_ERR, EXIT_OK};

use super::format::{describe, flag, printable, text_of};
use super::parse::{EvalInput, LiveAction};
use super::verdict::{patch_exchange, verdict_ok};

/// Stage's event stream, one event at a time.
pub(super) trait Events {
    /// The next event, or `None` when `wait` passes or the stream ends first.
    fn next(&mut self, wait: Duration) -> Result<Option<Value>, String>;
}

pub(super) type OpenEvents<'a> = &'a mut dyn FnMut() -> Result<Box<dyn Events>, String>;
pub(super) type Send<'a> = &'a mut dyn FnMut(ControlCommand) -> Result<ControlResponse, String>;

/// Active control-socket session bundling request dispatch, output mode, and stdout writer.
pub(super) struct LiveSession<'a, W: Write> {
    send: Send<'a>,
    raw_json: bool,
    stdout: &'a mut W,
}

impl<'a, W: Write> LiveSession<'a, W> {
    pub(super) fn new(send: Send<'a>, raw_json: bool, stdout: &'a mut W) -> Self {
        Self {
            send,
            raw_json,
            stdout,
        }
    }

    pub(super) fn raw_json(&self) -> bool {
        self.raw_json
    }

    pub(super) fn stdout(&mut self) -> &mut W {
        self.stdout
    }

    pub(super) fn send_raw(&mut self, cmd: ControlCommand) -> Result<ControlResponse, String> {
        (self.send)(cmd)
    }

    /// Send one command and print its verdict: whether it took, and the reply's `result`.
    pub(super) fn exchange(&mut self, cmd: LiveCommand) -> Result<(bool, Value), String> {
        cmd.validate()?;
        let resp = self.send_raw(ControlCommand::Live {
            command: cmd.clone(),
        })?;
        let result = resp.result.clone().unwrap_or(Value::Null);
        if self.raw_json {
            let line =
                serde_json::to_string(&resp).map_err(|e| format!("encoding the reply: {e}"))?;
            let _ = writeln!(self.stdout, "{line}");
        } else {
            let _ = writeln!(self.stdout, "{}", printable(&describe(&cmd, &result)));
        }
        let _ = self.stdout.flush();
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

    /// `live stream`: send the whole valid text so far after every read, then the final text.
    fn stream(&mut self, input: &mut dyn Read, name: &str) -> Result<bool, String> {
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
                self.exchange(cmd)?;
            }
        }
        let text = String::from_utf8(bytes)
            .map_err(|e| format!("stdin live source is not valid UTF-8: {e}"))?;
        let cmd = LiveCommand::Stream {
            name: name.to_owned(),
            text,
            done: true,
        };
        self.exchange(cmd).map(|(took, _)| took)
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

/// [`run`] over any transport and any input, returning the exit code.
pub(super) fn run_with<W1: Write, W2: Write>(
    send: Send<'_>,
    events: OpenEvents<'_>,
    input: &mut dyn Read,
    action: LiveAction,
    raw_json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> u8 {
    let mut session = LiveSession::new(send, raw_json, stdout);
    let outcome = match action {
        LiveAction::Load { name, file, keep } => read_source(&file, input).and_then(|source| {
            let cmd = LiveCommand::Load { name, source, keep };
            session.exchange(cmd).map(|(took, _)| took)
        }),
        LiveAction::Stream { name } => session.stream(input, &name),
        LiveAction::Patch { path, file, keep } => read_source(&file, input).and_then(|text| {
            let cmd = LiveCommand::Patch { path, text, keep };
            patch_exchange(&mut session, events, cmd)
        }),
        LiveAction::Eval { input: eval_input } => {
            read_eval_source(&eval_input, input).and_then(|source| {
                let cmd = LiveCommand::Eval { source };
                session.exchange(cmd).map(|(took, _)| took)
            })
        }
        LiveAction::Send(cmd @ LiveCommand::Revert { .. }) => {
            patch_exchange(&mut session, events, cmd)
        }
        LiveAction::Send(cmd) => session.exchange(cmd).map(|(took, _)| took),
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
