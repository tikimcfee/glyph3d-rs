//! Lazy-loaded, mtime-validated write-through application launcher cache, nested app isolation
//! profiles, shell-like command line parsing, and tracked child process registry.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::providers::terminal::nested_wayland_terminal_env;

/// Current on-disk schema version for [`LauncherCacheFile`].
pub const LAUNCHER_CACHE_VERSION: u32 = 1;

/// Upper bound on a launcher cache JSON file read (8 MiB) to guard against FIFOs/OOM.
pub const MAX_CACHE_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Upper bound on an individual `.desktop` or `Info.plist` file read during scanning (512 KiB).
const MAX_ENTRY_FILE_BYTES: u64 = 512 * 1024;

/// Stale temporary sibling age threshold swept opportunistically on cache load.
const STALE_TMP_AGE: Duration = Duration::from_secs(300);

/// Maximum number of per-app stdout/stderr log files retained in the app log directory.
pub const MAX_APP_LOG_FILES: usize = 32;

/// Maximum trailing bytes read from a child app's log file when reporting an early or failed exit.
const MAX_STDERR_TAIL_BYTES: usize = 2048;

/// Child exits occurring within this window are treated as early exits and include a stderr tail.
const EARLY_EXIT_THRESHOLD_MS: u64 = 5_000;

/// Cap on buffered `ExitedApp` records waiting for the host to drain via [`AppLauncher::reap`].
const MAX_PENDING_EXITS: usize = 64;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static APP_LOG_SEQ: AtomicU64 = AtomicU64::new(0);

/// One launchable desktop application discovered from OS application directories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    /// Stable deduplication ID (`.desktop` basename on Linux, `.app` directory name on macOS).
    pub id: String,
    /// Display name shown in the command palette and `ListApps`.
    pub name: String,
    /// Optional generic descriptor (e.g. `"Web Browser"`).
    pub generic_name: Option<String>,
    /// Pre-parsed executable + arguments (freedesktop field codes stripped).
    pub exec: Vec<String>,
    /// Optional searchable keywords from the application manifest.
    pub keywords: Vec<String>,
    /// Whether the entry requested a terminal emulator (`Terminal=true`).
    pub terminal: bool,
    /// Source `.desktop` file or `.app` bundle path on disk.
    pub source_path: Option<PathBuf>,
    /// Optional working directory from freedesktop `Path=`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<PathBuf>,
}

/// Snapshot metadata for one child process launched and tracked by this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedAppInfo {
    pub pid: u32,
    pub name: String,
    pub argv: Vec<String>,
    pub launched_at_unix_ms: u64,
    pub isolated_profile: Option<PathBuf>,
    /// Private `0o600` log file capturing this child's stdout and stderr (`None` if fallback to null).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<PathBuf>,
    /// `true` after `SIGTERM` was delivered and the child has not yet exited (a second `KillApp`
    /// escalates to `SIGKILL`).
    #[serde(default)]
    pub terminating: bool,
}

/// Diagnostic summary returned when a tracked child process exits and is reaped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitedApp {
    pub pid: u32,
    pub name: String,
    pub argv: Vec<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<PathBuf>,
    /// `true` when the host explicitly requested termination via `KillApp`.
    #[serde(default)]
    pub terminated_by_host: bool,
}

impl ExitedApp {
    /// `true` when the app exited abnormally (non-zero status or fatal signal) without being
    /// terminated by the host.
    #[must_use]
    pub fn is_unexpected_failure(&self) -> bool {
        !self.terminated_by_host && (self.exit_code != Some(0) || self.signal.is_some())
    }

    /// Compact single-line status descriptor (e.g. `"exit 1"` or `"signal 11"`).
    #[must_use]
    pub fn status_label(&self) -> String {
        if let Some(sig) = self.signal {
            format!("signal {sig}")
        } else if let Some(code) = self.exit_code {
            format!("exit {code}")
        } else {
            "exited".to_owned()
        }
    }

    /// Concise user-facing failure notice suitable for a HUD status pill (e.g.
    /// `"APP ERR: vscodium-electron (exit 1)"`).
    #[must_use]
    pub fn failure_notice(&self) -> String {
        format!("APP ERR: {} ({})", self.name, self.status_label())
    }
}

/// Result of isolating an app command line for nested Wayland execution: rewritten `argv`,
/// optional isolated profile directory, and any per-child environment overrides (e.g.
/// `VSCODIUM_ELECTRON_OZONE_PLATFORM=wayland` for AUR `*-electron` wrapper scripts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolatedLaunch {
    pub argv: Vec<String>,
    pub isolated_profile: Option<PathBuf>,
    pub extra_env: BTreeMap<String, Option<String>>,
}

/// On-disk write-through cache document (`apps-v1.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherCacheFile {
    pub version: u32,
    /// Top-level scan directory path -> modification timestamp (nanoseconds since UNIX epoch).
    pub dir_mtimes: BTreeMap<String, u64>,
    pub entries: Vec<AppEntry>,
}

impl LauncherCacheFile {
    /// Construct a v1 cache document.
    #[must_use]
    pub fn new(dir_mtimes: BTreeMap<String, u64>, entries: Vec<AppEntry>) -> Self {
        Self {
            version: LAUNCHER_CACHE_VERSION,
            dir_mtimes,
            entries,
        }
    }
}

/// JSON payload helper for `ControlCommand::ListApps`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAppsPayload {
    pub apps: Vec<AppEntry>,
    pub running: Vec<TrackedAppInfo>,
    pub cache_path: PathBuf,
    pub cache_hit: bool,
}

fn default_cache_path_with_env(
    xdg_cache_home: Option<&OsStr>,
    home: Option<&OsStr>,
    is_macos: bool,
) -> PathBuf {
    if let Some(xdg) = xdg_cache_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("glyph-stage").join("apps-v1.json");
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        let base = PathBuf::from(home);
        if is_macos {
            return base
                .join("Library")
                .join("Caches")
                .join("glyph-stage")
                .join("apps-v1.json");
        }
        return base.join(".cache").join("glyph-stage").join("apps-v1.json");
    }
    #[cfg(unix)]
    let fallback_dir = {
        let uid = local_sock::current_euid();
        PathBuf::from("/tmp").join(format!("glyph-stage-uid-{uid}"))
    };
    #[cfg(not(unix))]
    let fallback_dir = std::env::temp_dir().join("glyph-stage");
    fallback_dir.join("apps-v1.json")
}

/// Resolve the default launcher cache path:
/// `$XDG_CACHE_HOME/glyph-stage/apps-v1.json`, else `$HOME/.cache/glyph-stage/apps-v1.json`
/// (Linux) / `$HOME/Library/Caches/glyph-stage/apps-v1.json` (macOS), else
/// `/tmp/glyph-stage-uid-<euid>/apps-v1.json`.
#[must_use]
pub fn default_cache_path() -> PathBuf {
    let xdg = std::env::var_os("XDG_CACHE_HOME");
    let home = std::env::var_os("HOME");
    default_cache_path_with_env(xdg.as_deref(), home.as_deref(), cfg!(target_os = "macos"))
}

/// Default isolated browser/editor profile root derived from `cache_path`: `<cache_dir>/profiles`.
#[must_use]
pub fn default_profile_root(cache_path: &Path) -> PathBuf {
    match cache_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join("profiles"),
        None => PathBuf::from("profiles"),
    }
}

/// Persistent state-directory profile root for interactive Stage sessions so cache cleaners do
/// not wipe browser profiles: `$XDG_STATE_HOME/glyph-stage/profiles` (Linux) or
/// `$HOME/Library/Application Support/glyph-stage/profiles` (macOS), falling back to
/// [`default_profile_root`].
///
/// Note: profiles live under the state directory (named per binary basename, e.g. `firefox`,
/// `librewolf`, `chromium`) rather than under `$XDG_CACHE_HOME/glyph-stage/profiles`; any
/// earlier test profiles under the cache directory are left untouched and ignored.
#[must_use]
pub fn default_persistent_profile_root(cache_path: &Path) -> PathBuf {
    crate::logging::stage_state_dir_for_platform(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        cfg!(target_os = "macos"),
    )
    .map(|dir| dir.join("profiles"))
    .unwrap_or_else(|| default_profile_root(cache_path))
}

/// Default per-app stdout/stderr log directory derived from `cache_path`: `<cache_dir>/apps`.
#[must_use]
pub fn default_app_log_dir(cache_path: &Path) -> PathBuf {
    match cache_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join("apps"),
        None => PathBuf::from("apps"),
    }
}

/// Persistent state-directory root for per-app child stdout/stderr logs:
/// `$XDG_STATE_HOME/glyph-stage/apps` (Linux) or
/// `$HOME/Library/Application Support/glyph-stage/apps` (macOS), falling back to
/// [`default_app_log_dir`].
#[must_use]
pub fn default_persistent_app_log_dir(cache_path: &Path) -> PathBuf {
    crate::logging::stage_state_dir_for_platform(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        cfg!(target_os = "macos"),
    )
    .map(|dir| dir.join("apps"))
    .unwrap_or_else(|| default_app_log_dir(cache_path))
}

#[cfg(any(not(target_os = "macos"), test))]
fn default_scan_dirs_linux_with_env(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    xdg_data_dirs: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut raw = Vec::new();
    if let Some(xdg) = xdg_data_home.filter(|v| !v.is_empty()) {
        raw.push(PathBuf::from(xdg).join("applications"));
    } else if let Some(home) = home.filter(|v| !v.is_empty()) {
        raw.push(
            PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("applications"),
        );
    }
    if let Some(dirs) = xdg_data_dirs.filter(|v| !v.is_empty()) {
        for part in std::env::split_paths(dirs) {
            if !part.as_os_str().is_empty() {
                raw.push(part.join("applications"));
            }
        }
    }
    raw.push(PathBuf::from("/usr/local/share/applications"));
    raw.push(PathBuf::from("/usr/share/applications"));
    dedup_paths(raw)
}

#[cfg(any(target_os = "macos", test))]
fn default_scan_dirs_macos_with_env(home: Option<&OsStr>) -> Vec<PathBuf> {
    let mut raw = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
    ];
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        raw.push(PathBuf::from(home).join("Applications"));
    }
    dedup_paths(raw)
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}

/// Default OS application directories searched by [`AppLauncher`], in priority order.
#[must_use]
pub fn default_scan_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME");
    #[cfg(target_os = "macos")]
    {
        default_scan_dirs_macos_with_env(home.as_deref())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let xdg_data_home = std::env::var_os("XDG_DATA_HOME");
        let xdg_data_dirs = std::env::var_os("XDG_DATA_DIRS");
        default_scan_dirs_linux_with_env(
            xdg_data_home.as_deref(),
            home.as_deref(),
            xdg_data_dirs.as_deref(),
        )
    }
}

/// Shell-like command line parser supporting single quotes (`'...'`), double quotes (`"..."`),
/// and backslash escapes. Returns an explicit error on unclosed quotes or dangling escapes.
pub fn parse_command_line(input: &str) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Normal,
        Single,
        Double,
    }

    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut mode = Mode::Normal;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match mode {
            Mode::Normal => match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                '\'' => {
                    mode = Mode::Single;
                    in_token = true;
                }
                '"' => {
                    mode = Mode::Double;
                    in_token = true;
                }
                '\\' => {
                    let Some(next) = chars.next() else {
                        return Err("trailing backslash".to_owned());
                    };
                    cur.push(next);
                    in_token = true;
                }
                other => {
                    cur.push(other);
                    in_token = true;
                }
            },
            Mode::Single => {
                if ch == '\'' {
                    mode = Mode::Normal;
                } else {
                    cur.push(ch);
                }
            }
            Mode::Double => match ch {
                '"' => mode = Mode::Normal,
                '\\' => {
                    let Some(next) = chars.next() else {
                        return Err("unclosed double quote".to_owned());
                    };
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        cur.push(next);
                    } else {
                        cur.push('\\');
                        cur.push(next);
                    }
                }
                other => cur.push(other),
            },
        }
    }

    match mode {
        Mode::Single => return Err("unclosed single quote".to_owned()),
        Mode::Double => return Err("unclosed double quote".to_owned()),
        Mode::Normal => {}
    }

    if in_token {
        args.push(cur);
    }
    Ok(args)
}

/// Split a freedesktop `Exec=` line into argv, unquoting `"..."`, `'...'`, and `\` escapes,
/// converting `%%` -> `%`, and stripping freedesktop field codes (`%u`, `%U`, `%f`, `%F`,
/// `%i`, `%c`, `%k`). Tolerant of malformed lines (never panics).
#[must_use]
pub fn parse_desktop_exec(exec_value: &str) -> Vec<String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Normal,
        Single,
        Double,
    }

    let mut raw_tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut mode = Mode::Normal;
    let mut chars = exec_value.chars();

    while let Some(ch) = chars.next() {
        match mode {
            Mode::Normal => match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        raw_tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                '"' => {
                    mode = Mode::Double;
                    in_token = true;
                }
                '\'' => {
                    mode = Mode::Single;
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    } else {
                        cur.push('\\');
                    }
                    in_token = true;
                }
                other => {
                    cur.push(other);
                    in_token = true;
                }
            },
            Mode::Single => {
                if ch == '\'' {
                    mode = Mode::Normal;
                } else {
                    cur.push(ch);
                }
            }
            Mode::Double => match ch {
                '"' => mode = Mode::Normal,
                '\\' => {
                    if let Some(next) = chars.next() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            cur.push(next);
                        } else {
                            cur.push('\\');
                            cur.push(next);
                        }
                    }
                }
                other => cur.push(other),
            },
        }
    }
    if in_token {
        raw_tokens.push(cur);
    }

    let mut out = Vec::with_capacity(raw_tokens.len());
    for token in raw_tokens {
        let (expanded, stripped_field_code) = strip_desktop_field_codes(&token);
        if expanded.is_empty() && stripped_field_code {
            continue;
        }
        if !expanded.is_empty() || !stripped_field_code {
            out.push(expanded);
        }
    }
    // Drop a leading empty argv[0] if one somehow survived malformed input.
    if out.first().is_some_and(|s| s.trim().is_empty()) {
        out.clear();
    }
    out
}

fn strip_desktop_field_codes(token: &str) -> (String, bool) {
    let mut out = String::with_capacity(token.len());
    let mut stripped = false;
    let mut chars = token.chars();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                // Standard & deprecated freedesktop Desktop Entry Exec field codes.
                Some(
                    'u' | 'U' | 'f' | 'F' | 'i' | 'c' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm',
                ) => {
                    stripped = true;
                }
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    (out, stripped)
}

fn unescape_desktop_string(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut chars = val.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_desktop_keywords(val: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = val.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(';') => cur.push(';'),
                Some('s') => cur.push(' '),
                Some('\\') => cur.push('\\'),
                Some(other) => {
                    cur.push('\\');
                    cur.push(other);
                }
                None => cur.push('\\'),
            }
        } else if ch == ';' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_owned());
    }
    out
}

