//! Launched apps: their log files, the tracked process registry, and how they exited.

use super::*;

pub(super) fn sanitize_app_log_stem(name: &str) -> String {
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

pub(super) fn create_app_log_file(
    app_log_dir: &Path,
    name: &str,
) -> Result<(PathBuf, File), String> {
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

pub(super) fn read_log_tail(path: &Path, max_bytes: usize) -> Option<String> {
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

pub(super) fn exit_status_parts(status: ExitStatus) -> (Option<i32>, Option<i32>) {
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

pub(super) fn attach_app_stdio(cmd: &mut Command, log_file: Option<File>) {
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

pub(super) fn build_isolated_wayland_command(
    program: &str,
    args: &[String],
    wayland_display: &str,
    runtime_dir: Option<&Path>,
    extra_env: &BTreeMap<String, Option<String>>,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let nested = nested_wayland_terminal_env(wayland_display, runtime_dir);
    for (key, val) in nested.iter().chain(extra_env) {
        match val {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    cmd
}

pub(super) fn check_argv(argv: &[String]) -> Result<(), String> {
    match argv.first() {
        None => Err("empty argv".to_owned()),
        Some(program) if program.trim().is_empty() => Err("empty program name".to_owned()),
        Some(_) => Ok(()),
    }
}

pub(super) fn display_app_name(argv: &[String], fallback_program: &str) -> String {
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

pub(super) struct TrackedChild {
    info: TrackedAppInfo,
    launched_at: Instant,
    pub(super) child: Child,
}

/// Whether `port` is a valid decimal TCP/UDP port in `1..=65535`.
pub(crate) fn has_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

/// Split an authority's `host[:port]` (supporting bracketed IPv6 `[::1]:8080`) into `(host, port)`.
pub(crate) fn split_authority_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        if ip.is_empty() {
            return None;
        }
        if after.is_empty() {
            return Some((authority, None));
        }
        let port = after.strip_prefix(':')?;
        return has_valid_port(port).then_some((&authority[..=ip.len() + 1], Some(port)));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') || !has_valid_port(port) {
            return None;
        }
        return Some((host, Some(port)));
    }
    Some((authority, None))
}

/// Whether `host` is a loopback or private/link-local LAN IPv4 address (defaults to `http://`).
pub(crate) fn is_local_or_private_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") || host == "[::1]" {
        return true;
    }
    host.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|ip| ip.is_loopback() || ip.is_private() || ip.is_link_local())
}

/// Validate and scheme-normalize an `http://` or `https://` URL (UTF-8 char-boundary safe,
/// rejecting control/whitespace characters, empty hosts, and malformed ports).
#[must_use]
pub fn validate_http_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let normalized = if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        format!("https://{}", &trimmed[8..])
    } else if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        format!("http://{}", &trimmed[7..])
    } else {
        return None;
    };
    let after = normalized
        .strip_prefix("https://")
        .or_else(|| normalized.strip_prefix("http://"))?;
    let authority = after.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let (host, _) = split_authority_host_port(host_port)?;
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    if host.starts_with('-') || host.ends_with('-') {
        return None;
    }
    Some(normalized)
}

/// Whether `path` points to a regular executable file (following symlinks).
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
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve a bare executable name (no path separators) against absolute `PATH` entries, then
/// standard user install dirs (`$HOME/.local/bin`, and on macOS `/opt/homebrew/bin` and
/// `/usr/local/bin`) so GUI-launched Stage bundles with a minimal `PATH` can still launch tools
/// like `machine-agents` or `glyph-web`. Relative `PATH` entries are skipped so `Command::current_dir`
/// cannot redirect execution into a child's working directory.
#[must_use]
pub fn resolve_bare_executable_with_env(
    program: &str,
    path_env: Option<&OsStr>,
    home: Option<&OsStr>,
    is_macos: bool,
) -> Option<PathBuf> {
    if program.is_empty() || program.contains('/') || program.contains('\\') {
        return None;
    }
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(program);
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        let local_bin = PathBuf::from(home).join(".local/bin").join(program);
        if is_executable_file(&local_bin) {
            return Some(local_bin);
        }
    }
    if is_macos {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let cand = Path::new(dir).join(program);
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

/// Resolve a bare executable name using the current process environment.
#[must_use]
pub fn resolve_bare_executable(program: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    let home = std::env::var_os("HOME");
    resolve_bare_executable_with_env(
        program,
        path_env.as_deref(),
        home.as_deref(),
        cfg!(target_os = "macos"),
    )
}

/// Locate the optional `glyph-web` binary without any compile-time dependency on CEF:
/// checks `PATH`, `$HOME/.local/bin/glyph-web`, and (on macOS)
/// `$HOME/.local/share/glyph-web/GlyphWeb.app/Contents/MacOS/GlyphWeb`.
#[must_use]
pub fn resolve_glyph_web_executable_with_env(
    path_env: Option<&OsStr>,
    home: Option<&OsStr>,
    is_macos: bool,
) -> Option<PathBuf> {
    if let Some(found) = resolve_bare_executable_with_env("glyph-web", path_env, home, is_macos) {
        return Some(found);
    }
    if is_macos {
        if let Some(home) = home.filter(|h| !h.is_empty()) {
            let bundle_bin = PathBuf::from(home)
                .join(".local/share/glyph-web/GlyphWeb.app/Contents/MacOS/GlyphWeb");
            if is_executable_file(&bundle_bin) {
                return Some(bundle_bin);
            }
        }
    }
    None
}

/// Locate the optional `glyph-web` binary using the current process environment.
#[must_use]
pub fn resolve_glyph_web_executable() -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    let home = std::env::var_os("HOME");
    resolve_glyph_web_executable_with_env(
        path_env.as_deref(),
        home.as_deref(),
        cfg!(target_os = "macos"),
    )
}

