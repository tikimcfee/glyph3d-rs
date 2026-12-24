//! Pure-Rust capability/syscall ABI between Stage (`glyph-host`) and in-process sandboxed
//! resident programs (`glyph-live-api`).
//!
//! Zero GPU, zero windowing, zero `makepad` dependencies. Resident programs always import
//! [`Host`] and [`LiveCtx`] from this crate (never `std::relax::Host`), so the exact same
//! program source executes inside a sandboxed `std::relax::Module` under Relax AND compiles
//! unchanged under `rustc` when promoted into the tree or unit-tested natively.
//!
//! ## Sandbox ABI Rules
//! - Every hook exports a uniform signature: `fn(&mut State, Host<LiveCtx>)` (or `&State`)
//!   with optional `pub fn init() -> Box<State>`, or stateless `fn(Host<LiveCtx>)`.
//! - All read-only snapshots returned to programs (`WindowPoseInfo`, `ProgramSummary`,
//!   `TerminalSummary`, `FleetAgentSummary`, `Text64`, `Text128`, `Text512`) are plain `Copy`
//!   values with inline UTF-8 buffers so zero host-heap pointers ever cross the 4 GiB SFI
//!   arena boundary. Call `.as_str()` on text values inside guests.
//! - Effect emission takes borrowed data (`&str` helpers or [`emit`] by `&LiveEffect`) and
//!   copies/sanitizes into host-owned [`LiveEffect`]s on the host heap.

use core::mem::{align_of, size_of};
use std::sync::Arc;

pub use glyph_plugin_abi::{AbiDigest, ClaimOutcome, FnToken, HotHandle};
use glyph_ui::{
    plugin_wire::{
        MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_FONT_PX, MAX_PLUGIN_HIT_BOXES, MAX_PLUGIN_HIT_ID_BYTES,
        MAX_PLUGIN_RECTS, MAX_PLUGIN_TEXTS, MAX_PLUGIN_TEXT_RUN_BYTES, MAX_PLUGIN_TOTAL_TEXT_BYTES,
        MAX_PLUGIN_Z_ABS, MIN_PLUGIN_FONT_PX,
    },
    UiDrawList, UiHitBox, UiRect, UiText,
};

#[cfg(relax)]
pub use std::relax::Host;

#[cfg(not(relax))]
pub use native_host::Host;

#[cfg(not(relax))]
mod native_host {
    use core::cell::RefCell;
    use core::marker::PhantomData;
    use core::mem::{align_of, size_of};

    use glyph_plugin_abi::{AbiDigest, ClaimOutcome, HotHandle, ScopedHandleTable};

    thread_local! {
        static TABLE: RefCell<ScopedHandleTable> = RefCell::new(ScopedHandleTable::new(16));
    }

    /// Derive a deterministic 128-bit ABI digest for native `Host<T>` scopes.
    fn native_type_abi<T: 'static>() -> AbiDigest {
        AbiDigest::for_struct_layout(
            core::any::type_name::<T>(),
            size_of::<T>(),
            align_of::<T>(),
            "glyph_live_api::native_host",
        )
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
        /// unwinds.
        pub fn with_scoped<R>(object: &mut T, f: impl FnOnce(Host<T>) -> R) -> R {
            Self::with_scoped_abi(object, native_type_abi::<T>(), f)
        }

        /// Like [`Self::with_scoped`], tagging the handle with an explicit 128-bit [`AbiDigest`].
        pub fn with_scoped_abi<R>(
            object: &mut T,
            abi: AbiDigest,
            f: impl FnOnce(Host<T>) -> R,
        ) -> R {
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
        /// identity, and non-reentrancy.
        pub fn with<R>(self, f: impl FnOnce(&mut T) -> R) -> Result<R, String> {
            match self.with_abi(native_type_abi::<T>(), f) {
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
}

// ---------------------------------------------------------------------------
// Arena-safe fixed-capacity Copy UTF-8 strings
// ---------------------------------------------------------------------------

macro_rules! define_fixed_text {
    ($name:ident, $cap:expr, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub struct $name {
            pub bytes: [u8; $cap],
            pub len: u16,
        }

        impl $name {
            /// Empty text constant.
            pub const EMPTY: Self = Self {
                bytes: [0u8; $cap],
                len: 0,
            };

            /// Copy `s` into this inline buffer, truncating cleanly at a UTF-8 char boundary.
            #[must_use]
            pub fn from_str_trunc(s: &str) -> Self {
                let clipped = truncate_utf8(s, $cap);
                let mut out = Self::EMPTY;
                let n = clipped.len();
                out.bytes[..n].copy_from_slice(clipped.as_bytes());
                out.len = n as u16;
                out
            }

            /// Borrow the UTF-8 string slice. Always returns a slice pointing into `self.bytes`
            /// so the pointer stays inside the caller's SFI arena even when empty.
            #[must_use]
            pub fn as_str(&self) -> &str {
                let n = (self.len as usize).min($cap);
                match core::str::from_utf8(&self.bytes[..n]) {
                    Ok(s) => s,
                    Err(_) => core::str::from_utf8(&self.bytes[..0]).unwrap(),
                }
            }

            /// Length in UTF-8 bytes.
            #[must_use]
            pub fn len(&self) -> usize {
                (self.len as usize).min($cap)
            }

            /// Whether the string is empty.
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.len() == 0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::EMPTY
            }
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

define_fixed_text!(
    Text64,
    64,
    "Arena-safe `Copy` UTF-8 string up to 64 bytes (identifiers, names, topics, statuses)."
);
define_fixed_text!(
    Text128,
    128,
    "Arena-safe `Copy` UTF-8 string up to 128 bytes (paths, summaries, short errors)."
);
define_fixed_text!(
    Text512,
    512,
    "Arena-safe `Copy` UTF-8 string up to 512 bytes (event/IPC/command payloads)."
);

// ---------------------------------------------------------------------------
// Constants & sanitization
// ---------------------------------------------------------------------------

/// Event kind when no event is active (outside `Event`/`Command` hooks).
pub const EVENT_NONE: u32 = 0;
/// Event kind delivered to `on_event` when a user clicks one of the program's `UiHitBox`es.
pub const EVENT_HIT: u32 = 1;
/// Event kind delivered from an explicit `stagectl live call <name> <payload>`.
pub const EVENT_COMMAND: u32 = 2;
/// Event kind delivered to `on_event` from 0-frame in-memory IPC (`SendMessage` / `live send`).
pub const EVENT_IPC: u32 = 3;

/// Maximum bounded effects one hook invocation may enqueue (prevents host-side flood).
pub const MAX_LIVE_EFFECTS: usize = 32;
/// Maximum UTF-8 byte length of a single notice, reply, or IPC payload emitted by a program.
pub const MAX_LIVE_TEXT_BYTES: usize = 512;
/// Maximum UTF-8 byte length of an IPC topic or program/terminal identifier in an effect.
pub const MAX_LIVE_TOPIC_BYTES: usize = 64;
/// Maximum UTF-8 byte length of a path/cwd field in an effect.
pub const MAX_LIVE_PATH_BYTES: usize = 1024;

/// Environment mode: disabled (solid clear colour only).
pub const WORLD_ENV_OFF: u32 = 0;
/// Environment mode: infinite spatial ground grid + horizon fog.
pub const WORLD_ENV_GROUND: u32 = 1;

/// Repository world layout: traditional height-classed shelf packing.
pub const WORLD_LAYOUT_SHELF: u32 = 0;
/// Repository world layout: hierarchical directory carrels.
pub const WORLD_LAYOUT_CARREL: u32 = 1;
/// Repository world layout: nested book/library volumes.
pub const WORLD_LAYOUT_LIBRARY: u32 = 2;

/// Maximum procedural 3D text blocks per world revision.
pub const MAX_WORLD_BLOCKS: usize = 256;
/// Maximum UTF-8 bytes per single procedural 3D text block.
pub const MAX_WORLD_BLOCK_BYTES: usize = 64 * 1024;
/// Maximum total UTF-8 bytes across all procedural 3D text blocks in one world revision.
pub const MAX_WORLD_TOTAL_TEXT_BYTES: usize = 1024 * 1024;
/// Maximum 3D mesh instances (`cubes` or `quads`) emitted per frame.
pub const MAX_WORLD_MESHES: usize = 4096;
/// Maximum per-frame group transform/tint updates emitted by a program.
pub const MAX_WORLD_GROUP_UPDATES: usize = 1024;
/// Maximum in-tree source file code walls requested per world revision.
pub const MAX_WORLD_TREE_FILES: usize = 48;

fn sanitize_finite(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

fn sanitize_color(c: [f32; 4]) -> [f32; 4] {
    c.map(|v| sanitize_finite(v, 0.0).clamp(0.0, 1.0))
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn opt_non_empty(s: &str, max_bytes: usize) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_utf8(trimmed, max_bytes).to_owned())
    }
}

// ---------------------------------------------------------------------------
// Unified HookKind
// ---------------------------------------------------------------------------

/// Execution phase / hookpoint in Stage's 4-phase resident-program OS runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum HookKind {
    /// Interactive events (`EVENT_HIT`, `EVENT_IPC`, or `EVENT_COMMAND` fallback).
    Event = 0,
    /// Per-frame logic tick (runs in Phase 1 before Phase 2 effect reconcile & Phase 3 render).
    Tick = 1,
    /// Direct command invocation (`stagectl live call <name> <payload>` or `eval`).
    Command = 2,
    /// Exclusive-owner 3D spatial window pose pass (Phase 3a).
    Arrange = 3,
    /// Exclusive-owner 3D Glyph Field world pass (Phase 3b).
    World = 4,
    /// Additive HUD overlay card pass (Phase 3c).
    Hud = 5,
}

impl HookKind {
    /// Every hook kind in canonical pipeline order.
    pub const ALL: [Self; 6] = [
        Self::Event,
        Self::Tick,
        Self::Command,
        Self::Arrange,
        Self::World,
        Self::Hud,
    ];

    /// Host-only: exported Rust function name expected in a resident program.
    ///
    /// Returns a host `.rodata` `&'static str` pointer outside sandbox arenas. Sandboxed Relax
    /// guests MUST call [`Self::name_text`] and `.as_str()` on the returned [`Text64`].
    #[must_use]
    pub const fn export_name(self) -> &'static str {
        match self {
            Self::Event => "on_event",
            Self::Tick => "on_tick",
            Self::Command => "on_command",
            Self::Arrange => "arrange",
            Self::World => "world",
            Self::Hud => "hud",
        }
    }

    /// Host-only: canonical wire/display name matching the Rust export name.
    ///
    /// Returns a host `.rodata` `&'static str` pointer outside sandbox arenas. Sandboxed Relax
    /// guests MUST call [`Self::name_text`] and `.as_str()` on the returned [`Text64`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.export_name()
    }

    /// Arena-safe `Copy` name of this hookpoint (safe for sandboxed Relax guests: returns an
    /// inline [`Text64`] whose `.as_str()` always points inside the caller's SFI arena).
    #[must_use]
    pub fn name_text(self) -> Text64 {
        Text64::from_str_trunc(self.export_name())
    }

    /// Parse a hook name (accepts both short names like `"event"`/`"tick"`/`"command"` and
    /// export names like `"on_event"`/`"on_tick"`/`"on_command"`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "event" | "on_event" => Some(Self::Event),
            "tick" | "on_tick" => Some(Self::Tick),
            "command" | "cmd" | "on_command" => Some(Self::Command),
            "arrange" => Some(Self::Arrange),
            "world" => Some(Self::World),
            "hud" => Some(Self::Hud),
            _ => None,
        }
    }

    /// Bit flag representing this hook in [`ProgramSummary::hooks_mask`] and
    /// [`ProgramSummary::muted_mask`].
    #[must_use]
    pub const fn bit(self) -> u32 {
        1u32 << (self as u8)
    }

    /// Whether this hook has a single active owner (resolved by priority + recency) rather
    /// than additive multi-program dispatch.
    #[must_use]
    pub const fn is_exclusive(self) -> bool {
        matches!(self, Self::Arrange | Self::World)
    }

    /// Whether this hook runs during Phase 3 presentation (effects emitted here defer to the
    /// next tick rather than mutating mid-render).
    #[must_use]
    pub const fn is_render_phase(self) -> bool {
        matches!(self, Self::Arrange | Self::World | Self::Hud)
    }

    /// Stable 256-bit location-independent [`FnToken`] for this resident-program hookpoint.
    #[must_use]
    pub const fn fn_token(self) -> FnToken {
        match self {
            Self::Event => FnToken::of("glyph_live_api::on_event"),
            Self::Tick => FnToken::of("glyph_live_api::on_tick"),
            Self::Command => FnToken::of("glyph_live_api::on_command"),
            Self::Arrange => FnToken::of("glyph_live_api::arrange"),
            Self::World => FnToken::of("glyph_live_api::world"),
            Self::Hud => FnToken::of("glyph_live_api::hud"),
        }
    }
}

