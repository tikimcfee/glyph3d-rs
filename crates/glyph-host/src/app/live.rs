//! Guest modules of a live Stage: the `live` commands (`ControlCommand::Live`), the kept guests
//! a boot loads, and the events both raise.
//!
//! The runtime is [`crate::live::runtime::LiveRuntime`] and the kept sources are
//! [`crate::live::store::LiveStore`]; this file is what joins them to the ControlPort. Running
//! and kept are two independent facts: `load` and `unload` change what runs, `keep` and `drop`
//! change what the next boot reads, and `list` reports both.
//!
//! A reply has two levels. The transport's `ok` says Stage handled the command; a refused load
//! is a handled command whose verdict carries `ok: false` and the compiler's text. Transport
//! errors are for commands Stage could not act on at all: a bad name, a Stage that is not
//! live, nothing loaded to keep.

use std::collections::BTreeSet;
use std::sync::Arc;

use glyph_live_api::{HookKind, HostSnapshot, LiveEffect};
use glyph_port::{ControlResponse, LiveCommand, WmEvent};
use serde_json::{json, Value};

use super::StageApp;
use crate::live::runtime::{LiveRuntime, LoadAction, StreamStatus, NOT_LIVE_ERROR};
use crate::live::store::LiveStore;
use crate::live::tree;

/// What one `live` command did.
#[derive(Debug, PartialEq)]
pub(super) struct LiveOutcome {
    /// The reply's `result`, or the transport error.
    pub reply: Result<Value, String>,
    /// The guests on screen may have changed.
    pub redraw: bool,
    /// The change, for `SubscribeEvents` clients.
    pub event: Option<WmEvent>,
}

impl LiveOutcome {
    fn refused(why: impl Into<String>) -> Self {
        Self {
            reply: Err(why.into()),
            redraw: false,
            event: None,
        }
    }

    fn answered(reply: Value) -> Self {
        Self {
            reply: Ok(reply),
            redraw: false,
            event: None,
        }
    }
}

/// What a `call` of a resident program came to: the reply's `result`, and emitted effects.
#[derive(Debug, PartialEq)]
pub(super) struct CallOutcome {
    pub reply: Result<Value, String>,
    pub effects: Vec<LiveEffect>,
}

/// `call`: hand `payload` to resident program `name`'s `on_command` (or fallback `on_event`).
/// A program that is not loaded, disabled, muted, has no such hook, or faults is a handled
/// command with `ok: false`.
pub(super) fn run_live_call(
    runtime: &mut LiveRuntime,
    name: &str,
    payload: &str,
    snapshot: Arc<HostSnapshot>,
) -> CallOutcome {
    if !LiveRuntime::is_available() {
        return CallOutcome {
            reply: Err(NOT_LIVE_ERROR.to_owned()),
            effects: Vec::new(),
        };
    }
    match runtime.dispatch_command(name, payload, snapshot) {
        Ok((effects, reply)) => CallOutcome {
            reply: Ok(json!({
                "ok": true,
                "name": name,
                "reply": reply,
                "effects": effects.len(),
            })),
            effects,
        },
        Err(why) => CallOutcome {
            reply: Ok(json!({ "ok": false, "name": name, "error": why })),
            effects: Vec::new(),
        },
    }
}

/// `send`: deliver a 0-frame in-memory IPC message (`EVENT_IPC`) from `"stagectl"` to resident
/// program `name`'s `on_event` hook. Missing/disabled/muted/faulted targets return a handled
/// verdict with `ok: false`.
pub(super) fn run_live_send(
    runtime: &mut LiveRuntime,
    name: &str,
    topic: &str,
    payload: &str,
    snapshot: Arc<HostSnapshot>,
) -> CallOutcome {
    if !LiveRuntime::is_available() {
        return CallOutcome {
            reply: Err(NOT_LIVE_ERROR.to_owned()),
            effects: Vec::new(),
        };
    }
    match runtime.dispatch_event(
        name,
        glyph_live_api::EVENT_IPC,
        "stagectl",
        topic,
        payload,
        snapshot,
    ) {
        Ok((effects, reply)) => CallOutcome {
            reply: Ok(json!({
                "ok": true,
                "name": name,
                "topic": topic,
                "reply": reply,
                "effects": effects.len(),
            })),
            effects,
        },
        Err(why) => CallOutcome {
            reply: Ok(json!({
                "ok": false,
                "name": name,
                "topic": topic,
                "error": why,
            })),
            effects: Vec::new(),
        },
    }
}

/// `eval`: one-shot sandboxed Rust REPL evaluation over `Host<LiveCtx>`. Compile errors,
/// sandbox refusals, and runtime faults return a handled `EvalVerdict` JSON with `ok: false`.
pub(super) fn run_live_eval(
    runtime: &mut LiveRuntime,
    source: &str,
    snapshot: Arc<HostSnapshot>,
) -> CallOutcome {
    if !LiveRuntime::is_available() {
        return CallOutcome {
            reply: Err(NOT_LIVE_ERROR.to_owned()),
            effects: Vec::new(),
        };
    }
    let (verdict, effects) = runtime.eval_snippet(source, snapshot);
    CallOutcome {
        reply: to_json("live eval", &verdict),
        effects,
    }
}

/// Persist `name`'s non-default lifecycle overrides (`enabled`, `muted_hooks`, `priority`) to
/// `live/state.json` when `name` is a kept resident program. Returns `Ok(true)` if kept and
/// written/synced, `Ok(false)` when not kept or no store exists.
fn persist_if_kept(
    runtime: &LiveRuntime,
    store: Option<&LiveStore>,
    name: &str,
) -> Result<bool, String> {
    let Some(store) = store else {
        return Ok(false);
    };
    if !store.is_kept(name) {
        return Ok(false);
    }
    let Some(state) = runtime.state_override_of(name) else {
        return Ok(false);
    };
    store.set_program_state(name, state)?;
    Ok(true)
}

/// Suspend/resume a resident program or mute/unmute one hook on it (preserving `Inst` state),
/// persisting overrides to `live/state.json` when kept.
fn toggle_program(
    runtime: &mut LiveRuntime,
    store: Option<&LiveStore>,
    name: &str,
    hook: Option<&str>,
    enable: bool,
) -> LiveOutcome {
    let (what, hook_name, result) = if let Some(raw_hook) = hook {
        let Some(kind) = HookKind::parse(raw_hook.trim()) else {
            return LiveOutcome::refused(format!("unknown live hook '{raw_hook}'"));
        };
        let muted = !enable;
        let what = if muted { "hook_muted" } else { "hook_unmuted" };
        (
            what,
            Some(kind.as_str()),
            runtime.set_hook_muted(name, kind, muted),
        )
    } else {
        let what = if enable { "enabled" } else { "disabled" };
        (what, None, runtime.set_enabled(name, enable))
    };
    match result {
        Ok(info) => {
            let (persisted, persist_error) = match persist_if_kept(runtime, store, name) {
                Ok(wrote) => (wrote, None),
                Err(why) => {
                    log::warn!("glyph-host: failed saving live state for '{name}': {why}");
                    (false, Some(why))
                }
            };
            let mut reply = json!({
                "ok": true,
                "name": info.name,
                "action": what,
                "hook": hook_name,
                "enabled": info.enabled,
                "gen": info.gen,
                "hooks": info.hooks,
                "muted_hooks": info.muted_hooks,
                "priority": info.priority,
                "world_owner": info.world_owner,
                "arrange_owner": info.arrange_owner,
                "has_state": info.has_state,
                "owners": {
                    "world": runtime.owner_of(HookKind::World),
                    "arrange": runtime.owner_of(HookKind::Arrange),
                },
                "persisted": persisted,
            });
            if let Some(err) = persist_error {
                reply["persist_error"] = json!(err);
            }
            LiveOutcome {
                reply: Ok(reply),
                redraw: true,
                event: changed(name, what, info.gen, None),
            }
        }
        Err(why) => LiveOutcome {
            reply: Ok(json!({
                "ok": false,
                "name": name,
                "action": what,
                "hook": hook_name,
                "error": why,
            })),
            redraw: false,
            event: None,
        },
    }
}

