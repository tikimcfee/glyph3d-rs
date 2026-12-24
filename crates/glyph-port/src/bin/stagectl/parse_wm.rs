//! Subcommand parsers for window-manager actions (`wm`, `dispatch`), surface spawning (`spawn`),
//! terminal attach/rename (`attach`, `rename`), and content zoom (`zoom`).

use glyph_port::{ContentZoomOp, ContentZoomTarget, ControlCommand, SplitDir};
use glyph_wm::{CameraProjection, Direction, OutputId, Side, WindowId, WmAction, WorkspaceId};

use crate::args::{parse_f32_arg, parse_u64_arg, parse_usize_arg, reject_extra_args, ArgCursor};
use crate::types::ParsedAction;

fn parse_direction(what: &str, raw: &str) -> Result<Direction, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" | "l" => Ok(Direction::Left),
        "right" | "r" => Ok(Direction::Right),
        "up" | "u" => Ok(Direction::Up),
        "down" | "d" => Ok(Direction::Down),
        other => Err(format!(
            "invalid {what} direction '{other}' (expected left|right|up|down)"
        )),
    }
}

fn parse_side(what: &str, raw: &str) -> Result<Side, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" | "l" => Ok(Side::Left),
        "right" | "r" => Ok(Side::Right),
        other => Err(format!(
            "invalid {what} side '{other}' (expected left|right)"
        )),
    }
}

fn parse_split_dir(raw: &str) -> Result<SplitDir, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "v" | "vert" | "vertical" => Ok(SplitDir::Vertical),
        "h" | "horiz" | "horizontal" => Ok(SplitDir::Horizontal),
        other => Err(format!(
            "invalid --split value '{other}' (expected v|vertical|h|horizontal)"
        )),
    }
}

pub(crate) fn parse_wm_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    const USAGE_LINE: &str = "usage: stagectl wm <focus|move|close|overview|fit-all|projection|fullscreen|float|tabbed|width|height|full-width|pivot|resize|seam|equalize|consume|expel|ws|reset-camera> [args...]";
    let Some((sub, rest)) = args.split_first() else {
        return Err(USAGE_LINE.to_owned());
    };
    let rest_literal = literal_from.saturating_sub(1);
    let action = match sub.as_str() {
        "reset-camera" => {
            reject_extra_args("wm reset-camera", rest)?;
            return Ok(ParsedAction::Command(ControlCommand::ResetCamera));
        }
        "focus" => parse_wm_focus(rest)?,
        "move" => {
            let [dir] = rest else {
                return Err("usage: stagectl wm move <left|right|up|down>".to_owned());
            };
            WmAction::MoveDir(parse_direction("move", dir)?)
        }
        "close" => match rest {
            [] => WmAction::CloseFocused,
            [wid] => WmAction::CloseWindow(WindowId(parse_u64_arg("window id", wid)?)),
            _ => return Err("usage: stagectl wm close [WINDOW_ID]".to_owned()),
        },
        "overview" => {
            reject_extra_args("wm overview", rest)?;
            WmAction::ToggleOverview
        }
        "fit-all" => {
            reject_extra_args("wm fit-all", rest)?;
            WmAction::ToggleFitAllOverview
        }
        "projection" => parse_wm_projection(rest)?,
        "fullscreen" => {
            reject_extra_args("wm fullscreen", rest)?;
            WmAction::ToggleFullscreen
        }
        "float" => {
            reject_extra_args("wm float", rest)?;
            WmAction::ToggleFloating
        }
        "tabbed" => {
            reject_extra_args("wm tabbed", rest)?;
            WmAction::ToggleTabbed
        }
        "width" => WmAction::CycleWidthPreset {
            forward: parse_cycle_direction("width", rest)?,
        },
        "height" => WmAction::CycleHeightPreset {
            forward: parse_cycle_direction("height", rest)?,
        },
        "full-width" => {
            reject_extra_args("wm full-width", rest)?;
            WmAction::ToggleFullWidth
        }
        "pivot" => {
            let [side] = rest else {
                return Err("usage: stagectl wm pivot <left|right>".to_owned());
            };
            WmAction::PivotWindow {
                dir: parse_side("pivot", side)?,
            }
        }
        "resize" => {
            let [dx_raw, dy_raw] = rest else {
                return Err("usage: stagectl wm resize <DX_PX> <DY_PX>".to_owned());
            };
            WmAction::ResizeFocusedCoupled {
                dx_px: parse_f32_arg("dx_px", dx_raw)?,
                dy_px: parse_f32_arg("dy_px", dy_raw)?,
            }
        }
        "seam" => parse_wm_seam(rest)?,
        "equalize" => {
            reject_extra_args("wm equalize", rest)?;
            WmAction::EqualizeSplits
        }
        "consume" | "expel" | "consume-or-expel" => {
            let [side] = rest else {
                return Err(format!("usage: stagectl wm {sub} <left|right>"));
            };
            WmAction::ConsumeOrExpel(parse_side(sub, side)?)
        }
        "ws" => parse_wm_ws(rest, rest_literal)?,
        other => return Err(format!("unknown wm subcommand '{other}' ({USAGE_LINE})")),
    };
    Ok(ParsedAction::Command(ControlCommand::Dispatch { action }))
}

