//! ABA-proof 64-bit generational handle tables for hot-reloaded plugins and live host handles.
//!
//! Adapted from the slot-table design in `anomalyco/blood` (`std/hot.blood` & `std/hot/rt.blood`,
//! MIT):
//!
//! - Every handle is an opaque 64-bit token:
//!   `(table_tag28 << 36) | (slot_gen20 << 16) | slot16`.
//! - Slot `0` is reserved and never allocated (`HotHandle::NULL == HotHandle(0)` is always
//!   invalid).
//! - Each table gets a deterministic, monotonically assigned non-zero 28-bit `table_tag`
//!   (distinct across up to `2^28 - 1` tables in one process), so handles minted by table A fail
//!   validation against table B on the very first compare — even for slot 1, gen 1.
//! - The 20-bit per-slot generation advances on every release (`1..=SLOT_GEN_MAX`) and **never
//!   wraps**: releasing a slot at `SLOT_GEN_MAX` parks it permanently `FREE` at `slot_gen = 0`
//!   off the free list, so a stale gen-1 handle can never alias a later occupant.
//! - Every slot runs a 4-state atomic lifecycle (`FREE=0`, `IDLE=1`, `TAKEN=2`, `BUSY=3`) packed
//!   with its 48-bit generation (`(gen48 << 16) | state`). Claims validate bounds, generation,
//!   ownership (`current_tid` for thread-pinned handles, any thread for shared handles),
//!   `(size_of::<T>(), align_of::<T>())`, [`TypeId`], and a 128-bit [`AbiDigest`] before touching
//!   any payload pointer.
//! - [`HotTable`] owns boxed payloads across hot-reload generations; [`ScopedHandleTable`] applies
//!   the exact same generational token & ABI guard to synchronous thread-local `&mut T` scopes
//!   (such as `glyph_live_api::Host<LiveCtx>`).

use core::any::TypeId;
use core::cell::UnsafeCell;
use core::fmt;
use core::mem::{align_of, size_of};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::abi_digest::AbiDigest;

/// Maximum addressable live slots per table (`1..=65535`; slot `0` is reserved).
pub const MAX_HOT_SLOTS: usize = 65_535;
/// Default capacity for [`HotTable::new`].
pub const DEFAULT_HOT_SLOTS: usize = 1024;
/// Maximum 20-bit per-slot generation (`1,048,575` lives). Past this, the slot retires forever.
pub const HOT_SLOT_GEN_MAX: u32 = 0x000F_FFFF;
/// Maximum 28-bit per-table tag.
pub const HOT_TABLE_TAG_MAX: u32 = 0x0FFF_FFFF;

const SLOT_MASK: u64 = 0xFFFF;
const GEN_SHIFT: u32 = 16;
const SLOT_GEN_MASK: u64 = HOT_SLOT_GEN_MAX as u64;
const TABLE_TAG_SHIFT: u32 = 36;
const IMG_GEN_SHIFT: u32 = 20;
const IMG_GEN_MASK: u64 = (HOT_TABLE_TAG_MAX as u64) << IMG_GEN_SHIFT;

const STATE_MASK: u64 = 0xFFFF;
const STATE_FREE: u64 = 0;
const STATE_IDLE: u64 = 1;
const STATE_TAKEN: u64 = 2;
const STATE_BUSY: u64 = 3;

const OWNER_SHARED: u64 = 0;

static NEXT_TABLE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_THREAD_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static CURRENT_TID: u64 = NEXT_THREAD_ID.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn current_tid() -> u64 {
    CURRENT_TID.with(|&id| id)
}

#[inline]
fn derive_table_tag() -> u32 {
    let seq = NEXT_TABLE_ID.fetch_add(1, Ordering::Relaxed);
    (((seq - 1) % (HOT_TABLE_TAG_MAX as u64)) as u32) + 1
}

#[inline]
const fn pack_gen48(table_tag: u32, slot_gen: u32) -> u64 {
    (((table_tag & HOT_TABLE_TAG_MAX) as u64) << IMG_GEN_SHIFT)
        | ((slot_gen & HOT_SLOT_GEN_MAX) as u64)
}

/// Advance the 20-bit per-slot generation inside a 48-bit `(table_tag28 << 20) | slot_gen20`
/// generation word. Never wraps: advancing past [`HOT_SLOT_GEN_MAX`] produces `slot_gen == 0`
/// (the retired sentinel, keeping `table_tag` intact).
#[inline]
#[must_use]
pub const fn next_gen48(gen48: u64) -> u64 {
    let slot_gen = gen48 & SLOT_GEN_MASK;
    let next_slot = if slot_gen >= SLOT_GEN_MASK {
        0
    } else {
        slot_gen + 1
    };
    (gen48 & IMG_GEN_MASK) | next_slot
}

#[inline]
const fn is_live_gen48(gen48: u64) -> bool {
    (gen48 & SLOT_GEN_MASK) != 0
}

#[inline]
const fn pack_word(gen48: u64, state: u64) -> u64 {
    (gen48 << GEN_SHIFT) | (state & STATE_MASK)
}

/// Opaque 64-bit ABA-proof generational handle:
/// `(table_tag28 << 36) | (slot_gen20 << 16) | slot16`.
#[repr(transparent)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct HotHandle(u64);

impl HotHandle {
    /// Permanently invalid zero handle.
    pub const NULL: Self = Self(0);

    /// Reconstruct a handle from a raw 64-bit C-ABI integer.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// Raw 64-bit token suitable for crossing C-ABI or FFI boundaries.
    #[must_use]
    pub const fn to_raw(self) -> u64 {
        self.0
    }

