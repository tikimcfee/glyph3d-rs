//! In-process sandboxed resident-program OS runtime (`LiveRuntime`).
//!
//! Under `cfg(relax)` this hosts resident Rust programs via `std::relax::Module` against the
//! unified `glyph-live-api` capability ABI (`Host<LiveCtx>` + table-driven [`HookKind`]):
//! 4 GiB SFI arena confinement, compile-time safe-Rust enforcement, per-call deterministic
//! fuel and allocation budgets (`Budget`), wall-clock `guard`, token-by-token streaming,
//! opaque arena state (`Inst`), state-preserving suspension (`enabled` / `muted_hooks`),
//! explicit exclusive-owner resolution for `World` / `Arrange`, transient one-shot
//! `eval_snippet`, zero-downtime candidate swap, and last-good-HUD rollback on fault.
//!
//! Under `cfg(not(relax))` (`rustc` builds), all public types, policy helpers, and methods
//! compile cleanly so `app/*`, `live/store.rs`, and frame call sites stay unconditionally
//! type-checked and unit-testable, while mutating runtime calls fail fast with
//! [`NOT_LIVE_ERROR`].

use std::collections::BTreeMap;
use std::sync::Arc;

use glyph_live_api::{
    AbiDigest, FnToken, HookKind, HostSnapshot, LiveEffect, PoseOverride, ProgramSummary,
    WorldOutput, LIVE_API_ABI_DIGEST,
};
use glyph_port::MAX_LIVE_SOURCE_BYTES;
use glyph_ui::UiDrawList;
use serde::{Deserialize, Serialize};

use crate::live::store::ProgramStateOverride;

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

/// Outcome classification of [`LiveRuntime::load_or_replace`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadAction {
    Loaded,
    Patched,
    Reloaded,
    Refused,
}

/// Structured verdict returned by [`LiveRuntime::load_or_replace`].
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

/// Outcome classification of [`LiveRuntime::stream`].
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

/// Structured verdict returned by [`LiveRuntime::stream`].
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

/// Structured verdict returned by [`LiveRuntime::eval_snippet`].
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

/// In-process process table and scheduler for all loaded resident programs.
pub struct LiveRuntime {
    boot_errors: BTreeMap<String, String>,
    pending_faults: Vec<(String, u64, String)>,
    #[cfg(relax)]
    inner: relax_impl::Inner,
}

impl Default for LiveRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveRuntime {
    /// Create an empty runtime (no resident programs loaded yet).
    #[must_use]
    pub fn new() -> Self {
        Self {
            boot_errors: BTreeMap::new(),
            pending_faults: Vec::new(),
            #[cfg(relax)]
            inner: relax_impl::Inner::new(),
        }
    }

    /// Whether this Stage process is running under Relax and can host live programs.
    #[must_use]
    pub const fn is_available() -> bool {
        cfg!(relax)
    }

    /// Whether zero resident programs are currently loaded (cheap O(1) early-out).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        #[cfg(relax)]
        {
            self.inner.is_empty()
        }
        #[cfg(not(relax))]
        {
            true
        }
    }

    /// Number of currently loaded resident programs.
    #[must_use]
    pub fn loaded_count(&self) -> usize {
        #[cfg(relax)]
        {
            self.inner.loaded_count()
        }
        #[cfg(not(relax))]
        {
            0
        }
    }

    /// Pre-warm sandbox std twins once at boot so the first interactive load runs in ~10–40 ms.
    pub fn warm_up(&mut self) -> f64 {
        #[cfg(relax)]
        {
            self.inner.warm_up()
        }
        #[cfg(not(relax))]
        {
            0.0
        }
    }

    /// Load `name` from `source`, or replace it if already loaded (preserving `Inst` on in-place
    /// patches and preserving `enabled`/`muted_hooks` across hot reloads).
    pub fn load_or_replace(&mut self, name: &str, source: &str) -> LoadVerdict {
        #[cfg(relax)]
        {
            let verdict = self.inner.load_or_replace(name, source);
            if verdict.ok {
                self.boot_errors.remove(name);
            }
            verdict
        }
        #[cfg(not(relax))]
        {
            let _ = source;
            LoadVerdict {
                ok: false,
                name: name.to_owned(),
                action: LoadAction::Refused,
                gen: 0,
                hooks: Vec::new(),
                has_state: false,
                compile_ms: 0.0,
                error: Some(NOT_LIVE_ERROR.to_owned()),
            }
        }
    }

    /// Feed the growing source text of resident program `name`.
    pub fn stream(&mut self, name: &str, text: &str, finish: bool) -> StreamVerdict {
        #[cfg(relax)]
        {
            let verdict = self.inner.stream(name, text, finish);
            if verdict.ok && finish {
                self.boot_errors.remove(name);
            }
            verdict
        }
        #[cfg(not(relax))]
        {
            let _ = (text, finish);
            StreamVerdict {
                ok: false,
                name: name.to_owned(),
                status: StreamStatus::Refused,
                kept_items: 0,
                gen: 0,
                hooks: Vec::new(),
                elapsed_ms: 0.0,
                error: Some(NOT_LIVE_ERROR.to_owned()),
            }
        }
    }

    /// Unload a running resident program by name. Returns `true` if one was loaded.
    pub fn unload(&mut self, name: &str) -> bool {
        self.boot_errors.remove(name);
        #[cfg(relax)]
        {
            self.inner.unload(name)
        }
        #[cfg(not(relax))]
        {
            false
        }
    }

    /// Suspend (`enabled == false`) or resume (`enabled == true`) resident program `name`,
    /// preserving its `Inst` memory and compiled code with zero recompile.
    ///
    /// # Errors
    /// Returns an error when Stage is not live or `name` is not loaded.
    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<LiveModuleInfo, String> {
        #[cfg(relax)]
        {
            self.inner.set_enabled(name, enabled)
        }
        #[cfg(not(relax))]
        {
            let _ = (name, enabled);
            Err(NOT_LIVE_ERROR.to_owned())
        }
    }

    /// Mute (`muted == true`) or unmute (`muted == false`) one [`HookKind`] on resident program
    /// `name`, preserving its `Inst` memory and compiled code with zero recompile.
    ///
    /// # Errors
    /// Returns an error when Stage is not live or `name` is not loaded.
    pub fn set_hook_muted(
        &mut self,
        name: &str,
        hook: HookKind,
        muted: bool,
    ) -> Result<LiveModuleInfo, String> {
        #[cfg(relax)]
        {
            self.inner.set_hook_muted(name, hook, muted)
        }
        #[cfg(not(relax))]
        {
            let _ = (name, hook, muted);
            Err(NOT_LIVE_ERROR.to_owned())
        }
    }

    /// Update exclusive-ownership `priority` for resident program `name`.
    ///
    /// # Errors
    /// Returns an error when Stage is not live or `name` is not loaded.
    pub fn set_priority(&mut self, name: &str, priority: i32) -> Result<LiveModuleInfo, String> {
        #[cfg(relax)]
        {
            self.inner.set_priority(name, priority)
        }
        #[cfg(not(relax))]
        {
            let _ = (name, priority);
            Err(NOT_LIVE_ERROR.to_owned())
        }
    }

    /// True if at least one loaded, enabled, non-faulted, unmuted program exports `hook`.
    /// Zero-cost fast path for skipping inactive phases in `StageApp`.
    #[must_use]
    pub fn has_active_hook(&self, hook: HookKind) -> bool {
        #[cfg(relax)]
        {
            self.inner.has_active_hook(hook)
        }
        #[cfg(not(relax))]
        {
            let _ = hook;
            false
        }
    }

    /// True if at least one enabled, hud-unmuted program can render a HUD card (including a
    /// faulted program with a preserved last-good HUD).
    #[must_use]
    pub fn has_renderable_hud(&self) -> bool {
        #[cfg(relax)]
        {
            self.inner.has_renderable_hud()
        }
        #[cfg(not(relax))]
        {
            false
        }
    }

    /// Active exclusive owner for `HookKind::World` or `HookKind::Arrange` (returns `None` for
    /// additive hooks or when no enabled/unmuted/non-faulted program exports that hook).
    #[must_use]
    pub fn owner_of(&self, hook: HookKind) -> Option<String> {
        if !hook.is_exclusive() {
            return None;
        }
        #[cfg(relax)]
        {
            self.inner.owner_of(hook)
        }
        #[cfg(not(relax))]
        {
            None
        }
    }

    /// Current running source text of loaded program `name`, if any.
    #[must_use]
    pub fn source_of(&self, name: &str) -> Option<&str> {
        #[cfg(relax)]
        {
            self.inner.source_of(name)
        }
        #[cfg(not(relax))]
        {
            let _ = name;
            None
        }
    }

    /// Current status snapshot of one loaded program `name`, if any.
    #[must_use]
    pub fn info_of(&self, name: &str) -> Option<LiveModuleInfo> {
        #[cfg(relax)]
        {
            self.inner.info_of(name)
        }
        #[cfg(not(relax))]
        {
            let _ = name;
            None
        }
    }

    /// Status snapshot of every loaded resident program in deterministic name order.
    #[must_use]
    pub fn list(&self) -> Vec<LiveModuleInfo> {
        #[cfg(relax)]
        {
            self.inner.list()
        }
        #[cfg(not(relax))]
        {
            Vec::new()
        }
    }

    /// Read-only `Copy` process-table summaries exported into `HostSnapshot` for `Host<LiveCtx>`.
    #[must_use]
    pub fn program_summaries(&self) -> Vec<ProgramSummary> {
        #[cfg(relax)]
        {
            self.inner.program_summaries()
        }
        #[cfg(not(relax))]
        {
            Vec::new()
        }
    }

    /// Persisted override view for one loaded program (for writing `live/state.json`).
    #[must_use]
    pub fn state_override_of(&self, name: &str) -> Option<ProgramStateOverride> {
        #[cfg(relax)]
        {
            self.inner.state_override_of(name)
        }
        #[cfg(not(relax))]
        {
            let _ = name;
            None
        }
    }

    /// Apply persisted `live/state.json` overrides to a freshly booted program `name`.
    pub fn apply_state_override(&mut self, name: &str, state: &ProgramStateOverride) -> bool {
        #[cfg(relax)]
        {
            self.inner.apply_state_override(name, state)
        }
        #[cfg(not(relax))]
        {
            let _ = (name, state);
            false
        }
    }

    /// Record a kept program that failed to load at boot so `live list` reports it cleanly.
    pub fn record_boot_error(&mut self, name: &str, error: String) {
        self.boot_errors.insert(name.to_owned(), error);
    }

    /// Kept programs that failed at boot (`(name, error)` in deterministic name order).
    #[must_use]
    pub fn boot_errors(&self) -> Vec<(String, String)> {
        self.boot_errors
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Drain newly latched runtime faults (`(name, gen, error)`) for `WmEvent::LiveChanged`.
    pub fn take_fault_events(&mut self) -> Vec<(String, u64, String)> {
        std::mem::take(&mut self.pending_faults)
    }

    /// Revision hash covering loaded programs' names, gens, enabled/muted state, source lengths,
    /// fault states, and call counts.
    #[must_use]
    pub fn guest_code_revision(&self) -> u64 {
        #[cfg(relax)]
        {
            self.inner.guest_code_revision()
        }
        #[cfg(not(relax))]
        {
            0
        }
    }

    /// Snapshot of every loaded program's live in-memory source code and call telemetry.
    #[must_use]
    pub fn guest_code_snapshots(&self) -> Vec<LiveGuestCodeSnapshot> {
        #[cfg(relax)]
        {
            self.inner.guest_code_snapshots()
        }
        #[cfg(not(relax))]
        {
            Vec::new()
        }
    }

    /// Phase 1: run every enabled, non-faulted, unmuted `on_tick` hook in deterministic name order.
    /// Returns `(per_program_effects, any_wants_tick)`.
    pub fn run_ticks(
        &mut self,
        snapshot: Arc<HostSnapshot>,
    ) -> (Vec<(String, Vec<LiveEffect>)>, bool) {
        #[cfg(relax)]
        {
            self.inner.run_ticks(snapshot, &mut self.pending_faults)
        }
        #[cfg(not(relax))]
        {
            let _ = snapshot;
            (Vec::new(), false)
        }
    }

    /// Phase 1 / Phase 2 IPC: dispatch an event (`EVENT_HIT`, `EVENT_IPC`, `EVENT_COMMAND`)
    /// directly to `name`'s `on_event` hook.
    ///
    /// # Errors
    /// Returns an error if Stage is not live, or `name` is missing, disabled, faulted, muted,
    /// exports no `on_event`, or faults during execution.
    pub fn dispatch_event(
        &mut self,
        name: &str,
        kind: u32,
        sender: &str,
        topic: &str,
        payload: &str,
        snapshot: Arc<HostSnapshot>,
    ) -> Result<(Vec<LiveEffect>, Option<String>), String> {
        #[cfg(relax)]
        {
            self.inner.dispatch_event(
                name,
                kind,
                sender,
                topic,
                payload,
                snapshot,
                &mut self.pending_faults,
            )
        }
        #[cfg(not(relax))]
        {
            let _ = (name, kind, sender, topic, payload, snapshot);
            Err(NOT_LIVE_ERROR.to_owned())
        }
    }

    /// Phase 1: dispatch a command (`stagectl live call <name> <payload>`) to `name`'s
    /// `on_command` hook if exported, falling back to `on_event` (`EVENT_COMMAND`) when only
    /// `on_event` is exported.
    ///
    /// # Errors
    /// Returns an error if Stage is not live, or `name` is missing, disabled, faulted, muted,
    /// exports neither `on_command` nor `on_event`, or faults during execution.
    pub fn dispatch_command(
        &mut self,
        name: &str,
        payload: &str,
        snapshot: Arc<HostSnapshot>,
    ) -> Result<(Vec<LiveEffect>, Option<String>), String> {
        #[cfg(relax)]
        {
            self.inner
                .dispatch_command(name, payload, snapshot, &mut self.pending_faults)
        }
        #[cfg(not(relax))]
        {
            let _ = (name, payload, snapshot);
            Err(NOT_LIVE_ERROR.to_owned())
        }
    }

    /// Transient one-shot sandboxed Rust REPL evaluation: wraps `source` into a module exporting
    /// `pub fn eval(h: Host<LiveCtx>)`, compiles, executes once under full sandbox fuel/alloc/wall
    /// limits, returns `(EvalVerdict, Vec<LiveEffect>)`, and unloads cleanly.
    pub fn eval_snippet(
        &mut self,
        source: &str,
        snapshot: Arc<HostSnapshot>,
    ) -> (EvalVerdict, Vec<LiveEffect>) {
        #[cfg(relax)]
        {
            self.inner.eval_snippet(source, snapshot)
        }
        #[cfg(not(relax))]
        {
            let _ = (source, snapshot);
            (
                EvalVerdict {
                    ok: false,
                    reply: None,
                    effects_count: 0,
                    fuel: 0,
                    alloc_bytes: 0,
                    compile_ms: 0.0,
                    run_ms: 0.0,
                    error: Some(NOT_LIVE_ERROR.to_owned()),
                },
                Vec::new(),
            )
        }
    }

    /// Phase 3a: invoke the single exclusive `arrange` owner (if any).
    pub fn run_arrange(&mut self, snapshot: Arc<HostSnapshot>) -> ArrangePassOutput {
        #[cfg(relax)]
        {
            self.inner.run_arrange(snapshot, &mut self.pending_faults)
        }
        #[cfg(not(relax))]
        {
            let _ = snapshot;
            ArrangePassOutput::default()
        }
    }

    /// Phase 3b: invoke the single exclusive `world` owner (if any).
    pub fn run_world(&mut self, snapshot: Arc<HostSnapshot>) -> WorldPassOutput {
        #[cfg(relax)]
        {
            self.inner.run_world(snapshot, &mut self.pending_faults)
        }
        #[cfg(not(relax))]
        {
            let _ = snapshot;
            WorldPassOutput::default()
        }
    }

    /// Phase 3c: invoke every enabled, unmuted `hud` hook in deterministic name order
    /// (preserving last-good HUD rollback for enabled faulted programs).
    pub fn run_huds(&mut self, snapshot: Arc<HostSnapshot>) -> HudPassOutput {
        #[cfg(relax)]
        {
            self.inner.run_huds(snapshot, &mut self.pending_faults)
        }
        #[cfg(not(relax))]
        {
            let _ = snapshot;
            HudPassOutput::default()
        }
    }
}

