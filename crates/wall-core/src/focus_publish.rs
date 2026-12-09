//! Publishing the wall's focus to the agent bus, for a voice bot that follows
//! it (`wall.focus.publish`, 2026-11-28; the contract is voicebot's
//! `docs/research/wall-focus-voice-contract.md`).
//!
//! When it is on (the `focusPublish` knob, off by default), the host sends what
//! is focused to the local bus's `control.sock` as one `focus_set` record for
//! client `wall` whenever that changes and when the wall starts, and
//! `focus_clear` when nothing is focused:
//! - a terminal that shows an agent: `agent` (and `target_host` for `NAME@HOST`);
//! - a local terminal: `terminal` and `ns`;
//! - a remote terminal (`<host>/<ns>/<id>`): `terminal`, `ns` and `target_host`;
//!
//! each with `for_bot` when the `focusForBot` knob names one. The bus clears
//! the wall's focus itself when the wall's connection closes, so quitting needs
//! no clear. This module is the model: what is focused, and the record that
//! says so. Sending it and reporting failures are the host's.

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

/// One `focus_set` record (its client is always [`CLIENT`]), as the bus's
/// `control.sock` takes it. Empty strings are omitted on the wire.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusRecord {
    /// The host the focused thing is on; empty for this host.
    pub target_host: String,
    /// The termd namespace; empty lets the bus pick (an agent's own).
    pub ns: String,
    /// The bare termd terminal id; empty for an agent (the bus fills it in).
    pub terminal: String,
    /// The agent, by its name on `target_host`.
    pub agent: Option<String>,
    /// The bot this focus is meant for.
    pub for_bot: Option<String>,
}

impl FocusRecord {
    /// A short human form for reports: `helper@laptop-2 for voicebot`,
    /// `terminal clock-1 in rs-wall on peer-a`.
    pub fn describe(&self) -> String {
        let mut out = match &self.agent {
            Some(a) => a.clone(),
            None => format!("terminal {} in {}", self.terminal, self.ns),
        };
        if !self.target_host.is_empty() {
            out.push_str(if self.agent.is_some() { "@" } else { " on " });
            out.push_str(&self.target_host);
        }
        if let Some(b) = &self.for_bot {
            out.push_str(" for ");
            out.push_str(b);
        }
        out
    }
}

fn terminal_record(host: Option<&str>, ns: &str, terminal: &str) -> FocusRecord {
    FocusRecord {
        target_host: host.unwrap_or_default().to_string(),
        ns: ns.to_string(),
        terminal: terminal.to_string(),
        ..FocusRecord::default()
    }
}

/// The record that publishes `target` from a wall on termd namespace `ns`;
/// `None` means clear (a clear names no bot: it clears the wall's focus for
/// every one).
pub fn focus_record(target: &FocusTarget, ns: &str, for_bot: &str) -> Option<FocusRecord> {
    let mut rec = match target {
        FocusTarget::Nothing => return None,
        FocusTarget::Agent(agent) => {
            let (name, host) = agent.split_once('@').unwrap_or((agent.as_str(), ""));
            FocusRecord {
                target_host: host.to_string(),
                agent: Some(name.to_string()),
                ..FocusRecord::default()
            }
        }
        FocusTarget::Terminal(id) => match FocusTarget::for_terminal(id) {
            FocusTarget::ScopedTerminal {
                host,
                ns: target_ns,
                terminal,
            } => terminal_record(host.as_deref(), &target_ns, &terminal),
            _ => terminal_record(None, ns, id),
        },
        FocusTarget::ScopedTerminal {
            host,
            ns: target_ns,
            terminal,
        } => terminal_record(host.as_deref(), target_ns, terminal),
    };
    let bot = for_bot.trim();
    if !bot.is_empty() {
        rec.for_bot = Some(bot.to_string());
    }
    Some(rec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(host: &str, ns: &str, terminal: &str, bot: Option<&str>) -> Option<FocusRecord> {
        Some(FocusRecord {
            target_host: host.into(),
            ns: ns.into(),
            terminal: terminal.into(),
            agent: None,
            for_bot: bot.map(Into::into),
        })
    }

    #[test]
    fn the_record_says_what_is_focused_and_for_which_bot() {
        let agent = FocusTarget::Agent("helper@laptop-2".into());
        let rec = focus_record(&agent, "rs-wall", "voicebot").unwrap();
        assert_eq!(
            rec,
            FocusRecord {
                target_host: "laptop-2".into(),
                agent: Some("helper".into()),
                for_bot: Some("voicebot".into()),
                ..FocusRecord::default()
            }
        );
        assert_eq!(rec.describe(), "helper@laptop-2 for voicebot");
        let local = focus_record(&FocusTarget::Agent("helper".into()), "rs-wall", "").unwrap();
        assert_eq!(
            (local.agent.as_deref(), local.target_host.as_str()),
            (Some("helper"), "")
        );
        assert_eq!(
            focus_record(&FocusTarget::Terminal("t3".into()), "rs-wall", " "),
            term("", "rs-wall", "t3", None)
        );
        // Nothing focused is a clear, whatever the bot.
        assert_eq!(
            focus_record(&FocusTarget::Nothing, "rs-wall", "voicebot"),
            None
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
        let rec = focus_record(&remote, "local-wall", "voicebot");
        assert_eq!(rec, term("peer-a", "rs-wall", "clock-1", Some("voicebot")));
        assert_eq!(
            rec.unwrap().describe(),
            "terminal clock-1 in rs-wall on peer-a for voicebot"
        );
        // Defensive: even a raw FocusTarget::Terminal holding `<host>/<ns>/<id>` splits cleanly.
        assert_eq!(
            focus_record(
                &FocusTarget::Terminal("peer-a/rs-wall/clock-1".into()),
                "local-wall",
                "",
            ),
            term("peer-a", "rs-wall", "clock-1", None)
        );
        // Local extra-namespace panel `<ns>/<id>` uses its own namespace and no target host.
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
            focus_record(&local_extra, "rs-wall", ""),
            term("", "extra-ns", "t9", None)
        );
    }
}