fn changed(name: &str, what: &str, generation: u64, error: Option<String>) -> Option<WmEvent> {
    Some(WmEvent::LiveChanged {
        name: name.to_owned(),
        what: what.to_owned(),
        gen: generation,
        error,
    })
}

/// `value` as JSON, or the error as a transport failure.
fn to_json(what: &str, value: impl serde::Serialize) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| format!("{what} serialize failed: {e}"))
}

const NO_STORE: &str = "this Stage has no config directory, so nothing can be kept";

/// Run one `live` command against `runtime` and `store`.
pub(super) fn run_live_command(
    runtime: &mut LiveRuntime,
    store: Option<&LiveStore>,
    command: LiveCommand,
) -> LiveOutcome {
    if let Err(why) = command.validate() {
        return LiveOutcome::refused(why);
    }
    if command.is_query() {
        return LiveOutcome::answered(live_list(runtime, store));
    }
    if !LiveRuntime::is_available() {
        return LiveOutcome::refused(NOT_LIVE_ERROR);
    }
    match command {
        LiveCommand::Load { name, source, keep } => load(runtime, store, &name, &source, keep),
        LiveCommand::Stream { name, text, done } => {
            let verdict = runtime.stream(&name, &text, done);
            let took = verdict.ok
                && matches!(
                    verdict.status,
                    StreamStatus::Applied | StreamStatus::Reloaded | StreamStatus::Finished
                );
            let event = if took {
                changed(&name, "streamed", verdict.gen, None)
            } else if !verdict.ok {
                changed(&name, "refused", verdict.gen, verdict.error.clone())
            } else {
                None
            };
            LiveOutcome {
                reply: to_json("live stream", &verdict),
                redraw: took,
                event,
            }
        }
        LiveCommand::Unload { name } => {
            let unloaded = runtime.unload(&name);
            LiveOutcome {
                reply: Ok(json!({ "name": name, "unloaded": unloaded })),
                redraw: unloaded,
                event: if unloaded {
                    changed(&name, "unloaded", 0, None)
                } else {
                    None
                },
            }
        }
        LiveCommand::Keep { name } => {
            let Some(source) = runtime.source_of(&name).map(str::to_owned) else {
                return LiveOutcome::refused(format!(
                    "'{name}' is not loaded, so there is nothing to keep"
                ));
            };
            let Some(store) = store else {
                return LiveOutcome::refused(NO_STORE);
            };
            match store.keep(&name, &source) {
                Ok(path) => {
                    if let Err(err) = persist_if_kept(runtime, Some(store), &name) {
                        log::warn!("glyph-host: failed saving live state for '{name}': {err}");
                    }
                    LiveOutcome {
                        reply: Ok(json!({
                            "name": name,
                            "kept": true,
                            "path": path.display().to_string(),
                        })),
                        redraw: false,
                        event: changed(&name, "kept", generation_of(runtime, &name), None),
                    }
                }
                Err(why) => LiveOutcome::refused(why),
            }
        }
        LiveCommand::Drop { name } => {
            let Some(store) = store else {
                return LiveOutcome::refused(NO_STORE);
            };
            match store.drop_kept(&name) {
                Ok(removed) => {
                    let generation = generation_of(runtime, &name);
                    LiveOutcome {
                        reply: Ok(json!({
                            "name": name,
                            "kept": false,
                            "removed": removed,
                            "loaded": runtime.source_of(&name).is_some(),
                        })),
                        redraw: false,
                        event: if removed {
                            changed(&name, "dropped", generation, None)
                        } else {
                            None
                        },
                    }
                }
                Err(why) => LiveOutcome::refused(why),
            }
        }
        LiveCommand::List => LiveOutcome::answered(live_list(runtime, store)),
        LiveCommand::Enable { name, hook } => {
            toggle_program(runtime, store, &name, hook.as_deref(), true)
        }
        LiveCommand::Disable { name, hook } => {
            toggle_program(runtime, store, &name, hook.as_deref(), false)
        }
        // `call`, `eval`, and `send` need `StageApp`'s live snapshot and Phase 2 reconciler;
        // `StageApp::live_reply` handles them before a command reaches here.
        LiveCommand::Call { .. } | LiveCommand::Eval { .. } | LiveCommand::Send { .. } => {
            LiveOutcome::refused("internal error: call/eval/send is answered by live_reply")
        }
        LiveCommand::Patch { path, text, keep } => tree_outcome(&tree::patch(&path, &text, keep)),
        LiveCommand::Revert { path } => tree_outcome(&tree::revert(&path)),
    }
}

/// The reply to a patch of Stage's own source. Relax's verdict on it (what changed, the
/// compiler's reasons) follows from the tree as its own event and in `list`.
fn tree_outcome(reply: &tree::PatchReply) -> LiveOutcome {
    LiveOutcome {
        reply: to_json("live patch", reply),
        redraw: reply.status == tree::PatchStatus::Applied,
        event: None,
    }
}

fn generation_of(runtime: &LiveRuntime, name: &str) -> u64 {
    runtime
        .list()
        .into_iter()
        .find(|m| m.name == name)
        .map_or(0, |m| m.gen)
}

/// `load`: the runtime's verdict, plus `kept` (and `path`, or `keep_error`) when keeping was
/// asked. Only code that was taken is kept, and what is written is the text that runs.
fn load(
    runtime: &mut LiveRuntime,
    store: Option<&LiveStore>,
    name: &str,
    source: &str,
    keep: bool,
) -> LiveOutcome {
    let verdict = runtime.load_or_replace(name, source);
    let what = match verdict.action {
        LoadAction::Loaded => "loaded",
        LoadAction::Patched => "patched",
        LoadAction::Reloaded => "reloaded",
        LoadAction::Refused => "refused",
    };
    let event = changed(name, what, verdict.gen, verdict.error.clone());
    let mut reply = match to_json("live load", &verdict) {
        Ok(reply) => reply,
        Err(why) => return LiveOutcome::refused(why),
    };
    if keep {
        let kept = if verdict.ok {
            let running = runtime.source_of(name).unwrap_or(source);
            store
                .ok_or_else(|| NO_STORE.to_owned())
                .and_then(|store| store.keep(name, running))
        } else {
            Err("the load was refused, so nothing was kept".to_owned())
        };
        match kept {
            Ok(path) => {
                if let Err(err) = persist_if_kept(runtime, store, name) {
                    log::warn!("glyph-host: failed saving live state for '{name}': {err}");
                }
                reply["kept"] = json!(true);
                reply["path"] = json!(path.display().to_string());
            }
            Err(why) => {
                reply["kept"] = json!(false);
                reply["keep_error"] = json!(why);
            }
        }
    }
    LiveOutcome {
        reply: Ok(reply),
        redraw: verdict.ok,
        event,
    }
}