#[cfg(relax)]
mod relax_impl {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::hash::{Hash, Hasher};
    use std::relax::{guard, Budget, BudgetError, Edit, Host, Inst, Module, Stream};
    use std::sync::Arc;
    use std::time::Instant;

    use glyph_live_api::{
        AbiDigest, ClaimOutcome, HookKind, HostSnapshot, HotHandle, LiveCtx, LiveEffect,
        ProgramSummary, Text128, Text64, WindowPoseInfo, EVENT_COMMAND, EVENT_HIT, EVENT_IPC,
    };
    use glyph_ui::{validate_draw_list, UiDrawList};

    use super::{
        hook_spec, resolve_exclusive_owner, wrap_eval_snippet, ArrangePassOutput, EvalVerdict,
        ExclusiveCandidate, HookStats, HudPassOutput, LiveGuestCodeSnapshot, LiveModuleInfo,
        LoadAction, LoadVerdict, RenderedLiveHud, StreamStatus, StreamVerdict, WorldPassOutput,
        DEFAULT_ALLOC_CAP_BYTES, DEFAULT_DEADLINE_MS, DEFAULT_FRAME_FUEL, DEFAULT_INIT_FUEL,
        HOOK_SPECS, MAX_LOADED_MODULES,
    };
    use crate::live::abi_guard::{
        evaluate_state_patch, source_state_abi_digest, LiveModuleRegistry, StatePatchDecision,
    };
    use crate::live::store::ProgramStateOverride;

    const API_DEPS: &[&str] = &["glyph_live_api"];

    /// RAII guard ensuring transient modules (such as one-shot `eval_snippet`) always unload.
    struct UnloadGuard(Module);
    impl Drop for UnloadGuard {
        fn drop(&mut self) {
            self.0.unload();
        }
    }

    #[derive(Clone, Copy)]
    enum HookFn {
        Stateless(fn(Host<LiveCtx>)),
        Stateful(fn(Inst, Host<LiveCtx>)),
    }

    #[derive(Clone, Default)]
    struct ProbedModule {
        init: Option<fn() -> Inst>,
        priority_fn: Option<fn() -> i32>,
        hooks: BTreeMap<HookKind, HookFn>,
    }

    impl ProbedModule {
        fn names(&self) -> Vec<String> {
            self.hooks.keys().map(|k| k.as_str().to_owned()).collect()
        }

        fn hooks_mask(&self) -> u32 {
            self.hooks.keys().fold(0u32, |m, k| m | k.bit())
        }

        fn has_any_hook(&self) -> bool {
            !self.hooks.is_empty()
        }

        fn uses_state(&self) -> bool {
            self.init.is_some()
                || self
                    .hooks
                    .values()
                    .any(|f| matches!(f, HookFn::Stateful(_)))
        }

        fn signature_key(&self) -> (bool, Vec<(HookKind, bool)>) {
            (
                self.init.is_some(),
                self.hooks
                    .iter()
                    .map(|(&k, f)| (k, matches!(f, HookFn::Stateful(_))))
                    .collect(),
            )
        }
    }

    struct LastGoodHud {
        origin: [f32; 2],
        draw_list: UiDrawList,
    }

    struct LoadedModule {
        name: String,
        module: Module,
        gen: u64,
        /// ABA-proof generational handle tracked in [`Inner::registry`].
        handle: HotHandle,
        /// 128-bit BLAKE3 structural + nominal ABI digest of module-scope state types.
        state_abi: Option<AbiDigest>,
        enabled: bool,
        muted_hooks: BTreeSet<HookKind>,
        priority: i32,
        activation_seq: u64,
        /// Latest applied source text.
        source: String,
        /// Last verified complete source text safe for full rollback via `replace`/`load_fresh`.
        last_complete_source: Option<String>,
        /// Newest prefix for which Relax returned `Stream::Pending`.
        pending_stream: Option<String>,
        probed: ProbedModule,
        inst: Option<Inst>,
        faulted: bool,
        last_error: Option<String>,
        last_fuel: u64,
        last_alloc_bytes: u64,
        last_compile_ms: f64,
        last_good_hud: Option<LastGoodHud>,
        stats: BTreeMap<HookKind, HookStats>,
        recent_calls: VecDeque<String>,
    }

    impl LoadedModule {
        fn push_trace(&mut self, line: String) {
            if self.recent_calls.len() >= 6 {
                self.recent_calls.pop_front();
            }
            self.recent_calls.push_back(line);
        }

        fn record_call(&mut self, kind: HookKind, fuel: u64, alloc: u64) {
            self.last_fuel = fuel;
            self.last_alloc_bytes = alloc;
            let st = self.stats.entry(kind).or_default();
            st.calls = st.calls.saturating_add(1);
            st.last_fuel = fuel;
            st.last_alloc_bytes = alloc;
        }

        fn muted_mask(&self) -> u32 {
            self.muted_hooks.iter().fold(0u32, |m, k| m | k.bit())
        }

        fn muted_names(&self) -> Vec<String> {
            self.muted_hooks
                .iter()
                .map(|k| k.as_str().to_owned())
                .collect()
        }

        fn total_calls(&self) -> u64 {
            self.stats
                .values()
                .fold(0u64, |acc, s| acc.saturating_add(s.calls))
        }

        fn is_hook_active(&self, kind: HookKind) -> bool {
            self.enabled
                && !self.faulted
                && self.probed.hooks.contains_key(&kind)
                && !self.muted_hooks.contains(&kind)
        }

        fn info(&self, world_owner: Option<&str>, arrange_owner: Option<&str>) -> LiveModuleInfo {
            let hook_stats = self
                .stats
                .iter()
                .map(|(k, &v)| (k.as_str().to_owned(), v))
                .collect();
            LiveModuleInfo {
                name: self.name.clone(),
                gen: self.gen,
                enabled: self.enabled,
                hooks: self.probed.names(),
                muted_hooks: self.muted_names(),
                priority: self.priority,
                world_owner: world_owner == Some(self.name.as_str()),
                arrange_owner: arrange_owner == Some(self.name.as_str()),
                has_state: self.inst.is_some(),
                faulted: self.faulted,
                last_error: self.last_error.clone(),
                last_fuel: self.last_fuel,
                last_alloc_bytes: self.last_alloc_bytes,
                last_compile_ms: self.last_compile_ms,
                hook_stats,
            }
        }

        fn summary(
            &self,
            world_owner: Option<&str>,
            arrange_owner: Option<&str>,
        ) -> ProgramSummary {
            ProgramSummary {
                name: Text64::from_str_trunc(&self.name),
                gen: self.gen,
                enabled: self.enabled,
                faulted: self.faulted,
                has_state: self.inst.is_some(),
                priority: self.priority,
                hooks_mask: self.probed.hooks_mask(),
                muted_mask: self.muted_mask(),
                is_world_owner: world_owner == Some(self.name.as_str()),
                is_arrange_owner: arrange_owner == Some(self.name.as_str()),
                last_fuel: self.last_fuel,
                last_alloc_bytes: self.last_alloc_bytes,
                total_calls: self.total_calls(),
                last_error: self
                    .last_error
                    .as_deref()
                    .map_or(Text128::EMPTY, Text128::from_str_trunc),
            }
        }

        fn code_snapshot(
            &self,
            world_owner: Option<&str>,
            arrange_owner: Option<&str>,
        ) -> LiveGuestCodeSnapshot {
            LiveGuestCodeSnapshot {
                name: self.name.clone(),
                gen: self.gen,
                enabled: self.enabled,
                hooks: self.probed.names(),
                muted_hooks: self.muted_names(),
                world_owner: world_owner == Some(self.name.as_str()),
                arrange_owner: arrange_owner == Some(self.name.as_str()),
                has_state: self.inst.is_some(),
                faulted: self.faulted,
                last_error: self.last_error.clone(),
                compile_ms: self.last_compile_ms,
                last_fuel: self.last_fuel,
                last_alloc_bytes: self.last_alloc_bytes,
                hook_stats: self.stats.clone(),
                recent_calls: self.recent_calls.iter().cloned().collect(),
                source: self.source.clone(),
            }
        }

        fn state_override(&self) -> ProgramStateOverride {
            ProgramStateOverride {
                enabled: self.enabled,
                muted_hooks: self.muted_names(),
                priority: self.priority,
            }
        }
    }

    pub(super) struct Inner {
        warmed: bool,
        next_crate_seq: u64,
        next_activation_seq: u64,
        registry: LiveModuleRegistry,
        modules: BTreeMap<String, LoadedModule>,
    }

    impl Inner {
        fn register_handle(
            registry: &LiveModuleRegistry,
            name: &str,
            gen: u64,
            state_abi: Option<AbiDigest>,
        ) -> HotHandle {
            match registry.register(name, gen, state_abi) {
                Ok(h) => h,
                Err(e) => {
                    log::warn!(
                        "live runtime: failed to register handle for '{name}' gen={gen}: {e}"
                    );
                    HotHandle::NULL
                }
            }
        }

        fn validate_handle(registry: &LiveModuleRegistry, entry: &LoadedModule) -> bool {
            matches!(
                registry.validate(entry.handle, &entry.name, entry.gen, entry.state_abi),
                ClaimOutcome::Claimed(())
            )
        }

        fn sync_handle_generation(registry: &LiveModuleRegistry, entry: &LoadedModule) {
            if !registry.update_generation(entry.handle, entry.gen, entry.state_abi) {
                log::warn!(
                    "live runtime: failed to update handle generation for '{}' gen={}",
                    entry.name,
                    entry.gen
                );
            }
        }

        pub(super) fn new() -> Self {
            Self {
                warmed: false,
                next_crate_seq: 1,
                next_activation_seq: 1,
                registry: LiveModuleRegistry::with_capacity(MAX_LOADED_MODULES * 2),
                modules: BTreeMap::new(),
            }
        }

        pub(super) fn is_empty(&self) -> bool {
            self.modules.is_empty()
        }

        pub(super) fn loaded_count(&self) -> usize {
            self.modules.len()
        }

        fn alloc_crate_name(&mut self, name: &str) -> String {
            let seq = self.next_crate_seq;
            self.next_crate_seq = self.next_crate_seq.saturating_add(1);
            format!("__live_{name}_g{seq}")
        }

        fn next_activation(&mut self) -> u64 {
            let seq = self.next_activation_seq;
            self.next_activation_seq = self.next_activation_seq.saturating_add(1);
            seq
        }

        pub(super) fn owner_of(&self, hook: HookKind) -> Option<String> {
            if !hook.is_exclusive() {
                return None;
            }
            resolve_exclusive_owner(self.modules.values().map(|e| ExclusiveCandidate {
                name: e.name.as_str(),
                enabled: e.enabled,
                faulted: e.faulted,
                has_hook: e.probed.hooks.contains_key(&hook),
                muted: e.muted_hooks.contains(&hook),
                priority: e.priority,
                activation_seq: e.activation_seq,
            }))
            .map(str::to_owned)
        }

