//! PID-1 mode inside an app-box VM (`--vm-init`, or whenever the daemon is PID 1).
//!
//! Boot order: the kernel filesystems and tmpfs mounts of [`boot_mounts`] (required ones fail
//! the boot, VirtIO-FS shares are optional), Rosetta's `binfmt_misc` registration when its
//! share is present, the user's runtime directory, a `SIGCHLD`-driven reaper, then the daemon
//! with per-toplevel streams to the host over `AF_VSOCK` port 5001 ([`vm_config`]).
//!
//! Control sideband: listens on `AF_VSOCK` port 5000 (`glyph-appbox-ctl`) for `EpochHello`
//! (wall clock + kernel RNG entropy + fresh full frames), `MountOverlay` (ext4 user overlay +
//! `rosettad` AOT cache daemon), `Exec` / `Kill` / `ProcExit`, `RequestFull`, and `Shutdown`.
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, MutexGuard};

use crate::ctl::CtlSource;
use crate::daemon::Config;
use crate::transport::{StreamSource, VSOCK_CID_HOST, VSOCK_STREAM_PORT};

/// Serializes `Command::spawn()` against PID 1's `waitpid(-1, WNOHANG)` reaper so the reaper
/// cannot reap a child whose `execve` failed while `std` is still waiting on it (`ECHILD` panic).
static SPAWN_REAP_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_spawn_reap() -> MutexGuard<'static, ()> {
    SPAWN_REAP_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The guest user apps run as.
pub const GUEST_UID: u32 = 1000;
/// The guest user's group.
pub const GUEST_GID: u32 = 1000;

/// `binfmt_misc` registration for x86_64 ELF through Rosetta (`OCF`: credentials from the
/// binary, `F` opens the interpreter now so it survives mount namespaces). The `\x..` escapes
/// are text: `binfmt_misc` decodes them.
pub const ROSETTA_BINFMT: &str = r":rosetta:M::\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00:\xff\xff\xff\xff\xff\xfe\xfe\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff:/mnt/rosetta/rosetta:OCF";

/// One mount of the boot sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub source: &'static str,
    pub target: &'static str,
    pub fstype: &'static str,
    /// `MS_*` flags.
    pub flags: u64,
    pub data: &'static str,
    /// A failed required mount fails the boot; an optional one (a share the host may not
    /// attach) is logged.
    pub required: bool,
}

const NOSUID: u64 = libc::MS_NOSUID;
const NODEV: u64 = libc::MS_NODEV;
const NOEXEC: u64 = libc::MS_NOEXEC;
const RDONLY: u64 = libc::MS_RDONLY;

/// The boot mounts, in order. `/dev/shm` gets half of RAM (Chromium and Electron SIGBUS on a
/// small one).
#[must_use]
pub fn boot_mounts() -> Vec<Mount> {
    let m = |source, target, fstype, flags, data, required| Mount {
        source,
        target,
        fstype,
        flags,
        data,
        required,
    };
    vec![
        m("proc", "/proc", "proc", NOSUID | NODEV | NOEXEC, "", true),
        m("sysfs", "/sys", "sysfs", NOSUID | NODEV | NOEXEC, "", true),
        m("devtmpfs", "/dev", "devtmpfs", NOSUID, "mode=0755", true),
        m(
            "devpts",
            "/dev/pts",
            "devpts",
            NOSUID | NOEXEC,
            "gid=5,mode=0620,ptmxmode=0666",
            true,
        ),
        m(
            "tmpfs",
            "/dev/shm",
            "tmpfs",
            NOSUID | NODEV,
            "mode=1777,size=50%",
            true,
        ),
        m("tmpfs", "/run", "tmpfs", NOSUID | NODEV, "mode=0755", true),
        m("tmpfs", "/tmp", "tmpfs", NOSUID | NODEV, "mode=1777", true),
        m(
            "binfmt_misc",
            "/proc/sys/fs/binfmt_misc",
            "binfmt_misc",
            NOSUID | NODEV | NOEXEC,
            "",
            false,
        ),
        m("rosetta", "/mnt/rosetta", "virtiofs", RDONLY, "", false),
        m(
            "host-fonts",
            "/usr/share/fonts/host",
            "virtiofs",
            RDONLY | NODEV | NOSUID,
            "",
            false,
        ),
        m(
            "workspace",
            "/mnt/host/workspace",
            "virtiofs",
            NODEV | NOSUID,
            "",
            false,
        ),
        m(
            "shared",
            "/mnt/host/shared",
            "virtiofs",
            NODEV | NOSUID,
            "",
            false,
        ),
        m(
            "tmp",
            "/mnt/host/tmp",
            "virtiofs",
            NODEV | NOSUID,
            "",
            false,
        ),
    ]
}

