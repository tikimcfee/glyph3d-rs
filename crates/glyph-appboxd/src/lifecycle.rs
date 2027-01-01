//! Disk-welded snapshot enforcement, cold-boot fallback on `VZErrorRestore`, inverted `:5000`
//! epoch handshake (`EpochHello` -> `GuestReady` -> `MountOverlay`), APFS `clonefile`, and
//! headless `IOKit` sleep/wake pause/resume hooks.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use glyph_appbox_ctl::{
    current_unix_ns, fill_os_entropy, read_message, write_message, CtlError, CtlMessage,
    CONTROL_VSOCK_PORT,
};
use glyph_vz_bridge::{
    LinuxVmConfig, PowerEvent, PowerMonitor, VmState, VzError, VzVm, VzVsockStream,
};
use serde::{Deserialize, Serialize};

/// Current schema version of `checkpoint.json` sidecar files.
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// Disk-welding strategy enforced before saving or restoring a `.vzsave` memory snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CheckpointMode {
    /// Linux golden snapshot: captured ONLY while the immutable read-only `erofs` rootfs is
    /// mounted and the writable user overlay disk is NOT yet mounted.
    LinuxRoErofsGolden {
        rootfs_path: PathBuf,
        rootfs_size: u64,
        rootfs_mtime_ns: u64,
        overlay_device: String,
        overlay_mountpoint: String,
    },
    /// Atomic `{disk_clone, state.vzsave}` pair (used for rolling macOS checkpoints).
    AtomicPairedDisk {
        disk_path: PathBuf,
        disk_size: u64,
        disk_mtime_ns: u64,
    },
}

/// Sidecar manifest written beside every `.vzsave` file so stale or disk-drifted snapshots are
/// rejected deterministically before `restoreMachineStateFromURL:`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointManifest {
    pub schema_version: u32,
    pub mode: CheckpointMode,
    pub machine_id_hex: String,
    pub cpu_count: u64,
    pub memory_bytes: u64,
    pub kernel_path: PathBuf,
    pub cmdline: String,
    pub created_unix_ns: u64,
}

impl CheckpointManifest {
    /// Build a manifest for a Linux RO-`erofs` golden snapshot from `cfg` and on-disk metadata.
    pub fn for_linux_golden(
        cfg: &LinuxVmConfig,
        rootfs_path: &Path,
        overlay_device: impl Into<String>,
        overlay_mountpoint: impl Into<String>,
    ) -> Result<Self, String> {
        let machine_id = cfg
            .machine_id
            .as_deref()
            .ok_or_else(|| "cannot save checkpoint without persisted machine_id".to_owned())?;
        let (rootfs_size, rootfs_mtime_ns) = file_fingerprint(rootfs_path)?;
        Ok(Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            mode: CheckpointMode::LinuxRoErofsGolden {
                rootfs_path: rootfs_path.to_path_buf(),
                rootfs_size,
                rootfs_mtime_ns,
                overlay_device: overlay_device.into(),
                overlay_mountpoint: overlay_mountpoint.into(),
            },
            machine_id_hex: bytes_to_hex(machine_id),
            cpu_count: cfg.cpu_count,
            memory_bytes: cfg.memory_bytes,
            kernel_path: cfg.kernel_path.clone(),
            cmdline: cfg.cmdline.clone(),
            created_unix_ns: current_unix_ns(),
        })
    }

    /// Persist manifest atomically next to the `.vzsave` file.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("failed serializing checkpoint manifest: {e}"))?;
        local_sock::write_atomic(path, &json)
            .map_err(|e| format!("failed writing checkpoint manifest {}: {e}", path.display()))
    }

    /// Load manifest JSON from disk.
    pub fn load_from(path: &Path) -> Result<Self, String> {
        let raw = fs::read(path)
            .map_err(|e| format!("failed reading checkpoint manifest {}: {e}", path.display()))?;
        serde_json::from_slice(&raw)
            .map_err(|e| format!("invalid checkpoint manifest {}: {e}", path.display()))
    }
}

