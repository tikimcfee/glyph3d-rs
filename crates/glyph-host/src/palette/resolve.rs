//! Query resolution, scopes (`@`, `#`, `/`, `>` prefixes and the scope row), grouped browsing,
//! freeform command synthesis (`>`, `run `, `repo `, `/<path>`), fuzzy-ranked search results,
//! and [`PaletteModel`] projection for [`CommandPalette`].

use glyph_ui::{PaletteEntry, PaletteModel, PaletteScopeChip};

use crate::input::HostKeyCommand;
use crate::launcher::parse_command_line;

use super::catalog::{
    command_glyph, expand_tilde_path, PaletteCategory, PaletteCommand, PaletteScope,
    PALETTE_MAX_RECENT,
};
use super::controller::{CommandPalette, RenamePrompt};

/// What the empty query row says: the prefixes it knows.
pub const PALETTE_PLACEHOLDER: &str = "Search commands, @agents, #workspaces, /repos, > run";

/// Conservative allowlist of common public web TLDs for bare-domain omnibar detection
/// (deliberately excludes source/config extensions like `.rs`, `.toml`, `.json`, `.md`, `.sh`).
const BARE_WEB_TLDS: &[&str] = &[
    "ai", "app", "au", "ca", "ch", "cloud", "co", "com", "de", "dev", "edu", "eu", "fr", "gg",
    "gov", "info", "io", "jp", "me", "net", "news", "nl", "org", "page", "se", "site", "social",
    "tech", "tv", "uk", "us", "wiki", "xyz",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedPaletteUrl {
    pub(super) url: String,
    pub(super) explicit: bool,
}

fn has_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_valid_hostname_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn split_authority_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        if ip.is_empty() {
            return None;
        }
        if after.is_empty() {
            return Some((authority, None));
        }
        let port = after.strip_prefix(':')?;
        return has_valid_port(port).then_some((&authority[..=ip.len() + 1], Some(port)));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') || !has_valid_port(port) {
            return None;
        }
        return Some((host, Some(port)));
    }
    Some((authority, None))
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
}

fn normalize_http_scheme(raw: &str) -> Option<String> {
    if raw.len() > 8 && raw[..8].eq_ignore_ascii_case("https://") {
        return Some(format!("https://{}", &raw[8..]));
    }
    if raw.len() > 7 && raw[..7].eq_ignore_ascii_case("http://") {
        return Some(format!("http://{}", &raw[7..]));
    }
    None
}

fn validate_http_url(url: &str) -> Option<String> {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let normalized = normalize_http_scheme(url)?;
    let after = normalized
        .strip_prefix("https://")
        .or_else(|| normalized.strip_prefix("http://"))?;
    let authority = after.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let (host, _) = split_authority_host_port(host_port)?;
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    Some(normalized)
}

/// Parse an explicit `web <target>` query into a normalized `http(s)://` URL.
pub(super) fn parse_explicit_web_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if trimmed.contains("://") {
        return validate_http_url(trimmed);
    }
    // Reject non-http schemes like `javascript:alert(1)`, `data:...`, `file:...` while still
    // allowing `host:port` (e.g. `localhost:3000`, `127.0.0.1:8200/docs`).
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains(':') && split_authority_host_port(authority).is_none() {
        return None;
    }
    let (host, _) = split_authority_host_port(authority)?;
    if is_loopback_host(host) {
        return validate_http_url(&format!("http://{trimmed}"));
    }
    if host.len() > 253 || !host.contains('.') {
        return None;
    }
    if !host.split('.').all(is_valid_hostname_label) {
        return None;
    }
    validate_http_url(&format!("https://{trimmed}"))
}

/// Detect a direct URL or web domain typed bare in the omnibar (e.g. `github.com`,
/// `https://glyph3d.dev`, `localhost:3000`, `docs.rs/serde`), refusing code/config filenames.
pub(super) fn parse_bare_palette_url(raw: &str) -> Option<ParsedPaletteUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if trimmed.contains("://") {
        return validate_http_url(trimmed).map(|url| ParsedPaletteUrl {
            url,
            explicit: true,
        });
    }
    if trimmed.starts_with(['.', '/', '~', '-', '@', '#', '>']) {
        return None;
    }
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    let has_path_or_query = trimmed.len() > authority.len();
    let (host, port) = split_authority_host_port(authority)?;
    if is_loopback_host(host) {
        // Require a port or path for bare loopback so plain "localhost" searches don't surprise.
        if port.is_some() || has_path_or_query {
            return validate_http_url(&format!("http://{trimmed}")).map(|url| ParsedPaletteUrl {
                url,
                explicit: false,
            });
        }
        return None;
    }
    if host.len() > 253 {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|l| is_valid_hostname_label(l)) {
        return None;
    }
    let tld = labels.last()?.to_ascii_lowercase();
    let allowed_tld = BARE_WEB_TLDS.binary_search(&tld.as_str()).is_ok()
        || (tld == "rs" && (host.eq_ignore_ascii_case("docs.rs") || has_path_or_query));
    if !allowed_tld {
        return None;
    }
    validate_http_url(&format!("https://{trimmed}")).map(|url| ParsedPaletteUrl {
        url,
        explicit: false,
    })
}