// ---------------------------------------------------------------------------
// Compile-time 128-bit BLAKE3 Live ABI Digest
// ---------------------------------------------------------------------------

/// Canonical nominal identity of the `glyph-live-api` guest/host contract.
pub const LIVE_API_NOMINAL_NAME: &str = "glyph_live_api::LiveCtx";

/// Compile-time 128-bit BLAKE3 structural + nominal ABI digest covering `glyph-live-api`'s
/// version and the compile-time `(size_of, align_of)` of every arena-crossing `Copy` type.
///
/// Any layout shift in `Text64`/`Text128`/`Text512`, `HookKind`, `WindowPoseInfo`,
/// `ProgramSummary`, `TerminalSummary`, `FleetAgentSummary`, `PoseOverride`, or the world
/// snapshot/mesh structs flips this digest at compile time.
pub const LIVE_API_ABI_DIGEST: AbiDigest = compute_live_api_abi_digest();

const fn compute_live_api_abi_digest() -> AbiDigest {
    const LAYOUTS: [(u32, u32); 15] = [
        (size_of::<Text64>() as u32, align_of::<Text64>() as u32),
        (size_of::<Text128>() as u32, align_of::<Text128>() as u32),
        (size_of::<Text512>() as u32, align_of::<Text512>() as u32),
        (size_of::<HookKind>() as u32, align_of::<HookKind>() as u32),
        (
            size_of::<WindowPoseInfo>() as u32,
            align_of::<WindowPoseInfo>() as u32,
        ),
        (
            size_of::<ProgramSummary>() as u32,
            align_of::<ProgramSummary>() as u32,
        ),
        (
            size_of::<TerminalSummary>() as u32,
            align_of::<TerminalSummary>() as u32,
        ),
        (
            size_of::<FleetAgentSummary>() as u32,
            align_of::<FleetAgentSummary>() as u32,
        ),
        (
            size_of::<PoseOverride>() as u32,
            align_of::<PoseOverride>() as u32,
        ),
        (
            size_of::<WorldPluginArc>() as u32,
            align_of::<WorldPluginArc>() as u32,
        ),
        (
            size_of::<WorldGroupUpdate>() as u32,
            align_of::<WorldGroupUpdate>() as u32,
        ),
        (
            size_of::<WorldMesh>() as u32,
            align_of::<WorldMesh>() as u32,
        ),
        (
            size_of::<WorldCamera>() as u32,
            align_of::<WorldCamera>() as u32,
        ),
        (
            size_of::<WorldStatsSnapshot>() as u32,
            align_of::<WorldStatsSnapshot>() as u32,
        ),
        (
            size_of::<WorldInputSnapshot>() as u32,
            align_of::<WorldInputSnapshot>() as u32,
        ),
    ];
    // Tag header ("glyph-live-api:v1:") + 15 * 8-byte (size_le, align_le) pairs = 138 bytes.
    const TAG: &[u8] = b"glyph-live-api:v1:";
    let mut buf = [0u8; TAG.len() + LAYOUTS.len() * 8];
    let mut i = 0;
    while i < TAG.len() {
        buf[i] = TAG[i];
        i += 1;
    }
    let mut k = 0;
    while k < LAYOUTS.len() {
        let base = TAG.len() + k * 8;
        let sb = LAYOUTS[k].0.to_le_bytes();
        let ab = LAYOUTS[k].1.to_le_bytes();
        buf[base] = sb[0];
        buf[base + 1] = sb[1];
        buf[base + 2] = sb[2];
        buf[base + 3] = sb[3];
        buf[base + 4] = ab[0];
        buf[base + 5] = ab[1];
        buf[base + 6] = ab[2];
        buf[base + 7] = ab[3];
        k += 1;
    }
    let d = glyph_plugin_abi::derive_key_256("glyph3d.abi.structural.v1", &buf);
    let lo = u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]);
    let hi = u64::from_le_bytes([d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]]);
    AbiDigest::bind(
        AbiDigest::nominal(LIVE_API_NOMINAL_NAME),
        AbiDigest::from_words(lo, hi),
    )
}

/// Compute a 128-bit BLAKE3 ABI digest for a resident program's state struct, binding its nominal
/// name, size, alignment, and field schema together.
#[must_use]
pub fn state_abi_digest(
    type_name: &str,
    size: usize,
    align: usize,
    fields_schema: &str,
) -> AbiDigest {
    AbiDigest::for_struct_layout(type_name, size, align, fields_schema)
}

// ---------------------------------------------------------------------------
// Read-only OS / process-table snapshots (all Copy, arena-safe)
// ---------------------------------------------------------------------------

/// Plain `Copy` snapshot of one Stage window's placement and metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowPoseInfo {
    pub window_id: u64,
    pub translation: [f32; 3],
    pub size: [f32; 2],
    pub depth: f32,
    pub focused: bool,
    pub urgent: bool,
    pub title: Text64,
    pub app_id: Text64,
}

/// Plain `Copy` snapshot of one resident program in Stage's process table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProgramSummary {
    pub name: Text64,
    pub gen: u64,
    pub enabled: bool,
    pub faulted: bool,
    pub has_state: bool,
    pub priority: i32,
    /// Bitmask of exported hooks (test with [`HookKind::bit`] or [`Self::has_hook`]).
    pub hooks_mask: u32,
    /// Bitmask of currently muted hooks (test with [`Self::is_hook_muted`]).
    pub muted_mask: u32,
    pub is_world_owner: bool,
    pub is_arrange_owner: bool,
    pub last_fuel: u64,
    pub last_alloc_bytes: u64,
    pub total_calls: u64,
    pub last_error: Text128,
}

impl ProgramSummary {
    /// Whether this resident program exports `hook`.
    #[must_use]
    pub fn has_hook(&self, hook: HookKind) -> bool {
        (self.hooks_mask & hook.bit()) != 0
    }

    /// Whether `hook` is currently muted on this resident program.
    #[must_use]
    pub fn is_hook_muted(&self, hook: HookKind) -> bool {
        (self.muted_mask & hook.bit()) != 0
    }

    /// Whether `hook` is exported, enabled, unmuted, and non-faulted.
    #[must_use]
    pub fn is_hook_active(&self, hook: HookKind) -> bool {
        self.enabled && !self.faulted && self.has_hook(hook) && !self.is_hook_muted(hook)
    }
}

/// Plain `Copy` snapshot of one `g3d-termd` terminal visible through Stage's terminal directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalSummary {
    pub group: Text64,
    pub termd_id: Text64,
    pub label: Text64,
    pub title: Text64,
    pub cwd: Text128,
    /// Stage `WindowId.0` if attached in an open window, or `0` when hidden/detached.
    pub window_id: u64,
    pub open: bool,
    pub focused: bool,
    pub local: bool,
}

/// Plain `Copy` snapshot of one live fleet agent visible through Stage's `FleetBridge`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FleetAgentSummary {
    pub name: Text64,
    pub host: Text64,
    pub status: Text64,
    pub backend: Text64,
    pub session: Text64,
    pub local: bool,
}

// ---------------------------------------------------------------------------
// Phase outputs (consumed by Stage host)
// ---------------------------------------------------------------------------

/// 3D pose override emitted by the active `arrange` owner for window index `idx`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoseOverride {
    pub translation: [f32; 3],
    /// Euler rotation angles in radians: `[yaw_y, pitch_x, roll_z]`.
    pub euler_ypr: [f32; 3],
    pub scale: f32,
    pub opacity: f32,
}

