//! Human-readable summary formatting for [`ControlResponse`] replies (`inspect`, plugin/template/
//! probe status, zoom, window/app actions).

use glyph_port::{ControlCommand, ControlResponse};

pub(crate) fn format_inspect_human(val: &serde_json::Value) -> String {
    let mut out = String::from("Stage Inspect\n");
    format_inspect_timing(val, &mut out);
    format_inspect_resources(val, &mut out);
    format_inspect_reload_and_extensions(val, &mut out);
    format_inspect_layout(val, &mut out);
    out
}

fn format_inspect_timing(val: &serde_json::Value, out: &mut String) {
    let f = |key: &str| val.get(key).and_then(serde_json::Value::as_f64);
    let u = |key: &str| val.get(key).and_then(serde_json::Value::as_u64);

    out.push_str(&format!(
        "  uptime:     {:.1}s   frames: {}   fps: {:.1}   jank20: {}   wake_hz: {:.1}\n",
        f("uptime_secs").unwrap_or(0.0),
        u("total_frames").unwrap_or(0),
        f("fps").unwrap_or(0.0),
        u("jank20_count").unwrap_or(0),
        f("wake_hz").unwrap_or(0.0),
    ));
    out.push_str(&format!(
        "  render ms:  p50={:.2}  p95={:.2}  max={:.2}  avg={:.2}\n",
        f("render_ms_p50").unwrap_or(0.0),
        f("render_ms_p95").unwrap_or(0.0),
        f("render_ms_max").unwrap_or(0.0),
        f("render_ms_avg").unwrap_or(0.0),
    ));
    let has_pacing = u("overpaced").is_some()
        || u("acquire_blocked").is_some()
        || u("gated").is_some()
        || val.get("dt_burst").is_some();
    if has_pacing {
        let dt_burst_part = match val.get("dt_burst").and_then(serde_json::Value::as_object) {
            Some(dt) => {
                let df = |k: &str| dt.get(k).and_then(serde_json::Value::as_f64).unwrap_or(0.0);
                format!(
                    "  dt_burst(p50={:.2} p95={:.2} max={:.2} ms)",
                    df("p50_ms"),
                    df("p95_ms"),
                    df("max_ms"),
                )
            }
            None => String::new(),
        };
        out.push_str(&format!(
            "  pacing:     overpaced={}  acquire_blocked={}  gated={}{dt_burst_part}\n",
            u("overpaced").unwrap_or(0),
            u("acquire_blocked").unwrap_or(0),
            u("gated").unwrap_or(0),
        ));
    }
    let fmt_latency = |key: &str| {
        val.get(key)
            .and_then(serde_json::Value::as_object)
            .map(|obj| {
                let lf = |k: &str| {
                    obj.get(k)
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0)
                };
                let n = obj
                    .get("sample_count")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                format!(
                    "{key}(p50={:.2} p95={:.2} max={:.2} n={n})",
                    lf("p50_ms"),
                    lf("p95_ms"),
                    lf("max_ms"),
                )
            })
    };
    let lat_parts: Vec<String> = ["key_to_present", "cells_to_present"]
        .into_iter()
        .filter_map(fmt_latency)
        .collect();
    if !lat_parts.is_empty() {
        out.push_str(&format!(
            "  queue ms:   {}  [to queue.present]\n",
            lat_parts.join("  ")
        ));
    }
}

