//! The wall's `wall.agent.*`, `wall.task.*`, `wall.fleet.*` and stream verbs: decoding
//! a verb line, parsing and validating a fleet action against the live model, and the
//! [`WallAgents`] entry points that run them.

use std::collections::HashSet;

use agent_manager_core::commands::{
    agent_offers as manager_agent_offers, backup as manager_backup,
    decide_answer as manager_decide_answer, friction_resolve as manager_friction_resolve,
    practice_edit as manager_practice_edit,
    practice_proposal_answer as manager_practice_proposal_answer,
    practice_propose as manager_practice_propose, prune as manager_prune,
    prune_dry_run as manager_prune_dry_run, task_block as manager_task_block,
    task_claim as manager_task_claim, task_release as manager_task_release,
    task_update_state as manager_task_update_state, track as manager_track,
    untrack_confirm as manager_untrack_confirm, Action, Command, Offer as ManagerOffer,
};
use agent_manager_core::sessions::SessionLine;
use agent_manager_core::{SessionState, Slice, View};
use serde_json::json;
use wall_core::bus::is_bus_target;
use wall_core::commands::{
    AgentBulkExpandResult, AgentEarlierResult, AgentJumpResult, AgentToggleEventResult,
    PRACTICE_ANSWER_ACTIONS, PRACTICE_ANSWER_USAGE, PRACTICE_EDIT_USAGE, PRACTICE_PROPOSE_USAGE,
};
use wall_core::router::{
    decode_call_invocation, is_dd_tail_verb, redact_relay_secrets, split_before_double_dash,
    split_first_verb_word, split_friction_resolve_raw, tokenize_whitespace_line, CommandReply,
    SplitDoubleDashError,
};
use wall_core::wall::{ScreenLookup, Wall};

use super::host::WallHostAdapter;
use super::projection::local_host_of;
use super::worker::{ControlReplyGuard, WorkerCmd};
use super::WallAgents;

