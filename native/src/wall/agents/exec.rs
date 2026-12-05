//! Running a fleet action's `agent` process: bounded output capture, the timeout and
//! SIGTERM-first interruption of its process group, and the reply it gives.

use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self};
use std::time::{Duration, Instant};

use agent_feed::ManagerAgentCli;
use wall_core::router::CommandReply;

use super::reads::run_view_process;

/// Maximum number of bytes retained from `agent manage prune --dry-run` stdout before truncation,
/// so a huge dry-run output cannot bloat `Wall` or egui confirmation layouts (`V3`).
pub(super) const MAX_PRUNE_PREVIEW_BYTES: usize = 8 * 1024;

pub(super) fn cap_prune_preview_output(raw: &str) -> String {
    if raw.len() <= MAX_PRUNE_PREVIEW_BYTES {
        return raw.to_string();
    }
    let mut end = MAX_PRUNE_PREVIEW_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… (dry-run output truncated)", &raw[..end])
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ActionExecMode {
    /// Read-only dry-run: bounded by `view_read_timeout` (15 s) with immediate kill on timeout.
    BoundedRead { timeout: Duration },
    /// Mutating action (prune, backup, approve/deny, task/decision/friction, remote SSH, etc.):
    /// stdout/stderr go to private unlinked temp files (no pipes, so closing the wall never
    /// triggers SIGPIPE/EPIPE and a daemonized `ssh ControlPersist` master holding stderr open
    /// never blocks EOF or hides real error text), never SIGKILLed at 15 s, and never signalled
    /// on wall shutdown. Only the long 10-minute safety ceiling sends `SIGTERM` first with a
    /// grace period before escalating to `SIGKILL` on the whole process group, reaping the
    /// leader, and reporting `"interrupted, state unknown"` (`A1`).
    Mutation {
        timeout: Duration,
        term_grace: Duration,
    },
}

fn format_timeout_duration(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{}ms", d.as_millis())
    } else {
        format!("{}s", d.as_secs())
    }
}

/// Private (`0o600`, `O_CLOEXEC`, `O_APPEND`) temp file used to capture a mutating child's stdout
/// or stderr.
///
/// On Unix the path is unlinked immediately after `O_CREAT | O_EXCL` creation:
/// - Opened with `O_APPEND` and read via `FileExt::read_at` (`pread`), so reading from the wall
///   never moves the shared open-file-description offset and late grandchild writes always append
///   at EOF instead of overwriting earlier error text.
/// - If the wall exits while the mutation is still running, the child's inherited fd continues
///   writing to the unlinked inode with zero `SIGPIPE`/`EPIPE`, and the kernel reclaims the inode
///   automatically when the child finishes (zero orphan temp files).
/// - If a daemonized grandchild (such as an `ssh ControlPersist` master) keeps stderr open after
///   the leader exits, reading via `pread` returns all written bytes immediately with zero
///   blocking and zero leaked reader threads.
pub(super) struct MutationCaptureFile {
    pub(super) file: std::fs::File,
    #[cfg(not(unix))]
    path: PathBuf,
}