/// Build the argv to open an `http(s)://` URL: uses `glyph-web open --surface-socket <sock> <url>`
/// when both `glyph-web` and a bound Stage `SurfacePort` socket are available, otherwise falls
/// back to the host OS browser (`open` on macOS, `xdg-open` on Linux).
///
/// Returns `(argv, uses_glyph_web)`.
pub fn plan_open_url_argv(
    url: &str,
    glyph_web_bin: Option<&Path>,
    surface_socket: Option<&Path>,
    is_macos: bool,
) -> Result<(Vec<String>, bool), String> {
    let normalized = validate_http_url(url)
        .ok_or_else(|| "URL must be a valid http:// or https:// URL".to_owned())?;
    if let (Some(bin), Some(sock)) = (glyph_web_bin, surface_socket) {
        return Ok((
            vec![
                bin.to_string_lossy().into_owned(),
                "open".to_owned(),
                "--surface-socket".to_owned(),
                sock.to_string_lossy().into_owned(),
                normalized,
            ],
            true,
        ));
    }
    let opener = if is_macos { "open" } else { "xdg-open" };
    Ok((vec![opener.to_owned(), normalized], false))
}

/// Registry of child processes launched by this host, enabling non-blocking reaping and
/// exact-PID termination strictly scoped to owned children (never arbitrary OS PIDs).
#[derive(Default)]
pub struct TrackedProcessRegistry {
    pub(super) processes: BTreeMap<u32, TrackedChild>,
    /// Children sent `SIGTERM` that have not exited yet; surfaced in [`Self::list_running`] with
    /// `terminating: true` and escalated to `SIGKILL` on a second [`Self::kill_pid`].
    pub(super) terminating: BTreeMap<u32, TrackedChild>,
    /// Recently reaped child exit summaries waiting to be drained by [`Self::reap`].
    pending_exits: Vec<ExitedApp>,
    /// Stage's active `ControlPort` socket path, exported to launched children as
    /// `GLYPH_STAGE_SOCKET` (or explicitly removed when `None`).
    control_socket: Option<PathBuf>,
    /// Stage's active `SurfacePort` socket path, exported to launched children as
    /// `GLYPH_STAGE_SURFACE_SOCKET` (or explicitly removed when `None`).
    surface_socket: Option<PathBuf>,
    #[cfg(test)]
    exec_search_override: Option<(Option<std::ffi::OsString>, Option<std::ffi::OsString>)>,
    #[cfg(test)]
    pub(super) reaped_in_kill: Vec<(u32, std::process::ExitStatus)>,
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

    /// Configure the Stage `ControlPort` socket path exported as `GLYPH_STAGE_SOCKET` to launched
    /// child apps (`None` removes any inherited `GLYPH_STAGE_SOCKET`).
    pub fn set_control_socket(&mut self, socket: Option<PathBuf>) {
        self.control_socket = socket;
    }

    /// Active Stage `ControlPort` socket path exported to launched apps, if any.
    #[cfg(test)]
    #[must_use]
    pub fn control_socket(&self) -> Option<&Path> {
        self.control_socket.as_deref()
    }

    /// Configure the Stage `SurfacePort` socket path exported as `GLYPH_STAGE_SURFACE_SOCKET` to
    /// launched child apps (`None` removes any inherited `GLYPH_STAGE_SURFACE_SOCKET`).
    pub fn set_surface_socket(&mut self, socket: Option<PathBuf>) {
        self.surface_socket = socket;
    }

