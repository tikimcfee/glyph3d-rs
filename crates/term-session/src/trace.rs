//! An opt-in trace of what each terminal's session saw and published (2026-11-29), for
//! a flash or tear that only a person's own session shows: `wallctl app.trace <dir>` turns
//! it on in a running wall, `app.trace off` turns it off. Each terminal appends lines to
//! `<dir>/<id>.trace`, `<seconds> <what>`: every `out` payload (its length, the DEC 2026
//! frame begins and ends, the clears and erases in it, and its printable bytes), `size`,
//! `repaint`, `lagged`, the window's `ask` for a resize, and every `publish` with the text
//! the published screen holds and why it went out then. Off, it costs one atomic load per
//! event.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static ON: AtomicBool = AtomicBool::new(false);
static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static T0: OnceLock<Instant> = OnceLock::new();

/// Trace into `dir` from now on, or stop (`None`).
pub fn set_dir(dir: Option<PathBuf>) {
    let on = dir.is_some();
    *DIR.lock().expect("trace dir mutex poisoned") = dir;
    let _ = T0.get_or_init(Instant::now);
    ON.store(on, Ordering::Release);
}

/// Whether tracing is on.
pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// Append `line()` to terminal `id`'s trace, when tracing is on.
pub(crate) fn note(id: &str, line: impl FnOnce() -> String) {
    if !on() {
        return;
    }
    let Some(dir) = DIR.lock().expect("trace dir mutex poisoned").clone() else {
        return;
    };
    let t = T0.get_or_init(Instant::now).elapsed().as_secs_f64();
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{safe}.trace")))
    {
        let _ = writeln!(f, "{t:.4} {}", line());
    }
}

/// One `out` payload, summarized: length, frame begins and ends, clears (`2J`, `3J`) and
/// erases (`J`, `K`), and how many printable bytes it carries.
pub(crate) fn describe_output(bytes: &[u8]) -> String {
    let count = |needle: &[u8]| bytes.windows(needle.len()).filter(|w| *w == needle).count();
    // Printable text outside escape sequences (CSI `ESC [ ... final`, and two-byte escapes).
    let mut printable = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b if bytes.get(i + 1) == Some(&b'[') => {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1;
            }
            0x1b => i += 2,
            b => {
                printable += usize::from(b.is_ascii_graphic() || b >= 0x80);
                i += 1;
            }
        }
    }
    format!(
        "out {}B begin={} end={} clear2J={} clear3J={} eraseJ={} eraseK={} printable={}",
        bytes.len(),
        count(b"\x1b[?2026h"),
        count(b"\x1b[?2026l"),
        count(b"\x1b[2J"),
        count(b"\x1b[3J"),
        count(b"\x1b[J"),
        count(b"\x1b[K"),
        printable
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_is_summarized_by_its_frames_clears_and_text() {
        assert_eq!(
            describe_output(b"\x1b[2J\x1b[3J\x1b[?2026hab\x1b[K\x1b[?2026l"),
            "out 29B begin=1 end=1 clear2J=1 clear3J=1 eraseJ=0 eraseK=1 printable=2"
        );
    }
}