    /// True if this is the null handle.
    #[must_use]
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }

    /// 16-bit slot index (`0` is reserved/invalid; live slots are `1..=cap`).
    #[must_use]
    pub const fn slot_index(self) -> u16 {
        (self.0 & SLOT_MASK) as u16
    }

    /// 20-bit per-slot generation (`1..=HOT_SLOT_GEN_MAX` for live handles; `0` is retired/invalid).
    #[must_use]
    pub const fn slot_gen(self) -> u32 {
        ((self.0 >> GEN_SHIFT) & SLOT_GEN_MASK) as u32
    }

    /// 28-bit per-table identity tag.
    #[must_use]
    pub const fn table_tag(self) -> u32 {
        (self.0 >> TABLE_TAG_SHIFT) as u32
    }

    /// Combined 48-bit `(table_tag28 << 20) | slot_gen20` generation word.
    #[must_use]
    pub const fn gen48(self) -> u64 {
        self.0 >> GEN_SHIFT
    }

    #[inline]
    const fn from_parts(gen48: u64, slot: u16) -> Self {
        Self((gen48 << GEN_SHIFT) | (slot as u64))
    }
}

impl fmt::Debug for HotHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HotHandle(tag=0x{:07x}, gen={}, slot={})",
            self.table_tag(),
            self.slot_gen(),
            self.slot_index()
        )
    }
}

/// Tri-state outcome for non-trapping handle claims.
#[derive(Debug, PartialEq, Eq)]
pub enum ClaimOutcome<T> {
    /// Claim succeeded; payload or closure result is returned.
    Claimed(T),
    /// Handle is live and matches `(T, AbiDigest, owner)`, but is currently checked out (`BUSY` or
    /// `TAKEN`) by this thread or another thread.
    Busy,
    /// Handle is null, out-of-bounds, stale, retired, wrong-table, wrong-type, wrong-ABI, or
    /// owned by another thread (for thread-pinned handles).
    Invalid,
}

impl<T> ClaimOutcome<T> {
    /// Convert [`ClaimOutcome::Claimed`] into `Some(T)`, folding `Busy`/`Invalid` to `None`.
    #[must_use]
    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Claimed(v) => Some(v),
            Self::Busy | Self::Invalid => None,
        }
    }
}

struct ErasedBox {
    ptr: *mut u8,
    type_id: TypeId,
    drop_fn: unsafe fn(*mut u8),
}

// SAFETY: `ErasedBox::new` requires `T: Send + 'static`, so ownership (and dropping via `Drop`)
// may safely move across threads.
unsafe impl Send for ErasedBox {}

impl ErasedBox {
    fn new<T: Send + 'static>(value: T) -> Self {
        unsafe fn drop_typed<T>(raw: *mut u8) {
            // SAFETY: `raw` was produced by `Box::into_raw(Box::new(value)).cast::<u8>()`.
            let _ = unsafe { Box::from_raw(raw.cast::<T>()) };
        }
        let ptr = Box::into_raw(Box::new(value)).cast::<u8>();
        Self {
            ptr,
            type_id: TypeId::of::<T>(),
            drop_fn: drop_typed::<T>,
        }
    }

    unsafe fn into_inner<T: 'static>(self) -> T {
        debug_assert_eq!(self.type_id, TypeId::of::<T>());
        let ptr = self.ptr;
        core::mem::forget(self);
        // SAFETY: caller verified `self.type_id == TypeId::of::<T>()` under exclusive `BUSY` state.
        *unsafe { Box::from_raw(ptr.cast::<T>()) }
    }

    unsafe fn as_ref<T: 'static>(&self) -> &T {
        debug_assert_eq!(self.type_id, TypeId::of::<T>());
        // SAFETY: caller verified `self.type_id == TypeId::of::<T>()` under exclusive `BUSY` state.
        unsafe { &*self.ptr.cast::<T>() }
    }

    unsafe fn as_mut<T: 'static>(&mut self) -> &mut T {
        debug_assert_eq!(self.type_id, TypeId::of::<T>());
        // SAFETY: caller verified `self.type_id == TypeId::of::<T>()` under exclusive `BUSY` state.
        unsafe { &mut *self.ptr.cast::<T>() }
    }
}

impl Drop for ErasedBox {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is still owned whenever `Drop` runs (`into_inner` forgets `self`).
        unsafe { (self.drop_fn)(self.ptr) };
    }
}

struct HotSlot {
    /// Packed `(gen48 << 16) | state`.
    state_word: AtomicU64,
    /// Atomic descriptor fields for lock-free pre-CAS / `Busy`-vs-`Invalid` checks.
    size: AtomicU64,
    align: AtomicU64,
    abi_lo: AtomicU64,
    abi_hi: AtomicU64,
    /// `OWNER_SHARED` (`0`) for shared handles, or creator's non-zero `current_tid()`.
    owner_tid: AtomicU64,
    /// ABA-safe intrusive free-list link (`0` = end of list).
    next_free: AtomicU32,
    /// Exact Rust [`TypeId`] bound to the current slot generation (persists while `TAKEN` so
    /// [`HotTable::try_put`] cannot swap a different same-size type into a leased slot).
    slot_type_id: UnsafeCell<Option<TypeId>>,
    /// Payload accessed strictly under exclusive `BUSY` or `FREE`-reserved ownership.
    payload: UnsafeCell<Option<ErasedBox>>,
}

impl HotSlot {
    fn empty() -> Self {
        Self {
            state_word: AtomicU64::new(0),
            size: AtomicU64::new(0),
            align: AtomicU64::new(0),
            abi_lo: AtomicU64::new(0),
            abi_hi: AtomicU64::new(0),
            owner_tid: AtomicU64::new(0),
            next_free: AtomicU32::new(0),
            slot_type_id: UnsafeCell::new(None),
            payload: UnsafeCell::new(None),
        }
    }

    fn meta_matches(&self, size: usize, align: usize, abi: AbiDigest, tid: u64) -> bool {
        let owner = self.owner_tid.load(Ordering::Relaxed);
        let owner_ok = owner == OWNER_SHARED || owner == tid;
        owner_ok
            && self.size.load(Ordering::Relaxed) == size as u64
            && self.align.load(Ordering::Relaxed) == align as u64
            && self.abi_lo.load(Ordering::Relaxed) == abi.lo
            && self.abi_hi.load(Ordering::Relaxed) == abi.hi
    }
}

