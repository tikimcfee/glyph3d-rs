//! Lock-free 3-slot SHM pixel frame ring producer ([`FrameRingWriter`]) and consumer
//! ([`FrameRingReader`]).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use memmap2::{MmapMut, MmapOptions};

use super::shm::{
    pack_latest, sigbus_guard, unlink_if_same_inode, unpack_latest, verify_private_regular_file,
    RingControl, RingGeometry, RingSlotState, MAX_PACKED_SERIAL, RING_CONTROL_OFFSET,
    RING_HEADER_BYTES, RING_SLOTS,
};
use crate::surface::{PixelFormat, PixelFrame};

/// Producer side of a lock-free 3-slot SHM pixel frame ring.
///
/// Maps only the 128-byte header page (for atomic `RingControl`) and writes pixel slots
/// via `pwrite` (`FileExt::write_all_at`), eliminating `MAP_SHARED` pixel aliasing.
pub struct FrameRingWriter {
    path: PathBuf,
    inode: (u64, u64),
    file: File,
    geom: RingGeometry,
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
        let (geom, total_bytes) = RingGeometry::from_dims(width, height, format)?;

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

            let hdr_bytes = geom.encode_header();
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
            geom,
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
        self.geom.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.geom.height
    }

    #[must_use]
    pub fn stride(&self) -> u32 {
        self.geom.stride
    }

    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.geom.format
    }

    #[must_use]
    pub fn slot_bytes(&self) -> usize {
        self.geom.slot_bytes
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
        if pixels.len() != self.geom.slot_bytes {
            return Err(format!(
                "pixel buffer size {} does not match ring slot size {}",
                pixels.len(),
                self.geom.slot_bytes
            ));
        }

        let slot = self.acquire_slot()?;
        let offset = self.geom.slot_offset(slot);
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
    geom: RingGeometry,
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
        let geom = RingGeometry::decode_header(path, &raw_hdr, file_len)?;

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
            geom,
            control_mmap,
            poisoned: AtomicBool::new(false),
        })
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.geom.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.geom.height
    }

    #[must_use]
    pub fn stride(&self) -> u32 {
        self.geom.stride
    }

    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.geom.format
    }

    #[must_use]
    pub fn slot_bytes(&self) -> usize {
        self.geom.slot_bytes
    }

    pub(super) fn with_control<T>(&self, f: impl FnOnce(&RingControl) -> T) -> Result<T, String> {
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
        let offset = self.geom.slot_offset(slot);
        let mut data = vec![0u8; self.geom.slot_bytes];
        self.file
            .read_exact_at(&mut data, offset)
            .map_err(|e| format!("failed reading ring slot {slot} (possible truncation): {e}"))?;
        Ok(data)
    }

    fn finish_held_slot(
        &self,
        slot: usize,
        actual_serial: u64,
        premultiplied: bool,
    ) -> Result<(PixelFrame, u64), String> {
        let data_res = self.read_slot_bytes(slot);
        let _ = self.with_control(|ctrl| {
            ctrl.slot_states[slot].store(RingSlotState::Free as u32, Ordering::Release);
        });
        let data = data_res?;
        Ok((
            PixelFrame {
                width: self.geom.width,
                height: self.geom.height,
                stride: self.geom.stride,
                format: self.geom.format,
                premultiplied,
                data,
            },
            actual_serial,
        ))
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
            return self
                .finish_held_slot(slot, actual_serial, premultiplied)
                .map(Some);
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
        self.finish_held_slot(slot, actual_serial, premultiplied)
            .map(Some)
    }
}