/// `list`: what runs, what is kept, and the tree's last verdicts. Answers on a rustc Stage
/// too, with `live: false` and the kept files it finds.
pub(super) fn live_list(runtime: &LiveRuntime, store: Option<&LiveStore>) -> Value {
    let (kept_names, listing_error) = match store.map(LiveStore::names) {
        Some(Ok(names)) => (names, None),
        Some(Err(why)) => (Vec::new(), Some(why)),
        None => (Vec::new(), None),
    };
    let kept: BTreeSet<&str> = kept_names.iter().map(String::as_str).collect();
    let infos = runtime.list();
    let loaded: BTreeSet<&str> = infos.iter().map(|m| m.name.as_str()).collect();
    let modules: Vec<Value> = infos
        .iter()
        .map(|info| {
            let mut row = serde_json::to_value(info).unwrap_or_else(|_| json!({}));
            let is_kept = kept.contains(info.name.as_str());
            row["kept"] = json!(is_kept);
            if is_kept {
                // A guest loaded again without `keep` runs a text its file does not hold:
                // the next boot would bring the kept one back.
                let on_disk = store.and_then(|s| s.read(&info.name).ok());
                row["kept_current"] = json!(on_disk.as_deref() == runtime.source_of(&info.name));
            }
            row
        })
        .collect();
    let boot_errors = runtime.boot_errors();
    let kept_not_loaded: Vec<Value> = kept_names
        .iter()
        .filter(|name| !loaded.contains(name.as_str()))
        .map(|name| {
            let error = boot_errors
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, why)| why.clone());
            json!({ "name": name, "error": error })
        })
        .collect();
    json!({
        "live": LiveRuntime::is_available(),
        "dir": store.map(|s| s.dir().display().to_string()),
        "dir_error": listing_error,
        "owners": {
            "world": runtime.owner_of(HookKind::World),
            "arrange": runtime.owner_of(HookKind::Arrange),
        },
        "modules": modules,
        "kept_not_loaded": kept_not_loaded,
        "tree": serde_json::to_value(tree::status()).unwrap_or(Value::Null),
    })
}

/// Load every kept guest into `runtime`, in name order, and restore any persisted lifecycle
/// overrides (`enabled`, `muted_hooks`, `priority`) from `live/state.json`. Returns the ones
/// that did not load, each with its reason.
pub(super) fn load_kept(runtime: &mut LiveRuntime, store: &LiveStore) -> Vec<(String, String)> {
    let guests = match store.kept() {
        Ok(guests) => guests,
        Err(why) => return vec![("live".to_owned(), why)],
    };
    let persisted = store.load_state().unwrap_or_default();
    let mut failed = Vec::new();
    for guest in guests {
        let outcome = guest.source.and_then(|source| {
            let verdict = runtime.load_or_replace(&guest.name, &source);
            if verdict.ok {
                if let Some(state) = persisted.programs.get(&guest.name) {
                    runtime.apply_state_override(&guest.name, state);
                }
                Ok(())
            } else {
                Err(verdict
                    .error
                    .unwrap_or_else(|| "the load was refused".to_owned()))
            }
        });
        if let Err(why) = outcome {
            runtime.record_boot_error(&guest.name, why.clone());
            failed.push((guest.name, why));
        }
    }
    failed
}

impl StageApp {
    /// At boot, on a live Stage: warm the sandbox once, then load every kept guest. A guest
    /// that does not load is named in a notice and in `live list`; it never stops the boot.
    pub(super) fn load_kept_live_guests(&mut self) {
        if !LiveRuntime::is_available() {
            return;
        }
        let warm_ms = self.live.warm_up();
        let Some(store) = self.live_store.clone() else {
            log::info!(
                "glyph-host: live guests ready ({warm_ms:.0} ms warm-up, no live directory)"
            );
            return;
        };
        let failed = load_kept(&mut self.live, &store);
        let loaded = self.live.list().len();
        log::info!(
            "glyph-host: live guests ready ({warm_ms:.0} ms warm-up, {loaded} loaded, {} skipped) from {}",
            failed.len(),
            store.dir().display()
        );
        for (name, why) in failed {
            let first = why.lines().next().unwrap_or("").to_owned();
            self.diagnostics.record_action_error(
                "live",
                format!("live guest '{name}' was skipped"),
                format!("kept live guest '{name}' did not load: {first}"),
            );
        }
        if loaded > 0 {
            self.screens.mark_redraw_all();
        }
    }

    /// Persist `name`'s `enabled`/`muted_hooks`/`priority` overrides to `live/state.json`
    /// whenever `name` is a kept resident program.
    pub(super) fn persist_live_program_state(&self, name: &str) {
        if let Err(err) = persist_if_kept(&self.live, self.live_store.as_ref(), name) {
            log::warn!("glyph-host: failed saving live state for '{name}': {err}");
        }
    }

