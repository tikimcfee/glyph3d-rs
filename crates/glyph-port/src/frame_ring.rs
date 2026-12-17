//! Cross-platform out-of-process `SurfacePort` using a lock-free 3-slot SHM ring
//! (`FREE / WRITING / READY / HELD`) + Unix-socket control channel.
//!
//! Producers allocate a private `0o600` ring file via [`FrameRingWriter`] (or the high-level
//! [`SurfacePortClient`]) and signal frame availability over a newline-delimited JSON
//! Unix socket hosted by [`SurfacePortServer`]. The 128-byte header carries immutable
//! geometry (`0..32`) and an atomic-only `RingControl` block (`32..80`), while pixel slots
//! are transferred via `pread`/`pwrite` and header loads are protected by a chaining `SIGBUS`
//! guard so a truncated or hostile ring file can never crash or trigger UB in the compositor.

use std::cell::{Cell, UnsafeCell};
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use glyph_wm::{SurfaceId, WindowConfigure};
use local_sock::{
    check_socket_parent, current_euid, ensure_socket_dir, run_accept_loop, verify_peer_uid,
    AcceptConfig, AcceptHandler, AcceptLoopHandle, BindOptions, BoundSocket, ClientSlotGuard,
};
use memmap2::{MmapMut, MmapOptions};
use serde::{Deserialize, Serialize};

use crate::control::encode_line;
use crate::gpu_handle::GpuSurfaceHandle;
use crate::surface::{PixelFormat, PixelFrame, SurfaceInput, SurfaceMeta, PROTOCOL_VERSION};

/// Number of frame slots in a triple-buffered SHM frame ring.
pub const RING_SLOTS: usize = 3;

/// Maximum pixel dimensions accepted from an external ring producer.
pub const MAX_RING_DIM: u32 = 4096;

/// Magic bytes at the start of every SHM frame ring header (`"G3FR"`).
pub const RING_MAGIC: [u8; 4] = *b"G3FR";

/// SHM frame ring binary header version (v2: split immutable header + atomic-only control + per-slot serials).
pub const RING_VERSION: u32 = 2;

/// Fixed size of the SHM ring header in bytes.
pub const RING_HEADER_BYTES: usize = 128;

/// Byte offset of the atomic-only [`RingControl`] block inside the header.
const RING_CONTROL_OFFSET: usize = 32;

/// Maximum single JSON line accepted on the SurfacePort control socket (64 KiB).
pub const MAX_SURFACE_PORT_LINE_BYTES: usize = 64 * 1024;

/// Maximum concurrent external producers accepted by [`SurfacePortServer`].
pub const MAX_CONCURRENT_PRODUCERS: usize = 32;

const DEFAULT_SURFACE_ID_START: u64 = 1_000_000;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_QUEUE_CAP: usize = 256;
const MAX_QUEUED_CONTROL_EVENTS: usize = 4096;
const MAX_SLOT_BYTES: u64 = (MAX_RING_DIM as u64) * (MAX_RING_DIM as u64) * 4;
/// Maximum serial representable in `latest_packed` (`serial << 2 | slot`).
const MAX_PACKED_SERIAL: u64 = u64::MAX >> 2;

mod sigbus_guard {
    use super::*;

    static PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);
    static INSTALL: Once = Once::new();

    struct SavedAction(UnsafeCell<libc::sigaction>);
    // SAFETY: written once inside `INSTALL.call_once` before installing our handler, then read-only.
    unsafe impl Sync for SavedAction {}

    static OLD_ACTION: SavedAction = SavedAction(UnsafeCell::new(
        // SAFETY: all-zero `libc::sigaction` is a valid placeholder overwritten before read.
        unsafe { std::mem::zeroed() },
    ));

    thread_local! {
        static GUARD_LO: Cell<usize> = const { Cell::new(0) };
        static GUARD_HI: Cell<usize> = const { Cell::new(0) };
        static FAULTED: Cell<bool> = const { Cell::new(false) };
    }

    extern "C" fn on_sigbus(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        let addr = if info.is_null() {
            0
        } else {
            // SAFETY: `info` was checked non-null and is a valid `siginfo_t` from `SA_SIGINFO`.
            unsafe { (*info).si_addr() as usize }
        };
        let (lo, hi) = (GUARD_LO.with(|c| c.get()), GUARD_HI.with(|c| c.get()));
        if lo != 0 && addr >= lo && addr < hi {
            let ps = PAGE_SIZE.load(Ordering::Relaxed);
            let page = addr & !(ps - 1);
            // SAFETY: replaces only the faulting page inside the mapping guarded by this thread
            // with an anonymous zeroed read-write page so atomic ops complete cleanly and we
            // report an error immediately after returning.
            let r = unsafe {
                libc::mmap(
                    page as *mut libc::c_void,
                    ps,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_FIXED | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            if r as usize == page {
                FAULTED.with(|c| c.set(true));
                return;
            }
        }
        // Not inside our guard: chain to previous handler or restore SIG_DFL/SIG_IGN.
        // SAFETY: `OLD_ACTION` was initialized once in `install()` before this handler ran.
        let old = unsafe { *OLD_ACTION.0.get() };
        let handler = old.sa_sigaction;
        if handler != libc::SIG_DFL && handler != libc::SIG_IGN {
            if (old.sa_flags & libc::SA_SIGINFO) != 0 {
                // SAFETY: previous action had `SA_SIGINFO`.
                let prev: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                    unsafe { std::mem::transmute(handler) };
                prev(sig, info, ctx);
                return;
            }
            // SAFETY: previous action was a 1-arg signal handler.
            let prev: extern "C" fn(libc::c_int) = unsafe { std::mem::transmute(handler) };
            prev(sig);
            return;
        }
        // SAFETY: restores the saved SIG_DFL/SIG_IGN disposition.
        unsafe { libc::sigaction(sig, &old, std::ptr::null_mut()) };
    }

    pub(super) fn install() {
        INSTALL.call_once(|| {
            // SAFETY: `_SC_PAGESIZE` is a valid POSIX sysconf query.
            let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if ps > 0 {
                let ps_u = ps as usize;
                if ps_u.is_power_of_two() && ps_u >= 4096 {
                    PAGE_SIZE.store(ps_u, Ordering::Relaxed);
                }
            }
            // SAFETY: zero-initialized `sigaction` with valid `sa_sigaction` and flags.
            let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
            act.sa_sigaction = on_sigbus
                as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
                as usize;
            act.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
            // SAFETY: `act` is a live `sigaction` struct; `OLD_ACTION` is written once here before returning.
            unsafe {
                libc::sigemptyset(&mut act.sa_mask);
                libc::sigaction(libc::SIGBUS, &act, OLD_ACTION.0.get());
            }
        });
    }

    /// Execute `f` while guarding `[base, base + len)` against `SIGBUS`.
    /// Returns `Err(())` if a `SIGBUS` faulted inside the guarded range.
    pub(super) fn guard<T>(base: *const u8, len: usize, f: impl FnOnce() -> T) -> Result<T, ()> {
        use std::sync::atomic::compiler_fence;
        install();
        let lo = base as usize;
        let hi = lo.saturating_add(len);
        // SAFETY: `GUARD_LO` is a thread-local `Cell`; volatile store keeps it visible to `on_sigbus`.
        GUARD_LO.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), lo) });
        // SAFETY: `GUARD_HI` is a thread-local `Cell`; volatile store keeps it visible to `on_sigbus`.
        GUARD_HI.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), hi) });
        // SAFETY: `FAULTED` is a thread-local `Cell`; volatile store resets the flag before guarded access.
        FAULTED.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), false) });
        compiler_fence(Ordering::SeqCst);
        let out = f();
        compiler_fence(Ordering::SeqCst);
        // SAFETY: `GUARD_LO` is a thread-local `Cell`; volatile store clears the guard range.
        GUARD_LO.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), 0) });
        // SAFETY: `GUARD_HI` is a thread-local `Cell`; volatile store clears the guard range.
        GUARD_HI.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), 0) });
        // SAFETY: `FAULTED` is a thread-local `Cell`; volatile load observes writes from `on_sigbus`.
        if FAULTED.with(|c| unsafe { std::ptr::read_volatile(c.as_ptr()) }) {
            Err(())
        } else {
            Ok(out)
        }
    }
}

/// Lock-free state of one slot in the shared-memory ring.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingSlotState {
    Free = 0,
    Writing = 1,
    Ready = 2,
    Held = 3,
}

impl RingSlotState {
    fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Free),
            1 => Some(Self::Writing),
            2 => Some(Self::Ready),
            3 => Some(Self::Held),
            _ => None,
        }
    }
}

/// Atomic-only shared-memory control block mapped at byte offset [`RING_CONTROL_OFFSET`].
///
/// Every field is an atomic integer (`UnsafeCell`-backed), so obtaining `&RingControl` over
/// `MAP_SHARED` memory never aliases non-atomic bytes modified by another process.
#[repr(C)]
struct RingControl {
    /// Atomically packed `(serial << 2) | (slot & 0x3)`. Zero means no frame published yet.
    latest_packed: AtomicU64,
    /// Per-slot monotonic frame serial written before transitioning the slot to `Ready`.
    slot_serials: [AtomicU64; RING_SLOTS],
    /// Per-slot lock-free state (`RingSlotState`).
    slot_states: [AtomicU32; RING_SLOTS],
    _pad: AtomicU32,
}

const _: () =
    assert!(RING_CONTROL_OFFSET + std::mem::size_of::<RingControl>() <= RING_HEADER_BYTES);
const _: () = assert!(RING_CONTROL_OFFSET.is_multiple_of(std::mem::align_of::<RingControl>()));

fn pack_latest(serial: u64, slot: usize) -> u64 {
    let clamped = serial.min(MAX_PACKED_SERIAL);
    (clamped << 2) | ((slot as u64) & 0x3)
}

fn unpack_latest(packed: u64) -> Option<(u64, usize)> {
    let serial = packed >> 2;
    if serial == 0 {
        return None;
    }
    let slot = (packed & 0x3) as usize;
    (slot < RING_SLOTS).then_some((serial, slot))
}

/// Stage's default `ControlPort` socket for group `group`: `control-<group>.sock` inside the
/// private runtime directory (characters outside `[A-Za-z0-9._-]` become `_`, empty defaults to
/// `"default"`).
pub fn default_control_socket(group: &str) -> Result<PathBuf, String> {
    let trimmed = group.trim();
    let raw = if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    };
    let name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    private_runtime_dir().map(|dir| dir.join(format!("control-{name}.sock")))
}

/// Private `0o700` directory owned by the current user for ring files and default sockets.
pub fn private_runtime_dir() -> Result<PathBuf, String> {
    let uid = current_euid();
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(base) => PathBuf::from(base).join("glyph-stage"),
        None => PathBuf::from(format!("/tmp/glyph-stage-uid-{uid}")),
    };
    ensure_socket_dir(&dir, uid)
        .map_err(|e| format!("refusing unsafe runtime dir {}: {e}", dir.display()))?;
    Ok(dir)
}

fn verify_private_regular_file(path: &Path, fd_meta: &std::fs::Metadata) -> Result<(), String> {
    if !fd_meta.file_type().is_file() {
        return Err(format!(
            "ring path {} is not a regular file",
            path.display()
        ));
    }
    let uid = current_euid();
    if fd_meta.uid() != uid {
        return Err(format!(
            "refusing ring file {} owned by uid {} (expected {uid})",
            path.display(),
            fd_meta.uid()
        ));
    }
    if fd_meta.nlink() != 1 {
        return Err(format!(
            "refusing ring file {} with unexpected link count {}",
            path.display(),
            fd_meta.nlink()
        ));
    }
    if (fd_meta.permissions().mode() & 0o077) != 0 {
        return Err(format!(
            "refusing ring file {} with group/other permissions {:o}",
            path.display(),
            fd_meta.permissions().mode() & 0o777
        ));
    }
    Ok(())
}

fn unlink_if_same_inode(path: &Path, expected: (u64, u64)) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if (meta.dev(), meta.ino()) == expected {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn encode_pixel_format(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Rgba8 => 0,
        PixelFormat::Bgra8 => 1,
        PixelFormat::Xrgb8 => 2,
    }
}

fn decode_pixel_format(raw: u32) -> Result<PixelFormat, String> {
    match raw {
        0 => Ok(PixelFormat::Rgba8),
        1 => Ok(PixelFormat::Bgra8),
        2 => Ok(PixelFormat::Xrgb8),
        other => Err(format!("unsupported ring pixel format code {other}")),
    }
}

fn validate_dims(width: u32, height: u32) -> Result<(u32, u64, usize), String> {
    if width == 0 || width > MAX_RING_DIM {
        return Err(format!(
            "ring width {width} out of range 1..={MAX_RING_DIM}"
        ));
    }
    if height == 0 || height > MAX_RING_DIM {
        return Err(format!(
            "ring height {height} out of range 1..={MAX_RING_DIM}"
        ));
    }
    let stride = width
        .checked_mul(4)
        .ok_or_else(|| "ring stride overflow".to_owned())?;
    let slot_bytes = u64::from(stride)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "ring slot_bytes overflow".to_owned())?;
    let total_bytes = (RING_HEADER_BYTES as u64)
        .checked_add(
            slot_bytes
                .checked_mul(RING_SLOTS as u64)
                .ok_or_else(|| "ring total bytes overflow".to_owned())?,
        )
        .ok_or_else(|| "ring total bytes overflow".to_owned())?;
    let total_usize =
        usize::try_from(total_bytes).map_err(|_| "ring total bytes exceeds usize".to_owned())?;
    Ok((stride, slot_bytes, total_usize))
}