/// Declarative request to render a slice of a Stage source tree `.rs` file directly in 3D space.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldTreeFileBlock {
    pub rel_path: String,
    pub start_line: u32,
    pub line_count: u32,
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: f32,
    pub color: [f32; 4],
    pub accent: [f32; 4],
}

/// Declarative request to lay out every currently loaded resident program's real source code
/// and live call telemetry along a 3D gallery arc inside the shared world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldPluginArc {
    pub center: [f32; 3],
    pub radius: f32,
    pub start_yaw: f32,
    pub arc_span: f32,
    pub scale: f32,
    pub lines_per_page: u32,
    pub max_pages_per_plugin: u32,
}

/// One procedural 3D Slug text block staged into Stage's live glyph field.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlock {
    pub name: String,
    pub text: String,
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: [f32; 3],
    pub color: [f32; 4],
    pub blend: f32,
}

/// Per-frame transform and tint update for group `gid` in the live glyph field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldGroupUpdate {
    pub gid: u32,
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: [f32; 3],
    pub tint: [f32; 4],
    pub blend: f32,
}

/// One 3D cube or quad mesh rendered directly inside the live glyph field pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldMesh {
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: [f32; 3],
    pub color: [f32; 4],
    pub lit: bool,
}

/// Live 3D fly camera pose for the glyph field world (`yaw = 0` looks along `-Z`, `+Y` up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldCamera {
    pub eye: [f32; 3],
    pub yaw: f32,
    pub pitch: f32,
}

/// Request to mount a real source repository directory directly into Stage's 3D glyph field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldRepoMount {
    pub path: String,
    pub layout: u32,
}

/// Read-only snapshot of live 3D glyph field telemetry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldStatsSnapshot {
    pub active_glyphs: u32,
    pub active_groups: u32,
    pub scene_center: [f32; 3],
    pub scene_fit: f32,
    pub active_revision: u64,
    pub live_plugin_count: u32,
    pub live_plugin_rev: u64,
}

impl Default for WorldStatsSnapshot {
    fn default() -> Self {
        Self {
            active_glyphs: 0,
            active_groups: 0,
            scene_center: [0.0; 3],
            scene_fit: 300.0,
            active_revision: 0,
            live_plugin_count: 0,
            live_plugin_rev: 0,
        }
    }
}

/// Read-only snapshot of first-person 3D world flight controls for the current frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldInputSnapshot {
    /// First-person movement axes `[right, up, forward]` in `[-1.0, 1.0]`.
    pub move_axes: [f32; 3],
    /// Whether sprint/boost (`Shift`) is held while world is focused.
    pub boost: bool,
    /// Accumulated mouse-look delta `[dx_rad, dy_rad]` from dragging open world space.
    pub look: [f32; 2],
    /// Accumulated scroll wheel delta over open world space this frame.
    pub scroll: f32,
    /// Whether the 3D world currently owns keyboard focus for WASD flight.
    pub focused: bool,
    /// Digit key `0..=9` pressed while world owns keyboard focus (`-1` if none).
    pub digit: i32,
}

impl Default for WorldInputSnapshot {
    fn default() -> Self {
        Self {
            move_axes: [0.0; 3],
            boost: false,
            look: [0.0; 2],
            scroll: 0.0,
            focused: false,
            digit: -1,
        }
    }
}

/// HUD draw list produced by one program during `HookKind::Hud`.
#[derive(Clone, Debug)]
pub struct HudOutput {
    pub origin: [f32; 2],
    pub draw_list: UiDrawList,
    next_z: f32,
    total_text_bytes: usize,
}

impl Default for HudOutput {
    fn default() -> Self {
        Self {
            origin: [16.0, 48.0],
            draw_list: UiDrawList::new(0.0, 0.0),
            next_z: 0.0,
            total_text_bytes: 0,
        }
    }
}

impl HudOutput {
    fn alloc_z(&mut self) -> f32 {
        let z = self.next_z.min(MAX_PLUGIN_Z_ABS - 1.0);
        self.next_z = (self.next_z + 0.001).min(MAX_PLUGIN_Z_ABS - 1.0);
        z
    }
}

/// 3D world frame output produced by the active `HookKind::World` owner.
#[derive(Clone, Debug, Default)]
pub struct WorldOutput {
    pub active: bool,
    pub clear_color: Option<[f32; 4]>,
    pub environment: Option<(u32, Option<f32>)>,
    pub camera: Option<WorldCamera>,
    pub repo_mount: Option<WorldRepoMount>,
    pub blocks_revision: Option<u64>,
    pub blocks: Vec<WorldBlock>,
    pub tree_files: Vec<WorldTreeFileBlock>,
    pub plugin_arc: Option<WorldPluginArc>,
    pub group_updates: Vec<WorldGroupUpdate>,
    pub cubes: Vec<WorldMesh>,
    pub quads: Vec<WorldMesh>,
    total_text_bytes: usize,
}

// ---------------------------------------------------------------------------
// Unified LiveEffect syscall enum
// ---------------------------------------------------------------------------

/// Capability-gated, validated syscalls emitted by resident programs via `Host<LiveCtx>`.
///
/// Zero raw filesystem or process execution: every variant is validated and reconciled by
/// Stage's Phase 2 reconciler (`StageApp::reconcile_live_effects`).
#[derive(Clone, Debug, PartialEq)]
pub enum LiveEffect {
    /// Show a transient Stage HUD notice pill.
    Notice { label: String, color: [f32; 4] },
    /// Attach a structured text reply returned to `stagectl live call` / `eval` / `send`.
    Reply(String),
    /// Request a Stage redraw.
    Redraw,
    /// Focus a Stage window by its numeric `WindowId.0`.
    FocusWindow(u64),
    /// Toggle between 2D orthographic and 3D perspective projection.
    TogglePerspective,
    /// Route (`true`) or release (`false`) WASD/first-person flight focus on the 3D world.
    FocusWorld(bool),
    /// Collapse or expand Stage's dock sidebar.
    ToggleDock,
    /// Suspend or resume a resident program (preserving its `Inst` memory and compiled code).
    SetProgramEnabled { name: String, enabled: bool },
    /// Mute or unmute a single hookpoint on a resident program (preserving `Inst`).
    SetHookMuted {
        name: String,
        hook: HookKind,
        muted: bool,
    },
    /// 0-frame in-memory IPC delivered to `target`'s `on_event` (`EVENT_IPC`) within Phase 2.
    SendMessage {
        target: String,
        topic: String,
        payload: String,
    },
    /// Host-OS `termd` syscall: open and spawn a real terminal window in Stage.
    SpawnTerminal {
        title: Option<String>,
        cwd: Option<String>,
        group: Option<String>,
    },
    /// Host-OS `termd` syscall: set the shared label of a terminal in `group` (`""` = local).
    SetTerminalLabel {
        group: String,
        termd_id: String,
        label: String,
    },
    /// Host-OS `termd` syscall: focus (or re-attach if hidden) a terminal in `group`.
    FocusTerminal { group: String, termd_id: String },
    /// Host-OS `fleet` syscall: non-blocking spawn of a named fleet agent (`[a-z0-9-]{1,48}`,
    /// validated and degraded cleanly to a notice when `GLYPH_NO_FLEET=1` or unavailable).
    SpawnAgent {
        name: String,
        backend: Option<String>,
        model: Option<String>,
        cwd: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Immutable shared HostSnapshot & unified LiveCtx
// ---------------------------------------------------------------------------

/// Immutable snapshot of Stage, process-table, `termd`, `fleet`, and 3D world state built
/// once per phase (or once after Phase 2 reconcile) and shared cheaply across resident hooks.
#[derive(Clone, Debug, Default)]
pub struct HostSnapshot {
    pub viewport: [f32; 2],
    pub time_s: f32,
    pub dt_s: f32,
    pub fps: f32,
    pub frame_ms: f32,
    pub perspective: bool,
    pub dock_collapsed: bool,
    pub focused_window: u64,
    pub windows: Vec<WindowPoseInfo>,
    pub programs: Vec<ProgramSummary>,
    pub local_terminal_group: Text64,
    pub terminal_groups: Vec<Text64>,
    pub terminals: Vec<TerminalSummary>,
    pub fleet_enabled: bool,
    pub fleet_connected: bool,
    pub fleet_local_host: Text64,
    pub fleet_agents: Vec<FleetAgentSummary>,
    pub world_stats: WorldStatsSnapshot,
    pub world_input: WorldInputSnapshot,
}

/// Unified host-owned execution context lent to every resident program hook via `Host<LiveCtx>`.
#[derive(Clone, Debug)]
pub struct LiveCtx {
    pub phase: HookKind,
    pub self_program: Text64,
    pub snapshot: Arc<HostSnapshot>,
    pub event_kind: u32,
    pub event_sender: Text64,
    pub event_topic: Text64,
    pub event_payload: Text512,
    pub hud: HudOutput,
    pub pose_overrides: Vec<Option<PoseOverride>>,
    pub world: WorldOutput,
    pub effects: Vec<LiveEffect>,
    pub reply: Option<String>,
    pub wants_tick: bool,
}

impl LiveCtx {
    /// Create a fresh unified context for `phase`, sharing an immutable [`HostSnapshot`].
    #[must_use]
    pub fn new(phase: HookKind, self_program: &str, snapshot: Arc<HostSnapshot>) -> Self {
        let pose_len = if phase == HookKind::Arrange {
            snapshot.windows.len()
        } else {
            0
        };
        Self {
            phase,
            self_program: Text64::from_str_trunc(self_program),
            snapshot,
            event_kind: EVENT_NONE,
            event_sender: Text64::EMPTY,
            event_topic: Text64::EMPTY,
            event_payload: Text512::EMPTY,
            hud: HudOutput::default(),
            pose_overrides: vec![None; pose_len],
            world: WorldOutput::default(),
            effects: Vec::new(),
            reply: None,
            wants_tick: false,
        }
    }

    /// Create an event context for `HookKind::Event` (`EVENT_HIT`, `EVENT_IPC`, `EVENT_COMMAND`).
    #[must_use]
    pub fn for_event(
        self_program: &str,
        kind: u32,
        sender: &str,
        topic: &str,
        payload: &str,
        snapshot: Arc<HostSnapshot>,
    ) -> Self {
        let mut ctx = Self::new(HookKind::Event, self_program, snapshot);
        ctx.event_kind = kind;
        ctx.event_sender = Text64::from_str_trunc(sender);
        ctx.event_topic = Text64::from_str_trunc(topic);
        ctx.event_payload = Text512::from_str_trunc(payload);
        ctx
    }

    /// Create a command context for `HookKind::Command` (`stagectl live call` or `eval`).
    #[must_use]
    pub fn for_command(
        self_program: &str,
        sender: &str,
        payload: &str,
        snapshot: Arc<HostSnapshot>,
    ) -> Self {
        let mut ctx = Self::new(HookKind::Command, self_program, snapshot);
        ctx.event_kind = EVENT_COMMAND;
        ctx.event_sender = Text64::from_str_trunc(sender);
        ctx.event_topic = Text64::from_str_trunc("command");
        ctx.event_payload = Text512::from_str_trunc(payload);
        ctx
    }

    fn push_effect(&mut self, effect: LiveEffect) {
        if self.effects.len() < MAX_LIVE_EFFECTS {
            self.effects.push(effect);
        }
    }
}

// ---------------------------------------------------------------------------
// Always-readable OS & process-table syscalls
// ---------------------------------------------------------------------------

/// Active hook phase (`Event`, `Tick`, `Command`, `Arrange`, `World`, or `Hud`).
pub fn phase(h: Host<LiveCtx>) -> HookKind {
    h.with(|c| c.phase).unwrap_or(HookKind::Event)
}

/// Name of the currently executing resident program.
pub fn self_program(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| c.self_program).unwrap_or(Text64::EMPTY)
}

/// Active output logical viewport size `[width, height]`.
pub fn viewport(h: Host<LiveCtx>) -> [f32; 2] {
    h.with(|c| c.snapshot.viewport).unwrap_or([0.0, 0.0])
}

/// Monotonic elapsed seconds since Stage started.
pub fn time_s(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.time_s).unwrap_or(0.0)
}

