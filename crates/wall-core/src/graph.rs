//! Who is related to whom on the wall (`wall.graph`, 2026-11-28): agents and
//! terminals as nodes, and the edges between them.
//!
//! Three kinds of edge:
//! - **spawn**: an agent and the agent that spawned it, from the fleet feed's
//!   `parent` (nothing to record: it is read off each snapshot);
//! - **message**: one agent sent another a message (`agent send`), recorded by
//!   [`AgentGraph::note_message`] from the fleet feed's message lines (every
//!   host's, over the bus; this host's `agent history` until 2026-11-28),
//!   or from `wall.graph.message`;
//! - **link**: one drawn on purpose by whoever drives the wall
//!   (`wall.graph.link a b <label>`): a person, an agent, or the view's
//!   specialist, to say what the feeds cannot ("reviews", "waits on").
//!
//! A node is an agent (`name@host`) or a terminal (`t3`). An agent shown in a
//! terminal is drawn as that terminal, so an edge is drawn between two
//! terminals when both of its ends are on the wall; the rest are listed by
//! `wall.graph` and drawn once agents without a terminal have a place of their
//! own. This module holds what is recorded and joins it with the fleet and the
//! terminals the wall passes in; it draws nothing.

use std::collections::BTreeMap;

/// How long a message's pulse runs along its edge, in wall ms.
pub const PULSE_MS: f64 = 4000.0;

/// The longest message preview kept, in chars.
pub const PREVIEW_CHARS: usize = 120;

/// What an edge says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeKind {
    /// `to` was spawned by `from`.
    Spawn,
    /// `from` sent `to` messages.
    Message,
    /// Drawn on purpose (`wall.graph.link`).
    Link,
}

impl EdgeKind {
    /// `spawn`, `message` or `link`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Message => "message",
            Self::Link => "link",
        }
    }
}

/// The messages one agent has sent another.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageEdge {
    /// How many.
    pub count: u32,
    /// When the last was sent, as its source says (`2026-11-28T17:11:43.884Z`).
    pub last_at: Option<String>,
    /// Wall ms the last one arrived, when it arrived live (a backlog read at
    /// start has none, and pulses nothing).
    pub arrived_ms: Option<f64>,
    /// The start of the last one.
    pub preview: String,
}

/// What the wall records of its relationships ([`crate::wall::Wall`] holds one).
#[derive(Clone, Debug, PartialEq)]
pub struct AgentGraph {
    messages: BTreeMap<(String, String), MessageEdge>,
    links: BTreeMap<(String, String), String>,
    /// Whether the wall draws the edges (`wall.graph show|hide`).
    pub shown: bool,
}

impl Default for AgentGraph {
    fn default() -> Self {
        Self {
            messages: BTreeMap::new(),
            links: BTreeMap::new(),
            shown: true,
        }
    }
}

/// One node: an agent, a terminal, or an agent shown in a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphNode {
    /// `name@host` for an agent, the terminal's id for a terminal no agent is in.
    pub id: String,
    /// The terminal it is drawn as, if it is on the wall.
    pub terminal: Option<String>,
    /// The agent's status word, for an agent.
    pub status: Option<String>,
    /// Whether it is an agent.
    pub agent: bool,
}

/// One edge, joined with the nodes it runs between.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphEdge {
    pub kind: EdgeKind,
    pub from: String,
    pub to: String,
    /// Messages sent (1 for spawn and link).
    pub count: u32,
    /// A link's label, or a message edge's last preview.
    pub label: Option<String>,
    /// When the last message was sent.
    pub last_at: Option<String>,
    /// Wall ms the last message arrived live.
    pub arrived_ms: Option<f64>,
    /// The terminals the ends are drawn as, when on the wall.
    pub from_terminal: Option<String>,
    pub to_terminal: Option<String>,
}

impl GraphEdge {
    /// How far the latest message's pulse has to run, `1.0` as it arrives to
    /// `0.0` once [`PULSE_MS`] has passed (and `0.0` for anything else).
    pub fn pulse(&self, now_ms: f64) -> f64 {
        match self.arrived_ms {
            Some(at) if self.kind == EdgeKind::Message => {
                (1.0 - (now_ms - at) / PULSE_MS).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }
}

/// The nodes and edges at one moment ([`AgentGraph::view`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphView {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

impl GraphView {
    /// Whether any message is still pulsing at `now_ms` (the wall keeps drawing).
    pub fn pulsing(&self, now_ms: f64) -> bool {
        self.edges.iter().any(|e| e.pulse(now_ms) > 0.0)
    }

    /// The node `id` names.
    pub fn node(&self, id: &str) -> Option<&GraphNode> {
        self.nodes.iter().find(|n| n.id == id)
    }
}

/// An agent in the fleet, as the graph needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetNode {
    /// `name@host`.
    pub target: String,
    /// The agent that spawned it, `name@host`, if any.
    pub parent: Option<String>,
    pub status: Option<String>,
}

/// A terminal on the wall, as the graph needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WallTerminal {
    pub id: String,
    /// The agent it shows, `name@host`, if any.
    pub agent: Option<String>,
}