/// Producer side of a lock-free 3-slot SHM pixel frame ring.
///
/// Maps only the 128-byte header page (for atomic `RingControl`) and writes pixel slots
/// via `pwrite` (`FileExt::write_all_at`), eliminating `MAP_SHARED` pixel aliasing.
pub struct FrameRingWriter {
    path: PathBuf,
    inode: (u64, u64),
    file: File,
    width: u32,
    height: u32,
    stride: u32,
    format: PixelFormat,
    slot_bytes: usize,
    control_mmap: MmapMut,
    next_slot: usize,
    serial: u64,
}

impl FrameRingWriter {
    /// Atomically create (`O_CREAT | O_EXCL | O_NOFOLLOW`, mode `0o600`) a fresh 3-slot SHM
    /// ring file at `path`.
    pub fn create(
        path: impl AsRef<Path>,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let (stride, slot_bytes_u64, total_bytes) = validate_dims(width, height)?;

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("failed creating ring file {}: {e}", path.display()))?;

        let fd_meta = file
            .metadata()
            .map_err(|e| format!("failed stat on ring file {}: {e}", path.display()))?;
        verify_private_regular_file(&path, &fd_meta)?;
        let inode = (fd_meta.dev(), fd_meta.ino());

        let init_res = (|| -> Result<MmapMut, String> {
            file.set_len(total_bytes as u64)
                .map_err(|e| format!("failed sizing ring file {}: {e}", path.display()))?;

            let mut hdr_bytes = [0u8; RING_HEADER_BYTES];
            hdr_bytes[0..4].copy_from_slice(&RING_MAGIC);
            hdr_bytes[4..8].copy_from_slice(&RING_VERSION.to_ne_bytes());
            hdr_bytes[8..12].copy_from_slice(&width.to_ne_bytes());
            hdr_bytes[12..16].copy_from_slice(&height.to_ne_bytes());
            hdr_bytes[16..20].copy_from_slice(&stride.to_ne_bytes());
            hdr_bytes[20..24].copy_from_slice(&encode_pixel_format(format).to_ne_bytes());
            hdr_bytes[24..32].copy_from_slice(&slot_bytes_u64.to_ne_bytes());
            file.write_all(&hdr_bytes)
                .map_err(|e| format!("failed writing ring header {}: {e}", path.display()))?;

            // SAFETY: `file` is our freshly created `0o600` regular file sized to `total_bytes >= RING_HEADER_BYTES`.
            // Only the 128-byte header is mapped, and after init only atomic fields inside `RingControl`
            // (at offset `RING_CONTROL_OFFSET`) are accessed through the mapping.
            let control_mmap = unsafe {
                MmapOptions::new()
                    .len(RING_HEADER_BYTES)
                    .map_mut(&file)
                    .map_err(|e| format!("failed mmap of ring control {}: {e}", path.display()))?
            };
            let ctrl_addr = control_mmap.as_ptr() as usize + RING_CONTROL_OFFSET;
            if !ctrl_addr.is_multiple_of(std::mem::align_of::<RingControl>()) {
                return Err("ring mmap control pointer is not aligned for RingControl".to_owned());
            }
            Ok(control_mmap)
        })();

        let control_mmap = match init_res {
            Ok(m) => m,
            Err(e) => {
                unlink_if_same_inode(&path, inode);
                return Err(e);
            }
        };

        std::sync::atomic::fence(Ordering::Release);

        Ok(Self {
            path,
            inode,
            file,
            width,
            height,
            stride,
            format,
            slot_bytes: slot_bytes_u64 as usize,
            control_mmap,
            next_slot: 0,
            serial: 0,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn inode(&self) -> (u64, u64) {
        self.inode
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub fn stride(&self) -> u32 {
        self.stride
    }

    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    #[must_use]
    pub fn slot_bytes(&self) -> usize {
        self.slot_bytes
    }

    #[must_use]
    pub fn latest_serial(&self) -> u64 {
        unpack_latest(self.control().latest_packed.load(Ordering::Acquire))
            .map_or(0, |(serial, _)| serial)
    }

    #[must_use]
    pub fn slot_state(&self, slot: usize) -> Option<RingSlotState> {
        if slot >= RING_SLOTS {
            return None;
        }
        RingSlotState::from_u32(self.control().slot_states[slot].load(Ordering::Acquire))
    }

    fn control(&self) -> &RingControl {
        // SAFETY: `self.control_mmap` has length `RING_HEADER_BYTES`, `RING_CONTROL_OFFSET +
        // size_of::<RingControl>() <= RING_HEADER_BYTES`, alignment was verified in `create()`,
        // and `RingControl` contains exclusively `Atomic*` fields.
        unsafe {
            &*self
                .control_mmap
                .as_ptr()
                .add(RING_CONTROL_OFFSET)
                .cast::<RingControl>()
        }
    }

    fn acquire_slot(&mut self) -> Result<usize, String> {
        let ctrl = self.control();
        for _ in 0..8 {
            // Pass 1: claim any Free slot in round-robin order.
            for i in 0..RING_SLOTS {
                let idx = (self.next_slot + i) % RING_SLOTS;
                if ctrl.slot_states[idx]
                    .compare_exchange(
                        RingSlotState::Free as u32,
                        RingSlotState::Writing as u32,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    self.next_slot = (idx + 1) % RING_SLOTS;
                    return Ok(idx);
                }
            }

            // Pass 2: display-mode overwrite — reclaim a stale Ready slot that is not latest_slot
            // so a slow consumer still sees an intact latest frame.
            let latest = unpack_latest(ctrl.latest_packed.load(Ordering::Acquire))
                .map_or(usize::MAX, |(_, slot)| slot);
            for i in 0..RING_SLOTS {
                let idx = (self.next_slot + i) % RING_SLOTS;
                if idx == latest {
                    continue;
                }
                if ctrl.slot_states[idx]
                    .compare_exchange(
                        RingSlotState::Ready as u32,
                        RingSlotState::Writing as u32,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    self.next_slot = (idx + 1) % RING_SLOTS;
                    return Ok(idx);
                }
            }

            // Pass 3: if latest_slot is the only non-Held Ready slot, reclaim it.
            if latest < RING_SLOTS
                && ctrl.slot_states[latest]
                    .compare_exchange(
                        RingSlotState::Ready as u32,
                        RingSlotState::Writing as u32,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                self.next_slot = (latest + 1) % RING_SLOTS;
                return Ok(latest);
            }

            std::hint::spin_loop();
        }
        Err("all frame ring slots are currently held".to_owned())
    }

    /// Write one frame into an available slot and publish it lock-free.
    ///
    /// Returns `(slot_index, serial)`.
    pub fn write_frame(&mut self, pixels: &[u8]) -> Result<(usize, u64), String> {
        if pixels.len() != self.slot_bytes {
            return Err(format!(
                "pixel buffer size {} does not match ring slot size {}",
                pixels.len(),
                self.slot_bytes
            ));
        }

        let slot = self.acquire_slot()?;
        let offset = (RING_HEADER_BYTES + slot * self.slot_bytes) as u64;
        if let Err(e) = self.file.write_all_at(pixels, offset) {
            self.control().slot_states[slot].store(RingSlotState::Free as u32, Ordering::Release);
            return Err(format!("failed writing ring slot {slot}: {e}"));
        }

        self.serial = self.serial.saturating_add(1).min(MAX_PACKED_SERIAL);
        let serial = self.serial;
        let ctrl = self.control();
        ctrl.slot_serials[slot].store(serial, Ordering::Release);
        ctrl.slot_states[slot].store(RingSlotState::Ready as u32, Ordering::Release);
        ctrl.latest_packed
            .store(pack_latest(serial, slot), Ordering::Release);
        Ok((slot, serial))
    }
}

/// Consumer side of a lock-free 3-slot SHM pixel frame ring.
///
/// Maps only the 128-byte header page (guarded against `SIGBUS`) for atomic `RingControl`,
/// and reads pixel payloads via `pread` (`FileExt::read_exact_at`).
pub struct FrameRingReader {
    file: File,
    width: u32,
    height: u32,
    stride: u32,
    format: PixelFormat,
    slot_bytes: usize,
    control_mmap: MmapMut,
    poisoned: AtomicBool,
}

impl FrameRingReader {
    /// Open and validate an existing private regular SHM ring file at `path`.
    ///
    /// Uses `O_NOFOLLOW | O_NONBLOCK`, checks owner UID, link count `== 1`, mode `0o600`,
    /// bad magic/version, oversized dimensions, invalid strides, and truncated files before mapping.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let file: File = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("failed opening ring file {}: {e}", path.display()))?;

        let fd_meta = file
            .metadata()
            .map_err(|e| format!("failed fstat on ring file {}: {e}", path.display()))?;
        verify_private_regular_file(path, &fd_meta)?;

        let file_len = fd_meta.len();
        if file_len < RING_HEADER_BYTES as u64 {
            return Err(format!(
                "ring file {} too small ({file_len} bytes, need at least {RING_HEADER_BYTES})",
                path.display()
            ));
        }

        let mut raw_hdr = [0u8; 32];
        file.read_exact_at(&mut raw_hdr, 0)
            .map_err(|e| format!("failed reading ring header {}: {e}", path.display()))?;

        if raw_hdr[0..4] != RING_MAGIC {
            return Err(format!(
                "invalid ring magic in {} (expected {:?})",
                path.display(),
                RING_MAGIC
            ));
        }
        let version = u32::from_ne_bytes(raw_hdr[4..8].try_into().unwrap_or([0; 4]));
        if version != RING_VERSION {
            return Err(format!(
                "unsupported ring version {version} (expected {RING_VERSION})"
            ));
        }
        let width = u32::from_ne_bytes(raw_hdr[8..12].try_into().unwrap_or([0; 4]));
        let height = u32::from_ne_bytes(raw_hdr[12..16].try_into().unwrap_or([0; 4]));
        let stride = u32::from_ne_bytes(raw_hdr[16..20].try_into().unwrap_or([0; 4]));
        let format_raw = u32::from_ne_bytes(raw_hdr[20..24].try_into().unwrap_or([0; 4]));
        let slot_bytes = u64::from_ne_bytes(raw_hdr[24..32].try_into().unwrap_or([0; 8]));

        if width == 0 || width > MAX_RING_DIM || height == 0 || height > MAX_RING_DIM {
            return Err(format!(
                "ring dimensions {width}x{height} out of range 1..={MAX_RING_DIM}"
            ));
        }
        let format = decode_pixel_format(format_raw)?;
        let min_stride = width
            .checked_mul(4)
            .ok_or_else(|| "ring width*4 overflow".to_owned())?;
        let max_stride = MAX_RING_DIM * 4;
        if stride < min_stride || stride > max_stride {
            return Err(format!(
                "ring stride {stride} out of range {min_stride}..={max_stride}"
            ));
        }
        let expected_slot_bytes = u64::from(stride)
            .checked_mul(u64::from(height))
            .ok_or_else(|| "ring slot_bytes overflow".to_owned())?;
        if slot_bytes != expected_slot_bytes || slot_bytes > MAX_SLOT_BYTES {
            return Err(format!(
                "ring slot_bytes {slot_bytes} invalid (expected {expected_slot_bytes})"
            ));
        }
        let expected_total = (RING_HEADER_BYTES as u64)
            .checked_add(
                slot_bytes
                    .checked_mul(RING_SLOTS as u64)
                    .ok_or_else(|| "ring total bytes overflow".to_owned())?,
            )
            .ok_or_else(|| "ring total bytes overflow".to_owned())?;
        if file_len < expected_total {
            return Err(format!(
                "ring file {} truncated ({file_len} < {expected_total})",
                path.display()
            ));
        }

        sigbus_guard::install();
        // SAFETY: `file` was verified via `fstat` to be a private regular file of length
        // `>= expected_total >= RING_HEADER_BYTES`. Only the 128-byte header is mapped, and
        // every access through it runs inside `with_control` (SIGBUS-guarded, atomic-only).
        let control_mmap = unsafe {
            MmapOptions::new()
                .len(RING_HEADER_BYTES)
                .map_mut(&file)
                .map_err(|e| format!("failed mmap of ring control {}: {e}", path.display()))?
        };
        let ctrl_addr = control_mmap.as_ptr() as usize + RING_CONTROL_OFFSET;
        if !ctrl_addr.is_multiple_of(std::mem::align_of::<RingControl>()) {
            return Err("ring mmap control pointer is not aligned for RingControl".to_owned());
        }

        Ok(Self {
            file,
            width,
            height,
            stride,
            format,
            slot_bytes: slot_bytes as usize,
            control_mmap,
            poisoned: AtomicBool::new(false),
        })
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub fn stride(&self) -> u32 {
        self.stride
    }

    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    #[must_use]
    pub fn slot_bytes(&self) -> usize {
        self.slot_bytes
    }

    fn with_control<T>(&self, f: impl FnOnce(&RingControl) -> T) -> Result<T, String> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err("ring control header was truncated (SIGBUS)".to_owned());
        }
        let res = sigbus_guard::guard(self.control_mmap.as_ptr(), self.control_mmap.len(), || {
            // SAFETY: `control_mmap` is `RING_HEADER_BYTES` long, aligned for `RingControl` at
            // `RING_CONTROL_OFFSET`, contains only `Atomic*` fields, and runs inside `sigbus_guard`.
            let ctrl = unsafe {
                &*self
                    .control_mmap
                    .as_ptr()
                    .add(RING_CONTROL_OFFSET)
                    .cast::<RingControl>()
            };
            f(ctrl)
        });
        match res {
            Ok(v) => Ok(v),
            Err(()) => {
                self.poisoned.store(true, Ordering::Release);
                Err("ring control header was truncated (SIGBUS)".to_owned())
            }
        }
    }

    #[must_use]
    pub fn latest_serial(&self) -> u64 {
        self.with_control(|ctrl| {
            unpack_latest(ctrl.latest_packed.load(Ordering::Acquire))
                .map_or(0, |(serial, _)| serial)
        })
        .unwrap_or(0)
    }

    #[must_use]
    pub fn slot_state(&self, slot: usize) -> Option<RingSlotState> {
        if slot >= RING_SLOTS {
            return None;
        }
        self.with_control(|ctrl| {
            RingSlotState::from_u32(ctrl.slot_states[slot].load(Ordering::Acquire))
        })
        .ok()
        .flatten()
    }

    fn read_slot_bytes(&self, slot: usize) -> Result<Vec<u8>, String> {
        let offset = (RING_HEADER_BYTES + slot * self.slot_bytes) as u64;
        let mut data = vec![0u8; self.slot_bytes];
        self.file
            .read_exact_at(&mut data, offset)
            .map_err(|e| format!("failed reading ring slot {slot} (possible truncation): {e}"))?;
        Ok(data)
    }

    /// Acquire the latest ready slot (`Ready -> Held`), copy out the [`PixelFrame`] via `pread`,
    /// read its exact per-slot serial, and release the slot (`Held -> Free`).
    ///
    /// Returns `Ok(None)` when no unread ready frame is available.
    pub fn read_latest(&self) -> Result<Option<(PixelFrame, u64)>, String> {
        self.read_latest_with_premultiplied(false)
    }

    /// Same as [`Self::read_latest`], tagging the returned [`PixelFrame`] with `premultiplied`.
    pub fn read_latest_with_premultiplied(
        &self,
        premultiplied: bool,
    ) -> Result<Option<(PixelFrame, u64)>, String> {
        for _ in 0..8 {
            let step = self.with_control(|ctrl| {
                let packed = ctrl.latest_packed.load(Ordering::Acquire);
                let Some((hint_serial, slot)) = unpack_latest(packed) else {
                    return Ok(None);
                };
                match ctrl.slot_states[slot].compare_exchange(
                    RingSlotState::Ready as u32,
                    RingSlotState::Held as u32,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let actual_serial = ctrl.slot_serials[slot].load(Ordering::Acquire);
                        Ok(Some((slot, actual_serial.max(hint_serial))))
                    }
                    Err(cur) if cur == RingSlotState::Free as u32 => {
                        if ctrl.latest_packed.load(Ordering::Acquire) == packed {
                            Ok(None)
                        } else {
                            Err(())
                        }
                    }
                    Err(_) => Err(()),
                }
            })?;
            let acquired = match step {
                Ok(v) => v,
                Err(()) => {
                    std::hint::spin_loop();
                    continue;
                }
            };
            let Some((slot, actual_serial)) = acquired else {
                return Ok(None);
            };
            let data_res = self.read_slot_bytes(slot);
            let _ = self.with_control(|ctrl| {
                ctrl.slot_states[slot].store(RingSlotState::Free as u32, Ordering::Release);
            });
            let data = data_res?;
            return Ok(Some((
                PixelFrame {
                    width: self.width,
                    height: self.height,
                    stride: self.stride,
                    format: self.format,
                    premultiplied,
                    data,
                },
                actual_serial,
            )));
        }
        Ok(None)
    }

