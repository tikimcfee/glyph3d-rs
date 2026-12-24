//! Subcommand parsers for inspection/capture, UI overlays, config/shader/debug/plugin control,
//! and template/probe registry verbs.

use glyph_port::{ControlCommand, DebugOverlayPatch, ShaderSource, StageShaderKind};
use glyph_wm::OutputId;

use crate::args::{parse_on_off, parse_u64_arg, reject_extra_args, split_flag_value, ArgCursor};
use crate::stagectl_tour;
use crate::types::{ParsedAction, PayloadKind};

pub(crate) fn parse_frames_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut reset = false;
    let mut include_raw = false;
    for (idx, arg) in args.iter().enumerate() {
        if idx >= literal_from {
            return Err(format!("unexpected argument '{arg}' for 'frames'"));
        }
        match arg.as_str() {
            "--reset" => reset = true,
            "--raw" => include_raw = true,
            other => return Err(format!("unknown option '{other}' for 'frames'")),
        }
    }
    Ok(ParsedAction::Command(ControlCommand::SampleFrames {
        reset,
        include_raw,
    }))
}

pub(crate) fn parse_scene_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut output_id: Option<OutputId> = None;
    let mut cursor = ArgCursor::new(args, literal_from);
    while cursor.peek().is_some() {
        if let Some(val) = cursor.take_value_flag("--output", "--output requires an output ID")? {
            output_id = Some(OutputId(parse_u64_arg("--output", val)?));
            continue;
        }
        if let Some((arg, _)) = cursor.next() {
            return Err(format!("unexpected argument '{arg}' for 'scene'"));
        }
    }
    Ok(ParsedAction::Command(ControlCommand::DumpScene {
        output_id,
    }))
}

pub(crate) fn parse_shot_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut output_id: Option<OutputId> = None;
    let mut path: Option<String> = None;
    let mut cursor = ArgCursor::new(args, literal_from);
    while cursor.peek().is_some() {
        if let Some(val) = cursor.take_value_flag("--output", "--output requires an output ID")? {
            output_id = Some(OutputId(parse_u64_arg("--output", val)?));
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'shot'"));
        }
        if path.is_none() {
            if arg.trim().is_empty() {
                return Err("shot <PATH> must not be empty".to_owned());
            }
            path = Some(arg.to_owned());
        } else {
            return Err(format!("unexpected extra argument '{arg}' for 'shot'"));
        }
    }
    let path = path.ok_or_else(|| "usage: stagectl shot <PATH> [--output ID]".to_owned())?;
    Ok(ParsedAction::Command(ControlCommand::CaptureOutput {
        output_id,
        path,
    }))
}

pub(crate) fn parse_apps_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut refresh = false;
    for (idx, arg) in args.iter().enumerate() {
        if idx >= literal_from {
            return Err(format!("unexpected argument '{arg}' for 'apps'"));
        }
        match arg.as_str() {
            "--refresh" => refresh = true,
            other => return Err(format!("unknown option '{other}' for 'apps'")),
        }
    }
    if refresh {
        Ok(ParsedAction::Command(ControlCommand::RefreshAppCache))
    } else {
        Ok(ParsedAction::Command(ControlCommand::ListApps))
    }
}

pub(crate) fn parse_kill_subcommand(args: &[String]) -> Result<ParsedAction, String> {
    if args.len() != 1 {
        return Err("usage: stagectl kill <PID>".to_owned());
    }
    let pid = args[0]
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("invalid PID '{}' (expected positive integer)", args[0]))?;
    if pid == 0 {
        return Err("invalid PID '0' (expected positive integer)".to_owned());
    }
    Ok(ParsedAction::Command(ControlCommand::KillApp { pid }))
}

pub(crate) fn parse_stop_group_subcommand(args: &[String]) -> Result<ParsedAction, String> {
    match args {
        [group] if !group.trim().is_empty() => {
            Ok(ParsedAction::Command(ControlCommand::StopGroup {
                group: group.trim().to_owned(),
            }))
        }
        _ => Err("usage: stagectl stop-group <GROUP> (twice within 3 s)".to_owned()),
    }
}

pub(crate) fn parse_adapter_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    if args.len() != 1 || args[0].trim().is_empty() {
        return Err("usage: stagectl adapter <NAME>".to_owned());
    }
    if literal_from > 0 && args[0].starts_with('-') {
        return Err(format!("unknown option '{}' for 'adapter'", args[0]));
    }
    Ok(ParsedAction::Command(ControlCommand::QueryAdapter {
        name: args[0].clone(),
    }))
}