/// Fixed-capacity, lock-free, ABA-proof generational handle table owning boxed values across
/// hot-reload generations.
pub struct HotTable {
    table_tag: u32,
    slots: Box<[HotSlot]>,
    /// Next never-used slot index (`1..=cap`, `cap + 1` when exhausted).
    bump: AtomicU32,
    /// Tagged lock-free stack head: `(aba_tag48 << 16) | slot16` (`0` = empty).
    free_head: AtomicU64,
}

// SAFETY: `HotSlot` coordinates all payload and `slot_type_id` mutations through atomic
// `state_word` transitions (`FREE`/`IDLE`/`TAKEN`/`BUSY`), atomic descriptor fields, and
// `owner_tid` thread affinity. Every stored payload is `T: Send + 'static`.
unsafe impl Sync for HotTable {}
// SAFETY: Every payload stored in `HotTable` is `T: Send + 'static`, so moving or dropping the
// table on another thread is sound.
unsafe impl Send for HotTable {}

struct RestoreStateGuard<'a> {
    slot: &'a HotSlot,
    target_word: u64,
    armed: bool,
}

impl<'a> RestoreStateGuard<'a> {
    fn new(slot: &'a HotSlot, gen48: u64, state: u64) -> Self {
        Self {
            slot,
            target_word: pack_word(gen48, state),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreStateGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.slot
                .state_word
                .store(self.target_word, Ordering::Release);
        }
    }
}

