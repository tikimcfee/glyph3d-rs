//! Input, persistent view state, and state-transition helpers for the settings panel.

use std::collections::{BTreeMap, BTreeSet};

use wall_core::config::{check_config, default_knob_value, WallConfig};
use wall_core::input::Platform;
use wall_core::settings::{settings_view, KnobDef, KnobKind, SettingsView};
use wall_core::store::SettingsPanelState as SettingsPlacement;

use super::super::super::resize::ResizeState;
use super::super::HeadDragState;
use super::logic::{format_config_arg, SectionPick, NATIVE_HIDDEN_KNOBS};

/// Plain data read by [`super::show`] (`<Panel>Input` in `P-panels.md`).
#[derive(Clone, Debug)]
pub struct SettingsInput {
    /// Open flag, side (`Left`/`Right`/`Float`), floating coordinates, size,
    /// and the section the window shows.
    pub placement: SettingsPlacement,
    /// Current validated knob values (`wall_core::config::WallConfig`).
    pub config: WallConfig,
    /// Keys of knobs currently dialled away from their defaults (shows `↺` reset button).
    pub dialled: BTreeSet<String>,
    /// Screen-space rectangle assigned by `wall_core::dock` when docked `Left` or `Right`.
    /// When `None`, derived from the egui viewport and `DOCK_WIDTHS.settings` (`380`).
    pub dock_rect: Option<egui::Rect>,
    /// Host platform (`Mac` vs `Linux`/`Other`) for close-chord tooltips and `⌘,` / `Ctrl+Alt+,`.
    pub platform: Platform,
    /// Optional caller-supplied per-knob refusal messages (merged over [`SettingsState::refused`]).
    pub refused: BTreeMap<String, String>,
}

impl Default for SettingsInput {
    fn default() -> Self {
        Self {
            placement: SettingsPlacement::default(),
            config: WallConfig::default(),
            dialled: BTreeSet::new(),
            dock_rect: None,
            platform: Platform::host(),
            refused: BTreeMap::new(),
        }
    }
}

impl SettingsInput {
    /// Build a [`SettingsInput`] from placement and config snapshots.
    pub fn new(placement: SettingsPlacement, config: WallConfig) -> Self {
        Self {
            placement,
            config,
            ..Self::default()
        }
    }
}

/// Alias matching `SettingsPanel` naming if imported alongside `SettingsInput`.
pub type SettingsPanelInput = SettingsInput;

/// Persistent UI view state kept by the caller across frames (`<Panel>State` in `P-panels.md`).
#[derive(Clone, Debug, Default)]
pub struct SettingsState {
    /// Current search query (`SettingsPanel.jsx`'s `query`).
    pub query: String,
    /// Index of the highlighted setting among the ones shown (`SettingsPanel.jsx`'s `active`).
    pub active: usize,
    /// While searching: the one section the results are narrowed to, or
    /// `None` for every section's. A new query un-narrows it.
    pub scope: Option<String>,
    /// A section a click chose that the wall has not answered yet: `(the
    /// store's section when it was chosen, the one chosen)`. The window
    /// shows the choice at once and drops it when the store's moves.
    pub(super) chosen: Option<(Option<String>, String)>,
    /// The section whose settings were shown on the last pass (`None`: a
    /// search over all of them).
    pub shown_section: Option<String>,
    /// The section list's lines (or chips) as drawn, by section id, and
    /// [`super::ALL_RESULTS`] for a search's first line.
    pub section_rects: BTreeMap<String, egui::Rect>,
    /// Whether the settings panel wants keyboard input this frame (`true` whenever open).
    pub wants_keyboard: bool,
    /// Floating header drag state (`useHeadDrag` in `Panel.jsx`).
    pub head_drag: HeadDragState,
    /// The edge grips, and a resize drag in progress.
    pub resize: ResizeState,
    /// Per-knob refusal reason from the most recent rejected edit (`SettingsPanel.jsx`'s `refused`).
    pub refused: BTreeMap<String, String>,
    /// Live text drafts for `Text`, `Number`, and `Color` hex fields while focused.
    pub(super) drafts: BTreeMap<String, String>,
    /// Previous frame's `open` flag so opening puts keyboard focus in the search field.
    pub(super) was_open: bool,
    /// Requests keyboard focus on the search field on the next frame (`Field`'s `back()`).
    pub(super) focus_search: bool,
    /// Knob key whose value `Field` should take focus and select-all on this frame (`Enter` in search).
    pub(super) focus_field: Option<String>,
    /// Last active key scrolled into view via keyboard navigation.
    pub(super) last_scrolled_key: Option<String>,
    /// True after the user clicks on the wall canvas outside Settings, allowing terminal typing
    /// while Settings stays docked or floating open (`SettingsPanel.jsx` input blur).
    pub(super) blurred: bool,
    /// Last rendered panel bounding box when open.
    pub last_rect: Option<egui::Rect>,
    /// Floating header drag rectangle when open.
    pub header_drag_rect: Option<egui::Rect>,
    /// Number of settings shown on the last open pass.
    pub visible_count: usize,
    /// Rendered control rectangles keyed by knob identifier (`gridShow`, `gridMinor`, etc.).
    pub control_rects: BTreeMap<String, egui::Rect>,
}

/// Alias matching `SettingsPanel` naming.
pub type SettingsPanelViewState = SettingsState;

