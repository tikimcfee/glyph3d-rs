//! Relax resident process table, module metadata structs, handle registry helpers,
//! lifecycle mutations, and status/telemetry queries (`cfg(relax)`).
#![cfg(relax)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::relax::{guard, Host, Inst, Module};
use std::time::Instant;

use glyph_live_api::{
    AbiDigest, ClaimOutcome, HookKind, HotHandle, LiveCtx, ProgramSummary, Text128, Text64,
};
use glyph_ui::UiDrawList;

use super::sandbox::API_DEPS;
use super::types::{
    HookStats, LiveGuestCodeSnapshot, LiveModuleInfo, RenderedLiveHud, DEFAULT_DEADLINE_MS,
    MAX_LOADED_MODULES,
};
use super::{resolve_exclusive_owner, ExclusiveCandidate};
use crate::live::abi_guard::LiveModuleRegistry;
use crate::live::store::ProgramStateOverride;

#[derive(Clone, Copy)]
pub(super) enum HookFn {
    Stateless(fn(Host<LiveCtx>)),
    Stateful(fn(Inst, Host<LiveCtx>)),
}

#[derive(Clone, Default)]
pub(super) struct ProbedModule {
    pub(super) init: Option<fn() -> Inst>,
    pub(super) priority_fn: Option<fn() -> i32>,
    pub(super) hooks: BTreeMap<HookKind, HookFn>,
}

impl ProbedModule {
    pub(super) fn names(&self) -> Vec<String> {
        self.hooks.keys().map(|k| k.as_str().to_owned()).collect()
    }

    pub(super) fn hooks_mask(&self) -> u32 {
        self.hooks.keys().fold(0u32, |m, k| m | k.bit())
    }

    pub(super) fn has_any_hook(&self) -> bool {
        !self.hooks.is_empty()
    }

    pub(super) fn uses_state(&self) -> bool {
        self.init.is_some()
            || self
                .hooks
                .values()
                .any(|f| matches!(f, HookFn::Stateful(_)))
    }

    pub(super) fn signature_key(&self) -> (bool, Vec<(HookKind, bool)>) {
        (
            self.init.is_some(),
            self.hooks
                .iter()
                .map(|(&k, f)| (k, matches!(f, HookFn::Stateful(_))))
                .collect(),
        )
    }
}

pub(super) struct LastGoodHud {
    pub(super) origin: [f32; 2],
    pub(super) draw_list: UiDrawList,
}

/// Enable/mute/priority/activation-recency policy for one loaded resident program.
#[derive(Clone)]
pub(super) struct ModulePolicy {
    pub(super) enabled: bool,
    pub(super) muted_hooks: BTreeSet<HookKind>,
    pub(super) priority: i32,
    pub(super) activation_seq: u64,
}

impl ModulePolicy {
    pub(super) fn new(priority: i32, activation_seq: u64) -> Self {
        Self {
            enabled: true,
            muted_hooks: BTreeSet::new(),
            priority,
            activation_seq,
        }
    }

    pub(super) fn muted_mask(&self) -> u32 {
        self.muted_hooks.iter().fold(0u32, |m, k| m | k.bit())
    }

    pub(super) fn muted_names(&self) -> Vec<String> {
        self.muted_hooks
            .iter()
            .map(|k| k.as_str().to_owned())
            .collect()
    }

    pub(super) fn state_override(&self) -> ProgramStateOverride {
        ProgramStateOverride {
            enabled: self.enabled,
            muted_hooks: self.muted_names(),
            priority: self.priority,
        }
    }

    pub(super) fn apply_state_override(&mut self, state: &ProgramStateOverride) {
        self.enabled = state.enabled;
        self.muted_hooks.clear();
        for h in &state.muted_hooks {
            if let Some(kind) = HookKind::parse(h) {
                self.muted_hooks.insert(kind);
            }
        }
        if state.priority != 0 {
            self.priority = state.priority;
        }
    }

    pub(super) fn preserve_from(&mut self, prev: &Self, has_priority_fn: bool) {
        self.enabled = prev.enabled;
        self.muted_hooks = prev.muted_hooks.clone();
        if !has_priority_fn {
            self.priority = prev.priority;
        }
    }
}

/// Applied, last-complete, and pending-stream source texts for one loaded resident program.
pub(super) struct ModuleSourceHistory {
    /// Latest applied source text.
    pub(super) current: String,
    /// Last verified complete source text safe for full rollback via `replace`/`load_fresh`.
    pub(super) last_complete: Option<String>,
    /// Newest prefix for which Relax returned `Stream::Pending`.
    pub(super) pending_stream: Option<String>,
}

impl ModuleSourceHistory {
    pub(super) fn complete(source: &str) -> Self {
        Self {
            current: source.to_owned(),
            last_complete: Some(source.to_owned()),
            pending_stream: None,
        }
    }

    pub(super) fn streaming_prefix(text: &str) -> Self {
        Self {
            current: text.to_owned(),
            last_complete: None,
            pending_stream: None,
        }
    }