    /// `Live { command }`. The flag is `true` when the reply needs a redraw.
    pub(super) fn live_reply(&mut self, id: u64, command: LiveCommand) -> (ControlResponse, bool) {
        match &command {
            LiveCommand::Call { name, payload } => {
                if let Err(why) = command.validate() {
                    return (ControlResponse::err(id, why), false);
                }
                let snap = self.build_live_snapshot(None, 0.0);
                let outcome = run_live_call(&mut self.live, name, payload, snap);
                let faulted = self.flush_live_fault_events();
                let asked = !outcome.effects.is_empty();
                let summary = self.reconcile_live_effects(vec![(name.clone(), outcome.effects)]);
                return match outcome.reply {
                    // The program ran: its state, and so what it draws, may have changed.
                    Ok(mut result) => {
                        result["applied_effects"] = json!(summary.applied_effects);
                        if summary.ipc_delivered > 0 {
                            result["ipc_delivered"] = json!(summary.ipc_delivered);
                        }
                        if summary.passes > 0 {
                            result["passes"] = json!(summary.passes);
                        }
                        if summary.capped {
                            result["capped"] = json!(true);
                        }
                        let ok_flag = result.get("ok").and_then(Value::as_bool) == Some(true);
                        (
                            ControlResponse::ok(id, result),
                            ok_flag || faulted || summary.need_redraw,
                        )
                    }
                    Err(why) => (
                        ControlResponse::err(id, why),
                        asked || faulted || summary.need_redraw,
                    ),
                };
            }
            LiveCommand::Send {
                name,
                topic,
                payload,
            } => {
                if let Err(why) = command.validate() {
                    return (ControlResponse::err(id, why), false);
                }
                let snap = self.build_live_snapshot(None, 0.0);
                let outcome = run_live_send(&mut self.live, name, topic, payload, snap);
                let faulted = self.flush_live_fault_events();
                let asked = !outcome.effects.is_empty();
                let summary = self.reconcile_live_effects(vec![(name.clone(), outcome.effects)]);
                return match outcome.reply {
                    Ok(mut result) => {
                        result["applied_effects"] = json!(summary.applied_effects);
                        result["ipc_delivered"] = json!(summary.ipc_delivered);
                        result["passes"] = json!(summary.passes);
                        if summary.capped {
                            result["capped"] = json!(true);
                        }
                        let ok_flag = result.get("ok").and_then(Value::as_bool) == Some(true);
                        (
                            ControlResponse::ok(id, result),
                            ok_flag || faulted || summary.need_redraw,
                        )
                    }
                    Err(why) => (
                        ControlResponse::err(id, why),
                        asked || faulted || summary.need_redraw,
                    ),
                };
            }
            LiveCommand::Eval { source } => {
                if let Err(why) = command.validate() {
                    return (ControlResponse::err(id, why), false);
                }
                let snap = self.build_live_snapshot(None, 0.0);
                let outcome = run_live_eval(&mut self.live, source, snap);
                let asked = !outcome.effects.is_empty();
                let summary =
                    self.reconcile_live_effects(vec![("<eval>".to_owned(), outcome.effects)]);
                return match outcome.reply {
                    Ok(mut result) => {
                        result["applied_effects"] = json!(summary.applied_effects);
                        result["ipc_delivered"] = json!(summary.ipc_delivered);
                        result["passes"] = json!(summary.passes);
                        if summary.capped {
                            result["capped"] = json!(true);
                        }
                        (ControlResponse::ok(id, result), summary.need_redraw)
                    }
                    Err(why) => (ControlResponse::err(id, why), asked || summary.need_redraw),
                };
            }
            _ => {}
        }
        let is_list = matches!(command, LiveCommand::List);
        let mut outcome = run_live_command(&mut self.live, self.live_store.as_ref(), command);
        if is_list {
            if let Ok(Value::Object(ref mut map)) = outcome.reply {
                map.insert("isolated".to_owned(), json!(self.opts.isolated));
                map.insert(
                    "config_path".to_owned(),
                    json!(self.config_path.as_ref().map(|p| p.display().to_string())),
                );
                map.insert(
                    "live_dir".to_owned(),
                    json!(self
                        .live_store
                        .as_ref()
                        .map(|s| s.dir().display().to_string())),
                );
            }
        }
        if !self.live.has_active_hook(HookKind::World) {
            self.world_field.clear_active();
        }
        if let (Some(event), Some(server)) = (&outcome.event, self.control_server.as_ref()) {
            server.broadcast_event(event);
        }
        let response = match outcome.reply {
            Ok(result) => ControlResponse::ok(id, result),
            Err(why) => ControlResponse::err(id, why),
        };
        (response, outcome.redraw)
    }

