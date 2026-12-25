//! Query resolution, grouped browsing, freeform command synthesis (`>`, `run `, `repo `),
//! fuzzy-ranked search results, and [`PaletteModel`] projection for [`CommandPalette`].

use glyph_ui::{PaletteEntry, PaletteModel};

use crate::input::HostKeyCommand;
use crate::launcher::parse_command_line;

use super::catalog::{expand_tilde_path, PaletteCategory, PaletteCommand, PALETTE_MAX_RECENT};
use super::controller::{CommandPalette, RenamePrompt};

fn score_catalog_match(
    query_lower: &str,
    words: &[String],
    label: &str,
    category: PaletteCategory,
    extra_blob: Option<&str>,
) -> Option<i32> {
    crate::fuzzy::score_catalog_entry(query_lower, words, label, category.label(), extra_blob)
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
    pub(super) action: ResolvedAction,
}

pub(super) struct ResolvedView {
    pub(super) entries: Vec<PaletteEntry>,
    pub(super) rows: Vec<ResolvedRow>,
    pub(super) filtered_count: usize,
    pub(super) total_count: usize,
    pub(super) show_category_tags: bool,
}

impl CommandPalette {
    fn append_ranked_matches(&self, query_str: &str, out: &mut Vec<ResolvedRow>) {
        let q_lower = query_str.trim().to_lowercase();
        let words: Vec<String> = q_lower.split_whitespace().map(str::to_owned).collect();
        let mut scored: Vec<(i32, usize, ResolvedRow)> = Vec::new();
        for (ord, (c, cat, blob)) in self.catalog.all_items().into_iter().enumerate() {
            if let Some(score) = score_catalog_match(&q_lower, &words, &c.label, cat, blob) {
                scored.push((
                    score,
                    ord,
                    ResolvedRow {
                        label: c.label.clone(),
                        category: cat.label().to_owned(),
                        shortcut: c.shortcut.clone(),
                        action: ResolvedAction::Execute {
                            command: c.command.clone(),
                            record_label: Some(c.label.clone()),
                        },
                    },
                ));
            }
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.2.label.len().cmp(&b.2.label.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        out.extend(scored.into_iter().map(|(_, _, r)| r));
    }

    fn synthesize_run_row(cmd_str: &str) -> ResolvedRow {
        match parse_command_line(cmd_str) {
            Ok(argv) if !argv.is_empty() => ResolvedRow {
                label: format!("Run: {cmd_str}"),
                category: PaletteCategory::AppsAndStage.label().to_owned(),
                shortcut: "exec".to_owned(),
                action: ResolvedAction::Execute {
                    command: HostKeyCommand::LaunchApp(argv),
                    record_label: None,
                },
            },
            Ok(_) => ResolvedRow {
                label: "Run: <command>".to_owned(),
                category: PaletteCategory::AppsAndStage.label().to_owned(),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            },
            Err(err) => ResolvedRow {
                label: format!("Run: {cmd_str} ({err})"),
                category: PaletteCategory::AppsAndStage.label().to_owned(),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            },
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
            .map(|(index, r)| PaletteEntry::Item {
                index,
                label: r.label.clone(),
                category: r.category.clone(),
                shortcut: r.shortcut.clone(),
            })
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
                let index = rows.len();
                entries.push(PaletteEntry::Item {
                    index,
                    label: c.label.clone(),
                    category: PaletteCategory::Recent.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                });
                rows.push(ResolvedRow {
                    label: c.label.clone(),
                    category: PaletteCategory::Recent.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                    action: ResolvedAction::Execute {
                        command: c.command.clone(),
                        record_label: Some(c.label.clone()),
                    },
                });
            }
        }

        // 2. Categorized catalog sections in canonical order.
        let catalog = self.catalog.all_items();
        for cat in PaletteCategory::CATALOG_ORDER {
            let group: Vec<&PaletteCommand> = catalog
                .iter()
                .filter(|(_, c_cat, _)| *c_cat == cat)
                .map(|(cmd, _, _)| *cmd)
                .collect();
            if group.is_empty() {
                continue;
            }
            entries.push(PaletteEntry::Header(cat.label().to_owned()));
            for c in group {
                let index = rows.len();
                entries.push(PaletteEntry::Item {
                    index,
                    label: c.label.clone(),
                    category: cat.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                });
                rows.push(ResolvedRow {
                    label: c.label.clone(),
                    category: cat.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                    action: ResolvedAction::Execute {
                        command: c.command.clone(),
                        record_label: Some(c.label.clone()),
                    },
                });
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

    pub(super) fn resolve_view(&self) -> ResolvedView {
        if let Some(prompt) = &self.prompt {
            let rows = Self::rename_rows(prompt, self.query.as_str().trim());
            return Self::flat_view(rows, 1, false);
        }
        let total_count = self.catalog.total_count();
        let trimmed_start = self.query.as_str().trim_start();
        let trimmed = trimmed_start.trim();

        // Empty query -> grouped browsing view (`Recent` + categorized sections).
        if trimmed.is_empty() {
            return self.grouped_browse_view();
        }

        // Explicit `> <cmd>` prefix.
        if let Some(after_gt) = trimmed_start.strip_prefix('>') {
            let rest = after_gt.trim();
            if rest.is_empty() {
                return Self::flat_view(
                    vec![ResolvedRow {
                        label: "Run: <command>".to_owned(),
                        category: PaletteCategory::AppsAndStage.label().to_owned(),
                        shortcut: "hint".to_owned(),
                        action: ResolvedAction::HintOnly,
                    }],
                    total_count,
                    false,
                );
            }
            let mut rows = vec![Self::synthesize_run_row(rest)];
            self.append_ranked_matches(rest, &mut rows);
            return Self::flat_view(rows, total_count, true);
        }

        // Explicit `repo <path>` prefix (case-insensitive `repo `, UTF-8 boundary safe).
        if trimmed_start
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("repo "))
        {
            let rest = trimmed_start[5..].trim();
            if !rest.is_empty() {
                let expanded = expand_tilde_path(rest);
                return Self::flat_view(
                    vec![ResolvedRow {
                        label: format!("Open 3D Repo: {}", expanded.display()),
                        category: PaletteCategory::ReposAndDocs.label().to_owned(),
                        shortcut: "repo".to_owned(),
                        action: ResolvedAction::Execute {
                            command: HostKeyCommand::SpawnRepoAt(expanded),
                            record_label: None,
                        },
                    }],
                    total_count,
                    true,
                );
            }
            return Self::flat_view(
                vec![ResolvedRow {
                    label: "Open 3D Repo: <path> (e.g. ~/dev/my-repo)".to_owned(),
                    category: PaletteCategory::ReposAndDocs.label().to_owned(),
                    shortcut: "hint".to_owned(),
                    action: ResolvedAction::HintOnly,
                }],
                total_count,
                false,
            );
        }

        // Explicit `run <cmd>` prefix (case-insensitive `run `, UTF-8 boundary safe).
        if trimmed_start
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("run "))
        {
            let rest = trimmed_start[4..].trim();
            if !rest.is_empty() {
                let mut rows = vec![Self::synthesize_run_row(rest)];
                self.append_ranked_matches(rest, &mut rows);
                return Self::flat_view(rows, total_count, true);
            }
            // `"run "` with nothing typed after it yet: match catalog items containing "run"
            // without synthesizing a bogus `Run: run` command.
            let mut rows = Vec::new();
            self.append_ranked_matches("run", &mut rows);
            return Self::flat_view(rows, total_count, true);
        }

        // Standard non-empty query -> flat fuzzy-ranked list with category tags.
        let mut rows = Vec::new();
        self.append_ranked_matches(trimmed, &mut rows);

        // Never execute arbitrary unmatched queries on accidental Enter (e.g. typos or
        // "shutdown"): require an explicit `>` or `run ` prefix and show a safe hint instead.
        if rows.is_empty() {
            rows.push(ResolvedRow {
                label: format!("No match — type '> {trimmed}' to run"),
                category: String::new(),
                shortcut: "hint".to_owned(),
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
                action: ResolvedAction::Rename,
            },
            ResolvedRow {
                label: "Esc cancels · an empty name shows the program's own title".to_owned(),
                category: String::new(),
                shortcut: String::new(),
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
            "Type a command, category, or '> cmd'…".to_owned()
        };
        let footer_hint = if rename_mode {
            "↵ save  ·  Esc cancel".to_owned()
        } else {
            "↑↓ move  ·  ↵ run  ·  Esc close".to_owned()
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
        }
    }
}
