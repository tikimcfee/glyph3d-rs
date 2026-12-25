//! Resident module loading, state-ABI-guarded in-place replacement, and rollback (`cfg(relax)`).
#![cfg(relax)]

use std::relax::{Edit, Module};
use std::time::Instant;

use glyph_live_api::AbiDigest;

use super::sandbox::{
    compile_and_smoke, probe_module, refused_verdict, resolve_inst_for_patch, run_priority,
    run_smoke,
};
use super::table::{Inner, LoadedModule, ModuleSourceHistory, ProbedModule};
use super::types::{LoadAction, LoadVerdict, MAX_LOADED_MODULES};
use crate::live::abi_guard::{evaluate_state_patch, source_state_abi_digest, StatePatchDecision};

/// Pre-patch snapshot of an existing resident module used for ABI checks and rollback.
pub(super) struct PatchSnapshot {
    pub(super) rollback_src: Option<String>,
    pub(super) had_complete: bool,
    pub(super) prev_gen: u64,
    pub(super) prev_probed: ProbedModule,
    pub(super) had_inst: bool,
    pub(super) prev_state_abi: Option<AbiDigest>,
    pub(super) module: Module,
}

impl PatchSnapshot {
    pub(super) fn capture(entry: &LoadedModule) -> Self {
        Self {
            rollback_src: entry.sources.rollback_source(entry.probed.has_any_hook()),
            had_complete: entry.sources.last_complete.is_some(),
            prev_gen: entry.gen,
            prev_probed: entry.probed.clone(),
            had_inst: entry.inst.is_some(),
            prev_state_abi: entry.state_abi,
            module: entry.module,
        }
    }
}

impl Inner {
    pub(super) fn load_or_replace(&mut self, name: &str, source: &str) -> LoadVerdict {
        let t0 = Instant::now();
        if self.modules.contains_key(name) {
            self.replace_existing(name, source, t0)
        } else {
            self.load_fresh(name, source, None, t0)
        }
    }

    pub(super) fn load_fresh(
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
        let prev_policy = self.modules.get(name).map(|m| m.policy.clone());
        let next_gen = prev_gen.unwrap_or(0).saturating_add(1);
        let crate_name = self.alloc_crate_name(name);
        let display_path = format!("{name}.rs");
        let activation_seq = prev_policy
            .as_ref()
            .map_or_else(|| self.next_activation(), |p| p.activation_seq);

        match compile_and_smoke(&crate_name, &display_path, source, next_gen, activation_seq) {
            Ok(mut entry) => {
                let compile_ms = t0.elapsed().as_secs_f64() * 1000.0;
                entry.telemetry.last_compile_ms = compile_ms;
                if let Some(prev) = prev_policy.as_ref() {
                    entry
                        .policy
                        .preserve_from(prev, entry.probed.priority_fn.is_some());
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
                entry.handle =
                    Self::register_handle(&self.registry, &entry.name, entry.gen, entry.state_abi);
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

    pub(super) fn rollback_in_place(
        &mut self,
        name: &str,
        snap: &PatchSnapshot,
        err: String,
    ) -> (u64, Vec<String>, bool, String) {
        let Some(prev_src) = snap.rollback_src.as_deref() else {
            self.unload(name);
            return (0, Vec::new(), false, err);
        };
        let Some(module) = self.modules.get(name).map(|e| e.module) else {
            return (0, Vec::new(), false, err);
        };
        let require_any = snap.prev_probed.has_any_hook();
        if let Ok(Edit::Patched) = module.replace(prev_src) {
            if let Ok(restored) = probe_module(module, snap.had_inst, require_any) {
                let names = restored.names();
                if let Some(entry) = self.modules.get_mut(name) {
                    entry.probed = restored;
                    entry.sources.current = prev_src.to_owned();
                    entry.sources.pending_stream = None;
                }
                return (snap.prev_gen, names, snap.had_inst, err);
            }
        }
        let prev_policy = self.modules.get(name).map(|m| m.policy.clone());
        let crate_name = self.alloc_crate_name(name);
        let display_path = format!("{name}.rs");
        let activation_seq = prev_policy
            .as_ref()
            .map_or_else(|| self.next_activation(), |p| p.activation_seq);
        match compile_and_smoke(
            &crate_name,
            &display_path,
            prev_src,
            snap.prev_gen,
            activation_seq,
        ) {
            Ok(mut restored) => {
                if let Some(prev) = prev_policy.as_ref() {
                    restored
                        .policy
                        .preserve_from(prev, restored.probed.priority_fn.is_some());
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
                    snap.prev_gen,
                    hooks,
                    has_state,
                    format!("{err} (reloaded previous generation after in-place rollback failed)"),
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
        let snap = PatchSnapshot::capture(&self.modules[name]);

        let next_state_abi = source_state_abi_digest(name, source);
        if let StatePatchDecision::ReloadRequired { reason } =
            evaluate_state_patch(snap.prev_state_abi, next_state_abi, snap.had_inst)
        {
            log::info!("live runtime: '{name}': {reason}");
            return self.load_fresh(name, source, Some(snap.prev_gen), t0);
        }

        let replace_res = snap.module.replace(source);
        match replace_res {
            Ok(Edit::Patched) => {
                let module = snap.module;
                let probed = match probe_module(module, snap.had_inst, true) {
                    Ok(h) => h,
                    Err(err) => {
                        let (gen, hooks, has_state, msg) = self.rollback_in_place(name, &snap, err);
                        return refused_verdict(name, gen, hooks, has_state, t0, msg);
                    }
                };
                let existing_inst = self.modules[name].inst;
                let inst = match resolve_inst_for_patch(module, existing_inst, &probed) {
                    Ok(i) => i,
                    Err(err) => {
                        let (gen, hooks, has_state, msg) = self.rollback_in_place(name, &snap, err);
                        return refused_verdict(name, gen, hooks, has_state, t0, msg);
                    }
                };
                let new_priority = match probed.priority_fn {
                    Some(pf) => match run_priority(module, pf) {
                        Ok(p) => Some(p),
                        Err(err) => {
                            let (gen, hooks, has_state, msg) = self.rollback_in_place(
                                name,
                                &snap,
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
                        entry.sources = ModuleSourceHistory::complete(source);
                        entry.probed = probed;
                        entry.inst = inst;
                        if let Some(p) = new_priority {
                            entry.policy.priority = p;
                        }
                        entry.telemetry.clear_fault();
                        entry.telemetry.last_fuel = fuel;
                        entry.telemetry.last_alloc_bytes = alloc;
                        entry.telemetry.last_compile_ms = compile_ms;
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
                        let (gen, hooks, has_state, msg) = self.rollback_in_place(name, &snap, err);
                        refused_verdict(name, gen, hooks, has_state, t0, msg)
                    }
                }
            }
            Ok(Edit::NeedsReload) => self.load_fresh(name, source, Some(snap.prev_gen), t0),
            Err(err) => refused_verdict(
                name,
                snap.prev_gen,
                snap.prev_probed.names(),
                snap.had_inst,
                t0,
                err,
            ),
        }
    }
}