/// The daemon's configuration inside the VM.
#[must_use]
pub fn vm_config(spawn: Vec<String>, remap_super_to_ctrl: bool) -> Config {
    Config {
        runtime_dir: PathBuf::from(format!("/run/user/{GUEST_UID}")),
        socket_name: "wayland-0".to_owned(),
        source: StreamSource::Vsock {
            cid: VSOCK_CID_HOST,
            port: VSOCK_STREAM_PORT,
        },
        control: Some(CtlSource::Vsock {
            port: glyph_appbox_ctl::CONTROL_VSOCK_PORT,
        }),
        apply_vm_system_ops: true,
        announce: None,
        inflight_window: 1,
        remap_super_to_ctrl,
        output: (1920, 1080),
        spawn,
        spawn_as: Some((GUEST_UID, GUEST_GID)),
    }
}

/// Run the boot sequence (see the module docs).
///
/// # Errors
/// When a required mount or the reaper fails.
pub fn init() -> Result<Receiver<(u32, i32)>, String> {
    for m in boot_mounts() {
        if let Err(e) = mount(&m) {
            if m.required {
                return Err(e);
            }
            eprintln!("glyph-guest-linuxd: optional mount skipped: {e}");
        }
    }
    if Path::new("/mnt/rosetta/rosetta").exists() {
        match std::fs::write("/proc/sys/fs/binfmt_misc/register", ROSETTA_BINFMT) {
            Ok(()) => {}
            // Already registered (a restart of the daemon, not of the VM).
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
            Err(e) => eprintln!("glyph-guest-linuxd: rosetta binfmt: {e}"),
        }
    }
    let run_user = PathBuf::from(format!("/run/user/{GUEST_UID}"));
    std::fs::create_dir_all(&run_user).map_err(|e| format!("{}: {e}", run_user.display()))?;
    chown(&run_user, GUEST_UID, GUEST_GID)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&run_user, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", run_user.display()))?;
    start_reaper()
}

fn cstr(s: &str) -> Result<std::ffi::CString, String> {
    std::ffi::CString::new(s).map_err(|_| format!("{s:?} contains NUL"))
}

fn mount(m: &Mount) -> Result<(), String> {
    std::fs::create_dir_all(m.target).map_err(|e| format!("mkdir {}: {e}", m.target))?;
    let (src, dst, fs) = (cstr(m.source)?, cstr(m.target)?, cstr(m.fstype)?);
    let data = cstr(m.data)?;
    let data_ptr = if m.data.is_empty() {
        std::ptr::null()
    } else {
        data.as_ptr().cast()
    };
    // SAFETY: every pointer is a live NUL-terminated string (or null data) for the call.
    let rc = unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), fs.as_ptr(), m.flags, data_ptr) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "mount {} ({}) on {}: {}",
            m.source,
            m.fstype,
            m.target,
            std::io::Error::last_os_error()
        ))
    }
}

/// Hand `path` to `uid:gid` (the compositor runs as root; the user's apps must reach its socket).
///
/// # Errors
/// When `chown(2)` fails.
pub fn chown(path: &Path, uid: u32, gid: u32) -> Result<(), String> {
    std::os::unix::fs::chown(path, Some(uid), Some(gid))
        .map_err(|e| format!("chown {}: {e}", path.display()))
}