/// Outcome of parsing a `.desktop` file: distinguishes an absent/corrupt `[Desktop Entry]`
/// section from a valid entry that was explicitly hidden (`Hidden=true`/`NoDisplay=true`), so
/// higher-priority XDG directories properly shadow lower-priority entries per freedesktop spec.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DesktopParseOutcome {
    Entry(AppEntry),
    /// Valid `[Desktop Entry]` that is hidden, non-display, or non-application.
    Skipped,
    /// Malformed or missing `[Desktop Entry]` group.
    Invalid,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_try_exec_available(try_exec: &str, path_env: Option<&OsStr>) -> bool {
    let trimmed = try_exec.trim();
    if trimmed.is_empty() {
        return false;
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute()
        || trimmed.contains(std::path::MAIN_SEPARATOR)
        || trimmed.contains('/')
    {
        return is_executable_file(candidate);
    }
    let Some(path_env) = path_env.filter(|v| !v.is_empty()) else {
        return false;
    };
    std::env::split_paths(path_env)
        .any(|dir| !dir.as_os_str().is_empty() && is_executable_file(&dir.join(trimmed)))
}

fn parse_desktop_entry_detailed(
    contents: &str,
    id: &str,
    source_path: Option<PathBuf>,
) -> DesktopParseOutcome {
    let path_env = std::env::var_os("PATH");
    parse_desktop_entry_detailed_with_path(contents, id, source_path, path_env.as_deref())
}

fn parse_desktop_entry_detailed_with_path(
    contents: &str,
    id: &str,
    source_path: Option<PathBuf>,
    path_env: Option<&OsStr>,
) -> DesktopParseOutcome {
    let mut in_section = false;
    let mut saw_desktop_entry = false;
    let mut entry_type: Option<&str> = None;
    let mut name: Option<String> = None;
    let mut generic_name: Option<String> = None;
    let mut exec_raw: Option<&str> = None;
    let mut try_exec: Option<String> = None;
    let mut working_dir: Option<PathBuf> = None;
    let mut keywords: Vec<String> = Vec::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut terminal = false;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if line == "[Desktop Entry]" {
                in_section = true;
                saw_desktop_entry = true;
                continue;
            }
            if in_section {
                break;
            }
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        match key {
            "Type" => entry_type = Some(val),
            "Name" => {
                let unescaped = unescape_desktop_string(val);
                if !unescaped.trim().is_empty() {
                    name = Some(unescaped);
                }
            }
            "GenericName" => {
                let unescaped = unescape_desktop_string(val);
                if !unescaped.trim().is_empty() {
                    generic_name = Some(unescaped);
                }
            }
            "Exec" => exec_raw = Some(val),
            "TryExec" => {
                let unescaped = unescape_desktop_string(val);
                if !unescaped.trim().is_empty() {
                    try_exec = Some(unescaped);
                }
            }
            "Path" => {
                let unescaped = unescape_desktop_string(val);
                if !unescaped.trim().is_empty() {
                    working_dir = Some(PathBuf::from(unescaped));
                }
            }
            "Keywords" => keywords = parse_desktop_keywords(val),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            "Terminal" => terminal = val.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if !saw_desktop_entry {
        return DesktopParseOutcome::Invalid;
    }
    if no_display || hidden || entry_type != Some("Application") {
        return DesktopParseOutcome::Skipped;
    }
    if let Some(te) = try_exec.as_deref() {
        if !is_try_exec_available(te, path_env) {
            return DesktopParseOutcome::Skipped;
        }
    }
    let Some(name) = name else {
        return DesktopParseOutcome::Skipped;
    };
    let Some(exec_raw) = exec_raw else {
        return DesktopParseOutcome::Skipped;
    };
    let exec_unescaped = unescape_desktop_string(exec_raw);
    let exec = parse_desktop_exec(&exec_unescaped);
    if exec.is_empty() {
        return DesktopParseOutcome::Skipped;
    }
    DesktopParseOutcome::Entry(AppEntry {
        id: id.to_owned(),
        name,
        generic_name,
        exec,
        keywords,
        terminal,
        source_path,
        working_dir,
    })
}

/// Parse one freedesktop `.desktop` file (`[Desktop Entry]` section only).
///
/// Returns `None` when `NoDisplay=true`, `Hidden=true`, `Type != Application`, or `Name`/`Exec`
/// are missing or empty.
#[must_use]
pub fn parse_desktop_entry(
    contents: &str,
    id: &str,
    source_path: Option<PathBuf>,
) -> Option<AppEntry> {
    match parse_desktop_entry_detailed(contents, id, source_path) {
        DesktopParseOutcome::Entry(entry) => Some(entry),
        DesktopParseOutcome::Skipped | DesktopParseOutcome::Invalid => None,
    }
}

fn read_small_text_file(path: &Path, max_bytes: u64) -> Option<String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Avoid ever blocking the UI thread on a FIFO named `*.desktop` or `Info.plist`.
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(16 * 1024));
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// Scan `scan_dirs` for freedesktop `.desktop` application entries (earlier directory wins
/// per desktop file basename).
#[must_use]
pub fn scan_linux_desktop_entries(scan_dirs: &[PathBuf]) -> Vec<AppEntry> {
    let mut seen_ids = HashSet::new();
    let mut entries = Vec::new();

    for dir in scan_dirs {
        let Ok(read_dir) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<(String, PathBuf)> = read_dir
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_owned();
                if !name.ends_with(".desktop") {
                    return None;
                }
                Some((name, e.path()))
            })
            .collect();
        paths.sort_by(|a, b| a.0.cmp(&b.0));

        for (basename, path) in paths {
            if seen_ids.contains(&basename) {
                continue;
            }
            let Some(contents) = read_small_text_file(&path, MAX_ENTRY_FILE_BYTES) else {
                continue;
            };
            match parse_desktop_entry_detailed(&contents, &basename, Some(path)) {
                DesktopParseOutcome::Entry(entry) => {
                    seen_ids.insert(basename);
                    entries.push(entry);
                }
                DesktopParseOutcome::Skipped => {
                    // Claim the basename so a higher-priority `Hidden=true` or `NoDisplay=true`
                    // override hides the lower-priority system `.desktop` file.
                    seen_ids.insert(basename);
                }
                DesktopParseOutcome::Invalid => {}
            }
        }
    }

    sort_app_entries(&mut entries);
    entries
}

/// Lightweight XML `Info.plist` string value lookup for `CFBundleDisplayName` / `CFBundleName`.
fn extract_xml_plist_string(plist: &str, key: &str) -> Option<String> {
    let key_tag = format!("<key>{key}</key>");
    let start = plist.find(&key_tag)? + key_tag.len();
    let rest = plist[start..].trim_start();
    let after_open = rest.strip_prefix("<string>")?;
    let end = after_open.find("</string>")?;
    let val = after_open[..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(
            val.replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&"),
        )
    }
}

/// Scan `scan_dirs` for macOS `*.app` application bundles (earlier directory wins per bundle name).
#[must_use]
pub fn scan_macos_app_bundles(scan_dirs: &[PathBuf]) -> Vec<AppEntry> {
    let mut seen_ids = HashSet::new();
    let mut entries = Vec::new();

    for dir in scan_dirs {
        let Ok(read_dir) = fs::read_dir(dir) else {
            continue;
        };
        let mut bundles: Vec<(String, PathBuf)> = read_dir
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_owned();
                if !name.ends_with(".app") {
                    return None;
                }
                let path = e.path();
                if !fs::metadata(&path).ok()?.is_dir() {
                    return None;
                }
                Some((name, path))
            })
            .collect();
        bundles.sort_by(|a, b| a.0.cmp(&b.0));

        for (bundle_name, path) in bundles {
            if !seen_ids.insert(bundle_name.clone()) {
                continue;
            }
            let stem = bundle_name
                .strip_suffix(".app")
                .unwrap_or(&bundle_name)
                .to_owned();
            let plist_path = path.join("Contents").join("Info.plist");
            let name = read_small_text_file(&plist_path, MAX_ENTRY_FILE_BYTES)
                .and_then(|xml| {
                    extract_xml_plist_string(&xml, "CFBundleDisplayName")
                        .or_else(|| extract_xml_plist_string(&xml, "CFBundleName"))
                })
                .unwrap_or(stem);
            let exec = vec![
                "open".to_owned(),
                "-n".to_owned(),
                "-a".to_owned(),
                path.to_string_lossy().into_owned(),
            ];
            entries.push(AppEntry {
                id: bundle_name,
                name,
                generic_name: None,
                exec,
                keywords: Vec::new(),
                terminal: false,
                source_path: Some(path),
                working_dir: None,
            });
        }
    }

    sort_app_entries(&mut entries);
    entries
}

fn sort_app_entries(entries: &mut [AppEntry]) {
    entries.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn scan_platform_dirs(scan_dirs: &[PathBuf]) -> Vec<AppEntry> {
    #[cfg(target_os = "macos")]
    {
        scan_macos_app_bundles(scan_dirs)
    }
    #[cfg(not(target_os = "macos"))]
    {
        scan_linux_desktop_entries(scan_dirs)
    }
}

fn stat_scan_dir_mtimes(scan_dirs: &[PathBuf]) -> BTreeMap<String, u64> {
    let mut mtimes = BTreeMap::new();
    for dir in scan_dirs {
        let Ok(meta) = fs::metadata(dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos().min(u128::from(u64::MAX)) as u64);
        mtimes.insert(dir.to_string_lossy().into_owned(), ns);
    }
    mtimes
}

#[cfg(unix)]
fn dir_dev_ino(dir: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(dir)?;
    Ok((m.dev(), m.ino()))
}

/// Read a v1 [`LauncherCacheFile`] from `path` safely (validated private parent, `euid`-owned
/// regular file, `O_NOFOLLOW | O_NONBLOCK`, bounded size).
pub fn load_launcher_cache(path: &Path) -> Result<Option<LauncherCacheFile>, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if matches!(fs::symlink_metadata(parent), Err(ref e) if e.kind() == io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        local_sock::verify_existing_private_dir(parent, "launcher cache parent")?;
    }
    local_sock::sweep_stale_tmp_files(path, STALE_TMP_AGE);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "failed opening launcher cache {}: {e}",
                path.display()
            ))
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("failed inspecting launcher cache {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "launcher cache {} is not a regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = local_sock::current_euid();
        if meta.uid() != euid {
            return Err(format!(
                "launcher cache {} is owned by uid {} (expected {euid})",
                path.display(),
                meta.uid()
            ));
        }
        let mode = meta.permissions().mode();
        if (mode & 0o022) != 0 {
            return Err(format!(
                "launcher cache {} is group/world-writable (mode {:04o})",
                path.display(),
                mode & 0o7777
            ));
        }
    }
    if meta.len() > MAX_CACHE_FILE_BYTES {
        return Err(format!(
            "launcher cache {} size {} exceeds {MAX_CACHE_FILE_BYTES} bytes",
            path.display(),
            meta.len()
        ));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(MAX_CACHE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading launcher cache {}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_CACHE_FILE_BYTES {
        return Err(format!(
            "launcher cache {} exceeded {MAX_CACHE_FILE_BYTES} bytes during read",
            path.display()
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|e| format!("non-UTF-8 launcher cache {}: {e}", path.display()))?;
    let parsed: LauncherCacheFile = serde_json::from_str(&text)
        .map_err(|e| format!("corrupt launcher cache {}: {e}", path.display()))?;
    if parsed.version != LAUNCHER_CACHE_VERSION {
        return Err(format!(
            "unsupported launcher cache version {} in {} (expected {LAUNCHER_CACHE_VERSION})",
            parsed.version,
            path.display()
        ));
    }
    Ok(Some(parsed))
}

/// Atomically write `cache` to `path` via a unique sibling `.tmp.<pid>.<seq>` file created with
/// `0o600` (`O_CREAT | O_EXCL | O_NOFOLLOW`), `sync_all()`, and `rename()`.
pub fn save_launcher_cache(path: &Path, cache: &LauncherCacheFile) -> Result<(), String> {
    if cache.version != LAUNCHER_CACHE_VERSION {
        return Err(format!(
            "cannot save unsupported launcher cache version {} (expected {LAUNCHER_CACHE_VERSION})",
            cache.version
        ));
    }
    let parent_dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent_dir {
        local_sock::ensure_private_dir(parent, "launcher cache parent")?;
    }
    #[cfg(unix)]
    let expected_parent_id = parent_dir.map(dir_dev_ino).transpose().map_err(|e| {
        format!(
            "failed inspecting launcher cache parent {}: {e}",
            path.display()
        )
    })?;

    let payload = serde_json::to_string_pretty(cache)
        .map_err(|e| format!("failed serializing launcher cache: {e}"))?;

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("invalid launcher cache path {}", path.display()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{base_name}.tmp.{}.{seq}", std::process::id()));

    let write_res: io::Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(payload.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed writing temporary launcher cache {}: {err}",
            tmp_path.display()
        ));
    }

    #[cfg(unix)]
    if let (Some(parent), Some(expected_id)) = (parent_dir, expected_parent_id) {
        let now_id = dir_dev_ino(parent).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!(
                "failed re-verifying launcher cache parent {}: {e}",
                parent.display()
            )
        })?;
        if now_id != expected_id
            || local_sock::verify_existing_private_dir(parent, "launcher cache parent").is_err()
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "launcher cache parent {} changed during write",
                parent.display()
            ));
        }
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed committing launcher cache {} -> {}: {err}",
            tmp_path.display(),
            path.display()
        ));
    }

    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    let prefix = format!("{flag}=");
    args.iter().any(|a| a == flag || a.starts_with(&prefix))
}

fn is_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// If `argv` starts with `env` (or `/usr/bin/env`) followed by simple options / `KEY=VAL`
/// assignments, return the index of the wrapped target command; otherwise `0`.
fn unwrap_env_prefix(argv: &[String]) -> usize {
    let Some(first) = argv.first() else {
        return 0;
    };
    let first_base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first.as_str());
    if first_base != "env" {
        return 0;
    }
    let mut i = 1;
    let mut parsing_opts = true;
    while i < argv.len() {
        let tok = argv[i].as_str();
        if parsing_opts {
            if tok == "--" {
                i += 1;
                parsing_opts = false;
                continue;
            }
            if matches!(tok, "-i" | "-" | "-0" | "--ignore-environment" | "--null") {
                i += 1;
                continue;
            }
            if matches!(tok, "-u" | "--unset" | "-C" | "--chdir") {
                if i + 1 >= argv.len() {
                    return 0;
                }
                i += 2;
                continue;
            }
            if tok.starts_with("--unset=") || tok.starts_with("--chdir=") {
                i += 1;
                continue;
            }
            if tok.starts_with('-') {
                // Unknown flag (e.g. `-S` split-string): avoid misinterpreting the command line.
                return 0;
            }
            parsing_opts = false;
        }
        if let Some((key, _)) = tok.split_once('=') {
            if is_env_var_name(key) {
                i += 1;
                continue;
            }
        }
        return i;
    }
    0
}

