//! Top-level CLI argument parsing, global option extraction, reusable flag cursor, and shared
//! primitive value parsers for `stagectl`.

use std::ffi::OsString;
use std::path::PathBuf;

use glyph_port::{default_control_socket, ControlCommand};

use crate::parse_input::{parse_elements_subcommand, parse_input_subcommand};
use crate::parse_ops::{
    parse_adapter_subcommand, parse_apps_subcommand, parse_config_subcommand,
    parse_debug_subcommand, parse_dock_tab_subcommand, parse_frames_subcommand,
    parse_guide_subcommand, parse_kill_subcommand, parse_palette_subcommand,
    parse_plugin_subcommand, parse_registry_subcommand, parse_scene_subcommand,
    parse_settings_subcommand, parse_shader_subcommand, parse_shot_subcommand,
    parse_stop_group_subcommand, parse_tour_subcommand, parse_viewer_subcommand,
};
use crate::parse_wm::{
    parse_attach_subcommand, parse_dispatch_subcommand, parse_rename_subcommand,
    parse_spawn_subcommand, parse_wm_subcommand, parse_zoom_subcommand,
};
use crate::stagectl_live;
use crate::types::{CliOutcome, ParsedAction, PayloadKind};

pub(crate) fn parse_u64_arg(flag: &str, raw: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid {flag} value '{raw}' (expected unsigned integer)"))
}

pub(crate) fn parse_usize_arg(what: &str, raw: &str) -> Result<usize, String> {
    raw.trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid {what} value '{raw}' (expected non-negative integer)"))
}

pub(crate) fn parse_f32_arg(what: &str, raw: &str) -> Result<f32, String> {
    let v = raw
        .trim()
        .parse::<f32>()
        .map_err(|_| format!("invalid {what} value '{raw}' (expected finite number)"))?;
    if !v.is_finite() {
        return Err(format!("invalid {what} value '{raw}' (must be finite)"));
    }
    Ok(v)
}

pub(crate) fn parse_on_off(flag: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(format!(
            "invalid value '{raw}' for {flag} (expected on|off)"
        )),
    }
}

pub(crate) fn split_flag_value<'a>(arg: &'a str, name: &str) -> Option<&'a str> {
    arg.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('='))
}

pub(crate) fn reject_extra_args(cmd: &str, args: &[String]) -> Result<(), String> {
    if let Some(first) = args.first() {
        return Err(format!("unexpected argument '{first}' for '{cmd}'"));
    }
    Ok(())
}

/// Cursor over a subcommand's argument slice honoring a `--` literal boundary.
pub(crate) struct ArgCursor<'a> {
    args: &'a [String],
    literal_from: usize,
    idx: usize,
}

impl<'a> ArgCursor<'a> {
    pub(crate) const fn new(args: &'a [String], literal_from: usize) -> Self {
        Self {
            args,
            literal_from,
            idx: 0,
        }
    }

    pub(crate) fn peek(&self) -> Option<(&'a str, bool)> {
        self.args
            .get(self.idx)
            .map(|arg| (arg.as_str(), self.idx >= self.literal_from))
    }

    pub(crate) fn next(&mut self) -> Option<(&'a str, bool)> {
        let item = self.peek()?;
        self.idx += 1;
        Some(item)
    }

    /// Treat the current and all remaining arguments as literals (e.g. after a spawned command
    /// argv starts).
    pub(crate) fn force_literal(&mut self) {
        self.literal_from = self.literal_from.min(self.idx);
    }

