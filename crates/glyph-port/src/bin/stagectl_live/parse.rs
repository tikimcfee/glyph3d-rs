//! Argument parsing and typed action definitions for `stagectl live …`.

use glyph_port::{validate_live_hook, validate_live_name, validate_live_path, LiveCommand};

/// Input source for `stagectl live eval`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EvalInput {
    /// Read snippet from stdin (`-`).
    Stdin,
    /// Explicit file path (`--file PATH`).
    File(String),
    /// Inline Rust snippet or path to an existing file on disk (checked at run time).
    CodeOrFile(String),
}

/// One parsed `live` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LiveAction {
    /// `live load NAME [FILE|-] [--keep]`: the source is FILE, or stdin for `-` or no FILE.
    Load {
        name: String,
        file: String,
        keep: bool,
    },
    /// `live stream NAME`: stdin, sent as it arrives.
    Stream { name: String },
    /// `live patch PATH [FILE|-] [--keep]`: a new text for one of Stage's own source files.
    Patch {
        path: String,
        file: String,
        keep: bool,
    },
    /// `live eval <CODE|FILE|->` (or `--file PATH`): one-shot sandboxed Rust REPL evaluation.
    Eval { input: EvalInput },
    /// `unload`, `keep`, `drop`, `list`, `enable`, `disable`, `call`, `send`, `revert`: one command.
    Send(LiveCommand),
}

const USAGE: &str = "live <load NAME [FILE|-] [--keep] | stream NAME | unload NAME | \
     enable NAME [--hook HOOK] | disable NAME [--hook HOOK] | eval <CODE|FILE|-> | \
     send NAME TOPIC [PAYLOAD] | keep NAME | drop NAME | list | call NAME [PAYLOAD] | \
     patch PATH [FILE|-] [--keep] | revert PATH>";

/// Positional + `--`-aware slice of arguments after a `live <verb>` subcommand.
struct LiveArgs<'a> {
    args: &'a [String],
    literal_from: usize,
}

impl<'a> LiveArgs<'a> {
    fn new(args: &'a [String], literal_from: usize) -> Self {
        Self { args, literal_from }
    }

    #[inline]
    fn is_literal(&self, idx: usize) -> bool {
        idx >= self.literal_from
    }

    #[inline]
    fn len(&self) -> usize {
        self.args.len()
    }

    #[inline]
    fn get(&self, idx: usize) -> Option<&'a String> {
        self.args.get(idx)
    }
}

/// Parse the arguments after `live` (all arguments before `--` treated as option-eligible).
#[cfg(test)]
pub(crate) fn parse(args: &[String]) -> Result<LiveAction, String> {
    parse_with_literal(args, usize::MAX)
}

/// Parse the arguments after `live`, treating arguments at index `>= literal_from` as literal.
pub(crate) fn parse_with_literal(
    args: &[String],
    literal_from: usize,
) -> Result<LiveAction, String> {
    let (verb, rest) = args
        .split_first()
        .ok_or_else(|| format!("missing live subcommand (usage: {USAGE})"))?;
    let rest_args = LiveArgs::new(rest, literal_from.saturating_sub(1));
    if verb == "call" {
        // Everything after the name is the payload, whatever it looks like.
        let (name, words) = rest
            .split_first()
            .ok_or_else(|| format!("'live call' needs a NAME (usage: {USAGE})"))?;
        let cmd = LiveCommand::Call {
            name: name.clone(),
            payload: words.join(" "),
        };
        cmd.validate()?;
        return Ok(LiveAction::Send(cmd));
    }
    if verb == "send" {
        let Some((name, after_name)) = rest.split_first() else {
            return Err(format!("'live send' needs NAME and TOPIC (usage: {USAGE})"));
        };
        let Some((topic, words)) = after_name.split_first() else {
            return Err(format!(
                "'live send' needs a TOPIC after '{name}' (usage: {USAGE})"
            ));
        };
        if !rest_args.is_literal(1) && topic.starts_with('-') {
            return Err(format!("unknown option '{topic}' for 'live send'"));
        }
        let cmd = LiveCommand::Send {
            name: name.clone(),
            topic: topic.clone(),
            payload: words.join(" "),
        };
        cmd.validate()?;
        return Ok(LiveAction::Send(cmd));
    }
    if verb == "eval" {
        return parse_eval(&rest_args);
    }
    if verb == "enable" || verb == "disable" {
        return parse_toggle(verb, &rest_args);
    }
    let mut keep = false;
    let mut positional: Vec<&str> = Vec::new();
    for (idx, arg) in rest.iter().enumerate() {
        let is_lit = rest_args.is_literal(idx);
        match arg.as_str() {
            "--keep" if !is_lit && (verb == "load" || verb == "patch") => keep = true,
            "-" => positional.push("-"),
            flag if !is_lit && flag.starts_with('-') => {
                return Err(format!("unknown option '{flag}' for 'live {verb}'"));
            }
            value => positional.push(value),
        }
    }
    let named = |max: usize| -> Result<String, String> {
        let name = positional
            .first()
            .ok_or_else(|| format!("'live {verb}' needs a NAME (usage: {USAGE})"))?;
        if let Some(extra) = positional.get(max) {
            return Err(format!("unexpected argument '{extra}' for 'live {verb}'"));
        }
        validate_live_name(name)?;
        Ok((*name).to_owned())
    };
    // A source path of Stage's own tree, for `patch` and `revert`: any shape but an empty one.
    let pathed = |max: usize| -> Result<String, String> {
        let path = positional
            .first()
            .ok_or_else(|| format!("'live {verb}' needs a PATH (usage: {USAGE})"))?;
        if let Some(extra) = positional.get(max) {
            return Err(format!("unexpected argument '{extra}' for 'live {verb}'"));
        }
        validate_live_path(path)?;
        Ok((*path).to_owned())
    };
    match verb.as_str() {
        "patch" => Ok(LiveAction::Patch {
            path: pathed(2)?,
            file: positional.get(1).copied().unwrap_or("-").to_owned(),
            keep,
        }),
        "revert" => Ok(LiveAction::Send(LiveCommand::Revert { path: pathed(1)? })),
        "load" => Ok(LiveAction::Load {
            name: named(2)?,
            file: positional.get(1).copied().unwrap_or("-").to_owned(),
            keep,
        }),
        "stream" => Ok(LiveAction::Stream { name: named(1)? }),
        "unload" => Ok(LiveAction::Send(LiveCommand::Unload { name: named(1)? })),
        "keep" => Ok(LiveAction::Send(LiveCommand::Keep { name: named(1)? })),
        "drop" => Ok(LiveAction::Send(LiveCommand::Drop { name: named(1)? })),
        "list" => match positional.first() {
            Some(extra) => Err(format!("unexpected argument '{extra}' for 'live list'")),
            None => Ok(LiveAction::Send(LiveCommand::List)),
        },
        other => Err(format!(
            "unknown live subcommand '{other}' (usage: {USAGE})"
        )),
    }
}

