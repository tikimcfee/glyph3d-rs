//! Hardened directory verification/creation, atomic private file writes, bounded reads, and
//! stale-temp-file sweeping.
//!
//! Three policies live here, all normalizing relative paths against CWD, rejecting `..`
//! traversal components, validating every ancestor component (including canonicalizing any
//! user-owned ancestor symlink and validating every ancestor of its resolved target), and
//! refusing untrusted or world-writable parents:
//! - **Socket directories** (`check_socket_dir`, `check_socket_parent`, `ensure_socket_dir`,
//!   `ensure_socket_parent`): validates ancestors, then opens the leaf with
//!   `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` + `fstat` requiring `S_IFDIR`,
//!   `uid == expected_uid`, and `(mode & 0o077) == 0` (strict `0700`). Never silently `chmod`s
//!   an unsafe existing directory.
//! - **Private data directories** (`verify_existing_private_dir`, `ensure_private_dir`):
//!   validates ancestors and verifies the leaf descriptor with
//!   `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` + `fstat` requiring `uid == euid` and
//!   `(mode & 0o022) == 0` (for launcher cache and isolated profiles).
//! - **Trusted output parent directories** (`ensure_trusted_output_parent`): for atomic output
//!   files (`stagectl shot /tmp/out.png`, config/state saves where the leaf file itself is
//!   protected with `O_CREAT | O_EXCL | O_NOFOLLOW` `0600` + symlink rejection). Validates every
//!   ancestor identically, and accepts either an `euid`-owned real non-symlink leaf directory
//!   with `(mode & 0o002) == 0` (allowing `0775` user-private-group dirs) or a root-owned sticky
//!   directory (`/tmp`, including macOS root-owned symlink `/tmp -> private/tmp`).

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

#[cfg(unix)]
use crate::creds::current_euid;

#[cfg(unix)]
fn open_dir_nofollow(dir: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("directory path {} contains NUL byte", dir.display()),
        )
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `c_path` is a valid NUL-terminated C string and `open` with `O_RDONLY` reads no
    // variadic mode argument.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::NotFound {
            return Err(err);
        }
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("open directory {}: {err}", dir.display()),
        ));
    }
    // SAFETY: `fd >= 0` is a newly opened descriptor uniquely owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn fstat_fd(fd: &OwnedFd, path: &Path) -> io::Result<libc::stat> {
    let mut st: libc::stat =
        // SAFETY: `libc::stat` is a plain C POD struct where all-zero bytes are valid.
        unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open descriptor and `&mut st` points to writable `libc::stat` storage.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "fstat directory {}: {}",
                path.display(),
                io::Error::last_os_error()
            ),
        ));
    }
    Ok(st)
}

/// Resolves `dir` against `std::env::current_dir()` if relative, normalizes redundant `.`
/// components, and refuses empty paths or `..` (`Component::ParentDir`) components so
/// `symlink/..` escapes cannot bypass ancestor validation.
fn normalize_abs_no_parent_dir(dir: &Path, label: &str) -> io::Result<PathBuf> {
    if dir.as_os_str().is_empty() || dir.to_string_lossy().trim().is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("empty {label} path"),
        ));
    }
    let full = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    let mut out = PathBuf::new();
    for comp in full.components() {
        match comp {
            Component::ParentDir => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("{label} path {} may not contain '..'", dir.display()),
                ));
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("empty {label} path"),
        ));
    }
    Ok(out)
}

#[cfg(unix)]
fn resolve_socket_parent(socket_path: &Path) -> io::Result<PathBuf> {
    if socket_path.as_os_str().is_empty() || socket_path.to_string_lossy().trim().is_empty() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "empty socket path"));
    }
    if socket_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("socket path {} may not contain '..'", socket_path.display()),
        ));
    }
    let Some(parent) = socket_path.parent() else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "socket path {} has no parent directory",
                socket_path.display()
            ),
        ));
    };
    if parent.as_os_str().is_empty() {
        normalize_abs_no_parent_dir(Path::new("."), "socket parent")
    } else {
        normalize_abs_no_parent_dir(parent, "socket parent")
    }
}

