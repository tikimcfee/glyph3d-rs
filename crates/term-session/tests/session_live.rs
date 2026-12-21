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
    Capture, CaptureFormat, ConnectOptions, DaemonState, HubOptions, Key, KeyAction, Role,
    SessionHub, SpawnOptions, TakeOptions, Target, TerminalSession, View,
};
use termd_client::{Termd, WelcomeExt};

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

    /// Starts the scratch daemon (`g3d-termd --daemon`, as a down namespace's spawn does) and
    /// returns once it listens.
    fn start(&self) {
        termd_client::Termd::connect_or_start_with(
            &self.target(),
            "scratch-start",
            termd_client::ConnectOptions::default(),
            Box::new(|| {}),
        )
        .expect("start scratch daemon");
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
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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
    let mut pump_calls = 0u64;
    let settled = wait_while_progressing(&wake, &mut seen, STALL, FLOOD_CAP, || {
        pump_calls += 1;
        if session.pump() {
            pump_true_calls += 1;
        }
        let stats = session.stats();
        let parsed = stats.bytes_parsed;
        let exited = session.exit_status().is_some();
        // Every byte is accounted for in cells mode (the daemon counts them).
        let all_bytes = parsed >= 14_888_890;
        let done = session.exit_status().and_then(|e| e.code) == Some(0)
            && last_non_empty_line(&session) == "2000000"
            && all_bytes;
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
         publishes={} ({pub_per_s:.1} pub/s, window_swaps={pump_true_calls}, pumps={pump_calls}) | RSS {rss_before} -> {rss_after} KiB (+{rss_delta_kb} KiB)",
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
    // A screen is handed over only when the consumer has room for one, and this consumer
    // makes room by taking (`PublishPace::Taken`): one screen per `pump()` at most, however
    // fast the flood, plus the first, plus a handful that wait for no room (the lifecycle
    // boundaries `Repaint`, `Role`, `Exit`, `Closed`, and what is not screen content). No
    // clock is in this bound.
    let max_publishes = pump_calls + 1 + 16;
    assert!(
        stats.publishes <= max_publishes,
        "screens were handed over that nobody had room for: {} publishes for {pump_calls} \
         pumps in {:.3}s ({pub_per_s:.1} pub/s)",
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
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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
    // How many times each terminal's news was taken.
    let mut taken = vec![0u64; sessions.len()];
    let all_done = wait_for(&wake, &mut seen, Duration::from_secs(120), || {
        for (s, taken) in sessions.iter_mut().zip(&mut taken) {
            if s.pump() {
                *taken += 1;
            }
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
        // One screen per taking of this terminal's news at most, plus the first, plus the
        // handful that wait for no room (as in `flood_single_terminal_and_key_during_flood`).
        // No clock is in this bound.
        assert!(
            st.publishes <= taken[i] + 1 + 16,
            "terminal {i} was handed screens nobody had room for: {} publishes for {} takings",
            st.publishes,
            taken[i]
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
fn typing_echo_latency_key_after_key() {
    let scratch = ScratchDaemon::new("echo");
    let wake = Arc::new(WakeSignal::default());
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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
        // No pause between keys: the last echo was taken, so there is room for the next, and
        // no interval since the last publication is kept.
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
        "[bench key-after-key echo latency (12 keys)] min={min_ms:.3} ms · p50={p50_ms:.3} ms · \
         mean={mean_ms:.3} ms · p95={p95_ms:.3} ms · max={max_ms:.3} ms (samples_us={samples_us:?})"
    );

    // Unloaded p50 is ~0.38 ms; allow up to 30 ms when 8 parallel tests + 6 `yes` processes contend.
    assert!(
        p50_ms < 30.0,
        "median echo latency {p50_ms:.3} ms exceeded threshold"
    );
}

/// Against a real daemon: a terminal that is hidden is sent nothing however much its program
/// writes; shown again it is current at once (the daemon's whole screen is a boundary), and
/// its screens are paced by presented frames again from there.
///
/// The program writes one line each time the test asks through a fifo, so nothing here
/// depends on a clock.
#[test]
fn hidden_then_shown_again_is_current_and_paced() {
    let scratch = ScratchDaemon::new("hide");
    let wake = Arc::new(WakeSignal::default());
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");
    if !hub.welcome().paces_cells() {
        println!(
            "SKIP hide and reveal: g3d-termd {:?} does not support protocol 1.15 paced cells; \
             set G3D_TERMD_BIN to one that does",
            hub.welcome().proto
        );
        return;
    }

    let fifo = scratch.dir.join("say.fifo");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo")
        .success());
    let mut say = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .expect("open the fifo");
    let said = scratch.dir.join("said");
    let typed = scratch.dir.join("typed");
    // Each line read from the fifo is printed, then its number is written to `said`. On the
    // side, the first line typed into the terminal is answered by the file `typed`.
    let script = format!(
        "exec 3<&0; ( IFS= read -r _ <&3; : > '{typed}' ) & \
         n=0; while read -r line < '{fifo}'; do printf '%s\\r\\n' \"$line\"; n=$((n + 1)); \
         printf '%s' \"$n\" > '{said}.tmp'; mv '{said}.tmp' '{said}'; done",
        fifo = fifo.display(),
        said = said.display(),
        typed = typed.display(),
    );
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "hide1".into(),
            argv: Some(vec!["/bin/sh".into(), "-c".into(), script]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("hide1", 80, 24)
        })
        .expect("spawn hide1");
    let mut seen = wake.current();
    let mut lines = 0u32;
    let mut say_line = |text: &str| {
        writeln!(say, "{text}").expect("ask for a line");
        lines += 1;
        let want = lines.to_string();
        let deadline = Instant::now() + Duration::from_secs(10);
        while fs::read_to_string(&said).ok().as_deref() != Some(want.as_str()) {
            assert!(
                Instant::now() < deadline,
                "the program never wrote {text:?}"
            );
            std::thread::yield_now();
        }
    };
    let on_screen = |s: &TerminalSession, text: &str| screen_lines(s).iter().any(|l| l == text);

    // Shown: each line arrives and is immediately acked on the IO sliding window.
    for text in ["one", "two"] {
        say_line(text);
        assert!(
            wait_for(&wake, &mut seen, Duration::from_secs(10), || {
                session.pump();
                on_screen(&session, text)
            }),
            "{text:?} never reached the shown terminal"
        );
    }

    // Hidden: once the daemon has suspended it (Op::Suspend), 0 Hz — nothing is sent whatever
    // the program writes. The suspend and a typed line go out on the same connection in that
    // order, so when the program has read the line the daemon had suspended the terminal before.
    session.set_visible(false);
    session.send_input(b"typed\n".to_vec());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !typed.exists() {
        assert!(
            Instant::now() < deadline,
            "the typed line never reached the program"
        );
        std::thread::yield_now();
    }
    session.pump();
    let when_hidden = session.stats();
    for text in ["three", "four", "five"] {
        say_line(text);
    }
    session.pump();
    assert!(!on_screen(&session, "five"));
    let stats = session.stats();
    assert_eq!(
        (stats.cells_frames, stats.window_acks),
        (when_hidden.cells_frames, when_hidden.window_acks),
        "a hidden (suspended) terminal must receive 0 frames and send 0 acks"
    );

    // Shown again: unsuspend delivers a fresh FULL immediately.
    session.set_visible(true);
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            on_screen(&session, "five")
        }),
        "the terminal was not current after it was shown again: {:?}",
        screen_lines(&session)
    );
    assert!(on_screen(&session, "three") && on_screen(&session, "four"));

    // And live updates continue smoothly from there.
    for text in ["six", "seven"] {
        say_line(text);
        assert!(
            wait_for(&wake, &mut seen, Duration::from_secs(10), || {
                session.pump();
                on_screen(&session, text)
            }),
            "{text:?} never reached the terminal after it was shown again"
        );
    }
    let _ = hub.kill("hide1");
}

/// Against a real protocol 1.15 `g3d-termd`: `set_pace_hz` paces continuous output cleanly
/// across `CELLS_WINDOW_MAX = 3` (IO sliding-window acks keep frames flowing without starvation),
/// `set_visible(false)` stops delivery (`0 Hz`), and `set_visible(true)` delivers a fresh `FULL`.
#[test]
fn live_1_15_set_pace_hz_paces_continuous_output_without_starvation() {
    let scratch = ScratchDaemon::new("pace");
    let wake = Arc::new(WakeSignal::default());
    scratch.start();
    let hub = SessionHub::connect_with(
        &scratch.target(),
        HubOptions {
            pace_hz: 30,
            ..HubOptions::default()
        },
        wake.waker(),
    )
    .expect("open scratch hub");
    if !hub.welcome().paces_cells() {
        println!(
            "SKIP live_1_15_set_pace_hz: g3d-termd {:?} < 1.15",
            hub.welcome().proto
        );
        return;
    }

    let script = "i=0; while :; do i=$((i + 1)); printf 'TICK-%06d\\r\\n' \"$i\"; done";
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "pace1".into(),
            argv: Some(vec!["/bin/sh".into(), "-c".into(), script.into()]),
            cols: 80,
            rows: 12,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("pace1", 80, 12)
        })
        .expect("spawn pace1");
    assert_eq!(session.pace_hz(), 30);

    let mut seen = wake.current();
    // Wait until well past the initial window (W = 3) at 30 Hz — proves IO AckQueue replenishes
    // the daemon window cleanly without stalling!
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            session.stats().cells_frames >= 8 && session.stats().window_acks >= 8
        }),
        "expected >= 8 paced CELLS frames and acks at 30 Hz, got {:?}",
        session.stats()
    );

    // Raise pace to 120 Hz via `set_pace_hz` and confirm continuous flow continues smoothly.
    session.set_pace_hz(120);
    assert_eq!(session.pace_hz(), 120);
    let after_raise_target = session.stats().cells_frames + 8;
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            session.pump();
            session.stats().cells_frames >= after_raise_target
                && session.stats().window_acks >= after_raise_target
        }),
        "expected >= {after_raise_target} frames after set_pace_hz(120), got {:?}",
        session.stats()
    );

    let _ = hub.kill("pace1");
}

