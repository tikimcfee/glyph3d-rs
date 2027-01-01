//! Terminal spawning helpers: nested-Wayland and Stage environment maps, remote destination
//! parsing (`<host>[/<ns>[/<terminal_id>]]` through the bus's `stream.sock`), state-aware boot
//! adoption planning, and [`TerminalSpawner`].

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use term_session::{build_remote_shell_spawn, validate_shell_name, SpawnOptions, MAX_SEGMENT_LEN};

use super::sizing::{DEFAULT_COLS, DEFAULT_ROWS};

/// Environment overrides for Stage terminals attached to a nested Wayland compositor:
/// routes GUI toolkits into `wayland_display` (and optional `runtime_dir`) while explicitly
/// unsetting outer-session variables (`DISPLAY`, `WAYLAND_SOCKET`, `XDG_ACTIVATION_TOKEN`,
/// `DESKTOP_STARTUP_ID`) so apps launched from Stage never escape to an outer X11 or Wayland
/// session.
#[must_use]
pub fn nested_wayland_terminal_env(
    wayland_display: &str,
    runtime_dir: Option<&std::path::Path>,
) -> BTreeMap<String, Option<String>> {
    let mut env: BTreeMap<String, Option<String>> = [
        ("WAYLAND_DISPLAY", Some(wayland_display.to_owned())),
        ("XDG_SESSION_TYPE", Some("wayland".to_owned())),
        ("QT_QPA_PLATFORM", Some("wayland".to_owned())),
        ("GDK_BACKEND", Some("wayland".to_owned())),
        ("MOZ_ENABLE_WAYLAND", Some("1".to_owned())),
        ("SDL_VIDEODRIVER", Some("wayland".to_owned())),
        ("WINIT_UNIX_BACKEND", Some("wayland".to_owned())),
        ("ELECTRON_OZONE_PLATFORM_HINT", Some("wayland".to_owned())),
        ("NIXOS_OZONE_WL", Some("1".to_owned())),
        ("DISPLAY", None),
        ("WAYLAND_SOCKET", None),
        ("XDG_ACTIVATION_TOKEN", None),
        ("DESKTOP_STARTUP_ID", None),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    if let Some(dir) = runtime_dir {
        env.insert(
            "XDG_RUNTIME_DIR".to_owned(),
            Some(dir.to_string_lossy().into_owned()),
        );
    }
    env
}

/// Environment overrides for Stage-spawned local terminals: combines the nested Wayland toolkit
/// environment (when `wayland_display` is active) with `GLYPH_STAGE_SOCKET` (`ControlPort`) and
/// `GLYPH_STAGE_SURFACE_SOCKET` (`SurfacePort`) set to their active socket paths (or explicitly
/// unset when `None`).
#[must_use]
pub fn stage_terminal_env(
    wayland_display: Option<&str>,
    runtime_dir: Option<&std::path::Path>,
    control_socket: Option<&std::path::Path>,
    surface_socket: Option<&std::path::Path>,
) -> BTreeMap<String, Option<String>> {
    let mut env = match wayland_display {
        Some(display) => nested_wayland_terminal_env(display, runtime_dir),
        None => BTreeMap::new(),
    };
    env.insert(
        "GLYPH_STAGE_SOCKET".to_owned(),
        control_socket.map(|p| p.to_string_lossy().into_owned()),
    );
    env.insert(
        "GLYPH_STAGE_SURFACE_SOCKET".to_owned(),
        surface_socket.map(|p| p.to_string_lossy().into_owned()),
    );
    env
}

/// Namespace a bare `<host>` remote destination opens: every host's standard shell namespace.
pub const DEFAULT_REMOTE_NAMESPACE: &str = "default";

/// A remote terminal destination: `<host>` (namespace [`DEFAULT_REMOTE_NAMESPACE`]),
/// `<host>/<ns>`, or `<host>/<ns>/<terminal_id>` (attach to that existing terminal).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTtyTarget {
    pub host: String,
    pub ns: String,
    pub term_id: Option<String>,
}

impl RemoteTtyTarget {
    /// `host/ns` or `host/ns/terminal_id`.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.term_id {
            Some(id) => format!("{}/{}/{id}", self.host, self.ns),
            None => format!("{}/{}", self.host, self.ns),
        }
    }
}

