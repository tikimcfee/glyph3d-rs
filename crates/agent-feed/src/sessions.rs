//! Pure session list helpers: canonical shape deduplication, subagent nesting, and query
//! resolution over the `sessions` slice delivered by `agent-manager-core`.
//!
//! The 10 s `agent sessions --json` background polling thread (`SessionPoller`) was retired in
//! Phase 4a: the wall now enables `agent_manage::Slice::Sessions` on the shared
//! `agent_manager_core::Model` only while an Agent View is open, refreshed strictly on bus events.

use std::fmt;

use crate::events::SessionInfo;

/// Group openable sessions (non-empty `path`) into `(top_level, subagents)` pairs, keeping
/// subagents whose parent session is absent as standalone entries (`agent_cli::nest_subagents`).
pub fn nest_subagents(sessions: &[SessionInfo]) -> Vec<(&SessionInfo, Vec<&SessionInfo>)> {
    let openable: Vec<&SessionInfo> = sessions.iter().filter(|s| !s.path.is_empty()).collect();
    let listed = |id: &str, harness: &str| {
        openable
            .iter()
            .any(|s| s.session_id == id && s.harness == harness)
    };
    let mut out: Vec<(&SessionInfo, Vec<&SessionInfo>)> = Vec::new();
    for s in &openable {
        match &s.parent_session {
            Some(p) if listed(&p.session_id, &s.harness) => {}
            _ => out.push((s, Vec::new())),
        }
    }
    for s in &openable {
        if let Some(p) = &s.parent_session {
            if let Some((_, subs)) = out
                .iter_mut()
                .find(|(top, _)| top.session_id == p.session_id && top.harness == s.harness)
            {
                subs.push(s);
            }
        }
    }
    out
}

