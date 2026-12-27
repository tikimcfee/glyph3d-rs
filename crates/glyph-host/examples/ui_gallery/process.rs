//! Running a helper program for `ui_gallery` (`git`, `nvidia-smi`) without waiting on it for
//! ever. `crates/glyph-host/src/examples_tests.rs` includes this file and holds it.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs `program` and returns what it printed, or `None` when it is missing, fails or takes
/// longer than `limit` (it is then killed: it is this process's own child).
pub fn output_within(
    program: &str,
    args: &[&str],
    dir: Option<&Path>,
    limit: Duration,
) -> Option<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let mut child = command.spawn().ok()?;
    // Read what it prints while it runs: a child that fills the pipe (64 KiB of `git status`)
    // would otherwise wait for a reader that waits for its exit, until the limit kills it.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).map(|_| out)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // The child is gone either way, so its end of the pipe is closed and the reader ends.
    let out = reader.join().ok()?.ok()?;
    status?
        .success()
        .then(|| String::from_utf8_lossy(&out).trim().to_owned())
}
