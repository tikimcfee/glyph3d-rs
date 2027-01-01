//! Command palette lifecycle, layout/scroll state, move-only pointer hover, and row execution.

use std::cell::RefCell;
use std::time::Instant;

use glam::Vec2;
use glyph_ui::scroll::ScrollState;
use glyph_ui::{
    palette_list_metrics, PaletteListMetrics, TextInputState, ThemeTokens, PALETTE_DEFAULT_HEIGHT,
    PALETTE_DEFAULT_WIDTH, PALETTE_SCOPE_HIT_PREFIX,
};
use winit::window::CursorIcon;

use crate::fuzzy::FuzzyScratch;
use crate::input::HostKeyCommand;
use crate::launcher::AppEntry;
use crate::StageModKey;

use super::catalog::{
    builtin_commands, builtin_commands_with_dmabuf, parse_palette_hit, PaletteCatalog,
    PaletteCommand, PaletteScope,
};
use super::resolve::{ResolvedAction, ResolvedRow};

/// Minimum pointer movement distance (logical px) required before mouse hover updates the
/// highlighted row, keeping a stationary cursor from stealing selection during keyboard
/// navigation or wheel scrolling.
pub const PALETTE_HOVER_MOVE_THRESHOLD_PX: f32 = 0.5;

/// Breathing lookahead margin (logical px) when scrolling to keep the keyboard-selected item
/// comfortably inside the viewport.
const PALETTE_SELECT_LOOKAHEAD_PX: f32 = 18.0;

/// What the app should do after feeding the palette an event.
#[derive(Clone, Debug, PartialEq)]
pub enum PaletteOutcome {
    /// The palette consumed the event without visible change.
    Ignored,
    /// Query, cursor, selection, hover, or scroll changed: redraw.
    Updated,
    /// The palette closed without running anything.
    Closed,
    /// Run this command (the palette has closed).
    Execute(HostKeyCommand),
    /// Set the shared label of the terminal with dock key `key` (`<group>/<id>`) to `label`
    /// (empty clears it). The rename prompt has closed.
    Rename { key: String, label: String },
}

/// The rename the palette is prompting for (see [`CommandPalette::open_rename`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamePrompt {
    /// The terminal's dock key (`<group>/<id>`).
    pub key: String,
    /// Its label when the prompt opened: the query starts as this.
    pub current: String,
}

/// Move-only pointer hover tracker that ignores stationary cursors during keyboard navigation or
/// wheel scrolling.
#[derive(Clone, Debug, Default)]
pub(super) struct PalettePointerHover {
    hovered: Option<usize>,
    last_pointer_pt: Option<Vec2>,
}

impl PalettePointerHover {
    fn seed(&mut self, pt: Option<Vec2>) {
        self.last_pointer_pt = pt;
        self.hovered = None;
    }

    pub(super) fn clear_hover(&mut self) {
        self.hovered = None;
    }

    fn reset(&mut self) {
        self.hovered = None;
        self.last_pointer_pt = None;
    }

    fn clamp(&mut self, count: usize) {
        if let Some(h) = self.hovered {
            if h >= count {
                self.hovered = None;
            }
        }
    }

    pub(super) fn hovered_within(&self, len: usize) -> Option<usize> {
        self.hovered.filter(|&h| h < len)
    }

    fn on_move(&mut self, pt: Vec2, hit_id: Option<&str>) -> (bool, CursorIcon) {
        let cursor = match hit_id {
            Some(id) if parse_palette_hit(id).is_some() => CursorIcon::Pointer,
            Some(id) if id.starts_with(PALETTE_SCOPE_HIT_PREFIX) => CursorIcon::Pointer,
            Some("palette:query") => CursorIcon::Text,
            _ => CursorIcon::Default,
        };
        let moved = self
            .last_pointer_pt
            .is_none_or(|prev| prev.distance(pt) > PALETTE_HOVER_MOVE_THRESHOLD_PX);
        if !moved {
            return (false, cursor);
        }
        self.last_pointer_pt = Some(pt);
        let next_hover = hit_id.and_then(parse_palette_hit);
        let changed = self.hovered != next_hover;
        self.hovered = next_hover;
        (changed, cursor)
    }
}