/// Validate disk-welding invariants BEFORE calling `saveMachineStateToURL:`.
pub fn validate_save_preconditions(
    cfg: &LinuxVmConfig,
    overlay_mounted: bool,
    mode: &CheckpointMode,
) -> Result<(), String> {
    if cfg.machine_id.as_ref().is_none_or(Vec::is_empty) {
        return Err(
            "save refused: VM must carry a persisted VZGenericMachineIdentifier".to_owned(),
        );
    }
    match mode {
        CheckpointMode::LinuxRoErofsGolden { rootfs_path, .. } => {
            if overlay_mounted {
                return Err(
                    "save refused: Linux golden snapshot cannot be captured after RW overlay is mounted"
                        .to_owned(),
                );
            }
            let Some(root_disk) = cfg.disks.iter().find(|d| d.path == *rootfs_path) else {
                return Err(format!(
                    "save refused: RO rootfs {} is not attached in VM config",
                    rootfs_path.display()
                ));
            };
            if !root_disk.read_only {
                return Err(format!(
                    "save refused: golden rootfs {} must be attached read_only = true",
                    rootfs_path.display()
                ));
            }
            Ok(())
        }
        CheckpointMode::AtomicPairedDisk { disk_path, .. } => {
            if !disk_path.is_file() {
                return Err(format!(
                    "save refused: paired disk {} does not exist",
                    disk_path.display()
                ));
            }
            Ok(())
        }
    }
}

/// Validate disk-welding invariants BEFORE calling `restoreMachineStateFromURL:`.
pub fn validate_restore_preconditions(
    manifest: &CheckpointManifest,
    cfg: &LinuxVmConfig,
) -> Result<(), String> {
    if manifest.schema_version != CHECKPOINT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported checkpoint manifest version {} (expected {CHECKPOINT_SCHEMA_VERSION})",
            manifest.schema_version
        ));
    }
    let Some(mid) = cfg.machine_id.as_deref() else {
        return Err("restore refused: current VM config has no persisted machine_id".to_owned());
    };
    let current_hex = bytes_to_hex(mid);
    if manifest.machine_id_hex != current_hex {
        return Err("restore refused: VZGenericMachineIdentifier mismatch".to_owned());
    }
    if manifest.cpu_count != cfg.cpu_count || manifest.memory_bytes != cfg.memory_bytes {
        return Err(format!(
            "restore refused: CPU/RAM mismatch (manifest {}c/{}B vs current {}c/{}B)",
            manifest.cpu_count, manifest.memory_bytes, cfg.cpu_count, cfg.memory_bytes
        ));
    }
    if manifest.kernel_path != cfg.kernel_path || manifest.cmdline != cfg.cmdline {
        return Err("restore refused: kernel path or cmdline changed since snapshot".to_owned());
    }

    match &manifest.mode {
        CheckpointMode::LinuxRoErofsGolden {
            rootfs_path,
            rootfs_size,
            rootfs_mtime_ns,
            ..
        } => {
            let Some(root_disk) = cfg.disks.iter().find(|d| d.path == *rootfs_path) else {
                return Err(format!(
                    "restore refused: golden rootfs {} not attached",
                    rootfs_path.display()
                ));
            };
            if !root_disk.read_only {
                return Err(format!(
                    "restore refused: golden rootfs {} is attached read-write (corruption hazard)",
                    rootfs_path.display()
                ));
            }
            let (cur_size, cur_mtime) = file_fingerprint(rootfs_path)?;
            if cur_size != *rootfs_size || cur_mtime != *rootfs_mtime_ns {
                return Err(format!(
                    "restore refused: golden rootfs {} changed on disk since snapshot",
                    rootfs_path.display()
                ));
            }
            Ok(())
        }
        CheckpointMode::AtomicPairedDisk {
            disk_path,
            disk_size,
            disk_mtime_ns,
        } => {
            let (cur_size, cur_mtime) = file_fingerprint(disk_path)?;
            if cur_size != *disk_size || cur_mtime != *disk_mtime_ns {
                return Err(format!(
                    "restore refused: paired disk {} mutated outside atomic checkpoint pair",
                    disk_path.display()
                ));
            }
            Ok(())
        }
    }
}