    /// Consume `--name VALUE` or `--name=VALUE` if the current non-literal token matches `name`.
    pub(crate) fn take_value_flag(
        &mut self,
        name: &str,
        err_missing: &str,
    ) -> Result<Option<&'a str>, String> {
        let Some((arg, is_lit)) = self.peek() else {
            return Ok(None);
        };
        if is_lit {
            return Ok(None);
        }
        if arg == name {
            let val = self
                .args
                .get(self.idx + 1)
                .map(String::as_str)
                .ok_or_else(|| err_missing.to_owned())?;
            self.idx += 2;
            return Ok(Some(val));
        }
        if let Some(val) = split_flag_value(arg, name) {
            self.idx += 1;
            return Ok(Some(val));
        }
        Ok(None)
    }

    /// Consume `--name VALUE` or `--name=VALUE`, rejecting empty or whitespace-only values.
    pub(crate) fn take_non_empty_flag(
        &mut self,
        name: &str,
        err_missing: &str,
    ) -> Result<Option<&'a str>, String> {
        let Some((arg, is_lit)) = self.peek() else {
            return Ok(None);
        };
        if is_lit {
            return Ok(None);
        }
        if arg == name {
            let val = self
                .args
                .get(self.idx + 1)
                .map(String::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| err_missing.to_owned())?;
            self.idx += 2;
            return Ok(Some(val));
        }
        if let Some(val) = split_flag_value(arg, name) {
            if val.trim().is_empty() {
                return Err(err_missing.to_owned());
            }
            self.idx += 1;
            return Ok(Some(val));
        }
        Ok(None)
    }

    /// Consume an exact non-literal flag token like `--clear` or `--viewer`.
    pub(crate) fn take_flag(&mut self, name: &str) -> bool {
        if matches!(self.peek(), Some((arg, false)) if arg == name) {
            self.idx += 1;
            true
        } else {
            false
        }
    }
}

/// Global CLI options (`--socket`, `--group`, `--json`) extracted across the argv stream.
#[derive(Default)]
struct GlobalOptions {
    socket: Option<PathBuf>,
    group: Option<String>,
    raw_json: bool,
}

impl GlobalOptions {
    fn take_option(
        &mut self,
        arg: &str,
        iter: &mut std::vec::IntoIter<String>,
        allow_group: bool,
    ) -> Result<bool, String> {
        if arg == "--json" {
            self.raw_json = true;
            return Ok(true);
        }
        if arg == "--socket" {
            let val = iter
                .next()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "--socket requires a non-empty path".to_owned())?;
            self.socket = Some(PathBuf::from(val));
            return Ok(true);
        }
        if let Some(val) = split_flag_value(arg, "--socket") {
            if val.is_empty() {
                return Err("--socket requires a non-empty path".to_owned());
            }
            self.socket = Some(PathBuf::from(val));
            return Ok(true);
        }
        if allow_group {
            if arg == "--group" {
                let val = iter
                    .next()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "--group requires a non-empty group name".to_owned())?;
                self.group = Some(val);
                return Ok(true);
            }
            if let Some(val) = split_flag_value(arg, "--group") {
                if val.trim().is_empty() {
                    return Err("--group requires a non-empty group name".to_owned());
                }
                self.group = Some(val.to_owned());
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn resolve_socket(self, env_socket: Option<OsString>) -> Result<(PathBuf, bool), String> {
        if self.socket.is_some() && self.group.is_some() {
            return Err("--socket and --group cannot both be set".to_owned());
        }
        let socket = if let Some(path) = self.socket {
            path
        } else if let Some(grp) = self.group {
            default_control_socket(&grp)?
        } else if let Some(env_path) = env_socket.filter(|v| !v.is_empty()) {
            PathBuf::from(env_path)
        } else {
            default_control_socket("default")?
        };
        Ok((socket, self.raw_json))
    }
}

fn is_subcommand_value_flag(arg: &str, subcommand: Option<&str>) -> bool {
    if subcommand == Some("attach") && arg == "--group" {
        return true;
    }
    if subcommand == Some("live") && matches!(arg, "--hook" | "--file") {
        return true;
    }
    matches!(
        arg,
        "--output"
            | "--id"
            | "--expr"
            | "--label"
            | "--severity"
            | "--color"
            | "--perf-hud"
            | "--wireframe"
            | "--wireframe-bounds"
            | "--clip-boxes"
            | "--hit-boxes"
            | "--overdraw"
            | "--gpu-timestamps"
            | "--split"
            | "--cwd"
            | "--title"
            | "--host"
            | "--line"
            | "--step"
            | "--window"
            | "--target"
    )
}

pub(crate) fn parse_cli(
    args: Vec<String>,
    env_socket: Option<OsString>,
) -> Result<CliOutcome, String> {
    let mut globals = GlobalOptions::default();
    let mut rest: Vec<String> = Vec::new();
    let mut literal_from: usize = usize::MAX;
    let mut after_double_dash = false;
    let mut expect_flag_value = false;
    let mut spawn_app_started_argv = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if after_double_dash || spawn_app_started_argv {
            rest.push(arg);
            continue;
        }
        if expect_flag_value {
            expect_flag_value = false;
            rest.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            literal_from = rest.len();
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(CliOutcome::Help);
        }
        let sub = rest.first().map(String::as_str);
        let allow_group = sub != Some("attach");
        if globals.take_option(&arg, &mut iter, allow_group)? {
            continue;
        }
        if sub.is_some() && is_subcommand_value_flag(&arg, sub) {
            expect_flag_value = true;
        }
        let is_spawn_app_cmd_start =
            rest.len() >= 2 && rest[0] == "spawn" && rest[1] == "app" && !arg.starts_with('-');
        rest.push(arg);
        if is_spawn_app_cmd_start {
            spawn_app_started_argv = true;
        }
    }