impl WallAgents {
    /// `wall.agent.form open beside <id>` with the terminal's working directory appended, when
    /// termd knows it and the line names none: the form starts a new agent in that folder. The
    /// wall knows an agent's folder from the bus; a shell's only this host knows.
    fn with_terminal_folder<'l>(&self, line: &'l str) -> std::borrow::Cow<'l, str> {
        let Ok(tokens) = tokenize_whitespace_line(line) else {
            return line.into();
        };
        match tokens.as_slice() {
            [verb, open, beside, id]
                if verb == "wall.agent.form" && open == "open" && beside == "beside" =>
            {
                match self
                    .live_meta
                    .get(id)
                    .map(|m| m.pwd.trim())
                    .filter(|p| !p.is_empty())
                {
                    Some(pwd) => {
                        let mut parts = tokens.clone();
                        parts.push(pwd.to_owned());
                        wall_core::router::format_verb_line(&parts).into()
                    }
                    None => line.into(),
                }
            }
            _ => line.into(),
        }
    }

    /// Ask the bus to start the agent a person asked for on the wall (`wall.agent.new`,
    /// [`wall_core::model::WallEffect::SpawnAgent`]). Its terminal arrives as every new
    /// agent's does; a refusal reaches [`Wall::agent_spawn_failed`].
    pub fn spawn_agent(&mut self, wall: &mut Wall, request: wall_core::new_agent::NewAgentRequest) {
        let opt = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        let wire = agent_wire::SpawnRequest {
            name: request.name.clone(),
            host: opt(&request.host),
            backend: request.harness.clone(),
            model: opt(&request.model),
            effort: opt(&request.effort),
            cwd: opt(&request.dir),
            task_id: opt(&request.task),
            message: opt(&request.message),
        };
        let label = format!("new agent {}", request.name);
        let built = match agent_manager_core::manager_spawn(&wire) {
            ManagerOffer::Ready(cmd) => {
                BuiltFleetAction::from_command(label, &cmd, vec![Slice::Agents])
            }
            ManagerOffer::Off(why) => Err(why),
        };
        match built {
            Ok(mut built) => {
                built.spawn_of = Some((request.name, request.host));
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.commands.push_back(WorkerCmd::RunBuilt {
                    built: Box::new(built),
                });
                cvar.notify_one();
            }
            Err(why) => wall.agent_spawn_failed(&request.name, &request.host, &why),
        }
    }

    /// Execute a verb line, handling fleet action verbs (`wall.agent.{approve,deny,resume,revive,cleanup}`,
    /// `wall.task.{claim,update,done}`, `wall.decision.answer`, `wall.friction.resolve`,
    /// `wall.fleet.{backup,prune,untrack,track}`), stream-backed `wall.agent.*` verbs (`expand`,
    /// `collapse`, `show`, `jump`, `earlier`) against [`AgentViews`](wall_core::agent_views::AgentViews), and forwarding all other
    /// verbs to `wall`, then pumping any resulting state/effect transitions immediately.
    ///
    /// Non-blocking for UI callers: validated fleet actions run on a background thread and report
    /// their final outcome via `wall.notify` and `wall.fleet_data().last_action_output`.
    pub fn run_verb(&mut self, wall: &mut Wall, line: &str) -> CommandReply {
        let folder_line = self.with_terminal_folder(line);
        let line: &str = &folder_line;
        let mut no_reply = None;
        if let FleetVerbDispatch::Immediate(reply) =
            self.try_run_fleet_action_verb(wall, line, &mut no_reply)
        {
            return reply;
        }
        if let Some(reply) = self.try_run_stream_verb(wall, line) {
            let now = wall.now_ms();
            let _ = self.pump(wall, now);
            return reply;
        }
        self.note_bus_verb(line);
        let reply = wall.run(line);
        let now = wall.now_ms();
        let _ = self.pump(wall, now);
        reply
    }

    /// Execute a verb line with live [`ScreenLookup`] access without blocking the caller (for UI
    /// panel verbs dispatched on the main thread).
    pub fn run_verb_with_screens(
        &mut self,
        wall: &mut Wall,
        line: &str,
        screens: &dyn ScreenLookup,
    ) -> CommandReply {
        let folder_line = self.with_terminal_folder(line);
        let line: &str = &folder_line;
        let mut no_reply = None;
        if let FleetVerbDispatch::Immediate(reply) =
            self.try_run_fleet_action_verb(wall, line, &mut no_reply)
        {
            return reply;
        }
        if let Some(reply) = self.try_run_stream_verb(wall, line) {
            let now = wall.now_ms();
            let _ = self.pump(wall, now);
            return reply;
        }
        self.note_bus_verb(line);
        let reply = wall.run_with_screens(line, screens);
        let now = wall.now_ms();
        let _ = self.pump(wall, now);
        reply
    }

    /// Execute a verb line from the local control socket (`wallctl` / `app.rs::serve_control`),
    /// delivering the real [`CommandReply`] through `on_reply` (`A2`).
    ///
    /// Synchronous verbs and validation refusals answer immediately; fleet actions (including
    /// idle on-demand reads) defer `on_reply` to the dedicated action thread so `wallctl` waits
    /// for and receives the real outcome (read error, validation refusal, or CLI exit) without
    /// blocking the window thread or the `wall-agents-worker` thread.
    pub fn run_control_verb_with_screens(
        &mut self,
        wall: &mut Wall,
        line: &str,
        screens: &dyn ScreenLookup,
        on_reply: impl FnOnce(CommandReply) + Send + 'static,
    ) {
        let mut guard = Some(ControlReplyGuard::new(on_reply));
        match self.try_run_fleet_action_verb(wall, line, &mut guard) {
            FleetVerbDispatch::Deferred => return,
            FleetVerbDispatch::Immediate(reply) => {
                if let Some(g) = guard.take() {
                    g.send(reply);
                }
                return;
            }
            FleetVerbDispatch::NotHandled => {}
        }
        if let Some(reply) = self.try_run_stream_verb(wall, line) {
            let now = wall.now_ms();
            let _ = self.pump(wall, now);
            if let Some(g) = guard.take() {
                g.send(reply);
            }
            return;
        }
        self.note_bus_verb(line);
        let reply = wall.run_with_screens(line, screens);
        let now = wall.now_ms();
        let _ = self.pump(wall, now);
        if let Some(g) = guard.take() {
            g.send(reply);
        }
    }

    /// Test helper mirroring `wallctl`: dispatches via [`Self::run_control_verb_with_screens`]
    /// and waits on the control-reply channel (off the worker thread) for the real outcome.
    #[cfg(test)]
    pub(crate) fn run_control_verb_blocking(
        &mut self,
        wall: &mut Wall,
        line: &str,
    ) -> CommandReply {
        let (tx, rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
        let lookup = wall_core::wall::screen_lookup(|_| None);
        self.run_control_verb_with_screens(wall, line, &lookup, move |r| {
            let _ = tx.send(r);
        });
        rx.recv()
            .expect("control verb reply channel must always deliver a CommandReply")
    }

    // ── egui panel integration (`#[cfg(feature = "egui-ui")]`) ───────────────

    fn note_bus_verb(&mut self, line: &str) {
        let Ok(decoded) = decode_verb_line(line) else {
            return;
        };
        let words = decoded.words();
        let head = words.first().map_or("", String::as_str);
        let sub = words.get(1).map_or("", String::as_str);
        if matches!(head, "wall.bus" | "wall.attach")
            || (head == "wall" && matches!(sub, "bus" | "attach"))
        {
            self.bus_requested = true;
        }
    }

    /// First-class `wall.*` fleet/agent/task/decision/friction action verbs (replacing the
    /// retired `wall.agent.manage` and `MANAGE_ACTIONS` — zero aliases).
    ///
    /// Decodes `call <b64>` bundles first, validates every action against the live
    /// `agent-manager-core` [`View`] via `agent_manager_core::commands::*` (or performs one
    /// bounded on-demand read when idle/stale), and hands the action to its dedicated thread.
    /// When `control_reply` is `Some`, the reply is deferred to that thread so `wallctl` hears
    /// the real outcome without blocking the window or worker thread (`A2`).
    fn try_run_fleet_action_verb(
        &mut self,
        wall: &mut Wall,
        line: &str,
        control_reply: &mut Option<ControlReplyGuard>,
    ) -> FleetVerbDispatch {
        let decoded = match decode_verb_line(line) {
            Ok(d) => d,
            Err(err) => return FleetVerbDispatch::Immediate(CommandReply::err(err)),
        };
        let Some((canonical, head_len)) = match_fleet_action_verb(decoded.words()) else {
            return FleetVerbDispatch::NotHandled;
        };

        let raw_after_verb = match &decoded {
            DecodedVerb::Argv(_) => None,
            DecodedVerb::RawLine { raw, .. } => Some(skip_verb_words(raw, head_len)),
        };
        let args = &decoded.words()[head_len..];

        let parsed = match parse_fleet_action(canonical, args, raw_after_verb) {
            Ok(p) => p,
            Err(err) => return FleetVerbDispatch::Immediate(CommandReply::err(err)),
        };

        let (view_opt, view_healthy, work_stale, loaded_slices) = {
            let state = self.feed_state.lock().expect("feed state mutex poisoned");
            (
                state.view.clone(),
                state.view_healthy,
                state.work_stale,
                state.loaded_slices.clone(),
            )
        };

        let needed = parsed.needed_slices();
        let live_ready = view_opt.is_some()
            && view_healthy
            && (!parsed.needs_fresh_work() || !work_stale)
            && needed.iter().all(|s| loaded_slices.contains(s));

        if live_ready {
            let validation = ActionValidationContext {
                view: view_opt.as_ref(),
                view_healthy,
                work_stale,
                loaded_slices: &loaded_slices,
            };
            let built = match validate_parsed_fleet_action(&parsed, &validation) {
                Ok(v) => v,
                Err(err) => return FleetVerbDispatch::Immediate(CommandReply::err(err)),
            };
            if built.clears_prune_preview {
                wall.set_fleet_prune_preview(None);
            }
            let deferred = control_reply.take();
            let is_deferred = deferred.is_some();
            let label = built.label.clone();
            {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.commands.push_back(WorkerCmd::RunAction {
                    parsed: Box::new(parsed),
                    built: Some(Box::new(built)),
                    reply: deferred,
                });
                cvar.notify_one();
            }
            return if is_deferred {
                FleetVerbDispatch::Deferred
            } else {
                FleetVerbDispatch::Immediate(CommandReply::ok(format!("{label}: asked"), None))
            };
        }

        // V1 + A4: When panels are closed (idle) or the verb's slices are unloaded/stale, read just
        // those slices from the bus once, validate, and run it if allowed. Only clear
        // an existing UI prune preview when `clears_prune_preview()` is true (not for plain
        // `wallctl wall.fleet.prune <days> --dry-run`).
        if parsed.clears_prune_preview() {
            wall.set_fleet_prune_preview(None);
        }
        let label = parsed.human_label();
        let deferred = control_reply.take();
        let is_deferred = deferred.is_some();
        {
            let (lock, cvar) = &*self.control;
            let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
            ctrl.commands.push_back(WorkerCmd::RunAction {
                parsed: Box::new(parsed),
                built: None,
                reply: deferred,
            });
            cvar.notify_one();
        }
        if is_deferred {
            FleetVerbDispatch::Deferred
        } else {
            FleetVerbDispatch::Immediate(CommandReply::ok(format!("{label}: asked"), None))
        }
    }

    fn try_run_stream_verb(&mut self, wall: &Wall, line: &str) -> Option<CommandReply> {
        let Ok(decoded) = decode_verb_line(line) else {
            return None;
        };
        let words = decoded.words();
        let first = words.first()?.as_str();
        let (canonical, args): (&str, &[String]) = match first {
            "wall.agent.expand"
            | "wall.agent.collapse"
            | "wall.agent.show"
            | "wall.agent.jump"
            | "wall.agent.earlier" => (first, &words[1..]),
            "wall" if words.get(1).map(String::as_str) == Some("agent") => {
                match words.get(2).map(String::as_str) {
                    Some("expand") => ("wall.agent.expand", &words[3..]),
                    Some("collapse") => ("wall.agent.collapse", &words[3..]),
                    Some("show") => ("wall.agent.show", &words[3..]),
                    Some("jump") => ("wall.agent.jump", &words[3..]),
                    Some("earlier") => ("wall.agent.earlier", &words[3..]),
                    _ => return None,
                }
            }
            _ => return None,
        };

        let result: Result<CommandReply, String> = (|| {
            let Some(id) = args.first().filter(|s| !s.is_empty()) else {
                return Err("name a terminal".to_string());
            };
            if wall.terminal(id).is_none() {
                return Err(format!("no terminal '{id}'"));
            }
            let host = WallHostAdapter {
                wall,
                live_meta: &self.live_meta,
            };
            match canonical {
                "wall.agent.expand" | "wall.agent.collapse" => {
                    let expand = canonical == "wall.agent.expand";
                    let cats = args.get(1..).unwrap_or(&[]);
                    let out = self.views.set_bulk_expanded(&host, id, expand, cats)?;
                    let word = if expand { "expanded" } else { "collapsed" };
                    let payload = AgentBulkExpandResult {
                        changed: out.changed,
                    };
                    Ok(CommandReply::ok(
                        format!("{word} {} event(s) on {id}", out.changed),
                        Some(json!(payload)),
                    ))
                }
                "wall.agent.show" => {
                    let event_id = args.get(1).map_or("", String::as_str);
                    let how = args.get(2).map_or("toggle", String::as_str);
                    if how == "full" {
                        self.views.toggle_event(&host, id, event_id, "on")?;
                        self.views.show_full_body(&host, id, event_id)?;
                        return Ok(CommandReply::ok(
                            format!("expanded full body of {event_id} on {id}"),
                            Some(json!({
                                "id": id,
                                "eventId": event_id,
                                "expanded": true,
                                "full": true,
                            })),
                        ));
                    }
                    if !matches!(how, "toggle" | "on" | "off") {
                        return Err(format!("show takes toggle|on|off|full, not '{how}'"));
                    }
                    let out = self.views.toggle_event(&host, id, event_id, how)?;
                    let word = if out.expanded {
                        "expanded"
                    } else {
                        "collapsed"
                    };
                    let payload = AgentToggleEventResult {
                        event_id: out.event_id,
                        expanded: out.expanded,
                    };
                    Ok(CommandReply::ok(
                        format!("{word} {event_id} on {id}"),
                        Some(json!(payload)),
                    ))
                }
                "wall.agent.jump" => {
                    let target = args.get(1).map_or("live", String::as_str);
                    let out = self.views.jump(&host, id, target)?;
                    let event_id_str = out.event_id.clone().unwrap_or_default();
                    let msg = if out.live {
                        format!("{id} scrolled to live")
                    } else {
                        format!("{id} jumped to {event_id_str} (offset {})", out.offset)
                    };
                    let payload = AgentJumpResult {
                        live: out.live,
                        event_id: event_id_str,
                        offset: usize::try_from(out.offset).unwrap_or(usize::MAX),
                    };
                    Ok(CommandReply::ok(msg, Some(json!(payload))))
                }
                "wall.agent.earlier" => {
                    let ticket = self.views.request_load_earlier(&host, id)?;
                    let queued = usize::from(ticket.until.is_some());
                    let payload = AgentEarlierResult { loaded: queued };
                    let msg = if ticket.until.is_some() {
                        format!("loading earlier events on {id}")
                    } else {
                        format!("loaded 0 earlier event(s) on {id}")
                    };
                    Ok(CommandReply::ok(msg, Some(json!(payload))))
                }
                _ => unreachable!("matched canonical stream verb above"),
            }
        })();

        Some(match result {
            Ok(reply) => reply,
            Err(msg) => CommandReply::err(redact_relay_secrets(&msg)),
        })
    }
}

/// Decoded representation of a verb invocation before fleet/stream dispatch.
#[derive(Debug)]
enum DecodedVerb {
    /// Came from a `call <b64>` bundle (unwrapped up to 3 levels); each element is an exact argv
    /// item with no extra quote stripping.
    Argv(Vec<String>),
    /// Came from a raw command line string; preserves the raw line so verbatim tails after `--`
    /// (e.g. `wall.decision.answer <id> [--option <key>] -- <verbatim text>`) keep quotes,
    /// backslashes, whitespace, and leading `-` intact.
    RawLine { words: Vec<String>, raw: String },
}

impl DecodedVerb {
    fn words(&self) -> &[String] {
        match self {
            Self::Argv(v) => v,
            Self::RawLine { words, .. } => words,
        }
    }
}

