//! Shared fleet spawn preferences, bus-view host/agent projections, and re-exports of
//! `agent-manager-core::spawn` validation and auto-pick resolution.
//!
//! Zero bus I/O and zero UI layout here: shared by desktop Stage, `tinytab-stage`, and any other
//! `fleet-client` consumer.

use std::collections::{BTreeMap, HashSet};

pub use agent_manager_core::spawn::{
    build_spawn_request, resolve_auto_pick, suggest_agent_name, validate_spawn, SpawnRequestDraft,
};
use agent_manager_core::{agents, View};
use serde::{Deserialize, Serialize};

/// Maximum remembered custom/recent models kept per harness.
pub const MAX_RECENT_SPAWN_MODELS_PER_HARNESS: usize = 8;

/// Maximum distinct harnesses tracked in a saved `recent_models` map.
pub const MAX_RECENT_SPAWN_HARNESSES: usize = 12;

/// Persisted last-used explicit agent harness/model/effort choice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSpawnChoice {
    pub harness: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Record `(harness, model)` at the head of `recent` in MRU order, enforcing
/// [`MAX_RECENT_SPAWN_MODELS_PER_HARNESS`] and [`MAX_RECENT_SPAWN_HARNESSES`].
pub fn record_recent_spawn_model(
    recent: &mut BTreeMap<String, Vec<String>>,
    harness: &str,
    model: &str,
) {
    let harness = harness.trim();
    let model = model.trim();
    if harness.is_empty()
        || model.is_empty()
        || harness.eq_ignore_ascii_case("auto")
        || harness.eq_ignore_ascii_case("custom")
    {
        return;
    }
    if !recent.contains_key(harness) && recent.len() >= MAX_RECENT_SPAWN_HARNESSES {
        let evict_key = recent
            .keys()
            .find(|k| !matches!(k.as_str(), "claude" | "agy"))
            .or_else(|| recent.keys().next_back())
            .cloned();
        if let Some(key) = evict_key {
            recent.remove(&key);
        }
    }
    let list = recent.entry(harness.to_owned()).or_default();
    list.retain(|m| !m.eq_ignore_ascii_case(model));
    list.insert(0, model.to_owned());
    list.truncate(MAX_RECENT_SPAWN_MODELS_PER_HARNESS);
}

/// Normalize loaded `recent_models` (trimming blanks, deduplicating case-insensitively, and
/// applying [`MAX_RECENT_SPAWN_MODELS_PER_HARNESS`] / [`MAX_RECENT_SPAWN_HARNESSES`]).
#[must_use]
pub fn sanitize_recent_spawn_models(
    raw: BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw_harness, raw_models) in raw {
        let harness = raw_harness.trim();
        if harness.is_empty() {
            continue;
        }
        if !out.contains_key(harness) && out.len() >= MAX_RECENT_SPAWN_HARNESSES {
            continue;
        }
        let mut dedup = Vec::new();
        for m in raw_models {
            let trimmed = m.trim();
            if !trimmed.is_empty()
                && !dedup
                    .iter()
                    .any(|x: &String| x.eq_ignore_ascii_case(trimmed))
            {
                dedup.push(trimmed.to_owned());
                if dedup.len() >= MAX_RECENT_SPAWN_MODELS_PER_HARNESS {
                    break;
                }
            }
        }
        if !dedup.is_empty() {
            out.insert(harness.to_owned(), dedup);
        }
    }
    out
}

fn host_matches(host: &str, filter_host: Option<&str>) -> bool {
    filter_host.is_none_or(|want| want.eq_ignore_ascii_case(host))
}

/// Count live recorded agents currently in `"ended"` state (optionally restricted to `filter_host`).
#[must_use]
pub fn count_ended_agents(view: &View, filter_host: Option<&str>) -> usize {
    view.hosts
        .iter()
        .filter(|h| host_matches(&h.host, filter_host))
        .flat_map(agents::live_agents)
        .filter(|a| a.status == "ended")
        .count()
}

/// All reachable recorded-but-ended `(host, name)` pairs in `view` (optionally filtered to one host).
#[must_use]
pub fn ended_agents_in_scope(view: &View, filter_host: Option<&str>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for h in &view.hosts {
        if !h.reachable || !host_matches(&h.host, filter_host) {
            continue;
        }
        for a in agents::live_agents(h) {
            if a.status == "ended" {
                out.push((h.host.clone(), a.name.clone()));
            }
        }
    }
    out
}

/// Distinct non-empty host names in canonical bus `view.hosts` order (case-insensitive dedup).
#[must_use]
pub fn host_names_in_view(view: &View) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut hosts = Vec::new();
    for h in &view.hosts {
        let name = h.host.trim();
        if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
            hosts.push(name.to_owned());
        }
    }
    hosts
}

#[cfg(test)]
mod tests {
    use agent_manager_core::{AgentRow, HostView};

    use super::*;

    #[test]
    fn recent_models_mru_dedup_and_caps() {
        let mut recent = BTreeMap::new();
        for idx in 0..10 {
            record_recent_spawn_model(&mut recent, "agy", &format!("m-{idx}"));
        }
        record_recent_spawn_model(&mut recent, "agy", "M-5");
        record_recent_spawn_model(&mut recent, "auto", "ignored");
        record_recent_spawn_model(&mut recent, "custom", "ignored");
        assert!(!recent.contains_key("auto"));
        assert!(!recent.contains_key("custom"));
        let list = &recent["agy"];
        assert_eq!(list.len(), MAX_RECENT_SPAWN_MODELS_PER_HARNESS);
        assert_eq!(list[0], "M-5");
        assert_eq!(list[1], "m-9");

        let mut raw = BTreeMap::new();
        raw.insert(
            " claude ".into(),
            vec![" ".into(), "opus".into(), "OPUS".into(), "sonnet".into()],
        );
        let clean = sanitize_recent_spawn_models(raw);
        assert_eq!(clean["claude"], vec!["opus", "sonnet"]);
    }

    #[test]
    fn ended_agent_counts_and_bus_host_order() {
        let view = View {
            host: "hub".into(),
            hosts: vec![
                HostView {
                    host: "hub".into(),
                    reachable: true,
                    agents: vec![
                        AgentRow {
                            name: "a1".into(),
                            status: "ended".into(),
                            live: true,
                            ..Default::default()
                        },
                        AgentRow {
                            name: "a2".into(),
                            status: "idle".into(),
                            live: true,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                HostView {
                    host: "peer".into(),
                    reachable: false,
                    agents: vec![AgentRow {
                        name: "p1".into(),
                        status: "ended".into(),
                        live: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(count_ended_agents(&view, None), 2);
        assert_eq!(count_ended_agents(&view, Some("hub")), 1);
        assert_eq!(
            ended_agents_in_scope(&view, None),
            vec![("hub".into(), "a1".into())]
        );
        assert_eq!(host_names_in_view(&view), vec!["hub", "peer"]);
    }
}