/// PID 1 reaps every orphan: a thread reads `SIGCHLD` from a signalfd (the signal is blocked in
/// every thread started after this, so none consumes it) and reaps with `WNOHANG` until none
/// is left. Children started by `std::process::Command` get an empty signal mask.
fn start_reaper() -> Result<Receiver<(u32, i32)>, String> {
    // SAFETY: sigset_t is plain data; sigemptyset/sigaddset initialize it before use.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a live sigset_t.
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
    }
    // SAFETY: `set` is initialized; blocking SIGCHLD in this (the main) thread is inherited by
    // every thread spawned afterwards.
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(format!(
            "block SIGCHLD: {}",
            std::io::Error::from_raw_os_error(rc)
        ));
    }
    // SAFETY: `set` is initialized; -1 asks for a new signalfd.
    let fd = unsafe { libc::signalfd(-1, &set, libc::SFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!("signalfd: {}", std::io::Error::last_os_error()));
    }
    use std::os::fd::FromRawFd;
    // SAFETY: signalfd returned a fresh fd that nothing else owns.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("pid1-reaper".into())
        .spawn(move || {
            use std::io::Read;
            let mut info = [0u8; std::mem::size_of::<libc::signalfd_siginfo>()];
            while file.read_exact(&mut info).is_ok() {
                let _guard = lock_spawn_reap();
                loop {
                    let mut status = 0;
                    // SAFETY: plain waitpid(2) with a live status out-pointer.
                    let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                    if pid <= 0 {
                        break;
                    }
                    let code = crate::ctl::decode_wait_status(status);
                    let _ = tx.send((pid as u32, code));
                }
            }
        })
        .map_err(|e| format!("reaper thread: {e}"))?;
    Ok(rx)
}

/// Sync filesystems and request clean VM poweroff (PID-1 clean shutdown path).
pub fn power_off() {
    // SAFETY: `sync(2)` and `reboot(LINUX_REBOOT_CMD_POWER_OFF)` take no pointer arguments.
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_kernel_mounts_precede_optional_shares_and_shm_gets_half_of_ram() {
        let mounts = boot_mounts();
        let first_optional = mounts.iter().position(|m| !m.required).unwrap();
        assert!(mounts[first_optional..].iter().all(|m| !m.required));
        let targets: Vec<&str> = mounts[..first_optional].iter().map(|m| m.target).collect();
        assert_eq!(
            targets,
            ["/proc", "/sys", "/dev", "/dev/pts", "/dev/shm", "/run", "/tmp"]
        );
        let shm = mounts.iter().find(|m| m.target == "/dev/shm").unwrap();
        assert!(shm.data.contains("size=50%"));
        // A share is never mounted over a kernel filesystem.
        for s in mounts.iter().filter(|m| m.fstype == "virtiofs") {
            assert!(s.target.starts_with("/mnt/") || s.target.starts_with("/usr/share/fonts/"));
        }
    }

    #[test]
    fn rosetta_binfmt_matches_x86_64_elf_and_pins_the_interpreter() {
        let fields: Vec<&str> = ROSETTA_BINFMT.split(':').collect();
        // "", name, type, offset, magic, mask, interpreter, flags
        assert_eq!(fields.len(), 8);
        assert_eq!((fields[1], fields[2]), ("rosetta", "M"));
        assert!(fields[4].starts_with(r"\x7fELF\x02"), "64-bit ELF");
        assert!(fields[4].ends_with(r"\x3e\x00"), "EM_X86_64");
        assert_eq!(fields[6], "/mnt/rosetta/rosetta");
        assert_eq!(fields[7], "OCF");
        // The magic spells "ELF" as text; the mask is all escapes.
        assert_eq!(
            fields[4].matches(r"\x").count() + 3,
            fields[5].matches(r"\x").count(),
            "magic and mask cover the same bytes"
        );
    }

    #[test]
    fn vm_streams_to_the_host_over_vsock_as_the_guest_user() {
        let c = vm_config(vec!["foot".into()], true);
        assert_eq!(c.source, StreamSource::Vsock { cid: 2, port: 5001 });
        assert_eq!(c.control, Some(CtlSource::Vsock { port: 5000 }));
        assert!(c.apply_vm_system_ops);
        assert_eq!(c.spawn_as, Some((1000, 1000)));
        assert_eq!(c.runtime_dir, Path::new("/run/user/1000"));
        assert!(c.remap_super_to_ctrl);
    }

    #[test]
    fn failed_spawns_under_spawn_reap_lock_never_race_reaper_into_echild_panic() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let reaper = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                let _g = lock_spawn_reap();
                let mut status = 0;
                // SAFETY: plain waitpid(-1, WNOHANG) with live status out-pointer.
                let _ = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                drop(_g);
                std::thread::yield_now();
            }
        });
        for _ in 0..200 {
            let _g = lock_spawn_reap();
            let res = std::process::Command::new("/nonexistent-glyph-probe-bin").spawn();
            assert!(res.is_err());
        }
        stop.store(true, Ordering::Relaxed);
        reaper.join().expect("reaper thread clean exit");
    }
}
