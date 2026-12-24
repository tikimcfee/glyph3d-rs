//! Unix ControlPort socket execution and top-level CLI runner for `stagectl`.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

#[cfg(unix)]
use glyph_port::control::MAX_CONTROL_LINE_BYTES;
use glyph_port::ControlCommand;
#[cfg(unix)]
use glyph_port::{decode_response, encode_line, ControlRequest};

use crate::args::parse_cli;
#[cfg(unix)]
use crate::format::format_response_human;
use crate::materialize::materialize_command;
use crate::types::{usage_text, CliOutcome, ParsedAction, EXIT_ERR, EXIT_OK, EXIT_USAGE};
#[cfg(unix)]
use crate::{read_bounded_line, CONTROL_IO_TIMEOUT};
use crate::{stagectl_live, stagectl_tour};

#[cfg(unix)]
fn execute_unix<W1: Write, W2: Write>(
    socket: &Path,
    cmd: ControlCommand,
    raw_json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    let expected_uid = local_sock::current_euid();
    if let Err(e) = local_sock::check_socket_parent(socket, expected_uid) {
        let _ = writeln!(
            stderr,
            "error: refusing control socket {}: {e}",
            socket.display()
        );
        return ExitCode::from(EXIT_ERR);
    }

    let mut stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(
                stderr,
                "error: failed connecting to {}: {e}",
                socket.display()
            );
            return ExitCode::from(EXIT_ERR);
        }
    };
    if let Err(e) = local_sock::verify_peer_uid(&stream, expected_uid) {
        let _ = writeln!(
            stderr,
            "error: refusing control socket peer {}: {e}",
            socket.display()
        );
        return ExitCode::from(EXIT_ERR);
    }
    let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(stderr, "error: failed cloning control socket: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    let _ = read_stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
    let mut reader = BufReader::new(read_stream);

    let is_watch = matches!(cmd, ControlCommand::SubscribeEvents);
    let req = ControlRequest {
        id: 1,
        command: cmd.clone(),
    };
    let line = match encode_line(&req) {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(stderr, "error: failed encoding control request: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    if line.len() > MAX_CONTROL_LINE_BYTES {
        let _ = writeln!(
            stderr,
            "error: encoded control request ({} bytes) exceeds {MAX_CONTROL_LINE_BYTES}-byte limit",
            line.len()
        );
        return ExitCode::from(EXIT_ERR);
    }
    if let Err(e) = stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
    {
        let _ = writeln!(stderr, "error: failed sending control request: {e}");
        return ExitCode::from(EXIT_ERR);
    }

    let first_line = match read_bounded_line(&mut reader) {
        Ok(Some(l)) => l,
        Ok(None) => {
            let _ = writeln!(stderr, "error: control socket closed before replying");
            return ExitCode::from(EXIT_ERR);
        }
        Err(e) => {
            let _ = writeln!(stderr, "error: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };

    let resp = match decode_response(&first_line) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(stderr, "error: invalid control response: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };

    // Check `!resp.ok` before matching `resp.id` so server-level id=0 rejections (e.g. too many
    // clients, oversized line) display the server's real error message instead of an id mismatch.
    if !resp.ok {
        if raw_json {
            let _ = writeln!(stdout, "{}", first_line.trim_end());
        } else {
            let msg = resp.error.as_deref().unwrap_or("request failed");
            let _ = writeln!(stderr, "error: {msg}");
        }
        return ExitCode::from(EXIT_ERR);
    }
    if resp.id != req.id {
        let _ = writeln!(
            stderr,
            "error: control response id mismatch (expected {}, got {})",
            req.id, resp.id
        );
        return ExitCode::from(EXIT_ERR);
    }

    if is_watch {
        let _ = reader.get_ref().set_read_timeout(None);
        loop {
            match read_bounded_line(&mut reader) {
                Ok(Some(ev_line)) => {
                    let trimmed = ev_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if writeln!(stdout, "{trimmed}").is_err() || stdout.flush().is_err() {
                        // Downstream consumer closed stdout (e.g. piped to `head`).
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = writeln!(stderr, "error: {e}");
                    return ExitCode::from(EXIT_ERR);
                }
            }
        }
        return ExitCode::from(EXIT_OK);
    }

    if raw_json {
        let _ = writeln!(stdout, "{}", first_line.trim_end());
    } else {
        let formatted = format_response_human(&cmd, &resp);
        let _ = writeln!(stdout, "{formatted}");
    }
    ExitCode::from(EXIT_OK)
}

#[cfg(not(unix))]
fn execute_unix<W1: Write, W2: Write>(
    _socket: &Path,
    _cmd: ControlCommand,
    _raw_json: bool,
    _stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    let _ = writeln!(
        stderr,
        "error: stagectl requires Unix domain sockets (unsupported on this platform)"
    );
    ExitCode::from(EXIT_ERR)
}

pub(crate) fn run_cli<W1: Write, W2: Write>(
    args: Vec<String>,
    env_socket: Option<OsString>,
    stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    let outcome = match parse_cli(args, env_socket) {
        Ok(o) => o,
        Err(msg) => {
            let _ = writeln!(stderr, "usage error: {msg}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match outcome {
        CliOutcome::Help => {
            let _ = writeln!(stdout, "{}", usage_text());
            ExitCode::from(EXIT_OK)
        }
        CliOutcome::Run {
            socket,
            action: ParsedAction::Tour { start_step },
            ..
        } => stagectl_tour::run_tour(&socket, start_step, stdout, stderr),
        CliOutcome::Run {
            socket,
            raw_json,
            action: ParsedAction::Live(action),
        } => stagectl_live::run(&socket, action, raw_json, stdout, stderr),
        CliOutcome::Run {
            socket,
            raw_json,
            action,
        } => {
            let cmd = match materialize_command(action) {
                Ok(c) => c,
                Err(msg) => {
                    let _ = writeln!(stderr, "error: {msg}");
                    return ExitCode::from(EXIT_ERR);
                }
            };
            execute_unix(&socket, cmd, raw_json, stdout, stderr)
        }
    }
}