fn parse_wm_focus(rest: &[String]) -> Result<WmAction, String> {
    let [target] = rest else {
        return Err(
            "usage: stagectl wm focus <left|right|up|down|first|last|WINDOW_ID>".to_owned(),
        );
    };
    match target.trim().to_ascii_lowercase().as_str() {
        "first" => Ok(WmAction::FocusFirst),
        "last" => Ok(WmAction::FocusLast),
        "left" | "l" => Ok(WmAction::FocusDir(Direction::Left)),
        "right" | "r" => Ok(WmAction::FocusDir(Direction::Right)),
        "up" | "u" => Ok(WmAction::FocusDir(Direction::Up)),
        "down" | "d" => Ok(WmAction::FocusDir(Direction::Down)),
        _ => {
            let wid = target.trim().parse::<u64>().map_err(|_| {
                format!(
                    "invalid focus target '{target}' (expected left|right|up|down|first|last|<WINDOW_ID>)"
                )
            })?;
            Ok(WmAction::FocusWindow(WindowId(wid)))
        }
    }
}

fn parse_wm_projection(rest: &[String]) -> Result<WmAction, String> {
    match rest {
        [] => Ok(WmAction::ToggleProjection),
        [mode] => match mode.trim().to_ascii_lowercase().as_str() {
            "toggle" => Ok(WmAction::ToggleProjection),
            "ortho" | "2d" => Ok(WmAction::SetProjection(CameraProjection::Ortho)),
            "perspective" | "persp" | "3d" => {
                Ok(WmAction::SetProjection(CameraProjection::Perspective))
            }
            other => Err(format!(
                "invalid projection '{other}' (expected ortho|perspective|toggle)"
            )),
        },
        _ => Err("usage: stagectl wm projection [ortho|perspective|toggle]".to_owned()),
    }
}

fn parse_cycle_direction(axis: &str, rest: &[String]) -> Result<bool, String> {
    match rest {
        [] => Ok(true),
        [dir] => match dir.trim().to_ascii_lowercase().as_str() {
            "next" | "forward" => Ok(true),
            "prev" | "back" | "backward" => Ok(false),
            other => Err(format!(
                "invalid {axis} direction '{other}' (expected next|prev)"
            )),
        },
        _ => Err(format!("usage: stagectl wm {axis} [next|prev]")),
    }
}