#[derive(Clone, Debug)]
pub(super) enum ResolvedAction {
    Execute {
        command: HostKeyCommand,
        record_label: Option<String>,
    },
    Rename,
    HintOnly,
}

#[derive(Clone, Debug)]
pub(super) struct ResolvedRow {
    pub(super) label: String,
    pub(super) category: String,
    pub(super) shortcut: String,
    pub(super) glyph: &'static str,
    pub(super) action: ResolvedAction,
}

impl ResolvedRow {
    /// A catalog command's row, under `category`.
    fn command(c: &PaletteCommand, category: PaletteCategory) -> Self {
        Self {
            label: c.label.clone(),
            category: category.label().to_owned(),
            shortcut: c.shortcut.clone(),
            glyph: command_glyph(&c.command, &c.label),
            action: ResolvedAction::Execute {
                command: c.command.clone(),
                record_label: Some(c.label.clone()),
            },
        }
    }

    /// A row that explains and runs nothing.
    fn hint(label: String, category: PaletteCategory, shortcut: &str) -> Self {
        Self {
            label,
            category: category.label().to_owned(),
            shortcut: shortcut.to_owned(),
            glyph: "",
            action: ResolvedAction::HintOnly,
        }
    }

    /// Opens the repository at `raw` (`~` expanded).
    fn open_repo(raw: &str) -> Self {
        let expanded = expand_tilde_path(raw);
        Self {
            label: format!("Open 3D Repo: {}", expanded.display()),
            category: PaletteCategory::ReposAndDocs.label().to_owned(),
            shortcut: "repo".to_owned(),
            glyph: "⎇",
            action: ResolvedAction::Execute {
                command: HostKeyCommand::SpawnRepoAt(expanded),
                record_label: None,
            },
        }
    }

    /// Opens an `http(s)://` URL in `glyph-web` (or host browser fallback).
    fn open_url(url: String) -> Self {
        Self {
            label: format!("Open Web: {url}"),
            category: PaletteCategory::AppsAndStage.label().to_owned(),
            shortcut: "web".to_owned(),
            glyph: "↗",
            action: ResolvedAction::Execute {
                command: HostKeyCommand::OpenUrl(url),
                record_label: None,
            },
        }
    }

    fn entry(&self, index: usize) -> PaletteEntry {
        PaletteEntry::Item {
            index,
            label: self.label.clone(),
            category: self.category.clone(),
            shortcut: self.shortcut.clone(),
            glyph: self.glyph.to_owned(),
        }
    }
}

/// Whether `scope` shows a command of `category` (`recent`: it was run this session).
fn scope_admits(scope: PaletteScope, category: PaletteCategory, recent: bool) -> bool {
    match scope.category() {
        None => true,
        Some(PaletteCategory::Recent) => recent,
        Some(c) => c == category,
    }
}

pub(super) struct ResolvedView {
    pub(super) entries: Vec<PaletteEntry>,
    pub(super) rows: Vec<ResolvedRow>,
    pub(super) filtered_count: usize,
    pub(super) total_count: usize,
    pub(super) show_category_tags: bool,
}