    /// Acquire one specific `slot` if it is currently `Ready`, copy out its [`PixelFrame`] and
    /// exact per-slot serial, and release it back to `Free`.
    pub fn read_slot_with_serial(
        &self,
        slot: usize,
        premultiplied: bool,
    ) -> Result<Option<(PixelFrame, u64)>, String> {
        if slot >= RING_SLOTS {
            return Err(format!(
                "ring slot {slot} out of bounds (max {})",
                RING_SLOTS - 1
            ));
        }
        let acquired = self.with_control(|ctrl| {
            if ctrl.slot_states[slot]
                .compare_exchange(
                    RingSlotState::Ready as u32,
                    RingSlotState::Held as u32,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_err()
            {
                return None;
            }
            Some(ctrl.slot_serials[slot].load(Ordering::Acquire))
        })?;
        let Some(actual_serial) = acquired else {
            return Ok(None);
        };
        let data_res = self.read_slot_bytes(slot);
        let _ = self.with_control(|ctrl| {
            ctrl.slot_states[slot].store(RingSlotState::Free as u32, Ordering::Release);
        });
        let data = data_res?;
        Ok(Some((
            PixelFrame {
                width: self.width,
                height: self.height,
                stride: self.stride,
                format: self.format,
                premultiplied,
                data,
            },
            actual_serial,
        )))
    }
}

/// Wire message sent by an external producer over the SurfacePort Unix socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SurfacePortRequest {
    Hello {
        protocol_version: u32,
        meta: SurfaceMeta,
        ring_path: String,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    },
    ResizeRing {
        ring_path: String,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    },
    FrameReady {
        slot: usize,
        serial: u64,
        ack_configure: Option<u64>,
    },
    /// A zero-copy GPU frame: a macOS global `IOSurface` the producer finished rendering,
    /// imported by the compositor with `IOSurfaceLookup` (no pixels cross the socket or SHM).
    /// `serial` is the producer's own, increasing per GPU frame; stale serials only carry
    /// their `ack_configure` forward. Accepted on every OS (the import refuses it off macOS).
    GpuFrameReady {
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        serial: u64,
        ack_configure: Option<u64>,
    },
    UpdateMeta {
        title: Option<String>,
        urgent: Option<bool>,
    },
    Bye,
}

/// Wire message sent by the compositor back to an external producer over the SurfacePort socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SurfacePortResponse {
    Welcome {
        surface: SurfaceId,
        protocol_version: u32,
    },
    Configure {
        configure: WindowConfigure,
    },
    Focus {
        focused: bool,
    },
    Input {
        event: SurfaceInput,
    },
    CloseRequested,
    Error {
        message: String,
    },
}

/// Events drained by `glyph-host` from [`SurfacePortServer`].
///
/// Not `Clone`: a [`ExternalSurfaceEvent::GpuFrame`] may own a DMA-BUF fd.
#[derive(Debug)]
pub enum ExternalSurfaceEvent {
    Connected {
        surface: SurfaceId,
        meta: SurfaceMeta,
    },
    Frame {
        surface: SurfaceId,
        frame: PixelFrame,
        serial: u64,
        ack_configure: Option<u64>,
    },
    /// A zero-copy GPU frame, coalesced with [`ExternalSurfaceEvent::Frame`]: per surface the
    /// latest frame of either kind wins.
    GpuFrame {
        surface: SurfaceId,
        handle: GpuSurfaceHandle,
        serial: u64,
        ack_configure: Option<u64>,
    },
    MetaUpdated {
        surface: SurfaceId,
        title: Option<String>,
        urgent: Option<bool>,
    },
    Disconnected {
        surface: SurfaceId,
    },
}

enum QueuedExternal {
    Event(ExternalSurfaceEvent),
    FrameSlot(SurfaceId),
}

/// A frame's content: CPU pixels or a zero-copy GPU handle.
enum PendingContent {
    Pixels(PixelFrame),
    Gpu(GpuSurfaceHandle),
}

struct PendingExternalFrame {
    content: PendingContent,
    serial: u64,
    ack_configure: Option<u64>,
}

/// Ordered event queue with latest-frame-wins coalescing per producer surface.
#[derive(Default)]
struct SurfaceEventQueue {
    items: VecDeque<QueuedExternal>,
    frames: HashMap<SurfaceId, PendingExternalFrame>,
}

impl SurfaceEventQueue {
    fn push(&mut self, ev: ExternalSurfaceEvent) {
        match ev {
            ExternalSurfaceEvent::Frame {
                surface,
                frame,
                serial,
                ack_configure,
            } => self.push_frame(
                surface,
                PendingContent::Pixels(frame),
                serial,
                ack_configure,
            ),
            ExternalSurfaceEvent::GpuFrame {
                surface,
                handle,
                serial,
                ack_configure,
            } => self.push_frame(surface, PendingContent::Gpu(handle), serial, ack_configure),
            other => self.push_event(other),
        }
    }

    /// Latest-frame-wins per surface, across CPU and GPU frames alike.
    fn push_frame(
        &mut self,
        surface: SurfaceId,
        content: PendingContent,
        serial: u64,
        ack_configure: Option<u64>,
    ) {
        let prev = self.frames.insert(
            surface,
            PendingExternalFrame {
                content,
                serial,
                ack_configure,
            },
        );
        if let Some(old) = prev {
            // Preserve the highest explicit configure ack across coalesced frames.
            if let Some(cur) = self.frames.get_mut(&surface) {
                cur.ack_configure = match (old.ack_configure, cur.ack_configure) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            }
            // Move FrameSlot to the back so intervening MetaUpdated stays ahead of the newer frame.
            self.items
                .retain(|item| !matches!(item, QueuedExternal::FrameSlot(s) if *s == surface));
        }
        self.items.push_back(QueuedExternal::FrameSlot(surface));
    }

    fn push_event(&mut self, ev: ExternalSurfaceEvent) {
        if let ExternalSurfaceEvent::Disconnected { surface } = &ev {
            self.frames.remove(surface);
        }
        if self.items.len() >= MAX_QUEUED_CONTROL_EVENTS {
            if let Some(pos) = self.items.iter().position(|item| {
                matches!(
                    item,
                    QueuedExternal::Event(ExternalSurfaceEvent::MetaUpdated { .. })
                )
            }) {
                self.items.remove(pos);
            }
        }
        self.items.push_back(QueuedExternal::Event(ev));
    }

    fn pop_front(&mut self) -> Option<ExternalSurfaceEvent> {
        while let Some(item) = self.items.pop_front() {
            match item {
                QueuedExternal::Event(ev) => return Some(ev),
                QueuedExternal::FrameSlot(surface) => {
                    if let Some(pf) = self.frames.remove(&surface) {
                        return Some(match pf.content {
                            PendingContent::Pixels(frame) => ExternalSurfaceEvent::Frame {
                                surface,
                                frame,
                                serial: pf.serial,
                                ack_configure: pf.ack_configure,
                            },
                            PendingContent::Gpu(handle) => ExternalSurfaceEvent::GpuFrame {
                                surface,
                                handle,
                                serial: pf.serial,
                                ack_configure: pf.ack_configure,
                            },
                        });
                    }
                }
            }
        }
        None
    }

    fn drain(&mut self) -> Vec<ExternalSurfaceEvent> {
        let mut out = Vec::with_capacity(self.items.len());
        while let Some(ev) = self.pop_front() {
            out.push(ev);
        }
        out
    }
}

/// Priority-aware bounded outbox to one producer (never lets `Input` floods drop `Configure`/`CloseRequested`).
struct ClientOutbox {
    queue: Mutex<(VecDeque<SurfacePortResponse>, bool)>,
    cv: Condvar,
    stream: UnixStream,
}

impl ClientOutbox {
    fn new(stream: UnixStream) -> Self {
        Self {
            queue: Mutex::new((VecDeque::new(), false)),
            cv: Condvar::new(),
            stream,
        }
    }

    fn push(&self, msg: SurfacePortResponse) {
        let is_input = matches!(msg, SurfacePortResponse::Input { .. });
        let mut guard = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.1 {
            return;
        }
        if guard.0.len() >= RESPONSE_QUEUE_CAP {
            if is_input {
                // Drop incoming input when the producer is backed up.
                return;
            }
            // Control message (Configure/CloseRequested/Welcome): evict oldest Input if any.
            if let Some(pos) = guard
                .0
                .iter()
                .position(|m| matches!(m, SurfacePortResponse::Input { .. }))
            {
                guard.0.remove(pos);
            } else if guard.0.len() >= RESPONSE_QUEUE_CAP * 2 {
                return;
            }
        }
        guard.0.push_back(msg);
        self.cv.notify_one();
    }

