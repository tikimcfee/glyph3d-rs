//! `termd_cells_rate`: how fast a `g3d-termd` terminal turns a program's output into `CELLS`
//! frames, and how much of the screen each frame carries.
//!
//! Starts a private namespace, runs a command on a new terminal, subscribes in `mode: "cells"`
//! as its owner and counts what arrives for a few seconds: frames, wire bytes, dirty rows, and the
//! program bytes the daemon read (`seq`). One JSON object on stdout.
//!
//! Usage:
//!   G3D_TERMD_DIR=/tmp/g3d-rate cargo run --release -p termd-client --example termd_cells_rate -- \
//!       <namespace> <seconds> <cols> <rows> -- <program> [args...]
//!
//! It stops the namespace on the way out, which ends every terminal in it. So it runs only where
//! that can end nothing of anyone's: `G3D_TERMD_DIR` must name a private scratch directory (the
//! daemons people use live in the runtime directory, not there), and `wall`, `agents` and
//! `default` are refused as names all the same. `G3D_TERMD_BIN` names the daemon to start, so
//! two builds of it can be compared; a daemon already running in that directory under the
//! namespace is used as it is, which is how one started with its own flags is measured.
//! `RATE_MODE=raw` subscribes for the program's bytes instead and counts `OUTPUT` frames.
//!
//! A 1.14 daemon sends a cells subscriber its next screen frame only when it has been granted
//! one (`CREDIT`). This tool grants as soon as a frame arrives, which measures the most the
//! daemon will send a subscriber that shows everything at once; `RATE_GRANT_HZ=60` grants on
//! that beat instead, as a display of that rate does through `term-session`.
//!
//! Measured with it (a Linux workstation, `sh -c 'while :; do seq 1 10000; done'` on 160x48):
//! 3,075 frames a second from a 1.13 daemon (2026-12-19), which sent a frame for every wake
//! of the terminal's thread whoever was reading. From a 1.14 daemon on 2026-12-20, on a
//! machine busy with other work (the 1.13 daemon gave 684 that day): 801 granted at once, and
//! 60, 120 and 238 on beats of 60, 120 and 240 Hz, with a ninth of the wire bytes at 60.

use std::time::{Duration, Instant};
use termd_client::{
    cells, subscribe_cells, subscribe_raw, Create, Event, Role, Subscribe, Target, Termd,
    WelcomeExt,
};

const FORBIDDEN_NAMESPACES: [&str; 3] = ["wall", "agents", "default"];

fn usage() -> ! {
    eprintln!(
        "usage: termd_cells_rate <namespace> <seconds> <cols> <rows> -- <program> [args...]\n\
         hint:  G3D_TERMD_DIR=/tmp/g3d-rate cargo run --release -p termd-client --example \
         termd_cells_rate -- rate 5 160 48 -- sh -c 'while :; do seq 1 10000; done'"
    );
    std::process::exit(2);
}

/// CPU time (user + system) of every thread of `pid`, in clock ticks.
fn process_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may hold spaces and parentheses: fields are counted after the last `)`.
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_ascii_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime + stime)
}

#[derive(Default)]
struct Counts {
    frames: u64,
    full_frames: u64,
    wire_bytes: u64,
    dirty_rows: u64,
    cells: u64,
    decode_errors: u64,
    first_seq: Option<u64>,
    last_seq: u64,
}