        fn owners(&self) -> (Option<String>, Option<String>) {
            (
                self.owner_of(HookKind::World),
                self.owner_of(HookKind::Arrange),
            )
        }

        pub(super) fn has_active_hook(&self, hook: HookKind) -> bool {
            self.modules.values().any(|e| e.is_hook_active(hook))
        }

        pub(super) fn has_renderable_hud(&self) -> bool {
            self.modules.values().any(|e| {
                e.enabled
                    && e.probed.hooks.contains_key(&HookKind::Hud)
                    && !e.muted_hooks.contains(&HookKind::Hud)
                    && (!e.faulted || e.last_good_hud.is_some())
            })
        }

        pub(super) fn warm_up(&mut self) -> f64 {
            if self.warmed {
                return 0.0;
            }
            let t0 = Instant::now();
            if let Ok(m) = Module::load_source(
                "__stage_live_warmup",
                "__warmup.rs",
                "pub fn _warm() -> u32 { 0 }\n",
                API_DEPS,
            ) {
                if let Ok(f) = m.get::<fn() -> u32>("_warm") {
                    let _ = guard(DEFAULT_DEADLINE_MS, f);
                }
                m.unload();
                self.warmed = true;
            }
            t0.elapsed().as_secs_f64() * 1000.0
        }

        pub(super) fn load_or_replace(&mut self, name: &str, source: &str) -> LoadVerdict {
            let t0 = Instant::now();
            if self.modules.contains_key(name) {
                self.replace_existing(name, source, t0)
            } else {
                self.load_fresh(name, source, None, t0)
            }
        }

        fn load_fresh(
            &mut self,
            name: &str,
            source: &str,
            prev_gen: Option<u64>,
            t0: Instant,
        ) -> LoadVerdict {
            if prev_gen.is_none()
                && !self.modules.contains_key(name)
                && self.modules.len() >= MAX_LOADED_MODULES
            {
                return refused_verdict(
                    name,
                    0,
                    Vec::new(),
                    false,
                    t0,
                    format!(
                        "maximum loaded live modules ({MAX_LOADED_MODULES}) reached; unload one first"
                    ),
                );
            }
            let prev_lifecycle = self.modules.get(name).map(|m| {
                (
                    m.enabled,
                    m.muted_hooks.clone(),
                    m.priority,
                    m.activation_seq,
                )
            });
            let next_gen = prev_gen.unwrap_or(0).saturating_add(1);
            let crate_name = self.alloc_crate_name(name);
            let display_path = format!("{name}.rs");
            let activation_seq = prev_lifecycle
                .as_ref()
                .map_or_else(|| self.next_activation(), |l| l.3);

            match compile_and_smoke(&crate_name, &display_path, source, next_gen, activation_seq) {
                Ok(mut entry) => {
                    let compile_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    entry.last_compile_ms = compile_ms;
                    if let Some((enabled, muted, prev_priority, _)) = prev_lifecycle {
                        entry.enabled = enabled;
                        entry.muted_hooks = muted;
                        if entry.probed.priority_fn.is_none() {
                            entry.priority = prev_priority;
                        }
                    }
                    let hooks = entry.probed.names();
                    let has_state = entry.inst.is_some();
                    let action = if prev_gen.is_some() {
                        LoadAction::Reloaded
                    } else {
                        LoadAction::Loaded
                    };
                    if let Some(old) = self.modules.remove(name) {
                        self.registry.retire(old.handle);
                        old.module.unload();
                    }
                    entry.handle = Self::register_handle(
                        &self.registry,
                        &entry.name,
                        entry.gen,
                        entry.state_abi,
                    );
                    self.modules.insert(name.to_owned(), entry);
                    LoadVerdict {
                        ok: true,
                        name: name.to_owned(),
                        action,
                        gen: next_gen,
                        hooks,
                        has_state,
                        compile_ms,
                        error: None,
                    }
                }
                Err(err) => {
                    let compile_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let (cur_gen, cur_hooks, cur_state) = match self.modules.get(name) {
                        Some(m) => (m.gen, m.probed.names(), m.inst.is_some()),
                        None => (0, Vec::new(), false),
                    };
                    LoadVerdict {
                        ok: false,
                        name: name.to_owned(),
                        action: LoadAction::Refused,
                        gen: cur_gen,
                        hooks: cur_hooks,
                        has_state: cur_state,
                        compile_ms,
                        error: Some(err),
                    }
                }
            }
        }

        fn rollback_in_place(
            &mut self,
            name: &str,
            rollback_src: Option<&str>,
            prev_gen: u64,
            prev_probed: &ProbedModule,
            had_inst: bool,
            err: String,
        ) -> (u64, Vec<String>, bool, String) {
            let Some(prev_src) = rollback_src else {
                self.unload(name);
                return (0, Vec::new(), false, err);
            };
            let Some(module) = self.modules.get(name).map(|e| e.module) else {
                return (0, Vec::new(), false, err);
            };
            let require_any = prev_probed.has_any_hook();
            if let Ok(Edit::Patched) = module.replace(prev_src) {
                if let Ok(restored) = probe_module(module, had_inst, require_any) {
                    let names = restored.names();
                    if let Some(entry) = self.modules.get_mut(name) {
                        entry.probed = restored;
                        entry.source = prev_src.to_owned();
                        entry.pending_stream = None;
                    }
                    return (prev_gen, names, had_inst, err);
                }
            }
            let prev_lifecycle = self.modules.get(name).map(|m| {
                (
                    m.enabled,
                    m.muted_hooks.clone(),
                    m.priority,
                    m.activation_seq,
                )
            });
            let crate_name = self.alloc_crate_name(name);
            let display_path = format!("{name}.rs");
            let activation_seq = prev_lifecycle
                .as_ref()
                .map_or_else(|| self.next_activation(), |l| l.3);
            match compile_and_smoke(
                &crate_name,
                &display_path,
                prev_src,
                prev_gen,
                activation_seq,
            ) {
                Ok(mut restored) => {
                    if let Some((enabled, muted, prev_priority, _)) = prev_lifecycle {
                        restored.enabled = enabled;
                        restored.muted_hooks = muted;
                        if restored.probed.priority_fn.is_none() {
                            restored.priority = prev_priority;
                        }
                    }
                    let hooks = restored.probed.names();
                    let has_state = restored.inst.is_some();
                    if let Some(old) = self.modules.remove(name) {
                        self.registry.retire(old.handle);
                        old.module.unload();
                    }
                    restored.handle = Self::register_handle(
                        &self.registry,
                        &restored.name,
                        restored.gen,
                        restored.state_abi,
                    );
                    self.modules.insert(name.to_owned(), restored);
                    (
                        prev_gen,
                        hooks,
                        has_state,
                        format!(
                            "{err} (reloaded previous generation after in-place rollback failed)"
                        ),
                    )
                }
                Err(reload_err) => {
                    self.unload(name);
                    (
                        0,
                        Vec::new(),
                        false,
                        format!(
                            "{err}; rollback to previous version also failed ({reload_err}), so '{name}' was unloaded"
                        ),
                    )
                }
            }
        }

        fn replace_existing(&mut self, name: &str, source: &str, t0: Instant) -> LoadVerdict {
            let (rollback_src, prev_gen, prev_probed, had_inst, prev_state_abi) = {
                let entry = &self.modules[name];
                let rb = entry.last_complete_source.clone().or_else(|| {
                    if entry.probed.has_any_hook() {
                        Some(entry.source.clone())
                    } else {
                        None
                    }
                });
                (
                    rb,
                    entry.gen,
                    entry.probed.clone(),
                    entry.inst.is_some(),
                    entry.state_abi,
                )
            };

            let next_state_abi = source_state_abi_digest(name, source);
            if let StatePatchDecision::ReloadRequired { reason } =
                evaluate_state_patch(prev_state_abi, next_state_abi, had_inst)
            {
                log::info!("live runtime: '{name}': {reason}");
                return self.load_fresh(name, source, Some(prev_gen), t0);
            }

            let replace_res = self.modules[name].module.replace(source);
            match replace_res {
                Ok(Edit::Patched) => {
                    let module = self.modules[name].module;
                    let probed = match probe_module(module, had_inst, true) {
                        Ok(h) => h,
                        Err(err) => {
                            let (gen, hooks, has_state, msg) = self.rollback_in_place(
                                name,
                                rollback_src.as_deref(),
                                prev_gen,
                                &prev_probed,
                                had_inst,
                                err,
                            );
                            return refused_verdict(name, gen, hooks, has_state, t0, msg);
                        }
                    };
                    let existing_inst = self.modules[name].inst;
                    let inst = match existing_inst {
                        Some(i) if probed.uses_state() => Some(i),
                        Some(_) => None,
                        None => match probed.init {
                            Some(init_fn) => match run_init(module, init_fn) {
                                Ok((i, _, _)) => Some(i),
                                Err(err) => {
                                    let (gen, hooks, has_state, msg) = self.rollback_in_place(
                                        name,
                                        rollback_src.as_deref(),
                                        prev_gen,
                                        &prev_probed,
                                        had_inst,
                                        format!("smoke init failed: {err}"),
                                    );
                                    return refused_verdict(name, gen, hooks, has_state, t0, msg);
                                }
                            },
                            None => None,
                        },
                    };
                    let new_priority = match probed.priority_fn {
                        Some(pf) => match run_priority(module, pf) {
                            Ok(p) => Some(p),
                            Err(err) => {
                                let (gen, hooks, has_state, msg) = self.rollback_in_place(
                                    name,
                                    rollback_src.as_deref(),
                                    prev_gen,
                                    &prev_probed,
                                    had_inst,
                                    format!("smoke priority failed: {err}"),
                                );
                                return refused_verdict(name, gen, hooks, has_state, t0, msg);
                            }
                        },
                        None => None,
                    };
                    match run_smoke(name, module, &probed, inst) {
                        Ok((smoke_hud, fuel, alloc)) => {
                            let compile_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            let entry = self.modules.get_mut(name).expect("module exists");
                            entry.gen = entry.gen.saturating_add(1);
                            entry.state_abi = next_state_abi;
                            Self::sync_handle_generation(&self.registry, entry);
                            entry.source = source.to_owned();
                            entry.last_complete_source = Some(source.to_owned());
                            entry.pending_stream = None;
                            entry.probed = probed;
                            entry.inst = inst;
                            if let Some(p) = new_priority {
                                entry.priority = p;
                            }
                            entry.faulted = false;
                            entry.last_error = None;
                            entry.last_fuel = fuel;
                            entry.last_alloc_bytes = alloc;
                            entry.last_compile_ms = compile_ms;
                            if let Some(hud) = smoke_hud {
                                entry.last_good_hud = Some(hud);
                            }
                            LoadVerdict {
                                ok: true,
                                name: name.to_owned(),
                                action: LoadAction::Patched,
                                gen: entry.gen,
                                hooks: entry.probed.names(),
                                has_state: entry.inst.is_some(),
                                compile_ms,
                                error: None,
                            }
                        }
                        Err(err) => {
                            let (gen, hooks, has_state, msg) = self.rollback_in_place(
                                name,
                                rollback_src.as_deref(),
                                prev_gen,
                                &prev_probed,
                                had_inst,
                                err,
                            );
                            refused_verdict(name, gen, hooks, has_state, t0, msg)
                        }
                    }
                }
                Ok(Edit::NeedsReload) => self.load_fresh(name, source, Some(prev_gen), t0),
                Err(err) => refused_verdict(name, prev_gen, prev_probed.names(), had_inst, t0, err),
            }
        }

