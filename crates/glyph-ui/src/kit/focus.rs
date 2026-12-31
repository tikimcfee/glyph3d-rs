//! Pure focus state machine (`FocusManager`), keyboard input types (`KeyInput`), and AltGr/IME
//! safe single-line text editing helpers (zero `winit` dependency).

pub use crate::surface::KeyMods;
use crate::text_input::TextInputState;

/// Canonical non-character named keys normalized from W3C `KeyboardEvent.key` strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NamedKey {
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Space,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
}

/// Logical key payload independent of any OS windowing library.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LogicalKey {
    Named(NamedKey),
    Character(String),
    Other,
}

/// Normalized keyboard press delivered to `GlyphApp::on_key` and [`translate_text_edit_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInput {
    pub logical_key: LogicalKey,
    pub text: Option<String>,
    pub mods: KeyMods,
}

impl KeyInput {
    /// Translate a Layer-1 `SurfaceEvent::Key` payload (W3C `KeyboardEvent.key` string + optional
    /// per-keystroke text + [`KeyMods`]) into a [`KeyInput`].
    #[must_use]
    pub fn from_surface_key(key: &str, text: Option<String>, mods: KeyMods) -> Self {
        let logical_key = match key {
            "Enter" => LogicalKey::Named(NamedKey::Enter),
            "Escape" | "Esc" => LogicalKey::Named(NamedKey::Escape),
            "Tab" => LogicalKey::Named(NamedKey::Tab),
            "Backspace" => LogicalKey::Named(NamedKey::Backspace),
            "Delete" | "Del" => LogicalKey::Named(NamedKey::Delete),
            " " | "Space" | "Spacebar" => LogicalKey::Named(NamedKey::Space),
            "ArrowUp" | "Up" => LogicalKey::Named(NamedKey::ArrowUp),
            "ArrowDown" | "Down" => LogicalKey::Named(NamedKey::ArrowDown),
            "ArrowLeft" | "Left" => LogicalKey::Named(NamedKey::ArrowLeft),
            "ArrowRight" | "Right" => LogicalKey::Named(NamedKey::ArrowRight),
            "Home" => LogicalKey::Named(NamedKey::Home),
            "End" => LogicalKey::Named(NamedKey::End),
            "PageUp" => LogicalKey::Named(NamedKey::PageUp),
            "PageDown" => LogicalKey::Named(NamedKey::PageDown),
            s if !s.is_empty() && s.chars().count() == 1 && !s.chars().all(char::is_control) => {
                LogicalKey::Character(s.to_owned())
            }
            _ => LogicalKey::Other,
        };
        let resolved_text = match text {
            Some(t) if !t.is_empty() => Some(t),
            _ if !mods.primary() && logical_key == LogicalKey::Named(NamedKey::Space) => {
                Some(" ".to_owned())
            }
            _ => None,
        };
        Self {
            logical_key,
            text: resolved_text,
            mods,
        }
    }
}

/// Result of handling a keyboard press in `GlyphApp::on_key`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    Ignored,
    Handled,
    Quit,
}

/// Standard single-line text editing action for [`TextInputState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextEditAction {
    Backspace,
    Delete,
    DeleteWord,
    Left,
    Right,
    Home,
    End,
    Insert(String),
}

/// Translate a pressed [`KeyInput`] into a [`TextEditAction`] when a text input has focus.
///
/// Leaves `Escape`, `Enter`, and `Tab` to the caller so apps control submit, cancel, and tab
/// cycling directly. AltGr / macOS Option safe: accepts printable non-control `key.text` whenever
/// `!key.mods.primary()` OR when Windows AltGr arrives as `ctrl && alt && !super_key` with
/// printable text, and supports `Ctrl+W`, `Ctrl+Backspace`, and `Alt+Backspace`.
#[must_use]
pub fn translate_text_edit_key(key: &KeyInput) -> Option<TextEditAction> {
    let is_windows_altgr = key.mods.ctrl
        && key.mods.alt
        && !key.mods.super_key
        && key
            .text
            .as_deref()
            .is_some_and(|t| !t.is_empty() && t.chars().any(|c| !c.is_control()));
    if key.mods.primary() && !is_windows_altgr {
        return match &key.logical_key {
            LogicalKey::Character(c) if c.eq_ignore_ascii_case("w") => {
                Some(TextEditAction::DeleteWord)
            }
            LogicalKey::Named(NamedKey::Backspace) => Some(TextEditAction::DeleteWord),
            _ => None,
        };
    }
    if key.mods.alt && matches!(key.logical_key, LogicalKey::Named(NamedKey::Backspace)) {
        return Some(TextEditAction::DeleteWord);
    }
    match &key.logical_key {
        LogicalKey::Named(NamedKey::Backspace) => return Some(TextEditAction::Backspace),
        LogicalKey::Named(NamedKey::Delete) => return Some(TextEditAction::Delete),
        LogicalKey::Named(NamedKey::ArrowLeft) => return Some(TextEditAction::Left),
        LogicalKey::Named(NamedKey::ArrowRight) => return Some(TextEditAction::Right),
        LogicalKey::Named(NamedKey::Home) => return Some(TextEditAction::Home),
        LogicalKey::Named(NamedKey::End) => return Some(TextEditAction::End),
        LogicalKey::Named(
            NamedKey::Escape
            | NamedKey::Enter
            | NamedKey::Tab
            | NamedKey::ArrowUp
            | NamedKey::ArrowDown
            | NamedKey::PageUp
            | NamedKey::PageDown,
        ) => return None,
        _ => {}
    }
    if let Some(text) = key.text.as_deref() {
        if !text.is_empty() && text.chars().any(|c| !c.is_control()) {
            return Some(TextEditAction::Insert(text.to_owned()));
        }
    }
    if key.logical_key == LogicalKey::Named(NamedKey::Space) {
        return Some(TextEditAction::Insert(" ".to_owned()));
    }
    None
}

