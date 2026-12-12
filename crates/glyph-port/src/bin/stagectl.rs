//! Lean zero-GUI CLI client (`stagectl`) for the `glyph-port` Unix-socket `ControlPort` protocol.
//!
//! Speaks generic newline-delimited JSON [`ControlRequest`] / [`ControlResponse`] /
//! [`glyph_port::WmEvent`] frames over a Unix domain socket (`--socket <PATH>` or
//! `GLYPH_STAGE_SOCKET`) while remaining 100% host- and adapter-agnostic.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use std::io::BufRead;

#[cfg(unix)]
use glyph_port::control::{MAX_CONTROL_LINE_BYTES, MAX_CONTROL_RESPONSE_BYTES};
use glyph_port::{
    decode_response, encode_line, ControlCommand, ControlRequest, ControlResponse,
    DebugOverlayFlags, ShaderSource, StageShaderKind,
};
use glyph_wm::OutputId;

/// Socket read/write timeout for non-watch request-response commands (exceeds the server's 10 s
/// reply bound so slow legitimate replies finish while hung/stopped peers fail promptly).
#[cfg(unix)]
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum inline WGSL file size accepted for `shader reload --inline` (leaves JSON envelope room
/// under the 1 MiB server request cap).
const MAX_INLINE_SHADER_BYTES: u64 = 960 * 1024;

const EXIT_OK: u8 = 0;
const EXIT_ERR: u8 = 1;
const EXIT_USAGE: u8 = 2;

const USAGE: &str = "\
usage: stagectl [--socket PATH] [--json] <command> [args...]

Send ControlPort NDJSON commands to a running Stage compositor over its Unix control socket.

Global options:
  --socket PATH   Unix control socket path (or set GLYPH_STAGE_SOCKET)
  --json          Print raw ControlResponse JSON instead of human summaries
  -h, --help      Print this help

Commands:
  ping                                        Health check
  inspect                                     Runtime metrics & telemetry summary
  frames [--reset] [--raw]                    7-phase per-frame timing breakdown
  tree                                        Output/workspace/window/HUD geometry tree
  scene [--output ID]                         CPU render-plan & draw-slot summary
  shot <PATH> [--output ID]                   Offscreen GPU PNG capture of one output
  config get                                  Fetch live Stage configuration
  config patch <JSON> [--persist]             Apply partial JSON config patch
  shader reload <shapes|quad|cells> <FILE> [--inline]
                                              Live-reload a Stage WGSL shader (FILE='-' reads stdin)
  shader reset <shapes|quad|cells>            Restore built-in embedded WGSL shader
  debug [--perf-hud on|off] [--wireframe on|off] [--clip-boxes on|off]
        [--hit-boxes on|off] [--overdraw on|off] [--gpu-timestamps on|off] [--off]
                                              Set compositor debug overlay flags
  apps [--refresh]                            List cached/running apps (or refresh cache)
  kill <PID>                                  Terminate one tracked launched child PID
  adapter <NAME>                              Query a named host adapter
  watch                                       Stream WmEvent NDJSON lines until EOF

Exit codes: 0 = ok, 1 = server error or I/O failure, 2 = CLI usage error.";

#[derive(Clone, Debug, PartialEq)]
enum ParsedAction {
    Command(ControlCommand),
    ReloadShaderFile {
        shader: StageShaderKind,
        file: String,
        inline: bool,
    },
    Watch,
}

#[derive(Clone, Debug, PartialEq)]
enum CliOutcome {
    Help,
    Run {
        socket: PathBuf,
        raw_json: bool,
        action: ParsedAction,
    },
}

fn parse_u64_arg(flag: &str, raw: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid {flag} value '{raw}' (expected unsigned integer)"))
}

fn parse_on_off(flag: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(format!(
            "invalid value '{raw}' for {flag} (expected on|off)"
        )),
    }
}

fn split_flag_value<'a>(arg: &'a str, name: &str) -> Option<&'a str> {
    arg.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('='))
}

fn take_global_option(
    arg: &str,
    iter: &mut std::vec::IntoIter<String>,
    socket: &mut Option<PathBuf>,
    raw_json: &mut bool,
) -> Result<bool, String> {
    if arg == "--json" {
        *raw_json = true;
        return Ok(true);
    }
    if arg == "--socket" {
        let val = iter
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "--socket requires a non-empty path".to_owned())?;
        *socket = Some(PathBuf::from(val));
        return Ok(true);
    }
    if let Some(val) = split_flag_value(arg, "--socket") {
        if val.is_empty() {
            return Err("--socket requires a non-empty path".to_owned());
        }
        *socket = Some(PathBuf::from(val));
        return Ok(true);
    }
    Ok(false)
}

