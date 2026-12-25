//! Arena-safe fixed-capacity UTF-8 strings, protocol constants, [`HookKind`],
//! compile-time BLAKE3 ABI digest, and input sanitization helpers.

use core::mem::{align_of, size_of};

use glyph_plugin_abi::{AbiDigest, FnToken};

use crate::snapshots::{
    FleetAgentSummary, PoseOverride, ProgramSummary, TerminalSummary, WindowPoseInfo, WorldCamera,
    WorldGroupUpdate, WorldInputSnapshot, WorldMesh, WorldPluginArc, WorldStatsSnapshot,
};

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

pub(crate) fn sanitize_finite(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

pub(crate) fn sanitize_color(c: [f32; 4]) -> [f32; 4] {
    c.map(|v| sanitize_finite(v, 0.0).clamp(0.0, 1.0))
}

pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn opt_non_empty(s: &str, max_bytes: usize) -> Option<String> {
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

/// Compile-time 128-bit BLAKE3 ABI digest binding `glyph-live-api`'s nominal version and the
/// `(size_of, align_of)` of the 15 listed arena-crossing `Copy` data types.
///
/// Any size/alignment shift in `Text64`/`Text128`/`Text512`, `HookKind`, `WindowPoseInfo`,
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
