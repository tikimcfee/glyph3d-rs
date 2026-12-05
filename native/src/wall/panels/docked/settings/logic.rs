//! Pure logic, layout constants, and formatting helpers for the settings panel (no `egui`).

use wall_core::settings::SettingsView;

/// Browser-only or no-op knobs kept in `WallConfig` / `WallStore` so imported
/// browser layouts round-trip without error, but hidden from the native Settings UI.
pub(super) const NATIVE_HIDDEN_KNOBS: &[&str] = &["renderLoop", "traceInput", "menuHint"];

/// Below this width the window has no room for a section list beside the
/// settings: the sections are a row of chips above them instead (a docked
/// settings column, until its edge is dragged wider).
pub(super) const TWO_PANE_MIN_W: f32 = 560.0;
/// The section list's width in the two-pane layout.
pub(super) const SECTION_LIST_W: f32 = 178.0;
/// One line of the section list.
pub(super) const SECTION_ROW_H: f32 = 28.0;
/// The key of the list's `all results` line in [`super::SettingsState::section_rects`].
pub const ALL_RESULTS: &str = "all";

/// What a click in the section list or on a results heading chose.
pub(super) enum SectionPick {
    /// One section.
    Section(&'static str),
    /// Every section's matches (a search's `all results` line).
    All,
}

/// One line of the section list (or one chip, in the narrow layout).
pub(super) struct SectionLine {
    /// Its key in [`super::SettingsState::section_rects`]: the section's id, or
    /// [`ALL_RESULTS`].
    pub(super) key: &'static str,
    pub(super) title: String,
    /// The matches in it, while searching.
    pub(super) count: Option<usize>,
    pub(super) selected: bool,
    /// What a click on it chooses; `None` for a section a search found
    /// nothing in.
    pub(super) pick: Option<SectionPick>,
}

/// The lines of the section list: a search's `all results` first, then
/// every section.
pub(super) fn section_lines(view: &SettingsView<'_>) -> Vec<SectionLine> {
    let mut lines = Vec::with_capacity(view.sections.len() + 1);
    if view.searching {
        lines.push(SectionLine {
            key: ALL_RESULTS,
            title: "All results".to_string(),
            count: Some(view.matched),
            selected: view.shown.is_none(),
            pick: Some(SectionPick::All),
        });
    }
    for entry in &view.sections {
        let id = entry.section.id;
        lines.push(SectionLine {
            key: id,
            title: entry.section.title.to_string(),
            count: view.searching.then_some(entry.count),
            selected: entry.selected,
            pick: (!view.searching || entry.count > 0).then_some(SectionPick::Section(id)),
        });
    }
    lines
}

/// Format `<value>` for `wall.config <key> <value>` so `CommandRouter::parse_line` round-trips
/// empty strings (`""`), quotes, backslashes, and leading/trailing spaces without turning an empty
/// edit into a bare `wall.config <key>` read.
pub(super) fn format_config_arg(raw: &str) -> String {
    let needs_quotes = raw.is_empty() || raw.trim() != raw || raw.contains(['"', '\'', '\\']);
    if !needs_quotes {
        return raw.to_string();
    }
    let mut escaped = String::with_capacity(raw.len() + 2);
    escaped.push('"');
    for ch in raw.chars() {
        if matches!(ch, '"' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('"');
    escaped
}

pub(super) fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let body = hex.trim().strip_prefix('#')?;
    if body.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&body[0..2], 16).ok()?;
    let g = u8::from_str_radix(&body[2..4], 16).ok()?;
    let b = u8::from_str_radix(&body[4..6], 16).ok()?;
    Some([r, g, b])
}
