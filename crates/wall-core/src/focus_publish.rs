//! Publishing the wall's focus to the agent bus, for a voice bot that follows
//! it (`wall.focus.publish`, 2026-11-28; the contract is voicebot's
//! `docs/research/wall-focus-voice-contract.md`).
//!
//! When it is on (the `focusPublish` knob, off by default), the host publishes
//! what is focused with `agent focus --client wall ...` whenever that changes,
//! when the wall starts, and `--clear` when nothing is focused and when the
//! wall quits:
//! - a terminal that shows an agent: `agent focus --client wall NAME[@HOST]`;
//! - any other terminal: `agent focus --client wall --terminal T --ns NS`;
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
    /// A terminal no agent is in, by its termd id.
    Terminal(String),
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
        FocusTarget::Terminal(id) => {
            argv.extend([
                "--terminal".to_string(),
                id.clone(),
                "--ns".to_string(),
                ns.to_string(),
            ]);
        }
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
}