/// Against a real daemon: a program that uses synchronized updates and clears the screen in
/// one write before it redraws inside an update in the next must not show the cleared screen
/// in between (the full-screen flash this was first fixed for). The session holds a screen
/// that such a program has just emptied until the redraw arrives.
///
/// The program does each step when the test asks through a fifo: no clock decides the order.
#[test]
fn a_clear_before_a_synchronized_redraw_is_not_shown() {
    let scratch = ScratchDaemon::new("clr");
    let wake = Arc::new(WakeSignal::default());
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
        .expect("open scratch hub");
    if !hub.welcome().paces_cells() {
        println!(
            "SKIP clear before a synchronized redraw: g3d-termd {:?} does not support protocol \
             1.15 paced cells; set G3D_TERMD_BIN to one that does",
            hub.welcome().proto
        );
        return;
    }

    let fifo = scratch.dir.join("step.fifo");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo")
        .success());
    let mut step = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .expect("open the fifo");
    let done = scratch.dir.join("done");
    // One step per line read from the fifo; each writes its number to `done` when it is out.
    //   1: a first screen of text
    //   2: open a synchronized update and write half of it   (the daemon sees the update open)
    //   3: finish it
    //   4: clear the screen, outside any update
    //   5: the redraw, inside one update
    let script = format!(
        "n=0; while read -r _ < '{fifo}'; do n=$((n + 1)); case $n in \
           1) printf 'FIRST-SCREEN-OF-TEXT\\r\\nsecond line\\r\\n';; \
           2) printf '\\033[?2026h\\033[2J\\033[HHALF';; \
           3) printf ' DONE\\r\\nUPDATE-ONE\\033[?2026l';; \
           4) printf '\\033[2J\\033[H';; \
           5) printf '\\033[?2026hREDRAWN-SCREEN\\r\\nall of it\\033[?2026l';; \
         esac; printf '%s' \"$n\" > '{done}.tmp'; mv '{done}.tmp' '{done}'; done",
        fifo = fifo.display(),
        done = done.display(),
    );
    let mut session = hub
        .spawn(&SpawnOptions {
            id: "clr1".into(),
            argv: Some(vec!["/bin/sh".into(), "-c".into(), script]),
            cols: 80,
            rows: 24,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("clr1", 80, 24)
        })
        .expect("spawn clr1");
    let mut seen = wake.current();
    let mut steps = 0u32;
    let mut do_step = || {
        writeln!(step, "go").expect("ask for a step");
        steps += 1;
        let want = steps.to_string();
        let deadline = Instant::now() + Duration::from_secs(10);
        while fs::read_to_string(&done).ok().as_deref() != Some(want.as_str()) {
            assert!(Instant::now() < deadline, "step {want} never ran");
            std::thread::yield_now();
        }
    };
    let on_screen = |s: &TerminalSession, text: &str| screen_lines(s).iter().any(|l| l == text);
    let shows = |session: &mut TerminalSession, seen: &mut u64, text: &str| {
        assert!(
            wait_for(&wake, seen, Duration::from_secs(10), || {
                session.pump();
                on_screen(session, text)
            }),
            "{text:?} never showed: {:?}",
            screen_lines(session)
        );
    };

    do_step();
    shows(&mut session, &mut seen, "FIRST-SCREEN-OF-TEXT");
    // An update the daemon sees open (its two halves are separate writes, a step apart).
    do_step();
    do_step();
    shows(&mut session, &mut seen, "UPDATE-ONE");

    // The clear. The daemon may send the emptied screen (nothing holds it there: no update
    // is open). The session takes it in and does not show it.
    let frames = session.stats().cells_frames;
    do_step();
    let deadline = Instant::now() + Duration::from_secs(10);
    while session.stats().cells_frames == frames {
        assert!(
            Instant::now() < deadline,
            "the cleared screen was never sent"
        );
        std::thread::yield_now();
    }
    let mut ever_blank = false;
    let mut look = |session: &mut TerminalSession| {
        session.pump();
        ever_blank |= screen_lines(session).iter().all(|l| l.trim().is_empty());
    };
    look(&mut session);
    assert!(
        on_screen(&session, "UPDATE-ONE"),
        "the cleared screen was shown: {:?}",
        screen_lines(&session)
    );

    // The redraw.
    do_step();
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            look(&mut session);
            on_screen(&session, "REDRAWN-SCREEN")
        }),
        "the redraw never showed: {:?}",
        screen_lines(&session)
    );
    assert!(
        !ever_blank,
        "the cleared screen was shown before the redraw"
    );
    let _ = hub.kill("clr1");
}