/// Palette state: open flag, Unicode-aware query + caret, the chosen scope, grouped browsing +
/// session MRU `recent_labels`, multi-tier fuzzy ranking, move-only hover, and native
/// [`ScrollState`].
#[derive(Clone, Debug)]
pub struct CommandPalette {
    pub(super) open: bool,
    pub(super) query: TextInputState,
    pub(super) selected: usize,
    pub(super) hover: PalettePointerHover,
    pub(super) scroll: ScrollState,
    pub(super) card_size: (f32, f32),
    viewport_size: (f32, f32),
    last_metrics: PaletteListMetrics,
    pub(super) catalog: PaletteCatalog,
    /// Open as the rename prompt: the query is the new label.
    pub(super) prompt: Option<RenamePrompt>,
    /// The scope chosen with a chip, `Tab` or `Alt+<n>`; a typed prefix overrides it while it
    /// is there ([`Self::effective_scope`]). `All` whenever the palette opens.
    pub(super) active_scope: PaletteScope,
    /// Reusable Gotoh DP + parsed-query scratch workspace reused across keystrokes.
    pub(super) fuzzy_scratch: RefCell<FuzzyScratch>,
}

impl CommandPalette {
    #[must_use]
    pub fn new(wm_mod: StageModKey) -> Self {
        Self::with_commands(builtin_commands(wm_mod))
    }

    #[must_use]
    pub fn new_with_dmabuf(wm_mod: StageModKey, dmabuf_enabled: bool) -> Self {
        Self::with_commands(builtin_commands_with_dmabuf(wm_mod, dmabuf_enabled))
    }

    #[must_use]
    pub fn with_commands(commands: Vec<PaletteCommand>) -> Self {
        Self {
            open: false,
            query: TextInputState::new(),
            selected: 0,
            hover: PalettePointerHover::default(),
            scroll: ScrollState::new(),
            card_size: (PALETTE_DEFAULT_WIDTH, PALETTE_DEFAULT_HEIGHT),
            viewport_size: (1280.0, 800.0),
            last_metrics: PaletteListMetrics::default(),
            catalog: PaletteCatalog::new(commands),
            prompt: None,
            active_scope: PaletteScope::All,
            fuzzy_scratch: RefCell::new(FuzzyScratch::new()),
        }
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Current vertical pixel scroll offset inside the list viewport.
    #[must_use]
    pub fn scroll_px(&self) -> f32 {
        self.scroll.offset_px()
    }

    /// Session MRU recently executed command labels (newest first, max 4).
    #[must_use]
    pub fn recent_labels(&self) -> &[String] {
        self.catalog.recent_labels()
    }

    /// Restore persisted recent command labels (deduplicated and capped to
    /// [`PALETTE_MAX_RECENT`](super::PALETTE_MAX_RECENT)).
    pub fn set_recent_labels(&mut self, labels: Vec<String>) {
        self.catalog.set_recent_labels(labels);
    }

    /// Record a command label at the head of the session MRU list.
    pub fn record_recent(&mut self, label: &str) {
        self.catalog.record_recent(label);
    }

    /// Populate launcher application entries directly from [`AppEntry`] records, indexing
    /// display name, generic name, keywords, desktop id, and executable name for search.
    pub fn set_launcher_apps(&mut self, apps: &[AppEntry]) {
        let prev = self.selected_command_key();
        self.catalog.set_launcher_apps(apps);
        self.restore_selected(prev);
    }

    /// Replace live dynamic commands with optional lowercased secondary search blobs (working
    /// directory, workspace name, terminal id/group, agent status, app id), keeping keyboard
    /// selection anchored to the previously selected row across live refreshes.
    pub fn set_dynamic_entries(&mut self, dynamic: Vec<(PaletteCommand, Option<String>)>) {
        let prev = self.selected_command_key();
        self.catalog.set_dynamic_entries(dynamic);
        self.restore_selected(prev);
    }

    /// Update displayed shortcut hints on built-in commands from the active
    /// [`crate::keybinds::KeybindRegistry`].
    pub fn refresh_shortcuts(&mut self, keybinds: &crate::keybinds::KeybindRegistry) {
        self.catalog.refresh_shortcuts(keybinds);
    }

    /// Record the current pointer position when opening so a stationary cursor sitting over the
    /// palette card does not steal hover highlight until the user actually moves the mouse.
    pub fn seed_pointer(&mut self, pt: Option<Vec2>) {
        self.hover.seed(pt);
    }

    /// Open with an empty query, every scope shown.
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.reset_query_navigation();
        self.prompt = None;
        self.active_scope = PaletteScope::All;
    }

    /// Opens as the rename prompt for `prompt`, its query the current label.
    pub fn open_rename(&mut self, prompt: RenamePrompt) {
        self.open = true;
        self.query.set_text(prompt.current.clone());
        self.reset_query_navigation();
        self.prompt = Some(prompt);
        self.active_scope = PaletteScope::All;
    }