    fn pop_blocking(&self) -> Option<SurfacePortResponse> {
        let mut guard = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(msg) = guard.0.pop_front() {
                return Some(msg);
            }
            if guard.1 {
                return None;
            }
            guard = self
                .cv
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Signal the writer thread to finish draining queued messages and then exit cleanly.
    fn finish(&self) {
        let mut guard = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.1 = true;
        self.cv.notify_all();
    }

    /// Immediately shut down the socket and wake the writer thread (used by Drop / disconnect).
    fn close(&self) {
        self.finish();
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Persistent line reader that preserves partial bytes across `WouldBlock`/`TimedOut` retries.
enum LineRead {
    Line(String),
    Eof,
    Timeout,
    TooLong,
    Err(std::io::Error),
}

fn read_line_persistent<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> LineRead {
    loop {
        if buf.len() > max_bytes {
            buf.clear();
            return LineRead::TooLong;
        }
        let avail = match reader.fill_buf() {
            Ok(&[]) => {
                if buf.is_empty() {
                    return LineRead::Eof;
                }
                let raw = std::mem::take(buf);
                return match String::from_utf8(raw) {
                    Ok(s) => LineRead::Line(s),
                    Err(e) => LineRead::Err(std::io::Error::new(ErrorKind::InvalidData, e)),
                };
            }
            Ok(slice) => slice,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return LineRead::Timeout;
            }
            Err(e) => return LineRead::Err(e),
        };
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                buf.clear();
                return LineRead::TooLong;
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            let raw = std::mem::take(buf);
            return match String::from_utf8(raw) {
                Ok(s) => LineRead::Line(s),
                Err(e) => LineRead::Err(std::io::Error::new(ErrorKind::InvalidData, e)),
            };
        }
        let n = avail.len();
        if buf.len().saturating_add(n) > max_bytes {
            reader.consume(n);
            buf.clear();
            return LineRead::TooLong;
        }
        buf.extend_from_slice(avail);
        reader.consume(n);
    }
}

/// Every accepted producer stream, keyed by connection, so [`SurfacePortServer`]'s `Drop` can
/// shut each one down and so wake its reader, which blocks without a timeout. `None` once the
/// server is shutting down: a stream accepted after that is shut down at once.
type ProducerStreams = Arc<Mutex<Option<HashMap<u64, UnixStream>>>>;

/// Removes one connection from [`ProducerStreams`] when its producer thread ends.
struct ProducerRegistration {
    streams: ProducerStreams,
    conn: u64,
}

impl Drop for ProducerRegistration {
    fn drop(&mut self) {
        let mut guard = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(map) = guard.as_mut() {
            map.remove(&self.conn);
        }
    }
}

/// Unix-socket + SHM ring listener hosted by `glyph-host` (`--stage-surface-socket`).
pub struct SurfacePortServer {
    accept_handle: AcceptLoopHandle,
    events: Arc<(Mutex<SurfaceEventQueue>, Condvar)>,
    clients: Arc<Mutex<HashMap<SurfaceId, Arc<ClientOutbox>>>>,
    streams: ProducerStreams,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
    /// Dropped last (after `Drop` joins `accept_thread` and `client_threads`): unlinks the
    /// socket iff `(dev, ino)` still matches and releases `<socket>.lock` afterwards.
    bound: BoundSocket,
}

impl SurfacePortServer {
    /// Bind the SurfacePort Unix socket at `socket_path` with `0o600` permissions.
    ///
    /// Allocates unique [`SurfaceId`]s starting from `1_000_000`.
    pub fn bind(
        socket_path: impl AsRef<Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::bind_with_id_start(socket_path, DEFAULT_SURFACE_ID_START, wake)
    }

    /// Bind the SurfacePort Unix socket at `socket_path`, allocating [`SurfaceId`]s starting
    /// at `first_surface_id`.
    pub fn bind_with_id_start(
        socket_path: impl AsRef<Path>,
        first_surface_id: u64,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let mut bound = BoundSocket::bind_private(socket_path.as_ref(), BindOptions::default())
            .map_err(|e| format!("failed binding SurfacePort socket: {e}"))?;
        let listener = bound
            .take_listener()
            .ok_or_else(|| "bound SurfacePort socket missing listener".to_owned())?;
        let (accept_handle, accept_state) = AcceptLoopHandle::pair()
            .map_err(|e| format!("failed creating SurfacePort accept pipes: {e}"))?;
        let shutdown = accept_handle.shutdown_flag();

        let next_surface_id = Arc::new(AtomicU64::new(first_surface_id));
        let events = Arc::new((Mutex::new(SurfaceEventQueue::default()), Condvar::new()));
        let clients: Arc<Mutex<HashMap<SurfaceId, Arc<ClientOutbox>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let client_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let streams: ProducerStreams = Arc::new(Mutex::new(Some(HashMap::new())));

        let events_bg = Arc::clone(&events);
        let clients_bg = Arc::clone(&clients);
        let threads_bg = Arc::clone(&client_threads);
        let streams_bg = Arc::clone(&streams);
        let accept_thread = thread::Builder::new()
            .name("glyph-port-surface-accept".to_owned())
            .spawn(move || {
                let mut handler = SurfaceAcceptHandler {
                    shutdown,
                    next_surface_id,
                    events: events_bg,
                    clients: clients_bg,
                    client_threads: threads_bg,
                    streams: streams_bg,
                    next_conn: 0,
                    wake,
                };
                run_accept_loop(
                    listener,
                    accept_state,
                    AcceptConfig {
                        expected_uid: current_euid(),
                        max_clients: Some(MAX_CONCURRENT_PRODUCERS),
                        nonblocking_streams: false,
                    },
                    &mut handler,
                );
            })
            .map_err(|e| format!("failed spawning SurfacePort accept thread: {e}"))?;

        Ok(Self {
            accept_handle,
            events,
            clients,
            streams,
            client_threads,
            accept_thread: Some(accept_thread),
            bound,
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        self.bound.path()
    }

    /// Non-blockingly drain all pending external surface events (coalesced latest frame per surface).
    pub fn drain_events(&self) -> Vec<ExternalSurfaceEvent> {
        self.accept_handle.rearm_if_paused();
        let mut q = self
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.drain()
    }

    /// Wait up to `timeout` for the next [`ExternalSurfaceEvent`] (useful in dedicated loops and tests).
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<ExternalSurfaceEvent> {
        self.accept_handle.rearm_if_paused();
        let deadline = Instant::now() + timeout;
        let mut q = self
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(ev) = q.pop_front() {
                return Some(ev);
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            let (guard, wait_res) = self
                .events
                .1
                .wait_timeout(q, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q = guard;
            if wait_res.timed_out() {
                return q.pop_front();
            }
        }
    }

    /// Send a compositor message back to one connected external producer.
    ///
    /// Uses a priority-aware bounded queue so `Input` floods never evict `Configure` or `CloseRequested`.
    pub fn send(&self, surface: SurfaceId, msg: SurfacePortResponse) {
        let outbox = self
            .clients
            .lock()
            .ok()
            .and_then(|map| map.get(&surface).cloned());
        if let Some(outbox) = outbox {
            outbox.push(msg);
        }
    }

    /// Forcefully close one producer connection (e.g. after `CloseRequested` or failed window registration).
    pub fn disconnect(&self, surface: SurfaceId) {
        let outbox = self
            .clients
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&surface));
        if let Some(outbox) = outbox {
            outbox.close();
        }
    }
}

impl Drop for SurfacePortServer {
    fn drop(&mut self) {
        self.accept_handle.signal_shutdown();
        let streams = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        for stream in streams.into_iter().flat_map(HashMap::into_values) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let handles: Vec<JoinHandle<()>> = self
            .client_threads
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        for h in handles {
            let _ = h.join();
        }
    }
}

fn push_surface_event(
    events: &(Mutex<SurfaceEventQueue>, Condvar),
    ev: ExternalSurfaceEvent,
    wake: &(dyn Fn() + Send + Sync),
) {
    {
        let mut q = events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.push(ev);
    }
    wake();
    events.1.notify_one();
}

struct SurfaceAcceptHandler {
    shutdown: Arc<AtomicBool>,
    next_surface_id: Arc<AtomicU64>,
    events: Arc<(Mutex<SurfaceEventQueue>, Condvar)>,
    clients: Arc<Mutex<HashMap<SurfaceId, Arc<ClientOutbox>>>>,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    streams: ProducerStreams,
    next_conn: u64,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl AcceptHandler for SurfaceAcceptHandler {
    fn on_accept(&mut self, stream: UnixStream, slot: ClientSlotGuard) {
        // On macOS/BSD, accepted streams can inherit O_NONBLOCK from the non-blocking listener.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
        let Ok(registered) = stream.try_clone() else {
            return;
        };
        let conn = self.next_conn;
        self.next_conn += 1;
        let accepted = {
            let mut guard = self
                .streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_mut()
                .map(|map| map.insert(conn, registered))
                .is_some()
        };
        if !accepted {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let registration = ProducerRegistration {
            streams: Arc::clone(&self.streams),
            conn,
        };
        let shutdown_c = Arc::clone(&self.shutdown);
        let id_alloc_c = Arc::clone(&self.next_surface_id);
        let events_c = Arc::clone(&self.events);
        let clients_c = Arc::clone(&self.clients);
        let wake_c = Arc::clone(&self.wake);
        if let Ok(handle) = thread::Builder::new()
            .name("glyph-port-surface-client".to_owned())
            .spawn(move || {
                let _slot = slot;
                let _registration = registration;
                handle_producer(stream, shutdown_c, id_alloc_c, events_c, clients_c, wake_c);
            })
        {
            if let Ok(mut handles) = self.client_threads.lock() {
                handles.push(handle);
            }
        }
    }

    fn on_overflow(&mut self, mut stream: UnixStream) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
        let _ = write_json_line(
            &mut stream,
            &SurfacePortResponse::Error {
                message: "too many concurrent SurfacePort producers".to_owned(),
            },
        );
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn on_reject(&mut self, mut stream: UnixStream, _err: std::io::Error) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
        let _ = write_json_line(
            &mut stream,
            &SurfacePortResponse::Error {
                message: "SurfacePort peer UID mismatch".to_owned(),
            },
        );
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn on_reap(&mut self) {
        if let Ok(mut handles) = self.client_threads.lock() {
            let mut i = 0;
            while i < handles.len() {
                if handles[i].is_finished() {
                    let h = handles.swap_remove(i);
                    let _ = h.join();
                } else {
                    i += 1;
                }
            }
        }
    }
}

fn open_validated_ring(
    ring_path: &str,
    width: u32,
    height: u32,
    format: PixelFormat,
) -> Result<FrameRingReader, String> {
    let reader = FrameRingReader::open(ring_path)?;
    if reader.width() != width || reader.height() != height || reader.format() != format {
        return Err(format!(
            "ring header mismatch: file is {}x{} {:?}, request declared {}x{} {:?}",
            reader.width(),
            reader.height(),
            reader.format(),
            width,
            height,
            format
        ));
    }
    Ok(reader)
}

fn handle_producer(
    stream: UnixStream,
    shutdown: Arc<AtomicBool>,
    next_surface_id: Arc<AtomicU64>,
    events: Arc<(Mutex<SurfaceEventQueue>, Condvar)>,
    clients: Arc<Mutex<HashMap<SurfaceId, Arc<ClientOutbox>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let Ok(mut write_stream) = stream.try_clone() else {
        return;
    };
    let Ok(ctl_stream) = stream.try_clone() else {
        return;
    };
    let outbox = Arc::new(ClientOutbox::new(ctl_stream));
    let outbox_w = Arc::clone(&outbox);
    let writer_handle = thread::Builder::new()
        .name("glyph-port-surface-writer".to_owned())
        .spawn(move || {
            while let Some(msg) = outbox_w.pop_blocking() {
                if write_json_line(&mut write_stream, &msg).is_err() {
                    let _ = write_stream.shutdown(Shutdown::Both);
                    break;
                }
            }
        })
        .ok();

    let mut reader = BufReader::new(stream);
    let mut line_buf: Vec<u8> = Vec::new();
    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut surface_id: Option<SurfaceId> = None;
    let mut ring_reader: Option<FrameRingReader> = None;
    let mut premultiplied = false;
    let mut last_delivered_serial: u64 = 0;
    let mut carried_ack: Option<u64> = None;
    let mut last_gpu_serial: u64 = 0;

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if surface_id.is_none() {
            // Until Hello, a read waits at most until the handshake deadline; after it, reads
            // block until the producer sends, closes, or `Drop` shuts the stream down.
            let Some(left) = handshake_deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                outbox.push(SurfacePortResponse::Error {
                    message: "SurfacePort Hello handshake timed out".to_owned(),
                });
                break;
            };
            let _ = reader.get_ref().set_read_timeout(Some(left));
        }
        let line =
            match read_line_persistent(&mut reader, &mut line_buf, MAX_SURFACE_PORT_LINE_BYTES) {
                LineRead::Line(s) => s,
                LineRead::Eof => break,
                LineRead::Timeout => continue,
                LineRead::TooLong => {
                    outbox.push(SurfacePortResponse::Error {
                        message: "SurfacePort request exceeds maximum line length".to_owned(),
                    });
                    break;
                }
                LineRead::Err(_) => break,
            };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: SurfacePortRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                outbox.push(SurfacePortResponse::Error {
                    message: format!("invalid SurfacePort request: {err}"),
                });
                continue;
            }
        };