impl CommandPalette {
    /// Every command `scope` shows that matches `query_str`, best first.
    /// Returns `true` when the top-ranked result is a direct (non-fuzzy) live-pane jump.
    fn append_ranked_matches(
        &self,
        query_str: &str,
        scope: PaletteScope,
        out: &mut Vec<ResolvedRow>,
    ) -> bool {
        let mut scratch = self.fuzzy_scratch.borrow_mut();
        scratch.prepare_query(
            query_str,
            crate::fuzzy::QueryMode::Fuzzy,
            crate::fuzzy::CaseMode::Insensitive,
        );
        let mut scored: Vec<(i32, usize, bool, ResolvedRow)> = Vec::new();
        for (ord, (c, cat, blob, live_kind)) in self.catalog.all_items().into_iter().enumerate() {
            if !scope_admits(scope, cat, self.catalog.is_recent(&c.label)) {
                continue;
            }
            if let Some(hit) = scratch.score_prepared_catalog_detailed(&c.label, cat.label(), blob)
            {
                let effective_kind = match live_kind {
                    super::catalog::LiveTargetKind::None => match &c.command {
                        HostKeyCommand::Wm(glyph_wm::WmAction::FocusWindow(_)) => {
                            super::catalog::LiveTargetKind::OpenFront
                        }
                        HostKeyCommand::AttachHiddenTerminal(_) => {
                            super::catalog::LiveTargetKind::HiddenAttach
                        }
                        _ => super::catalog::LiveTargetKind::None,
                    },
                    explicit => explicit,
                };
                let is_direct_live = effective_kind != super::catalog::LiveTargetKind::None
                    && matches!(
                        hit.tier,
                        crate::fuzzy::CatalogMatchTier::Exact
                            | crate::fuzzy::CatalogMatchTier::Prefix
                            | crate::fuzzy::CatalogMatchTier::WordBoundary
                            | crate::fuzzy::CatalogMatchTier::Substring
                    );
                // Within-tier live jump ranking:
                // - Plain label tiers are >=600 pts apart (`exact`=5000, `prefix`=3800..4000,
                //   `word-boundary`=2850..3000, `substring`=1850..2000+) and label length
                //   subtracts at most 150-200 pts, so +380 (front-of-stack / active-tab) >
                //   +200 (Z-stack back layer / inactive tab) > +170 (hidden terminal attach) >
                //   0 (duplicate app launch) prefers keeping the current stack/tab front without
                //   ever promoting a weaker match tier over a stronger one.
                // - On Gotoh `LabelFuzzy` hits (840..=1800), +18 / +6 / +4 overcomes small
                //   label-length deltas (e.g. `Agent: foo [RUN]` vs `Chat: foo`) without crossing
                //   into `Substring` (1800 + 18 = 1818 < 1850) and still lets a genuinely tighter
                //   back-layer fuzzy match win.
                // - Metadata/blob-only matches receive 0 live bonus so unrelated open panes never
                //   outrank tighter direct/keyword matches.
                let live_bonus = match hit.tier {
                    crate::fuzzy::CatalogMatchTier::Exact
                    | crate::fuzzy::CatalogMatchTier::Prefix
                    | crate::fuzzy::CatalogMatchTier::WordBoundary
                    | crate::fuzzy::CatalogMatchTier::Substring
                    | crate::fuzzy::CatalogMatchTier::ExtendedLabel => match effective_kind {
                        super::catalog::LiveTargetKind::OpenFront => 380,
                        super::catalog::LiveTargetKind::OpenBack => 200,
                        super::catalog::LiveTargetKind::HiddenAttach => 170,
                        super::catalog::LiveTargetKind::None => 0,
                    },
                    crate::fuzzy::CatalogMatchTier::LabelFuzzy => match effective_kind {
                        super::catalog::LiveTargetKind::OpenFront => 18,
                        super::catalog::LiveTargetKind::OpenBack => 6,
                        super::catalog::LiveTargetKind::HiddenAttach => 4,
                        super::catalog::LiveTargetKind::None => 0,
                    },
                    crate::fuzzy::CatalogMatchTier::Metadata
                    | crate::fuzzy::CatalogMatchTier::ExtendedMeta => 0,
                };
                scored.push((
                    hit.score.saturating_add(live_bonus),
                    ord,
                    is_direct_live,
                    ResolvedRow::command(c, cat),
                ));
            }
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.3.label.len().cmp(&b.3.label.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        let top_is_direct_live = scored.first().is_some_and(|(_, _, direct, _)| *direct);
        out.extend(scored.into_iter().map(|(_, _, _, r)| r));
        top_is_direct_live
    }

    fn synthesize_run_row(cmd_str: &str) -> ResolvedRow {
        let apps = PaletteCategory::AppsAndStage;
        match parse_command_line(cmd_str) {
            Ok(argv) if !argv.is_empty() => ResolvedRow {
                label: format!("Run: {cmd_str}"),
                category: apps.label().to_owned(),
                shortcut: "exec".to_owned(),
                glyph: "›",
                action: ResolvedAction::Execute {
                    command: HostKeyCommand::LaunchApp(argv),
                    record_label: None,
                },
            },
            Ok(_) => ResolvedRow::hint("Run: <command>".to_owned(), apps, "hint"),
            Err(err) => ResolvedRow::hint(format!("Run: {cmd_str} ({err})"), apps, "hint"),
        }
    }

    fn flat_view(
        rows: Vec<ResolvedRow>,
        total_count: usize,
        show_category_tags: bool,
    ) -> ResolvedView {
        let filtered_count = rows
            .iter()
            .filter(|r| !matches!(r.action, ResolvedAction::HintOnly))
            .count();
        let entries = rows
            .iter()
            .enumerate()
            .map(|(index, r)| r.entry(index))
            .collect();
        ResolvedView {
            entries,
            rows,
            filtered_count,
            total_count,
            show_category_tags,
        }
    }

    fn grouped_browse_view(&self) -> ResolvedView {
        let total_count = self.catalog.total_count();
        let mut entries = Vec::new();
        let mut rows = Vec::new();

        // 1. `Recent` section first when non-empty (only live catalog entries).
        let recent_cmds: Vec<(&PaletteCommand, PaletteCategory)> = self
            .catalog
            .recent_labels()
            .iter()
            .filter_map(|lbl| self.catalog.find_by_label(lbl))
            .take(PALETTE_MAX_RECENT)
            .collect();
        if !recent_cmds.is_empty() {
            entries.push(PaletteEntry::Header(
                PaletteCategory::Recent.label().to_owned(),
            ));
            for (c, _) in recent_cmds {
                let row = ResolvedRow::command(c, PaletteCategory::Recent);
                entries.push(row.entry(rows.len()));
                rows.push(row);
            }
        }

        // 2. Categorized catalog sections in canonical order.
        let catalog = self.catalog.all_items();
        for cat in PaletteCategory::CATALOG_ORDER {
            let group: Vec<&PaletteCommand> = catalog
                .iter()
                .filter(|(_, c_cat, _, _)| *c_cat == cat)
                .map(|(cmd, _, _, _)| *cmd)
                .collect();
            if group.is_empty() {
                continue;
            }
            entries.push(PaletteEntry::Header(cat.label().to_owned()));
            for c in group {
                let row = ResolvedRow::command(c, cat);
                entries.push(row.entry(rows.len()));
                rows.push(row);
            }
        }

        ResolvedView {
            entries,
            rows,
            filtered_count: total_count,
            total_count,
            show_category_tags: false,
        }
    }

    /// One scope's commands under its heading, nothing typed: the recent ones for `Recent`.
    fn scoped_browse_view(&self, scope: PaletteScope) -> ResolvedView {
        let total_count = self.catalog.total_count();
        let Some(category) = scope.category() else {
            return self.grouped_browse_view();
        };
        let rows: Vec<ResolvedRow> = if category == PaletteCategory::Recent {
            self.catalog
                .recent_labels()
                .iter()
                .filter_map(|lbl| self.catalog.find_by_label(lbl))
                .take(PALETTE_MAX_RECENT)
                .map(|(c, _)| ResolvedRow::command(c, category))
                .collect()
        } else {
            self.catalog
                .all_items()
                .into_iter()
                .filter(|(_, cat, _, _)| *cat == category)
                .map(|(c, cat, _, _)| ResolvedRow::command(c, cat))
                .collect()
        };
        if rows.is_empty() {
            let hint = if category == PaletteCategory::Recent {
                "Nothing run yet: what you run shows here".to_owned()
            } else {
                format!("Nothing in {} yet", scope.label())
            };
            return Self::flat_view(
                vec![ResolvedRow::hint(hint, category, "")],
                total_count,
                false,
            );
        }
        let mut entries = Vec::with_capacity(rows.len() + 1);
        entries.push(PaletteEntry::Header(category.label().to_owned()));
        entries.extend(rows.iter().enumerate().map(|(i, r)| r.entry(i)));
        ResolvedView {
            entries,
            filtered_count: rows.len(),
            rows,
            total_count,
            show_category_tags: false,
        }
    }

    /// The scope the list shows, and the query without the prefix that chose it (`true` when it
    /// had one).
    pub(super) fn scoped_query(&self) -> (PaletteScope, &str, bool) {
        let query = self.query.as_str();
        match PaletteScope::from_query(query.trim_start()) {
            Some((scope, rest)) => (scope, rest, true),
            None => (self.active_scope, query, false),
        }
    }

    pub(super) fn resolve_view(&self) -> ResolvedView {
        if let Some(prompt) = &self.prompt {
            let rows = Self::rename_rows(prompt, self.query.as_str().trim());
            return Self::flat_view(rows, 1, false);
        }
        let total_count = self.catalog.total_count();
        let (scope, rest, prefixed) = self.scoped_query();
        let trimmed_start = rest.trim_start();
        let trimmed = trimmed_start.trim();

        // `> <cmd>`: an explicit freeform run, ahead of what the Run scope matches.
        if prefixed && scope == PaletteScope::Run {
            if trimmed.is_empty() {
                return Self::flat_view(
                    vec![ResolvedRow::hint(
                        "Run: <command>".to_owned(),
                        PaletteCategory::AppsAndStage,
                        "hint",
                    )],
                    total_count,
                    false,
                );
            }
            let mut rows = vec![Self::synthesize_run_row(trimmed)];
            self.append_ranked_matches(trimmed, scope, &mut rows);
            return Self::flat_view(rows, total_count, true);
        }

        // `/<dir>/…`: a path (a second `/` says it is one) opens as a repo; `/word` searches
        // the Repos scope.
        if prefixed && scope == PaletteScope::Repos && trimmed.contains('/') {
            let path = self.query.as_str().trim();
            let mut rows = vec![ResolvedRow::open_repo(path)];
            self.append_ranked_matches(trimmed, scope, &mut rows);
            return Self::flat_view(rows, total_count, true);
        }

        // Nothing typed (past a prefix): browse the scope, every scope grouped by category.
        if trimmed.is_empty() {
            return match scope {
                PaletteScope::All => self.grouped_browse_view(),
                scope => self.scoped_browse_view(scope),
            };
        }

        // Explicit `repo <path>` prefix (case-insensitive `repo `, UTF-8 boundary safe).
        if !prefixed
            && trimmed_start
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("repo "))
        {
            let rest = trimmed_start[5..].trim();
            if !rest.is_empty() {
                return Self::flat_view(vec![ResolvedRow::open_repo(rest)], total_count, true);
            }
            return Self::flat_view(
                vec![ResolvedRow::hint(
                    "Open 3D Repo: <path> (e.g. ~/dev/my-repo)".to_owned(),
                    PaletteCategory::ReposAndDocs,
                    "hint",
                )],
                total_count,
                false,
            );
        }

        // Explicit `run <cmd>` prefix (case-insensitive `run `, UTF-8 boundary safe).
        if !prefixed
            && trimmed_start
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("run "))
        {
            let rest = trimmed_start[4..].trim();
            if !rest.is_empty() {
                let mut rows = vec![Self::synthesize_run_row(rest)];
                self.append_ranked_matches(rest, scope, &mut rows);
                return Self::flat_view(rows, total_count, true);
            }
            // `"run "` with nothing typed after it yet: match catalog items containing "run"
            // without synthesizing a bogus `Run: run` command.
            let mut rows = Vec::new();
            self.append_ranked_matches("run", scope, &mut rows);
            return Self::flat_view(rows, total_count, true);
        }

        // Explicit `web <url>` prefix (case-insensitive `web `, UTF-8 boundary safe).
        if !prefixed
            && trimmed_start
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("web "))
        {
            let rest = trimmed_start[4..].trim();
            if rest.is_empty() {
                return Self::flat_view(
                    vec![ResolvedRow::hint(
                        "Open Web: <url> (e.g. github.com)".to_owned(),
                        PaletteCategory::AppsAndStage,
                        "hint",
                    )],
                    total_count,
                    false,
                );
            }
            return match parse_explicit_web_url(rest) {
                Some(url) => {
                    let mut rows = vec![ResolvedRow::open_url(url)];
                    self.append_ranked_matches(rest, scope, &mut rows);
                    Self::flat_view(rows, total_count, true)
                }
                None => Self::flat_view(
                    vec![ResolvedRow::hint(
                        "Open Web: enter an http(s) URL or domain (e.g. github.com)".to_owned(),
                        PaletteCategory::AppsAndStage,
                        "hint",
                    )],
                    total_count,
                    false,
                ),
            };
        }