/// Result of attempting warm snapshot restore with automatic cold-boot fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootOutcome {
    /// Restored from `.vzsave` and resumed cleanly.
    Restored,
    /// Fell back to cold boot (`vm.start()`) on the current disk; stale `.vzsave` was purged if present.
    ColdBoot { fallback_reason: Option<String> },
}

/// Restore `vm` from `(save_path, manifest_path)` when valid, or fall back cleanly to cold boot
/// on `VZErrorRestore` or manifest/disk drift (deleting stale `.vzsave` without touching user data).
pub fn restore_or_cold_boot(
    vm: &VzVm,
    save_path: &Path,
    manifest_path: &Path,
    cfg: &LinuxVmConfig,
) -> Result<BootOutcome, VzError> {
    if !save_path.is_file() || !manifest_path.is_file() {
        vm.start()?;
        return Ok(BootOutcome::ColdBoot {
            fallback_reason: Some("no checkpoint present".to_owned()),
        });
    }

    let manifest = match CheckpointManifest::load_from(manifest_path) {
        Ok(m) => m,
        Err(reason) => {
            purge_stale_snapshot(save_path, manifest_path);
            vm.start()?;
            return Ok(BootOutcome::ColdBoot {
                fallback_reason: Some(reason),
            });
        }
    };

    if let Err(reason) = validate_restore_preconditions(&manifest, cfg) {
        purge_stale_snapshot(save_path, manifest_path);
        vm.start()?;
        return Ok(BootOutcome::ColdBoot {
            fallback_reason: Some(reason),
        });
    }

    match vm.restore_state(save_path) {
        Ok(()) => {
            vm.resume()?;
            Ok(BootOutcome::Restored)
        }
        Err(VzError::RestoreFailed(msg)) => {
            purge_stale_snapshot(save_path, manifest_path);
            vm.start()?;
            Ok(BootOutcome::ColdBoot {
                fallback_reason: Some(format!("VZErrorRestore cold-boot fallback: {msg}")),
            })
        }
        Err(other) => Err(other),
    }
}

fn purge_stale_snapshot(save_path: &Path, manifest_path: &Path) {
    let _ = fs::remove_file(save_path);
    let _ = fs::remove_file(manifest_path);
}

/// Guest readiness metadata returned by [`drive_epoch_handshake`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestReadyInfo {
    pub guest_os: String,
    pub arch: String,
    pub live_surfaces: Vec<u64>,
    pub sent_unix_ns: u64,
}

/// Execute the inverted `:5000` epoch handshake (`EpochHello` with fresh wall clock + 32B OS
/// entropy -> `GuestReady`, plus optional post-restore `MountOverlay` -> `GuestReady`).
pub fn drive_epoch_handshake<S: Read + Write>(
    stream: &mut S,
    host_caps: Vec<String>,
    mount_overlay: Option<(&str, &str)>,
) -> Result<GuestReadyInfo, CtlError> {
    let mut info = send_epoch_hello(stream, host_caps)?;
    if let Some((device, mountpoint)) = mount_overlay {
        let ready = send_mount_overlay(stream, device, mountpoint)?;
        info.guest_os = ready.0;
        info.arch = ready.1;
        info.live_surfaces = ready.2;
    }
    Ok(info)
}