#[cfg(unix)]
fn verify_canonical_target_ancestors(
    canon: &Path,
    expected_uid: u32,
    label: &str,
    strict_group_own: bool,
) -> Result<(), String> {
    let own_write_mask = if strict_group_own { 0o022 } else { 0o002 };
    let mut cur = PathBuf::new();
    for comp in canon.components() {
        cur.push(comp.as_os_str());
        if cur.as_os_str() == "/" {
            continue;
        }
        let meta = fs::symlink_metadata(&cur)
            .map_err(|e| format!("failed inspecting {label} target {}: {e}", cur.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "{label} canonical target component {} is not a real directory",
                cur.display()
            ));
        }
        let mode = meta.permissions().mode();
        let is_sticky_root = meta.uid() == 0 && (mode & 0o1000) != 0;
        let is_safe_root = meta.uid() == 0 && (mode & 0o022) == 0;
        let is_safe_owner =
            meta.uid() == expected_uid && ((mode & own_write_mask) == 0 || (mode & 0o1000) != 0);
        if !is_sticky_root && !is_safe_root && !is_safe_owner {
            return Err(format!(
                "{label} symlink target ancestor {} has untrusted owner/mode (uid {}, mode {:04o})",
                cur.display(),
                meta.uid(),
                mode & 0o7777
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn verify_ancestor_component(
    dir: &Path,
    expected_uid: u32,
    label: &str,
    strict_group_own: bool,
) -> Result<(), String> {
    let own_write_mask = if strict_group_own { 0o022 } else { 0o002 };
    let own_write_desc = if strict_group_own {
        "group/world-writable"
    } else {
        "world-writable"
    };
    let lmeta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed inspecting {label} {}: {e}", dir.display()))?;
    let (meta, followed_user_symlink) = if lmeta.file_type().is_symlink() {
        // For non-leaf ancestor components, allow OS root symlinks (e.g. macOS
        // `/tmp -> private/tmp`) and symlinks owned by `expected_uid` (e.g. dotfiles/NixOS
        // `~/.local -> /data/.local`), while rejecting any symlink owned by another user.
        if lmeta.uid() != 0 && lmeta.uid() != expected_uid {
            return Err(format!("{label} {} is a symlink", dir.display()));
        }
        let target = fs::metadata(dir)
            .map_err(|e| format!("failed inspecting {label} {}: {e}", dir.display()))?;
        (target, lmeta.uid() == expected_uid && lmeta.uid() != 0)
    } else {
        (lmeta, false)
    };
    if !meta.is_dir() {
        return Err(format!("{label} {} is not a real directory", dir.display()));
    }
    let mode = meta.permissions().mode();
    let is_sticky_root = meta.uid() == 0 && (mode & 0o1000) != 0;
    let is_root_system_ancestor = meta.uid() == 0 && (mode & 0o022) == 0;
    if followed_user_symlink {
        if meta.uid() != expected_uid {
            return Err(format!(
                "{label} {} symlink target is owned by uid {} (expected {expected_uid})",
                dir.display(),
                meta.uid()
            ));
        }
        if (mode & own_write_mask) != 0 {
            return Err(format!(
                "{label} {} symlink target is {own_write_desc} (mode {:04o})",
                dir.display(),
                mode & 0o7777
            ));
        }
        let canon = fs::canonicalize(dir)
            .map_err(|e| format!("failed canonicalizing {label} {}: {e}", dir.display()))?;
        verify_canonical_target_ancestors(&canon, expected_uid, label, strict_group_own)?;
    } else if meta.uid() == expected_uid {
        if (mode & own_write_mask) != 0 && (mode & 0o1000) == 0 {
            return Err(format!(
                "{label} {} is {own_write_desc} (mode {:04o})",
                dir.display(),
                mode & 0o7777
            ));
        }
    } else if !is_sticky_root && !is_root_system_ancestor {
        return Err(format!(
            "{label} {} has untrusted owner/mode (uid {}, mode {:04o})",
            dir.display(),
            meta.uid(),
            mode & 0o7777
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn check_socket_leaf_fd(clean: &Path, expected_uid: u32) -> io::Result<()> {
    let fd = open_dir_nofollow(clean)?;
    let st = fstat_fd(&fd, clean)?;
    let raw_mode = st.st_mode;
    if (raw_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "socket directory {} is not a real directory (mode {raw_mode:#o})",
                clean.display()
            ),
        ));
    }
    if st.st_uid != expected_uid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "socket directory {} is owned by uid {}, expected uid {expected_uid}",
                clean.display(),
                st.st_uid
            ),
        ));
    }
    let perm = raw_mode & 0o777;
    if (perm & 0o077) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "socket directory {} has unsafe mode {perm:04o} (group/other bits must be 0)",
                clean.display()
            ),
        ));
    }
    Ok(())
}

