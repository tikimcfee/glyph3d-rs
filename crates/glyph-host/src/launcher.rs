//! Lazy-loaded, mtime-validated write-through application launcher cache, nested app isolation
//! profiles, shell-like command line parsing, and tracked child process registry.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
}

/// Snapshot metadata for one child process launched and tracked by this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedAppInfo {
    pub pid: u32,
    pub name: String,
    pub argv: Vec<String>,
    pub launched_at_unix_ms: u64,
    pub isolated_profile: Option<PathBuf>,
    /// `true` after `SIGTERM` was delivered and the child has not yet exited (a second `KillApp`
    /// escalates to `SIGKILL`).
    #[serde(default)]
    pub terminating: bool,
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
        // SAFETY: `geteuid` is always safe to call on Unix.
        let uid = unsafe { libc::geteuid() };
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
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("glyph-stage").join("profiles");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(home);
        if cfg!(target_os = "macos") {
            return base
                .join("Library")
                .join("Application Support")
                .join("glyph-stage")
                .join("profiles");
        }
        return base
            .join(".local")
            .join("state")
            .join("glyph-stage")
            .join("profiles");
    }
    default_profile_root(cache_path)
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

fn parse_desktop_entry_detailed(
    contents: &str,
    id: &str,
    source_path: Option<PathBuf>,
) -> DesktopParseOutcome {
    let mut in_section = false;
    let mut saw_desktop_entry = false;
    let mut entry_type: Option<&str> = None;
    let mut name: Option<String> = None;
    let mut generic_name: Option<String> = None;
    let mut exec_raw: Option<&str> = None;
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

fn verify_dir_component(dir: &Path, label: &str, require_owned_leaf: bool) -> Result<(), String> {
    let lmeta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed inspecting {label} {}: {e}", dir.display()))?;
    #[cfg(unix)]
    let (meta, followed_user_symlink) = {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` is always safe to call on Unix.
        let euid = unsafe { libc::geteuid() };
        if lmeta.file_type().is_symlink() {
            // Never allow a symlink as the private leaf directory itself. For non-leaf ancestor
            // components, allow OS root symlinks (e.g. macOS `/tmp -> private/tmp`) and symlinks
            // owned by `euid` (e.g. dotfiles/NixOS `~/.local -> /data/.local`), while rejecting
            // any symlink owned by another user at every depth.
            if require_owned_leaf || (lmeta.uid() != 0 && lmeta.uid() != euid) {
                return Err(format!("{label} {} is a symlink", dir.display()));
            }
            let target = fs::metadata(dir)
                .map_err(|e| format!("failed inspecting {label} {}: {e}", dir.display()))?;
            (target, lmeta.uid() == euid && lmeta.uid() != 0)
        } else {
            (lmeta, false)
        }
    };
    #[cfg(not(unix))]
    let meta = {
        if lmeta.file_type().is_symlink() {
            return Err(format!("{label} {} is a symlink", dir.display()));
        }
        lmeta
    };
    if !meta.is_dir() {
        return Err(format!("{label} {} is not a real directory", dir.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: `geteuid` is always safe to call on Unix.
        let euid = unsafe { libc::geteuid() };
        let mode = meta.permissions().mode();
        let is_sticky_root = meta.uid() == 0 && (mode & 0o1000) != 0;
        let is_root_system_ancestor = !require_owned_leaf && meta.uid() == 0 && (mode & 0o002) == 0;
        if require_owned_leaf {
            if meta.uid() != euid {
                return Err(format!(
                    "{label} {} is owned by uid {} (expected {euid})",
                    dir.display(),
                    meta.uid()
                ));
            }
            if (mode & 0o022) != 0 {
                return Err(format!(
                    "{label} {} is group/world-writable (mode {:04o})",
                    dir.display(),
                    mode & 0o7777
                ));
            }
        } else if followed_user_symlink {
            // A user-owned ancestor symlink must resolve to an `euid`-owned directory that is
            // neither group- nor world-writable.
            if meta.uid() != euid {
                return Err(format!(
                    "{label} {} symlink target is owned by uid {} (expected {euid})",
                    dir.display(),
                    meta.uid()
                ));
            }
            if (mode & 0o022) != 0 {
                return Err(format!(
                    "{label} {} symlink target is group/world-writable (mode {:04o})",
                    dir.display(),
                    mode & 0o7777
                ));
            }
        } else if meta.uid() != euid && !is_sticky_root && !is_root_system_ancestor {
            return Err(format!(
                "{label} {} is owned by uid {} (expected {euid})",
                dir.display(),
                meta.uid()
            ));
        }
    }
    Ok(())
}

/// Walk every prefix component of `dir` downward to reject non-leaf symlinks owned by another user
/// (or pointing to untrusted/writable targets) and verify that the leaf `dir` itself is a real
/// directory owned by `euid` and neither group- nor world-writable.
fn verify_existing_private_dir(dir: &Path, label: &str) -> Result<(), String> {
    let mut cur = PathBuf::new();
    let components: Vec<_> = dir.components().collect();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        if cur.as_os_str() == "/" || cur.as_os_str() == "." {
            continue;
        }
        let is_leaf = idx + 1 == components.len();
        verify_dir_component(&cur, label, is_leaf)?;
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path, label: &str) -> Result<(), String> {
    let mut cur = PathBuf::new();
    let components: Vec<_> = dir.components().collect();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        if cur.as_os_str() == "/" || cur.as_os_str() == "." {
            continue;
        }
        let is_leaf = idx + 1 == components.len();
        match fs::symlink_metadata(&cur) {
            Ok(_) => verify_dir_component(&cur, label, is_leaf)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut builder = DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&cur) {
                    Ok(()) => {}
                    Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(ce) => {
                        return Err(format!("failed creating {label} {}: {ce}", cur.display()));
                    }
                }
                // Re-verify immediately after mkdir (handles AlreadyExists races).
                verify_dir_component(&cur, label, is_leaf)?;
            }
            Err(e) => {
                return Err(format!("failed inspecting {label} {}: {e}", cur.display()));
            }
        }
    }
    verify_existing_private_dir(dir, label)
}

#[cfg(unix)]
fn dir_dev_ino(dir: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(dir)?;
    Ok((m.dev(), m.ino()))
}

fn sweep_stale_tmp_files(path: &Path) {
    let (Some(parent), Some(base_name)) = (
        path.parent().filter(|p| !p.as_os_str().is_empty()),
        path.file_name().and_then(|n| n.to_str()),
    ) else {
        return;
    };
    let prefix = format!("{base_name}.tmp.");
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&prefix) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file()
            && meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age >= STALE_TMP_AGE)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Read a v1 [`LauncherCacheFile`] from `path` safely (validated private parent, `euid`-owned
/// regular file, `O_NOFOLLOW | O_NONBLOCK`, bounded size).
pub fn load_launcher_cache(path: &Path) -> Result<Option<LauncherCacheFile>, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if matches!(fs::symlink_metadata(parent), Err(ref e) if e.kind() == io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        verify_existing_private_dir(parent, "launcher cache parent")?;
    }
    sweep_stale_tmp_files(path);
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
        // SAFETY: `geteuid` is always safe to call on Unix.
        let euid = unsafe { libc::geteuid() };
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
        ensure_private_dir(parent, "launcher cache parent")?;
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
            || verify_existing_private_dir(parent, "launcher cache parent").is_err()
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

/// Inject isolated nested-compositor profile / single-instance flags for browsers and editors
/// that would otherwise forward a window open request to an outer desktop session over DBus/IPC.
///
/// Fails closed (`Err`) if an isolated profile directory cannot be securely created or verified
/// (never injects an untrusted/missing profile path). Unknown apps pass through unchanged.
pub fn isolate_app_argv(
    argv: &[String],
    profile_root: &Path,
) -> Result<(Vec<String>, Option<PathBuf>), String> {
    let Some((program, rest)) = argv.split_first() else {
        return Ok((Vec::new(), None));
    };
    let basename = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program.as_str())
        .to_ascii_lowercase();

    match basename.as_str() {
        "firefox"
        | "firefox-esr"
        | "firefox-developer-edition"
        | "librewolf"
        | "zen-browser"
        | "waterfox" => {
            let already_isolated = has_flag(rest, "--profile")
                || has_flag(rest, "-profile")
                || rest.iter().any(|a| {
                    a == "-P" || a == "--new-instance" || a == "--no-remote" || a == "-no-remote"
                });
            if already_isolated {
                return Ok((argv.to_vec(), None));
            }
            let profile_dir = profile_root.join(&basename);
            ensure_private_dir(&profile_dir, "isolated app profile")?;
            let mut out = Vec::with_capacity(argv.len() + 3);
            out.push(program.clone());
            out.push("--new-instance".to_owned());
            out.push("--profile".to_owned());
            out.push(profile_dir.to_string_lossy().into_owned());
            out.extend_from_slice(rest);
            Ok((out, Some(profile_dir)))
        }
        "chromium"
        | "chromium-browser"
        | "google-chrome"
        | "google-chrome-stable"
        | "brave"
        | "brave-browser"
        | "vivaldi"
        | "microsoft-edge"
        | "microsoft-edge-stable"
        | "electron" => {
            let has_data_dir = has_flag(rest, "--user-data-dir");
            let has_ozone = has_flag(rest, "--ozone-platform");
            if has_data_dir && has_ozone {
                return Ok((argv.to_vec(), None));
            }
            let mut out = Vec::with_capacity(argv.len() + 2);
            out.push(program.clone());
            let isolated = if !has_data_dir {
                let profile_dir = profile_root.join(&basename);
                ensure_private_dir(&profile_dir, "isolated app profile")?;
                out.push(format!("--user-data-dir={}", profile_dir.display()));
                Some(profile_dir)
            } else {
                None
            };
            if !has_ozone {
                out.push("--ozone-platform=wayland".to_owned());
            }
            out.extend_from_slice(rest);
            Ok((out, isolated))
        }
        "kate" | "kwrite" => {
            if rest.iter().any(|a| a == "-n" || a == "--new") {
                return Ok((argv.to_vec(), None));
            }
            let mut out = Vec::with_capacity(argv.len() + 1);
            out.push(program.clone());
            out.push("-n".to_owned());
            out.extend_from_slice(rest);
            Ok((out, None))
        }
        "code" | "codium" => {
            let has_new_window = rest.iter().any(|a| a == "--new-window" || a == "-n");
            let has_ozone = has_flag(rest, "--ozone-platform");
            let has_data_dir = has_flag(rest, "--user-data-dir");
            if has_new_window && has_ozone && has_data_dir {
                return Ok((argv.to_vec(), None));
            }
            let mut out = Vec::with_capacity(argv.len() + 3);
            out.push(program.clone());
            if !has_new_window {
                out.push("--new-window".to_owned());
            }
            if !has_ozone {
                out.push("--ozone-platform=wayland".to_owned());
            }
            let isolated = if !has_data_dir {
                let profile_dir = profile_root.join(&basename);
                ensure_private_dir(&profile_dir, "isolated app profile")?;
                out.push(format!("--user-data-dir={}", profile_dir.display()));
                Some(profile_dir)
            } else {
                None
            };
            out.extend_from_slice(rest);
            Ok((out, isolated))
        }
        _ => Ok((argv.to_vec(), None)),
    }
}

fn build_isolated_wayland_command(
    program: &str,
    args: &[String],
    wayland_display: &str,
    runtime_dir: Option<&Path>,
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
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

struct TrackedChild {
    info: TrackedAppInfo,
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
    #[cfg(test)]
    reaped_in_kill: Vec<(u32, std::process::ExitStatus)>,
}

impl std::fmt::Debug for TrackedProcessRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackedProcessRegistry")
            .field("active_pids", &self.processes.keys().collect::<Vec<_>>())
            .field("terminating_count", &self.terminating.len())
            .finish()
    }
}

impl TrackedProcessRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawn `argv` isolated into `wayland_display` (with single-instance browser/editor
    /// isolation under `profile_root`), exporting Wayland toolkit vars and explicitly unsetting
    /// `DISPLAY` and `WAYLAND_SOCKET`.
    pub fn spawn_isolated_wayland_app(
        &mut self,
        argv: &[String],
        wayland_display: &str,
        runtime_dir: Option<&Path>,
        profile_root: &Path,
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

        self.reap();

        let (isolated_argv, isolated_profile) = isolate_app_argv(argv, profile_root)?;
        let (program, args) = isolated_argv
            .split_first()
            .ok_or_else(|| "spawn_isolated_wayland_app: empty isolated argv".to_owned())?;

        let mut cmd = build_isolated_wayland_command(program, args, wayland_display, runtime_dir);

        let child = cmd
            .spawn()
            .map_err(|e| format!("spawn {program:?} failed: {e}"))?;
        let pid = child.id();
        let name = Path::new(program)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(program.as_str())
            .to_owned();
        let launched_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64);

        let info = TrackedAppInfo {
            pid,
            name,
            argv: isolated_argv,
            launched_at_unix_ms,
            isolated_profile,
            terminating: false,
        };
        self.processes.insert(
            pid,
            TrackedChild {
                info: info.clone(),
                child,
            },
        );
        Ok(info)
    }

    /// Spawn a native OS application command without requiring a nested Wayland display (used for
    /// macOS `.app` bundle launches via `open -n -a ...`).
    pub fn spawn_native_app(&mut self, argv: &[String]) -> Result<TrackedAppInfo, String> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| "spawn_native_app: empty argv".to_owned())?;
        if program.trim().is_empty() {
            return Err("spawn_native_app: empty program name".to_owned());
        }
        self.reap();
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("spawn {program:?} failed: {e}"))?;
        let pid = child.id();
        let name = Path::new(program)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(program.as_str())
            .to_owned();
        let launched_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64);
        let info = TrackedAppInfo {
            pid,
            name,
            argv: argv.to_vec(),
            launched_at_unix_ms,
            isolated_profile: None,
            terminating: false,
        };
        self.processes.insert(
            pid,
            TrackedChild {
                info: info.clone(),
                child,
            },
        );
        Ok(info)
    }

    /// Non-blockingly reap any exited active or terminating children. Returns PIDs reaped from
    /// the active tracked set.
    pub fn reap(&mut self) -> Vec<u32> {
        let mut reaped = Vec::new();
        self.processes
            .retain(|&pid, entry| match entry.child.try_wait() {
                Ok(Some(status)) => {
                    log::info!(
                        "glyph-host: tracked app {:?} (pid {pid}) exited: {status}",
                        entry.info.name
                    );
                    reaped.push(pid);
                    false
                }
                Ok(None) => true,
                Err(err) => {
                    log::warn!(
                        "glyph-host: tracked app {:?} (pid {pid}) try_wait failed: {err}",
                        entry.info.name
                    );
                    reaped.push(pid);
                    false
                }
            });
        self.terminating
            .retain(|&pid, entry| match entry.child.try_wait() {
                Ok(Some(status)) => {
                    log::info!(
                        "glyph-host: terminated app {:?} (pid {pid}) exited: {status}",
                        entry.info.name
                    );
                    false
                }
                Ok(None) => true,
                Err(err) => {
                    log::warn!(
                        "glyph-host: terminated app {:?} (pid {pid}) try_wait failed: {err}",
                        entry.info.name
                    );
                    false
                }
            });
        reaped
    }

    /// Reap exited processes and return metadata for every currently running tracked child
    /// (including children still exiting after `SIGTERM`, marked `terminating: true`).
    pub fn list_running(&mut self) -> Vec<TrackedAppInfo> {
        self.reap();
        self.processes
            .values()
            .chain(self.terminating.values())
            .map(|c| c.info.clone())
            .collect()
    }

    /// Terminate one process currently tracked by this registry by exact PID (signaling its whole
    /// process group). A first call sends `SIGTERM`; calling again while still live escalates to
    /// `SIGKILL`. Refuses any PID not owned by this registry.
    pub fn kill_pid(&mut self, pid: u32) -> Result<(), String> {
        self.reap();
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
            Ok(Some(_)) => return Ok(()),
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
            Ok(Some(_status)) => {
                #[cfg(test)]
                self.reaped_in_kill.push((pid, _status));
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

    /// Create a lazy [`AppLauncher`] at [`default_cache_path`] with persistent profile root and
    /// OS-default scan directories.
    #[must_use]
    pub fn with_default_path() -> Self {
        let cache_path = default_cache_path();
        let profile_root = default_persistent_profile_root(&cache_path);
        Self::with_dirs(cache_path, default_scan_dirs()).with_profile_root(profile_root)
    }

    /// Create a lazy [`AppLauncher`] with explicit `cache_path` and `scan_dirs` (hermetic tests).
    /// Does NOT scan the filesystem until [`Self::ensure_loaded`], [`Self::entries`], or
    /// [`Self::refresh`] is called.
    #[must_use]
    pub fn with_dirs(cache_path: PathBuf, scan_dirs: Vec<PathBuf>) -> Self {
        let profile_root = default_profile_root(&cache_path);
        Self {
            cache_path,
            scan_dirs,
            profile_root,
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

    /// Spawn `argv` isolated into `wayland_display` using this launcher's profile root and
    /// process registry.
    pub fn spawn_isolated_wayland_app(
        &mut self,
        argv: &[String],
        wayland_display: &str,
        runtime_dir: Option<&Path>,
    ) -> Result<TrackedAppInfo, String> {
        self.registry.spawn_isolated_wayland_app(
            argv,
            wayland_display,
            runtime_dir,
            &self.profile_root,
        )
    }

    /// Spawn a native OS application (e.g. macOS `.app` bundle via `open -n -a ...`) and track
    /// it in the host's process registry.
    pub fn spawn_native_app(&mut self, argv: &[String]) -> Result<TrackedAppInfo, String> {
        self.registry.spawn_native_app(argv)
    }

    /// Non-blockingly reap exited tracked child processes.
    pub fn reap(&mut self) -> Vec<u32> {
        self.registry.reap()
    }

    /// Reap exited processes and return metadata for currently running tracked children.
    pub fn list_running(&mut self) -> Vec<TrackedAppInfo> {
        self.registry.list_running()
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
        let cmd = build_isolated_wayland_command(
            "firefox",
            &["--new-instance".to_owned()],
            "glyph-stage-42",
            Some(rt),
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
        // Explicitly scheduled for removal (`None`), independent of ambient test environment.
        assert_eq!(envs.get(OsStr::new("DISPLAY")), Some(&None));
        assert_eq!(envs.get(OsStr::new("WAYLAND_SOCKET")), Some(&None));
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

        // 1. Verify child receives Wayland vars and does NOT inherit DISPLAY / WAYLAND_SOCKET.
        let script = format!(
            "printf 'WAYLAND_DISPLAY=%s\\nXDG_RUNTIME_DIR=%s\\nQT_QPA_PLATFORM=%s\\nGDK_BACKEND=%s\\nMOZ_ENABLE_WAYLAND=%s\\nSDL_VIDEODRIVER=%s\\nWINIT_UNIX_BACKEND=%s\\nELECTRON_OZONE_PLATFORM_HINT=%s\\nDISPLAY=%s\\nWAYLAND_SOCKET=%s\\n' \
             \"${{WAYLAND_DISPLAY:-UNSET}}\" \"${{XDG_RUNTIME_DIR:-UNSET}}\" \"${{QT_QPA_PLATFORM:-UNSET}}\" \"${{GDK_BACKEND:-UNSET}}\" \"${{MOZ_ENABLE_WAYLAND:-UNSET}}\" \"${{SDL_VIDEODRIVER:-UNSET}}\" \"${{WINIT_UNIX_BACKEND:-UNSET}}\" \"${{ELECTRON_OZONE_PLATFORM_HINT:-UNSET}}\" \"${{DISPLAY:-UNSET}}\" \"${{WAYLAND_SOCKET:-UNSET}}\" > '{}'",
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
        assert!(dumped.contains("QT_QPA_PLATFORM=wayland\n"), "{dumped}");
        assert!(dumped.contains("GDK_BACKEND=wayland\n"), "{dumped}");
        assert!(dumped.contains("MOZ_ENABLE_WAYLAND=1\n"), "{dumped}");
        assert!(dumped.contains("SDL_VIDEODRIVER=wayland\n"), "{dumped}");
        assert!(dumped.contains("WINIT_UNIX_BACKEND=wayland\n"), "{dumped}");
        assert!(
            dumped.contains("ELECTRON_OZONE_PLATFORM_HINT=wayland\n"),
            "{dumped}"
        );
        assert!(dumped.contains("DISPLAY=UNSET\n"), "{dumped}");
        assert!(dumped.contains("WAYLAND_SOCKET=UNSET\n"), "{dumped}");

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
}