/// Send [`CtlMessage::EpochHello`] with fresh clock + 32B OS entropy and await `GuestReady`.
pub fn send_epoch_hello<S: Read + Write>(
    stream: &mut S,
    host_caps: Vec<String>,
) -> Result<GuestReadyInfo, CtlError> {
    let mut entropy = [0u8; 32];
    fill_os_entropy(&mut entropy)?;
    let unix_ns = current_unix_ns();

    write_message(
        stream,
        &CtlMessage::EpochHello {
            unix_ns,
            entropy,
            host_caps,
        },
    )?;

    let ready = expect_guest_ready(read_message(stream)?)?;
    Ok(GuestReadyInfo {
        guest_os: ready.0,
        arch: ready.1,
        live_surfaces: ready.2,
        sent_unix_ns: unix_ns,
    })
}

fn send_mount_overlay<S: Read + Write>(
    stream: &mut S,
    device: &str,
    mountpoint: &str,
) -> Result<(String, String, Vec<u64>), CtlError> {
    write_message(
        stream,
        &CtlMessage::MountOverlay {
            device: device.to_owned(),
            mountpoint: mountpoint.to_owned(),
        },
    )?;
    expect_guest_ready(read_message(stream)?)
}

/// Connect to guest `:5000` and establish a live control epoch (`EpochHello` -> `GuestReady`),
/// retrying transient post-boot or post-restore `AF_VSOCK` resets (`UnexpectedEof` /
/// `ConnectionReset` / `BrokenPipe`) on the idempotent `EpochHello` step, then executing optional
/// `MountOverlay` exactly once on the proven-live connection.
pub fn connect_epoch_with_retry(
    vm: &VzVm,
    host_caps: Vec<String>,
    mount_overlay: Option<(&str, &str)>,
    timeout: Duration,
) -> Result<(VzVsockStream, GuestReadyInfo), String> {
    let deadline = Instant::now() + timeout;
    let (mut ctl, mut info) = loop {
        match vm.vsock_connect(CONTROL_VSOCK_PORT) {
            Ok(mut stream) => match send_epoch_hello(&mut stream, host_caps.clone()) {
                Ok(info) => break (stream, info),
                Err(CtlError::Io(e))
                    if matches!(
                        e.kind(),
                        ErrorKind::UnexpectedEof
                            | ErrorKind::ConnectionReset
                            | ErrorKind::BrokenPipe
                            | ErrorKind::WouldBlock
                            | ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "timed out establishing guest control epoch on :{CONTROL_VSOCK_PORT}: {e}"
                        ));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(format!("control EpochHello failed: {e}")),
            },
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out connecting to guest vsock :{CONTROL_VSOCK_PORT}: {e}"
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    };

    if let Some((device, mountpoint)) = mount_overlay {
        let ready = send_mount_overlay(&mut ctl, device, mountpoint)
            .map_err(|e| format!("post-restore MountOverlay failed: {e}"))?;
        info.guest_os = ready.0;
        info.arch = ready.1;
        info.live_surfaces = ready.2;
    }

    Ok((ctl, info))
}

fn expect_guest_ready(msg: CtlMessage) -> Result<(String, String, Vec<u64>), CtlError> {
    match msg {
        CtlMessage::GuestReady {
            guest_os,
            arch,
            live_surfaces,
        } => Ok((guest_os, arch, live_surfaces)),
        CtlMessage::Error { message } => Err(CtlError::Protocol(format!(
            "guest reported error during epoch handshake: {message}"
        ))),
        other => Err(CtlError::Protocol(format!(
            "unexpected control message during epoch handshake: {other:?}"
        ))),
    }
}

/// Action taken in response to one host [`PowerEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    PausedForSleep,
    ResumedNeedEpochResync,
    BalloonShrunk,
    NoOp,
}