        pub(super) fn stream(&mut self, name: &str, text: &str, finish: bool) -> StreamVerdict {
            let t0 = Instant::now();
            if !self.modules.contains_key(name) {
                if finish {
                    let v = self.load_fresh(name, text, None, t0);
                    return StreamVerdict {
                        ok: v.ok,
                        name: v.name,
                        status: if v.ok {
                            StreamStatus::Finished
                        } else {
                            StreamStatus::Refused
                        },
                        kept_items: 0,
                        gen: v.gen,
                        hooks: v.hooks,
                        elapsed_ms: v.compile_ms,
                        error: v.error,
                    };
                }
                if self.modules.len() >= MAX_LOADED_MODULES {
                    return StreamVerdict {
                        ok: false,
                        name: name.to_owned(),
                        status: StreamStatus::Refused,
                        kept_items: 0,
                        gen: 0,
                        hooks: Vec::new(),
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        error: Some(format!(
                            "maximum loaded live modules ({MAX_LOADED_MODULES}) reached; unload one first"
                        )),
                    };
                }
                let crate_name = self.alloc_crate_name(name);
                let display_path = format!("{name}.rs");
                return match Module::load_stream(&crate_name, &display_path, text, API_DEPS) {
                    Ok(module) => {
                        let probed = match probe_module(module, false, false) {
                            Ok(h) => h,
                            Err(err) => {
                                module.unload();
                                return StreamVerdict {
                                    ok: false,
                                    name: name.to_owned(),
                                    status: StreamStatus::Refused,
                                    kept_items: 0,
                                    gen: 0,
                                    hooks: Vec::new(),
                                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                                    error: Some(err),
                                };
                            }
                        };
                        let (inst, init_fuel, init_alloc) = match probed.init {
                            Some(init_fn) => match run_init(module, init_fn) {
                                Ok((i, fuel, alloc)) => (Some(i), fuel, alloc),
                                Err(err) => {
                                    module.unload();
                                    return StreamVerdict {
                                        ok: false,
                                        name: name.to_owned(),
                                        status: StreamStatus::Refused,
                                        kept_items: 0,
                                        gen: 0,
                                        hooks: Vec::new(),
                                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                                        error: Some(format!("stream init failed: {err}")),
                                    };
                                }
                            },
                            None => (None, 0, 0),
                        };
                        let priority = match probed.priority_fn {
                            Some(pf) => run_priority(module, pf).unwrap_or(0),
                            None => 0,
                        };
                        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        let status = if probed.has_any_hook() {
                            StreamStatus::Applied
                        } else {
                            StreamStatus::Incomplete
                        };
                        let hooks = probed.names();
                        let activation_seq = self.next_activation();
                        // Initial stream prefix is not a committed complete source yet;
                        // `state_abi` is recorded once `finish_stream` commits the full module.
                        let state_abi = None;
                        let handle = Self::register_handle(&self.registry, name, 1, state_abi);
                        let entry = LoadedModule {
                            name: name.to_owned(),
                            module,
                            gen: 1,
                            handle,
                            state_abi,
                            enabled: true,
                            muted_hooks: BTreeSet::new(),
                            priority,
                            activation_seq,
                            source: text.to_owned(),
                            last_complete_source: None,
                            pending_stream: None,
                            probed,
                            inst,
                            faulted: false,
                            last_error: None,
                            last_fuel: init_fuel,
                            last_alloc_bytes: init_alloc,
                            last_compile_ms: elapsed_ms,
                            last_good_hud: None,
                            stats: BTreeMap::new(),
                            recent_calls: VecDeque::from([format!(
                                "stream load gen=1 ({elapsed_ms:.1} ms)"
                            )]),
                        };
                        self.modules.insert(name.to_owned(), entry);
                        StreamVerdict {
                            ok: true,
                            name: name.to_owned(),
                            status,
                            kept_items: 0,
                            gen: 1,
                            hooks,
                            elapsed_ms,
                            error: None,
                        }
                    }
                    Err(err) => StreamVerdict {
                        ok: false,
                        name: name.to_owned(),
                        status: StreamStatus::Refused,
                        kept_items: 0,
                        gen: 0,
                        hooks: Vec::new(),
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        error: Some(err),
                    },
                };
            }

            if finish {
                let (
                    rollback_src,
                    had_complete,
                    prev_gen,
                    prev_probed,
                    had_inst,
                    prev_state_abi,
                    module,
                ) = {
                    let entry = &self.modules[name];
                    let had_complete = entry.last_complete_source.is_some();
                    let rb = entry.last_complete_source.clone().or_else(|| {
                        if entry.probed.has_any_hook() {
                            Some(entry.source.clone())
                        } else {
                            None
                        }
                    });
                    (
                        rb,
                        had_complete,
                        entry.gen,
                        entry.probed.clone(),
                        entry.inst.is_some(),
                        entry.state_abi,
                        entry.module,
                    )
                };
                let next_state_abi = source_state_abi_digest(name, text);
                if had_complete {
                    if let StatePatchDecision::ReloadRequired { reason } =
                        evaluate_state_patch(prev_state_abi, next_state_abi, had_inst)
                    {
                        log::info!("live runtime: '{name}' finish_stream: {reason}");
                        let v = self.load_fresh(name, text, Some(prev_gen), t0);
                        return StreamVerdict {
                            ok: v.ok,
                            name: v.name,
                            status: if v.ok {
                                StreamStatus::Reloaded
                            } else {
                                StreamStatus::Refused
                            },
                            kept_items: 0,
                            gen: v.gen,
                            hooks: v.hooks,
                            elapsed_ms: v.compile_ms,
                            error: v.error,
                        };
                    }
                }
                return match module.finish_stream(text) {
                    Ok(Edit::Patched) => {
                        let probed = match probe_module(module, had_inst, true) {
                            Ok(h) => h,
                            Err(err) => {
                                let (gen, hooks, _, msg) = self.rollback_in_place(
                                    name,
                                    rollback_src.as_deref(),
                                    prev_gen,
                                    &prev_probed,
                                    had_inst,
                                    err,
                                );
                                return StreamVerdict {
                                    ok: false,
                                    name: name.to_owned(),
                                    status: StreamStatus::Refused,
                                    kept_items: 0,
                                    gen,
                                    hooks,
                                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                                    error: Some(msg),
                                };
                            }
                        };
                        let existing_inst = self.modules[name].inst;
                        let inst = match existing_inst {
                            Some(i) if probed.uses_state() => Some(i),
                            Some(_) => None,
                            None => match probed.init {
                                Some(init_fn) => match run_init(module, init_fn) {
                                    Ok((i, _, _)) => Some(i),
                                    Err(err) => {
                                        let (gen, hooks, _, msg) = self.rollback_in_place(
                                            name,
                                            rollback_src.as_deref(),
                                            prev_gen,
                                            &prev_probed,
                                            had_inst,
                                            format!("smoke init failed: {err}"),
                                        );
                                        return StreamVerdict {
                                            ok: false,
                                            name: name.to_owned(),
                                            status: StreamStatus::Refused,
                                            kept_items: 0,
                                            gen,
                                            hooks,
                                            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                                            error: Some(msg),
                                        };
                                    }
                                },
                                None => None,
                            },
                        };
                        let new_priority = match probed.priority_fn {
                            Some(pf) => run_priority(module, pf).ok(),
                            None => None,
                        };
                        match run_smoke(name, module, &probed, inst) {
                            Ok((smoke_hud, fuel, alloc)) => {
                                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                                let entry = self.modules.get_mut(name).expect("module exists");
                                entry.gen = entry.gen.saturating_add(1);
                                entry.state_abi = next_state_abi;
                                Self::sync_handle_generation(&self.registry, entry);
                                entry.source = text.to_owned();
                                entry.last_complete_source = Some(text.to_owned());
                                entry.pending_stream = None;
                                entry.probed = probed;
                                entry.inst = inst;
                                if let Some(p) = new_priority {
                                    entry.priority = p;
                                }
                                entry.faulted = false;
                                entry.last_error = None;
                                entry.last_fuel = fuel;
                                entry.last_alloc_bytes = alloc;
                                entry.last_compile_ms = elapsed_ms;
                                if let Some(hud) = smoke_hud {
                                    entry.last_good_hud = Some(hud);
                                }
                                StreamVerdict {
                                    ok: true,
                                    name: name.to_owned(),
                                    status: StreamStatus::Finished,
                                    kept_items: 0,
                                    gen: entry.gen,
                                    hooks: entry.probed.names(),
                                    elapsed_ms,
                                    error: None,
                                }
                            }
                            Err(err) => {
                                let (gen, hooks, _, msg) = self.rollback_in_place(
                                    name,
                                    rollback_src.as_deref(),
                                    prev_gen,
                                    &prev_probed,
                                    had_inst,
                                    err,
                                );
                                StreamVerdict {
                                    ok: false,
                                    name: name.to_owned(),
                                    status: StreamStatus::Refused,
                                    kept_items: 0,
                                    gen,
                                    hooks,
                                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                                    error: Some(msg),
                                }
                            }
                        }
                    }
                    Ok(Edit::NeedsReload) => {
                        let v = self.load_fresh(name, text, Some(prev_gen), t0);
                        StreamVerdict {
                            ok: v.ok,
                            name: v.name,
                            status: if v.ok {
                                StreamStatus::Reloaded
                            } else {
                                StreamStatus::Refused
                            },
                            kept_items: 0,
                            gen: v.gen,
                            hooks: v.hooks,
                            elapsed_ms: v.compile_ms,
                            error: v.error,
                        }
                    }
                    Err(err) => {
                        let (gen, hooks) = if prev_probed.has_any_hook() {
                            if let Some(entry) = self.modules.get_mut(name) {
                                entry.pending_stream = None;
                            }
                            (prev_gen, prev_probed.names())
                        } else {
                            self.unload(name);
                            (0, Vec::new())
                        };
                        StreamVerdict {
                            ok: false,
                            name: name.to_owned(),
                            status: StreamStatus::Refused,
                            kept_items: 0,
                            gen,
                            hooks,
                            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                            error: Some(err),
                        }
                    }
                };
            }

            // Streaming prefix into an already-loaded module: do not digest partial prefixes
            // (Relax's own `Stream::NeedsReload` handles prefix incompatibility; our state-ABI
            // digest guard runs on complete sources at `replace_existing` and `finish_stream`).
            let module = self.modules[name].module;
            let stream_res = module.stream(text);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let entry = self.modules.get_mut(name).expect("module exists");
            match stream_res {
                Ok(Stream::Applied { kept }) => {
                    let probed = match probe_module(module, entry.inst.is_some(), false) {
                        Ok(h) => h,
                        Err(err) => {
                            entry.pending_stream = None;
                            return StreamVerdict {
                                ok: false,
                                name: name.to_owned(),
                                status: StreamStatus::Refused,
                                kept_items: kept,
                                gen: entry.gen,
                                hooks: entry.probed.names(),
                                elapsed_ms,
                                error: Some(err),
                            };
                        }
                    };
                    if entry.inst.is_none() {
                        if let Some(init_fn) = probed.init {
                            match run_init(module, init_fn) {
                                Ok((i, fuel, alloc)) => {
                                    entry.inst = Some(i);
                                    entry.last_fuel = fuel;
                                    entry.last_alloc_bytes = alloc;
                                }
                                Err(err) => {
                                    let msg = format!("stream init failed: {err}");
                                    entry.pending_stream = None;
                                    entry.faulted = true;
                                    entry.last_error = Some(msg.clone());
                                    return StreamVerdict {
                                        ok: false,
                                        name: name.to_owned(),
                                        status: StreamStatus::Refused,
                                        kept_items: kept,
                                        gen: entry.gen,
                                        hooks: entry.probed.names(),
                                        elapsed_ms,
                                        error: Some(msg),
                                    };
                                }
                            }
                        }
                    }
                    entry.probed = probed;
                    entry.source = text.to_owned();
                    entry.pending_stream = None;
                    entry.gen = entry.gen.saturating_add(1);
                    Self::sync_handle_generation(&self.registry, entry);
                    entry.faulted = false;
                    entry.last_error = None;
                    entry.last_compile_ms = elapsed_ms;
                    StreamVerdict {
                        ok: true,
                        name: name.to_owned(),
                        status: StreamStatus::Applied,
                        kept_items: kept,
                        gen: entry.gen,
                        hooks: entry.probed.names(),
                        elapsed_ms,
                        error: None,
                    }
                }
                Ok(Stream::Incomplete) => StreamVerdict {
                    ok: true,
                    name: name.to_owned(),
                    status: StreamStatus::Incomplete,
                    kept_items: 0,
                    gen: entry.gen,
                    hooks: entry.probed.names(),
                    elapsed_ms,
                    error: None,
                },
                Ok(Stream::Pending) => {
                    entry.pending_stream = Some(text.to_owned());
                    StreamVerdict {
                        ok: true,
                        name: name.to_owned(),
                        status: StreamStatus::Pending,
                        kept_items: 0,
                        gen: entry.gen,
                        hooks: entry.probed.names(),
                        elapsed_ms,
                        error: None,
                    }
                }
                Ok(Stream::NeedsReload) => {
                    entry.pending_stream = None;
                    StreamVerdict {
                        ok: true,
                        name: name.to_owned(),
                        status: StreamStatus::NeedsReload,
                        kept_items: 0,
                        gen: entry.gen,
                        hooks: entry.probed.names(),
                        elapsed_ms,
                        error: None,
                    }
                }
                Err(err) => {
                    entry.pending_stream = None;
                    StreamVerdict {
                        ok: false,
                        name: name.to_owned(),
                        status: StreamStatus::Refused,
                        kept_items: 0,
                        gen: entry.gen,
                        hooks: entry.probed.names(),
                        elapsed_ms,
                        error: Some(err),
                    }
                }
            }
        }

        fn sync_pending_streams(&mut self, pending_faults: &mut Vec<(String, u64, String)>) {
            for entry in self.modules.values_mut() {
                if entry.pending_stream.is_none() {
                    continue;
                }
                let Ok(probed) = probe_module(entry.module, entry.inst.is_some(), false) else {
                    continue;
                };
                let init_arrived = entry.inst.is_none() && probed.init.is_some();
                let sig_changed = probed.signature_key() != entry.probed.signature_key();
                if !init_arrived && !sig_changed {
                    continue;
                }
                if init_arrived {
                    if let Some(init_fn) = probed.init {
                        match run_init(entry.module, init_fn) {
                            Ok((i, fuel, alloc)) => {
                                entry.inst = Some(i);
                                entry.last_fuel = fuel;
                                entry.last_alloc_bytes = alloc;
                            }
                            Err(err) => {
                                entry.pending_stream = None;
                                latch_fault(
                                    entry,
                                    format!("stream init failed: {err}"),
                                    pending_faults,
                                );
                                continue;
                            }
                        }
                    }
                }
                entry.probed = probed;
                if let Some(pending) = entry.pending_stream.take() {
                    entry.source = pending;
                }
                entry.gen = entry.gen.saturating_add(1);
                Self::sync_handle_generation(&self.registry, entry);
                entry.faulted = false;
                entry.last_error = None;
            }
        }

        pub(super) fn unload(&mut self, name: &str) -> bool {
            if let Some(entry) = self.modules.remove(name) {
                self.registry.retire(entry.handle);
                entry.module.unload();
                true
            } else {
                false
            }
        }