/// One path segment of a remote destination: termd's name rule (1 to 64 bytes of
/// `[A-Za-z0-9._-]`), and never `.`, `..` or a leading `-`.
fn validate_remote_segment(what: &str, seg: &str) -> Result<(), String> {
    validate_shell_name(what, seg, MAX_SEGMENT_LEN).map_err(|e| format!("remote tty: {e}"))
}

/// Parse `<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>`.
pub fn parse_remote_tty_target(dest: &str) -> Result<RemoteTtyTarget, String> {
    let dest = dest.trim();
    let parts: Vec<&str> = dest.split('/').collect();
    let (host, ns, term_id) = match parts.as_slice() {
        [host] => (*host, DEFAULT_REMOTE_NAMESPACE, None),
        [host, ns] => (*host, *ns, None),
        [host, ns, id] => (*host, *ns, Some(*id)),
        _ => {
            return Err(format!(
                "remote tty: {dest:?} is not <host>, <host>/<ns> or <host>/<ns>/<terminal_id>"
            ))
        }
    };
    validate_remote_segment("host", host)?;
    validate_remote_segment("namespace", ns)?;
    if let Some(id) = term_id {
        validate_remote_segment("terminal id", id)?;
    }
    Ok(RemoteTtyTarget {
        host: host.to_owned(),
        ns: ns.to_owned(),
        term_id: term_id.map(str::to_owned),
    })
}

/// The local bus's `stream.sock`, in order: `GLYPH_BUS_STREAM_SOCK`, `fallback` (the fleet's,
/// [`fleet_client::Fleet::stream_socket`]), then, with no fleet, beside `control.sock`
/// (`GLYPH_BUS_CONTROL_SOCKET`, else [`fleet_client::control_socket_for`] the installed `agent`).
#[must_use]
pub fn resolve_bus_stream_socket(fallback: Option<PathBuf>) -> Option<PathBuf> {
    let env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = env_path("GLYPH_BUS_STREAM_SOCK") {
        return Some(p);
    }
    if fallback.is_some() {
        return fallback;
    }
    env_path("GLYPH_BUS_CONTROL_SOCKET")
        .or_else(|| fleet_client::control_socket_for(&fleet_client::find_agent_binary()))
        .map(|control| control.with_file_name("stream.sock"))
}

/// Pure decision produced by [`select_boot_terminals`] for state-aware boot adoption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootAdoptPlan {
    /// Sorted live `termd_id`s to attach and open on Stage.
    pub adopt_ids: Vec<String>,
    /// Number of live terminals left detached in `g3d-termd` (shown in the dock `HIDDEN` list).
    pub hidden_count: usize,
    /// Whether Stage should spawn one fresh initial shell.
    pub spawn_initial: bool,
}

/// Decide which live `g3d-termd` terminals to open on boot given `listed_ids` and an optional set
/// of `saved_termd_ids` from the persisted state file for this namespace.
///
/// - When `saved_termd_ids` is `None` (no valid state file for this namespace): preserve first-run
///   behavior — adopt every live terminal in sorted order, or spawn one fresh shell if none exist.
/// - When `saved_termd_ids` is `Some(saved)`: adopt ONLY live terminals present in `saved`
///   (sorted), leaving unmatched live terminals detached so they appear in `HIDDEN` instead of
///   resurrecting onto Workspace 1:
///   - If any saved terminal is alive: adopt those and do not spawn.
///   - If none are alive and `!saved.is_empty()` (every previously open terminal exited): spawn
///     one fresh shell.
///   - If `saved.is_empty()` and `listed_ids.is_empty()` (empty namespace): spawn one fresh shell.
///   - If `saved.is_empty()` and `!listed_ids.is_empty()` (user hid all terminals before exiting):
///     open cleanly with zero terminal windows rather than resurrecting hidden PTYs or spawning a
///     spurious shell.
#[must_use]
pub fn select_boot_terminals(
    listed_ids: &[String],
    saved_termd_ids: Option<&HashSet<String>>,
) -> BootAdoptPlan {
    let mut sorted_ids: Vec<String> = listed_ids.to_vec();
    sorted_ids.sort();
    sorted_ids.dedup();

    match saved_termd_ids {
        None => {
            if sorted_ids.is_empty() {
                BootAdoptPlan {
                    adopt_ids: Vec::new(),
                    hidden_count: 0,
                    spawn_initial: true,
                }
            } else {
                BootAdoptPlan {
                    adopt_ids: sorted_ids,
                    hidden_count: 0,
                    spawn_initial: false,
                }
            }
        }
        Some(saved) => {
            let adopt_ids: Vec<String> = sorted_ids
                .iter()
                .filter(|id| saved.contains(*id))
                .cloned()
                .collect();
            let hidden_count = sorted_ids.len().saturating_sub(adopt_ids.len());
            let spawn_initial =
                adopt_ids.is_empty() && (!saved.is_empty() || sorted_ids.is_empty());
            BootAdoptPlan {
                adopt_ids,
                hidden_count,
                spawn_initial,
            }
        }
    }
}

