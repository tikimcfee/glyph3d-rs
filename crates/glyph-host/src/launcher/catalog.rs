//! The installed-app list: where to scan, desktop entries and macOS bundles, Exec and command-line parsing, and the on-disk cache.

use super::*;

pub(super) fn default_cache_path_with_env(
    xdg_cache_home: Option<&OsStr>,
    home: Option<&OsStr>,
    is_macos: bool,
) -> PathBuf {
    if let Some(xdg) = xdg_cache_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg)
            .join(crate::APP_NAME)
            .join("apps-v1.json");
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        let base = PathBuf::from(home);
        if is_macos {
            return base
                .join("Library")
                .join("Caches")
                .join(crate::APP_NAME)
                .join("apps-v1.json");
        }
        return base
            .join(".cache")
            .join(crate::APP_NAME)
            .join("apps-v1.json");
    }
    #[cfg(unix)]
    let fallback_dir = {
        let uid = local_sock::current_euid();
        PathBuf::from("/tmp").join(format!("{}-uid-{uid}", crate::APP_NAME))
    };
    #[cfg(not(unix))]
    let fallback_dir = std::env::temp_dir().join(crate::APP_NAME);
    fallback_dir.join("apps-v1.json")
}

/// Resolve the default launcher cache path:
/// `$XDG_CACHE_HOME/<APP_NAME>/apps-v1.json`, else `$HOME/.cache/<APP_NAME>/apps-v1.json`
/// (Linux) / `$HOME/Library/Caches/<APP_NAME>/apps-v1.json` (macOS), else
/// `/tmp/<APP_NAME>-uid-<euid>/apps-v1.json` ([`crate::APP_NAME`]).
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

/// Default per-app stdout/stderr log directory derived from `cache_path`: `<cache_dir>/apps`.
#[must_use]
pub fn default_app_log_dir(cache_path: &Path) -> PathBuf {
    match cache_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join("apps"),
        None => PathBuf::from("apps"),
    }
}

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn default_scan_dirs_linux_with_env(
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
pub(super) fn default_scan_dirs_macos_with_env(home: Option<&OsStr>) -> Vec<PathBuf> {
    let mut raw = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
    ];
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        raw.push(PathBuf::from(home).join("Applications"));
    }
    dedup_paths(raw)
}

pub(super) fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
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

/// Split `input` on unquoted whitespace, honouring `'...'`, `"..."` and `\` escapes (inside double
/// quotes only `\"`, `\\`, `\$` and `` \` `` are escapes). Never fails: returns the tokens it
/// could form and the first syntax problem (unclosed quote or dangling backslash), if any.
pub(super) fn split_quoted(input: &str) -> (Vec<String>, Option<&'static str>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Normal,
        Single,
        Double,
    }

    let mut args = Vec::new();
    let mut problem = None;
    let mut cur = String::new();
    let mut in_token = false;
    let mut mode = Mode::Normal;
    let mut chars = input.chars();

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
                    match chars.next() {
                        Some(next) => cur.push(next),
                        None => {
                            cur.push('\\');
                            problem.get_or_insert("trailing backslash");
                        }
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
                '\\' => match chars.next() {
                    Some(next @ ('"' | '\\' | '$' | '`')) => cur.push(next),
                    Some(next) => {
                        cur.push('\\');
                        cur.push(next);
                    }
                    None => {
                        problem.get_or_insert("unclosed double quote");
                    }
                },
                other => cur.push(other),
            },
        }
    }
    match mode {
        Mode::Single => {
            problem.get_or_insert("unclosed single quote");
        }
        Mode::Double => {
            problem.get_or_insert("unclosed double quote");
        }
        Mode::Normal => {}
    }
    if in_token {
        args.push(cur);
    }
    (args, problem)
}

/// Shell-like command line parser supporting single quotes (`'...'`), double quotes (`"..."`),
/// and backslash escapes. Returns an explicit error on unclosed quotes or dangling escapes.
pub fn parse_command_line(input: &str) -> Result<Vec<String>, String> {
    match split_quoted(input) {
        (args, None) => Ok(args),
        (_, Some(problem)) => Err(problem.to_owned()),
    }
}