/// Elapsed delta seconds since the previous invocation of this phase.
pub fn dt_s(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.dt_s).unwrap_or(0.0)
}

/// Rolling compositor frames-per-second metric.
pub fn fps(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.fps).unwrap_or(0.0)
}

/// Most recent frame duration in milliseconds.
pub fn frame_ms(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.frame_ms).unwrap_or(0.0)
}

/// Whether Stage is currently in 3D perspective projection.
pub fn is_perspective(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.perspective).unwrap_or(false)
}

/// Whether Stage's dock sidebar is currently collapsed.
pub fn dock_collapsed(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.dock_collapsed).unwrap_or(false)
}

/// Number of visible windows on the active output.
pub fn window_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.windows.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read snapshot info for visible window `idx` (defaulted if out of bounds).
pub fn window_info(h: Host<LiveCtx>, idx: u32) -> WindowPoseInfo {
    h.with(|c| {
        c.snapshot
            .windows
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Currently focused window ID (`0` if none).
pub fn focused_window(h: Host<LiveCtx>) -> u64 {
    h.with(|c| c.snapshot.focused_window).unwrap_or(0)
}

/// Number of resident programs currently loaded in Stage's process table.
pub fn program_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.programs.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read process-table entry `idx` (defaulted if out of bounds).
pub fn program_info(h: Host<LiveCtx>, idx: u32) -> ProgramSummary {
    h.with(|c| {
        c.snapshot
            .programs
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Stage's local `g3d-termd` namespace name (e.g. `"default"` or `"live-1234"`).
pub fn local_terminal_group(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| c.snapshot.local_terminal_group)
        .unwrap_or(Text64::EMPTY)
}

/// Number of `g3d-termd` terminal groups currently visible to Stage.
pub fn terminal_group_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.terminal_groups.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read terminal group name `idx` (empty if out of bounds).
pub fn terminal_group_name(h: Host<LiveCtx>, idx: u32) -> Text64 {
    h.with(|c| {
        c.snapshot
            .terminal_groups
            .get(idx as usize)
            .copied()
            .unwrap_or(Text64::EMPTY)
    })
    .unwrap_or(Text64::EMPTY)
}

/// Number of `g3d-termd` terminals currently visible across groups.
pub fn terminal_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.terminals.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read `g3d-termd` terminal entry `idx` (defaulted if out of bounds).
pub fn terminal_info(h: Host<LiveCtx>, idx: u32) -> TerminalSummary {
    h.with(|c| {
        c.snapshot
            .terminals
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Whether Stage's fleet bridge is enabled (`false` when `GLYPH_NO_FLEET=1` or no bus found).
pub fn fleet_enabled(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.fleet_enabled).unwrap_or(false)
}

/// Whether Stage's fleet bridge is currently connected to the fleet bus.
pub fn fleet_connected(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.fleet_connected).unwrap_or(false)
}

/// Local host name reported by the fleet bus, if known.
pub fn fleet_local_host(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| c.snapshot.fleet_local_host)
        .unwrap_or(Text64::EMPTY)
}

/// Number of live fleet agents currently visible.
pub fn fleet_agent_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.fleet_agents.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read live fleet agent entry `idx` (defaulted if out of bounds).
pub fn fleet_agent_info(h: Host<LiveCtx>, idx: u32) -> FleetAgentSummary {
    h.with(|c| {
        c.snapshot
            .fleet_agents
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Opt into continuous per-frame ticks (otherwise Stage returns to 0 Hz idle when static).
pub fn request_tick(h: Host<LiveCtx>) {
    let _ = h.with(|c| {
        c.wants_tick = true;
    });
}

// ---------------------------------------------------------------------------
// Unified LiveEffect syscalls (always callable; immediate in Phase 1/2, deferred in Phase 3)
// ---------------------------------------------------------------------------

/// Emit a [`LiveEffect`] by shared reference. All strings are copied and sanitized onto the
/// host heap so sandbox arena allocations never leak to the host.
pub fn emit(h: Host<LiveCtx>, effect: &LiveEffect) {
    let _ = h.with(|c| match effect {
        LiveEffect::Notice { label, color } => {
            c.push_effect(LiveEffect::Notice {
                label: truncate_utf8(label, MAX_LIVE_TEXT_BYTES).to_owned(),
                color: sanitize_color(*color),
            });
        }
        LiveEffect::Reply(text) => {
            if matches!(c.phase, HookKind::Event | HookKind::Command) {
                let clipped = truncate_utf8(text, MAX_LIVE_TEXT_BYTES).to_owned();
                c.reply = Some(clipped.clone());
                c.push_effect(LiveEffect::Reply(clipped));
            }
        }
        LiveEffect::Redraw => c.push_effect(LiveEffect::Redraw),
        LiveEffect::FocusWindow(id) => {
            if *id != 0 {
                c.push_effect(LiveEffect::FocusWindow(*id));
            }
        }
        LiveEffect::TogglePerspective => c.push_effect(LiveEffect::TogglePerspective),
        LiveEffect::FocusWorld(focused) => c.push_effect(LiveEffect::FocusWorld(*focused)),
        LiveEffect::ToggleDock => c.push_effect(LiveEffect::ToggleDock),
        LiveEffect::SetProgramEnabled { name, enabled } => {
            if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
                c.push_effect(LiveEffect::SetProgramEnabled {
                    name: n,
                    enabled: *enabled,
                });
            }
        }
        LiveEffect::SetHookMuted { name, hook, muted } => {
            if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
                c.push_effect(LiveEffect::SetHookMuted {
                    name: n,
                    hook: *hook,
                    muted: *muted,
                });
            }
        }
        LiveEffect::SendMessage {
            target,
            topic,
            payload,
        } => {
            if let Some(t) = opt_non_empty(target, MAX_LIVE_TOPIC_BYTES) {
                c.push_effect(LiveEffect::SendMessage {
                    target: t,
                    topic: truncate_utf8(topic, MAX_LIVE_TOPIC_BYTES).to_owned(),
                    payload: truncate_utf8(payload, MAX_LIVE_TEXT_BYTES).to_owned(),
                });
            }
        }
        LiveEffect::SpawnTerminal { title, cwd, group } => {
            c.push_effect(LiveEffect::SpawnTerminal {
                title: title
                    .as_deref()
                    .and_then(|s| opt_non_empty(s, MAX_LIVE_TEXT_BYTES)),
                cwd: cwd
                    .as_deref()
                    .and_then(|s| opt_non_empty(s, MAX_LIVE_PATH_BYTES)),
                group: group
                    .as_deref()
                    .and_then(|s| opt_non_empty(s, MAX_LIVE_TOPIC_BYTES)),
            });
        }
        LiveEffect::SetTerminalLabel {
            group,
            termd_id,
            label,
        } => {
            c.push_effect(LiveEffect::SetTerminalLabel {
                group: truncate_utf8(group.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
                termd_id: truncate_utf8(termd_id.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
                label: truncate_utf8(label, MAX_LIVE_TEXT_BYTES).to_owned(),
            });
        }
        LiveEffect::FocusTerminal { group, termd_id } => {
            if let Some(tid) = opt_non_empty(termd_id, MAX_LIVE_TOPIC_BYTES) {
                c.push_effect(LiveEffect::FocusTerminal {
                    group: truncate_utf8(group.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
                    termd_id: tid,
                });
            }
        }
        LiveEffect::SpawnAgent {
            name,
            backend,
            model,
            cwd,
        } => {
            if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
                c.push_effect(LiveEffect::SpawnAgent {
                    name: n,
                    backend: backend
                        .as_deref()
                        .and_then(|s| opt_non_empty(s, MAX_LIVE_TOPIC_BYTES)),
                    model: model
                        .as_deref()
                        .and_then(|s| opt_non_empty(s, MAX_LIVE_TOPIC_BYTES)),
                    cwd: cwd
                        .as_deref()
                        .and_then(|s| opt_non_empty(s, MAX_LIVE_PATH_BYTES)),
                });
            }
        }
    });
}

/// Show a transient Stage HUD notice pill.
pub fn notice(h: Host<LiveCtx>, label: &str, color: [f32; 4]) {
    let _ = h.with(|c| {
        c.push_effect(LiveEffect::Notice {
            label: truncate_utf8(label, MAX_LIVE_TEXT_BYTES).to_owned(),
            color: sanitize_color(color),
        });
    });
}

/// Request a Stage redraw.
pub fn redraw(h: Host<LiveCtx>) {
    let _ = h.with(|c| c.push_effect(LiveEffect::Redraw));
}

/// Request focusing a specific Stage window by its numeric `WindowId.0`.
pub fn focus_window(h: Host<LiveCtx>, window_id: u64) {
    let _ = h.with(|c| {
        if window_id != 0 {
            c.push_effect(LiveEffect::FocusWindow(window_id));
        }
    });
}

/// Request toggling between 2D orthographic and 3D perspective camera projection.
pub fn toggle_perspective(h: Host<LiveCtx>) {
    let _ = h.with(|c| c.push_effect(LiveEffect::TogglePerspective));
}

/// Request routing (`true`) or releasing (`false`) WASD/first-person flight focus on the 3D world.
pub fn focus_world(h: Host<LiveCtx>, focused: bool) {
    let _ = h.with(|c| c.push_effect(LiveEffect::FocusWorld(focused)));
}

/// Request collapsing or expanding Stage's dock sidebar.
pub fn toggle_dock(h: Host<LiveCtx>) {
    let _ = h.with(|c| c.push_effect(LiveEffect::ToggleDock));
}

/// Suspend (`false`) or resume (`true`) resident program `name` (preserving `Inst` memory).
pub fn set_program_enabled(h: Host<LiveCtx>, name: &str, enabled: bool) {
    let _ = h.with(|c| {
        if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
            c.push_effect(LiveEffect::SetProgramEnabled { name: n, enabled });
        }
    });
}

/// Mute (`true`) or unmute (`false`) a single `hook` on resident program `name`.
pub fn set_hook_muted(h: Host<LiveCtx>, name: &str, hook: HookKind, muted: bool) {
    let _ = h.with(|c| {
        if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
            c.push_effect(LiveEffect::SetHookMuted {
                name: n,
                hook,
                muted,
            });
        }
    });
}

/// Send a 0-frame in-memory IPC message to resident program `target`'s `on_event` (`EVENT_IPC`).
pub fn send_message(h: Host<LiveCtx>, target: &str, topic: &str, payload: &str) {
    let _ = h.with(|c| {
        if let Some(t) = opt_non_empty(target, MAX_LIVE_TOPIC_BYTES) {
            c.push_effect(LiveEffect::SendMessage {
                target: t,
                topic: truncate_utf8(topic, MAX_LIVE_TOPIC_BYTES).to_owned(),
                payload: truncate_utf8(payload, MAX_LIVE_TEXT_BYTES).to_owned(),
            });
        }
    });
}

/// Spawn a real `g3d-termd` terminal window in Stage. Pass `""` for optional parameters to use
/// defaults (Stage's local group, default cwd/title).
pub fn spawn_terminal(h: Host<LiveCtx>, title: &str, cwd: &str, group: &str) {
    let _ = h.with(|c| {
        c.push_effect(LiveEffect::SpawnTerminal {
            title: opt_non_empty(title, MAX_LIVE_TEXT_BYTES),
            cwd: opt_non_empty(cwd, MAX_LIVE_PATH_BYTES),
            group: opt_non_empty(group, MAX_LIVE_TOPIC_BYTES),
        });
    });
}

/// Set the shared `g3d-termd` label on terminal `termd_id` in `group` (pass `""` for `group`
/// to target Stage's local group, and `""` for `termd_id` to target the focused terminal).
pub fn set_terminal_label(h: Host<LiveCtx>, group: &str, termd_id: &str, label: &str) {
    let _ = h.with(|c| {
        c.push_effect(LiveEffect::SetTerminalLabel {
            group: truncate_utf8(group.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
            termd_id: truncate_utf8(termd_id.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
            label: truncate_utf8(label, MAX_LIVE_TEXT_BYTES).to_owned(),
        });
    });
}

/// Focus (or re-attach if hidden) terminal `termd_id` in `group` (`""` = local group).
pub fn focus_terminal(h: Host<LiveCtx>, group: &str, termd_id: &str) {
    let _ = h.with(|c| {
        if let Some(tid) = opt_non_empty(termd_id, MAX_LIVE_TOPIC_BYTES) {
            c.push_effect(LiveEffect::FocusTerminal {
                group: truncate_utf8(group.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
                termd_id: tid,
            });
        }
    });
}

/// Request spawning a fleet agent `name` (`[a-z0-9-]{1,48}`). Pass `""` for optional parameters.
/// Non-blocking; degrades cleanly to a notice when `GLYPH_NO_FLEET=1` or `agent` is unavailable.
pub fn spawn_agent(h: Host<LiveCtx>, name: &str, backend: &str, model: &str, cwd: &str) {
    let _ = h.with(|c| {
        if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
            c.push_effect(LiveEffect::SpawnAgent {
                name: n,
                backend: opt_non_empty(backend, MAX_LIVE_TOPIC_BYTES),
                model: opt_non_empty(model, MAX_LIVE_TOPIC_BYTES),
                cwd: opt_non_empty(cwd, MAX_LIVE_PATH_BYTES),
            });
        }
    });
}

// ---------------------------------------------------------------------------
// Phase-gated Event & Command helpers (`HookKind::Event | HookKind::Command`)
// ---------------------------------------------------------------------------

/// Event kind (`EVENT_HIT`, `EVENT_COMMAND`, `EVENT_IPC`, or `EVENT_NONE` outside Event/Command).
pub fn event_kind(h: Host<LiveCtx>) -> u32 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_kind
        } else {
            EVENT_NONE
        }
    })
    .unwrap_or(EVENT_NONE)
}

/// Sender identifier for the active event/IPC/command (e.g. peer program name, `"host"`, `"stagectl"`).
pub fn event_sender(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_sender
        } else {
            Text64::EMPTY
        }
    })
    .unwrap_or(Text64::EMPTY)
}

/// Topic of the active event/IPC message (empty outside `Event`/`Command`).
pub fn event_topic(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_topic
        } else {
            Text64::EMPTY
        }
    })
    .unwrap_or(Text64::EMPTY)
}