impl HotTable {
    /// Create a table with [`DEFAULT_HOT_SLOTS`] capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_HOT_SLOTS)
    }

    /// Create a table holding up to `capacity` live slots (clamped to `1..=MAX_HOT_SLOTS`).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.clamp(1, MAX_HOT_SLOTS);
        let mut vec = Vec::with_capacity(cap + 1);
        for _ in 0..=cap {
            vec.push(HotSlot::empty());
        }
        let slots = vec.into_boxed_slice();
        let table_tag = derive_table_tag();
        Self {
            table_tag,
            slots,
            bump: AtomicU32::new(1),
            free_head: AtomicU64::new(0),
        }
    }

    /// Maximum number of simultaneous live slots in this table.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.slots.len() - 1
    }

    /// This table's deterministic non-zero 28-bit identity tag (distinct across up to
    /// `HOT_TABLE_TAG_MAX` tables created in one process).
    #[must_use]
    pub fn table_tag(&self) -> u32 {
        self.table_tag
    }

    /// Insert a thread-pinned value (`T: Send + 'static`) tagged with `abi`. Only the inserting
    /// thread may access, lease, or remove it (enforced via `owner_tid` affinity; `T: Send`
    /// ensures dropping the table itself on another thread remains sound). Returns `Err(value)`
    /// without dropping `value` if the table is full or every slot has retired.
    pub fn insert_pinned<T: Send + 'static>(
        &self,
        value: T,
        abi: AbiDigest,
    ) -> Result<HotHandle, T> {
        self.insert_inner(value, abi, current_tid())
    }

    /// Insert a cross-thread value (`T: Send + 'static`) tagged with `abi`. Any thread may claim
    /// exclusive access one at a time via atomic `IDLE -> BUSY` transitions. Returns `Err(value)`
    /// without dropping `value` if the table is full.
    pub fn insert_shared<T: Send + 'static>(
        &self,
        value: T,
        abi: AbiDigest,
    ) -> Result<HotHandle, T> {
        self.insert_inner(value, abi, OWNER_SHARED)
    }

    fn insert_inner<T: Send + 'static>(
        &self,
        value: T,
        abi: AbiDigest,
        owner_tid: u64,
    ) -> Result<HotHandle, T> {
        let Some((slot_idx, gen48)) = self.reserve_slot() else {
            return Err(value);
        };
        let slot = &self.slots[slot_idx as usize];
        slot.size.store(size_of::<T>() as u64, Ordering::Relaxed);
        slot.align.store(align_of::<T>() as u64, Ordering::Relaxed);
        slot.abi_lo.store(abi.lo, Ordering::Relaxed);
        slot.abi_hi.store(abi.hi, Ordering::Relaxed);
        slot.owner_tid.store(owner_tid, Ordering::Relaxed);
        // SAFETY: `reserve_slot` grants exclusive ownership of this `FREE` slot until we publish
        // `STATE_IDLE` with `Release`.
        unsafe {
            *slot.slot_type_id.get() = Some(TypeId::of::<T>());
            *slot.payload.get() = Some(ErasedBox::new(value));
        }
        slot.state_word
            .store(pack_word(gen48, STATE_IDLE), Ordering::Release);
        Ok(HotHandle::from_parts(gen48, slot_idx))
    }

    /// Scoped immutable borrow: transitions `IDLE -> BUSY`, runs `f(&T)`, and always restores
    /// `BUSY -> IDLE` (including on panic unwind).
    pub fn try_with<T: 'static, R>(
        &self,
        handle: HotHandle,
        abi: AbiDigest,
        f: impl FnOnce(&T) -> R,
    ) -> ClaimOutcome<R> {
        let slot = match self.claim_for::<T>(handle, abi, STATE_IDLE) {
            ClaimOutcome::Claimed(slot) => slot,
            ClaimOutcome::Busy => return ClaimOutcome::Busy,
            ClaimOutcome::Invalid => return ClaimOutcome::Invalid,
        };
        let _restore = RestoreStateGuard::new(slot, handle.gen48(), STATE_IDLE);
        // SAFETY: slot is exclusively `BUSY` and `claim_for` verified `TypeId::of::<T>()`,
        // `(size, align)`, `abi`, and `owner_tid`; `_restore` returns it to `IDLE` even on unwind.
        let payload = unsafe { (*slot.payload.get()).as_ref() };
        let Some(boxed) = payload else {
            return ClaimOutcome::Invalid;
        };
        // SAFETY: `claim_for` verified `boxed.type_id == TypeId::of::<T>()` under exclusive `BUSY`.
        let value = unsafe { boxed.as_ref::<T>() };
        ClaimOutcome::Claimed(f(value))
    }

    /// Scoped mutable borrow: transitions `IDLE -> BUSY`, runs `f(&mut T)`, and always restores
    /// `BUSY -> IDLE` (including on panic unwind).
    pub fn try_with_mut<T: 'static, R>(
        &self,
        handle: HotHandle,
        abi: AbiDigest,
        f: impl FnOnce(&mut T) -> R,
    ) -> ClaimOutcome<R> {
        let slot = match self.claim_for::<T>(handle, abi, STATE_IDLE) {
            ClaimOutcome::Claimed(slot) => slot,
            ClaimOutcome::Busy => return ClaimOutcome::Busy,
            ClaimOutcome::Invalid => return ClaimOutcome::Invalid,
        };
        let _restore = RestoreStateGuard::new(slot, handle.gen48(), STATE_IDLE);
        // SAFETY: slot is exclusively `BUSY` and `claim_for` verified type/ABI/owner.
        let payload = unsafe { (*slot.payload.get()).as_mut() };
        let Some(boxed) = payload else {
            return ClaimOutcome::Invalid;
        };
        // SAFETY: `claim_for` verified `boxed.type_id == TypeId::of::<T>()` under exclusive `BUSY`.
        let value = unsafe { boxed.as_mut::<T>() };
        ClaimOutcome::Claimed(f(value))
    }

    /// Lease the owned `T` out of `handle`, leaving the slot `TAKEN` until [`Self::try_put`].
    pub fn try_take<T: 'static>(&self, handle: HotHandle, abi: AbiDigest) -> ClaimOutcome<T> {
        let slot = match self.claim_for::<T>(handle, abi, STATE_IDLE) {
            ClaimOutcome::Claimed(slot) => slot,
            ClaimOutcome::Busy => return ClaimOutcome::Busy,
            ClaimOutcome::Invalid => return ClaimOutcome::Invalid,
        };
        let mut restore = RestoreStateGuard::new(slot, handle.gen48(), STATE_IDLE);
        // SAFETY: slot is exclusively `BUSY` and type/ABI/owner are verified.
        let taken = unsafe { (*slot.payload.get()).take() };
        let Some(boxed) = taken else {
            return ClaimOutcome::Invalid;
        };
        restore.disarm();
        slot.state_word
            .store(pack_word(handle.gen48(), STATE_TAKEN), Ordering::Release);
        // SAFETY: `claim_for` verified `boxed.type_id == TypeId::of::<T>()`.
        ClaimOutcome::Claimed(unsafe { boxed.into_inner::<T>() })
    }

    /// Restore a value leased by [`Self::try_take`], transitioning `TAKEN -> IDLE`.
    /// Returns `Err(value)` without dropping `value` if `handle` is not currently `TAKEN` or no
    /// longer matches `(TypeId::of::<T>(), abi, owner)`.
    ///
    /// Note: a slot left in `TAKEN` cannot be removed via [`Self::try_remove`] or
    /// [`Self::try_drop`] until restored via [`Self::try_put`].
    pub fn try_put<T: Send + 'static>(
        &self,
        handle: HotHandle,
        abi: AbiDigest,
        value: T,
    ) -> Result<(), T> {
        let slot = match self.claim_taken_meta::<T>(handle, abi) {
            Some(slot) => slot,
            None => return Err(value),
        };
        // SAFETY: slot is exclusively `BUSY` (transitioned from `TAKEN`) and `slot_type_id`
        // matched `TypeId::of::<T>()`.
        unsafe {
            *slot.payload.get() = Some(ErasedBox::new(value));
        }
        slot.state_word
            .store(pack_word(handle.gen48(), STATE_IDLE), Ordering::Release);
        Ok(())
    }

    /// Atomically remove `T`, advance the slot's 20-bit generation, and recycle (or retire at
    /// [`HOT_SLOT_GEN_MAX`]) the slot. Stale copies of `handle` fail deterministically thereafter.
    pub fn try_remove<T: 'static>(&self, handle: HotHandle, abi: AbiDigest) -> ClaimOutcome<T> {
        let slot = match self.claim_for::<T>(handle, abi, STATE_IDLE) {
            ClaimOutcome::Claimed(slot) => slot,
            ClaimOutcome::Busy => return ClaimOutcome::Busy,
            ClaimOutcome::Invalid => return ClaimOutcome::Invalid,
        };
        let mut restore = RestoreStateGuard::new(slot, handle.gen48(), STATE_IDLE);
        // SAFETY: slot is exclusively `BUSY` and type/ABI/owner are verified.
        let taken = unsafe { (*slot.payload.get()).take() };
        let Some(boxed) = taken else {
            return ClaimOutcome::Invalid;
        };
        restore.disarm();
        self.release_slot(handle.slot_index(), handle.gen48());
        // SAFETY: `claim_for` verified `boxed.type_id == TypeId::of::<T>()`.
        ClaimOutcome::Claimed(unsafe { boxed.into_inner::<T>() })
    }

    /// Destroy the value in `handle` and advance/retire its slot generation. Returns `true` if
    /// destroyed, `false` if invalid, stale, mistyped, wrong-ABI, wrong-thread, or busy.
    pub fn try_drop<T: 'static>(&self, handle: HotHandle, abi: AbiDigest) -> bool {
        matches!(self.try_remove::<T>(handle, abi), ClaimOutcome::Claimed(_))
    }

    fn slot_for(&self, handle: HotHandle) -> Option<&HotSlot> {
        let idx = handle.slot_index() as usize;
        if idx == 0
            || idx > self.capacity()
            || handle.slot_gen() == 0
            || handle.table_tag() != self.table_tag
        {
            return None;
        }
        Some(&self.slots[idx])
    }

    fn claim_for<T: 'static>(
        &self,
        handle: HotHandle,
        abi: AbiDigest,
        expected_state: u64,
    ) -> ClaimOutcome<&HotSlot> {
        let Some(slot) = self.slot_for(handle) else {
            return ClaimOutcome::Invalid;
        };
        let gen48 = handle.gen48();
        let tid = current_tid();

        // Pre-CAS check: reject stale generations and wrong-owner / wrong-ABI / wrong-layout
        // probes BEFORE touching `STATE_BUSY`, so foreign threads probing a pinned handle cannot
        // inflict spurious `Busy` on its legitimate owner.
        let before = slot.state_word.load(Ordering::Acquire);
        if (before >> GEN_SHIFT) != gen48 {
            return ClaimOutcome::Invalid;
        }
        let pre_matches = slot.meta_matches(size_of::<T>(), align_of::<T>(), abi, tid);
        let check = slot.state_word.load(Ordering::Acquire);
        if (check >> GEN_SHIFT) != gen48 || !pre_matches {
            return ClaimOutcome::Invalid;
        }
        let pre_state = check & STATE_MASK;
        if pre_state == STATE_BUSY || pre_state == STATE_TAKEN {
            return ClaimOutcome::Busy;
        }
        if pre_state != expected_state {
            return ClaimOutcome::Invalid;
        }

        let expected_word = pack_word(gen48, expected_state);
        let busy_word = pack_word(gen48, STATE_BUSY);

        match slot.state_word.compare_exchange(
            expected_word,
            busy_word,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // Exclusive `BUSY` ownership: validate atomic metadata + exact `TypeId`.
                let meta_ok = slot.meta_matches(size_of::<T>(), align_of::<T>(), abi, tid);
                // SAFETY: exclusive `BUSY` ownership prevents concurrent access to `slot_type_id`
                // and `payload`.
                let type_ok = meta_ok
                    && unsafe {
                        *slot.slot_type_id.get() == Some(TypeId::of::<T>())
                            && (*slot.payload.get())
                                .as_ref()
                                .is_some_and(|b| b.type_id == TypeId::of::<T>())
                    };
                if type_ok {
                    ClaimOutcome::Claimed(slot)
                } else {
                    slot.state_word.store(expected_word, Ordering::Release);
                    ClaimOutcome::Invalid
                }
            }
            Err(observed) => {
                if (observed >> GEN_SHIFT) != gen48 {
                    return ClaimOutcome::Invalid;
                }
                let state = observed & STATE_MASK;
                if state != STATE_BUSY && state != STATE_TAKEN {
                    return ClaimOutcome::Invalid;
                }
                // Bracket atomic descriptor check with a generation re-read (lock-free seqlock).
                let matches = slot.meta_matches(size_of::<T>(), align_of::<T>(), abi, tid);
                let after = slot.state_word.load(Ordering::Acquire);
                if matches && (after >> GEN_SHIFT) == gen48 {
                    ClaimOutcome::Busy
                } else {
                    ClaimOutcome::Invalid
                }
            }
        }
    }

    fn claim_taken_meta<T: 'static>(&self, handle: HotHandle, abi: AbiDigest) -> Option<&HotSlot> {
        let slot = self.slot_for(handle)?;
        let gen48 = handle.gen48();
        let tid = current_tid();

        // Pre-CAS check avoids toggling `TAKEN -> BUSY` on wrong-owner/wrong-ABI probes.
        let before = slot.state_word.load(Ordering::Acquire);
        if (before >> GEN_SHIFT) != gen48 || (before & STATE_MASK) != STATE_TAKEN {
            return None;
        }
        let pre_matches = slot.meta_matches(size_of::<T>(), align_of::<T>(), abi, tid);
        let check = slot.state_word.load(Ordering::Acquire);
        if (check >> GEN_SHIFT) != gen48 || !pre_matches {
            return None;
        }

        let taken_word = pack_word(gen48, STATE_TAKEN);
        let busy_word = pack_word(gen48, STATE_BUSY);
        slot.state_word
            .compare_exchange(taken_word, busy_word, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let meta_ok = slot.meta_matches(size_of::<T>(), align_of::<T>(), abi, tid);
        // SAFETY: exclusive `BUSY` ownership prevents concurrent access to `slot_type_id`.
        let type_ok = meta_ok && unsafe { *slot.slot_type_id.get() == Some(TypeId::of::<T>()) };
        if type_ok {
            Some(slot)
        } else {
            slot.state_word.store(taken_word, Ordering::Release);
            None
        }
    }

    fn reserve_slot(&self) -> Option<(u16, u64)> {
        let idx = self.pop_free_slot().or_else(|| self.bump_slot())?;
        let slot = &self.slots[idx as usize];
        let prev_gen = slot.state_word.load(Ordering::Acquire) >> GEN_SHIFT;
        let gen48 = if prev_gen == 0 {
            pack_gen48(self.table_tag, 1)
        } else {
            prev_gen
        };
        if !is_live_gen48(gen48) {
            return None;
        }
        Some((idx, gen48))
    }

    fn pop_free_slot(&self) -> Option<u16> {
        let mut head = self.free_head.load(Ordering::Acquire);
        loop {
            let slot_idx = (head & SLOT_MASK) as u16;
            if slot_idx == 0 {
                return None;
            }
            let next_idx = self.slots[slot_idx as usize]
                .next_free
                .load(Ordering::Relaxed) as u64;
            let next_tag = (head >> GEN_SHIFT).wrapping_add(1);
            let next_head = (next_tag << GEN_SHIFT) | (next_idx & SLOT_MASK);
            match self.free_head.compare_exchange_weak(
                head,
                next_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(slot_idx),
                Err(cur) => head = cur,
            }
        }
    }

    fn bump_slot(&self) -> Option<u16> {
        let cap = self.capacity() as u32;
        let mut cur = self.bump.load(Ordering::Acquire);
        loop {
            if cur > cap {
                return None;
            }
            match self
                .bump
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(cur as u16),
                Err(next) => cur = next,
            }
        }
    }

    fn release_slot(&self, slot_idx: u16, gen48: u64) {
        let slot = &self.slots[slot_idx as usize];
        // SAFETY: caller holds exclusive `BUSY` ownership of `slot`.
        unsafe {
            *slot.slot_type_id.get() = None;
        }
        slot.size.store(0, Ordering::Relaxed);
        slot.align.store(0, Ordering::Relaxed);
        slot.abi_lo.store(0, Ordering::Relaxed);
        slot.abi_hi.store(0, Ordering::Relaxed);
        slot.owner_tid.store(0, Ordering::Relaxed);
        let next = next_gen48(gen48);
        slot.state_word
            .store(pack_word(next, STATE_FREE), Ordering::Release);
        if is_live_gen48(next) {
            self.push_free_slot(slot_idx);
        }
        // When `next` has `slot_gen == 0`, the slot is retired permanently off the free list.
    }

    fn push_free_slot(&self, slot_idx: u16) {
        let mut head = self.free_head.load(Ordering::Acquire);
        loop {
            self.slots[slot_idx as usize]
                .next_free
                .store((head & SLOT_MASK) as u32, Ordering::Relaxed);
            let next_tag = (head >> GEN_SHIFT).wrapping_add(1);
            let next_head = (next_tag << GEN_SHIFT) | (slot_idx as u64);
            match self.free_head.compare_exchange_weak(
                head,
                next_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(cur) => head = cur,
            }
        }
    }

    #[cfg(test)]
    fn force_slot_gen_for_test(&self, handle: HotHandle, slot_gen: u32) -> HotHandle {
        let idx = handle.slot_index();
        let slot = &self.slots[idx as usize];
        let state = slot.state_word.load(Ordering::Acquire) & STATE_MASK;
        let new_gen = pack_gen48(self.table_tag, slot_gen);
        slot.state_word
            .store(pack_word(new_gen, state), Ordering::Release);
        HotHandle::from_parts(new_gen, idx)
    }
}