/// Split a freedesktop `Exec=` line into argv, unquoting `"..."`, `'...'`, and `\` escapes,
/// converting `%%` -> `%`, and stripping freedesktop field codes (`%u`, `%U`, `%f`, `%F`,
/// `%i`, `%c`, `%k`). Tolerant of malformed lines (never panics).
#[cfg(any(not(target_os = "macos"), test))]
#[must_use]
pub fn parse_desktop_exec(exec_value: &str) -> Vec<String> {
    let (raw_tokens, _) = split_quoted(exec_value);
    let mut out = Vec::with_capacity(raw_tokens.len());
    for token in raw_tokens {
        let (expanded, stripped_field_code) = strip_desktop_field_codes(&token);
        if expanded.is_empty() && stripped_field_code {
            continue;
        }
        out.push(expanded);
    }
    // Drop a leading empty argv[0] if one somehow survived malformed input.
    if out.first().is_some_and(|s| s.trim().is_empty()) {
        out.clear();
    }
    out
}

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn strip_desktop_field_codes(token: &str) -> (String, bool) {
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

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn unescape_desktop_string(val: &str) -> String {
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

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn parse_desktop_keywords(val: &str) -> Vec<String> {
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
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DesktopParseOutcome {
    Entry(AppEntry),
    /// Valid `[Desktop Entry]` that is hidden, non-display, or non-application.
    Skipped,
    /// Malformed or missing `[Desktop Entry]` group.
    Invalid,
}

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn is_executable_file(path: &Path) -> bool {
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

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn is_try_exec_available(try_exec: &str, path_env: Option<&OsStr>) -> bool {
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

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn parse_desktop_entry_detailed(
    contents: &str,
    id: &str,
    source_path: Option<PathBuf>,
) -> DesktopParseOutcome {
    let path_env = std::env::var_os("PATH");
    parse_desktop_entry_detailed_with_path(contents, id, source_path, path_env.as_deref())
}

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn parse_desktop_entry_detailed_with_path(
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

pub(super) fn read_small_text_file(path: &Path, max_bytes: u64) -> Option<String> {
    String::from_utf8(local_sock::read_bounded(path, max_bytes).ok()?).ok()
}

/// Scan `scan_dirs` for freedesktop `.desktop` application entries (earlier directory wins
/// per desktop file basename).
#[cfg(any(not(target_os = "macos"), test))]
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

#[cfg(any(target_os = "macos", test))]
/// Lightweight XML `Info.plist` string value lookup for `CFBundleDisplayName` / `CFBundleName`.
pub(super) fn extract_xml_plist_string(plist: &str, key: &str) -> Option<String> {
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

#[cfg(any(target_os = "macos", test))]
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

pub(super) fn sort_app_entries(entries: &mut [AppEntry]) {
    entries.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
}

pub(super) fn scan_platform_dirs(scan_dirs: &[PathBuf]) -> Vec<AppEntry> {
    #[cfg(target_os = "macos")]
    {
        scan_macos_app_bundles(scan_dirs)
    }
    #[cfg(not(target_os = "macos"))]
    {
        scan_linux_desktop_entries(scan_dirs)
    }
}

pub(super) fn stat_scan_dir_mtimes(scan_dirs: &[PathBuf]) -> BTreeMap<String, u64> {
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

/// Read a v1 [`LauncherCacheFile`] from `path` with [`local_sock::read_bounded`], after
/// verifying its parent is a private directory (so no other user can place or swap the file).
pub fn load_launcher_cache(path: &Path) -> Result<Option<LauncherCacheFile>, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if matches!(fs::symlink_metadata(parent), Err(ref e) if e.kind() == io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        local_sock::verify_existing_private_dir(parent, "launcher cache parent")?;
    }
    local_sock::sweep_stale_tmp_files(path, STALE_TMP_AGE);
    let bytes = match local_sock::read_bounded(path, MAX_CACHE_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed reading launcher cache: {e}")),
    };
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

/// Write `cache` to `path` with [`local_sock::write_atomic`] (`0o600`), creating a missing
/// parent directory `0o700` and refusing an untrusted one.
pub fn save_launcher_cache(path: &Path, cache: &LauncherCacheFile) -> Result<(), String> {
    if cache.version != LAUNCHER_CACHE_VERSION {
        return Err(format!(
            "cannot save unsupported launcher cache version {} (expected {LAUNCHER_CACHE_VERSION})",
            cache.version
        ));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_private_dir(parent, "launcher cache parent")?;
    }
    let mut payload = serde_json::to_vec_pretty(cache)
        .map_err(|e| format!("failed serializing launcher cache: {e}"))?;
    payload.push(b'\n');
    local_sock::write_atomic(path, &payload)
        .map_err(|e| format!("failed saving launcher cache: {e}"))
}