    pub(super) fn rollback_source(&self, has_any_hook: bool) -> Option<String> {
        self.last_complete.clone().or_else(|| {
            if has_any_hook {
                Some(self.current.clone())
            } else {
                None
            }
        })
    }
}

/// Fault status, fuel/allocation metrics, per-hook call counters, and call trace ring buffer.
pub(super) struct ModuleTelemetry {
    pub(super) faulted: bool,
    pub(super) last_error: Option<String>,
    pub(super) last_fuel: u64,
    pub(super) last_alloc_bytes: u64,
    pub(super) last_compile_ms: f64,
    pub(super) stats: BTreeMap<HookKind, HookStats>,
    pub(super) recent_calls: VecDeque<String>,
}

impl ModuleTelemetry {
    pub(super) fn new(fuel: u64, alloc: u64, compile_ms: f64, initial_trace: String) -> Self {
        Self {
            faulted: false,
            last_error: None,
            last_fuel: fuel,
            last_alloc_bytes: alloc,
            last_compile_ms: compile_ms,
            stats: BTreeMap::new(),
            recent_calls: VecDeque::from([initial_trace]),
        }
    }

    pub(super) fn push_trace(&mut self, line: String) {
        if self.recent_calls.len() >= 6 {
            self.recent_calls.pop_front();
        }
        self.recent_calls.push_back(line);
    }

    pub(super) fn record_call(&mut self, kind: HookKind, fuel: u64, alloc: u64) {
        self.last_fuel = fuel;
        self.last_alloc_bytes = alloc;
        let st = self.stats.entry(kind).or_default();
        st.calls = st.calls.saturating_add(1);
        st.last_fuel = fuel;
        st.last_alloc_bytes = alloc;
    }

    pub(super) fn total_calls(&self) -> u64 {
        self.stats
            .values()
            .fold(0u64, |acc, s| acc.saturating_add(s.calls))
    }

    pub(super) fn clear_fault(&mut self) {
        self.faulted = false;
        self.last_error = None;
    }
}

pub(super) struct LoadedModule {
    pub(super) name: String,
    pub(super) module: Module,
    pub(super) gen: u64,
    /// ABA-proof generational handle tracked in [`Inner::registry`].
    pub(super) handle: HotHandle,
    /// 128-bit BLAKE3 structural + nominal ABI digest of module-scope state types.
    pub(super) state_abi: Option<AbiDigest>,
    pub(super) policy: ModulePolicy,
    pub(super) sources: ModuleSourceHistory,
    pub(super) probed: ProbedModule,
    pub(super) inst: Option<Inst>,
    pub(super) telemetry: ModuleTelemetry,
    pub(super) last_good_hud: Option<LastGoodHud>,
}

impl LoadedModule {
    pub(super) fn is_hook_active(&self, kind: HookKind) -> bool {
        self.policy.enabled
            && !self.telemetry.faulted
            && self.probed.hooks.contains_key(&kind)
            && !self.policy.muted_hooks.contains(&kind)
    }

    pub(super) fn faulted_hud_card(&self) -> Option<RenderedLiveHud> {
        let last = self.last_good_hud.as_ref()?;
        Some(RenderedLiveHud {
            name: self.name.clone(),
            origin: last.origin,
            draw_list: last.draw_list.clone(),
            faulted: true,
            last_error: self.telemetry.last_error.clone(),
        })
    }

    pub(super) fn info(
        &self,
        world_owner: Option<&str>,
        arrange_owner: Option<&str>,
    ) -> LiveModuleInfo {
        let hook_stats = self
            .telemetry
            .stats
            .iter()
            .map(|(k, &v)| (k.as_str().to_owned(), v))
            .collect();
        LiveModuleInfo {
            name: self.name.clone(),
            gen: self.gen,
            enabled: self.policy.enabled,
            hooks: self.probed.names(),
            muted_hooks: self.policy.muted_names(),
            priority: self.policy.priority,
            world_owner: world_owner == Some(self.name.as_str()),
            arrange_owner: arrange_owner == Some(self.name.as_str()),
            has_state: self.inst.is_some(),
            faulted: self.telemetry.faulted,
            last_error: self.telemetry.last_error.clone(),
            last_fuel: self.telemetry.last_fuel,
            last_alloc_bytes: self.telemetry.last_alloc_bytes,
            last_compile_ms: self.telemetry.last_compile_ms,
            hook_stats,
        }
    }

    pub(super) fn summary(
        &self,
        world_owner: Option<&str>,
        arrange_owner: Option<&str>,
    ) -> ProgramSummary {
        ProgramSummary {
            name: Text64::from_str_trunc(&self.name),
            gen: self.gen,
            enabled: self.policy.enabled,
            faulted: self.telemetry.faulted,
            has_state: self.inst.is_some(),
            priority: self.policy.priority,
            hooks_mask: self.probed.hooks_mask(),
            muted_mask: self.policy.muted_mask(),
            is_world_owner: world_owner == Some(self.name.as_str()),
            is_arrange_owner: arrange_owner == Some(self.name.as_str()),
            last_fuel: self.telemetry.last_fuel,
            last_alloc_bytes: self.telemetry.last_alloc_bytes,
            total_calls: self.telemetry.total_calls(),
            last_error: self
                .telemetry
                .last_error
                .as_deref()
                .map_or(Text128::EMPTY, Text128::from_str_trunc),
        }
    }