/// Apply a [`TextEditAction`] to `input`, returning `true` if the buffer or caret changed.
pub fn apply_text_edit(input: &mut TextInputState, action: TextEditAction) -> bool {
    match action {
        TextEditAction::Backspace => input.backspace(),
        TextEditAction::Delete => input.delete_forward(),
        TextEditAction::DeleteWord => input.delete_prev_word(),
        TextEditAction::Left => input.move_left(),
        TextEditAction::Right => input.move_right(),
        TextEditAction::Home => input.move_home(),
        TextEditAction::End => input.move_end(),
        TextEditAction::Insert(s) => input.insert_str(&s),
    }
}

/// Apply an OS IME commit string into `input`, stripping control characters.
pub fn apply_ime_commit(input: &mut TextInputState, text: &str) -> bool {
    input.insert_str(text)
}

/// Numeric-entry variant of [`apply_text_edit`]: allows cursor/deletion edits normally and filters
/// inserted text to ASCII digits (`0..=9`), `.`, `-`, and `+`.
pub fn apply_numeric_text_edit(input: &mut TextInputState, action: TextEditAction) -> bool {
    match action {
        TextEditAction::Insert(s) => {
            input.insert_filtered(&s, |c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
        }
        other => apply_text_edit(input, other),
    }
}

/// Transition returned by [`FocusManager::focus`] and [`FocusManager::route_click`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FocusTransition<F> {
    Unchanged,
    Focused(F),
    Blurred(F),
    Switched { prev: F, next: F },
}

impl<F> FocusTransition<F> {
    /// Returns `true` when focus state changed (requiring a redraw or commit hook).
    #[inline]
    #[must_use]
    pub const fn changed(&self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

/// Pure passive focus state tracker for apps with one or more focusable text/parameter inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusManager<F> {
    current: Option<F>,
}

impl<F> Default for FocusManager<F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F> FocusManager<F> {
    /// Construct an unfocused [`FocusManager`].
    #[must_use]
    pub const fn new() -> Self {
        Self { current: None }
    }

    /// Currently focused field, if any.
    #[inline]
    #[must_use]
    pub const fn current(&self) -> Option<&F> {
        self.current.as_ref()
    }

    /// Whether any field currently holds focus.
    #[inline]
    #[must_use]
    pub const fn is_focused(&self) -> bool {
        self.current.is_some()
    }

    /// Clear focus, returning the previously focused field (if any).
    pub fn blur(&mut self) -> Option<F> {
        self.current.take()
    }
}

impl<F: Eq + Clone> FocusManager<F> {
    /// Whether `target` is currently focused.
    #[inline]
    #[must_use]
    pub fn is(&self, target: &F) -> bool {
        self.current.as_ref() == Some(target)
    }

    /// Move focus to `target`, reporting whether focus started, stayed unchanged, or switched.
    pub fn focus(&mut self, target: F) -> FocusTransition<F> {
        match self.current.take() {
            Some(prev) if prev == target => {
                self.current = Some(prev);
                FocusTransition::Unchanged
            }
            Some(prev) => {
                self.current = Some(target.clone());
                FocusTransition::Switched { prev, next: target }
            }
            None => {
                self.current = Some(target.clone());
                FocusTransition::Focused(target)
            }
        }
    }

    /// Route a pointer click (`Some(hit_id)` or `None` on background) through `resolve`:
    /// focuses resolved inputs, switches between inputs, and blurs on non-input or blank-canvas
    /// clicks.
    pub fn route_click(
        &mut self,
        hit_id: Option<&str>,
        resolve: impl FnOnce(&str) -> Option<F>,
    ) -> FocusTransition<F> {
        match hit_id.and_then(resolve) {
            Some(target) => self.focus(target),
            None => match self.blur() {
                Some(prev) => FocusTransition::Blurred(prev),
                None => FocusTransition::Unchanged,
            },
        }
    }
}