fn format_inspect_resources(val: &serde_json::Value, out: &mut String) {
    let f = |key: &str| val.get(key).and_then(serde_json::Value::as_f64);
    let u = |key: &str| val.get(key).and_then(serde_json::Value::as_u64);

    let cpu_part = match f("process_cpu_ms") {
        Some(ms) => format!("  cpu={ms:.1} ms"),
        None => String::new(),
    };
    let vram_part = match (u("vram_usage_bytes"), u("vram_budget_bytes")) {
        (Some(used), Some(budget)) => format!(
            "  vram={:.1}/{:.1} MiB",
            used as f64 / (1024.0 * 1024.0),
            budget as f64 / (1024.0 * 1024.0)
        ),
        _ => String::new(),
    };
    match u("rss_kib") {
        Some(kib) => out.push_str(&format!(
            "  memory:     rss={:.1} MiB ({kib} KiB){cpu_part}{vram_part}\n",
            (kib as f64) / 1024.0
        )),
        None => out.push_str(&format!("  memory:     rss=n/a{cpu_part}{vram_part}\n")),
    }
    if let Some(passes) = val
        .get("gpu_passes_ms")
        .and_then(serde_json::Value::as_object)
    {
        if !passes.is_empty() {
            let parts: Vec<String> = passes
                .iter()
                .filter_map(|(k, v)| v.as_f64().map(|ms| format!("{k}={ms:.2}ms")))
                .collect();
            if !parts.is_empty() {
                out.push_str(&format!("  gpu passes: {}\n", parts.join("  ")));
            }
        }
    }
}

fn format_inspect_reload_and_extensions(val: &serde_json::Value, out: &mut String) {
    let u = |key: &str| val.get(key).and_then(serde_json::Value::as_u64);

    out.push_str(&format!(
        "  reload:     config_gen={}  shader_gen={}\n",
        u("config_gen").unwrap_or(0),
        u("shader_gen").unwrap_or(0),
    ));
    if let Some(cfg_err) = val.get("config_error").and_then(serde_json::Value::as_str) {
        if !cfg_err.is_empty() {
            out.push_str(&format!("  cfg error:  {cfg_err}\n"));
        }
    }
    format_inspect_extensions(val, out);
    if let Some(sh_errs) = val
        .get("shader_errors")
        .and_then(serde_json::Value::as_object)
    {
        for (name, err) in sh_errs {
            if let Some(msg) = err.as_str() {
                out.push_str(&format!("  shader err: {name}: {msg}\n"));
            }
        }
    }
}

fn format_inspect_layout(val: &serde_json::Value, out: &mut String) {
    let u = |key: &str| val.get(key).and_then(serde_json::Value::as_u64);
    let b = |key: &str| val.get(key).and_then(serde_json::Value::as_bool);

    out.push_str(&format!(
        "  layout:     outputs={}  workspaces={}  windows={}\n",
        u("output_count").unwrap_or(0),
        u("workspace_count").unwrap_or(0),
        u("window_count").unwrap_or(0),
    ));
    if let Some(p) = val.get("providers").and_then(serde_json::Value::as_object) {
        let pu = |k: &str| p.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
        out.push_str(&format!(
            "  providers:  terminal={}  scene3d={}  wayland={}  ring={}  remote={}\n",
            pu("terminal"),
            pu("scene3d"),
            pu("wayland"),
            pu("external_ring"),
            pu("remote_stream"),
        ));
    }
    out.push_str(&format!(
        "  gpu:        textures={}  dmabuf={} (dmabuf_frames={}, shm_frames={})\n",
        u("gpu_textures").unwrap_or(0),
        if b("dmabuf_enabled").unwrap_or(false) {
            "on"
        } else {
            "off"
        },
        u("dmabuf_frames").unwrap_or(0),
        u("shm_frames").unwrap_or(0),
    ));
    out.push_str(&format!(
        "  apps:       tracked={}  cached={}\n",
        u("tracked_apps").unwrap_or(0),
        u("cached_apps").unwrap_or(0),
    ));
    let adapters: Vec<&str> = val
        .get("adapters")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let adapters_label = if adapters.is_empty() {
        "none".to_owned()
    } else {
        adapters.join(", ")
    };
    out.push_str(&format!("  adapters:   {adapters_label}"));
}

/// Keep host- or user-supplied text on one terminal line with no control sequences.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn str_field(val: &serde_json::Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(one_line)
}

