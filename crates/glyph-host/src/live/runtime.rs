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

mod dispatch;
mod loader;
mod sandbox;
mod stream;
mod table;
mod types;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use glyph_live_api::{HookKind, HostSnapshot, LiveEffect, ProgramSummary};

use crate::live::store::ProgramStateOverride;

pub use types::{
    hook_spec, wrap_eval_snippet, ArrangePassOutput, EvalVerdict, HookSpec, HookStats,
    HudPassOutput, LiveGuestCodeSnapshot, LiveModuleInfo, LoadAction, LoadVerdict, RenderedLiveHud,
    StreamStatus, StreamVerdict, WorldPassOutput, DEFAULT_ALLOC_CAP_BYTES, DEFAULT_DEADLINE_MS,
    DEFAULT_FRAME_FUEL, DEFAULT_INIT_FUEL, DEFAULT_WORLD_FUEL, HOOK_SPECS, LIVE_RUNTIME_API_ABI,
    MAX_LOADED_MODULES, NOT_LIVE_ERROR,
};
#[cfg(any(relax, test))]
pub(crate) use types::{resolve_exclusive_owner, ExclusiveCandidate};

/// In-process process table and scheduler for all loaded resident programs.
pub struct LiveRuntime {
    boot_errors: BTreeMap<String, String>,
    pending_faults: Vec<(String, u64, String)>,
    #[cfg(relax)]
    inner: table::Inner,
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
            inner: table::Inner::new(),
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

/// Serialize `#[cfg(relax)]` unit tests across the crate so concurrent JIT compilations never
/// contend on Relax's shared compiler lock and trip the 50 ms per-call watchdog deadline.
#[cfg(all(test, relax))]
pub(crate) fn lock_relax_test() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