/// Verifies every ancestor component of `dir`, opens `dir` with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, and verifies via `fstat` that it is a real
/// directory owned by `expected_uid` with zero group/other permissions (`mode & 0o077 == 0`).
///
/// Missing directories return [`ErrorKind::NotFound`]; symlinks, non-directories, foreign owners,
/// or permissive modes return [`ErrorKind::PermissionDenied`].
#[cfg(unix)]
pub fn check_socket_dir(dir: &Path, expected_uid: u32) -> io::Result<()> {
    let clean = normalize_abs_no_parent_dir(dir, "socket directory")?;
    // First check leaf existence/fd so a missing leaf still returns `ErrorKind::NotFound`.
    check_socket_leaf_fd(&clean, expected_uid)?;

    let components: Vec<_> = clean.components().collect();
    let mut cur = PathBuf::new();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = idx + 1 == components.len();
        if is_leaf || cur.as_os_str() == "/" {
            continue;
        }
        verify_ancestor_component(&cur, expected_uid, "socket parent ancestor", true)
            .map_err(|msg| io::Error::new(ErrorKind::PermissionDenied, msg))?;
    }
    // Re-check leaf via fd after ancestor walk.
    check_socket_leaf_fd(&clean, expected_uid)
}

/// Verifies `socket_path`'s parent directory with [`check_socket_dir`].
///
/// Bare relative filenames (e.g. `"control.sock"`) validate the current working directory;
/// empty paths, `"/"`, and paths containing `..` fail with [`ErrorKind::InvalidInput`].
#[cfg(unix)]
pub fn check_socket_parent(socket_path: &Path, expected_uid: u32) -> io::Result<()> {
    let parent = resolve_socket_parent(socket_path)?;
    check_socket_dir(&parent, expected_uid)
}

/// Ensures `dir` exists as a private `0700` directory owned by `expected_uid`.
///
/// Missing components are created with mode `0o700` while validating ancestor components against
/// foreign symlinks/ownership. Existing directories are **never** silently `chmod`ded: if `dir`
/// already exists with group/other permission bits, a foreign owner, or as a symlink, this fails
/// with [`ErrorKind::PermissionDenied`].
#[cfg(unix)]
pub fn ensure_socket_dir(dir: &Path, expected_uid: u32) -> io::Result<()> {
    let clean = normalize_abs_no_parent_dir(dir, "socket directory")?;
    let components: Vec<_> = clean.components().collect();
    let mut cur = PathBuf::new();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = idx + 1 == components.len();
        if !is_leaf && cur.as_os_str() == "/" {
            continue;
        }
        if is_leaf && cur.as_os_str() == "/" {
            return check_socket_leaf_fd(&cur, expected_uid);
        }
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                if !is_leaf {
                    verify_ancestor_component(&cur, expected_uid, "socket parent ancestor", true)
                        .map_err(|msg| io::Error::new(ErrorKind::PermissionDenied, msg))?;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let mut builder = DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&cur) {
                    Ok(()) => {}
                    Err(ce) if ce.kind() == ErrorKind::AlreadyExists => {}
                    Err(ce) => return Err(ce),
                }
                if !is_leaf {
                    verify_ancestor_component(&cur, expected_uid, "socket parent ancestor", true)
                        .map_err(|msg| io::Error::new(ErrorKind::PermissionDenied, msg))?;
                }
            }
            Err(e) => return Err(e),
        }
    }
    check_socket_leaf_fd(&clean, expected_uid)
}

/// Ensures `socket_path`'s parent directory exists and satisfies [`check_socket_dir`].
///
/// Bare relative filenames validate the current working directory; empty paths, `"/"`, and paths
/// containing `..` fail with [`ErrorKind::InvalidInput`].
#[cfg(unix)]
pub fn ensure_socket_parent(socket_path: &Path, expected_uid: u32) -> io::Result<()> {
    let parent = resolve_socket_parent(socket_path)?;
    ensure_socket_dir(&parent, expected_uid)
}