        pub(super) fn set_enabled(
            &mut self,
            name: &str,
            enabled: bool,
        ) -> Result<LiveModuleInfo, String> {
            let next_seq = if enabled {
                Some(self.next_activation())
            } else {
                None
            };
            let Some(entry) = self.modules.get_mut(name) else {
                return Err(format!("live program '{name}' is not loaded"));
            };
            let changed = entry.enabled != enabled;
            entry.enabled = enabled;
            if let Some(seq) = next_seq.filter(|_| changed) {
                entry.activation_seq = seq;
            }
            if changed {
                entry.push_trace(if enabled {
                    "enabled (Inst preserved)".to_owned()
                } else {
                    "disabled (Inst preserved)".to_owned()
                });
            }
            let (wo, ao) = self.owners();
            Ok(self.modules[name].info(wo.as_deref(), ao.as_deref()))
        }

        pub(super) fn set_hook_muted(
            &mut self,
            name: &str,
            hook: HookKind,
            muted: bool,
        ) -> Result<LiveModuleInfo, String> {
            let next_seq = if !muted {
                Some(self.next_activation())
            } else {
                None
            };
            let Some(entry) = self.modules.get_mut(name) else {
                return Err(format!("live program '{name}' is not loaded"));
            };
            let changed = if muted {
                entry.muted_hooks.insert(hook)
            } else {
                entry.muted_hooks.remove(&hook)
            };
            if let Some(seq) = next_seq.filter(|_| changed) {
                entry.activation_seq = seq;
            }
            if changed {
                entry.push_trace(format!(
                    "hook '{}' {}",
                    hook.as_str(),
                    if muted { "muted" } else { "unmuted" }
                ));
            }
            let (wo, ao) = self.owners();
            Ok(self.modules[name].info(wo.as_deref(), ao.as_deref()))
        }

        pub(super) fn set_priority(
            &mut self,
            name: &str,
            priority: i32,
        ) -> Result<LiveModuleInfo, String> {
            let Some(entry) = self.modules.get_mut(name) else {
                return Err(format!("live program '{name}' is not loaded"));
            };
            entry.priority = priority;
            let (wo, ao) = self.owners();
            Ok(self.modules[name].info(wo.as_deref(), ao.as_deref()))
        }

        pub(super) fn source_of(&self, name: &str) -> Option<&str> {
            self.modules.get(name).map(|m| m.source.as_str())
        }

        pub(super) fn info_of(&self, name: &str) -> Option<LiveModuleInfo> {
            let (wo, ao) = self.owners();
            self.modules
                .get(name)
                .map(|m| m.info(wo.as_deref(), ao.as_deref()))
        }

        pub(super) fn list(&self) -> Vec<LiveModuleInfo> {
            let (wo, ao) = self.owners();
            self.modules
                .values()
                .map(|m| m.info(wo.as_deref(), ao.as_deref()))
                .collect()
        }

        pub(super) fn program_summaries(&self) -> Vec<ProgramSummary> {
            let (wo, ao) = self.owners();
            self.modules
                .values()
                .map(|m| m.summary(wo.as_deref(), ao.as_deref()))
                .collect()
        }

        pub(super) fn state_override_of(&self, name: &str) -> Option<ProgramStateOverride> {
            self.modules.get(name).map(LoadedModule::state_override)
        }

        pub(super) fn apply_state_override(
            &mut self,
            name: &str,
            state: &ProgramStateOverride,
        ) -> bool {
            let Some(entry) = self.modules.get_mut(name) else {
                return false;
            };
            entry.enabled = state.enabled;
            entry.muted_hooks.clear();
            for h in &state.muted_hooks {
                if let Some(kind) = HookKind::parse(h) {
                    entry.muted_hooks.insert(kind);
                }
            }
            if state.priority != 0 {
                entry.priority = state.priority;
            }
            true
        }

        pub(super) fn guest_code_revision(&self) -> u64 {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.modules.len().hash(&mut h);
            for (k, e) in &self.modules {
                k.hash(&mut h);
                e.gen.hash(&mut h);
                e.enabled.hash(&mut h);
                e.muted_mask().hash(&mut h);
                e.priority.hash(&mut h);
                e.source.len().hash(&mut h);
                e.faulted.hash(&mut h);
                e.total_calls().hash(&mut h);
                e.recent_calls.len().hash(&mut h);
            }
            h.finish()
        }

        pub(super) fn guest_code_snapshots(&self) -> Vec<LiveGuestCodeSnapshot> {
            let (wo, ao) = self.owners();
            self.modules
                .values()
                .map(|m| m.code_snapshot(wo.as_deref(), ao.as_deref()))
                .collect()
        }

        pub(super) fn run_ticks(
            &mut self,
            snapshot: Arc<HostSnapshot>,
            pending_faults: &mut Vec<(String, u64, String)>,
        ) -> (Vec<(String, Vec<LiveEffect>)>, bool) {
            self.sync_pending_streams(pending_faults);
            let mut effects = Vec::new();
            let mut any_wants_tick = false;
            for entry in self.modules.values_mut() {
                if !entry.is_hook_active(HookKind::Tick) {
                    continue;
                }
                if !Self::validate_handle(&self.registry, entry) {
                    latch_fault(
                        entry,
                        "on_tick refused: stale or desynced generational handle".to_owned(),
                        pending_faults,
                    );
                    continue;
                }
                let Some(&hook_fn) = entry.probed.hooks.get(&HookKind::Tick) else {
                    continue;
                };
                let mut ctx = LiveCtx::new(HookKind::Tick, &entry.name, Arc::clone(&snapshot));
                match call_hook(entry.module, HookKind::Tick, hook_fn, entry.inst, &mut ctx) {
                    Ok((fuel, alloc)) => {
                        entry.record_call(HookKind::Tick, fuel, alloc);
                        any_wants_tick |= ctx.wants_tick;
                        if !ctx.effects.is_empty() {
                            effects.push((entry.name.clone(), ctx.effects));
                        }
                    }
                    Err((msg, fuel, alloc)) => {
                        entry.last_fuel = fuel;
                        entry.last_alloc_bytes = alloc;
                        latch_fault(entry, format!("on_tick failed: {msg}"), pending_faults);
                    }
                }
            }
            (effects, any_wants_tick)
        }