fn parse_toggle(verb: &str, rest: &LiveArgs<'_>) -> Result<LiveAction, String> {
    let mut name: Option<String> = None;
    let mut hook: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest.args[i];
        let is_lit = rest.is_literal(i);
        if !is_lit && arg == "--hook" {
            if hook.is_some() {
                return Err(format!("--hook given more than once for 'live {verb}'"));
            }
            let val = rest
                .get(i + 1)
                .ok_or_else(|| format!("--hook requires a hook name for 'live {verb}'"))?;
            validate_live_hook(val)?;
            hook = Some(val.trim().to_owned());
            i += 2;
        } else if !is_lit && arg.starts_with("--hook=") {
            if hook.is_some() {
                return Err(format!("--hook given more than once for 'live {verb}'"));
            }
            let val = arg.strip_prefix("--hook=").unwrap_or("");
            validate_live_hook(val)?;
            hook = Some(val.trim().to_owned());
            i += 1;
        } else if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'live {verb}'"));
        } else if name.is_none() {
            validate_live_name(arg)?;
            name = Some(arg.clone());
            i += 1;
        } else {
            return Err(format!("unexpected argument '{arg}' for 'live {verb}'"));
        }
    }
    let name = name.ok_or_else(|| format!("'live {verb}' needs a NAME (usage: {USAGE})"))?;
    let cmd = if verb == "enable" {
        LiveCommand::Enable { name, hook }
    } else {
        LiveCommand::Disable { name, hook }
    };
    cmd.validate()?;
    Ok(LiveAction::Send(cmd))
}

fn parse_eval(rest: &LiveArgs<'_>) -> Result<LiveAction, String> {
    let mut file_flag: Option<String> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest.args[i];
        let is_lit = rest.is_literal(i);
        if !is_lit && arg == "--file" {
            if file_flag.is_some() {
                return Err("--file given more than once for 'live eval'".to_owned());
            }
            let val = rest
                .get(i + 1)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "--file requires a path (or '-') for 'live eval'".to_owned())?;
            file_flag = Some(val.clone());
            i += 2;
        } else if !is_lit && arg.starts_with("--file=") {
            if file_flag.is_some() {
                return Err("--file given more than once for 'live eval'".to_owned());
            }
            let val = arg.strip_prefix("--file=").unwrap_or("");
            if val.trim().is_empty() {
                return Err("--file requires a path (or '-') for 'live eval'".to_owned());
            }
            file_flag = Some(val.to_owned());
            i += 1;
        } else if !is_lit && arg == "-" {
            positional.push("-");
            i += 1;
        } else if !is_lit && arg.starts_with('-') {
            return Err(format!("unknown option '{arg}' for 'live eval'"));
        } else {
            positional.push(arg.as_str());
            i += 1;
        }
    }
    if let Some(path) = file_flag {
        if let Some(extra) = positional.first() {
            return Err(format!("unexpected argument '{extra}' for 'live eval'"));
        }
        let input = if path == "-" {
            EvalInput::Stdin
        } else {
            EvalInput::File(path)
        };
        return Ok(LiveAction::Eval { input });
    }
    match positional.as_slice() {
        [] => Err(format!(
            "'live eval' needs code, a file path, or '-' (usage: {USAGE})"
        )),
        ["-"] => Ok(LiveAction::Eval {
            input: EvalInput::Stdin,
        }),
        [raw] => {
            if raw.trim().is_empty() {
                return Err("eval snippet must not be empty".to_owned());
            }
            Ok(LiveAction::Eval {
                input: EvalInput::CodeOrFile((*raw).to_owned()),
            })
        }
        [_, extra, ..] => Err(format!(
            "unexpected argument '{extra}' for 'live eval' (quote multi-word Rust code as a single argument)"
        )),
    }
}