#[cfg(unix)]
fn read_at_up_to(file: &std::fs::File, mut offset: u64, limit: usize) -> Vec<u8> {
    use std::os::unix::fs::FileExt as _;
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    while out.len() < limit {
        let want = chunk.len().min(limit - out.len());
        match file.read_at(&mut chunk[..want], offset) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                offset = offset.saturating_add(n as u64);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

impl MutationCaptureFile {
    pub(super) fn create(tag: &str) -> std::io::Result<Self> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for retry in 0..16u32 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("g3d-wall-mut-{pid}-{seq}-{retry}-{tag}.tmp"));
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).append(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(file) => {
                    #[cfg(unix)]
                    {
                        let _ = std::fs::remove_file(&path);
                        return Ok(Self { file });
                    }
                    #[cfg(not(unix))]
                    {
                        return Ok(Self { file, path });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temp file for mutation output",
        ))
    }

    pub(super) fn stdio_for_child(&self) -> std::io::Result<Stdio> {
        self.file.try_clone().map(Stdio::from)
    }

    /// Read at most the first `max_bytes` from offset 0 without mutating the shared file offset
    /// (`pread` on Unix), trimming any split trailing UTF-8 sequence at the cut boundary so
    /// truncation never leaves a synthetic `U+FFFD`, and appending a truncation marker if more
    /// bytes were written.
    pub(super) fn read_head_capped(&self, max_bytes: usize) -> String {
        #[cfg(unix)]
        let mut buf = read_at_up_to(&self.file, 0, max_bytes.saturating_add(1));
        #[cfg(not(unix))]
        let mut buf = {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let mut f = match self.file.try_clone() {
                Ok(f) => f,
                Err(_) => return String::new(),
            };
            if f.seek(SeekFrom::Start(0)).is_err() {
                return String::new();
            }
            let mut b = Vec::new();
            let _ = f
                .take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut b);
            b
        };
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
        }
        let slice = if truncated {
            trim_trailing_incomplete_utf8(&buf)
        } else {
            &buf
        };
        let mut text = String::from_utf8_lossy(slice).into_owned();
        if truncated {
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push_str("… (output truncated)");
        }
        text
    }

    /// Read at most the LAST `max_bytes` without mutating the shared file offset (`pread` from
    /// `len - max_bytes` on Unix), since the final error lines on stderr matter most.
    pub(super) fn read_tail_capped(&self, max_bytes: usize) -> String {
        let len = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(max_bytes as u64);
        let truncated = start > 0;
        #[cfg(unix)]
        let buf = read_at_up_to(&self.file, start, max_bytes);
        #[cfg(not(unix))]
        let buf = {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let mut f = match self.file.try_clone() {
                Ok(f) => f,
                Err(_) => return String::new(),
            };
            if f.seek(SeekFrom::Start(start)).is_err() {
                return String::new();
            }
            let mut b = Vec::new();
            let _ = f.take(max_bytes as u64).read_to_end(&mut b);
            b
        };
        let slice = if truncated {
            trim_leading_utf8_continuations(&buf)
        } else {
            &buf
        };
        let text = String::from_utf8_lossy(slice);
        if truncated {
            format!("… (earlier stderr omitted)\n{text}")
        } else {
            text.into_owned()
        }
    }
}

/// Drop a trailing incomplete UTF-8 sequence created by truncating raw bytes at an arbitrary byte
/// boundary (at most 3 bytes), preserving any genuine invalid UTF-8 earlier in the slice.
pub(super) fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
    let mut i = bytes.len();
    let min_i = bytes.len().saturating_sub(3);
    while i > min_i && (bytes[i - 1] & 0b1100_0000) == 0b1000_0000 {
        i -= 1;
    }
    if i > 0 {
        let lead = i - 1;
        if let Err(e) = std::str::from_utf8(&bytes[lead..]) {
            if e.valid_up_to() == 0 && e.error_len().is_none() {
                return &bytes[..lead];
            }
        }
    }
    bytes
}

/// Drop leading UTF-8 continuation bytes (`10xxxxxx`, at most 3 bytes) created by slicing into the
/// middle of a multi-byte character when reading a file tail. Note that without scanning from byte
/// 0 this can unavoidably also drop up to 3 genuine stray continuation bytes if invalid UTF-8
/// happens to sit right at the tail cut boundary.
fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut skip = 0;
    while skip < bytes.len().min(3) && (bytes[skip] & 0b1100_0000) == 0b1000_0000 {
        skip += 1;
    }
    &bytes[skip..]
}

