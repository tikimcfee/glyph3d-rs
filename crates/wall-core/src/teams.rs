//! Agent teams (`wall.agents.teams`, the `agentTeams` knob, 2026-12-04): an
//! agent and the agents it spawned, gathered into one group, the lead's
//! terminal in its first cell, so the wall shows who parents whom.
//!
//! This module plans: from the graph's spawn edges and which agents have a
//! terminal on the wall, which teams there are and what each holds. The wall
//! applies the plan ([`crate::wall`]) and owns what sticks: a terminal or a
//! team group a team has placed once is never placed again, so a person who
//! moves one out (or moves a lead anywhere) is not undone by the next feed.
//!
//! A team is an agent whose own terminal and descendants make at least two
//! cells. A descendant that leads a team of its own is one cell, its team's
//! group nested in this one; one that does not lends its terminal, and the
//! cells of its own spawned agents, to the nearest team above it. [`plan`]
//! can cap how deep teams go (past the cap, a would-be team's cells go to
//! the team above); the wall sets none, each team being a column of its own.

use std::collections::{BTreeMap, HashSet};

use crate::graph::{EdgeKind, GraphView};

/// One cell a team holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TeamCell {
    /// A terminal on the wall.
    Terminal(String),
    /// The team (its lead's node id) whose group takes the cell.
    Team(String),
}

/// One team to form or keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamPlan {
    /// The lead's node id (`name@host`).
    pub lead: String,
    /// Its cells, the lead's own terminal first when it has one.
    pub cells: Vec<TeamCell>,
    /// The nest level its group takes (1: outermost).
    pub level: usize,
}

/// The teams `view`'s spawn edges make, a nested team before the team that
/// holds it, no team deeper than `max_depth` levels.
pub fn plan(view: &GraphView, max_depth: usize) -> Vec<TeamPlan> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut has_parent: HashSet<&str> = HashSet::new();
    let mut agents: Vec<&str> = Vec::new();
    for e in view.edges.iter().filter(|e| e.kind == EdgeKind::Spawn) {
        let list = children.entry(e.from.as_str()).or_default();
        if !list.contains(&e.to.as_str()) {
            list.push(e.to.as_str());
        }
        has_parent.insert(e.to.as_str());
        for end in [e.from.as_str(), e.to.as_str()] {
            if !agents.contains(&end) {
                agents.push(end);
            }
        }
    }
    let terminal: BTreeMap<&str, &str> = view
        .nodes
        .iter()
        .filter_map(|n| n.terminal.as_deref().map(|t| (n.id.as_str(), t)))
        .collect();
    let mut out = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    // Roots first; then whatever a cycle left unreached, once each.
    let roots: Vec<&str> = agents
        .iter()
        .copied()
        .filter(|a| !has_parent.contains(a))
        .collect();
    for a in roots.into_iter().chain(agents.iter().copied()) {
        if !seen.contains(a) {
            walk(
                a,
                1,
                max_depth.max(1),
                &children,
                &terminal,
                &mut seen,
                &mut out,
            );
        }
    }
    out
}