fn is_versioned_electron(basename: &str) -> bool {
    basename
        .strip_prefix("electron")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Arch/AUR `*-electron` wrapper scripts (e.g. `/usr/bin/vscodium-electron`) read
/// `<UPPER_SNAKE_BASENAME>_OZONE_PLATFORM` (defaulting to `x11`) and ignore
/// `ELECTRON_OZONE_PLATFORM_HINT`. Return that env var name for `*-electron` wrappers.
fn electron_wrapper_ozone_env_var(basename: &str) -> Option<String> {
    if !basename.ends_with("-electron") {
        return None;
    }
    let mut out = String::with_capacity(basename.len() + "_OZONE_PLATFORM".len());
    for ch in basename.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    out.push_str("_OZONE_PLATFORM");
    Some(out)
}

fn is_code_editor_family(basename: &str) -> bool {
    matches!(
        basename,
        "code"
            | "code-oss"
            | "code-insiders"
            | "codium"
            | "codium-insiders"
            | "vscodium"
            | "vscodium-bin"
            | "vscodium-electron"
            | "vscodium-insiders"
            | "cursor"
            | "windsurf"
            | "antigravity"
    ) || basename.starts_with("vscodium-")
        || basename.starts_with("codium-")
}

fn is_chromium_or_electron_family(basename: &str) -> bool {
    matches!(
        basename,
        "chromium"
            | "chromium-browser"
            | "ungoogled-chromium"
            | "thorium-browser"
            | "google-chrome"
            | "google-chrome-stable"
            | "google-chrome-beta"
            | "google-chrome-unstable"
            | "brave"
            | "brave-browser"
            | "brave-browser-stable"
            | "brave-browser-beta"
            | "brave-browser-nightly"
            | "vivaldi"
            | "vivaldi-stable"
            | "vivaldi-snapshot"
            | "microsoft-edge"
            | "microsoft-edge-stable"
            | "microsoft-edge-beta"
            | "microsoft-edge-dev"
            | "opera"
            | "opera-beta"
            | "opera-developer"
            | "electron"
            | "vesktop"
            | "discord"
            | "discord-canary"
            | "discord-ptb"
            | "slack"
            | "obsidian"
            | "heroic"
            | "1password"
            | "element-desktop"
            | "signal-desktop"
    ) || is_versioned_electron(basename)
        || basename.ends_with("-electron")
}

/// Inject isolated nested-compositor profile, single-instance flags, and per-app wrapper env
/// overrides for browsers, Electron apps, and editors that would otherwise fall back to X11 or
/// forward a window open request to an outer desktop session over DBus/IPC.
///
/// Unwraps leading `env KEY=VAL ...` prefixes before matching the target executable basename.
/// Fails closed (`Err`) if an isolated profile directory cannot be securely created or verified
/// (never injects an untrusted/missing profile path). Unknown apps pass through unchanged.
pub fn isolate_app_launch(argv: &[String], profile_root: &Path) -> Result<IsolatedLaunch, String> {
    if argv.is_empty() {
        return Ok(IsolatedLaunch {
            argv: Vec::new(),
            isolated_profile: None,
            extra_env: BTreeMap::new(),
        });
    }
    let env_prefix_len = unwrap_env_prefix(argv);
    let prefix = &argv[..env_prefix_len];
    let target = &argv[env_prefix_len..];
    let Some((program, rest)) = target.split_first() else {
        return Ok(IsolatedLaunch {
            argv: argv.to_vec(),
            isolated_profile: None,
            extra_env: BTreeMap::new(),
        });
    };
    let basename = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program.as_str())
        .to_ascii_lowercase();

    let mut extra_env = BTreeMap::new();
    let wrap = |mut inner: Vec<String>, isolated_profile: Option<PathBuf>, extra_env| {
        if prefix.is_empty() {
            IsolatedLaunch {
                argv: inner,
                isolated_profile,
                extra_env,
            }
        } else {
            let mut full = Vec::with_capacity(prefix.len() + inner.len());
            full.extend_from_slice(prefix);
            full.append(&mut inner);
            IsolatedLaunch {
                argv: full,
                isolated_profile,
                extra_env,
            }
        }
    };

    if matches!(
        basename.as_str(),
        "firefox"
            | "firefox-esr"
            | "firefox-developer-edition"
            | "firefox-nightly"
            | "librewolf"
            | "zen-browser"
            | "zen"
            | "waterfox"
            | "floorp"
    ) {
        let already_isolated = has_flag(rest, "--profile")
            || has_flag(rest, "-profile")
            || rest.iter().any(|a| {
                a == "-P" || a == "--new-instance" || a == "--no-remote" || a == "-no-remote"
            });
        if already_isolated {
            return Ok(wrap(target.to_vec(), None, extra_env));
        }
        let profile_dir = profile_root.join(&basename);
        local_sock::ensure_private_dir(&profile_dir, "isolated app profile")?;
        let mut out = Vec::with_capacity(target.len() + 3);
        out.push(program.clone());
        out.push("--new-instance".to_owned());
        out.push("--profile".to_owned());
        out.push(profile_dir.to_string_lossy().into_owned());
        out.extend_from_slice(rest);
        return Ok(wrap(out, Some(profile_dir), extra_env));
    }

    if is_code_editor_family(&basename) {
        if let Some(var) = electron_wrapper_ozone_env_var(&basename) {
            extra_env.insert(var, Some("wayland".to_owned()));
        }
        let has_new_window = rest.iter().any(|a| a == "--new-window" || a == "-n");
        let has_ozone = has_flag(rest, "--ozone-platform");
        let has_data_dir = has_flag(rest, "--user-data-dir");
        if has_new_window && has_ozone && has_data_dir {
            return Ok(wrap(target.to_vec(), None, extra_env));
        }
        let mut out = Vec::with_capacity(target.len() + 3);
        out.push(program.clone());
        if !has_new_window {
            out.push("--new-window".to_owned());
        }
        if !has_ozone {
            out.push("--ozone-platform=wayland".to_owned());
        }
        let isolated = if !has_data_dir {
            let profile_dir = profile_root.join(&basename);
            local_sock::ensure_private_dir(&profile_dir, "isolated app profile")?;
            out.push(format!("--user-data-dir={}", profile_dir.display()));
            Some(profile_dir)
        } else {
            None
        };
        out.extend_from_slice(rest);
        return Ok(wrap(out, isolated, extra_env));
    }

    if is_chromium_or_electron_family(&basename) {
        if let Some(var) = electron_wrapper_ozone_env_var(&basename) {
            extra_env.insert(var, Some("wayland".to_owned()));
        }
        let has_data_dir = has_flag(rest, "--user-data-dir");
        let has_ozone = has_flag(rest, "--ozone-platform");
        if has_data_dir && has_ozone {
            return Ok(wrap(target.to_vec(), None, extra_env));
        }
        let mut out = Vec::with_capacity(target.len() + 2);
        out.push(program.clone());
        let isolated = if !has_data_dir {
            let profile_dir = profile_root.join(&basename);
            local_sock::ensure_private_dir(&profile_dir, "isolated app profile")?;
            out.push(format!("--user-data-dir={}", profile_dir.display()));
            Some(profile_dir)
        } else {
            None
        };
        if !has_ozone {
            out.push("--ozone-platform=wayland".to_owned());
        }
        out.extend_from_slice(rest);
        return Ok(wrap(out, isolated, extra_env));
    }

    match basename.as_str() {
        "kate" | "kwrite" => {
            if rest.iter().any(|a| a == "-n" || a == "--new") {
                return Ok(wrap(target.to_vec(), None, extra_env));
            }
            let mut out = Vec::with_capacity(target.len() + 1);
            out.push(program.clone());
            out.push("-n".to_owned());
            out.extend_from_slice(rest);
            Ok(wrap(out, None, extra_env))
        }
        "ghostty" => {
            let mut out = Vec::with_capacity(target.len() + 1);
            out.push(program.clone());
            let mut saw_single_instance = false;
            let mut i = 0;
            while i < rest.len() {
                let arg = &rest[i];
                if let Some(val) = arg.strip_prefix("--gtk-single-instance=") {
                    saw_single_instance = true;
                    if val.eq_ignore_ascii_case("true") || val.eq_ignore_ascii_case("detect") {
                        out.push("--gtk-single-instance=false".to_owned());
                    } else {
                        out.push(arg.clone());
                    }
                    i += 1;
                } else if arg == "--gtk-single-instance" {
                    saw_single_instance = true;
                    out.push("--gtk-single-instance=false".to_owned());
                    if rest.get(i + 1).is_some_and(|next| {
                        next.eq_ignore_ascii_case("true")
                            || next.eq_ignore_ascii_case("false")
                            || next.eq_ignore_ascii_case("detect")
                    }) {
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else {
                    out.push(arg.clone());
                    i += 1;
                }
            }
            if !saw_single_instance {
                out.insert(1, "--gtk-single-instance=false".to_owned());
            }
            Ok(wrap(out, None, extra_env))
        }
        _ => Ok(wrap(target.to_vec(), None, extra_env)),
    }
}

/// Inject isolated nested-compositor profile / single-instance flags for browsers and editors
/// that would otherwise forward a window open request to an outer desktop session over DBus/IPC.
///
/// Convenience wrapper around [`isolate_app_launch`] returning `(argv, isolated_profile)`.
pub fn isolate_app_argv(
    argv: &[String],
    profile_root: &Path,
) -> Result<(Vec<String>, Option<PathBuf>), String> {
    let isolated = isolate_app_launch(argv, profile_root)?;
    Ok((isolated.argv, isolated.isolated_profile))
}

fn sanitize_app_log_stem(name: &str) -> String {
    let mut stem = String::with_capacity(name.len().min(32));
    for ch in name.chars() {
        if stem.len() >= 32 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            stem.push(ch.to_ascii_lowercase());
        } else {
            stem.push('_');
        }
    }
    let trimmed = stem.trim_matches(|c| c == '_' || c == '-');
    if trimmed.is_empty() {
        "app".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn create_app_log_file(app_log_dir: &Path, name: &str) -> Result<(PathBuf, File), String> {
    const MAX_CREATE_ATTEMPTS: usize = 64;
    local_sock::ensure_private_dir(app_log_dir, "app log directory")?;
    let stem = sanitize_app_log_stem(name);
    let pid = std::process::id();
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    for _ in 0..MAX_CREATE_ATTEMPTS {
        let seq = APP_LOG_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = app_log_dir.join(format!("{stem}-{pid}-{seq}.log"));
        match opts.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed creating app log {}: {e}", path.display())),
        }
    }
    Err(format!(
        "failed creating unique app log for {stem:?} in {} after {MAX_CREATE_ATTEMPTS} attempts",
        app_log_dir.display()
    ))
}

/// Prune old per-app `.log` files in `app_log_dir` beyond `max_keep` newest regular files,
/// refusing symlinked or non-private directories and never touching symlinks or `keep_paths`.
pub fn prune_app_logs(app_log_dir: &Path, max_keep: usize, keep_paths: &HashSet<PathBuf>) {
    if local_sock::verify_existing_private_dir(app_log_dir, "app log directory").is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(app_log_dir) else {
        return;
    };
    let mut candidates: Vec<(u128, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if keep_paths.contains(&path) {
            continue;
        }
        let Some(fname) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !fname.ends_with(".log") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        candidates.push((mtime_ns, fname, path));
    }
    if candidates.len() <= max_keep {
        return;
    }
    // Newest first (mtime desc, then filename desc for deterministic same-timestamp tie-breaking).
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, stale_path) in &candidates[max_keep..] {
        let _ = fs::remove_file(stale_path);
    }
}

fn read_log_tail(path: &Path, max_bytes: usize) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != local_sock::current_euid() {
            return None;
        }
    }
    let len = meta.len();
    if len == 0 {
        return None;
    }
    let max_u64 = max_bytes as u64;
    let truncated = len > max_u64;
    if truncated {
        file.seek(SeekFrom::Start(len - max_u64)).ok()?;
    }
    let mut buf = Vec::with_capacity((len.min(max_u64)) as usize);
    file.take(max_u64).read_to_end(&mut buf).ok()?;
    if buf.is_empty() {
        return None;
    }
    let decoded = String::from_utf8_lossy(&buf);
    let slice = if truncated {
        if let Some(nl) = decoded.find('\n').filter(|&idx| idx < 256) {
            &decoded[nl + 1..]
        } else {
            decoded.trim_start_matches('\u{FFFD}')
        }
    } else {
        decoded.as_ref()
    };
    let trimmed = slice.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn exit_status_parts(status: ExitStatus) -> (Option<i32>, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code(), status.signal())
    }
    #[cfg(not(unix))]
    {
        (status.code(), None)
    }
}