fn preview_of(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= PREVIEW_CHARS {
        flat
    } else {
        let mut cut: String = flat.chars().take(PREVIEW_CHARS - 1).collect();
        cut.push('…');
        cut
    }
}

impl AgentGraph {
    /// Record a message `from` sent `to` (both already resolved to node ids).
    /// `arrived_ms` is the wall's clock for one that arrived live, `None` for
    /// one read from a backlog. Returns the edge's count.
    pub fn note_message(
        &mut self,
        from: &str,
        to: &str,
        text: &str,
        at: Option<&str>,
        arrived_ms: Option<f64>,
    ) -> u32 {
        let e = self
            .messages
            .entry((from.to_string(), to.to_string()))
            .or_default();
        e.count += 1;
        e.preview = preview_of(text);
        if let Some(at) = at.filter(|a| !a.is_empty()) {
            e.last_at = Some(at.to_string());
        }
        if arrived_ms.is_some() {
            e.arrived_ms = arrived_ms;
        }
        e.count
    }

    /// Draw (or relabel) a link `from` → `to`. Whether it is new.
    pub fn link(&mut self, from: &str, to: &str, label: &str) -> bool {
        self.links
            .insert((from.to_string(), to.to_string()), label.trim().to_string())
            .is_none()
    }

    /// Remove the link `from` → `to` (either way round). Whether there was one.
    pub fn unlink(&mut self, from: &str, to: &str) -> bool {
        let a = self
            .links
            .remove(&(from.to_string(), to.to_string()))
            .is_some();
        let b = self
            .links
            .remove(&(to.to_string(), from.to_string()))
            .is_some();
        a || b
    }

    /// Forget recorded messages and/or links. How many edges went.
    pub fn clear(&mut self, messages: bool, links: bool) -> usize {
        let mut n = 0;
        if messages {
            n += self.messages.len();
            self.messages.clear();
        }
        if links {
            n += self.links.len();
            self.links.clear();
        }
        n
    }

    /// The recorded message edges.
    pub fn messages(&self) -> impl Iterator<Item = (&(String, String), &MessageEdge)> {
        self.messages.iter()
    }