#[cfg(not(unix))]
impl Drop for MutationCaptureFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) fn format_action_control_reply(
    label: &str,
    result: &Result<String, String>,
) -> CommandReply {
    match result {
        Ok(stdout) => {
            let trimmed = stdout.trim();
            if trimmed.is_empty() {
                CommandReply::ok(format!("{label}: ok"), None)
            } else if trimmed.contains('\n') {
                CommandReply::ok(
                    format!("{label}:\n{}", cap_prune_preview_output(trimmed)),
                    None,
                )
            } else {
                CommandReply::ok(format!("{label}: {trimmed}"), None)
            }
        }
        Err(err) => {
            let trimmed = err.trim();
            if trimmed.starts_with(label) {
                CommandReply::err(trimmed)
            } else {
                CommandReply::err(format!("{label}: {trimmed}"))
            }
        }
    }
}

/// Run an `agent` action command according to its [`ActionExecMode`]:
/// - `BoundedRead` (dry-run prune) uses the bounded 15 s `run_view_process` path (`V3`).
/// - `Mutation` (real prune, backup, approve/deny, task/decision/friction, remote SSH) redirects
///   stdout/stderr to private unlinked temp files (zero `SIGPIPE`/`EPIPE` on wall exit, zero
///   blocking on a daemonized `ssh ControlPersist` grandchild holding stderr open, zero reader
///   threads), never gets SIGKILLed at 15 s, and is never signalled on wall shutdown. Only on the
///   10-minute safety ceiling does it send `SIGTERM` first with a grace period, then `SIGKILL` the
///   whole process group (even if the leader exited early leaving children behind), reap the
///   leader, and report `"interrupted, state unknown"` (`A1`).
pub(super) fn run_action_process(
    cli: &ManagerAgentCli,
    args: &[String],
    label: &str,
    mode: ActionExecMode,
    shutdown_cancel: &AtomicBool,
) -> Result<String, String> {
    match mode {
        ActionExecMode::BoundedRead { timeout } => {
            let no_cancel = AtomicBool::new(false);
            let (ok, stdout, stderr) =
                run_view_process(cli, args, label, timeout, &no_cancel, shutdown_cancel)?;
            if ok {
                Ok(stdout)
            } else {
                let why = if !stderr.trim().is_empty() {
                    stderr.trim()
                } else if !stdout.trim().is_empty() {
                    stdout.trim()
                } else {
                    "agent command failed"
                };
                Err(why.to_string())
            }
        }
        ActionExecMode::Mutation {
            timeout,
            term_grace,
        } => {
            let Some(agent) = cli.agent.as_deref() else {
                return Err("no agent binary configured".to_string());
            };
            let out_cap = MutationCaptureFile::create("out")
                .map_err(|e| format!("{label}: could not create stdout temp file: {e}"))?;
            let err_cap = MutationCaptureFile::create("err")
                .map_err(|e| format!("{label}: could not create stderr temp file: {e}"))?;
            let child_stdout = out_cap
                .stdio_for_child()
                .map_err(|e| format!("{label}: could not clone stdout temp file: {e}"))?;
            let child_stderr = err_cap
                .stdio_for_child()
                .map_err(|e| format!("{label}: could not clone stderr temp file: {e}"))?;

            let mut cmd = Process::new(agent);
            cmd.args(&cli.prefix_args)
                .args(args)
                .env("NO_COLOR", "1")
                .stdin(Stdio::null())
                .stdout(child_stdout)
                .stderr(child_stderr);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                cmd.process_group(0);
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("couldn't run {}: {e}", agent.display()))?;
            let child_pid = child.id();

            let start = Instant::now();
            loop {
                #[cfg(unix)]
                let exited = match child_exited_without_reaping(child_pid) {
                    Ok(done) => done,
                    Err(e) => {
                        if e.raw_os_error() == Some(libc::ECHILD) {
                            return Err(format!("{label} wait failed: {e}"));
                        }
                        let _ =
                            terminate_and_reap_mutation_child(&mut child, child_pid, term_grace);
                        return Err(format!("{label} wait failed: {e}"));
                    }
                };
                #[cfg(not(unix))]
                let mut reaped_status: Option<std::process::ExitStatus> = None;
                #[cfg(not(unix))]
                let exited = match child.try_wait() {
                    Ok(Some(status)) => {
                        reaped_status = Some(status);
                        true
                    }
                    Ok(None) => false,
                    Err(e) => {
                        let _ =
                            terminate_and_reap_mutation_child(&mut child, child_pid, term_grace);
                        return Err(format!("{label} wait failed: {e}"));
                    }
                };
                if exited {
                    #[cfg(unix)]
                    let status = child
                        .wait()
                        .map_err(|e| format!("{label} reap failed: {e}"))?;
                    #[cfg(not(unix))]
                    let status = reaped_status.expect("exited non-unix child has status");
                    let stdout = out_cap.read_head_capped(MAX_PRUNE_PREVIEW_BYTES);
                    let stderr = err_cap.read_tail_capped(MAX_PRUNE_PREVIEW_BYTES);
                    if status.success() {
                        return Ok(stdout);
                    }
                    let why = if !stderr.trim().is_empty() {
                        stderr.trim()
                    } else if !stdout.trim().is_empty() {
                        stdout.trim()
                    } else {
                        "agent command failed"
                    };
                    return Err(why.to_string());
                }
                if start.elapsed() >= timeout {
                    if let Err(e) =
                        terminate_and_reap_mutation_child(&mut child, child_pid, term_grace)
                    {
                        return Err(format!(
                            "{label}: timed out after {} (terminate failed: {e}; state unknown)",
                            format_timeout_duration(timeout)
                        ));
                    }
                    return Err(format!(
                        "{label}: timed out after {} (interrupted, state unknown)",
                        format_timeout_duration(timeout)
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[cfg(unix)]
fn signal_process_group(pid: u32, sig: libc::c_int) {
    if let Ok(pgid) = libc::pid_t::try_from(pid) {
        if pgid > 0 {
            // SAFETY: `pgid > 0` is the child's own process group created via
            // `CommandExt::process_group(0)` and is still un-reaped (live or zombie via
            // `WNOWAIT`), so the PID/PGID cannot have been reused; sending `sig` to `-pgid`
            // signals only that child and any descendants still in its process group.
            unsafe {
                let _ = libc::kill(-pgid, sig);
            }
        }
    }
}

#[cfg(unix)]
pub(super) fn kill_process_group(pid: u32) {
    signal_process_group(pid, libc::SIGKILL);
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

#[cfg(target_os = "macos")]
pub(super) fn other_live_in_process_group(pgid: u32) -> Option<bool> {
    extern "C" {
        fn proc_listpgrppids(
            pgrp: libc::pid_t,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    let pg = libc::pid_t::try_from(pgid).ok()?;
    if pg <= 0 {
        return None;
    }
    let mut pids = [0 as libc::pid_t; 16];
    let buf_bytes = libc::c_int::try_from(std::mem::size_of_val(&pids)).ok()?;
    // SAFETY: `pids` is a valid aligned writable buffer of `buf_bytes` bytes;
    // `proc_listpgrppids` writes at most `buf_bytes` bytes and returns a COUNT of `pid_t`s (it
    // already divides `proc_listpids`'s byte count by `sizeof(int)`), listing the unreaped
    // zombie leader as well as any live descendants. On failure `libproc` returns `0` with
    // `errno != 0` (never `-1`), and a valid query on an unreaped `WNOWAIT` leader returns
    // `n >= 1`, so `n <= 0` (including `n == 0` with `errno != 0`) is treated as unknown (`None`).
    let (n, err) = unsafe {
        *libc::__error() = 0;
        let n = proc_listpgrppids(pg, pids.as_mut_ptr().cast(), buf_bytes);
        (n, *libc::__error())
    };
    if n <= 0 {
        let _ = err;
        return None;
    }
    let count = n as usize;
    let has_other = pids[..count.min(pids.len())]
        .iter()
        .any(|&p| p > 0 && p != pg);
    Some(has_other || count > pids.len())
}

#[cfg(target_os = "linux")]
pub(super) fn other_live_in_process_group(pgid: u32) -> Option<bool> {
    let pg = i64::from(pgid);
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_num) = name.to_str().and_then(|s| s.parse::<i64>().ok()) else {
            continue;
        };
        if pid_num == pg {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            continue;
        };
        let mut fields = after_comm.split_whitespace();
        let _state = fields.next();
        let _ppid = fields.next();
        if let Some(pgrp) = fields.next().and_then(|s| s.parse::<i64>().ok()) {
            if pgrp == pg {
                return Some(true);
            }
        }
    }
    Some(false)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub(super) fn other_live_in_process_group(_pgid: u32) -> Option<bool> {
    None
}

/// Minimum interval between process-group membership polls during the `SIGTERM` grace window once
/// the leader has exited, keeping `/proc` walks on Linux at <= 10 Hz while still allowing an
/// immediate first check when the leader exits.
#[cfg(unix)]
const MUTATION_GROUP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Gracefully interrupt an in-flight mutating action that exceeded its safety ceiling (`A1`):
/// verify the leader is still an un-reaped child via `WNOWAIT` (if `ECHILD`, fail without
/// signalling `-pgid`), send `SIGTERM` to the entire process group first, wait up to `grace`
/// (ending early as soon as both the leader and every descendant in `-pgid` have exited), then
/// `SIGKILL` `-pgid` while `child` is still un-reaped (`pgid` reserved) and reap the leader.
pub(super) fn terminate_and_reap_mutation_child(
    child: &mut std::process::Child,
    pid: u32,
    grace: Duration,
) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        // Confirm `pid` is still our un-reaped child before signalling `-pgid`. On `ECHILD`,
        // `pgid` is no longer reserved by this child and MUST NOT be signalled.
        if let Err(e) = child_exited_without_reaping(pid) {
            if e.raw_os_error() == Some(libc::ECHILD) {
                return Err(e);
            }
        }
        signal_process_group(pid, libc::SIGTERM);
        let deadline = Instant::now() + grace;
        let mut last_group_poll: Option<Instant> = None;
        while Instant::now() < deadline {
            match child_exited_without_reaping(pid) {
                Ok(true) => {
                    let due =
                        last_group_poll.is_none_or(|t| t.elapsed() >= MUTATION_GROUP_POLL_INTERVAL);
                    if due {
                        last_group_poll = Some(Instant::now());
                        if other_live_in_process_group(pid) == Some(false) {
                            break;
                        }
                    }
                }
                Ok(false) => {}
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => return Err(e),
                Err(_) => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        // Always SIGKILL the whole process group while `child` is still un-reaped (`WNOWAIT`),
        // so lingering descendants (e.g. `ssh` children whose leader exited) cannot survive.
        if let Err(e) = child_exited_without_reaping(pid) {
            if e.raw_os_error() == Some(libc::ECHILD) {
                return Err(e);
            }
        }
        kill_process_group(pid);
    }
    #[cfg(not(unix))]
    let _ = (pid, grace);
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

#[cfg(unix)]
pub(super) fn child_exited_without_reaping(pid: u32) -> Result<bool, std::io::Error> {
    let raw_pid = libc::id_t::from(pid);
    // SAFETY: `libc::siginfo_t` is a plain C struct; zero-initializing it satisfies POSIX's
    // requirement to clear `si_signo`/`si_pid` before a `WNOHANG` `waitid` call.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `raw_pid` names our direct child process and `&mut info` is a valid, aligned
    // `siginfo_t`; `WNOWAIT` inspects exit state without reaping so the child's PID and PGID
    // remain reserved until `child.wait()` reaps it.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            raw_pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        Ok(info.si_signo != 0)
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(err)
        }
    }
}