fn attach_app_stdio(cmd: &mut Command, log_file: Option<File>) {
    cmd.stdin(Stdio::null());
    if let Some(stderr_file) = log_file {
        match stderr_file.try_clone() {
            Ok(stdout_file) => {
                cmd.stdout(Stdio::from(stdout_file))
                    .stderr(Stdio::from(stderr_file));
            }
            Err(err) => {
                tracing::warn!(error = %err, "glyph-host: cloning child log fd failed; capturing stderr only");
                cmd.stdout(Stdio::null()).stderr(Stdio::from(stderr_file));
            }
        }
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
}

fn build_isolated_wayland_command(
    program: &str,
    args: &[String],
    wayland_display: &str,
    runtime_dir: Option<&Path>,
    extra_env: &BTreeMap<String, Option<String>>,
    working_dir: Option<&Path>,
    log_file: Option<File>,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    for (key, val) in nested_wayland_terminal_env(wayland_display, runtime_dir) {
        match val {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    for (key, val) in extra_env {
        match val {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    if let Some(dir) = working_dir.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    attach_app_stdio(&mut cmd, log_file);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

fn display_app_name(argv: &[String], fallback_program: &str) -> String {
    let idx = unwrap_env_prefix(argv);
    let target = argv
        .get(idx)
        .map(String::as_str)
        .unwrap_or(fallback_program);
    Path::new(target)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(target)
        .to_owned()
}

struct TrackedChild {
    info: TrackedAppInfo,
    launched_at: Instant,
    child: Child,
}

/// Registry of child processes launched by this host, enabling non-blocking reaping and
/// exact-PID termination strictly scoped to owned children (never arbitrary OS PIDs).
#[derive(Default)]
pub struct TrackedProcessRegistry {
    processes: BTreeMap<u32, TrackedChild>,
    /// Children sent `SIGTERM` that have not exited yet; surfaced in [`Self::list_running`] with
    /// `terminating: true` and escalated to `SIGKILL` on a second [`Self::kill_pid`].
    terminating: BTreeMap<u32, TrackedChild>,
    /// Recently reaped child exit summaries waiting to be drained by [`Self::reap`].
    pending_exits: Vec<ExitedApp>,
    #[cfg(test)]
    reaped_in_kill: Vec<(u32, std::process::ExitStatus)>,
}

impl std::fmt::Debug for TrackedProcessRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackedProcessRegistry")
            .field("active_pids", &self.processes.keys().collect::<Vec<_>>())
            .field("terminating_count", &self.terminating.len())
            .field("pending_exits", &self.pending_exits.len())
            .finish()
    }
}

impl TrackedProcessRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn active_log_paths(&self) -> HashSet<PathBuf> {
        self.processes
            .values()
            .chain(self.terminating.values())
            .filter_map(|c| c.info.log_path.clone())
            .collect()
    }

    fn record_exit(
        pending_exits: &mut Vec<ExitedApp>,
        entry: &TrackedChild,
        status: Option<ExitStatus>,
        terminated_by_host: bool,
    ) {
        let elapsed_ms = entry
            .launched_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let (exit_code, signal) = status.map_or((None, None), exit_status_parts);
        let failed = !terminated_by_host && (exit_code != Some(0) || signal.is_some());
        let early = !terminated_by_host && elapsed_ms < EARLY_EXIT_THRESHOLD_MS;
        let stderr_tail = if failed || early {
            entry
                .info
                .log_path
                .as_deref()
                .and_then(|p| read_log_tail(p, MAX_STDERR_TAIL_BYTES))
        } else {
            None
        };
        let exited = ExitedApp {
            pid: entry.info.pid,
            name: entry.info.name.clone(),
            argv: entry.info.argv.clone(),
            exit_code,
            signal,
            elapsed_ms,
            stderr_tail,
            log_path: entry.info.log_path.clone(),
            terminated_by_host,
        };
        if exited.is_unexpected_failure() {
            tracing::warn!(
                pid = exited.pid,
                app = %exited.name,
                exit_code = ?exited.exit_code,
                signal = ?exited.signal,
                elapsed_ms = exited.elapsed_ms,
                argv = ?exited.argv,
                log_path = ?exited.log_path,
                stderr_tail = ?exited.stderr_tail,
                "glyph-host: tracked app exited with failure"
            );
        } else if early {
            tracing::info!(
                pid = exited.pid,
                app = %exited.name,
                exit_code = ?exited.exit_code,
                elapsed_ms = exited.elapsed_ms,
                argv = ?exited.argv,
                log_path = ?exited.log_path,
                stderr_tail = ?exited.stderr_tail,
                "glyph-host: tracked app exited quickly"
            );
        } else {
            tracing::info!(
                pid = exited.pid,
                app = %exited.name,
                exit_code = ?exited.exit_code,
                signal = ?exited.signal,
                elapsed_ms = exited.elapsed_ms,
                terminated_by_host = exited.terminated_by_host,
                "glyph-host: tracked app exited"
            );
        }
        if pending_exits.len() >= MAX_PENDING_EXITS {
            pending_exits.remove(0);
        }
        pending_exits.push(exited);
    }

    fn reap_internal(&mut self) {
        let pending = &mut self.pending_exits;
        self.processes
            .retain(|&pid, entry| match entry.child.try_wait() {
                Ok(Some(status)) => {
                    Self::record_exit(pending, entry, Some(status), false);
                    false
                }
                Ok(None) => true,
                Err(err) => {
                    tracing::warn!(
                        pid,
                        app = %entry.info.name,
                        error = %err,
                        "glyph-host: tracked app try_wait failed"
                    );
                    Self::record_exit(pending, entry, None, false);
                    false
                }
            });
        self.terminating
            .retain(|&pid, entry| match entry.child.try_wait() {
                Ok(Some(status)) => {
                    Self::record_exit(pending, entry, Some(status), true);
                    false
                }
                Ok(None) => true,
                Err(err) => {
                    tracing::warn!(
                        pid,
                        app = %entry.info.name,
                        error = %err,
                        "glyph-host: terminated app try_wait failed"
                    );
                    Self::record_exit(pending, entry, None, true);
                    false
                }
            });
    }

    /// Spawn `argv` isolated into `wayland_display` (with single-instance browser/editor
    /// isolation under `profile_root`), exporting Wayland toolkit vars and explicitly unsetting
    /// outer-session display/activation vars.
    pub fn spawn_isolated_wayland_app(
        &mut self,
        argv: &[String],
        wayland_display: &str,
        runtime_dir: Option<&Path>,
        profile_root: &Path,
    ) -> Result<TrackedAppInfo, String> {
        self.spawn_isolated_wayland_app_with_opts(
            argv,
            wayland_display,
            runtime_dir,
            profile_root,
            None,
            None,
        )
    }

    /// Like [`Self::spawn_isolated_wayland_app`], also capturing child stdout/stderr into a
    /// private `0o600` log file under `app_log_dir` and optionally applying a working directory.
    pub fn spawn_isolated_wayland_app_with_opts(
        &mut self,
        argv: &[String],
        wayland_display: &str,
        runtime_dir: Option<&Path>,
        profile_root: &Path,
        app_log_dir: Option<&Path>,
        working_dir: Option<&Path>,
    ) -> Result<TrackedAppInfo, String> {
        let (raw_program, _) = argv
            .split_first()
            .ok_or_else(|| "spawn_isolated_wayland_app: empty argv".to_owned())?;
        if raw_program.trim().is_empty() {
            return Err("spawn_isolated_wayland_app: empty program name".to_owned());
        }
        if wayland_display.trim().is_empty() {
            return Err("spawn_isolated_wayland_app: no WAYLAND_DISPLAY".to_owned());
        }

        self.reap_internal();

        let isolated = isolate_app_launch(argv, profile_root)?;
        let (program, args) = isolated
            .argv
            .split_first()
            .ok_or_else(|| "spawn_isolated_wayland_app: empty isolated argv".to_owned())?;
        let name = display_app_name(&isolated.argv, program);

        let (log_path, log_file) = match app_log_dir {
            Some(dir) => match create_app_log_file(dir, &name) {
                Ok((p, f)) => {
                    let mut keep = self.active_log_paths();
                    keep.insert(p.clone());
                    prune_app_logs(dir, MAX_APP_LOG_FILES.saturating_sub(keep.len()), &keep);
                    (Some(p), Some(f))
                }
                Err(err) => {
                    tracing::warn!(
                        app = %name,
                        dir = %dir.display(),
                        error = %err,
                        "glyph-host: failed creating per-app log file; falling back to /dev/null"
                    );
                    (None, None)
                }
            },
            None => (None, None),
        };

        let effective_cwd = working_dir.filter(|d| d.is_dir());
        let mut cmd = build_isolated_wayland_command(
            program,
            args,
            wayland_display,
            runtime_dir,
            &isolated.extra_env,
            effective_cwd,
            log_file,
        );

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                if let Some(p) = &log_path {
                    let _ = fs::remove_file(p);
                }
                return Err(format!("spawn {program:?} failed: {err}"));
            }
        };
        let pid = child.id();
        let launched_at = Instant::now();
        let launched_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64);

        let extra_env_keys: Vec<&str> = isolated.extra_env.keys().map(String::as_str).collect();
        tracing::info!(
            pid,
            app = %name,
            orig_argv = ?argv,
            isolated_argv = ?isolated.argv,
            profile = ?isolated.isolated_profile,
            working_dir = ?effective_cwd,
            log_path = ?log_path,
            wayland_display = %wayland_display,
            xdg_runtime_dir = ?runtime_dir,
            extra_env_keys = ?extra_env_keys,
            "glyph-host: launched isolated Wayland app"
        );

        let info = TrackedAppInfo {
            pid,
            name,
            argv: isolated.argv,
            launched_at_unix_ms,
            isolated_profile: isolated.isolated_profile,
            log_path,
            terminating: false,
        };
        self.processes.insert(
            pid,
            TrackedChild {
                info: info.clone(),
                launched_at,
                child,
            },
        );
        Ok(info)
    }

    /// Spawn a native OS application command without requiring a nested Wayland display (used for
    /// macOS `.app` bundle launches via `open -n -a ...`).
    pub fn spawn_native_app(&mut self, argv: &[String]) -> Result<TrackedAppInfo, String> {
        self.spawn_native_app_with_opts(argv, None, None)
    }

    /// Like [`Self::spawn_native_app`], also capturing stdout/stderr into `app_log_dir` and
    /// optionally applying `working_dir`.
    pub fn spawn_native_app_with_opts(
        &mut self,
        argv: &[String],
        app_log_dir: Option<&Path>,
        working_dir: Option<&Path>,
    ) -> Result<TrackedAppInfo, String> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| "spawn_native_app: empty argv".to_owned())?;
        if program.trim().is_empty() {
            return Err("spawn_native_app: empty program name".to_owned());
        }
        self.reap_internal();
        let name = display_app_name(argv, program);
        let (log_path, log_file) = match app_log_dir {
            Some(dir) => match create_app_log_file(dir, &name) {
                Ok((p, f)) => {
                    let mut keep = self.active_log_paths();
                    keep.insert(p.clone());
                    prune_app_logs(dir, MAX_APP_LOG_FILES.saturating_sub(keep.len()), &keep);
                    (Some(p), Some(f))
                }
                Err(err) => {
                    tracing::warn!(
                        app = %name,
                        dir = %dir.display(),
                        error = %err,
                        "glyph-host: failed creating per-app log file; falling back to /dev/null"
                    );
                    (None, None)
                }
            },
            None => (None, None),
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        let effective_cwd = working_dir.filter(|d| d.is_dir());
        if let Some(dir) = effective_cwd {
            cmd.current_dir(dir);
        }
        attach_app_stdio(&mut cmd, log_file);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                if let Some(p) = &log_path {
                    let _ = fs::remove_file(p);
                }
                return Err(format!("spawn {program:?} failed: {err}"));
            }
        };
        let pid = child.id();
        let launched_at = Instant::now();
        let launched_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64);
        tracing::info!(
            pid,
            app = %name,
            argv = ?argv,
            working_dir = ?effective_cwd,
            log_path = ?log_path,
            "glyph-host: launched native app"
        );
        let info = TrackedAppInfo {
            pid,
            name,
            argv: argv.to_vec(),
            launched_at_unix_ms,
            isolated_profile: None,
            log_path,
            terminating: false,
        };
        self.processes.insert(
            pid,
            TrackedChild {
                info: info.clone(),
                launched_at,
                child,
            },
        );
        Ok(info)
    }

    /// Non-blockingly reap any exited active or terminating children and drain all newly
    /// observed [`ExitedApp`] records (including exits observed during internal reaps).
    pub fn reap(&mut self) -> Vec<ExitedApp> {
        self.reap_internal();
        std::mem::take(&mut self.pending_exits)
    }

    /// Reap exited processes and return metadata for every currently running tracked child
    /// (including children still exiting after `SIGTERM`, marked `terminating: true`).
    pub fn list_running(&mut self) -> Vec<TrackedAppInfo> {
        self.reap_internal();
        self.processes
            .values()
            .chain(self.terminating.values())
            .map(|c| c.info.clone())
            .collect()
    }

    /// Resolve `pid` (e.g. a Wayland client peer PID) to the tracked child PID that owns it,
    /// checking exact tracked PIDs first and then (on Unix) its process group ID (`getpgid`)
    /// because every tracked child runs in its own process group (`process_group(0)`). Returns
    /// `None` for any PID not owned by this registry.
    pub fn resolve_tracked_pid(&mut self, pid: u32) -> Option<u32> {
        self.reap_internal();
        if self.processes.contains_key(&pid) || self.terminating.contains_key(&pid) {
            return Some(pid);
        }
        #[cfg(unix)]
        {
            if let Ok(raw_pid) = i32::try_from(pid) {
                if raw_pid > 0 {
                    // SAFETY: `libc::getpgid` is a read-only POSIX query taking a positive `pid_t`.
                    let pgid = unsafe { libc::getpgid(raw_pid) };
                    if let Ok(pgid_u32) = u32::try_from(pgid) {
                        if self.processes.contains_key(&pgid_u32)
                            || self.terminating.contains_key(&pgid_u32)
                        {
                            return Some(pgid_u32);
                        }
                    }
                }
            }
        }
        None
    }

    /// Terminate one process currently tracked by this registry by exact PID (signaling its whole
    /// process group). A first call sends `SIGTERM`; calling again while still live escalates to
    /// `SIGKILL`. Refuses any PID not owned by this registry.
    pub fn kill_pid(&mut self, pid: u32) -> Result<(), String> {
        self.reap_internal();
        let (mut entry, escalate_kill) = if let Some(e) = self.processes.remove(&pid) {
            (e, false)
        } else if let Some(e) = self.terminating.remove(&pid) {
            (e, true)
        } else {
            return Err(format!(
                "pid {pid} is not a tracked child process of this host"
            ));
        };

        // Re-check before signaling while we still own the unreaped Child handle (prevents PID reuse).
        match entry.child.try_wait() {
            Ok(Some(status)) => {
                Self::record_exit(&mut self.pending_exits, &entry, Some(status), escalate_kill);
                return Ok(());
            }
            Ok(None) => {}
            Err(err) => {
                if escalate_kill {
                    self.terminating.insert(pid, entry);
                } else {
                    self.processes.insert(pid, entry);
                }
                return Err(format!(
                    "failed inspecting tracked process {pid} before termination: {err}"
                ));
            }
        }

        #[cfg(unix)]
        {
            let raw_pid = match i32::try_from(pid) {
                Ok(p) if p > 0 => p,
                _ => {
                    if escalate_kill {
                        self.terminating.insert(pid, entry);
                    } else {
                        self.processes.insert(pid, entry);
                    }
                    return Err(format!("invalid tracked pid {pid}"));
                }
            };
            let sig = if escalate_kill {
                libc::SIGKILL
            } else {
                libc::SIGTERM
            };
            // SAFETY: `entry.child` was spawned with `process_group(0)` and has not been reaped
            // (`try_wait` returned `Ok(None)`), so `-raw_pid` targets exclusively this child's
            // process group (leader + forked wrappers).
            let rc = unsafe { libc::kill(-raw_pid, sig) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    let _ = entry.child.try_wait();
                    return Ok(());
                }
                if escalate_kill {
                    self.terminating.insert(pid, entry);
                } else {
                    self.processes.insert(pid, entry);
                }
                return Err(format!("failed signaling pid {pid}: {err}"));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = escalate_kill;
            if let Err(err) = entry.child.kill() {
                self.processes.insert(pid, entry);
                return Err(format!("failed terminating pid {pid}: {err}"));
            }
        }

        // Non-blocking reap attempt; if still alive (or status check fails), hold in `terminating`
        // so future `reap()` collects it and a second `kill_pid` can escalate to `SIGKILL`.
        match entry.child.try_wait() {
            Ok(Some(status)) => {
                Self::record_exit(&mut self.pending_exits, &entry, Some(status), true);
                #[cfg(test)]
                self.reaped_in_kill.push((pid, status));
            }
            Ok(None) | Err(_) => {
                entry.info.terminating = true;
                self.terminating.insert(pid, entry);
            }
        }
        Ok(())
    }

    /// Number of currently tracked live child processes (without reaping).
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.processes.len() + self.terminating.len()
    }

    #[cfg(test)]
    fn wait_terminating_for_test(&mut self) -> Vec<(u32, std::process::ExitStatus)> {
        let mut results = std::mem::take(&mut self.reaped_in_kill);
        let entries = std::mem::take(&mut self.terminating);
        for (pid, mut entry) in entries {
            if let Ok(status) = entry.child.wait() {
                results.push((pid, status));
            }
        }
        results
    }
}