impl SettingsState {
    /// Whether the panel wants keyboard events routed to egui instead of the focused terminal.
    pub const fn wants_keyboard(&self) -> bool {
        self.wants_keyboard
    }

    /// The section to show when browsing: the one a click chose until the
    /// wall has stored it, else the stored one.
    pub(super) fn section_in_force(&mut self, stored: Option<&str>) -> Option<String> {
        if let Some((seen, mine)) = &self.chosen {
            if seen.as_deref() == stored {
                return Some(mine.clone());
            }
            self.chosen = None;
        }
        stored.map(str::to_string)
    }

    /// Show section `id` from now on: at once here, and for the wall to
    /// keep (`wall.settings section <id>`).
    pub(super) fn choose_section(&mut self, stored: Option<&str>, id: &str, out: &mut Vec<String>) {
        if self.section_in_force(stored).as_deref() == Some(id) {
            return;
        }
        self.chosen = Some((stored.map(str::to_string), id.to_string()));
        out.push(format!("wall.settings section {id}"));
    }

    /// Surrender keyboard capture so the focused terminal receives keys while Settings remains open.
    pub fn blur(&mut self) {
        self.blurred = true;
        self.wants_keyboard = false;
        self.focus_search = false;
        self.focus_field = None;
    }

    /// Record the router's reply to `wall.config <key> …` (`SettingsPanel.jsx` lines 138–140):
    /// stores the stripped refusal text on `ERR: …`, or clears any prior refusal for `key` on `OK`.
    pub fn record_reply(&mut self, key: &str, reply_text: &str) {
        if let Some(rest) = reply_text.strip_prefix("ERR:") {
            self.refused
                .insert(key.to_string(), rest.trim_start().to_string());
        } else if reply_text.starts_with("ERR") {
            self.refused.insert(key.to_string(), reply_text.to_string());
        } else {
            self.refused.remove(key);
        }
    }
}

pub(super) fn search_input_id() -> egui::Id {
    egui::Id::new("wall_settings_search_input")
}

pub(super) fn knob_field_id(key: &str) -> egui::Id {
    egui::Id::new(("wall_settings_field", key))
}

pub(super) fn emit_config_edit(
    key: &str,
    raw_value: &str,
    state: &mut SettingsState,
    out: &mut Vec<String>,
) {
    if raw_value == "default" {
        state.refused.remove(key);
        out.push(format!("wall.config {key} default"));
        return;
    }
    match check_config(key, raw_value) {
        Ok(_) => {
            state.refused.remove(key);
        }
        Err(reason) => {
            state.refused.insert(key.to_string(), reason);
        }
    }
    out.push(format!(
        "wall.config {key} {}",
        format_config_arg(raw_value)
    ));
}

pub(super) fn is_close_settings_chord(i: &egui::InputState, platform: Platform) -> bool {
    i.events.iter().any(|ev| match ev {
        egui::Event::Key {
            key: egui::Key::Comma,
            pressed: true,
            modifiers,
            ..
        } => match platform {
            Platform::Mac => modifiers.mac_cmd || modifiers.command,
            Platform::Other => modifiers.ctrl && modifiers.alt && !modifiers.mac_cmd,
        },
        _ => false,
    })
}

/// The view for the query and the section in force: the search's own
/// narrowing while searching, else the section chosen.
pub(super) fn current_view(
    state: &mut SettingsState,
    input: &SettingsInput,
    searching: bool,
) -> SettingsView<'static> {
    let section = if searching {
        state.scope.clone()
    } else {
        state.section_in_force(input.placement.section.as_deref())
    };
    settings_view(&state.query, section.as_deref(), NATIVE_HIDDEN_KNOBS)
}

/// Act on a choice of section: while searching it narrows the results (the
/// window's own business); browsing, it is the section the window shows,
/// which is the wall's to keep (`wall.settings section <id>`).
pub(super) fn pick_section(
    state: &mut SettingsState,
    input: &SettingsInput,
    searching: bool,
    pick: SectionPick,
    out: &mut Vec<String>,
) {
    state.active = 0;
    match pick {
        SectionPick::All => state.scope = None,
        SectionPick::Section(id) if searching => state.scope = Some(id.to_string()),
        SectionPick::Section(id) => {
            state.choose_section(input.placement.section.as_deref(), id, out);
        }
    }
}

pub(super) fn activate_knob(
    key: &str,
    def: &KnobDef,
    config: &WallConfig,
    state: &mut SettingsState,
    out: &mut Vec<String>,
) {
    let val = config
        .get(key)
        .or_else(|| default_knob_value(key))
        .expect("every KNOBS entry has a default value");
    match def.kind {
        KnobKind::Bool => {
            let next = !val.as_bool().unwrap_or(false);
            emit_config_edit(key, if next { "true" } else { "false" }, state, out);
        }
        KnobKind::Enum { options } => {
            if options.is_empty() {
                return;
            }
            let cur = val.as_str().unwrap_or("");
            let next_idx = options
                .iter()
                .position(|&o| o == cur)
                .map_or(0, |idx| (idx + 1) % options.len());
            emit_config_edit(key, options[next_idx], state, out);
        }
        KnobKind::Color | KnobKind::Text { .. } | KnobKind::Number { .. } => {
            state.focus_field = Some(key.to_string());
        }
    }
}