/// Plugin, template and probe lines of `inspect`; each is omitted when the host sends no field.
fn format_inspect_extensions(val: &serde_json::Value, out: &mut String) {
    let u = |key: &str| val.get(key).and_then(serde_json::Value::as_u64);
    let mut parts = Vec::new();
    if let Some(gen) = u("plugin_gen") {
        parts.push(format!("plugin_gen={gen}"));
    }
    if let Some(n) = u("plugin_generations_loaded") {
        parts.push(format!("plugin_loads={n}"));
    }
    if let Some(n) = u("template_count") {
        parts.push(format!("templates={n}"));
    }
    if !parts.is_empty() {
        out.push_str(&format!("  extensions: {}\n", parts.join("  ")));
    }
    if val.get("isolated").and_then(serde_json::Value::as_bool) == Some(true) {
        out.push_str("  isolated:   yes\n");
    }
    if let Some(cfg) = str_field(val, "config_path") {
        out.push_str(&format!("  config:     {cfg}\n"));
    }
    if let Some(live_dir) = str_field(val, "live_dir") {
        out.push_str(&format!("  live dir:   {live_dir}\n"));
    }
    if let Some(err) = str_field(val, "plugin_error") {
        out.push_str(&format!("  plugin err: {err}\n"));
    }
    let probes = val.get("active_probes").and_then(|v| v.as_array());
    for probe in probes.into_iter().flatten() {
        if probe.get("active").and_then(serde_json::Value::as_bool) != Some(false) {
            out.push_str(&format!("  probe:      {}\n", format_probe(probe)));
        }
    }
    if let Some(log_path) = str_field(val, "log_path") {
        out.push_str(&format!("  log path:   {log_path}\n"));
    }
    if let Some(err) = str_field(val, "last_error") {
        out.push_str(&format!("  last error: {err}\n"));
    }
    if let Some(events) = val.get("recent_events").and_then(|v| v.as_array()) {
        if !events.is_empty() {
            if let Some(last) = events.last() {
                let lvl = str_field(last, "level").unwrap_or_else(|| "info".to_owned());
                let cat = str_field(last, "category").unwrap_or_else(|| "stage".to_owned());
                let msg = str_field(last, "message").unwrap_or_default();
                out.push_str(&format!(
                    "  events:     {} buffered (latest [{lvl}/{cat}] {msg})\n",
                    events.len()
                ));
            }
        }
    }
}

fn format_probe(probe: &serde_json::Value) -> String {
    let mut line = format!(
        "{} [{}]",
        str_field(probe, "id").unwrap_or_else(|| "?".to_owned()),
        str_field(probe, "severity").unwrap_or_else(|| "?".to_owned()),
    );
    if let Some(label) = str_field(probe, "label") {
        line.push_str(&format!(" {label}"));
    }
    line
}

fn format_plugin_status(val: &serde_json::Value) -> Option<String> {
    let b = |key: &str| val.get(key).and_then(serde_json::Value::as_bool);
    let u = |key: &str| val.get(key).and_then(serde_json::Value::as_u64);
    let enabled = b("enabled")?;
    let mut out = format!(
        "Plugin Status\n  dev plugins: {}\n  active:      {}\n  gen:         {}   loads: {}",
        if enabled { "enabled" } else { "disabled" },
        if b("using_builtin_fallback").unwrap_or(true) {
            "built-in glyph-ui".to_owned()
        } else {
            str_field(val, "name").unwrap_or_else(|| "plugin".to_owned())
        },
        u("gen").unwrap_or(0),
        u("generations_loaded").unwrap_or(0),
    );
    if b("generation_warning") == Some(true) {
        out.push_str(" (restart soon)");
    }
    for (key, title) in [("path", "path"), ("allow_dir", "allow dir")] {
        if let Some(v) = str_field(val, key) {
            out.push_str(&format!("\n  {:<12} {v}", format!("{title}:")));
        }
    }
    if let Some(ms) = val.get("last_reload_ms").and_then(|v| v.as_f64()) {
        out.push_str(&format!("\n  last reload: {ms:.1} ms"));
    }
    if let Some(err) = str_field(val, "last_error") {
        out.push_str(&format!("\n  last error:  {err}"));
    }
    Some(out)
}