    /// Tell `SubscribeEvents` clients about guests whose frame calls faulted since the last
    /// call. `true` when there was one, so the caller draws the marked guest.
    pub(super) fn flush_live_fault_events(&mut self) -> bool {
        let faults = self.live.take_fault_events();
        if faults.is_empty() {
            return false;
        }
        for (name, generation, why) in faults {
            log::warn!("glyph-host: live guest '{name}' (gen {generation}) faulted: {why}");
            if let Some(server) = self.control_server.as_ref() {
                server.broadcast_event(&WmEvent::LiveChanged {
                    name,
                    what: "faulted".to_owned(),
                    gen: generation,
                    error: Some(why),
                });
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::live::store::LIVE_DIR_NAME;

    /// A private scratch directory, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "glyph-app-live-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            local_sock::ensure_private_dir(&dir, "test scratch").expect("scratch dir");
            Self(dir)
        }

        fn store(&self) -> LiveStore {
            LiveStore::new(self.0.join(LIVE_DIR_NAME))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn load_cmd(name: &str, source: &str, keep: bool) -> LiveCommand {
        LiveCommand::Load {
            name: name.to_owned(),
            source: source.to_owned(),
            keep,
        }
    }

    #[test]
    fn a_bad_name_is_refused_before_anything_runs() {
        let mut runtime = LiveRuntime::new();
        let outcome = run_live_command(
            &mut runtime,
            None,
            load_cmd("../x", "pub fn hud() {}", true),
        );
        let why = outcome.reply.expect_err("a bad name must not be handled");
        assert!(why.contains("invalid live name"), "{why}");
        assert_eq!(outcome.event, None);
        assert!(!outcome.redraw);
    }

    #[cfg(not(relax))]
    #[test]
    fn a_rustc_stage_says_it_is_not_live_and_still_lists() {
        let scratch = Scratch::new("rustc");
        let store = scratch.store();
        store.keep("clock", "pub fn hud() {}\n").expect("keep");
        let mut runtime = LiveRuntime::new();
        for command in [
            load_cmd("clock", "pub fn hud() {}", false),
            LiveCommand::Stream {
                name: "clock".to_owned(),
                text: "pub fn".to_owned(),
                done: false,
            },
            LiveCommand::Unload {
                name: "clock".to_owned(),
            },
            LiveCommand::Keep {
                name: "clock".to_owned(),
            },
            LiveCommand::Drop {
                name: "clock".to_owned(),
            },
            LiveCommand::Patch {
                path: "crates/glyph-ui/src/theme.rs".to_owned(),
                text: "pub fn x() {}".to_owned(),
                keep: true,
            },
            LiveCommand::Revert {
                path: "crates/glyph-ui/src/theme.rs".to_owned(),
            },
            LiveCommand::Enable {
                name: "clock".to_owned(),
                hook: None,
            },
            LiveCommand::Disable {
                name: "clock".to_owned(),
                hook: Some("hud".to_owned()),
            },
            LiveCommand::Eval {
                source: "live::reply(h, \"ok\");".to_owned(),
            },
            LiveCommand::Send {
                name: "clock".to_owned(),
                topic: "ping".to_owned(),
                payload: "hello".to_owned(),
            },
        ] {
            // (a call is answered by `run_live_call`, below)
            let outcome = run_live_command(&mut runtime, Some(&store), command.clone());
            assert_eq!(outcome.reply, Err(NOT_LIVE_ERROR.to_owned()), "{command:?}");
            assert_eq!(outcome.event, None);
        }
        assert!(
            store.is_kept("clock"),
            "a refused drop must not remove the file"
        );

        let listed = run_live_command(&mut runtime, Some(&store), LiveCommand::List);
        let list = listed.reply.expect("list always answers");
        assert_eq!(list["live"], json!(false));
        assert_eq!(list["dir"], json!(store.dir().display().to_string()));
        assert_eq!(list["modules"], json!([]));
        assert_eq!(
            list["kept_not_loaded"],
            json!([{ "name": "clock", "error": null }])
        );
        assert_eq!(list["tree"]["live"], json!(false));
    }

    #[cfg(not(relax))]
    #[test]
    fn a_rustc_boot_loads_nothing_and_names_each_kept_guest() {
        let scratch = Scratch::new("rustc-boot");
        let store = scratch.store();
        store
            .keep("arc", "pub fn arrange() {}\n")
            .expect("keep arc");
        store
            .keep("clock", "pub fn hud() {}\n")
            .expect("keep clock");
        let mut runtime = LiveRuntime::new();
        let failed = load_kept(&mut runtime, &store);
        let names: Vec<&str> = failed.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["arc", "clock"]);
        assert!(failed.iter().all(|(_, why)| why == NOT_LIVE_ERROR));
        let list = live_list(&runtime, Some(&store));
        assert_eq!(
            list["kept_not_loaded"],
            json!([
                { "name": "arc", "error": NOT_LIVE_ERROR },
                { "name": "clock", "error": NOT_LIVE_ERROR },
            ])
        );
    }

    #[cfg(not(relax))]
    #[test]
    fn a_rustc_stage_answers_call_eval_and_send_not_live() {
        let mut runtime = LiveRuntime::new();
        let snap = Arc::new(HostSnapshot::default());
        let outcome = run_live_call(&mut runtime, "arc", "widen", Arc::clone(&snap));
        assert_eq!(outcome.reply, Err(NOT_LIVE_ERROR.to_owned()));
        assert!(outcome.effects.is_empty());

        let eval = run_live_eval(&mut runtime, "live::reply(h, \"hi\");", Arc::clone(&snap));
        assert_eq!(eval.reply, Err(NOT_LIVE_ERROR.to_owned()));
        assert!(eval.effects.is_empty());

        let send = run_live_send(&mut runtime, "arc", "ping", "hi", snap);
        assert_eq!(send.reply, Err(NOT_LIVE_ERROR.to_owned()));
        assert!(send.effects.is_empty());
    }

    #[test]
    fn glyph_port_hook_validation_matches_hook_kind_parse() {
        for kind in HookKind::ALL {
            assert_eq!(
                glyph_port::validate_live_hook(kind.as_str()),
                Ok(()),
                "missing HookKind::{kind:?} ({})",
                kind.as_str()
            );
        }
        for &alias in glyph_port::VALID_LIVE_HOOKS {
            assert!(
                HookKind::parse(alias).is_some(),
                "VALID_LIVE_HOOKS contains '{alias}' which HookKind::parse rejects"
            );
        }
        for bad in ["", "bogus", "HUD", "on_hud"] {
            assert!(glyph_port::validate_live_hook(bad).is_err());
            assert!(HookKind::parse(bad).is_none());
        }
    }

    #[cfg(not(relax))]
    #[test]
    fn control_port_validates_new_live_commands_before_not_live() {
        use glyph_port::{ControlCommand, ControlRequest};

        let dir = crate::app::control::tests::private_dir("ctl-live-validate");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let send_cmd = |app: &mut StageApp, command: LiveCommand| {
            app.handle_control_request(&ControlRequest {
                id: 1,
                command: ControlCommand::Live { command },
            })
        };

        // Invalid arguments fail validation rather than reporting NOT_LIVE_ERROR.
        let (resp, mutated) = send_cmd(
            &mut app,
            LiveCommand::Disable {
                name: "arc".to_owned(),
                hook: Some("bogus".to_owned()),
            },
        );
        assert!(!resp.ok && !mutated);
        assert!(resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains("unknown live hook"));

        let (resp, mutated) = send_cmd(
            &mut app,
            LiveCommand::Eval {
                source: "   ".to_owned(),
            },
        );
        assert!(!resp.ok && !mutated);
        assert!(resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains("must not be empty"));

        let (resp, mutated) = send_cmd(
            &mut app,
            LiveCommand::Send {
                name: "procman".to_owned(),
                topic: "   ".to_owned(),
                payload: String::new(),
            },
        );
        assert!(!resp.ok && !mutated);
        assert!(resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains("empty IPC topic"));

        // Valid commands reach the runtime and report NOT_LIVE_ERROR under rustc.
        for cmd in [
            LiveCommand::Enable {
                name: "arc".to_owned(),
                hook: None,
            },
            LiveCommand::Disable {
                name: "arc".to_owned(),
                hook: Some("arrange".to_owned()),
            },
            LiveCommand::Eval {
                source: "live::redraw(h);".to_owned(),
            },
            LiveCommand::Send {
                name: "arc".to_owned(),
                topic: "ping".to_owned(),
                payload: "hi".to_owned(),
            },
        ] {
            let (resp, mutated) = send_cmd(&mut app, cmd.clone());
            assert!(!resp.ok && !mutated, "{cmd:?}");
            assert_eq!(resp.error.as_deref(), Some(NOT_LIVE_ERROR), "{cmd:?}");
        }
    }

    #[cfg(relax)]
    use crate::live::runtime::lock_relax_test;

    #[cfg(relax)]
    #[test]
    fn a_call_reaches_the_guests_on_event_and_brings_back_its_reply_and_effects() {
        let _guard = lock_relax_test();
        const ECHO: &str = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn on_event(h: Host<LiveCtx>) {
    let kind = live::event_kind(h);
    let pay = live::event_payload(h);
    live::reply(h, &format!("kind {kind}: {}", pay.as_str()));
    live::notice(h, "called", [1.0, 1.0, 1.0, 1.0]);
}
"#;
        let mut runtime = LiveRuntime::new();
        let _ = runtime.warm_up();
        let loaded = run_live_command(&mut runtime, None, load_cmd("echo", ECHO, false));
        let verdict = loaded.reply.expect("load");
        assert_eq!(verdict["ok"], json!(true), "{verdict}");

        let snap = Arc::new(HostSnapshot::default());
        let outcome = run_live_call(&mut runtime, "echo", "widen --by 2", Arc::clone(&snap));
        let reply = outcome.reply.expect("a call is a handled command");
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(
            reply["reply"],
            json!(format!(
                "kind {}: widen --by 2",
                glyph_live_api::EVENT_COMMAND
            ))
        );
        // Reply + Notice = 2 effects.
        assert_eq!(reply["effects"], json!(2));
        assert_eq!(outcome.effects.len(), 2);

        // A guest that is not loaded is a handled command that failed.
        let missing = run_live_call(&mut runtime, "ghost", "x", snap);
        let reply = missing.reply.expect("handled");
        assert_eq!(reply["ok"], json!(false));
        assert!(reply["error"].as_str().is_some());
        assert!(missing.effects.is_empty());
        assert!(runtime.unload("echo"));
    }

    #[test]
    fn list_without_a_store_has_no_directory() {
        let runtime = LiveRuntime::new();
        let list = live_list(&runtime, None);
        assert_eq!(list["dir"], Value::Null);
        assert_eq!(list["kept_not_loaded"], json!([]));
    }

    #[cfg(relax)]
    const CLOCK_V1: &str = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 20.0, 40.0, 200.0, 48.0);
    live::canvas_text(h, 10.0, 14.0, "CLOCK V1", 14.0, [1.0, 1.0, 1.0, 1.0]);
}
"#;

