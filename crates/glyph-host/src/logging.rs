//! Persistent Stage session logging, panic crash-report hook, and private XDG state directory.
//!
//! Zero background threads, zero polling timers:
//! - Tees `tracing_subscriber` output to `stderr` (preserving terminal formatting) and a plain
//!   non-ANSI log file (`$XDG_STATE_HOME/glyph-stage/stage-<ns>.log` by default, `0o700` dir,
//!   `0o600` file, single-step boot rotation `> 5 MiB` -> `.log.1`, opt-out via
//!   `--stage-log none` or `GLYPH_STAGE_LOG=none`).
//! - Installs a panic hook that preserves `"Broken pipe"` suppression, captures
//!   `Backtrace::force_capture()`, appends the crash report to the active session log, and writes
//!   it atomically to `<state_dir>/last-crash-<ns>.log` before delegating to the default hook.

use std::backtrace::Backtrace;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// The log filter when neither `GLYPH_TRACE` nor `RUST_LOG` is set. A record's target is its
/// crate's module path, so a crate not named here is off.
const DEFAULT_LOG_FILTER: &str = "glyph_host=info,glyph_wm=info,glyph_port=info,glyph_ui=info,\
glyph_compose=info,glyph_wayland=info,glyph_text=info,glyph_gpu=info,glyph_scene_data=info,\
glyph_layout=info,glyph_library=info,agent_scene=info,glyph_engine=info,wgpu=info,naga=warn";

/// Single-step boot rotation threshold (`5 MiB`) for persistent Stage session logs.
pub const MAX_STAGE_LOG_BYTES: u64 = 5 * 1024 * 1024;

static CRASH_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Active Stage logging paths initialized at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageLogSession {
    /// Active persistent session log path (`None` if disabled or file open failed).
    pub log_path: Option<PathBuf>,
    /// Atomic last-crash report path (`<state_dir>/last-crash-<ns>.log`).
    pub crash_path: PathBuf,
}

/// Resolve the platform-aware Stage persistent state directory (`$XDG_STATE_HOME/glyph-stage`,
/// else `$HOME/Library/Application Support/glyph-stage` on macOS or
/// `$HOME/.local/state/glyph-stage` on Unix), returning `None` when neither env var is set.
#[must_use]
pub fn stage_state_dir_for_platform(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
    is_macos: bool,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_state_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("glyph-stage"));
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        let base = PathBuf::from(home_dir);
        if is_macos {
            return Some(
                base.join("Library")
                    .join("Application Support")
                    .join("glyph-stage"),
            );
        }
        return Some(base.join(".local").join("state").join("glyph-stage"));
    }
    None
}