    if rest.is_empty() {
        return Err("missing command (try --help)".to_owned());
    }
    if rest[0] == "help" && literal_from > 0 {
        return Ok(CliOutcome::Help);
    }

    let sub_literal_from = literal_from.saturating_sub(1);
    let action = parse_subcommand(&rest[0], &rest[1..], sub_literal_from)?;
    let (socket, raw_json) = globals.resolve_socket(env_socket)?;

    Ok(CliOutcome::Run {
        socket,
        raw_json,
        action,
    })
}

fn parse_subcommand(
    cmd: &str,
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    match cmd {
        "ping" => {
            reject_extra_args("ping", args)?;
            Ok(ParsedAction::Command(ControlCommand::Ping))
        }
        "ports" => {
            reject_extra_args("ports", args)?;
            Ok(ParsedAction::Command(ControlCommand::ListPorts))
        }
        "snapshot" => {
            reject_extra_args("snapshot", args)?;
            Ok(ParsedAction::Command(ControlCommand::Snapshot))
        }
        "inspect" => {
            reject_extra_args("inspect", args)?;
            Ok(ParsedAction::Command(ControlCommand::Inspect))
        }
        "tree" => {
            reject_extra_args("tree", args)?;
            Ok(ParsedAction::Command(ControlCommand::SurfaceTree))
        }
        "save" => {
            reject_extra_args("save", args)?;
            Ok(ParsedAction::Command(ControlCommand::SaveState))
        }
        "watch" => {
            reject_extra_args("watch", args)?;
            Ok(ParsedAction::Watch)
        }
        "wm" => parse_wm_subcommand(args, literal_from),
        "dispatch" => parse_dispatch_subcommand(args),
        "spawn" => parse_spawn_subcommand(args, literal_from),
        "attach" => parse_attach_subcommand(args, literal_from),
        "rename" => parse_rename_subcommand(args, literal_from),
        "palette" => parse_palette_subcommand(args, literal_from),
        "dock-tab" => parse_dock_tab_subcommand(args),
        "guide" => parse_guide_subcommand(args),
        "viewer" => parse_viewer_subcommand(args, literal_from),
        "zoom" => parse_zoom_subcommand(args, literal_from),
        "tour" => parse_tour_subcommand(args, literal_from),
        "frames" => parse_frames_subcommand(args, literal_from),
        "scene" => parse_scene_subcommand(args, literal_from),
        "shot" => parse_shot_subcommand(args, literal_from),
        "config" => parse_config_subcommand(args, literal_from),
        "shader" => parse_shader_subcommand(args, literal_from),
        "debug" => parse_debug_subcommand(args, literal_from),
        "apps" => parse_apps_subcommand(args, literal_from),
        "kill" => parse_kill_subcommand(args),
        "stop-group" => parse_stop_group_subcommand(args),
        "adapter" => parse_adapter_subcommand(args, literal_from),
        "plugin" => parse_plugin_subcommand(args, literal_from),
        "template" => parse_registry_subcommand(PayloadKind::Template, args, literal_from),
        "probe" => parse_registry_subcommand(PayloadKind::Probe, args, literal_from),
        "settings" => parse_settings_subcommand(args),
        "elements" => parse_elements_subcommand(args, literal_from),
        "input" => parse_input_subcommand(args, literal_from),
        "live" => stagectl_live::parse_with_literal(args, literal_from).map(ParsedAction::Live),
        other => Err(format!("unknown command '{other}' (try --help)")),
    }
}