fn verify_private_leaf(dir: &Path, label: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        let euid = current_euid();
        let fd = open_dir_nofollow(dir)
            .map_err(|e| format!("failed verifying {label} {}: {e}", dir.display()))?;
        let st = fstat_fd(&fd, dir)
            .map_err(|e| format!("failed verifying {label} {}: {e}", dir.display()))?;
        let raw_mode = st.st_mode;
        if (raw_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(format!("{label} {} is not a real directory", dir.display()));
        }
        if st.st_uid != euid {
            return Err(format!(
                "{label} {} is owned by uid {} (expected {euid})",
                dir.display(),
                st.st_uid
            ));
        }
        if (raw_mode & 0o022) != 0 {
            return Err(format!(
                "{label} {} is group/world-writable (mode {:04o})",
                dir.display(),
                raw_mode & 0o7777
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        verify_non_unix_dir(dir, label)
    }
}

fn verify_output_parent_leaf(dir: &Path, label: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        let euid = current_euid();
        let lmeta = fs::symlink_metadata(dir)
            .map_err(|e| format!("failed inspecting {label} {}: {e}", dir.display()))?;
        if lmeta.file_type().is_symlink() {
            // Allow OS root symlinks resolving to a root-owned sticky directory (e.g. macOS
            // `/tmp -> private/tmp`); refuse all other leaf symlinks.
            if lmeta.uid() != 0 {
                return Err(format!("{label} {} is a symlink", dir.display()));
            }
            let target = fs::metadata(dir)
                .map_err(|e| format!("failed inspecting {label} {}: {e}", dir.display()))?;
            let mode = target.permissions().mode();
            if !target.is_dir() || target.uid() != 0 || (mode & 0o1000) == 0 {
                return Err(format!(
                    "{label} {} symlink does not resolve to a root sticky directory",
                    dir.display()
                ));
            }
            return Ok(());
        }
        let fd = open_dir_nofollow(dir)
            .map_err(|e| format!("failed verifying {label} {}: {e}", dir.display()))?;
        let st = fstat_fd(&fd, dir)
            .map_err(|e| format!("failed verifying {label} {}: {e}", dir.display()))?;
        let raw_mode = st.st_mode;
        if (raw_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(format!("{label} {} is not a real directory", dir.display()));
        }
        let is_sticky_root = st.st_uid == 0 && (raw_mode & 0o1000) != 0;
        let is_owned_non_world_writable = st.st_uid == euid && (raw_mode & 0o002) == 0;
        if !is_sticky_root && !is_owned_non_world_writable {
            return Err(format!(
                "{label} {} has untrusted owner/mode (uid {}, mode {:04o})",
                dir.display(),
                st.st_uid,
                raw_mode & 0o7777
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        verify_non_unix_dir(dir, label)
    }
}

#[cfg(not(unix))]
fn verify_non_unix_dir(dir: &Path, label: &str) -> Result<(), String> {
    let lmeta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed inspecting {label} {}: {e}", dir.display()))?;
    if lmeta.file_type().is_symlink() {
        return Err(format!("{label} {} is a symlink", dir.display()));
    }
    if !lmeta.is_dir() {
        return Err(format!("{label} {} is not a real directory", dir.display()));
    }
    Ok(())
}

/// Walks every prefix component of `dir` downward (resolving relative paths against CWD and
/// rejecting `..`) to reject untrusted ancestor symlinks/owners, and verifies that the leaf `dir`
/// itself is a real (non-symlink) directory owned by `euid` and neither group- nor world-writable
/// (`mode & 0o022 == 0`).
pub fn verify_existing_private_dir(dir: &Path, label: &str) -> Result<(), String> {
    let clean = normalize_abs_no_parent_dir(dir, label).map_err(|e| e.to_string())?;
    let mut cur = PathBuf::new();
    let components: Vec<_> = clean.components().collect();
    #[cfg(unix)]
    let euid = current_euid();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = idx + 1 == components.len();
        if !is_leaf && cur.as_os_str() == "/" {
            continue;
        }
        if is_leaf {
            verify_private_leaf(&cur, label)?;
        } else {
            #[cfg(unix)]
            verify_ancestor_component(&cur, euid, label, false)?;
            #[cfg(not(unix))]
            verify_non_unix_dir(&cur, label)?;
        }
    }
    Ok(())
}

/// Ensures `dir` exists as a private directory (creating missing components with mode `0o700`)
/// and validates both ancestors and leaf via [`verify_existing_private_dir`].
pub fn ensure_private_dir(dir: &Path, label: &str) -> Result<(), String> {
    let clean = normalize_abs_no_parent_dir(dir, label).map_err(|e| e.to_string())?;
    let mut cur = PathBuf::new();
    let components: Vec<_> = clean.components().collect();
    #[cfg(unix)]
    let euid = current_euid();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = idx + 1 == components.len();
        if !is_leaf && cur.as_os_str() == "/" {
            continue;
        }
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                if is_leaf {
                    verify_private_leaf(&cur, label)?;
                } else {
                    #[cfg(unix)]
                    verify_ancestor_component(&cur, euid, label, false)?;
                    #[cfg(not(unix))]
                    verify_non_unix_dir(&cur, label)?;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let mut builder = DirBuilder::new();
                #[cfg(unix)]
                {
                    builder.mode(0o700);
                }
                match builder.create(&cur) {
                    Ok(()) => {}
                    Err(ce) if ce.kind() == ErrorKind::AlreadyExists => {}
                    Err(ce) => {
                        return Err(format!("failed creating {label} {}: {ce}", cur.display()));
                    }
                }
                if is_leaf {
                    verify_private_leaf(&cur, label)?;
                } else {
                    #[cfg(unix)]
                    verify_ancestor_component(&cur, euid, label, false)?;
                    #[cfg(not(unix))]
                    verify_non_unix_dir(&cur, label)?;
                }
            }
            Err(e) => {
                return Err(format!("failed inspecting {label} {}: {e}", cur.display()));
            }
        }
    }
    verify_existing_private_dir(&clean, label)
}

/// Ensures `dir` exists as a trusted output parent directory for atomic file writes (screenshots,
/// config/state files whose leaf write uses `O_CREAT | O_EXCL | O_NOFOLLOW` `0600` + symlink
/// rejection).
///
/// Validates every ancestor with the hardened ancestor policy, creates missing directories with
/// mode `0o700`, and allows the leaf to be either an `euid`-owned real non-symlink directory with
/// `(mode & 0o002) == 0` (e.g. `0700`, `0755`, or `0775` user-private-group dirs) or a root-owned
/// sticky directory (`/tmp`, including macOS root-owned symlink `/tmp -> private/tmp`).
pub fn ensure_trusted_output_parent(dir: &Path, label: &str) -> Result<(), String> {
    let clean = normalize_abs_no_parent_dir(dir, label).map_err(|e| e.to_string())?;
    let mut cur = PathBuf::new();
    let components: Vec<_> = clean.components().collect();
    #[cfg(unix)]
    let euid = current_euid();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = idx + 1 == components.len();
        if !is_leaf && cur.as_os_str() == "/" {
            continue;
        }
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                if is_leaf {
                    verify_output_parent_leaf(&cur, label)?;
                } else {
                    #[cfg(unix)]
                    verify_ancestor_component(&cur, euid, label, false)?;
                    #[cfg(not(unix))]
                    verify_non_unix_dir(&cur, label)?;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let mut builder = DirBuilder::new();
                #[cfg(unix)]
                {
                    builder.mode(0o700);
                }
                match builder.create(&cur) {
                    Ok(()) => {}
                    Err(ce) if ce.kind() == ErrorKind::AlreadyExists => {}
                    Err(ce) => {
                        return Err(format!("failed creating {label} {}: {ce}", cur.display()));
                    }
                }
                if is_leaf {
                    verify_output_parent_leaf(&cur, label)?;
                } else {
                    #[cfg(unix)]
                    verify_ancestor_component(&cur, euid, label, false)?;
                    #[cfg(not(unix))]
                    verify_non_unix_dir(&cur, label)?;
                }
            }
            Err(e) => {
                return Err(format!("failed inspecting {label} {}: {e}", cur.display()));
            }
        }
    }
    verify_output_parent_leaf(&clean, label)
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Replaces `path` with `bytes` atomically: writes a sibling `<file>.tmp.<pid>.<seq>` created
/// `0o600` with `O_CREAT | O_EXCL`, syncs it, renames it over `path`, then syncs the parent
/// directory. Readers see the old contents or the new, never a partial file.
///
/// Refuses to replace a symlink or a non-regular file at `path` (a dotfiles-managed link stays a
/// link). The caller verifies the parent directory first; this function does not.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("invalid file path {}", path.display()),
            )
        })?;
    check_replaceable(path)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{base_name}.tmp.{}.{seq}", std::process::id()));
    let written = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(&tmp_path);
        return Err(io::Error::new(
            err.kind(),
            format!("writing {}: {err}", path.display()),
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

/// Ok when `path` is missing or a regular file; [`ErrorKind::InvalidInput`] when it is a
/// symlink or anything else, which [`write_atomic`] refuses to replace.
pub fn check_replaceable(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("refusing to replace symlink {}", path.display()),
        )),
        Ok(meta) if !meta.is_file() => Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("refusing to replace non-regular file {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Reads all of the regular file at `path`, refusing anything over `max_bytes`.
///
/// Opens with `O_NONBLOCK` and checks the opened descriptor, so a FIFO, socket, device or
/// directory is refused ([`ErrorKind::InvalidInput`]) without blocking, and a file that is or
/// grows too large is refused ([`ErrorKind::InvalidData`]) without reading past `max_bytes + 1`.
/// Symlinks are followed. A missing file is [`ErrorKind::NotFound`].
pub fn read_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let too_big = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("{} exceeds {max_bytes} bytes", path.display()),
        )
    };
    if meta.len() > max_bytes {
        return Err(too_big());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(too_big());
    }
    Ok(buf)
}