fn parse_wm_seam(rest: &[String]) -> Result<WmAction, String> {
    match rest {
        [kind, col_raw, delta_raw]
            if matches!(kind.trim().to_ascii_lowercase().as_str(), "col" | "column") =>
        {
            Ok(WmAction::ResizeColumnSeam {
                left_col: parse_usize_arg("left_col", col_raw)?,
                delta_px: parse_f32_arg("delta_px", delta_raw)?,
            })
        }
        [kind, col_raw, top_raw, delta_raw]
            if matches!(kind.trim().to_ascii_lowercase().as_str(), "stack" | "row") =>
        {
            Ok(WmAction::ResizeStackSeam {
                col: parse_usize_arg("col", col_raw)?,
                top_idx: parse_usize_arg("top_idx", top_raw)?,
                delta_px: parse_f32_arg("delta_px", delta_raw)?,
            })
        }
        _ => Err(
            "usage: stagectl wm seam <col <LEFT_COL> <DELTA_PX> | stack <COL> <TOP_IDX> <DELTA_PX>>"
                .to_owned(),
        ),
    }
}

fn parse_wm_ws(rest: &[String], rest_literal: usize) -> Result<WmAction, String> {
    match rest.split_first() {
        None => Err(
            "usage: stagectl wm ws <1-BASED-INDEX | id <WS_ID> | new <NAME> [--output ID]>"
                .to_owned(),
        ),
        Some((first, tail)) if first == "id" => {
            let [ws_id] = tail else {
                return Err("usage: stagectl wm ws id <WS_ID>".to_owned());
            };
            Ok(WmAction::SwitchWorkspace(WorkspaceId(parse_u64_arg(
                "workspace id",
                ws_id,
            )?)))
        }
        Some((first, tail)) if first == "new" => {
            parse_wm_ws_new(tail, rest_literal.saturating_sub(1))
        }
        Some((idx_raw, tail)) => {
            reject_extra_args("wm ws", tail)?;
            let idx_1based = idx_raw.trim().parse::<usize>().map_err(|_| {
                format!(
                    "invalid workspace '{idx_raw}' (expected 1-based index, 'id <WS_ID>', or 'new <NAME>')"
                )
            })?;
            if idx_1based == 0 {
                return Err(
                    "workspace index is 1-based (pass 1 for the first workspace)".to_owned(),
                );
            }
            Ok(WmAction::SwitchWorkspaceIndex(idx_1based - 1))
        }
    }
}

fn parse_wm_ws_new(tail: &[String], tail_lit: usize) -> Result<WmAction, String> {
    let mut name: Option<String> = None;
    let mut output_id: u64 = 1;
    let mut cursor = ArgCursor::new(tail, tail_lit);
    while cursor.peek().is_some() {
        if let Some(val) = cursor.take_value_flag("--output", "--output requires an output ID")? {
            output_id = parse_u64_arg("--output", val)?;
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'wm ws new'"));
        }
        if name.is_none() {
            if arg.trim().is_empty() {
                return Err("workspace name must not be empty".to_owned());
            }
            name = Some(arg.to_owned());
        } else {
            return Err(format!("unexpected extra argument '{arg}' for 'wm ws new'"));
        }
    }
    let name = name.ok_or_else(|| "usage: stagectl wm ws new <NAME> [--output ID]".to_owned())?;
    Ok(WmAction::CreateWorkspace {
        output: OutputId(output_id),
        name,
    })
}

pub(crate) fn parse_dispatch_subcommand(args: &[String]) -> Result<ParsedAction, String> {
    let [raw_json] = args else {
        return Err("usage: stagectl dispatch <WmAction JSON>".to_owned());
    };
    let action: WmAction = serde_json::from_str(raw_json)
        .map_err(|e| format!("invalid WmAction JSON for 'dispatch': {e}"))?;
    Ok(ParsedAction::Command(ControlCommand::Dispatch { action }))
}

