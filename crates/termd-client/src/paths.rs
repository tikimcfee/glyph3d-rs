//! Socket path resolution, directory ownership checks, peer credential verification, and
//! locating the `g3d-termd` binary (termd protocol 1.5, "Transport").
//!
//! Delegates Unix UID, peer-credential, and private socket-directory checks to `local-sock`.

use std::io;
use std::path::{Path, PathBuf};

/// Maximum socket path length accepted by `g3d-termd` across macOS (`sun_path` 104 B) and Linux.
pub const MAX_SOCKET_PATH_BYTES: usize = 100;

/// Which `g3d-termd` daemon to connect to or start.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    /// Named namespace resolved via `$G3D_TERMD_DIR`, `/run/user/<uid>/g3d`, or `/tmp/g3d-<uid>`.
    Namespace(String),
    /// Named namespace inside an explicit `G3D_TERMD_DIR` directory (used by hermetic tests so
    /// parallel test threads never mutate the process-wide environment).
    NamespaceIn { dir: PathBuf, ns: String },
    /// Explicit Unix socket path (`g3d-termd --socket <path>`).
    Socket(PathBuf),
    /// Remote `(host, ns)` reached through `rmuxai`'s generic byte stream (`<bus_dir>/stream.sock`)
    /// via the 1-line JSON `{"op":"dial","host":H,"service":"termd/<ns>"}\n` handshake.
    BusStream {
        socket_path: PathBuf,
        host: String,
        ns: String,
    },
}

impl Target {
    /// Targets namespace `ns` using the standard socket directory rule.
    pub fn namespace(ns: impl Into<String>) -> Self {
        Target::Namespace(ns.into())
    }

    /// Targets namespace `ns` inside an explicit `G3D_TERMD_DIR` directory `dir`.
    pub fn namespace_in(dir: impl Into<PathBuf>, ns: impl Into<String>) -> Self {
        Target::NamespaceIn {
            dir: dir.into(),
            ns: ns.into(),
        }
    }

    /// Targets an explicit Unix stream socket path.
    pub fn socket(path: impl Into<PathBuf>) -> Self {
        Target::Socket(path.into())
    }

    /// Targets remote `g3d-termd` namespace `(host, ns)` through `rmuxai`'s `stream.sock`.
    /// Host names are case-insensitive: the host is kept lowercased, so one host is one key.
    pub fn bus_stream(
        socket_path: impl Into<PathBuf>,
        host: impl Into<String>,
        ns: impl Into<String>,
    ) -> Self {
        Target::BusStream {
            socket_path: socket_path.into(),
            host: host.into().to_ascii_lowercase(),
            ns: ns.into(),
        }
    }

    /// Returns `Some((socket_path, host, ns))` when this target dials through `stream.sock`.
    pub fn bus_stream_target(&self) -> Option<(&Path, &str, &str)> {
        match self {
            Target::BusStream {
                socket_path,
                host,
                ns,
            } => Some((socket_path.as_path(), host.as_str(), ns.as_str())),
            _ => None,
        }
    }

    /// Validates namespace/host syntax and resolves the Unix socket path, rejecting paths past
    /// [`MAX_SOCKET_PATH_BYTES`].
    pub fn resolve_socket(&self) -> Result<PathBuf, String> {
        let path = match self {
            Target::Namespace(ns) => {
                validate_name("namespace", ns)?;
                socket_path(ns)
            }
            Target::NamespaceIn { dir, ns } => {
                validate_name("namespace", ns)?;
                dir.join(format!("termd-{ns}.sock"))
            }
            Target::Socket(path) => {
                if path.as_os_str().is_empty() {
                    return Err("termd socket path must not be empty".into());
                }
                path.clone()
            }
            Target::BusStream {
                socket_path,
                host,
                ns,
            } => {
                validate_name("host", host)?;
                validate_name("namespace", ns)?;
                if socket_path.as_os_str().is_empty() {
                    return Err("bus stream socket path must not be empty".into());
                }
                socket_path.clone()
            }
        };
        let byte_len = path.as_os_str().len();
        if byte_len > MAX_SOCKET_PATH_BYTES {
            return Err(format!(
                "termd socket path {} is {byte_len} bytes, exceeding the {MAX_SOCKET_PATH_BYTES}-byte Unix socket limit",
                path.display()
            ));
        }
        Ok(path)
    }

