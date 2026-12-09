//! Where the wall finds rmuxai ([`WallAgentsOptions`]), and the termd metadata the wall hands in
//! per live terminal ([`LiveTerminalMeta`]).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::hosts::HostFilter;

/// Options controlling where [`WallAgents`](super::WallAgents) reaches the bus and which hosts it
/// shows.
#[derive(Clone, Debug)]
pub struct WallAgentsOptions {
    /// rmuxai's `agent` binary. The wall runs nothing through it; attach terminals run it, and
    /// its data directory locates the bus ([`control_socket_for`]).
    pub agent_program: PathBuf,
    /// The local bus's `control.sock` ([`control_socket_for`] gives the usual one). `None` (the
    /// default, so tests never reach a real bus) runs without a bus: no fleet, no focus.
    pub control_socket: Option<PathBuf>,
    /// Which hosts to include in the projected fleet snapshot and message stream
    /// (from `launch_config.toml`'s `agent_hosts`; defaults to [`HostFilter::All`]).
    pub host_filter: HostFilter,
}

impl Default for WallAgentsOptions {
    fn default() -> Self {
        Self {
            agent_program: find_agent_binary(),
            control_socket: None,
            host_filter: HostFilter::All,
        }
    }
}

/// The usual `control.sock` for `agent_program`: `<agent dir>/.rmuxai/bus/control.sock` beside
/// an absolute program, else `~/.local/bin/.rmuxai/bus/control.sock`.
pub fn control_socket_for(agent_program: &Path) -> Option<PathBuf> {
    crate::control::default_control_socket_path(Some(agent_program).filter(|p| p.is_absolute()))
}

/// The `agent` binary named by the launch config (`~` expanded), or the one found on `PATH`, then
/// `~/.local/bin/agent`, then bare `agent`.
pub fn agent_binary(configured: Option<&Path>) -> PathBuf {
    match configured {
        Some(p) => expand_home(p, home_dir().as_deref()),
        None => find_agent_binary(),
    }
}

/// `agent` on `PATH`, else `~/.local/bin/agent` if it exists, else bare `agent`.
pub fn find_agent_binary() -> PathBuf {
    resolve_agent_binary(std::env::var_os("PATH").as_deref(), home_dir().as_deref())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn expand_home(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.to_path_buf();
    };
    let s = path.to_string_lossy();
    if s == "~" {
        return home.to_path_buf();
    }
    match s.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => path.to_path_buf(),
    }
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn resolve_agent_binary(path_var: Option<&OsStr>, home: Option<&Path>) -> PathBuf {
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("agent");
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    if let Some(home) = home {
        let local_bin = home.join(".local/bin/agent");
        if is_executable_file(&local_bin) {
            return local_bin;
        }
    }
    PathBuf::from("agent")
}

/// Live per-terminal metadata sampled from [`term_session::Sessions`] on the window thread.
///
/// Enriches `wall.termd()` (and stands in for it until `DaemonEvent::Status` is surfaced in
/// `term_session::News`), providing `OSC 7` `pwd` for directory-based session pairing plus
/// primary-screen `(scrollback_rows, view, cursor_row)` for write-time jump anchors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveTerminalMeta {
    pub scrollback_rows: u64,
    pub view: u64,
    pub cursor_row: u32,
    pub alt_screen: bool,
    pub pwd: String,
    pub title: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_binary_prefers_path_then_local_bin_then_bare_name() {
        let dir = PathBuf::from(format!("/tmp/wao-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let on_path = dir.join("bin");
        let home = dir.join("home");
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let exe = |p: &Path| {
            std::fs::write(p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        };
        assert_eq!(
            resolve_agent_binary(Some(on_path.as_os_str()), Some(&home)),
            PathBuf::from("agent")
        );
        exe(&home.join(".local/bin/agent"));
        assert_eq!(
            resolve_agent_binary(Some(on_path.as_os_str()), Some(&home)),
            home.join(".local/bin/agent")
        );
        exe(&on_path.join("agent"));
        assert_eq!(
            resolve_agent_binary(Some(on_path.as_os_str()), Some(&home)),
            on_path.join("agent")
        );
        assert_eq!(
            expand_home(Path::new("~/bin/agent"), Some(&home)),
            home.join("bin/agent")
        );
        assert_eq!(
            control_socket_for(&on_path.join("agent")),
            Some(on_path.join(".rmuxai/bus/control.sock"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
