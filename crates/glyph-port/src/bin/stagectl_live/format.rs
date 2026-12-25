//! Human-readable verdict formatting, table rendering, and terminal-safe output sanitization
//! for `stagectl live …`.

use glyph_port::LiveCommand;
use serde_json::Value;

use super::verdict::verdict_ok;

pub(super) fn text_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub(super) fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool) == Some(true)
}

/// ` (gen 3; hooks: hud, arrange)` from a verdict or a list row.
fn gen_and_hooks(v: &Value) -> String {
    let generation = v.get("gen").and_then(Value::as_u64).unwrap_or(0);
    let hooks: Vec<&str> = v
        .get("hooks")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if hooks.is_empty() {
        format!("(gen {generation}; no hooks)")
    } else {
        format!("(gen {generation}; hooks: {})", hooks.join(", "))
    }
}

fn millis(v: &Value, key: &str) -> String {
    match v.get(key).and_then(Value::as_f64) {
        Some(ms) => format!(" in {ms:.2} ms"),
        None => String::new(),
    }
}

/// The human line (or lines) for one verdict.
pub(super) fn describe(cmd: &LiveCommand, result: &Value) -> String {
    let pretty = || serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    let name = cmd.name().unwrap_or("");
    match cmd {
        LiveCommand::Load { .. } => {
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                let generation = result.get("gen").and_then(Value::as_u64).unwrap_or(0);
                let running = if generation == 0 {
                    "nothing is loaded under that name".to_owned()
                } else {
                    format!("gen {generation} keeps running")
                };
                return format!("refused {name} ({running}):\n{why}");
            }
            let Some(action) = text_of(result, "action") else {
                return pretty();
            };
            let kept = if flag(result, "kept") { ", kept" } else { "" };
            let mut line = format!(
                "{action} {name} {}{kept}{}",
                gen_and_hooks(result),
                millis(result, "compile_ms")
            );
            if let Some(why) = text_of(result, "keep_error") {
                line.push_str("\nnot kept: ");
                line.push_str(why);
            }
            line
        }
        LiveCommand::Stream { done, .. } => {
            let Some(status) = text_of(result, "status") else {
                return pretty();
            };
            let part = if *done { "final" } else { "part" };
            let mut line = format!(
                "stream {name} {part}: {status} {}{}",
                gen_and_hooks(result),
                millis(result, "elapsed_ms")
            );
            if let Some(why) = text_of(result, "error") {
                line.push_str(":\n");
                line.push_str(why);
            }
            line
        }
        LiveCommand::Unload { .. } => {
            if flag(result, "unloaded") {
                format!("unloaded {name}")
            } else {
                format!("{name} was not loaded")
            }
        }
        LiveCommand::Keep { .. } => match text_of(result, "path") {
            Some(path) => format!("kept {name} at {path}"),
            None => pretty(),
        },
        LiveCommand::Drop { .. } => {
            let still = if flag(result, "loaded") {
                " (it keeps running until unload or restart)"
            } else {
                ""
            };
            if flag(result, "removed") {
                format!("dropped {name}{still}")
            } else {
                format!("{name} was not kept{still}")
            }
        }
        LiveCommand::List => describe_list(result).unwrap_or_else(pretty),
        LiveCommand::Call { .. } => {
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                return format!("call to {name} failed:\n{why}");
            }
            let effects = result
                .get("applied_effects")
                .or_else(|| result.get("effects"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ipc = result
                .get("ipc_delivered")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let did = format_effect_summary(effects, ipc);
            match text_of(result, "reply") {
                Some(reply) => format!("{name}: {reply}{did}"),
                None => format!("called {name}{did}"),
            }
        }
        LiveCommand::Enable { hook, .. } | LiveCommand::Disable { hook, .. } => {
            let enabling = matches!(cmd, LiveCommand::Enable { .. });
            let verb = if enabling { "enable" } else { "disable" };
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                return format!("{verb} {name} failed: {why}");
            }
            let persisted = if flag(result, "persisted") {
                ", persisted"
            } else {
                ""
            };
            let target_hook = text_of(result, "hook").or(hook.as_deref());
            let mut line = match (enabling, target_hook) {
                (true, Some(h)) => {
                    format!(
                        "unmuted hook {h} on {name} {}{persisted}",
                        gen_and_hooks(result)
                    )
                }
                (false, Some(h)) => {
                    format!(
                        "muted hook {h} on {name} {}{persisted}",
                        gen_and_hooks(result)
                    )
                }
                (true, None) => format!("enabled {name} {}{persisted}", gen_and_hooks(result)),
                (false, None) => format!("disabled {name} {}{persisted}", gen_and_hooks(result)),
            };
            if let Some(why) = text_of(result, "persist_error") {
                line.push_str("\nnot persisted: ");
                line.push_str(why);
            }
            line
        }
        LiveCommand::Eval { .. } => {
            let timing = format_eval_timing(result);
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                let suffix = if timing.is_empty() {
                    String::new()
                } else {
                    format!(" ({timing})")
                };
                return format!("eval failed{suffix}:\n{why}");
            }
            let applied = result
                .get("applied_effects")
                .or_else(|| result.get("effects_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ipc = result
                .get("ipc_delivered")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut parts: Vec<String> = Vec::new();
            if applied > 0 {
                parts.push(format!("{applied} effect(s) applied"));
            }
            if ipc > 0 {
                parts.push(format!("{ipc} ipc"));
            }
            let fx_part = parts.join(", ");
            let meta = match (fx_part.is_empty(), timing.is_empty()) {
                (true, true) => String::new(),
                (false, true) => format!(" [{fx_part}]"),
                (true, false) => format!(" [{timing}]"),
                (false, false) => format!(" [{fx_part}; {timing}]"),
            };
            match text_of(result, "reply") {
                Some(reply) => format!("eval: {reply}{meta}"),
                None => format!("eval ok{meta}"),
            }
        }
        LiveCommand::Send { topic, .. } => {
            let topic = text_of(result, "topic").unwrap_or(topic);
            if !verdict_ok(result) {
                let why = text_of(result, "error").unwrap_or("no reason given");
                return format!("send {name} ({topic}) failed:\n{why}");
            }
            let applied = result
                .get("applied_effects")
                .or_else(|| result.get("effects"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ipc = result
                .get("ipc_delivered")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let did = format_effect_summary(applied, ipc);
            match text_of(result, "reply") {
                Some(reply) => format!("{name} ({topic}): {reply}{did}"),
                None => format!("sent {topic} to {name}{did}"),
            }
        }
        LiveCommand::Patch { path, .. } | LiveCommand::Revert { path } => {
            let Some(status) = text_of(result, "status") else {
                return pretty();
            };
            let path = text_of(result, "path").unwrap_or(path);
            let reverting = matches!(cmd, LiveCommand::Revert { .. });
            let keep_asked = matches!(cmd, LiveCommand::Patch { keep: true, .. });
            let kept = flag(result, "kept");
            let mut line = match status {
                "applied" if reverting => {
                    format!("reverted {path}: Stage runs the file's own text")
                }
                "applied" if kept => {
                    format!("patched {path}: Stage runs the new text, and it is in the file")
                }
                "applied" if keep_asked => format!(
                    "patched {path} in memory: Stage runs the new text, but it was NOT written to the file"
                ),
                "applied" => format!(
                    "patched {path} in memory: Stage runs the new text, the file is untouched"
                ),
                "not_applied" => format!("not applied: {path} (Stage runs what it ran)"),
                "pending" => {
                    format!("queued: {path} (Relax holds it behind another text for this file)")
                }
                "needs_restart" if kept => format!(
                    "kept {path}: the text needs a fresh process, and Stage restarts into it"
                ),
                "needs_restart" => {
                    format!("needs a restart: {path} (not kept, so it was dropped)")
                }
                "refused" => format!("refused: {path}"),
                "not_live" => format!("not live: {path}"),
                other => format!("{other}: {path}"),
            };
            if let Some(note) = text_of(result, "note") {
                line.push('\n');
                line.push_str(note);
            }
            line
        }
    }
}

fn format_effect_summary(effects: u64, ipc: u64) -> String {
    let mut parts = Vec::new();
    if effects > 0 {
        parts.push(format!("{effects} effect(s) applied"));
    }
    if ipc > 0 {
        parts.push(format!("{ipc} ipc"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(", "))
    }
}

fn format_eval_timing(v: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(c) = v.get("compile_ms").and_then(Value::as_f64) {
        parts.push(format!("compile {c:.2} ms"));
    }
    if let Some(r) = v.get("run_ms").and_then(Value::as_f64) {
        parts.push(format!("run {r:.2} ms"));
    }
    if let Some(f) = v.get("fuel").and_then(Value::as_u64) {
        if f > 0 {
            parts.push(format!("{f} fuel"));
        }
    }
    parts.join(", ")
}

fn string_list(v: &Value, key: &str) -> String {
    let items: Vec<&str> = v
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if items.is_empty() {
        "-".to_owned()
    } else {
        items.join(",")
    }
}

fn format_hook_stats(v: &Value) -> Option<String> {
    let map = v.get("hook_stats").and_then(Value::as_object)?;
    if map.is_empty() {
        return None;
    }
    let parts: Vec<String> = map
        .iter()
        .map(|(hook, st)| {
            let calls = st.get("calls").and_then(Value::as_u64).unwrap_or(0);
            let fuel = st.get("last_fuel").and_then(Value::as_u64).unwrap_or(0);
            let alloc = st
                .get("last_alloc_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("{hook}(calls={calls}, fuel={fuel}, alloc={alloc}B)")
        })
        .collect();
    Some(parts.join(", "))
}

/// Flattened display view for one loaded module row in `stagectl live list`.
struct ListRowView {
    name: String,
    state: &'static str,
    gen: String,
    pri: String,
    stateful: &'static str,
    owner: String,
    hooks: String,
    muted: String,
    kept: &'static str,
    stats: Option<String>,
    fault_line: Option<String>,
}

impl ListRowView {
    fn from_value(row: &Value) -> Self {
        let enabled = row.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let faulted = flag(row, "faulted");
        let state = match (enabled, faulted) {
            (true, false) => "running",
            (false, false) => "paused",
            (true, true) => "faulted",
            (false, true) => "paused/faulted",
        };
        let mut owned = Vec::new();
        if flag(row, "world_owner") {
            owned.push("world");
        }
        if flag(row, "arrange_owner") {
            owned.push("arrange");
        }
        let owner = if owned.is_empty() {
            "-".to_owned()
        } else {
            owned.join(",")
        };
        let behind = row.get("kept_current").and_then(Value::as_bool) == Some(false);
        let kept = match (flag(row, "kept"), behind) {
            (true, true) => "behind",
            (true, false) => "yes",
            (false, _) => "no",
        };
        let fault_line = if faulted {
            let why = text_of(row, "last_error").unwrap_or("no reason given");
            Some(first_line(why).to_owned())
        } else {
            None
        };
        Self {
            name: text_of(row, "name").unwrap_or("?").to_owned(),
            state,
            gen: row
                .get("gen")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .to_string(),
            pri: row
                .get("priority")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .to_string(),
            stateful: if flag(row, "has_state") { "yes" } else { "no" },
            owner,
            hooks: string_list(row, "hooks"),
            muted: string_list(row, "muted_hooks"),
            kept,
            stats: format_hook_stats(row),
            fault_line,
        }
    }
}

/// Column widths computed over the formatted [`ListRowView`] table.
struct ListColumnWidths {
    name: usize,
    state: usize,
    gen: usize,
    pri: usize,
    stateful: usize,
    owner: usize,
    hooks: usize,
    muted: usize,
}

impl ListColumnWidths {
    fn from_rows(views: &[ListRowView]) -> Self {
        Self {
            name: views.iter().map(|r| r.name.len()).max().unwrap_or(0).max(4),
            state: views
                .iter()
                .map(|r| r.state.len())
                .max()
                .unwrap_or(0)
                .max(5),
            gen: views.iter().map(|r| r.gen.len()).max().unwrap_or(0).max(3),
            pri: views.iter().map(|r| r.pri.len()).max().unwrap_or(0).max(3),
            stateful: 8, // "STATEFUL"
            owner: views
                .iter()
                .map(|r| r.owner.len())
                .max()
                .unwrap_or(0)
                .max(5),
            hooks: views
                .iter()
                .map(|r| r.hooks.len())
                .max()
                .unwrap_or(0)
                .max(5),
            muted: views
                .iter()
                .map(|r| r.muted.len())
                .max()
                .unwrap_or(0)
                .max(5),
        }
    }
}

fn describe_list(result: &Value) -> Option<String> {
    let live = result.get("live")?.as_bool()?;
    let mut out = String::new();
    out.push_str(if live {
        "live: yes"
    } else {
        "live: no (this Stage is not a Relax live session)"
    });
    if result.get("isolated").and_then(Value::as_bool) == Some(true) {
        out.push_str(" (isolated)");
    }
    if let Some(cfg) = text_of(result, "config_path") {
        out.push_str(&format!("\nconfig: {cfg}"));
    }
    if let Some(dir) = text_of(result, "live_dir").or_else(|| text_of(result, "dir")) {
        out.push_str(&format!("\nkept in: {dir}"));
    }
    if let Some(owners) = result.get("owners").and_then(Value::as_object) {
        let world = owners
            .get("world")
            .and_then(Value::as_str)
            .unwrap_or("none");
        let arrange = owners
            .get("arrange")
            .and_then(Value::as_str)
            .unwrap_or("none");
        out.push_str(&format!("\nowners: world={world}  arrange={arrange}"));
    }
    let modules = result.get("modules").and_then(Value::as_array);
    match modules {
        Some(rows) if !rows.is_empty() => {
            let views: Vec<ListRowView> = rows.iter().map(ListRowView::from_value).collect();
            let w = ListColumnWidths::from_rows(&views);
            let (w_name, w_state, w_gen, w_pri, w_stf, w_own, w_hks, w_mut) = (
                w.name, w.state, w.gen, w.pri, w.stateful, w.owner, w.hooks, w.muted,
            );

            out.push_str("\nloaded:");
            out.push_str(&format!(
                "\n  {:<w_name$}  {:<w_state$}  {:>w_gen$}  {:>w_pri$}  {:<w_stf$}  {:<w_own$}  {:<w_hks$}  {:<w_mut$}  KEPT",
                "NAME", "STATE", "GEN", "PRI", "STATEFUL", "OWNER", "HOOKS", "MUTED"
            ));
            for r in &views {
                out.push_str(&format!(
                    "\n  {:<w_name$}  {:<w_state$}  {:>w_gen$}  {:>w_pri$}  {:<w_stf$}  {:<w_own$}  {:<w_hks$}  {:<w_mut$}  {}",
                    r.name, r.state, r.gen, r.pri, r.stateful, r.owner, r.hooks, r.muted, r.kept
                ));
                if let Some(stats) = &r.stats {
                    out.push_str(&format!("\n    stats: {stats}"));
                }
                if let Some(why) = &r.fault_line {
                    out.push_str(&format!("\n    FAULTED: {why}"));
                }
            }
        }
        _ => out.push_str("\nloaded: none"),
    }
    if let Some(rows) = result.get("kept_not_loaded").and_then(Value::as_array) {
        if !rows.is_empty() {
            out.push_str("\nkept, not loaded:");
            for row in rows {
                let name = text_of(row, "name").unwrap_or("?");
                match text_of(row, "error") {
                    Some(why) => out.push_str(&format!("\n  {name}: {}", first_line(why))),
                    None => out.push_str(&format!("\n  {name}")),
                }
            }
        }
    }
    if let Some(tree) = result.get("tree").filter(|t| !t.is_null()) {
        let text = serde_json::to_string(tree).unwrap_or_else(|_| tree.to_string());
        out.push_str(&format!("\ntree: {text}"));
    }
    Some(out)
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// `text` as a terminal may show it: compiler text can quote the guest's own source, so every
/// control character but a newline or a tab becomes `?`.
pub(super) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '?'
            } else {
                c
            }
        })
        .collect()
}