/// Decode a verb line, unwrapping a single `call <b64>` bundle so fleet and stream verbs work
/// identically whether sent as a plain line or as a `call` bundle. Matches `CommandRouter`'s
/// rule: nested `call`-in-`call` is NOT unwrapped (left for `CommandRouter` to refuse with
/// `"ERR: call cannot wrap call"`).
///
/// Rejects an unclosed `"` with `Err("unclosed quote")`, except inside the raw verbatim prose
/// tail of `wall.decision.answer` (after `--`, with prefix options before `--` still checked by
/// [`split_before_double_dash`]) and `wall.friction.resolve` (after `<id>` or `<id> --`, with
/// `<id>` still checked by [`split_first_verb_word`]).
fn decode_verb_line(line: &str) -> Result<DecodedVerb, String> {
    let words = match tokenize_whitespace_line(line.trim()) {
        Ok(words) => words,
        Err(err) => {
            // Peel up to 3 leading verb words from the untrimmed `line` using real quote rules so
            // an unclosed quote inside the verb name still fails loud, a quoted verb head like
            // `"wall.friction.resolve" 14 fixed 5" pipe` is recognised, and trailing spaces in a
            // verbatim tail are preserved identically to the `Ok` path.
            let mut head_words = Vec::with_capacity(3);
            let mut rest = line;
            let mut after_head = [""; 3];
            for slot in &mut after_head {
                match split_first_verb_word(rest) {
                    Ok(Some((w, next_rest))) => {
                        head_words.push(w);
                        *slot = next_rest;
                        rest = next_rest;
                    }
                    _ => break,
                }
            }
            if let Some((canonical, head_len)) = match_fleet_action_verb(&head_words) {
                let after_verb = after_head[head_len - 1];
                if is_dd_tail_verb(canonical) {
                    if let Ok((pre, tail)) = split_before_double_dash(after_verb) {
                        let mut words = head_words[..head_len].to_vec();
                        words.extend(pre);
                        words.push("--".to_string());
                        words.push(tail.to_string());
                        return Ok(DecodedVerb::RawLine {
                            words,
                            raw: line.to_string(),
                        });
                    }
                } else if canonical == "wall.friction.resolve" {
                    if let Ok(Some((id, had_dd, tail))) = split_friction_resolve_raw(after_verb) {
                        let mut words = head_words[..head_len].to_vec();
                        words.push(id);
                        if had_dd {
                            words.push("--".to_string());
                        }
                        if !tail.is_empty() {
                            words.push(tail.to_string());
                        }
                        return Ok(DecodedVerb::RawLine {
                            words,
                            raw: line.to_string(),
                        });
                    }
                }
            }
            return Err(err);
        }
    };
    if words.len() == 2 && words[0].eq_ignore_ascii_case("call") {
        if let Some(cur) = decode_call_invocation(&words[1]) {
            if !cur
                .first()
                .is_some_and(|head| head.eq_ignore_ascii_case("call"))
            {
                return Ok(DecodedVerb::Argv(cur));
            }
        }
    }
    Ok(DecodedVerb::RawLine {
        words,
        raw: line.to_string(),
    })
}

fn match_fleet_action_verb(words: &[String]) -> Option<(&'static str, usize)> {
    let first = words.first()?.as_str();
    match first {
        "wall.agent.approve" => Some(("wall.agent.approve", 1)),
        "wall.agent.deny" => Some(("wall.agent.deny", 1)),
        "wall.agent.resume" => Some(("wall.agent.resume", 1)),
        "wall.agent.revive" => Some(("wall.agent.revive", 1)),
        "wall.agent.cleanup" => Some(("wall.agent.cleanup", 1)),
        "wall.task.claim" => Some(("wall.task.claim", 1)),
        "wall.task.update" => Some(("wall.task.update", 1)),
        "wall.task.done" => Some(("wall.task.done", 1)),
        "wall.decision.answer" => Some(("wall.decision.answer", 1)),
        "wall.friction.resolve" => Some(("wall.friction.resolve", 1)),
        "wall.practice.edit" => Some(("wall.practice.edit", 1)),
        "wall.practice.propose" => Some(("wall.practice.propose", 1)),
        "wall.practice.answer" => Some(("wall.practice.answer", 1)),
        "wall.fleet.backup" => Some(("wall.fleet.backup", 1)),
        "wall.fleet.prune" => Some(("wall.fleet.prune", 1)),
        "wall.fleet.untrack" => Some(("wall.fleet.untrack", 1)),
        "wall.fleet.track" => Some(("wall.fleet.track", 1)),
        "wall" => match (
            words.get(1).map(String::as_str),
            words.get(2).map(String::as_str),
        ) {
            (Some("agent"), Some("approve")) => Some(("wall.agent.approve", 3)),
            (Some("agent"), Some("deny")) => Some(("wall.agent.deny", 3)),
            (Some("agent"), Some("resume")) => Some(("wall.agent.resume", 3)),
            (Some("agent"), Some("revive")) => Some(("wall.agent.revive", 3)),
            (Some("agent"), Some("cleanup")) => Some(("wall.agent.cleanup", 3)),
            (Some("task"), Some("claim")) => Some(("wall.task.claim", 3)),
            (Some("task"), Some("update")) => Some(("wall.task.update", 3)),
            (Some("task"), Some("done")) => Some(("wall.task.done", 3)),
            (Some("decision"), Some("answer")) => Some(("wall.decision.answer", 3)),
            (Some("friction"), Some("resolve")) => Some(("wall.friction.resolve", 3)),
            (Some("practice"), Some("edit")) => Some(("wall.practice.edit", 3)),
            (Some("practice"), Some("propose")) => Some(("wall.practice.propose", 3)),
            (Some("practice"), Some("answer")) => Some(("wall.practice.answer", 3)),
            (Some("fleet"), Some("backup")) => Some(("wall.fleet.backup", 3)),
            (Some("fleet"), Some("prune")) => Some(("wall.fleet.prune", 3)),
            (Some("fleet"), Some("untrack")) => Some(("wall.fleet.untrack", 3)),
            (Some("fleet"), Some("track")) => Some(("wall.fleet.track", 3)),
            _ => None,
        },
        _ => None,
    }
}

/// Skip `count` tokens from `raw` using the same quoting rules as [`tokenize_whitespace_line`] and
/// return the exact untouched remainder slice.
fn skip_verb_words(raw: &str, count: usize) -> &str {
    if count == 0 {
        return raw;
    }
    let mut skipped = 0usize;
    let mut in_word = false;
    let mut in_quote = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            in_word = true;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            in_word = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            in_word = true;
            continue;
        }
        if ch.is_whitespace() && !in_quote {
            if in_word {
                skipped += 1;
                in_word = false;
                if skipped == count {
                    return &raw[idx..];
                }
            }
            continue;
        }
        in_word = true;
    }
    ""
}

fn split_double_dash_decision_message(err: SplitDoubleDashError) -> String {
    match err {
        SplitDoubleDashError::MissingDelimiter => {
            "usage: wall.decision.answer <id> [--option <key>] -- <verbatim text...>".to_string()
        }
        SplitDoubleDashError::UnclosedQuote => "unclosed quote".to_string(),
    }
}

enum FleetVerbDispatch {
    NotHandled,
    Immediate(CommandReply),
    Deferred,
}

/// Syntactically parsed first-class fleet/agent/task/decision/friction action, independent of
/// whether validation runs against an already-loaded live [`View`] or an on-demand bounded read.
#[derive(Clone, Debug)]
pub(crate) enum ParsedFleetAction {
    AgentApproveDeny {
        verb: &'static str,
        sub: &'static str,
        target: String,
        expect: Option<String>,
    },
    AgentLifecycle {
        verb: &'static str,
        sub: &'static str,
        target: String,
    },
    TaskClaim {
        id: String,
        as_owner: Option<String>,
    },
    TaskUpdate {
        id: String,
        state: Option<String>,
        release: bool,
        unblock: bool,
        block_reason: Option<String>,
        note: Option<String>,
    },
    TaskDone {
        id: String,
        note: Option<String>,
    },
    DecisionAnswer {
        id: String,
        option: String,
        verbatim_text: String,
    },
    FrictionResolve {
        id: u64,
        note: String,
    },
    PracticeEdit {
        path: String,
        content: String,
        why: String,
        base_blob: String,
        proposal: i64,
    },
    PracticePropose {
        path: String,
        what: String,
        why: String,
        base_blob: String,
    },
    PracticeAnswer {
        id: i64,
        action: String,
        note: String,
    },
    FleetBackup,
    FleetPrune {
        days: u32,
        dry_run: bool,
        ui_preview: bool,
    },
    FleetUntrack {
        force: bool,
        keys: Vec<String>,
    },
    FleetTrack {
        keys: Vec<String>,
    },
}

impl ParsedFleetAction {
    pub(crate) fn needed_slices(&self) -> Vec<Slice> {
        match self {
            Self::AgentApproveDeny { .. }
            | Self::AgentLifecycle { .. }
            | Self::FleetBackup
            | Self::FleetPrune { .. } => vec![Slice::Agents],
            Self::TaskClaim { .. } | Self::TaskUpdate { .. } | Self::TaskDone { .. } => {
                vec![Slice::Tasks, Slice::Decisions]
            }
            Self::DecisionAnswer { .. } => vec![Slice::Decisions],
            Self::FrictionResolve { .. } => vec![Slice::Friction],
            Self::PracticeEdit { .. }
            | Self::PracticePropose { .. }
            | Self::PracticeAnswer { .. } => {
                vec![Slice::Practice]
            }
            Self::FleetUntrack { .. } | Self::FleetTrack { .. } => vec![Slice::Sessions],
        }
    }

    fn needs_fresh_work(&self) -> bool {
        matches!(
            self,
            Self::TaskClaim { .. }
                | Self::TaskUpdate { .. }
                | Self::TaskDone { .. }
                | Self::DecisionAnswer { .. }
        )
    }

