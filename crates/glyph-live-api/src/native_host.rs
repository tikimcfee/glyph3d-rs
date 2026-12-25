//! Native `rustc` implementation of [`Host<T>`] backed by
//! [`glyph_plugin_abi::ScopedHandleTable`].

use core::cell::RefCell;
use core::marker::PhantomData;

use glyph_plugin_abi::{AbiDigest, ClaimOutcome, HotHandle, ScopedHandleTable};

use crate::LIVE_API_ABI_DIGEST;

thread_local! {
    static TABLE: RefCell<ScopedHandleTable> = RefCell::new(ScopedHandleTable::new(16));
}

/// Scoped, non-reentrant, ABA-proof generational capability handle mirroring
/// `std::relax::Host<T>` for native `rustc` builds, unit tests, and promoted resident programs.
///
/// Backed by [`glyph_plugin_abi::ScopedHandleTable`]: carries a 64-bit
/// `(table_tag28 << 36) | (slot_gen20 << 16) | slot16` token whose generation never wraps and
/// validates `(TypeId, size_of, align_of, AbiDigest)` plus non-reentrancy on every borrow.
pub struct Host<T: 'static> {
    handle: HotHandle,
    _marker: PhantomData<*mut T>,
}

impl<T: 'static> Copy for Host<T> {}
impl<T: 'static> Clone for Host<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: 'static> core::fmt::Debug for Host<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Host")
            .field("handle", &self.handle)
            .finish()
    }
}

struct ScopeGuard(HotHandle);
impl Drop for ScopeGuard {
    fn drop(&mut self) {
        TABLE.with(|t| t.borrow_mut().unregister(self.0));
    }
}

struct BusyGuard(HotHandle);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        TABLE.with(|t| t.borrow_mut().end_borrow(self.0));
    }
}

impl<T: 'static> Host<T> {
    /// Underlying 64-bit ABA-proof generational token for diagnostics and tests.
    #[must_use]
    pub const fn handle(self) -> HotHandle {
        self.handle
    }

    /// Lend `object` to `f` synchronously on the current thread; every copy of the handle
    /// becomes stale (with its slot generation advanced) as soon as `with_scoped` returns or
    /// unwinds. Tags the handle with compile-time [`LIVE_API_ABI_DIGEST`] (zero runtime
    /// hashing; `ScopedHandleTable` also enforces exact `TypeId`, size, and alignment).
    pub fn with_scoped<R>(object: &mut T, f: impl FnOnce(Host<T>) -> R) -> R {
        Self::with_scoped_abi(object, LIVE_API_ABI_DIGEST, f)
    }

    /// Like [`Self::with_scoped`], tagging the handle with an explicit 128-bit [`AbiDigest`].
    pub fn with_scoped_abi<R>(object: &mut T, abi: AbiDigest, f: impl FnOnce(Host<T>) -> R) -> R {
        let handle = TABLE
            .with(|t| t.borrow_mut().register(object, abi))
            .expect("native Host<T> scoped handle table exhausted");
        let _guard = ScopeGuard(handle);
        f(Host {
            handle,
            _marker: PhantomData,
        })
    }

    /// Resolve this capability handle, checking liveness, table tag, generation, type/ABI
    /// identity, and non-reentrancy with zero runtime hashing.
    pub fn with<R>(self, f: impl FnOnce(&mut T) -> R) -> Result<R, String> {
        match self.with_abi(LIVE_API_ABI_DIGEST, f) {
            ClaimOutcome::Claimed(v) => Ok(v),
            ClaimOutcome::Busy => Err("host handle is already borrowed (busy)".to_owned()),
            ClaimOutcome::Invalid => {
                Err("host handle is stale, invalid, or ABI-mismatched".to_owned())
            }
        }
    }

    /// Resolve this capability handle against an explicit 128-bit [`AbiDigest`], returning
    /// the tri-state [`ClaimOutcome`] (`Claimed` / `Busy` / `Invalid`).
    pub fn with_abi<R>(self, abi: AbiDigest, f: impl FnOnce(&mut T) -> R) -> ClaimOutcome<R> {
        let ptr = TABLE.with(|t| t.borrow_mut().begin_borrow::<T>(self.handle, abi));
        let ptr = match ptr {
            ClaimOutcome::Claimed(p) => p,
            ClaimOutcome::Busy => return ClaimOutcome::Busy,
            ClaimOutcome::Invalid => return ClaimOutcome::Invalid,
        };
        let _busy = BusyGuard(self.handle);
        // SAFETY: `ScopeGuard` unregisters `self.handle` before the `&mut T` passed to
        // `with_scoped*` ends; `ScopedHandleTable::begin_borrow` verified `table_tag`,
        // `slot_gen`, `TypeId::of::<T>()`, `(size_of, align_of)`, `abi`, and non-reentrant
        // `IDLE -> BUSY` state (restored by `BusyGuard` even on unwind).
        ClaimOutcome::Claimed(f(unsafe { &mut *ptr }))
    }
}
