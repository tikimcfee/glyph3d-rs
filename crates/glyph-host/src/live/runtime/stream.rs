//! Token-by-token streaming compilation (`stream` / `finish_stream`) and deferred pending-stream
//! reconciliation (`cfg(relax)`).
#![cfg(relax)]

use std::relax::{Edit, Module, Stream};
use std::time::Instant;

use super::loader::PatchSnapshot;
use super::sandbox::{
    latch_fault, probe_module, resolve_inst_for_patch, run_init, run_priority, run_smoke, API_DEPS,
};
use super::table::{Inner, LoadedModule, ModulePolicy, ModuleSourceHistory, ModuleTelemetry};
use super::types::{StreamStatus, StreamVerdict, MAX_LOADED_MODULES};
use crate::live::abi_guard::{evaluate_state_patch, source_state_abi_digest, StatePatchDecision};

impl Inner {
    pub(super) fn stream(&mut self, name: &str, text: &str, finish: bool) -> StreamVerdict {
        let t0 = Instant::now();
        if !self.modules.contains_key(name) {
            return self.stream_initial(name, text, finish, t0);
        }
        if finish {
            return self.stream_finish(name, text, t0);
        }
        self.stream_prefix(name, text, t0)
    }

    fn stream_initial(
        &mut self,
        name: &str,
        text: &str,
        finish: bool,
        t0: Instant,
    ) -> StreamVerdict {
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
        match Module::load_stream(&crate_name, &display_path, text, API_DEPS) {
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
                    policy: ModulePolicy::new(priority, activation_seq),
                    sources: ModuleSourceHistory::streaming_prefix(text),
                    probed,
                    inst,
                    telemetry: ModuleTelemetry::new(
                        init_fuel,
                        init_alloc,
                        elapsed_ms,
                        format!("stream load gen=1 ({elapsed_ms:.1} ms)"),
                    ),
                    last_good_hud: None,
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
        }
    }

    fn stream_finish(&mut self, name: &str, text: &str, t0: Instant) -> StreamVerdict {
        let snap = PatchSnapshot::capture(&self.modules[name]);
        let next_state_abi = source_state_abi_digest(name, text);
        if snap.had_complete {
            if let StatePatchDecision::ReloadRequired { reason } =
                evaluate_state_patch(snap.prev_state_abi, next_state_abi, snap.had_inst)
            {
                log::info!("live runtime: '{name}' finish_stream: {reason}");
                let v = self.load_fresh(name, text, Some(snap.prev_gen), t0);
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
        let module = snap.module;
        match module.finish_stream(text) {
            Ok(Edit::Patched) => {
                let probed = match probe_module(module, snap.had_inst, true) {
                    Ok(h) => h,
                    Err(err) => {
                        let (gen, hooks, _, msg) = self.rollback_in_place(name, &snap, err);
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
                let inst = match resolve_inst_for_patch(module, existing_inst, &probed) {
                    Ok(i) => i,
                    Err(err) => {
                        let (gen, hooks, _, msg) = self.rollback_in_place(name, &snap, err);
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
                        entry.sources = ModuleSourceHistory::complete(text);
                        entry.probed = probed;
                        entry.inst = inst;
                        if let Some(p) = new_priority {
                            entry.policy.priority = p;
                        }
                        entry.telemetry.clear_fault();
                        entry.telemetry.last_fuel = fuel;
                        entry.telemetry.last_alloc_bytes = alloc;
                        entry.telemetry.last_compile_ms = elapsed_ms;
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
                        let (gen, hooks, _, msg) = self.rollback_in_place(name, &snap, err);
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
                let v = self.load_fresh(name, text, Some(snap.prev_gen), t0);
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
                let (gen, hooks) = if snap.prev_probed.has_any_hook() {
                    if let Some(entry) = self.modules.get_mut(name) {
                        entry.sources.pending_stream = None;
                    }
                    (snap.prev_gen, snap.prev_probed.names())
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
        }
    }

    fn stream_prefix(&mut self, name: &str, text: &str, t0: Instant) -> StreamVerdict {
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
                        entry.sources.pending_stream = None;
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
                                entry.telemetry.last_fuel = fuel;
                                entry.telemetry.last_alloc_bytes = alloc;
                            }
                            Err(err) => {
                                let msg = format!("stream init failed: {err}");
                                entry.sources.pending_stream = None;
                                entry.telemetry.faulted = true;
                                entry.telemetry.last_error = Some(msg.clone());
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
                entry.sources.current = text.to_owned();
                entry.sources.pending_stream = None;
                entry.gen = entry.gen.saturating_add(1);
                Self::sync_handle_generation(&self.registry, entry);
                entry.telemetry.clear_fault();
                entry.telemetry.last_compile_ms = elapsed_ms;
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
                entry.sources.pending_stream = Some(text.to_owned());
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
                entry.sources.pending_stream = None;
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
                entry.sources.pending_stream = None;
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

    pub(super) fn sync_pending_streams(&mut self, pending_faults: &mut Vec<(String, u64, String)>) {
        for entry in self.modules.values_mut() {
            if entry.sources.pending_stream.is_none() {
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
                            entry.telemetry.last_fuel = fuel;
                            entry.telemetry.last_alloc_bytes = alloc;
                        }
                        Err(err) => {
                            entry.sources.pending_stream = None;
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
            if let Some(pending) = entry.sources.pending_stream.take() {
                entry.sources.current = pending;
            }
            entry.gen = entry.gen.saturating_add(1);
            Self::sync_handle_generation(&self.registry, entry);
            entry.telemetry.clear_fault();
        }
    }
}