    pub(crate) fn human_label(&self) -> String {
        match self {
            Self::AgentApproveDeny { sub, target, .. }
            | Self::AgentLifecycle { sub, target, .. } => format!("agent {sub} {target}"),
            Self::TaskClaim { id, .. } => format!("task claim {id}"),
            Self::TaskUpdate {
                id,
                block_reason: Some(_),
                ..
            } => format!("task block {id}"),
            Self::TaskUpdate { id, .. } => format!("task update {id}"),
            Self::TaskDone { id, .. } => format!("task done {id}"),
            Self::DecisionAnswer { id, .. } => format!("stage decision answer {id}"),
            Self::FrictionResolve { id, .. } => format!("friction resolve #{id}"),
            Self::PracticeEdit { path, .. } => format!("practice edit {path}"),
            Self::PracticePropose { path, .. } => format!("practice propose {path}"),
            Self::PracticeAnswer { id, action, .. } => format!("practice {action} #{id}"),
            Self::FleetBackup => "manage backup".to_string(),
            Self::FleetPrune {
                days,
                dry_run: true,
                ..
            } => format!("manage prune >{days}d (dry-run)"),
            Self::FleetPrune {
                days,
                dry_run: false,
                ..
            } => format!("manage prune >{days}d"),
            Self::FleetUntrack { keys, .. } => format!("untrack {} session(s)", keys.len()),
            Self::FleetTrack { keys } => format!("track {} session(s)", keys.len()),
        }
    }

    pub(crate) fn prune_preview_days(&self) -> Option<u32> {
        match self {
            Self::FleetPrune {
                days,
                dry_run: true,
                ui_preview: true,
            } => Some(*days),
            _ => None,
        }
    }

    fn clears_prune_preview(&self) -> bool {
        matches!(
            self,
            Self::FleetPrune { dry_run: false, .. }
                | Self::FleetPrune {
                    dry_run: true,
                    ui_preview: true,
                    ..
                }
        )
    }
}

pub(crate) struct ActionValidationContext<'a> {
    pub(crate) view: Option<&'a View>,
    pub(crate) view_healthy: bool,
    pub(crate) work_stale: bool,
    pub(crate) loaded_slices: &'a HashSet<Slice>,
}

/// A validated fleet action: what to ask the bus, and what to refresh after.
#[derive(Debug)]
pub(crate) struct BuiltFleetAction {
    pub(crate) label: String,
    pub(crate) action: Action,
    pub(crate) refresh_slices: Vec<Slice>,
    /// Set ONLY for UI-initiated `--dry-run --preview` (never for plain CLI `--dry-run`).
    pub(crate) prune_preview_days: Option<u32>,
    clears_prune_preview: bool,
    /// The agent (name, host; `""` for this one) a spawn asks for: a refusal reaches
    /// [`Wall::agent_spawn_failed`], which drops where it would have landed.
    pub(crate) spawn_of: Option<(String, String)>,
}

impl BuiltFleetAction {
    fn new(label: String, action: Action, refresh_slices: Vec<Slice>) -> Self {
        Self {
            label,
            action,
            refresh_slices,
            prune_preview_days: None,
            clears_prune_preview: false,
            spawn_of: None,
        }
    }

    /// From a ready offer's command, by the typed action the model built it from.
    fn from_command(
        label: String,
        cmd: &Command,
        refresh_slices: Vec<Slice>,
    ) -> Result<Self, String> {
        let action = cmd.action().cloned().ok_or_else(|| {
            format!(
                "{label}: the model offered `{}` without a typed action",
                cmd.line()
            )
        })?;
        Ok(Self::new(label, action, refresh_slices))
    }
}

fn require_healthy_view<'a>(ctx: &'a ActionValidationContext<'a>) -> Result<&'a View, String> {
    if !ctx.view_healthy {
        return Err(
            "fleet view is not loaded or is stale; wait for the feed to refresh".to_string(),
        );
    }
    ctx.view.ok_or_else(|| {
        "fleet view is not loaded or is stale; wait for the feed to refresh".to_string()
    })
}

fn require_slice<'a>(
    ctx: &'a ActionValidationContext<'a>,
    slice: Slice,
    name: &str,
) -> Result<&'a View, String> {
    let view = require_healthy_view(ctx)?;
    if !ctx.loaded_slices.contains(&slice) {
        return Err(format!(
            "{name} view is not loaded yet; open the {name} tab or wait for refresh"
        ));
    }
    Ok(view)
}

fn require_work_view<'a>(
    ctx: &'a ActionValidationContext<'a>,
    slice: Slice,
) -> Result<&'a View, String> {
    let view = require_healthy_view(ctx)?;
    if ctx.work_stale || !ctx.loaded_slices.contains(&slice) {
        return Err(
            "tasks/decisions view is stale or not loaded yet; wait for refresh".to_string(),
        );
    }
    Ok(view)
}

fn find_agent_in_view(view: &View, target: &str) -> Result<(usize, usize), String> {
    if let Some((name, host)) = target.split_once('@') {
        for (hi, hv) in view.hosts.iter().enumerate() {
            if hv.host == host {
                if let Some(ai) = hv.agents.iter().position(|a| a.name == name) {
                    return Ok((hi, ai));
                }
            }
        }
        return Err(format!("unknown agent '{target}' in current fleet view"));
    }
    let local = local_host_of(view);
    for (hi, hv) in view.hosts.iter().enumerate() {
        if hv.host == local {
            if let Some(ai) = hv.agents.iter().position(|a| a.name == target) {
                return Ok((hi, ai));
            }
        }
    }
    Err(format!(
        "unknown local agent '{target}' in current fleet view"
    ))
}

fn resolve_session_lines(view: &View, keys: &[String]) -> Result<Vec<SessionLine>, String> {
    let local = local_host_of(view);
    let mut lines = Vec::with_capacity(keys.len());
    for key in keys {
        let Some((harness, session_id)) = key.split_once(':') else {
            return Err(format!("invalid session key '{key}'"));
        };
        if harness.is_empty() || session_id.is_empty() {
            return Err(format!("invalid session key '{key}'"));
        }
        let mut found: Option<SessionLine> = None;
        for (hi, hv) in view.hosts.iter().enumerate() {
            if hv.host == local {
                if let Some(si) = hv
                    .sessions
                    .iter()
                    .position(|s| s.harness == harness && s.session_id == session_id)
                {
                    found = Some(SessionLine {
                        host: hi,
                        index: si,
                        depth: 0,
                        subagents: 0,
                    });
                    break;
                }
            }
        }
        if let Some(line) = found {
            lines.push(line);
            continue;
        }
        // Check whether the session exists on a remote host so we can let `agent-manager-core`
        // explain why remote tracking/untracking is disallowed.
        for (hi, hv) in view.hosts.iter().enumerate() {
            if hv.host != local {
                if let Some(si) = hv
                    .sessions
                    .iter()
                    .position(|s| s.harness == harness && s.session_id == session_id)
                {
                    found = Some(SessionLine {
                        host: hi,
                        index: si,
                        depth: 0,
                        subagents: 0,
                    });
                    break;
                }
            }
        }
        match found {
            Some(line) => lines.push(line),
            None => return Err(format!("unknown session '{key}' in current fleet view")),
        }
    }
    Ok(lines)
}