fn format_plugin_reload(val: &serde_json::Value) -> Option<String> {
    let gen = val.get("gen")?.as_u64()?;
    let name = str_field(val, "name").unwrap_or_else(|| "plugin".to_owned());
    let mut out = format!("plugin reloaded: {name} gen={gen}");
    if let Some(ms) = val.get("reload_ms").and_then(|v| v.as_f64()) {
        out.push_str(&format!(" reload={ms:.1}ms"));
    }
    if let Some(path) = str_field(val, "path") {
        out.push_str(&format!("\n  path: {path}"));
    }
    Some(out)
}

/// A list reply is either a bare array or an object holding it under `key`.
fn list_items<'a>(val: &'a serde_json::Value, key: &str) -> Option<&'a Vec<serde_json::Value>> {
    val.as_array().or_else(|| val.get(key)?.as_array())
}

fn format_template_list(val: &serde_json::Value) -> Option<String> {
    let items = list_items(val, "templates")?;
    if items.is_empty() {
        return Some("no templates installed".to_owned());
    }
    let lines: Vec<String> = items
        .iter()
        .map(|item| {
            let mut line = str_field(item, "id").unwrap_or_else(|| "?".to_owned());
            let shown = item.get("active").or_else(|| item.get("visible"));
            match shown.and_then(serde_json::Value::as_bool) {
                Some(true) => line.push_str("  visible"),
                Some(false) => line.push_str("  hidden"),
                None => {}
            }
            if let Some(title) = str_field(item, "title") {
                line.push_str(&format!("  {title}"));
            }
            line
        })
        .collect();
    Some(lines.join("\n"))
}

fn format_probe_list(val: &serde_json::Value) -> Option<String> {
    let items = list_items(val, "probes")?;
    if items.is_empty() {
        return Some("no probes installed".to_owned());
    }
    let lines: Vec<String> = items
        .iter()
        .map(|item| {
            let state = match item.get("active").and_then(serde_json::Value::as_bool) {
                Some(true) => "ACTIVE",
                Some(false) => "idle  ",
                None => "?     ",
            };
            let mut line = format!("{state}  {}", format_probe(item));
            if let Some(n) = item.get("trigger_count").and_then(|v| v.as_u64()) {
                line.push_str(&format!("  (triggered {n}x)"));
            }
            if let Some(err) = str_field(item, "last_error") {
                line.push_str(&format!("  error: {err}"));
            }
            line
        })
        .collect();
    Some(lines.join("\n"))
}

fn format_zoom_response(result: &serde_json::Value) -> Option<String> {
    let target = str_field(result, "target").unwrap_or_else(|| "content".to_owned());
    let px = result
        .get("font_px")
        .and_then(serde_json::Value::as_f64)
        .map(|v| v.round() as i64)?;
    let default_px = result
        .get("default_font_px")
        .and_then(serde_json::Value::as_f64)
        .map(|v| v.round() as i64);
    let has_override = result.get("override_font_px").is_some_and(|v| !v.is_null());
    let cols = result.get("cols").and_then(serde_json::Value::as_u64);
    let rows = result.get("rows").and_then(serde_json::Value::as_u64);
    Some(match (cols, rows) {
        (Some(c), Some(r)) if has_override => format!("{target}: {px}px ({c}×{r})"),
        (Some(c), Some(r)) => format!("{target}: default {px}px ({c}×{r})"),
        _ if has_override => match default_px {
            Some(d) => format!("{target}: {px}px (default {d}px)"),
            None => format!("{target}: {px}px"),
        },
        _ => format!("{target}: default {px}px"),
    })
}