pub(crate) fn parse_palette_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    if args.is_empty() {
        return Ok(ParsedAction::Command(ControlCommand::TogglePalette {
            prefix: None,
        }));
    }
    if literal_from > 0 && args[0].starts_with('-') {
        return Err(format!("unknown option '{}' for 'palette'", args[0]));
    }
    Ok(ParsedAction::Command(ControlCommand::TogglePalette {
        prefix: Some(args.join(" ")),
    }))
}

pub(crate) fn parse_guide_subcommand(args: &[String]) -> Result<ParsedAction, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("usage: stagectl guide <open [SECTION] | close>".to_owned());
    };
    match sub.as_str() {
        "open" => {
            let section = if rest.is_empty() {
                None
            } else {
                let joined = rest.join(" ");
                let trimmed = joined.trim();
                if trimmed.is_empty() {
                    return Err("guide open [SECTION] must not be empty".to_owned());
                }
                Some(trimmed.to_owned())
            };
            Ok(ParsedAction::Command(ControlCommand::SetGuideWindow {
                open: true,
                section,
            }))
        }
        "close" => {
            reject_extra_args("guide close", rest)?;
            Ok(ParsedAction::Command(ControlCommand::SetGuideWindow {
                open: false,
                section: None,
            }))
        }
        other => Err(format!(
            "unknown guide subcommand '{other}' (expected 'open' or 'close')"
        )),
    }
}

pub(crate) fn parse_viewer_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("usage: stagectl viewer <open <PATH> [--line N] | close>".to_owned());
    };
    let rest_literal_from = literal_from.saturating_sub(1);
    match sub.as_str() {
        "open" => {
            let mut path: Option<String> = None;
            let mut line: Option<u32> = None;
            let mut cursor = ArgCursor::new(rest, rest_literal_from);
            while cursor.peek().is_some() {
                if let Some(raw) =
                    cursor.take_value_flag("--line", "--line requires a positive line number")?
                {
                    let parsed = raw
                        .parse::<u32>()
                        .ok()
                        .filter(|&n| n >= 1)
                        .ok_or_else(|| format!("invalid --line '{raw}' (expected >= 1)"))?;
                    line = Some(parsed);
                    continue;
                }
                let Some((arg, is_lit)) = cursor.next() else {
                    break;
                };
                if !is_lit && arg.starts_with('-') {
                    return Err(format!("unknown option '{arg}' for 'viewer open'"));
                }
                if path.is_none() {
                    if arg.trim().is_empty() {
                        return Err("viewer open <PATH> must not be empty".to_owned());
                    }
                    path = Some(arg.to_owned());
                } else {
                    return Err(format!(
                        "unexpected extra argument '{arg}' for 'viewer open'"
                    ));
                }
            }
            let path =
                path.ok_or_else(|| "usage: stagectl viewer open <PATH> [--line N]".to_owned())?;
            Ok(ParsedAction::Command(ControlCommand::SetFileViewer {
                open: true,
                path: Some(path),
                line,
            }))
        }
        "close" => {
            reject_extra_args("viewer close", rest)?;
            Ok(ParsedAction::Command(ControlCommand::SetFileViewer {
                open: false,
                path: None,
                line: None,
            }))
        }
        other => Err(format!(
            "unknown viewer subcommand '{other}' (expected 'open' or 'close')"
        )),
    }
}

pub(crate) fn parse_tour_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut start_step: usize = 1;
    let mut cursor = ArgCursor::new(args, literal_from);
    while cursor.peek().is_some() {
        let Some(raw_step) =
            cursor.take_value_flag("--step", "--step requires a step number (1-6)")?
        else {
            let (arg, _) = cursor.next().unwrap();
            return Err(format!(
                "unexpected argument '{arg}' for 'tour' (usage: stagectl tour [--step N])"
            ));
        };
        let n = raw_step.trim().parse::<usize>().map_err(|_| {
            format!(
                "invalid --step value '{raw_step}' (expected 1-{})",
                stagectl_tour::TOUR_STEP_COUNT
            )
        })?;
        if n == 0 || n > stagectl_tour::TOUR_STEP_COUNT {
            return Err(format!(
                "--step must be between 1 and {} (got {n})",
                stagectl_tour::TOUR_STEP_COUNT
            ));
        }
        start_step = n;
    }
    Ok(ParsedAction::Tour { start_step })
}