/// Best-effort sweep of stale atomic-write `<file>.tmp.*` siblings older than `max_age`.
pub fn sweep_stale_tmp_files(path: &Path, max_age: Duration) {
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
                .is_some_and(|age| age >= max_age)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "lsock-dir-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create scratch");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn check_socket_dir_rejects_missing_symlink_permissive_and_wrong_uid() {
        let scratch = Scratch::new("sockdir");
        let uid = current_euid();

        let missing = scratch.0.join("absent");
        assert_eq!(
            check_socket_dir(&missing, uid).expect_err("missing").kind(),
            ErrorKind::NotFound
        );

        let good = scratch.0.join("good");
        ensure_socket_dir(&good, uid).expect("ensure good");
        check_socket_dir(&good, uid).expect("check good");
        assert_eq!(
            fs::symlink_metadata(&good).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let wrong_uid = if uid == u32::MAX { 0 } else { uid + 1 };
        assert_eq!(
            check_socket_dir(&good, wrong_uid)
                .expect_err("wrong uid")
                .kind(),
            ErrorKind::PermissionDenied
        );

        let link = scratch.0.join("link");
        symlink(&good, &link).expect("symlink");
        assert_eq!(
            check_socket_dir(&link, uid).expect_err("symlink").kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            ensure_socket_dir(&link, uid)
                .expect_err("ensure symlink")
                .kind(),
            ErrorKind::PermissionDenied
        );

        let loose = scratch.0.join("loose");
        fs::create_dir(&loose).expect("mkdir loose");
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o750)).expect("chmod 0750");
        assert_eq!(
            check_socket_dir(&loose, uid).expect_err("0750").kind(),
            ErrorKind::PermissionDenied
        );
        // ensure_socket_dir must refuse rather than silently chmodding.
        assert_eq!(
            ensure_socket_dir(&loose, uid)
                .expect_err("ensure must refuse 0750")
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            fs::symlink_metadata(&loose).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn socket_parent_rejects_root_empty_parent_dir_and_bare_relative_in_unsafe_cwd() {
        let uid = current_euid();
        assert_eq!(
            check_socket_parent(Path::new(""), uid)
                .expect_err("empty")
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            check_socket_parent(Path::new("/"), uid)
                .expect_err("root")
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            ensure_socket_parent(Path::new("/tmp/a/../b/ctrl.sock"), uid)
                .expect_err("parent traversal")
                .kind(),
            ErrorKind::InvalidInput
        );
        // Bare relative socket path must validate CWD rather than silently returning Ok(()).
        // Under cargo nextest, CWD is the repo checkout (usually 0755, not 0700), or `/tmp`.
        let cwd = std::env::current_dir().expect("cwd");
        let cwd_perm = fs::symlink_metadata(&cwd).unwrap().permissions().mode() & 0o077;
        if cwd_perm != 0 {
            assert_eq!(
                check_socket_parent(Path::new("bare.sock"), uid)
                    .expect_err("bare relative in non-0700 CWD must fail")
                    .kind(),
                ErrorKind::PermissionDenied
            );
            assert_eq!(
                ensure_socket_parent(Path::new("bare.sock"), uid)
                    .expect_err("ensure bare relative in non-0700 CWD must fail")
                    .kind(),
                ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn private_dir_rejects_root_dot_writable_ancestors_and_writable_symlink_target_ancestors() {
        let scratch = Scratch::new("privdir");
        let uid = current_euid();

        // Root `/` must be rejected for non-root users, never silently skipped.
        if uid != 0 {
            assert!(verify_existing_private_dir(Path::new("/"), "test").is_err());
            assert!(ensure_private_dir(Path::new("/"), "test").is_err());
            assert!(verify_existing_private_dir(Path::new("/tmp"), "test").is_err());
            assert!(ensure_private_dir(Path::new("/tmp"), "test").is_err());
        }

        // `..` traversal must be rejected.
        assert!(verify_existing_private_dir(&scratch.0.join("a/../b"), "test").is_err());

        // Safe euid-owned ancestor symlink -> allowed.
        let real_parent = scratch.0.join("real-parent");
        fs::create_dir(&real_parent).expect("mkdir real_parent");
        fs::set_permissions(&real_parent, fs::Permissions::from_mode(0o700)).expect("chmod");
        let link_parent = scratch.0.join("link-parent");
        symlink(&real_parent, &link_parent).expect("symlink ancestor");
        let nested = link_parent.join("leaf");
        ensure_private_dir(&nested, "test dir").expect("euid ancestor symlink allowed");
        verify_existing_private_dir(&nested, "test dir").expect("verify existing");

        // Leaf symlink -> rejected.
        let leaf_link = scratch.0.join("leaf-link");
        symlink(&nested, &leaf_link).expect("symlink leaf");
        assert!(verify_existing_private_dir(&leaf_link, "test dir").is_err());

        // Group-writable leaf -> rejected by private-dir policy.
        let gw = scratch.0.join("group-writable");
        fs::create_dir(&gw).expect("mkdir gw");
        fs::set_permissions(&gw, fs::Permissions::from_mode(0o770)).expect("chmod 0770");
        assert!(verify_existing_private_dir(&gw, "test dir").is_err());

        // euid-owned 0775 ancestor (Ubuntu/Fedora umask 002 user-private-group tree):
        // allowed for private-dir leaf (0700) and output-parent trees, but rejected for sockets.
        let upg_ancestor = scratch.0.join("upg-ancestor");
        fs::create_dir(&upg_ancestor).expect("mkdir upg_ancestor");
        fs::set_permissions(&upg_ancestor, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
        let priv_under_upg = upg_ancestor.join("state0700");
        ensure_private_dir(&priv_under_upg, "state")
            .expect("private dir under 0775 euid ancestor must succeed");
        verify_existing_private_dir(&priv_under_upg, "state")
            .expect("verify private dir under 0775 euid ancestor must succeed");
        assert_eq!(
            check_socket_dir(&priv_under_upg, uid)
                .expect_err("0775 ancestor must still fail strict check_socket_dir")
                .kind(),
            ErrorKind::PermissionDenied
        );
        // User-owned symlink into a 0770 parent -> rejected by socket policy.
        let gw_child = gw.join("child0700");
        fs::create_dir(&gw_child).expect("mkdir child");
        fs::set_permissions(&gw_child, fs::Permissions::from_mode(0o700)).expect("chmod child");
        let symlink_into_gw = scratch.0.join("link-into-gw");
        symlink(&gw_child, &symlink_into_gw).expect("symlink into gw");
        let sock_under_bad_link = symlink_into_gw.join("sockdir");
        fs::create_dir(&sock_under_bad_link).expect("mkdir sockdir");
        fs::set_permissions(&sock_under_bad_link, fs::Permissions::from_mode(0o700))
            .expect("chmod sockdir");
        assert_eq!(
            check_socket_dir(&sock_under_bad_link, uid)
                .expect_err("symlink into 0770 parent must fail check_socket_dir")
                .kind(),
            ErrorKind::PermissionDenied
        );

        // World-writable non-leaf euid-owned ancestor (0777) -> rejected everywhere, including
        // through a user-owned symlink target canonical ancestor check.
        let ww_ancestor = scratch.0.join("ww-ancestor");
        fs::create_dir(&ww_ancestor).expect("mkdir ww_ancestor");
        fs::set_permissions(&ww_ancestor, fs::Permissions::from_mode(0o777)).expect("chmod 0777");
        let ww_child = ww_ancestor.join("child0700");
        fs::create_dir(&ww_child).expect("mkdir ww_child");
        fs::set_permissions(&ww_child, fs::Permissions::from_mode(0o700)).expect("chmod ww_child");
        assert!(verify_existing_private_dir(&ww_child, "test dir").is_err());
        assert!(ensure_private_dir(&ww_child.join("leaf"), "test dir").is_err());
        assert!(ensure_trusted_output_parent(&ww_child, "capture").is_err());
        assert_eq!(
            check_socket_dir(&ww_child, uid)
                .expect_err("0777 ancestor must fail check_socket_dir")
                .kind(),
            ErrorKind::PermissionDenied
        );
        let symlink_into_ww = scratch.0.join("link-into-ww");
        symlink(&ww_child, &symlink_into_ww).expect("symlink into ww");
        assert!(ensure_private_dir(&symlink_into_ww.join("leaf"), "test dir").is_err());
        assert!(ensure_trusted_output_parent(&symlink_into_ww.join("out"), "capture").is_err());
    }

    #[test]
    fn trusted_output_parent_allows_tmp_and_0775_user_dir_but_rejects_world_writable_or_symlink() {
        let scratch = Scratch::new("outparent");

        // `/tmp` (root-owned sticky, or root symlink to sticky on macOS) is accepted for atomic outputs.
        ensure_trusted_output_parent(&std::env::temp_dir(), "capture")
            .expect("/tmp must be allowed as trusted output parent");

        // euid-owned 0775 directory tree (user-private-group umask 002): both leaf and nested
        // child under a 0775 ancestor are accepted.
        let upg = scratch.0.join("upg");
        fs::create_dir(&upg).expect("mkdir upg");
        fs::set_permissions(&upg, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
        ensure_trusted_output_parent(&upg, "capture")
            .expect("0775 euid-owned dir must be allowed as trusted output parent");
        let upg_nested = upg.join("out");
        fs::create_dir(&upg_nested).expect("mkdir upg/out");
        fs::set_permissions(&upg_nested, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
        ensure_trusted_output_parent(&upg_nested, "capture")
            .expect("0775 child under 0775 euid ancestor must be allowed as trusted output parent");

        // World-writable euid-owned dir -> rejected.
        let ww = scratch.0.join("ww");
        fs::create_dir(&ww).expect("mkdir ww");
        fs::set_permissions(&ww, fs::Permissions::from_mode(0o777)).expect("chmod 0777");
        assert!(ensure_trusted_output_parent(&ww, "capture").is_err());

        // User-owned leaf symlink -> rejected.
        let link = scratch.0.join("out-link");
        symlink(&upg, &link).expect("symlink");
        assert!(ensure_trusted_output_parent(&link, "capture").is_err());
    }

    #[test]
    fn write_atomic_replaces_private_file_and_refuses_symlink_or_dir() {
        let scratch = Scratch::new("atomic");
        let path = scratch.0.join("state.json");

        write_atomic(&path, b"one").expect("first write");
        write_atomic(&path, b"two").expect("second write replaces");
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let names: Vec<_> = fs::read_dir(&scratch.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("state.json")]);

        // A symlinked leaf stays a link and its target is untouched.
        let target = scratch.0.join("dotfiles-config.json");
        fs::write(&target, b"keep").unwrap();
        let link = scratch.0.join("config.json");
        symlink(&target, &link).unwrap();
        let err = write_atomic(&link, b"new").expect_err("symlink leaf refused");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"keep");

        let dir_leaf = scratch.0.join("dir-leaf");
        fs::create_dir(&dir_leaf).unwrap();
        assert_eq!(
            write_atomic(&dir_leaf, b"x").expect_err("dir leaf").kind(),
            ErrorKind::InvalidInput
        );

        // A failed write leaves no temporary behind.
        let missing_parent = scratch.0.join("absent").join("f.json");
        assert!(write_atomic(&missing_parent, b"x").is_err());
        assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 4);
    }

    #[test]
    fn read_bounded_reads_regular_files_and_refuses_fifo_and_oversize() {
        let scratch = Scratch::new("bounded");
        let file = scratch.0.join("f");
        fs::write(&file, b"12345678").unwrap();
        assert_eq!(read_bounded(&file, 8).unwrap(), b"12345678");
        assert_eq!(
            read_bounded(&file, 7).expect_err("oversize").kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            read_bounded(&scratch.0.join("absent"), 8)
                .expect_err("missing")
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            read_bounded(&scratch.0, 8).expect_err("dir").kind(),
            ErrorKind::InvalidInput
        );

        // A FIFO with no writer would block a plain open; this must return at once.
        let fifo = scratch.0.join("fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path for `mkfifo(3)`.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_bounded(&fifo, 8).expect_err("fifo").kind(),
            ErrorKind::InvalidInput
        );

        // Symlinks are followed (a dotfiles-managed config is read through its link).
        let link = scratch.0.join("link");
        symlink(&file, &link).unwrap();
        assert_eq!(read_bounded(&link, 8).unwrap(), b"12345678");
    }
}