/// Parse a first-class fleet/agent/task/decision/friction action verb syntactically (before
/// model validation) so malformed arguments always fail synchronously with zero I/O.
fn parse_fleet_action(
    verb: &'static str,
    args: &[String],
    raw_after_verb: Option<&str>,
) -> Result<ParsedFleetAction, String> {
    match verb {
        "wall.agent.approve" | "wall.agent.deny" => {
            let sub = verb.strip_prefix("wall.agent.").unwrap_or(verb);
            let Some(target) = args.first().filter(|s| is_bus_target(s)) else {
                return Err(format!("usage: {verb} <name[@host]> [--expect <tool>]"));
            };
            let mut expect: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--expect" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err(format!("{verb}: --expect requires a tool name"));
                    };
                    expect = Some(val.clone());
                    i += 2;
                } else if let Some(val) = args[i].strip_prefix("--expect=") {
                    if val.is_empty() {
                        return Err(format!("{verb}: --expect requires a tool name"));
                    }
                    expect = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!("{verb}: unexpected argument '{}'", args[i]));
                }
            }
            Ok(ParsedFleetAction::AgentApproveDeny {
                verb,
                sub,
                target: target.clone(),
                expect,
            })
        }
        "wall.agent.resume" | "wall.agent.revive" | "wall.agent.cleanup" => {
            let sub = verb.strip_prefix("wall.agent.").unwrap_or(verb);
            let Some(target) = args.first().filter(|s| args.len() == 1 && is_bus_target(s)) else {
                return Err(format!("usage: {verb} <name[@host]>"));
            };
            Ok(ParsedFleetAction::AgentLifecycle {
                verb,
                sub,
                target: target.clone(),
            })
        }
        "wall.task.claim" => {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err("usage: wall.task.claim <id> [--as <owner>]".to_string());
            };
            let mut as_owner: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--as" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.claim: --as requires an owner".to_string());
                    };
                    as_owner = Some(val.clone());
                    i += 2;
                } else if let Some(val) = args[i].strip_prefix("--as=") {
                    if val.is_empty() {
                        return Err("wall.task.claim: --as requires an owner".to_string());
                    }
                    as_owner = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!(
                        "wall.task.claim: unexpected argument '{}'",
                        args[i]
                    ));
                }
            }
            Ok(ParsedFleetAction::TaskClaim {
                id: id.clone(),
                as_owner,
            })
        }
        "wall.task.update" => {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err(
                    "usage: wall.task.update <id> [--state <state>|--release|--unblock|--block <reason>] [--note <note>]"
                        .to_string(),
                );
            };
            let mut state: Option<String> = None;
            let mut release = false;
            let mut unblock = false;
            let mut block_reason: Option<String> = None;
            let mut note: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                let a = args[i].as_str();
                if a == "--release" {
                    release = true;
                    i += 1;
                } else if a == "--unblock" {
                    unblock = true;
                    i += 1;
                } else if a == "--state" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.update: --state requires a value".to_string());
                    };
                    state = Some(val.clone());
                    i += 2;
                } else if let Some(val) = a.strip_prefix("--state=") {
                    if val.is_empty() {
                        return Err("wall.task.update: --state requires a value".to_string());
                    }
                    state = Some(val.to_string());
                    i += 1;
                } else if a == "--block" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.update: --block requires a reason".to_string());
                    };
                    block_reason = Some(val.clone());
                    i += 2;
                } else if let Some(val) = a.strip_prefix("--block=") {
                    if val.is_empty() {
                        return Err("wall.task.update: --block requires a reason".to_string());
                    }
                    block_reason = Some(val.to_string());
                    i += 1;
                } else if a == "--note" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.update: --note requires text".to_string());
                    };
                    note = Some(val.clone());
                    i += 2;
                } else if let Some(val) = a.strip_prefix("--note=") {
                    if val.is_empty() {
                        return Err("wall.task.update: --note requires text".to_string());
                    }
                    note = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!("wall.task.update: unexpected argument '{a}'"));
                }
            }
            let modes = usize::from(state.is_some())
                + usize::from(release)
                + usize::from(unblock)
                + usize::from(block_reason.is_some());
            if modes == 0 && note.is_none() {
                return Err(
                    "wall.task.update requires one of --state, --release, --unblock, --block, or --note"
                        .to_string(),
                );
            }
            if modes > 1 {
                return Err(
                    "wall.task.update takes at most one of --state, --release, --unblock, --block"
                        .to_string(),
                );
            }
            if block_reason.is_some() && note.is_some() {
                return Err("wall.task.update: --block cannot be combined with --note".to_string());
            }
            Ok(ParsedFleetAction::TaskUpdate {
                id: id.clone(),
                state,
                release,
                unblock,
                block_reason,
                note,
            })
        }
        "wall.task.done" => {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err("usage: wall.task.done <id> [--note <note>]".to_string());
            };
            let mut note: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--note" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.done: --note requires text".to_string());
                    };
                    note = Some(val.clone());
                    i += 2;
                } else if let Some(val) = args[i].strip_prefix("--note=") {
                    if val.is_empty() {
                        return Err("wall.task.done: --note requires text".to_string());
                    }
                    note = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!("wall.task.done: unexpected argument '{}'", args[i]));
                }
            }
            Ok(ParsedFleetAction::TaskDone {
                id: id.clone(),
                note,
            })
        }
        "wall.decision.answer" => {
            // Options are parsed strictly before `--`; everything after `--` is verbatim answer
            // text with quotes, backslashes, whitespace, and leading `-` preserved.
            let (prefix_words, verbatim_text): (Vec<String>, String) = if let Some(after_verb) =
                raw_after_verb
            {
                let (pre, tail) = split_before_double_dash(after_verb)
                    .map_err(split_double_dash_decision_message)?;
                (pre, tail.to_string())
            } else {
                let Some(sep) = find_decision_answer_double_dash(args) else {
                    return Err(
                        "usage: wall.decision.answer <id> [--option <key>] -- <verbatim text...>"
                            .to_string(),
                    );
                };
                let pre = args[..sep].to_vec();
                let tail_slice = &args[sep + 1..];
                if tail_slice.is_empty() {
                    return Err("wall.decision.answer: enter verbatim answer text".to_string());
                }
                if tail_slice.len() > 1 {
                    return Err(
                            "wall.decision.answer: in a call bundle, pass the verbatim answer as a single argument after `--`"
                                .to_string(),
                        );
                }
                (pre, tail_slice[0].clone())
            };
            let Some(id) = prefix_words
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err(
                    "usage: wall.decision.answer <id> [--option <key>] -- <verbatim text...>"
                        .to_string(),
                );
            };
            let mut option = String::new();
            let mut i = 1;
            while i < prefix_words.len() {
                if prefix_words[i] == "--option" {
                    let Some(val) = prefix_words.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.decision.answer: --option requires a key".to_string());
                    };
                    option = val.clone();
                    i += 2;
                } else if let Some(val) = prefix_words[i].strip_prefix("--option=") {
                    if val.is_empty() {
                        return Err("wall.decision.answer: --option requires a key".to_string());
                    }
                    option = val.to_string();
                    i += 1;
                } else {
                    return Err(format!(
                        "wall.decision.answer: unexpected argument '{}' before `--`",
                        prefix_words[i]
                    ));
                }
            }
            if verbatim_text.trim().is_empty() {
                return Err("wall.decision.answer: enter verbatim answer text".to_string());
            }
            Ok(ParsedFleetAction::DecisionAnswer {
                id: id.clone(),
                option,
                verbatim_text,
            })
        }
        "wall.practice.edit" => {
            let (pre, content) = split_practice_args(
                args,
                raw_after_verb,
                &["--base", "--why", "--proposal"],
                PRACTICE_EDIT_USAGE,
            )?;
            let content = content.ok_or_else(|| PRACTICE_EDIT_USAGE.to_string())?;
            let (path, opts) = practice_path_and_opts(&pre, &["--base", "--why", "--proposal"])?;
            let proposal = match opts.get("--proposal") {
                Some(v) => v
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("wall.practice.edit: invalid proposal id '{v}'"))?,
                None => 0,
            };
            Ok(ParsedFleetAction::PracticeEdit {
                path,
                content,
                why: opts.get("--why").cloned().unwrap_or_default(),
                base_blob: opts.get("--base").cloned().unwrap_or_default(),
                proposal,
            })
        }
        "wall.practice.propose" => {
            let (pre, what) = split_practice_args(
                args,
                raw_after_verb,
                &["--base", "--why"],
                PRACTICE_PROPOSE_USAGE,
            )?;
            let what = what.ok_or_else(|| PRACTICE_PROPOSE_USAGE.to_string())?;
            let (path, opts) = practice_path_and_opts(&pre, &["--base", "--why"])?;
            Ok(ParsedFleetAction::PracticePropose {
                path,
                what,
                why: opts.get("--why").cloned().unwrap_or_default(),
                base_blob: opts.get("--base").cloned().unwrap_or_default(),
            })
        }
        "wall.practice.answer" => {
            let (pre, note) =
                split_practice_args(args, raw_after_verb, &[], PRACTICE_ANSWER_USAGE)?;
            let (id, action, rest) = match pre.as_slice() {
                [id, action, rest @ ..] => (id, action, rest),
                _ => return Err(PRACTICE_ANSWER_USAGE.to_string()),
            };
            let id = id
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| PRACTICE_ANSWER_USAGE.to_string())?;
            if !PRACTICE_ANSWER_ACTIONS.contains(&action.as_str()) {
                return Err(PRACTICE_ANSWER_USAGE.to_string());
            }
            // Without `--`, the words after the action are the note; with it, nothing may
            // stand between the action and `--`.
            let note = match note {
                Some(_) if !rest.is_empty() => return Err(PRACTICE_ANSWER_USAGE.to_string()),
                Some(n) => n,
                None => rest.join(" "),
            };
            Ok(ParsedFleetAction::PracticeAnswer {
                id,
                action: action.clone(),
                note,
            })
        }
        "wall.friction.resolve" => {
            // Preserve the note verbatim (keeping internal spaces, quotes, backslashes, and
            // leading `-` intact): supports `<id> -- <verbatim>`, `<id> <verbatim raw tail>`,
            // `<id> "<quoted>"`, and `call` bundles with a single verbatim note argument.
            let (id_str, note): (String, String) = if let Some(after_verb) = raw_after_verb {
                let Some((id_str, had_dd, raw_tail)) = split_friction_resolve_raw(after_verb)?
                else {
                    return Err("usage: wall.friction.resolve <id> [--] <note...>".to_string());
                };
                let note_text =
                    if !had_dd && args.len() == 2 && raw_tail.trim_start().starts_with('"') {
                        args[1].clone()
                    } else {
                        raw_tail.to_string()
                    };
                (id_str, note_text)
            } else {
                let Some(first) = args.first() else {
                    return Err("usage: wall.friction.resolve <id> [--] <note...>".to_string());
                };
                let rest = if args.get(1).is_some_and(|s| s == "--") {
                    &args[2..]
                } else {
                    &args[1..]
                };
                if rest.is_empty() {
                    return Err(
                        "wall.friction.resolve: write a note saying how it was resolved"
                            .to_string(),
                    );
                }
                if rest.len() > 1 {
                    return Err(
                        "wall.friction.resolve: in a call bundle, pass the note as a single verbatim argument"
                            .to_string(),
                    );
                }
                (first.clone(), rest[0].clone())
            };
            let Some(id) = id_str.parse::<u64>().ok().filter(|&n| n > 0) else {
                return Err("usage: wall.friction.resolve <id> [--] <note...>".to_string());
            };
            if note.trim().is_empty() {
                return Err(
                    "wall.friction.resolve: write a note saying how it was resolved".to_string(),
                );
            }
            Ok(ParsedFleetAction::FrictionResolve { id, note })
        }
        "wall.fleet.backup" => {
            if !args.is_empty() {
                return Err("wall.fleet.backup takes no arguments".to_string());
            }
            Ok(ParsedFleetAction::FleetBackup)
        }
        "wall.fleet.prune" => {
            let mut days: Option<u32> = None;
            let mut dry_run = false;
            let mut ui_preview = false;
            for a in args {
                if a == "--dry-run" {
                    dry_run = true;
                } else if a == "--preview" {
                    ui_preview = true;
                } else if days.is_none() {
                    let Ok(parsed) = a.parse::<u32>() else {
                        return Err("usage: wall.fleet.prune <days> [--dry-run]".to_string());
                    };
                    if parsed == 0 {
                        return Err("usage: wall.fleet.prune <days> [--dry-run]".to_string());
                    }
                    days = Some(parsed);
                } else {
                    return Err(format!("wall.fleet.prune: unexpected argument '{a}'"));
                }
            }
            let Some(days) = days else {
                return Err("usage: wall.fleet.prune <days> [--dry-run]".to_string());
            };
            if ui_preview && !dry_run {
                return Err("wall.fleet.prune: --preview requires --dry-run".to_string());
            }
            Ok(ParsedFleetAction::FleetPrune {
                days,
                dry_run,
                ui_preview,
            })
        }
        "wall.fleet.untrack" => {
            if args.is_empty() {
                return Err(
                    "usage: wall.fleet.untrack [--force] <harness:session_id...>".to_string(),
                );
            }
            let mut force = false;
            let mut keys = Vec::new();
            for a in args {
                if a == "--force" {
                    force = true;
                } else if !a.starts_with('-') && a.contains(':') {
                    keys.push(a.clone());
                } else {
                    return Err(format!("wall.fleet.untrack: invalid session key '{a}'"));
                }
            }
            if keys.is_empty() {
                return Err(
                    "wall.fleet.untrack: expected at least one harness:session_id".to_string(),
                );
            }
            Ok(ParsedFleetAction::FleetUntrack { force, keys })
        }
        "wall.fleet.track" => {
            if args.is_empty() {
                return Err("usage: wall.fleet.track <harness:session_id...>".to_string());
            }
            for a in args {
                if a.starts_with('-') || !a.contains(':') {
                    return Err(format!("wall.fleet.track: invalid session key '{a}'"));
                }
            }
            Ok(ParsedFleetAction::FleetTrack {
                keys: args.to_vec(),
            })
        }
        _ => Err(format!("unknown fleet action verb '{verb}'")),
    }
}

