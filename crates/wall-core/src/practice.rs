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

// ── What both layouts do with it ────────────────────────────────────────────
//
// The old Practice tab (`wall-ui`'s `panels/docked/fleet/practice.rs`) and the shell's
// Practice view (`views/practice.rs`) share these: what an edit in progress is and where it
// stands, the verbs that save, propose and answer, and the lists' filters and order.

/// An edit in progress: the text being written against the file as it stood at `base_blob`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PracticeDraft {
    pub path: String,
    pub base_blob: String,
    pub text: String,
    pub why: String,
    /// The proposal this edit accepts (0: none).
    pub proposal: i64,
}

/// Where a draft stands against the file the bus now serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftState {
    /// The file is still at the draft's base.
    Current,
    /// The store now holds exactly the draft's text: it was saved.
    Saved,
    /// The file changed under the draft (someone else's commit).
    Moved,
    /// The file is gone from the store.
    Gone,
}

/// Where `draft` stands against what `practice` serves.
pub fn draft_state(practice: &FleetPractice, draft: &PracticeDraft) -> DraftState {
    match practice.item(&draft.path) {
        None => DraftState::Gone,
        Some(item) if item.blob == draft.base_blob => DraftState::Current,
        Some(item) if item.content == draft.text => DraftState::Saved,
        Some(_) => DraftState::Moved,
    }
}

/// Whether a draft holds changes (text its file doesn't have), so it must not be replaced.
pub fn draft_has_changes(practice: &FleetPractice, draft: &PracticeDraft) -> bool {
    practice
        .item(&draft.path)
        .is_none_or(|item| item.content != draft.text)
}

/// Lines in `new` that `old` lacks, and the reverse (counted as multisets: a size, not a diff).
pub fn line_changes(old: &str, new: &str) -> (usize, usize) {
    let mut counts: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
    for l in old.lines() {
        *counts.entry(l).or_default() -= 1;
    }
    for l in new.lines() {
        *counts.entry(l).or_default() += 1;
    }
    let added = counts
        .values()
        .filter(|&&c| c > 0)
        .map(|&c| c as usize)
        .sum();
    let removed = counts
        .values()
        .filter(|&&c| c < 0)
        .map(|&c| (-c) as usize)
        .sum();
    (added, removed)
}

/// The `wall.practice.edit` argv that saves `draft` (its content after `--`, every byte kept).
pub fn edit_argv(draft: &PracticeDraft) -> Vec<String> {
    let mut argv = vec![
        "wall.practice.edit".to_owned(),
        draft.path.clone(),
        "--base".to_owned(),
        draft.base_blob.clone(),
        "--why".to_owned(),
        draft.why.trim().to_owned(),
    ];
    if draft.proposal > 0 {
        argv.push("--proposal".to_owned());
        argv.push(draft.proposal.to_string());
    }
    argv.push("--".to_owned());
    argv.push(draft.text.clone());
    argv
}

/// The `wall.practice.answer` argv that answers proposal `id` (`accept`, `decline`,
/// `comment` or `withdraw`) with `note`.
pub fn answer_argv(id: i64, action: &str, note: &str) -> Vec<String> {
    vec![
        "wall.practice.answer".to_owned(),
        id.to_string(),
        action.to_owned(),
        "--".to_owned(),
        note.trim().to_owned(),
    ]
}

/// The `wall.practice.propose` argv that proposes `what` for `path` (against `base_blob`
/// when it is known).
pub fn propose_argv(path: &str, base_blob: &str, what: &str, why: &str) -> Vec<String> {
    let mut argv = vec![
        "wall.practice.propose".to_owned(),
        path.to_owned(),
        "--why".to_owned(),
        why.trim().to_owned(),
    ];
    if !base_blob.is_empty() {
        argv.push("--base".to_owned());
        argv.push(base_blob.to_owned());
    }
    argv.push("--".to_owned());
    argv.push(what.trim().to_owned());
    argv
}

/// Why editing is off on a wall that may not edit.
pub const EDIT_TAKES_STORE_HOST: &str = "editing takes a person on the store host";

