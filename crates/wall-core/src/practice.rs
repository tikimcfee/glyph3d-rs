//! Plain-data practice store view for the docked Fleet panel's Practice tab.
//!
//! Projected by `crates/wall-agents/src/projection.rs` from the bus's `practice` slice
//! (`HostView.practice`, served by the store host) plus the agents' and hosts' practice
//! versions the bus already serves. Every flag here (boundary, open measure, stale, drift,
//! rubbing counts) is the bus's: the wall shows them and computes none of them.

use serde::{Deserialize, Serialize};

/// The practice store as the Practice tab shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FleetPractice {
    /// The host that serves the store (and takes edits).
    pub store_host: String,
    pub store_id: String,
    /// Store git HEAD.
    pub head: String,
    pub proposals_seq: u64,
    /// Newest published snapshot revision and the store commit it was published from.
    pub published_ver: u64,
    pub published_rev: String,
    /// Store commits since the last publish, newest first.
    pub unpublished: Vec<PracticeCommit>,
    /// Whether this wall may edit and accept (a person on the store host).
    pub editable: bool,
    pub budget_bytes: u64,
    pub rendered: Vec<PracticeRenderedSet>,
    pub items: Vec<PracticeItem>,
    pub changelog: Vec<PracticeChangelogEntry>,
    pub baseline: PracticeBaseline,
    pub proposals: Vec<PracticeProposal>,
    pub rubbing: Vec<PracticeRubbing>,
    /// Hosts' practice versions (from the fleet view, not the practice slice).
    pub hosts: Vec<PracticeHostStatus>,
    /// Agents' practice versions (from the fleet view, not the practice slice).
    pub agents: Vec<PracticeAgentStatus>,
    /// The latest read of the store failed (this is the last view that arrived), and why.
    pub read_error: String,
}

impl FleetPractice {
    /// The item at `path`, if the store has it.
    pub fn item(&self, path: &str) -> Option<&PracticeItem> {
        self.items.iter().find(|i| i.path == path)
    }

    /// Open friction cites for `path` (0 when none).
    pub fn rubbing_count(&self, path: &str) -> u64 {
        self.rubbing
            .iter()
            .find(|r| r.path == path)
            .map_or(0, |r| r.open)
    }

    /// Proposals still open, in the bus's order.
    pub fn open_proposals(&self) -> impl Iterator<Item = &PracticeProposal> {
        self.proposals.iter().filter(|p| p.is_open())
    }
}

/// One store commit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeCommit {
    pub sha: String,
    pub by: String,
    pub at: String,
    pub subject: String,
}

/// An always-on rendered rule set's size (`global`, `host:X`, `repo:Y`) for one harness.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeRenderedSet {
    pub set: String,
    pub harness: String,
    pub bytes: u64,
}

/// One store file, in the store's INDEX order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeItem {
    /// Store-relative path, e.g. `rules/10-how-to-work.md`.
    pub path: String,
    /// `rule`, `overlay`, `skill`, `role`, `hook` or `doc`.
    pub kind: String,
    pub title: String,
    pub scopes: Vec<String>,
    pub harnesses: Vec<String>,
    pub priority: i64,
    pub summary: String,
    pub bytes: u64,
    /// What it adds to an always-on set; 0 when it isn't always-on.
    pub rendered_bytes: u64,
    pub content: String,
    /// Git blob of `content` at `head`: the base an edit names.
    pub blob: String,
    /// An edit here is a "loosens a boundary" candidate (rules/30, hooks).
    pub boundary: bool,
    pub changed_since_baseline: bool,
    pub editable: bool,
}

/// One CHANGELOG entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeChangelogEntry {
    pub heading: String,
    pub version: String,
    pub date: String,
    pub what: String,
    pub why: String,
    pub hypothesis: String,
    pub measure: String,
    pub result: String,
    /// It names a measure and has no result yet.
    pub measure_open: bool,
    /// The entry's markdown verbatim.
    pub body: String,
}

/// The boundary baseline tag and which boundary files differ from it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeBaseline {
    pub tag: String,
    pub rev: String,
    pub changed_boundary_paths: Vec<String>,
}

/// A proposed change to one store file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeProposal {
    pub id: i64,
    /// `open`, `accepted`, `declined` or `withdrawn`.
    pub status: String,
    pub path: String,
    pub what: String,
    pub why: String,
    /// Unified diff against `base_blob`; empty for a prose-only proposal.
    pub patch: String,
    pub base_blob: String,
    pub proposed_by: String,
    pub created_at: String,
    pub loosens_boundary_candidate: bool,
    pub notes: Vec<PracticeProposalNote>,
    /// The accepting commit, once accepted.
    pub commit: String,
}

impl PracticeProposal {
    pub fn is_open(&self) -> bool {
        self.status == "open"
    }
}

/// A comment on, or the answer to, a proposal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeProposalNote {
    pub by: String,
    pub at: String,
    /// `comment`, `accept`, `decline` or `withdraw`.
    pub kind: String,
    pub text: String,
}

/// Open friction citing one store file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeRubbing {
    pub path: String,
    pub open: u64,
    pub items: Vec<PracticeFrictionCite>,
}

/// One friction item citing a store file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeFrictionCite {
    pub id: i64,
    pub host: String,
    pub summary: String,
    pub status: String,
    pub votes: i64,
}

/// One host's practice versions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeHostStatus {
    pub host: String,
    pub reachable: bool,
    pub active_ver: u64,
    pub applied_ver: u64,
    /// The bus's `practice_drift`.
    pub drift: bool,
}

/// One agent's practice version.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeAgentStatus {
    pub host: String,
    pub name: String,
    pub ver: u64,
    /// The bus's `practice_stale`.
    pub stale: bool,
}
