//! Publishing the wall's focus to the agent bus, for a voice bot that follows
//! it (`wall.focus.publish`, 2026-11-28; the contract is voicebot's
//! `docs/research/wall-focus-voice-contract.md`).
//!
//! When it is on (the `focusPublish` knob, off by default), the host publishes
//! what is focused with `agent focus --client wall ...` whenever that changes,
//! when the wall starts, and `--clear` when nothing is focused and when the
//! wall quits:
//! - a terminal that shows an agent: `agent focus --client wall NAME[@HOST]`;
//! - a local terminal: `agent focus --client wall --terminal T --ns NS`;
//! - a remote terminal (`<host>/<ns>/<id>`):
//!   `agent focus --client wall --terminal ID --ns NS --target-host HOST`;
//! - nothing: `agent focus --client wall --clear`;
//!
//! each with `--for-bot B` when the `focusForBot` knob names one. This module
//! is the model: what is focused, and the command line that says so. Running
//! it, coalescing rapid changes and reporting failures are the host's.

/// The client name the wall publishes under.
pub const CLIENT: &str = "wall";

/// What the wall has focused, as the bus is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    /// Nothing is focused.
    Nothing,
    /// A terminal that shows an agent: the agent, `name` or `name@host`.
    Agent(String),
    /// A terminal on this host in the wall's own namespace, by its termd id.
    Terminal(String),
    /// A terminal addressed by namespace and optional remote host
    /// (`<host>/<ns>/<terminal>` or local extra-namespace `<ns>/<terminal>`).
    ScopedTerminal {
        host: Option<String>,
        ns: String,
        terminal: String,
    },
}

impl FocusTarget {
    /// Builds a non-agent terminal target from a wall panel id, splitting
    /// canonical remote ids (`<host>/<ns>/<terminal>`) and local
    /// extra-namespace ids (`<ns>/<terminal>`) so `--terminal` always carries
    /// the bare termd terminal id rather than a slash-delimited panel id.
    pub fn for_terminal(id: &str) -> Self {
        if let Some((host, ns, terminal)) = crate::conn::parse_remote_terminal_id(id) {
            return Self::ScopedTerminal {
                host: Some(host.to_owned()),
                ns: ns.to_owned(),
                terminal: terminal.to_owned(),
            };
        }
        if let Some((ns, terminal)) = parse_local_scoped_terminal_id(id) {
            return Self::ScopedTerminal {
                host: None,
                ns: ns.to_owned(),
                terminal: terminal.to_owned(),
            };
        }
        Self::Terminal(id.to_owned())
    }
}

fn parse_local_scoped_terminal_id(id: &str) -> Option<(&str, &str)> {
    let (ns, terminal) = id.split_once('/')?;
    if terminal.contains('/') {
        return None;
    }
    (crate::conn::is_valid_termd_segment(ns) && crate::conn::is_valid_termd_segment(terminal))
        .then_some((ns, terminal))
}

fn push_terminal_args(argv: &mut Vec<String>, host: Option<&str>, ns: &str, terminal: &str) {
    argv.extend([
        "--terminal".to_string(),
        terminal.to_string(),
        "--ns".to_string(),
        ns.to_string(),
    ]);
    if let Some(h) = host {
        argv.extend(["--target-host".to_string(), h.to_string()]);
    }
}

/// The `agent` arguments that publish `target` from a wall on termd namespace `ns`.
pub fn focus_argv(target: &FocusTarget, ns: &str, for_bot: &str) -> Vec<String> {
    let mut argv: Vec<String> = vec!["focus".into(), "--client".into(), CLIENT.into()];
    match target {
        FocusTarget::Nothing => {
            argv.push("--clear".into());
            return argv;
        }
        FocusTarget::Agent(agent) => argv.push(agent.clone()),
        FocusTarget::Terminal(id) => match FocusTarget::for_terminal(id) {
            FocusTarget::ScopedTerminal {
                host,
                ns: target_ns,
                terminal,
            } => push_terminal_args(&mut argv, host.as_deref(), &target_ns, &terminal),
            _ => push_terminal_args(&mut argv, None, ns, id),
        },
        FocusTarget::ScopedTerminal {
            host,
            ns: target_ns,
            terminal,
        } => push_terminal_args(&mut argv, host.as_deref(), target_ns, terminal),
    }
    let bot = for_bot.trim();
    if !bot.is_empty() {
        argv.extend(["--for-bot".to_string(), bot.to_string()]);
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_says_what_is_focused_and_for_which_bot() {
        let agent = FocusTarget::Agent("helper@laptop-2".into());
        assert_eq!(
            focus_argv(&agent, "rs-wall", "voicebot"),
            [
                "focus",
                "--client",
                "wall",
                "helper@laptop-2",
                "--for-bot",
                "voicebot"
            ]
        );
        assert_eq!(
            focus_argv(&FocusTarget::Terminal("t3".into()), "rs-wall", " "),
            [
                "focus",
                "--client",
                "wall",
                "--terminal",
                "t3",
                "--ns",
                "rs-wall"
            ]
        );
        // A clear names no bot: it clears the wall's focus for every one.
        assert_eq!(
            focus_argv(&FocusTarget::Nothing, "rs-wall", "voicebot"),
            ["focus", "--client", "wall", "--clear"]
        );
    }

    #[test]
    fn remote_and_extra_namespace_terminal_ids_split_into_terminal_ns_and_target_host() {
        let remote = FocusTarget::for_terminal("peer-a/rs-wall/clock-1");
        assert_eq!(
            remote,
            FocusTarget::ScopedTerminal {
                host: Some("peer-a".into()),
                ns: "rs-wall".into(),
                terminal: "clock-1".into(),
            }
        );
        assert_eq!(
            focus_argv(&remote, "local-wall", "voicebot"),
            [
                "focus",
                "--client",
                "wall",
                "--terminal",
                "clock-1",
                "--ns",
                "rs-wall",
                "--target-host",
                "peer-a",
                "--for-bot",
                "voicebot",
            ]
        );
        // Defensive: even a raw FocusTarget::Terminal holding `<host>/<ns>/<id>` splits cleanly.
        assert_eq!(
            focus_argv(
                &FocusTarget::Terminal("peer-a/rs-wall/clock-1".into()),
                "local-wall",
                "",
            ),
            [
                "focus",
                "--client",
                "wall",
                "--terminal",
                "clock-1",
                "--ns",
                "rs-wall",
                "--target-host",
                "peer-a",
            ]
        );
        // Local extra-namespace panel `<ns>/<id>` uses its own namespace without `--target-host`.
        let local_extra = FocusTarget::for_terminal("extra-ns/t9");
        assert_eq!(
            local_extra,
            FocusTarget::ScopedTerminal {
                host: None,
                ns: "extra-ns".into(),
                terminal: "t9".into(),
            }
        );
        assert_eq!(
            focus_argv(&local_extra, "rs-wall", ""),
            [
                "focus",
                "--client",
                "wall",
                "--terminal",
                "t9",
                "--ns",
                "extra-ns",
            ]
        );
    }
}
