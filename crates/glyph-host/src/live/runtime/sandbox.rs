//! Sandboxed Relax module probing, compilation, smoke testing, and budgeted hook invocation
//! (`cfg(relax)`).
#![cfg(relax)]

use std::collections::BTreeMap;
use std::relax::{guard, Budget, BudgetError, Host, Inst, Module};
use std::sync::Arc;
use std::time::Instant;

use glyph_live_api::{HookKind, HostSnapshot, HotHandle, LiveCtx, Text64, WindowPoseInfo};
use glyph_ui::validate_draw_list;

use super::table::{
    HookFn, LastGoodHud, LoadedModule, ModulePolicy, ModuleSourceHistory, ModuleTelemetry,
    ProbedModule,
};
use super::types::{
    hook_spec, LoadAction, LoadVerdict, DEFAULT_ALLOC_CAP_BYTES, DEFAULT_DEADLINE_MS,
    DEFAULT_FRAME_FUEL, DEFAULT_INIT_FUEL, HOOK_SPECS,
};
use crate::live::abi_guard::source_state_abi_digest;

pub(super) const API_DEPS: &[&str] = &["glyph_live_api"];

/// RAII guard ensuring transient modules (such as one-shot `eval_snippet`) always unload.
pub(super) struct UnloadGuard(pub(super) Module);
impl Drop for UnloadGuard {
    fn drop(&mut self) {
        self.0.unload();
    }
}

pub(super) fn latch_fault(
    entry: &mut LoadedModule,
    msg: String,
    pending_faults: &mut Vec<(String, u64, String)>,
) {
    log::warn!(
        "glyph-host live: program '{}' gen {} faulted: {msg}",
        entry.name,
        entry.gen
    );
    entry.telemetry.faulted = true;
    entry.telemetry.last_error = Some(msg.clone());
    pending_faults.push((entry.name.clone(), entry.gen, msg));
}

pub(super) fn refused_verdict(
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

pub(super) fn probe_module(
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

pub(super) fn resolve_inst_for_patch(
    module: Module,
    existing_inst: Option<Inst>,
    probed: &ProbedModule,
) -> Result<Option<Inst>, String> {
    match existing_inst {
        Some(i) if probed.uses_state() => Ok(Some(i)),
        Some(_) => Ok(None),
        None => match probed.init {
            Some(init_fn) => run_init(module, init_fn)
                .map(|(i, _, _)| Some(i))
                .map_err(|err| format!("smoke init failed: {err}")),
            None => Ok(None),
        },
    }
}

pub(super) fn compile_and_smoke(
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
            policy: ModulePolicy::new(priority, activation_seq),
            sources: ModuleSourceHistory::complete(source),
            probed,
            inst,
            telemetry: ModuleTelemetry::new(
                fuel,
                alloc,
                0.0,
                format!("loaded gen={gen} (smoke {fuel} fuel, {alloc} B)"),
            ),
            last_good_hud,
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

pub(super) fn run_smoke(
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

pub(super) fn format_budget_error(err: BudgetError) -> String {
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

pub(super) fn run_init(module: Module, init_fn: fn() -> Inst) -> Result<(Inst, u64, u64), String> {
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

pub(super) fn run_priority(module: Module, priority_fn: fn() -> i32) -> Result<i32, String> {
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

pub(super) fn call_hook(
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