/// Apply a headless `IOKit` sleep/wake or memory-pressure event to a supervised [`VzVm`].
///
/// Always acknowledges [`PowerEvent::WillSleep`] via [`PowerMonitor::allow_sleep`] even if pause
/// fails, so the host system never stalls entering sleep.
pub fn handle_power_event(
    event: PowerEvent,
    vm: Option<&VzVm>,
    monitor: &PowerMonitor,
    paused_for_sleep: &mut bool,
    idle_balloon_bytes: u64,
) -> PowerAction {
    match event {
        PowerEvent::WillSleep { token } => {
            let mut action = PowerAction::NoOp;
            if let Some(vm) = vm {
                if vm.state() == VmState::Running && vm.pause().is_ok() {
                    *paused_for_sleep = true;
                    action = PowerAction::PausedForSleep;
                }
            }
            monitor.allow_sleep(token);
            action
        }
        PowerEvent::DidWake => {
            if *paused_for_sleep {
                *paused_for_sleep = false;
                if let Some(vm) = vm {
                    if vm.state() == VmState::Paused && vm.resume().is_ok() {
                        return PowerAction::ResumedNeedEpochResync;
                    }
                }
            }
            PowerAction::NoOp
        }
        PowerEvent::MemoryPressureWarn | PowerEvent::MemoryPressureCritical => {
            if let Some(vm) = vm {
                if vm.state() == VmState::Running
                    && vm.set_balloon_target(idle_balloon_bytes).is_ok()
                {
                    return PowerAction::BalloonShrunk;
                }
            }
            PowerAction::NoOp
        }
    }
}

/// Load a persisted `VZGenericMachineIdentifier` from `path`, or generate and save a fresh one.
pub fn load_or_create_machine_id(path: &Path) -> Result<Vec<u8>, String> {
    if path.is_file() {
        let bytes = fs::read(path)
            .map_err(|e| format!("failed reading machine id {}: {e}", path.display()))?;
        if !bytes.is_empty() {
            return Ok(bytes);
        }
    }
    let fresh = glyph_vz_bridge::generate_machine_id()
        .map_err(|e| format!("failed generating VZGenericMachineIdentifier: {e}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating {}: {e}", parent.display()))?;
    }
    local_sock::write_atomic(path, &fresh)
        .map_err(|e| format!("failed persisting machine id {}: {e}", path.display()))?;
    Ok(fresh)
}

