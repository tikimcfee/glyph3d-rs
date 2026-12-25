//! Public constants, hook specification table, exclusive-owner policy, snippet wrapping,
//! and verdict / snapshot DTOs for [`super::LiveRuntime`].

use std::collections::BTreeMap;

use glyph_live_api::{
    AbiDigest, FnToken, HookKind, LiveEffect, PoseOverride, WorldOutput, LIVE_API_ABI_DIGEST,
};
use glyph_port::MAX_LIVE_SOURCE_BYTES;
use glyph_ui::UiDrawList;
use serde::{Deserialize, Serialize};

/// Canonical error returned by mutating runtime calls when Stage was not started under Relax.
pub const NOT_LIVE_ERROR: &str = "this Stage is not live: start it with cargo glyph live";

/// Per-call instruction fuel budget for standard hooks (`on_event`, `on_tick`, `on_command`,
/// `arrange`, `hud`, `eval`).
pub const DEFAULT_FRAME_FUEL: u64 = 500_000;
/// Per-frame instruction fuel budget for a resident program's `world` hook.
pub const DEFAULT_WORLD_FUEL: u64 = 2_000_000;
/// Initialization fuel budget for a resident program's `init() -> Box<State>` export.
pub const DEFAULT_INIT_FUEL: u64 = 2_000_000;
/// Per-call arena allocation growth cap (`16 MiB`).
pub const DEFAULT_ALLOC_CAP_BYTES: u64 = 16 * 1024 * 1024;
/// Wall-clock safety-net deadline for `std::relax::guard` (milliseconds).
pub const DEFAULT_DEADLINE_MS: u64 = 50;
/// Maximum number of simultaneously loaded resident programs.
pub const MAX_LOADED_MODULES: usize = 32;

/// Static specification of one resident hookpoint in the table-driven process table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookSpec {
    pub kind: HookKind,
    pub export_name: &'static str,
    /// Stable 256-bit location-independent BLAKE3 export identity across hot-reloads.
    pub token: FnToken,
    pub fuel_budget: u64,
    pub smoke_test: bool,
}

/// Compile-time 128-bit BLAKE3 ABI digest of the `glyph-live-api` guest/host contract.
pub const LIVE_RUNTIME_API_ABI: AbiDigest = LIVE_API_ABI_DIGEST;

/// Single source of truth for every supported resident-program hookpoint.
pub const HOOK_SPECS: &[HookSpec] = &[
    HookSpec {
        kind: HookKind::Event,
        export_name: HookKind::Event.export_name(),
        token: HookKind::Event.fn_token(),
        fuel_budget: DEFAULT_FRAME_FUEL,
        smoke_test: false,
    },
    HookSpec {
        kind: HookKind::Tick,
        export_name: HookKind::Tick.export_name(),
        token: HookKind::Tick.fn_token(),
        fuel_budget: DEFAULT_FRAME_FUEL,
        smoke_test: true,
    },
    HookSpec {
        kind: HookKind::Command,
        export_name: HookKind::Command.export_name(),
        token: HookKind::Command.fn_token(),
        fuel_budget: DEFAULT_FRAME_FUEL,
        smoke_test: false,
    },
    HookSpec {
        kind: HookKind::Arrange,
        export_name: HookKind::Arrange.export_name(),
        token: HookKind::Arrange.fn_token(),
        fuel_budget: DEFAULT_FRAME_FUEL,
        smoke_test: true,
    },
    HookSpec {
        kind: HookKind::World,
        export_name: HookKind::World.export_name(),
        token: HookKind::World.fn_token(),
        fuel_budget: DEFAULT_WORLD_FUEL,
        smoke_test: true,
    },
    HookSpec {
        kind: HookKind::Hud,
        export_name: HookKind::Hud.export_name(),
        token: HookKind::Hud.fn_token(),
        fuel_budget: DEFAULT_FRAME_FUEL,
        smoke_test: true,
    },
];

/// Look up the static [`HookSpec`] row for `kind`.
#[must_use]
pub fn hook_spec(kind: HookKind) -> &'static HookSpec {
    HOOK_SPECS
        .iter()
        .find(|s| s.kind == kind)
        .expect("every HookKind variant is registered in HOOK_SPECS")
}

/// Per-hook execution counters stored in each resident program's `BTreeMap<HookKind, HookStats>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookStats {
    pub calls: u64,
    pub last_fuel: u64,
    pub last_alloc_bytes: u64,
}

/// Pure candidate view for deterministic exclusive-owner resolution (`World`, `Arrange`).
#[cfg(any(relax, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExclusiveCandidate<'a> {
    pub name: &'a str,
    pub enabled: bool,
    pub faulted: bool,
    pub has_hook: bool,
    pub muted: bool,
    pub priority: i32,
    pub activation_seq: u64,
}

/// Pick the single active owner of an exclusive hook (`World` or `Arrange`):
/// highest `priority`, tie-broken by most-recently-enabled/loaded (`activation_seq`),
/// then lexicographical `name`. Disabled, faulted, or hook-muted programs are excluded.
#[cfg(any(relax, test))]
#[must_use]
pub(crate) fn resolve_exclusive_owner<'a>(
    candidates: impl IntoIterator<Item = ExclusiveCandidate<'a>>,
) -> Option<&'a str> {
    candidates
        .into_iter()
        .filter(|c| c.enabled && !c.faulted && c.has_hook && !c.muted)
        .max_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.activation_seq.cmp(&b.activation_seq))
                .then_with(|| a.name.cmp(b.name))
        })
        .map(|c| c.name)
}