pub(crate) fn parse_spawn_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    const USAGE_LINE: &str = "usage: stagectl spawn <term [--split v|h] [--cwd DIR] [--title T] [-- CMD...] | repo [PATH] [--title T] | app [--title T] [--] <CMD...> | remote <HOST> [--title T] [-- CMD...] | stream <ADDR> [--title T]>";
    let Some((kind, rest)) = args.split_first() else {
        return Err(USAGE_LINE.to_owned());
    };
    let rest_literal = literal_from.saturating_sub(1);
    match kind.as_str() {
        "term" | "terminal" => parse_spawn_term(rest, rest_literal),
        "repo" => parse_spawn_repo(rest, rest_literal),
        "app" => parse_spawn_app(rest, rest_literal),
        "remote" => parse_spawn_remote(rest, rest_literal),
        "stream" => parse_spawn_stream(rest, rest_literal),
        other => Err(format!("unknown spawn kind '{other}' ({USAGE_LINE})")),
    }
}

fn parse_spawn_term(rest: &[String], rest_literal: usize) -> Result<ParsedAction, String> {
    let mut split: Option<SplitDir> = None;
    let mut cwd: Option<String> = None;
    let mut title: Option<String> = None;
    let mut command: Vec<String> = Vec::new();
    let mut cursor = ArgCursor::new(rest, rest_literal);
    while cursor.peek().is_some() {
        if let Some(val) =
            cursor.take_value_flag("--split", "--split requires v|vertical|h|horizontal")?
        {
            split = Some(parse_split_dir(val)?);
            continue;
        }
        if let Some(val) =
            cursor.take_non_empty_flag("--cwd", "--cwd requires a non-empty directory")?
        {
            cwd = Some(val.to_owned());
            continue;
        }
        if let Some(val) =
            cursor.take_non_empty_flag("--title", "--title requires a non-empty value")?
        {
            title = Some(val.to_owned());
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'spawn term'"));
        }
        command.push(arg.to_owned());
        cursor.force_literal();
    }
    Ok(ParsedAction::Command(ControlCommand::SpawnTerminal {
        title,
        command: (!command.is_empty()).then_some(command),
        split,
        cwd,
    }))
}

fn parse_spawn_repo(rest: &[String], rest_literal: usize) -> Result<ParsedAction, String> {
    let mut path = String::new();
    let mut has_path = false;
    let mut title: Option<String> = None;
    let mut cursor = ArgCursor::new(rest, rest_literal);
    while cursor.peek().is_some() {
        if let Some(val) =
            cursor.take_non_empty_flag("--title", "--title requires a non-empty value")?
        {
            title = Some(val.to_owned());
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'spawn repo'"));
        }
        if !has_path {
            path = arg.to_owned();
            has_path = true;
        } else {
            return Err(format!(
                "unexpected extra argument '{arg}' for 'spawn repo'"
            ));
        }
    }
    Ok(ParsedAction::Command(ControlCommand::SpawnRepoScene {
        path,
        title,
    }))
}

fn parse_spawn_app(rest: &[String], rest_literal: usize) -> Result<ParsedAction, String> {
    let mut title: Option<String> = None;
    let mut argv: Vec<String> = Vec::new();
    let mut cursor = ArgCursor::new(rest, rest_literal);
    while cursor.peek().is_some() {
        if let Some(val) =
            cursor.take_non_empty_flag("--title", "--title requires a non-empty value")?
        {
            title = Some(val.to_owned());
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'spawn app'"));
        }
        argv.push(arg.to_owned());
        cursor.force_literal();
    }
    if argv.is_empty() || argv[0].trim().is_empty() {
        return Err("usage: stagectl spawn app [--title TITLE] [--] <CMD...>".to_owned());
    }
    Ok(ParsedAction::Command(ControlCommand::SpawnApp {
        argv,
        title,
    }))
}