        match req {
            SurfacePortRequest::Hello {
                protocol_version,
                meta,
                ring_path,
                width,
                height,
                format,
                premultiplied: premul,
            } => {
                if surface_id.is_some() {
                    outbox.push(SurfacePortResponse::Error {
                        message: "producer already completed Hello handshake".to_owned(),
                    });
                    continue;
                }
                if protocol_version != PROTOCOL_VERSION {
                    outbox.push(SurfacePortResponse::Error {
                        message: format!(
                            "unsupported SurfacePort protocol_version {protocol_version} (expected {PROTOCOL_VERSION})"
                        ),
                    });
                    break;
                }
                match open_validated_ring(&ring_path, width, height, format) {
                    Ok(opened) => {
                        let id = SurfaceId(next_surface_id.fetch_add(1, Ordering::Relaxed));
                        if let Ok(mut map) = clients.lock() {
                            if shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            map.insert(id, Arc::clone(&outbox));
                        }
                        surface_id = Some(id);
                        let _ = reader.get_ref().set_read_timeout(None);
                        ring_reader = Some(opened);
                        premultiplied = premul;
                        last_delivered_serial = 0;
                        outbox.push(SurfacePortResponse::Welcome {
                            surface: id,
                            protocol_version: PROTOCOL_VERSION,
                        });
                        push_surface_event(
                            &events,
                            ExternalSurfaceEvent::Connected { surface: id, meta },
                            &*wake,
                        );
                    }
                    Err(err) => {
                        outbox.push(SurfacePortResponse::Error { message: err });
                        break;
                    }
                }
            }
            SurfacePortRequest::ResizeRing {
                ring_path,
                width,
                height,
                format,
                premultiplied: premul,
            } => {
                if surface_id.is_none() {
                    outbox.push(SurfacePortResponse::Error {
                        message: "ResizeRing received before Hello".to_owned(),
                    });
                    continue;
                }
                match open_validated_ring(&ring_path, width, height, format) {
                    Ok(opened) => {
                        ring_reader = Some(opened);
                        premultiplied = premul;
                        last_delivered_serial = 0;
                    }
                    Err(err) => {
                        outbox.push(SurfacePortResponse::Error { message: err });
                    }
                }
            }
            SurfacePortRequest::FrameReady {
                slot,
                serial,
                ack_configure,
            } => {
                let (Some(id), Some(ring)) = (surface_id, ring_reader.as_ref()) else {
                    outbox.push(SurfacePortResponse::Error {
                        message: "FrameReady received before Hello".to_owned(),
                    });
                    continue;
                };
                if slot >= RING_SLOTS {
                    outbox.push(SurfacePortResponse::Error {
                        message: format!("invalid FrameReady slot {slot}"),
                    });
                    continue;
                }
                let frame_res = match ring.read_slot_with_serial(slot, premultiplied) {
                    Ok(Some((frame, actual_serial))) => Ok(Some((frame, actual_serial))),
                    Ok(None) => ring.read_latest_with_premultiplied(premultiplied),
                    Err(e) => Err(e),
                };
                match frame_res {
                    Ok(Some((frame, actual_serial))) => {
                        if actual_serial > last_delivered_serial {
                            last_delivered_serial = actual_serial;
                            // Attach explicit ack_configure when matched or carried forward from a coalesced frame.
                            let matched_ack =
                                (actual_serial == serial).then_some(ack_configure).flatten();
                            let effective_ack = match (carried_ack.take(), matched_ack) {
                                (Some(a), Some(b)) => Some(a.max(b)),
                                (Some(a), None) => Some(a),
                                (None, b) => b,
                            };
                            push_surface_event(
                                &events,
                                ExternalSurfaceEvent::Frame {
                                    surface: id,
                                    frame,
                                    serial: actual_serial,
                                    ack_configure: effective_ack,
                                },
                                &*wake,
                            );
                        } else if let Some(ack) = ack_configure {
                            carried_ack = Some(carried_ack.map_or(ack, |prev| prev.max(ack)));
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        outbox.push(SurfacePortResponse::Error { message: err });
                    }
                }
            }
            SurfacePortRequest::GpuFrameReady {
                iosurface_id,
                width,
                height,
                format,
                premultiplied: premul,
                serial,
                ack_configure,
            } => {
                let Some(id) = surface_id else {
                    outbox.push(SurfacePortResponse::Error {
                        message: "GpuFrameReady received before Hello".to_owned(),
                    });
                    continue;
                };
                if let Err(err) = validate_gpu_frame(iosurface_id, width, height) {
                    outbox.push(SurfacePortResponse::Error { message: err });
                    continue;
                }
                if serial <= last_gpu_serial {
                    if let Some(ack) = ack_configure {
                        carried_ack = Some(carried_ack.map_or(ack, |prev| prev.max(ack)));
                    }
                    continue;
                }
                last_gpu_serial = serial;
                let effective_ack = match (carried_ack.take(), ack_configure) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                push_surface_event(
                    &events,
                    ExternalSurfaceEvent::GpuFrame {
                        surface: id,
                        handle: GpuSurfaceHandle::IoSurface {
                            iosurface_id,
                            width,
                            height,
                            format,
                            premultiplied: premul,
                        },
                        serial,
                        ack_configure: effective_ack,
                    },
                    &*wake,
                );
            }
            SurfacePortRequest::UpdateMeta { title, urgent } => {
                let Some(id) = surface_id else {
                    outbox.push(SurfacePortResponse::Error {
                        message: "UpdateMeta received before Hello".to_owned(),
                    });
                    continue;
                };
                push_surface_event(
                    &events,
                    ExternalSurfaceEvent::MetaUpdated {
                        surface: id,
                        title,
                        urgent,
                    },
                    &*wake,
                );
            }
            SurfacePortRequest::Bye => {
                break;
            }
        }
    }

    if let Some(id) = surface_id {
        if let Ok(mut map) = clients.lock() {
            map.remove(&id);
        }
        push_surface_event(
            &events,
            ExternalSurfaceEvent::Disconnected { surface: id },
            &*wake,
        );
    }
    // Let the writer thread flush any final queued Error/CloseRequested before closing the socket.
    outbox.finish();
    if let Some(handle) = writer_handle {
        let _ = handle.join();
    }
    outbox.close();
}

/// Refuse a `GpuFrameReady` naming no surface or an empty / over-limit size.
fn validate_gpu_frame(iosurface_id: u32, width: u32, height: u32) -> Result<(), String> {
    if iosurface_id == 0 {
        return Err("GpuFrameReady with IOSurface id 0".to_owned());
    }
    if width == 0 || height == 0 || width > MAX_RING_DIM || height > MAX_RING_DIM {
        return Err(format!(
            "GpuFrameReady size {width}x{height} outside 1..={MAX_RING_DIM}"
        ));
    }
    Ok(())
}

fn write_json_line<T: Serialize>(stream: &mut UnixStream, value: &T) -> std::io::Result<()> {
    let encoded = encode_line(value).map_err(std::io::Error::other)?;
    stream.write_all(encoded.as_bytes())?;
    stream.flush()
}

fn next_temp_ring_path() -> Result<PathBuf, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let dir = private_runtime_dir()?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(seq);
    hasher.write_u128(nanos);
    hasher.write_u32(std::process::id());
    let nonce = hasher.finish();
    Ok(dir.join(format!(
        "glyph-ring-{}-{seq}-{nonce:016x}.shm",
        std::process::id()
    )))
}

/// Producer-side helper that connects to a [`SurfacePortServer`], manages its private `0o600`
/// SHM ring file, publishes frames, handles resizes, and polls compositor responses.
pub struct SurfacePortClient {
    surface_id: SurfaceId,
    writer: FrameRingWriter,
    ring_path: PathBuf,
    ring_inode: (u64, u64),
    retired_rings: Vec<(PathBuf, (u64, u64))>,
    premultiplied: bool,
    gpu_serial: u64,
    stream: UnixStream,
    responses_rx: mpsc::Receiver<SurfacePortResponse>,
    disconnected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl SurfacePortClient {
    /// Connect to `socket_path`, create an initial private SHM ring, complete the `Hello` /
    /// `Welcome` handshake, and start a background reader for compositor responses.
    pub fn connect(
        socket_path: impl AsRef<Path>,
        meta: SurfaceMeta,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    ) -> Result<Self, String> {
        let ring_path = next_temp_ring_path()?;
        let writer = FrameRingWriter::create(&ring_path, width, height, format)?;
        let ring_inode = writer.inode();

        let connect_res = (|| -> Result<Self, String> {
            let euid = current_euid();
            check_socket_parent(socket_path.as_ref(), euid).map_err(|e| {
                format!(
                    "refusing SurfacePort socket {}: {e}",
                    socket_path.as_ref().display()
                )
            })?;
            let mut stream = UnixStream::connect(socket_path.as_ref()).map_err(|e| {
                format!(
                    "failed connecting to SurfacePort socket {}: {e}",
                    socket_path.as_ref().display()
                )
            })?;
            verify_peer_uid(&stream, euid).map_err(|e| {
                format!(
                    "refusing SurfacePort peer {}: {e}",
                    socket_path.as_ref().display()
                )
            })?;
            let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
            let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));

            let hello = SurfacePortRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
                meta,
                ring_path: ring_path.to_string_lossy().into_owned(),
                width,
                height,
                format,
                premultiplied,
            };
            write_json_line(&mut stream, &hello)
                .map_err(|e| format!("failed sending Hello: {e}"))?;

            let read_stream = stream
                .try_clone()
                .map_err(|e| format!("failed cloning client socket: {e}"))?;
            let mut buf_reader = BufReader::new(read_stream);
            let mut line_buf = Vec::new();
            let line = match read_line_persistent(
                &mut buf_reader,
                &mut line_buf,
                MAX_SURFACE_PORT_LINE_BYTES,
            ) {
                LineRead::Line(s) => s,
                LineRead::Eof => {
                    return Err("SurfacePort server closed connection during Hello".to_owned())
                }
                LineRead::TooLong => {
                    return Err("SurfacePort Welcome response exceeded line limit".to_owned())
                }
                LineRead::Timeout => {
                    return Err("timed out waiting for SurfacePort Welcome response".to_owned())
                }
                LineRead::Err(e) => return Err(format!("failed reading Welcome response: {e}")),
            };
            let welcome: SurfacePortResponse = serde_json::from_str(line.trim())
                .map_err(|e| format!("invalid Welcome response JSON: {e}"))?;
            let surface_id = match welcome {
                SurfacePortResponse::Welcome {
                    surface,
                    protocol_version,
                } => {
                    if protocol_version != PROTOCOL_VERSION {
                        return Err(format!(
                            "incompatible server protocol_version {protocol_version}"
                        ));
                    }
                    surface
                }
                SurfacePortResponse::Error { message } => {
                    return Err(format!("SurfacePort server rejected Hello: {message}"));
                }
                other => {
                    return Err(format!(
                        "unexpected response during Hello handshake: {other:?}"
                    ));
                }
            };

            // The reader blocks until a response, EOF, or `Drop`'s `shutdown`.
            let _ = buf_reader.get_ref().set_read_timeout(None);
            let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

            let (responses_tx, responses_rx) = mpsc::channel::<SurfacePortResponse>();
            let shutdown = Arc::new(AtomicBool::new(false));
            let disconnected = Arc::new(AtomicBool::new(false));
            let shutdown_bg = Arc::clone(&shutdown);
            let disconnected_bg = Arc::clone(&disconnected);

            let reader_thread = thread::Builder::new()
                .name("glyph-port-client-reader".to_owned())
                .spawn(move || {
                    let mut resp_buf: Vec<u8> = Vec::new();
                    loop {
                        if shutdown_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let resp_line = match read_line_persistent(
                            &mut buf_reader,
                            &mut resp_buf,
                            MAX_SURFACE_PORT_LINE_BYTES,
                        ) {
                            LineRead::Line(s) => s,
                            LineRead::Eof
                            | LineRead::Timeout
                            | LineRead::TooLong
                            | LineRead::Err(_) => break,
                        };
                        let trimmed = resp_line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<SurfacePortResponse>(trimmed) {
                            if responses_tx.send(msg).is_err() {
                                break;
                            }
                        }
                    }
                    disconnected_bg.store(true, Ordering::Release);
                })
                .map_err(|e| format!("failed spawning SurfacePortClient reader thread: {e}"))?;

            Ok(Self {
                surface_id,
                writer,
                ring_path: ring_path.clone(),
                ring_inode,
                retired_rings: Vec::new(),
                premultiplied,
                gpu_serial: 0,
                stream,
                responses_rx,
                disconnected,
                shutdown,
                reader_thread: Some(reader_thread),
            })
        })();

        if connect_res.is_err() {
            unlink_if_same_inode(&ring_path, ring_inode);
        }
        connect_res
    }

    #[must_use]
    pub fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.writer.width()
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.writer.height()
    }

    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.writer.format()
    }

    #[must_use]
    pub fn ring_path(&self) -> &Path {
        &self.ring_path
    }

    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    /// Write `pixels` into the SHM ring and notify the compositor via `FrameReady`.
    ///
    /// Returns the published monotonic frame serial.
    pub fn publish_frame(
        &mut self,
        pixels: &[u8],
        ack_configure: Option<u64>,
    ) -> Result<u64, String> {
        let (slot, serial) = self.writer.write_frame(pixels)?;
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::FrameReady {
                slot,
                serial,
                ack_configure,
            },
        )
        .map_err(|e| format!("failed sending FrameReady: {e}"))?;
        Ok(serial)
    }

    /// Publish a rendered macOS global `IOSurface` as a zero-copy GPU frame (`GpuFrameReady`).
    /// The producer keeps the surface alive and does not draw into it again until the
    /// compositor has had a frame to sample it (a ring of surfaces, as with SHM slots).
    ///
    /// Returns the GPU frame serial sent (increasing per call).
    pub fn publish_iosurface_frame(
        &mut self,
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        ack_configure: Option<u64>,
    ) -> Result<u64, String> {
        validate_gpu_frame(iosurface_id, width, height)?;
        let serial = self.gpu_serial + 1;
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::GpuFrameReady {
                iosurface_id,
                width,
                height,
                format,
                premultiplied,
                serial,
                ack_configure,
            },
        )
        .map_err(|e| format!("failed sending GpuFrameReady: {e}"))?;
        self.gpu_serial = serial;
        Ok(serial)
    }

    /// Allocate a fresh private SHM ring with dimensions `width x height` and notify the compositor
    /// via `ResizeRing`.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let new_path = next_temp_ring_path()?;
        let format = self.writer.format();
        let new_writer = FrameRingWriter::create(&new_path, width, height, format)?;
        let new_inode = new_writer.inode();
        if let Err(e) = write_json_line(
            &mut self.stream,
            &SurfacePortRequest::ResizeRing {
                ring_path: new_path.to_string_lossy().into_owned(),
                width,
                height,
                format,
                premultiplied: self.premultiplied,
            },
        ) {
            unlink_if_same_inode(&new_path, new_inode);
            return Err(format!("failed sending ResizeRing: {e}"));
        }

        let old_path = std::mem::replace(&mut self.ring_path, new_path);
        let old_inode = std::mem::replace(&mut self.ring_inode, new_inode);
        self.writer = new_writer;
        self.retired_rings.push((old_path, old_inode));
        // Prune older retired paths while keeping the most recently replaced one alive briefly.
        while self.retired_rings.len() > 2 {
            let (expired_path, expired_inode) = self.retired_rings.remove(0);
            unlink_if_same_inode(&expired_path, expired_inode);
        }
        Ok(())
    }

    /// Update dynamic surface metadata (`title`, `urgent`).
    pub fn update_meta(
        &mut self,
        title: Option<String>,
        urgent: Option<bool>,
    ) -> Result<(), String> {
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::UpdateMeta { title, urgent },
        )
        .map_err(|e| format!("failed sending UpdateMeta: {e}"))
    }

    /// Non-blockingly drain all queued [`SurfacePortResponse`]s from the compositor.
    pub fn poll_responses(&mut self) -> Vec<SurfacePortResponse> {
        let mut out = Vec::new();
        while let Ok(msg) = self.responses_rx.try_recv() {
            out.push(msg);
        }
        out
    }

    /// Wait up to `timeout` for the next [`SurfacePortResponse`].
    pub fn recv_response_timeout(&mut self, timeout: Duration) -> Option<SurfacePortResponse> {
        self.responses_rx.recv_timeout(timeout).ok()
    }
}