pub(crate) fn parse_dock_tab_subcommand(args: &[String]) -> Result<ParsedAction, String> {
    let Some((raw, rest)) = args.split_first() else {
        return Err("usage: stagectl dock-tab <workspace|apps>".to_owned());
    };
    reject_extra_args("dock-tab", rest)?;
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "workspace" | "apps" => Ok(ParsedAction::Command(ControlCommand::SetDockTab {
            tab: normalized,
        })),
        _ => Err(format!(
            "unknown dock tab '{raw}' (expected 'workspace' or 'apps')"
        )),
    }
}

pub(crate) fn parse_settings_subcommand(args: &[String]) -> Result<ParsedAction, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(
            "usage: stagectl settings <open [keybindings|colors|fonts|geometry|behavior] | close>"
                .to_owned(),
        );
    };
    match sub.as_str() {
        "open" => {
            if rest.len() > 1 {
                return Err(format!(
                    "unexpected extra argument '{}' for 'settings open'",
                    rest[1]
                ));
            }
            let tab = rest.first().cloned();
            Ok(ParsedAction::Command(ControlCommand::SetSettingsWindow {
                open: true,
                tab,
            }))
        }
        "close" => {
            reject_extra_args("settings close", rest)?;
            Ok(ParsedAction::Command(ControlCommand::SetSettingsWindow {
                open: false,
                tab: None,
            }))
        }
        other => Err(format!(
            "unknown settings subcommand '{other}' (expected 'open' or 'close')"
        )),
    }
}

pub(crate) fn parse_config_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("usage: stagectl config <get | patch <JSON> [--persist]>".to_owned());
    };
    let rest_literal = literal_from.saturating_sub(1);
    match sub.as_str() {
        "get" => {
            reject_extra_args("config get", rest)?;
            Ok(ParsedAction::Command(ControlCommand::GetConfig))
        }
        "patch" => {
            let mut persist = false;
            let mut raw_json: Option<String> = None;
            for (idx, arg) in rest.iter().enumerate() {
                let is_lit = idx >= rest_literal;
                if !is_lit && arg == "--persist" {
                    persist = true;
                } else if !is_lit && arg.starts_with('-') {
                    return Err(format!("unknown option '{arg}' for 'config patch'"));
                } else if raw_json.is_none() {
                    raw_json = Some(arg.clone());
                } else {
                    return Err(format!(
                        "unexpected extra argument '{arg}' for 'config patch'"
                    ));
                }
            }
            let raw_json = raw_json
                .ok_or_else(|| "usage: stagectl config patch <JSON> [--persist]".to_owned())?;
            let patch: serde_json::Value = serde_json::from_str(&raw_json)
                .map_err(|e| format!("invalid JSON for 'config patch': {e}"))?;
            if !patch.is_object() {
                return Err(
                    "config patch JSON must be a JSON object (e.g. '{\"wm\":{}}')".to_owned(),
                );
            }
            Ok(ParsedAction::Command(ControlCommand::PatchConfig {
                patch,
                persist,
            }))
        }
        other => Err(format!(
            "unknown config subcommand '{other}' (expected 'get' or 'patch')"
        )),
    }
}

pub(crate) fn parse_shader_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(
            "usage: stagectl shader <reload <shapes|quad|cells> <FILE> [--inline] | reset <shapes|quad|cells>>"
                .to_owned(),
        );
    };
    let rest_literal = literal_from.saturating_sub(1);
    match sub.as_str() {
        "reload" => {
            let mut inline = false;
            let mut positionals: Vec<String> = Vec::new();
            for (idx, arg) in rest.iter().enumerate() {
                let is_lit = idx >= rest_literal;
                if !is_lit && arg == "--inline" {
                    inline = true;
                } else if !is_lit && arg != "-" && arg.starts_with('-') {
                    return Err(format!("unknown option '{arg}' for 'shader reload'"));
                } else {
                    positionals.push(arg.clone());
                }
            }
            if positionals.len() != 2 {
                return Err(
                    "usage: stagectl shader reload <shapes|quad|cells> <FILE> [--inline]"
                        .to_owned(),
                );
            }
            let shader = StageShaderKind::parse(&positionals[0]).ok_or_else(|| {
                format!(
                    "unknown shader '{}' (expected shapes, quad, or cells)",
                    positionals[0]
                )
            })?;
            let file = positionals[1].clone();
            if file.trim().is_empty() {
                return Err("shader reload <FILE> must not be empty".to_owned());
            }
            if file == "-" {
                inline = true;
            }
            Ok(ParsedAction::ReloadShaderFile {
                shader,
                file,
                inline,
            })
        }
        "reset" => {
            if rest.len() != 1 {
                return Err("usage: stagectl shader reset <shapes|quad|cells>".to_owned());
            }
            let shader = StageShaderKind::parse(&rest[0]).ok_or_else(|| {
                format!(
                    "unknown shader '{}' (expected shapes, quad, or cells)",
                    rest[0]
                )
            })?;
            Ok(ParsedAction::Command(ControlCommand::ReloadShader {
                shader,
                source: ShaderSource::ResetBuiltin,
            }))
        }
        other => Err(format!(
            "unknown shader subcommand '{other}' (expected 'reload' or 'reset')"
        )),
    }
}

