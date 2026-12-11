//! wl_shm pools: read-only client memory maps with a SIGBUS guard. A client may truncate the
//! file behind a pool at any time; touching the lost pages raises SIGBUS. Reads run inside a
//! guard whose handler replaces the faulting page with zeroes and records the fault, so the
//! copy completes and the caller reports an error instead of the compositor dying.
use crate::linux::sys::*;
use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;

#[derive(Debug, PartialEq, Eq)]
pub enum ShmError {
    BadFd,
    TooSmall,
    Map,
    BadBuffer,
    Truncated,
}

/// Fallback/baseline page size constant (tests use this; runtime SIGBUS handler queries `_SC_PAGESIZE`).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "baseline constant for shm tests")
)]
pub const PAGE: usize = 4096;

/// Maximum accepted wl_shm buffer width/height (matches `glyph_port::MAX_RING_DIM`).
pub const MAX_SHM_DIM: usize = 4096;

/// Runtime system page size (queried via `sysconf(_SC_PAGESIZE)` on install).
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);

struct SavedAction(UnsafeCell<sigaction_t>);
// SAFETY: written once inside `INSTALL.call_once` before `on_sigbus` is registered, then read-only.
unsafe impl Sync for SavedAction {}

static OLD_SIGBUS: SavedAction = SavedAction(UnsafeCell::new(sigaction_t {
    handler: 0,
    mask: [0; 16],
    flags: 0,
    restorer: 0,
}));

thread_local! {
    static GUARD_LO: Cell<usize> = const { Cell::new(0) };
    static GUARD_HI: Cell<usize> = const { Cell::new(0) };
    static FAULTED: Cell<bool> = const { Cell::new(false) };
}
static INSTALL: Once = Once::new();

extern "C" fn on_sigbus(sig: i32, info: *const u8, ctx: *mut c_void) {
    // si_addr sits at offset 16 of siginfo_t on 64-bit Linux.
    // SAFETY: the kernel passes a valid siginfo_t (SA_SIGINFO); si_addr is at offset 16 on 64-bit Linux.
    let addr = unsafe { std::ptr::read_unaligned(info.add(16) as *const usize) };
    let (lo, hi) = (GUARD_LO.with(|c| c.get()), GUARD_HI.with(|c| c.get()));
    if addr >= lo && addr < hi {
        let page_size = PAGE_SIZE.load(Ordering::Relaxed);
        let page = addr & !(page_size - 1);
        // SAFETY: replaces exactly the one faulting page, which lies inside a mapping this thread is reading (checked against the guard range).
        let r = unsafe {
            mmap(
                page as *mut c_void,
                page_size,
                PROT_READ,
                MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if r as usize == page {
            FAULTED.with(|c| c.set(true));
            return;
        }
    }
    // Not ours: chain to the previously installed handler, or restore it (SIG_DFL/SIG_IGN).
    // SAFETY: `OLD_SIGBUS` was initialized once in `install_handler` before this handler was installed.
    let old = unsafe { *OLD_SIGBUS.0.get() };
    if old.handler != 0 && old.handler != 1 {
        if (old.flags & SA_SIGINFO) != 0 {
            // SAFETY: previous action had SA_SIGINFO, so its handler has the 3-arg signature.
            let prev: extern "C" fn(i32, *const u8, *mut c_void) =
                unsafe { std::mem::transmute(old.handler) };
            prev(sig, info, ctx);
            return;
        }
        // SAFETY: previous action was a standard 1-arg signal handler.
        let prev: extern "C" fn(i32) = unsafe { std::mem::transmute(old.handler) };
        prev(sig);
        return;
    }
    // SAFETY: restores the saved previous disposition (SIG_DFL or SIG_IGN); the retried access proceeds under it.
    unsafe { sigaction(sig, &old, std::ptr::null_mut()) };
}
fn install_handler() {
    INSTALL.call_once(|| {
        // SAFETY: _SC_PAGESIZE is a valid sysconf name on Linux.
        let ps = unsafe { sysconf(_SC_PAGESIZE) };
        if ps > 0 {
            let ps_u = ps as usize;
            if ps_u.is_power_of_two() && ps_u >= 4096 {
                PAGE_SIZE.store(ps_u, Ordering::Relaxed);
            }
        }
        let act = sigaction_t {
            handler: on_sigbus as extern "C" fn(i32, *const u8, *mut c_void) as usize,
            mask: [0; 16],
            flags: SA_SIGINFO | SA_NODEFER,
            restorer: 0,
        };
        // SAFETY: `act` is a live sigaction_t; `OLD_SIGBUS` is written once here before returning.
        unsafe { sigaction(SIGBUS, &act, OLD_SIGBUS.0.get()) };
    });
}

pub struct Pool {
    base: *mut u8,
    len: usize,
    fd: OwnedFd,
    /// Set once a read hit a truncated page; those pages are zeroes from then on.
    poisoned: Cell<bool>,
}
// SAFETY: `base` points at a private read-only mapping owned by this Pool; nothing else aliases it, so moving the Pool between threads is sound (its Cell is only touched by the owning thread).
unsafe impl Send for Pool {}

fn file_len(fd: &OwnedFd) -> Result<u64, ShmError> {
    let f = File::from(fd.try_clone().map_err(|_| ShmError::BadFd)?);
    f.metadata().map(|m| m.len()).map_err(|_| ShmError::BadFd)
}
fn map(fd: &OwnedFd, len: usize) -> Result<*mut u8, ShmError> {
    if len == 0 {
        return Err(ShmError::TooSmall);
    }
    if file_len(fd)? < len as u64 {
        return Err(ShmError::TooSmall);
    }
    // SAFETY: maps `len` bytes of an fd we own, read-only; the result is checked below.
    let p = unsafe {
        mmap(
            std::ptr::null_mut(),
            len,
            PROT_READ,
            MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if p as isize == -1 {
        Err(ShmError::Map)
    } else {
        Ok(p as *mut u8)
    }
}

impl Pool {
    pub fn new(fd: OwnedFd, size: usize) -> Result<Pool, ShmError> {
        install_handler();
        let base = map(&fd, size)?;
        Ok(Pool {
            base,
            len: size,
            fd,
            poisoned: Cell::new(false),
        })
    }
    pub fn len(&self) -> usize {
        self.len
    }
    /// Pools only grow.
    pub fn resize(&mut self, size: usize) -> Result<(), ShmError> {
        if size < self.len {
            return Err(ShmError::TooSmall);
        }
        let base = map(&self.fd, size)?;
        // SAFETY: `base`/`len` are the previous mapping, still owned by this Pool and replaced above.
        unsafe { munmap(self.base as *mut c_void, self.len) };
        self.base = base;
        self.len = size;
        Ok(())
    }
    /// Copies `out.len()` bytes from `offset`. `Truncated` if the client shrank the file under us
    /// (the copy still completes, with zeroes for the lost pages).
    pub fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), ShmError> {
        let end = offset.checked_add(out.len()).ok_or(ShmError::BadBuffer)?;
        if end > self.len {
            return Err(ShmError::BadBuffer);
        }
        if out.is_empty() {
            return Ok(());
        }
        if self.poisoned.get() {
            return Err(ShmError::Truncated);
        }
        let src = self.base as usize + offset;
        // Volatile accesses and fences: the handler writes these from a signal, so the
        // compiler must not reorder or drop them around the copy.
        use std::sync::atomic::{compiler_fence, Ordering};
        // SAFETY: a const thread-local Cell; the volatile write keeps the store visible to the SIGBUS handler.
        GUARD_LO.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), self.base as usize) });
        // SAFETY: a const thread-local Cell; the volatile write keeps the store visible to the SIGBUS handler.
        GUARD_HI.with(|c| unsafe {
            std::ptr::write_volatile(c.as_ptr(), self.base as usize + self.len)
        });
        // SAFETY: a const thread-local Cell; the volatile write keeps the store visible to the SIGBUS handler.
        FAULTED.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), false) });
        compiler_fence(Ordering::SeqCst);
        // SAFETY: `src..src+out.len()` is inside the mapping (checked against `self.len` above) and `out` is a distinct buffer; a truncated page faults into the guard handler, which maps zeroes.
        unsafe { std::ptr::copy_nonoverlapping(src as *const u8, out.as_mut_ptr(), out.len()) };
        compiler_fence(Ordering::SeqCst);
        // SAFETY: a const thread-local Cell; the volatile write keeps the store visible to the SIGBUS handler.
        GUARD_LO.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), 0) });
        // SAFETY: a const thread-local Cell; the volatile write keeps the store visible to the SIGBUS handler.
        GUARD_HI.with(|c| unsafe { std::ptr::write_volatile(c.as_ptr(), 0) });
        // SAFETY: a const thread-local Cell, read volatile because the SIGBUS handler may have written it.
        if FAULTED.with(|c| unsafe { std::ptr::read_volatile(c.as_ptr()) }) {
            self.poisoned.set(true);
            Err(ShmError::Truncated)
        } else {
            Ok(())
        }
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: `base`/`len` are this Pool's own mapping, unmapped exactly once.
        unsafe { munmap(self.base as *mut c_void, self.len) };
    }
}