/// Wrap a REPL snippet/body into a complete sandboxed module exporting `pub fn eval(h: Host<LiveCtx>)`.
/// If `source` already declares `pub fn eval(`, it is compiled as-is.
///
/// # Errors
/// Returns an error if `source` is empty or exceeds [`MAX_LIVE_SOURCE_BYTES`].
pub fn wrap_eval_snippet(source: &str) -> Result<String, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("eval snippet must not be empty".to_owned());
    }
    if source.len() > MAX_LIVE_SOURCE_BYTES {
        return Err(format!(
            "eval snippet is {} bytes; the limit is {MAX_LIVE_SOURCE_BYTES}",
            source.len()
        ));
    }
    if trimmed.contains("pub fn eval(") || trimmed.contains("pub fn eval (") {
        return Ok(source.to_owned());
    }
    Ok(format!(
        "#[allow(unused_imports)]\n\
         use glyph_live_api::{{self as live, HookKind, Host, LiveCtx, LiveEffect}};\n\
         #[allow(unused_variables)]\n\
         pub fn eval(h: Host<LiveCtx>) {{\n\
         {source}\n\
         }}\n"
    ))
}

/// Outcome classification of [`super::LiveRuntime::load_or_replace`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadAction {
    Loaded,
    Patched,
    Reloaded,
    Refused,
}

/// Structured verdict returned by [`super::LiveRuntime::load_or_replace`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoadVerdict {
    pub ok: bool,
    pub name: String,
    pub action: LoadAction,
    pub gen: u64,
    pub hooks: Vec<String>,
    pub has_state: bool,
    pub compile_ms: f64,
    pub error: Option<String>,
}

/// Outcome classification of [`super::LiveRuntime::stream`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamStatus {
    Applied,
    Incomplete,
    Pending,
    NeedsReload,
    Reloaded,
    Finished,
    Refused,
}

/// Structured verdict returned by [`super::LiveRuntime::stream`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamVerdict {
    pub ok: bool,
    pub name: String,
    pub status: StreamStatus,
    pub kept_items: usize,
    pub gen: u64,
    pub hooks: Vec<String>,
    pub elapsed_ms: f64,
    pub error: Option<String>,
}

/// Structured verdict returned by [`super::LiveRuntime::eval_snippet`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalVerdict {
    pub ok: bool,
    pub reply: Option<String>,
    pub effects_count: usize,
    pub fuel: u64,
    pub alloc_bytes: u64,
    pub compile_ms: f64,
    pub run_ms: f64,
    pub error: Option<String>,
}

/// Status snapshot of one loaded resident program (serialized directly into `stagectl live list`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiveModuleInfo {
    pub name: String,
    pub gen: u64,
    pub enabled: bool,
    pub hooks: Vec<String>,
    pub muted_hooks: Vec<String>,
    pub priority: i32,
    pub world_owner: bool,
    pub arrange_owner: bool,
    pub has_state: bool,
    pub faulted: bool,
    pub last_error: Option<String>,
    pub last_fuel: u64,
    pub last_alloc_bytes: u64,
    pub last_compile_ms: f64,
    pub hook_stats: BTreeMap<String, HookStats>,
}

/// Validated HUD card produced by one resident program for `app/hud.rs`.
#[derive(Clone, Debug)]
pub struct RenderedLiveHud {
    pub name: String,
    pub origin: [f32; 2],
    pub draw_list: UiDrawList,
    pub faulted: bool,
    pub last_error: Option<String>,
}

/// Output of Phase 3a (`HookKind::Arrange` exclusive-owner pass).
#[derive(Clone, Debug, Default)]
pub struct ArrangePassOutput {
    pub owner: Option<String>,
    pub overrides: Vec<Option<PoseOverride>>,
    pub wants_tick: bool,
    pub deferred_effects: Vec<(String, Vec<LiveEffect>)>,
}

/// Output of Phase 3b (`HookKind::World` exclusive-owner pass).
#[derive(Clone, Debug, Default)]
pub struct WorldPassOutput {
    pub owner: Option<String>,
    pub output: Option<WorldOutput>,
    pub wants_tick: bool,
    pub deferred_effects: Vec<(String, Vec<LiveEffect>)>,
}

/// Output of Phase 3c (`HookKind::Hud` additive pass).
#[derive(Clone, Debug, Default)]
pub struct HudPassOutput {
    pub cards: Vec<RenderedLiveHud>,
    pub wants_tick: bool,
    pub deferred_effects: Vec<(String, Vec<LiveEffect>)>,
}

/// Live in-memory code + execution telemetry snapshot of one loaded resident program,
/// consumed by Stage's 3D Live Code Gallery to render real running code and call traces.
#[derive(Clone, Debug)]
pub struct LiveGuestCodeSnapshot {
    pub name: String,
    pub gen: u64,
    pub enabled: bool,
    pub hooks: Vec<String>,
    pub muted_hooks: Vec<String>,
    pub world_owner: bool,
    pub arrange_owner: bool,
    pub has_state: bool,
    pub faulted: bool,
    pub last_error: Option<String>,
    pub compile_ms: f64,
    pub last_fuel: u64,
    pub last_alloc_bytes: u64,
    pub hook_stats: BTreeMap<HookKind, HookStats>,
    pub recent_calls: Vec<String>,
    pub source: String,
}