impl Default for HotTable {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HotTable {
    fn drop(&mut self) {
        let allocated = (self.bump.load(Ordering::Relaxed) as usize).min(self.slots.len());
        for slot in &mut self.slots[1..allocated] {
            let _ = slot.payload.get_mut().take();
        }
    }
}

// ---------------------------------------------------------------------------
// Thread-local scoped-borrow generational handle table (for `Host<LiveCtx>`)
// ---------------------------------------------------------------------------

struct ScopedSlot {
    gen48: u64,
    state: u8,
    ptr: usize,
    size: usize,
    align: usize,
    type_id: TypeId,
    abi: AbiDigest,
    next_free: u16,
}

impl ScopedSlot {
    fn empty() -> Self {
        Self {
            gen48: 0,
            state: STATE_FREE as u8,
            ptr: 0,
            size: 0,
            align: 0,
            type_id: TypeId::of::<()>(),
            abi: AbiDigest::ZERO,
            next_free: 0,
        }
    }
}

/// Thread-local, O(1), ABA-proof generational handle table for synchronous `&mut T` scopes
/// (used by native `glyph_live_api::Host<T>` so zero raw pointers escape the scope and stale or
/// re-entered handles fail deterministically with non-wrapping slot retirement).
pub struct ScopedHandleTable {
    table_tag: u32,
    slots: Vec<ScopedSlot>,
    free_head: u16,
}

impl ScopedHandleTable {
    /// Create a thread-local scoped handle table with initial slot capacity `initial_capacity`.
    #[must_use]
    pub fn new(initial_capacity: usize) -> Self {
        let cap = initial_capacity.clamp(1, MAX_HOT_SLOTS);
        let mut slots = Vec::with_capacity(cap + 1);
        slots.push(ScopedSlot::empty()); // reserved slot 0
        Self {
            table_tag: derive_table_tag(),
            slots,
            free_head: 0,
        }
    }

