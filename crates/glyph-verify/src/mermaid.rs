//! Mermaid `stateDiagram-v2` export for explored [`Space`] graphs.
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/mermaid.blood`, MIT License — see `NOTICE`).

use std::collections::BTreeSet;

use crate::model::Named;
use crate::space::{Arrival, Space};

fn sanitize_label(s: &str) -> String {
    s.replace(['\n', '\r'], " ").replace(':', " -")
}

/// Render an explored [`Space`] as a Mermaid `stateDiagram-v2` graph.
///
/// Marks folded spaces explicitly with `%% representative-only (symmetry folded)`.
#[must_use]
pub fn render_statechart<M, S, A, C>(
    model: &M,
    space: &Space<S, A, C>,
    mut state_label: impl FnMut(&S) -> String,
) -> String
where
    M: Named<A>,
{
    let mut out = String::from("stateDiagram-v2\n");
    if space.is_folded() {
        out.push_str("    %% representative-only (symmetry folded)\n");
    }
    for (i, state) in space.states.iter().enumerate() {
        let lbl = sanitize_label(&state_label(state));
        out.push_str(&format!("    s{i} : {lbl}\n"));
    }
    for (i, arrival) in space.arrivals.iter().enumerate().take(space.states.len()) {
        if matches!(arrival, Arrival::Root) {
            out.push_str(&format!("    [*] --> s{i}\n"));
        }
    }
    let mut seen_edges: BTreeSet<(u32, u32, String)> = BTreeSet::new();
    for edge in &space.edges {
        let act = sanitize_label(&model.action_name(&edge.act));
        if seen_edges.insert((edge.from.0, edge.to.0, act.clone())) {
            out.push_str(&format!(
                "    s{} --> s{} : {act}\n",
                edge.from.0, edge.to.0
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{spec, Model};
    use crate::space::ExploreOptions;

    struct Toggle;
    impl Model<bool, &'static str> for Toggle {
        fn init(&self, out: &mut Vec<bool>) {
            out.push(false);
        }
        fn actions(&self, _: &bool, out: &mut Vec<&'static str>) {
            out.push("flip");
        }
        fn step(&self, &s: &bool, _: &&'static str) -> Option<bool> {
            Some(!s)
        }
    }
    impl Named<&'static str> for Toggle {
        fn action_name(&self, a: &&'static str) -> String {
            (*a).to_owned()
        }
    }

    #[test]
    fn renders_valid_mermaid_state_diagram() {
        let sp = spec(Toggle);
        let space = sp.explore(&ExploreOptions::default());
        let chart = render_statechart(&sp.model, &space, |b| {
            if *b { "ON" } else { "OFF" }.to_owned()
        });
        assert!(chart.starts_with("stateDiagram-v2\n"));
        assert!(chart.contains("[*] --> s0"));
        assert!(chart.contains("s0 --> s1 : flip"));
        assert!(chart.contains("s1 --> s0 : flip"));
    }
}