impl Drop for SurfacePortClient {
    fn drop(&mut self) {
        let _ = write_json_line(&mut self.stream, &SurfacePortRequest::Bye);
        self.shutdown.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        unlink_if_same_inode(&self.ring_path, self.ring_inode);
        for (old_path, old_inode) in self.retired_rings.drain(..) {
            unlink_if_same_inode(&old_path, old_inode);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use glyph_wm::{ConfigureSerial, WindowStateFlags};

    use super::*;

    fn temp_path(label: &str, ext: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        PathBuf::from(format!(
            "/tmp/glyph-port-test-{label}-{}-{n}.{ext}",
            std::process::id()
        ))
    }

    fn solid_rgba(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        let count = (w as usize) * (h as usize);
        let mut out = Vec::with_capacity(count * 4);
        for _ in 0..count {
            out.extend_from_slice(&px);
        }
        out
    }

    #[test]
    fn frame_ring_three_slot_wraparound_and_state_transitions() {
        let path = temp_path("wrap", "shm");
        let mut writer =
            FrameRingWriter::create(&path, 8, 4, PixelFormat::Rgba8).expect("create ring");
        let reader = FrameRingReader::open(&path).expect("open ring");

        assert_eq!(reader.width(), 8);
        assert_eq!(reader.height(), 4);
        assert_eq!(reader.stride(), 32);
        assert_eq!(reader.format(), PixelFormat::Rgba8);
        assert!(reader.read_latest().expect("empty read").is_none());

        for i in 0u8..7 {
            let px = [i, i.wrapping_mul(10), 200u8.wrapping_sub(i), 255];
            let expected = solid_rgba(8, 4, px);
            let (slot, serial) = writer.write_frame(&expected).expect("write frame");
            assert_eq!(slot, (i as usize) % RING_SLOTS);
            assert_eq!(serial, u64::from(i) + 1);
            assert_eq!(reader.slot_state(slot), Some(RingSlotState::Ready));

            let (frame, read_serial) = reader
                .read_latest()
                .expect("read_latest")
                .expect("frame present");
            assert_eq!(read_serial, serial);
            assert_eq!(frame.width, 8);
            assert_eq!(frame.height, 4);
            assert_eq!(frame.data, expected);
            assert_eq!(reader.slot_state(slot), Some(RingSlotState::Free));
            // Second read with no new frame returns None.
            assert!(reader.read_latest().expect("re-read").is_none());
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn frame_ring_display_mode_overwrites_when_consumer_is_slow_or_holding_slot() {
        let path = temp_path("display-mode", "shm");
        let mut writer =
            FrameRingWriter::create(&path, 4, 4, PixelFormat::Bgra8).expect("create ring");
        let reader = FrameRingReader::open(&path).expect("open ring");

        // Write 10 frames without any consumer reads: producer must never block,
        // and consumer must observe frame 10 as latest.
        for serial in 1u8..=10 {
            let pixels = solid_rgba(4, 4, [serial, 2, 3, 255]);
            let (_, s) = writer.write_frame(&pixels).expect("write");
            assert_eq!(s, u64::from(serial));
        }

        let (latest, latest_serial) = reader
            .read_latest()
            .expect("read latest")
            .expect("latest present");
        assert_eq!(latest_serial, 10);
        assert_eq!(latest.data, solid_rgba(4, 4, [10, 2, 3, 255]));
        assert_eq!(latest.format, PixelFormat::Bgra8);

        // Simulate consumer actively holding slot 0 while producer keeps writing frames.
        let held_slot = 0usize;
        reader
            .with_control(|ctrl| {
                ctrl.slot_states[held_slot].store(RingSlotState::Held as u32, Ordering::Release);
            })
            .expect("hold slot 0");
        for serial in 11u8..=16 {
            let pixels = solid_rgba(4, 4, [serial, 99, 7, 255]);
            let (slot, _) = writer
                .write_frame(&pixels)
                .expect("write while slot 0 held");
            assert_ne!(slot, held_slot, "producer must never overwrite a Held slot");
        }
        // Release held slot and verify latest frame is 16.
        reader
            .with_control(|ctrl| {
                ctrl.slot_states[held_slot].store(RingSlotState::Free as u32, Ordering::Release);
            })
            .expect("release slot 0");
        let (frame16, serial16) = reader
            .read_latest()
            .expect("read after hold")
            .expect("frame 16 present");
        assert_eq!(serial16, 16);
        assert_eq!(frame16.data, solid_rgba(4, 4, [16, 99, 7, 255]));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn frame_ring_rejects_corrupt_header_oversized_dims_truncated_and_symlinks() {
        // 1. Oversized dims rejected by writer
        let bad_dim_path = temp_path("bad-dim", "shm");
        assert!(FrameRingWriter::create(&bad_dim_path, 0, 10, PixelFormat::Rgba8).is_err());
        assert!(
            FrameRingWriter::create(&bad_dim_path, MAX_RING_DIM + 1, 10, PixelFormat::Rgba8)
                .is_err()
        );
        assert!(
            FrameRingWriter::create(&bad_dim_path, 10, MAX_RING_DIM + 1, PixelFormat::Rgba8)
                .is_err()
        );

        // 2. Corrupt magic
        let bad_magic = temp_path("bad-magic", "shm");
        let _w = FrameRingWriter::create(&bad_magic, 4, 4, PixelFormat::Rgba8).expect("create");
        let mut bytes = std::fs::read(&bad_magic).expect("read");
        bytes[0..4].copy_from_slice(b"NOPE");
        std::fs::write(&bad_magic, &bytes).expect("corrupt magic");
        assert!(FrameRingReader::open(&bad_magic).is_err());

        // 3. Corrupt oversized dimensions in header
        let mut bytes = std::fs::read(&bad_magic).expect("read");
        bytes[0..4].copy_from_slice(&RING_MAGIC);
        bytes[8..12].copy_from_slice(&(MAX_RING_DIM + 1).to_ne_bytes());
        std::fs::write(&bad_magic, &bytes).expect("corrupt width");
        assert!(FrameRingReader::open(&bad_magic).is_err());

        // 4. Truncated file
        let trunc = temp_path("trunc", "shm");
        let _w2 = FrameRingWriter::create(&trunc, 8, 8, PixelFormat::Rgba8).expect("create");
        let f = OpenOptions::new().write(true).open(&trunc).expect("open");
        f.set_len(RING_HEADER_BYTES as u64 + 10).expect("truncate");
        assert!(FrameRingReader::open(&trunc).is_err());

        // 5. Symlink rejection on both Reader and Writer
        let real = temp_path("real", "shm");
        let link = temp_path("link", "shm");
        let _w3 = FrameRingWriter::create(&real, 4, 4, PixelFormat::Rgba8).expect("create real");
        symlink(&real, &link).expect("create symlink");
        assert!(
            FrameRingReader::open(&link).is_err(),
            "reader must reject symlink"
        );
        assert!(
            FrameRingWriter::create(&link, 4, 4, PixelFormat::Rgba8).is_err(),
            "writer must reject symlink"
        );

        let _ = std::fs::remove_file(&bad_magic);
        let _ = std::fs::remove_file(&trunc);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);
    }

    pub(super) struct PrivateTestDir(PathBuf);

    impl PrivateTestDir {
        pub(super) fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/gp-fr-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir private test dir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            Self(dir)
        }

        pub(super) fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for PrivateTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn surface_port_server_rejects_symlink_regular_file_and_active_socket() {
        let dir = PrivateTestDir::new("sec");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let reg = dir.join("reg-file.txt");
        std::fs::write(&reg, b"keep").expect("write");
        assert!(SurfacePortServer::bind(&reg, Arc::clone(&wake)).is_err());
        assert_eq!(std::fs::read(&reg).expect("still intact"), b"keep");
        assert!(
            !local_sock::lock_file_path(&reg).exists(),
            "rejecting a regular file must not create a lock file"
        );

        let link = dir.join("sock-link.sock");
        symlink(&reg, &link).expect("symlink");
        assert!(SurfacePortServer::bind(&link, Arc::clone(&wake)).is_err());

        let sock = dir.join("active.sock");
        let s1 = SurfacePortServer::bind(&sock, Arc::clone(&wake)).expect("bind s1");
        let mode = std::fs::symlink_metadata(&sock)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert!(
            local_sock::lock_file_path(&sock).exists(),
            "SurfacePortServer must hold <sock>.lock"
        );
        assert!(SurfacePortServer::bind(&sock, Arc::clone(&wake)).is_err());

        drop(s1);
        assert!(!sock.exists(), "socket path must be unlinked on Drop");
    }

    #[test]
    fn surface_port_server_uses_lock_refuses_permissive_parent_and_drops_fast() {
        let dir = PrivateTestDir::new("lockperm");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        // Permissive 0750 parent directory must be refused without silently chmodding it.
        let loose = dir.join("loose");
        std::fs::create_dir(&loose).expect("mkdir loose");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o750))
            .expect("chmod 0750");
        let loose_sock = loose.join("surface.sock");
        assert!(
            SurfacePortServer::bind(&loose_sock, Arc::clone(&wake)).is_err(),
            "SurfacePortServer must reject 0750 parent directory"
        );
        assert_eq!(
            std::fs::symlink_metadata(&loose)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750,
            "refused parent directory mode must remain unchanged"
        );

        // Clean bind acquires <sock>.lock and shuts down promptly via self-pipe on Drop.
        let sock = dir.join("clean.sock");
        let srv = SurfacePortServer::bind(&sock, wake).expect("bind clean");
        assert!(local_sock::lock_file_path(&sock).exists());
        let t0 = Instant::now();
        drop(srv);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "SurfacePortServer::drop must wake poll(2) immediately without sleep"
        );
        assert!(!sock.exists());
    }

    #[test]
    fn surface_port_end_to_end_streaming_configure_input_resize_and_drop() {
        let dir = PrivateTestDir::new("e2e");
        let sock = dir.join("e2e.sock");
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_bg = Arc::clone(&wake_count);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_bg.fetch_add(1, Ordering::SeqCst);
        });