/// Validate a parsed fleet action against a live or on-demand `agent-manager-core` [`View`] via
/// `agent_manager_core::commands::*`, returning the exact CLI argv or a loud error if disallowed.
pub(crate) fn validate_parsed_fleet_action(
    parsed: &ParsedFleetAction,
    ctx: &ActionValidationContext<'_>,
) -> Result<BuiltFleetAction, String> {
    match parsed {
        ParsedFleetAction::AgentApproveDeny {
            verb,
            sub,
            target,
            expect,
        } => {
            let view = require_healthy_view(ctx)?;
            let (hi, ai) = find_agent_in_view(view, target)?;
            let hv = &view.hosts[hi];
            let a = &hv.agents[ai];
            if !hv.reachable {
                return Err(format!(
                    "{verb} {target}: host '{}' is unreachable",
                    hv.host
                ));
            }
            if !a.live || a.status != "waiting" {
                let state = if a.live { a.status.as_str() } else { "ended" };
                return Err(format!(
                    "{verb} {target}: agent is {state}, not waiting on a prompt"
                ));
            }
            // V2: Refuse unguarded approve/deny when the waiting prompt's tool is unknown unless
            // the caller passes `--expect <tool>` explicitly.
            if expect.is_none() && a.tool.is_empty() {
                return Err(format!(
                    "{verb} {target}: waiting prompt tool is unknown; pass --expect <tool> explicitly"
                ));
            }
            if let Some(exp) = expect.as_deref() {
                if !a.tool.is_empty() && a.tool != exp {
                    return Err(format!(
                        "{verb} {target}: agent is now waiting on '{}', not '{exp}'",
                        a.tool
                    ));
                }
            }
            let expect_tool = expect
                .as_deref()
                .or_else(|| (!a.tool.is_empty()).then_some(a.tool.as_str()))
                .unwrap_or_default()
                .to_string();
            let is_local = hv.host == local_host_of(view);
            Ok(BuiltFleetAction::new(
                parsed.human_label(),
                Action::Respond {
                    host: (!is_local).then(|| hv.host.clone()),
                    agent: a.name.clone(),
                    response: (*sub).to_string(),
                    expect_tool: (!expect_tool.is_empty()).then_some(expect_tool),
                },
                vec![Slice::Agents],
            ))
        }
        ParsedFleetAction::AgentLifecycle { verb, target, .. } => {
            let view = require_healthy_view(ctx)?;
            let (hi, ai) = find_agent_in_view(view, target)?;
            let offers = manager_agent_offers(view, hi, ai);
            let offer = match *verb {
                "wall.agent.resume" => offers.resume,
                "wall.agent.revive" => offers.revive,
                "wall.agent.cleanup" => offers.cleanup,
                _ => unreachable!(),
            };
            match offer {
                ManagerOffer::Ready(cmd) => {
                    BuiltFleetAction::from_command(parsed.human_label(), &cmd, vec![Slice::Agents])
                }
                ManagerOffer::Off(why) => Err(format!("{verb} {target}: {why}")),
            }
        }
        ParsedFleetAction::TaskClaim { id, as_owner } => {
            let view = require_work_view(ctx, Slice::Tasks)?;
            let Some(idx) = view.tasks.iter().position(|t| t.id == *id) else {
                return Err(format!("wall.task.claim: unknown task '{id}'"));
            };
            match manager_task_claim(view, idx, as_owner.as_deref().unwrap_or("")) {
                ManagerOffer::Ready(cmd) => BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &cmd,
                    vec![Slice::Tasks, Slice::Decisions],
                ),
                ManagerOffer::Off(why) => Err(format!("wall.task.claim {id}: {why}")),
            }
        }
        ParsedFleetAction::TaskUpdate {
            id,
            state,
            release,
            unblock,
            block_reason,
            note,
        } => {
            let view = require_work_view(ctx, Slice::Tasks)?;
            let Some(idx) = view.tasks.iter().position(|t| t.id == *id) else {
                return Err(format!("wall.task.update: unknown task '{id}'"));
            };
            let note_str = note.as_deref().unwrap_or("");
            if let Some(reason) = block_reason {
                return match manager_task_block(view, idx, reason) {
                    ManagerOffer::Ready(cmd) => BuiltFleetAction::from_command(
                        parsed.human_label(),
                        &cmd,
                        vec![Slice::Tasks, Slice::Decisions],
                    ),
                    ManagerOffer::Off(why) => Err(format!("wall.task.update {id}: {why}")),
                };
            }
            let offer = if *release {
                manager_task_release(view, idx, note_str)
            } else if *unblock {
                if view.tasks[idx].state != "blocked" {
                    ManagerOffer::Off(format!(
                        "{} is {}, not blocked",
                        view.tasks[idx].id, view.tasks[idx].state
                    ))
                } else {
                    manager_task_update_state(view, idx, "unblock", note_str)
                }
            } else if let Some(st) = state {
                manager_task_update_state(view, idx, st, note_str)
            } else {
                let t = &view.tasks[idx];
                if matches!(
                    t.state.as_str(),
                    "done" | "cancelled" | "landed" | "installed"
                ) {
                    ManagerOffer::Off(format!("{} is already {}", t.id, t.state))
                } else {
                    let trimmed = note_str.trim();
                    if trimmed.is_empty() {
                        ManagerOffer::Off("wall.task.update: --note requires text".to_string())
                    } else {
                        return Ok(BuiltFleetAction::new(
                            parsed.human_label(),
                            Action::TaskNote {
                                id: id.clone(),
                                note: trimmed.to_string(),
                            },
                            vec![Slice::Tasks, Slice::Decisions],
                        ));
                    }
                }
            };
            match offer {
                ManagerOffer::Ready(cmd) => BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &cmd,
                    vec![Slice::Tasks, Slice::Decisions],
                ),
                ManagerOffer::Off(why) => Err(format!("wall.task.update {id}: {why}")),
            }
        }
        ParsedFleetAction::TaskDone { id, note } => {
            let view = require_work_view(ctx, Slice::Tasks)?;
            let Some(idx) = view.tasks.iter().position(|t| t.id == *id) else {
                return Err(format!("wall.task.done: unknown task '{id}'"));
            };
            match manager_task_update_state(view, idx, "done", note.as_deref().unwrap_or("")) {
                ManagerOffer::Ready(cmd) => BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &cmd,
                    vec![Slice::Tasks, Slice::Decisions],
                ),
                ManagerOffer::Off(why) => Err(format!("wall.task.done {id}: {why}")),
            }
        }
        ParsedFleetAction::DecisionAnswer {
            id,
            option,
            verbatim_text,
        } => {
            let view = require_work_view(ctx, Slice::Decisions)?;
            let Some(idx) = view.decisions.iter().position(|d| d.id == *id) else {
                return Err(format!("wall.decision.answer: unknown decision '{id}'"));
            };
            match manager_decide_answer(view, idx, option, verbatim_text) {
                ManagerOffer::Ready(cmd) => BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &cmd,
                    vec![Slice::Decisions, Slice::Tasks],
                ),
                ManagerOffer::Off(why) => Err(format!("wall.decision.answer {id}: {why}")),
            }
        }
        ParsedFleetAction::PracticeEdit {
            path,
            content,
            why,
            base_blob,
            proposal,
        } => match manager_practice_edit(path, content, why, base_blob, *proposal) {
            ManagerOffer::Ready(cmd) => {
                BuiltFleetAction::from_command(parsed.human_label(), &cmd, vec![Slice::Practice])
            }
            ManagerOffer::Off(why) => Err(format!("wall.practice.edit {path}: {why}")),
        },
        ParsedFleetAction::PracticePropose {
            path,
            what,
            why,
            base_blob,
        } => match manager_practice_propose(path, what, why, "", base_blob) {
            ManagerOffer::Ready(cmd) => {
                BuiltFleetAction::from_command(parsed.human_label(), &cmd, vec![Slice::Practice])
            }
            ManagerOffer::Off(why) => Err(format!("wall.practice.propose {path}: {why}")),
        },
        ParsedFleetAction::PracticeAnswer { id, action, note } => {
            match manager_practice_proposal_answer(*id, action, note) {
                ManagerOffer::Ready(cmd) => BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &cmd,
                    vec![Slice::Practice],
                ),
                ManagerOffer::Off(why) => Err(format!("wall.practice.answer #{id}: {why}")),
            }
        }
        ParsedFleetAction::FrictionResolve { id, note } => {
            let view = require_slice(ctx, Slice::Friction, "friction")?;
            let id_i64 = i64::try_from(*id)
                .map_err(|_| format!("wall.friction.resolve: invalid friction id '{id}'"))?;
            let local = local_host_of(view);
            let mut found: Option<(usize, usize)> = None;
            for (hi, hv) in view.hosts.iter().enumerate() {
                if hv.host == local {
                    if let Some(fi) = hv.friction.iter().position(|f| f.id == id_i64) {
                        found = Some((hi, fi));
                        break;
                    }
                }
            }
            if found.is_none() {
                for (hi, hv) in view.hosts.iter().enumerate() {
                    if hv.host != local {
                        if let Some(fi) = hv.friction.iter().position(|f| f.id == id_i64) {
                            found = Some((hi, fi));
                            break;
                        }
                    }
                }
            }
            let Some((hi, fi)) = found else {
                return Err(format!(
                    "wall.friction.resolve: unknown friction item #{id}"
                ));
            };
            match manager_friction_resolve(view, hi, fi, note) {
                ManagerOffer::Ready(_) => Ok(BuiltFleetAction::new(
                    parsed.human_label(),
                    Action::FrictionResolve {
                        id: id_i64,
                        note: note.trim().to_string(),
                    },
                    vec![Slice::Friction],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.friction.resolve #{id}: {why}")),
            }
        }
        ParsedFleetAction::FleetBackup => {
            let view = require_healthy_view(ctx)?;
            match manager_backup(view) {
                ManagerOffer::Ready(cmd) => {
                    BuiltFleetAction::from_command(parsed.human_label(), &cmd, vec![Slice::Data])
                }
                ManagerOffer::Off(why) => Err(format!("wall.fleet.backup: {why}")),
            }
        }
        ParsedFleetAction::FleetPrune {
            days,
            dry_run,
            ui_preview,
        } => {
            let view = require_healthy_view(ctx)?;
            if let ManagerOffer::Off(why) = manager_backup(view) {
                return Err(format!("wall.fleet.prune: {why}"));
            }
            if *dry_run {
                let mut built = BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &manager_prune_dry_run(*days),
                    Vec::new(),
                )?;
                // Only UI-initiated `--dry-run --preview` opens a confirmation dialog in the
                // Fleet panel; plain `wallctl wall.fleet.prune <days> --dry-run` stays silent
                // in the UI and only reports via ActionFinished / control reply.
                built.prune_preview_days = ui_preview.then_some(*days);
                built.clears_prune_preview = *ui_preview;
                Ok(built)
            } else {
                let mut built = BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &manager_prune(*days),
                    vec![Slice::Data],
                )?;
                built.clears_prune_preview = true;
                Ok(built)
            }
        }
        ParsedFleetAction::FleetUntrack { force, keys } => {
            let view = require_slice(ctx, Slice::Sessions, "sessions")?;
            let lines = resolve_session_lines(view, keys)?;
            let confirm = manager_untrack_confirm(view, &lines, "")
                .map_err(|why| format!("wall.fleet.untrack: {why}"))?;
            let any_running = lines
                .iter()
                .any(|l| view.hosts[l.host].sessions[l.index].state == SessionState::Running);
            if any_running && !*force {
                return Err("wall.fleet.untrack: running session requires --force".to_string());
            }
            let mut built = BuiltFleetAction::from_command(
                parsed.human_label(),
                &confirm.command,
                vec![Slice::Sessions],
            )?;
            if let Action::Untrack { force: f, .. } = &mut built.action {
                *f |= *force;
            }
            Ok(built)
        }
        ParsedFleetAction::FleetTrack { keys } => {
            let view = require_slice(ctx, Slice::Sessions, "sessions")?;
            let lines = resolve_session_lines(view, keys)?;
            match manager_track(view, &lines) {
                ManagerOffer::Ready(cmd) => BuiltFleetAction::from_command(
                    parsed.human_label(),
                    &cmd,
                    vec![Slice::Sessions],
                ),
                ManagerOffer::Off(why) => Err(format!("wall.fleet.track: {why}")),
            }
        }
    }
}

