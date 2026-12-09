//! Live integration and performance tests for `term-session` against a scratch `g3d-termd`
//! (`out/wall-port/briefs/S-term-session.md`).
//!
//! Every live assertion waits on [`wait_for`] with an explicit deadline rather than reading a
//! single snapshot after a fixed sleep, so all 8 tests run reliably concurrently even when CPU
//! cores are saturated by external load.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use term_cells::MouseTracking;
use term_session::{
    Capture, CaptureFormat, ConnectOptions, DaemonEvent, DaemonState, HubOptions, Key, KeyAction,
    Role, SessionHub, SpawnOptions, Target, TerminalSession, View,
};
use termd_client::Termd;

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

struct ParentDeathGuard {
    stdin: Option<ChildStdin>,
    child: Option<Child>,
}

const DEATH_GUARD_SCRIPT: &str = r#"
dir=$1
sock=$2
lock="$sock.lock"
status=""
IFS= read -r status || true
[ "$status" = "ok" ] && exit 0
read_pid() {
    [ -f "$lock" ] || return 1
    p=$(tr -cd '0-9' < "$lock" 2>/dev/null || true)
    [ -n "$p" ] && [ "$p" -gt 1 ] 2>/dev/null || return 1
    printf '%s\n' "$p"
}
stop_pid() {
    p=$1
    kill -TERM "$p" 2>/dev/null || return 0
    i=0
    while [ "$i" -lt 250 ]; do
        kill -0 "$p" 2>/dev/null || return 0
        sleep 0.02
        i=$((i + 1))
    done
    kill -KILL "$p" 2>/dev/null || true
    i=0
    while [ "$i" -lt 50 ]; do
        kill -0 "$p" 2>/dev/null || return 0
        sleep 0.02
        i=$((i + 1))
    done
}
last=""
for _ in 1 2 3; do
    pid=$(read_pid || true)
    if [ -n "$pid" ] && [ "$pid" != "$last" ]; then
        stop_pid "$pid"
        last="$pid"
    else
        break
    fi
done
case "$dir" in
    /tmp/g3d-*) rm -rf "$dir" 2>/dev/null || true ;;
esac
"#;

extern "C" {
    fn setsid() -> std::ffi::c_int;
}