    /// The rename it is prompting for, while open as the rename prompt.
    #[must_use]
    pub fn rename_prompt(&self) -> Option<&RenamePrompt> {
        self.prompt.as_ref().filter(|_| self.open)
    }

    /// Open pre-populated with `prefix` (e.g. `"repo "` when `+Repo` has no default git root).
    pub fn open_prefilled(&mut self, prefix: &str) {
        self.open = true;
        self.query.set_text(prefix);
        self.reset_query_navigation();
        self.prompt = None;
        self.active_scope = PaletteScope::All;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected = 0;
        self.hover.reset();
        self.scroll.reset();
        self.prompt = None;
        self.active_scope = PaletteScope::All;
    }

    /// The scope the list shows: the one a typed prefix (`@`, `#`, `/`, `>`) selects while it
    /// is there, else the one chosen.
    #[must_use]
    pub fn effective_scope(&self) -> PaletteScope {
        self.scoped_query().0
    }

    /// Show `scope`: the list starts over at its top. A typed scope prefix goes, so the scope
    /// chosen is the one shown; what follows it stays as the query. `Updated` unless the
    /// palette is closed or prompting for a rename.
    pub fn set_scope(&mut self, scope: PaletteScope) -> PaletteOutcome {
        if !self.open || self.prompt.is_some() {
            return PaletteOutcome::Ignored;
        }
        let query = self.query.as_str();
        if let Some((prefix_scope, rest)) = PaletteScope::from_query(query.trim_start()) {
            // Preserve the leading `/` of a typed filesystem path (`/srv/repos/app`) when switching
            // scopes with Tab or a scope chip; only strip pure scope sigils (`@foo`, `#bar`, `/guide`).
            let is_path = prefix_scope == PaletteScope::Repos && rest.trim().contains('/');
            if !is_path {
                let rest = rest.trim_start().to_owned();
                self.query.set_text(rest);
            }
        }
        self.active_scope = scope;
        self.reset_query_navigation();
        PaletteOutcome::Updated
    }

    /// Synchronize shared `glyph-ui` layout metrics (`card_rect`, `viewport_rect`,
    /// `content_height`, item spans) and clamp [`ScrollState`] bounds.
    pub fn sync_layout(
        &mut self,
        viewport: (f32, f32),
        card_size: (f32, f32),
        theme: &ThemeTokens,
    ) -> PaletteListMetrics {
        self.viewport_size = viewport;
        self.card_size = card_size;
        let model = self.model();
        let metrics = palette_list_metrics(&model, viewport, theme);
        self.scroll
            .set_bounds(metrics.content_height, metrics.viewport_rect[3]);
        self.last_metrics = metrics.clone();
        metrics
    }

    /// Direct 1:1 zero-lag trackpad / continuous pixel scroll (`delta_down_px > 0` scrolls down).
    /// Never alters keyboard `selected`.
    pub fn on_pixel_scroll(&mut self, delta_down_px: f32) -> bool {
        if !self.open {
            return false;
        }
        self.hover.clear_hover();
        self.scroll.on_pixel_delta(delta_down_px)
    }

    /// Discrete mouse-wheel scroll (`lines_down > 0` scrolls down) with snappy ease-out &
    /// rapid-flick acceleration. Never alters keyboard `selected`.
    pub fn on_line_scroll(&mut self, lines_down: f32, now: Instant) -> bool {
        if !self.open {
            return false;
        }
        self.hover.clear_hover();
        self.scroll.on_line_delta(lines_down, now)
    }

    /// Whether the palette scroll ease is currently animating.
    #[must_use]
    pub fn is_scroll_animating(&self) -> bool {
        self.open && self.scroll.is_animating()
    }

    /// Advance discrete/keyboard scroll ease by `dt_secs`, returning `(moved, still_animating)`.
    /// `moved` is `true` even on the final snapping frame so hosts always paint the settled offset.
    pub fn step_scroll(&mut self, dt_secs: f32) -> (bool, bool) {
        if !self.open {
            return (false, false);
        }
        self.scroll.step_with_change(dt_secs)
    }

    /// Snap any in-flight scroll ease immediately (used when `anim.enabled == false`).
    pub fn snap_scroll(&mut self) -> bool {
        self.scroll.snap()
    }