fn parse_spawn_remote(rest: &[String], rest_literal: usize) -> Result<ParsedAction, String> {
    let mut host: Option<String> = None;
    let mut title: Option<String> = None;
    let mut command: Vec<String> = Vec::new();
    let mut cursor = ArgCursor::new(rest, rest_literal);
    while cursor.peek().is_some() {
        if let Some(val) =
            cursor.take_non_empty_flag("--title", "--title requires a non-empty value")?
        {
            title = Some(val.to_owned());
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && host.is_none() && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'spawn remote'"));
        }
        if host.is_none() {
            if arg.trim().is_empty() {
                return Err("spawn remote <HOST> must not be empty".to_owned());
            }
            host = Some(arg.to_owned());
        } else {
            command.push(arg.to_owned());
            cursor.force_literal();
        }
    }
    let host = host.ok_or_else(|| {
        "usage: stagectl spawn remote <HOST> [--title TITLE] [-- CMD...]".to_owned()
    })?;
    Ok(ParsedAction::Command(ControlCommand::SpawnRemoteTty {
        host,
        command: (!command.is_empty()).then_some(command),
        title,
    }))
}

fn parse_spawn_stream(rest: &[String], rest_literal: usize) -> Result<ParsedAction, String> {
    let mut addr: Option<String> = None;
    let mut title: Option<String> = None;
    let mut cursor = ArgCursor::new(rest, rest_literal);
    while cursor.peek().is_some() {
        if let Some(val) =
            cursor.take_non_empty_flag("--title", "--title requires a non-empty value")?
        {
            title = Some(val.to_owned());
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'spawn stream'"));
        }
        if addr.is_none() {
            if arg.trim().is_empty() {
                return Err("spawn stream <ADDR> must not be empty".to_owned());
            }
            addr = Some(arg.to_owned());
        } else {
            return Err(format!(
                "unexpected extra argument '{arg}' for 'spawn stream'"
            ));
        }
    }
    let addr =
        addr.ok_or_else(|| "usage: stagectl spawn stream <ADDR> [--title TITLE]".to_owned())?;
    Ok(ParsedAction::Command(ControlCommand::ConnectRemoteStream {
        addr,
        title,
    }))
}

pub(crate) fn parse_attach_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut group: Option<String> = None;
    let mut host: Option<String> = None;
    let mut id: Option<String> = None;
    let mut cursor = ArgCursor::new(args, literal_from);
    while cursor.peek().is_some() {
        if let Some(val) =
            cursor.take_non_empty_flag("--group", "--group requires a non-empty group name")?
        {
            group = Some(val.to_owned());
            continue;
        }
        if let Some(val) =
            cursor.take_non_empty_flag("--host", "--host requires a non-empty host name")?
        {
            host = Some(val.to_owned());
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'attach'"));
        }
        if id.is_none() {
            if arg.trim().is_empty() {
                return Err("attach <ID> must not be empty".to_owned());
            }
            id = Some(arg.to_owned());
        } else {
            return Err(format!("unexpected extra argument '{arg}' for 'attach'"));
        }
    }
    let id =
        id.ok_or_else(|| "usage: stagectl attach <ID> [--group GROUP] [--host HOST]".to_owned())?;
    Ok(ParsedAction::Command(ControlCommand::AttachTerminal {
        group,
        host,
        id,
    }))
}

const RENAME_USAGE: &str =
    "usage: stagectl rename <LABEL> [--window ID | --target GROUP/ID] [--clear]";

pub(crate) fn parse_rename_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut label: Option<String> = None;
    let mut window: Option<WindowId> = None;
    let mut target: Option<String> = None;
    let mut clear = false;
    let mut cursor = ArgCursor::new(args, literal_from);
    while cursor.peek().is_some() {
        if let Some(val) = cursor.take_non_empty_flag("--window", "--window requires a value")? {
            window = Some(WindowId(parse_u64_arg("--window", val)?));
            continue;
        }
        if let Some(val) = cursor.take_non_empty_flag("--target", "--target requires a value")? {
            target = Some(val.to_owned());
            continue;
        }
        if cursor.take_flag("--clear") {
            clear = true;
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!(
                "unknown option '{arg}' for 'rename' ({RENAME_USAGE})"
            ));
        }
        if label.is_none() {
            label = Some(arg.to_owned());
        } else {
            return Err(format!(
                "unexpected extra argument '{arg}' for 'rename' (quote a label with spaces)"
            ));
        }
    }
    if window.is_some() && target.is_some() {
        return Err(format!(
            "--window and --target cannot both be set ({RENAME_USAGE})"
        ));
    }
    let label = match (clear, label) {
        (true, None) => String::new(),
        (true, Some(_)) => return Err(format!("--clear takes no LABEL ({RENAME_USAGE})")),
        (false, Some(l)) if !l.trim().is_empty() => l,
        (false, _) => return Err(format!("missing LABEL (or --clear) ({RENAME_USAGE})")),
    };
    Ok(ParsedAction::Command(ControlCommand::RenameTerminal {
        label,
        window,
        target,
    }))
}

