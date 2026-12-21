//! Keyboard, text and pointer input for the Settings window.

use super::*;

impl SettingsWindow {
    /// Sync live OS modifier state while recording; returns `true` when redraw is needed.
    pub fn handle_modifiers(&mut self, mods: Modifiers) -> bool {
        if !self.open {
            return false;
        }
        self.recorder
            .as_mut()
            .is_some_and(|rec| rec.on_modifiers_changed(mods))
    }

    /// Handle one keyboard press or release while Settings is open.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure keyboard handler mirrors winit KeyEvent parts for headless unit tests"
    )]
    pub fn handle_key_event(
        &mut self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        pressed: bool,
        mods: Modifiers,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> SettingsOutcome {
        if !self.open {
            return SettingsOutcome::Ignored;
        }

        // 1. Live keybinding recorder captures both press and release events.
        if let Some(rec) = self.recorder.as_mut() {
            match rec.on_key_event(code, logical, pressed) {
                RecorderStep::Ignored => return SettingsOutcome::Ignored,
                RecorderStep::Changed => return SettingsOutcome::Redraw,
                RecorderStep::Cancelled => {
                    self.recorder = None;
                    self.set_status("Recording cancelled", SettingsStatusTone::Muted);
                    return SettingsOutcome::Redraw;
                }
                RecorderStep::Committed(action, chord) => {
                    self.recorder = None;
                    return self.commit_recorded_chord(action, chord, cfg, keybinds);
                }
            }
        }

        if !pressed {
            return SettingsOutcome::Ignored;
        }

        // 2. Active inline text editor for color hex or numeric float values.
        if self.editing.is_some() {
            if code == Some(KeyCode::Escape) || matches!(logical, Key::Named(NamedKey::Escape)) {
                self.editing = None;
                self.set_status("Edit cancelled", SettingsStatusTone::Muted);
                return SettingsOutcome::Redraw;
            }
            if matches!(code, Some(KeyCode::Enter | KeyCode::NumpadEnter))
                || matches!(logical, Key::Named(NamedKey::Enter))
            {
                return self.commit_text_edit(cfg);
            }
            if code == Some(KeyCode::Backspace)
                || matches!(logical, Key::Named(NamedKey::Backspace))
            {
                if let Some(ed) = self.editing.as_mut() {
                    ed.buffer.pop();
                    ed.has_error = false;
                }
                return SettingsOutcome::Redraw;
            }
            if mods.ctrl && code == Some(KeyCode::KeyU) {
                if let Some(ed) = self.editing.as_mut() {
                    ed.buffer.clear();
                    ed.has_error = false;
                }
                return SettingsOutcome::Redraw;
            }
            if mods.ctrl || mods.alt || mods.super_key {
                return SettingsOutcome::Ignored;
            }
            if let Some(t) = crate::input::typed_text(logical, text) {
                return self.append_edit_text(&t);
            }
            return SettingsOutcome::Ignored;
        }

        // 3. Bare Escape cascade: clear non-empty search query first, then close Settings.
        if (code == Some(KeyCode::Escape) || matches!(logical, Key::Named(NamedKey::Escape)))
            && !mods.ctrl
            && !mods.alt
            && !mods.shift
            && !mods.super_key
        {
            if !self.search_query.is_empty() {
                self.search_query.clear();
                self.scroll.reset();
                self.search_scope_all = true;
                self.search_focused = true;
                return SettingsOutcome::Redraw;
            }
            self.close();
            return SettingsOutcome::Closed;
        }

        // 4. Fuzzy search input controls (Ctrl+F focus, Ctrl+U clear, Backspace, `/` focus, typing).
        if mods.ctrl && !mods.alt && !mods.super_key {
            if code == Some(KeyCode::KeyF) {
                self.search_focused = true;
                return SettingsOutcome::Redraw;
            }
            if code == Some(KeyCode::KeyU) {
                self.search_focused = true;
                if !self.search_query.is_empty() {
                    self.search_query.clear();
                    self.scroll.reset();
                    self.search_scope_all = true;
                }
                return SettingsOutcome::Redraw;
            }
            return SettingsOutcome::Ignored;
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return SettingsOutcome::Ignored;
        }
        if !mods.shift {
            let page_px = (self.last_metrics.viewport_rect[3] - 48.0).max(SETTINGS_WHEEL_STEP_PX);
            let now = std::time::Instant::now();
            if code == Some(KeyCode::PageDown) || matches!(logical, Key::Named(NamedKey::PageDown))
            {
                let lines = page_px / self.scroll.config().line_height_px.max(1.0);
                return if self.scroll.on_line_delta(lines, now) {
                    SettingsOutcome::Redraw
                } else {
                    SettingsOutcome::Ignored
                };
            }
            if code == Some(KeyCode::PageUp) || matches!(logical, Key::Named(NamedKey::PageUp)) {
                let lines = page_px / self.scroll.config().line_height_px.max(1.0);
                return if self.scroll.on_line_delta(-lines, now) {
                    SettingsOutcome::Redraw
                } else {
                    SettingsOutcome::Ignored
                };
            }
            if code == Some(KeyCode::Home) || matches!(logical, Key::Named(NamedKey::Home)) {
                return if self.scroll.set_offset_px(0.0) {
                    SettingsOutcome::Redraw
                } else {
                    SettingsOutcome::Ignored
                };
            }
            if code == Some(KeyCode::End) || matches!(logical, Key::Named(NamedKey::End)) {
                let max = self.scroll.max_scroll_px();
                return if self.scroll.set_offset_px(max) {
                    SettingsOutcome::Redraw
                } else {
                    SettingsOutcome::Ignored
                };
            }
        }
        if code == Some(KeyCode::Backspace) || matches!(logical, Key::Named(NamedKey::Backspace)) {
            let mut changed = !self.search_focused;
            self.search_focused = true;
            if self.search_query.pop().is_some() {
                self.scroll.reset();
                if self.search_query.trim().is_empty() {
                    self.search_scope_all = true;
                }
                changed = true;
            }
            return if changed {
                SettingsOutcome::Redraw
            } else {
                SettingsOutcome::Ignored
            };
        }
        if let Some(t) = crate::input::typed_text(logical, text) {
            if t == "/" && !self.search_focused {
                self.search_focused = true;
                return SettingsOutcome::Redraw;
            }
            return self.append_search_text(&t);
        }

        SettingsOutcome::Ignored
    }

    /// Append committed IME text into the active property editor or fuzzy search box.
    pub fn handle_text(&mut self, text: &str) -> SettingsOutcome {
        if !self.open || self.is_recording() {
            return SettingsOutcome::Ignored;
        }
        if self.is_editing_text() {
            return self.append_edit_text(text);
        }
        self.append_search_text(text)
    }

    fn append_search_text(&mut self, text: &str) -> SettingsOutcome {
        let mut added = false;
        let mut char_count = self.search_query.chars().count();
        for ch in text.chars() {
            if ch.is_control() || char_count >= MAX_SEARCH_QUERY_CHARS {
                continue;
            }
            self.search_query.push(ch);
            char_count += 1;
            added = true;
        }
        if added {
            self.search_focused = true;
            self.scroll.reset();
            SettingsOutcome::Redraw
        } else {
            SettingsOutcome::Ignored
        }
    }

    fn append_edit_text(&mut self, text: &str) -> SettingsOutcome {
        let Some(ed) = self.editing.as_mut() else {
            return SettingsOutcome::Ignored;
        };
        let mut added = false;
        for ch in text.chars() {
            if ch.is_control() || ed.buffer.len() >= 32 {
                continue;
            }
            let allowed = ed.prop.accepts_edit_char(ch);
            if allowed {
                ed.buffer.push(ch);
                ed.has_error = false;
                added = true;
            }
        }
        if added {
            SettingsOutcome::Redraw
        } else {
            SettingsOutcome::Ignored
        }
    }

    fn commit_text_edit(&mut self, cfg: &StageLiveConfig) -> SettingsOutcome {
        let Some(ed) = self.editing.clone() else {
            return SettingsOutcome::Ignored;
        };
        let mut next = cfg.clone();
        match ed.prop.apply_text(&mut next, &ed.buffer) {
            Ok(()) => {
                self.editing = None;
                self.sync_color_picker_hsv(&next);
                self.dirty = true;
                self.set_status(
                    format!("Updated {} (click Save to persist)", ed.prop.label),
                    SettingsStatusTone::Muted,
                );
                SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                }
            }
            Err(err) => {
                if let Some(cur) = self.editing.as_mut() {
                    cur.has_error = true;
                }
                self.set_status(err, SettingsStatusTone::Error);
                SettingsOutcome::Redraw
            }
        }
    }

    fn commit_recorded_chord(
        &mut self,
        action: KeybindAction,
        chord: KeyChord,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> SettingsOutcome {
        let mut next = cfg.clone();
        next.keybinds.set_for(action, chord, keybinds.wm_mod());
        let conflicts = keybinds.actions_bound_to(chord, Some(action));
        self.dirty = true;
        if conflicts.is_empty() {
            self.set_status(
                format!("Bound {} -> {}", action.label(), chord.format_display()),
                SettingsStatusTone::Success,
            );
        } else {
            let names = conflicts
                .into_iter()
                .map(KeybindAction::label)
                .collect::<Vec<_>>()
                .join(", ");
            self.set_status(
                format!(
                    "Bound {} -> {} (conflicts with {names})",
                    action.label(),
                    chord.format_display()
                ),
                SettingsStatusTone::Error,
            );
        }
        SettingsOutcome::ApplyConfig {
            next: Box::new(next),
            persist: false,
            clear_cli_wm_mod: false,
        }
    }

    /// Handle a mouse button press at output-local `pt`.
    /// Returns `(consumed, outcome)` where `consumed == true` prevents leaking to surfaces below.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer handler builds/hit-tests settings draw list deterministically"
    )]
    pub fn handle_mouse_press(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        button: MouseButton,
        mods: Modifiers,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        theme: &ThemeTokens,
        config_path: Option<&Path>,
    ) -> (bool, SettingsOutcome) {
        if !self.open {
            return (false, SettingsOutcome::Ignored);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            // Clicking outside Settings cancels active recording, commits active inline edit,
            // and yields search cursor highlight without blocking clicks on windows behind.
            let mut changed = false;
            if self.search_focused {
                self.search_focused = false;
                changed = true;
            }
            if self.recorder.take().is_some() {
                self.set_status("Recording cancelled", SettingsStatusTone::Muted);
                changed = true;
            }
            if self.editing.is_some() {
                let outcome = self.commit_text_edit(cfg);
                return (false, outcome);
            }
            return (
                false,
                if changed {
                    SettingsOutcome::Redraw
                } else {
                    SettingsOutcome::Ignored
                },
            );
        }

        if !self.captured_buttons.contains(&button) {
            self.captured_buttons.push(button);
        }
        if button != MouseButton::Left {
            return (true, SettingsOutcome::Ignored);
        }

        if self.last_draw.is_none() {
            let _ = self.build_draw_list(viewport, cfg, keybinds, theme, config_path);
        }
        let hit_id = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x - rect.x, pt.y - rect.y).map(str::to_owned));
        let Some(hit) = hit_id else {
            // Clicking empty card space commits any active text edit.
            if self.editing.is_some() {
                return (true, self.commit_text_edit(cfg));
            }
            return (true, SettingsOutcome::Ignored);
        };

        let outcome = self.handle_hit(&hit, pt, rect, mods, cfg, keybinds);
        (true, outcome)
    }

    fn handle_hit(
        &mut self,
        hit: &str,
        pt: Vec2,
        rect: Rect2D,
        mods: Modifiers,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> SettingsOutcome {
        if hit == "settings:close" {
            self.close_from_pointer();
            return SettingsOutcome::Closed;
        }
        if hit == "settings:header" {
            self.origin = Some(Vec2::new(rect.x, rect.y));
            self.drag_offset = Some(Vec2::new(pt.x - rect.x, pt.y - rect.y));
            return SettingsOutcome::Redraw;
        }
        self.handle_search_hit(hit, cfg)
            .or_else(|| self.handle_tab_hit(hit))
            .or_else(|| self.handle_keybind_hit(hit, mods, cfg, keybinds))
            .or_else(|| self.handle_color_hit(hit, pt, rect, cfg))
            .or_else(|| self.handle_property_hit(hit, cfg, keybinds))
            .or_else(|| self.handle_footer_hit(hit, cfg))
            .unwrap_or(SettingsOutcome::Ignored)
    }

    fn handle_color_hit(
        &mut self,
        hit: &str,
        pt: Vec2,
        win_rect: Rect2D,
        cfg: &StageLiveConfig,
    ) -> Option<SettingsOutcome> {
        if let Some(prop_key) = hit.strip_prefix("settings:prop:picker:") {
            let prop = Setting::find(prop_key)?;
            let rgba = prop.color_value(cfg)?.0;
            self.recorder = None;
            self.editing = None;
            self.dragging_color = None;
            if self
                .color_picker
                .as_ref()
                .is_some_and(|(k, _)| k == prop_key)
            {
                self.color_picker = None;
            } else {
                let hsv = super::rgb_to_hsv(rgba[0], rgba[1], rgba[2]);
                self.color_picker = Some((prop_key.to_owned(), hsv));
            }
            return Some(SettingsOutcome::Redraw);
        }
        let rest = hit.strip_prefix("settings:color:")?;
        if let Some((prop_key, hex)) = rest.split_once(":swatch:") {
            let prop = Setting::find(prop_key)?;
            let prev = prop.color_value(cfg)?.0;
            if hex.len() != 6 {
                return Some(SettingsOutcome::Ignored);
            }
            let b = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
            let (Some(r), Some(g), Some(bl)) = (b(0), b(2), b(4)) else {
                return Some(SettingsOutcome::Ignored);
            };
            let rgb = [r as f32 / 255.0, g as f32 / 255.0, bl as f32 / 255.0];
            let mut next = cfg.clone();
            prop.set_color(
                &mut next,
                glyph_ui::Color([rgb[0], rgb[1], rgb[2], prev[3]]),
            );
            self.color_picker = Some((
                prop_key.to_owned(),
                super::rgb_to_hsv(rgb[0], rgb[1], rgb[2]),
            ));
            self.editing = None;
            self.recorder = None;
            self.dirty = true;
            self.set_status(
                format!("Updated {} (click Save to persist)", prop.label),
                SettingsStatusTone::Muted,
            );
            return Some(SettingsOutcome::ApplyConfig {
                next: Box::new(next),
                persist: false,
                clear_cli_wm_mod: false,
            });
        }
        let (prop_key, ch_str) = rest.rsplit_once(':')?;
        let ch = match ch_str {
            "h" => 'h',
            "s" => 's',
            "v" => 'v',
            "a" => 'a',
            _ => return Some(SettingsOutcome::Ignored),
        };
        let local_rect = self
            .last_draw
            .as_ref()?
            .hit_boxes
            .iter()
            .rev()
            .find(|hb| hb.id == hit)?
            .rect;
        let screen_rect = [
            win_rect.x + local_rect[0],
            win_rect.y + local_rect[1],
            local_rect[2],
            local_rect[3],
        ];
        self.dragging_color = Some((prop_key.to_owned(), ch, screen_rect));
        self.apply_color_slider(prop_key, ch, screen_rect, pt.x, cfg)
    }

    fn sync_color_picker_hsv(&mut self, cfg: &StageLiveConfig) {
        if let Some((key, hsv)) = self.color_picker.as_mut() {
            if let Some(rgba) = Setting::find(key).and_then(|s| s.color_value(cfg)) {
                *hsv = super::rgb_to_hsv(rgba.0[0], rgba.0[1], rgba.0[2]);
            }
        }
    }

    fn apply_color_slider(
        &mut self,
        prop_key: &str,
        ch: char,
        slider_rect: [f32; 4],
        mouse_x: f32,
        cfg: &StageLiveConfig,
    ) -> Option<SettingsOutcome> {
        let prop = Setting::find(prop_key)?;
        let prev = prop.color_value(cfg)?.0;
        let t = if slider_rect[2] > 1.0 {
            ((mouse_x - slider_rect[0]) / slider_rect[2]).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut hsv = self
            .color_picker
            .as_ref()
            .filter(|(k, _)| k == prop_key)
            .map_or_else(|| super::rgb_to_hsv(prev[0], prev[1], prev[2]), |(_, h)| *h);
        let mut alpha = prev[3];
        match ch {
            'h' => hsv[0] = t * 360.0,
            's' => hsv[1] = t,
            'v' => hsv[2] = t,
            'a' => alpha = t,
            _ => return None,
        }
        let rgb = super::hsv_to_rgb(hsv[0], hsv[1], hsv[2]);
        self.color_picker = Some((prop_key.to_owned(), hsv));
        self.editing = None;
        self.recorder = None;
        let mut next = cfg.clone();
        prop.set_color(&mut next, glyph_ui::Color([rgb[0], rgb[1], rgb[2], alpha]));
        self.dirty = true;
        self.set_status(
            format!("Updated {} (click Save to persist)", prop.label),
            SettingsStatusTone::Muted,
        );
        Some(SettingsOutcome::ApplyConfig {
            next: Box::new(next),
            persist: false,
            clear_cli_wm_mod: false,
        })
    }

    /// Continue an active color picker slider drag, returning an immediate live config update.
    pub fn handle_color_drag(
        &mut self,
        pt: Vec2,
        _viewport: (f32, f32),
        cfg: &StageLiveConfig,
    ) -> Option<SettingsOutcome> {
        if !self.open {
            self.dragging_color = None;
            return None;
        }
        let (prop_key, ch, slider_rect) = self.dragging_color.clone()?;
        self.apply_color_slider(&prop_key, ch, slider_rect, pt.x, cfg)
    }

    /// The search field: focus, clear, widen to all tabs.
    fn handle_search_hit(&mut self, hit: &str, cfg: &StageLiveConfig) -> Option<SettingsOutcome> {
        if hit == "settings:search:input" {
            self.recorder = None;
            self.search_focused = true;
            if self.editing.is_some() {
                return Some(self.commit_text_edit(cfg));
            }
            return Some(SettingsOutcome::Redraw);
        }
        if hit == "settings:search:clear" {
            self.search_query.clear();
            self.scroll.reset();
            self.search_scope_all = true;
            self.search_focused = true;
            self.recorder = None;
            self.editing = None;
            return Some(SettingsOutcome::Redraw);
        }
        if hit == "settings:search:scope_all" {
            self.search_scope_all = true;
            self.scroll.reset();
            self.search_focused = true;
            self.recorder = None;
            self.editing = None;
            return Some(SettingsOutcome::Redraw);
        }
        None
    }

    /// A tab click; with a search query it narrows or widens the search instead.
    fn handle_tab_hit(&mut self, hit: &str) -> Option<SettingsOutcome> {
        if let Some(tab_id) = hit.strip_prefix("settings:tab:") {
            if let Some(tab) = SettingsTab::parse(tab_id) {
                if self.has_search_query() {
                    if !self.search_scope_all && self.tab == tab {
                        self.search_scope_all = true;
                    } else {
                        self.tab = tab;
                        self.search_scope_all = false;
                    }
                    self.scroll.reset();
                    self.recorder = None;
                    self.editing = None;
                    return Some(SettingsOutcome::Redraw);
                }
                if self.tab != tab {
                    self.tab = tab;
                    self.scroll.reset();
                    self.recorder = None;
                    self.editing = None;
                    return Some(SettingsOutcome::Redraw);
                }
            }
            return Some(SettingsOutcome::Ignored);
        }
        None
    }

    fn handle_keybind_hit(
        &mut self,
        hit: &str,
        mods: Modifiers,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> Option<SettingsOutcome> {
        if hit == "settings:kb:cancel" {
            if self.recorder.take().is_some() {
                self.set_status("Recording cancelled", SettingsStatusTone::Muted);
                return Some(SettingsOutcome::Redraw);
            }
            return Some(SettingsOutcome::Ignored);
        }
        if hit == "settings:kb:confirm" {
            if let Some(rec) = self.recorder.take() {
                if let Some(chord) = rec.captured() {
                    return Some(self.commit_recorded_chord(rec.target(), chord, cfg, keybinds));
                }
            }
            return Some(SettingsOutcome::Ignored);
        }
        if hit == "settings:kb:unbind" {
            if let Some(rec) = self.recorder.take() {
                let action = rec.target();
                let mut next = cfg.clone();
                next.keybinds.unbind(action, keybinds.wm_mod());
                self.dirty = true;
                self.set_status(
                    format!("Unbound {} (click Save to persist)", action.label()),
                    SettingsStatusTone::Muted,
                );
                return Some(SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                });
            }
            return Some(SettingsOutcome::Ignored);
        }
        if let Some(action_id) = hit.strip_prefix("settings:kb:rec:") {
            if let Some(action) = KeybindAction::from_id(action_id) {
                self.editing = None;
                self.recorder = Some(LiveKeyRecorder::start(action, mods));
                self.set_status(
                    format!(
                        "Recording {} — hold modifiers and press a key (Esc to cancel)",
                        action.label()
                    ),
                    SettingsStatusTone::Muted,
                );
                return Some(SettingsOutcome::Redraw);
            }
            return Some(SettingsOutcome::Ignored);
        }
        if let Some(action_id) = hit.strip_prefix("settings:kb:reset:") {
            if let Some(action) = KeybindAction::from_id(action_id) {
                self.recorder = None;
                self.editing = None;
                let mut next = cfg.clone();
                next.keybinds.reset_action(action);
                self.dirty = true;
                self.set_status(
                    format!("Reset {} to default", action.label()),
                    SettingsStatusTone::Muted,
                );
                return Some(SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                });
            }
            return Some(SettingsOutcome::Ignored);
        }
        None
    }

    fn handle_property_hit(
        &mut self,
        hit: &str,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> Option<SettingsOutcome> {
        if let Some(prop_key) = hit.strip_prefix("settings:prop:edit:") {
            if let Some(prop) = Setting::find(prop_key) {
                if self
                    .editing
                    .as_ref()
                    .is_some_and(|e| std::ptr::eq(e.prop, prop))
                {
                    return Some(SettingsOutcome::Ignored);
                }
                if let Some(initial) = prop.initial_edit_text(cfg) {
                    self.recorder = None;
                    self.editing = Some(TextEditState {
                        prop,
                        buffer: initial,
                        has_error: false,
                    });
                    self.set_status(
                        format!(
                            "Editing {} — press Enter to apply, Esc to cancel",
                            prop.label
                        ),
                        SettingsStatusTone::Muted,
                    );
                    return Some(SettingsOutcome::Redraw);
                }
            }
            return Some(SettingsOutcome::Ignored);
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:toggle:") {
            if let Some(prop) = Setting::find(prop_key) {
                self.recorder = None;
                self.editing = None;
                let mut next = cfg.clone();
                if prop.toggle(&mut next) {
                    self.dirty = true;
                    self.set_status(
                        format!("Updated {} (click Save to persist)", prop.label),
                        SettingsStatusTone::Muted,
                    );
                    return Some(SettingsOutcome::ApplyConfig {
                        next: Box::new(next),
                        persist: false,
                        clear_cli_wm_mod: false,
                    });
                }
            }
            return Some(SettingsOutcome::Ignored);
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:prev:") {
            return Some(self.handle_enum_click(prop_key, false, cfg, keybinds.wm_mod()));
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:next:") {
            return Some(self.handle_enum_click(prop_key, true, cfg, keybinds.wm_mod()));
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:dec:") {
            return Some(self.handle_step_click(prop_key, -1.0, cfg));
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:inc:") {
            return Some(self.handle_step_click(prop_key, 1.0, cfg));
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:reset:") {
            if let Some(prop) = Setting::find(prop_key) {
                self.recorder = None;
                self.editing = None;
                let mut next = cfg.clone();
                let defaults = StageLiveConfig::default();
                prop.reset(&mut next, &defaults);
                self.sync_color_picker_hsv(&next);
                self.dirty = true;
                self.set_status(
                    format!("Reset {} to default", prop.label),
                    SettingsStatusTone::Muted,
                );
                return Some(SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: prop.key == WM_MOD_KEY,
                });
            }
            return Some(SettingsOutcome::Ignored);
        }
        None
    }

    /// Footer actions: reset tab, reset all, save.
    fn handle_footer_hit(&mut self, hit: &str, cfg: &StageLiveConfig) -> Option<SettingsOutcome> {
        if hit == "settings:reset_tab" {
            self.recorder = None;
            self.editing = None;
            let mut next = cfg.clone();
            let defaults = StageLiveConfig::default();
            match self.tab {
                SettingsTab::Keybindings => next.keybinds.reset_all(),
                tab => {
                    for prop in Setting::for_tab(tab) {
                        prop.reset(&mut next, &defaults);
                    }
                }
            }
            self.sync_color_picker_hsv(&next);
            self.dirty = true;
            self.set_status(
                format!(
                    "Reset {} to defaults (click Save to persist)",
                    self.tab.title()
                ),
                SettingsStatusTone::Muted,
            );
            return Some(SettingsOutcome::ApplyConfig {
                next: Box::new(next),
                persist: false,
                clear_cli_wm_mod: self.tab == SettingsTab::Behavior,
            });
        }
        if hit == "settings:reset_all" {
            let next = StageLiveConfig::default();
            self.recorder = None;
            self.editing = None;
            self.sync_color_picker_hsv(&next);
            self.dirty = true;
            self.set_status(
                "Reset all settings & keybindings to defaults (click Save to persist)",
                SettingsStatusTone::Muted,
            );
            return Some(SettingsOutcome::ApplyConfig {
                next: Box::new(next),
                persist: false,
                clear_cli_wm_mod: true,
            });
        }
        if hit == "settings:save" {
            self.recorder = None;
            let mut to_save = cfg.clone();
            if let Some(ed) = self.editing.clone() {
                if let Err(err) = ed.prop.apply_text(&mut to_save, &ed.buffer) {
                    if let Some(cur) = self.editing.as_mut() {
                        cur.has_error = true;
                    }
                    self.set_status(err, SettingsStatusTone::Error);
                    return Some(SettingsOutcome::Redraw);
                }
                self.editing = None;
                self.sync_color_picker_hsv(&to_save);
            }
            return Some(SettingsOutcome::ApplyConfig {
                next: Box::new(to_save),
                persist: true,
                clear_cli_wm_mod: false,
            });
        }
        None
    }

    fn handle_enum_click(
        &mut self,
        prop_key: &str,
        forward: bool,
        cfg: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> SettingsOutcome {
        let Some(prop) = Setting::find(prop_key) else {
            return SettingsOutcome::Ignored;
        };
        self.recorder = None;
        self.editing = None;
        let mut next = cfg.clone();
        if prop.cycle(&table::view(cfg, active_wm_mod), &mut next, forward) {
            self.sync_color_picker_hsv(&next);
            self.dirty = true;
            self.set_status(
                format!("Updated {} (click Save to persist)", prop.label),
                SettingsStatusTone::Muted,
            );
            return SettingsOutcome::ApplyConfig {
                next: Box::new(next),
                persist: false,
                clear_cli_wm_mod: prop.key == WM_MOD_KEY,
            };
        }
        SettingsOutcome::Ignored
    }

    fn handle_step_click(
        &mut self,
        prop_key: &str,
        dir: f32,
        cfg: &StageLiveConfig,
    ) -> SettingsOutcome {
        let Some(prop) = Setting::find(prop_key) else {
            return SettingsOutcome::Ignored;
        };
        self.recorder = None;
        self.editing = None;
        let mut next = cfg.clone();
        match prop.step(&mut next, dir) {
            Ok(true) => {
                self.dirty = true;
                self.set_status(
                    format!("Updated {} (click Save to persist)", prop.label),
                    SettingsStatusTone::Muted,
                );
                SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                }
            }
            Ok(false) => SettingsOutcome::Ignored,
            Err(err) => {
                self.set_status(err, SettingsStatusTone::Error);
                SettingsOutcome::Redraw
            }
        }
    }

    /// Handle cursor motion while Settings is open.
    /// Returns `(consumed, cursor_icon, needs_redraw)`.
    pub fn handle_mouse_move(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
    ) -> (bool, CursorIcon, bool) {
        if !self.open {
            return (false, CursorIcon::Default, false);
        }
        if let Some(offset) = self.drag_offset {
            let rect = self.rect(viewport);
            let max_x = (viewport.0 - rect.width).max(0.0);
            let max_y = (viewport.1 - rect.height).max(0.0);
            let next_pos = Vec2::new(
                (pt.x - offset.x).clamp(0.0, max_x),
                (pt.y - offset.y).clamp(0.0, max_y),
            );
            let changed = self
                .origin
                .is_none_or(|old| (old - next_pos).length() > 0.1);
            self.origin = Some(next_pos);
            return (true, CursorIcon::Grabbing, changed);
        }
        if !self.captured_buttons.is_empty() {
            return (true, CursorIcon::Default, false);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            return (false, CursorIcon::Default, false);
        }
        let hit = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x - rect.x, pt.y - rect.y));
        let cursor = match hit {
            Some("settings:header") => CursorIcon::Grab,
            Some("settings:search:input") => CursorIcon::Text,
            _ => CursorIcon::Default,
        };
        (true, cursor, false)
    }

    /// Handle mouse button release; returns `true` when Settings consumed the release
    /// (including non-left presses inside Settings and the matching button-up right after clicking
    /// `settings:close`).
    pub fn handle_mouse_release(&mut self, button: MouseButton) -> bool {
        let mut consumed = false;
        if let Some(pos) = self.captured_buttons.iter().position(|&b| b == button) {
            self.captured_buttons.swap_remove(pos);
            consumed = true;
        }
        if button == MouseButton::Left && self.drag_offset.take().is_some() {
            consumed = true;
        }
        if button == MouseButton::Left && self.dragging_color.take().is_some() {
            consumed = true;
        }
        if !self.open && self.captured_buttons.is_empty() {
            self.drag_offset = None;
        }
        consumed
    }

    /// Handle scroll wheel inside the Settings window; returns `(consumed, needs_redraw)`.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure wheel handler syncs viewport metrics and applies exact pixel or line scroll"
    )]
    pub fn handle_scroll(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        wheel: VerticalWheel,
        now: std::time::Instant,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        theme: &ThemeTokens,
    ) -> (bool, bool) {
        if !self.open {
            return (false, false);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            return (false, false);
        }
        let _ = self.sync_scroll_bounds(viewport, cfg, keybinds, theme, None);
        let moved = wheel.apply(&mut self.scroll, now);
        (true, moved)
    }
}