    #[cfg(relax)]
    #[test]
    fn a_live_stage_loads_keeps_boots_and_drops() {
        let _guard = lock_relax_test();
        let scratch = Scratch::new("relax");
        let store = scratch.store();
        let mut runtime = LiveRuntime::new();
        let _ = runtime.warm_up();

        // load --keep: taken, mounted on `hud`, written to the live directory.
        let outcome = run_live_command(
            &mut runtime,
            Some(&store),
            load_cmd("clock", CLOCK_V1, true),
        );
        let verdict = outcome.reply.expect("load is handled");
        assert_eq!(verdict["ok"], json!(true), "{verdict}");
        assert_eq!(verdict["action"], json!("loaded"));
        assert_eq!(verdict["hooks"], json!(["hud"]));
        assert_eq!(verdict["kept"], json!(true));
        assert!(outcome.redraw);
        assert!(matches!(
            outcome.event,
            Some(WmEvent::LiveChanged { ref what, .. }) if what == "loaded"
        ));
        assert_eq!(
            store.kept().expect("kept")[0].source,
            Ok(CLOCK_V1.to_owned())
        );

        // A type error is a handled command with a refused verdict; nothing is kept from it.
        let bad = CLOCK_V1.replace("14.0, [1.0", "true, [1.0");
        let outcome = run_live_command(&mut runtime, Some(&store), load_cmd("clock", &bad, true));
        let verdict = outcome.reply.expect("a refusal is still handled");
        assert_eq!(verdict["ok"], json!(false));
        assert_eq!(verdict["action"], json!("refused"));
        assert_eq!(verdict["kept"], json!(false));
        assert!(
            verdict["error"]
                .as_str()
                .is_some_and(|e| e.contains("E0308")),
            "{verdict}"
        );
        assert!(!outcome.redraw);
        assert_eq!(
            store.kept().expect("kept")[0].source,
            Ok(CLOCK_V1.to_owned())
        );
        assert_eq!(runtime.source_of("clock"), Some(CLOCK_V1));

        // list: loaded and kept.
        let list = live_list(&runtime, Some(&store));
        assert_eq!(list["live"], json!(true));
        assert_eq!(list["modules"][0]["name"], json!("clock"));
        assert_eq!(list["modules"][0]["kept"], json!(true));
        assert_eq!(list["modules"][0]["kept_current"], json!(true));
        assert_eq!(list["kept_not_loaded"], json!([]));

        // A newer text loaded without `keep` runs, and the list says the file is behind it.
        let v2 = CLOCK_V1.replace("CLOCK V1", "CLOCK V2");
        let outcome = run_live_command(&mut runtime, Some(&store), load_cmd("clock", &v2, false));
        assert_eq!(outcome.reply.expect("load v2")["ok"], json!(true));
        let list = live_list(&runtime, Some(&store));
        assert_eq!(list["modules"][0]["kept"], json!(true));
        assert_eq!(list["modules"][0]["kept_current"], json!(false));
        // Loading the kept text again puts the two back in step.
        let outcome = run_live_command(
            &mut runtime,
            Some(&store),
            load_cmd("clock", CLOCK_V1, false),
        );
        assert_eq!(outcome.reply.expect("load v1")["ok"], json!(true));
        let list = live_list(&runtime, Some(&store));
        assert_eq!(list["modules"][0]["kept_current"], json!(true));

        // A fresh runtime is a fresh boot: the kept guest comes back from the directory alone.
        let mut booted = LiveRuntime::new();
        assert_eq!(load_kept(&mut booted, &store), Vec::new());
        assert_eq!(booted.source_of("clock"), Some(CLOCK_V1));
        let pass = booted.run_huds(Arc::new(HostSnapshot::default()));
        assert_eq!(pass.cards.len(), 1);
        assert_eq!(pass.cards[0].draw_list.texts[0].text, "CLOCK V1");

        // Persisted disabled override in `live/state.json` restores on boot (zero HUD rendered).
        store
            .set_program_state(
                "clock",
                crate::live::store::ProgramStateOverride {
                    enabled: false,
                    muted_hooks: vec!["hud".to_owned()],
                    priority: 0,
                },
            )
            .expect("persist override");
        let mut booted_paused = LiveRuntime::new();
        assert_eq!(load_kept(&mut booted_paused, &store), Vec::new());
        assert!(!booted_paused.info_of("clock").unwrap().enabled);
        assert!(booted_paused
            .run_huds(Arc::new(HostSnapshot::default()))
            .cards
            .is_empty());
        assert!(booted_paused.unload("clock"));

        // drop: the file goes, the guest keeps running until it is unloaded.
        let drop = LiveCommand::Drop {
            name: "clock".to_owned(),
        };
        let outcome = run_live_command(&mut booted, Some(&store), drop);
        let reply = outcome.reply.expect("drop");
        assert_eq!(reply["removed"], json!(true));
        assert_eq!(reply["loaded"], json!(true));
        assert!(!store.is_kept("clock"));
        let unload = LiveCommand::Unload {
            name: "clock".to_owned(),
        };
        let outcome = run_live_command(&mut booted, Some(&store), unload);
        assert_eq!(outcome.reply.expect("unload")["unloaded"], json!(true));

        // The boot after the drop finds nothing.
        let mut after = LiveRuntime::new();
        assert_eq!(load_kept(&mut after, &store), Vec::new());
        assert!(after.list().is_empty());
        assert!(runtime.unload("clock"));
    }

