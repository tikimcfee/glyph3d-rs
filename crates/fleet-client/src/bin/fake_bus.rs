//! Standalone `fake-bus` binary speaking `agent-wire` over `<bus_dir>/{control.sock,stream.sock}`.
//!
//! Replaces `tools/fake-bus.py` so the wall smoke scripts share [`fleet_client::fake_bus`]
//! directly rather than maintaining a second protocol implementation in Python.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use fleet_client::fake_bus::{run_daemon, DaemonOptions};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[derive(Debug, PartialEq, Eq)]
enum ParseResult {
    Run(Box<DaemonOptions>),
    Help,
}

fn parse_args<I, S>(args: I) -> Result<ParseResult, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut opts = DaemonOptions::default();
    let mut bus_dir: Option<PathBuf> = None;
    let mut it = args.into_iter().map(Into::into);
    let _prog = it.next();

    while let Some(arg) = it.next() {
        let next_val =
            |flag: &str, iter: &mut dyn Iterator<Item = String>| -> Result<PathBuf, String> {
                iter.next()
                    .map(PathBuf::from)
                    .ok_or_else(|| format!("{flag} requires a value"))
            };
        let next_str =
            |flag: &str, iter: &mut dyn Iterator<Item = String>| -> Result<String, String> {
                iter.next()
                    .ok_or_else(|| format!("{flag} requires a value"))
            };
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseResult::Help),
            "--bus-dir" => bus_dir = Some(next_val("--bus-dir", &mut it)?),
            "--host" => opts.host = Some(next_str("--host", &mut it)?),
            "--view" => opts.view_path = Some(next_val("--view", &mut it)?),
            "--events" => opts.events_path = Some(next_val("--events", &mut it)?),
            "--transcript-tail" => {
                opts.transcript_tail = Some(next_val("--transcript-tail", &mut it)?);
            }
            "--transcript-earlier" => {
                opts.transcript_earlier = Some(next_val("--transcript-earlier", &mut it)?);
            }
            "--transcript-follow" => {
                opts.transcript_follow = Some(next_val("--transcript-follow", &mut it)?);
            }
            "--down-flag" => opts.down_flag = Some(next_val("--down-flag", &mut it)?),
            "--reject-focus-flag" => {
                opts.reject_focus_flag = Some(next_val("--reject-focus-flag", &mut it)?);
            }
            "--hold-focus-flag" => {
                opts.hold_focus_flag = Some(next_val("--hold-focus-flag", &mut it)?);
            }
            "--requests-log" => opts.requests_log = Some(next_val("--requests-log", &mut it)?),
            "--focus-log" => opts.focus_log = Some(next_val("--focus-log", &mut it)?),
            "--rpc-error" => {
                let spec = next_str("--rpc-error", &mut it)?;
                let Some((op, msg)) = spec.split_once('=') else {
                    return Err(format!("--rpc-error expects OP=MESSAGE, got {spec:?}"));
                };
                opts.rpc_errors.insert(op.to_string(), msg.to_string());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    opts.bus_dir = bus_dir.ok_or_else(|| "--bus-dir is required".to_string())?;
    Ok(ParseResult::Run(Box::new(opts)))
}

fn usage() {
    println!(
        "usage: fake-bus --bus-dir DIR [--host NAME] [--view FILE] [--events FILE]\n\
         \x20               [--transcript-tail FILE] [--transcript-earlier FILE] [--transcript-follow FILE]\n\
         \x20               [--down-flag FILE] [--reject-focus-flag FILE] [--hold-focus-flag FILE]\n\
         \x20               [--requests-log FILE] [--focus-log FILE] [--rpc-error OP=MSG]"
    );
}

fn main() -> ExitCode {
    let opts = match parse_args(std::env::args()) {
        Ok(ParseResult::Help) => {
            usage();
            return ExitCode::SUCCESS;
        }
        Ok(ParseResult::Run(opts)) => opts,
        Err(msg) => {
            eprintln!("fake-bus: {msg}");
            return ExitCode::from(2);
        }
    };

    // SAFETY: `handle_signal` is an `extern "C"` function that only performs a single
    // lock-free atomic store (`Ordering::SeqCst`) on `STOP`, which is async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_signal as *const () as libc::sighandler_t,
        );
    }

    match run_daemon(*opts, &STOP) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("fake-bus: {msg}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_smoke_flags() {
        let parsed = parse_args([
            "fake-bus",
            "--bus-dir",
            "/tmp/b",
            "--host",
            "smoke",
            "--view",
            "/tmp/v.json",
            "--events",
            "/tmp/e.jsonl",
            "--transcript-tail",
            "/tmp/tail.jsonl",
            "--transcript-earlier",
            "/tmp/early.jsonl",
            "--transcript-follow",
            "/tmp/follow.jsonl",
            "--down-flag",
            "/tmp/down",
            "--reject-focus-flag",
            "/tmp/rej",
            "--hold-focus-flag",
            "/tmp/hold",
            "--requests-log",
            "/tmp/req.jsonl",
            "--focus-log",
            "/tmp/foc.jsonl",
            "--rpc-error",
            "view=unavailable",
        ])
        .expect("parse succeeds");
        let ParseResult::Run(opts) = parsed else {
            panic!("expected Run");
        };
        assert_eq!(opts.bus_dir, PathBuf::from("/tmp/b"));
        assert_eq!(opts.host.as_deref(), Some("smoke"));
        assert_eq!(
            opts.rpc_errors.get("view").map(String::as_str),
            Some("unavailable")
        );
        assert_eq!(opts.focus_log, Some(PathBuf::from("/tmp/foc.jsonl")));
    }

    #[test]
    fn requires_bus_dir_and_rejects_bad_flags() {
        assert!(parse_args(["fake-bus"]).is_err());
        assert!(parse_args(["fake-bus", "--bus-dir", "/tmp/b", "--bogus"]).is_err());
        assert!(parse_args(["fake-bus", "--bus-dir", "/tmp/b", "--rpc-error", "noeq"]).is_err());
        assert_eq!(parse_args(["fake-bus", "--help"]), Ok(ParseResult::Help));
    }
}
