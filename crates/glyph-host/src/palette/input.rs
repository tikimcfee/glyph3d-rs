//! Keyboard navigation, caret movement, and query text editing for [`CommandPalette`].

use glyph_port::SurfaceInput;

use super::catalog::PaletteScope;
use super::controller::{CommandPalette, PaletteOutcome};

/// The scope a `Digit1`..`Digit7` (or numpad, or `1`..`7`) key jumps to.
fn digit_scope(key: &str, code: Option<&str>) -> Option<PaletteScope> {
    let digit = code
        .and_then(|c| c.strip_prefix("Digit").or_else(|| c.strip_prefix("Numpad")))
        .and_then(|d| d.parse::<usize>().ok())
        .or_else(|| key.parse::<usize>().ok())?;
    PaletteScope::nth(digit)
}

impl CommandPalette {
    /// Current palette query text (for Copy/Cut).
    #[must_use]
    pub fn query_text(&self) -> &str {
        self.query.as_str()
    }

    /// Current character-index caret inside `query`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn query_cursor(&self) -> usize {
        self.query.cursor_chars()
    }

    /// Clear the palette query text (returns `Updated` if non-empty).
    pub fn clear_query(&mut self) -> PaletteOutcome {
        if !self.open || !self.query.clear() {
            return PaletteOutcome::Ignored;
        }
        self.reset_query_navigation();
        PaletteOutcome::Updated
    }

    /// Insert committed IME/composed or pasted text at the current cursor position while open.
    pub fn handle_text(&mut self, text: &str) -> PaletteOutcome {
        if !self.open || !self.query.insert_str(text) {
            return PaletteOutcome::Ignored;
        }
        self.reset_query_navigation();
        PaletteOutcome::Updated
    }

    fn delete_prev_word(&mut self) -> bool {
        if !self.query.delete_prev_word() {
            return false;
        }
        self.reset_query_navigation();
        true
    }

    fn page_step(&self) -> usize {
        let vh = self.scroll.viewport_height();
        if vh > 0.0 {
            (vh / 34.0).floor().max(1.0) as usize
        } else {
            8
        }
    }

    fn move_selection(&mut self, count: usize, next: usize) -> PaletteOutcome {
        if self.prompt.is_some() {
            self.selected = 0;
            return PaletteOutcome::Ignored;
        }
        if count > 0 {
            self.selected = next.min(count - 1);
            self.hover.clear_hover();
            let _ = self.ensure_selected_visible(true);
        }
        PaletteOutcome::Updated
    }

    /// Handle one key event while open:
    /// - Selection: `Up`/`Down`, `Ctrl+N`/`Ctrl+P`, `Ctrl+J`/`Ctrl+K` (wrap-around), `PageUp`/`PageDown`
    /// - Scopes: `Tab` / `Shift+Tab` walk the scope row, `Alt+1`..`Alt+7` or `Ctrl+1`..`Ctrl+7`
    ///   jump to one (not in the rename prompt)
    /// - Cursor & editing: `Left`/`Right`/`Home`/`End`, `Backspace`, `Delete`, `Ctrl+U`, `Ctrl+W`, typing
    /// - Actions: `Enter` runs, `Escape` closes
    pub fn handle_key(&mut self, input: &SurfaceInput) -> PaletteOutcome {
        if !self.open {
            return PaletteOutcome::Ignored;
        }
        let SurfaceInput::Key {
            key,
            code,
            text,
            pressed,
            mods,
            ..
        } = input
        else {
            return PaletteOutcome::Ignored;
        };
        if !pressed {
            return PaletteOutcome::Ignored;
        }
        let named = |name: &str| key == name || code.as_deref() == Some(name);
        let ctrl_only = mods.ctrl && !mods.alt && !mods.super_key && !mods.shift;
        let letter = |ch: &str, keycode: &str| {
            key.eq_ignore_ascii_case(ch) || code.as_deref() == Some(keycode)
        };

        if named("Escape") {
            self.close();
            return PaletteOutcome::Closed;
        }
        if named("Enter") || named("NumpadEnter") {
            return self.execute_selected();
        }

        // Scopes: `Tab` / `Shift+Tab` from the one shown; `Alt+<n>` / `Ctrl+<n>` straight to one.
        let no_other_mods = !mods.ctrl && !mods.alt && !mods.super_key;
        if named("Tab") && no_other_mods {
            let shown = self.effective_scope();
            return self.set_scope(if mods.shift {
                shown.prev()
            } else {
                shown.next()
            });
        }
        if (mods.alt != mods.ctrl) && !mods.super_key && !mods.shift {
            if let Some(scope) = digit_scope(key, code.as_deref()) {
                return self.set_scope(scope);
            }
        }

        let count = self.resolve_view().rows.len();

        // Selection navigation (`Up`/`Down`, `Ctrl+N`/`Ctrl+P`, `Ctrl+J`/`Ctrl+K`, `PageUp`/`PageDown`).
        if named("ArrowDown") || (ctrl_only && (letter("n", "KeyN") || letter("j", "KeyJ"))) {
            let next = if count > 0 {
                (self.selected.min(count - 1) + 1) % count
            } else {
                0
            };
            return self.move_selection(count, next);
        }
        if named("ArrowUp") || (ctrl_only && (letter("p", "KeyP") || letter("k", "KeyK"))) {
            let next = if count > 0 {
                let cur = self.selected.min(count - 1);
                if cur == 0 {
                    count - 1
                } else {
                    cur - 1
                }
            } else {
                0
            };
            return self.move_selection(count, next);
        }
        if named("PageDown") {
            let next = if count > 0 {
                (self.selected.min(count - 1) + self.page_step()).min(count - 1)
            } else {
                0
            };
            return self.move_selection(count, next);
        }
        if named("PageUp") {
            let next = if count > 0 {
                self.selected
                    .min(count - 1)
                    .saturating_sub(self.page_step())
            } else {
                0
            };
            return self.move_selection(count, next);
        }

        // Line-editing Ctrl chords (`Ctrl+U` clear query, `Ctrl+W` delete previous word).
        if ctrl_only && letter("u", "KeyU") {
            return self.clear_query();
        }
        if ctrl_only && letter("w", "KeyW") {
            return if self.delete_prev_word() {
                PaletteOutcome::Updated
            } else {
                PaletteOutcome::Ignored
            };
        }

        // Query caret movement (`Left`/`Right`/`Home`/`End`).
        if named("ArrowLeft") {
            return if self.query.move_left() {
                PaletteOutcome::Updated
            } else {
                PaletteOutcome::Ignored
            };
        }
        if named("ArrowRight") {
            return if self.query.move_right() {
                PaletteOutcome::Updated
            } else {
                PaletteOutcome::Ignored
            };
        }
        if named("Home") {
            return if self.query.move_home() {
                PaletteOutcome::Updated
            } else {
                PaletteOutcome::Ignored
            };
        }
        if named("End") {
            return if self.query.move_end() {
                PaletteOutcome::Updated
            } else {
                PaletteOutcome::Ignored
            };
        }

        // `Backspace` and `Delete` around `query` caret.
        if named("Backspace") {
            if self.query.backspace() {
                self.reset_query_navigation();
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }
        if named("Delete") {
            if self.query.delete_forward() {
                self.reset_query_navigation();
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }

        if mods.ctrl || mods.alt || mods.super_key {
            return PaletteOutcome::Ignored;
        }
        match text.as_deref() {
            Some(t) if !t.is_empty() && !t.chars().any(char::is_control) => self.handle_text(t),
            _ => PaletteOutcome::Ignored,
        }
    }
}
