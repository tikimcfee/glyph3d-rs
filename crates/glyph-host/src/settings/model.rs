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
        prop: &'static Setting,
        view: &StageLiveConfig,
        defaults: &StageLiveConfig,
    ) -> SettingsPropertyRow {
        let edit = self
            .editing
            .as_ref()
            .filter(|e| std::ptr::eq(e.prop, prop))
            .map(|e| (e.buffer.as_str(), e.has_error));
        SettingsPropertyRow {
            key: prop.key.to_owned(),
            section: prop.section.to_owned(),
            label: prop.label.to_owned(),
            description: prop.description.to_owned(),
            value: prop.view_value(view, edit),
            modified: prop.is_modified(view, defaults),
        }
    }

    fn score_keybind_action(
        action: KeybindAction,
        keybinds: &KeybindRegistry,
        scratch: &mut FuzzyScratch,
    ) -> Option<i32> {
        let display = keybinds.display_for(action);
        let canonical = keybinds
            .primary_chord(action)
            .map_or_else(String::new, KeyChord::format_canonical);
        let mac_display = keybinds
            .primary_chord(action)
            .map_or_else(String::new, |c| c.format_display_for(true));
        let aliases = keybinds.alias_chords(action);
        let alias_display = if aliases.is_empty() {
            String::new()
        } else {
            aliases
                .iter()
                .map(|c| c.format_display())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let alias_canonical = if aliases.is_empty() {
            String::new()
        } else {
            aliases
                .iter()
                .map(|c| c.format_canonical())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut fields = [("", 0, MatchMode::Fuzzy); 12];
        fields[0] = (action.label(), 600, MatchMode::Fuzzy);
        fields[1] = (display.as_str(), 580, MatchMode::Fuzzy);
        fields[2] = (canonical.as_str(), 540, MatchMode::Fuzzy);
        fields[3] = (mac_display.as_str(), 520, MatchMode::Fuzzy);
        fields[4] = (alias_display.as_str(), 440, MatchMode::Fuzzy);
        fields[5] = (alias_canonical.as_str(), 420, MatchMode::Fuzzy);
        fields[6] = (action.id(), 400, MatchMode::Fuzzy);
        fields[7] = (action.group(), 260, MatchMode::Fuzzy);
        fields[8] = (action.description(), 160, MatchMode::Substring);
        let mut len = 9;
        for &tag in SettingsTab::Keybindings.category_tags() {
            fields[len] = (tag, 120, MatchMode::CategoryPrefix);
            len += 1;
        }
        scratch.score_prepared_fields(&fields[..len])
    }

    fn score_property(
        prop: &'static Setting,
        view: &StageLiveConfig,
        scratch: &mut FuzzyScratch,
    ) -> Option<i32> {
        let value_text = prop.search_value_text(view);
        let mut fields = [("", 0, MatchMode::Fuzzy); 8];
        fields[0] = (prop.label, 600, MatchMode::Fuzzy);
        fields[1] = (prop.key, 540, MatchMode::Fuzzy);
        fields[2] = (value_text.as_str(), 260, MatchMode::Fuzzy);
        fields[3] = (prop.section, 200, MatchMode::Substring);
        fields[4] = (prop.description, 160, MatchMode::Substring);
        let mut len = 5;
        for &tag in prop.tab.category_tags() {
            fields[len] = (tag, 220, MatchMode::CategoryPrefix);
            len += 1;
        }
        scratch.score_prepared_fields(&fields[..len])
    }

    fn matched_keybinds_ranked(
        keybinds: &KeybindRegistry,
        scratch: &mut FuzzyScratch,
    ) -> Vec<(i32, usize, KeybindAction)> {
        let mut hits: Vec<(i32, usize, KeybindAction)> = KeybindAction::ALL
            .into_iter()
            .enumerate()
            .filter_map(|(idx, action)| {
                Self::score_keybind_action(action, keybinds, scratch).map(|s| (s, idx, action))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hits
    }

    fn matched_props_ranked(
        tab: SettingsTab,
        view: &StageLiveConfig,
        scratch: &mut FuzzyScratch,
    ) -> Vec<(i32, usize, &'static Setting)> {
        let mut hits: Vec<(i32, usize, &'static Setting)> = Setting::for_tab(tab)
            .enumerate()
            .filter_map(|(idx, prop)| {
                Self::score_property(prop, view, scratch).map(|s| (s, idx, prop))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hits
    }

    /// Sync [`ScrollState`] bounds from exact [`settings_list_metrics`] and return the clamped
    /// [`SettingsModel`] ready for [`build_settings`].
    pub(super) fn sync_scroll_bounds(
        &mut self,
        viewport: (f32, f32),
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        theme: &ThemeTokens,
        config_path: Option<&Path>,
    ) -> (Rect2D, SettingsModel) {
        let rect = self.rect(viewport);
        let mut model = self.model(cfg, keybinds, config_path);
        let metrics = settings_list_metrics(&model, (rect.width, rect.height), theme);
        self.scroll
            .set_bounds(metrics.content_height, metrics.viewport_rect[3]);
        model.scroll_px = self.scroll.offset_px();
        self.last_metrics = metrics;
        (rect, model)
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
        let view = table::view(cfg, active_wm_mod);
        let query = self.search_query.as_str().trim();
        let searching = !query.is_empty();
        let total_searchable = SettingsTab::total_searchable_count();

        let (tabs, pane, active_title, active_subtitle, match_count) = if searching {
            let (kb_hits, color_hits, font_hits, geom_hits, behav_hits) = {
                let mut scratch = self.fuzzy_scratch.borrow_mut();
                scratch.prepare_query(query, QueryMode::Fuzzy, CaseMode::Insensitive);
                (
                    Self::matched_keybinds_ranked(keybinds, &mut scratch),
                    Self::matched_props_ranked(SettingsTab::Colors, &view, &mut scratch),
                    Self::matched_props_ranked(SettingsTab::Fonts, &view, &mut scratch),
                    Self::matched_props_ranked(SettingsTab::Geometry, &view, &mut scratch),
                    Self::matched_props_ranked(SettingsTab::Behavior, &view, &mut scratch),
                )
            };

            let tab_counts = [
                (SettingsTab::Keybindings, kb_hits.len()),
                (SettingsTab::Colors, color_hits.len()),
                (SettingsTab::Fonts, font_hits.len()),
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
                    Prop(SettingsTab, &'static Setting),
                }
                let mut combined: Vec<(i32, usize, RankedEntry)> = Vec::with_capacity(
                    kb_hits.len()
                        + color_hits.len()
                        + font_hits.len()
                        + geom_hits.len()
                        + behav_hits.len(),
                );
                let mut order = 0usize;
                for (score, _, action) in kb_hits {
                    combined.push((score, order, RankedEntry::Keybind(action)));
                    order += 1;
                }
                for (tab, hits) in [
                    (SettingsTab::Colors, color_hits),
                    (SettingsTab::Fonts, font_hits),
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
                            row: self.build_property_row(prop, &view, &defaults),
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
                            SettingsTab::Fonts => font_hits,
                            SettingsTab::Geometry => geom_hits,
                            SettingsTab::Behavior => behav_hits,
                            SettingsTab::Keybindings => Vec::new(),
                        };
                        let rows: Vec<SettingsPropertyRow> = hits
                            .into_iter()
                            .map(|(_, _, prop)| self.build_property_row(prop, &view, &defaults))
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
                    let rows: Vec<SettingsPropertyRow> = Setting::for_tab(tab)
                        .map(|prop| self.build_property_row(prop, &view, &defaults))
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

        let color_picker = self.color_picker.as_ref().and_then(|(key, hsv)| {
            let rgba = Setting::find(key)?.color_value(cfg)?.0;
            Some(glyph_ui::SettingsColorPickerModel {
                key: key.clone(),
                rgba,
                hsv: *hsv,
            })
        });

        SettingsModel {
            tabs,
            active_title,
            active_subtitle,
            search: SettingsSearchModel {
                query: self.search_query.as_str().to_owned(),
                focused: self.is_search_focused(),
                scope_all: self.search_scope_all,
                match_count,
                total_count: total_searchable,
            },
            pane,
            color_picker,
            scroll_px: self.scroll.offset_px(),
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
        let (rect, model) = self.sync_scroll_bounds(viewport, cfg, keybinds, theme, config_path);
        let dl = build_settings(&model, (rect.width, rect.height), theme);
        self.last_draw = Some(dl.clone());
        (rect, dl)
    }
}