#[test]
fn resize_while_output_streams() {
    let scratch = ScratchDaemon::new("resize");
    let wake = Arc::new(WakeSignal::default());
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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

    session.pump();
    let bytes_before_2026 = session.stats().bytes_parsed;
    // A daemon that streams cells by credit sends no screen while the update is open (it
    // holds the half-drawn frame itself, for a second at most), so a cells session is fed
    // nothing until the update ends; a raw session is fed the bytes at once and holds them.
    let held_by_the_daemon = session.stats().cells_frames > 0;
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
        mid_2026.exists()
            && (held_by_the_daemon || session.stats().bytes_parsed >= bytes_before_2026 + 24)
    });
    assert!(
        mid_fed,
        "the program never got to the middle of its ?2026h update (or its bytes never \
         reached the raw session)"
    );

    // While ?2026h remains open nothing is published, though the consumer has room: a leak
    // would have been handed over at once, well inside this wait.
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
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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

    let survived = wait_for(&wake, &mut seen, Duration::from_secs(15), || {
        s1.pump();
        s2.pump();
        matches!(
            hub.daemon_state(),
            DaemonState::Connected {
                restarted: true,
                ..
            }
        ) && screen_lines(&s1)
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
        "screens/titles did not survive upgrade cleanly: {:?} s1={:?} s2={:?}",
        hub.daemon_state(),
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

    // Stop the daemon and confirm `DaemonState::Gone`.
    hub.stop().expect("stop scratch daemon");
    assert!(
        wait_for(&wake, &mut seen, Duration::from_secs(10), || {
            matches!(hub.daemon_state(), DaemonState::Gone { .. })
        }),
        "hub did not report DaemonState::Gone after stop"
    );
}

#[test]
fn primary_grow_resize_pulls_scrollback_coalesced_and_burst_settles() {
    let scratch = ScratchDaemon::new("grow");
    let wake = Arc::new(WakeSignal::default());
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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
}

#[test]
fn key_after_large_paste_stays_in_order() {
    let scratch = ScratchDaemon::new("bigpaste");
    let wake = Arc::new(WakeSignal::default());
    scratch.start();
    let hub = SessionHub::connect_with(&scratch.target(), HubOptions::default(), wake.waker())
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

#[test]
fn foreign_stage_transient_take_never_steals_owner_and_releases_on_blur() {
    let scratch = ScratchDaemon::new("iso-own");
    scratch.start();

    let wake_home = Arc::new(WakeSignal::default());
    let wake_foreign = Arc::new(WakeSignal::default());
    let hub_home = SessionHub::connect_with(
        &scratch.target(),
        HubOptions {
            client_name: "stage-default".into(),
            ..HubOptions::default()
        },
        wake_home.waker(),
    )
    .expect("connect home hub");
    let hub_foreign = SessionHub::connect_with(
        &scratch.target(),
        HubOptions {
            client_name: "stage-isolated".into(),
            ..HubOptions::default()
        },
        wake_foreign.waker(),
    )
    .expect("connect foreign hub");

    let mut home = hub_home
        .spawn(&SpawnOptions {
            id: "iso1".into(),
            argv: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 60".into()]),
            cols: 100,
            rows: 30,
            env_base: Some(base_env()),
            ..SpawnOptions::shell("iso1", 100, 30)
        })
        .expect("spawn iso1");
    let mut foreign = hub_foreign
        .attach_with_role("iso1", Role::Attach, None, 0)
        .expect("attach iso1 as foreign");

    let mut seen_home = wake_home.current();
    let mut seen_foreign = wake_foreign.current();
    assert!(wait_for(
        &wake_home,
        &mut seen_home,
        Duration::from_secs(5),
        || {
            home.pump();
            home.role() == Role::Own && (home.screen().cols, home.screen().rows) == (100, 30)
        }
    ));
    assert!(wait_for(
        &wake_foreign,
        &mut seen_foreign,
        Duration::from_secs(5),
        || {
            foreign.pump();
            foreign.role() == Role::Attach
                && (foreign.screen().cols, foreign.screen().rows) == (100, 30)
        }
    ));

    // 1. Foreign Stage tries to focus/resize with vacant-only transient lease while home owns:
    //    must be refused without stealing durable `Role::Own` or resizing the 100x30 PTY!
    let foreign_opts = TakeOptions {
        size: Some((70, 22)),
        if_vacant: true,
        transient: true,
        ..TakeOptions::default()
    };
    foreign.send_take_and_resize_with(70, 22, foreign_opts.clone());
    assert!(
        wait_for(
            &wake_foreign,
            &mut seen_foreign,
            Duration::from_secs(5),
            || {
                foreign.pump();
                !foreign.take_notices().is_empty()
            }
        ),
        "foreign take while owned must emit refusal notice"
    );
    home.pump();
    assert_eq!(
        home.role(),
        Role::Own,
        "home Stage must keep durable Role::Own"
    );
    assert_eq!(foreign.role(), Role::Attach);
    assert!(!foreign.is_transient_owner());
    assert_eq!((home.screen().cols, home.screen().rows), (100, 30));
    assert_eq!((foreign.screen().cols, foreign.screen().rows), (100, 30));

    // 2. Once home releases durable ownership (vacant terminal), foreign acquires a transient
    //    lease at 70x22.
    home.send_release(None);
    assert!(wait_for(
        &wake_home,
        &mut seen_home,
        Duration::from_secs(5),
        || {
            home.pump();
            home.role() == Role::Attach
        }
    ));
    foreign.send_take_and_resize_with(70, 22, foreign_opts);
    assert!(
        wait_for(
            &wake_foreign,
            &mut seen_foreign,
            Duration::from_secs(5),
            || {
                foreign.pump();
                foreign.is_transient_owner()
                    && (foreign.screen().cols, foreign.screen().rows) == (70, 22)
            }
        ),
        "foreign Stage should acquire transient lease when vacant"
    );

    // 3. On blur, `release_transient_lease()` demotes foreign back to `Role::Attach` and
    //    atomically restores the pre-lease 100x30 PTY size!
    assert!(foreign.release_transient_lease());
    assert!(wait_for(
        &wake_foreign,
        &mut seen_foreign,
        Duration::from_secs(5),
        || {
            foreign.pump();
            foreign.role() == Role::Attach && !foreign.is_transient_owner()
        }
    ));
    assert!(
        wait_for(&wake_home, &mut seen_home, Duration::from_secs(5), || {
            home.pump();
            (home.screen().cols, home.screen().rows) == (100, 30)
        }),
        "releasing transient lease must restore pre-lease PTY size 100x30"
    );
}