        let server = SurfacePortServer::bind(&sock, wake).expect("bind server");

        let meta = SurfaceMeta {
            title: "Plasma Test".to_owned(),
            app_id: "glyph.test.plasma".to_owned(),
            ..SurfaceMeta::default()
        };
        let mut client =
            SurfacePortClient::connect(&sock, meta.clone(), 8, 6, PixelFormat::Rgba8, true)
                .expect("connect client");
        let initial_ring = client.ring_path().to_path_buf();
        assert!(initial_ring.exists());

        // 1. Server receives Connected event with matching SurfaceId.
        let ev = server
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Connected event");
        let surface_id = match ev {
            ExternalSurfaceEvent::Connected {
                surface,
                meta: recv_meta,
            } => {
                assert_eq!(surface, client.surface_id());
                assert_eq!(recv_meta.title, "Plasma Test");
                surface
            }
            other => panic!("expected Connected, got {other:?}"),
        };

        // 2. Producer publishes a frame; server receives matching PixelFrame.
        let px1 = solid_rgba(8, 6, [12, 34, 56, 255]);
        let serial1 = client.publish_frame(&px1, None).expect("publish frame 1");
        assert_eq!(serial1, 1);
        match server
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Frame 1 event")
        {
            ExternalSurfaceEvent::Frame {
                surface,
                frame,
                serial,
                ack_configure,
            } => {
                assert_eq!(surface, surface_id);
                assert_eq!(serial, 1);
                assert_eq!(ack_configure, None);
                assert_eq!(frame.width, 8);
                assert_eq!(frame.height, 6);
                assert!(frame.premultiplied);
                assert_eq!(frame.data, px1);
            }
            other => panic!("expected Frame 1, got {other:?}"),
        }

        // 3. Server sends Configure + Input to producer.
        let cfg = WindowConfigure {
            serial: ConfigureSerial(42),
            width: 16.0,
            height: 12.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        };
        server.send(
            surface_id,
            SurfacePortResponse::Configure { configure: cfg },
        );
        server.send(
            surface_id,
            SurfacePortResponse::Input {
                event: SurfaceInput::PointerMotion {
                    x: 5.5,
                    y: 7.25,
                    mods: crate::Modifiers::default(),
                },
            },
        );

        let r1 = client
            .recv_response_timeout(Duration::from_secs(2))
            .expect("Configure response");
        assert_eq!(r1, SurfacePortResponse::Configure { configure: cfg });
        let r2 = client
            .recv_response_timeout(Duration::from_secs(2))
            .expect("Input response");
        assert_eq!(
            r2,
            SurfacePortResponse::Input {
                event: SurfaceInput::PointerMotion {
                    x: 5.5,
                    y: 7.25,
                    mods: crate::Modifiers::default(),
                },
            }
        );

        // 4. Producer resizes ring, updates meta, and publishes acked frame.
        client.resize(16, 12).expect("resize ring");
        let resized_ring = client.ring_path().to_path_buf();
        assert_ne!(resized_ring, initial_ring);
        assert!(resized_ring.exists());

        client
            .update_meta(Some("Plasma Resized".to_owned()), Some(true))
            .expect("update_meta");
        match server
            .recv_event_timeout(Duration::from_secs(2))
            .expect("MetaUpdated event")
        {
            ExternalSurfaceEvent::MetaUpdated {
                surface,
                title,
                urgent,
            } => {
                assert_eq!(surface, surface_id);
                assert_eq!(title.as_deref(), Some("Plasma Resized"));
                assert_eq!(urgent, Some(true));
            }
            other => panic!("expected MetaUpdated, got {other:?}"),
        }

        let px2 = solid_rgba(16, 12, [200, 100, 50, 255]);
        client
            .publish_frame(&px2, Some(42))
            .expect("publish resized frame");
        match server
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Frame 2 event")
        {
            ExternalSurfaceEvent::Frame {
                surface,
                frame,
                ack_configure,
                ..
            } => {
                assert_eq!(surface, surface_id);
                assert_eq!(ack_configure, Some(42));
                assert_eq!(frame.width, 16);
                assert_eq!(frame.height, 12);
                assert_eq!(frame.data, px2);
            }
            other => panic!("expected Frame 2, got {other:?}"),
        }

        // 5. Dropping client sends Bye, removes its SHM ring files, and server emits Disconnected.
        drop(client);
        assert!(
            !initial_ring.exists(),
            "initial ring file must be cleaned up on Drop"
        );
        assert!(
            !resized_ring.exists(),
            "resized ring file must be cleaned up on Drop"
        );

        match server
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Disconnected event")
        {
            ExternalSurfaceEvent::Disconnected { surface } => {
                assert_eq!(surface, surface_id);
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }

        assert!(wake_count.load(Ordering::SeqCst) >= 5);

        drop(server);
        assert!(!sock.exists(), "server socket must be cleaned up on Drop");
    }

    #[test]
    fn surface_port_server_rejects_symlink_ring_in_hello_and_supports_multiple_producers() {
        let dir = PrivateTestDir::new("multi");
        let sock = dir.join("multi-sec.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let server = SurfacePortServer::bind(&sock, wake).expect("bind server");

        // Malicious client sends a symlink as ring_path in Hello -> server responds with Error.
        let real_ring = temp_path("hello-real", "shm");
        let link_ring = temp_path("hello-link", "shm");
        let _w = FrameRingWriter::create(&real_ring, 4, 4, PixelFormat::Rgba8).expect("create");
        symlink(&real_ring, &link_ring).expect("symlink");

        let mut raw_stream = UnixStream::connect(&sock).expect("connect raw");
        let bad_hello = SurfacePortRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            meta: SurfaceMeta::default(),
            ring_path: link_ring.to_string_lossy().into_owned(),
            width: 4,
            height: 4,
            format: PixelFormat::Rgba8,
            premultiplied: false,
        };
        write_json_line(&mut raw_stream, &bad_hello).expect("send bad hello");
        let mut reader = BufReader::new(raw_stream);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).expect("read error resp");
        let resp: SurfacePortResponse =
            serde_json::from_str(resp_line.trim()).expect("parse error resp");
        assert!(
            matches!(resp, SurfacePortResponse::Error { .. }),
            "expected Error for symlink ring_path, got {resp:?}"
        );
        drop(reader);

        // Two legitimate concurrent producers get unique SurfaceIds and stream independently.
        let mut c1 = SurfacePortClient::connect(
            &sock,
            SurfaceMeta {
                title: "Producer A".to_owned(),
                ..SurfaceMeta::default()
            },
            4,
            4,
            PixelFormat::Rgba8,
            false,
        )
        .expect("connect c1");
        let mut c2 = SurfacePortClient::connect(
            &sock,
            SurfaceMeta {
                title: "Producer B".to_owned(),
                ..SurfaceMeta::default()
            },
            4,
            4,
            PixelFormat::Rgba8,
            false,
        )
        .expect("connect c2");
        assert_ne!(c1.surface_id(), c2.surface_id());

        let px_a = solid_rgba(4, 4, [1, 2, 3, 255]);
        let px_b = solid_rgba(4, 4, [4, 5, 6, 255]);
        c1.publish_frame(&px_a, None).expect("pub a");
        c2.publish_frame(&px_b, None).expect("pub b");