/// Ids and spawn options for the terminals this Stage creates.
#[derive(Debug, Default)]
pub struct TerminalSpawner {
    next_idx: u64,
    /// Environment for local terminals: `Some(v)` sets a variable, `None` unsets it.
    env: BTreeMap<String, Option<String>>,
}

impl TerminalSpawner {
    /// Variables every local terminal spawned from now on gets (`None` unsets one), e.g. the
    /// nested compositor's `WAYLAND_DISPLAY`, so GUI apps started there open in Stage.
    pub fn set_env(&mut self, env: BTreeMap<String, Option<String>>) {
        self.env = env;
    }

    /// A fresh terminal id, unique to this Stage process.
    pub fn next_id(&mut self) -> String {
        self.next_idx += 1;
        format!("stage-{}-{}", std::process::id(), self.next_idx)
    }

    fn normalize_local_cwd(cwd: Option<String>) -> Option<String> {
        cwd.and_then(|dir| {
            let trimmed = dir.trim();
            if trimmed.is_empty() {
                return None;
            }
            let expanded = crate::palette::expand_tilde_path(trimmed);
            expanded
                .is_absolute()
                .then(|| expanded.to_string_lossy().into_owned())
        })
    }

    /// Options for a local terminal: `command` (or the login shell) in `cwd`, with the env.
    /// Leading `~` / `~/...` is expanded locally so `g3d-termd` always receives an absolute path
    /// (or `None` for the daemon's default `$HOME`).
    #[must_use]
    pub fn local(
        &self,
        id: String,
        command: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> SpawnOptions {
        let mut opts = Self::remote(id, command);
        opts.cwd = Self::normalize_local_cwd(cwd);
        if !self.env.is_empty() {
            opts.env = Some(self.env.clone());
        }
        opts
    }

    /// Options for a local terminal in a *foreign* (non-home) namespace: passes `command` and
    /// `cwd`, but omits this Stage's `WAYLAND_DISPLAY`, `GLYPH_STAGE_SOCKET`, and
    /// `GLYPH_STAGE_SURFACE_SOCKET` so another Stage adopting that namespace never receives
    /// terminals pointing back at this Stage's sockets.
    #[must_use]
    pub fn foreign_local(
        &self,
        id: String,
        command: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> SpawnOptions {
        let mut opts = Self::remote(id, command);
        opts.cwd = Self::normalize_local_cwd(cwd);
        opts
    }

    /// Options for a terminal on another host: the local env (this display) means nothing there.
    #[must_use]
    pub fn remote(id: String, command: Option<Vec<String>>) -> SpawnOptions {
        Self::remote_with_cwd(id, command, None)
    }

    /// Options for a terminal on another host with an optional absolute working directory (`/...`
    /// on that host). `None`, empty strings, and `"~"` omit `cwd` (`None`) so the remote
    /// `g3d-termd` opens in that host's `$HOME` instead of rejecting a literal tilde.
    #[must_use]
    pub fn remote_with_cwd(
        id: String,
        command: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> SpawnOptions {
        build_remote_shell_spawn(id, command, cwd.as_deref(), DEFAULT_COLS, DEFAULT_ROWS)
    }
}
