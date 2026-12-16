//! Building the Settings window's view model and draw list.

use super::*;

impl SettingsWindow {
    fn build_recorder_model(&self) -> Option<SettingsRecorderModel> {
        self.recorder.as_ref().map(|rec| {
            let mods = rec.display_modifiers();
            SettingsRecorderModel {
                action_id: rec.target().id().to_owned(),
                action_label: rec.target().label().to_owned(),
                ctrl_held: mods.ctrl,
                alt_held: mods.alt,
                shift_held: mods.shift,
                super_held: mods.super_key,
                key_label: rec.display_key_label(),
                live_preview: rec.live_preview(),
                can_confirm: rec.captured().is_some(),
            }
        })
    }

    fn build_keybind_row(
        &self,
        action: KeybindAction,
        keybinds: &KeybindRegistry,
    ) -> SettingsKeybindRow {
        let recording = self.recorder.as_ref().is_some_and(|r| r.target() == action);
        let binding = if recording {
            self.recorder.as_ref().map_or_else(
                || keybinds.display_for(action),
                |rec| {
                    let mods = rec.display_modifiers();
                    let any = mods.ctrl
                        || mods.alt
                        || mods.shift
                        || mods.super_key
                        || rec.display_key_label().is_some();
                    if any {
                        rec.live_preview()
                    } else {
                        "Recording...".to_owned()
                    }
                },
            )
        } else {
            keybinds.display_for(action)
        };
        let conflicts = keybinds.conflicts_for(action);
        let conflict_label = if conflicts.is_empty() {
            None
        } else {
            Some(
                conflicts
                    .into_iter()
                    .map(KeybindAction::label)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        };
        SettingsKeybindRow {
            action_id: action.id().to_owned(),
            group: action.group().to_owned(),
            label: action.label().to_owned(),
            description: action.description().to_owned(),
            binding,
            modified: keybinds.is_customized(action),
            recording,
            conflict_label,
        }
    }

    fn build_property_row(
        &self,
        prop: PropId,
        cfg: &StageLiveConfig,
        defaults: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> SettingsPropertyRow {
        SettingsPropertyRow {
            key: prop.key().to_owned(),
            label: prop.label().to_owned(),
            description: prop.description().to_owned(),
            value: prop.view_value(cfg, self.editing.as_ref(), active_wm_mod),
            modified: prop.is_modified(cfg, defaults, active_wm_mod),
        }
    }

    fn score_keybind_action(
        action: KeybindAction,
        query: &str,
        keybinds: &KeybindRegistry,
    ) -> Option<i32> {
        let display = keybinds.display_for(action);
        let canonical = keybinds
            .primary_chord(action)
            .map_or_else(String::new, KeyChord::format_canonical);
        let mac_display = keybinds
            .primary_chord(action)
            .map_or_else(String::new, |c| c.format_display_for(true));
        let alias_display = keybinds
            .alias_chord(action)
            .map_or_else(String::new, KeyChord::format_display);
        let alias_canonical = keybinds
            .alias_chord(action)
            .map_or_else(String::new, KeyChord::format_canonical);
        let mut fields = vec![
            (action.label(), 600, MatchMode::Fuzzy),
            (display.as_str(), 580, MatchMode::Fuzzy),
            (canonical.as_str(), 540, MatchMode::Fuzzy),
            (mac_display.as_str(), 520, MatchMode::Fuzzy),
            (alias_display.as_str(), 440, MatchMode::Fuzzy),
            (alias_canonical.as_str(), 420, MatchMode::Fuzzy),
            (action.id(), 400, MatchMode::Fuzzy),
            (action.group(), 260, MatchMode::Fuzzy),
            (action.description(), 160, MatchMode::Substring),
        ];
        for &tag in SettingsTab::Keybindings.category_tags() {
            fields.push((tag, 120, MatchMode::CategoryPrefix));
        }
        score_search_fields(query, &fields)
    }

    fn score_property(
        prop: PropId,
        tab: SettingsTab,
        query: &str,
        cfg: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> Option<i32> {
        let value_text = prop.search_value_text(cfg, active_wm_mod);
        let mut fields = vec![
            (prop.label(), 600, MatchMode::Fuzzy),
            (prop.key(), 540, MatchMode::Fuzzy),
            (value_text.as_str(), 260, MatchMode::Fuzzy),
            (prop.description(), 160, MatchMode::Substring),
        ];
        for &tag in tab.category_tags() {
            fields.push((tag, 220, MatchMode::CategoryPrefix));
        }
        score_search_fields(query, &fields)
    }

    fn matched_keybinds_ranked(
        &self,
        query: &str,
        keybinds: &KeybindRegistry,
    ) -> Vec<(i32, usize, KeybindAction)> {
        let mut hits: Vec<(i32, usize, KeybindAction)> = KeybindAction::ALL
            .into_iter()
            .enumerate()
            .filter_map(|(idx, action)| {
                Self::score_keybind_action(action, query, keybinds).map(|s| (s, idx, action))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hits
    }

    fn matched_props_ranked(
        &self,
        tab: SettingsTab,
        query: &str,
        cfg: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> Vec<(i32, usize, PropId)> {
        let mut hits: Vec<(i32, usize, PropId)> = PropId::for_tab(tab)
            .iter()
            .copied()
            .enumerate()
            .filter_map(|(idx, prop)| {
                Self::score_property(prop, tab, query, cfg, active_wm_mod).map(|s| (s, idx, prop))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hits
    }

    fn current_row_count_and_kind(
        &self,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> (usize, bool) {
        let query = self.search_query.trim();
        if query.is_empty() {
            return (self.tab.item_count(), self.tab == SettingsTab::Keybindings);
        }
        let active_wm_mod = keybinds.wm_mod();
        if self.search_scope_all {
            let kb_count = KeybindAction::ALL
                .into_iter()
                .filter(|&a| Self::score_keybind_action(a, query, keybinds).is_some())
                .count();
            let prop_count: usize = [
                SettingsTab::Colors,
                SettingsTab::Geometry,
                SettingsTab::Behavior,
            ]
            .into_iter()
            .map(|tab| {
                PropId::for_tab(tab)
                    .iter()
                    .filter(|&&p| Self::score_property(p, tab, query, cfg, active_wm_mod).is_some())
                    .count()
            })
            .sum();
            (kb_count + prop_count, false)
        } else {
            match self.tab {
                SettingsTab::Keybindings => {
                    let count = KeybindAction::ALL
                        .into_iter()
                        .filter(|&a| Self::score_keybind_action(a, query, keybinds).is_some())
                        .count();
                    (count, true)
                }
                tab => {
                    let count = PropId::for_tab(tab)
                        .iter()
                        .filter(|&&p| {
                            Self::score_property(p, tab, query, cfg, active_wm_mod).is_some()
                        })
                        .count();
                    (count, false)
                }
            }
        }
    }

    pub(super) fn max_scroll_for(
        &self,
        viewport: (f32, f32),
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> usize {
        let r = self.rect(viewport);
        let (total, is_kb) = self.current_row_count_and_kind(cfg, keybinds);
        let recording = self.recorder.is_some()
            && (is_kb || (self.has_search_query() && self.search_scope_all));
        let visible = settings_visible_rows((r.width, r.height), is_kb, recording);
        total.saturating_sub(visible.max(1))
    }

    /// Build the [`SettingsModel`] snapshot for `glyph_ui::build_settings`.
    #[must_use]
    pub fn model(
        &self,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        config_path: Option<&Path>,
    ) -> SettingsModel {
        let defaults = StageLiveConfig::default();
        let active_wm_mod = keybinds.wm_mod();
        let query = self.search_query.trim();
        let searching = !query.is_empty();
        let total_searchable = SettingsTab::total_searchable_count();

        let (tabs, pane, active_title, active_subtitle, match_count) = if searching {
            let kb_hits = self.matched_keybinds_ranked(query, keybinds);
            let color_hits =
                self.matched_props_ranked(SettingsTab::Colors, query, cfg, active_wm_mod);
            let geom_hits =
                self.matched_props_ranked(SettingsTab::Geometry, query, cfg, active_wm_mod);
            let behav_hits =
                self.matched_props_ranked(SettingsTab::Behavior, query, cfg, active_wm_mod);

            let tab_counts = [
                (SettingsTab::Keybindings, kb_hits.len()),
                (SettingsTab::Colors, color_hits.len()),
                (SettingsTab::Geometry, geom_hits.len()),
                (SettingsTab::Behavior, behav_hits.len()),
            ];
            let tabs: Vec<SettingsTabItem> = tab_counts
                .into_iter()
                .map(|(t, count)| SettingsTabItem {
                    id: t.id().to_owned(),
                    label: t.label().to_owned(),
                    count,
                    active: !self.search_scope_all && t == self.tab,
                })
                .collect();

            if self.search_scope_all {
                enum RankedEntry {
                    Keybind(KeybindAction),
                    Prop(SettingsTab, PropId),
                }
                let mut combined: Vec<(i32, usize, RankedEntry)> = Vec::with_capacity(
                    kb_hits.len() + color_hits.len() + geom_hits.len() + behav_hits.len(),
                );
                let mut order = 0usize;
                for (score, _, action) in kb_hits {
                    combined.push((score, order, RankedEntry::Keybind(action)));
                    order += 1;
                }
                for (tab, hits) in [
                    (SettingsTab::Colors, color_hits),
                    (SettingsTab::Geometry, geom_hits),
                    (SettingsTab::Behavior, behav_hits),
                ] {
                    for (score, _, prop) in hits {
                        combined.push((score, order, RankedEntry::Prop(tab, prop)));
                        order += 1;
                    }
                }
                combined.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                let rows: Vec<SettingsSearchItem> = combined
                    .into_iter()
                    .map(|(_, _, entry)| match entry {
                        RankedEntry::Keybind(action) => {
                            SettingsSearchItem::Keybind(self.build_keybind_row(action, keybinds))
                        }
                        RankedEntry::Prop(tab, prop) => SettingsSearchItem::Property {
                            category: tab.short_badge().to_owned(),
                            row: self.build_property_row(prop, cfg, &defaults, active_wm_mod),
                        },
                    })
                    .collect();
                let count = rows.len();
                let pane = SettingsPaneContent::SearchResults {
                    recorder: self.build_recorder_model(),
                    rows,
                };
                (
                    tabs,
                    pane,
                    "Search Results".to_owned(),
                    format!("Searching all categories for \"{query}\" — click a tab to filter"),
                    count,
                )
            } else {
                match self.tab {
                    SettingsTab::Keybindings => {
                        let rows: Vec<SettingsKeybindRow> = kb_hits
                            .into_iter()
                            .map(|(_, _, action)| self.build_keybind_row(action, keybinds))
                            .collect();
                        let count = rows.len();
                        (
                            tabs,
                            SettingsPaneContent::Keybindings {
                                recorder: self.build_recorder_model(),
                                rows,
                            },
                            format!("{} (Filtered)", self.tab.title()),
                            format!(
                                "Filtered by \"{query}\" — click All or press Esc to clear search"
                            ),
                            count,
                        )
                    }
                    tab => {
                        let hits = match tab {
                            SettingsTab::Colors => color_hits,
                            SettingsTab::Geometry => geom_hits,
                            SettingsTab::Behavior => behav_hits,
                            SettingsTab::Keybindings => Vec::new(),
                        };
                        let rows: Vec<SettingsPropertyRow> = hits
                            .into_iter()
                            .map(|(_, _, prop)| {
                                self.build_property_row(prop, cfg, &defaults, active_wm_mod)
                            })
                            .collect();
                        let count = rows.len();
                        (
                            tabs,
                            SettingsPaneContent::Properties { rows },
                            format!("{} (Filtered)", tab.title()),
                            format!(
                                "Filtered by \"{query}\" — click All or press Esc to clear search"
                            ),
                            count,
                        )
                    }
                }
            }
        } else {
            let tabs: Vec<SettingsTabItem> = SettingsTab::ALL
                .into_iter()
                .map(|t| SettingsTabItem {
                    id: t.id().to_owned(),
                    label: t.label().to_owned(),
                    count: t.item_count(),
                    active: t == self.tab,
                })
                .collect();

            let pane = match self.tab {
                SettingsTab::Keybindings => {
                    let rows: Vec<SettingsKeybindRow> = KeybindAction::ALL
                        .into_iter()
                        .map(|action| self.build_keybind_row(action, keybinds))
                        .collect();
                    SettingsPaneContent::Keybindings {
                        recorder: self.build_recorder_model(),
                        rows,
                    }
                }
                tab => {
                    let rows: Vec<SettingsPropertyRow> = PropId::for_tab(tab)
                        .iter()
                        .copied()
                        .map(|prop| self.build_property_row(prop, cfg, &defaults, active_wm_mod))
                        .collect();
                    SettingsPaneContent::Properties { rows }
                }
            };
            let active_subtitle = match self.tab {
                SettingsTab::Keybindings => format!(
                    "Primary modifier: {} (Behavior & Dock) — click any badge to record live",
                    active_wm_mod.display_label()
                ),
                tab => tab.subtitle().to_owned(),
            };
            (
                tabs,
                pane,
                self.tab.title().to_owned(),
                active_subtitle,
                self.tab.item_count(),
            )
        };

        let (status_text, status_tone) = if !self.status_text.is_empty() {
            (self.status_text.clone(), self.status_tone)
        } else if let Some(path) = config_path {
            let label = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("stage.json");
            (format!("Config: {label}"), SettingsStatusTone::Muted)
        } else {
            (
                "Changes apply live; set --stage-config to save".to_owned(),
                SettingsStatusTone::Muted,
            )
        };

        SettingsModel {
            tabs,
            active_title,
            active_subtitle,
            search: SettingsSearchModel {
                query: self.search_query.clone(),
                focused: self.is_search_focused(),
                scope_all: self.search_scope_all,
                match_count,
                total_count: total_searchable,
            },
            pane,
            scroll_offset: self.scroll_offset,
            dirty: self.dirty,
            status_text,
            status_tone,
        }
    }

    /// Build and cache the current HUD `(Rect2D, UiDrawList)` for `viewport`.
    pub fn build_draw_list(
        &mut self,
        viewport: (f32, f32),
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        theme: &ThemeTokens,
        config_path: Option<&Path>,
    ) -> (Rect2D, UiDrawList) {
        let rect = self.rect(viewport);
        let max_scroll = self.max_scroll_for(viewport, cfg, keybinds);
        self.scroll_offset = self.scroll_offset.min(max_scroll);
        let model = self.model(cfg, keybinds, config_path);
        let dl = build_settings(&model, (rect.width, rect.height), theme);
        self.last_draw = Some(dl.clone());
        (rect, dl)
    }
}