impl Counts {
    fn add(&mut self, payload: &[u8]) {
        self.frames += 1;
        self.wire_bytes += payload.len() as u64;
        match cells::decode_cells(payload) {
            Ok(frame) => {
                if frame.header.is_full() {
                    self.full_frames += 1;
                }
                self.dirty_rows += frame.rows.len() as u64;
                self.cells += frame.rows.iter().map(|r| r.cells.len() as u64).sum::<u64>();
                self.first_seq.get_or_insert(frame.header.seq);
                self.last_seq = self.last_seq.max(frame.header.seq);
            }
            Err(_) => self.decode_errors += 1,
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(split) = args.iter().position(|a| a == "--") else {
        usage();
    };
    let (head, argv) = (&args[..split], &args[split + 1..]);
    let [ns, seconds, cols, rows] = head else {
        usage();
    };
    let (Ok(seconds), Ok(cols), Ok(rows)) = (
        seconds.parse::<f64>(),
        cols.parse::<u16>(),
        rows.parse::<u16>(),
    ) else {
        usage();
    };
    if argv.is_empty() || FORBIDDEN_NAMESPACES.contains(&ns.as_str()) {
        usage();
    }
    // The namespace is stopped at the end: only one in a scratch directory may be. Naming the
    // default directory outright is no scratch directory either.
    let scratch = std::env::var_os("G3D_TERMD_DIR")
        .filter(|dir| !dir.is_empty())
        .is_some_and(|dir| !termd_client::paths::is_default_socket_dir(dir.as_ref()));
    if !scratch {
        eprintln!(
            "termd_cells_rate: set G3D_TERMD_DIR to a private scratch directory (it stops the \
             namespace it measures, so it never runs against the default runtime directory)"
        );
        std::process::exit(2);
    }

    // `RATE_MODE=raw` subscribes for the program's bytes instead: the daemon then encodes no
    // `CELLS` frame, which is the baseline its parser alone sets.
    let raw = std::env::var("RATE_MODE").is_ok_and(|m| m == "raw");
    let target = Target::namespace(ns);
    let client = match Termd::connect_or_start(&target, "termd-cells-rate", Box::new(|| {})) {
        Ok(client) => client,
        Err(err) => {
            eprintln!("termd_cells_rate: {err}");
            std::process::exit(1);
        }
    };
    let id = "rate".to_owned();
    let created = client
        .create(&Create {
            id: id.clone(),
            argv: Some(argv.to_vec()),
            cols,
            rows,
            ..Create::default()
        })
        .unwrap_or_else(|err| {
            eprintln!("termd_cells_rate: create: {err}");
            let _ = client.stop();
            std::process::exit(1);
        });
    let sub = client
        .subscribe_with(&Subscribe {
            cols: Some(cols),
            rows: Some(rows),
            ..if raw {
                subscribe_raw(id, Role::Own)
            } else {
                subscribe_cells(id, Role::Own)
            }
        })
        .unwrap_or_else(|err| {
            eprintln!("termd_cells_rate: subscribe: {err}");
            let _ = client.stop();
            std::process::exit(1);
        });
    let daemon_pid = client
        .status()
        .ok()
        .and_then(|doc| doc.get("daemon")?.get("brain")?.get("pid")?.as_u64())
        .map(|pid| pid as u32);

    // A daemon that paces cells (1.14) waits to be granted each screen frame: at once, or on
    // the beat of a display (`RATE_GRANT_HZ`).
    let paced = !raw && client.welcome().paces_cells();
    let beat = std::env::var("RATE_GRANT_HZ")
        .ok()
        .and_then(|hz| hz.parse::<f64>().ok())
        .filter(|hz| *hz > 0.0)
        .map(|hz| Duration::from_secs_f64(1.0 / hz));
    let grant = || {
        if paced {
            let _ = client.credit(&[sub.handle]);
        }
    };

    // Let the program start and the first whole screen pass before counting.
    let warm_until = Instant::now() + Duration::from_millis(500);
    while let Some(left) = warm_until.checked_duration_since(Instant::now()) {
        if let Ok(Event::Cells { .. }) = client.events().recv_timeout(left) {
            grant();
        }
    }

    let ticks_before = daemon_pid.and_then(process_ticks);
    let started = Instant::now();
    let window = Duration::from_secs_f64(seconds);
    let mut counts = Counts::default();
    let mut other_events = 0u64;
    let mut grants = 0u64;
    // On a beat: whether a frame arrived since the last grant, and when the next beat is.
    let mut owed = false;
    let mut next_beat = started;
    while let Some(left) = window.checked_sub(started.elapsed()) {
        let wait = match beat {
            Some(every) => {
                let now = Instant::now();
                if now >= next_beat {
                    if std::mem::take(&mut owed) {
                        grant();
                        grants += 1;
                    }
                    next_beat += every;
                    continue;
                }
                left.min(next_beat - now)
            }
            None => left,
        };
        match client.events().recv_timeout(wait) {
            Ok(Event::Cells { handle, payload }) if handle == sub.handle => {
                counts.add(&payload);
                if beat.is_some() {
                    owed = true;
                } else {
                    grant();
                    grants += 1;
                }
            }
            Ok(Event::Output { handle, seq, bytes }) if handle == sub.handle => {
                counts.frames += 1;
                counts.wire_bytes += bytes.len() as u64;
                counts.first_seq.get_or_insert(seq);
                counts.last_seq = counts.last_seq.max(seq + bytes.len() as u64);
            }
            Ok(_) => other_events += 1,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if beat.is_some() => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let ticks_after = daemon_pid.and_then(process_ticks);
    // SAFETY: `sysconf` reads a constant.
    let hz = unsafe { libc_sysconf_clk_tck() } as f64;
    let daemon_cpu_pct = match (ticks_before, ticks_after) {
        (Some(a), Some(b)) if hz > 0.0 => Some((b - a) as f64 / hz / elapsed * 100.0),
        _ => None,
    };

    let program_bytes = counts.last_seq - counts.first_seq.unwrap_or(counts.last_seq);
    let per_frame = |total: u64| {
        if counts.frames == 0 {
            0.0
        } else {
            total as f64 / counts.frames as f64
        }
    };
    println!(
        "{}",
        serde_json::json!({
            "mode": if raw { "raw" } else { "cells" },
            "daemon_proto": client.welcome().proto,
            "grants": if paced { Some(grants) } else { None },
            "grant_hz": beat.map(|every| (1.0 / every.as_secs_f64()).round()),
            "seconds": (elapsed * 1000.0).round() / 1000.0,
            "pid": created.pid,
            "frames": counts.frames,
            "frames_per_sec": (counts.frames as f64 / elapsed).round(),
            "full_frames": counts.full_frames,
            "decode_errors": counts.decode_errors,
            "other_events": other_events,
            "wire_mib_per_sec": counts.wire_bytes as f64 / elapsed / 1048576.0,
            "program_mib_per_sec": program_bytes as f64 / elapsed / 1048576.0,
            "wire_bytes_per_frame": per_frame(counts.wire_bytes).round(),
            "dirty_rows_per_frame": per_frame(counts.dirty_rows),
            "cells_per_frame": per_frame(counts.cells).round(),
            "daemon_cpu_pct": daemon_cpu_pct,
        })
    );
    let _ = client.stop();
}

/// `sysconf(_SC_CLK_TCK)` without a `libc` dependency in this crate's examples.
unsafe fn libc_sysconf_clk_tck() -> i64 {
    extern "C" {
        fn sysconf(name: i32) -> i64;
    }
    #[cfg(target_os = "linux")]
    const SC_CLK_TCK: i32 = 2;
    #[cfg(not(target_os = "linux"))]
    const SC_CLK_TCK: i32 = 3;
    sysconf(SC_CLK_TCK)
}