    pub(super) fn code_snapshot(
        &self,
        world_owner: Option<&str>,
        arrange_owner: Option<&str>,
    ) -> LiveGuestCodeSnapshot {
        LiveGuestCodeSnapshot {
            name: self.name.clone(),
            gen: self.gen,
            enabled: self.policy.enabled,
            hooks: self.probed.names(),
            muted_hooks: self.policy.muted_names(),
            world_owner: world_owner == Some(self.name.as_str()),
            arrange_owner: arrange_owner == Some(self.name.as_str()),
            has_state: self.inst.is_some(),
            faulted: self.telemetry.faulted,
            last_error: self.telemetry.last_error.clone(),
            compile_ms: self.telemetry.last_compile_ms,
            last_fuel: self.telemetry.last_fuel,
            last_alloc_bytes: self.telemetry.last_alloc_bytes,
            hook_stats: self.telemetry.stats.clone(),
            recent_calls: self.telemetry.recent_calls.iter().cloned().collect(),
            source: self.sources.current.clone(),
        }
    }
}

pub(super) struct Inner {
    warmed: bool,
    next_crate_seq: u64,
    next_activation_seq: u64,
    pub(super) registry: LiveModuleRegistry,
    pub(super) modules: BTreeMap<String, LoadedModule>,
}

impl Inner {
    pub(super) fn register_handle(
        registry: &LiveModuleRegistry,
        name: &str,
        gen: u64,
        state_abi: Option<AbiDigest>,
    ) -> HotHandle {
        match registry.register(name, gen, state_abi) {
            Ok(h) => h,
            Err(e) => {
                log::warn!("live runtime: failed to register handle for '{name}' gen={gen}: {e}");
                HotHandle::NULL
            }
        }
    }

    pub(super) fn validate_handle(registry: &LiveModuleRegistry, entry: &LoadedModule) -> bool {
        matches!(
            registry.validate(entry.handle, &entry.name, entry.gen, entry.state_abi),
            ClaimOutcome::Claimed(())
        )
    }

    pub(super) fn sync_handle_generation(registry: &LiveModuleRegistry, entry: &LoadedModule) {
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

    pub(super) fn alloc_crate_name(&mut self, name: &str) -> String {
        let seq = self.next_crate_seq;
        self.next_crate_seq = self.next_crate_seq.saturating_add(1);
        format!("__live_{name}_g{seq}")
    }

    pub(super) fn next_activation(&mut self) -> u64 {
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
            enabled: e.policy.enabled,
            faulted: e.telemetry.faulted,
            has_hook: e.probed.hooks.contains_key(&hook),
            muted: e.policy.muted_hooks.contains(&hook),
            priority: e.policy.priority,
            activation_seq: e.policy.activation_seq,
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
            e.policy.enabled
                && e.probed.hooks.contains_key(&HookKind::Hud)
                && !e.policy.muted_hooks.contains(&HookKind::Hud)
                && (!e.telemetry.faulted || e.last_good_hud.is_some())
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
        let changed = entry.policy.enabled != enabled;
        entry.policy.enabled = enabled;
        if let Some(seq) = next_seq.filter(|_| changed) {
            entry.policy.activation_seq = seq;
        }
        if changed {
            entry.telemetry.push_trace(if enabled {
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
            entry.policy.muted_hooks.insert(hook)
        } else {
            entry.policy.muted_hooks.remove(&hook)
        };
        if let Some(seq) = next_seq.filter(|_| changed) {
            entry.policy.activation_seq = seq;
        }
        if changed {
            entry.telemetry.push_trace(format!(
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
        entry.policy.priority = priority;
        let (wo, ao) = self.owners();
        Ok(self.modules[name].info(wo.as_deref(), ao.as_deref()))
    }

    pub(super) fn source_of(&self, name: &str) -> Option<&str> {
        self.modules.get(name).map(|m| m.sources.current.as_str())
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
        self.modules.get(name).map(|m| m.policy.state_override())
    }

    pub(super) fn apply_state_override(
        &mut self,
        name: &str,
        state: &ProgramStateOverride,
    ) -> bool {
        let Some(entry) = self.modules.get_mut(name) else {
            return false;
        };
        entry.policy.apply_state_override(state);
        true
    }

    pub(super) fn guest_code_revision(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.modules.len().hash(&mut h);
        for (k, e) in &self.modules {
            k.hash(&mut h);
            e.gen.hash(&mut h);
            e.policy.enabled.hash(&mut h);
            e.policy.muted_mask().hash(&mut h);
            e.policy.priority.hash(&mut h);
            e.sources.current.len().hash(&mut h);
            e.telemetry.faulted.hash(&mut h);
            e.telemetry.total_calls().hash(&mut h);
            e.telemetry.recent_calls.len().hash(&mut h);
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
}

impl Drop for Inner {
    fn drop(&mut self) {
        let entries = std::mem::take(&mut self.modules);
        for (_, entry) in entries {
            entry.module.unload();
        }
    }
}