/// Resolve the shared Stage XDG state directory (`$XDG_STATE_HOME/glyph-stage`, falling back to
/// `$HOME/.local/state/glyph-stage` on Linux or `$HOME/Library/Application Support/glyph-stage`
/// on macOS, then `<temp_dir>/glyph-stage`).
///
/// Shared by Stage session logs, crash reports, per-app launcher stderr logs, and browser profiles.
#[must_use]
pub fn stage_state_dir() -> PathBuf {
    stage_state_dir_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Parameterized counterpart to [`stage_state_dir`] for deterministic tests.
#[must_use]
pub fn stage_state_dir_from(xdg_state_home: Option<&OsStr>, home: Option<&OsStr>) -> PathBuf {
    stage_state_dir_for_platform(xdg_state_home, home, cfg!(target_os = "macos"))
        .unwrap_or_else(|| std::env::temp_dir().join("glyph-stage"))
}

/// Ensure `dir` exists as a private non-symlink directory (`0o700` on Unix).
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing symlink state directory: {}", dir.display()),
            ));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("state path is not a directory: {}", dir.display()),
            ));
        }
    } else {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Ensure [`stage_state_dir`] exists with `0o700` permissions and return its path.
pub fn ensure_stage_state_dir() -> io::Result<PathBuf> {
    let dir = stage_state_dir();
    ensure_private_dir(&dir)?;
    Ok(dir)
}

/// Sanitize a Stage namespace string into a safe ASCII filename component.
#[must_use]
pub fn sanitize_namespace(ns: &str) -> String {
    let mut out = String::with_capacity(ns.len().min(64));
    for ch in ns.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "rs-stage".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_disabled_log_token(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "none" | "off" | "0"
    )
}

/// Resolve the persistent Stage session log path using precedence:
/// 1. Explicit `--stage-log <PATH>` (`none` disables)
/// 2. `GLYPH_STAGE_LOG` environment variable (`none` disables)
/// 3. Default `<stage_state_dir>/stage-<sanitized_ns>.log`
#[must_use]
pub fn resolve_stage_log_path(ns: &str, explicit_path: Option<&Path>) -> Option<PathBuf> {
    let env_val = std::env::var_os("GLYPH_STAGE_LOG");
    resolve_stage_log_path_from(ns, explicit_path, env_val.as_deref(), &stage_state_dir())
}

/// Parameterized counterpart to [`resolve_stage_log_path`] for deterministic tests.
#[must_use]
pub fn resolve_stage_log_path_from(
    ns: &str,
    explicit_path: Option<&Path>,
    env_val: Option<&OsStr>,
    state_dir: &Path,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit_path {
        if explicit.to_str().is_some_and(is_disabled_log_token) {
            return None;
        }
        if !explicit.as_os_str().is_empty() {
            return Some(explicit.to_path_buf());
        }
    }
    if let Some(env_raw) = env_val.filter(|v| !v.is_empty()) {
        if env_raw.to_str().is_some_and(is_disabled_log_token) {
            return None;
        }
        return Some(PathBuf::from(env_raw));
    }
    Some(state_dir.join(format!("stage-{}.log", sanitize_namespace(ns))))
}

/// Return the atomic last-crash report path inside `state_dir` (`last-crash-<ns>.log`).
#[must_use]
pub fn crash_log_path_in(state_dir: &Path, ns: &str) -> PathBuf {
    state_dir.join(format!("last-crash-{}.log", sanitize_namespace(ns)))
}

/// Return the default atomic last-crash report path (`<stage_state_dir>/last-crash-<ns>.log`).
#[must_use]
pub fn crash_log_path(ns: &str) -> PathBuf {
    crash_log_path_in(&stage_state_dir(), ns)
}

/// Compute the single-step rotated backup path (`<path>.1`).
#[must_use]
pub fn rotated_backup_path(path: &Path) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

/// Single-step boot rotation: if `path` is a regular file larger than `max_bytes`, rename it to
/// `<path>.1` (overwriting any previous `.1`). Refuses symlinks.
pub fn rotate_log_if_oversized(path: &Path, max_bytes: u64) -> io::Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing symlink log file: {}", path.display()),
        ));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("log path is not a regular file: {}", path.display()),
        ));
    }
    if meta.len() > max_bytes {
        let backup = rotated_backup_path(path);
        if let Ok(bmeta) = std::fs::symlink_metadata(&backup) {
            if bmeta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("rotation backup path is a directory: {}", backup.display()),
                ));
            }
        }
        std::fs::rename(path, &backup)?;
        return Ok(true);
    }
    Ok(false)
}

fn ensure_parent_dir_for_log(path: &Path, private_state_dir: Option<&Path>) -> io::Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    if private_state_dir.is_some_and(|sd| parent == sd || parent.starts_with(sd)) {
        return ensure_private_dir(parent);
    }
    if let Ok(meta) = std::fs::symlink_metadata(parent) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing symlink log parent directory: {}",
                    parent.display()
                ),
            ));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("log parent path is not a directory: {}", parent.display()),
            ));
        }
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)
}