/// The cells `agent` hands the team above it, planning its own team (at
/// `level`) when it makes one.
fn walk<'a>(
    agent: &'a str,
    level: usize,
    max_depth: usize,
    children: &BTreeMap<&'a str, Vec<&'a str>>,
    terminal: &BTreeMap<&'a str, &'a str>,
    seen: &mut HashSet<&'a str>,
    out: &mut Vec<TeamPlan>,
) -> Vec<TeamCell> {
    if !seen.insert(agent) {
        return Vec::new();
    }
    let can_lead = level <= max_depth;
    // A team's spawned agents sit a level in; past the depth they sit with
    // this agent's cells, in the team above.
    let child_level = if can_lead { level + 1 } else { level };
    let mut cells: Vec<TeamCell> = terminal
        .get(agent)
        .map(|t| TeamCell::Terminal((*t).to_string()))
        .into_iter()
        .collect();
    for c in children.get(agent).into_iter().flatten() {
        cells.extend(walk(
            c,
            child_level,
            max_depth,
            children,
            terminal,
            seen,
            out,
        ));
    }
    if can_lead && cells.len() >= 2 {
        out.push(TeamPlan {
            lead: agent.to_string(),
            cells,
            level,
        });
        vec![TeamCell::Team(agent.to_string())]
    } else {
        cells
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{AgentGraph, FleetNode, WallTerminal};

    fn view(edges: &[(&str, &str)], shown: &[&str]) -> GraphView {
        let mut fleet: Vec<FleetNode> = Vec::new();
        for (parent, child) in edges {
            for (name, p) in [(*parent, None), (*child, Some(*parent))] {
                match fleet.iter_mut().find(|f| f.target == name) {
                    Some(f) => {
                        if p.is_some() {
                            f.parent = p.map(str::to_owned);
                        }
                    }
                    None => fleet.push(FleetNode {
                        target: name.to_owned(),
                        parent: p.map(str::to_owned),
                        status: None,
                    }),
                }
            }
        }
        let terminals: Vec<WallTerminal> = shown
            .iter()
            .map(|a| WallTerminal {
                id: format!("t-{a}"),
                agent: Some((*a).to_owned()),
            })
            .collect();
        AgentGraph::default().view(&fleet, &terminals)
    }

    fn term(a: &str) -> TeamCell {
        TeamCell::Terminal(format!("t-{a}"))
    }

    #[test]
    fn a_lead_and_what_it_spawned_make_a_team_a_sub_team_one_cell() {
        let v = view(
            &[
                ("lead", "ui"),
                ("ui", "helper"),
                ("lead", "db"),
                ("lead", "gone"),
            ],
            &["lead", "ui", "helper", "db", "solo"],
        );
        let plans = plan(&v, 3);
        assert_eq!(
            plans,
            vec![
                TeamPlan {
                    lead: "ui".into(),
                    cells: vec![term("ui"), term("helper")],
                    level: 2
                },
                TeamPlan {
                    lead: "lead".into(),
                    cells: vec![term("lead"), TeamCell::Team("ui".into()), term("db")],
                    level: 1,
                },
            ]
        );
    }

    #[test]
    fn one_cell_is_no_team_and_its_terminal_goes_up() {
        // `mid` has no terminal and one child: it lends that child up.
        let v = view(&[("lead", "mid"), ("mid", "kid")], &["lead", "kid"]);
        assert_eq!(
            plan(&v, 3),
            vec![TeamPlan {
                lead: "lead".into(),
                cells: vec![term("lead"), term("kid")],
                level: 1
            }]
        );
        // A lone agent with one spawned agent off the wall is no team.
        assert!(plan(&view(&[("a", "b")], &["a"]), 3).is_empty());
    }

    #[test]
    fn past_the_depth_a_would_be_team_gives_its_cells_to_the_team_above() {
        let v = view(&[("a", "b"), ("b", "c"), ("c", "d")], &["a", "b", "c", "d"]);
        let plans = plan(&v, 2);
        assert_eq!(
            plans,
            vec![
                TeamPlan {
                    lead: "b".into(),
                    cells: vec![term("b"), term("c"), term("d")],
                    level: 2
                },
                TeamPlan {
                    lead: "a".into(),
                    cells: vec![term("a"), TeamCell::Team("b".into())],
                    level: 1
                },
            ]
        );
        assert!(plans.iter().all(|p| p.level <= 2));
    }

    #[test]
    fn a_spawn_loop_plans_each_agent_once() {
        let v = view(&[("a", "b"), ("b", "a")], &["a", "b"]);
        let plans = plan(&v, 3);
        assert_eq!(plans.len(), 1, "{plans:?}");
        assert_eq!(plans[0].cells.len(), 2);
    }
}