pub(crate) fn format_response_human(cmd: &ControlCommand, resp: &ControlResponse) -> String {
    let Some(result) = &resp.result else {
        return "ok".to_owned();
    };
    let pretty = || serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    match cmd {
        ControlCommand::Ping => {
            let ver = result
                .get("version")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            format!("pong (v{ver})")
        }
        ControlCommand::Inspect => format_inspect_human(result),
        ControlCommand::KillApp { pid } => format!("killed pid {pid}"),
        ControlCommand::StopGroup { group } => {
            if result.get("stopping").and_then(serde_json::Value::as_bool) == Some(true) {
                format!("stopping group {group}")
            } else {
                format!("armed: run again within 3 s to stop group {group}")
            }
        }
        ControlCommand::PluginStatus => format_plugin_status(result).unwrap_or_else(pretty),
        ControlCommand::ReloadPlugin { .. } => format_plugin_reload(result).unwrap_or_else(pretty),
        ControlCommand::ResetPlugin => match result.get("gen").and_then(|v| v.as_u64()) {
            Some(gen) => format!("plugin reset to built-in glyph-ui (gen={gen})"),
            None => "plugin reset to built-in glyph-ui".to_owned(),
        },
        ControlCommand::UpsertTemplate { template } => match str_field(template, "id") {
            Some(id) => format!("template '{id}' installed"),
            None => "template installed".to_owned(),
        },
        ControlCommand::UpsertProbe { probe } => match str_field(probe, "id") {
            Some(id) => format!("probe '{id}' installed"),
            None => "probe installed".to_owned(),
        },
        ControlCommand::RemoveTemplate { id } => format_removed("template", id, result),
        ControlCommand::RemoveProbe { id } => format_removed("probe", id, result),
        ControlCommand::ListTemplates => format_template_list(result).unwrap_or_else(pretty),
        ControlCommand::ListProbes => format_probe_list(result).unwrap_or_else(pretty),
        ControlCommand::SpawnTerminal { .. }
        | ControlCommand::SpawnRepoScene { .. }
        | ControlCommand::SpawnRemoteTty { .. }
        | ControlCommand::ConnectRemoteStream { .. } => {
            match (
                result.get("window_id").and_then(serde_json::Value::as_u64),
                result.get("surface_id").and_then(serde_json::Value::as_u64),
            ) {
                (Some(wid), Some(sid)) => format!("opened window {wid} (surface {sid})"),
                _ => pretty(),
            }
        }
        ControlCommand::SpawnApp { .. } => {
            match result.get("pid").and_then(serde_json::Value::as_u64) {
                Some(pid) => format!("launched app (pid {pid})"),
                None => pretty(),
            }
        }
        ControlCommand::AttachTerminal { .. } => {
            match (
                result.get("window_id").and_then(serde_json::Value::as_u64),
                result
                    .get("already_open")
                    .and_then(serde_json::Value::as_bool),
            ) {
                (Some(wid), Some(true)) => format!("focused window {wid}"),
                (Some(wid), Some(false)) => format!("attached terminal in window {wid}"),
                _ => pretty(),
            }
        }
        ControlCommand::RenameTerminal { .. } => {
            let label = result.get("label").and_then(serde_json::Value::as_str);
            match (str_field(result, "terminal"), label) {
                (Some(key), Some("")) => format!("clearing the label of {key}"),
                (Some(key), Some(label)) => format!("labelling {key} \"{}\"", one_line(label)),
                _ => pretty(),
            }
        }
        ControlCommand::ResetCamera => {
            match result.get("output_id").and_then(serde_json::Value::as_u64) {
                Some(oid) => format!("camera reset on output {oid}"),
                None => "camera reset".to_owned(),
            }
        }
        ControlCommand::SaveState => match str_field(result, "path") {
            Some(path) => format!("saved state to {path}"),
            None => "state saved".to_owned(),
        },
        ControlCommand::TogglePalette { .. } => {
            if result.get("open").and_then(serde_json::Value::as_bool) == Some(true) {
                match str_field(result, "query") {
                    Some(q) => format!("palette opened ({q})"),
                    None => "palette opened".to_owned(),
                }
            } else {
                "palette closed".to_owned()
            }
        }
        ControlCommand::SetGuideWindow { .. } => {
            if result.get("open").and_then(serde_json::Value::as_bool) == Some(true) {
                match str_field(result, "section") {
                    Some(sec) => format!("guide opened ({sec})"),
                    None => "guide opened".to_owned(),
                }
            } else {
                "guide closed".to_owned()
            }
        }
        ControlCommand::SetDockTab { .. } => match str_field(result, "tab") {
            Some(tab) => format!("dock tab: {tab}"),
            None => "dock tab updated".to_owned(),
        },
        ControlCommand::SetFileViewer { .. } => {
            if result.get("open").and_then(serde_json::Value::as_bool) == Some(true) {
                match (
                    str_field(result, "path"),
                    result.get("line").and_then(serde_json::Value::as_u64),
                ) {
                    (Some(p), Some(l)) => format!("viewer opened ({p}:{l})"),
                    (Some(p), None) => format!("viewer opened ({p})"),
                    _ => "viewer opened".to_owned(),
                }
            } else {
                "viewer closed".to_owned()
            }
        }
        ControlCommand::SetSpawnModal { .. } => {
            if result.get("open").and_then(serde_json::Value::as_bool) == Some(true) {
                match str_field(result, "mode") {
                    Some(m) => format!("spawn modal opened ({m})"),
                    None => "spawn modal opened".to_owned(),
                }
            } else {
                "spawn modal closed".to_owned()
            }
        }
        ControlCommand::ZoomContent { .. } => format_zoom_response(result).unwrap_or_else(pretty),
        ControlCommand::Input { .. } => format_input_response(result).unwrap_or_else(pretty),
        ControlCommand::ListElements { .. } => format_elements(result).unwrap_or_else(pretty),
        _ => pretty(),
    }
}