    /// Join what is recorded with the fleet and the wall's terminals.
    pub fn view(&self, fleet: &[FleetNode], terminals: &[WallTerminal]) -> GraphView {
        let mut nodes: Vec<GraphNode> = Vec::with_capacity(fleet.len() + terminals.len());
        let mut agent_terminal: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::with_capacity(terminals.len());
        let mut direct_terminals: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(terminals.len());
        for t in terminals {
            direct_terminals.insert(t.id.as_str());
            if let Some(a) = t.agent.as_deref() {
                agent_terminal.entry(a).or_insert(t.id.as_str());
            }
        }
        let mut node_seen: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(fleet.len() + terminals.len());
        for a in fleet {
            node_seen.insert(a.target.as_str());
            nodes.push(GraphNode {
                id: a.target.clone(),
                terminal: agent_terminal
                    .get(a.target.as_str())
                    .map(|t| (*t).to_string()),
                status: a.status.clone(),
                agent: true,
            });
        }
        // An agent a terminal shows that the fleet does not list (ended, or its
        // host's feed is down) is still that terminal's agent.
        for t in terminals {
            match t.agent.as_deref() {
                Some(a) if node_seen.contains(a) => {}
                Some(a) => {
                    node_seen.insert(a);
                    nodes.push(GraphNode {
                        id: a.to_string(),
                        terminal: Some(t.id.clone()),
                        status: None,
                        agent: true,
                    });
                }
                None => nodes.push(GraphNode {
                    id: t.id.clone(),
                    terminal: Some(t.id.clone()),
                    status: None,
                    agent: false,
                }),
            }
        }
        let terminal_of = |id: &str| -> Option<String> {
            agent_terminal
                .get(id)
                .copied()
                .or_else(|| direct_terminals.get(id).copied())
                .map(str::to_owned)
        };

        let mut edges = Vec::new();
        for a in fleet {
            if let Some(p) = a.parent.as_deref().filter(|p| !p.is_empty()) {
                edges.push(GraphEdge {
                    kind: EdgeKind::Spawn,
                    from: p.to_string(),
                    to: a.target.clone(),
                    count: 1,
                    label: None,
                    last_at: None,
                    arrived_ms: None,
                    from_terminal: terminal_of(p),
                    to_terminal: terminal_of(&a.target),
                });
            }
        }
        for ((from, to), m) in &self.messages {
            edges.push(GraphEdge {
                kind: EdgeKind::Message,
                from: from.clone(),
                to: to.clone(),
                count: m.count,
                label: (!m.preview.is_empty()).then(|| m.preview.clone()),
                last_at: m.last_at.clone(),
                arrived_ms: m.arrived_ms,
                from_terminal: terminal_of(from),
                to_terminal: terminal_of(to),
            });
        }
        for ((from, to), label) in &self.links {
            edges.push(GraphEdge {
                kind: EdgeKind::Link,
                from: from.clone(),
                to: to.clone(),
                count: 1,
                label: (!label.is_empty()).then(|| label.clone()),
                last_at: None,
                arrived_ms: None,
                from_terminal: terminal_of(from),
                to_terminal: terminal_of(to),
            });
        }
        GraphView { nodes, edges }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet() -> Vec<FleetNode> {
        vec![
            FleetNode {
                target: "lead@m2".into(),
                parent: None,
                status: Some("idle".into()),
            },
            FleetNode {
                target: "ui@m2".into(),
                parent: Some("lead@m2".into()),
                status: Some("processing".into()),
            },
            FleetNode {
                target: "far@hub".into(),
                parent: None,
                status: None,
            },
        ]
    }

    fn terminals() -> Vec<WallTerminal> {
        vec![
            WallTerminal {
                id: "t1".into(),
                agent: Some("lead@m2".into()),
            },
            WallTerminal {
                id: "t2".into(),
                agent: Some("ui@m2".into()),
            },
            WallTerminal {
                id: "t3".into(),
                agent: None,
            },
            WallTerminal {
                id: "t4".into(),
                agent: Some("gone@m2".into()),
            },
        ]
    }

    #[test]
    fn nodes_are_the_fleets_agents_and_the_walls_terminals_one_each() {
        let v = AgentGraph::default().view(&fleet(), &terminals());
        let ids: Vec<(&str, Option<&str>, bool)> = v
            .nodes
            .iter()
            .map(|n| (n.id.as_str(), n.terminal.as_deref(), n.agent))
            .collect();
        assert_eq!(
            ids,
            [
                ("lead@m2", Some("t1"), true),
                ("ui@m2", Some("t2"), true),
                ("far@hub", None, true),
                ("t3", Some("t3"), false),
                ("gone@m2", Some("t4"), true),
            ]
        );
        // The spawn edge is read off the fleet, and lands on both terminals.
        assert_eq!(v.edges.len(), 1);
        let e = &v.edges[0];
        assert_eq!(
            (e.kind, e.from.as_str(), e.to.as_str()),
            (EdgeKind::Spawn, "lead@m2", "ui@m2")
        );
        assert_eq!(
            (e.from_terminal.as_deref(), e.to_terminal.as_deref()),
            (Some("t1"), Some("t2"))
        );
    }

    #[test]
    fn messages_count_up_keep_the_last_preview_and_pulse_only_when_live() {
        let mut g = AgentGraph::default();
        assert_eq!(
            g.note_message(
                "lead@m2",
                "far@hub",
                "old news",
                Some("2026-11-28T10:00:00Z"),
                None
            ),
            1
        );
        let text = format!("lead:  {}\n", "x".repeat(200));
        assert_eq!(
            g.note_message("lead@m2", "far@hub", &text, None, Some(1000.0)),
            2
        );
        let v = g.view(&fleet(), &terminals());
        let e = v
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Message)
            .unwrap();
        assert_eq!(e.count, 2);
        assert_eq!(
            e.last_at.as_deref(),
            Some("2026-11-28T10:00:00Z"),
            "kept when the next has none"
        );
        let label = e.label.as_deref().unwrap();
        assert_eq!(label.chars().count(), PREVIEW_CHARS);
        assert!(
            label.starts_with("lead: xxx") && label.ends_with('…'),
            "{label}"
        );
        assert_eq!(
            (e.from_terminal.as_deref(), e.to_terminal.as_deref()),
            (Some("t1"), None)
        );
        assert_eq!(e.pulse(1000.0), 1.0);
        assert!((e.pulse(1000.0 + PULSE_MS / 2.0) - 0.5).abs() < 1e-9);
        assert_eq!(e.pulse(1000.0 + PULSE_MS), 0.0);
        assert!(v.pulsing(1500.0) && !v.pulsing(1000.0 + PULSE_MS));

        // A backlog message never pulses.
        let mut quiet = AgentGraph::default();
        quiet.note_message("a@m2", "b@m2", "hi", None, None);
        assert!(!quiet.view(&[], &[]).pulsing(0.0));
    }

    #[test]
    fn links_are_drawn_relabelled_and_removed_either_way_round() {
        let mut g = AgentGraph::default();
        assert!(g.link("t3", "ui@m2", "reviews"));
        assert!(!g.link("t3", "ui@m2", " waits on "), "relabelled, not new");
        let v = g.view(&fleet(), &terminals());
        let e = v.edges.iter().find(|e| e.kind == EdgeKind::Link).unwrap();
        assert_eq!(e.label.as_deref(), Some("waits on"));
        assert_eq!(
            (e.from_terminal.as_deref(), e.to_terminal.as_deref()),
            (Some("t3"), Some("t2"))
        );
        assert!(g.unlink("ui@m2", "t3"));
        assert!(!g.unlink("ui@m2", "t3"));
        g.link("a", "b", "");
        g.note_message("a", "b", "x", None, None);
        assert_eq!(g.clear(true, false), 1);
        assert_eq!(g.clear(true, true), 1);
        assert!(g.view(&[], &[]).edges.is_empty());
    }
}