pub(crate) fn parse_debug_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    if args.is_empty() {
        return Err(
            "debug requires at least one flag (e.g. --perf-hud on|off, --wireframe on|off, --off)"
                .to_owned(),
        );
    }
    let mut patch = DebugOverlayPatch::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if i >= literal_from {
            return Err(format!(
                "unexpected positional argument '{arg}' for 'debug'"
            ));
        }
        if arg == "--off" {
            patch = DebugOverlayPatch {
                reset: true,
                ..DebugOverlayPatch::default()
            };
            i += 1;
            continue;
        }
        let mut take_bool = |flag_name: &str| -> Result<bool, String> {
            if let Some(val) = split_flag_value(arg, flag_name) {
                i += 1;
                parse_on_off(flag_name, val)
            } else {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{flag_name} requires 'on' or 'off'"))?;
                i += 2;
                parse_on_off(flag_name, val)
            }
        };

        if arg == "--perf-hud" || arg.starts_with("--perf-hud=") {
            patch.perf_hud = Some(take_bool("--perf-hud")?);
        } else if arg == "--wireframe"
            || arg.starts_with("--wireframe=")
            || arg == "--wireframe-bounds"
            || arg.starts_with("--wireframe-bounds=")
        {
            let name = if arg.starts_with("--wireframe-bounds") {
                "--wireframe-bounds"
            } else {
                "--wireframe"
            };
            patch.wireframe_bounds = Some(take_bool(name)?);
        } else if arg == "--clip-boxes" || arg.starts_with("--clip-boxes=") {
            patch.clip_boxes = Some(take_bool("--clip-boxes")?);
        } else if arg == "--hit-boxes" || arg.starts_with("--hit-boxes=") {
            patch.hit_boxes = Some(take_bool("--hit-boxes")?);
        } else if arg == "--overdraw" || arg.starts_with("--overdraw=") {
            patch.overdraw = Some(take_bool("--overdraw")?);
        } else if arg == "--gpu-timestamps" || arg.starts_with("--gpu-timestamps=") {
            patch.gpu_timestamps = Some(take_bool("--gpu-timestamps")?);
        } else {
            return Err(format!("unknown option '{arg}' for 'debug'"));
        }
    }
    Ok(ParsedAction::Command(ControlCommand::PatchDebugOverlay {
        patch,
    }))
}

pub(crate) fn parse_plugin_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    const USAGE_LINE: &str = "usage: stagectl plugin <status | reload [PATH] | reset>";
    let Some((sub, rest)) = args.split_first() else {
        return Err(USAGE_LINE.to_owned());
    };
    let rest_literal = literal_from.saturating_sub(1);
    let command = match sub.as_str() {
        "status" => {
            reject_extra_args("plugin status", rest)?;
            ControlCommand::PluginStatus
        }
        "reset" => {
            reject_extra_args("plugin reset", rest)?;
            ControlCommand::ResetPlugin
        }
        "reload" => {
            if let Some(extra) = rest.get(1) {
                return Err(format!(
                    "unexpected extra argument '{extra}' for 'plugin reload'"
                ));
            }
            let path = rest.first().cloned();
            if let Some(p) = &path {
                if rest_literal > 0 && p.starts_with('-') {
                    return Err(format!("unknown option '{p}' for 'plugin reload'"));
                }
                if p.trim().is_empty() {
                    return Err("plugin reload [PATH] must not be empty".to_owned());
                }
            }
            ControlCommand::ReloadPlugin { path }
        }
        other => {
            return Err(format!(
                "unknown plugin subcommand '{other}' ({USAGE_LINE})"
            ))
        }
    };
    Ok(ParsedAction::Command(command))
}