        #[expect(
            clippy::too_many_arguments,
            reason = "internal dispatch helper carries structured event envelope fields"
        )]
        pub(super) fn dispatch_event(
            &mut self,
            name: &str,
            kind: u32,
            sender: &str,
            topic: &str,
            payload: &str,
            snapshot: Arc<HostSnapshot>,
            pending_faults: &mut Vec<(String, u64, String)>,
        ) -> Result<(Vec<LiveEffect>, Option<String>), String> {
            self.sync_pending_streams(pending_faults);
            let Some(entry) = self.modules.get_mut(name) else {
                return Err(format!("live program '{name}' is not loaded"));
            };
            if !entry.enabled {
                return Err(format!("live program '{name}' is disabled"));
            }
            if entry.faulted {
                return Err(format!(
                    "live program '{name}' is faulted: {}",
                    entry.last_error.as_deref().unwrap_or("unknown error")
                ));
            }
            if entry.muted_hooks.contains(&HookKind::Event) {
                return Err(format!("live program '{name}' hook 'on_event' is muted"));
            }
            if !Self::validate_handle(&self.registry, entry) {
                let msg = "on_event refused: stale or desynced generational handle".to_owned();
                latch_fault(entry, msg.clone(), pending_faults);
                return Err(msg);
            }
            let Some(&ev_fn) = entry.probed.hooks.get(&HookKind::Event) else {
                return Err(format!("live program '{name}' exports no `on_event` hook"));
            };
            let mut ctx = LiveCtx::for_event(name, kind, sender, topic, payload, snapshot);
            match call_hook(entry.module, HookKind::Event, ev_fn, entry.inst, &mut ctx) {
                Ok((fuel, alloc)) => {
                    entry.record_call(HookKind::Event, fuel, alloc);
                    let kind_tag = match kind {
                        EVENT_HIT => "HIT",
                        EVENT_IPC => "IPC",
                        EVENT_COMMAND => "CMD",
                        _ => "EVT",
                    };
                    let short_pay: String = payload.chars().take(28).collect();
                    entry.push_trace(format!(
                        "on_event({kind_tag}, {topic}:{short_pay:?}) -> {} fx, {fuel} fuel",
                        ctx.effects.len()
                    ));
                    Ok((ctx.effects, ctx.reply))
                }
                Err((msg, fuel, alloc)) => {
                    entry.last_fuel = fuel;
                    entry.last_alloc_bytes = alloc;
                    let full = format!("on_event failed: {msg}");
                    latch_fault(entry, full.clone(), pending_faults);
                    Err(full)
                }
            }
        }

        pub(super) fn dispatch_command(
            &mut self,
            name: &str,
            payload: &str,
            snapshot: Arc<HostSnapshot>,
            pending_faults: &mut Vec<(String, u64, String)>,
        ) -> Result<(Vec<LiveEffect>, Option<String>), String> {
            self.sync_pending_streams(pending_faults);
            let has_command = match self.modules.get(name) {
                Some(entry) => entry.probed.hooks.contains_key(&HookKind::Command),
                None => return Err(format!("live program '{name}' is not loaded")),
            };
            if !has_command {
                return self.dispatch_event(
                    name,
                    EVENT_COMMAND,
                    "stagectl",
                    "command",
                    payload,
                    snapshot,
                    pending_faults,
                );
            }
            let entry = self.modules.get_mut(name).expect("checked above");
            if !entry.enabled {
                return Err(format!("live program '{name}' is disabled"));
            }
            if entry.faulted {
                return Err(format!(
                    "live program '{name}' is faulted: {}",
                    entry.last_error.as_deref().unwrap_or("unknown error")
                ));
            }
            if entry.muted_hooks.contains(&HookKind::Command) {
                return Err(format!("live program '{name}' hook 'on_command' is muted"));
            }
            if !Self::validate_handle(&self.registry, entry) {
                let msg = "on_command refused: stale or desynced generational handle".to_owned();
                latch_fault(entry, msg.clone(), pending_faults);
                return Err(msg);
            }
            let cmd_fn = entry.probed.hooks[&HookKind::Command];
            let mut ctx = LiveCtx::for_command(name, "stagectl", payload, snapshot);
            match call_hook(
                entry.module,
                HookKind::Command,
                cmd_fn,
                entry.inst,
                &mut ctx,
            ) {
                Ok((fuel, alloc)) => {
                    entry.record_call(HookKind::Command, fuel, alloc);
                    let short_pay: String = payload.chars().take(28).collect();
                    entry.push_trace(format!(
                        "on_command({short_pay:?}) -> {} fx, {fuel} fuel",
                        ctx.effects.len()
                    ));
                    Ok((ctx.effects, ctx.reply))
                }
                Err((msg, fuel, alloc)) => {
                    entry.last_fuel = fuel;
                    entry.last_alloc_bytes = alloc;
                    let full = format!("on_command failed: {msg}");
                    latch_fault(entry, full.clone(), pending_faults);
                    Err(full)
                }
            }
        }

        pub(super) fn eval_snippet(
            &mut self,
            source: &str,
            snapshot: Arc<HostSnapshot>,
        ) -> (EvalVerdict, Vec<LiveEffect>) {
            let wrapped = match wrap_eval_snippet(source) {
                Ok(w) => w,
                Err(err) => {
                    return (
                        EvalVerdict {
                            ok: false,
                            reply: None,
                            effects_count: 0,
                            fuel: 0,
                            alloc_bytes: 0,
                            compile_ms: 0.0,
                            run_ms: 0.0,
                            error: Some(err),
                        },
                        Vec::new(),
                    );
                }
            };
            let crate_name = self.alloc_crate_name("eval");
            let t_compile = Instant::now();
            let module = match Module::load_source(&crate_name, "<eval>.rs", &wrapped, API_DEPS) {
                Ok(m) => m,
                Err(err) => {
                    return (
                        EvalVerdict {
                            ok: false,
                            reply: None,
                            effects_count: 0,
                            fuel: 0,
                            alloc_bytes: 0,
                            compile_ms: t_compile.elapsed().as_secs_f64() * 1000.0,
                            run_ms: 0.0,
                            error: Some(err),
                        },
                        Vec::new(),
                    );
                }
            };
            let _unload = UnloadGuard(module);
            let eval_fn = match module.get::<fn(Host<LiveCtx>)>("eval") {
                Ok(f) => f,
                Err(err) => {
                    return (
                        EvalVerdict {
                            ok: false,
                            reply: None,
                            effects_count: 0,
                            fuel: 0,
                            alloc_bytes: 0,
                            compile_ms: t_compile.elapsed().as_secs_f64() * 1000.0,
                            run_ms: 0.0,
                            error: Some(err),
                        },
                        Vec::new(),
                    );
                }
            };
            let compile_ms = t_compile.elapsed().as_secs_f64() * 1000.0;
            let t_run = Instant::now();
            let mut ctx = LiveCtx::for_command("<eval>", "stagectl", "", snapshot);
            let mut budget = Budget::new(DEFAULT_FRAME_FUEL, DEFAULT_ALLOC_CAP_BYTES);
            let res = guard(DEFAULT_DEADLINE_MS, || {
                module.call_with(&mut budget, || module.with_host(&mut ctx, |h| eval_fn(h)))
            });
            let run_ms = t_run.elapsed().as_secs_f64() * 1000.0;
            let fuel = budget.consumed_fuel();
            let alloc_bytes = budget.consumed_alloc_growth();
            match res {
                Ok(Ok(Ok(()))) => {
                    let effects_count = ctx.effects.len();
                    (
                        EvalVerdict {
                            ok: true,
                            reply: ctx.reply,
                            effects_count,
                            fuel,
                            alloc_bytes,
                            compile_ms,
                            run_ms,
                            error: None,
                        },
                        ctx.effects,
                    )
                }
                Ok(Ok(Err(e))) => (
                    EvalVerdict {
                        ok: false,
                        reply: None,
                        effects_count: 0,
                        fuel,
                        alloc_bytes,
                        compile_ms,
                        run_ms,
                        error: Some(e),
                    },
                    Vec::new(),
                ),
                Ok(Err(be)) => (
                    EvalVerdict {
                        ok: false,
                        reply: None,
                        effects_count: 0,
                        fuel,
                        alloc_bytes,
                        compile_ms,
                        run_ms,
                        error: Some(format_budget_error(be)),
                    },
                    Vec::new(),
                ),
                Err(msg) => (
                    EvalVerdict {
                        ok: false,
                        reply: None,
                        effects_count: 0,
                        fuel,
                        alloc_bytes,
                        compile_ms,
                        run_ms,
                        error: Some(msg),
                    },
                    Vec::new(),
                ),
            }
        }

        pub(super) fn run_arrange(
            &mut self,
            snapshot: Arc<HostSnapshot>,
            pending_faults: &mut Vec<(String, u64, String)>,
        ) -> ArrangePassOutput {
            self.sync_pending_streams(pending_faults);
            let Some(owner) = self.owner_of(HookKind::Arrange) else {
                return ArrangePassOutput::default();
            };
            let Some(entry) = self.modules.get_mut(&owner) else {
                return ArrangePassOutput::default();
            };
            if !Self::validate_handle(&self.registry, entry) {
                latch_fault(
                    entry,
                    "arrange refused: stale or desynced generational handle".to_owned(),
                    pending_faults,
                );
                return ArrangePassOutput::default();
            }
            let Some(&arrange_fn) = entry.probed.hooks.get(&HookKind::Arrange) else {
                return ArrangePassOutput::default();
            };
            let mut ctx = LiveCtx::new(HookKind::Arrange, &owner, snapshot);
            match call_hook(
                entry.module,
                HookKind::Arrange,
                arrange_fn,
                entry.inst,
                &mut ctx,
            ) {
                Ok((fuel, alloc)) => {
                    entry.record_call(HookKind::Arrange, fuel, alloc);
                    let mut deferred_effects = Vec::new();
                    if !ctx.effects.is_empty() {
                        deferred_effects.push((owner.clone(), ctx.effects));
                    }
                    ArrangePassOutput {
                        owner: Some(owner),
                        overrides: ctx.pose_overrides,
                        wants_tick: ctx.wants_tick,
                        deferred_effects,
                    }
                }
                Err((msg, fuel, alloc)) => {
                    entry.last_fuel = fuel;
                    entry.last_alloc_bytes = alloc;
                    latch_fault(entry, format!("arrange failed: {msg}"), pending_faults);
                    ArrangePassOutput::default()
                }
            }
        }

        pub(super) fn run_world(
            &mut self,
            snapshot: Arc<HostSnapshot>,
            pending_faults: &mut Vec<(String, u64, String)>,
        ) -> WorldPassOutput {
            self.sync_pending_streams(pending_faults);
            let Some(owner) = self.owner_of(HookKind::World) else {
                return WorldPassOutput::default();
            };
            let Some(entry) = self.modules.get_mut(&owner) else {
                return WorldPassOutput::default();
            };
            if !Self::validate_handle(&self.registry, entry) {
                latch_fault(
                    entry,
                    "world refused: stale or desynced generational handle".to_owned(),
                    pending_faults,
                );
                return WorldPassOutput::default();
            }
            let Some(&world_fn) = entry.probed.hooks.get(&HookKind::World) else {
                return WorldPassOutput::default();
            };
            let mut ctx = LiveCtx::new(HookKind::World, &owner, snapshot);
            match call_hook(
                entry.module,
                HookKind::World,
                world_fn,
                entry.inst,
                &mut ctx,
            ) {
                Ok((fuel, alloc)) => {
                    entry.record_call(HookKind::World, fuel, alloc);
                    let mut deferred_effects = Vec::new();
                    if !ctx.effects.is_empty() {
                        deferred_effects.push((owner.clone(), ctx.effects));
                    }
                    WorldPassOutput {
                        owner: Some(owner),
                        output: ctx.world.active.then_some(ctx.world),
                        wants_tick: ctx.wants_tick,
                        deferred_effects,
                    }
                }
                Err((msg, fuel, alloc)) => {
                    entry.last_fuel = fuel;
                    entry.last_alloc_bytes = alloc;
                    latch_fault(entry, format!("world failed: {msg}"), pending_faults);
                    WorldPassOutput::default()
                }
            }
        }

        pub(super) fn run_huds(
            &mut self,
            snapshot: Arc<HostSnapshot>,
            pending_faults: &mut Vec<(String, u64, String)>,
        ) -> HudPassOutput {
            self.sync_pending_streams(pending_faults);
            let mut out = HudPassOutput::default();
            for entry in self.modules.values_mut() {
                if !entry.enabled || entry.muted_hooks.contains(&HookKind::Hud) {
                    continue;
                }
                let Some(&hud_fn) = entry.probed.hooks.get(&HookKind::Hud) else {
                    continue;
                };
                if entry.faulted {
                    if let Some(last) = entry.last_good_hud.as_ref() {
                        out.cards.push(RenderedLiveHud {
                            name: entry.name.clone(),
                            origin: last.origin,
                            draw_list: last.draw_list.clone(),
                            faulted: true,
                            last_error: entry.last_error.clone(),
                        });
                    }
                    continue;
                }
                if !Self::validate_handle(&self.registry, entry) {
                    latch_fault(
                        entry,
                        "hud refused: stale or desynced generational handle".to_owned(),
                        pending_faults,
                    );
                    continue;
                }
                let mut ctx = LiveCtx::new(HookKind::Hud, &entry.name, Arc::clone(&snapshot));
                match call_hook(entry.module, HookKind::Hud, hud_fn, entry.inst, &mut ctx) {
                    Ok((fuel, alloc)) => {
                        entry.record_call(HookKind::Hud, fuel, alloc);
                        match validate_draw_list(&ctx.hud.draw_list) {
                            Ok(()) => {
                                out.wants_tick |= ctx.wants_tick;
                                if !ctx.effects.is_empty() {
                                    out.deferred_effects.push((entry.name.clone(), ctx.effects));
                                }
                                entry.last_good_hud = Some(LastGoodHud {
                                    origin: ctx.hud.origin,
                                    draw_list: ctx.hud.draw_list.clone(),
                                });
                                out.cards.push(RenderedLiveHud {
                                    name: entry.name.clone(),
                                    origin: ctx.hud.origin,
                                    draw_list: ctx.hud.draw_list,
                                    faulted: false,
                                    last_error: None,
                                });
                            }
                            Err(err) => {
                                let msg = format!("hud draw list rejected: {err}");
                                latch_fault(entry, msg, pending_faults);
                                if let Some(last) = entry.last_good_hud.as_ref() {
                                    out.cards.push(RenderedLiveHud {
                                        name: entry.name.clone(),
                                        origin: last.origin,
                                        draw_list: last.draw_list.clone(),
                                        faulted: true,
                                        last_error: entry.last_error.clone(),
                                    });
                                }
                            }
                        }
                    }
                    Err((msg, fuel, alloc)) => {
                        entry.last_fuel = fuel;
                        entry.last_alloc_bytes = alloc;
                        latch_fault(entry, format!("hud failed: {msg}"), pending_faults);
                        if let Some(last) = entry.last_good_hud.as_ref() {
                            out.cards.push(RenderedLiveHud {
                                name: entry.name.clone(),
                                origin: last.origin,
                                draw_list: last.draw_list.clone(),
                                faulted: true,
                                last_error: entry.last_error.clone(),
                            });
                        }
                    }
                }
            }
            out
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            let entries = std::mem::take(&mut self.modules);
            for (_, entry) in entries {
                entry.module.unload();
            }
        }
    }

    fn latch_fault(
        entry: &mut LoadedModule,
        msg: String,
        pending_faults: &mut Vec<(String, u64, String)>,
    ) {
        log::warn!(
            "glyph-host live: program '{}' gen {} faulted: {msg}",
            entry.name,
            entry.gen
        );
        entry.faulted = true;
        entry.last_error = Some(msg.clone());
        pending_faults.push((entry.name.clone(), entry.gen, msg));
    }

    fn refused_verdict(
        name: &str,
        gen: u64,
        hooks: Vec<String>,
        has_state: bool,
        t0: Instant,
        error: String,
    ) -> LoadVerdict {
        LoadVerdict {
            ok: false,
            name: name.to_owned(),
            action: LoadAction::Refused,
            gen,
            hooks,
            has_state,
            compile_ms: t0.elapsed().as_secs_f64() * 1000.0,
            error: Some(error),
        }
    }

    fn is_missing_export(err: &str) -> bool {
        err.contains("has no export")
    }

    fn probe_hook_fn(
        module: Module,
        export_name: &str,
        allow_stateful: bool,
    ) -> Result<Option<HookFn>, String> {
        if allow_stateful {
            match module.get::<fn(Inst, Host<LiveCtx>)>(export_name) {
                Ok(f) => return Ok(Some(HookFn::Stateful(f))),
                Err(e) if is_missing_export(&e) => return Ok(None),
                Err(stateful_err) => match module.get::<fn(Host<LiveCtx>)>(export_name) {
                    Ok(f) => return Ok(Some(HookFn::Stateless(f))),
                    Err(e) if is_missing_export(&e) => return Ok(None),
                    Err(_) => return Err(stateful_err),
                },
            }
        }
        match module.get::<fn(Host<LiveCtx>)>(export_name) {
            Ok(f) => Ok(Some(HookFn::Stateless(f))),
            Err(e) if is_missing_export(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn probe_module(
        module: Module,
        prefer_stateful: bool,
        require_any_hook: bool,
    ) -> Result<ProbedModule, String> {
        let init = match module.get::<fn() -> Inst>("init") {
            Ok(f) => Some(f),
            Err(e) if is_missing_export(&e) => None,
            Err(e) => return Err(e),
        };
        let priority_fn = match module.get::<fn() -> i32>("priority") {
            Ok(f) => Some(f),
            Err(e) if is_missing_export(&e) => None,
            Err(e) => return Err(e),
        };
        let allow_stateful = prefer_stateful || init.is_some();

        let mut hooks = BTreeMap::new();
        for spec in HOOK_SPECS {
            if let Some(f) = probe_hook_fn(module, spec.export_name, allow_stateful)? {
                hooks.insert(spec.kind, f);
            }
        }

        let probed = ProbedModule {
            init,
            priority_fn,
            hooks,
        };
        if require_any_hook && !probed.has_any_hook() {
            return Err(
                "live program exports none of the supported hooks (`on_event`, `on_tick`, `on_command`, `arrange`, `world`, `hud`)"
                    .to_owned(),
            );
        }
        Ok(probed)
    }

    fn compile_and_smoke(
        crate_name: &str,
        display_path: &str,
        source: &str,
        gen: u64,
        activation_seq: u64,
    ) -> Result<LoadedModule, String> {
        let module = Module::load_source(crate_name, display_path, source, API_DEPS)?;
        let probed = match probe_module(module, false, true) {
            Ok(h) => h,
            Err(e) => {
                module.unload();
                return Err(e);
            }
        };
        let inst = match probed.init {
            Some(init_fn) => match run_init(module, init_fn) {
                Ok((i, _, _)) => Some(i),
                Err(e) => {
                    module.unload();
                    return Err(format!("smoke init failed: {e}"));
                }
            },
            None => None,
        };
        let priority = match probed.priority_fn {
            Some(pf) => match run_priority(module, pf) {
                Ok(p) => p,
                Err(e) => {
                    module.unload();
                    return Err(format!("smoke priority failed: {e}"));
                }
            },
            None => 0,
        };
        let name = display_path
            .strip_suffix(".rs")
            .unwrap_or(display_path)
            .to_owned();
        let state_abi = source_state_abi_digest(&name, source);
        match run_smoke(&name, module, &probed, inst) {
            Ok((last_good_hud, fuel, alloc)) => Ok(LoadedModule {
                name,
                module,
                gen,
                handle: HotHandle::NULL,
                state_abi,
                enabled: true,
                muted_hooks: BTreeSet::new(),
                priority,
                activation_seq,
                source: source.to_owned(),
                last_complete_source: Some(source.to_owned()),
                pending_stream: None,
                probed,
                inst,
                faulted: false,
                last_error: None,
                last_fuel: fuel,
                last_alloc_bytes: alloc,
                last_compile_ms: 0.0,
                last_good_hud,
                stats: BTreeMap::new(),
                recent_calls: VecDeque::from([format!(
                    "loaded gen={gen} (smoke {fuel} fuel, {alloc} B)"
                )]),
            }),
            Err(e) => {
                module.unload();
                Err(e)
            }
        }
    }

    fn smoke_snapshot() -> Arc<HostSnapshot> {
        Arc::new(HostSnapshot {
            viewport: [1280.0, 800.0],
            time_s: 0.0,
            dt_s: 0.0,
            fps: 60.0,
            frame_ms: 16.0,
            perspective: false,
            dock_collapsed: false,
            focused_window: 1,
            windows: vec![
                WindowPoseInfo {
                    window_id: 1,
                    translation: [0.0, 0.0, 0.0],
                    size: [640.0, 480.0],
                    depth: 8.0,
                    focused: true,
                    urgent: false,
                    title: Text64::from_str_trunc("smoke-1"),
                    app_id: Text64::from_str_trunc("terminal"),
                },
                WindowPoseInfo {
                    window_id: 2,
                    translation: [656.0, 0.0, 0.0],
                    size: [640.0, 480.0],
                    depth: 8.0,
                    focused: false,
                    urgent: false,
                    title: Text64::from_str_trunc("smoke-2"),
                    app_id: Text64::from_str_trunc("terminal"),
                },
            ],
            local_terminal_group: Text64::from_str_trunc("smoke"),
            ..HostSnapshot::default()
        })
    }

    fn run_smoke(
        name: &str,
        module: Module,
        probed: &ProbedModule,
        inst: Option<Inst>,
    ) -> Result<(Option<LastGoodHud>, u64, u64), String> {
        let mut total_fuel = 0u64;
        let mut max_alloc = 0u64;
        let mut hud_out = None;
        let snap = smoke_snapshot();

        for spec in HOOK_SPECS {
            if !spec.smoke_test {
                continue;
            }
            let Some(&hook_fn) = probed.hooks.get(&spec.kind) else {
                continue;
            };
            let mut ctx = LiveCtx::new(spec.kind, name, Arc::clone(&snap));
            let (fuel, alloc) = call_hook(module, spec.kind, hook_fn, inst, &mut ctx)
                .map_err(|(msg, _, _)| format!("smoke {} failed: {msg}", spec.export_name))?;
            if spec.kind == HookKind::Hud {
                validate_draw_list(&ctx.hud.draw_list)
                    .map_err(|e| format!("smoke hud draw list rejected: {e}"))?;
                hud_out = Some(LastGoodHud {
                    origin: ctx.hud.origin,
                    draw_list: ctx.hud.draw_list,
                });
            }
            total_fuel = total_fuel.saturating_add(fuel);
            max_alloc = max_alloc.max(alloc);
        }

        Ok((hud_out, total_fuel, max_alloc))
    }

    fn format_budget_error(err: BudgetError) -> String {
        match err {
            BudgetError::Fuel { consumed } => {
                format!("fuel limit exhausted ({consumed} RIR instructions)")
            }
            BudgetError::Alloc { consumed, limit } => {
                format!("allocation limit exceeded ({consumed} / {limit} bytes)")
            }
            BudgetError::Fault(msg) => msg,
        }
    }

    fn run_init(module: Module, init_fn: fn() -> Inst) -> Result<(Inst, u64, u64), String> {
        let mut budget = Budget::new(DEFAULT_INIT_FUEL, DEFAULT_ALLOC_CAP_BYTES);
        let res = guard(DEFAULT_DEADLINE_MS, || {
            module.call_with(&mut budget, init_fn)
        });
        let fuel = budget.consumed_fuel();
        let alloc = budget.consumed_alloc_growth();
        match res {
            Ok(Ok(inst)) => Ok((inst, fuel, alloc)),
            Ok(Err(be)) => Err(format_budget_error(be)),
            Err(msg) => Err(msg),
        }
    }

    fn run_priority(module: Module, priority_fn: fn() -> i32) -> Result<i32, String> {
        let mut budget = Budget::new(DEFAULT_FRAME_FUEL, DEFAULT_ALLOC_CAP_BYTES);
        let res = guard(DEFAULT_DEADLINE_MS, || {
            module.call_with(&mut budget, priority_fn)
        });
        match res {
            Ok(Ok(p)) => Ok(p),
            Ok(Err(be)) => Err(format_budget_error(be)),
            Err(msg) => Err(msg),
        }
    }

    fn call_hook(
        module: Module,
        kind: HookKind,
        hook_fn: HookFn,
        inst: Option<Inst>,
        ctx: &mut LiveCtx,
    ) -> Result<(u64, u64), (String, u64, u64)> {
        if matches!(hook_fn, HookFn::Stateful(_)) && inst.is_none() {
            return Err((
                format!(
                    "stateful `{}` hook requires initialized state from `init()`",
                    kind.export_name()
                ),
                0,
                0,
            ));
        }
        let spec = hook_spec(kind);
        let mut budget = Budget::new(spec.fuel_budget, DEFAULT_ALLOC_CAP_BYTES);
        let res = guard(DEFAULT_DEADLINE_MS, || {
            module.call_with(&mut budget, || {
                module.with_host(ctx, |h| match hook_fn {
                    HookFn::Stateless(f) => f(h),
                    HookFn::Stateful(f) => {
                        if let Some(st) = inst {
                            f(st, h);
                        }
                    }
                })
            })
        });
        let fuel = budget.consumed_fuel();
        let alloc = budget.consumed_alloc_growth();
        match res {
            Ok(Ok(Ok(()))) => Ok((fuel, alloc)),
            Ok(Ok(Err(e))) => Err((e, fuel, alloc)),
            Ok(Err(be)) => Err((format_budget_error(be), fuel, alloc)),
            Err(msg) => Err((msg, fuel, alloc)),
        }
    }
}

/// Serialize `#[cfg(relax)]` unit tests across the crate so concurrent JIT compilations never
/// contend on Relax's shared compiler lock and trip the 50 ms per-call watchdog deadline.
#[cfg(all(test, relax))]
pub(crate) fn lock_relax_test() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_specs_table_covers_every_hook_kind_uniquely() {
        assert_eq!(HOOK_SPECS.len(), HookKind::ALL.len());
        let mut names = std::collections::BTreeSet::new();
        for kind in HookKind::ALL {
            let spec = hook_spec(kind);
            assert_eq!(spec.kind, kind);
            assert_eq!(spec.export_name, kind.export_name());
            assert!(names.insert(spec.export_name));
            assert!(spec.fuel_budget >= DEFAULT_FRAME_FUEL);
        }
        assert_eq!(hook_spec(HookKind::World).fuel_budget, DEFAULT_WORLD_FUEL);
    }

    #[test]
    fn exclusive_owner_resolution_respects_priority_recency_and_suspension() {
        let a = ExclusiveCandidate {
            name: "alpha",
            enabled: true,
            faulted: false,
            has_hook: true,
            muted: false,
            priority: 0,
            activation_seq: 1,
        };
        let b = ExclusiveCandidate {
            name: "beta",
            enabled: true,
            faulted: false,
            has_hook: true,
            muted: false,
            priority: 0,
            activation_seq: 2,
        };
        let c = ExclusiveCandidate {
            name: "gamma",
            enabled: true,
            faulted: false,
            has_hook: true,
            muted: false,
            priority: 10,
            activation_seq: 0,
        };

        // Higher priority beats newer activation_seq.
        assert_eq!(resolve_exclusive_owner([a, b, c]), Some("gamma"));
        // Equal priority: most-recently-enabled/loaded wins.
        assert_eq!(resolve_exclusive_owner([a, b]), Some("beta"));

        // Disabling, muting, or faulting beta promotes alpha immediately.
        let mut b_disabled = b;
        b_disabled.enabled = false;
        assert_eq!(resolve_exclusive_owner([a, b_disabled]), Some("alpha"));

        let mut b_muted = b;
        b_muted.muted = true;
        assert_eq!(resolve_exclusive_owner([a, b_muted]), Some("alpha"));

        let mut b_faulted = b;
        b_faulted.faulted = true;
        assert_eq!(resolve_exclusive_owner([a, b_faulted]), Some("alpha"));

        // All disabled/muted -> None (triggers automatic teardown).
        let mut a_disabled = a;
        a_disabled.enabled = false;
        assert_eq!(resolve_exclusive_owner([a_disabled, b_disabled]), None);
    }

    #[test]
    fn wrap_eval_snippet_wraps_bodies_preserves_full_eval_and_rejects_empty() {
        assert!(wrap_eval_snippet("   \n\t ").is_err());
        let big = "a".repeat(MAX_LIVE_SOURCE_BYTES + 1);
        assert!(wrap_eval_snippet(&big).is_err());

        let wrapped = wrap_eval_snippet("live::reply(h, \"ok\");").expect("wrap");
        assert!(wrapped.contains("pub fn eval(h: Host<LiveCtx>)"));
        assert!(wrapped.contains("live::reply(h, \"ok\");"));

        let explicit = "use glyph_live_api::{Host, LiveCtx};\npub fn eval(_h: Host<LiveCtx>) {}";
        assert_eq!(wrap_eval_snippet(explicit).expect("passthrough"), explicit);
    }

    #[cfg(not(relax))]
    #[test]
    fn non_relax_runtime_fails_fast_and_tracks_boot_errors() {
        assert!(!LiveRuntime::is_available());
        let mut rt = LiveRuntime::new();
        assert!(rt.is_empty());
        assert_eq!(rt.warm_up(), 0.0);
        assert!(!rt.has_active_hook(HookKind::World));
        assert_eq!(rt.owner_of(HookKind::World), None);
        assert_eq!(rt.owner_of(HookKind::Arrange), None);
        assert!(rt.program_summaries().is_empty());

        let v = rt.load_or_replace("badge", "pub fn hud() {}");
        assert!(!v.ok);
        assert_eq!(v.action, LoadAction::Refused);
        assert_eq!(v.error.as_deref(), Some(NOT_LIVE_ERROR));

        let sv = rt.stream("badge", "pub fn hud() {}", true);
        assert!(!sv.ok);
        assert_eq!(sv.status, StreamStatus::Refused);
        assert_eq!(sv.error.as_deref(), Some(NOT_LIVE_ERROR));

        assert_eq!(
            rt.set_enabled("badge", false),
            Err(NOT_LIVE_ERROR.to_owned())
        );
        assert_eq!(
            rt.set_hook_muted("badge", HookKind::Hud, true),
            Err(NOT_LIVE_ERROR.to_owned())
        );

        let snap = Arc::new(HostSnapshot::default());
        let (ev, effs) = rt.eval_snippet("live::reply(h, \"hi\");", Arc::clone(&snap));
        assert!(!ev.ok);
        assert!(effs.is_empty());
        assert_eq!(ev.error.as_deref(), Some(NOT_LIVE_ERROR));

        assert!(!rt.unload("badge"));
        assert!(rt.source_of("badge").is_none());
        assert!(rt.list().is_empty());

        rt.record_boot_error("broken", "E0308".to_owned());
        assert_eq!(
            rt.boot_errors(),
            vec![("broken".to_owned(), "E0308".to_owned())]
        );
        assert!(!rt.unload("broken"));
        assert!(rt.boot_errors().is_empty());

        assert!(rt.run_huds(Arc::clone(&snap)).cards.is_empty());
        assert!(rt.run_arrange(Arc::clone(&snap)).overrides.is_empty());
        assert!(rt.run_world(Arc::clone(&snap)).output.is_none());
        assert!(rt.run_ticks(Arc::clone(&snap)).0.is_empty());
        assert!(rt
            .dispatch_event("badge", 1, "host", "hit", "btn", Arc::clone(&snap))
            .is_err());
        assert!(rt.dispatch_command("badge", "ping", snap).is_err());
    }

    #[cfg(relax)]
    #[test]
    fn relax_runtime_unified_abi_lifecycle_suspension_owners_and_eval() {
        use glyph_live_api::{Text64, WindowPoseInfo, EVENT_HIT, EVENT_IPC};

        let _guard = lock_relax_test();

        let make_snap = |time_s: f32| -> Arc<HostSnapshot> {
            Arc::new(HostSnapshot {
                viewport: [1600.0, 1000.0],
                time_s,
                dt_s: 0.016,
                fps: 120.0,
                frame_ms: 4.0,
                perspective: true,
                focused_window: 1,
                windows: vec![WindowPoseInfo {
                    window_id: 1,
                    translation: [0.0; 3],
                    size: [600.0, 400.0],
                    depth: 8.0,
                    focused: true,
                    urgent: false,
                    title: Text64::from_str_trunc("term-1"),
                    app_id: Text64::from_str_trunc("terminal"),
                }],
                local_terminal_group: Text64::from_str_trunc("live-test"),
                ..HostSnapshot::default()
            })
        };

        assert!(LiveRuntime::is_available());
        let mut rt = LiveRuntime::new();
        assert!(rt.is_empty());
        let _ = rt.warm_up();
        assert!(rt.is_empty());

        // 1. Stateless HUD load + render under unified Host<LiveCtx>.
        let hud_v1 = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 20.0, 40.0, 240.0, 64.0);
    live::canvas_rect(h, 0.0, 0.0, 240.0, 64.0, [0.1, 0.1, 0.2, 0.9], [0.3, 0.7, 1.0, 1.0], 1.5, 8.0);
    live::canvas_text(h, 12.0, 20.0, "V1 HUD", 14.0, [1.0, 1.0, 1.0, 1.0]);
}
"#;
        let v = rt.load_or_replace("demo_hud", hud_v1);
        assert!(v.ok, "hud_v1 failed: {:?}", v.error);
        assert!(!rt.is_empty());
        assert_eq!(v.action, LoadAction::Loaded);
        assert_eq!(v.hooks, vec!["hud"]);

        let pass = rt.run_huds(make_snap(1.0));
        assert_eq!(pass.cards.len(), 1);
        assert_eq!(pass.cards[0].draw_list.texts[0].text, "V1 HUD");
        assert!(!pass.wants_tick);

        // 2. Sandbox containment: type error, std::fs, fuel loop, alloc bomb, panic all refused.
        let bad_type = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { let _x: u32 = "nope"; }
"#;
        let v_err = rt.load_or_replace("demo_hud", bad_type);
        assert!(!v_err.ok);
        assert!(v_err
            .error
            .as_deref()
            .unwrap_or("")
            .contains("demo_hud.rs:"));

        let bad_fs = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { let _ = std::fs::read_to_string("/etc/hostname"); }
"#;
        let v_fs = rt.load_or_replace("demo_hud", bad_fs);
        assert!(!v_fs.ok);
        assert!(v_fs.error.as_deref().unwrap_or("").contains("sandbox"));

        let bad_loop = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { loop { std::hint::black_box(1u32); } }
"#;
        let v_loop = rt.load_or_replace("demo_hud", bad_loop);
        assert!(!v_loop.ok);
        assert!(v_loop.error.as_deref().unwrap_or("").contains("fuel"));

        let bad_alloc = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) {
    let mut keep = Vec::new();
    loop { keep.push(vec![0u8; 1024 * 1024]); }
}
"#;
        let v_alloc = rt.load_or_replace("demo_hud", bad_alloc);
        assert!(!v_alloc.ok);
        assert!(v_alloc
            .error
            .as_deref()
            .unwrap_or("")
            .contains("allocation"));

        let bad_panic = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { panic!("boom"); }