/// Payload string of the active event/IPC/hit/command (empty outside `Event`/`Command`).
pub fn event_payload(h: Host<LiveCtx>) -> Text512 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_payload
        } else {
            Text512::EMPTY
        }
    })
    .unwrap_or(Text512::EMPTY)
}

/// Command payload string (populated in `HookKind::Command` or `EVENT_COMMAND`; empty otherwise).
pub fn command_payload(h: Host<LiveCtx>) -> Text512 {
    h.with(|c| {
        if c.phase == HookKind::Command
            || (c.phase == HookKind::Event && c.event_kind == EVENT_COMMAND)
        {
            c.event_payload
        } else {
            Text512::EMPTY
        }
    })
    .unwrap_or(Text512::EMPTY)
}

/// Attach a text reply returned to `stagectl live call` / `eval` / `send`.
/// Phase-gated: only records during `HookKind::Event` or `HookKind::Command`; no-ops elsewhere.
pub fn reply(h: Host<LiveCtx>, text: &str) {
    let _ = h.with(|c| {
        if !matches!(c.phase, HookKind::Event | HookKind::Command) {
            return;
        }
        let clipped = truncate_utf8(text, MAX_LIVE_TEXT_BYTES).to_owned();
        c.reply = Some(clipped.clone());
        c.push_effect(LiveEffect::Reply(clipped));
    });
}

// ---------------------------------------------------------------------------
// Phase-gated HUD Canvas helpers (`HookKind::Hud` only; out-of-phase cleanly no-op)
// ---------------------------------------------------------------------------

/// Set the HUD card's screen-space origin `(x, y)` and local canvas size `(width, height)`.
/// No-op outside `HookKind::Hud`.
pub fn canvas_card(h: Host<LiveCtx>, x: f32, y: f32, width: f32, height: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud {
            return;
        }
        c.hud.origin = [
            sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
            sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
        ];
        c.hud.draw_list.size = (
            sanitize_finite(width, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            sanitize_finite(height, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
        );
    });
}

/// Push an SDF rounded/bordered rectangle in card-local logical pixels.
/// No-op outside `HookKind::Hud`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn canvas_rect(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    w: f32,
    h_px: f32,
    fill: [f32; 4],
    border: [f32; 4],
    border_w: f32,
    radius: f32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud || c.hud.draw_list.rects.len() >= MAX_PLUGIN_RECTS {
            return;
        }
        let z = c.hud.alloc_z();
        let rw = sanitize_finite(w, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX);
        let rh = sanitize_finite(h_px, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX);
        c.hud.draw_list.rects.push(UiRect {
            rect: [
                sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                rw,
                rh,
            ],
            fill: sanitize_color(fill),
            border: sanitize_color(border),
            border_width: sanitize_finite(border_w, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            radius: sanitize_finite(radius, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            corners: 0,
            z,
        });
    });
}

/// Push a Slug text run in card-local logical pixels. No-op outside `HookKind::Hud`.
pub fn canvas_text(h: Host<LiveCtx>, x: f32, y: f32, s: &str, font_px: f32, color: [f32; 4]) {
    canvas_text_inner(h, x, y, s, font_px, None, color);
}

/// Push a Slug text run clipped to `max_width` logical pixels. No-op outside `HookKind::Hud`.
pub fn canvas_text_clipped(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    s: &str,
    font_px: f32,
    max_width: f32,
    color: [f32; 4],
) {
    let mw = sanitize_finite(max_width, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX);
    canvas_text_inner(h, x, y, s, font_px, Some(mw), color);
}

fn canvas_text_inner(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    s: &str,
    font_px: f32,
    max_width: Option<f32>,
    color: [f32; 4],
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud || c.hud.draw_list.texts.len() >= MAX_PLUGIN_TEXTS {
            return;
        }
        let remaining = MAX_PLUGIN_TOTAL_TEXT_BYTES.saturating_sub(c.hud.total_text_bytes);
        let budget = remaining.min(MAX_PLUGIN_TEXT_RUN_BYTES);
        if budget == 0 {
            return;
        }
        let clipped = truncate_utf8(s, budget);
        c.hud.total_text_bytes = c.hud.total_text_bytes.saturating_add(clipped.len());
        let z = c.hud.alloc_z();
        c.hud.draw_list.texts.push(UiText {
            pos: [
                sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
            ],
            text: clipped.to_owned(),
            color: sanitize_color(color),
            font_px: sanitize_finite(font_px, 14.0).clamp(MIN_PLUGIN_FONT_PX, MAX_PLUGIN_FONT_PX),
            max_width,
            z,
        });
    });
}