/// The `set | remove | list` verbs shared by `template` and `probe`.
pub(crate) fn parse_registry_subcommand(
    kind: PayloadKind,
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let noun = kind.noun();
    let usage = format!("usage: stagectl {noun} <set <FILE|-> | remove <ID> | list>");
    let Some((sub, rest)) = args.split_first() else {
        return Err(usage);
    };
    let rest_literal = literal_from.saturating_sub(1);
    match sub.as_str() {
        "set" => parse_set_subcommand(kind, rest, rest_literal),
        "remove" => {
            let [id] = rest else {
                return Err(format!("usage: stagectl {noun} remove <ID>"));
            };
            if id.trim().is_empty() {
                return Err(format!("{noun} remove <ID> must not be empty"));
            }
            if rest_literal > 0 && id.starts_with('-') {
                return Err(format!("unknown option '{id}' for '{noun} remove'"));
            }
            let id = id.clone();
            Ok(ParsedAction::Command(match kind {
                PayloadKind::Template => ControlCommand::RemoveTemplate { id },
                PayloadKind::Probe => ControlCommand::RemoveProbe { id },
            }))
        }
        "list" => {
            reject_extra_args(&format!("{noun} list"), rest)?;
            Ok(ParsedAction::Command(match kind {
                PayloadKind::Template => ControlCommand::ListTemplates,
                PayloadKind::Probe => ControlCommand::ListProbes,
            }))
        }
        other => Err(format!("unknown {noun} subcommand '{other}' ({usage})")),
    }
}

/// `set <FILE|->` for both kinds, plus the flag form of `probe set`.
fn parse_set_subcommand(
    kind: PayloadKind,
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    const PROBE_FLAGS: [&str; 5] = ["--id", "--expr", "--label", "--severity", "--color"];
    let noun = kind.noun();
    let mut file: Option<&String> = None;
    let mut fields = serde_json::Map::new();
    let mut iter = args.iter().enumerate();
    while let Some((idx, arg)) = iter.next() {
        let is_option = idx < literal_from && arg != "-" && arg.starts_with('-');
        if !is_option {
            if file.replace(arg).is_some() {
                return Err(format!(
                    "unexpected extra argument '{arg}' for '{noun} set'"
                ));
            }
            continue;
        }
        let (flag, inline_value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        if kind != PayloadKind::Probe || !PROBE_FLAGS.contains(&flag) {
            return Err(format!("unknown option '{arg}' for '{noun} set'"));
        }
        let value = match inline_value {
            Some(v) => v,
            None => iter
                .next()
                .map(|(_, v)| v.as_str())
                .ok_or_else(|| format!("{flag} requires a value"))?,
        };
        if value.trim().is_empty() {
            return Err(format!("{flag} requires a non-empty value"));
        }
        if flag == "--severity" && !matches!(value, "info" | "warn" | "error") {
            return Err(format!(
                "invalid value '{value}' for --severity (expected info|warn|error)"
            ));
        }
        let key = flag.trim_start_matches('-').to_owned();
        if fields.insert(key, value.into()).is_some() {
            return Err(format!("{flag} given more than once"));
        }
    }

    match file {
        Some(_) if !fields.is_empty() => {
            Err("probe set takes either <FILE|-> or --id/--expr/--label flags, not both".to_owned())
        }
        Some(file) if file.trim().is_empty() => Err(format!("{noun} set <FILE> must not be empty")),
        Some(file) => Ok(ParsedAction::UpsertFile {
            kind,
            file: file.clone(),
        }),
        None if fields.is_empty() => Err(match kind {
            PayloadKind::Template => "usage: stagectl template set <FILE|->".to_owned(),
            PayloadKind::Probe => {
                "usage: stagectl probe set <FILE|-> | --id ID --expr EXPR --label LABEL".to_owned()
            }
        }),
        None => {
            if let Some(missing) = ["id", "expr", "label"]
                .into_iter()
                .find(|key| !fields.contains_key(*key))
            {
                return Err(format!("probe set requires --{missing}"));
            }
            Ok(ParsedAction::Command(
                kind.upsert(serde_json::Value::Object(fields)),
            ))
        }
    }
}