        // Standard non-empty query -> flat fuzzy-ranked list within the scope.
        let mut rows = Vec::new();
        let top_is_direct_live = self.append_ranked_matches(trimmed, scope, &mut rows);

        // Bare URL / domain detection (`github.com`, `https://...`, `localhost:3000`,
        // `docs.rs/serde`) in `All` or `Run` scope.
        if !prefixed && matches!(scope, PaletteScope::All | PaletteScope::Run) {
            if let Some(parsed) = parse_bare_palette_url(trimmed) {
                let row = ResolvedRow::open_url(parsed.url);
                if parsed.explicit || !top_is_direct_live {
                    rows.insert(0, row);
                } else {
                    rows.insert(1.min(rows.len()), row);
                }
            }
        }

        // In the `> Run` scope (chosen via chip, Tab, or Alt/Ctrl+7), also offer to run typed
        // commands directly — after any matching catalog items, or as the sole row when none match.
        if !prefixed && scope == PaletteScope::Run {
            rows.push(Self::synthesize_run_row(trimmed));
        }

        // Single-segment `/path` (e.g. `/tmp`) searches Repos first (`/guide` -> Open User Guide)
        // and falls back to opening the absolute path as a 3D repo when no catalog item matches.
        if prefixed
            && scope == PaletteScope::Repos
            && rows.is_empty()
            && !trimmed.contains(char::is_whitespace)
        {
            rows.push(ResolvedRow::open_repo(self.query.as_str().trim()));
        }