        let mut seen_connected = 0usize;
        let mut seen_frames = HashMap::new();
        for _ in 0..4 {
            match server
                .recv_event_timeout(Duration::from_secs(2))
                .expect("event")
            {
                ExternalSurfaceEvent::Connected { .. } => seen_connected += 1,
                ExternalSurfaceEvent::Frame { surface, frame, .. } => {
                    seen_frames.insert(surface, frame.data);
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert_eq!(seen_connected, 2);
        assert_eq!(seen_frames.get(&c1.surface_id()), Some(&px_a));
        assert_eq!(seen_frames.get(&c2.surface_id()), Some(&px_b));

        drop(c1);
        drop(c2);
        drop(server);
        let _ = std::fs::remove_file(&link_ring);
        let _ = std::fs::remove_file(&real_ring);
    }

    #[test]
    fn frame_ring_reader_survives_ftruncate_to_zero_without_sigbus() {
        let path = temp_path("sigbus-trunc", "shm");
        let mut writer =
            FrameRingWriter::create(&path, 8, 8, PixelFormat::Rgba8).expect("create ring");
        let reader = FrameRingReader::open(&path).expect("open ring");

        let px = solid_rgba(8, 8, [9, 8, 7, 255]);
        writer.write_frame(&px).expect("write initial frame");

        // Hostile producer truncates the ring file to 0 bytes after open().
        let f = OpenOptions::new().write(true).open(&path).expect("open");
        f.set_len(0).expect("truncate to 0");

        let res = reader.read_latest();
        assert!(
            res.is_err(),
            "reading from a truncated ring must return Err instead of SIGBUS, got {res:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn frame_ring_writer_refuses_preexisting_file_and_reader_rejects_world_readable() {
        let path = temp_path("preexist", "shm");
        std::fs::write(&path, b"pre-created").expect("pre-create");
        assert!(
            FrameRingWriter::create(&path, 4, 4, PixelFormat::Rgba8).is_err(),
            "O_CREAT|O_EXCL must refuse pre-existing files"
        );
        let _ = std::fs::remove_file(&path);

        let loose = temp_path("loose-mode", "shm");
        let _w = FrameRingWriter::create(&loose, 4, 4, PixelFormat::Rgba8).expect("create");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(
            FrameRingReader::open(&loose).is_err(),
            "reader must reject group/world-readable ring files"
        );
        let _ = std::fs::remove_file(&loose);
    }

    #[test]
    fn persistent_line_reader_survives_mid_line_timeouts() {
        use std::io::Read;
        struct ChunkedTimeoutReader {
            chunks: VecDeque<Result<Vec<u8>, ErrorKind>>,
        }
        impl Read for ChunkedTimeoutReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.chunks.pop_front() {
                    Some(Ok(bytes)) => {
                        let n = bytes.len().min(buf.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        Ok(n)
                    }
                    Some(Err(kind)) => Err(std::io::Error::new(kind, "simulated timeout")),
                    None => Ok(0),
                }
            }
        }
        let mut reader = BufReader::new(ChunkedTimeoutReader {
            chunks: VecDeque::from([
                Ok(b"{\"type\":".to_vec()),
                Err(ErrorKind::WouldBlock),
                Ok(b"\"bye\"}\n".to_vec()),
            ]),
        });
        let mut buf = Vec::new();
        assert!(matches!(
            read_line_persistent(&mut reader, &mut buf, MAX_SURFACE_PORT_LINE_BYTES),
            LineRead::Timeout
        ));
        match read_line_persistent(&mut reader, &mut buf, MAX_SURFACE_PORT_LINE_BYTES) {
            LineRead::Line(s) => assert_eq!(s, "{\"type\":\"bye\"}\n"),
            _ => panic!("expected complete line after timeout"),
        }
    }
}

#[cfg(test)]
mod gpu_frame_tests {
    use super::*;

    struct PrivateGpuDir(PathBuf);

    impl PrivateGpuDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/gp-gpu-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir private gpu dir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            Self(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for PrivateGpuDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn gpu_frame(surface: u64, id: u32, serial: u64, ack: Option<u64>) -> ExternalSurfaceEvent {
        ExternalSurfaceEvent::GpuFrame {
            surface: SurfaceId(surface),
            handle: GpuSurfaceHandle::IoSurface {
                iosurface_id: id,
                width: 32,
                height: 16,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
            serial,
            ack_configure: ack,
        }
    }

    fn cpu_frame(surface: u64, serial: u64, ack: Option<u64>) -> ExternalSurfaceEvent {
        ExternalSurfaceEvent::Frame {
            surface: SurfaceId(surface),
            frame: PixelFrame {
                width: 2,
                height: 2,
                stride: 8,
                format: PixelFormat::Rgba8,
                premultiplied: false,
                data: vec![0; 16],
            },
            serial,
            ack_configure: ack,
        }
    }

    #[test]
    fn gpu_frame_ready_wire_round_trip() {
        let req = SurfacePortRequest::GpuFrameReady {
            iosurface_id: 0x1234,
            width: 1280,
            height: 720,
            format: PixelFormat::Xrgb8,
            premultiplied: false,
            serial: 9,
            ack_configure: Some(4),
        };
        let line = serde_json::to_string(&req).expect("encode");
        assert!(line.contains("\"type\":\"gpu_frame_ready\""), "{line}");
        let back: SurfacePortRequest = serde_json::from_str(&line).expect("decode");
        assert_eq!(back, req);
    }

    #[test]
    fn event_queue_coalesces_cpu_and_gpu_frames_latest_wins() {
        let mut q = SurfaceEventQueue::default();
        q.push(cpu_frame(1, 1, Some(3)));
        q.push(gpu_frame(1, 50, 1, None));
        q.push(ExternalSurfaceEvent::MetaUpdated {
            surface: SurfaceId(1),
            title: Some("t".to_owned()),
            urgent: None,
        });
        q.push(gpu_frame(1, 51, 2, None));
        q.push(gpu_frame(2, 70, 1, Some(8)));
        let out = q.drain();
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(matches!(out[0], ExternalSurfaceEvent::MetaUpdated { .. }));
        match &out[1] {
            ExternalSurfaceEvent::GpuFrame {
                surface,
                handle: GpuSurfaceHandle::IoSurface { iosurface_id, .. },
                serial,
                ack_configure,
            } => {
                assert_eq!(*surface, SurfaceId(1));
                assert_eq!(*iosurface_id, 51, "latest GPU frame wins");
                assert_eq!(*serial, 2);
                assert_eq!(
                    *ack_configure,
                    Some(3),
                    "the CPU frame's ack carries forward"
                );
            }
            other => panic!("expected surface 1 GpuFrame, got {other:?}"),
        }
        assert!(matches!(
            out[2],
            ExternalSurfaceEvent::GpuFrame {
                surface: SurfaceId(2),
                ack_configure: Some(8),
                ..
            }
        ));

        // A CPU frame supersedes a pending GPU frame, and Disconnected drops both kinds.
        q.push(gpu_frame(3, 90, 1, None));
        q.push(cpu_frame(3, 4, None));
        let out = q.drain();
        assert!(
            matches!(out[..], [ExternalSurfaceEvent::Frame { serial: 4, .. }]),
            "{out:?}"
        );
        q.push(gpu_frame(4, 91, 1, None));
        q.push(ExternalSurfaceEvent::Disconnected {
            surface: SurfaceId(4),
        });
        let out = q.drain();
        assert!(
            matches!(out[..], [ExternalSurfaceEvent::Disconnected { .. }]),
            "{out:?}"
        );
    }

    /// Client → server → `ExternalSurfaceEvent::GpuFrame`, with frames coalesced while the
    /// host is not draining. Waits on the server's wake callback, never on a clock.
    #[test]
    fn surface_port_gpu_frames_reach_the_host_coalesced() {
        let dir = PrivateGpuDir::new("e2e");
        let sock = dir.join("e2e.sock");
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().map(|tx| tx.send(()));
        });
        let server = SurfacePortServer::bind(&sock, wake).expect("bind");
        let mut client = SurfacePortClient::connect(
            &sock,
            SurfaceMeta::default(),
            4,
            4,
            PixelFormat::Bgra8,
            true,
        )
        .expect("connect");
        let wait = Duration::from_secs(5);
        assert!(matches!(
            server.recv_event_timeout(wait),
            Some(ExternalSurfaceEvent::Connected { .. })
        ));
        wake_rx.recv_timeout(wait).expect("Connected wake");

        // Local validation refuses before anything is sent.
        assert!(client
            .publish_iosurface_frame(0, 8, 8, PixelFormat::Bgra8, true, None)
            .is_err());
        assert!(client
            .publish_iosurface_frame(5, 0, 8, PixelFormat::Bgra8, true, None)
            .is_err());

        for (id, ack) in [(11, Some(2)), (12, None), (13, None)] {
            client
                .publish_iosurface_frame(id, 640, 480, PixelFormat::Rgba8, false, ack)
                .expect("publish");
        }
        client
            .update_meta(Some("barrier".to_owned()), None)
            .expect("meta barrier");
        // Three frames and the meta update are queued once four wakes have fired.
        for _ in 0..4 {
            wake_rx.recv_timeout(wait).expect("wake");
        }
        let out = server.drain_events();
        assert_eq!(out.len(), 2, "{out:?}");
        match &out[0] {
            ExternalSurfaceEvent::GpuFrame {
                surface,
                handle:
                    GpuSurfaceHandle::IoSurface {
                        iosurface_id,
                        width,
                        height,
                        format,
                        premultiplied,
                    },
                serial,
                ack_configure,
            } => {
                assert_eq!(*surface, client.surface_id());
                assert_eq!(
                    (*iosurface_id, *width, *height, *format, *premultiplied),
                    (13, 640, 480, PixelFormat::Rgba8, false)
                );
                assert_eq!(*serial, 3);
                assert_eq!(*ack_configure, Some(2));
            }
            other => panic!("expected GpuFrame, got {other:?}"),
        }
        assert!(matches!(out[1], ExternalSurfaceEvent::MetaUpdated { .. }));
    }

    /// The server refuses an id-0 / oversized GPU frame and folds a stale serial's ack into
    /// the next delivered frame.
    #[test]
    fn surface_port_server_validates_gpu_frames_and_carries_stale_acks() {
        let dir = PrivateGpuDir::new("raw");
        let sock = dir.join("raw.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind");
        let ring = dir.join("raw-ring.shm");
        let _w = FrameRingWriter::create(&ring, 4, 4, PixelFormat::Bgra8).expect("ring");
        let mut raw = UnixStream::connect(&sock).expect("connect");
        let send = |raw: &mut UnixStream, req: &SurfacePortRequest| {
            write_json_line(raw, req).expect("send");
        };
        send(
            &mut raw,
            &SurfacePortRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
                meta: SurfaceMeta::default(),
                ring_path: ring.to_string_lossy().into_owned(),
                width: 4,
                height: 4,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
        );
        let mut reader = BufReader::new(raw.try_clone().expect("clone"));
        let mut next_response = || {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read response");
            serde_json::from_str::<SurfacePortResponse>(line.trim()).expect("parse response")
        };
        assert!(matches!(
            next_response(),
            SurfacePortResponse::Welcome { .. }
        ));
        let wait = Duration::from_secs(5);
        assert!(matches!(
            server.recv_event_timeout(wait),
            Some(ExternalSurfaceEvent::Connected { .. })
        ));
        let gpu =
            |id: u32, w: u32, serial: u64, ack: Option<u64>| SurfacePortRequest::GpuFrameReady {
                iosurface_id: id,
                width: w,
                height: 8,
                format: PixelFormat::Bgra8,
                premultiplied: true,
                serial,
                ack_configure: ack,
            };
        send(&mut raw, &gpu(0, 8, 1, None));
        assert!(matches!(next_response(), SurfacePortResponse::Error { .. }));
        send(&mut raw, &gpu(7, MAX_RING_DIM + 1, 1, None));
        assert!(matches!(next_response(), SurfacePortResponse::Error { .. }));

        send(&mut raw, &gpu(7, 8, 5, None));
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::GpuFrame { serial: 5, .. }) => {}
            other => panic!("expected GpuFrame 5, got {other:?}"),
        }
        send(&mut raw, &gpu(8, 8, 3, Some(9))); // stale: dropped, ack carried
        send(&mut raw, &gpu(9, 8, 6, None));
        match server.recv_event_timeout(wait) {
            Some(ExternalSurfaceEvent::GpuFrame {
                serial: 6,
                ack_configure: Some(9),
                handle:
                    GpuSurfaceHandle::IoSurface {
                        iosurface_id: 9, ..
                    },
                ..
            }) => {}
            other => panic!("expected GpuFrame 6 carrying ack 9, got {other:?}"),
        }
        raw.shutdown(Shutdown::Both).expect("shutdown raw producer");
        assert!(matches!(
            server.recv_event_timeout(wait),
            Some(ExternalSurfaceEvent::Disconnected { .. })
        ));
        let _ = std::fs::remove_file(&ring);
    }
}

/// SurfacePort teardown with no read-timeout polling: `Drop` must end every producer
/// thread through socket shutdown, whatever state the producer is in.
#[cfg(test)]
mod surface_port_teardown_tests {
    use std::sync::mpsc;

    use super::tests::PrivateTestDir;
    use super::*;

    /// Shutdown must end a reader, not the Hello deadline: half of it tells the two apart.
    const HANG_BOUND: Duration = Duration::from_millis(HANDSHAKE_TIMEOUT.as_millis() as u64 / 2);

    struct Rig {
        _dir: PrivateTestDir,
        server: SurfacePortServer,
        ring: PathBuf,
        _writer: FrameRingWriter,
        raw: UnixStream,
        responses: BufReader<UnixStream>,
    }

    impl Rig {
        fn connect(label: &str) -> Self {
            let dir = PrivateTestDir::new(label);
            let sock = dir.join("s.sock");
            let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind");
            let ring = dir.join("ring.shm");
            let writer = FrameRingWriter::create(&ring, 4, 4, PixelFormat::Bgra8).expect("ring");
            let raw = UnixStream::connect(&sock).expect("connect");
            let responses = BufReader::new(raw.try_clone().expect("clone"));
            Self {
                _dir: dir,
                server,
                ring,
                _writer: writer,
                raw,
                responses,
            }
        }

        fn next_response(&mut self) -> SurfacePortResponse {
            let mut line = String::new();
            self.responses.read_line(&mut line).expect("read response");
            serde_json::from_str(line.trim()).expect("parse response")
        }

        /// Complete Hello and wait for the server's `Connected`.
        fn hello(&mut self) {
            let hello = SurfacePortRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
                meta: SurfaceMeta::default(),
                ring_path: self.ring.to_string_lossy().into_owned(),
                width: 4,
                height: 4,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            };
            write_json_line(&mut self.raw, &hello).expect("send Hello");
            assert!(matches!(
                self.next_response(),
                SurfacePortResponse::Welcome { .. }
            ));
            assert!(matches!(
                self.server.recv_event_timeout(HANG_BOUND),
                Some(ExternalSurfaceEvent::Connected { .. })
            ));
        }

        /// Drop the server on another thread; it must return, and the producer must see
        /// its stream end.
        fn drop_server_and_expect_eof(self) {
            let Self {
                _dir,
                server,
                mut responses,
                ..
            } = self;
            let (done_tx, done_rx) = mpsc::channel();
            let dropper = thread::spawn(move || {
                drop(server);
                let _ = done_tx.send(());
            });
            done_rx
                .recv_timeout(HANG_BOUND)
                .expect("SurfacePortServer::drop hung on a producer");
            dropper.join().expect("join dropper");
            let mut rest = String::new();
            assert_eq!(responses.read_line(&mut rest).expect("read after drop"), 0);
        }
    }

    #[test]
    fn drop_ends_a_producer_idle_before_hello() {
        let mut rig = Rig::connect("idle-pre");
        // An answered bad line proves the producer thread is reading.
        rig.raw.write_all(b"not json\n").expect("send");
        assert!(matches!(
            rig.next_response(),
            SurfacePortResponse::Error { .. }
        ));
        rig.drop_server_and_expect_eof();
    }

    #[test]
    fn drop_ends_a_producer_idle_after_hello() {
        let mut rig = Rig::connect("idle-post");
        rig.hello();
        rig.drop_server_and_expect_eof();
    }

    #[test]
    fn drop_ends_a_producer_stuck_mid_line() {
        let mut rig = Rig::connect("stuck");
        rig.hello();
        rig.raw
            .write_all(br#"{"type":"Fra"#)
            .expect("send partial line");
        rig.drop_server_and_expect_eof();
    }

    #[test]
    fn drop_after_a_producer_half_closes() {
        let mut rig = Rig::connect("half");
        rig.hello();
        rig.raw.shutdown(Shutdown::Write).expect("half-close");
        assert!(matches!(
            rig.server.recv_event_timeout(HANG_BOUND),
            Some(ExternalSurfaceEvent::Disconnected { .. })
        ));
        rig.drop_server_and_expect_eof();
    }

    /// The client's reader blocks without a timeout; the server going away ends it.
    #[test]
    fn client_reader_ends_when_the_server_goes_away() {
        let dir = PrivateTestDir::new("client");
        let sock = dir.join("s.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind");
        let mut client = SurfacePortClient::connect(
            &sock,
            SurfaceMeta::default(),
            4,
            4,
            PixelFormat::Bgra8,
            true,
        )
        .expect("client");
        drop(server);
        assert_eq!(client.recv_response_timeout(HANG_BOUND), None);
        assert!(client.is_disconnected());
    }

    #[test]
    fn default_control_socket_sanitizes_group_name_and_uses_private_runtime_dir() {
        let def = default_control_socket("default").expect("default socket");
        assert_eq!(
            def.file_name().and_then(|s| s.to_str()),
            Some("control-default.sock")
        );
        let empty = default_control_socket("   ").expect("empty falls back to default");
        assert_eq!(empty, def);

        let sanitized = default_control_socket("team/dev:1 work").expect("sanitized group");
        assert_eq!(
            sanitized.file_name().and_then(|s| s.to_str()),
            Some("control-team_dev_1_work.sock")
        );
        let parent = def.parent().expect("socket has parent dir");
        let meta = std::fs::metadata(parent).expect("private runtime dir exists");
        assert_eq!(meta.permissions().mode() & 0o077, 0);
    }
}