/// What a save or an accept on a boundary file adds to its confirm.
pub const BOUNDARY_NOTE: &str = "This file holds a security or approval boundary: a change \
     that loosens it against the baseline needs a person's yes.";

/// Why "Edit to accept" is off for `proposal`, if it is: `draft` is the edit in progress.
pub fn edit_to_accept_blocked(
    practice: &FleetPractice,
    draft: Option<&PracticeDraft>,
    proposal: &PracticeProposal,
) -> Option<String> {
    if !practice.editable {
        return Some(EDIT_TAKES_STORE_HOST.to_owned());
    }
    if practice.item(&proposal.path).is_none() {
        return Some(format!("{} is not in the store", proposal.path));
    }
    match draft {
        Some(d)
            if draft_has_changes(practice, d)
                && (d.path != proposal.path || d.proposal != proposal.id) =>
        {
            Some(format!("finish or discard your edit of {} first", d.path))
        }
        _ => None,
    }
}

/// Whether any of `fields` contains `needle` (already lowercased; empty matches all).
pub fn matches(needle: &str, fields: &[&str]) -> bool {
    needle.is_empty() || fields.iter().any(|f| f.to_lowercase().contains(needle))
}

/// The kinds of store file, in the order the lists group them.
pub const KIND_ORDER: [&str; 6] = ["rule", "overlay", "skill", "role", "hook", "doc"];

/// Where `kind` sorts among [`KIND_ORDER`] (an unknown kind last).
pub fn kind_rank(kind: &str) -> usize {
    KIND_ORDER
        .iter()
        .position(|k| *k == kind)
        .unwrap_or(KIND_ORDER.len())
}

/// A kind's heading in the lists.
pub fn kind_heading(kind: &str) -> &'static str {
    match kind {
        "rule" => "Rules",
        "overlay" => "Repo and place overlays",
        "skill" => "Skills",
        "role" => "Roles",
        "hook" => "Hooks",
        _ => "Store docs",
    }
}

/// The files `filter` matches (path, title or summary), by kind, each kind in the store's
/// INDEX order.
pub fn filter_files<'a>(practice: &'a FleetPractice, filter: &str) -> Vec<&'a PracticeItem> {
    let needle = filter.trim().to_lowercase();
    let mut items: Vec<&PracticeItem> = practice
        .items
        .iter()
        .filter(|i| matches(&needle, &[&i.path, &i.title, &i.summary]))
        .collect();
    items.sort_by_key(|i| kind_rank(&i.kind));
    items
}

/// The proposals `filter` matches (path, what, why or who), the open first, then the rest in
/// the bus's order: their indices in `practice.proposals`.
pub fn filter_proposals(practice: &FleetPractice, filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    let mut order: Vec<usize> = (0..practice.proposals.len())
        .filter(|&i| {
            let pr = &practice.proposals[i];
            matches(&needle, &[&pr.path, &pr.what, &pr.why, &pr.proposed_by])
        })
        .collect();
    order.sort_by_key(|&i| !practice.proposals[i].is_open());
    order
}

/// The changelog entries `filter` matches (heading or body), newest first: their indices in
/// `practice.changelog` (which keeps them newest last).
pub fn filter_changelog(practice: &FleetPractice, filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    (0..practice.changelog.len())
        .rev()
        .filter(|&i| {
            let e = &practice.changelog[i];
            matches(&needle, &[&e.heading, &e.body])
        })
        .collect()
}

/// A size in bytes as a person reads it (`812 B`, `2.1 KB`).
pub fn kb(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// A commit's short id.
pub fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// A file's size and what it adds to an always-on set (`2.1 KB always-on`).
pub fn size_text(item: &PracticeItem) -> String {
    if item.rendered_bytes == 0 {
        kb(item.bytes)
    } else if item.rendered_bytes == item.bytes {
        format!("{} always-on", kb(item.bytes))
    } else {
        format!("{} · {} always-on", kb(item.bytes), kb(item.rendered_bytes))
    }
}