"#;
        let v_panic = rt.load_or_replace("demo_hud", bad_panic);
        assert!(!v_panic.ok);
        assert!(v_panic.error.as_deref().unwrap_or("").contains("boom"));

        // V1 HUD survived every refused replacement intact.
        let pass = rt.run_huds(make_snap(1.5));
        assert_eq!(pass.cards[0].draw_list.texts[0].text, "V1 HUD");

        // 3. Runtime fault preserves last-good HUD rollback.
        let delayed_loop = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 20.0, 40.0, 240.0, 64.0);
    live::canvas_text(h, 12.0, 20.0, "BEFORE FAULT", 14.0, [1.0, 1.0, 1.0, 1.0]);
    if live::time_s(h) > 0.5 { loop { std::hint::black_box(1u32); } }
}
"#;
        let v_dl = rt.load_or_replace("demo_hud", delayed_loop);
        assert!(v_dl.ok, "delayed_loop failed: {:?}", v_dl.error);
        let pass = rt.run_huds(make_snap(1.0));
        assert_eq!(pass.cards.len(), 1);
        assert!(pass.cards[0].faulted);
        assert_eq!(pass.cards[0].draw_list.texts[0].text, "BEFORE FAULT");
        assert_eq!(rt.take_fault_events().len(), 1);
        assert!(rt.unload("demo_hud"));

        // 4. Pure non-visual service program (on_command only — no render hook required!).
        let pure_cmd = r#"
