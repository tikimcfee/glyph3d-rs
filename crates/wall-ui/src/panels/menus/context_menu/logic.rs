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
/// Maximum vertical height of a wrapped choice chip list before it scrolls.
pub(super) const CHOICE_SCROLL_MAX_H: f32 = 132.0;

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
/// delegating to [`wall_core::router::format_verb_line`].
pub fn format_verb(parts: &[String]) -> String {
    wall_core::router::format_verb_line(parts)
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
        let caption = if state.agent_form.is_some() {
            "new agent".to_owned()
        } else {
            caption_of(&target, state)
        };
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
    if !stay_open && !wall_core::menu::keeps_menu_open(parts) {
        emit_close(out);
    }
}

pub(super) fn default_option_index(item: &MenuItem) -> usize {
    match item {
        MenuItem::Choice { options, .. } => options.iter().position(|o| o.on).unwrap_or(0),
        _ => 0,
    }
}

/// The room a caption's text has inside the menu: the menu's width less the caption's
/// margins (26 px left, 10 px right).
pub(super) const CAPTION_INSET: f32 = 36.0;

/// The caption's size wrapped at `width` (its text's room), as `draw_caption` lays it out.
pub(super) fn caption_size(ctx: &egui::Context, caption: &str, width: f32) -> egui::Vec2 {
    let job = crate::panels::text::WrapText::new()
        .sans(caption, CAPTION_PX, egui::Color32::WHITE)
        .job(width, false);
    ctx.fonts_mut(|f| f.layout_job(job)).size()
}

/// The caption's text size, px.
pub(super) const CAPTION_PX: f32 = 11.0;

/// The menu's size before it was drawn once: as wide as its caption on one line asks (within
/// `MENU_MIN_WIDTH..=MENU_MAX_WIDTH`), as tall as its rows and its caption wrapped at that
/// width (after the first frame the drawn size places it).
pub(super) fn estimate_menu_size_dims(
    ctx: &egui::Context,
    menu: &OpenContextMenu,
    _menu_hint: bool,
) -> (f32, f32) {
    let caption_w = caption_size(ctx, &menu.caption, f32::INFINITY).x + CAPTION_INSET;
    let mut width = caption_w.clamp(MENU_MIN_WIDTH, MENU_MAX_WIDTH);
    let has_many_choices = menu
        .items
        .iter()
        .any(|it| matches!(it, MenuItem::Choice { id, options, .. } if id == "add-to" && options.len() > 2));
    if has_many_choices {
        width = MENU_MAX_WIDTH;
    }
    let caption_h = caption_size(ctx, &menu.caption, width - CAPTION_INSET).y + 6.0;
    let row_h = menu
        .items
        .iter()
        .map(|it| match it {
            MenuItem::Sep { .. } => 9.0,
            MenuItem::Choice { id, options, .. } if id == "add-to" && options.len() > 2 => {
                let chip_lines = (options.len() as f32 / 2.5).ceil();
                ROW_MIN_HEIGHT + 6.0 + (chip_lines * 21.0).min(CHOICE_SCROLL_MAX_H)
            }
            _ => ROW_MIN_HEIGHT + 2.0,
        })
        .sum::<f32>()
        .max(ROW_MIN_HEIGHT);
    (width.max(236.0), 24.0 + caption_h + row_h)
}

/// The widest an add-to option's chip gets when inline (its label shrinks, then cuts, to fit).
pub(super) const ADD_TO_CHIP_W: f32 = 108.0;
/// The widest an add-to option's chip text gets when wrapped onto its own lines (one uniform
/// 12 px size, elided with `…` and whole on hover; two fit side-by-side even with a scrollbar).
pub(super) const ADD_TO_WRAP_CHIP_W: f32 = 140.0;

/// The sans size, between `min_px` and `max_px`, at which `text` fits `max_width` on one
/// line, measured (glyph widths vary: an all-caps or W-heavy label is wider than its length
/// says). At `min_px` it may still not fit; the caller cuts it then.
pub(super) fn fit_font_size(
    painter: &egui::Painter,
    text: &str,
    max_px: f32,
    min_px: f32,
    max_width: f32,
) -> f32 {
    let width_at = |px: f32| {
        painter
            .layout_no_wrap(
                text.to_string(),
                egui::FontId::proportional(px),
                egui::Color32::WHITE,
            )
            .size()
            .x
    };
    let at_max = width_at(max_px);
    if at_max <= max_width || at_max <= 0.0 {
        return max_px;
    }
    // Width scales with size; round down to a half pixel and check, so it never overflows.
    let mut px = ((max_px * max_width / at_max) * 2.0).floor() / 2.0;
    while px > min_px && width_at(px) > max_width {
        px -= 0.5;
    }
    px.clamp(min_px, max_px)
}