fn parse_cli(args: Vec<String>, env_socket: Option<OsString>) -> Result<CliOutcome, String> {
    let mut socket: Option<PathBuf> = None;
    let mut raw_json = false;
    let mut rest: Vec<String> = Vec::new();
    let mut literal_from: usize = usize::MAX;
    let mut after_double_dash = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if after_double_dash {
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
        if take_global_option(&arg, &mut iter, &mut socket, &mut raw_json)? {
            continue;
        }
        rest.push(arg);
    }

    if rest.is_empty() {
        return Err("missing command (try --help)".to_owned());
    }
    if rest[0] == "help" && literal_from > 0 {
        return Ok(CliOutcome::Help);
    }

    let sub_literal_from = literal_from.saturating_sub(1);
    let action = parse_subcommand(&rest[0], &rest[1..], sub_literal_from)?;

    let resolved_socket = socket
        .or_else(|| env_socket.filter(|v| !v.is_empty()).map(PathBuf::from))
        .ok_or_else(|| {
            "missing control socket: pass --socket <PATH> or set GLYPH_STAGE_SOCKET".to_owned()
        })?;

    Ok(CliOutcome::Run {
        socket: resolved_socket,
        raw_json,
        action,
    })
}

fn reject_extra_args(cmd: &str, args: &[String]) -> Result<(), String> {
    if let Some(first) = args.first() {
        return Err(format!("unexpected argument '{first}' for '{cmd}'"));
    }
    Ok(())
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
        "inspect" => {
            reject_extra_args("inspect", args)?;
            Ok(ParsedAction::Command(ControlCommand::Inspect))
        }
        "tree" => {
            reject_extra_args("tree", args)?;
            Ok(ParsedAction::Command(ControlCommand::SurfaceTree))
        }
        "watch" => {
            reject_extra_args("watch", args)?;
            Ok(ParsedAction::Watch)
        }
        "frames" => {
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
        "scene" => {
            let mut output_id: Option<OutputId> = None;
            let mut i = 0;
            while i < args.len() {
                let arg = &args[i];
                if i < literal_from && arg == "--output" {
                    let val = args
                        .get(i + 1)
                        .ok_or_else(|| "--output requires an output ID".to_owned())?;
                    output_id = Some(OutputId(parse_u64_arg("--output", val)?));
                    i += 2;
                } else if i < literal_from {
                    if let Some(val) = split_flag_value(arg, "--output") {
                        output_id = Some(OutputId(parse_u64_arg("--output", val)?));
                        i += 1;
                    } else {
                        return Err(format!("unexpected argument '{arg}' for 'scene'"));
                    }
                } else {
                    return Err(format!("unexpected argument '{arg}' for 'scene'"));
                }
            }
            Ok(ParsedAction::Command(ControlCommand::DumpScene {
                output_id,
            }))
        }
        "shot" => {
            let mut output_id: Option<OutputId> = None;
            let mut path: Option<String> = None;
            let mut i = 0;
            while i < args.len() {
                let arg = &args[i];
                let is_lit = i >= literal_from;
                if !is_lit && arg == "--output" {
                    let val = args
                        .get(i + 1)
                        .ok_or_else(|| "--output requires an output ID".to_owned())?;
                    output_id = Some(OutputId(parse_u64_arg("--output", val)?));
                    i += 2;
                } else if !is_lit && split_flag_value(arg, "--output").is_some() {
                    let val = split_flag_value(arg, "--output").unwrap();
                    output_id = Some(OutputId(parse_u64_arg("--output", val)?));
                    i += 1;
                } else if !is_lit && arg.starts_with('-') {
                    return Err(format!("unknown option '{arg}' for 'shot'"));
                } else if path.is_none() {
                    if arg.trim().is_empty() {
                        return Err("shot <PATH> must not be empty".to_owned());
                    }
                    path = Some(arg.clone());
                    i += 1;
                } else {
                    return Err(format!("unexpected extra argument '{arg}' for 'shot'"));
                }
            }
            let path =
                path.ok_or_else(|| "usage: stagectl shot <PATH> [--output ID]".to_owned())?;
            Ok(ParsedAction::Command(ControlCommand::CaptureOutput {
                output_id,
                path,
            }))
        }
        "config" => parse_config_subcommand(args, literal_from),
        "shader" => parse_shader_subcommand(args, literal_from),
        "debug" => parse_debug_subcommand(args, literal_from),
        "apps" => {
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
        "kill" => {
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
        "adapter" => {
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
        other => Err(format!("unknown command '{other}' (try --help)")),
    }
}

fn parse_config_subcommand(args: &[String], literal_from: usize) -> Result<ParsedAction, String> {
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

fn parse_shader_subcommand(args: &[String], literal_from: usize) -> Result<ParsedAction, String> {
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

fn parse_debug_subcommand(args: &[String], literal_from: usize) -> Result<ParsedAction, String> {
    if args.is_empty() {
        return Err(
            "debug requires at least one flag (e.g. --perf-hud on|off, --wireframe on|off, --off)"
                .to_owned(),
        );
    }
    let mut flags = DebugOverlayFlags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if i >= literal_from {
            return Err(format!(
                "unexpected positional argument '{arg}' for 'debug'"
            ));
        }
        if arg == "--off" {
            flags = DebugOverlayFlags::default();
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
            flags.perf_hud = take_bool("--perf-hud")?;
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
            flags.wireframe_bounds = take_bool(name)?;
        } else if arg == "--clip-boxes" || arg.starts_with("--clip-boxes=") {
            flags.clip_boxes = take_bool("--clip-boxes")?;
        } else if arg == "--hit-boxes" || arg.starts_with("--hit-boxes=") {
            flags.hit_boxes = take_bool("--hit-boxes")?;
        } else if arg == "--overdraw" || arg.starts_with("--overdraw=") {
            flags.overdraw = take_bool("--overdraw")?;
        } else if arg == "--gpu-timestamps" || arg.starts_with("--gpu-timestamps=") {
            flags.gpu_timestamps = take_bool("--gpu-timestamps")?;
        } else {
            return Err(format!("unknown option '{arg}' for 'debug'"));
        }
    }
    Ok(ParsedAction::Command(ControlCommand::SetDebugOverlay {
        flags,
    }))
}

fn resolve_for_peer_cwd(raw: &str) -> Result<String, String> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return Ok(raw.to_owned());
    }
    let cwd = std::env::current_dir()
        .map_err(|e| format!("failed resolving current working directory: {e}"))?;
    let joined = cwd.join(p);
    joined.into_os_string().into_string().map_err(|_| {
        format!(
            "cannot resolve relative path '{raw}' against non-UTF-8 current directory; pass an absolute path"
        )
    })
}

fn read_bounded_utf8<R: io::Read>(
    reader: R,
    max_bytes: u64,
    label: &str,
) -> Result<String, String> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading {label}: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label} exceeds {max_bytes}-byte limit"));
    }
    String::from_utf8(bytes).map_err(|e| format!("{label} is not valid UTF-8: {e}"))
}