use glyph_live_api::{self as live, Host, LiveCtx, LiveEffect};
pub fn on_command(h: Host<LiveCtx>) {
    let p = live::command_payload(h);
    let grp = live::local_terminal_group(h);
    live::emit(h, &LiveEffect::Notice { label: format!("cmd:{}", p.as_str()), color: [0.2, 0.9, 0.6, 1.0] });
    live::reply(h, &format!("ok:{}:{}", grp.as_str(), p.as_str()));
}
"#;
        let v_cmd = rt.load_or_replace("pure_tool", pure_cmd);
        assert!(v_cmd.ok, "pure_tool failed: {:?}", v_cmd.error);
        assert_eq!(v_cmd.hooks, vec!["on_command"]);
        let (effs, reply) = rt
            .dispatch_command("pure_tool", "hello", make_snap(0.0))
            .expect("dispatch_command");
        assert_eq!(reply.as_deref(), Some("ok:live-test:hello"));
        assert!(matches!(
            &effs[0],
            LiveEffect::Notice { label, .. } if label == "cmd:hello"
        ));

        // 5. Stateful resident program + enable/disable preserving Inst + per-hook mute teardown!
        let stateful_v1 = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_HIT, EVENT_IPC};
pub struct Counter { pub clicks: u32, pub last_ipc: String }
pub fn init() -> Box<Counter> { Box::new(Counter { clicks: 0, last_ipc: String::new() }) }
pub fn hud(st: &Counter, h: Host<LiveCtx>) {
    live::canvas_card(h, 10.0, 10.0, 200.0, 50.0);
    live::canvas_text(h, 8.0, 8.0, &format!("v1 clicks={} ipc={}", st.clicks, st.last_ipc), 14.0, [1.0; 4]);
}
pub fn arrange(st: &Counter, h: Host<LiveCtx>) {
    let n = live::pose_window_count(h);
    for i in 0..n {
        live::pose_set_window(h, i, (i as f32) * 500.0, 0.0, (st.clicks as f32) * 10.0, -0.2, 0.0, 1.0, 1.0);
    }
}
pub fn on_event(st: &mut Counter, h: Host<LiveCtx>) {
    let kind = live::event_kind(h);
    let pay = live::event_payload(h);
    if kind == EVENT_IPC {
        let top = live::event_topic(h);
        st.last_ipc = format!("{}:{}", top.as_str(), pay.as_str());
        live::reply(h, &st.last_ipc);
        return;
    }
    if (kind == EVENT_HIT || kind == live::EVENT_COMMAND) && pay.as_str() == "bump" {
        st.clicks += 1;
        live::reply(h, &format!("clicks={}", st.clicks));
        live::redraw(h);
    }
}
"#;
        let v_st = rt.load_or_replace("stateful", stateful_v1);
        assert!(v_st.ok, "stateful_v1 failed: {:?}", v_st.error);
        assert!(v_st.has_state);
        assert_eq!(rt.owner_of(HookKind::Arrange).as_deref(), Some("stateful"));

        let (effs, r1) = rt
            .dispatch_event("stateful", EVENT_HIT, "host", "hit", "bump", make_snap(0.0))
            .expect("hit bump");
        assert_eq!(r1.as_deref(), Some("clicks=1"));
        assert!(effs.contains(&LiveEffect::Redraw));

        // IPC delivery sets structured topic/payload cleanly.
        let (_, r_ipc) = rt
            .dispatch_event("stateful", EVENT_IPC, "peer", "sync", "42", make_snap(0.0))
            .expect("ipc");
        assert_eq!(r_ipc.as_deref(), Some("sync:42"));

        // Disable stateful -> automatic teardown (0 HUD cards, 0 arrange overrides, no active hook).
        let info_off = rt.set_enabled("stateful", false).expect("disable");
        assert!(!info_off.enabled);
        assert!(!info_off.arrange_owner);
        assert!(!rt.has_active_hook(HookKind::Arrange));
        assert!(!rt.has_renderable_hud());
        assert!(rt.run_huds(make_snap(0.0)).cards.is_empty());
        assert!(rt.run_arrange(make_snap(0.0)).overrides.is_empty());
        assert!(rt
            .dispatch_command("stateful", "bump", make_snap(0.0))
            .is_err());

        // Re-enable -> Inst state (`clicks == 1`, `last_ipc == "sync:42"`) survives with ZERO recompile!
        let info_on = rt.set_enabled("stateful", true).expect("enable");
        assert!(info_on.enabled);
        assert!(info_on.arrange_owner);
        let huds = rt.run_huds(make_snap(0.0));
        assert_eq!(
            huds.cards[0].draw_list.texts[0].text,
            "v1 clicks=1 ipc=sync:42"
        );
        let arr = rt.run_arrange(make_snap(0.0));
        assert_eq!(arr.overrides[0].unwrap().translation[2], 10.0);

        // Per-hook mute: mute `arrange` only -> HUD still renders, arrange poses withdrawn!
        let info_muted = rt
            .set_hook_muted("stateful", HookKind::Arrange, true)
            .expect("mute arrange");
        assert_eq!(info_muted.muted_hooks, vec!["arrange"]);
        assert!(!info_muted.arrange_owner);
        assert!(rt.run_arrange(make_snap(0.0)).overrides.is_empty());
        assert_eq!(rt.run_huds(make_snap(0.0)).cards.len(), 1);
        let _ = rt
            .set_hook_muted("stateful", HookKind::Arrange, false)
            .expect("unmute arrange");

        // 6. Exclusive owner competition: second arrange program with higher priority wins,
        //    and disabling it hands ownership immediately back to `stateful`.
        let high_prio_arr = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn priority() -> i32 { 10 }
pub fn arrange(h: Host<LiveCtx>) {
    live::pose_set_window(h, 0, 999.0, 0.0, 77.0, 0.0, 0.0, 1.0, 1.0);
}
"#;
        let v_hp = rt.load_or_replace("prio_arr", high_prio_arr);
        assert!(v_hp.ok, "prio_arr failed: {:?}", v_hp.error);
        assert_eq!(rt.owner_of(HookKind::Arrange).as_deref(), Some("prio_arr"));
        let arr_hp = rt.run_arrange(make_snap(0.0));
        assert_eq!(arr_hp.owner.as_deref(), Some("prio_arr"));
        assert_eq!(arr_hp.overrides[0].unwrap().translation[0], 999.0);

        rt.set_enabled("prio_arr", false).expect("disable prio_arr");
        assert_eq!(rt.owner_of(HookKind::Arrange).as_deref(), Some("stateful"));
        let arr_back = rt.run_arrange(make_snap(0.0));
        assert_eq!(arr_back.owner.as_deref(), Some("stateful"));
        assert_eq!(arr_back.overrides[0].unwrap().translation[2], 10.0);

        // 7. In-place patch preserves Inst (`clicks == 1`)!
        let stateful_v2 = stateful_v1.replace("v1 clicks=", "v2 clicks=");
        let v_st2 = rt.load_or_replace("stateful", &stateful_v2);
        assert!(v_st2.ok, "stateful_v2 failed: {:?}", v_st2.error);
        assert_eq!(v_st2.action, LoadAction::Patched);
        let huds = rt.run_huds(make_snap(0.0));
        assert_eq!(
            huds.cards[0].draw_list.texts[0].text,
            "v2 clicks=1 ipc=sync:42"
        );

        // 8. One-shot `eval_snippet`: good + adversarial (discarding partial effects on fault).
        let before_count = rt.loaded_count();
        let (ev_ok, ev_effs) = rt.eval_snippet(
            r#"
            let n = live::window_count(h);
            live::toggle_dock(h);
            live::reply(h, &format!("eval-wins={n}"));
            "#,
            make_snap(0.0),
        );
        assert!(ev_ok.ok, "eval failed: {:?}", ev_ok.error);
        assert_eq!(ev_ok.reply.as_deref(), Some("eval-wins=1"));
        assert!(ev_effs.contains(&LiveEffect::ToggleDock));
        assert_eq!(
            rt.loaded_count(),
            before_count,
            "eval must unload cleanly without polluting process table"
        );

        let (ev_fs, ev_fs_effs) = rt.eval_snippet(
            r#"let _ = std::fs::read_to_string("/etc/passwd");"#,
            make_snap(0.0),
        );
        assert!(!ev_fs.ok);
        assert!(ev_fs_effs.is_empty());

        let (ev_panic, ev_panic_effs) = rt.eval_snippet(
            r#"live::toggle_dock(h); panic!("abort eval");"#,
            make_snap(0.0),
        );
        assert!(!ev_panic.ok);
        assert!(
            ev_panic_effs.is_empty(),
            "faulted eval must discard partial effects"
        );

        let (ev_loop, ev_loop_effs) = rt.eval_snippet(
            r#"live::toggle_dock(h); loop { std::hint::black_box(1u32); }"#,
            make_snap(0.0),
        );
        assert!(!ev_loop.ok);
        assert!(ev_loop.error.as_deref().unwrap_or("").contains("fuel"));
        assert!(ev_loop_effs.is_empty());

        // 8b. SFI-safe `HookKind::name_text()` callable from sandboxed Relax guests without
        //     touching host `.rodata` pointers outside the 4 GiB arena.
        let (ev_hk, _) = rt.eval_snippet(
            r#"
            use glyph_live_api::HookKind;
            let s = format!(
                "{},{},{},{},{},{}",
                HookKind::Event.name_text().as_str(),
                HookKind::Tick.name_text().as_str(),
                HookKind::Command.name_text().as_str(),
                HookKind::Arrange.name_text().as_str(),
                HookKind::World.name_text().as_str(),
                HookKind::Hud.name_text().as_str(),
            );
            live::reply(h, &s);
            "#,
            make_snap(0.0),
        );
        assert!(
            ev_hk.ok,
            "HookKind::name_text in Relax guest failed: {:?}",
            ev_hk.error
        );
        assert_eq!(
            ev_hk.reply.as_deref(),
            Some("on_event,on_tick,on_command,arrange,world,hud")
        );

        // 9. Streaming: prefix -> finish -> mid-stream rollback on bad finish.
        let full_stream = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
fn banner() -> &'static str { "STREAMED V1" }
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 20.0, 120.0, 220.0, 48.0);
    live::canvas_text(h, 10.0, 12.0, banner(), 14.0, [1.0; 4]);
}
"#;
        let cut = full_stream.find("STREAMED").unwrap();
        let s1 = rt.stream("stream_mod", &full_stream[..cut], false);
        assert!(s1.ok, "stream prefix 1 failed: {:?}", s1.error);
        let s2 = rt.stream("stream_mod", full_stream, true);
        assert!(s2.ok, "stream finish failed: {:?}", s2.error);
        assert_eq!(s2.status, StreamStatus::Finished);

        let stream_v2 = full_stream.replace("STREAMED V1", "STREAMED V2");
        let cut_mid = stream_v2.find("live::canvas_text").unwrap();
        let s_mid = rt.stream("stream_mod", &stream_v2[..cut_mid], false);
        assert!(s_mid.ok, "stream mid failed: {:?}", s_mid.error);
        let bad_finish = stream_v2.replace(
            "live::canvas_text",
            "panic!(\"finish boom\"); live::canvas_text",
        );
        let s_bad = rt.stream("stream_mod", &bad_finish, true);
        assert!(!s_bad.ok);
        assert_eq!(rt.source_of("stream_mod"), Some(full_stream));

        assert_eq!(
            rt.dispatch_command("stateful", "bump", make_snap(0.0))
                .unwrap()
                .1
                .as_deref(),
            Some("clicks=2")
        );
        assert!(rt.unload("pure_tool"));
        assert!(rt.unload("stateful"));
        assert!(rt.unload("prio_arr"));
        assert!(rt.unload("stream_mod"));
        assert!(rt.is_empty());
    }
}