    /// Active Stage `SurfacePort` socket path exported to launched apps, if any.
    #[cfg(test)]
    #[must_use]
    pub fn surface_socket(&self) -> Option<&Path> {
        self.surface_socket.as_deref()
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

    /// Spawn `argv` isolated into `wayland_display` (single-instance browsers and editors get a
    /// profile under `profile_root`), exporting Wayland toolkit vars and unsetting the outer
    /// session's display and activation vars. Output goes to a private log under `app_log_dir`
    /// (else `/dev/null`); the child runs in `working_dir` when that is a directory.
    pub fn spawn_isolated_wayland_app(
        &mut self,
        argv: &[String],
        wayland_display: &str,
        runtime_dir: Option<&Path>,
        profile_root: &Path,
        app_log_dir: Option<&Path>,
        working_dir: Option<&Path>,
    ) -> Result<TrackedAppInfo, String> {
        check_argv(argv)?;
        if wayland_display.trim().is_empty() {
            return Err("no WAYLAND_DISPLAY".to_owned());
        }
        let isolated = isolate_app_launch(argv, profile_root)?;
        check_argv(&isolated.argv)?;
        let mut launch_argv = isolated.argv.clone();
        let target_idx = unwrap_env_prefix(&launch_argv);
        if let Some(target_prog) = launch_argv.get(target_idx).cloned() {
            if let Some(resolved) = self.resolve_exec(&target_prog) {
                launch_argv[target_idx] = resolved.to_string_lossy().into_owned();
            }
        }
        if target_idx > 0 {
            if let Some(resolved_env) = self.resolve_exec(&launch_argv[0]) {
                launch_argv[0] = resolved_env.to_string_lossy().into_owned();
            }
        }
        let cmd = build_isolated_wayland_command(
            &launch_argv[0],
            &launch_argv[1..],
            wayland_display,
            runtime_dir,
            &isolated.extra_env,
        );
        self.spawn_tracked(
            cmd,
            isolated.argv,
            isolated.isolated_profile,
            app_log_dir,
            working_dir,
        )
    }

    fn resolve_exec(&self, program: &str) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some((path_env, home)) = &self.exec_search_override {
            return resolve_bare_executable_with_env(
                program,
                path_env.as_deref(),
                home.as_deref(),
                cfg!(target_os = "macos"),
            );
        }
        resolve_bare_executable(program)
    }

    #[cfg(test)]
    pub(crate) fn set_exec_search_override_for_test(
        &mut self,
        path_env: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    ) {
        self.exec_search_override = Some((path_env, home));
    }

    /// Synchronously wait for all tracked child processes in tests (zero wall-clock sleeps).
    #[cfg(test)]
    pub(crate) fn wait_all_for_test(&mut self) -> Vec<ExitedApp> {
        for (_, mut entry) in std::mem::take(&mut self.processes) {
            let status = entry.child.wait().ok();
            Self::record_exit(&mut self.pending_exits, &entry, status, false);
        }
        for (_, mut entry) in std::mem::take(&mut self.terminating) {
            let status = entry.child.wait().ok();
            Self::record_exit(&mut self.pending_exits, &entry, status, true);
        }
        std::mem::take(&mut self.pending_exits)
    }

    /// Starts a native app or detached helper as-is: no nested Wayland display, no isolated
    /// profile (resolving bare binary names against user bin dirs when omitted from `PATH`).
    pub(super) fn spawn_native_app(
        &mut self,
        argv: &[String],
        app_log_dir: Option<&Path>,
        working_dir: Option<&Path>,
    ) -> Result<TrackedAppInfo, String> {
        check_argv(argv)?;
        let mut launch_argv = argv.to_vec();
        let target_idx = unwrap_env_prefix(&launch_argv);
        if let Some(target_prog) = launch_argv.get(target_idx).cloned() {
            if let Some(resolved) = self.resolve_exec(&target_prog) {
                launch_argv[target_idx] = resolved.to_string_lossy().into_owned();
            }
        }
        if target_idx > 0 {
            if let Some(resolved_env) = self.resolve_exec(&launch_argv[0]) {
                launch_argv[0] = resolved_env.to_string_lossy().into_owned();
            }
        }
        let mut cmd = Command::new(&launch_argv[0]);
        cmd.args(&launch_argv[1..]);
        self.spawn_tracked(cmd, argv.to_vec(), None, app_log_dir, working_dir)
    }

    /// Spawn `cmd` (whose argv is `argv`, already checked) in its own process group, stdin from
    /// `/dev/null` and stdout/stderr into a fresh private log under `app_log_dir` (else
    /// `/dev/null`), in `working_dir` when that is a directory, and track the child.
    pub(super) fn spawn_tracked(
        &mut self,
        mut cmd: Command,
        argv: Vec<String>,
        isolated_profile: Option<PathBuf>,
        app_log_dir: Option<&Path>,
        working_dir: Option<&Path>,
    ) -> Result<TrackedAppInfo, String> {
        self.reap_internal();
        let name = display_app_name(&argv, &argv[0]);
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
        let working_dir = working_dir.filter(|d| d.is_dir());
        if let Some(dir) = working_dir {
            cmd.current_dir(dir);
        }
        match self.control_socket.as_deref() {
            Some(sock) => {
                cmd.env("GLYPH_STAGE_SOCKET", sock);
            }
            None => {
                cmd.env_remove("GLYPH_STAGE_SOCKET");
            }
        }
        match self.surface_socket.as_deref() {
            Some(sock) => {
                cmd.env("GLYPH_STAGE_SURFACE_SOCKET", sock);
            }
            None => {
                cmd.env_remove("GLYPH_STAGE_SURFACE_SOCKET");
            }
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
                return Err(format!("spawn {:?} failed: {err}", argv[0]));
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
            profile = ?isolated_profile,
            working_dir = ?working_dir,
            log_path = ?log_path,
            "glyph-host: launched app"
        );
        let info = TrackedAppInfo {
            pid,
            name,
            argv,
            launched_at_unix_ms,
            isolated_profile,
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
}