/// Register a clickable hit region in card-local logical pixels. No-op outside `HookKind::Hud`.
pub fn canvas_hit_box(h: Host<LiveCtx>, id: &str, x: f32, y: f32, w: f32, h_px: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud
            || c.hud.draw_list.hit_boxes.len() >= MAX_PLUGIN_HIT_BOXES
            || id.is_empty()
        {
            return;
        }
        let clipped = truncate_utf8(id, MAX_PLUGIN_HIT_ID_BYTES);
        c.hud.draw_list.hit_boxes.push(UiHitBox {
            id: clipped.to_owned(),
            rect: [
                sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(w, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(h_px, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            ],
        });
    });
}

/// Convenience button: rounded rect + vertically centered label + hit box.
/// No-op outside `HookKind::Hud`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn canvas_button(
    h: Host<LiveCtx>,
    id: &str,
    x: f32,
    y: f32,
    w: f32,
    h_px: f32,
    label: &str,
    fill: [f32; 4],
    text_color: [f32; 4],
) {
    let border = [
        (fill[0] + 0.18).min(1.0),
        (fill[1] + 0.18).min(1.0),
        (fill[2] + 0.18).min(1.0),
        fill[3],
    ];
    canvas_rect(h, x, y, w, h_px, fill, border, 1.0, 6.0);
    let font_px = (h_px * 0.52).clamp(11.0, 16.0);
    let text_y = y + ((h_px - font_px).max(0.0) * 0.5);
    canvas_text_clipped(
        h,
        x + 8.0,
        text_y,
        label,
        font_px,
        (w - 16.0).max(0.0),
        text_color,
    );
    canvas_hit_box(h, id, x, y, w, h_px);
}

// ---------------------------------------------------------------------------
// Phase-gated 3D spatial window arrangement helpers (`HookKind::Arrange`)
// ---------------------------------------------------------------------------

/// Number of windows in the current pass.
pub fn pose_window_count(h: Host<LiveCtx>) -> u32 {
    window_count(h)
}

/// Read baseline placement info for window `idx` (defaulted if out of bounds).
pub fn pose_window(h: Host<LiveCtx>, idx: u32) -> WindowPoseInfo {
    window_info(h, idx)
}

/// Override window `idx`'s 3D world translation, yaw/pitch (radians), scale, and opacity.
/// Phase-gated: only mutates during `HookKind::Arrange`; cleanly no-ops in other phases.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn pose_set_window(
    h: Host<LiveCtx>,
    idx: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw_rad: f32,
    pitch_rad: f32,
    scale: f32,
    opacity: f32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Arrange {
            return;
        }
        let Some(slot) = c.pose_overrides.get_mut(idx as usize) else {
            return;
        };
        *slot = Some(PoseOverride {
            translation: [
                sanitize_finite(x, 0.0).clamp(-100_000.0, 100_000.0),
                sanitize_finite(y, 0.0).clamp(-100_000.0, 100_000.0),
                sanitize_finite(z, 0.0).clamp(-100_000.0, 100_000.0),
            ],
            euler_ypr: [
                sanitize_finite(yaw_rad, 0.0),
                sanitize_finite(pitch_rad, 0.0),
                0.0,
            ],
            scale: sanitize_finite(scale, 1.0).clamp(0.05, 8.0),
            opacity: sanitize_finite(opacity, 1.0).clamp(0.0, 1.0),
        });
    });
}

// ---------------------------------------------------------------------------
// Phase-gated 3D Glyph Field World helpers (`HookKind::World`)
// ---------------------------------------------------------------------------

/// Number of 3D glyph instances currently loaded in the live world field.
pub fn world_glyph_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| c.snapshot.world_stats.active_glyphs)
        .unwrap_or(0)
}

/// Number of transformable groups currently loaded in the live world field.
pub fn world_group_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| c.snapshot.world_stats.active_groups)
        .unwrap_or(0)
}

/// Center `[x, y, z]` of the currently loaded glyph field.
pub fn world_scene_center(h: Host<LiveCtx>) -> [f32; 3] {
    h.with(|c| c.snapshot.world_stats.scene_center)
        .unwrap_or([0.0; 3])
}

/// Recommended camera framing distance of the currently loaded glyph field.
pub fn world_scene_fit(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.world_stats.scene_fit)
        .unwrap_or(300.0)
}

/// Revision ID of the procedural block field currently resident on the GPU (`0` if none/repo).
pub fn world_active_revision(h: Host<LiveCtx>) -> u64 {
    h.with(|c| c.snapshot.world_stats.active_revision)
        .unwrap_or(0)
}

/// Number of currently loaded resident programs running inside Stage.
pub fn world_live_plugin_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| c.snapshot.world_stats.live_plugin_count)
        .unwrap_or(0)
}

/// Revision hash covering currently loaded resident programs' code, gens, and call counts.
pub fn world_live_plugin_rev(h: Host<LiveCtx>) -> u64 {
    h.with(|c| c.snapshot.world_stats.live_plugin_rev)
        .unwrap_or(0)
}

/// First-person movement input `[right, up, forward]` in `[-1.0, 1.0]` (WASD/Arrows + Space/E/Q/C).
pub fn world_input_move(h: Host<LiveCtx>) -> [f32; 3] {
    h.with(|c| c.snapshot.world_input.move_axes)
        .unwrap_or([0.0; 3])
}

/// Whether sprint/boost (`Shift`) is held during first-person flight.
pub fn world_input_boost(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.world_input.boost).unwrap_or(false)
}

/// Per-frame mouse-look delta `[dx_rad, dy_rad]` from dragging on open 3D world space.
pub fn world_input_look(h: Host<LiveCtx>) -> [f32; 2] {
    h.with(|c| c.snapshot.world_input.look).unwrap_or([0.0; 2])
}

/// Per-frame scroll wheel delta over open 3D world space (positive = forward/zoom in).
pub fn world_input_scroll(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.world_input.scroll).unwrap_or(0.0)
}

/// Whether the 3D world currently owns keyboard focus for WASD flight (`Esc` releases to terminal).
pub fn world_input_focused(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.world_input.focused).unwrap_or(false)
}

/// Digit key `0..=9` pressed while the 3D world owns keyboard focus (`-1` when none this frame).
pub fn world_input_digit(h: Host<LiveCtx>) -> i32 {
    h.with(|c| c.snapshot.world_input.digit).unwrap_or(-1)
}

/// Set the 3D world background clear colour. No-op outside `HookKind::World`.
pub fn world_clear(h: Host<LiveCtx>, r: f32, g: f32, b: f32, a: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.clear_color = Some(sanitize_color([r, g, b, a]));
    });
}

/// Configure the 3D spatial ground/sky environment (`WORLD_ENV_OFF` or `WORLD_ENV_GROUND`).
/// No-op outside `HookKind::World`.
pub fn world_env(h: Host<LiveCtx>, mode: u32, has_ground_y: bool, ground_y: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        let gy =
            has_ground_y.then(|| sanitize_finite(ground_y, -20.0).clamp(-100_000.0, 100_000.0));
        c.world.environment = Some((mode, gy));
    });
}

/// Set the live 3D world camera pose (`yaw = 0` looks along `-Z`, `+Y` up).
/// No-op outside `HookKind::World`.
pub fn world_camera(h: Host<LiveCtx>, eye_x: f32, eye_y: f32, eye_z: f32, yaw: f32, pitch: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.camera = Some(WorldCamera {
            eye: [
                sanitize_finite(eye_x, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(eye_y, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(eye_z, 80.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            yaw: sanitize_finite(yaw, 0.0),
            pitch: sanitize_finite(pitch, 0.0).clamp(-1.52, 1.52),
        });
    });
}

/// Point the live 3D world camera from `(eye_x, eye_y, eye_z)` toward `(tx, ty, tz)`.
/// No-op outside `HookKind::World`.
pub fn world_camera_look_at(
    h: Host<LiveCtx>,
    eye_x: f32,
    eye_y: f32,
    eye_z: f32,
    tx: f32,
    ty: f32,
    tz: f32,
) {
    let dx = sanitize_finite(tx - eye_x, 0.0);
    let dy = sanitize_finite(ty - eye_y, 0.0);
    let dz = sanitize_finite(tz - eye_z, -1.0);
    let horiz = (dx * dx + dz * dz).sqrt().max(1e-6);
    let yaw = dx.atan2(-dz);
    let pitch = dy.atan2(horiz).clamp(-1.52, 1.52);
    world_camera(h, eye_x, eye_y, eye_z, yaw, pitch);
}

/// Mount a real repository directory directly into Stage's live 3D glyph field.
/// Subject to Stage's preflight guard (`validate_stage_repo_dir`: refuses `/` and `$HOME`).
/// No-op outside `HookKind::World`.
pub fn world_mount_repo(h: Host<LiveCtx>, path: &str, layout: u32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World || path.is_empty() {
            return;
        }
        c.world.active = true;
        c.world.repo_mount = Some(WorldRepoMount {
            path: truncate_utf8(path, MAX_LIVE_PATH_BYTES).to_owned(),
            layout,
        });
    });
}

/// Declare the revision ID of procedural blocks emitted on this frame.
/// No-op outside `HookKind::World`.
pub fn world_set_revision(h: Host<LiveCtx>, rev: u64) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.blocks_revision = Some(rev);
    });
}

