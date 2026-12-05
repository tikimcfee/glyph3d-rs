//! Pure data and formatting logic for the wall's context menu (no `egui`).

use wall_core::geom::Point;
use wall_core::input::Platform;
use wall_core::menu::{menu_items, MenuConfig, MenuItem, MenuState, MenuTarget};

/// Default hold-to-close duration in milliseconds (`closeHoldMs` in `wall/wallConfig.js`).
pub const DEFAULT_CLOSE_HOLD_MS: f64 = 650.0;

pub(super) const MENU_MIN_WIDTH: f32 = 196.0;
pub(super) const MENU_MAX_WIDTH: f32 = 360.0;
pub(super) const ROW_MIN_HEIGHT: f32 = 22.0;
pub(super) const MARK_BOX_SIZE: f32 = 14.0;

/// Compute the menu's header caption for `target` (`captionOf` in `wall/ContextMenu.jsx`).
pub fn caption_of(target: &MenuTarget, state: &MenuState) -> String {
    match target {
        MenuTarget::Terminal { id, .. } => state
            .terminals
            .iter()
            .find(|t| &t.id == id)
            .map_or_else(|| id.clone(), |t| t.name.clone()),
        MenuTarget::Group { id } => state
            .groups
            .iter()
            .find(|g| &g.id == id)
            .map_or_else(|| id.clone(), |g| g.name.clone()),
        MenuTarget::Canvas { .. } => "canvas".to_owned(),
        // An agent's row in the sidebar: the agent's name, as its row has it.
        MenuTarget::Agent { target } => state
            .agents
            .iter()
            .find(|a| &a.target == target)
            .map_or_else(|| target.clone(), |a| a.name.clone()),
    }
}

/// Format a tokenized wall verb invocation into a single router command line,
/// quoting arguments that hold whitespace, quotes, or backslashes so
/// `wall_core::router::CommandRouter` tokenizes them back losslessly.
pub fn format_verb(parts: &[String]) -> String {
    parts
        .iter()
        .map(|part| quote_verb_token(part))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_verb_token(token: &str) -> String {
    let needs_quotes = token.is_empty()
        || token
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\\'));
    if !needs_quotes {
        return token.to_owned();
    }
    let mut quoted = String::with_capacity(token.len() + 2);
    quoted.push('"');
    for ch in token.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// Data for an open context menu instance.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenContextMenu {
    pub target: MenuTarget,
    /// Anchor position in logical/CSS canvas pixels (`menu.at` in JS).
    pub at: Point,
    /// Quiet top caption naming what the menu acts on (`captionOf(target, state)`).
    pub caption: String,
    /// Verb-backed rows built by [`wall_core::menu::menu_items`].
    pub items: Vec<MenuItem>,
    /// Optional host-reported refusal from the last `terminal.resize` attempt.
    pub size_error: Option<String>,
}

impl OpenContextMenu {
    /// Build an [`OpenContextMenu`] directly from [`wall_core::menu`] snapshot models.
    pub fn from_wall(
        target: MenuTarget,
        at: Point,
        state: &MenuState,
        config: &MenuConfig,
        platform: Platform,
    ) -> Self {
        let caption = caption_of(&target, state);
        let items = menu_items(&target, state, config, platform);
        Self {
            target,
            at,
            caption,
            items,
            size_error: None,
        }
    }
}

/// Read-only per-frame input to [`super::show`].
#[derive(Clone, Debug, PartialEq)]
pub struct ContextMenuInput {
    /// `Some` while the wall's context menu is open, `None` when closed.
    pub open: Option<OpenContextMenu>,
    /// Optional explicit canvas viewport dimensions for [`wall_core::menu::place_menu`]; falls back
    /// to egui's viewport rect when `None`.
    pub viewport: Option<wall_core::menu::MenuDimensions>,
    /// Hold time in milliseconds required to trigger a [`MenuItem::Hold`] close row.
    pub close_hold_ms: f64,
    /// Whether to display the `"right-click again: browser menu"` footer (`menuHint`).
    pub menu_hint: bool,
    /// Platform modifier conventions (for secondary-press detection on outside clicks).
    pub platform: Platform,
}

impl Default for ContextMenuInput {
    fn default() -> Self {
        Self {
            open: None,
            viewport: None,
            close_hold_ms: DEFAULT_CLOSE_HOLD_MS,
            menu_hint: false,
            platform: current_platform(),
        }
    }
}

const fn current_platform() -> Platform {
    if cfg!(target_os = "macos") {
        Platform::Mac
    } else {
        Platform::Other
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SizeField {
    Cols,
    Rows,
}

impl SizeField {
    pub(super) const fn other(self) -> Self {
        match self {
            Self::Cols => Self::Rows,
            Self::Rows => Self::Cols,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RenameEdit {
    pub(super) item_id: String,
    pub(super) text: String,
    pub(super) request_focus: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SizingEdit {
    pub(super) item_id: String,
    pub(super) cols: String,
    pub(super) rows: String,
    pub(super) error: String,
    pub(super) focused_field: SizeField,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct MenuInstanceKey {
    pub(super) target: MenuTarget,
    pub(super) at_bits: (u64, u64),
}

impl MenuInstanceKey {
    pub(super) fn of(menu: &OpenContextMenu) -> Self {
        Self {
            target: menu.target.clone(),
            at_bits: (menu.at.x.to_bits(), menu.at.y.to_bits()),
        }
    }
}

pub(super) fn emit_close(out: &mut Vec<String>) {
    let close_line = "wall.menu close";
    if out.last().map(String::as_str) != Some(close_line) {
        out.push(close_line.to_owned());
    }
}

pub(super) fn emit_verb(out: &mut Vec<String>, parts: &[String], stay_open: bool) {
    if !parts.is_empty() {
        out.push(format_verb(parts));
    }
    if !stay_open {
        emit_close(out);
    }
}

pub(super) fn default_option_index(item: &MenuItem) -> usize {
    match item {
        MenuItem::Choice { options, .. } => options.iter().position(|o| o.on).unwrap_or(0),
        _ => 0,
    }
}

pub(super) fn estimate_menu_size_dims(menu: &OpenContextMenu, _menu_hint: bool) -> (f32, f32) {
    let row_h = menu
        .items
        .iter()
        .map(|it| {
            if it.is_sep() {
                9.0
            } else {
                ROW_MIN_HEIGHT + 2.0
            }
        })
        .sum::<f32>()
        .max(ROW_MIN_HEIGHT);
    (236.0, 24.0 + row_h)
}

pub(super) fn fit_font_size(text: &str, max_px: f32, min_px: f32, max_width: f32) -> f32 {
    let char_count = text.chars().count().max(1) as f32;
    let approx_em = 0.62 * char_count;
    (max_width / approx_em).clamp(min_px, max_px)
}