/// Error returned when [`resolve_session_in_list`] cannot resolve a session query to a readable
/// transcript path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    EmptyQuery,
    Miss(String),
    Ambiguous {
        query: String,
        count: usize,
        sample: Vec<String>,
    },
    NoTranscript {
        query: String,
        session_id: String,
    },
    Cli(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyQuery => write!(f, "session is required"),
            Self::Miss(q) => write!(f, "no session matching {q:?}"),
            Self::Ambiguous {
                query,
                count,
                sample,
            } => write!(
                f,
                "session prefix {query:?} matches {count} sessions ({})",
                sample.join(", ")
            ),
            Self::NoTranscript { query, session_id } => {
                write!(f, "session {query:?} ({session_id}) has no transcript yet")
            }
            Self::Cli(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ResolveError {}

/// Canonical shape signature for `list` (`sessionShape` in `cli/agentevents.go:580-594`):
/// captures every picker/pairing-relevant field while ignoring `size`, `mtime`, `status_at`, and
/// slice ordering (an active session writes to its transcript on every event, which shifts `size`
/// and `mtime` and moves it to the top of the session list).
pub fn session_shape(list: &[SessionInfo]) -> String {
    let mut rows: Vec<String> = list
        .iter()
        .map(|s| {
            let wg = s
                .workgroup
                .as_ref()
                .map(|w| format!("{}:{}:{}:{}", w.name, w.parent, w.store, w.host))
                .unwrap_or_default();
            let ps = s
                .parent_session
                .as_ref()
                .map(|p| format!("{}:{}", p.session_id, p.tool_id))
                .unwrap_or_default();
            format!(
                "{}\x00{}\x00{}\x00{}\x00{}\x00{}\x00{}\x00{}\x00{}\x00{}\x00{}\x00{}",
                s.session_id,
                s.path,
                s.harness,
                s.cwd,
                s.project,
                s.title,
                s.agent_name,
                s.status,
                s.end_reason,
                wg,
                ps,
                s.continued_in,
            )
        })
        .collect();
    rows.sort();
    rows.join("\n")
}

/// Resolve `query` (exact `session_id`, transcript `path`, workgroup `name`, or unique
/// `session_id` prefix) inside `list` to a [`SessionInfo`] with a non-empty transcript `path`.
pub fn resolve_session_in_list(
    list: &[SessionInfo],
    query: &str,
) -> Result<SessionInfo, ResolveError> {
    let q = query.trim();
    if q.is_empty() {
        return Err(ResolveError::EmptyQuery);
    }
    let hit = lookup_in_list(list, q)?;
    if hit.path.is_empty() {
        return Err(ResolveError::NoTranscript {
            query: q.to_string(),
            session_id: hit.session_id,
        });
    }
    Ok(hit)
}

fn lookup_in_list(list: &[SessionInfo], q: &str) -> Result<SessionInfo, ResolveError> {
    for s in list {
        if s.session_id == q {
            return Ok(s.clone());
        }
    }
    for s in list {
        if !s.path.is_empty() && s.path == q {
            return Ok(s.clone());
        }
    }
    // Workgroup agent name: `list` is newest-first, and subagents inherit their parent's
    // workgroup metadata (`parent_session` distinguishes them).
    for s in list {
        if s.workgroup.as_ref().is_some_and(|w| w.name == q) && s.parent_session.is_none() {
            return Ok(s.clone());
        }
    }
    let matches: Vec<&SessionInfo> = list
        .iter()
        .filter(|s| s.session_id.starts_with(q))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        n if n > 1 => Err(ResolveError::Ambiguous {
            query: q.to_string(),
            count: n,
            sample: matches
                .iter()
                .take(3)
                .map(|s| s.session_id.clone())
                .collect(),
        }),
        _ => Err(ResolveError::Miss(q.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_session_in_list_matches_id_path_workgroup_and_unique_prefix() {
        let list: Vec<SessionInfo> = serde_json::from_value(serde_json::json!([
            {
                "session_id": "aaaa1111-0000",
                "harness": "claude",
                "path": "/tmp/sub.jsonl",
                "workgroup": {"name": "lead"},
                "parent_session": {"session_id": "aaaa2222-0000", "tool_id": "t1"}
            },
            {
                "session_id": "aaaa2222-0000",
                "harness": "claude",
                "path": "/tmp/lead.jsonl",
                "workgroup": {"name": "lead"}
            },
            {
                "session_id": "bbbb3333-0000",
                "harness": "agy",
                "path": "/tmp/two.jsonl",
                "workgroup": {"name": "worker"}
            },
            {
                "session_id": "notranscript",
                "harness": "claude",
                "path": "",
                "workgroup": {"name": "fresh"}
            }
        ]))
        .unwrap();

        assert_eq!(
            resolve_session_in_list(&list, "aaaa2222-0000")
                .unwrap()
                .path,
            "/tmp/lead.jsonl"
        );
        assert_eq!(
            resolve_session_in_list(&list, "/tmp/two.jsonl")
                .unwrap()
                .session_id,
            "bbbb3333-0000"
        );
        assert_eq!(
            resolve_session_in_list(&list, "lead").unwrap().session_id,
            "aaaa2222-0000"
        );
        assert_eq!(
            resolve_session_in_list(&list, "bbbb").unwrap().session_id,
            "bbbb3333-0000"
        );
        assert!(matches!(
            resolve_session_in_list(&list, "aaaa").unwrap_err(),
            ResolveError::Ambiguous { count: 2, .. }
        ));
        assert!(matches!(
            resolve_session_in_list(&list, "fresh").unwrap_err(),
            ResolveError::NoTranscript { .. }
        ));
        assert!(matches!(
            resolve_session_in_list(&list, "nobody").unwrap_err(),
            ResolveError::Miss(_)
        ));
    }

    #[test]
    fn session_shape_ignores_size_mtime_status_at_and_reordering() {
        let a: Vec<SessionInfo> = serde_json::from_value(serde_json::json!([
            {"session_id":"s1","harness":"claude","path":"/p/1","size":100,"mtime":"2026-10-12T10:00:00Z","status":"processing","status_at":"2026-10-12T10:00:00Z"},
            {"session_id":"s2","harness":"agy","path":"/p/2","size":200,"mtime":"2026-10-12T09:00:00Z","status":"idle"}
        ]))
        .unwrap();
        let b: Vec<SessionInfo> = serde_json::from_value(serde_json::json!([
            {"session_id":"s2","harness":"agy","path":"/p/2","size":250,"mtime":"2026-10-12T10:02:00Z","status":"idle"},
            {"session_id":"s1","harness":"claude","path":"/p/1","size":9999,"mtime":"2026-10-12T10:03:00Z","status":"processing","status_at":"2026-10-12T10:03:00Z"}
        ]))
        .unwrap();
        let c: Vec<SessionInfo> = serde_json::from_value(serde_json::json!([
            {"session_id":"s2","harness":"agy","path":"/p/2","size":250,"status":"idle"},
            {"session_id":"s1","harness":"claude","path":"/p/1","size":9999,"status":"waiting"}
        ]))
        .unwrap();

        assert_eq!(session_shape(&a), session_shape(&b));
        assert_ne!(session_shape(&a), session_shape(&c));
    }

    #[test]
    fn nest_subagents_groups_children_under_listed_parent() {
        let list: Vec<SessionInfo> = serde_json::from_value(serde_json::json!([
            {"session_id":"parent","harness":"claude","path":"/p/parent"},
            {"session_id":"child1","harness":"claude","path":"/p/c1","parent_session":{"session_id":"parent"}},
            {"session_id":"orphan","harness":"claude","path":"/p/orphan","parent_session":{"session_id":"gone"}},
            {"session_id":"empty","harness":"claude","path":""}
        ]))
        .unwrap();
        let nested = nest_subagents(&list);
        assert_eq!(nested.len(), 2);
        assert_eq!(nested[0].0.session_id, "parent");
        assert_eq!(nested[0].1.len(), 1);
        assert_eq!(nested[0].1[0].session_id, "child1");
        assert_eq!(nested[1].0.session_id, "orphan");
    }
}