/// Create an APFS copy-on-write clone of `src` at `dst` on macOS (falling back to regular copy
/// when `clonefile` is unsupported on the filesystem or OS).
pub fn apfs_clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.exists() {
        fs::remove_file(dst)?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let (Ok(c_src), Ok(c_dst)) = (
            CString::new(src.as_os_str().as_bytes()),
            CString::new(dst.as_os_str().as_bytes()),
        ) {
            // SAFETY: `c_src` and `c_dst` are valid NUL-terminated paths; flags = 0.
            let rc = unsafe { libc::clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error();
            if raw != Some(libc::ENOTSUP) && raw != Some(libc::EXDEV) {
                return Err(err);
            }
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

/// Create a sparse raw disk image of `size_bytes` (must be a multiple of 512 bytes for VirtIO-blk).
pub fn create_sparse_raw_disk(path: &Path, size_bytes: u64) -> io::Result<()> {
    if size_bytes == 0 || size_bytes % 512 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("raw disk size {size_bytes} must be a non-zero multiple of 512"),
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::File::create(path)?;
    file.set_len(size_bytes)?;
    Ok(())
}

fn file_fingerprint(path: &Path) -> Result<(u64, u64), String> {
    let meta = fs::metadata(path).map_err(|e| format!("failed stat on {}: {e}", path.display()))?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    Ok((meta.len(), mtime_ns))
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::thread;

    use glyph_vz_bridge::DiskConfig;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glyph-apbx-lc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn disk_welding_rejects_rw_overlay_at_save_and_mutated_rootfs_at_restore() {
        let dir = temp_dir("weld");
        let kernel = dir.join("Image");
        let rootfs = dir.join("rootfs.erofs");
        fs::write(&kernel, b"kernel").unwrap();
        fs::write(&rootfs, vec![0u8; 4096]).unwrap();

        let mut cfg = LinuxVmConfig::minimal(kernel, "console=hvc0");
        cfg.machine_id = Some(vec![1, 2, 3, 4]);
        cfg.disks.push(DiskConfig {
            path: rootfs.clone(),
            read_only: true,
            block_id: Some("rootfs".to_owned()),
        });

        let manifest =
            CheckpointManifest::for_linux_golden(&cfg, &rootfs, "/dev/vdb", "/mnt/overlay")
                .expect("build manifest");

        // Manifest JSON save/load roundtrip (internally tagged CheckpointMode must deserialize cleanly).
        let manifest_path = dir.join("checkpoint.json");
        manifest.save_to(&manifest_path).expect("save manifest");
        let reloaded = CheckpointManifest::load_from(&manifest_path).expect("load manifest");
        assert_eq!(reloaded, manifest);

        // Saving while overlay is already mounted MUST be rejected.
        assert!(validate_save_preconditions(&cfg, true, &manifest.mode).is_err());
        // Saving before overlay mount with RO rootfs succeeds.
        assert!(validate_save_preconditions(&cfg, false, &manifest.mode).is_ok());

        // Valid restore preconditions pass.
        assert!(validate_restore_preconditions(&manifest, &cfg).is_ok());

        // Attaching golden rootfs as read-write MUST be rejected on restore.
        let mut rw_cfg = cfg.clone();
        rw_cfg.disks[0].read_only = false;
        assert!(validate_restore_preconditions(&manifest, &rw_cfg).is_err());

        // Mutating rootfs bytes on disk invalidates restore preconditions.
        fs::write(&rootfs, vec![1u8; 8192]).unwrap();
        assert!(validate_restore_preconditions(&manifest, &cfg).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn epoch_handshake_sends_clock_entropy_and_mount_overlay() {
        let (mut host_sock, mut guest_sock) = UnixStream::pair().expect("unix pair");

        let guest = thread::spawn(move || {
            let hello = read_message(&mut guest_sock).expect("read EpochHello");
            match hello {
                CtlMessage::EpochHello {
                    unix_ns,
                    entropy,
                    host_caps,
                } => {
                    assert!(unix_ns > 0);
                    assert_ne!(entropy, [0u8; 32]);
                    assert_eq!(host_caps, vec!["remote_v2".to_owned()]);
                }
                other => panic!("expected EpochHello, got {other:?}"),
            }
            write_message(
                &mut guest_sock,
                &CtlMessage::GuestReady {
                    guest_os: "linux".to_owned(),
                    arch: "aarch64".to_owned(),
                    live_surfaces: vec![],
                },
            )
            .expect("send GuestReady 1");

            let mount = read_message(&mut guest_sock).expect("read MountOverlay");
            assert_eq!(
                mount,
                CtlMessage::MountOverlay {
                    device: "/dev/vdb".to_owned(),
                    mountpoint: "/mnt/overlay".to_owned(),
                }
            );
            write_message(
                &mut guest_sock,
                &CtlMessage::GuestReady {
                    guest_os: "linux".to_owned(),
                    arch: "aarch64".to_owned(),
                    live_surfaces: vec![7],
                },
            )
            .expect("send GuestReady 2");
        });

        let ready = drive_epoch_handshake(
            &mut host_sock,
            vec!["remote_v2".to_owned()],
            Some(("/dev/vdb", "/mnt/overlay")),
        )
        .expect("handshake");

        guest.join().expect("guest thread");
        assert_eq!(ready.guest_os, "linux");
        assert_eq!(ready.arch, "aarch64");
        assert_eq!(ready.live_surfaces, vec![7]);
        assert!(ready.sent_unix_ns > 0);
    }

    #[test]
    fn apfs_clonefile_clones_file_contents_cleanly() {
        let dir = temp_dir("clone");
        let src = dir.join("disk-a.img");
        let dst = dir.join("disk-b.img");
        fs::write(&src, b"disk-welded-payload-1234").unwrap();
        apfs_clonefile(&src, &dst).expect("clonefile");
        assert_eq!(fs::read(&dst).unwrap(), b"disk-welded-payload-1234");
        let _ = fs::remove_dir_all(&dir);
    }
}
