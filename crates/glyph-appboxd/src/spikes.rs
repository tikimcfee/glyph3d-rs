//! Milestone 0 empirical spike harness (`glyph-appbox spike all|spike1|spike3|spike4`).
//!
//! Boots a real ARM64 Linux kernel in `Virtualization.framework` on Apple Silicon using images
//! stored strictly outside git under `~/.local/share/glyph-appbox/m0-spike/`:
//! - **Spike 1:** Driverless whole-RAM `VZGuestMemoryMapping` (`VZCustomVirtioDevice`
//!   `deviceID=0x0042`, `supportsSaveRestore=YES`) + guest `udmabuf`-pinned `memfd` +
//!   `/proc/self/pagemap` PFNs surviving `compact_memory` AND `saveMachineStateToURL` +
//!   `restoreMachineStateFromURL`.
//! - **Spike 3:** Disk-welded read-only `erofs` golden snapshot + post-restore `MountOverlay`
//!   across multiple restores + corrupted `.vzsave` cold-boot fallback without ext4/overlay
//!   corruption.
//! - **Spike 4:** Cold boot latency, warm golden restore latency, and real `glyph-port::remote` v2
//!   `TileBatch` throughput over `AF_VSOCK :5001` at 1440p (`2560x1440`) and 4K (`3840x2160`).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_appbox_ctl::{write_message, CtlMessage, REMOTE_STREAM_VSOCK_PORT};
use glyph_port::remote::{decode_tile_batch, read_packet, RemotePacket};
use glyph_port::MAX_RING_DIM;
use glyph_vz_bridge::{DiskConfig, LinuxVmConfig, VmState, VzError, VzVm, VzVsockStream};
use serde::{Deserialize, Serialize};

use crate::lifecycle::{
    connect_epoch_with_retry, load_or_create_machine_id, restore_or_cold_boot,
    validate_save_preconditions, BootOutcome, CheckpointManifest,
};

/// Dedicated vsock port used exclusively by the M0 empirical spike guest helper so production
/// `glyph-appbox-ctl` (`:5000`) stays strictly free of spike-only RPC variants.
pub const SPIKE_RPC_VSOCK_PORT: u32 = 5002;

const READY_MARKER: &str = "GLYPH_SPIKE_READY";
const SERIAL_RING_CAP: usize = 64 * 1024;

/// Empirical result for M0 Spike 1 (driverless `VZGuestMemoryMapping` + `udmabuf`).
#[derive(Clone, Debug, Serialize)]
pub struct Spike1Report {
    pub pass: bool,
    pub custom_virtio_attached: bool,
    pub save_restore_supported: bool,
    pub ram_base_hex: String,
    pub ram_size_bytes: u64,
    pub pinned_bytes: usize,
    pub page_count: usize,
    pub initial_read_match: bool,
    pub post_compact_match: bool,
    pub invalidated_on_stop: bool,
    pub post_restore_match: bool,
    pub save_ms: u64,
    pub restore_ms: u64,
    pub notes: Vec<String>,
}

/// Empirical result for M0 Spike 3 (disk-welded RO `erofs` + post-restore `MountOverlay`).
#[derive(Clone, Debug, Serialize)]
pub struct Spike3Report {
    pub pass: bool,
    pub golden_save_ms: u64,
    pub restore1_ms: u64,
    pub restore2_ms: u64,
    pub run1_persisted_across_restore: bool,
    pub run2_written_cleanly: bool,
    pub dmesg_clean: bool,
    pub corrupt_save_fell_back_to_cold_boot: bool,
    pub notes: Vec<String>,
}

/// Throughput measurement for one resolution/mode profile in Spike 4.
#[derive(Clone, Debug, Serialize)]
pub struct Spike4ProfileMetrics {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub frames: u32,
    pub total_decoded_bytes: u64,
    pub total_wire_bytes: u64,
    pub elapsed_ms: f64,
    pub throughput_mib_per_s: f64,
    pub wire_mib_per_s: f64,
    pub avg_frame_ms: f64,
    pub fps: f64,
}

/// Empirical result for M0 Spike 4 (`vsock` `remote` v2 throughput + boot/restore timings).
#[derive(Clone, Debug, Serialize)]
pub struct Spike4Report {
    pub pass: bool,
    pub cold_boot_to_ready_ms: f64,
    pub warm_restore_to_ready_ms: f64,
    pub profiles: Vec<Spike4ProfileMetrics>,
    pub notes: Vec<String>,
}

/// Combined report for `glyph-appbox spike all`.
#[derive(Clone, Debug, Serialize)]
pub struct AllSpikesReport {
    pub spike1: Spike1Report,
    pub spike3: Spike3Report,
    pub spike4: Spike4Report,
}