const ZOOM_USAGE: &str =
    "usage: stagectl zoom <in|out|reset|get|set <PX>> [--window ID | --target GROUP/ID | --viewer | --guide]";

pub(crate) fn parse_zoom_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut op: Option<ContentZoomOp> = None;
    let mut target: Option<ContentZoomTarget> = None;

    let set_target =
        |slot: &mut Option<ContentZoomTarget>, next: ContentZoomTarget| -> Result<(), String> {
            if slot.is_some() {
                return Err(format!(
                    "specify at most one of --window, --target, --viewer, or --guide ({ZOOM_USAGE})"
                ));
            }
            *slot = Some(next);
            Ok(())
        };

    let window_err = format!("--window requires a window ID ({ZOOM_USAGE})");
    let target_err = format!("--target requires GROUP/ID ({ZOOM_USAGE})");
    let mut cursor = ArgCursor::new(args, literal_from);
    while cursor.peek().is_some() {
        if cursor.take_flag("--viewer") {
            set_target(&mut target, ContentZoomTarget::Viewer)?;
            continue;
        }
        if cursor.take_flag("--guide") {
            set_target(&mut target, ContentZoomTarget::Guide)?;
            continue;
        }
        if let Some(val) = cursor.take_value_flag("--window", &window_err)? {
            let id = WindowId(parse_u64_arg("--window", val)?);
            set_target(&mut target, ContentZoomTarget::Window { window: id })?;
            continue;
        }
        if let Some(val) = cursor.take_non_empty_flag("--target", &target_err)? {
            let trimmed = val.trim();
            set_target(
                &mut target,
                ContentZoomTarget::Terminal {
                    target: trimmed.to_owned(),
                },
            )?;
            continue;
        }
        let Some((arg, is_lit)) = cursor.next() else {
            break;
        };
        if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'zoom' ({ZOOM_USAGE})"));
        }
        if op.is_some() {
            return Err(format!(
                "unexpected extra argument '{arg}' for 'zoom' ({ZOOM_USAGE})"
            ));
        }
        op = Some(match arg {
            "in" => ContentZoomOp::In,
            "out" => ContentZoomOp::Out,
            "reset" => ContentZoomOp::Reset,
            "get" => ContentZoomOp::Get,
            "set" => {
                let Some((raw, _)) = cursor.next() else {
                    return Err(format!("zoom set requires <PX> ({ZOOM_USAGE})"));
                };
                let px = parse_f32_arg("zoom size", raw)?;
                if px <= 0.0 {
                    return Err(format!(
                        "invalid zoom size '{raw}' (must be > 0; {ZOOM_USAGE})"
                    ));
                }
                ContentZoomOp::Set { px }
            }
            other => {
                return Err(format!(
                    "unknown zoom action '{other}' (expected in|out|reset|get|set; {ZOOM_USAGE})"
                ));
            }
        });
    }

    let op = op.ok_or_else(|| ZOOM_USAGE.to_owned())?;
    Ok(ParsedAction::Command(ControlCommand::ZoomContent {
        op,
        target: target.unwrap_or(ContentZoomTarget::Focused),
    }))
}