pub const ARGB8888: u32 = 0;
pub const XRGB8888: u32 = 1;

/// The formats `wl_shm` advertises: the two `ShmFormat` carries.
pub fn format_supported(f: u32) -> bool {
    matches!(f, ARGB8888 | XRGB8888)
}

/// A buffer inside a pool. Validated against the pool size on creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferSpec {
    pub offset: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub format: u32,
}
impl BufferSpec {
    pub fn new(
        pool_len: usize,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: u32,
    ) -> Result<Self, ShmError> {
        if offset < 0 || width <= 0 || height <= 0 || stride <= 0 || !format_supported(format) {
            return Err(ShmError::BadBuffer);
        }
        let (o, w, h, s) = (
            offset as usize,
            width as usize,
            height as usize,
            stride as usize,
        );
        if w > MAX_SHM_DIM || h > MAX_SHM_DIM {
            return Err(ShmError::BadBuffer);
        }
        if s < w.checked_mul(4).ok_or(ShmError::BadBuffer)? {
            return Err(ShmError::BadBuffer);
        }
        let end = s
            .checked_mul(h - 1)
            .and_then(|v| v.checked_add(o))
            .and_then(|v| v.checked_add(w * 4))
            .ok_or(ShmError::BadBuffer)?;
        if end > pool_len {
            return Err(ShmError::BadBuffer);
        }
        Ok(Self {
            offset: o,
            width: w,
            height: h,
            stride: s,
            format,
        })
    }
}
/// Copies rows `y0..y1` of a buffer into `out` as tightly packed rows (`width*4` bytes each).
pub fn copy_rows(
    pool: &Pool,
    b: &BufferSpec,
    y0: usize,
    y1: usize,
    out: &mut Vec<u8>,
) -> Result<(), ShmError> {
    let y1 = y1.min(b.height);
    if y0 >= y1 {
        return Ok(());
    }
    let row = b.width * 4;
    let start = out.len();
    out.resize(start + (y1 - y0) * row, 0);
    let mut res = Ok(());
    for (i, y) in (y0..y1).enumerate() {
        let r = pool.read(
            b.offset + y * b.stride,
            &mut out[start + i * row..start + (i + 1) * row],
        );
        if r.is_err() {
            res = r;
        }
    }
    res
}