/// Open (and rotate if `> max_bytes`) a private `0o600` non-symlink append-only log file.
pub fn open_private_log_file(
    path: &Path,
    max_bytes: u64,
    private_state_dir: Option<&Path>,
) -> io::Result<File> {
    ensure_parent_dir_for_log(path, private_state_dir)?;
    let _ = rotate_log_if_oversized(path, max_bytes)?;

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Pure formatter for Stage panic crash reports (used by [`install_stage_panic_hook`] and tests).
#[must_use]
pub fn format_panic_report_parts(
    timestamp_rfc3339: &str,
    pid: u32,
    thread_name: &str,
    location: Option<(&str, u32, u32)>,
    payload: &str,
    backtrace: &str,
) -> String {
    let loc = match location {
        Some((file, line, col)) => format!("{file}:{line}:{col}"),
        None => "<unknown location>".to_owned(),
    };
    format!(
        "=== GLYPH STAGE PANIC ===\n\
         timestamp: {timestamp_rfc3339}\n\
         pid:       {pid}\n\
         thread:    {thread_name}\n\
         location:  {loc}\n\
         message:   {payload}\n\
         backtrace:\n{backtrace}\n\
         === END GLYPH STAGE PANIC ===\n"
    )
}

/// Format a [`PanicHookInfo`] + captured [`Backtrace`] into a persistent plain-text crash report.
#[must_use]
pub fn format_panic_report(info: &PanicHookInfo<'_>, backtrace: &Backtrace) -> String {
    let now = chrono::Utc::now().to_rfc3339();
    let pid = std::process::id();
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>");
    let location = info.location().map(|l| (l.file(), l.line(), l.column()));
    let payload = panic_payload_str(info).unwrap_or("<non-string panic payload>");
    let bt_str = format!("{backtrace}");
    format_panic_report_parts(&now, pid, thread_name, location, payload, &bt_str)
}

fn panic_payload_str<'a>(info: &'a PanicHookInfo<'_>) -> Option<&'a str> {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        Some(*s)
    } else {
        info.payload().downcast_ref::<String>().map(String::as_str)
    }
}

/// Write `report` atomically to `crash_path` (`0o600`, `O_NOFOLLOW`, tmp-file + rename).
pub fn write_crash_report_atomic(
    crash_path: &Path,
    report: &str,
    private_state_dir: Option<&Path>,
) -> io::Result<()> {
    ensure_parent_dir_for_log(crash_path, private_state_dir)?;
    if let Ok(meta) = std::fs::symlink_metadata(crash_path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing symlink crash report path: {}",
                    crash_path.display()
                ),
            ));
        }
    }
    let base_name = crash_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid crash report path"))?;
    let seq = CRASH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path =
        crash_path.with_file_name(format!("{base_name}.tmp.{}.{seq}", std::process::id()));

    let write_res: io::Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(report.as_bytes())?;
        f.flush()?;
        let _ = f.sync_data();
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, crash_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn append_crash_report(session_log: &Path, report: &str) {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    if let Ok(mut f) = opts.open(session_log) {
        let _ = f.write_all(report.as_bytes());
        let _ = f.flush();
    }
}

/// Install the Stage panic hook:
/// - preserves silent `exit(0)` on `"Broken pipe"` / `"os error 32"`;
/// - captures `Backtrace::force_capture()` and persists the report both to `session_log_path`
///   (if active) and atomically to `crash_path` (`last-crash-<ns>.log`);
/// - delegates to the previously registered default hook.
pub fn install_stage_panic_hook(session_log_path: Option<PathBuf>, crash_path: PathBuf) {
    let state_dir = stage_state_dir();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(msg) = panic_payload_str(info) {
            if msg.contains("Broken pipe") || msg.contains("os error 32") {
                std::process::exit(0);
            }
        }
        let bt = Backtrace::force_capture();
        let report = format_panic_report(info, &bt);
        if let Some(ref log_path) = session_log_path {
            append_crash_report(log_path, &report);
        }
        let _ = write_crash_report_atomic(&crash_path, &report, Some(&state_dir));
        prev_hook(info);
    }));
}

#[derive(Clone)]
struct FileMakeWriter {
    file: Arc<Mutex<File>>,
}