fn rect_text(val: &serde_json::Value) -> Option<String> {
    let nums: Vec<f64> = val
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_f64)
        .collect();
    let [x, y, w, h] = nums[..] else {
        return None;
    };
    Some(format!("{x:.0},{y:.0} {w:.0}x{h:.0}"))
}

/// One element as a line: its layer, id, rect and label.
fn element_text(el: &serde_json::Value) -> Option<String> {
    let layer = str_field(el, "layer")?;
    let mut out = layer;
    if let Some(id) = str_field(el, "id") {
        out.push(' ');
        out.push_str(&one_line(&id));
    }
    if let Some(rect) = el.get("rect").and_then(rect_text) {
        out.push_str(&format!(" [{rect}]"));
    }
    if let Some(label) = str_field(el, "label") {
        out.push_str(&format!(" \"{}\"", one_line(&label)));
    }
    Some(out)
}

/// `input`: what was delivered, where, and what was under the pointer.
fn format_input_response(result: &serde_json::Value) -> Option<String> {
    let kind = str_field(result, "kind")?;
    let delivered = result.get("delivered")?.as_array()?.len();
    let mut out = format!("{kind}: {delivered} event(s)");
    if let Some(output) = result.get("output").and_then(serde_json::Value::as_u64) {
        out.push_str(&format!(" to output {output}"));
    }
    if let Some([x, y]) = result
        .get("at")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
    {
        if let (Some(x), Some(y)) = (x.as_f64(), y.as_f64()) {
            out.push_str(&format!(" at {x:.0},{y:.0}"));
        }
    }
    match result.get("hit") {
        Some(hit) if !hit.is_null() => {
            out.push_str(&format!(" on {}", element_text(hit)?));
        }
        Some(_) => out.push_str(" on nothing"),
        None => {}
    }
    Some(out)
}

/// `elements`: one line per element, topmost first.
fn format_elements(result: &serde_json::Value) -> Option<String> {
    let elements = list_items(result, "elements")?;
    if elements.is_empty() {
        return Some("no elements".to_owned());
    }
    let many_outputs = list_items(result, "outputs").is_some_and(|o| o.len() > 1);
    let mut lines = Vec::with_capacity(elements.len());
    for el in elements {
        let line = element_text(el)?;
        match el.get("output").and_then(serde_json::Value::as_u64) {
            Some(output) if many_outputs => lines.push(format!("output {output}: {line}")),
            _ => lines.push(line),
        }
    }
    Some(lines.join("\n"))
}

fn format_removed(noun: &str, id: &str, result: &serde_json::Value) -> String {
    let id = one_line(id);
    if result.get("removed").and_then(serde_json::Value::as_bool) == Some(false) {
        format!("{noun} '{id}' was not installed")
    } else {
        format!("{noun} '{id}' removed")
    }
}