/// Emit one procedural 3D Slug text block into the live glyph field (becomes group `0..N` in order).
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_block(
    h: Host<LiveCtx>,
    name: &str,
    text: &str,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    scale: f32,
    color: [f32; 4],
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.blocks.len() >= MAX_WORLD_BLOCKS {
            return;
        }
        let rem = MAX_WORLD_TOTAL_TEXT_BYTES.saturating_sub(c.world.total_text_bytes);
        let budget = rem.min(MAX_WORLD_BLOCK_BYTES);
        if budget == 0 {
            return;
        }
        let body = truncate_utf8(text, budget);
        c.world.total_text_bytes = c.world.total_text_bytes.saturating_add(body.len());
        let s = sanitize_finite(scale, 1.0).clamp(0.01, 500.0);
        c.world.blocks.push(WorldBlock {
            name: truncate_utf8(name, 128).to_owned(),
            text: body.to_owned(),
            pos: [
                sanitize_finite(x, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(y, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(z, 0.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            euler_ypr: [
                sanitize_finite(yaw, 0.0),
                sanitize_finite(pitch, 0.0),
                sanitize_finite(roll, 0.0),
            ],
            scale: [s, s, s],
            color: sanitize_color(color),
            blend: 1.0,
        });
    });
}

/// Mount a real `.rs` file slice from Stage's own source tree directly as a 3D Slug code wall
/// inside the shared world (validated strictly inside Stage's source tree by the host).
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_tree_file(
    h: Host<LiveCtx>,
    rel_path: &str,
    start_line: u32,
    line_count: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    scale: f32,
    color: [f32; 4],
    accent: [f32; 4],
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if rel_path.is_empty() || c.world.tree_files.len() >= MAX_WORLD_TREE_FILES {
            return;
        }
        c.world.tree_files.push(WorldTreeFileBlock {
            rel_path: truncate_utf8(rel_path, 256).to_owned(),
            start_line: start_line.max(1),
            line_count: line_count.clamp(1, 240),
            pos: [
                sanitize_finite(x, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(y, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(z, 0.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            euler_ypr: [
                sanitize_finite(yaw, 0.0),
                sanitize_finite(pitch, 0.0),
                sanitize_finite(roll, 0.0),
            ],
            scale: sanitize_finite(scale, 0.45).clamp(0.05, 20.0),
            color: sanitize_color(color),
            accent: sanitize_color(accent),
        });
    });
}

/// Mount a live 3D gallery arc showing the actual running source code and live call telemetry
/// of every resident program currently loaded inside Stage. No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_live_plugins_arc(
    h: Host<LiveCtx>,
    center_x: f32,
    center_y: f32,
    center_z: f32,
    radius: f32,
    start_yaw: f32,
    arc_span: f32,
    scale: f32,
    lines_per_page: u32,
    max_pages_per_plugin: u32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.plugin_arc = Some(WorldPluginArc {
            center: [
                sanitize_finite(center_x, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(center_y, 12.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(center_z, 0.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            radius: sanitize_finite(radius, 95.0).clamp(10.0, 5000.0),
            start_yaw: sanitize_finite(start_yaw, 0.35),
            arc_span: sanitize_finite(arc_span, 1.4)
                .clamp(-core::f32::consts::TAU, core::f32::consts::TAU),
            scale: sanitize_finite(scale, 0.42).clamp(0.05, 10.0),
            lines_per_page: lines_per_page.clamp(16, 160),
            max_pages_per_plugin: max_pages_per_plugin.clamp(1, 12),
        });
    });
}

/// Update group `gid`'s 3D pose, per-axis scale, tint RGBA, and blend factor at full frame rate.
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_group_pose(
    h: Host<LiveCtx>,
    gid: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    sx: f32,
    sy: f32,
    sz: f32,
    tint: [f32; 4],
    blend: f32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.group_updates.len() >= MAX_WORLD_GROUP_UPDATES {
            return;
        }
        c.world.group_updates.push(WorldGroupUpdate {
            gid,
            pos: [
                sanitize_finite(x, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(y, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(z, 0.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            euler_ypr: [
                sanitize_finite(yaw, 0.0),
                sanitize_finite(pitch, 0.0),
                sanitize_finite(roll, 0.0),
            ],
            scale: [
                sanitize_finite(sx, 1.0).clamp(0.001, 500.0),
                sanitize_finite(sy, 1.0).clamp(0.001, 500.0),
                sanitize_finite(sz, 1.0).clamp(0.001, 500.0),
            ],
            tint: sanitize_color(tint),
            blend: sanitize_finite(blend, 1.0).clamp(0.0, 1.0),
        });
    });
}

/// Emit a 3D cube mesh into the live glyph field pass (`lit = false` renders emissive/unlit).
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_cube(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    z: f32,
    sx: f32,
    sy: f32,
    sz: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    color: [f32; 4],
    lit: bool,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.cubes.len() >= MAX_WORLD_MESHES {
            return;
        }
        c.world.cubes.push(WorldMesh {
            pos: [
                sanitize_finite(x, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(y, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(z, 0.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            euler_ypr: [
                sanitize_finite(yaw, 0.0),
                sanitize_finite(pitch, 0.0),
                sanitize_finite(roll, 0.0),
            ],
            scale: [
                sanitize_finite(sx, 1.0).clamp(0.001, 100_000.0),
                sanitize_finite(sy, 1.0).clamp(0.001, 100_000.0),
                sanitize_finite(sz, 1.0).clamp(0.001, 100_000.0),
            ],
            color: sanitize_color(color),
            lit,
        });
    });
}

/// Emit a 3D quad mesh (XY plane facing `+Z`) into the live glyph field pass.
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_quad(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    z: f32,
    sx: f32,
    sy: f32,
    sz: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    color: [f32; 4],
    lit: bool,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.quads.len() >= MAX_WORLD_MESHES {
            return;
        }
        c.world.quads.push(WorldMesh {
            pos: [
                sanitize_finite(x, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(y, 0.0).clamp(-1_000_000.0, 1_000_000.0),
                sanitize_finite(z, 0.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            euler_ypr: [
                sanitize_finite(yaw, 0.0),
                sanitize_finite(pitch, 0.0),
                sanitize_finite(roll, 0.0),
            ],
            scale: [
                sanitize_finite(sx, 1.0).clamp(0.001, 100_000.0),
                sanitize_finite(sy, 1.0).clamp(0.001, 100_000.0),
                sanitize_finite(sz, 1.0).clamp(0.001, 100_000.0),
            ],
            color: sanitize_color(color),
            lit,
        });
    });
}

#[cfg(all(test, not(relax)))]
mod tests {
    use super::*;
    use glyph_ui::validate_draw_list;

    fn sample_snapshot() -> Arc<HostSnapshot> {
        Arc::new(HostSnapshot {
            viewport: [1600.0, 1000.0],
            time_s: 12.5,
            dt_s: 0.016,
            fps: 120.0,
            frame_ms: 4.2,
            perspective: true,
            dock_collapsed: false,
            focused_window: 11,
            windows: vec![WindowPoseInfo {
                window_id: 11,
                translation: [100.0, 0.0, 0.0],
                size: [800.0, 600.0],
                depth: 8.0,
                focused: true,
                urgent: false,
                title: Text64::from_str_trunc("shell"),
                app_id: Text64::from_str_trunc("terminal"),
            }],
            programs: vec![ProgramSummary {
                name: Text64::from_str_trunc("arc_stage"),
                gen: 2,
                enabled: true,
                faulted: false,
                has_state: true,
                priority: 0,
                hooks_mask: HookKind::Arrange.bit() | HookKind::Hud.bit(),
                muted_mask: 0,
                is_world_owner: false,
                is_arrange_owner: true,
                last_fuel: 4200,
                last_alloc_bytes: 1024,
                total_calls: 15,
                last_error: Text128::EMPTY,
            }],
            local_terminal_group: Text64::from_str_trunc("live-1"),
            terminal_groups: vec![Text64::from_str_trunc("live-1")],
            terminals: vec![TerminalSummary {
                group: Text64::from_str_trunc("live-1"),
                termd_id: Text64::from_str_trunc("stage-1"),
                label: Text64::from_str_trunc("studio"),
                title: Text64::from_str_trunc("zsh"),
                cwd: Text128::from_str_trunc("/tmp"),
                window_id: 11,
                open: true,
                focused: true,
                local: true,
            }],
            fleet_enabled: true,
            fleet_connected: true,
            fleet_local_host: Text64::from_str_trunc("workstation"),
            fleet_agents: vec![FleetAgentSummary {
                name: Text64::from_str_trunc("builder"),
                host: Text64::from_str_trunc("workstation"),
                status: Text64::from_str_trunc("idle"),
                backend: Text64::from_str_trunc("agy"),
                session: Text64::from_str_trunc("agent-builder"),
                local: true,
            }],
            world_stats: WorldStatsSnapshot {
                active_glyphs: 42_000,
                active_groups: 12,
                scene_center: [10.0, 20.0, 30.0],
                scene_fit: 250.0,
                active_revision: 7,
                live_plugin_count: 1,
                live_plugin_rev: 99,
            },
            world_input: WorldInputSnapshot::default(),
        })
    }

    #[test]
    fn fixed_text_truncates_safely_at_utf8_boundaries() {
        let emoji = "🦀".repeat(20); // 80 bytes > 64
        let t = Text64::from_str_trunc(&emoji);
        assert_eq!(t.len(), 64);
        assert_eq!(t.as_str().chars().count(), 16);
        assert!(!t.is_empty());
        assert!(Text64::EMPTY.is_empty());
        assert_eq!(Text64::EMPTY.as_str(), "");
    }

    #[test]
    fn hook_kind_parses_short_and_export_names_and_marks_exclusives() {
        for kind in HookKind::ALL {
            assert_eq!(HookKind::parse(kind.as_str()), Some(kind));
            assert_eq!(HookKind::parse(kind.export_name()), Some(kind));
            assert_eq!(kind.name_text().as_str(), kind.as_str());
        }
        assert_eq!(HookKind::parse("event"), Some(HookKind::Event));
        assert_eq!(HookKind::parse("tick"), Some(HookKind::Tick));
        assert_eq!(HookKind::parse("command"), Some(HookKind::Command));
        assert_eq!(HookKind::parse("cmd"), Some(HookKind::Command));
        assert_eq!(HookKind::parse("bogus"), None);

        assert!(HookKind::World.is_exclusive());
        assert!(HookKind::Arrange.is_exclusive());
        assert!(!HookKind::Hud.is_exclusive());
        assert!(!HookKind::Event.is_exclusive());
        assert!(!HookKind::Tick.is_exclusive());
        assert!(!HookKind::Command.is_exclusive());
    }

    #[test]
    fn hud_phase_produces_valid_draw_list_and_reads_os_snapshots() {
        let mut ctx = LiveCtx::new(HookKind::Hud, "os_procman", sample_snapshot());
        Host::with_scoped(&mut ctx, |h| {
            assert_eq!(phase(h), HookKind::Hud);
            assert_eq!(self_program(h).as_str(), "os_procman");
            assert_eq!(viewport(h), [1600.0, 1000.0]);
            assert_eq!(fps(h), 120.0);
            assert!(is_perspective(h));
            assert!(!dock_collapsed(h));
            assert_eq!(window_count(h), 1);
            assert_eq!(focused_window(h), 11);
            assert_eq!(window_info(h, 0).title.as_str(), "shell");
            assert_eq!(program_count(h), 1);
            let p = program_info(h, 0);
            assert_eq!(p.name.as_str(), "arc_stage");
            assert!(p.is_arrange_owner);
            assert!(p.is_hook_active(HookKind::Arrange));
            assert_eq!(local_terminal_group(h).as_str(), "live-1");
            assert_eq!(terminal_group_count(h), 1);
            assert_eq!(terminal_group_name(h, 0).as_str(), "live-1");
            assert_eq!(terminal_count(h), 1);
            assert_eq!(terminal_info(h, 0).label.as_str(), "studio");
            assert!(fleet_enabled(h));
            assert!(fleet_connected(h));
            assert_eq!(fleet_local_host(h).as_str(), "workstation");
            assert_eq!(fleet_agent_count(h), 1);
            assert_eq!(fleet_agent_info(h, 0).name.as_str(), "builder");

            canvas_card(h, 24.0, 40.0, 280.0, 96.0);
            canvas_rect(
                h,
                0.0,
                0.0,
                280.0,
                96.0,
                [0.08, 0.1, 0.16, 0.92],
                [0.3, 0.7, 1.0, 1.0],
                1.5,
                10.0,
            );
            canvas_text(h, 14.0, 16.0, "LIVE HUD", 15.0, [1.0, 1.0, 1.0, 1.0]);
            canvas_button(
                h,
                "act",
                14.0,
                52.0,
                110.0,
                28.0,
                "Click",
                [0.2, 0.4, 0.8, 1.0],
                [1.0, 1.0, 1.0, 1.0],
            );

            // Out-of-phase mutations cleanly no-op in Hud phase.
            pose_set_window(h, 0, 1.0, 2.0, 3.0, 0.0, 0.0, 1.0, 1.0);
            world_clear(h, 1.0, 0.0, 0.0, 1.0);
            reply(h, "ignored");
        });
        assert_eq!(ctx.hud.origin, [24.0, 40.0]);
        assert_eq!(ctx.hud.draw_list.size, (280.0, 96.0));
        assert_eq!(ctx.hud.draw_list.rects.len(), 2);
        assert_eq!(ctx.hud.draw_list.texts.len(), 2);
        assert_eq!(ctx.hud.draw_list.hit_boxes.len(), 1);
        assert_eq!(ctx.hud.draw_list.hit_test(40.0, 64.0), Some("act"));
        assert!(!ctx.world.active);
        assert!(ctx.reply.is_none());
        assert!(ctx.pose_overrides.is_empty());
        validate_draw_list(&ctx.hud.draw_list).unwrap();
    }

    #[test]
    fn arrange_world_and_event_phases_gate_mutations_and_emit_effects() {
        // Arrange phase
        let mut arr = LiveCtx::new(HookKind::Arrange, "arc", sample_snapshot());
        Host::with_scoped(&mut arr, |h| {
            assert_eq!(pose_window_count(h), 1);
            assert_eq!(pose_window(h, 0).window_id, 11);
            pose_set_window(h, 0, 50.0, 10.0, 80.0, -0.2, 0.0, 1.05, 0.95);
            pose_set_window(h, 99, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0);
            canvas_card(h, 10.0, 10.0, 100.0, 100.0); // no-op in Arrange
        });
        let ov = arr.pose_overrides[0].unwrap();
        assert_eq!(ov.translation, [50.0, 10.0, 80.0]);
        assert_eq!(ov.scale, 1.05);
        assert_eq!(arr.hud.draw_list.size, (0.0, 0.0));

        // Event phase + all LiveEffect syscalls
        let mut ev = LiveCtx::for_event(
            "os_launcher",
            EVENT_IPC,
            "os_procman",
            "ping",
            "hello",
            sample_snapshot(),
        );
        Host::with_scoped(&mut ev, |h| {
            assert_eq!(event_kind(h), EVENT_IPC);
            assert_eq!(event_sender(h).as_str(), "os_procman");
            assert_eq!(event_topic(h).as_str(), "ping");
            assert_eq!(event_payload(h).as_str(), "hello");
            assert!(command_payload(h).is_empty());
            notice(h, "done", [0.2, 0.8, 0.5, 1.0]);
            toggle_dock(h);
            set_program_enabled(h, "arc_stage", false);
            set_hook_muted(h, "arc_stage", HookKind::Arrange, true);
            send_message(h, "os_procman", "pong", "ok");
            spawn_terminal(h, "Studio", "", "");
            set_terminal_label(h, "live-1", "stage-1", "Studio");
            focus_terminal(h, "live-1", "stage-1");
            spawn_agent(h, "worker-1", "agy", "", "");
            emit(h, &LiveEffect::TogglePerspective);
            reply(h, "ponged");
        });
        assert_eq!(ev.reply.as_deref(), Some("ponged"));
        assert_eq!(ev.effects.len(), 11);

        // World phase
        let mut world = LiveCtx::new(HookKind::World, "plaza", sample_snapshot());
        Host::with_scoped(&mut world, |h| {
            assert_eq!(world_glyph_count(h), 42_000);
            assert_eq!(world_group_count(h), 12);
            assert_eq!(world_active_revision(h), 7);
            world_clear(h, 0.04, 0.06, 0.09, 1.0);
            world_env(h, WORLD_ENV_GROUND, true, -20.0);
            world_camera_look_at(h, 0.0, 10.0, 50.0, 0.0, 10.0, 0.0);
            world_set_revision(h, 8);
            world_block(
                h,
                "hero.rs",
                "LIVE STAGE",
                0.0,
                12.0,
                -20.0,
                0.0,
                0.0,
                0.0,
                2.0,
                [0.22, 0.85, 1.0, 1.0],
            );
            world_group_pose(
                h, 0, 1.0, 2.0, 3.0, 0.2, 0.0, 0.0, 1.5, 1.5, 1.5, [1.0; 4], 1.0,
            );
            world_cube(
                h,
                0.0,
                0.0,
                -22.0,
                30.0,
                18.0,
                1.0,
                0.0,
                0.0,
                0.0,
                [0.08, 0.1, 0.15, 0.95],
                true,
            );
            world_quad(
                h,
                0.0,
                -10.0,
                0.0,
                100.0,
                100.0,
                1.0,
                0.0,
                core::f32::consts::FRAC_PI_2,
                0.0,
                [0.1, 0.2, 0.3, 0.4],
                false,
            );
            request_tick(h);
        });
        assert!(world.world.active);
        assert!(world.wants_tick);
        assert_eq!(world.world.blocks_revision, Some(8));
        assert_eq!(world.world.blocks.len(), 1);
        assert_eq!(world.world.group_updates.len(), 1);
        assert_eq!(world.world.cubes.len(), 1);
        assert_eq!(world.world.quads.len(), 1);
        let cam = world.world.camera.expect("camera set");
        assert!(cam.yaw.abs() < 1e-4);
        assert!(cam.pitch.abs() < 1e-4);
    }

    #[test]
    fn native_host_rejects_stale_reentrant_abi_mismatch_and_recovers_on_unwind() {
        let mut ctx = LiveCtx::new(HookKind::Hud, "test", sample_snapshot());
        let stale = Host::with_scoped(&mut ctx, |h| {
            assert!(!h.handle().is_null());
            assert_ne!(h.handle().table_tag(), 0);
            assert_ge_one(h.handle().slot_gen());
            let reentrant = h.with(|_| h.with(|_| ()).is_err()).unwrap();
            assert!(reentrant);
            h
        });
        assert!(stale.with(|_| ()).is_err());

        // Re-entering a new scope advances the recycled slot's generation so `stale` stays invalid.
        let mut ctx2 = LiveCtx::new(HookKind::Hud, "test2", sample_snapshot());
        Host::with_scoped(&mut ctx2, |h2| {
            assert_eq!(h2.handle().slot_index(), stale.handle().slot_index());
            assert_eq!(h2.handle().slot_gen(), stale.handle().slot_gen() + 1);
            assert!(stale.with(|_| ()).is_err());
        });

        // Explicit AbiDigest mismatch returns Invalid, reentrancy returns Busy, and panic unwinds
        // cleanly without leaving the slot stuck BUSY.
        let good_abi = LIVE_API_ABI_DIGEST;
        let bad_abi = AbiDigest::from_words(good_abi.lo ^ 1, good_abi.hi);
        let mut ctx3 = LiveCtx::new(HookKind::Hud, "test3", sample_snapshot());
        Host::with_scoped_abi(&mut ctx3, good_abi, |h3| {
            assert_eq!(h3.with_abi(bad_abi, |_| ()), ClaimOutcome::Invalid);
            let nested = h3.with_abi(good_abi, |_| {
                assert_eq!(h3.with_abi(good_abi, |_| ()), ClaimOutcome::Busy);
                42u32
            });
            assert_eq!(nested, ClaimOutcome::Claimed(42));

            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = h3.with_abi(good_abi, |_| panic!("boom"));
            }));
            assert!(panicked.is_err());
            assert_eq!(h3.with_abi(good_abi, |_| 7u32), ClaimOutcome::Claimed(7));
        });
    }

    fn assert_ge_one(v: u32) {
        assert!(v >= 1, "expected generation >= 1, got {v}");
    }

    #[test]
    fn live_api_abi_digest_and_hook_tokens_are_nonzero_and_unique() {
        assert!(!LIVE_API_ABI_DIGEST.is_zero());
        for (i, &h) in HookKind::ALL.iter().enumerate() {
            for (j, &other) in HookKind::ALL.iter().enumerate() {
                if i != j {
                    assert_ne!(h.fn_token(), other.fn_token());
                }
            }
        }
        let s1 = state_abi_digest("mod::State", 16, 8, "a:u64,b:u64");
        let s2 = state_abi_digest("mod::State", 16, 8, "a:u64,b:u32");
        assert_ne!(s1, s2);
    }
}