/// Lazy-loaded, mtime-validated write-through application launcher and tracked process manager.
#[derive(Debug)]
pub struct AppLauncher {
    cache_path: PathBuf,
    scan_dirs: Vec<PathBuf>,
    profile_root: PathBuf,
    app_log_dir: PathBuf,
    loaded: bool,
    last_load_was_cache_hit: bool,
    scan_count: u64,
    entries: Vec<AppEntry>,
    registry: TrackedProcessRegistry,
}

impl AppLauncher {
    /// Create a lazy [`AppLauncher`] using `cache_path` and OS-default scan directories.
    /// Does NOT scan the filesystem until [`Self::ensure_loaded`], [`Self::entries`], or
    /// [`Self::refresh`] is called.
    #[must_use]
    pub fn new(cache_path: PathBuf) -> Self {
        Self::with_dirs(cache_path, default_scan_dirs())
    }

    /// Create a lazy [`AppLauncher`] at [`default_cache_path`] with persistent profile and app-log
    /// roots and OS-default scan directories, opportunistically pruning stale per-app logs beyond
    /// [`MAX_APP_LOG_FILES`].
    #[must_use]
    pub fn with_default_path() -> Self {
        let cache_path = default_cache_path();
        let profile_root = default_persistent_profile_root(&cache_path);
        let app_log_dir = default_persistent_app_log_dir(&cache_path);
        prune_app_logs(&app_log_dir, MAX_APP_LOG_FILES, &HashSet::new());
        Self::with_dirs(cache_path, default_scan_dirs())
            .with_profile_root(profile_root)
            .with_app_log_dir(app_log_dir)
    }

    /// Create a lazy [`AppLauncher`] with explicit `cache_path` and `scan_dirs` (hermetic tests).
    /// Does NOT scan the filesystem until [`Self::ensure_loaded`], [`Self::entries`], or
    /// [`Self::refresh`] is called.
    #[must_use]
    pub fn with_dirs(cache_path: PathBuf, scan_dirs: Vec<PathBuf>) -> Self {
        let profile_root = default_profile_root(&cache_path);
        let app_log_dir = default_app_log_dir(&cache_path);
        Self {
            cache_path,
            scan_dirs,
            profile_root,
            app_log_dir,
            loaded: false,
            last_load_was_cache_hit: false,
            scan_count: 0,
            entries: Vec::new(),
            registry: TrackedProcessRegistry::new(),
        }
    }

    /// Override the root directory where isolated browser/editor profiles are created.
    #[must_use]
    pub fn with_profile_root(mut self, profile_root: PathBuf) -> Self {
        self.profile_root = profile_root;
        self
    }

    /// Override the directory where per-app stdout/stderr logs are written.
    #[must_use]
    pub fn with_app_log_dir(mut self, app_log_dir: PathBuf) -> Self {
        self.app_log_dir = app_log_dir;
        self
    }

    #[must_use]
    pub fn cache_path(&self) -> &Path {
        &self.cache_path
    }

    #[must_use]
    pub fn scan_dirs(&self) -> &[PathBuf] {
        &self.scan_dirs
    }

    #[must_use]
    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    #[must_use]
    pub fn app_log_dir(&self) -> &Path {
        &self.app_log_dir
    }

    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Whether the most recent load/refresh served entries directly from the JSON cache without
    /// traversing any scan directories.
    #[must_use]
    pub fn last_load_was_cache_hit(&self) -> bool {
        self.last_load_was_cache_hit
    }

    /// Number of full directory scans executed by this launcher instance.
    #[must_use]
    pub fn scan_count(&self) -> u64 {
        self.scan_count
    }

    /// Currently loaded in-memory entries (empty until [`Self::ensure_loaded`] / [`Self::entries`]).
    #[must_use]
    pub fn cached_entries(&self) -> &[AppEntry] {
        &self.entries
    }

    /// Ensure application entries are loaded and fresh (cheaply re-checks scan directory mtimes
    /// when already loaded so newly installed apps appear without a manual refresh).
    pub fn ensure_loaded(&mut self) -> &[AppEntry] {
        self.refresh(false)
    }

    /// Return the application catalog, lazy-loading from cache or scanning on first call.
    pub fn entries(&mut self) -> &[AppEntry] {
        self.ensure_loaded()
    }

    /// Validate directory mtimes against the on-disk cache (unless `force == true`).
    ///
    /// On cache hit, loads directly from JSON with zero directory traversal. On cache miss,
    /// corrupt/unsupported cache, or `force == true`, scans `scan_dirs` and writes through
    /// atomically to `cache_path`. Never panics on I/O or malformed files.
    pub fn refresh(&mut self, force: bool) -> &[AppEntry] {
        let current_mtimes = stat_scan_dir_mtimes(&self.scan_dirs);

        if !force {
            match load_launcher_cache(&self.cache_path) {
                Ok(Some(cache)) if cache.dir_mtimes == current_mtimes => {
                    self.entries = cache.entries;
                    self.loaded = true;
                    self.last_load_was_cache_hit = true;
                    return &self.entries;
                }
                Ok(Some(_)) | Ok(None) => {}
                Err(err) => {
                    log::warn!("glyph-host: launcher cache unreadable/corrupt ({err}); rescanning");
                }
            }
        }

        let entries = scan_platform_dirs(&self.scan_dirs);
        self.scan_count += 1;
        let cache = LauncherCacheFile::new(current_mtimes, entries.clone());
        if let Err(err) = save_launcher_cache(&self.cache_path, &cache) {
            log::warn!("glyph-host: failed writing launcher cache: {err}");
        }
        self.entries = entries;
        self.loaded = true;
        self.last_load_was_cache_hit = false;
        &self.entries
    }

    /// Resolve an optional `.desktop` `Path=` working directory for `argv` from the loaded catalog.
    fn working_dir_for_argv(&self, argv: &[String]) -> Option<PathBuf> {
        self.entries
            .iter()
            .find(|e| e.exec == argv)
            .and_then(|e| e.working_dir.clone())
    }

    /// Spawn `argv` isolated into `wayland_display` using this launcher's profile root, per-app
    /// log directory, optional cached `.desktop` `Path=`, and process registry.
    pub fn spawn_isolated_wayland_app(
        &mut self,
        argv: &[String],
        wayland_display: &str,
        runtime_dir: Option<&Path>,
    ) -> Result<TrackedAppInfo, String> {
        let working_dir = self.working_dir_for_argv(argv);
        self.registry.spawn_isolated_wayland_app_with_opts(
            argv,
            wayland_display,
            runtime_dir,
            &self.profile_root,
            Some(&self.app_log_dir),
            working_dir.as_deref(),
        )
    }

    /// Spawn a native OS application (e.g. macOS `.app` bundle via `open -n -a ...`) and track
    /// it in the host's process registry.
    pub fn spawn_native_app(&mut self, argv: &[String]) -> Result<TrackedAppInfo, String> {
        let working_dir = self.working_dir_for_argv(argv);
        self.registry.spawn_native_app_with_opts(
            argv,
            Some(&self.app_log_dir),
            working_dir.as_deref(),
        )
    }

    /// Non-blockingly reap exited tracked child processes and return their diagnostic summaries.
    pub fn reap(&mut self) -> Vec<ExitedApp> {
        self.registry.reap()
    }

    /// Reap exited processes and return metadata for currently running tracked children.
    pub fn list_running(&mut self) -> Vec<TrackedAppInfo> {
        self.registry.list_running()
    }

    /// Resolve `pid` (direct child or process-group member) to the tracked child PID owned by this
    /// launcher, or `None` if `pid` does not belong to any tracked child.
    pub fn resolve_tracked_pid(&mut self, pid: u32) -> Option<u32> {
        self.registry.resolve_tracked_pid(pid)
    }

    /// Terminate one tracked child process by exact PID (refuses untracked PIDs).
    pub fn kill_pid(&mut self, pid: u32) -> Result<(), String> {
        self.registry.kill_pid(pid)
    }

    /// Build a [`ListAppsPayload`] snapshot suitable for `ControlCommand::ListApps`.
    pub fn list_apps_payload(&mut self) -> ListAppsPayload {
        self.ensure_loaded();
        let running = self.registry.list_running();
        ListAppsPayload {
            apps: self.entries.clone(),
            running,
            cache_path: self.cache_path.clone(),
            cache_hit: self.last_load_was_cache_hit,
        }
    }

    #[must_use]
    pub fn registry(&self) -> &TrackedProcessRegistry {
        &self.registry
    }

