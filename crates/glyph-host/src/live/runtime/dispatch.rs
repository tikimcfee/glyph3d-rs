//! Per-phase resident hook dispatch (`on_tick`, `on_event`, `on_command`, `arrange`, `world`,
//! `hud`) and transient one-shot `eval_snippet` execution (`cfg(relax)`).
#![cfg(relax)]

use std::relax::{guard, Budget, Host, Module};
use std::sync::Arc;
use std::time::Instant;

use glyph_live_api::{
    HookKind, HostSnapshot, LiveCtx, LiveEffect, EVENT_COMMAND, EVENT_HIT, EVENT_IPC,
};
use glyph_ui::validate_draw_list;

use super::sandbox::{call_hook, format_budget_error, latch_fault, UnloadGuard, API_DEPS};
use super::table::{Inner, LastGoodHud};
use super::types::{
    wrap_eval_snippet, ArrangePassOutput, EvalVerdict, HudPassOutput, RenderedLiveHud,
    WorldPassOutput, DEFAULT_ALLOC_CAP_BYTES, DEFAULT_DEADLINE_MS, DEFAULT_FRAME_FUEL,
};

impl Inner {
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
                    entry.telemetry.record_call(HookKind::Tick, fuel, alloc);
                    any_wants_tick |= ctx.wants_tick;
                    if !ctx.effects.is_empty() {
                        effects.push((entry.name.clone(), ctx.effects));
                    }
                }
                Err((msg, fuel, alloc)) => {
                    entry.telemetry.last_fuel = fuel;
                    entry.telemetry.last_alloc_bytes = alloc;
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
        if !entry.policy.enabled {
            return Err(format!("live program '{name}' is disabled"));
        }
        if entry.telemetry.faulted {
            return Err(format!(
                "live program '{name}' is faulted: {}",
                entry
                    .telemetry
                    .last_error
                    .as_deref()
                    .unwrap_or("unknown error")
            ));
        }
        if entry.policy.muted_hooks.contains(&HookKind::Event) {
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
                entry.telemetry.record_call(HookKind::Event, fuel, alloc);
                let kind_tag = match kind {
                    EVENT_HIT => "HIT",
                    EVENT_IPC => "IPC",
                    EVENT_COMMAND => "CMD",
                    _ => "EVT",
                };
                let short_pay: String = payload.chars().take(28).collect();
                entry.telemetry.push_trace(format!(
                    "on_event({kind_tag}, {topic}:{short_pay:?}) -> {} fx, {fuel} fuel",
                    ctx.effects.len()
                ));
                Ok((ctx.effects, ctx.reply))
            }
            Err((msg, fuel, alloc)) => {
                entry.telemetry.last_fuel = fuel;
                entry.telemetry.last_alloc_bytes = alloc;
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
        if !entry.policy.enabled {
            return Err(format!("live program '{name}' is disabled"));
        }
        if entry.telemetry.faulted {
            return Err(format!(
                "live program '{name}' is faulted: {}",
                entry
                    .telemetry
                    .last_error
                    .as_deref()
                    .unwrap_or("unknown error")
            ));
        }
        if entry.policy.muted_hooks.contains(&HookKind::Command) {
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
                entry.telemetry.record_call(HookKind::Command, fuel, alloc);
                let short_pay: String = payload.chars().take(28).collect();
                entry.telemetry.push_trace(format!(
                    "on_command({short_pay:?}) -> {} fx, {fuel} fuel",
                    ctx.effects.len()
                ));
                Ok((ctx.effects, ctx.reply))
            }
            Err((msg, fuel, alloc)) => {
                entry.telemetry.last_fuel = fuel;
                entry.telemetry.last_alloc_bytes = alloc;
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
                entry.telemetry.record_call(HookKind::Arrange, fuel, alloc);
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
                entry.telemetry.last_fuel = fuel;
                entry.telemetry.last_alloc_bytes = alloc;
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
                entry.telemetry.record_call(HookKind::World, fuel, alloc);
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
                entry.telemetry.last_fuel = fuel;
                entry.telemetry.last_alloc_bytes = alloc;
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
            if !entry.policy.enabled || entry.policy.muted_hooks.contains(&HookKind::Hud) {
                continue;
            }
            let Some(&hud_fn) = entry.probed.hooks.get(&HookKind::Hud) else {
                continue;
            };
            if entry.telemetry.faulted {
                if let Some(card) = entry.faulted_hud_card() {
                    out.cards.push(card);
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
                    entry.telemetry.record_call(HookKind::Hud, fuel, alloc);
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
                            if let Some(card) = entry.faulted_hud_card() {
                                out.cards.push(card);
                            }
                        }
                    }
                }
                Err((msg, fuel, alloc)) => {
                    entry.telemetry.last_fuel = fuel;
                    entry.telemetry.last_alloc_bytes = alloc;
                    latch_fault(entry, format!("hud failed: {msg}"), pending_faults);
                    if let Some(card) = entry.faulted_hud_card() {
                        out.cards.push(card);
                    }
                }
            }
        }
        out
    }
}