    /// Bind `object` to a fresh ABA-proof [`HotHandle`] tagged with `abi`.
    ///
    /// Caller MUST call [`Self::unregister`] before `object`'s borrow ends (e.g. via RAII guard).
    pub fn register<T: 'static>(&mut self, object: &mut T, abi: AbiDigest) -> Option<HotHandle> {
        let idx = if self.free_head != 0 {
            let i = self.free_head;
            self.free_head = self.slots[i as usize].next_free;
            i
        } else if self.slots.len() <= MAX_HOT_SLOTS {
            let i = self.slots.len() as u16;
            self.slots.push(ScopedSlot::empty());
            i
        } else {
            return None;
        };

        let slot = &mut self.slots[idx as usize];
        let gen48 = if slot.gen48 == 0 {
            pack_gen48(self.table_tag, 1)
        } else {
            slot.gen48
        };
        if !is_live_gen48(gen48) {
            return None;
        }
        slot.gen48 = gen48;
        slot.state = STATE_IDLE as u8;
        slot.ptr = core::ptr::from_mut(object) as usize;
        slot.size = size_of::<T>();
        slot.align = align_of::<T>();
        slot.type_id = TypeId::of::<T>();
        slot.abi = abi;
        Some(HotHandle::from_parts(gen48, idx))
    }

    /// Release `handle`, clearing its pointer and advancing/retiring its 20-bit generation.
    pub fn unregister(&mut self, handle: HotHandle) {
        let idx = handle.slot_index() as usize;
        if idx == 0
            || idx >= self.slots.len()
            || handle.slot_gen() == 0
            || handle.table_tag() != self.table_tag
        {
            return;
        }
        let slot = &mut self.slots[idx];
        if slot.gen48 != handle.gen48() || slot.state == STATE_FREE as u8 {
            return;
        }
        let next = next_gen48(slot.gen48);
        slot.gen48 = next;
        slot.state = STATE_FREE as u8;
        slot.ptr = 0;
        slot.size = 0;
        slot.align = 0;
        slot.abi = AbiDigest::ZERO;
        if is_live_gen48(next) {
            slot.next_free = self.free_head;
            self.free_head = idx as u16;
        }
    }