/// A practice verb's words before `--` and its verbatim tail after it (`None` without `--`).
/// A typed line keeps the tail's bytes; a `call` bundle passes it as one argument.
fn split_practice_args(
    args: &[String],
    raw_after_verb: Option<&str>,
    options: &[&str],
    usage: &str,
) -> Result<(Vec<String>, Option<String>), String> {
    if let Some(after_verb) = raw_after_verb {
        return match split_before_double_dash(after_verb) {
            Ok((pre, tail)) => Ok((pre, Some(tail.to_string()))),
            Err(SplitDoubleDashError::MissingDelimiter) => {
                let words = split_before_double_dash(&format!("{after_verb} --"))
                    .map_err(|_| "unclosed quote".to_string())?
                    .0;
                Ok((words, None))
            }
            Err(SplitDoubleDashError::UnclosedQuote) => Err("unclosed quote".to_string()),
        };
    }
    // Step over this verb's `--opt <value>` pairs: a value may itself be `--` (a why of "--").
    // Any other `--word` is one word, left for the caller to refuse.
    let mut at = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            at = Some(i);
            break;
        }
        i += if options.contains(&args[i].as_str()) {
            2
        } else {
            1
        };
    }
    match at {
        Some(i) => match &args[i + 1..] {
            [] => Ok((args[..i].to_vec(), Some(String::new()))),
            [tail] => Ok((args[..i].to_vec(), Some(tail.clone()))),
            _ => Err(format!(
                "{usage} (in a call bundle, pass the text after `--` as one argument)"
            )),
        },
        None => Ok((args.to_vec(), None)),
    }
}

/// `<path> [--opt value]...` with only `allowed` options, each at most once.
fn practice_path_and_opts(
    pre: &[String],
    allowed: &[&str],
) -> Result<(String, std::collections::BTreeMap<String, String>), String> {
    let Some(path) = pre.first().filter(|s| !s.is_empty() && !s.starts_with('-')) else {
        return Err("a practice store path comes first".to_string());
    };
    let mut opts = std::collections::BTreeMap::new();
    let mut rest = pre[1..].iter();
    while let Some(key) = rest.next() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unexpected argument '{key}' before `--`"));
        }
        let Some(value) = rest.next() else {
            return Err(format!("{key} requires a value"));
        };
        if opts.insert(key.clone(), value.clone()).is_some() {
            return Err(format!("{key} given twice"));
        }
    }
    Ok((path.clone(), opts))
}

/// Locate the `--` delimiter in a `DecodedVerb::Argv` `wall.decision.answer` argument slice,
/// stepping past `--option <key>` when `<key>` is literal `"--"` and another `--` delimiter follows.
fn find_decision_answer_double_dash(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            return Some(i);
        }
        if args[i] == "--option"
            && i + 1 < args.len()
            && (args[i + 1] != "--" || args[i + 2..].iter().any(|a| a == "--"))
        {
            i += 2;
            continue;
        }
        i += 1;
    }
    None
}

