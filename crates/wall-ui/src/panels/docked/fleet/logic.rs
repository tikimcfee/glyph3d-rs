//! Pure logic, text sanitization, filtering/sorting, and usage grouping for the Fleet panel (no `egui`).

use super::super::super::keycaps_for_fonts;
use agent_wire::text::is_unsafe_display_char;
use wall_core::fleet::{
    FleetDecision, FleetFrictionHost, FleetHistoryRow, FleetPanelData, FleetSessionRow, FleetTab,
    FleetTask, FleetUsageLine, FleetWork,
};

/// The height of a one-line Fleet list row; a row whose text wraps is taller.
pub(super) const LIST_ROW_H: f32 = 28.0;

/// Upper bound on detail text bodies so an enormous note or task body never stalls layout.
pub(super) const MAX_DETAIL_CHARS: usize = 8192;

/// The narrowest a Usage card gets before the grid drops a column.
pub(super) const USAGE_CARD_MIN_W: f32 = 240.0;

pub(super) const ALL_TABS: &[FleetTab] = &[
    FleetTab::Tasks,
    FleetTab::Decisions,
    FleetTab::Sessions,
    FleetTab::Friction,
    FleetTab::Practice,
    FleetTab::History,
    FleetTab::Data,
    FleetTab::Usage,
];

/// Inline note shown when confirming a terminal-staged decision answer (`TASKS.md §5`).
pub const DECIDE_ANSWER_PERSON_NOTE: &str =
    "Decision answers require direct person proof in a clean terminal. Confirming stages the exact `agent decide answer` command in a display terminal for you to inspect and press Enter.";

/// Item identity that a [`PendingConfirm`] belongs to; when that item leaves the open set or
/// selection/tab changes, the confirmation is dropped automatically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmItemKey {
    Task(String),
    Decision(String),
    Session(String),
    Friction {
        host: String,
        id: i64,
    },
    /// `edit:<path>` (the open draft) or `proposal:<id>`.
    Practice(String),
    Prune(u32),
}

/// Pending inline confirmation for destructive or terminal-staged fleet actions.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingConfirm {
    pub tab: FleetTab,
    pub item_key: ConfirmItemKey,
    pub title: String,
    pub body: String,
    pub yes_label: String,
    pub verb: String,
    pub danger: bool,
    /// Optional wall-clock expiry (`now_ms`) after which a preview-based confirmation (such as
    /// `wall.fleet.prune`) expires and triggers a fresh dry run instead of running stale copy.
    pub expires_at_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrictionDisplayItem {
    HostHeader(usize),
    HostError(usize),
    Entry(usize, usize),
}

fn clean_with_mode(raw: &str, flatten_breaks: bool) -> String {
    let sanitized = keycaps_for_fonts(raw);
    let mut out = String::with_capacity(sanitized.len().min(MAX_DETAIL_CHARS));
    let mut count = 0usize;
    let mut truncated = false;
    for c in sanitized.chars() {
        if is_unsafe_display_char(c) {
            continue;
        }
        if count >= MAX_DETAIL_CHARS {
            truncated = true;
            break;
        }
        out.push(if flatten_breaks && matches!(c, '\n' | '\t') {
            ' '
        } else {
            c
        });
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Sanitize untrusted multiline text for display: strips control/bidi characters and caps
/// total length. Keycaps (`⇧⌥⌃⌘`) stay when the wall's fonts loaded (they draw them; the
/// `panels::text` tests), and are spelled out when they did not (`keycaps_for_fonts`).
pub(super) fn clean_text(raw: &str) -> String {
    clean_with_mode(raw, false)
}

/// Sanitize an untrusted string for a wrapping row: [`clean_text`] (capped at
/// [`MAX_DETAIL_CHARS`]) with line breaks and tabs as spaces, so a row reads as one paragraph.
pub(super) fn clean_line(raw: &str) -> String {
    clean_with_mode(raw, true)
}

/// The open folds of the record whose fold keys start with `prefix` (part of the record's
/// row key: an opened fold changes its card's height).
pub(super) fn folds_of<'a>(
    open: &'a std::collections::BTreeSet<String>,
    prefix: &str,
) -> Vec<&'a String> {
    open.range(prefix.to_string()..)
        .take_while(|k| k.starts_with(prefix))
        .collect()
}