    /// Begin an exclusive mutable borrow on `handle`, verifying table tag, generation, `(T, size,
    /// align, abi)`, and non-reentrancy. On [`ClaimOutcome::Claimed`], caller MUST call
    /// [`Self::end_borrow`] (even on panic unwind).
    pub fn begin_borrow<T: 'static>(
        &mut self,
        handle: HotHandle,
        abi: AbiDigest,
    ) -> ClaimOutcome<*mut T> {
        let idx = handle.slot_index() as usize;
        if idx == 0
            || idx >= self.slots.len()
            || handle.slot_gen() == 0
            || handle.table_tag() != self.table_tag
        {
            return ClaimOutcome::Invalid;
        }
        let slot = &mut self.slots[idx];
        if slot.gen48 != handle.gen48() {
            return ClaimOutcome::Invalid;
        }
        let matches = slot.type_id == TypeId::of::<T>()
            && slot.size == size_of::<T>()
            && slot.align == align_of::<T>()
            && slot.abi == abi;
        if !matches {
            return ClaimOutcome::Invalid;
        }
        if slot.state == STATE_BUSY as u8 {
            return ClaimOutcome::Busy;
        }
        if slot.state != STATE_IDLE as u8 || slot.ptr == 0 {
            return ClaimOutcome::Invalid;
        }
        slot.state = STATE_BUSY as u8;
        ClaimOutcome::Claimed(slot.ptr as *mut T)
    }

    /// End an exclusive borrow started by [`Self::begin_borrow`].
    pub fn end_borrow(&mut self, handle: HotHandle) {
        let idx = handle.slot_index() as usize;
        if idx == 0 || idx >= self.slots.len() || handle.table_tag() != self.table_tag {
            return;
        }
        let slot = &mut self.slots[idx];
        if slot.gen48 == handle.gen48() && slot.state == STATE_BUSY as u8 {
            slot.state = STATE_IDLE as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn handle_bit_packing_and_non_wrapping_retirement() {
        let table = HotTable::with_capacity(1);
        let abi = AbiDigest::for_contract("test::Counter", "v:u64");

        let h1 = table.insert_pinned(42u64, abi).unwrap();
        assert_eq!(h1.slot_index(), 1);
        assert_eq!(h1.slot_gen(), 1);
        assert_eq!(h1.table_tag(), table.table_tag());
        assert_ne!(h1.table_tag(), 0);
        assert_eq!(HotHandle::from_raw(h1.to_raw()), h1);

        // Remove and re-insert recycles slot 1 with generation 2; h1 is now stale.
        assert_eq!(table.try_remove::<u64>(h1, abi), ClaimOutcome::Claimed(42));
        let h2 = table.insert_pinned(99u64, abi).unwrap();
        assert_eq!(h2.slot_index(), 1);
        assert_eq!(h2.slot_gen(), 2);
        assert_eq!(
            table.try_with::<u64, _>(h1, abi, |v| *v),
            ClaimOutcome::Invalid
        );
        assert_eq!(
            table.try_with::<u64, _>(h2, abi, |v| *v),
            ClaimOutcome::Claimed(99)
        );

        // Force slot 1 to HOT_SLOT_GEN_MAX and release -> slot retires permanently (never wraps to 0/1).
        let h_max = table.force_slot_gen_for_test(h2, HOT_SLOT_GEN_MAX);
        assert_eq!(h_max.slot_gen(), HOT_SLOT_GEN_MAX);
        assert_eq!(
            table.try_remove::<u64>(h_max, abi),
            ClaimOutcome::Claimed(99)
        );
        // Table of capacity 1 is now exhausted because slot 1 retired; value is returned intact.
        assert_eq!(table.insert_pinned(123u64, abi), Err(123u64));
        // Forged slot_gen=0 handle on retired slot is rejected.
        let forged = HotHandle::from_parts(pack_gen48(table.table_tag(), 0), 1);
        assert_eq!(
            table.try_with::<u64, _>(forged, abi, |v| *v),
            ClaimOutcome::Invalid
        );
    }

    #[test]
    fn cross_table_tag_and_abi_and_type_checks_reject_mismatch() {
        let t1 = HotTable::with_capacity(4);
        let t2 = HotTable::with_capacity(4);
        assert_ne!(t1.table_tag(), t2.table_tag());

        let abi_a = AbiDigest::for_contract("test::StateA", "x:u64");
        let abi_b = AbiDigest::for_contract("test::StateB", "x:u64");

        let h1 = t1.insert_pinned(7u64, abi_a).unwrap();
        let _h2 = t2.insert_pinned(8u64, abi_a).unwrap();

        // Cross-table handle fails even though both occupy slot 1, gen 1 with identical ABI!
        assert_eq!(
            t2.try_with::<u64, _>(h1, abi_a, |v| *v),
            ClaimOutcome::Invalid
        );
        // Same-layout ABI drift fails.
        assert_eq!(
            t1.try_with::<u64, _>(h1, abi_b, |v| *v),
            ClaimOutcome::Invalid
        );
        // Same-size different Rust type fails (`i64` vs `u64`).
        assert_eq!(
            t1.try_with::<i64, _>(h1, abi_a, |v| *v),
            ClaimOutcome::Invalid
        );
        // Slot stays intact and valid for the real owner/type/ABI.
        assert_eq!(
            t1.try_with::<u64, _>(h1, abi_a, |v| *v),
            ClaimOutcome::Claimed(7)
        );
    }

    #[test]
    fn reentrancy_reports_busy_and_panic_unwind_restores_idle() {
        let table = HotTable::with_capacity(4);
        let abi = AbiDigest::for_contract("test::Val", "v:u32");
        let h = table.insert_pinned(10u32, abi).unwrap();

        let nested = table.try_with_mut::<u32, _>(h, abi, |v| {
            *v += 5;
            // Re-entering with matching type+ABI reports Busy (not Invalid).
            assert_eq!(table.try_with::<u32, _>(h, abi, |x| *x), ClaimOutcome::Busy);
            // Re-entering with wrong ABI reports Invalid (never leaks Busy on mistyped probe).
            let wrong = AbiDigest::for_contract("test::Other", "v:u32");
            assert_eq!(
                table.try_with::<u32, _>(h, wrong, |x| *x),
                ClaimOutcome::Invalid
            );
            *v
        });
        assert_eq!(nested, ClaimOutcome::Claimed(15));

        // Panic inside closure must restore slot to IDLE via Drop guard.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = table.try_with_mut::<u32, ()>(h, abi, |_| panic!("boom"));
        }));
        assert!(panicked.is_err());
        assert_eq!(
            table.try_with::<u32, _>(h, abi, |v| *v),
            ClaimOutcome::Claimed(15)
        );
    }

    #[test]
    fn take_put_and_thread_pinning_vs_shared_handles() {
        let table = Arc::new(HotTable::with_capacity(8));
        let abi = AbiDigest::for_contract("test::Payload", "s:String");

        let pinned = table.insert_pinned(String::from("local"), abi).unwrap();
        let shared = table.insert_shared(String::from("shared"), abi).unwrap();

        // Take/put roundtrip + Busy while taken + Err(value) when putting back into non-taken slot.
        let taken = table.try_take::<String>(pinned, abi);
        assert_eq!(taken, ClaimOutcome::Claimed(String::from("local")));
        assert_eq!(
            table.try_with::<String, _>(pinned, abi, |s| s.len()),
            ClaimOutcome::Busy
        );
        assert!(table.try_put(pinned, abi, String::from("local2")).is_ok());
        assert_eq!(
            table.try_put(pinned, abi, String::from("extra")),
            Err(String::from("extra"))
        );

        // Another thread cannot touch `pinned`, but can mutate `shared`.
        let t_clone = Arc::clone(&table);
        let jh = std::thread::spawn(move || {
            assert_eq!(
                t_clone.try_with::<String, _>(pinned, abi, |s| s.clone()),
                ClaimOutcome::Invalid
            );
            assert_eq!(
                t_clone.try_with_mut::<String, _>(shared, abi, |s| {
                    s.push_str("-bg");
                    s.clone()
                }),
                ClaimOutcome::Claimed(String::from("shared-bg"))
            );
        });
        jh.join().unwrap();

        assert_eq!(
            table.try_remove::<String>(shared, abi),
            ClaimOutcome::Claimed(String::from("shared-bg"))
        );
        assert!(table.try_drop::<String>(pinned, abi));
        assert!(!table.try_drop::<String>(pinned, abi));
    }

    #[test]
    fn scoped_handle_table_guards_stale_reentrant_and_abi_mismatch() {
        let mut table = ScopedHandleTable::new(4);
        let abi = AbiDigest::for_contract("test::Scope", "n:u64");
        let wrong_abi = AbiDigest::for_contract("test::Scope", "n:u32");
        let mut val = 77u64;

        let h = table.register(&mut val, abi).unwrap();
        assert_eq!(
            table.begin_borrow::<u64>(h, wrong_abi),
            ClaimOutcome::Invalid
        );
        let ptr = match table.begin_borrow::<u64>(h, abi) {
            ClaimOutcome::Claimed(p) => p,
            other => panic!("expected Claimed, got {other:?}"),
        };
        assert_eq!(table.begin_borrow::<u64>(h, abi), ClaimOutcome::Busy);
        // SAFETY: `val` is live and exclusively borrowed through `table`.
        unsafe { *ptr = 88 };
        table.end_borrow(h);
        table.unregister(h);
        assert_eq!(val, 88);

        // Re-registering reuses slot 1 with generation 2; old handle `h` stays invalid.
        let mut val2 = 99u64;
        let h2 = table.register(&mut val2, abi).unwrap();
        assert_eq!(h2.slot_index(), h.slot_index());
        assert_eq!(h2.slot_gen(), h.slot_gen() + 1);
        assert_eq!(table.begin_borrow::<u64>(h, abi), ClaimOutcome::Invalid);
        table.unregister(h2);
    }

    #[test]
    fn try_put_rejects_same_size_wrong_type_and_off_thread_drop_works() {
        use core::sync::atomic::{AtomicUsize, Ordering as AtomicOrd};

        let table = HotTable::with_capacity(4);
        let abi = AbiDigest::for_contract("test::Word", "w:usize");
        let h = table.insert_shared(7usize, abi).unwrap();
        assert_eq!(table.try_take::<usize>(h, abi), ClaimOutcome::Claimed(7));

        // Same size, same align, same ABI, DIFFERENT Rust TypeId -> must be rejected!
        let wrong_val: isize = -7;
        assert_eq!(table.try_put::<isize>(h, abi, wrong_val), Err(-7isize));
        // Original type restores cleanly.
        assert!(table.try_put::<usize>(h, abi, 42usize).is_ok());
        assert_eq!(
            table.try_with::<usize, _>(h, abi, |v| *v),
            ClaimOutcome::Claimed(42)
        );

        // Moving a table with a thread-pinned `Send` payload to another thread and dropping it
        // cleanly runs Drop (compile-time `T: Send` bound guarantees soundness).
        #[derive(Debug)]
        struct TrackDrop(Arc<AtomicUsize>);
        impl Drop for TrackDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, AtomicOrd::SeqCst);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let moved_table = HotTable::with_capacity(2);
        let _pinned = moved_table
            .insert_pinned(TrackDrop(Arc::clone(&drops)), abi)
            .unwrap();
        std::thread::spawn(move || drop(moved_table))
            .join()
            .unwrap();
        assert_eq!(drops.load(AtomicOrd::SeqCst), 1);
    }

    #[test]
    fn foreign_probes_never_cause_spurious_busy_for_pinned_owner() {
        use core::sync::atomic::{AtomicBool, Ordering as AtomicOrd};

        let table = Arc::new(HotTable::with_capacity(4));
        let abi = AbiDigest::for_contract("test::Pinned", "x:u64");
        let handle = table.insert_pinned(123u64, abi).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        let mut workers = Vec::new();
        for _ in 0..3 {
            let t = Arc::clone(&table);
            let s = Arc::clone(&stop);
            workers.push(std::thread::spawn(move || {
                while !s.load(AtomicOrd::Relaxed) {
                    assert_eq!(
                        t.try_with::<u64, _>(handle, abi, |v| *v),
                        ClaimOutcome::Invalid
                    );
                }
            }));
        }

        let mut busy = 0usize;
        for _ in 0..50_000 {
            match table.try_with::<u64, _>(handle, abi, |v| *v) {
                ClaimOutcome::Claimed(123) => {}
                ClaimOutcome::Busy => busy += 1,
                other => panic!("unexpected owner outcome: {other:?}"),
            }
        }
        stop.store(true, AtomicOrd::Relaxed);
        for w in workers {
            w.join().unwrap();
        }
        assert_eq!(
            busy, 0,
            "foreign wrong-owner probes must never cause spurious Busy on pinned owner"
        );
    }
}