    /// Resolves where `g3d-termd` writes its log for this target.
    pub fn log_path(&self) -> PathBuf {
        match self {
            Target::Namespace(ns) => log_path(ns),
            Target::NamespaceIn { dir, ns } => dir.join(format!("termd-{ns}.log")),
            Target::Socket(path)
            | Target::BusStream {
                socket_path: path, ..
            } => PathBuf::from(format!("{}.log", path.display())),
        }
    }

    pub(crate) fn daemon_args(&self) -> Vec<String> {
        match self {
            Target::Namespace(ns) | Target::NamespaceIn { ns, .. } => {
                vec!["--ns".into(), ns.clone(), "--daemon".into()]
            }
            Target::Socket(path) => {
                vec![
                    "--socket".into(),
                    path.display().to_string(),
                    "--daemon".into(),
                ]
            }
            Target::BusStream { .. } => Vec::new(),
        }
    }

    pub(crate) fn explicit_termd_dir(&self) -> Option<&Path> {
        match self {
            Target::Namespace(_) | Target::BusStream { .. } => None,
            Target::NamespaceIn { dir, .. } => Some(dir.as_path()),
            Target::Socket(path) => path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty()),
        }
    }
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

/// Validates a namespace or terminal identifier: 1 to 64 ASCII bytes of `[A-Za-z0-9._-]`.
pub fn validate_name(what: &str, name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{what} {name:?} must be 1 to 64 bytes of [A-Za-z0-9._-]"
        ))
    }
}

/// Current real user ID from the OS.
#[cfg(unix)]
pub fn current_uid() -> u32 {
    local_sock::current_uid()
}

#[cfg(unix)]
fn is_owned_private_dir(dir: &Path, uid: u32) -> bool {
    local_sock::check_socket_dir(dir, uid).is_ok()
}

/// Returns `/run/user/<uid>` when it exists and is a real `0700` directory owned by `<uid>`.
#[cfg(unix)]
pub fn user_runtime_dir() -> Option<PathBuf> {
    let uid = current_uid();
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    is_owned_private_dir(&dir, uid).then_some(dir)
}

/// Socket directory rule without `$G3D_TERMD_DIR`: `<runtime>/g3d`, else `/tmp/g3d-<uid>`.
pub fn socket_dir_for(runtime: Option<PathBuf>, uid: u32) -> PathBuf {
    runtime
        .map(|dir| dir.join("g3d"))
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/g3d-{uid}")))
}

/// Whether `dir` is the directory `g3d-termd` uses when `$G3D_TERMD_DIR` is not set, however it
/// is spelled: where the daemons people use live. For a tool that may only touch a scratch
/// daemon of its own.
#[cfg(unix)]
pub fn is_default_socket_dir(dir: &Path) -> bool {
    same_dir(dir, &socket_dir_for(user_runtime_dir(), current_uid()))
}

/// Whether two paths name one directory (through `.`, `..`, a trailing slash or a symlink). A
/// path that does not exist is compared as written.
fn same_dir(a: &Path, b: &Path) -> bool {
    let resolved = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    resolved(a) == resolved(b)
}

/// Resolves the active `g3d-termd` socket directory (`$G3D_TERMD_DIR`, else [`socket_dir_for`]).
#[cfg(unix)]
pub fn socket_dir() -> PathBuf {
    non_empty_env_path("G3D_TERMD_DIR")
        .unwrap_or_else(|| socket_dir_for(user_runtime_dir(), current_uid()))
}

/// Socket path for namespace `ns`.
#[cfg(unix)]
pub fn socket_path(ns: &str) -> PathBuf {
    socket_dir().join(format!("termd-{ns}.sock"))
}

/// Log file path for namespace `ns`.
#[cfg(unix)]
pub fn log_path(ns: &str) -> PathBuf {
    let dir = non_empty_env_path("G3D_TERMD_DIR")
        .or_else(|| non_empty_env_path("XDG_STATE_HOME").map(|state| state.join("g3d")))
        .or_else(|| non_empty_env_path("HOME").map(|home| home.join(".local/state/g3d")))
        .unwrap_or_else(socket_dir);
    dir.join(format!("termd-{ns}.log"))
}

/// Verifies that `socket_path`'s parent directory is a real (non-symlink) directory owned by
/// `uid` with no group or other permissions (`mode & 0o077 == 0`).
#[cfg(unix)]
pub fn check_socket_parent(socket_path: &Path, uid: u32) -> io::Result<()> {
    local_sock::check_socket_parent(socket_path, uid)
}

