//! Persistent egui view state and palette constants for the context menu.

use wall_core::menu::{ChoiceOption, MenuItem, SizeEdit};

use super::logic::{
    default_option_index, emit_verb, MenuInstanceKey, RenameEdit, SizeField, SizingEdit,
};

pub(super) const BOX_BG: egui::Color32 = egui::Color32::from_rgb(0x0c, 0x0e, 0x14);
pub(super) const SEP_COLOR: egui::Color32 = egui::Color32::from_rgb(0x1e, 0x24, 0x30);
pub(super) const TEXT_COLOR: egui::Color32 = egui::Color32::from_rgb(0xd4, 0xd9, 0xe2);
pub(super) const CAPTION_COLOR: egui::Color32 = egui::Color32::from_rgb(0x6b, 0x73, 0x83);
pub(super) const ACTIVE_ROW_BG: egui::Color32 = egui::Color32::from_rgb(0x1b, 0x21, 0x30);
pub(super) const MARK_COLOR: egui::Color32 = egui::Color32::from_rgb(0x8b, 0x95, 0xa7);
pub(super) const DETAIL_COLOR: egui::Color32 = egui::Color32::from_rgb(0x5d, 0x65, 0x74);
pub(super) const CHIP_TEXT_COLOR: egui::Color32 = egui::Color32::from_rgb(0x8b, 0x95, 0xa7);
pub(super) const CHIP_ON_TEXT: egui::Color32 = egui::Color32::from_rgb(0xe6, 0xe9, 0xef);
pub(super) const CHIP_ON_BG: egui::Color32 = egui::Color32::from_rgb(0x1d, 0x23, 0x30);
pub(super) const CHIP_ACTIVE_BORDER: egui::Color32 = egui::Color32::from_rgb(0x3b, 0x43, 0x52);
pub(super) const FIELD_FOCUS_BORDER: egui::Color32 = egui::Color32::from_rgb(0x4b, 0x56, 0x6b);
pub(super) const REFUSED_COLOR: egui::Color32 = egui::Color32::from_rgb(0xe5, 0x53, 0x4b);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HoldSource {
    Pointer,
    Key(egui::Key),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct HoldProgress {
    pub(super) item_id: String,
    pub(super) started_at_secs: f64,
    pub(super) source: HoldSource,
}

/// Persistent view state for the right-click context menu between frames.
#[derive(Clone, Debug, Default)]
pub struct ContextMenuState {
    pub(super) instance: Option<MenuInstanceKey>,
    /// Index into the non-separator rows (`None` until pointer movement or arrow key).
    pub(super) active_row: Option<usize>,
    /// Highlighted option index when `active_row` is a [`MenuItem::Choice`].
    pub(super) active_option: usize,
    /// Set by keyboard left/right navigation on a choice row so a scrolled chip list
    /// brings the newly highlighted chip into view.
    pub(super) scroll_to_active_chip: bool,
    pub(super) renaming: Option<RenameEdit>,
    pub(super) sizing: Option<SizingEdit>,
    pub(super) hold: Option<HoldProgress>,
    pub(super) last_inline_key_frame: Option<u64>,
    pub(super) measured_size: Option<egui::Vec2>,
    /// Whether `measured_size` was measured in a pass that drew the menu (egui's sizing pass,
    /// a menu's first, lays some rows out shorter): until it is, the menu is laid out unseen.
    pub(super) size_settled: bool,
    pub(super) last_rect: Option<egui::Rect>,
    pub(super) last_pointer_pos: Option<egui::Pos2>,
    pub(super) closed_empty: bool,
    /// What each always-open text field ([`MenuItem::Field`]) holds, and the item's value it
    /// last saw: a value the wall changed (a new suggested name) replaces what the field holds,
    /// focused or not.
    pub(super) fields: std::collections::BTreeMap<String, (String, String)>,
    /// Whether the menu showed a text field last frame (the first field takes focus when
    /// fields appear, as the new-agent form opens).
    pub(super) had_fields: bool,
    /// Whether a field had focus at the end of the last frame (an Escape that egui's focus
    /// pass took is still the field's).
    pub(super) field_had_focus: bool,
    /// The frame whose raw Enter and Escape the fields last read.
    pub(super) last_field_key_frame: Option<u64>,
    /// Last rendered item row rectangles keyed by menu item id (`split-right`, `close`, `spawn`, etc.).
    pub item_rects: std::collections::BTreeMap<String, egui::Rect>,
    /// Last rendered option chips of the menu's choice rows, keyed `<item>.<option>`
    /// (`layout.tile`, `columns.2`).
    pub chip_rects: std::collections::BTreeMap<String, egui::Rect>,
}

impl ContextMenuState {
    /// Reset all transient menu view state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Last rendered screen rectangle of the menu popup, if open (`[data-wall-menu]`).
    pub const fn last_rect(&self) -> Option<egui::Rect> {
        self.last_rect
    }

    /// Whether the inline `cols × rows` size fields are currently active.
    pub const fn is_sizing(&self) -> bool {
        self.sizing.is_some()
    }

    /// Whether the inline rename text box is currently active.
    pub const fn is_renaming(&self) -> bool {
        self.renaming.is_some()
    }
}

pub(super) fn set_active_row(
    state: &mut ContextMenuState,
    non_sep_items: &[&MenuItem],
    row_idx: usize,
) {
    let changed = state.active_row != Some(row_idx);
    state.active_row = Some(row_idx);
    if changed {
        if let Some(item) = non_sep_items.get(row_idx) {
            state.active_option = default_option_index(item);
        }
    }
}

pub(super) fn pick_choice_option(
    state: &mut ContextMenuState,
    row_idx: usize,
    item_id: &str,
    option: &ChoiceOption,
    edit: Option<&SizeEdit>,
    out: &mut Vec<String>,
) {
    if option.custom {
        if let Some(size_edit) = edit {
            state.active_row = Some(row_idx);
            state.sizing = Some(SizingEdit {
                item_id: item_id.to_owned(),
                cols: size_edit.cols.to_string(),
                rows: size_edit.rows.to_string(),
                error: String::new(),
                focused_field: SizeField::Cols,
            });
        }
    } else if let Some(verb) = &option.verb {
        emit_verb(out, verb, item_id == "columns");
    }
}