impl FileMakeWriter {
    fn new(file: File) -> Self {
        Self {
            file: Arc::new(Mutex::new(file)),
        }
    }
}

struct LockedFileWriter<'a> {
    guard: MutexGuard<'a, File>,
}

impl Write for LockedFileWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.guard.flush()
    }
}

impl<'a> MakeWriter<'a> for FileMakeWriter {
    type Writer = LockedFileWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LockedFileWriter {
            guard: self.file.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }
}

/// Initialize Stage's persistent session logger + crash hook.
///
/// Tees `tracing_subscriber` output to `stderr` and the resolved plain non-ANSI log file
/// (`--stage-log <PATH>` > `GLYPH_STAGE_LOG` > `$XDG_STATE_HOME/glyph-stage/stage-<ns>.log`).
/// Safe to call once at Stage startup; falls back gracefully to `stderr`-only if file opening fails.
pub fn init_stage_logging(ns: &str, explicit_path: Option<&Path>) -> StageLogSession {
    let state_dir = stage_state_dir();
    let crash_path = crash_log_path_in(&state_dir, ns);
    let requested_log_path = resolve_stage_log_path(ns, explicit_path);

    let (active_log_path, file_writer) = match requested_log_path {
        Some(path) => match open_private_log_file(&path, MAX_STAGE_LOG_BYTES, Some(&state_dir)) {
            Ok(file) => (Some(path), Some(FileMakeWriter::new(file))),
            Err(err) => {
                eprintln!(
                    "warn: glyph-host: could not open Stage log '{}': {err} (continuing with stderr only)",
                    path.display()
                );
                (None, None)
            }
        },
        None => (None, None),
    };

    install_stage_panic_hook(active_log_path.clone(), crash_path.clone());

    let env_filter = EnvFilter::try_from_env("GLYPH_TRACE")
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_span_events(FmtSpan::CLOSE);

    let file_layer = file_writer.map(|writer| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(writer)
            .with_span_events(FmtSpan::CLOSE)
    });

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(stderr_layer)
        .with(file_layer)
        .try_init();

    tracing::info!(
        target: "glyph_host::logging",
        pid = std::process::id(),
        ns,
        log_path = active_log_path
            .as_deref()
            .map(|p| p.display().to_string())
            .as_deref()
            .unwrap_or("disabled"),
        crash_path = %crash_path.display(),
        "Stage session logging initialized"
    );

    StageLogSession {
        log_path: active_log_path,
        crash_path,
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "glyph-stage-log-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn state_dir_and_log_path_precedence() {
        let xdg = stage_state_dir_from(
            Some(OsStr::new("/tmp/xdg-state")),
            Some(OsStr::new("/tmp/test-user")),
        );
        assert_eq!(xdg, PathBuf::from("/tmp/xdg-state/glyph-stage"));

        let fallback_linux =
            stage_state_dir_for_platform(None, Some(OsStr::new("/tmp/test-user")), false);
        assert_eq!(
            fallback_linux,
            Some(PathBuf::from("/tmp/test-user/.local/state/glyph-stage"))
        );
        let fallback_macos =
            stage_state_dir_for_platform(None, Some(OsStr::new("/tmp/test-user")), true);
        assert_eq!(
            fallback_macos,
            Some(PathBuf::from(
                "/tmp/test-user/Library/Application Support/glyph-stage"
            ))
        );

        let state = PathBuf::from("/tmp/state/glyph-stage");
        // Default path sanitizes namespace.
        assert_eq!(
            resolve_stage_log_path_from("my/weird ns!", None, None, &state),
            Some(state.join("stage-my_weird_ns.log"))
        );
        // Env opt-out disables logging.
        assert_eq!(
            resolve_stage_log_path_from("rs-stage", None, Some(OsStr::new("none")), &state),
            None
        );
        // Env explicit path overrides default.
        assert_eq!(
            resolve_stage_log_path_from("rs-stage", None, Some(OsStr::new("/tmp/env.log")), &state),
            Some(PathBuf::from("/tmp/env.log"))
        );
        // CLI explicit path overrides env.
        assert_eq!(
            resolve_stage_log_path_from(
                "rs-stage",
                Some(Path::new("/tmp/cli.log")),
                Some(OsStr::new("none")),
                &state
            ),
            Some(PathBuf::from("/tmp/cli.log"))
        );
        // CLI `none` disables even when env is set.
        assert_eq!(
            resolve_stage_log_path_from(
                "rs-stage",
                Some(Path::new("none")),
                Some(OsStr::new("/tmp/env.log")),
                &state
            ),
            None
        );
    }

    #[test]
    fn open_private_log_sets_permissions_and_rotates_when_oversized() {
        let tmp = TempDir::new("rotate");
        let state_dir = tmp.path.join("glyph-stage");
        let log_path = state_dir.join("stage-test.log");

        // Initial creation enforces 0o700 dir and 0o600 file.
        {
            let mut f = open_private_log_file(&log_path, 64, Some(&state_dir))
                .expect("open initial private log");
            writeln!(f, "{}", "a".repeat(80)).expect("write > 64 bytes");
        }
        #[cfg(unix)]
        {
            let dir_mode = std::fs::metadata(&state_dir)
                .expect("state dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "state dir must be 0o700");

            let file_mode = std::fs::metadata(&log_path)
                .expect("log file meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "session log file must be 0o600");
        }

        // Re-opening at next boot rotates > 64 B file to .log.1 and opens a fresh file.
        {
            let mut f = open_private_log_file(&log_path, 64, Some(&state_dir))
                .expect("reopen with rotation");
            writeln!(f, "fresh-boot").expect("write fresh boot line");
        }
        let backup = rotated_backup_path(&log_path);
        assert!(backup.is_file(), "rotated backup .log.1 must exist");
        let backup_body = std::fs::read_to_string(&backup).expect("read backup");
        assert!(backup_body.contains(&"a".repeat(80)));
        let fresh_body = std::fs::read_to_string(&log_path).expect("read fresh log");
        assert_eq!(fresh_body.trim(), "fresh-boot");
    }

    #[cfg(unix)]
    #[test]
    fn open_private_log_rejects_symlink_leaf() {
        let tmp = TempDir::new("symlink");
        let state_dir = tmp.path.join("glyph-stage");
        ensure_private_dir(&state_dir).expect("create state dir");
        let real = tmp.path.join("target.log");
        std::fs::write(&real, "keep").expect("write target");
        let link = state_dir.join("stage-link.log");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");

        let err = open_private_log_file(&link, MAX_STAGE_LOG_BYTES, Some(&state_dir))
            .expect_err("symlink log leaf must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn crash_report_formatting_and_atomic_write_permissions() {
        let tmp = TempDir::new("crash");
        let state_dir = tmp.path.join("glyph-stage");
        let crash_path = crash_log_path_in(&state_dir, "rs-stage");

        let report = format_panic_report_parts(
            "2026-12-14T00:00:00Z",
            4242,
            "main",
            Some(("crates/glyph-host/src/app.rs", 123, 9)),
            "boom: test panic",
            "   0: glyph_host::test_frame",
        );
        assert!(report.contains("=== GLYPH STAGE PANIC ==="));
        assert!(report.contains("pid:       4242"));
        assert!(report.contains("thread:    main"));
        assert!(report.contains("location:  crates/glyph-host/src/app.rs:123:9"));
        assert!(report.contains("message:   boom: test panic"));
        assert!(report.contains("0: glyph_host::test_frame"));

        write_crash_report_atomic(&crash_path, &report, Some(&state_dir))
            .expect("atomic crash report write");
        let on_disk = std::fs::read_to_string(&crash_path).expect("read crash report");
        assert_eq!(on_disk, report);
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&crash_path)
                .expect("crash report meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "crash report must be 0o600");
        }
    }
}