// ── Background worker loop (`wall-agents-worker`) ────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        decode_verb_line, parse_fleet_action, skip_verb_words, split_before_double_dash,
        tokenize_whitespace_line, DecodedVerb, ParsedFleetAction, SplitDoubleDashError,
    };

    #[test]
    fn split_verb_words_and_double_dash_preserve_empty_quoted_tokens() {
        let cases: &[(&str, &[&str])] = &[
            ("", &[]),
            ("  \t  ", &[]),
            ("\"\"", &[""]),
            ("v \"\"", &["v", ""]),
            ("\"\" v", &["", "v"]),
            ("a \"\" b", &["a", "", "b"]),
            ("a \"\" \"\" b", &["a", "", "", "b"]),
            ("\"\"\"\"", &[""]),
            ("a\"\"b", &["ab"]),
            ("v \\\"\\\"", &["v", "\"\""]),
            ("v \"\\\"\"", &["v", "\""]),
            ("v \"\\\\\"", &["v", "\\"]),
            ("日本語 \"\"", &["日本語", ""]),
            ("\"\" 🎉", &["", "🎉"]),
            ("日本語\"\"🎉", &["日本語🎉"]),
            ("\"café\" \"\" \"日本語\"", &["café", "", "日本語"]),
            (
                "wall.task.claim t1 --as \"lead@host\"",
                &["wall.task.claim", "t1", "--as", "lead@host"],
            ),
        ];

        for &(input, expected) in cases {
            let exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(
                tokenize_whitespace_line(input.trim()).unwrap(),
                exp,
                "tokenize_whitespace_line({input:?})"
            );
        }

        // Unclosed quotes fail loud in `tokenize_whitespace_line`, `decode_verb_line`, and
        // `split_before_double_dash`.
        for bad in ["\"", "v \"", "v \"abc", "wall.task.claim t1 --as \"lead"] {
            assert_eq!(
                tokenize_whitespace_line(bad.trim()),
                Err("unclosed quote".to_string()),
                "tokenize_whitespace_line({bad:?}) must reject unclosed quote"
            );
            assert_eq!(
                decode_verb_line(bad).unwrap_err(),
                "unclosed quote",
                "decode_verb_line({bad:?}) must reject unclosed quote"
            );
        }
        assert_eq!(
            split_before_double_dash("\"d1 -- yes"),
            Err(SplitDoubleDashError::UnclosedQuote)
        );
        assert_eq!(
            split_before_double_dash("d1 --option \"a -- yes"),
            Err(SplitDoubleDashError::UnclosedQuote)
        );
        assert_eq!(
            decode_verb_line("wall.decision.answer \"d1 -- yes").unwrap_err(),
            "unclosed quote"
        );
        // Raw verbatim prose AFTER `--` may still contain an unmatched literal quote.
        let verbatim = decode_verb_line("wall.decision.answer d1 -- use 5\" pipe")
            .expect("verbatim tail after `--` may contain a literal quote");
        assert_eq!(
            verbatim.words(),
            &["wall.decision.answer", "d1", "--", "use 5\" pipe"]
        );
        // `wall.friction.resolve` has an optional `--`: a lone quote in a `--`-less note
        // (and after `--`, and with space-separated `wall friction resolve` or quoted head)
        // must preserve the verbatim tail while an unclosed quote in `<id>` or the verb head
        // still fails loud.
        let fric_bare = decode_verb_line("wall.friction.resolve 14 fixed the 5\" pipe")
            .expect("`--`-less friction note may contain a lone quote");
        assert_eq!(
            fric_bare.words(),
            &["wall.friction.resolve", "14", "fixed the 5\" pipe"]
        );
        let fric_space = decode_verb_line("wall friction resolve 14 fixed the 5\" pipe")
            .expect("space-form friction note may contain a lone quote");
        assert_eq!(
            fric_space.words(),
            &["wall", "friction", "resolve", "14", "fixed the 5\" pipe"]
        );
        let fric_quoted_head = decode_verb_line("\"wall.friction.resolve\" 14 fixed the 5\" pipe")
            .expect("quoted verb head with lone quote in `--`-less note");
        assert_eq!(
            fric_quoted_head.words(),
            &["wall.friction.resolve", "14", "fixed the 5\" pipe"]
        );
        assert_eq!(
            decode_verb_line("wall.friction.resolve \"14 fixed").unwrap_err(),
            "unclosed quote"
        );
        assert_eq!(
            decode_verb_line("\"wall.friction.resolve 14 fixed").unwrap_err(),
            "unclosed quote"
        );

        assert_eq!(
            split_before_double_dash("d1 --option \"\" -- yes").unwrap(),
            (
                vec!["d1".to_string(), "--option".to_string(), String::new()],
                "yes"
            )
        );
        assert_eq!(
            split_before_double_dash("d1 \"\" -- yes").unwrap(),
            (vec!["d1".to_string(), String::new()], "yes")
        );
        assert_eq!(
            split_before_double_dash("\"\" -- 日本語").unwrap(),
            (vec![String::new()], "日本語")
        );
    }

    #[test]
    fn decode_verb_line_preserves_trailing_spaces_on_lone_quote_verbatim_notes() {
        for (line, expected_note) in [
            (
                "wall.friction.resolve 14 fixed 5\" pipe  ",
                "fixed 5\" pipe  ",
            ),
            (
                "  wall.friction.resolve 14 fixed 5\" pipe  ",
                "fixed 5\" pipe  ",
            ),
            (
                "wall.friction.resolve 14 -- fixed 5\" pipe  ",
                "fixed 5\" pipe  ",
            ),
            (
                "wall.friction.resolve 14 fixed 5in pipe  ",
                "fixed 5in pipe  ",
            ),
        ] {
            let decoded = decode_verb_line(line).expect("friction line must decode");
            let raw = match &decoded {
                DecodedVerb::RawLine { raw, .. } => raw.as_str(),
                DecodedVerb::Argv(_) => panic!("expected RawLine for `{line}`"),
            };
            assert_eq!(
                raw, line,
                "decode_verb_line must store untrimmed raw line for `{line}`"
            );
            let parsed = parse_fleet_action(
                "wall.friction.resolve",
                &decoded.words()[1..],
                Some(skip_verb_words(raw, 1)),
            )
            .expect("friction resolve must parse");
            match parsed {
                ParsedFleetAction::FrictionResolve { id, note } => {
                    assert_eq!(id, 14);
                    assert_eq!(note, expected_note);
                }
                other => panic!("expected FrictionResolve, got {other:?}"),
            }
        }

        for (line, expected_text) in [
            (
                "wall.decision.answer d1 -- use 5\" pipe  ",
                "use 5\" pipe  ",
            ),
            (
                "  wall.decision.answer d1 --option A -- use 5\" pipe  ",
                "use 5\" pipe  ",
            ),
            (
                "wall.decision.answer d1 -- use 5in pipe  ",
                "use 5in pipe  ",
            ),
        ] {
            let decoded = decode_verb_line(line).expect("decision line must decode");
            let raw = match &decoded {
                DecodedVerb::RawLine { raw, .. } => raw.as_str(),
                DecodedVerb::Argv(_) => panic!("expected RawLine for `{line}`"),
            };
            assert_eq!(
                raw, line,
                "decode_verb_line must store untrimmed raw line for `{line}`"
            );
            let parsed = parse_fleet_action(
                "wall.decision.answer",
                &decoded.words()[1..],
                Some(skip_verb_words(raw, 1)),
            )
            .expect("decision answer must parse");
            match parsed {
                ParsedFleetAction::DecisionAnswer { verbatim_text, .. } => {
                    assert_eq!(verbatim_text, expected_text);
                }
                other => panic!("expected DecisionAnswer, got {other:?}"),
            }
        }
    }

    #[test]
    fn format_palette_verb_line_roundtrips_double_dash_option_and_multiline_tails() {
        use wall_core::router::format_palette_verb_line;

        let parse_formatted = |line: &str| {
            let decoded = decode_verb_line(line)
                .unwrap_or_else(|e| panic!("decode_verb_line failed for `{line}`: {e}"));
            let words = decoded.words();
            let (canonical, head_len) = super::match_fleet_action_verb(words)
                .unwrap_or_else(|| panic!("expected fleet action verb for `{line}`"));
            let raw_after = match &decoded {
                DecodedVerb::RawLine { raw, .. } => Some(skip_verb_words(raw, head_len)),
                DecodedVerb::Argv(_) => None,
            };
            parse_fleet_action(canonical, &words[head_len..], raw_after)
                .unwrap_or_else(|e| panic!("parse_fleet_action failed for `{line}`: {e}"))
        };

        // 1. Literal `"--"` option value before `--` delimiter in `wall.decision.answer`.
        let dd_opt = format_palette_verb_line(&[
            "wall.decision.answer",
            "d1",
            "--option",
            "--",
            "--",
            "use 5\" pipe",
        ]);
        assert_eq!(
            dd_opt,
            "wall.decision.answer d1 --option \"--\" -- use 5\" pipe"
        );
        match parse_formatted(&dd_opt) {
            ParsedFleetAction::DecisionAnswer {
                id,
                option,
                verbatim_text,
            } => {
                assert_eq!(id, "d1");
                assert_eq!(option, "--");
                assert_eq!(verbatim_text, "use 5\" pipe");
            }
            other => panic!("expected DecisionAnswer, got {other:?}"),
        }

        // 2. Multi-line verbatim tails survive verbatim via `call <base64>` without being
        //    rewritten into quoted `\\n` text.
        let multiline_dec = format_palette_verb_line(&[
            "wall.decision.answer",
            "d1",
            "--option",
            "--",
            "--",
            "line1\nline2",
        ]);
        match parse_formatted(&multiline_dec) {
            ParsedFleetAction::DecisionAnswer {
                id,
                option,
                verbatim_text,
            } => {
                assert_eq!(id, "d1");
                assert_eq!(option, "--");
                assert_eq!(verbatim_text, "line1\nline2");
            }
            other => panic!("expected DecisionAnswer, got {other:?}"),
        }

        for argv in [
            vec!["wall.friction.resolve", "14", "--", "line1\nline2"],
            vec!["wall.friction.resolve", "14", "line1\nline2"],
        ] {
            let line = format_palette_verb_line(&argv);
            match parse_formatted(&line) {
                ParsedFleetAction::FrictionResolve { id, note } => {
                    assert_eq!(id, 14);
                    assert_eq!(note, "line1\nline2");
                }
                other => panic!("expected FrictionResolve, got {other:?}"),
            }
        }

        // 3. First-word lone quotes in `wall.friction.resolve` roundtrip verbatim.
        for (argv, expected_note) in [
            (vec!["wall.friction.resolve", "14", "5\" pipe"], "5\" pipe"),
            (vec!["wall.friction.resolve", "14", "\"pipe"], "\"pipe"),
        ] {
            let line = format_palette_verb_line(&argv);
            match parse_formatted(&line) {
                ParsedFleetAction::FrictionResolve { id, note } => {
                    assert_eq!(id, 14);
                    assert_eq!(note, expected_note);
                }
                other => panic!("expected FrictionResolve, got {other:?}"),
            }
        }
    }
}