/// Scans `dir` (or the default [`socket_dir`] when `None`) for local `g3d-termd` namespace
/// sockets (`termd-<ns>.sock`), verifying private-directory ownership and permissions before
/// reading entries.
///
/// Rejects symlinks, non-socket files, `.` / `..`, and invalid namespace names. Returns a
/// deterministically sorted, deduplicated list of namespace names, or an `io::Error` if the
/// directory does not exist or fails private-directory verification.
#[cfg(unix)]
pub fn try_scan_local_namespaces(dir: Option<&Path>) -> io::Result<Vec<String>> {
    use std::os::unix::fs::FileTypeExt as _;

    let resolved = match dir {
        Some(path) => path.to_path_buf(),
        None => socket_dir(),
    };
    local_sock::check_socket_dir(&resolved, current_uid())?;
    local_sock::verify_existing_private_dir(&resolved, "termd socket dir")
        .map_err(|msg| io::Error::new(io::ErrorKind::PermissionDenied, msg))?;

    let mut namespaces = Vec::new();
    for entry in std::fs::read_dir(&resolved)? {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(ns) = name
            .strip_prefix("termd-")
            .and_then(|rest| rest.strip_suffix(".sock"))
        else {
            continue;
        };
        if ns == "." || ns == ".." || validate_name("namespace", ns).is_err() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() || !ft.is_socket() {
            continue;
        }
        namespaces.push(ns.to_owned());
    }
    namespaces.sort();
    namespaces.dedup();
    Ok(namespaces)
}

/// Scans `dir` (or the default [`socket_dir`] when `None`) for local `g3d-termd` namespace
/// sockets (`termd-<ns>.sock`), returning a sorted list of valid namespace names.
///
/// Fails closed (returns an empty `Vec`) when the directory does not exist, is a symlink, or
/// fails private-directory ownership/mode verification (`0700`, owned by the current user).
#[cfg(unix)]
#[must_use]
pub fn scan_local_namespaces(dir: Option<&Path>) -> Vec<String> {
    try_scan_local_namespaces(dir).unwrap_or_default()
}

/// Queries the effective UID of the peer at the other end of a connected `UnixStream`.
#[cfg(unix)]
pub fn peer_uid(sock: &std::os::unix::net::UnixStream) -> io::Result<u32> {
    local_sock::peer_uid(sock)
}

/// Ensures the connected peer belongs to `expected_uid`.
#[cfg(unix)]
pub fn verify_peer_uid(sock: &std::os::unix::net::UnixStream, expected_uid: u32) -> io::Result<()> {
    local_sock::verify_peer_uid(sock, expected_uid)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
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

/// Locates `g3d-termd` even when launched from Finder or a desktop launcher with a minimal `PATH`:
/// 1. `$G3D_TERMD_BIN` when set (refused immediately if missing or non-executable)
/// 2. Beside the current executable (`Contents/MacOS/g3d-termd` or `target/release/g3d-termd`)
/// 3. `$PATH`
/// 4. `~/.local/bin/g3d-termd` and `~/.cargo/bin/g3d-termd`
/// 5. Standard Unix/macOS binary prefixes omitted from Finder's `PATH` (`/opt/homebrew/bin`,
///    `/usr/local/bin`, `/usr/bin`)
pub fn find_termd() -> Result<PathBuf, String> {
    #[cfg(target_os = "macos")]
    const SYSTEM_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];
    #[cfg(not(target_os = "macos"))]
    const SYSTEM_DIRS: &[&str] = &["/usr/local/bin", "/usr/bin"];

    let env_bin = non_empty_env_path("G3D_TERMD_BIN");
    let exe = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    let home = non_empty_env_path("HOME");
    let sys: Vec<&Path> = SYSTEM_DIRS.iter().map(Path::new).collect();
    find_termd_with(
        env_bin.as_deref(),
        exe.as_deref(),
        path_var.as_deref(),
        home.as_deref(),
        &sys,
    )
}