    pub fn registry_mut(&mut self) -> &mut TrackedProcessRegistry {
        &mut self.registry
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    fn scratch_dir(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "glyph-host-launcher-test-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(unix)]
    fn bump_dir_mtime(dir: &Path, secs_offset: i64) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let meta = fs::metadata(dir).expect("stat dir");
        let cur = meta
            .modified()
            .expect("modified")
            .duration_since(UNIX_EPOCH)
            .expect("epoch");
        let new_secs = (cur.as_secs() as i64).saturating_add(secs_offset);
        let times = [
            libc::timespec {
                tv_sec: new_secs,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: new_secs,
                tv_nsec: 0,
            },
        ];
        let c_path = CString::new(dir.as_os_str().as_bytes()).expect("cstr path");
        // SAFETY: `c_path` is a valid NUL-terminated path and `times` points to a valid 2-element array.
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed for {}", dir.display());
    }

    #[test]
    fn default_cache_path_follows_xdg_home_macos_and_uid_fallbacks() {
        let xdg = OsString::from("/var/xdg-cache");
        let home = OsString::from("/var/example-user");

        assert_eq!(
            default_cache_path_with_env(Some(&xdg), Some(&home), false),
            PathBuf::from("/var/xdg-cache/glyph-stage/apps-v1.json")
        );
        assert_eq!(
            default_cache_path_with_env(None, Some(&home), false),
            PathBuf::from("/var/example-user/.cache/glyph-stage/apps-v1.json")
        );
        assert_eq!(
            default_cache_path_with_env(None, Some(&home), true),
            PathBuf::from("/var/example-user/Library/Caches/glyph-stage/apps-v1.json")
        );
        let fallback = default_cache_path_with_env(None, None, false);
        assert!(fallback.ends_with("apps-v1.json"));
        #[cfg(unix)]
        assert!(fallback
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("glyph-stage-uid-"));
    }

    #[test]
    fn default_scan_dirs_deduplicate_and_preserve_priority() {
        let xdg_home = OsString::from("/var/example-user/data");
        let home = OsString::from("/var/example-user");
        let xdg_dirs = OsString::from("/var/flatpak/share:/usr/share:/usr/local/share:/usr/share");
        let linux_dirs =
            default_scan_dirs_linux_with_env(Some(&xdg_home), Some(&home), Some(&xdg_dirs));
        assert_eq!(
            linux_dirs,
            vec![
                PathBuf::from("/var/example-user/data/applications"),
                PathBuf::from("/var/flatpak/share/applications"),
                PathBuf::from("/usr/share/applications"),
                PathBuf::from("/usr/local/share/applications"),
            ]
        );

        let linux_no_xdg = default_scan_dirs_linux_with_env(None, Some(&home), None);
        assert_eq!(
            linux_no_xdg,
            vec![
                PathBuf::from("/var/example-user/.local/share/applications"),
                PathBuf::from("/usr/local/share/applications"),
                PathBuf::from("/usr/share/applications"),
            ]
        );

        let mac_dirs = default_scan_dirs_macos_with_env(Some(&home));
        assert_eq!(
            mac_dirs,
            vec![
                PathBuf::from("/Applications"),
                PathBuf::from("/System/Applications"),
                PathBuf::from("/var/example-user/Applications"),
            ]
        );
    }

    #[test]
    fn parse_command_line_handles_quotes_escapes_and_errors() {
        assert_eq!(parse_command_line("   ").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_command_line("firefox --private-window https://example.org").unwrap(),
            vec!["firefox", "--private-window", "https://example.org"]
        );
        assert_eq!(
            parse_command_line("kate \"my notes.txt\" 'a \"quoted\" arg'").unwrap(),
            vec!["kate", "my notes.txt", "a \"quoted\" arg"]
        );
        assert_eq!(
            parse_command_line(r#"my\ app --msg="hello \"world\" \\ $x" --empty="""#).unwrap(),
            vec!["my app", "--msg=hello \"world\" \\ $x", "--empty="]
        );
        assert_eq!(
            parse_command_line(r#"cmd "a\nb" 'c\nd'"#).unwrap(),
            vec!["cmd", r"a\nb", r"c\nd"]
        );
        assert!(parse_command_line("cmd \"unclosed").is_err());
        assert!(parse_command_line("cmd 'unclosed").is_err());
        assert!(parse_command_line("cmd trailing\\").is_err());
    }

    #[test]
    fn parse_desktop_entry_respects_sections_filters_and_exec_field_codes() {
        let valid = "\
# Comment line
[Desktop Entry]
Type=Application
Name=Firefox
Name[fr]=Firefox FR
GenericName=Web Browser
Keywords=web;browser;internet;semi\\;colon;
Exec=\"/opt/My Browser/firefox\" --title=\"100%% Ready\" --name 'My App' %u %U %f %F %i %c %k
Terminal=false

[Desktop Action new-window]
Name=New Window
Exec=firefox --new-window
NoDisplay=true
";
        let entry = parse_desktop_entry(valid, "firefox.desktop", None).expect("valid entry");
        assert_eq!(entry.id, "firefox.desktop");
        assert_eq!(entry.name, "Firefox");
        assert_eq!(entry.generic_name.as_deref(), Some("Web Browser"));
        assert_eq!(
            entry.keywords,
            vec!["web", "browser", "internet", "semi;colon"]
        );
        assert_eq!(
            entry.exec,
            vec![
                "/opt/My Browser/firefox",
                "--title=100% Ready",
                "--name",
                "My App"
            ]
        );
        assert!(!entry.terminal);

        // NoDisplay=true skipped
        let nodisplay =
            "[Desktop Entry]\nType=Application\nName=Helper\nExec=helper\nNoDisplay=true\n";
        assert!(parse_desktop_entry(nodisplay, "helper.desktop", None).is_none());

        // Hidden=true skipped
        let hidden = "[Desktop Entry]\nType=Application\nName=Old\nExec=old\nHidden=true\n";
        assert!(parse_desktop_entry(hidden, "old.desktop", None).is_none());

        // Type != Application skipped
        let link = "[Desktop Entry]\nType=Link\nName=Docs\nExec=xdg-open\n";
        assert!(parse_desktop_entry(link, "docs.desktop", None).is_none());

        // Missing Exec or field-code-only Exec skipped
        let no_exec = "[Desktop Entry]\nType=Application\nName=Broken\n";
        assert!(parse_desktop_entry(no_exec, "broken.desktop", None).is_none());
        let only_code = "[Desktop Entry]\nType=Application\nName=OnlyCode\nExec=%U\n";
        assert!(parse_desktop_entry(only_code, "only.desktop", None).is_none());

        // Malformed file never panics
        let malformed = "garbage\n[Not Desktop]\nName=Nope\nExec=\"unclosed";
        assert!(parse_desktop_entry(malformed, "bad.desktop", None).is_none());
    }

    #[test]
    fn linux_scan_deduplicates_earlier_xdg_dir_and_respects_hidden_shadowing() {
        let root = scratch_dir("xdg-dedup");
        let user_dir = root.join("user-apps");
        let sys_dir = root.join("sys-apps");
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(&sys_dir).unwrap();

        // System has firefox + secret + kate.
        fs::write(
            sys_dir.join("firefox.desktop"),
            "[Desktop Entry]\nType=Application\nName=System Firefox\nExec=firefox %u\n",
        )
        .unwrap();
        fs::write(
            sys_dir.join("secret.desktop"),
            "[Desktop Entry]\nType=Application\nName=System Secret\nExec=secret\n",
        )
        .unwrap();
        fs::write(
            sys_dir.join("kate.desktop"),
            "[Desktop Entry]\nType=Application\nName=Kate\nExec=kate -b %U\n",
        )
        .unwrap();

        // User overrides firefox and hides secret.
        fs::write(
            user_dir.join("firefox.desktop"),
            "[Desktop Entry]\nType=Application\nName=Custom Firefox\nExec=/opt/ff/firefox %u\n",
        )
        .unwrap();
        fs::write(
            user_dir.join("secret.desktop"),
            "[Desktop Entry]\nType=Application\nName=System Secret\nExec=secret\nHidden=true\n",
        )
        .unwrap();

        let entries = scan_linux_desktop_entries(&[user_dir, sys_dir]);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Custom Firefox", "Kate"]);
        assert_eq!(entries[0].exec, vec!["/opt/ff/firefox"]);
        assert_eq!(entries[1].exec, vec!["kate", "-b"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn macos_bundle_scan_reads_plist_and_falls_back_to_stem() {
        let root = scratch_dir("macos-bundles");
        let apps = root.join("Applications");
        let alpha = apps.join("AlphaTool.app");
        let beta = apps.join("Beta.app");
        fs::create_dir_all(alpha.join("Contents")).unwrap();
        fs::create_dir_all(&beta).unwrap();
        fs::write(
            alpha.join("Contents").join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleDisplayName</key>
  <string>Alpha &amp; Friends</string>
</dict></plist>"#,
        )
        .unwrap();

        let entries = scan_macos_app_bundles(&[apps]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "Alpha & Friends");
        assert_eq!(entries[0].id, "AlphaTool.app");
        assert_eq!(
            entries[0].exec,
            vec!["open", "-n", "-a", &alpha.to_string_lossy()]
        );
        assert_eq!(entries[1].name, "Beta");
        assert_eq!(entries[1].id, "Beta.app");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lazy_load_cache_hit_invalidation_and_corrupt_recovery() {
        let root = scratch_dir("lazy-cache");
        let apps_dir = root.join("applications");
        fs::create_dir_all(&apps_dir).unwrap();
        let cache_path = root.join("cache").join("apps-v1.json");

        #[cfg(not(target_os = "macos"))]
        fs::write(
            apps_dir.join("alpha.desktop"),
            "[Desktop Entry]\nType=Application\nName=Alpha\nExec=alpha %u\n",
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        fs::create_dir_all(apps_dir.join("Alpha.app")).unwrap();

        // 1. Lazy: constructing does NOT scan or create cache file.
        let mut launcher = AppLauncher::with_dirs(cache_path.clone(), vec![apps_dir.clone()]);
        assert!(!launcher.is_loaded());
        assert_eq!(launcher.scan_count(), 0);
        assert!(!cache_path.exists());

        // 2. First ensure_loaded scans once and writes cache atomically (0600).
        let first = launcher.ensure_loaded();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].name, "Alpha");
        assert!(launcher.is_loaded());
        assert!(!launcher.last_load_was_cache_hit());
        assert_eq!(launcher.scan_count(), 1);
        assert!(cache_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "cache file must be 0600");
        }

        // 3. Fresh launcher instance with unchanged dir mtime hits cache with ZERO scans!
        let mut warm = AppLauncher::with_dirs(cache_path.clone(), vec![apps_dir.clone()]);
        let loaded = warm.entries();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Alpha");
        assert!(warm.last_load_was_cache_hit());
        assert_eq!(warm.scan_count(), 0, "cache hit must perform zero scans");

        // 4. Adding a new entry + advancing dir mtime invalidates the cache.
        #[cfg(not(target_os = "macos"))]
        fs::write(
            apps_dir.join("beta.desktop"),
            "[Desktop Entry]\nType=Application\nName=Beta\nExec=beta\n",
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        fs::create_dir_all(apps_dir.join("Beta.app")).unwrap();
        #[cfg(unix)]
        bump_dir_mtime(&apps_dir, 10);

        let updated = warm.refresh(false);
        assert_eq!(updated.len(), 2);
        assert!(!warm.last_load_was_cache_hit());
        assert_eq!(warm.scan_count(), 1);

        // 5. Force refresh rescans even with unchanged mtime.
        let forced = warm.refresh(true);
        assert_eq!(forced.len(), 2);
        assert!(!warm.last_load_was_cache_hit());
        assert_eq!(warm.scan_count(), 2);

        // 6. Corrupt cache JSON recovers cleanly without panicking and overwrites atomically.
        fs::write(&cache_path, "{corrupt json!!!").unwrap();
        let mut recovered = AppLauncher::with_dirs(cache_path.clone(), vec![apps_dir.clone()]);
        assert_eq!(recovered.entries().len(), 2);
        assert!(!recovered.last_load_was_cache_hit());
        assert_eq!(recovered.scan_count(), 1);
        assert!(load_launcher_cache(&cache_path).unwrap().is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn save_launcher_cache_enforces_symlink_and_mode_policy() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = scratch_dir("symlink-parent");
        let real_dir = root.join("real");
        let link_dir = root.join("link");
        fs::create_dir_all(&real_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&real_dir, &link_dir).unwrap();

        let cache = LauncherCacheFile::new(BTreeMap::new(), Vec::new());

        // 1. Leaf private dir can NEVER be a symlink.
        let direct = link_dir.join("apps-v1.json");
        assert!(
            save_launcher_cache(&direct, &cache).is_err(),
            "symlinked leaf cache parent must be rejected"
        );
        assert!(
            !real_dir.join("apps-v1.json").exists(),
            "no file may be written through rejected leaf symlink"
        );

        // 2. User-owned ancestor symlinks pointing to a private euid-owned directory
        //    (e.g. NixOS/dotfiles `~/.local -> /data/.local`) MUST work for both cache and profiles.
        let nested = link_dir.join("glyph-stage").join("apps-v1.json");
        save_launcher_cache(&nested, &cache)
            .expect("user-owned ancestor symlink to 0700 dir must allow cache save");
        assert!(load_launcher_cache(&nested)
            .expect("user-owned ancestor symlink to 0700 dir must allow cache load")
            .is_some());
        let linked_profiles = link_dir.join("state").join("profiles");
        let (ff_argv, ff_prof) = isolate_app_argv(&["firefox".to_owned()], &linked_profiles)
            .expect("user-owned ancestor symlink to 0700 dir must allow profile isolation");
        assert_eq!(ff_prof, Some(linked_profiles.join("firefox")));
        assert!(ff_argv.iter().any(|a| a == "--new-instance"));

        // 3. User-owned ancestor symlink targeting a group/world-writable directory MUST be rejected.
        let bad_target = root.join("writable-target");
        let bad_link = root.join("link-to-writable");
        fs::create_dir_all(&bad_target).unwrap();
        fs::set_permissions(&bad_target, fs::Permissions::from_mode(0o777)).unwrap();
        symlink(&bad_target, &bad_link).unwrap();
        let through_bad = bad_link.join("leaf").join("apps-v1.json");
        assert!(
            save_launcher_cache(&through_bad, &cache).is_err(),
            "ancestor symlink to world-writable target must be rejected on save"
        );
        let bad_existing_leaf = bad_target.join("existing");
        fs::create_dir_all(&bad_existing_leaf).unwrap();
        fs::set_permissions(&bad_existing_leaf, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(bad_existing_leaf.join("apps-v1.json"), "{}").unwrap();
        fs::set_permissions(
            bad_existing_leaf.join("apps-v1.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(
            load_launcher_cache(&bad_link.join("existing").join("apps-v1.json")).is_err(),
            "ancestor symlink to world-writable target must be rejected on load"
        );
        assert!(
            isolate_app_argv(&["firefox".to_owned()], &bad_link.join("profiles")).is_err(),
            "isolate_app_argv must reject ancestor symlink to world-writable target"
        );

        // 4. Group-writable leaf directory and group-writable cache file MUST be rejected.
        let gw_leaf = root.join("gw-leaf");
        fs::create_dir_all(&gw_leaf).unwrap();
        fs::set_permissions(&gw_leaf, fs::Permissions::from_mode(0o720)).unwrap();
        assert!(
            save_launcher_cache(&gw_leaf.join("apps-v1.json"), &cache).is_err(),
            "group-writable leaf directory must be rejected"
        );
        let private_leaf = root.join("private-leaf");
        let gw_cache = private_leaf.join("apps-v1.json");
        save_launcher_cache(&gw_cache, &cache).expect("save in private leaf");
        fs::set_permissions(&gw_cache, fs::Permissions::from_mode(0o620)).unwrap();
        assert!(
            load_launcher_cache(&gw_cache).is_err(),
            "group-writable cache file must be rejected"
        );

        // 5. Fail-closed profile isolation: a symlink or regular file at `<profile_root>/firefox`
        //    must make `isolate_app_argv` return `Err` rather than launching against it.
        let bad_prof_root = root.join("bad-profiles");
        fs::create_dir_all(&bad_prof_root).unwrap();
        fs::set_permissions(&bad_prof_root, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&real_dir, bad_prof_root.join("firefox")).unwrap();
        assert!(
            isolate_app_argv(&["firefox".to_owned()], &bad_prof_root).is_err(),
            "isolate_app_argv must fail closed on symlinked profile dir"
        );
        fs::write(bad_prof_root.join("chromium"), "not-a-dir").unwrap();
        assert!(
            isolate_app_argv(&["chromium".to_owned()], &bad_prof_root).is_err(),
            "isolate_app_argv must fail closed on non-directory profile path"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn isolate_app_argv_covers_firefox_chromium_editors_and_passthrough() {
        let root = scratch_dir("isolate");
        let profile_root = root.join("profiles");

        // Firefox family: injects --new-instance --profile <root>/<basename>
        let (ff_argv, ff_prof) = isolate_app_argv(
            &[
                "/usr/bin/firefox".to_owned(),
                "https://example.org".to_owned(),
            ],
            &profile_root,
        )
        .expect("firefox isolate");
        let expected_ff = profile_root.join("firefox");
        assert_eq!(ff_prof.as_ref(), Some(&expected_ff));
        assert!(expected_ff.is_dir());
        assert_eq!(
            ff_argv,
            vec![
                "/usr/bin/firefox",
                "--new-instance",
                "--profile",
                &expected_ff.to_string_lossy(),
                "https://example.org",
            ]
        );
        // Each Gecko fork gets its own isolated profile subdir (not shared with firefox).
        let (_, lw_prof) =
            isolate_app_argv(&["librewolf".to_owned()], &profile_root).expect("librewolf isolate");
        assert_eq!(lw_prof, Some(profile_root.join("librewolf")));
        // Existing --profile / -profile / -P / --new-instance / --no-remote / -no-remote pass through.
        for flag in [
            "--profile=/tmp/p",
            "-profile",
            "-P",
            "--new-instance",
            "--no-remote",
            "-no-remote",
        ] {
            let input = vec!["librewolf".to_owned(), flag.to_owned()];
            let (out, prof) = isolate_app_argv(&input, &profile_root).expect("passthrough");
            assert_eq!(out, input);
            assert_eq!(prof, None);
        }

        // Chromium family: injects --user-data-dir=<root>/<app> + --ozone-platform=wayland
        let (ch_argv, ch_prof) = isolate_app_argv(
            &["google-chrome-stable".to_owned(), "--incognito".to_owned()],
            &profile_root,
        )
        .expect("chrome isolate");
        let expected_ch = profile_root.join("google-chrome-stable");
        assert_eq!(ch_prof.as_ref(), Some(&expected_ch));
        assert!(expected_ch.is_dir());
        assert_eq!(
            ch_argv,
            vec![
                "google-chrome-stable",
                &format!("--user-data-dir={}", expected_ch.display()),
                "--ozone-platform=wayland",
                "--incognito",
            ]
        );
        // Existing --ozone-platform is not duplicated.
        let (br_argv, br_prof) = isolate_app_argv(
            &["brave".to_owned(), "--ozone-platform=auto".to_owned()],
            &profile_root,
        )
        .expect("brave isolate");
        let expected_br = profile_root.join("brave");
        assert_eq!(br_prof.as_ref(), Some(&expected_br));
        assert_eq!(
            br_argv,
            vec![
                "brave",
                &format!("--user-data-dir={}", expected_br.display()),
                "--ozone-platform=auto",
            ]
        );
        // Existing --user-data-dir + --ozone-platform passes through unchanged.
        let ch_custom = vec![
            "chromium".to_owned(),
            "--user-data-dir=/tmp/custom".to_owned(),
            "--ozone-platform=wayland".to_owned(),
        ];
        assert_eq!(
            isolate_app_argv(&ch_custom, &profile_root).expect("custom chrome"),
            (ch_custom.clone(), None)
        );

        // KDE editors: kate / kwrite inject -n unless present.
        assert_eq!(
            isolate_app_argv(&["kate".to_owned(), "foo.rs".to_owned()], &profile_root)
                .expect("kate"),
            (
                vec!["kate".to_owned(), "-n".to_owned(), "foo.rs".to_owned()],
                None
            )
        );
        assert_eq!(
            isolate_app_argv(
                &["kwrite".to_owned(), "-n".to_owned(), "bar.rs".to_owned()],
                &profile_root
            )
            .expect("kwrite"),
            (
                vec!["kwrite".to_owned(), "-n".to_owned(), "bar.rs".to_owned()],
                None
            )
        );

        // Code / Codium: inject --new-window, --ozone-platform=wayland, --user-data-dir=<dir>
        let (code_argv, code_prof) =
            isolate_app_argv(&["code".to_owned(), ".".to_owned()], &profile_root).expect("code");
        let expected_code = profile_root.join("code");
        assert_eq!(code_prof.as_ref(), Some(&expected_code));
        assert_eq!(
            code_argv,
            vec![
                "code",
                "--new-window",
                "--ozone-platform=wayland",
                &format!("--user-data-dir={}", expected_code.display()),
                ".",
            ]
        );

        // Other apps pass through unchanged.
        let other = vec!["alacritty".to_owned(), "-e".to_owned(), "sh".to_owned()];
        assert_eq!(
            isolate_app_argv(&other, &profile_root).expect("other"),
            (other.clone(), None)
        );
        // Empty argv passes through safely.
        assert_eq!(
            isolate_app_argv(&[], &profile_root).expect("empty"),
            (Vec::new(), None)
        );
        // Uppercase basename is normalized; existing `--user-data-dir` without `--ozone-platform`
        // still injects `--ozone-platform=wayland` without overriding user data dir.
        let (ch_only_dir, ch_only_prof) = isolate_app_argv(
            &[
                "/opt/Chromium/CHROMIUM".to_owned(),
                "--user-data-dir=/tmp/my-profile".to_owned(),
            ],
            &profile_root,
        )
        .expect("chromium uppercase");
        assert_eq!(ch_only_prof, None);
        assert_eq!(
            ch_only_dir,
            vec![
                "/opt/Chromium/CHROMIUM",
                "--ozone-platform=wayland",
                "--user-data-dir=/tmp/my-profile",
            ]
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&expected_ff).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "isolated profile dir must be 0700");
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn isolated_wayland_command_explicitly_sets_wayland_and_removes_display_and_socket() {
        let rt = Path::new("/run/user/1000");
        let mut extra = BTreeMap::new();
        extra.insert(
            "VSCODIUM_ELECTRON_OZONE_PLATFORM".to_owned(),
            Some("wayland".to_owned()),
        );
        let cmd = build_isolated_wayland_command(
            "firefox",
            &["--new-instance".to_owned()],
            "glyph-stage-42",
            Some(rt),
            &extra,
            None,
            None,
        );
        let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new("WAYLAND_DISPLAY")),
            Some(&Some(OsStr::new("glyph-stage-42")))
        );
        assert_eq!(
            envs.get(OsStr::new("XDG_RUNTIME_DIR")),
            Some(&Some(OsStr::new("/run/user/1000")))
        );
        assert_eq!(
            envs.get(OsStr::new("XDG_SESSION_TYPE")),
            Some(&Some(OsStr::new("wayland")))
        );
        assert_eq!(
            envs.get(OsStr::new("QT_QPA_PLATFORM")),
            Some(&Some(OsStr::new("wayland")))
        );
        assert_eq!(
            envs.get(OsStr::new("GDK_BACKEND")),
            Some(&Some(OsStr::new("wayland")))
        );
        assert_eq!(
            envs.get(OsStr::new("MOZ_ENABLE_WAYLAND")),
            Some(&Some(OsStr::new("1")))
        );
        assert_eq!(
            envs.get(OsStr::new("SDL_VIDEODRIVER")),
            Some(&Some(OsStr::new("wayland")))
        );
        assert_eq!(
            envs.get(OsStr::new("WINIT_UNIX_BACKEND")),
            Some(&Some(OsStr::new("wayland")))
        );
        assert_eq!(
            envs.get(OsStr::new("ELECTRON_OZONE_PLATFORM_HINT")),
            Some(&Some(OsStr::new("wayland")))
        );
        assert_eq!(
            envs.get(OsStr::new("NIXOS_OZONE_WL")),
            Some(&Some(OsStr::new("1")))
        );
        assert_eq!(
            envs.get(OsStr::new("VSCODIUM_ELECTRON_OZONE_PLATFORM")),
            Some(&Some(OsStr::new("wayland")))
        );
        // Explicitly scheduled for removal (`None`), independent of ambient test environment.
        assert_eq!(envs.get(OsStr::new("DISPLAY")), Some(&None));
        assert_eq!(envs.get(OsStr::new("WAYLAND_SOCKET")), Some(&None));
        assert_eq!(envs.get(OsStr::new("XDG_ACTIVATION_TOKEN")), Some(&None));
        assert_eq!(envs.get(OsStr::new("DESKTOP_STARTUP_ID")), Some(&None));
    }

    #[cfg(unix)]
    #[test]
    fn registry_spawns_with_isolated_env_and_kills_only_tracked_pids() {
        use std::os::unix::process::ExitStatusExt;

        let root = scratch_dir("registry");
        let cache_path = root.join("cache").join("apps-v1.json");
        let env_dump = root.join("child-env.txt");
        let mut launcher = AppLauncher::with_dirs(cache_path, Vec::new());

        // Refuses untracked PIDs (including our own PID and PID 1).
        assert!(launcher.kill_pid(std::process::id()).is_err());
        assert!(launcher.kill_pid(1).is_err());
        assert!(launcher.kill_pid(u32::MAX - 1).is_err());

        // 1. Verify child receives Wayland vars and does NOT inherit outer display/activation vars.
        let script = format!(
            "printf 'WAYLAND_DISPLAY=%s\\nXDG_RUNTIME_DIR=%s\\nXDG_SESSION_TYPE=%s\\nQT_QPA_PLATFORM=%s\\nGDK_BACKEND=%s\\nMOZ_ENABLE_WAYLAND=%s\\nSDL_VIDEODRIVER=%s\\nWINIT_UNIX_BACKEND=%s\\nELECTRON_OZONE_PLATFORM_HINT=%s\\nNIXOS_OZONE_WL=%s\\nDISPLAY=%s\\nWAYLAND_SOCKET=%s\\nXDG_ACTIVATION_TOKEN=%s\\nDESKTOP_STARTUP_ID=%s\\n' \
             \"${{WAYLAND_DISPLAY:-UNSET}}\" \"${{XDG_RUNTIME_DIR:-UNSET}}\" \"${{XDG_SESSION_TYPE:-UNSET}}\" \"${{QT_QPA_PLATFORM:-UNSET}}\" \"${{GDK_BACKEND:-UNSET}}\" \"${{MOZ_ENABLE_WAYLAND:-UNSET}}\" \"${{SDL_VIDEODRIVER:-UNSET}}\" \"${{WINIT_UNIX_BACKEND:-UNSET}}\" \"${{ELECTRON_OZONE_PLATFORM_HINT:-UNSET}}\" \"${{NIXOS_OZONE_WL:-UNSET}}\" \"${{DISPLAY:-UNSET}}\" \"${{WAYLAND_SOCKET:-UNSET}}\" \"${{XDG_ACTIVATION_TOKEN:-UNSET}}\" \"${{DESKTOP_STARTUP_ID:-UNSET}}\" > '{}'",
            env_dump.display()
        );
        fs::create_dir_all(&root).unwrap();
        let rt_dir = root.join("rt");
        let env_info = launcher
            .spawn_isolated_wayland_app(
                &["/bin/sh".to_owned(), "-c".to_owned(), script],
                "glyph-stage-test",
                Some(&rt_dir),
            )
            .expect("spawn env probe");
        assert!(env_info.pid > 0);
        // Wait directly on the child handle (zero polling, kernel waitpid wakeup).
        let probe_child = launcher
            .registry_mut()
            .processes
            .remove(&env_info.pid)
            .expect("probe tracked");
        let mut probe_child = probe_child.child;
        assert!(probe_child.wait().expect("wait probe").success());
        let dumped = fs::read_to_string(&env_dump).expect("read env dump");
        assert!(
            dumped.contains("WAYLAND_DISPLAY=glyph-stage-test\n"),
            "{dumped}"
        );
        assert!(
            dumped.contains(&format!("XDG_RUNTIME_DIR={}\n", rt_dir.display())),
            "{dumped}"
        );
        assert!(dumped.contains("XDG_SESSION_TYPE=wayland\n"), "{dumped}");
        assert!(dumped.contains("QT_QPA_PLATFORM=wayland\n"), "{dumped}");
        assert!(dumped.contains("GDK_BACKEND=wayland\n"), "{dumped}");
        assert!(dumped.contains("MOZ_ENABLE_WAYLAND=1\n"), "{dumped}");
        assert!(dumped.contains("SDL_VIDEODRIVER=wayland\n"), "{dumped}");
        assert!(dumped.contains("WINIT_UNIX_BACKEND=wayland\n"), "{dumped}");
        assert!(
            dumped.contains("ELECTRON_OZONE_PLATFORM_HINT=wayland\n"),
            "{dumped}"
        );
        assert!(dumped.contains("NIXOS_OZONE_WL=1\n"), "{dumped}");
        assert!(dumped.contains("DISPLAY=UNSET\n"), "{dumped}");
        assert!(dumped.contains("WAYLAND_SOCKET=UNSET\n"), "{dumped}");
        assert!(dumped.contains("XDG_ACTIVATION_TOKEN=UNSET\n"), "{dumped}");
        assert!(dumped.contains("DESKTOP_STARTUP_ID=UNSET\n"), "{dumped}");

        // 2. Spawn a child that ignores SIGTERM; synchronize via a FIFO + `poll(2)` (zero sleeps)
        //    so SIGTERM cannot race shell startup, then assert unconditionally that first kill marks
        //    terminating=true and second kill escalates to SIGKILL.
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;

        let ready_fifo = root.join("stubborn-ready.fifo");
        let c_fifo = CString::new(ready_fifo.as_os_str().as_bytes()).expect("fifo cstring");
        // SAFETY: `c_fifo` is a valid NUL-terminated path in our scratch dir and `0o600` is a valid mode.
        let mkfifo_rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(
            mkfifo_rc,
            0,
            "mkfifo failed: {}",
            io::Error::last_os_error()
        );
        // Open read end + non-blocking write keepalive before spawning so the child's write never
        // blocks and `poll(POLLIN)` never observes premature `POLLHUP` on Linux or macOS.
        let mut fifo_rd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&ready_fifo)
            .expect("open ready fifo read end");
        let _fifo_keepalive_wr = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&ready_fifo)
            .expect("open ready fifo write keepalive");

        let stubborn_script = format!(
            "trap '' TERM; printf ok > '{fifo}'; while :; do sleep 60; done",
            fifo = ready_fifo.display()
        );
        let stubborn = launcher
            .spawn_isolated_wayland_app(
                &["/bin/sh".to_owned(), "-c".to_owned(), stubborn_script],
                "glyph-stage-test",
                None,
            )
            .expect("spawn stubborn child");

        let mut ready_buf = [0u8; 2];
        let mut ready_got = 0usize;
        let ready_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ready_got < ready_buf.len() {
            let rem = ready_deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("stubborn child did not install SIGTERM trap in time");
            let wait_ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: fifo_rd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid stack `pollfd` referencing `fifo_rd`'s live descriptor.
            let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll on ready fifo failed: {}", io::Error::last_os_error());
            }
            assert!(
                rc > 0,
                "stubborn child did not install SIGTERM trap in time"
            );
            match fifo_rd.read(&mut ready_buf[ready_got..]) {
                Ok(n) if n > 0 => ready_got += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                other => panic!("unexpected read from ready fifo: {other:?}"),
            }
        }
        assert_eq!(&ready_buf, b"ok");
        drop(fifo_rd);
        drop(_fifo_keepalive_wr);

        let running = launcher.list_running();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].pid, stubborn.pid);
        assert!(!running[0].terminating);

        let payload = launcher.list_apps_payload();
        assert_eq!(payload.running.len(), 1);
        assert_eq!(payload.running[0].pid, stubborn.pid);

        // First KillApp sends SIGTERM; because the child ignores SIGTERM, it MUST stay listed
        // with `terminating == true`.
        launcher.kill_pid(stubborn.pid).expect("first kill SIGTERM");
        let after_first = launcher.list_running();
        let entry = after_first
            .iter()
            .find(|e| e.pid == stubborn.pid)
            .expect("stubborn child must remain listed after SIGTERM");
        assert!(
            entry.terminating,
            "stubborn child must show terminating=true"
        );

        // Second KillApp MUST escalate to SIGKILL.
        launcher
            .kill_pid(stubborn.pid)
            .expect("second kill escalates SIGKILL");
        let waited = launcher.registry_mut().wait_terminating_for_test();
        assert_eq!(waited.len(), 1, "expected exactly one terminated child");
        let (pid, status) = &waited[0];
        assert_eq!(*pid, stubborn.pid);
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "second kill must escalate to SIGKILL, got {status:?}"
        );
        assert!(launcher.list_running().is_empty());
        assert!(
            launcher.kill_pid(stubborn.pid).is_err(),
            "reaped pid must be refused"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn isolate_app_launch_covers_vscodium_electron_vivaldi_ghostty_and_env_prefix() {
        let root = scratch_dir("isolate-extended");
        let profile_root = root.join("profiles");

        // 1. vscodium-electron: editor flags + isolated profile + VSCODIUM_ELECTRON_OZONE_PLATFORM=wayland.
        let vsc = isolate_app_launch(&["vscodium-electron".to_owned()], &profile_root)
            .expect("vscodium-electron isolate");
        let expected_vsc = profile_root.join("vscodium-electron");
        assert_eq!(vsc.isolated_profile.as_ref(), Some(&expected_vsc));
        assert_eq!(
            vsc.argv,
            vec![
                "vscodium-electron",
                "--new-window",
                "--ozone-platform=wayland",
                &format!("--user-data-dir={}", expected_vsc.display()),
            ]
        );
        assert_eq!(
            vsc.extra_env.get("VSCODIUM_ELECTRON_OZONE_PLATFORM"),
            Some(&Some("wayland".to_owned()))
        );

        // 2. Other editor variants (vscodium-bin, code-oss, cursor, windsurf).
        for editor in [
            "vscodium-bin",
            "code-oss",
            "code-insiders",
            "cursor",
            "windsurf",
        ] {
            let res = isolate_app_launch(&[editor.to_owned()], &profile_root).expect(editor);
            assert!(res.argv.contains(&"--new-window".to_owned()), "{editor}");
            assert!(
                res.argv.contains(&"--ozone-platform=wayland".to_owned()),
                "{editor}"
            );
            assert_eq!(res.isolated_profile, Some(profile_root.join(editor)));
        }

        // 3. Chromium / Electron apps (vivaldi-stable, electron43, vesktop, heroic, 1password, obsidian, generic *-electron).
        for app in [
            "/usr/bin/vivaldi-stable",
            "vivaldi-snapshot",
            "ungoogled-chromium",
            "electron43",
            "/usr/bin/vesktop",
            "heroic",
            "/opt/1Password/1password",
            "obsidian",
            "discord",
            "slack",
            "custom-app-electron",
        ] {
            let res = isolate_app_launch(&[app.to_owned()], &profile_root).expect(app);
            let base = Path::new(app)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap()
                .to_ascii_lowercase();
            assert_eq!(
                res.isolated_profile,
                Some(profile_root.join(&base)),
                "{app}"
            );
            assert!(
                res.argv.contains(&"--ozone-platform=wayland".to_owned()),
                "{app}"
            );
            if base == "custom-app-electron" {
                assert_eq!(
                    res.extra_env.get("CUSTOM_APP_ELECTRON_OZONE_PLATFORM"),
                    Some(&Some("wayland".to_owned()))
                );
            }
        }

        // 4. Ghostty single-instance rewriting (true -> false, missing -> injected, false -> kept).
        let gh_true = isolate_app_launch(
            &[
                "ghostty".to_owned(),
                "--gtk-single-instance=true".to_owned(),
                "-e".to_owned(),
                "sh".to_owned(),
            ],
            &profile_root,
        )
        .expect("ghostty true");
        assert_eq!(
            gh_true.argv,
            vec!["ghostty", "--gtk-single-instance=false", "-e", "sh"]
        );
        let gh_bare =
            isolate_app_launch(&["ghostty".to_owned()], &profile_root).expect("ghostty bare");
        assert_eq!(gh_bare.argv, vec!["ghostty", "--gtk-single-instance=false"]);
        let gh_split = isolate_app_launch(
            &[
                "ghostty".to_owned(),
                "--gtk-single-instance".to_owned(),
                "true".to_owned(),
            ],
            &profile_root,
        )
        .expect("ghostty split");
        assert_eq!(
            gh_split.argv,
            vec!["ghostty", "--gtk-single-instance=false"]
        );

        // 5. `env KEY=VAL ...` prefix unwrapping preserves env prefix and isolates inner binary.
        let wrapped = isolate_app_launch(
            &[
                "/usr/bin/env".to_owned(),
                "-u".to_owned(),
                "FOO".to_owned(),
                "PREFER_VULKAN=1".to_owned(),
                "vscodium-electron".to_owned(),
                "src/main.rs".to_owned(),
            ],
            &profile_root,
        )
        .expect("env wrapped vscodium");
        assert_eq!(
            wrapped.argv,
            vec![
                "/usr/bin/env",
                "-u",
                "FOO",
                "PREFER_VULKAN=1",
                "vscodium-electron",
                "--new-window",
                "--ozone-platform=wayland",
                &format!("--user-data-dir={}", expected_vsc.display()),
                "src/main.rs",
            ]
        );
        assert_eq!(
            wrapped.extra_env.get("VSCODIUM_ELECTRON_OZONE_PLATFORM"),
            Some(&Some("wayland".to_owned()))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parse_desktop_entry_honors_try_exec_and_path() {
        use std::os::unix::fs::PermissionsExt;

        let root = scratch_dir("desktop-tryexec-path");
        let bin_dir = root.join("bin");
        let work_dir = root.join("workdir");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let exec_bin = bin_dir.join("mytool");
        fs::write(&exec_bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&exec_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let nonexec_bin = bin_dir.join("notexec");
        fs::write(&nonexec_bin, "plain data").unwrap();
        fs::set_permissions(&nonexec_bin, fs::Permissions::from_mode(0o644)).unwrap();

        let path_env = OsString::from(&bin_dir);

        // 1. Valid TryExec in PATH + Path= working_dir parses cleanly.
        let valid_in_path = format!(
            "[Desktop Entry]\nType=Application\nName=MyTool\nTryExec=mytool\nExec=mytool --flag\nPath={}\n",
            work_dir.display()
        );
        let outcome = parse_desktop_entry_detailed_with_path(
            &valid_in_path,
            "mytool.desktop",
            None,
            Some(&path_env),
        );
        match outcome {
            DesktopParseOutcome::Entry(entry) => {
                assert_eq!(entry.name, "MyTool");
                assert_eq!(entry.working_dir, Some(work_dir.clone()));
            }
            other => panic!("expected Entry, got {other:?}"),
        }

        // 2. Valid absolute TryExec succeeds even without PATH.
        let valid_abs = format!(
            "[Desktop Entry]\nType=Application\nName=AbsTool\nTryExec={}\nExec={}\n",
            exec_bin.display(),
            exec_bin.display()
        );
        assert!(matches!(
            parse_desktop_entry_detailed_with_path(&valid_abs, "abs.desktop", None, None),
            DesktopParseOutcome::Entry(_)
        ));

        // 3. Missing TryExec binary or non-executable TryExec file is skipped.
        let missing = "[Desktop Entry]\nType=Application\nName=Ghost\nTryExec=does-not-exist-xyz\nExec=ghost\n";
        assert_eq!(
            parse_desktop_entry_detailed_with_path(missing, "ghost.desktop", None, Some(&path_env)),
            DesktopParseOutcome::Skipped
        );
        let nonexec = format!(
            "[Desktop Entry]\nType=Application\nName=NoExec\nTryExec={}\nExec=notexec\n",
            nonexec_bin.display()
        );
        assert_eq!(
            parse_desktop_entry_detailed_with_path(
                &nonexec,
                "noexec.desktop",
                None,
                Some(&path_env)
            ),
            DesktopParseOutcome::Skipped
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn per_app_log_capture_exited_app_stderr_tail_and_log_pruning() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = scratch_dir("app-logs");
        let cache_path = root.join("cache").join("apps-v1.json");
        let apps_dir = root.join("applications");
        let work_dir = root.join("child-cwd");
        let app_log_dir = root.join("state").join("apps");
        fs::create_dir_all(&apps_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        // 1. Verify failing child captures stdout+stderr in a 0600 file and `reap()` returns
        //    `ExitedApp` with exit_code, stderr_tail, log_path, and `is_unexpected_failure()`.
        let mut launcher = AppLauncher::with_dirs(cache_path, vec![apps_dir.clone()])
            .with_app_log_dir(app_log_dir.clone());
        let fail_info = launcher
            .spawn_isolated_wayland_app(
                &[
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "echo 'boot line'; echo 'Missing X server or $DISPLAY' >&2; exit 42".to_owned(),
                ],
                "glyph-stage-test",
                None,
            )
            .expect("spawn failing child");
        let log_path = fail_info
            .log_path
            .clone()
            .expect("per-app log file created");
        assert!(log_path.starts_with(&app_log_dir));
        let dir_mode = fs::metadata(&app_log_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "app log dir must be 0700");
        let file_mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "app log file must be 0600");

        // Block until child exits WITHOUT reaping it (`WNOWAIT`), so `launcher.reap()` reaps it
        // deterministically on the first call with zero sleeps or polling.
        // SAFETY: `libc::siginfo_t` is a C POD struct whose all-zero representation is valid.
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: valid `siginfo_t` pointer and tracked child PID owned by this process.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    fail_info.pid as libc::id_t,
                    &mut siginfo,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                break;
            }
            assert_eq!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::Interrupted,
                "waitid failed"
            );
        }

        let exited = launcher.reap();
        assert_eq!(exited.len(), 1, "expected 1 reaped app: {exited:?}");
        let rec = &exited[0];
        assert_eq!(rec.pid, fail_info.pid);
        assert_eq!(rec.exit_code, Some(42));
        assert_eq!(rec.signal, None);
        assert!(!rec.terminated_by_host);
        assert!(rec.is_unexpected_failure());
        assert_eq!(rec.log_path.as_ref(), Some(&log_path));
        let tail = rec.stderr_tail.as_deref().expect("stderr_tail populated");
        assert!(tail.contains("Missing X server or $DISPLAY"), "{tail:?}");

        // 2. Verify `Path=` from a scanned `.desktop` entry becomes the child's working directory
        //    and a `*-electron` wrapper receives `<UPPER_SNAKE>_OZONE_PLATFORM=wayland`.
        let wrapper_bin = root.join("demo-app-electron");
        fs::write(
            &wrapper_bin,
            "#!/bin/sh\nprintf 'CWD=%s\\nOZONE=%s\\nARGS=%s\\n' \"$PWD\" \"${DEMO_APP_ELECTRON_OZONE_PLATFORM:-UNSET}\" \"$*\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            apps_dir.join("demo.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Demo\nExec={}\nPath={}\n",
                wrapper_bin.display(),
                work_dir.display()
            ),
        )
        .unwrap();
        let loaded = launcher.refresh(true).to_vec();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].working_dir, Some(work_dir.clone()));

        let demo_info = launcher
            .spawn_isolated_wayland_app(&loaded[0].exec, "glyph-stage-test", None)
            .expect("spawn demo-app-electron");
        // SAFETY: `libc::siginfo_t` is a C POD struct whose all-zero representation is valid.
        let mut siginfo2: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: valid `siginfo_t` pointer and tracked child PID owned by this process.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    demo_info.pid as libc::id_t,
                    &mut siginfo2,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                break;
            }
            assert_eq!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::Interrupted,
                "waitid failed"
            );
        }
        let demo_exited = launcher.reap();
        assert_eq!(demo_exited.len(), 1);
        let demo_tail = demo_exited[0]
            .stderr_tail
            .as_deref()
            .expect("demo log tail");
        assert!(
            demo_tail.contains(&format!("CWD={}", work_dir.display())),
            "{demo_tail:?}"
        );
        assert!(demo_tail.contains("OZONE=wayland"), "{demo_tail:?}");
        assert!(
            demo_tail.contains("--ozone-platform=wayland"),
            "{demo_tail:?}"
        );

        // 3. Verify `read_log_tail` caps output cleanly on >2 KiB logs.
        let big_log = app_log_dir.join("big-tail-test.log");
        let mut big = String::new();
        for i in 0..200 {
            big.push_str(&format!("line-{i:03}: 0123456789abcdef0123456789abcdef\n"));
        }
        fs::write(&big_log, &big).unwrap();
        let capped = read_log_tail(&big_log, MAX_STDERR_TAIL_BYTES).expect("capped tail");
        assert!(capped.len() <= MAX_STDERR_TAIL_BYTES);
        assert!(capped.contains("line-199:"), "{capped:?}");
        assert!(!capped.contains("line-000:"), "{capped:?}");

        // 4. Verify `prune_app_logs` keeps at most `MAX_APP_LOG_FILES` newest regular `.log`
        //    files, preserves active `keep_paths`, and never removes symlinks.
        let prune_dir = root.join("prune-logs");
        fs::create_dir_all(&prune_dir).unwrap();
        fs::set_permissions(&prune_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let mut created = Vec::new();
        for i in 0..40 {
            let p = prune_dir.join(format!("app-{i:02}.log"));
            fs::write(&p, format!("log {i}\n")).unwrap();
            bump_dir_mtime(&p, i as i64);
            created.push(p);
        }
        let link_target = root.join("external.log");
        fs::write(&link_target, "keep external").unwrap();
        let symlink_log = prune_dir.join("00-link.log");
        symlink(&link_target, &symlink_log).unwrap();

        let mut keep = HashSet::new();
        keep.insert(created[0].clone()); // oldest file explicitly pinned as active
        prune_app_logs(&prune_dir, MAX_APP_LOG_FILES, &keep);

        assert!(
            created[0].exists(),
            "pinned active log file must be preserved"
        );
        assert!(
            fs::symlink_metadata(&symlink_log).is_ok(),
            "symlink must never be unlinked by prune_app_logs"
        );
        assert!(
            created[39].exists() && created[8].exists(),
            "newest 32 regular logs must remain"
        );
        assert!(
            !created[1].exists() && !created[7].exists(),
            "older unpinned logs beyond 32 must be pruned"
        );

        // 5. Symlinked `app_log_dir` MUST be refused by `prune_app_logs` (target untouched).
        let target_dir = root.join("target-logs");
        fs::create_dir_all(&target_dir).unwrap();
        fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let victim_a = target_dir.join("victim-a.log");
        let victim_b = target_dir.join("victim-b.log");
        fs::write(&victim_a, "keep a").unwrap();
        fs::write(&victim_b, "keep b").unwrap();
        let symlink_dir = root.join("symlinked-log-dir");
        symlink(&target_dir, &symlink_dir).unwrap();
        prune_app_logs(&symlink_dir, 0, &HashSet::new());
        assert!(
            victim_a.exists() && victim_b.exists(),
            "prune_app_logs must never follow a symlinked app_log_dir"
        );

        // 6. Recycled-PID `AlreadyExists` collision retries cleanly without clobbering existing log.
        let collision_dir = root.join("collision-logs");
        local_sock::ensure_private_dir(&collision_dir, "collision log dir").unwrap();
        let next_seq = APP_LOG_SEQ.load(Ordering::Relaxed);
        let pre_existing =
            collision_dir.join(format!("collide-{}-{next_seq}.log", std::process::id()));
        fs::write(&pre_existing, "prior run").unwrap();
        let (created_path, _created_file) =
            create_app_log_file(&collision_dir, "collide").expect("retry past AlreadyExists");
        assert_ne!(created_path, pre_existing);
        assert_eq!(fs::read_to_string(&pre_existing).unwrap(), "prior run");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_tracked_pid_matches_direct_child_and_pgid_and_refuses_untracked() {
        let mut reg = TrackedProcessRegistry::new();
        // Never resolves our own process or PID 1 (untracked).
        assert_eq!(reg.resolve_tracked_pid(std::process::id()), None);
        assert_eq!(reg.resolve_tracked_pid(1), None);

        let info = reg
            .spawn_native_app(&["sleep".to_owned(), "30".to_owned()])
            .expect("spawn sleep");
        assert_eq!(reg.resolve_tracked_pid(info.pid), Some(info.pid));

        reg.kill_pid(info.pid).expect("kill tracked sleep");
        let _ = reg.wait_terminating_for_test();
        assert_eq!(reg.resolve_tracked_pid(info.pid), None);
    }
}