/// Quote a single argument for fleet verb lines (`wall_core::router::tokenize_whitespace_line`) and
/// human-readable CLI previews (`decisions.rs`); keeps its own contract (distinct from
/// `wall_core::router::quote_verb_token`) because it lossily flattens `\n`/`\r` to spaces and
/// quotes single quotes for single-line preview display.
pub(super) fn quote_verb_arg(raw: &str) -> String {
    if !raw.is_empty()
        && !raw
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

pub(super) fn tab_label(tab: FleetTab) -> &'static str {
    match tab {
        FleetTab::Tasks => "Tasks",
        FleetTab::Decisions => "Decisions",
        FleetTab::Sessions => "Sessions",
        FleetTab::Friction => "Friction",
        FleetTab::Practice => "Practice",
        FleetTab::History => "History",
        FleetTab::Data => "Data",
        FleetTab::Usage => "Usage",
    }
}

pub(super) fn task_state_rank(state: &str) -> u8 {
    match state {
        "blocked" => 0,
        "in_progress" => 1,
        "review" => 2,
        "green" => 3,
        "open" => 4,
        _ => 5,
    }
}

pub(super) fn filter_sort_tasks(
    tasks: &[FleetTask],
    filter: &str,
    show_closed: bool,
) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut indices: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| show_closed || t.is_open())
        .filter(|(_, t)| {
            needle.is_empty()
                || t.id.to_ascii_lowercase().contains(&needle)
                || t.title.to_ascii_lowercase().contains(&needle)
                || t.owner.to_ascii_lowercase().contains(&needle)
                || t.state.to_ascii_lowercase().contains(&needle)
                || t.source.to_ascii_lowercase().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .collect();
    indices.sort_by(|&ai, &bi| {
        let a = &tasks[ai];
        let b = &tasks[bi];
        task_state_rank(&a.state)
            .cmp(&task_state_rank(&b.state))
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

pub(super) fn filter_sort_decisions(
    decisions: &[FleetDecision],
    filter: &str,
    show_answered: bool,
) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut indices: Vec<usize> = decisions
        .iter()
        .enumerate()
        .filter(|(_, d)| show_answered || d.is_open())
        .filter(|(_, d)| {
            needle.is_empty()
                || d.id.to_ascii_lowercase().contains(&needle)
                || d.question.to_ascii_lowercase().contains(&needle)
                || d.item_id.to_ascii_lowercase().contains(&needle)
                || d.kind.to_ascii_lowercase().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .collect();
    indices.sort_by(|&ai, &bi| {
        let a = &decisions[ai];
        let b = &decisions[bi];
        let a_open = u8::from(!a.is_open());
        let b_open = u8::from(!b.is_open());
        a_open
            .cmp(&b_open)
            .then_with(|| b.blocking.cmp(&a.blocking))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

pub(super) fn filter_sessions(sessions: &[FleetSessionRow], filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            needle.is_empty()
                || s.session_id.to_ascii_lowercase().contains(&needle)
                || s.host.to_ascii_lowercase().contains(&needle)
                || s.agent.to_ascii_lowercase().contains(&needle)
                || s.project.to_ascii_lowercase().contains(&needle)
                || s.title.to_ascii_lowercase().contains(&needle)
                || s.harness.to_ascii_lowercase().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .collect()
}

pub(super) fn filter_sort_friction(
    friction: &[FleetFrictionHost],
    filter: &str,
) -> Vec<FrictionDisplayItem> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut items = Vec::new();
    for (hi, host) in friction.iter().enumerate() {
        items.push(FrictionDisplayItem::HostHeader(hi));
        if !host.error.is_empty() {
            items.push(FrictionDisplayItem::HostError(hi));
        }
        let mut entries: Vec<usize> = host
            .entries
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                needle.is_empty()
                    || r.summary.to_ascii_lowercase().contains(&needle)
                    || r.kind.to_ascii_lowercase().contains(&needle)
                    || r.id.to_string().contains(&needle)
            })
            .map(|(ei, _)| ei)
            .collect();
        entries.sort_by_key(|&ei| {
            let r = &host.entries[ei];
            (u8::from(!r.is_open()), std::cmp::Reverse(r.votes), r.id)
        });
        for ei in entries {
            items.push(FrictionDisplayItem::Entry(hi, ei));
        }
    }
    items
}

pub(super) fn filter_history(history: &[FleetHistoryRow], filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    history
        .iter()
        .enumerate()
        .filter(|(_, h)| {
            needle.is_empty()
                || h.command_line.to_ascii_lowercase().contains(&needle)
                || h.host.to_ascii_lowercase().contains(&needle)
                || h.agent.to_ascii_lowercase().contains(&needle)
                || h.error.to_ascii_lowercase().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .collect()
}

pub(super) fn confirm_still_valid(
    confirm: &PendingConfirm,
    active_tab: FleetTab,
    selected: Option<&str>,
    work: &FleetWork,
    data: &FleetPanelData,
    practice_ui: &super::practice::PracticeUiState,
    now_ms: f64,
) -> bool {
    if confirm.tab != active_tab {
        return false;
    }
    match &confirm.item_key {
        ConfirmItemKey::Task(id) => {
            if let Some(sel) = selected {
                if sel != id {
                    return false;
                }
            }
            work.tasks
                .iter()
                .find(|t| t.id == *id)
                .is_some_and(FleetTask::is_open)
        }
        ConfirmItemKey::Decision(id) => {
            if let Some(sel) = selected {
                if sel != id {
                    return false;
                }
            }
            work.decisions
                .iter()
                .find(|d| d.id == *id)
                .is_some_and(FleetDecision::is_open)
        }
        ConfirmItemKey::Session(key) => data
            .sessions
            .iter()
            .any(|s| s.local && !s.untracked && s.key() == *key),
        ConfirmItemKey::Friction { host, id } => data.friction.iter().any(|h| {
            h.local && h.host == *host && h.entries.iter().any(|e| e.id == *id && e.is_open())
        }),
        ConfirmItemKey::Practice(key) => {
            super::practice::practice_confirm_valid(data.practice.as_ref(), practice_ui, key)
        }
        ConfirmItemKey::Prune(_) => !confirm.expires_at_ms.is_some_and(|exp| now_ms >= exp),
    }
}

/// One host's section of the Usage tab: its header line, the lines before its
/// first heading, and one source per heading.
#[derive(Debug, PartialEq)]
pub(super) struct UsageHost<'a> {
    /// The header line's index in the tab's lines (its widget id).
    pub(super) idx: usize,
    pub(super) name: &'a str,
    pub(super) note: &'a str,
    pub(super) warn: bool,
    pub(super) reachable: bool,
    /// Made up for lines before any host header: it has no header row.
    pub(super) headless: bool,
    pub(super) loose: Vec<&'a FleetUsageLine>,
    pub(super) sources: Vec<UsageSource<'a>>,
}

/// One heading of a host's usage (a provider and plan), and its lines.
#[derive(Debug, PartialEq)]
pub(super) struct UsageSource<'a> {
    pub(super) title: &'a str,
    pub(super) summary: &'a str,
    pub(super) lines: Vec<&'a FleetUsageLine>,
}

/// The Usage tab's flat lines, grouped into hosts and their sources (a line
/// before any host header goes to a headless host).
pub(super) fn group_usage(lines: &[FleetUsageLine]) -> Vec<UsageHost<'_>> {
    let mut hosts: Vec<UsageHost<'_>> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let FleetUsageLine::Host {
            name,
            note,
            warn,
            reachable,
        } = line
        {
            hosts.push(UsageHost {
                idx,
                name,
                note,
                warn: *warn,
                reachable: *reachable,
                headless: false,
                loose: Vec::new(),
                sources: Vec::new(),
            });
            continue;
        }
        if hosts.is_empty() {
            hosts.push(UsageHost {
                idx,
                name: "",
                note: "",
                warn: false,
                reachable: true,
                headless: true,
                loose: Vec::new(),
                sources: Vec::new(),
            });
        }
        let host = hosts.last_mut().expect("a host was pushed above");
        match line {
            FleetUsageLine::Heading { title, summary } => host.sources.push(UsageSource {
                title,
                summary,
                lines: Vec::new(),
            }),
            _ => match host.sources.last_mut() {
                Some(source) => source.lines.push(line),
                None => host.loose.push(line),
            },
        }
    }
    hosts
}

/// The key a host's fold is kept under in `collapsed_hosts`: the made-up
/// headless host and a real host named "" fold apart.
pub(super) fn usage_fold_key(host: &UsageHost<'_>) -> String {
    if host.headless {
        "usage-headless".to_string()
    } else {
        format!("usage:{}", host.name)
    }
}

/// The title of the card for a host's lines before its first heading: "notes"
/// when that is all they are, else "general".
pub(super) fn loose_card_title(lines: &[&FleetUsageLine]) -> &'static str {
    if lines
        .iter()
        .all(|l| matches!(l, FleetUsageLine::Note { .. }))
    {
        "notes"
    } else {
        "general"
    }
}

#[cfg(test)]
mod tests {
    use super::{clean_line, clean_text, MAX_DETAIL_CHARS};

    #[test]
    fn clean_text_and_clean_line_strip_unsafe_display_chars() {
        let dirty = "ok\u{034F}cgj\u{E0041}tag\u{200B}zwsp\u{202E}rlo\x1b[31m•é";
        assert_eq!(clean_text(dirty), "okcgjtagzwsprlo[31m•é");
        assert_eq!(clean_line(dirty), "okcgjtagzwsprlo[31m•é");
    }

    #[test]
    fn clean_line_drops_cr_and_flattens_newline_and_tab_to_space() {
        let input = "a\r\nb\tc\rd";
        assert_eq!(clean_text(input), "a\nb\tcd");
        assert_eq!(clean_line(input), "a b cd");
    }

    #[test]
    fn clean_text_and_clean_line_truncate_at_max_detail_chars() {
        let exact = "x".repeat(MAX_DETAIL_CHARS);
        assert_eq!(clean_text(&exact), exact);
        assert_eq!(clean_line(&exact), exact);

        // Trailing unsafe chars after the limit do not trigger truncation.
        let exact_plus_unsafe = format!("{exact}\r\u{034F}\u{200B}\u{202E}\u{E0041}");
        assert_eq!(clean_text(&exact_plus_unsafe), exact);
        assert_eq!(clean_line(&exact_plus_unsafe), exact);

        // One extra safe char triggers ellipsis after MAX_DETAIL_CHARS chars.
        let over = format!("{exact}y");
        let expected_over = format!("{exact}…");
        assert_eq!(clean_text(&over), expected_over);
        assert_eq!(clean_line(&over), expected_over);

        // Single-pass clean_line drops `\r`, flattens `\n`/`\t` to `' '`, and counts toward limit.
        let prefix = "a".repeat(MAX_DETAIL_CHARS - 2);
        let line_over = format!("{prefix}\r\n\tb");
        assert_eq!(clean_line(&line_over), format!("{prefix}  …"));
    }
}