        // Never execute arbitrary unmatched queries on accidental Enter (e.g. typos or
        // "shutdown"): require an explicit `>` / `run ` prefix or the `> Run` scope.
        if rows.is_empty() {
            let label = match scope {
                PaletteScope::All => format!("No match — type '> {trimmed}' to run"),
                scope => format!("No match in {} — Tab for the next scope", scope.label()),
            };
            rows.push(ResolvedRow {
                label,
                category: String::new(),
                shortcut: "hint".to_owned(),
                glyph: "",
                action: ResolvedAction::HintOnly,
            });
        }

        Self::flat_view(rows, total_count, true)
    }

    /// The rename prompt's two rows: what `Enter` does, and how to cancel or clear.
    fn rename_rows(prompt: &RenamePrompt, label: &str) -> Vec<ResolvedRow> {
        let key = &prompt.key;
        let first = if label.is_empty() {
            format!("Clear the label of {key}")
        } else if label == prompt.current.trim() {
            format!("Keep {key} as “{label}”")
        } else {
            format!("Rename {key} to “{label}”")
        };
        vec![
            ResolvedRow {
                label: first,
                category: String::new(),
                shortcut: "enter".to_owned(),
                glyph: "",
                action: ResolvedAction::Rename,
            },
            ResolvedRow {
                label: "Esc cancels · an empty name shows the program's own title".to_owned(),
                category: String::new(),
                shortcut: String::new(),
                glyph: "",
                action: ResolvedAction::HintOnly,
            },
        ]
    }

    /// What `glyph_ui::build_palette` draws.
    #[must_use]
    pub fn model(&self) -> PaletteModel {
        let view = self.resolve_view();
        let len = view.rows.len();
        let rename_mode = self.prompt.is_some();
        let placeholder = if rename_mode {
            "New terminal label (empty clears)…".to_owned()
        } else {
            PALETTE_PLACEHOLDER.to_owned()
        };
        // Empty outside the rename prompt: the keycap footer.
        let footer_hint = if rename_mode {
            "↵ save  ·  Esc cancel".to_owned()
        } else {
            String::new()
        };
        let shown = self.effective_scope();
        let scopes = if rename_mode {
            Vec::new()
        } else {
            PaletteScope::ORDER
                .into_iter()
                .map(|scope| PaletteScopeChip {
                    id: scope.id().to_owned(),
                    prefix: scope.prefix().map(String::from).unwrap_or_default(),
                    label: scope.label().to_owned(),
                    active: scope == shown,
                })
                .collect()
        };
        PaletteModel {
            query: self.query.as_str().to_owned(),
            query_cursor: Some(self.query.cursor_chars()),
            placeholder,
            entries: view.entries,
            selected: self.selected.min(len.saturating_sub(1)),
            hovered: self.hover.hovered_within(len),
            scroll_px: self.scroll.offset_px(),
            filtered_count: view.filtered_count,
            total_count: view.total_count,
            show_category_tags: view.show_category_tags,
            footer_hint,
            rename_mode,
            card_width: self.card_size.0,
            card_height: self.card_size.1,
            scopes,
        }
    }
}
