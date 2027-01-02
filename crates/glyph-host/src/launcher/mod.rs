//! Lazy-loaded, mtime-validated write-through application launcher cache, nested app isolation
//! profiles, shell-like command line parsing, and tracked child process registry.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::providers::terminal::nested_wayland_terminal_env;

mod catalog;
mod isolate;
mod process;

pub use catalog::*;
pub use isolate::*;
pub use process::*;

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
    /// Create a lazy [`AppLauncher`] at [`default_cache_path`] with OS-default scan directories,
    /// isolated profiles in `<stage_state_dir>/profiles` and per-app logs in
    /// `<stage_state_dir>/apps` (out of reach of cache cleaners), pruning stale per-app logs beyond
    /// [`MAX_APP_LOG_FILES`].
    #[must_use]
    pub fn with_default_path() -> Self {
        let cache_path = default_cache_path();
        let state_dir = crate::state_store::stage_state_dir();
        let profile_root = state_dir.join("profiles");
        let app_log_dir = state_dir.join("apps");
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

    /// Set the active Stage `ControlPort` socket path exported as `GLYPH_STAGE_SOCKET` into
    /// launched child apps (`None` unsets any inherited `GLYPH_STAGE_SOCKET`).
    pub fn set_control_socket(&mut self, socket: Option<PathBuf>) {
        self.registry.set_control_socket(socket);
    }

    /// Active Stage `ControlPort` socket path exported to launched apps, if any.
    #[cfg(test)]
    #[must_use]
    pub fn control_socket(&self) -> Option<&Path> {
        self.registry.control_socket()
    }

    /// Set the active Stage `SurfacePort` socket path exported as `GLYPH_STAGE_SURFACE_SOCKET`
    /// into launched child apps (`None` unsets any inherited `GLYPH_STAGE_SURFACE_SOCKET`).
    pub fn set_surface_socket(&mut self, socket: Option<PathBuf>) {
        self.registry.set_surface_socket(socket);
    }

    /// Active Stage `SurfacePort` socket path exported to launched apps, if any.
    #[cfg(test)]
    #[must_use]
    pub fn surface_socket(&self) -> Option<&Path> {
        self.registry.surface_socket()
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
        self.registry.spawn_isolated_wayland_app(
            argv,
            wayland_display,
            runtime_dir,
            &self.profile_root,
            Some(&self.app_log_dir),
            working_dir.as_deref(),
        )
    }

    /// Starts a native app or detached helper without nested Wayland isolation.
    pub fn spawn_native_app(&mut self, argv: &[String]) -> Result<TrackedAppInfo, String> {
        let working_dir = self.working_dir_for_argv(argv);
        self.registry
            .spawn_native_app(argv, Some(&self.app_log_dir), working_dir.as_deref())
    }

    /// Non-blockingly reap exited tracked child processes and return their diagnostic summaries.
    pub fn reap(&mut self) -> Vec<ExitedApp> {
        self.registry.reap()
    }

    /// Reap exited processes and return metadata for currently running tracked children.
    pub fn list_running(&mut self) -> Vec<TrackedAppInfo> {
        self.registry.list_running()
    }

    /// Synchronously wait for all tracked child processes in tests (zero wall-clock sleeps).
    #[cfg(test)]
    pub(crate) fn wait_all_for_test(&mut self) -> Vec<ExitedApp> {
        self.registry.wait_all_for_test()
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
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    /// Parse one freedesktop `.desktop` file (`[Desktop Entry]` section only).
    ///
    /// Returns `None` when `NoDisplay=true`, `Hidden=true`, `Type != Application`, or `Name`/`Exec`
    /// are missing or empty.
    pub(crate) fn parse_desktop_entry(
        contents: &str,
        id: &str,
        source_path: Option<PathBuf>,
    ) -> Option<AppEntry> {
        match parse_desktop_entry_detailed(contents, id, source_path) {
            DesktopParseOutcome::Entry(entry) => Some(entry),
            DesktopParseOutcome::Skipped | DesktopParseOutcome::Invalid => None,
        }
    }

    /// Inject isolated nested-compositor profile / single-instance flags for browsers and editors
    /// that would otherwise forward a window open request to an outer desktop session over DBus/IPC.
    ///
    /// Convenience wrapper around [`isolate_app_launch`] returning `(argv, isolated_profile)`.
    pub(crate) fn isolate_app_argv(
        argv: &[String],
        profile_root: &Path,
    ) -> Result<(Vec<String>, Option<PathBuf>), String> {
        let isolated = isolate_app_launch(argv, profile_root)?;
        Ok((isolated.argv, isolated.isolated_profile))
    }

    impl TrackedProcessRegistry {
        /// Spawn a native OS application command without a nested Wayland display (macOS `.app`
        /// bundles via `open -n -a ...`). Output and cwd as for [`Self::spawn_isolated_wayland_app`].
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

    impl AppLauncher {
        pub(crate) fn is_loaded(&self) -> bool {
            self.loaded
        }

        /// Whether the most recent load/refresh served entries directly from the JSON cache without
        /// traversing any scan directories.
        pub(crate) fn last_load_was_cache_hit(&self) -> bool {
            self.last_load_was_cache_hit
        }

        /// Number of full directory scans executed by this launcher instance.
        pub(crate) fn scan_count(&self) -> u64 {
            self.scan_count
        }

        /// Return the application catalog, lazy-loading from cache or scanning on first call.
        pub(crate) fn entries(&mut self) -> &[AppEntry] {
            self.ensure_loaded()
        }

        pub(crate) fn registry_mut(&mut self) -> &mut TrackedProcessRegistry {
            &mut self.registry
        }
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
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
        // Desktop Exec lines share the tokenizer but tolerate the same mistakes.
        assert_eq!(
            parse_desktop_exec("app \"unclosed arg"),
            vec!["app".to_owned(), "unclosed arg".to_owned()]
        );
        assert_eq!(
            parse_desktop_exec("app trailing\\"),
            vec!["app".to_owned(), "trailing\\".to_owned()]
        );
        assert_eq!(
            parse_desktop_exec("app 'it''s' %U --x=%%"),
            vec!["app".to_owned(), "its".to_owned(), "--x=%".to_owned()]
        );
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

        // 4. Group-writable leaf directory MUST be rejected on save and on load.
        let gw_leaf = root.join("gw-leaf");
        fs::create_dir_all(&gw_leaf).unwrap();
        fs::set_permissions(&gw_leaf, fs::Permissions::from_mode(0o720)).unwrap();
        assert!(
            save_launcher_cache(&gw_leaf.join("apps-v1.json"), &cache).is_err(),
            "group-writable leaf directory must be rejected"
        );
        let private_leaf = root.join("private-leaf");
        let private_cache = private_leaf.join("apps-v1.json");
        save_launcher_cache(&private_cache, &cache).expect("save in private leaf");
        fs::set_permissions(&private_leaf, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(
            load_launcher_cache(&private_cache).is_err(),
            "cache under a group-writable parent must be rejected"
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
        #[cfg(not(target_os = "macos"))]
        {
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
        }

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
            .spawn_native_app(&["sleep".to_owned(), "30".to_owned()], None, None)
            .expect("spawn sleep");
        assert_eq!(reg.resolve_tracked_pid(info.pid), Some(info.pid));

        reg.kill_pid(info.pid).expect("kill tracked sleep");
        let _ = reg.wait_terminating_for_test();
        assert_eq!(reg.resolve_tracked_pid(info.pid), None);
    }

    #[cfg(unix)]
    #[test]
    fn launcher_exports_or_removes_glyph_stage_socket_for_children() {
        let root = scratch_dir("stage-sock-env");
        let log_dir = root.join("logs");
        let sock = root.join("control-default.sock");
        let mut reg = TrackedProcessRegistry::new();

        // 1. When set, launched children inherit GLYPH_STAGE_SOCKET and GLYPH_STAGE_SURFACE_SOCKET.
        let surf_sock = root.join("glyph-stage-default-surface.sock");
        reg.set_control_socket(Some(sock.clone()));
        reg.set_surface_socket(Some(surf_sock.clone()));
        let info = reg
            .spawn_native_app(
                &[
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "printf 'SOCK=%s|SURF=%s' \"$GLYPH_STAGE_SOCKET\" \"$GLYPH_STAGE_SURFACE_SOCKET\""
                        .to_owned(),
                ],
                Some(&log_dir),
                None,
            )
            .expect("spawn env probe");
        let log_path = info.log_path.clone().expect("child log file");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while reg.active_count() > 0 && std::time::Instant::now() < deadline {
            let _ = reg.reap();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let content = fs::read_to_string(&log_path).expect("read child log");
        assert_eq!(
            content,
            format!("SOCK={}|SURF={}", sock.display(), surf_sock.display())
        );

        // 2. When cleared (e.g. --stage-socket none / --stage-surface-socket none), both are absent.
        reg.set_control_socket(None);
        reg.set_surface_socket(None);
        let info2 = reg
            .spawn_native_app(
                &[
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "printf 'SOCK=%s|SURF=%s' \"${GLYPH_STAGE_SOCKET-UNSET}\" \"${GLYPH_STAGE_SURFACE_SOCKET-UNSET}\""
                        .to_owned(),
                ],
                Some(&log_dir),
                None,
            )
            .expect("spawn unset probe");
        let log_path2 = info2.log_path.clone().expect("child log file 2");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while reg.active_count() > 0 && std::time::Instant::now() < deadline {
            let _ = reg.reap();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let content2 = fs::read_to_string(&log_path2).expect("read child log 2");
        assert_eq!(content2, "SOCK=UNSET|SURF=UNSET");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_bare_and_glyph_web_executable_handles_minimal_path_and_macos_bundle() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("glyph-launcher-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let path_dir = root.join("path-bin");
        let home = root.join("home");
        let local_bin = home.join(".local/bin");
        let mac_bundle = home.join(".local/share/glyph-web/GlyphWeb.app/Contents/MacOS");
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&local_bin).unwrap();
        fs::create_dir_all(&mac_bundle).unwrap();

        let make_exec = |p: &Path| {
            fs::write(p, b"#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(p, perms).unwrap();
        };

        // Non-executable file in ~/.local/bin is ignored.
        let non_exec = local_bin.join("machine-agents");
        fs::write(&non_exec, b"not exec").unwrap();
        assert_eq!(
            resolve_bare_executable_with_env(
                "machine-agents",
                Some(path_dir.as_os_str()),
                Some(home.as_os_str()),
                true,
            ),
            None
        );

        // Making ~/.local/bin/machine-agents executable resolves even when PATH omits ~/.local/bin.
        make_exec(&non_exec);
        assert_eq!(
            resolve_bare_executable_with_env(
                "machine-agents",
                Some(path_dir.as_os_str()),
                Some(home.as_os_str()),
                true,
            ),
            Some(non_exec.clone())
        );

        // Explicit path with `/` is never re-resolved.
        assert_eq!(
            resolve_bare_executable_with_env(
                "/usr/bin/env",
                Some(path_dir.as_os_str()),
                Some(home.as_os_str()),
                true,
            ),
            None
        );

        // macOS GlyphWeb.app bundle fallback resolves when neither PATH nor ~/.local/bin has it.
        let bundle_exec = mac_bundle.join("GlyphWeb");
        make_exec(&bundle_exec);
        assert_eq!(
            resolve_glyph_web_executable_with_env(
                Some(path_dir.as_os_str()),
                Some(home.as_os_str()),
                false,
            ),
            None,
            "Linux should not probe macOS .app bundle"
        );
        assert_eq!(
            resolve_glyph_web_executable_with_env(
                Some(path_dir.as_os_str()),
                Some(home.as_os_str()),
                true,
            ),
            Some(bundle_exec)
        );

        // ~/.local/bin/glyph-web takes priority over bundle fallback; PATH takes priority over both.
        let local_web = local_bin.join("glyph-web");
        make_exec(&local_web);
        assert_eq!(
            resolve_glyph_web_executable_with_env(
                Some(path_dir.as_os_str()),
                Some(home.as_os_str()),
                true,
            ),
            Some(local_web)
        );
        let path_web = path_dir.join("glyph-web");
        make_exec(&path_web);
        assert_eq!(
            resolve_glyph_web_executable_with_env(
                Some(path_dir.as_os_str()),
                Some(home.as_os_str()),
                true,
            ),
            Some(path_web)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_open_url_argv_prefers_glyph_web_and_falls_back_cleanly() {
        let bin = Path::new("/opt/bin/glyph-web");
        let sock = Path::new("/tmp/glyph-stage-default-surface.sock");

        let (argv, uses_web) =
            plan_open_url_argv("https://github.com", Some(bin), Some(sock), true).unwrap();
        assert!(uses_web);
        assert_eq!(
            argv,
            vec![
                "/opt/bin/glyph-web",
                "open",
                "--surface-socket",
                "/tmp/glyph-stage-default-surface.sock",
                "https://github.com"
            ]
        );

        // Missing glyph-web or missing SurfacePort falls back to OS browser.
        let (argv_mac, uses_web_mac) =
            plan_open_url_argv("https://github.com", None, Some(sock), true).unwrap();
        assert!(!uses_web_mac);
        assert_eq!(argv_mac, vec!["open", "https://github.com"]);

        let (argv_lin, uses_web_lin) =
            plan_open_url_argv("http://localhost:3000", Some(bin), None, false).unwrap();
        assert!(!uses_web_lin);
        assert_eq!(argv_lin, vec!["xdg-open", "http://localhost:3000"]);

        // Unsafe or malformed schemes/hosts are rejected by the shared validator.
        assert!(plan_open_url_argv("javascript:alert(1)", Some(bin), Some(sock), true).is_err());
        assert!(plan_open_url_argv("file:///etc/passwd", Some(bin), Some(sock), true).is_err());
        assert!(plan_open_url_argv("https://", Some(bin), Some(sock), true).is_err());
        assert!(plan_open_url_argv("https://@", Some(bin), Some(sock), true).is_err());
        assert!(plan_open_url_argv("http://-x", Some(bin), Some(sock), true).is_err());
        assert!(plan_open_url_argv("https://a b.com", Some(bin), Some(sock), true).is_err());
        assert!(plan_open_url_argv("日本語://x", Some(bin), Some(sock), true).is_err());
        assert_eq!(
            plan_open_url_argv("HTTP://Example.COM/Path", None, None, false)
                .unwrap()
                .0,
            vec!["xdg-open", "http://Example.COM/Path"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_native_and_isolated_resolve_bare_exec_from_home_local_bin() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("glyph-launcher-spawn-res-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let empty_path = root.join("empty-path");
        let home = root.join("home");
        let local_bin = home.join(".local/bin");
        let log_dir = root.join("logs");
        let profile_root = root.join("profiles");
        fs::create_dir_all(&empty_path).unwrap();
        fs::create_dir_all(&local_bin).unwrap();
        fs::create_dir_all(&log_dir).unwrap();
        fs::create_dir_all(&profile_root).unwrap();

        let prog_name = format!("glyph-probe-bin-{}", std::process::id());
        let bin_path = local_bin.join(&prog_name);
        fs::write(
            &bin_path,
            b"#!/bin/sh\nprintf 'RAN=%s|%s' \"$1\" \"${PROBE_ENV-UNSET}\"\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&bin_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin_path, perms).unwrap();

        // Relative PATH entries must be ignored (no cwd hijacking).
        assert_eq!(
            resolve_bare_executable_with_env(
                &prog_name,
                Some(OsStr::new(".local/bin")),
                None,
                false,
            ),
            None
        );

        let mut reg = TrackedProcessRegistry::default();
        reg.set_exec_search_override_for_test(
            Some(empty_path.as_os_str().to_os_string()),
            Some(home.as_os_str().to_os_string()),
        );

        // 1. spawn_native_app resolves bare executable from $HOME/.local/bin even when PATH is empty.
        let info_native = reg
            .spawn_native_app(
                &[prog_name.clone(), "native".to_owned()],
                Some(&log_dir),
                None,
            )
            .expect("spawn_native_app should resolve from ~/.local/bin");
        let _ = reg.wait_all_for_test();
        assert_eq!(
            fs::read_to_string(info_native.log_path.unwrap()).unwrap(),
            "RAN=native|UNSET"
        );

        // 2. spawn_isolated_wayland_app resolves bare executable from $HOME/.local/bin.
        let info_iso = reg
            .spawn_isolated_wayland_app(
                &[prog_name.clone(), "wayland".to_owned()],
                "wayland-test-0",
                None,
                &profile_root,
                Some(&log_dir),
                None,
            )
            .expect("spawn_isolated_wayland_app should resolve from ~/.local/bin");
        let _ = reg.wait_all_for_test();
        assert_eq!(
            fs::read_to_string(info_iso.log_path.unwrap()).unwrap(),
            "RAN=wayland|UNSET"
        );

        // 3. `env`-wrapped argv also resolves the wrapped bare program from $HOME/.local/bin.
        let info_env = reg
            .spawn_native_app(
                &[
                    "/usr/bin/env".to_owned(),
                    "PROBE_ENV=OK".to_owned(),
                    prog_name,
                    "wrapped".to_owned(),
                ],
                Some(&log_dir),
                None,
            )
            .expect("env-wrapped spawn should resolve wrapped bare program");
        let _ = reg.wait_all_for_test();
        assert_eq!(
            fs::read_to_string(info_env.log_path.unwrap()).unwrap(),
            "RAN=wrapped|OK"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