fn find_termd_with(
    env_bin: Option<&Path>,
    current_exe: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
    system_dirs: &[&Path],
) -> Result<PathBuf, String> {
    if let Some(explicit) = env_bin {
        if is_executable_file(explicit) {
            return Ok(explicit.to_path_buf());
        }
        return Err(format!(
            "G3D_TERMD_BIN={} is not an executable file",
            explicit.display()
        ));
    }

    let mut looked = Vec::new();
    if let Some(dir) = current_exe.and_then(Path::parent) {
        let candidate = dir.join("g3d-termd");
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        looked.push(candidate.display().to_string());
    }

    if let Some(path_var) = path_var.filter(|p| !p.is_empty()) {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("g3d-termd");
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
        looked.push("$PATH".into());
    }

    if let Some(home) = home {
        for rel in [".local/bin/g3d-termd", ".cargo/bin/g3d-termd"] {
            let candidate = home.join(rel);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
            looked.push(candidate.display().to_string());
        }
    }

    for sys_dir in system_dirs {
        let candidate = sys_dir.join("g3d-termd");
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        looked.push(candidate.display().to_string());
    }

    Err(format!(
        "no g3d-termd binary found (looked at {})",
        looked.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_socket_dir_is_known_however_it_is_spelled() {
        let default = socket_dir_for(user_runtime_dir(), current_uid());
        assert!(is_default_socket_dir(&default));
        assert!(is_default_socket_dir(&default.join(".")));
        assert!(!is_default_socket_dir(Path::new("/tmp/g3d-some-scratch")));

        let base = std::env::temp_dir().join(format!("g3d-samedir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real/inner")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let real = base.join("real");
        assert!(same_dir(&real, &base.join("real/")));
        assert!(same_dir(&real, &base.join("real/inner/..")));
        assert!(same_dir(&real, &base.join("link")));
        assert!(!same_dir(&real, &base.join("real/inner")));
        assert!(!same_dir(&real, &base.join("gone")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_bus_stream_target_names_its_host_in_one_case() {
        assert_eq!(
            Target::bus_stream("/b/stream.sock", "Peer", "agents"),
            Target::bus_stream("/b/stream.sock", "peer", "agents")
        );
    }

    #[test]
    fn socket_dir_follows_runtime_else_tmp_uid_rule() {
        assert_eq!(
            socket_dir_for(Some(PathBuf::from("/run/user/1000")), 1000),
            PathBuf::from("/run/user/1000/g3d")
        );
        assert_eq!(socket_dir_for(None, 501), PathBuf::from("/tmp/g3d-501"));
    }

    #[test]
    fn target_validates_namespace_and_socket_length() {
        assert!(validate_name("namespace", "rs-wall_1.0").is_ok());
        assert!(validate_name("namespace", "").is_err());
        assert!(validate_name("namespace", "bad/slash").is_err());
        assert!(validate_name("namespace", &"a".repeat(65)).is_err());

        assert!(Target::bus_stream("/tmp/b/stream.sock", "peer-a", "agents")
            .resolve_socket()
            .is_ok());
        assert!(
            Target::bus_stream("/tmp/b/stream.sock", "bad/host", "agents")
                .resolve_socket()
                .is_err()
        );
        assert!(Target::bus_stream("/tmp/b/stream.sock", "peer-a", "bad/ns")
            .resolve_socket()
            .is_err());

        let long_path = PathBuf::from(format!("/tmp/{}.sock", "x".repeat(100)));
        assert!(Target::socket(long_path).resolve_socket().is_err());
    }

    #[test]
    fn check_socket_parent_rejects_group_accessible_and_symlink_dirs() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let uid = current_uid();
        let root = PathBuf::from(format!("/tmp/g3d-pchk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .unwrap();

        let ok_dir = root.join("ok");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&ok_dir)
            .unwrap();
        assert!(check_socket_parent(&ok_dir.join("termd-x.sock"), uid).is_ok());
        assert!(check_socket_parent(&ok_dir.join("termd-x.sock"), uid.wrapping_add(1)).is_err());

        let sym_dir = root.join("sym");
        std::os::unix::fs::symlink(&ok_dir, &sym_dir).unwrap();
        assert_eq!(
            check_socket_parent(&sym_dir.join("termd-x.sock"), uid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        let open_dir = root.join("open");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&open_dir)
            .unwrap();
        std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            check_socket_parent(&open_dir.join("termd-x.sock"), uid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_termd_discovers_local_and_system_bins_under_minimal_finder_env() {
        use std::os::unix::fs::PermissionsExt;

        let root = PathBuf::from(format!("/tmp/g3d-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let app_exe = root.join("Glyph3D Wall.app/Contents/MacOS/glyph3d-native");
        let fake_usr_bin = root.join("usr/bin");
        let fake_home = root.join("home");
        let fake_brew = root.join("opt/homebrew/bin");
        std::fs::create_dir_all(app_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&fake_usr_bin).unwrap();
        std::fs::create_dir_all(fake_home.join(".local/bin")).unwrap();
        std::fs::create_dir_all(&fake_brew).unwrap();

        let write_bin = |path: &Path, mode: u32| {
            std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        // Non-executable file in ~/.local/bin must be skipped; fallback system dir wins.
        let local_termd = fake_home.join(".local/bin/g3d-termd");
        let brew_termd = fake_brew.join("g3d-termd");
        write_bin(&local_termd, 0o644);
        write_bin(&brew_termd, 0o755);

        let finder_path = std::ffi::OsString::from(fake_usr_bin.as_os_str());
        assert_eq!(
            find_termd_with(
                None,
                Some(&app_exe),
                Some(&finder_path),
                Some(&fake_home),
                &[fake_brew.as_path()],
            )
            .unwrap(),
            brew_termd
        );

        // Once ~/.local/bin/g3d-termd is executable, it wins with both Finder PATH and empty PATH.
        std::fs::set_permissions(&local_termd, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            find_termd_with(
                None,
                Some(&app_exe),
                Some(&finder_path),
                Some(&fake_home),
                &[fake_brew.as_path()],
            )
            .unwrap(),
            local_termd
        );
        assert_eq!(
            find_termd_with(None, Some(&app_exe), None, Some(&fake_home), &[]).unwrap(),
            local_termd
        );

        // A bundled Contents/MacOS/g3d-termd beside the executable outranks ~/.local/bin.
        let bundled_termd = app_exe.parent().unwrap().join("g3d-termd");
        write_bin(&bundled_termd, 0o755);
        assert_eq!(
            find_termd_with(
                None,
                Some(&app_exe),
                Some(&finder_path),
                Some(&fake_home),
                &[fake_brew.as_path()],
            )
            .unwrap(),
            bundled_termd
        );

        // Explicit G3D_TERMD_BIN wins when executable and refuses a missing path.
        let explicit = root.join("custom-termd");
        assert!(
            find_termd_with(Some(&explicit), Some(&app_exe), None, Some(&fake_home), &[]).is_err()
        );
        write_bin(&explicit, 0o755);
        assert_eq!(
            find_termd_with(Some(&explicit), Some(&app_exe), None, Some(&fake_home), &[]).unwrap(),
            explicit
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_local_namespaces_filters_invalid_entries_and_enforces_private_dir() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::os::unix::net::UnixListener;

        let root = PathBuf::from(format!("/tmp/g3d-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .unwrap();

        let dir = root.join("g3d");
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();

        // Valid sockets (unsorted creation order to verify deterministic sort).
        let _l1 = UnixListener::bind(dir.join("termd-rs-stage.sock")).unwrap();
        let _l2 = UnixListener::bind(dir.join("termd-agents.sock")).unwrap();
        let _l3 = UnixListener::bind(dir.join("termd-dev_1.0.sock")).unwrap();

        // Entries that MUST be skipped:
        // - regular file, subdirectory, symlink to a real socket
        std::fs::write(dir.join("termd-regular.sock"), b"not a socket").unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join("termd-subdir.sock"))
            .unwrap();
        std::os::unix::fs::symlink(
            dir.join("termd-agents.sock"),
            dir.join("termd-symlink.sock"),
        )
        .unwrap();
        // - wrong prefix/suffix, empty name, dot names, invalid characters, over-length name
        let _wrong_prefix = UnixListener::bind(dir.join("wall-rs-wall.sock")).unwrap();
        std::fs::write(dir.join("termd-agents.log"), b"log").unwrap();
        let _empty = UnixListener::bind(dir.join("termd-.sock")).unwrap();
        let _dot = UnixListener::bind(dir.join("termd-..sock")).unwrap();
        let _dotdot = UnixListener::bind(dir.join("termd-...sock")).unwrap();
        let _bad_space = UnixListener::bind(dir.join("termd-bad space.sock")).unwrap();

        assert_eq!(
            scan_local_namespaces(Some(&dir)),
            vec!["agents", "dev_1.0", "rs-stage"]
        );

        // Missing directory fails closed (empty Vec; try_scan returns NotFound).
        let missing = root.join("does-not-exist");
        assert!(scan_local_namespaces(Some(&missing)).is_empty());
        assert_eq!(
            try_scan_local_namespaces(Some(&missing))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        // Symlinked directory is refused.
        let sym_dir = root.join("sym-g3d");
        std::os::unix::fs::symlink(&dir, &sym_dir).unwrap();
        assert!(scan_local_namespaces(Some(&sym_dir)).is_empty());
        assert_eq!(
            try_scan_local_namespaces(Some(&sym_dir))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        // Group/world-accessible directory is refused.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(scan_local_namespaces(Some(&dir)).is_empty());
        assert_eq!(
            try_scan_local_namespaces(Some(&dir)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        // Restore mode before cleanup.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