fn materialize_command(action: ParsedAction) -> Result<ControlCommand, String> {
    match action {
        ParsedAction::Watch => Ok(ControlCommand::SubscribeEvents),
        ParsedAction::Command(ControlCommand::CaptureOutput { output_id, path }) => {
            Ok(ControlCommand::CaptureOutput {
                output_id,
                path: resolve_for_peer_cwd(&path)?,
            })
        }
        ParsedAction::Command(cmd) => Ok(cmd),
        ParsedAction::ReloadShaderFile {
            shader,
            file,
            inline,
        } => {
            if inline {
                let wgsl = if file == "-" {
                    read_bounded_utf8(io::stdin().lock(), MAX_INLINE_SHADER_BYTES, "stdin WGSL")?
                } else {
                    let f = std::fs::File::open(&file)
                        .map_err(|e| format!("failed opening shader file {file}: {e}"))?;
                    read_bounded_utf8(f, MAX_INLINE_SHADER_BYTES, &file)?
                };
                Ok(ControlCommand::ReloadShader {
                    shader,
                    source: ShaderSource::Inline(wgsl),
                })
            } else {
                Ok(ControlCommand::ReloadShader {
                    shader,
                    source: ShaderSource::Path(resolve_for_peer_cwd(&file)?),
                })
            }
        }
    }
}

fn format_inspect_human(val: &serde_json::Value) -> String {
    let f = |key: &str| val.get(key).and_then(serde_json::Value::as_f64);
    let u = |key: &str| val.get(key).and_then(serde_json::Value::as_u64);
    let b = |key: &str| val.get(key).and_then(serde_json::Value::as_bool);

    let mut out = String::from("Stage Inspect\n");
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
    out
}

fn format_response_human(cmd: &ControlCommand, resp: &ControlResponse) -> String {
    let Some(result) = &resp.result else {
        return "ok".to_owned();
    };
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
        _ => serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string()),
    }
}