/// Captures guest serial console (`hvc0`) output and notifies a `Condvar` when `READY_MARKER`
/// arrives (event-driven, zero polling sleep).
struct SerialCapture {
    write_fd: OwnedFd,
    state: Arc<(Mutex<SerialState>, Condvar)>,
    reader_thread: Option<thread::JoinHandle<()>>,
}

struct SerialState {
    buf: String,
    ready: bool,
}

impl SerialCapture {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(format!(
                "pipe() failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `pipe(2)` returned two uniquely owned open file descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `pipe(2)` returned two uniquely owned open file descriptors.
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let state = Arc::new((
            Mutex::new(SerialState {
                buf: String::new(),
                ready: false,
            }),
            Condvar::new(),
        ));
        let st_bg = Arc::clone(&state);

        let reader_thread = thread::Builder::new()
            .name("appbox-spike-serial".to_owned())
            .spawn(move || {
                let mut file = std::fs::File::from(read_fd);
                let mut chunk = [0u8; 4096];
                loop {
                    match file.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(&chunk[..n]);
                            let (lock, cv) = &*st_bg;
                            let mut guard = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.buf.push_str(&text);
                            if guard.buf.len() > SERIAL_RING_CAP {
                                let drop_len = guard.buf.len() - SERIAL_RING_CAP;
                                let split = guard.buf.ceil_char_boundary(drop_len);
                                guard.buf.drain(..split);
                            }
                            if guard.buf.contains(READY_MARKER) {
                                guard.ready = true;
                                cv.notify_all();
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("failed spawning serial reader thread: {e}"))?;

        Ok(Self {
            write_fd,
            state,
            reader_thread: Some(reader_thread),
        })
    }

    fn guest_write_raw_fd(&self) -> i32 {
        self.write_fd.as_raw_fd()
    }

    fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.state;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.ready {
            let now = Instant::now();
            let Some(rem) = deadline.checked_duration_since(now) else {
                return Err(format!(
                    "timed out after {}s waiting for guest `{READY_MARKER}`.\n--- guest serial tail ---\n{}",
                    timeout.as_secs(),
                    tail_lines(&guard.buf, 40)
                ));
            };
            let (g, _) = cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = g;
        }
        Ok(())
    }

    fn tail(&self, lines: usize) -> String {
        let guard = self
            .state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tail_lines(&guard.buf, lines)
    }
}

impl Drop for SerialCapture {
    fn drop(&mut self) {
        // Closing our copy of `write_fd` happens automatically when `self.write_fd` drops; once
        // the VM's dup'd serial FD also closes, `reader_thread` sees EOF and exits.
        let _ = self.reader_thread.take();
    }
}

fn tail_lines(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// RAII wrapper stopping a spike VM on drop/error so no orphan VM survives a failed spike.
struct SpikeVmGuard {
    vm: VzVm,
}

impl SpikeVmGuard {
    fn new(vm: VzVm) -> Self {
        Self { vm }
    }
}

impl Drop for SpikeVmGuard {
    fn drop(&mut self) {
        self.vm.invalidate_guest_memory();
        if matches!(self.vm.state(), VmState::Running | VmState::Paused) {
            let _ = self.vm.stop();
        }
    }
}

#[derive(Deserialize)]
struct Spike1PinResp {
    ok: bool,
    error: Option<String>,
    ram_base: Option<u64>,
    ram_size: Option<u64>,
    page_size: Option<u64>,
    pfns: Option<Vec<u64>>,
    seed: Option<u32>,
}

#[derive(Deserialize)]
struct SpikeGenericResp {
    ok: bool,
    error: Option<String>,
    detail: Option<String>,
    dmesg_clean: Option<bool>,
    run1_ok: Option<bool>,
    run2_ok: Option<bool>,
    pfns: Option<Vec<u64>>,
}

fn spike_rpc<T: for<'de> Deserialize<'de>>(
    vm: &VzVm,
    req: &serde_json::Value,
) -> Result<T, String> {
    let mut stream = connect_vsock_retry(vm, SPIKE_RPC_VSOCK_PORT, Duration::from_secs(10))?;
    let mut line =
        serde_json::to_string(req).map_err(|e| format!("encode spike rpc request: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write spike rpc: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    let n = reader
        .read_line(&mut reply)
        .map_err(|e| format!("read spike rpc reply: {e}"))?;
    if n == 0 {
        return Err("guest closed spike RPC connection without replying".to_owned());
    }
    serde_json::from_str(reply.trim())
        .map_err(|e| format!("invalid spike RPC JSON reply `{}`: {e}", reply.trim()))
}

fn connect_vsock_retry(vm: &VzVm, port: u32, timeout: Duration) -> Result<VzVsockStream, String> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match vm.vsock_connect(port) {
            Ok(s) => return Ok(s),
            Err(e) => {
                last_err = e.to_string();
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
    Err(format!("vsock connect :{port} timed out: {last_err}"))
}

fn expected_spike1_page(seed: u32, page_idx: usize, page_size: usize) -> Vec<u8> {
    let mut out = vec![0u8; page_size];
    let (chunks, _) = out.as_chunks_mut::<4>();
    for (word_idx, chunk) in chunks.iter_mut().enumerate() {
        let v = seed
            ^ ((page_idx as u32).wrapping_mul(0x9E37_79B9))
            ^ ((word_idx as u32).wrapping_mul(0x85EB_CA6B));
        *chunk = v.to_le_bytes();
    }
    out
}

fn verify_spike1_pages(
    mem: &glyph_vz_bridge::VzGuestMemory,
    ram_base: u64,
    page_size: u64,
    pfns: &[u64],
    seed: u32,
) -> Result<(), String> {
    let mut buf = vec![0u8; page_size as usize];
    for (idx, &pfn) in pfns.iter().enumerate() {
        let gpa = pfn
            .checked_mul(page_size)
            .ok_or_else(|| format!("PFN {pfn:#x} overflow"))?;
        let offset = gpa
            .checked_sub(ram_base)
            .ok_or_else(|| format!("PFN gpa {gpa:#x} below ram_base {ram_base:#x}"))?;
        let off_usize =
            usize::try_from(offset).map_err(|_| format!("offset {offset:#x} exceeds usize"))?;
        mem.read_at(off_usize, &mut buf)
            .map_err(|e| format!("read_at page[{idx}] (gpa={gpa:#x}, off={off_usize:#x}): {e}"))?;
        let expected = expected_spike1_page(seed, idx, page_size as usize);
        if buf != expected {
            return Err(format!(
                "pattern mismatch on page[{idx}] (pfn={pfn:#x}, gpa={gpa:#x}): got {:02x?}, expected {:02x?}",
                &buf[..16],
                &expected[..16]
            ));
        }
    }
    Ok(())
}

fn require_spike_assets(spike_dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let kernel = spike_dir.join("Image");
    let initrd = spike_dir.join("initrd.cpio.gz");
    if !kernel.is_file() {
        return Err(format!(
            "missing spike kernel {} (keep VM images in ~/.local/share/glyph-appbox/, never in git)",
            kernel.display()
        ));
    }
    if !initrd.is_file() {
        return Err(format!(
            "missing spike initrd {} (build m0-spike initrd first)",
            initrd.display()
        ));
    }
    Ok((kernel, initrd))
}

/// Run M0 Spike 1: Driverless whole-RAM `VZGuestMemoryMapping` + `udmabuf` + `compact_memory` +
/// `saveMachineStateToURL` + `restoreMachineStateFromURL`.
pub fn run_spike1(spike_dir: &Path) -> Result<Spike1Report, String> {
    let (kernel, initrd) = require_spike_assets(spike_dir)?;
    let machine_id = load_or_create_machine_id(&spike_dir.join("spike1-machine-id.bin"))?;
    let save_path = spike_dir.join("spike1.vzsave");
    let _ = fs::remove_file(&save_path);

    let serial1 = SerialCapture::new()?;
    let make_cfg = |serial_wr: i32| {
        let mut cfg = LinuxVmConfig::minimal(
            kernel.clone(),
            "console=hvc0 rdinit=/init udmabuf.size_limit_mb=512 quiet",
        );
        cfg.initrd_path = Some(initrd.clone());
        cfg.cpu_count = 2;
        cfg.memory_bytes = 512 * 1024 * 1024;
        cfg.machine_id = Some(machine_id.clone());
        cfg.enable_vsock = true;
        cfg.enable_entropy = true;
        cfg.enable_balloon = true;
        cfg.enable_custom_virtio = true;
        cfg.custom_virtio_device_id = 0x0042;
        cfg.custom_virtio_save_restore = true;
        cfg.serial_write_fd = Some(serial_wr);
        cfg.label = Some("glyph-m0-spike1".to_owned());
        cfg
    };

    let cfg1 = make_cfg(serial1.guest_write_raw_fd());
    let vm1 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg1).map_err(|e| format!("spike1 create_linux: {e}"))?,
    );
    let custom_virtio_attached = vm1.vm.has_custom_virtio_device();
    let save_restore_supported = vm1.vm.save_restore_supported();
    if !custom_virtio_attached {
        return Err("spike1: custom VirtIO device 0x0042 was not created".to_owned());
    }
    if !save_restore_supported {
        return Err("spike1: validateSaveRestoreSupportWithError returned NO".to_owned());
    }

    vm1.vm
        .start()
        .map_err(|e| format!("spike1 start failed: {e}"))?;
    serial1.wait_ready(Duration::from_secs(20))?;

    // Verify real control sideband handshake on :5000.
    let (ctl, _ready) = connect_epoch_with_retry(
        &vm1.vm,
        vec!["spike1".to_owned()],
        None,
        Duration::from_secs(10),
    )
    .map_err(|e| format!("spike1 EpochHello failed: {e}"))?;
    drop(ctl);

    // Pin 64 KiB memfd via udmabuf in guest and retrieve System RAM base + PFNs.
    let pinned_bytes: usize = 64 * 1024;
    let pin_resp: Spike1PinResp = spike_rpc(
        &vm1.vm,
        &serde_json::json!({ "op": "spike1_pin", "size": pinned_bytes }),
    )?;
    if !pin_resp.ok {
        return Err(format!(
            "spike1_pin failed in guest: {:?}\n--- serial ---\n{}",
            pin_resp.error,
            serial1.tail(30)
        ));
    }
    let ram_base = pin_resp.ram_base.ok_or("spike1_pin missing ram_base")?;
    let ram_size = pin_resp.ram_size.ok_or("spike1_pin missing ram_size")?;
    let page_size = pin_resp.page_size.ok_or("spike1_pin missing page_size")?;
    let pfns = pin_resp.pfns.ok_or("spike1_pin missing pfns")?;
    let seed = pin_resp.seed.ok_or("spike1_pin missing seed")?;

    let map_len = usize::try_from(ram_size.min(cfg1.memory_bytes))
        .map_err(|_| "ram_size overflow".to_owned())?;
    let mem1 = vm1
        .vm
        .map_guest_memory(ram_base, map_len)
        .map_err(|e| format!("map_guest_memory({ram_base:#x}, {map_len:#x}) failed: {e}"))?;

    let mut notes = Vec::new();
    verify_spike1_pages(&mem1, ram_base, page_size, &pfns, seed)?;
    let initial_read_match = true;
    notes.push(format!(
        "driverless VZGuestMemoryMapping verified {} pages ({pinned_bytes} B) at ram_base={ram_base:#x}",
        pfns.len()
    ));

    // Trigger guest compact_memory + temporary allocation pressure, then re-read ORIGINAL PFNs.
    let compact_resp: SpikeGenericResp =
        spike_rpc(&vm1.vm, &serde_json::json!({ "op": "spike1_compact" }))?;
    if !compact_resp.ok {
        return Err(format!(
            "spike1_compact failed in guest: {:?}",
            compact_resp.error
        ));
    }
    if let Some(after) = compact_resp.pfns {
        if after != pfns {
            return Err(
                "spike1: guest PFNs moved during compact_memory despite udmabuf pin".to_owned(),
            );
        }
    }
    verify_spike1_pages(&mem1, ram_base, page_size, &pfns, seed)?;
    let post_compact_match = true;
    notes.push("pattern and PFNs survived compact_memory".to_owned());

    // Pause, saveMachineStateToURL, stop VM (must invalidate mem1 per SDK invariant #4).
    vm1.vm.pause().map_err(|e| format!("spike1 pause: {e}"))?;
    let t_save = Instant::now();
    vm1.vm
        .save_state(&save_path)
        .map_err(|e| format!("spike1 save_state: {e}"))?;
    let save_ms = t_save.elapsed().as_millis() as u64;

    vm1.vm.stop().map_err(|e| format!("spike1 stop: {e}"))?;
    let mut probe = [0u8; 16];
    let invalidated_on_stop = matches!(mem1.read_at(0, &mut probe), Err(VzError::InvalidState(_)));
    if !invalidated_on_stop {
        return Err("spike1: VZGuestMemoryMapping was NOT invalidated on VM stop!".to_owned());
    }
    drop(mem1);
    drop(vm1);
    drop(serial1);

    // Restore into a brand-new VzVm, rebuild VZGuestMemoryMapping, and re-verify every byte!
    let serial2 = SerialCapture::new()?;
    let cfg2 = make_cfg(serial2.guest_write_raw_fd());
    let vm2 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg2).map_err(|e| format!("spike1 vm2 create_linux: {e}"))?,
    );
    let t_restore = Instant::now();
    vm2.vm
        .restore_state(&save_path)
        .map_err(|e| format!("spike1 restore_state: {e}"))?;
    vm2.vm.resume().map_err(|e| format!("spike1 resume: {e}"))?;
    let restore_ms = t_restore.elapsed().as_millis() as u64;

    let mem2 = vm2
        .vm
        .map_guest_memory(ram_base, map_len)
        .map_err(|e| format!("spike1 post-restore map_guest_memory failed: {e}"))?;
    verify_spike1_pages(&mem2, ram_base, page_size, &pfns, seed)?;
    let post_restore_match = true;
    notes.push(format!(
        "pattern survived save ({save_ms}ms) + restore ({restore_ms}ms) and fresh EpochHello"
    ));

    // Confirm restored guest responds to fresh EpochHello on :5000.
    let (mut ctl2, _ready2) = connect_epoch_with_retry(
        &vm2.vm,
        vec!["spike1-restored".to_owned()],
        None,
        Duration::from_secs(10),
    )
    .map_err(|e| format!("spike1 post-restore EpochHello failed: {e}"))?;
    let _ = write_message(&mut ctl2, &CtlMessage::Shutdown);
    drop(ctl2);
    drop(mem2);
    drop(vm2);
    let _ = fs::remove_file(&save_path);

    Ok(Spike1Report {
        pass: initial_read_match && post_compact_match && invalidated_on_stop && post_restore_match,
        custom_virtio_attached,
        save_restore_supported,
        ram_base_hex: format!("{ram_base:#x}"),
        ram_size_bytes: ram_size,
        pinned_bytes,
        page_count: pfns.len(),
        initial_read_match,
        post_compact_match,
        invalidated_on_stop,
        post_restore_match,
        save_ms,
        restore_ms,
        notes,
    })
}

/// Run M0 Spike 3: Disk-welded RO `erofs` golden snapshot + post-restore `MountOverlay` across
/// two consecutive restores + corrupted `.vzsave` cold-boot fallback.
pub fn run_spike3(spike_dir: &Path) -> Result<Spike3Report, String> {
    let (kernel, initrd) = require_spike_assets(spike_dir)?;
    let erofs_path = spike_dir.join("spike3-ro.erofs");
    let overlay_path = spike_dir.join("spike3-overlay.img");
    if !erofs_path.is_file() {
        return Err(format!(
            "missing Spike 3 RO erofs image {}",
            erofs_path.display()
        ));
    }
    if !overlay_path.is_file() {
        return Err(format!(
            "missing Spike 3 ext4 overlay image {}",
            overlay_path.display()
        ));
    }

    let machine_id = load_or_create_machine_id(&spike_dir.join("spike3-machine-id.bin"))?;
    let save_path = spike_dir.join("spike3-golden.vzsave");
    let manifest_path = spike_dir.join("spike3-golden.checkpoint.json");
    let _ = fs::remove_file(&save_path);
    let _ = fs::remove_file(&manifest_path);

    let make_cfg = |serial_wr: i32| {
        let mut cfg = LinuxVmConfig::minimal(
            kernel.clone(),
            "console=hvc0 rdinit=/init glyph.spike3=1 quiet",
        );
        cfg.initrd_path = Some(initrd.clone());
        cfg.cpu_count = 2;
        cfg.memory_bytes = 512 * 1024 * 1024;
        cfg.machine_id = Some(machine_id.clone());
        cfg.disks.push(DiskConfig {
            path: erofs_path.clone(),
            read_only: true,
            block_id: Some("rootfs".to_owned()),
        });
        cfg.disks.push(DiskConfig {
            path: overlay_path.clone(),
            read_only: false,
            block_id: Some("overlay".to_owned()),
        });
        cfg.enable_vsock = true;
        cfg.enable_entropy = true;
        cfg.enable_balloon = true;
        cfg.serial_write_fd = Some(serial_wr);
        cfg.label = Some("glyph-m0-spike3".to_owned());
        cfg
    };

    let mut notes = Vec::new();

    // Boot 1: mount ONLY RO erofs in guest (zero RW disk mounted), capture golden.vzsave.
    let serial0 = SerialCapture::new()?;
    let cfg0 = make_cfg(serial0.guest_write_raw_fd());
    let vm0 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg0).map_err(|e| format!("spike3 vm0 create: {e}"))?,
    );
    vm0.vm
        .start()
        .map_err(|e| format!("spike3 vm0 start: {e}"))?;
    serial0.wait_ready(Duration::from_secs(20))?;

    let ro_check: SpikeGenericResp =
        spike_rpc(&vm0.vm, &serde_json::json!({ "op": "spike3_mount_ro" }))?;
    if !ro_check.ok {
        return Err(format!(
            "spike3_mount_ro failed: {:?}\n--- serial ---\n{}",
            ro_check.error,
            serial0.tail(30)
        ));
    }

    let manifest =
        CheckpointManifest::for_linux_golden(&cfg0, &erofs_path, "/dev/vdb", "/mnt/overlay")?;
    validate_save_preconditions(&cfg0, false, &manifest.mode)?;

    vm0.vm
        .pause()
        .map_err(|e| format!("spike3 vm0 pause: {e}"))?;
    let t_save = Instant::now();
    vm0.vm
        .save_state(&save_path)
        .map_err(|e| format!("spike3 golden save_state: {e}"))?;
    let golden_save_ms = t_save.elapsed().as_millis() as u64;
    manifest.save_to(&manifest_path)?;
    drop(vm0);
    drop(serial0);
    notes.push(format!(
        "captured RO-erofs golden snapshot in {golden_save_ms}ms"
    ));

    // Restore #1: restore golden -> EpochHello + MountOverlay -> write run1.txt -> clean umount.
    let nonce1 = format!("nonce-run1-{}", glyph_appbox_ctl::current_unix_ns());
    let serial1 = SerialCapture::new()?;
    let cfg1 = make_cfg(serial1.guest_write_raw_fd());
    let vm1 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg1).map_err(|e| format!("spike3 vm1 create: {e}"))?,
    );
    let t_r1 = Instant::now();
    let out1 = restore_or_cold_boot(&vm1.vm, &save_path, &manifest_path, &cfg1)
        .map_err(|e| format!("spike3 restore1: {e}"))?;
    if out1 != BootOutcome::Restored {
        return Err(format!("spike3 restore1 expected Restored, got {out1:?}"));
    }
    let restore1_ms = t_r1.elapsed().as_millis() as u64;

    let (mut ctl1, _) = connect_epoch_with_retry(
        &vm1.vm,
        vec!["spike3-r1".to_owned()],
        Some(("/dev/vdb", "/mnt/overlay")),
        Duration::from_secs(10),
    )
    .map_err(|e| {
        format!(
            "spike3 restore1 handshake/MountOverlay failed: {e}\n--- guest serial ---\n{}",
            serial1.tail(40)
        )
    })?;

    let w1: SpikeGenericResp = spike_rpc(
        &vm1.vm,
        &serde_json::json!({ "op": "spike3_write_check", "phase": 1, "nonce1": nonce1 }),
    )?;
    if !w1.ok {
        return Err(format!(
            "spike3 phase1 write failed: {:?}\n--- serial ---\n{}",
            w1.error,
            serial1.tail(30)
        ));
    }
    let _ = write_message(&mut ctl1, &CtlMessage::Shutdown);
    drop(ctl1);
    drop(vm1);
    drop(serial1);

    // Restore #2 from the EXACT SAME golden.vzsave: verify run1 persisted & write run2 + check dmesg!
    let nonce2 = format!("nonce-run2-{}", glyph_appbox_ctl::current_unix_ns());
    let serial2 = SerialCapture::new()?;
    let cfg2 = make_cfg(serial2.guest_write_raw_fd());
    let vm2 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg2).map_err(|e| format!("spike3 vm2 create: {e}"))?,
    );
    let t_r2 = Instant::now();
    let out2 = restore_or_cold_boot(&vm2.vm, &save_path, &manifest_path, &cfg2)
        .map_err(|e| format!("spike3 restore2: {e}"))?;
    if out2 != BootOutcome::Restored {
        return Err(format!("spike3 restore2 expected Restored, got {out2:?}"));
    }
    let restore2_ms = t_r2.elapsed().as_millis() as u64;

    let (mut ctl2, _) = connect_epoch_with_retry(
        &vm2.vm,
        vec!["spike3-r2".to_owned()],
        Some(("/dev/vdb", "/mnt/overlay")),
        Duration::from_secs(10),
    )
    .map_err(|e| {
        format!(
            "spike3 restore2 handshake/MountOverlay failed: {e}\n--- guest serial ---\n{}",
            serial2.tail(40)
        )
    })?;

    let w2: SpikeGenericResp = spike_rpc(
        &vm2.vm,
        &serde_json::json!({
            "op": "spike3_write_check",
            "phase": 2,
            "nonce1": nonce1,
            "nonce2": nonce2
        }),
    )?;
    if !w2.ok {
        return Err(format!(
            "spike3 phase2 verify failed: {:?}\n--- serial ---\n{}",
            w2.error,
            serial2.tail(30)
        ));
    }
    let run1_persisted_across_restore = w2.run1_ok.unwrap_or(false);
    let run2_written_cleanly = w2.run2_ok.unwrap_or(false);
    let dmesg_clean = w2.dmesg_clean.unwrap_or(false);
    if let Some(d) = w2.detail {
        notes.push(d);
    }
    let _ = write_message(&mut ctl2, &CtlMessage::Shutdown);
    drop(ctl2);
    drop(vm2);
    drop(serial2);

    // Corrupt .vzsave and verify restore_or_cold_boot catches VZErrorRestore and falls back cleanly.
    fs::write(&save_path, b"corrupted-vzsave-bytes-for-fallback-test")
        .map_err(|e| format!("write corrupt save: {e}"))?;
    let serial3 = SerialCapture::new()?;
    let cfg3 = make_cfg(serial3.guest_write_raw_fd());
    let vm3 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg3).map_err(|e| format!("spike3 vm3 create: {e}"))?,
    );
    let out3 = restore_or_cold_boot(&vm3.vm, &save_path, &manifest_path, &cfg3)
        .map_err(|e| format!("spike3 corrupt fallback: {e}"))?;
    let corrupt_save_fell_back_to_cold_boot = matches!(out3, BootOutcome::ColdBoot { .. })
        && !save_path.exists()
        && !manifest_path.exists();
    if corrupt_save_fell_back_to_cold_boot {
        serial3.wait_ready(Duration::from_secs(20))?;
        notes.push(
            "corrupt .vzsave triggered VZErrorRestore cold-boot fallback and purged stale file"
                .to_owned(),
        );
    }
    drop(vm3);
    drop(serial3);

    Ok(Spike3Report {
        pass: run1_persisted_across_restore
            && run2_written_cleanly
            && dmesg_clean
            && corrupt_save_fell_back_to_cold_boot,
        golden_save_ms,
        restore1_ms,
        restore2_ms,
        run1_persisted_across_restore,
        run2_written_cleanly,
        dmesg_clean,
        corrupt_save_fell_back_to_cold_boot,
        notes,
    })
}