    /// Handle pointer motion over the palette. Only updates `hovered` when the pointer actually
    /// moved (`> 0.5px`) so a stationary mouse cursor never steals highlight during keyboard
    /// navigation or wheel scrolling.
    pub fn on_pointer_move(&mut self, pt: Vec2, hit_id: Option<&str>) -> (bool, CursorIcon) {
        if !self.open {
            return (false, CursorIcon::Default);
        }
        self.hover.on_move(pt, hit_id)
    }

    /// Bring the currently selected row (plus lookahead) smoothly into the scroll viewport.
    pub fn ensure_selected_visible(&mut self, animate: bool) -> bool {
        if let Some((y0, y1)) = self.last_metrics.item_y_span(self.selected) {
            self.scroll
                .ensure_visible(y0, y1, PALETTE_SELECT_LOOKAHEAD_PX, animate)
        } else {
            false
        }
    }

    pub(super) fn reset_query_navigation(&mut self) {
        self.selected = 0;
        self.hover.clear_hover();
        self.scroll.reset();
    }

    pub(super) fn selected_command_key(&self) -> Option<(HostKeyCommand, String)> {
        if !self.open || self.prompt.is_some() {
            return None;
        }
        let view = self.resolve_view();
        match view.rows.get(self.selected) {
            Some(ResolvedRow {
                label,
                action: ResolvedAction::Execute { command, .. },
                ..
            }) => Some((command.clone(), label.clone())),
            _ => None,
        }
    }

    pub(super) fn restore_selected(&mut self, prev: Option<(HostKeyCommand, String)>) {
        let view = self.resolve_view();
        let count = view.rows.len();
        if let Some((prev_cmd, prev_label)) = prev {
            let cur = self.selected;
            // Re-anchor by exact command first (survives live label updates such as title or
            // agent status changes), picking the match closest to the previous index so browse
            // view never yanks selection from a category row up to its Recent copy.
            if let Some(idx) = view
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    matches!(
                        &row.action,
                        ResolvedAction::Execute { command, .. } if *command == prev_cmd
                    )
                    .then_some(i)
                })
                .min_by_key(|&i| i.abs_diff(cur))
            {
                self.selected = idx;
                self.hover.clamp(count);
                return;
            }
            if let Some(idx) = view
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| (row.label == prev_label).then_some(i))
                .min_by_key(|&i| i.abs_diff(cur))
            {
                self.selected = idx;
                self.hover.clamp(count);
                return;
            }
        }
        self.selected = self.selected.min(count.saturating_sub(1));
        self.hover.clamp(count);
    }

    /// Run the visible row `row` and close (or ignore if out-of-range / non-executable hint).
    pub fn execute_row(&mut self, row: usize) -> PaletteOutcome {
        let view = self.resolve_view();
        match view.rows.get(row) {
            Some(ResolvedRow {
                action:
                    ResolvedAction::Execute {
                        command,
                        record_label,
                    },
                ..
            }) => {
                let command = command.clone();
                if let Some(lbl) = record_label.as_deref() {
                    self.record_recent(lbl);
                }
                self.close();
                PaletteOutcome::Execute(command)
            }
            Some(ResolvedRow {
                action: ResolvedAction::Rename,
                ..
            }) => {
                let label = self.query.as_str().trim().to_owned();
                let key = self.prompt.take().map(|p| p.key).unwrap_or_default();
                self.close();
                PaletteOutcome::Rename { key, label }
            }
            Some(ResolvedRow {
                action: ResolvedAction::HintOnly,
                ..
            })
            | None => PaletteOutcome::Ignored,
        }
    }

    /// Run the selected row and close.
    pub fn execute_selected(&mut self) -> PaletteOutcome {
        let count = self.resolve_view().rows.len();
        let row = self.selected.min(count.saturating_sub(1));
        self.execute_row(row)
    }

    /// Handle a click on a `build_palette` hit box (`palette:backdrop` closes, `palette:<idx>`
    /// executes that row, `palette:scope:<id>` shows that scope, interior `palette:card` /
    /// `palette:query` / `palette:scroll_area` absorb).
    pub fn click_hit(&mut self, hit_id: &str) -> PaletteOutcome {
        if hit_id == "palette:backdrop" {
            self.close();
            return PaletteOutcome::Closed;
        }
        if let Some(id) = hit_id.strip_prefix(PALETTE_SCOPE_HIT_PREFIX) {
            return PaletteScope::from_id(id)
                .map_or(PaletteOutcome::Ignored, |scope| self.set_scope(scope));
        }
        match parse_palette_hit(hit_id) {
            Some(row) => self.execute_row(row),
            None => PaletteOutcome::Ignored,
        }
    }
}