    #[cfg(relax)]
    #[test]
    fn a_kept_guest_that_no_longer_compiles_is_skipped_and_named() {
        let _guard = lock_relax_test();
        let scratch = Scratch::new("relax-boot-error");
        let store = scratch.store();
        store.keep("good", CLOCK_V1).expect("keep good");
        store
            .keep("broken", "pub fn hud() -> u32 { \"no\" }\n")
            .expect("keep broken");
        let mut runtime = LiveRuntime::new();
        let _ = runtime.warm_up();
        let failed = load_kept(&mut runtime, &store);
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].0, "broken");
        let list = live_list(&runtime, Some(&store));
        assert_eq!(list["modules"][0]["name"], json!("good"));
        assert_eq!(list["kept_not_loaded"][0]["name"], json!("broken"));
        assert!(list["kept_not_loaded"][0]["error"].as_str().is_some());
        assert!(runtime.unload("good"));
    }

    #[cfg(relax)]
    #[test]
    fn keep_needs_a_loaded_guest_and_stream_reports_its_parts() {
        let _guard = lock_relax_test();
        let scratch = Scratch::new("relax-stream");
        let store = scratch.store();
        let mut runtime = LiveRuntime::new();
        let _ = runtime.warm_up();

        let keep = LiveCommand::Keep {
            name: "ghost".to_owned(),
        };
        let why = run_live_command(&mut runtime, Some(&store), keep)
            .reply
            .expect_err("nothing is loaded");
        assert!(why.contains("not loaded"), "{why}");

        let cut = CLOCK_V1.find("CLOCK V1").expect("marker");
        let part = LiveCommand::Stream {
            name: "ticker".to_owned(),
            text: CLOCK_V1[..cut].to_owned(),
            done: false,
        };
        let outcome = run_live_command(&mut runtime, Some(&store), part);
        assert_eq!(outcome.reply.expect("part")["ok"], json!(true));
        let done = LiveCommand::Stream {
            name: "ticker".to_owned(),
            text: CLOCK_V1.to_owned(),
            done: true,
        };
        let outcome = run_live_command(&mut runtime, Some(&store), done);
        let verdict = outcome.reply.expect("final");
        assert_eq!(verdict["ok"], json!(true), "{verdict}");
        assert_eq!(verdict["status"], json!("finished"));
        assert!(outcome.redraw);

        let keep = LiveCommand::Keep {
            name: "ticker".to_owned(),
        };
        let reply = run_live_command(&mut runtime, Some(&store), keep)
            .reply
            .expect("keep");
        assert_eq!(reply["kept"], json!(true));
        assert_eq!(
            store.kept().expect("kept")[0].source,
            Ok(CLOCK_V1.to_owned())
        );
        assert!(runtime.unload("ticker"));
    }

    #[cfg(relax)]
    #[test]
    fn enable_disable_and_hook_mute_preserve_inst_and_persist_state() {
        let _guard = lock_relax_test();
        const STATEFUL: &str = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub struct State { pub count: u32 }
pub fn init() -> Box<State> { Box::new(State { count: 7 }) }
pub fn on_command(state: &mut State, h: Host<LiveCtx>) {
    state.count += 1;
    live::reply(h, &format!("count={}", state.count));
}
pub fn arrange(_state: &mut State, h: Host<LiveCtx>) {
    live::pose_set_window(h, 0, 0.0, 0.0, 42.0, 0.0, 0.0, 1.0, 1.0);
}
pub fn hud(state: &mut State, h: Host<LiveCtx>) {
    live::canvas_card(h, 10.0, 10.0, 120.0, 32.0);
    live::canvas_text(h, 8.0, 8.0, &format!("C={}", state.count), 12.0, [1.0; 4]);
}
"#;
        let scratch = Scratch::new("relax-toggle");
        let store = scratch.store();
        let mut runtime = LiveRuntime::new();
        let _ = runtime.warm_up();

        // Load & keep the stateful program.
        let loaded = run_live_command(
            &mut runtime,
            Some(&store),
            load_cmd("counter", STATEFUL, true),
        );
        let loaded_val = loaded.reply.expect("load");
        assert_eq!(loaded_val["ok"], json!(true), "{loaded_val}");
        let snap = Arc::new(HostSnapshot::default());

        // Bump Inst state: 7 -> 8.
        let called = run_live_call(&mut runtime, "counter", "bump", Arc::clone(&snap));
        assert_eq!(called.reply.expect("call")["reply"], json!("count=8"));

        // Disable whole program: redraws immediately, persists to live/state.json, clears owner & HUD.
        let disabled = run_live_command(
            &mut runtime,
            Some(&store),
            LiveCommand::Disable {
                name: "counter".to_owned(),
                hook: None,
            },
        );
        let reply = disabled.reply.expect("disable");
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(reply["action"], json!("disabled"));
        assert_eq!(reply["enabled"], json!(false));
        assert_eq!(reply["has_state"], json!(true));
        assert_eq!(reply["arrange_owner"], json!(false));
        assert_eq!(reply["persisted"], json!(true));
        assert!(disabled.redraw);
        assert!(matches!(
            disabled.event,
            Some(WmEvent::LiveChanged { ref what, .. }) if what == "disabled"
        ));
        assert!(runtime.run_huds(Arc::clone(&snap)).cards.is_empty());
        assert_eq!(runtime.owner_of(HookKind::Arrange), None);
        let saved = store.load_state().expect("load state.json");
        assert!(!saved.programs["counter"].enabled);

        // Re-enable whole program: Inst counter is STILL 8 (0 recompile, 0 state loss!), state.json cleaned up.
        let enabled = run_live_command(
            &mut runtime,
            Some(&store),
            LiveCommand::Enable {
                name: "counter".to_owned(),
                hook: None,
            },
        );
        let reply = enabled.reply.expect("enable");
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(reply["action"], json!("enabled"));
        assert_eq!(reply["enabled"], json!(true));
        assert_eq!(reply["arrange_owner"], json!(true));
        assert_eq!(reply["persisted"], json!(true));
        assert!(
            !store.state_path().exists(),
            "default state prunes state.json"
        );

        let cards = runtime.run_huds(Arc::clone(&snap)).cards;
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].draw_list.texts[0].text, "C=8");

        // Mute only `hud`: HUD vanishes, `arrange` stays owned & active, override persisted.
        let muted = run_live_command(
            &mut runtime,
            Some(&store),
            LiveCommand::Disable {
                name: "counter".to_owned(),
                hook: Some("hud".to_owned()),
            },
        );
        let reply = muted.reply.expect("mute hud");
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(reply["action"], json!("hook_muted"));
        assert_eq!(reply["hook"], json!("hud"));
        assert_eq!(reply["muted_hooks"], json!(["hud"]));
        assert_eq!(reply["arrange_owner"], json!(true));
        assert!(runtime.run_huds(Arc::clone(&snap)).cards.is_empty());
        assert_eq!(
            runtime.owner_of(HookKind::Arrange).as_deref(),
            Some("counter")
        );
        assert_eq!(
            store.load_state().expect("state").programs["counter"].muted_hooks,
            vec!["hud".to_owned()]
        );

        // Unmute `hud`: HUD comes back with preserved `C=8` state.
        let unmuted = run_live_command(
            &mut runtime,
            Some(&store),
            LiveCommand::Enable {
                name: "counter".to_owned(),
                hook: Some("hud".to_owned()),
            },
        );
        let reply = unmuted.reply.expect("unmute hud");
        assert_eq!(reply["ok"], json!(true));
        assert_eq!(reply["action"], json!("hook_unmuted"));
        assert_eq!(reply["muted_hooks"], json!([]));
        let cards = runtime.run_huds(snap).cards;
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].draw_list.texts[0].text, "C=8");

        // Missing program returns handled verdict with ok: false.
        let missing = run_live_command(
            &mut runtime,
            Some(&store),
            LiveCommand::Enable {
                name: "ghost".to_owned(),
                hook: None,
            },
        );
        let reply = missing.reply.expect("handled missing");
        assert_eq!(reply["ok"], json!(false));
        assert!(reply["error"].as_str().is_some());
        assert!(!missing.redraw);
        assert!(runtime.unload("counter"));
    }

    #[cfg(relax)]
    #[test]
    fn control_port_eval_executes_snippet_reconciles_effects_and_refuses_adversarial() {
        let _guard = lock_relax_test();
        use glyph_port::{ControlCommand, ControlRequest};
        use glyph_wm::CameraProjection;

        let dir = crate::app::control::tests::private_dir("ctl-live-eval");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let _ = app.live.warm_up();
        assert_eq!(app.wm.projection, CameraProjection::Ortho);

        let req = ControlRequest {
            id: 21,
            command: ControlCommand::Live {
                command: LiveCommand::Eval {
                    source: r#"
                        let n = live::program_count(h);
                        live::toggle_perspective(h);
                        live::reply(h, &format!("progs={n}"));
                    "#
                    .to_owned(),
                },
            },
        };
        let (resp, mutated) = app.handle_control_request(&req);
        assert!(resp.ok, "{resp:?}");
        assert!(mutated, "TogglePerspective effect must trigger redraw");
        let result = resp.result.expect("eval result");
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["reply"], json!("progs=0"));
        assert_eq!(result["applied_effects"], json!(2));
        assert_eq!(result["ipc_delivered"], json!(0));
        assert!(result["compile_ms"].as_f64().is_some_and(|v| v >= 0.0));
        assert!(result["run_ms"].as_f64().is_some_and(|v| v >= 0.0));
        assert_eq!(
            app.wm.projection,
            CameraProjection::Perspective,
            "Phase 2 micro-drain must apply eval's TogglePerspective immediately"
        );

        // Adversarial snippet (`unsafe`) is refused cleanly with ok: false and zero side effects.
        let bad_req = ControlRequest {
            id: 22,
            command: ControlCommand::Live {
                command: LiveCommand::Eval {
                    source: "unsafe { let p = 0usize as *const u8; let _ = *p; }".to_owned(),
                },
            },
        };
        let (resp, mutated) = app.handle_control_request(&bad_req);
        assert!(resp.ok, "compile/sandbox refusal is a handled command");
        assert!(!mutated);
        let result = resp.result.expect("refused eval result");
        assert_eq!(result["ok"], json!(false), "{result}");
        assert!(result["error"].as_str().is_some());
        assert_eq!(result["applied_effects"], json!(0));
        assert_eq!(app.wm.projection, CameraProjection::Perspective);
    }

    #[cfg(relax)]
    #[test]
    fn control_port_send_delivers_zero_frame_ipc_and_disable_tears_down_world() {
        let _guard = lock_relax_test();
        use glyph_port::{ControlCommand, ControlRequest};
        use glyph_wm::CameraProjection;

        const ALPHA: &str = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_IPC};
