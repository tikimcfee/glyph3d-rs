//! Shared-memory frame ring binary header layout, atomic control block, path/permission
//! validation helpers, and chaining `SIGBUS` guard for safe cross-process header access.

use std::cell::{Cell, UnsafeCell};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Once;

use local_sock::{current_euid, ensure_socket_dir};

use crate::surface::PixelFormat;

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
pub(super) const RING_CONTROL_OFFSET: usize = 32;

const MAX_SLOT_BYTES: u64 = (MAX_RING_DIM as u64) * (MAX_RING_DIM as u64) * 4;
/// Maximum serial representable in `latest_packed` (`serial << 2 | slot`).
pub(super) const MAX_PACKED_SERIAL: u64 = u64::MAX >> 2;

pub(super) mod sigbus_guard {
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

    pub(in crate::frame_ring) fn install() {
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
    pub(in crate::frame_ring) fn guard<T>(
        base: *const u8,
        len: usize,
        f: impl FnOnce() -> T,
    ) -> Result<T, ()> {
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
    pub(super) fn from_u32(v: u32) -> Option<Self> {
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
pub(super) struct RingControl {
    /// Atomically packed `(serial << 2) | (slot & 0x3)`. Zero means no frame published yet.
    pub(super) latest_packed: AtomicU64,
    /// Per-slot monotonic frame serial written before transitioning the slot to `Ready`.
    pub(super) slot_serials: [AtomicU64; RING_SLOTS],
    /// Per-slot lock-free state (`RingSlotState`).
    pub(super) slot_states: [AtomicU32; RING_SLOTS],
    _pad: AtomicU32,
}

const _: () =
    assert!(RING_CONTROL_OFFSET + std::mem::size_of::<RingControl>() <= RING_HEADER_BYTES);
const _: () = assert!(RING_CONTROL_OFFSET.is_multiple_of(std::mem::align_of::<RingControl>()));

pub(super) fn pack_latest(serial: u64, slot: usize) -> u64 {
    let clamped = serial.min(MAX_PACKED_SERIAL);
    (clamped << 2) | ((slot as u64) & 0x3)
}

pub(super) fn unpack_latest(packed: u64) -> Option<(u64, usize)> {
    let serial = packed >> 2;
    if serial == 0 {
        return None;
    }
    let slot = (packed & 0x3) as usize;
    (slot < RING_SLOTS).then_some((serial, slot))
}

/// Validated immutable geometry of one SHM frame ring (encoded in header bytes `0..32`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RingGeometry {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) stride: u32,
    pub(super) format: PixelFormat,
    pub(super) slot_bytes: usize,
}

impl RingGeometry {
    /// Validate producer dimensions and return `(geometry, total_file_bytes)`.
    pub(super) fn from_dims(
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<(Self, usize), String> {
        let (stride, slot_bytes_u64, total_bytes) = validate_dims(width, height)?;
        Ok((
            Self {
                width,
                height,
                stride,
                format,
                slot_bytes: slot_bytes_u64 as usize,
            },
            total_bytes,
        ))
    }

    /// Encode the 128-byte initial SHM ring header (immutable prefix `0..32`, zeroed control block).
    pub(super) fn encode_header(&self) -> [u8; RING_HEADER_BYTES] {
        let mut hdr_bytes = [0u8; RING_HEADER_BYTES];
        hdr_bytes[0..4].copy_from_slice(&RING_MAGIC);
        hdr_bytes[4..8].copy_from_slice(&RING_VERSION.to_ne_bytes());
        hdr_bytes[8..12].copy_from_slice(&self.width.to_ne_bytes());
        hdr_bytes[12..16].copy_from_slice(&self.height.to_ne_bytes());
        hdr_bytes[16..20].copy_from_slice(&self.stride.to_ne_bytes());
        hdr_bytes[20..24].copy_from_slice(&encode_pixel_format(self.format).to_ne_bytes());
        hdr_bytes[24..32].copy_from_slice(&(self.slot_bytes as u64).to_ne_bytes());
        hdr_bytes
    }

    /// Decode and validate the immutable 32-byte SHM header prefix against `file_len`.
    pub(super) fn decode_header(
        path: &Path,
        raw_hdr: &[u8; 32],
        file_len: u64,
    ) -> Result<Self, String> {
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

        Ok(Self {
            width,
            height,
            stride,
            format,
            slot_bytes: slot_bytes as usize,
        })
    }

    pub(super) fn slot_offset(&self, slot: usize) -> u64 {
        (RING_HEADER_BYTES + slot * self.slot_bytes) as u64
    }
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

pub(super) fn verify_private_regular_file(
    path: &Path,
    fd_meta: &std::fs::Metadata,
) -> Result<(), String> {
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

pub(super) fn unlink_if_same_inode(path: &Path, expected: (u64, u64)) {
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
