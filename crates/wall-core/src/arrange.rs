//! What sections the wall's rows are made by (`arrangeBy`, 2026-12-10): a new
//! unit's row is its section's ([`crate::strips::row_for_section`]). The rows
//! themselves, their slots and their layout are [`crate::strips`].

/// What sections an arrangement makes (the `arrangeBy` knob).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArrangeBy {
    /// This host's agents, then each other host's (by name), then terminals
    /// that are no agent's.
    #[default]
    Host,
    /// One section: everything by name.
    Name,
}

impl ArrangeBy {
    pub const fn as_str(self) -> &'static str {
        match self {
            ArrangeBy::Host => "host",
            ArrangeBy::Name => "name",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "host" => Some(ArrangeBy::Host),
            "name" => Some(ArrangeBy::Name),
            _ => None,
        }
    }

    /// The section of a unit whose first terminal is `terminal_id`.
    pub fn section_of(self, terminal_id: &str) -> (u8, String) {
        match self {
            ArrangeBy::Name => (0, String::new()),
            ArrangeBy::Host => match crate::names::agent_of_terminal_id(terminal_id) {
                Some(agent) => match agent.split_once('@') {
                    Some((_, host)) => (1, host.to_owned()),
                    None => (0, String::new()),
                },
                None => (2, String::new()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_host_puts_this_hosts_agents_first_then_each_other_host_then_shells() {
        let by = ArrangeBy::Host;
        assert_eq!(by.section_of("gx-lead"), (0, String::new()));
        assert_eq!(
            by.section_of("laptop/agents/agent-lead"),
            (1, "laptop".into())
        );
        assert_eq!(by.section_of("t3"), (2, String::new()));
        assert!(by.section_of("gx-lead") < by.section_of("hub/agents/agent-x"));
        assert!(by.section_of("hub/agents/agent-x") < by.section_of("laptop/agents/agent-x"));
        assert_eq!(
            ArrangeBy::Name.section_of("t3"),
            ArrangeBy::Name.section_of("gx-a")
        );
        for by in [ArrangeBy::Host, ArrangeBy::Name] {
            assert_eq!(ArrangeBy::parse(by.as_str()), Some(by));
        }
        assert_eq!(
            crate::settings::ARRANGE_BY_OPTIONS,
            [ArrangeBy::Host.as_str(), ArrangeBy::Name.as_str()]
        );
    }
}