/// Run M0 Spike 4: Measure real cold boot latency, warm restore latency, and real
/// `glyph-port::remote` v2 `TileBatch` throughput over `AF_VSOCK :5001` at 1440p and 4K.
pub fn run_spike4(spike_dir: &Path) -> Result<Spike4Report, String> {
    let (kernel, initrd) = require_spike_assets(spike_dir)?;
    let machine_id = load_or_create_machine_id(&spike_dir.join("spike4-machine-id.bin"))?;
    let save_path = spike_dir.join("spike4-golden.vzsave");
    let _ = fs::remove_file(&save_path);

    let make_cfg = |serial_wr: i32| {
        let mut cfg = LinuxVmConfig::minimal(kernel.clone(), "console=hvc0 rdinit=/init quiet");
        cfg.initrd_path = Some(initrd.clone());
        cfg.cpu_count = 4;
        cfg.memory_bytes = 1024 * 1024 * 1024;
        cfg.machine_id = Some(machine_id.clone());
        cfg.enable_vsock = true;
        cfg.enable_entropy = true;
        cfg.enable_balloon = true;
        cfg.serial_write_fd = Some(serial_wr);
        cfg.label = Some("glyph-m0-spike4".to_owned());
        cfg
    };

    // 1. Measure cold boot -> GuestReady on :5000.
    let serial1 = SerialCapture::new()?;
    let cfg1 = make_cfg(serial1.guest_write_raw_fd());
    let vm1 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg1).map_err(|e| format!("spike4 vm1 create: {e}"))?,
    );
    let t_cold = Instant::now();
    vm1.vm.start().map_err(|e| format!("spike4 start: {e}"))?;
    serial1.wait_ready(Duration::from_secs(20))?;
    let (ctl1, _) = connect_epoch_with_retry(
        &vm1.vm,
        vec!["spike4-cold".to_owned()],
        None,
        Duration::from_secs(10),
    )
    .map_err(|e| format!("spike4 cold EpochHello: {e}"))?;
    let cold_boot_to_ready_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    drop(ctl1);

    // Save warm state right here so we also measure warm restore -> GuestReady.
    vm1.vm.pause().map_err(|e| format!("spike4 pause: {e}"))?;
    vm1.vm
        .save_state(&save_path)
        .map_err(|e| format!("spike4 save_state: {e}"))?;
    vm1.vm.resume().map_err(|e| format!("spike4 resume: {e}"))?;

    // 2. Measure real glyph-port::remote v2 TileBatch throughput over AF_VSOCK :5001.
    let rx = vm1
        .vm
        .vsock_listen(REMOTE_STREAM_VSOCK_PORT)
        .map_err(|e| format!("spike4 vsock_listen :{REMOTE_STREAM_VSOCK_PORT}: {e}"))?;

    let bench_cases = [
        ("1440p_raw_full", 2560u32, 1440u32, 12u32, "raw"),
        (
            "1440p_dirty_tile_256x256",
            2560u32,
            1440u32,
            60u32,
            "dirty256",
        ),
        ("4k_raw_full", 3840u32, 2160u32, 6u32, "raw"),
    ];

    let mut profiles = Vec::with_capacity(bench_cases.len());
    for (name, width, height, frames, mode) in bench_cases {
        let resp: SpikeGenericResp = spike_rpc(
            &vm1.vm,
            &serde_json::json!({
                "op": "spike4_stream",
                "port": REMOTE_STREAM_VSOCK_PORT,
                "width": width,
                "height": height,
                "frames": frames,
                "mode": mode,
            }),
        )?;
        if !resp.ok {
            return Err(format!("spike4_stream {name} failed: {:?}", resp.error));
        }

        let mut stream = rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| format!("spike4 waiting for guest :5001 stream ({name}): {e}"))?;

        let mut reader = CountingReader::new(&mut stream);
        let t0 = Instant::now();
        let mut received_frames = 0u32;
        let mut total_decoded_bytes = 0u64;
        loop {
            match read_packet(&mut reader) {
                Ok(RemotePacket::Hello { .. }) => {}
                Ok(RemotePacket::TileBatch(batch)) => {
                    let decoded = decode_tile_batch(batch, MAX_RING_DIM)
                        .map_err(|e| format!("spike4 decode_tile_batch ({name}): {e}"))?;
                    for rect in &decoded.rects {
                        total_decoded_bytes += rect.data.len() as u64;
                    }
                    received_frames += 1;
                }
                Ok(RemotePacket::Close) => break,
                Ok(_) => {}
                Err(e) => {
                    return Err(format!(
                        "spike4 read_packet ({name}, after {received_frames}/{frames} frames): {e}"
                    ));
                }
            }
        }
        let elapsed_s = t0.elapsed().as_secs_f64();
        if received_frames != frames {
            return Err(format!(
                "spike4 {name}: expected {frames} frames, decoded {received_frames}"
            ));
        }
        let total_wire_bytes = reader.bytes_read();
        let throughput_mib_per_s = (total_decoded_bytes as f64 / (1024.0 * 1024.0)) / elapsed_s;
        let wire_mib_per_s = (total_wire_bytes as f64 / (1024.0 * 1024.0)) / elapsed_s;
        let elapsed_ms = elapsed_s * 1000.0;
        let avg_frame_ms = elapsed_ms / f64::from(frames);
        let fps = f64::from(frames) / elapsed_s;

        profiles.push(Spike4ProfileMetrics {
            name: name.to_owned(),
            width,
            height,
            frames,
            total_decoded_bytes,
            total_wire_bytes,
            elapsed_ms,
            throughput_mib_per_s,
            wire_mib_per_s,
            avg_frame_ms,
            fps,
        });
    }

    let _ = vm1.vm.vsock_unlisten(REMOTE_STREAM_VSOCK_PORT);
    drop(vm1);
    drop(serial1);

    // 3. Measure warm golden restore -> GuestReady on :5000.
    let serial2 = SerialCapture::new()?;
    let cfg2 = make_cfg(serial2.guest_write_raw_fd());
    let vm2 = SpikeVmGuard::new(
        VzVm::create_linux(&cfg2).map_err(|e| format!("spike4 vm2 create: {e}"))?,
    );
    let t_warm = Instant::now();
    vm2.vm
        .restore_state(&save_path)
        .map_err(|e| format!("spike4 warm restore: {e}"))?;
    vm2.vm
        .resume()
        .map_err(|e| format!("spike4 warm resume: {e}"))?;
    let (mut ctl2, _) = connect_epoch_with_retry(
        &vm2.vm,
        vec!["spike4-warm".to_owned()],
        None,
        Duration::from_secs(10),
    )
    .map_err(|e| format!("spike4 warm EpochHello: {e}"))?;
    let warm_restore_to_ready_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    let _ = write_message(&mut ctl2, &CtlMessage::Shutdown);
    drop(ctl2);
    drop(vm2);
    drop(serial2);
    let _ = fs::remove_file(&save_path);

    let notes = vec![
        "All TileBatch frames parsed with production glyph_port::remote::read_packet + decode_tile_batch".to_owned(),
    ];

    let pass = cold_boot_to_ready_ms > 0.0
        && warm_restore_to_ready_ms > 0.0
        && profiles.len() == 3
        && profiles.iter().all(|p| p.fps > 0.0);
    Ok(Spike4Report {
        pass,
        cold_boot_to_ready_ms,
        warm_restore_to_ready_ms,
        profiles,
        notes,
    })
}

struct CountingReader<'a, R: Read> {
    inner: &'a mut R,
    bytes: u64,
}

impl<'a, R: Read> CountingReader<'a, R> {
    fn new(inner: &'a mut R) -> Self {
        Self { inner, bytes: 0 }
    }

    fn bytes_read(&self) -> u64 {
        self.bytes
    }
}

impl<R: Read> Read for CountingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }
}