#[cfg(unix)]
fn read_bounded_line<R: io::BufRead>(reader: &mut R) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take((MAX_CONTROL_RESPONSE_BYTES + 1) as u64)
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("reading control socket: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_CONTROL_RESPONSE_BYTES {
        return Err(format!(
            "control reply exceeded {MAX_CONTROL_RESPONSE_BYTES}-byte limit"
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| format!("invalid UTF-8 on control socket: {e}"))
}

#[cfg(unix)]
fn execute_unix<W1: Write, W2: Write>(
    socket: &Path,
    cmd: ControlCommand,
    raw_json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    let expected_uid = local_sock::current_euid();
    if let Err(e) = local_sock::check_socket_parent(socket, expected_uid) {
        let _ = writeln!(
            stderr,
            "error: refusing control socket {}: {e}",
            socket.display()
        );
        return ExitCode::from(EXIT_ERR);
    }

    let mut stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(
                stderr,
                "error: failed connecting to {}: {e}",
                socket.display()
            );
            return ExitCode::from(EXIT_ERR);
        }
    };
    if let Err(e) = local_sock::verify_peer_uid(&stream, expected_uid) {
        let _ = writeln!(
            stderr,
            "error: refusing control socket peer {}: {e}",
            socket.display()
        );
        return ExitCode::from(EXIT_ERR);
    }
    let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(stderr, "error: failed cloning control socket: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    let _ = read_stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
    let mut reader = BufReader::new(read_stream);

    let is_watch = matches!(cmd, ControlCommand::SubscribeEvents);
    let req = ControlRequest {
        id: 1,
        command: cmd.clone(),
    };
    let line = match encode_line(&req) {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(stderr, "error: failed encoding control request: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    if line.len() > MAX_CONTROL_LINE_BYTES {
        let _ = writeln!(
            stderr,
            "error: encoded control request ({} bytes) exceeds {MAX_CONTROL_LINE_BYTES}-byte limit",
            line.len()
        );
        return ExitCode::from(EXIT_ERR);
    }
    if let Err(e) = stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
    {
        let _ = writeln!(stderr, "error: failed sending control request: {e}");
        return ExitCode::from(EXIT_ERR);
    }

    let first_line = match read_bounded_line(&mut reader) {
        Ok(Some(l)) => l,
        Ok(None) => {
            let _ = writeln!(stderr, "error: control socket closed before replying");
            return ExitCode::from(EXIT_ERR);
        }
        Err(e) => {
            let _ = writeln!(stderr, "error: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };

    let resp = match decode_response(&first_line) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(stderr, "error: invalid control response: {e}");
            return ExitCode::from(EXIT_ERR);
        }
    };

    // Check `!resp.ok` before matching `resp.id` so server-level id=0 rejections (e.g. too many
    // clients, oversized line) display the server's real error message instead of an id mismatch.
    if !resp.ok {
        if raw_json {
            let _ = writeln!(stdout, "{}", first_line.trim_end());
        } else {
            let msg = resp.error.as_deref().unwrap_or("request failed");
            let _ = writeln!(stderr, "error: {msg}");
        }
        return ExitCode::from(EXIT_ERR);
    }
    if resp.id != req.id {
        let _ = writeln!(
            stderr,
            "error: control response id mismatch (expected {}, got {})",
            req.id, resp.id
        );
        return ExitCode::from(EXIT_ERR);
    }

    if is_watch {
        let _ = reader.get_ref().set_read_timeout(None);
        loop {
            match read_bounded_line(&mut reader) {
                Ok(Some(ev_line)) => {
                    let trimmed = ev_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if writeln!(stdout, "{trimmed}").is_err() || stdout.flush().is_err() {
                        // Downstream consumer closed stdout (e.g. piped to `head`).
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = writeln!(stderr, "error: {e}");
                    return ExitCode::from(EXIT_ERR);
                }
            }
        }
        return ExitCode::from(EXIT_OK);
    }

    if raw_json {
        let _ = writeln!(stdout, "{}", first_line.trim_end());
    } else {
        let formatted = format_response_human(&cmd, &resp);
        let _ = writeln!(stdout, "{formatted}");
    }
    ExitCode::from(EXIT_OK)
}

#[cfg(not(unix))]
fn execute_unix<W1: Write, W2: Write>(
    _socket: &Path,
    _cmd: ControlCommand,
    _raw_json: bool,
    _stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    let _ = writeln!(
        stderr,
        "error: stagectl requires Unix domain sockets (unsupported on this platform)"
    );
    ExitCode::from(EXIT_ERR)
}

fn run_cli<W1: Write, W2: Write>(
    args: Vec<String>,
    env_socket: Option<OsString>,
    stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    let outcome = match parse_cli(args, env_socket) {
        Ok(o) => o,
        Err(msg) => {
            let _ = writeln!(stderr, "usage error: {msg}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match outcome {
        CliOutcome::Help => {
            let _ = writeln!(stdout, "{USAGE}");
            ExitCode::from(EXIT_OK)
        }
        CliOutcome::Run {
            socket,
            raw_json,
            action,
        } => {
            let cmd = match materialize_command(action) {
                Ok(c) => c,
                Err(msg) => {
                    let _ = writeln!(stderr, "error: {msg}");
                    return ExitCode::from(EXIT_ERR);
                }
            };
            execute_unix(&socket, cmd, raw_json, stdout, stderr)
        }
    }
}

fn main() -> ExitCode {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut args = Vec::new();
    for raw in std::env::args_os().skip(1) {
        match raw.into_string() {
            Ok(s) => args.push(s),
            Err(_) => {
                let _ = writeln!(stderr, "usage error: non-UTF-8 command-line argument");
                return ExitCode::from(EXIT_USAGE);
            }
        }
    }
    let env_socket = std::env::var_os("GLYPH_STAGE_SOCKET");
    run_cli(args, env_socket, &mut stdout, &mut stderr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|&x| x.to_owned()).collect()
    }

    fn parse_ok(items: &[&str]) -> CliOutcome {
        parse_cli(s(items), Some(OsString::from("/tmp/stage.sock"))).expect("parse ok")
    }

    #[test]
    fn help_flags_succeed_even_without_socket() {
        for argv in [
            s(&["--help"]),
            s(&["-h"]),
            s(&["help"]),
            s(&["inspect", "--help"]),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_cli(argv, None, &mut out, &mut err);
            assert_eq!(code, ExitCode::from(EXIT_OK));
            assert!(String::from_utf8(out).unwrap().contains("usage: stagectl"));
            assert!(err.is_empty());
        }
    }

    #[test]
    fn parses_every_subcommand_and_flag_combination() {
        // ping + --socket override + --json
        assert_eq!(
            parse_cli(
                s(&["--socket", "/tmp/custom.sock", "--json", "ping"]),
                Some(OsString::from("/tmp/ignored.sock")),
            )
            .unwrap(),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/custom.sock"),
                raw_json: true,
                action: ParsedAction::Command(ControlCommand::Ping),
            }
        );

        // inspect (--json after subcommand, --socket=...)
        assert_eq!(
            parse_cli(s(&["inspect", "--json", "--socket=/tmp/eq.sock"]), None).unwrap(),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/eq.sock"),
                raw_json: true,
                action: ParsedAction::Command(ControlCommand::Inspect),
            }
        );

        // frames [--reset] [--raw]
        assert_eq!(
            parse_ok(&["frames"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::SampleFrames {
                    reset: false,
                    include_raw: false,
                }),
            }
        );
        assert_eq!(
            parse_ok(&["frames", "--reset", "--raw"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::SampleFrames {
                    reset: true,
                    include_raw: true,
                }),
            }
        );

        // tree
        assert_eq!(
            parse_ok(&["tree"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::SurfaceTree),
            }
        );

        // scene [--output ID]
        assert_eq!(
            parse_ok(&["scene"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::DumpScene { output_id: None }),
            }
        );
        assert_eq!(
            parse_ok(&["scene", "--output", "3"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::DumpScene {
                    output_id: Some(OutputId(3)),
                }),
            }
        );

        // shot <PATH> [--output ID], including `--` escaping leading-dash paths
        assert_eq!(
            parse_ok(&["shot", "/tmp/out.png", "--output=2"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::CaptureOutput {
                    output_id: Some(OutputId(2)),
                    path: "/tmp/out.png".to_owned(),
                }),
            }
        );
        assert_eq!(
            parse_ok(&["shot", "--output", "1", "--", "-out.png"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::CaptureOutput {
                    output_id: Some(OutputId(1)),
                    path: "-out.png".to_owned(),
                }),
            }
        );

        // config get & config patch <JSON> [--persist]
        assert_eq!(
            parse_ok(&["config", "get"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::GetConfig),
            }
        );
        assert_eq!(
            parse_ok(&["config", "patch", r#"{"wm":{"gap":16}}"#, "--persist"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::PatchConfig {
                    patch: serde_json::json!({ "wm": { "gap": 16 } }),
                    persist: true,
                }),
            }
        );

        // shader reload & reset
        assert_eq!(
            parse_ok(&["shader", "reload", "shapes", "/tmp/shapes.wgsl"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::ReloadShaderFile {
                    shader: StageShaderKind::Shapes,
                    file: "/tmp/shapes.wgsl".to_owned(),
                    inline: false,
                },
            }
        );
        assert_eq!(
            parse_ok(&["shader", "reload", "quad", "/tmp/q.wgsl", "--inline"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::ReloadShaderFile {
                    shader: StageShaderKind::Quad,
                    file: "/tmp/q.wgsl".to_owned(),
                    inline: true,
                },
            }
        );
        assert_eq!(
            parse_ok(&["shader", "reset", "cells"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::ReloadShader {
                    shader: StageShaderKind::Cells,
                    source: ShaderSource::ResetBuiltin,
                }),
            }
        );

        // debug flags & --off
        assert_eq!(
            parse_ok(&[
                "debug",
                "--perf-hud",
                "on",
                "--wireframe=on",
                "--clip-boxes",
                "on",
                "--hit-boxes",
                "off",
                "--overdraw=true",
                "--gpu-timestamps",
                "1",
            ]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::SetDebugOverlay {
                    flags: DebugOverlayFlags {
                        perf_hud: true,
                        wireframe_bounds: true,
                        clip_boxes: true,
                        hit_boxes: false,
                        overdraw: true,
                        gpu_timestamps: true,
                    },
                }),
            }
        );
        assert_eq!(
            parse_ok(&["debug", "--off"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::SetDebugOverlay {
                    flags: DebugOverlayFlags::default(),
                }),
            }
        );

        // apps [--refresh], kill <PID>, adapter <NAME>, watch
        assert_eq!(
            parse_ok(&["apps"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::ListApps),
            }
        );
        assert_eq!(
            parse_ok(&["apps", "--refresh"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::RefreshAppCache),
            }
        );
        assert_eq!(
            parse_ok(&["kill", "4242"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::KillApp { pid: 4242 }),
            }
        );
        assert_eq!(
            parse_ok(&["adapter", "custom-metrics"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(ControlCommand::QueryAdapter {
                    name: "custom-metrics".to_owned(),
                }),
            }
        );
        assert_eq!(
            parse_ok(&["watch"]),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Watch,
            }
        );
    }

    #[test]
    fn invalid_cli_arguments_return_usage_exit_code_2() {
        let cases: &[(&[&str], Option<&str>)] = &[
            (&[], Some("/tmp/s.sock")),
            (&["ping"], None), // missing socket
            (&["--socket"], None),
            (&["unknown-cmd"], Some("/tmp/s.sock")),
            (&["ping", "extra"], Some("/tmp/s.sock")),
            (&["inspect", "--bogus"], Some("/tmp/s.sock")),
            (&["frames", "--nope"], Some("/tmp/s.sock")),
            (&["scene", "--output", "abc"], Some("/tmp/s.sock")),
            (&["shot"], Some("/tmp/s.sock")),
            (&["config"], Some("/tmp/s.sock")),
            (&["config", "bogus"], Some("/tmp/s.sock")),
            (&["config", "patch"], Some("/tmp/s.sock")),
            (&["config", "patch", "{not json"], Some("/tmp/s.sock")),
            (&["config", "patch", "42"], Some("/tmp/s.sock")),
            (&["shader"], Some("/tmp/s.sock")),
            (
                &["shader", "reload", "bogus", "/tmp/a.wgsl"],
                Some("/tmp/s.sock"),
            ),
            (&["shader", "reload", "shapes"], Some("/tmp/s.sock")),
            (&["shader", "reset", "bogus"], Some("/tmp/s.sock")),
            (&["debug"], Some("/tmp/s.sock")),
            (&["debug", "--perf-hud", "maybe"], Some("/tmp/s.sock")),
            (&["debug", "--unknown", "on"], Some("/tmp/s.sock")),
            (&["apps", "--bogus"], Some("/tmp/s.sock")),
            (&["kill"], Some("/tmp/s.sock")),
            (&["kill", "0"], Some("/tmp/s.sock")),
            (&["kill", "notapid"], Some("/tmp/s.sock")),
            (&["adapter"], Some("/tmp/s.sock")),
            (&["watch", "extra"], Some("/tmp/s.sock")),
        ];
        for (argv, env_sock) in cases {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_cli(s(argv), env_sock.map(OsString::from), &mut out, &mut err);
            assert_eq!(
                code,
                ExitCode::from(EXIT_USAGE),
                "expected exit 2 for argv={argv:?} sock={env_sock:?}, stderr={:?}",
                String::from_utf8_lossy(&err)
            );
            assert!(out.is_empty());
            assert!(!err.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn live_unix_socket_roundtrip_for_ping_inspect_config_shader_debug_watch_and_errors() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        use glyph_port::{decode_request, WmEvent, CONTROL_VERSION};
        use glyph_wm::{CameraProjection, WindowId};

        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/stagectl-rt-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let sock = dir.join("stage.sock");
        let wgsl_file = dir.join("custom_shapes.wgsl");
        std::fs::write(&wgsl_file, "// test wgsl\n@vertex fn vs() {}\n").expect("write wgsl");

        let listener = UnixListener::bind(&sock).expect("bind fake stage socket");

        // Serve 10 sequential client connections covering every key command and error path.
        let server = thread::spawn(move || {
            for _ in 0..10 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read req");
                let req = decode_request(&line).expect("decode req");
                match req.command {
                    ControlCommand::Ping => {
                        let resp = ControlResponse::ok(
                            req.id,
                            serde_json::json!({"pong": true, "version": CONTROL_VERSION}),
                        );
                        stream
                            .write_all(encode_line(&resp).unwrap().as_bytes())
                            .unwrap();
                    }
                    ControlCommand::Inspect => {
                        let resp = ControlResponse::ok(
                            req.id,
                            serde_json::json!({
                                "uptime_secs": 42.5,
                                "total_frames": 2550,
                                "fps": 60.0,
                                "render_ms_p50": 1.1,
                                "render_ms_p95": 2.4,
                                "render_ms_max": 4.0,
                                "render_ms_avg": 1.3,
                                "rss_kib": 131072,
                                "jank20_count": 2,
                                "wake_hz": 12.5,
                                "process_cpu_ms": 48.2,
                                "vram_usage_bytes": 67108864,
                                "vram_budget_bytes": 1073741824,
                                "gpu_passes_ms": {"stage_world": 0.42, "stage_hud": 0.11},
                                "config_gen": 3,
                                "shader_gen": 1,
                                "output_count": 1,
                                "workspace_count": 2,
                                "window_count": 3,
                                "providers": {
                                    "terminal": 2,
                                    "scene3d": 1,
                                    "wayland": 0,
                                    "external_ring": 0,
                                    "remote_stream": 0
                                },
                                "gpu_textures": 5,
                                "dmabuf_enabled": true,
                                "dmabuf_frames": 10,
                                "shm_frames": 2,
                                "tracked_apps": 1,
                                "cached_apps": 25,
                                "adapters": ["fleet"]
                            }),
                        );
                        stream
                            .write_all(encode_line(&resp).unwrap().as_bytes())
                            .unwrap();
                    }
                    ControlCommand::PatchConfig { patch, persist } => {
                        assert_eq!(patch, serde_json::json!({"wm": {"gap": 24}}));
                        assert!(persist);
                        let resp = ControlResponse::ok(
                            req.id,
                            serde_json::json!({"gen": 2, "persisted": true}),
                        );
                        stream
                            .write_all(encode_line(&resp).unwrap().as_bytes())
                            .unwrap();
                    }
                    ControlCommand::ReloadShader { shader, source } => {
                        let info = match source {
                            ShaderSource::Inline(src) => {
                                assert!(src.contains("@vertex fn vs()"));
                                serde_json::json!({"shader": shader, "mode": "inline", "len": src.len()})
                            }
                            ShaderSource::Path(p) => {
                                serde_json::json!({"shader": shader, "mode": "path", "path": p})
                            }
                            ShaderSource::ResetBuiltin => {
                                serde_json::json!({"shader": shader, "mode": "reset"})
                            }
                        };
                        let resp = ControlResponse::ok(req.id, info);
                        stream
                            .write_all(encode_line(&resp).unwrap().as_bytes())
                            .unwrap();
                    }
                    ControlCommand::SetDebugOverlay { flags } => {
                        assert!(flags.perf_hud && flags.clip_boxes && !flags.overdraw);
                        let resp =
                            ControlResponse::ok(req.id, serde_json::to_value(flags).unwrap());
                        stream
                            .write_all(encode_line(&resp).unwrap().as_bytes())
                            .unwrap();
                    }
                    ControlCommand::SubscribeEvents => {
                        let ack = ControlResponse::ok(
                            req.id,
                            serde_json::json!({"subscribed": true, "version": CONTROL_VERSION}),
                        );
                        stream
                            .write_all(encode_line(&ack).unwrap().as_bytes())
                            .unwrap();
                        let e1 = WmEvent::WindowOpened {
                            window: WindowId(7),
                            title: "term".to_owned(),
                        };
                        let e2 = WmEvent::ProjectionChanged {
                            output: OutputId(1),
                            projection: CameraProjection::Perspective,
                        };
                        stream
                            .write_all(encode_line(&e1).unwrap().as_bytes())
                            .unwrap();
                        stream
                            .write_all(encode_line(&e2).unwrap().as_bytes())
                            .unwrap();
                        stream.flush().unwrap();
                    }
                    ControlCommand::QueryAdapter { name } => {
                        let resp =
                            ControlResponse::err(req.id, format!("unknown adapter '{name}'"));
                        stream
                            .write_all(encode_line(&resp).unwrap().as_bytes())
                            .unwrap();
                    }
                    other => panic!("unexpected command in test server: {other:?}"),
                }
            }
        });

        let sock_env = Some(OsString::from(&sock));

        // 1. ping (human)
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(s(&["ping"]), sock_env.clone(), &mut out, &mut err);
        assert_eq!(code, ExitCode::from(EXIT_OK));
        assert_eq!(String::from_utf8(out).unwrap().trim(), "pong (v1)");
        assert!(err.is_empty());

        // 2. inspect (pretty human summary)
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(s(&["inspect"]), sock_env.clone(), &mut out, &mut err);
        assert_eq!(code, ExitCode::from(EXIT_OK));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Stage Inspect"), "{text}");
        assert!(text.contains("fps: 60.0"), "{text}");
        assert!(text.contains("jank20: 2"), "{text}");
        assert!(text.contains("wake_hz: 12.5"), "{text}");
        assert!(text.contains("rss=128.0 MiB"), "{text}");
        assert!(text.contains("cpu=48.2 ms"), "{text}");
        assert!(text.contains("vram=64.0/1024.0 MiB"), "{text}");
        assert!(text.contains("stage_world=0.42ms"), "{text}");
        assert!(text.contains("config_gen=3  shader_gen=1"), "{text}");
        assert!(text.contains("adapters:   fleet"), "{text}");

        // 3. inspect --json (raw JSON)
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&["--json", "inspect"]),
            sock_env.clone(),
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_OK));
        let raw_resp = decode_response(&String::from_utf8(out).unwrap()).expect("valid json");
        assert!(raw_resp.ok);
        assert_eq!(raw_resp.result.unwrap()["window_count"], 3);

        // 4. config patch --persist
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&[
                "config",
                "patch",
                r#"{"wm":{"gap":24}}"#,
                "--persist",
                "--json",
            ]),
            sock_env.clone(),
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_OK));
        let patch_resp = decode_response(&String::from_utf8(out).unwrap()).expect("patch json");
        assert!(patch_resp.ok);
        assert_eq!(patch_resp.result.unwrap()["persisted"], true);

        // 5a. shader reload (path mode)
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&[
                "shader",
                "reload",
                "shapes",
                wgsl_file.to_str().unwrap(),
                "--json",
            ]),
            sock_env.clone(),
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_OK));
        let sh_path_resp = decode_response(&String::from_utf8(out).unwrap()).expect("shader path");
        assert!(sh_path_resp.ok);
        assert_eq!(sh_path_resp.result.as_ref().unwrap()["mode"], "path");
        assert_eq!(
            sh_path_resp.result.unwrap()["path"],
            wgsl_file.to_str().unwrap()
        );

        // 5b. shader reload --inline
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&[
                "shader",
                "reload",
                "shapes",
                wgsl_file.to_str().unwrap(),
                "--inline",
                "--json",
            ]),
            sock_env.clone(),
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_OK));
        let sh_resp = decode_response(&String::from_utf8(out).unwrap()).expect("shader json");
        assert!(sh_resp.ok);
        assert_eq!(sh_resp.result.unwrap()["mode"], "inline");

        // 5c. shader reset
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&["shader", "reset", "cells", "--json"]),
            sock_env.clone(),
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_OK));
        let sh_reset = decode_response(&String::from_utf8(out).unwrap()).expect("shader reset");
        assert!(sh_reset.ok);
        assert_eq!(sh_reset.result.unwrap()["mode"], "reset");

        // 6. debug
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&["debug", "--perf-hud", "on", "--clip-boxes", "on", "--json"]),
            sock_env.clone(),
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_OK));
        let dbg_resp = decode_response(&String::from_utf8(out).unwrap()).expect("debug json");
        assert!(dbg_resp.ok);
        assert_eq!(dbg_resp.result.unwrap()["perf_hud"], true);

        // 7. watch (streams NDJSON WmEvents until EOF)
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(s(&["watch"]), sock_env.clone(), &mut out, &mut err);
        assert_eq!(code, ExitCode::from(EXIT_OK));
        assert!(err.is_empty());
        let streamed = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = streamed.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 WmEvent lines, got {streamed:?}");
        let ev1: WmEvent = serde_json::from_str(lines[0]).expect("ev1");
        let ev2: WmEvent = serde_json::from_str(lines[1]).expect("ev2");
        assert!(matches!(
            ev1,
            WmEvent::WindowOpened {
                window: WindowId(7),
                ..
            }
        ));
        assert!(matches!(
            ev2,
            WmEvent::ProjectionChanged {
                output: OutputId(1),
                projection: CameraProjection::Perspective
            }
        ));

        // 8. Server ok: false -> exit code 1 with clean error message.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(s(&["adapter", "missing"]), sock_env, &mut out, &mut err);
        assert_eq!(code, ExitCode::from(EXIT_ERR));
        assert!(out.is_empty());
        assert!(String::from_utf8(err).unwrap().contains("unknown adapter"));

        server.join().expect("server thread join");

        // Unreachable socket -> exit code 1.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&["--socket", dir.join("nope.sock").to_str().unwrap(), "ping"]),
            None,
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_ERR));
        assert!(!err.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_socket_in_permissive_parent_directory() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = PathBuf::from(format!("/tmp/stagectl-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).expect("chmod 0750");
        let sock = dir.join("stage.sock");
        let _listener = UnixListener::bind(&sock).expect("bind");

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(
            s(&["ping"]),
            Some(OsString::from(&sock)),
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_ERR));
        assert!(out.is_empty());
        let msg = String::from_utf8(err).unwrap();
        assert!(
            msg.contains("unsafe mode") || msg.contains("refusing control socket"),
            "unexpected stderr: {msg:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