pub struct State { pub seen: u32 }
pub fn init() -> Box<State> { Box::new(State { seen: 0 }) }
pub fn on_event(state: &mut State, h: Host<LiveCtx>) {
    if live::event_kind(h) == EVENT_IPC {
        state.seen += 1;
        let sender = live::event_sender(h);
        let topic = live::event_topic(h);
        let pay = live::event_payload(h);
        live::reply(h, &format!("alpha#{}: {}:{} from {}", state.seen, topic.as_str(), pay.as_str(), sender.as_str()));
        live::send_message(h, "beta", "relay", pay.as_str());
    }
}
"#;
        const BETA: &str = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_IPC};
pub fn on_event(h: Host<LiveCtx>) {
    if live::event_kind(h) == EVENT_IPC && live::event_topic(h).as_str() == "relay" {
        live::toggle_perspective(h);
        live::notice(h, "beta relayed", [0.4, 0.9, 0.6, 1.0]);
    }
}
"#;
        const WORLD_PROG: &str = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn world(h: Host<LiveCtx>) {
    live::world_clear(h, 0.05, 0.06, 0.09, 1.0);
    live::world_set_revision(h, 1);
    live::world_block(h, "hello", "HELLO WORLD", 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, [1.0; 4]);
}
"#;
        let dir = crate::app::control::tests::private_dir("ctl-live-send");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let _ = app.live.warm_up();
        let send_live = |app: &mut StageApp, command: LiveCommand| {
            app.handle_control_request(&ControlRequest {
                id: 30,
                command: ControlCommand::Live { command },
            })
        };

        let alpha_v = send_live(&mut app, load_cmd("alpha", ALPHA, false))
            .0
            .result
            .unwrap();
        assert_eq!(alpha_v["ok"], json!(true), "{alpha_v}");
        let beta_v = send_live(&mut app, load_cmd("beta", BETA, false))
            .0
            .result
            .unwrap();
        assert_eq!(beta_v["ok"], json!(true), "{beta_v}");
        let wprog_v = send_live(&mut app, load_cmd("wprog", WORLD_PROG, false))
            .0
            .result
            .unwrap();
        assert_eq!(wprog_v["ok"], json!(true), "{wprog_v}");
        assert_eq!(app.wm.projection, CameraProjection::Ortho);

        // Send IPC to `alpha` -> `alpha` replies & chains IPC to `beta` -> `beta` toggles perspective
        // in the exact same ControlPort call (0-frame Phase 2 micro-drain!).
        let (resp, mutated) = send_live(
            &mut app,
            LiveCommand::Send {
                name: "alpha".to_owned(),
                topic: "ping".to_owned(),
                payload: "hello".to_owned(),
            },
        );
        assert!(resp.ok && mutated, "{resp:?}");
        let result = resp.result.expect("send result");
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["topic"], json!("ping"));
        assert_eq!(result["reply"], json!("alpha#1: ping:hello from stagectl"));
        assert_eq!(result["ipc_delivered"], json!(1));
        assert!(result["passes"].as_u64().unwrap_or(0) >= 2);
        assert!(result["applied_effects"].as_u64().unwrap_or(0) >= 4);
        assert_eq!(
            app.wm.projection,
            CameraProjection::Perspective,
            "chained IPC to beta must reconcile within the same frame"
        );

        // Build the real 3D world scene via Phase 3b, focus it, then disable `wprog` and verify
        // immediate 0-frame teardown of `world_field` active state and keyboard focus.
        let out_id = *app.wm.outputs.keys().next().expect("test output");
        let snap = app.build_live_snapshot(Some(out_id), 0.0);
        assert!(app.sync_live_world(out_id, Some(snap)));
        assert!(app.world_field.is_active());
        app.world_field.set_focused(true);
        assert!(app.world_field.is_keyboard_focused());
        let (resp, mutated) = send_live(
            &mut app,
            LiveCommand::Disable {
                name: "wprog".to_owned(),
                hook: None,
            },
        );
        assert!(resp.ok && mutated);
        assert_eq!(resp.result.unwrap()["world_owner"], json!(false));
        assert!(!app.live.has_active_hook(HookKind::World));
        assert!(!app.world_field.is_active());
        assert!(!app.world_field.is_keyboard_focused());

        // Sending IPC to a disabled program returns a handled verdict with ok: false.
        let _ = send_live(
            &mut app,
            LiveCommand::Disable {
                name: "alpha".to_owned(),
                hook: None,
            },
        );
        let (resp, _) = send_live(
            &mut app,
            LiveCommand::Send {
                name: "alpha".to_owned(),
                topic: "ping".to_owned(),
                payload: "again".to_owned(),
            },
        );
        assert!(resp.ok);
        let result = resp.result.expect("disabled send");
        assert_eq!(result["ok"], json!(false));
        assert!(result["error"]
            .as_str()
            .is_some_and(|e| e.contains("disabled")));

        assert!(app.live.unload("alpha"));
        assert!(app.live.unload("beta"));
        assert!(app.live.unload("wprog"));
    }
}