impl ParentDeathGuard {
    fn spawn(dir: &Path, sock: &Path) -> Self {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(DEATH_GUARD_SCRIPT)
            .arg("g3d-scratch-guard")
            .arg(dir)
            .arg(sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setsid(2)` is async-signal-safe (POSIX) and detaches the guardian from the
        // test's process group so group kills still trigger pipe EOF teardown.
        unsafe {
            cmd.pre_exec(|| {
                let _ = setsid();
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .expect("spawn scratch daemon parent-death guard");
        let stdin = child.stdin.take();
        Self {
            stdin,
            child: Some(child),
        }
    }

    fn disarm(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"ok\n");
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

impl Drop for ParentDeathGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

struct ScratchDaemon {
    dir: PathBuf,
    ns: String,
    guard: ParentDeathGuard,
}

impl ScratchDaemon {
    fn new(tag: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/g3d-s-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        let ns = format!("s{n}");
        assert!(
            dir.to_string_lossy().len() + ns.len() + 16 < 100,
            "socket path must stay under 100 bytes: {}",
            dir.display()
        );
        let sock = dir.join(format!("termd-{ns}.sock"));
        let guard = ParentDeathGuard::spawn(&dir, &sock);
        Self { dir, ns, guard }
    }

    fn target(&self) -> Target {
        Target::namespace_in(&self.dir, &self.ns)
    }
}

impl Drop for ScratchDaemon {
    fn drop(&mut self) {
        let target = self.target();
        let opts = ConnectOptions {
            request_timeout: Duration::from_secs(2),
            ..ConnectOptions::default()
        };
        let sock = self.dir.join(format!("termd-{}.sock", self.ns));
        let holder = holder_pid(&sock);
        if let Ok(c) = Termd::connect_with(&target, "s-cleanup", opts, Box::new(|| {})) {
            let _ = c.stop();
        }
        wait_for_the_holder_to_go(&sock, holder);
        let _ = fs::remove_dir_all(&self.dir);
        self.guard.disarm();
    }
}

/// The pid in a namespace's lock file: its holder's, while the namespace is held.
fn holder_pid(sock: &Path) -> Option<u32> {
    let text = fs::read_to_string(format!("{}.lock", sock.display())).ok()?;
    text.trim().parse().ok().filter(|pid| *pid > 1)
}

/// Whether a process with this pid exists: `kill -0` signals nothing.
fn process_exists(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Waits, up to 5 s, until a stopped namespace's socket has gone and its holder has too. The
/// holder writes its last log lines after it removes its socket, and its logger writes a log
/// that was removed under it anew, so a scratch directory removed while the holder is still
/// leaving can be left behind holding those lines. One was, on 2026-11-27 at a load average
/// of 19 (`/tmp/g3d-s-<pid>-resize-8`), when the stop also outlasted the 500 ms this once
/// waited for the socket alone.
fn wait_for_the_holder_to_go(sock: &Path, holder: Option<u32>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && (sock.exists() || holder.is_some_and(process_exists)) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The longest a stopped daemon's holder may take to exit before a test calls it stuck.
const HOLDER_EXIT_CAP: Duration = Duration::from_secs(60);

#[derive(Default)]
struct WakeSignal {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl WakeSignal {
    fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let sig = Arc::clone(self);
        Arc::new(move || {
            let mut g = sig.seq.lock().expect("wake lock");
            *g += 1;
            sig.cv.notify_all();
        })
    }

    fn current(&self) -> u64 {
        *self.seq.lock().expect("wake lock")
    }

    fn wait_since(&self, seen: &mut u64, timeout: Duration) {
        let g = self.seq.lock().expect("wake lock");
        if *g == *seen {
            let (ng, _) = self.cv.wait_timeout(g, timeout).expect("wake wait");
            *seen = *ng;
        } else {
            *seen = *g;
        }
    }
}

/// Polls `check` upon creation and after each wakeup (or 10 ms step) until `check` returns `true`
/// or `timeout` elapses.
fn wait_for(
    wake: &WakeSignal,
    seen: &mut u64,
    timeout: Duration,
    mut check: impl FnMut() -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return check();
        }
        let step = (deadline - now).min(Duration::from_millis(10));
        wake.wait_since(seen, step);
    }
}

/// How a [`wait_while_progressing`] ended.
#[derive(Debug, PartialEq)]
enum Progress {
    /// The check held.
    Done,
    /// Nothing moved for the stall window: parsing stopped.
    Stalled { after: Duration },
    /// Still moving at the hard cap (a flood that never ends).
    Capped,
}

/// The longest a flood test lets its session go without parsing a byte (or
/// its program exiting) before it calls the drain stalled. Speed is never
/// asserted: a loaded machine parses slowly, but it parses.
const STALL: Duration = Duration::from_secs(10);

/// A flood that is still moving after this long never ends (the key did not
/// stop it); the gate's process bound is 600 s.
const FLOOD_CAP: Duration = Duration::from_secs(300);

/// Like [`wait_for`], but bounded by progress rather than by wall time:
/// `step` pumps and returns whether the wait is done and a progress mark
/// (bytes parsed, exit seen, ...). It fails only when the mark stays put for
/// `stall`, or is still moving at `cap`.
fn wait_while_progressing<P: PartialEq>(
    wake: &WakeSignal,
    seen: &mut u64,
    stall: Duration,
    cap: Duration,
    mut step: impl FnMut() -> (bool, P),
) -> Progress {
    let start = Instant::now();
    let (done, mut mark) = step();
    if done {
        return Progress::Done;
    }
    let mut moved_at = Instant::now();
    loop {
        wake.wait_since(seen, Duration::from_millis(10));
        let (done, now_mark) = step();
        if done {
            return Progress::Done;
        }
        if now_mark != mark {
            mark = now_mark;
            moved_at = Instant::now();
        } else if moved_at.elapsed() >= stall {
            return Progress::Stalled {
                after: start.elapsed(),
            };
        }
        if start.elapsed() >= cap {
            return Progress::Capped;
        }
    }
}

fn base_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(
        "PATH".into(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into()),
    );
    env.insert("HOME".into(), "/tmp".into());
    env.insert("LANG".into(), "en_US.UTF-8".into());
    env
}

fn current_rss_kb() -> u64 {
    let pid = std::process::id().to_string();
    let Ok(out) = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output() else {
        return 0;
    };
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
}

fn screen_lines(session: &TerminalSession) -> Vec<String> {
    let s = session.screen();
    (0..s.rows)
        .map(|r| {
            let line: String = s
                .row(r)
                .iter()
                .map(|c| {
                    if c.width == 0 {
                        String::new()
                    } else if c.content == 0 {
                        " ".into()
                    } else {
                        s.content_str(c).into_owned()
                    }
                })
                .collect();
            line.trim_end().to_string()
        })
        .collect()
}

fn last_non_empty_line(session: &TerminalSession) -> String {
    screen_lines(session)
        .into_iter()
        .rev()
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

#[test]
fn flood_single_terminal_and_key_during_flood() {
    use std::fmt::Write as _;

    let scratch = ScratchDaemon::new("flood1");
    let seq_file = scratch.dir.join("seq_2m.txt");
    {
        let mut buf = String::with_capacity(15_000_000);
        for i in 1..=2_000_000u32 {
            let _ = writeln!(buf, "{i}");
        }
        fs::write(&seq_file, buf.as_bytes()).expect("write seq_2m.txt");
    }

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let rss_before = current_rss_kb();
    let t_start = Instant::now();
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "seq1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "exec cat \"$1\"".into(),
                "sh".into(),
                seq_file.to_string_lossy().into_owned(),
            ]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("seq1", 80, 24)
        })
        .expect("spawn seq1");

    let mut seen = wake.current();
    let mut pump_true_calls = 0u64;
    let settled = wait_while_progressing(&wake, &mut seen, STALL, FLOOD_CAP, || {
        if session.pump() {
            pump_true_calls += 1;
        }
        let parsed = session.stats().bytes_parsed;
        let exited = session.exit_status().is_some();
        let done = session.exit_status().and_then(|e| e.code) == Some(0)
            && last_non_empty_line(&session) == "2000000"
            && parsed >= 14_888_890;
        (done, (parsed, exited))
    });
    let elapsed = t_start.elapsed();
    let rss_after = current_rss_kb();
    let stats = session.stats();

    let mb = stats.bytes_parsed as f64 / (1024.0 * 1024.0);
    let mb_per_s = mb / elapsed.as_secs_f64();
    let pub_per_s = stats.publishes as f64 / elapsed.as_secs_f64();
    let rss_delta_kb = rss_after.saturating_sub(rss_before);

    println!(
        "[bench 1-term seq 1..2000000] bytes={} ({mb:.2} MiB) in {:.3}s => {mb_per_s:.1} MiB/s ({:.1} MB/s) | \
         publishes={} ({pub_per_s:.1} pub/s, window_swaps={pump_true_calls}) | RSS {rss_before} -> {rss_after} KiB (+{rss_delta_kb} KiB)",
        stats.bytes_parsed,
        elapsed.as_secs_f64(),
        (stats.bytes_parsed as f64 / 1_000_000.0) / elapsed.as_secs_f64(),
        stats.publishes,
    );

    assert_eq!(
        settled,
        Progress::Done,
        "seq 1 2000000 did not settle cleanly: exit={:?} last_line={:?} bytes={}",
        session.exit_status(),
        last_non_empty_line(&session),
        stats.bytes_parsed
    );
    // Each 16 ms coalescing window can publish at most once, plus a handful of immediate
    // lifecycle boundaries (`Repaint`, `Role`, `Exit`, `Closed`). Bounding total publishes
    // against elapsed windows + fixed boundaries holds at any CPU speed without dividing
    // fixed lifecycle publishes by a short wall-clock duration.
    let max_coalesced_publishes = (elapsed.as_secs_f64() / 0.016).ceil() as u64 + 8;
    assert!(
        stats.publishes <= max_coalesced_publishes,
        "publish rate was not coalesced: {} publishes in {:.3}s (max {max_coalesced_publishes}, {pub_per_s:.1} pub/s)",
        stats.publishes,
        elapsed.as_secs_f64()
    );
    assert!(
        rss_delta_kb < 96 * 1024,
        "RSS grew excessively during 1-terminal flood: +{rss_delta_kb} KiB"
    );
    drop(session);

    // Part B: key typed mid-flood (`yes`) reaches the program promptly and halts the flood.
    let key_rx_marker = scratch.dir.join("key-received");
    let script = "stty -icanon -echo min 1 time 0; \
                  yes 'FLOOD_ROW_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ' & fpid=$!; \
                  dd bs=1 count=1 >/dev/null 2>&1; \
                  printf k > \"$1\"; \
                  kill \"$fpid\" 2>/dev/null; wait \"$fpid\" 2>/dev/null; \
                  printf '\\r\\nKEY_HALTED_FLOOD_OK\\r\\n'";
    let mut yes_sess = hub
        .spawn(&SpawnOptions {
            id: "yes1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                key_rx_marker.to_string_lossy().into_owned(),
            ]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("yes1", 80, 24)
        })
        .expect("spawn yes1");

    // Wait purely on flood state (>= 1 MiB parsed and >= 2 coalesced publishes) rather than
    // a wall-clock sleep that accumulates tens of MiB of backlog under heavy suite load.
    let yes_start = Instant::now();
    let flood_ready = wait_while_progressing(&wake, &mut seen, STALL, FLOOD_CAP, || {
        yes_sess.pump();
        let st = yes_sess.stats();
        let done = st.bytes_parsed >= 1024 * 1024 && st.publishes >= 2;
        (done, (st.bytes_parsed, st.publishes))
    });
    let yes_elapsed = yes_start.elapsed();
    let yes_stats = yes_sess.stats();
    println!(
        "[bench 1-term yes bulk flood] bytes={} ({:.2} MiB) in {:.3}s => {:.1} MiB/s ({:.1} MB/s) | publishes={} ({:.1} pub/s)",
        yes_stats.bytes_parsed,
        yes_stats.bytes_parsed as f64 / (1024.0 * 1024.0),
        yes_elapsed.as_secs_f64(),
        (yes_stats.bytes_parsed as f64 / (1024.0 * 1024.0)) / yes_elapsed.as_secs_f64(),
        (yes_stats.bytes_parsed as f64 / 1_000_000.0) / yes_elapsed.as_secs_f64(),
        yes_stats.publishes,
        yes_stats.publishes as f64 / yes_elapsed.as_secs_f64(),
    );
    assert_eq!(
        flood_ready,
        Progress::Done,
        "yes flood did not reach 1 MiB before key injection"
    );

    let t_key = Instant::now();
    yes_sess.send_key(Key {
        code: "KeyQ".into(),
        key: "q".into(),
        text: "q".into(),
        action: Some(KeyAction::Press),
        ..Key::default()
    });

    // Step 1: verify `'q'` bypassed the infinite `yes` output flood and reached `dd`.
    let key_reached_pty = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        yes_sess.pump();
        key_rx_marker.exists()
    });
    let key_delivered_at = t_key.elapsed();
    assert!(
        key_reached_pty,
        "key sent during yes flood never reached PTY program"
    );

    // Step 2: verify `yes` halted cleanly, the buffered flood tail drained without loss,
    // and the final marker rendered on screen. Bounded by progress, not time: under load
    // the tail (megabytes of `yes`) drains slowly, and only a drain that stops parsing
    // for `STALL` fails.
    let saw_marker = wait_while_progressing(&wake, &mut seen, STALL, FLOOD_CAP, || {
        yes_sess.pump();
        let parsed = yes_sess.stats().bytes_parsed;
        let exited = yes_sess.exit_status().is_some();
        let done = yes_sess.exit_status().and_then(|e| e.code) == Some(0)
            && screen_lines(&yes_sess)
                .iter()
                .any(|l| l.contains("KEY_HALTED_FLOOD_OK"));
        (done, (parsed, exited))
    });
    let key_reaction = t_key.elapsed();
    println!(
        "[bench key-during-yes-flood] key -> PTY program received in {:.2} ms · buffered flood tail drained to screen in {:.2} ms (bytes_parsed={})",
        key_delivered_at.as_secs_f64() * 1000.0,
        key_reaction.as_secs_f64() * 1000.0,
        yes_sess.stats().bytes_parsed
    );
    assert_eq!(
        saw_marker,
        Progress::Done,
        "yes flood did not halt and drain KEY_HALTED_FLOOD_OK cleanly: exit={:?} bytes={}",
        yes_sess.exit_status(),
        yes_sess.stats().bytes_parsed
    );
    // No loss at the seam: every row above the marker is a whole flood row, but
    // the last one, which `kill` may have cut, is a prefix of one.
    const ROW: &str = "FLOOD_ROW_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let lines = screen_lines(&yes_sess);
    let at = lines
        .iter()
        .position(|l| l.contains("KEY_HALTED_FLOOD_OK"))
        .expect("the marker is on screen");
    let above: Vec<&String> = lines[..at].iter().filter(|l| !l.is_empty()).collect();
    // At least one whole row and the cut one, or there is nothing to compare.
    assert!(
        above.len() >= 2,
        "no flood rows above the marker to check: {lines:#?}"
    );
    let (last, whole) = above.split_last().expect("two rows or more");
    for l in whole {
        assert_eq!(
            l.as_str(),
            ROW,
            "a flood row was cut or spliced: {lines:#?}"
        );
    }
    assert!(
        ROW.starts_with(last.as_str()),
        "the cut row is not a prefix: {lines:#?}"
    );
}

#[test]
fn flood_fourteen_terminals_concurrently() {
    use std::fmt::Write as _;

    const N: usize = 14;
    let scratch = ScratchDaemon::new("flood14");
    let seq_file = scratch.dir.join("seq_300k.txt");
    {
        let mut buf = String::with_capacity(2_200_000);
        for i in 1..=300_000u32 {
            let _ = writeln!(buf, "{i}");
        }
        fs::write(&seq_file, buf.as_bytes()).expect("write seq_300k.txt");
    }

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let rss_before = current_rss_kb();
    let t_start = Instant::now();
    let mut sessions = Vec::with_capacity(N);
    for i in 0..N {
        let id = format!("f{i:02}");
        let sess = hub
            .spawn(&SpawnOptions {
                id: id.clone(),
                argv: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "exec cat \"$1\"".into(),
                    "sh".into(),
                    seq_file.to_string_lossy().into_owned(),
                ]),
                cols: 80,
                rows: 24,
                env_base: Some(base_env()),
                ..SpawnOptions::shell(&id, 80, 24)
            })
            .expect("spawn flooded terminal");
        sessions.push(sess);
    }

    let mut seen = wake.current();
    let all_done = wait_for(&wake, &mut seen, Duration::from_secs(120), || {
        for s in &mut sessions {
            s.pump();
        }
        sessions.iter().all(|s| {
            s.exit_status().and_then(|e| e.code) == Some(0) && last_non_empty_line(s) == "300000"
        })
    });
    assert!(
        all_done,
        "not all 14 flooded terminals settled cleanly to 300000"
    );

    let elapsed = t_start.elapsed();
    let rss_after = current_rss_kb();
    let rss_delta_kb = rss_after.saturating_sub(rss_before);

    let mut total_bytes = 0u64;
    let mut total_publishes = 0u64;
    for (i, s) in sessions.iter().enumerate() {
        let st = s.stats();
        total_bytes += st.bytes_parsed;
        total_publishes += st.publishes;
        let per_term_pub_s = st.publishes as f64 / elapsed.as_secs_f64();
        assert!(
            per_term_pub_s <= 120.0,
            "terminal {i} exceeded publish cap: {per_term_pub_s:.1} pub/s"
        );
    }

    let agg_mib_s = (total_bytes as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
    let agg_mb_s = (total_bytes as f64 / 1_000_000.0) / elapsed.as_secs_f64();
    let agg_pub_s = total_publishes as f64 / elapsed.as_secs_f64();
    println!(
        "[bench 14-term seq 1..300000] total_bytes={total_bytes} ({:.2} MiB) in {:.3}s => \
         {agg_mib_s:.1} MiB/s ({agg_mb_s:.1} MB/s) | total_publishes={total_publishes} \
         ({agg_pub_s:.1} agg pub/s, {:.1} pub/s/term) | RSS {rss_before} -> {rss_after} KiB (+{rss_delta_kb} KiB)",
        total_bytes as f64 / (1024.0 * 1024.0),
        elapsed.as_secs_f64(),
        agg_pub_s / (N as f64),
    );
    assert!(
        rss_delta_kb < 128 * 1024,
        "RSS grew excessively across 14 concurrent floods: +{rss_delta_kb} KiB"
    );
}

#[test]
fn typing_echo_latency_after_quiet_spell() {
    let scratch = ScratchDaemon::new("echo");
    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let ready_file = scratch.dir.join("echo-ready");
    let script = "stty raw -echo; printf 'READY:' && printf r > \"$1\"; exec cat";
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "echo1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                ready_file.to_string_lossy().into_owned(),
            ]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("echo1", 80, 24)
        })
        .expect("spawn echo1");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            ready_file.exists() && session.row_text(0).starts_with("READY:")
        }),
        "echo harness did not print READY:"
    );

    let mut samples_us = Vec::new();
    let mut expected_prefix = String::from("READY:");

    for ch in 'a'..='l' {
        // Quiet spell strictly exceeding the 16 ms coalescer interval.
        std::thread::sleep(Duration::from_millis(40));
        session.pump();
        seen = wake.current();

        expected_prefix.push(ch);
        let key_ev = Key {
            code: format!("Key{}", ch.to_ascii_uppercase()),
            key: ch.to_string(),
            text: ch.to_string(),
            action: Some(KeyAction::Press),
            ..Key::default()
        };

        let t0 = Instant::now();
        session.send_key(key_ev);

        let echoed = wait_for(&wake, &mut seen, Duration::from_secs(5), || {
            session.pump();
            let row0 = String::from_utf8(
                session.screen().row(0)[..expected_prefix.len()]
                    .iter()
                    .map(|c| {
                        if c.content == 0 {
                            b' '
                        } else {
                            c.content as u8
                        }
                    })
                    .collect(),
            )
            .unwrap_or_default();
            row0 == expected_prefix
        });
        assert!(echoed, "timed out waiting for echoed char '{ch}'");
        samples_us.push(t0.elapsed().as_micros() as u64);
    }

    samples_us.sort_unstable();
    let min_ms = samples_us[0] as f64 / 1000.0;
    let p50_ms = samples_us[samples_us.len() / 2] as f64 / 1000.0;
    let p95_ms = samples_us[(samples_us.len() * 95) / 100] as f64 / 1000.0;
    let max_ms = *samples_us.last().expect("non-empty") as f64 / 1000.0;
    let mean_ms = (samples_us.iter().sum::<u64>() as f64 / samples_us.len() as f64) / 1000.0;

    println!(
        "[bench quiet-spell echo latency (12 keys)] min={min_ms:.3} ms · p50={p50_ms:.3} ms · \
         mean={mean_ms:.3} ms · p95={p95_ms:.3} ms · max={max_ms:.3} ms (samples_us={samples_us:?})"
    );

    // Unloaded p50 is ~0.38 ms; allow up to 30 ms when 8 parallel tests + 6 `yes` processes contend.
    assert!(
        p50_ms < 30.0,
        "median echo latency {p50_ms:.3} ms exceeded threshold"
    );
}

#[test]
fn resize_while_output_streams() {
    let scratch = ScratchDaemon::new("resize");
    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let script = "i=1; while [ $i -le 80 ]; do \
                  printf 'RESIZE-STREAM-%03d-0123456789ABCDEF\\r\\n' \"$i\"; \
                  i=$((i + 1)); sleep 0.004; done; \
                  printf 'FINAL_AFTER_RESIZE_OK\\r\\n'";
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "rsz1".into(),
            argv: Some(vec!["/bin/sh".into(), "-c".into(), script.into()]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("rsz1", 80, 24)
        })
        .expect("spawn rsz1");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            session.stats().bytes_parsed >= 128
        }),
        "streaming output did not begin"
    );

    session.resize(100, 32).expect("resize to 100x32");
    let _ = wait_for(&wake, &mut seen, Duration::from_millis(60), || {
        session.pump();
        false
    });

    session.resize(64, 18).expect("resize to 64x18");

    let settled = wait_for(&wake, &mut seen, Duration::from_secs(20), || {
        session.pump();
        session.exit_status().is_some()
            && (session.screen().cols, session.screen().rows) == (64, 18)
            && screen_lines(&session)
                .iter()
                .any(|l| l.contains("FINAL_AFTER_RESIZE_OK"))
    });
    assert!(
        settled,
        "streaming resize did not settle to 64x18 with FINAL_AFTER_RESIZE_OK: size={:?} lines={:?}",
        (session.screen().cols, session.screen().rows),
        screen_lines(&session)
    );
}

#[test]
fn scrollback_view_out_and_back_to_live() {
    let scratch = ScratchDaemon::new("scroll");
    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let done_file = scratch.dir.join("scroll-done");
    let script =
        "i=1; while [ $i -le 50 ]; do printf 'HIST-ROW-%02d\\r\\n' \"$i\"; i=$((i + 1)); done; \
                  printf 'LIVE-PROMPT>' && printf d > \"$1\"; exec sleep 60";
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "scr1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                done_file.to_string_lossy().into_owned(),
            ]),
            cols: 60,
            rows: 10,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("scr1", 60, 10)
        })
        .expect("spawn scr1");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            done_file.exists()
                && screen_lines(&session)
                    .iter()
                    .any(|l| l.contains("LIVE-PROMPT>"))
                && session.screen().cursor.visible
                && session.scrollback().offset == 0
        }),
        "scrollback setup did not reach live prompt"
    );

    // Scroll 20 rows back into history.
    seen = wake.current();
    let reply = session.view(View::Delta(20)).expect("view delta 20");
    assert_eq!(reply.offset, 20);
    assert!(
        reply.max >= 40,
        "expected >= 40 scrollback rows, got {}",
        reply.max
    );

    let scrolled_back = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        session.pump();
        let txt = session.text(0, 0, 60, 9);
        session.scrollback().viewing
            && session.scrollback().offset == 20
            && !session.screen().cursor.visible
            && txt.contains("HIST-ROW-25")
            && !txt.contains("LIVE-PROMPT>")
    });
    assert!(
        scrolled_back,
        "did not settle into scrollback offset=20: scrollback={:?} cursor={:?} text={:?}",
        session.scrollback(),
        session.screen().cursor,
        session.text(0, 0, 60, 9)
    );

    // Return to live bottom.
    seen = wake.current();
    let live_reply = session.view(View::Live).expect("view live");
    assert_eq!(live_reply.offset, 0);

    let back_live = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        session.pump();
        !session.scrollback().viewing
            && session.scrollback().offset == 0
            && session.screen().cursor.visible
            && screen_lines(&session)
                .iter()
                .any(|l| l.contains("LIVE-PROMPT>"))
    });
    assert!(back_live, "did not return cleanly to live screen");
}

#[test]
fn surface_title_pwd_modes_bell_sync2026_selection_and_exit() {
    let scratch = ScratchDaemon::new("surface");
    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let sub_gate = scratch.dir.join("sub-ready");
    let setup_done = scratch.dir.join("setup-done");
    let start_2026 = scratch.dir.join("start-2026");
    let mid_2026 = scratch.dir.join("mid-2026");
    let phase1_done = scratch.dir.join("p1");
    let go_exit = scratch.dir.join("go-exit");

    // Wait for `sub_gate` first so transient events (`BEL`) cannot fire in the window between
    // `create` and `subscribe` when 8 tests + CPU load share the host. Inside `?2026h`..`?2026l`,
    // synchronize via builtin `IFS= read -r _` on stdin rather than forking `/bin/sleep` so heavy
    // scheduler contention cannot stall `/bin/sh` past `DEFAULT_SYNC_TIMEOUT`.
    let script = "\
        stty -echo; \
        while [ ! -f \"$1\" ]; do sleep 0.005; done; \
        printf '\\033]2;wall-craft-title\\007'; \
        printf '\\033]7;file://localhost/tmp/craft-cwd\\007'; \
        printf '\\033[?1049h\\033[H\\033[2J'; \
        printf '\\033[?1000h\\033[?1006h\\033[?2004h'; \
        printf '\\007\\007'; \
        printf 'ALPHA_0123\\r\\nBRAVO_4567\\r\\nCHARLIE_89\\r\\n'; \
        printf s > \"$2\"; \
        while [ ! -f \"$3\" ]; do sleep 0.01; done; \
        printf '\\033[?2026h\\033[5;1HTORN_MID_FRAME    '; \
        printf m > \"$4\"; \
        IFS= read -r _; \
        printf '\\033[5;1HATOMIC_2026_FRAME!\\033[?2026l'; \
        printf p > \"$5\"; \
        while [ ! -f \"$6\" ]; do sleep 0.01; done; \
        printf '\\033[?1049l'; \
        exit 42";

    let mut session = hub
        .spawn(&SpawnOptions {
            id: "surf1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                sub_gate.to_string_lossy().into_owned(),
                setup_done.to_string_lossy().into_owned(),
                start_2026.to_string_lossy().into_owned(),
                mid_2026.to_string_lossy().into_owned(),
                phase1_done.to_string_lossy().into_owned(),
                go_exit.to_string_lossy().into_owned(),
            ]),
            cols: 50,
            rows: 10,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("surf1", 50, 10)
        })
        .expect("spawn surf1");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            session.stats().publishes >= 1
        }),
        "initial subscribe repaint never arrived"
    );
    fs::write(&sub_gate, b"1").expect("open sub_gate");

    let mut total_bells = 0u64;
    let phase0_ok = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        session.pump();
        total_bells += session.take_bell();
        setup_done.exists()
            && session.title() == "wall-craft-title"
            && session.osc_title() == "wall-craft-title"
            && session.pwd().is_some_and(|p| p.contains("/tmp/craft-cwd"))
            && session.modes().alt_screen
            && session.modes().mouse == MouseTracking::Normal
            && session.modes().bracketed_paste
            && session.mouse_sgr()
            && total_bells >= 1
            && session.row_text(0) == "ALPHA_0123"
            && session.text(0, 0, 10, 1) == "ALPHA_0123\nBRAVO_4567"
            && session.block_text(6, 0, 10, 2) == "0123\n4567\nE_89"
    });
    assert!(
        phase0_ok,
        "surface metadata/selection did not converge: title={:?} pwd={:?} modes={:?} sgr={} bells={total_bells} row0={:?}",
        session.title(),
        session.pwd(),
        session.modes(),
        session.mouse_sgr(),
        session.row_text(0),
    );
    assert_eq!(
        session.take_bell(),
        0,
        "second take_bell with no new BEL must be 0"
    );

    // Rest > 16ms so the upcoming ?2026h frame arrives after a genuine quiet spell.
    std::thread::sleep(Duration::from_millis(35));
    session.pump();
    let bytes_before_2026 = session.stats().bytes_parsed;
    fs::write(&start_2026, b"1").expect("trigger ?2026h frame");

    let mut ever_saw_torn = false;
    let mid_fed = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        if session.pump()
            && screen_lines(&session)
                .iter()
                .any(|l| l.contains("TORN_MID_FRAME"))
        {
            ever_saw_torn = true;
        }
        mid_2026.exists() && session.stats().bytes_parsed >= bytes_before_2026 + 24
    });
    assert!(mid_fed, "?2026h mid-frame bytes were never fed into Vt");

    // Hold > 16ms coalescing interval while ?2026h remains open and verify no publish leaked.
    std::thread::sleep(Duration::from_millis(25));
    if session.pump()
        && screen_lines(&session)
            .iter()
            .any(|l| l.contains("TORN_MID_FRAME"))
    {
        ever_saw_torn = true;
    }
    assert!(
        !ever_saw_torn,
        "DEC ?2026h mid-frame text TORN_MID_FRAME leaked before ?2026l!"
    );

    // Unblock the shell builtin `read` so it emits `ATOMIC_2026_FRAME!\033[?2026l` immediately.
    session.send_input(b"\n".to_vec());
    let sync_ok = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        if session.pump()
            && screen_lines(&session)
                .iter()
                .any(|l| l.contains("TORN_MID_FRAME"))
        {
            ever_saw_torn = true;
        }
        phase1_done.exists()
            && screen_lines(&session)
                .iter()
                .any(|l| l.contains("ATOMIC_2026_FRAME!"))
    });
    assert!(sync_ok, "ATOMIC_2026_FRAME! never published");
    assert!(
        !ever_saw_torn,
        "DEC ?2026h mid-frame text TORN_MID_FRAME leaked before ?2026l!"
    );

    // Let the process exit with code 42.
    fs::write(&go_exit, b"1").expect("write go_exit");
    let exited_ok = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        session.pump();
        session.exit_status().and_then(|e| e.code) == Some(42) && session.is_ended()
    });
    assert!(
        exited_ok,
        "process did not report exit code 42: {:?}",
        session.exit_status()
    );
}

#[test]
fn daemon_restart_preserves_session_screens_and_stop_reports_gone() {
    let scratch = ScratchDaemon::new("restart");
    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let r1 = scratch.dir.join("r1");
    let r2 = scratch.dir.join("r2");

    let mut s1 = hub
        .spawn(&SpawnOptions {
            id: "keep1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty raw -echo; printf '\\033]2;SurvivorOne\\007ALIVE_BANNER_ONE\\r\\n' && printf 1 > \"$1\"; exec cat".into(),
                "sh".into(),
                r1.to_string_lossy().into_owned(),
            ]),
            cols: 60,
            rows: 12,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("keep1", 60, 12)
        })
        .expect("spawn keep1");

    let mut s2 = hub
        .spawn(&SpawnOptions {
            id: "keep2".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033]2;SurvivorTwo\\007ALIVE_BANNER_TWO\\r\\n' && printf 2 > \"$1\"; exec sleep 60".into(),
                "sh".into(),
                r2.to_string_lossy().into_owned(),
            ]),
            cols: 60,
            rows: 12,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("keep2", 60, 12)
        })
        .expect("spawn keep2");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            s1.pump();
            s2.pump();
            r1.exists()
                && r2.exists()
                && screen_lines(&s1)
                    .iter()
                    .any(|l| l.contains("ALIVE_BANNER_ONE"))
                && screen_lines(&s2)
                    .iter()
                    .any(|l| l.contains("ALIVE_BANNER_TWO"))
                && s1.title() == "SurvivorOne"
                && s2.title() == "SurvivorTwo"
        }),
        "initial screens/titles did not converge before upgrade"
    );

    let upgrade_reply = hub
        .client()
        .upgrade(None, false)
        .expect("request daemon upgrade/restart");
    println!("[daemon restart] upgrade reply: {upgrade_reply}");

    let mut saw_reconnected = false;
    let survived = wait_for(&wake, &mut seen, Duration::from_secs(15), || {
        for ev in hub.poll_daemon_events() {
            if let DaemonEvent::Reconnected { restart, .. } = ev {
                assert!(restart, "expected planned restart=true on upgrade");
                saw_reconnected = true;
            }
        }
        s1.pump();
        s2.pump();
        saw_reconnected
            && matches!(
                hub.daemon_state(),
                DaemonState::Connected {
                    restarted: true,
                    ..
                }
            )
            && screen_lines(&s1)
                .iter()
                .any(|l| l.contains("ALIVE_BANNER_ONE"))
            && screen_lines(&s2)
                .iter()
                .any(|l| l.contains("ALIVE_BANNER_TWO"))
            && s1.title() == "SurvivorOne"
            && s2.title() == "SurvivorTwo"
    });
    assert!(
        survived,
        "screens/titles did not survive upgrade cleanly: reconnected={saw_reconnected} s1={:?} s2={:?}",
        screen_lines(&s1),
        screen_lines(&s2)
    );

    // Verify input/output works immediately on the re-subscribed handle after restart.
    s1.paste("AFTER_RESTART_ECHO\r\n")
        .expect("paste post-restart");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            s1.pump();
            screen_lines(&s1)
                .iter()
                .any(|l| l.contains("AFTER_RESTART_ECHO"))
        }),
        "post-restart input did not echo onto s1 screen"
    );

    // Stop the daemon and confirm `DaemonEvent::Gone` + `DaemonState::Gone`.
    hub.stop().expect("stop scratch daemon");
    let mut saw_gone = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            for ev in hub.poll_daemon_events() {
                if matches!(ev, DaemonEvent::Gone { .. }) {
                    saw_gone = true;
                }
            }
            saw_gone && matches!(hub.daemon_state(), DaemonState::Gone { .. })
        }),
        "hub did not report DaemonEvent::Gone after stop"
    );
}

#[test]
fn sessions_wall_seam_end_to_end() {
    use term_session::{News, Sessions};
    use wall_core::input::Mods;
    use wall_core::keymap::{OptionAsAlt as WallOptAlt, TerminalKey, TerminalKeyAction};
    use wall_core::mouse::MouseAction as WallMouseAction;
    use wall_core::pointer::{ProgramMouseButton, TerminalMouseEvent};

    let scratch = ScratchDaemon::new("seam");
    let wake = Arc::new(WakeSignal::default());
    let mut sessions =
        Sessions::open_target(&scratch.target(), wake.waker()).expect("open Sessions");
    assert_eq!(sessions.list().expect("list empty"), Vec::<String>::new());

    let ready = scratch.dir.join("seam-ready");
    let script = "\
        stty raw -echo; \
        i=1; while [ $i -le 30 ]; do printf 'SEAM-HIST-%02d\\r\\n' \"$i\"; i=$((i + 1)); done; \
        printf '\\033]2;seam-shell\\007\\033[?2004hLIVE-BOTTOM>'; \
        printf r > \"$1\"; \
        exec cat";
    let (id, cols, rows) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                ready.to_string_lossy().into_owned(),
            ]),
            60,
            10,
        )
        .expect("spawn t1");
    assert_eq!(id, "t1");
    assert_eq!((cols, rows), (60, 10));
    assert_eq!(sessions.ids().collect::<Vec<_>>(), vec!["t1"]);

    let mut seen = wake.current();
    let mut saw_title = false;
    let mut saw_modes = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let (_changed, news) = sessions.pump();
            for n in news {
                if let News::State { id: tid, state } = n {
                    if tid == "t1" {
                        if state.title == "seam-shell" {
                            saw_title = true;
                        }
                        if state.modes.bracketed_paste {
                            saw_modes = true;
                        }
                    }
                }
            }
            ready.exists()
                && saw_title
                && saw_modes
                && sessions
                    .text("t1", 0, 0, 60, 9)
                    .unwrap_or_default()
                    .contains("LIVE-BOTTOM>")
        }),
        "Sessions::pump did not converge on initial title/modes/text"
    );

    // Verify `screen(id)` returns a stable `&Screen` reference held across a simulated frame.
    {
        let frame_screen = sessions.screen("t1").expect("screen for t1");
        assert_eq!((frame_screen.cols, frame_screen.rows), (60, 10));
        assert!(frame_screen.cursor.visible);
    }

    // Primary-screen `scroll` (-10 = 10 lines up into history) moves termd's view & hides cursor.
    seen = wake.current();
    sessions.scroll("t1", -10, 0.0, 0.0);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            !sessions.screen("t1").expect("screen").cursor.visible
                && sessions
                    .text("t1", 0, 0, 60, 9)
                    .expect("text")
                    .contains("SEAM-HIST-15")
        }),
        "primary-screen scroll(-10) did not enter scrollback view"
    );

    // Scroll back down (+10) to live bottom (wait for both the live repaint and `ViewReply`).
    seen = wake.current();
    sessions.scroll("t1", 10, 0.0, 0.0);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            sessions.screen("t1").expect("screen").cursor.visible
                && sessions
                    .session("t1")
                    .is_some_and(|s| s.scrollback().at_bottom)
                && sessions
                    .text("t1", 0, 0, 60, 9)
                    .expect("text")
                    .contains("LIVE-BOTTOM>")
        }),
        "primary-screen scroll(+10) did not return to live bottom"
    );

    // Send `key` (&TerminalKey) and `paste` (bracketed because ?2004h is active); FIFO ordering
    // in `term-session`'s async IO worker guarantees `'z'` always lands before `"hello"`.
    sessions.key(
        "t1",
        &TerminalKey {
            code: "KeyZ".into(),
            key: "z".into(),
            mods: Vec::new(),
            text: "z".into(),
            action: TerminalKeyAction::Press,
            option_as_alt: WallOptAlt::Auto,
        },
    );
    sessions.paste("t1", "hello");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            let txt = sessions.text("t1", 0, 0, 60, 9).expect("text");
            txt.contains("LIVE-BOTTOM>zhello")
        }),
        "key + paste did not echo in FIFO order onto t1"
    );

    // Resize -> `News::State` carrying authoritative `(72, 14)`.
    seen = wake.current();
    sessions.resize("t1", 72, 14);
    let mut saw_resized = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let (_, news) = sessions.pump();
            if news.iter().any(|n| {
                matches!(n, News::State { id, state } if id == "t1" && state.cols == 72 && state.rows == 14)
            }) {
                saw_resized = true;
            }
            saw_resized && sessions.screen("t1").map(|s| (s.cols, s.rows)) == Some((72, 14))
        }),
        "Sessions::pump did not emit News::State(72, 14)"
    );

    // Check what `Sessions` + `termd` do when a second `Sessions` adopts with `Role::Own`:
    // `termd` grants `Role::Own` to the second connection and demotes the first to `Role::Attach`.
    {
        let mut second =
            Sessions::open_target(&scratch.target(), wake.waker()).expect("open second Sessions");
        let second_dims = second.adopt("t1").expect("second adopt t1");
        assert_eq!(second_dims, (72, 14));
        assert!(
            wait_for(&wake, &mut seen, Duration::from_secs(5), || {
                let _ = sessions.pump();
                let _ = second.pump();
                sessions.session("t1").map(|s| s.role()) == Some(Role::Attach)
                    && second.session("t1").map(|s| s.role()) == Some(Role::Own)
            }),
            "second Role::Own adopt must demote first session to Role::Attach"
        );
    }

    // Exercise `mouse` and `repaint`, then `kill` -> `News::Ended`.
    sessions.mouse(
        "t1",
        &TerminalMouseEvent {
            action: WallMouseAction::Move,
            button: ProgramMouseButton::None,
            col: 2.0,
            row: 1.0,
            mods: Mods::default(),
        },
    );
    sessions.repaint("t1");
    seen = wake.current();
    sessions.kill("t1");
    let mut saw_ended = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let (_, news) = sessions.pump();
            if news.contains(&News::Ended { id: "t1".into() }) {
                saw_ended = true;
            }
            saw_ended && sessions.screen("t1").is_none()
        }),
        "Sessions::pump did not emit News::Ended after kill"
    );
}

#[test]
fn primary_grow_resize_pulls_scrollback_coalesced_and_burst_settles() {
    use term_session::{News, Sessions};

    let scratch = ScratchDaemon::new("grow");
    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    // 1. Finding T2 repro (`out/wall-port/vt-diff-2026-11-26.md`):
    //    30 numbered lines on 80x24 under `sleep 60` (pushing lines 1..=7 into scrollback),
    //    followed by a 14-step drag resize to 132x40.
    let done_grow = scratch.dir.join("grow-done");
    let script = "i=1; while [ $i -le 30 ]; do printf '%d\\r\\n' \"$i\"; i=$((i + 1)); done; \
                  printf d > \"$1\"; exec sleep 60";
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "grow1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                done_grow.to_string_lossy().into_owned(),
            ]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("grow1", 80, 24)
        })
        .expect("spawn grow1");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            done_grow.exists() && session.row_text(22) == "30"
        }),
        "grow1 did not finish printing 1..30 at 80x24: {:?}",
        screen_lines(&session)
    );
    assert_eq!(
        session.row_text(0),
        "8",
        "lines 1..=7 should be in scrollback at 80x24"
    );
    assert_eq!(session.stats().repaints_sent, 0);

    // Drag across 14 resize steps from 80x24 to 132x40 (4 cols / ~1 row per step, 2 ms apart).
    for step in 1..=14u16 {
        let cols = 80 + (52 * step) / 14;
        let rows = 24 + (16 * step) / 14;
        session.send_resize(cols, rows);
        if step < 14 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            let lines = screen_lines(&session);
            (session.screen().cols, session.screen().rows) == (132, 40)
                && lines.first().map(String::as_str) == Some("1")
                && lines.get(29).map(String::as_str) == Some("30")
        }),
        "grow1 at 132x40 does not show scrollback history lines 1..=7 pulled back onto the screen: rows={:?} stats={:?}",
        screen_lines(&session),
        session.stats()
    );

    // Compare every row of `session` against `TermdHandle::capture(Plain, unwrap: false)`.
    let cap = hub
        .client()
        .capture(&Capture {
            id: "grow1".into(),
            format: Some(CaptureFormat::Plain),
            history_rows: None,
            unwrap: Some(false),
        })
        .expect("capture grow1 at 132x40");
    let cap_lines: Vec<&str> = cap.text.split('\n').collect();
    let vt_lines = screen_lines(&session);
    for (r, vt_row) in vt_lines.iter().enumerate() {
        let daemon_row = cap_lines.get(r).copied().unwrap_or("").trim_end();
        assert_eq!(
            vt_row, daemon_row,
            "row {r} mismatch vs TermdHandle::capture at 132x40"
        );
    }

    // The rows above are back on the screen, and that is the claim. Who brought them is by
    // the daemon's protocol. A 1.6 daemon (PROTOCOL.md `resize`: a primary-screen resize that
    // grows while the terminal holds scrollback sends each raw subscriber a live `REPAINT`
    // right after `size`) pulls them itself, and the session asks for nothing: not even after
    // the drag's last steps, whose `size` comes alone because no scrollback was left to pull.
    // A 1.5 daemon sends `size` alone, and the session asks ONCE for the whole 14-step drag,
    // after it settles. (`grow_repaint.rs` holds both against a mock; this is whichever the
    // daemon under test speaks.) Let the settle time run out, then count, and see the screen
    // is still right.
    std::thread::sleep(term_session::DEFAULT_GROW_REPAINT_SETTLE * 4);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(5), || {
            session.pump();
            let lines = screen_lines(&session);
            (session.screen().cols, session.screen().rows) == (132, 40)
                && lines.first().map(String::as_str) == Some("1")
                && lines.get(29).map(String::as_str) == Some("30")
        }),
        "grow1 lost its pulled-back rows once the drag settled: rows={:?}",
        screen_lines(&session)
    );
    let grow_stats = session.stats();
    let proto = hub.welcome().proto;
    let want_repaints = u64::from(proto < [1, 6]);
    println!(
        "[bench T2 14-step primary grow 80x24->132x40] protocol {}.{} · resizes_sent={} (of 14) · repaints_sent={} (want {want_repaints})",
        proto[0], proto[1], grow_stats.resizes_sent, grow_stats.repaints_sent
    );
    assert_eq!(
        grow_stats.repaints_sent, want_repaints,
        "a 14-step primary grow asks a protocol {}.{} termd for {want_repaints} repaint(s)",
        proto[0], proto[1]
    );
    let asked_for_the_grow = grow_stats.repaints_sent;

    // 2. Shrinking on primary screen (132x40 -> 60x20) must NOT ask for a repaint and must still match capture.
    session.send_resize(60, 20);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            (session.screen().cols, session.screen().rows) == (60, 20)
        }),
        "grow1 did not shrink to 60x20"
    );
    // Wait past `DEFAULT_GROW_REPAINT_SETTLE` (35ms) to prove no repaint fires on shrink.
    std::thread::sleep(Duration::from_millis(60));
    session.pump();
    assert_eq!(
        session.stats().repaints_sent,
        asked_for_the_grow,
        "primary-screen shrink must not request a repaint"
    );
    let cap_shrunk = hub
        .client()
        .capture(&Capture {
            id: "grow1".into(),
            format: Some(CaptureFormat::Plain),
            history_rows: None,
            unwrap: Some(false),
        })
        .expect("capture grow1 at 60x20");
    let shrunk_daemon: Vec<&str> = cap_shrunk.text.split('\n').collect();
    for (r, vt_row) in screen_lines(&session).iter().enumerate() {
        let daemon_row = shrunk_daemon.get(r).copied().unwrap_or("").trim_end();
        assert_eq!(vt_row, daemon_row, "row {r} mismatch after shrink to 60x20");
    }

    // 3. Alternate screen (`?1049h`) 14-step grow must NEVER ask termd for a repaint.
    let alt_ready = scratch.dir.join("alt-ready");
    let mut alt_sess = hub
        .spawn(&SpawnOptions {
            id: "alt1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033[?1049hALT_VIEW'; printf a > \"$1\"; exec sleep 60".into(),
                "sh".into(),
                alt_ready.to_string_lossy().into_owned(),
            ]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("alt1", 80, 24)
        })
        .expect("spawn alt1");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            alt_sess.pump();
            alt_ready.exists() && alt_sess.modes().alt_screen
        }),
        "alt1 did not enter ?1049h"
    );
    for step in 1..=14u16 {
        alt_sess.send_resize(80 + step * 3, 24 + step);
    }
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            alt_sess.pump();
            (alt_sess.screen().cols, alt_sess.screen().rows) == (122, 38)
        }),
        "alt1 did not settle at 122x38"
    );
    std::thread::sleep(Duration::from_millis(60));
    alt_sess.pump();
    assert_eq!(
        alt_sess.stats().repaints_sent,
        0,
        "alternate-screen grow must not request a repaint from termd"
    );

    // 4. End-to-end `Sessions::resize` 14-step burst (`effect -> News::Resized`) settle timing &
    //    outbound coalescing check on an already-running terminal.
    let burst_ready = scratch.dir.join("burst-ready");
    let mut sessions =
        Sessions::open_target(&scratch.target(), wake.waker()).expect("open Sessions for burst");
    let (bid, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf b > \"$1\"; exec sleep 60".into(),
                "sh".into(),
                burst_ready.to_string_lossy().into_owned(),
            ]),
            80,
            24,
        )
        .expect("spawn burst terminal");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            burst_ready.exists()
                && sessions
                    .session(&bid)
                    .is_some_and(|s| s.stats().publishes >= 1)
        }),
        "burst terminal initial publish did not arrive"
    );
    std::thread::sleep(Duration::from_millis(20));
    let _ = sessions.pump();

    seen = wake.current();
    let t_burst = Instant::now();
    for step in 1..=14u16 {
        let cols = 80 + (52 * step) / 14;
        let rows = 24 + (16 * step) / 14;
        sessions.resize(&bid, cols, rows);
    }
    let mut resized_events = Vec::new();
    let burst_settled = wait_for(&wake, &mut seen, Duration::from_secs(10), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::State { id, state } = n {
                if id == bid {
                    let dims = (state.cols, state.rows);
                    if resized_events.last().copied() != Some(dims) {
                        resized_events.push(dims);
                    }
                }
            }
        }
        resized_events.last().copied() == Some((132, 40))
    });
    let settle_ms = t_burst.elapsed().as_secs_f64() * 1000.0;
    let burst_stats = sessions.session(&bid).expect("burst session").stats();
    println!(
        "[bench 14-step resize burst (effect -> News::Resized)] settle={settle_ms:.2} ms · \
         outbound resizes_sent={} (of 14) · News::Resized events={} ({resized_events:?})",
        burst_stats.resizes_sent,
        resized_events.len()
    );
    assert!(burst_settled, "14-step burst did not settle to (132, 40)");
    assert!(
        burst_stats.resizes_sent < 14,
        "outbound resize burst should coalesce queued intermediate sizes (sent {} of 14)",
        burst_stats.resizes_sent
    );
}

#[test]
fn part1_scroll_state_pipelined_bell_and_osc8_links() {
    use term_session::Sessions;

    let scratch = ScratchDaemon::new("part1");
    let wake = Arc::new(WakeSignal::default());
    let mut sessions =
        Sessions::open_target(&scratch.target(), wake.waker()).expect("open Sessions");

    // 1. Scroll state (`offset`, `max` / `history_len()`, `at_bottom`) + `scroll_to_live` +
    //    `scroll(id, 0, ..)` zero-delta jump (`wall.agent.jump live`).
    let sb_ready = scratch.dir.join("sb-ready");
    let sb_script = "\
        i=1; while [ $i -le 35 ]; do printf 'HIST-%02d\\r\\n' \"$i\"; i=$((i + 1)); done; \
        printf 'LIVE-PROMPT>'; \
        printf r > \"$1\"; \
        exec sleep 60";
    let (t1, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                sb_script.into(),
                "sh".into(),
                sb_ready.to_string_lossy().into_owned(),
            ]),
            60,
            10,
        )
        .expect("spawn t1");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            let Some(sb) = sessions.scrollback(&t1) else {
                return false;
            };
            // `status_follow(Some(500))` populates `max` (`scrollback_rows`) even before any scroll!
            sb_ready.exists()
                && sb.offset == 0
                && sb.at_bottom
                && sb.is_at_bottom()
                && !sb.viewing
                && sb.history_len() >= 25
                && sessions
                    .text(&t1, 0, 0, 60, 9)
                    .unwrap_or_default()
                    .contains("LIVE-PROMPT>")
        }),
        "initial scrollback state did not report at_bottom=true and history_len >= 25: {:?}",
        sessions.scrollback(&t1)
    );

    // Scroll up 12 lines into history.
    seen = wake.current();
    sessions.scroll(&t1, -12, 0.0, 0.0);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            let Some(sb) = sessions.scrollback(&t1) else {
                return false;
            };
            sb.offset == 12
                && !sb.at_bottom
                && sb.viewing
                && sb.history_len() >= 25
                && !sessions.screen(&t1).expect("screen").cursor.visible
        }),
        "scroll(-12) did not update scrollback state to offset=12, at_bottom=false: {:?}",
        sessions.scrollback(&t1)
    );

    // Jump directly back to live via `Sessions::scroll_to_live`.
    seen = wake.current();
    sessions.scroll_to_live(&t1);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            let Some(sb) = sessions.scrollback(&t1) else {
                return false;
            };
            sb.offset == 0
                && sb.at_bottom
                && !sb.viewing
                && sessions.screen(&t1).expect("screen").cursor.visible
                && sessions
                    .text(&t1, 0, 0, 60, 9)
                    .unwrap_or_default()
                    .contains("LIVE-PROMPT>")
        }),
        "scroll_to_live did not return t1 to offset=0, at_bottom=true: {:?}",
        sessions.scrollback(&t1)
    );

    // Scroll back 8 lines, then exercise `wall.agent.jump live`'s zero-delta `scroll(id, 0, ..)`.
    seen = wake.current();
    sessions.scroll(&t1, -8, 0.0, 0.0);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            sessions
                .scrollback(&t1)
                .is_some_and(|sb| sb.offset == 8 && !sb.at_bottom)
        }),
        "scroll(-8) did not move to offset=8"
    );
    seen = wake.current();
    sessions.scroll(&t1, 0, 0.0, 0.0);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            sessions
                .scrollback(&t1)
                .is_some_and(|sb| sb.offset == 0 && sb.at_bottom && !sb.viewing)
        }),
        "zero-delta scroll(0) did not jump t1 back to live: {:?}",
        sessions.scrollback(&t1)
    );

    // 2. Counted, drainable bell (`bell_count`, `unread_bells`, `take_bell`, `take_bells`) +
    //    pipelined `create_and_subscribe` startup bell test.
    let bell_ready = scratch.dir.join("bell-ready");
    let bell_script = "\
        printf r > \"$1\"; \
        while IFS= read -r line; do printf '\\007RING:%s\\r\\n' \"$line\"; done";
    let (t2, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                bell_script.into(),
                "sh".into(),
                bell_ready.to_string_lossy().into_owned(),
            ]),
            60,
            10,
        )
        .expect("spawn t2");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            bell_ready.exists()
        }),
        "bell loop terminal t2 did not start"
    );

    for step in 1..=3 {
        sessions.paste(&t2, &format!("b{step}\n"));
        assert!(
            wait_for(&wake, &mut seen, Duration::from_secs(10), || {
                let _ = sessions.pump();
                sessions.bell_count(&t2) >= step
            }),
            "bell #{step} did not arrive on t2"
        );
    }
    assert_eq!(sessions.bell_count(&t2), 3);
    assert_eq!(sessions.unread_bells(&t2), 3);
    assert_eq!(sessions.take_bells(), vec![(t2.clone(), 3)]);
    assert_eq!(sessions.unread_bells(&t2), 0);
    assert_eq!(sessions.take_bell(&t2), 0);
    assert_eq!(
        sessions.bell_count(&t2),
        3,
        "cumulative bell_count stays monotonic after drain"
    );

    // Immediate startup bell (no sleep gate before `printf '\007'`), exercising `create_and_subscribe`.
    let mut caught_startup_bells = 0usize;
    let mut startup_ids = Vec::new();
    for i in 0..8 {
        let marker = scratch.dir.join(format!("imm-{i}"));
        let (bid, _, _) = sessions
            .spawn(
                Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '\\007IMM_BELL'; printf x > \"$1\"; exec sleep 60".into(),
                    "sh".into(),
                    marker.to_string_lossy().into_owned(),
                ]),
                40,
                6,
            )
            .expect("spawn immediate bell terminal");
        assert!(
            wait_for(&wake, &mut seen, Duration::from_secs(10), || {
                let _ = sessions.pump();
                marker.exists()
                    && sessions
                        .text(&bid, 0, 0, 40, 5)
                        .unwrap_or_default()
                        .contains("IMM_BELL")
            }),
            "immediate bell terminal {bid} did not render IMM_BELL"
        );
        // Give any trailing Event::Bell frame a brief moment to land if emitted.
        let _ = wait_for(&wake, &mut seen, Duration::from_millis(50), || {
            let _ = sessions.pump();
            sessions.unread_bells(&bid) >= 1
        });
        if sessions.take_bell(&bid) >= 1 {
            caught_startup_bells += 1;
        }
        startup_ids.push(bid);
    }
    println!(
        "[pipelined create_and_subscribe startup bell] caught {caught_startup_bells}/{} un-gated t=0 bells",
        startup_ids.len()
    );
    for bid in startup_ids {
        sessions.kill(&bid);
    }

    // 3. `OSC 8` hyperlinks (`Sessions::link_at`, wide-character tail resolution, and `REPAINT`).
    let link_ready = scratch.dir.join("link-ready");
    let link_script = "\
        printf '\\033[H\\033[2J'; \
        printf '\\033]8;;https://glyph3d.dev/docs\\033\\\\DOCS\\033]8;;\\033\\\\ plain '; \
        printf '\\033]8;id=repo;https://github.com/example/glyph3d\\007漢字\\033]8;;\\007!'; \
        printf k > \"$1\"; \
        exec sleep 60";
    let (t3, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                link_script.into(),
                "sh".into(),
                link_ready.to_string_lossy().into_owned(),
            ]),
            60,
            8,
        )
        .expect("spawn t3");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            link_ready.exists()
                && sessions
                    .row_text(&t3, 0)
                    .unwrap_or_default()
                    .contains("DOCS plain 漢字!")
        }),
        "t3 did not render OSC 8 row: {:?}",
        sessions.row_text(&t3, 0)
    );

    // Columns 0..=3: "DOCS" -> https://glyph3d.dev/docs
    for c in 0..=3 {
        assert_eq!(
            sessions.link_at(&t3, c, 0).as_deref(),
            Some("https://glyph3d.dev/docs"),
            "col {c} should carry first OSC 8 URI"
        );
    }
    // Columns 4..=10: " plain " -> None
    for c in 4..=10 {
        assert_eq!(
            sessions.link_at(&t3, c, 0),
            None,
            "col {c} must be unlinked"
        );
    }
    // Columns 11..=14: "漢字" (two wide CJK chars, 2 cells each; both head and tail cells resolve)
    for c in 11..=14 {
        assert_eq!(
            sessions.link_at(&t3, c, 0).as_deref(),
            Some("https://github.com/example/glyph3d"),
            "wide CJK cell col {c} should resolve second OSC 8 URI"
        );
    }
    // Column 15 ("!") and out-of-bounds -> None
    assert_eq!(sessions.link_at(&t3, 15, 0), None);
    assert_eq!(sessions.link_at(&t3, 999, 999), None);
    assert_eq!(sessions.link_at("nonexistent", 0, 0), None);

    // Re-adopt `t3` on a fresh `Sessions` (fed solely by `g3d-termd`'s `REPAINT`, `Extras::ALL`)
    // and verify `OSC 8` links survive `REPAINT` as well!
    let mut reader2 =
        Sessions::open_target(&scratch.target(), wake.waker()).expect("open second Sessions");
    reader2.adopt(&t3).expect("re-adopt t3");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = reader2.pump();
            reader2.link_at(&t3, 0, 0).as_deref() == Some("https://glyph3d.dev/docs")
                && reader2.link_at(&t3, 12, 0).as_deref()
                    == Some("https://github.com/example/glyph3d")
        }),
        "OSC 8 hyperlinks should survive g3d-termd REPAINT on re-adopt"
    );
}

#[test]
fn part2_extra_namespaces_lossy_flow_detach_on_kill_and_isolation() {
    use term_session::{wall_id_for_extra, News, Sessions};

    // Pure scratch daemons ONLY:
    // - `primary`: scratch namespace `probe`
    // - `extra_probe2`: scratch namespace `probe2` in the same scratch dir
    // - `extra_agents`: separate scratch `G3D_TERMD_DIR` playing the role of `"agents"`
    let primary = ScratchDaemon::new("ns-prim");
    let probe2_target = Target::namespace_in(&primary.dir, "probe2");
    let scratch_agents = ScratchDaemon::new("ns-ag");

    assert_eq!(wall_id_for_extra("agents", "agent-planner"), "gx-planner");
    assert_eq!(wall_id_for_extra("probe2", "worker1"), "probe2/worker1");

    let wake = Arc::new(WakeSignal::default());

    // Pre-populate `probe2` (`worker1` + `t1` colliding name) and `scratch_agents` (`agent-planner`),
    // while also testing a third extra namespace `probe_late` that is NOT running yet at open time!
    let probe2_hub = SessionHub::open_with(&probe2_target, HubOptions::default(), wake.waker())
        .expect("start scratch probe2 daemon");
    let agents_hub = SessionHub::open_with(
        &scratch_agents.target(),
        HubOptions::default(),
        wake.waker(),
    )
    .expect("start scratch agents daemon");
    let late_target = Target::namespace_in(&primary.dir, "probe_late");

    let p2_ready = primary.dir.join("p2-ready");
    let _p2_sess = probe2_hub
        .spawn(&SpawnOptions {
            id: "worker1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty raw -echo; printf 'PROBE2_WORKER>'; printf r > \"$1\"; exec cat".into(),
                "sh".into(),
                p2_ready.to_string_lossy().into_owned(),
            ]),
            cols: 64,
            rows: 12,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("worker1", 64, 12)
        })
        .expect("spawn probe2/worker1");
    drop(_p2_sess); // release initial owner so Sessions takes Role::Own cleanly

    let ag_ready = scratch_agents.dir.join("ag-ready");
    let _ag_sess = agents_hub
        .spawn(&SpawnOptions {
            id: "agent-planner".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty raw -echo; printf 'AGENT_PLANNER>'; printf r > \"$1\"; exec cat".into(),
                "sh".into(),
                ag_ready.to_string_lossy().into_owned(),
            ]),
            cols: 70,
            rows: 16,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("agent-planner", 70, 16)
        })
        .expect("spawn agent-planner");
    drop(_ag_sess);

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            p2_ready.exists() && ag_ready.exists()
        }),
        "scratch extra-namespace programs did not signal ready"
    );

    // Open `Sessions` with primary + 3 extra targets (`probe2`, `"agents"` on `scratch_agents`, and
    // not-yet-running `probe_late` — verifying `probe_late` is NOT auto-started!).
    let mut sessions = Sessions::open_targets(
        &primary.target(),
        &[
            ("probe2".into(), probe2_target.clone()),
            ("agents".into(), scratch_agents.target()),
            ("probe_late".into(), late_target.clone()),
        ],
        wake.waker(),
    )
    .expect("open multi-namespace Sessions");

    assert!(
        !primary.dir.join("termd-probe_late.sock").exists(),
        "opening with an absent extra namespace must NOT auto-start its daemon"
    );

    // Spawn `t1` in primary namespace (`Sessions::spawn` must always target primary).
    let (prim_id, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'PRIMARY_T1'; exec sleep 60".into(),
            ]),
            60,
            10,
        )
        .expect("spawn primary t1");
    assert_eq!(prim_id, "t1");
    assert_eq!(
        sessions
            .hub()
            .list()
            .expect("primary list")
            .into_iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec!["t1".to_string()],
        "Sessions::spawn must create terminals in the primary namespace only"
    );

    // `list()` includes primary `t1`, `probe2/worker1`, and `gx-planner` (`agents` -> `agent-planner`).
    let all_ids = sessions.list().expect("list across namespaces");
    assert_eq!(
        all_ids,
        vec![
            "gx-planner".to_string(),
            "probe2/worker1".to_string(),
            "t1".to_string(),
        ]
    );

    assert_eq!(
        sessions
            .adopt("probe2/worker1")
            .expect("adopt probe2/worker1"),
        (64, 12)
    );
    assert_eq!(
        sessions.adopt("gx-planner").expect("adopt gx-planner"),
        (70, 16)
    );
    assert_eq!(
        sessions.default_title_for("gx-planner").as_deref(),
        Some("planner"),
        "agent gx-<name> sessions default to <name> when OSC title is unset"
    );

    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            sessions
                .text("t1", 0, 0, 60, 9)
                .unwrap_or_default()
                .contains("PRIMARY_T1")
                && sessions
                    .text("probe2/worker1", 0, 0, 64, 11)
                    .unwrap_or_default()
                    .contains("PROBE2_WORKER>")
                && sessions
                    .text("gx-planner", 0, 0, 70, 15)
                    .unwrap_or_default()
                    .contains("AGENT_PLANNER>")
        }),
        "initial screens across primary and extra namespaces did not converge"
    );

    // Verify on the daemon status document that extra-namespace subscriptions use
    // `role: "attach"` AND `flow: "lossy"` (never stealing PTY size or blocking an agent's PTY!).
    // No wait needed: termd publishes a terminal's subscriber stats before it sends the
    // subscribe reply (protocol 1.10, `owner.rs` `*_published`), and `adopt` above returned
    // on that reply, so this status read already lists `Sessions`' subscription. A missing
    // subscriber here is a termd ordering regression, not a slow daemon. Select it by role,
    // not by index: the spawn handle dropped above unsubscribes asynchronously on another
    // connection, so its `own` entry may still be listed beside Sessions' subscription.
    let ag_status = agents_hub.status().expect("agents status");
    let attach_subs: Vec<&serde_json::Value> = ag_status["terminals"][0]["subscribers"]
        .as_array()
        .map(|subs| {
            subs.iter()
                .filter(|s| s["role"].as_str() == Some("attach"))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        attach_subs.len(),
        1,
        "adopted extra-namespace terminal must list exactly Sessions' attach subscription: {ag_status}"
    );
    let sub_json = attach_subs[0];
    assert_eq!(
        sub_json["flow"].as_str(),
        Some("lossy"),
        "extra-namespace subscription must use flow=lossy: {sub_json}"
    );

    // Verify typing (`paste`) works on extra-namespace terminals without changing PTY size.
    sessions.paste("gx-planner", "hello-agent");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            sessions
                .text("gx-planner", 0, 0, 70, 15)
                .unwrap_or_default()
                .contains("AGENT_PLANNER>hello-agent")
        }),
        "typing on gx-planner did not take effect"
    );

    // Verify `Sessions::kill("gx-planner")` DETACHES on the wall (`News::Ended` emitted, suppressed
    // from `list()` and `take_external_appeared()`) WITHOUT killing `agent-planner` in `agents`!
    seen = wake.current();
    sessions.kill("gx-planner");
    let mut saw_gx_ended = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(5), || {
            let (_, news) = sessions.pump();
            if news.contains(&News::Ended {
                id: "gx-planner".into(),
            }) {
                saw_gx_ended = true;
            }
            saw_gx_ended && sessions.screen("gx-planner").is_none()
        }),
        "kill on extra-namespace terminal must emit News::Ended and unmount locally"
    );
    // Wait past one `status_follow` interval (500 ms) to prove `gx-planner` stays detached/suppressed
    // AND `agent-planner` is still alive in `scratch_agents`!
    std::thread::sleep(Duration::from_millis(650));
    let _ = sessions.pump();
    assert!(
        !sessions
            .take_external_appeared()
            .contains(&"gx-planner".to_string()),
        "detached extra-namespace terminal must not auto-reappear from status_follow"
    );
    let still_alive = agents_hub.list().expect("agents list after detach");
    assert_eq!(
        still_alive.len(),
        1,
        "detaching gx-planner on the wall must NOT kill agent-planner in its daemon"
    );
    assert_eq!(still_alive[0].id, "agent-planner");
    assert!(sessions.is_extra_connected("agents"));

    // Verify `Sessions::reattach("gx-planner")` removes `agent-planner` from `detached_raw_ids`
    // and re-subscribes directly (`Role::Attach`, `Flow::Lossy`) with its untouched size & screen!
    assert_eq!(
        sessions
            .reattach("gx-planner")
            .expect("reattach gx-planner"),
        (70, 16)
    );
    seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(5), || {
            let _ = sessions.pump();
            sessions
                .text("gx-planner", 0, 0, 70, 15)
                .unwrap_or_default()
                .contains("AGENT_PLANNER>hello-agent")
        }),
        "reattach(gx-planner) did not restore live screen from scratch agents daemon"
    );

    // Start `probe_late` dynamically after `Sessions` opened -> passive watcher discovers it!
    let late_hub = SessionHub::open_with(&late_target, HubOptions::default(), wake.waker())
        .expect("start probe_late daemon dynamically");
    let _late_sess = late_hub
        .spawn(&SpawnOptions {
            id: "late1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'LATE_HELLO'; exec sleep 60".into(),
            ]),
            cols: 50,
            rows: 8,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("late1", 50, 8)
        })
        .expect("spawn late1");
    drop(_late_sess);

    let mut late_appeared = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            if sessions
                .take_external_appeared()
                .contains(&"probe_late/late1".to_string())
            {
                late_appeared = true;
            }
            late_appeared
        }),
        "passive watcher did not discover late-started extra namespace probe_late/late1"
    );

    // Stopping `probe2` unmounts `probe2/worker1` (`News::Ended`) WITHOUT emitting
    // `News::Disconnected` or disturbing primary `t1`!
    seen = wake.current();
    probe2_hub.stop().expect("stop probe2");
    let mut saw_p2_ended = false;
    let mut saw_primary_disconnected = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let (_, news) = sessions.pump();
            for n in news {
                match n {
                    News::Ended { id } if id == "probe2/worker1" => saw_p2_ended = true,
                    News::Disconnected { .. } => saw_primary_disconnected = true,
                    _ => {}
                }
            }
            saw_p2_ended
        }),
        "stopping probe2 did not emit News::Ended for probe2/worker1"
    );
    assert!(
        !saw_primary_disconnected,
        "stopping an extra namespace must NOT emit News::Disconnected for the primary wall"
    );
    assert!(
        sessions.screen("t1").is_some(),
        "primary terminal t1 must stay live when extra namespace probe2 stops"
    );

    // Clean up extra scratch daemons explicitly created inside `primary.dir`.
    let _ = late_hub.stop();
}

#[test]
fn set_bold_is_bright_updates_live_and_new_sessions() {
    let scratch = ScratchDaemon::new("boldbright");
    let wake = Arc::new(WakeSignal::default());
    let mut sessions = term_session::Sessions::open_target(&scratch.target(), wake.waker())
        .expect("open scratch sessions");
    assert!(!sessions.bold_is_bright());

    let std_red = glyph_vt::Theme::default().palette[1];
    let bright_red = glyph_vt::Theme::default().palette[9];
    assert_ne!(std_red, bright_red);

    let (id1, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033[1;31mX\\033[0m'; exec sleep 30".into(),
            ]),
            40,
            10,
        )
        .expect("spawn bold red terminal");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            sessions
                .screen(&id1)
                .is_some_and(|s| s.cells[0].content == 'X' as u32)
        }),
        "initial bold-red 'X' never appeared"
    );
    assert_eq!(
        sessions.screen(&id1).unwrap().cells[0].fg,
        std_red,
        "bold_is_bright=false must draw standard ANSI red"
    );

    // Flip bold_is_bright live -> existing screen updates to bright red immediately with no new PTY bytes.
    seen = wake.current();
    sessions.set_bold_is_bright(true);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(5), || {
            let _ = sessions.pump();
            sessions
                .screen(&id1)
                .is_some_and(|s| s.cells[0].fg == bright_red)
        }),
        "bold_is_bright=true did not re-resolve existing bold cell to bright red"
    );

    // Newly spawned terminal inherits bold_is_bright=true.
    let (id2, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033[1;31mY\\033[0m'; exec sleep 30".into(),
            ]),
            40,
            10,
        )
        .expect("spawn second bold red terminal");
    seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let _ = sessions.pump();
            sessions
                .screen(&id2)
                .is_some_and(|s| s.cells[0].content == 'Y' as u32 && s.cells[0].fg == bright_red)
        }),
        "newly spawned terminal did not inherit bold_is_bright=true"
    );

    // Flip back to false -> both terminals return to standard red.
    seen = wake.current();
    sessions.set_bold_is_bright(false);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(5), || {
            let _ = sessions.pump();
            sessions
                .screen(&id1)
                .is_some_and(|s| s.cells[0].fg == std_red)
                && sessions
                    .screen(&id2)
                    .is_some_and(|s| s.cells[0].fg == std_red)
        }),
        "bold_is_bright=false did not restore standard red on live terminals"
    );
}

#[test]
fn sessions_pump_surfaces_live_news_status_updates() {
    let scratch = ScratchDaemon::new("stpush");
    let wake = Arc::new(WakeSignal::default());

    let mut sessions =
        term_session::Sessions::open_target(&scratch.target(), wake.waker()).expect("open");
    let (id, _, _) = sessions
        .spawn(
            Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
            80,
            24,
        )
        .expect("spawn");

    let mut seen = wake.current();
    let mut got_status = false;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(5), || {
            let (_, news) = sessions.pump();
            for n in news {
                if let term_session::News::Status(doc) = n {
                    if doc
                        .get("terminals")
                        .and_then(|v| v.as_array())
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|t| t.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                        })
                    {
                        got_status = true;
                    }
                }
            }
            got_status
        }),
        "Sessions::pump must emit News::Status containing the spawned terminal"
    );
}

#[test]
fn sessions_pump_hands_over_the_exiting_document_before_the_disconnect() {
    // A namespace that leaves on purpose (protocol 1.6) tells a status follower with a last
    // document, `daemon.exiting: true` (and, from a daemon that has it, `daemon.exit_reason`),
    // and then closes. `Sessions` follows status, and the wall reads the close by what that
    // document said: the document's news must come before the close's, and so must the end
    // of every terminal the namespace took with it.
    use term_session::News;

    let scratch = ScratchDaemon::new("stexit");
    let wake = Arc::new(WakeSignal::default());
    let mut sessions =
        term_session::Sessions::open_target(&scratch.target(), wake.waker()).expect("open");
    let (id, _, _) = sessions
        .spawn(
            Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
            80,
            24,
        )
        .expect("spawn");

    // Stopped from another connection, as `g3d stop` does it.
    let stopper = Termd::connect(&scratch.target(), "stopper", Box::new(|| {})).expect("connect");
    stopper.stop().expect("stop the scratch daemon");

    let mut seen = wake.current();
    let mut order: Vec<String> = Vec::new();
    // What the daemon under test says of its way out: `stop` from one that has
    // `daemon.exit_reason`, nothing from one before it.
    let mut said: Option<String> = None;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let (_, news) = sessions.pump();
            for n in news {
                match n {
                    News::Ended { id } => order.push(format!("ended {id}")),
                    News::Status(doc) => {
                        if doc["daemon"]["exiting"] == true {
                            said = doc["daemon"]["exit_reason"].as_str().map(str::to_owned);
                            order.push("exiting document".into());
                        }
                    }
                    News::Disconnected { message, .. } => {
                        order.push(format!("disconnected: {message}"))
                    }
                    _ => {}
                }
            }
            order.iter().any(|what| what.starts_with("disconnected"))
        }),
        "no News::Disconnected within 10 s of the stop: {order:?}"
    );
    assert!(
        matches!(said.as_deref(), None | Some("stop")),
        "a stop's exit_reason is `stop`, or absent before the field: {said:?}"
    );
    // The terminal's end and the document may come either way round. On the wire the end is
    // first, but it reaches a pump through its session's worker thread and the document
    // through the hub, and nothing the wall does with one reads the other. (Until 2026-11-27
    // this required the end first. A daemon whose stop tells its connections at once, where
    // the one before it waited 200 ms, hands the document over first whenever the worker is
    // the slower: seen once in a full battery run.)
    let disconnected = format!(
        "disconnected: {}",
        termd_client::namespace_left(said.as_deref())
    );
    assert_eq!(
        order.last(),
        Some(&disconnected),
        "the close is the last news: {order:?}"
    );
    let mut before = order[..order.len() - 1].to_vec();
    before.sort();
    assert_eq!(
        before,
        vec![format!("ended {id}"), "exiting document".to_string()],
        "the terminal's end and the exiting document, once each, before the close: {order:?}"
    );
    eprintln!("the daemon under test said exit_reason = {said:?}");
}

#[test]
fn sessions_revive_starts_a_fresh_daemon_after_a_stop_and_a_terminal_lands_on_it() {
    // The wall's outage notice has always said "a new terminal starts a fresh termd". Until
    // 2026-11-27 it did not: after a stop `Sessions` only watched for a daemon someone else
    // started, and a new terminal failed on the dead connection.
    use term_session::News;

    let scratch = ScratchDaemon::new("revive");
    let sock = scratch.dir.join(format!("termd-{}.sock", scratch.ns));
    let wake = Arc::new(WakeSignal::default());
    let mut sessions =
        term_session::Sessions::open_target(&scratch.target(), wake.waker()).expect("open");
    assert!(!sessions.primary_gone());
    assert_eq!(
        sessions.revive(),
        Ok(false),
        "nothing to revive while the daemon answers"
    );
    sessions
        .spawn(
            Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
            80,
            24,
        )
        .expect("spawn");

    let holder = holder_pid(&sock).expect("the scratch daemon's holder pid");
    let stopper = Termd::connect(&scratch.target(), "stopper", Box::new(|| {})).expect("connect");
    stopper.stop().expect("stop the scratch daemon");
    drop(stopper);
    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            let (_, news) = sessions.pump();
            news.iter().any(|n| matches!(n, News::Disconnected { .. }))
        }),
        "no News::Disconnected within 10 s of the stop"
    );
    assert!(sessions.primary_gone());
    // Wait for the stopped holder to exit, not for a time: it removes its socket before it
    // leaves, so once it is gone the socket must be. The bound only catches a holder that
    // never exits; a loaded machine took more than the 5 s this waited until 2026-12-05.
    let deadline = Instant::now() + HOLDER_EXIT_CAP;
    while process_exists(holder) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_exists(holder),
        "the stopped daemon's holder {holder} still runs after {HOLDER_EXIT_CAP:?}"
    );
    assert!(
        !sock.exists(),
        "the stopped daemon's holder left, and its socket is still there"
    );
    assert!(
        sessions.take_reconnected().is_none(),
        "nobody started a daemon"
    );

    // What a new terminal did until now: fail, on the connection of the daemon that left.
    let dead = sessions.spawn(None, 80, 24);
    assert!(
        dead.is_err(),
        "a spawn on the dead connection cannot work: {dead:?}"
    );

    // The person asked for a terminal: start a daemon for it.
    assert_eq!(sessions.revive(), Ok(true));
    assert!(sock.exists(), "a fresh daemon listens on the namespace");
    let ids = sessions
        .take_reconnected()
        .expect("the fresh daemon is handed over");
    assert!(ids.is_empty(), "a fresh daemon holds no terminal: {ids:?}");
    assert!(!sessions.primary_gone());
    assert_eq!(sessions.revive(), Ok(false));

    let (id, _, _) = sessions
        .spawn(
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo REVIVED_$((40+2)); exec sleep 30".into(),
            ]),
            80,
            24,
        )
        .expect("spawn on the fresh daemon");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            sessions.pump();
            sessions
                .session(&id)
                .is_some_and(|s| screen_lines(s).iter().any(|l| l.contains("REVIVED_42")))
        }),
        "the new terminal's output never arrived"
    );

    // The passive watcher was withdrawn by `revive`: it must not find the fresh daemon a
    // moment later and hand a second connection over, under the terminal just made. It
    // polls every 300 ms; three polls' worth of waiting.
    let until = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < until {
        let (_, news) = sessions.pump();
        assert!(
            !news
                .iter()
                .any(|n| matches!(n, News::Ended { .. } | News::Disconnected { .. })),
            "the revived daemon's terminal was disturbed: {news:?}"
        );
        assert!(
            sessions.take_reconnected().is_none(),
            "a second daemon connection was handed over after the revive"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(sessions.session(&id).is_some());
}

#[test]
fn key_after_large_paste_stays_in_order() {
    let scratch = ScratchDaemon::new("bigpaste");
    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::open_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");

    let ready_flag = scratch.dir.join("ready");
    let out_file = scratch.dir.join("captured");
    let done_flag = scratch.dir.join("done");

    // 16 KiB paste (> 4 KiB) immediately followed by a single key `!`.
    // In raw mode every byte written to the PTY arrives verbatim with no canonical line limit.
    let mut paste = String::with_capacity(16 * 1024 + 16);
    paste.push_str("BEGIN:");
    for _ in 0..16_384 {
        paste.push('x');
    }
    paste.push_str(":ENDPASTE");
    let total_bytes = paste.len() + 1; // paste + trailing '!' key

    let script = format!(
        "stty raw -echo; \
         printf r > \"$1\"; \
         head -c {total_bytes} > \"$2\"; \
         printf d > \"$3\"; \
         exec sleep 30"
    );

    let mut session = hub
        .spawn(&SpawnOptions {
            id: "bigpaste1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script,
                "sh".into(),
                ready_flag.to_string_lossy().into_owned(),
                out_file.to_string_lossy().into_owned(),
                done_flag.to_string_lossy().into_owned(),
            ]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("bigpaste1", 80, 24)
        })
        .expect("spawn bigpaste1");

    let mut seen = wake.current();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            ready_flag.exists()
        }),
        "raw reader never reached ready state"
    );

    // Queue the >4 KiB paste and immediately queue a key right behind it.
    session.send_paste(paste.clone());
    session.send_key(Key {
        code: "Digit1".into(),
        key: "!".into(),
        text: "!".into(),
        action: Some(KeyAction::Press),
        ..Key::default()
    });

    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            done_flag.exists()
        }),
        "reader did not receive all {total_bytes} bytes in time (got {:?})",
        fs::read(&out_file).map(|b| b.len())
    );

    let captured = fs::read_to_string(&out_file).expect("read captured bytes");
    assert_eq!(captured.len(), total_bytes, "expected exact byte count");
    assert!(
        captured.starts_with("BEGIN:") && captured.ends_with(":ENDPASTE!"),
        "key overtook large paste: head={:?} tail={:?}",
        &captured[..captured.len().min(32)],
        &captured[captured.len().saturating_sub(32)..]
    );
    let expected = format!("{paste}!");
    assert_eq!(
        captured, expected,
        "captured bytes did not match paste + trailing key"
    );
}
