//! Native zero-`egui` modal dialog for spawning local/remote fleet agents and remote shells.
//!
//! Emits a pure GPU-ready [`UiDrawList`] following Stage's calm `ui-soft` visual language:
//! soft scrim backdrop, opaque rounded modal card, `Agent | Shell` segmented tabs, host
//! selection pills, **Harness → Model (chips + free-text input) → Effort** (or optional
//! `Auto (--pick)` task-kind picker), focused text inputs with carets, side-by-side local
//! `Trust workspace` + `Skip permissions` toggles (or remote host notice), inline error
//! banner, and deterministic hit boxes for `glyph-host`.

use serde::{Deserialize, Serialize};

use crate::draw::{
    approx_text_width, clean_color, clip_to_bounds, join_prefix_str, join_prefix_u64, safe_border,
    safe_radius, text_y_centered, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::{Color, ThemeTokens};

/// Default `--pick` task kinds offered when `Auto (--pick)` is active in [`SpawnMode::Agent`].
pub const DEFAULT_PICK_KINDS: [&str; 5] = ["feature", "bugfix", "review", "research", "edit"];

/// Canonical reasoning effort levels rendered in [`SpawnMode::Agent`].
pub const DEFAULT_EFFORT_LEVELS: [&str; 6] = ["default", "low", "medium", "high", "xhigh", "max"];

fn default_true() -> bool {
    true
}

fn default_pick_kinds() -> Vec<String> {
    DEFAULT_PICK_KINDS.iter().map(|s| (*s).to_owned()).collect()
}

/// Active mode tab inside the Fleet Spawn modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnMode {
    #[default]
    Agent,
    Shell,
}

impl SpawnMode {
    /// Canonical lowercase name (`"agent"` or `"shell"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Shell => "shell",
        }
    }

    /// Parse `"agent"` or `"shell"` case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agent" => Some(Self::Agent),
            "shell" => Some(Self::Shell),
            _ => None,
        }
    }
}

/// Which text input currently owns keyboard focus inside the Fleet Spawn modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnField {
    #[default]
    Name,
    Backend,
    Model,
    Cwd,
    Namespace,
    Command,
}

impl SpawnField {
    /// Canonical lowercase field identifier matching `spawn:field:<id>`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Backend => "backend",
            Self::Model => "model",
            Self::Cwd => "cwd",
            Self::Namespace => "ns",
            Self::Command => "cmd",
        }
    }
}

/// One candidate host displayed in the modal's `HOST` selector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnHostChoice {
    /// Canonical host name (e.g. `"workstation"` or `"laptop"`).
    pub host: String,
    /// True when this choice represents the local host running Stage.
    pub is_local: bool,
    /// True when the host is reachable on the fleet bus (`false` displays offline styling).
    #[serde(default = "default_true")]
    pub online: bool,
    /// Number of available roster entries reported for this host.
    pub roster_count: usize,
}

impl Default for SpawnHostChoice {
    fn default() -> Self {
        Self {
            host: String::new(),
            is_local: false,
            online: true,
            roster_count: 0,
        }
    }
}

/// One harness / CLI backend choice displayed in the `HARNESS` selector of [`SpawnMode::Agent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnHarnessChoice {
    /// Canonical backend/harness identifier (e.g. `"claude"`, `"agy"`, `"codex"`).
    pub backend: String,
    /// Human-readable pill label (falls back to `backend` when empty).
    pub label: String,
    /// Number of models advertised for this harness on the selected host.
    pub model_count: usize,
    /// True when this harness is currently available on the selected host.
    #[serde(default = "default_true")]
    pub available: bool,
}

impl Default for SpawnHarnessChoice {
    fn default() -> Self {
        Self {
            backend: String::new(),
            label: String::new(),
            model_count: 0,
            available: true,
        }
    }
}

impl SpawnHarnessChoice {
    /// Compact pill text combining display label and optional model count.
    #[must_use]
    pub fn pill_label(&self) -> String {
        let base = if !self.label.trim().is_empty() {
            self.label.trim()
        } else if !self.backend.trim().is_empty() {
            self.backend.trim()
        } else {
            "harness"
        };
        if self.model_count > 0 {
            format!("{base} · {}", self.model_count)
        } else {
            base.to_owned()
        }
    }
}

/// One short deduplicated model chip displayed under the selected harness in [`SpawnMode::Agent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnModelChoice {
    /// Model identifier (`""` represents the harness's `"default"` chip).
    pub model: String,
    /// Short clean chip label (falls back to `model` or `"default"` when empty).
    pub label: String,
    /// Optional default reasoning effort associated with this model (e.g. `"high"`).
    #[serde(default)]
    pub default_effort: Option<String>,
    /// True when this model is currently available on the selected host (unavailable models stay
    /// clickable with softer text/border styling).
    #[serde(default = "default_true")]
    pub available: bool,
    /// True when this chip originates from the user's recent models list.
    #[serde(default)]
    pub is_recent: bool,
}

impl Default for SpawnModelChoice {
    fn default() -> Self {
        Self {
            model: String::new(),
            label: String::new(),
            default_effort: None,
            available: true,
            is_recent: false,
        }
    }
}

impl SpawnModelChoice {
    /// Clean short chip text without redundant harness prefixes or speed/cost clutter.
    #[must_use]
    pub fn chip_label(&self) -> String {
        let lbl = self.label.trim();
        if !lbl.is_empty() {
            lbl.to_owned()
        } else {
            let m = self.model.trim();
            if m.is_empty() {
                "default".to_owned()
            } else {
                m.to_owned()
            }
        }
    }
}

/// Complete view model rendered by [`build_spawn_modal`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnModalModel {
    /// Active modal tab (`Agent` vs `Shell`).
    pub mode: SpawnMode,
    /// Text field currently holding keyboard focus.
    pub focused_field: SpawnField,
    /// Candidate hosts (local + remote peers).
    pub hosts: Vec<SpawnHostChoice>,
    /// Index into `hosts` of the currently selected host.
    pub selected_host: usize,
    /// Available harness choices for the selected host (`spawn:harness:<idx>`).
    pub harnesses: Vec<SpawnHarnessChoice>,
    /// Index into `harnesses` when a roster/known harness pill is selected.
    pub selected_harness: Option<usize>,
    /// True when the `+ custom` harness pill (`spawn:harness:custom`) is active.
    pub custom_harness_active: bool,
    /// Free-text custom harness/backend input (`SpawnField::Backend`).
    pub custom_harness: String,
    /// Optional character-index caret inside `custom_harness` (`None` places caret at end).
    pub custom_harness_cursor: Option<usize>,
    /// True when `Auto (--pick)` (`spawn:harness:auto`) is active instead of manual Harness/Model/Effort.
    pub auto_pick_active: bool,
    /// Quick `--pick` task kinds (defaults to [`DEFAULT_PICK_KINDS`]).
    #[serde(default = "default_pick_kinds")]
    pub pick_kinds: Vec<String>,
    /// Selected `--pick` task kind when `auto_pick_active` is true.
    pub selected_pick: Option<String>,
    /// Short deduplicated model chips for the active harness (`spawn:model:<idx>`).
    pub models: Vec<SpawnModelChoice>,
    /// Highlighted chip index matching `model_input` (e.g. `Some(0)` for `"default"` when empty).
    pub selected_model: Option<usize>,
    /// Editable free-text model identifier input (`SpawnField::Model`).
    pub model_input: String,
    /// Optional character-index caret inside `model_input` (`None` places caret at end).
    pub model_cursor: Option<usize>,
    /// Placeholder shown when `model_input` is empty.
    pub model_placeholder: String,
    /// Selected reasoning effort level (`None` or `"default"` highlights the `"default"` pill).
    pub selected_effort: Option<String>,
    /// True while a roster query is currently in flight.
    pub roster_loading: bool,
    /// Optional status/error note when the roster could not be fetched or is empty.
    pub roster_error: Option<String>,
    /// Agent name text input (`SpawnField::Name`).
    pub name: String,
    /// Optional character-index caret inside `name` (`None` places caret at end).
    pub name_cursor: Option<usize>,
    /// Auto-suggested agent name placeholder displayed when `name` is empty.
    pub name_placeholder: String,
    /// Working directory input (`SpawnField::Cwd`).
    pub cwd: String,
    /// Optional character-index caret inside `cwd` (`None` places caret at end).
    pub cwd_cursor: Option<usize>,
    /// Quick repo / working-directory chips (`spawn:cwd_chip:<idx>`).
    pub cwd_chips: Vec<String>,
    /// Whether `Trust workspace` (`--trust-workspace`) is enabled for local agent spawns (ON by default).
    #[serde(default = "default_true")]
    pub trust_workspace: bool,
    /// Whether `Skip permissions` is enabled for local agent spawns (ON by default).
    #[serde(default = "default_true")]
    pub skip_permissions: bool,
    /// Target `g3d-termd` namespace input (`SpawnField::Namespace`, Shell mode).
    pub namespace: String,
    /// Optional character-index caret inside `namespace` (`None` places caret at end).
    pub namespace_cursor: Option<usize>,
    /// Quick served-namespace chips (`spawn:ns_chip:<idx>`, Shell mode).
    pub namespace_chips: Vec<String>,
    /// Optional initial command input (`SpawnField::Command`, Shell mode).
    pub command: String,
    /// Optional character-index caret inside `command` (`None` places caret at end).
    pub command_cursor: Option<usize>,
    /// Inline validation or spawn failure banner rendered above the footer when `Some`.
    pub error: Option<String>,
    /// True while a spawn invocation is running (updates submit button label).
    pub submitting: bool,
}

impl Default for SpawnModalModel {
    fn default() -> Self {
        Self {
            mode: SpawnMode::Agent,
            focused_field: SpawnField::Name,
            hosts: Vec::new(),
            selected_host: 0,
            harnesses: Vec::new(),
            selected_harness: None,
            custom_harness_active: false,
            custom_harness: String::new(),
            custom_harness_cursor: None,
            auto_pick_active: false,
            pick_kinds: default_pick_kinds(),
            selected_pick: None,
            models: Vec::new(),
            selected_model: None,
            model_input: String::new(),
            model_cursor: None,
            model_placeholder: String::new(),
            selected_effort: None,
            roster_loading: false,
            roster_error: None,
            name: String::new(),
            name_cursor: None,
            name_placeholder: String::new(),
            cwd: String::new(),
            cwd_cursor: None,
            cwd_chips: Vec::new(),
            trust_workspace: true,
            skip_permissions: true,
            namespace: String::new(),
            namespace_cursor: None,
            namespace_chips: Vec::new(),
            command: String::new(),
            command_cursor: None,
            error: None,
            submitting: false,
        }
    }
}

impl SpawnModalModel {
    /// Return the currently selected host (clamped to valid range), if `hosts` is non-empty.
    #[must_use]
    pub fn active_host(&self) -> Option<&SpawnHostChoice> {
        if self.hosts.is_empty() {
            None
        } else {
            Some(&self.hosts[self.selected_host.min(self.hosts.len() - 1)])
        }
    }

    /// True when the selected host is local (or no hosts are populated yet).
    #[must_use]
    pub fn selected_host_is_local(&self) -> bool {
        self.active_host().is_none_or(|h| h.is_local)
    }
}

// Layout rhythm constants (logical pixels).
const CARD_MAX_W: f32 = 660.0;
const CARD_MIN_W: f32 = 240.0;
const HEADER_H: f32 = 30.0;
const FOOTER_H: f32 = 30.0;
const CAPTION_H: f32 = 14.0;
const PILL_H: f32 = 24.0;
const CHIP_H: f32 = 22.0;
const INPUT_H: f32 = 28.0;
const OPTIONS_H: f32 = 26.0;
const ERROR_H: f32 = 28.0;
const ROW_GAP: f32 = 5.0;
const CHIP_GAP: f32 = 6.0;
const SECTION_GAP: f32 = 9.0;

const REMOTE_OPTIONS_NOTICE: &str =
    "Remote spawns use the target host's trust & permission settings";
const DEFAULT_MODEL_PLACEHOLDER: &str = "harness default — or type any model id";
const DEFAULT_BACKEND_PLACEHOLDER: &str = "claude, agy, codex, kimi...";

#[derive(Clone, Copy)]
struct PillStyle {
    fill: Color,
    border: Color,
    border_width: f32,
    text: Color,
}

struct ModalPainter<'a> {
    dl: UiDrawList,
    theme: &'a ThemeTokens,
    bounds: (f32, f32),
    font_px: f32,
    small_px: f32,
    tiny_px: f32,
}

impl<'a> ModalPainter<'a> {
    fn new(bounds: (f32, f32), theme: &'a ThemeTokens, model: &SpawnModalModel) -> Self {
        let font_px = clean_non_neg(theme.font_px).clamp(10.0, 18.0);
        let item_est = 16
            + model.hosts.len()
            + match model.mode {
                SpawnMode::Agent => {
                    model.harnesses.len()
                        + 2
                        + if model.auto_pick_active {
                            model.pick_kinds.len().max(DEFAULT_PICK_KINDS.len())
                        } else {
                            model.models.len() + DEFAULT_EFFORT_LEVELS.len() + 2
                        }
                        + model.cwd_chips.len()
                        + 6
                }
                SpawnMode::Shell => model.namespace_chips.len() + model.cwd_chips.len() + 6,
            };
        Self {
            dl: UiDrawList::with_capacity(
                bounds.0,
                bounds.1,
                item_est + 8,
                item_est + 12,
                item_est + 4,
            ),
            theme,
            bounds,
            font_px,
            small_px: (font_px - 1.0).clamp(9.0, 16.0),
            tiny_px: (font_px - 2.5).clamp(8.5, 14.0),
        }
    }

    fn clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        clip_to_bounds(rect, self.bounds)
    }

    fn boxed(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: Color,
        border_width: f32,
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        let r = self.clip(rect)?;
        self.dl.rects.push(UiRect {
            rect: r,
            fill: clean_color(fill.0),
            border: clean_color(border.0),
            border_width: safe_border(border_width, r),
            radius: safe_radius(radius, r),
            corners: 0,
            z,
        });
        Some(r)
    }

    fn flat(&mut self, rect: [f32; 4], fill: Color, radius: f32, z: f32) -> Option<[f32; 4]> {
        self.boxed(rect, fill, Color([0.0; 4]), 0.0, radius, z)
    }

    fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        if let Some(r) = self.clip(rect) {
            self.dl.hit_boxes.push(UiHitBox {
                id: id.into(),
                rect: r,
            });
        }
    }

    fn text(
        &mut self,
        pos: [f32; 2],
        text: impl Into<String>,
        color: Color,
        font_px: f32,
        max_width: f32,
        z: f32,
    ) {
        let text = text.into();
        if text.is_empty() || max_width <= 0.0 {
            return;
        }
        let x = pos[0].clamp(0.0, self.bounds.0);
        let y = pos[1].clamp(0.0, self.bounds.1);
        self.dl.texts.push(UiText {
            pos: [x, y],
            text,
            color: clean_color(color.0),
            font_px: font_px.clamp(8.0, 24.0),
            max_width: Some(clean_non_neg(max_width)),
            z,
        });
    }

    fn text_centered(
        &mut self,
        rect: [f32; 4],
        label: &str,
        color: Color,
        font_px: f32,
        pad_x: f32,
        z: f32,
    ) {
        let max_w = (rect[2] - pad_x * 2.0).max(0.0);
        if max_w <= 2.0 || label.is_empty() {
            return;
        }
        let tw = approx_text_width(label, font_px).min(max_w);
        let x = rect[0] + ((rect[2] - tw) * 0.5).max(pad_x);
        self.text(
            [x, text_y_centered(rect, font_px)],
            label,
            color,
            font_px,
            max_w,
            z,
        );
    }

    fn divider(&mut self, x: f32, y: f32, w: f32) {
        self.flat(
            [x, y, w, 1.0],
            self.theme.border_subtle.with_alpha(0.32),
            0.0,
            0.14,
        );
    }

    fn caption(&mut self, x: f32, y: f32, w: f32, label: &str) {
        self.text([x, y], label, self.theme.text_muted, self.tiny_px, w, 0.22);
    }

    fn pill(
        &mut self,
        rect: [f32; 4],
        id: Option<String>,
        label: &str,
        font_px: f32,
        style: PillStyle,
        z: f32,
    ) -> Option<[f32; 4]> {
        let r = self.boxed(
            rect,
            style.fill,
            style.border,
            style.border_width,
            self.theme.radius_sm,
            z,
        )?;
        self.text_centered(r, label, style.text, font_px, 6.0, z + 0.05);
        if let Some(hit_id) = id {
            self.hit(hit_id, r);
        }
        Some(r)
    }

    fn text_input(
        &mut self,
        rect: [f32; 4],
        id: &str,
        value: &str,
        cursor: Option<usize>,
        placeholder: &str,
        focused: bool,
    ) {
        let t = self.theme;
        let (fill, border, bw) = if focused {
            (t.bg_bar.with_alpha(0.96), t.border_focused, 1.5)
        } else {
            (
                t.bg_bar.with_alpha(0.72),
                t.border_subtle.with_alpha(0.55),
                1.0,
            )
        };
        let Some(r) = self.boxed(rect, fill, border, bw, t.radius_sm, 0.16) else {
            return;
        };
        self.hit(id, r);

        let pad_x = 10.0;
        let inner_w = (r[2] - pad_x * 2.0).max(0.0);
        let tx = r[0] + pad_x;
        let ty = text_y_centered(r, self.small_px);

        if !value.is_empty() {
            self.text(
                [tx, ty],
                value,
                t.text_primary,
                self.small_px,
                inner_w,
                0.24,
            );
        } else if !placeholder.is_empty() {
            self.text(
                [tx, ty],
                placeholder,
                t.text_muted.with_alpha(0.65),
                self.small_px,
                inner_w,
                0.24,
            );
        }

        if focused && inner_w > 4.0 {
            let prefix_w = match cursor {
                Some(0) => 0.0,
                Some(caret_chars) => {
                    let prefix = value
                        .char_indices()
                        .nth(caret_chars)
                        .map_or(value, |(byte_idx, _)| &value[..byte_idx]);
                    approx_text_width(prefix, self.small_px)
                }
                None => approx_text_width(value, self.small_px),
            };
            let caret_x = (tx + prefix_w).min(r[0] + r[2] - pad_x - 1.5);
            let caret_h = (r[3] - 10.0).max(10.0);
            let caret_y = r[1] + (r[3] - caret_h) * 0.5;
            self.flat([caret_x, caret_y, 1.5, caret_h], t.accent, 0.75, 0.30);
        }
    }

    /// Render a wrapped set of clickable chips, returning the vertical height consumed.
    fn chip_rows(&mut self, flow: ChipFlow, items: &[(String, String, PillStyle)]) -> f32 {
        if items.is_empty()
            || flow.max_rows == 0
            || flow.y + flow.row_h > flow.max_y + 0.5
            || flow.max_w <= 12.0
        {
            return 0.0;
        }
        let mut cx = flow.x;
        let mut cy = flow.y;
        let mut row_idx = 0usize;
        let mut row_started = false;

        for (hit_id, label, style) in items {
            let w = pill_width(label, flow.font_px, 16.0, 34.0, flow.max_w);
            if row_started && cx + w > flow.x + flow.max_w + 0.5 {
                row_idx += 1;
                if row_idx >= flow.max_rows {
                    break;
                }
                cx = flow.x;
                cy += flow.row_h + ROW_GAP;
                row_started = false;
            }
            if cy + flow.row_h > flow.max_y + 0.5 {
                break;
            }
            self.pill(
                [cx, cy, w, flow.row_h],
                Some(hit_id.clone()),
                label,
                flow.font_px,
                *style,
                0.18,
            );
            cx += w + CHIP_GAP;
            row_started = true;
        }

        if row_started || row_idx > 0 {
            (cy - flow.y) + flow.row_h
        } else {
            0.0
        }
    }
}

#[derive(Clone, Copy)]
struct ChipFlow {
    x: f32,
    y: f32,
    max_w: f32,
    max_y: f32,
    row_h: f32,
    font_px: f32,
    max_rows: usize,
}

fn pill_width(label: &str, font_px: f32, pad_x: f32, min_w: f32, max_w: f32) -> f32 {
    (approx_text_width(label, font_px) + pad_x)
        .clamp(min_w.min(max_w), max_w.max(min_w.min(max_w)))
        .min(max_w)
}

fn measure_wrapped_height(
    widths: &[f32],
    max_w: f32,
    row_h: f32,
    gap_x: f32,
    gap_y: f32,
    max_rows: usize,
) -> f32 {
    if widths.is_empty() || max_rows == 0 || max_w <= 12.0 {
        return 0.0;
    }
    let mut cx = 0.0_f32;
    let mut rows = 1usize;
    let mut row_started = false;
    for &raw_w in widths {
        let w = raw_w.min(max_w);
        if row_started && cx + w > max_w + 0.5 {
            if rows >= max_rows {
                break;
            }
            rows += 1;
            cx = 0.0;
        }
        cx += w + gap_x;
        row_started = true;
    }
    rows as f32 * row_h + (rows.saturating_sub(1)) as f32 * gap_y
}

fn host_pill_label(choice: &SpawnHostChoice, mode: SpawnMode) -> String {
    let name = if choice.host.trim().is_empty() {
        "host"
    } else {
        choice.host.trim()
    };
    if !choice.online {
        if choice.is_local {
            format!("{name} (local · offline)")
        } else {
            format!("{name} (offline)")
        }
    } else {
        let mut out = if choice.is_local {
            format!("{name} (local)")
        } else {
            name.to_owned()
        };
        if mode == SpawnMode::Agent && choice.roster_count > 0 {
            out.push_str(&format!(" · {}", choice.roster_count));
        }
        out
    }
}

fn resolve_pick_kinds(model: &SpawnModalModel) -> Vec<String> {
    let filtered: Vec<String> = model
        .pick_kinds
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if filtered.is_empty() {
        default_pick_kinds()
    } else {
        filtered
    }
}

fn effort_is_active(selected_effort: Option<&str>, level: &str) -> bool {
    let trimmed = selected_effort.map(str::trim).filter(|s| !s.is_empty());
    if level.eq_ignore_ascii_case("default") {
        trimmed.is_none_or(|s| s.eq_ignore_ascii_case("default"))
    } else {
        trimmed.is_some_and(|s| s.eq_ignore_ascii_case(level))
    }
}

fn checkbox_label(checked: bool, text: &str) -> String {
    join_prefix_str(if checked { "[✓] " } else { "[ ] " }, text)
}

/// Build the centered Fleet Spawn modal surface (`Agent | Shell`) over a soft scrim.
///
/// Hit box IDs emitted deterministically:
/// - Backdrop & shell: `spawn:backdrop`, `spawn:card`, `spawn:close`
/// - Mode tabs: `spawn:mode:agent`, `spawn:mode:shell`
/// - Hosts: `spawn:host:<idx>`
/// - Agent mode:
///   - Harness row: `spawn:refresh_roster`, `spawn:harness:<idx>`, `spawn:harness:custom`,
///     `spawn:harness:auto` (+ `spawn:field:backend` when `custom_harness_active` is true)
///   - When `auto_pick_active`: `spawn:pick:<kind>`
///   - When manual (default): `spawn:model:<idx>`, `spawn:field:model`, `spawn:effort:<level>`
///   - Common agent fields: `spawn:field:name`, `spawn:field:cwd`, `spawn:cwd_chip:<idx>`
///   - Local options (emitted only when `selected_host_is_local()`): `spawn:toggle_trust`,
///     `spawn:toggle_skip_perms`
/// - Shell mode: `spawn:field:ns`, `spawn:ns_chip:<idx>`, `spawn:field:cwd`,
///   `spawn:cwd_chip:<idx>`, `spawn:field:cmd`
/// - Primary submit button: `spawn:submit`
#[must_use]
pub fn build_spawn_modal(
    model: &SpawnModalModel,
    viewport: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = clean_non_neg(viewport.0);
    let h = clean_non_neg(viewport.1);
    if w <= 0.0 || h <= 0.0 {
        return UiDrawList::new(w, h);
    }
    let mut p = ModalPainter::new((w, h), theme, model);

    // 1. Soft full-viewport scrim (registered first so clicking outside the card dismisses).
    if let Some(bg) = p.flat([0.0, 0.0, w, h], theme.bg_scrim, 0.0, 0.0) {
        p.hit("spawn:backdrop", bg);
    }

    let margin_x = 24.0_f32.min(w * 0.08);
    let margin_y = 20.0_f32.min(h * 0.06);
    let card_w = CARD_MAX_W.min((w - margin_x * 2.0).max(CARD_MIN_W)).min(w);
    let pad_x = 18.0_f32.min((card_w * 0.06).max(8.0));
    let pad_y = 12.0_f32.min((h * 0.04).max(8.0));
    let inner_w = (card_w - pad_x * 2.0).max(0.0);

    let pick_kinds = resolve_pick_kinds(model);
    let has_error = model.error.as_deref().is_some_and(|e| !e.trim().is_empty());

    // Pre-measure natural vertical content height so the card hugs its contents tightly
    // without wasted dead space while still capping cleanly inside the viewport.
    let host_widths: Vec<f32> = model
        .hosts
        .iter()
        .map(|h_choice| {
            let lbl = host_pill_label(h_choice, model.mode);
            pill_width(&lbl, p.small_px, 16.0, 34.0, inner_w)
        })
        .collect();
    let host_rows_h = if host_widths.is_empty() {
        PILL_H
    } else {
        measure_wrapped_height(&host_widths, inner_w, PILL_H, CHIP_GAP, ROW_GAP, 2)
    };

    let cwd_chip_widths: Vec<f32> = model
        .cwd_chips
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(|c| pill_width(c, p.tiny_px, 16.0, 34.0, inner_w))
        .collect();
    let cwd_chips_h =
        measure_wrapped_height(&cwd_chip_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2);

    let body_natural_h = match model.mode {
        SpawnMode::Agent => {
            let mut harness_widths: Vec<f32> = Vec::with_capacity(model.harnesses.len() + 2);
            for h_choice in &model.harnesses {
                let lbl = h_choice.pill_label();
                harness_widths.push(pill_width(&lbl, p.small_px, 16.0, 34.0, inner_w));
            }
            harness_widths.push(pill_width("+ custom", p.small_px, 16.0, 34.0, inner_w));
            harness_widths.push(pill_width("Auto (--pick)", p.small_px, 16.0, 34.0, inner_w));
            let harness_rows_h =
                measure_wrapped_height(&harness_widths, inner_w, PILL_H, CHIP_GAP, ROW_GAP, 2);
            let custom_harness_h = if model.custom_harness_active && !model.auto_pick_active {
                6.0 + CAPTION_H + 4.0 + INPUT_H
            } else {
                0.0
            };
            let harness_sec_h = 20.0 + 5.0 + harness_rows_h + custom_harness_h + SECTION_GAP;

            let picker_sec_h = if model.auto_pick_active {
                let pick_widths: Vec<f32> = pick_kinds
                    .iter()
                    .map(|k| pill_width(k, p.tiny_px, 16.0, 34.0, inner_w))
                    .collect();
                let pick_rows_h =
                    measure_wrapped_height(&pick_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2);
                CAPTION_H + 5.0 + pick_rows_h + SECTION_GAP
            } else {
                let model_widths: Vec<f32> = model
                    .models
                    .iter()
                    .map(|m| pill_width(&m.chip_label(), p.tiny_px, 16.0, 34.0, inner_w))
                    .collect();
                let has_status_bar = model.models.is_empty()
                    && (model.roster_loading
                        || model
                            .roster_error
                            .as_deref()
                            .is_some_and(|e| !e.trim().is_empty()));
                let model_chips_h = if !model_widths.is_empty() {
                    measure_wrapped_height(&model_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 4)
                        + 6.0
                } else if has_status_bar {
                    CHIP_H + 6.0
                } else {
                    0.0
                };
                let model_sec_h = CAPTION_H + 4.0 + model_chips_h + INPUT_H + SECTION_GAP;

                let effort_rows_h = if inner_w >= 280.0 {
                    CHIP_H
                } else {
                    let ew: Vec<f32> = DEFAULT_EFFORT_LEVELS
                        .iter()
                        .map(|lvl| pill_width(lvl, p.tiny_px, 14.0, 34.0, inner_w))
                        .collect();
                    measure_wrapped_height(&ew, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2)
                };
                let effort_sec_h = CAPTION_H + 4.0 + effort_rows_h + SECTION_GAP;
                model_sec_h + effort_sec_h
            };

            let name_sec_h = CAPTION_H + 4.0 + INPUT_H + SECTION_GAP;
            let cwd_sec_h = CAPTION_H
                + 4.0
                + INPUT_H
                + if cwd_chips_h > 0.0 {
                    5.0 + cwd_chips_h
                } else {
                    0.0
                }
                + SECTION_GAP;
            let options_sec_h = if model.selected_host_is_local() {
                let trust_lbl = checkbox_label(model.trust_workspace, "Trust workspace");
                let skip_lbl = checkbox_label(model.skip_permissions, "Skip permissions");
                let tw = pill_width(&trust_lbl, p.small_px, 20.0, 110.0, inner_w);
                let sw = pill_width(&skip_lbl, p.small_px, 20.0, 110.0, inner_w);
                if tw + 8.0 + sw <= inner_w + 0.5 {
                    OPTIONS_H + SECTION_GAP
                } else {
                    OPTIONS_H * 2.0 + ROW_GAP + SECTION_GAP
                }
            } else {
                OPTIONS_H + SECTION_GAP
            };
            harness_sec_h + picker_sec_h + name_sec_h + cwd_sec_h + options_sec_h
        }
        SpawnMode::Shell => {
            let ns_chip_widths: Vec<f32> = model
                .namespace_chips
                .iter()
                .map(|c| c.trim())
                .filter(|c| !c.is_empty())
                .map(|c| pill_width(c, p.tiny_px, 16.0, 34.0, inner_w))
                .collect();
            let ns_chips_h =
                measure_wrapped_height(&ns_chip_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2);

            let ns_sec_h = CAPTION_H
                + 4.0
                + INPUT_H
                + if ns_chips_h > 0.0 {
                    5.0 + ns_chips_h
                } else {
                    0.0
                }
                + SECTION_GAP;
            let cwd_sec_h = CAPTION_H
                + 4.0
                + INPUT_H
                + if cwd_chips_h > 0.0 {
                    5.0 + cwd_chips_h
                } else {
                    0.0
                }
                + SECTION_GAP;
            let cmd_sec_h = CAPTION_H + 4.0 + INPUT_H + SECTION_GAP;
            ns_sec_h + cwd_sec_h + cmd_sec_h
        }
    };

    let header_block_h = HEADER_H + 8.0 + 1.0 + 9.0;
    let host_sec_h = CAPTION_H + 4.0 + host_rows_h + SECTION_GAP;
    let error_block_h = if has_error { ERROR_H + 8.0 } else { 0.0 };
    let footer_block_h = 1.0 + 9.0 + FOOTER_H;
    let natural_h =
        pad_y * 2.0 + header_block_h + host_sec_h + body_natural_h + error_block_h + footer_block_h;
    let card_h = natural_h.min((h - margin_y * 2.0).max(160.0)).min(h);
    let card_x = ((w - card_w) * 0.5).floor().max(0.0);
    let card_y = ((h - card_h) * 0.5).floor().max(0.0);

    // 2. Centered opaque modal card (registered second to absorb interior dead-space clicks).
    let Some(card) = p.boxed(
        [card_x, card_y, card_w, card_h],
        theme.bg_panel.with_alpha(1.0),
        theme.border_subtle.with_alpha(0.58),
        1.0,
        theme.radius_md.max(8.0),
        0.10,
    ) else {
        return p.dl;
    };
    p.hit("spawn:card", card);

    if card[2] < 80.0 || card[3] < 80.0 {
        return p.dl;
    }

    let x = card[0] + pad_x;
    let mut y = card[1] + pad_y;
    let card_bottom = card[1] + card[3] - pad_y;

    // Reserve bottom chrome (footer + optional inline error banner) so submit/errors stay reachable
    // even on compact viewports.
    let footer_y = (card_bottom - FOOTER_H).max(y);
    let footer_div_y = (footer_y - 9.0).max(y);
    let error_y = if has_error {
        (footer_div_y - 8.0 - ERROR_H).max(y)
    } else {
        footer_div_y
    };
    let body_max_y = if has_error {
        (error_y - 5.0).max(y)
    } else {
        (footer_div_y - 3.0).max(y)
    };

    // 3. Header: title + segmented `Agent | Shell` tabs + `×` close button.
    render_header(&mut p, model, x, y, inner_w);
    y += HEADER_H + 8.0;
    if y + 1.0 < body_max_y {
        p.divider(x, y, inner_w);
        y += 10.0;
    }

    // 4. Host selector section (shared by Agent & Shell modes).
    if y + CAPTION_H + 4.0 + PILL_H <= body_max_y + 0.5 {
        p.caption(x, y, inner_w, "HOST");
        y += CAPTION_H + 4.0;
        if model.hosts.is_empty() {
            p.pill(
                [x, y, inner_w, PILL_H],
                None,
                "Local host",
                p.small_px,
                PillStyle {
                    fill: theme.bg_bar.with_alpha(0.55),
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: theme.text_muted,
                },
                0.16,
            );
            y += PILL_H + SECTION_GAP;
        } else {
            let active_idx = model.selected_host.min(model.hosts.len() - 1);
            let host_items: Vec<(String, String, PillStyle)> = model
                .hosts
                .iter()
                .enumerate()
                .map(|(idx, choice)| {
                    let selected = idx == active_idx;
                    let label = host_pill_label(choice, model.mode);
                    let style = if !choice.online {
                        PillStyle {
                            fill: if selected {
                                theme.border_urgent.with_alpha(0.14)
                            } else {
                                theme.bg_bar.with_alpha(0.45)
                            },
                            border: if selected {
                                theme.border_urgent.with_alpha(0.65)
                            } else {
                                Color([0.0; 4])
                            },
                            border_width: if selected { 1.0 } else { 0.0 },
                            text: theme.text_muted.with_alpha(0.58),
                        }
                    } else if selected {
                        PillStyle {
                            fill: theme.bg_selected,
                            border: theme.accent.with_alpha(0.80),
                            border_width: 1.0,
                            text: theme.text_primary,
                        }
                    } else {
                        PillStyle {
                            fill: theme.bg_raised.with_alpha(0.55),
                            border: Color([0.0; 4]),
                            border_width: 0.0,
                            text: theme.text_primary.with_alpha(0.86),
                        }
                    };
                    (join_prefix_u64("spawn:host:", idx as u64), label, style)
                })
                .collect();
            let used = p.chip_rows(
                ChipFlow {
                    x,
                    y,
                    max_w: inner_w,
                    max_y: body_max_y,
                    row_h: PILL_H,
                    font_px: p.small_px,
                    max_rows: 2,
                },
                &host_items,
            );
            if used > 0.0 {
                y += used + SECTION_GAP;
            }
        }
    }

    // 5. Mode-specific body sections.
    match model.mode {
        SpawnMode::Agent => {
            render_agent_body(&mut p, model, &pick_kinds, x, &mut y, inner_w, body_max_y);
        }
        SpawnMode::Shell => {
            render_shell_body(&mut p, model, x, &mut y, inner_w, body_max_y);
        }
    }

    // 6. Optional inline error banner.
    if let Some(err) = model
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if error_y + ERROR_H <= footer_div_y + 1.0 {
            if let Some(banner) = p.boxed(
                [x, error_y, inner_w, ERROR_H],
                theme.border_urgent.with_alpha(0.16),
                theme.border_urgent.with_alpha(0.75),
                1.0,
                theme.radius_sm,
                0.20,
            ) {
                p.flat(
                    [
                        banner[0] + 2.0,
                        banner[1] + 4.0,
                        2.0,
                        (banner[3] - 8.0).max(2.0),
                    ],
                    theme.border_urgent,
                    1.0,
                    0.22,
                );
                p.text(
                    [banner[0] + 10.0, text_y_centered(banner, p.small_px)],
                    err,
                    theme.text_primary,
                    p.small_px,
                    (banner[2] - 16.0).max(0.0),
                    0.26,
                );
            }
        }
    }

    // 7. Footer divider, keyboard hints, and primary submit CTA button.
    if footer_y >= card[1] + pad_y + HEADER_H {
        p.divider(x, footer_div_y, inner_w);
        render_footer(&mut p, model, x, footer_y, inner_w);
    }

    p.dl
}

fn render_header(p: &mut ModalPainter<'_>, model: &SpawnModalModel, x: f32, y: f32, w: f32) {
    let t = p.theme;
    let close_size = 24.0_f32.min(HEADER_H);
    let close_x = (x + w - close_size).max(x);
    let close_y = y + (HEADER_H - close_size) * 0.5;
    p.pill(
        [close_x, close_y, close_size, close_size],
        Some("spawn:close".to_owned()),
        "×",
        p.font_px,
        PillStyle {
            fill: t.bg_raised.with_alpha(0.45),
            border: Color([0.0; 4]),
            border_width: 0.0,
            text: t.text_muted,
        },
        0.18,
    );

    // Segmented `Agent | Shell` track tucked cleanly beside the title or centered.
    let seg_w = 156.0_f32.min((w - close_size - 16.0).max(88.0));
    let seg_h = 26.0;
    let seg_y = y + (HEADER_H - seg_h) * 0.5;
    let title = match model.mode {
        SpawnMode::Agent => "Spawn Agent",
        SpawnMode::Shell => "Open Shell",
    };
    let title_w = approx_text_width(title, p.font_px) + 12.0;
    let show_title = w >= seg_w + close_size + title_w + 18.0;
    let seg_x = if show_title {
        p.text(
            [x, text_y_centered([x, y, title_w, HEADER_H], p.font_px)],
            title,
            t.text_primary,
            p.font_px,
            title_w,
            0.22,
        );
        (close_x - 10.0 - seg_w).max(x + title_w + 6.0)
    } else {
        x
    };

    if let Some(track) = p.flat(
        [seg_x, seg_y, seg_w, seg_h],
        t.bg_bar.with_alpha(0.78),
        t.radius_sm,
        0.16,
    ) {
        let pad = 2.0;
        let gap = 2.0;
        let tab_w = ((track[2] - pad * 2.0 - gap) * 0.5).max(0.0);
        let tab_h = (track[3] - pad * 2.0).max(8.0);
        let tab_y = track[1] + pad;

        let tabs = [
            (
                track[0] + pad,
                "spawn:mode:agent",
                "Agent",
                model.mode == SpawnMode::Agent,
            ),
            (
                track[0] + pad + tab_w + gap,
                "spawn:mode:shell",
                "Shell",
                model.mode == SpawnMode::Shell,
            ),
        ];

        for (tx, hit_id, label, active) in tabs {
            let style = if active {
                PillStyle {
                    fill: t.bg_selected,
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: Color([0.0; 4]),
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_muted,
                }
            };
            if let Some(r) = p.pill(
                [tx, tab_y, tab_w, tab_h],
                Some(hit_id.to_owned()),
                label,
                p.small_px,
                style,
                0.20,
            ) {
                if active && r[2] > 14.0 {
                    let bar_w = (r[2] - 18.0).max(10.0).min(r[2] - 4.0);
                    let bar_x = r[0] + (r[2] - bar_w) * 0.5;
                    p.flat([bar_x, r[1] + r[3] - 2.0, bar_w, 2.0], t.accent, 1.0, 0.28);
                }
            }
        }
    }
}

fn render_agent_body(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    pick_kinds: &[String],
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    // 1. HARNESS section (+ Refresh + optional custom harness input).
    render_harness_section(p, model, x, y, w, max_y);

    // 2. Either Auto (--pick) task-kind picker OR manual Model (chips + input) + Effort.
    if model.auto_pick_active {
        render_auto_pick_section(p, model, pick_kinds, x, y, w, max_y);
    } else {
        render_model_section(p, model, x, y, w, max_y);
        render_effort_section(p, model, x, y, w, max_y);
    }

    // 3. Name input.
    if *y + CAPTION_H + 4.0 + INPUT_H <= max_y + 0.5 {
        p.caption(x, *y, w, "NAME");
        *y += CAPTION_H + 4.0;
        let placeholder = if model.name_placeholder.trim().is_empty() {
            "auto-suggested agent name"
        } else {
            model.name_placeholder.trim()
        };
        p.text_input(
            [x, *y, w, INPUT_H],
            "spawn:field:name",
            &model.name,
            model.name_cursor,
            placeholder,
            model.focused_field == SpawnField::Name,
        );
        *y += INPUT_H + SECTION_GAP;
    }

    // 4. Working directory input + quick repo chips.
    render_cwd_section(p, model, x, y, w, max_y);

    // 5. Local side-by-side options (`Trust workspace` + `Skip permissions`) OR remote notice.
    render_agent_options_row(p, model, x, y, w, max_y);
}

fn render_harness_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    let t = p.theme;

    // Header row: `HARNESS` caption on left, `Refresh` / `Loading...` button on right.
    if *y + 20.0 <= max_y + 0.5 {
        let refresh_label = if model.roster_loading {
            "Loading..."
        } else {
            "Refresh"
        };
        let refresh_w = pill_width(refresh_label, p.tiny_px, 14.0, 54.0, (w * 0.35).max(54.0));
        let caption_w = (w - refresh_w - 8.0).max(20.0);
        p.caption(x, *y + 3.0, caption_w, "HARNESS");
        p.pill(
            [x + w - refresh_w, *y, refresh_w, 20.0],
            Some("spawn:refresh_roster".to_owned()),
            refresh_label,
            p.tiny_px,
            PillStyle {
                fill: t.bg_raised.with_alpha(0.45),
                border: Color([0.0; 4]),
                border_width: 0.0,
                text: t.text_muted,
            },
            0.18,
        );
        *y += 25.0;
    }

    // Harness pills (`spawn:harness:<idx>`) + `+ custom` + `Auto (--pick)`.
    if *y + PILL_H <= max_y + 0.5 {
        let mut items: Vec<(String, String, PillStyle)> =
            Vec::with_capacity(model.harnesses.len() + 2);
        for (idx, choice) in model.harnesses.iter().enumerate() {
            let active = !model.auto_pick_active
                && !model.custom_harness_active
                && model.selected_harness == Some(idx);
            let style = if !choice.available {
                PillStyle {
                    fill: if active {
                        t.bg_selected.with_alpha(0.55)
                    } else {
                        t.bg_bar.with_alpha(0.45)
                    },
                    border: if active {
                        t.border_urgent.with_alpha(0.60)
                    } else {
                        t.border_subtle.with_alpha(0.28)
                    },
                    border_width: 1.0,
                    text: if active {
                        t.text_primary.with_alpha(0.80)
                    } else {
                        t.text_muted.with_alpha(0.58)
                    },
                }
            } else if active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.80),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.55),
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_primary.with_alpha(0.86),
                }
            };
            items.push((
                join_prefix_u64("spawn:harness:", idx as u64),
                choice.pill_label(),
                style,
            ));
        }

        let custom_active = !model.auto_pick_active && model.custom_harness_active;
        items.push((
            "spawn:harness:custom".to_owned(),
            "+ custom".to_owned(),
            if custom_active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.80),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.44),
                    border: t.border_subtle.with_alpha(0.35),
                    border_width: 1.0,
                    text: t.text_muted,
                }
            },
        ));

        items.push((
            "spawn:harness:auto".to_owned(),
            "Auto (--pick)".to_owned(),
            if model.auto_pick_active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.80),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.44),
                    border: t.border_subtle.with_alpha(0.35),
                    border_width: 1.0,
                    text: t.text_muted,
                }
            },
        ));

        let used = p.chip_rows(
            ChipFlow {
                x,
                y: *y,
                max_w: w,
                max_y,
                row_h: PILL_H,
                font_px: p.small_px,
                max_rows: 2,
            },
            &items,
        );
        if used > 0.0 {
            *y += used;
        }
    }

    // Optional compact `HARNESS / BACKEND` text input when `+ custom` is active.
    if model.custom_harness_active
        && !model.auto_pick_active
        && *y + 6.0 + CAPTION_H + 4.0 + INPUT_H <= max_y + 0.5
    {
        *y += 6.0;
        p.caption(x, *y, w, "HARNESS / BACKEND");
        *y += CAPTION_H + 4.0;
        p.text_input(
            [x, *y, w, INPUT_H],
            "spawn:field:backend",
            &model.custom_harness,
            model.custom_harness_cursor,
            DEFAULT_BACKEND_PLACEHOLDER,
            model.focused_field == SpawnField::Backend,
        );
        *y += INPUT_H;
    }

    *y += SECTION_GAP;
}

fn render_auto_pick_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    pick_kinds: &[String],
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    let t = p.theme;
    if *y + CAPTION_H + 5.0 + CHIP_H > max_y + 0.5 {
        return;
    }
    p.caption(x, *y, w, "TASK KIND (--pick)");
    *y += CAPTION_H + 5.0;

    let pick_items: Vec<(String, String, PillStyle)> = pick_kinds
        .iter()
        .map(|kind| {
            let active = model
                .selected_pick
                .as_deref()
                .is_some_and(|sel| sel.eq_ignore_ascii_case(kind));
            let style = if active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.78),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.46),
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_muted,
                }
            };
            (join_prefix_str("spawn:pick:", kind), kind.clone(), style)
        })
        .collect();
    let used = p.chip_rows(
        ChipFlow {
            x,
            y: *y,
            max_w: w,
            max_y,
            row_h: CHIP_H,
            font_px: p.tiny_px,
            max_rows: 2,
        },
        &pick_items,
    );
    if used > 0.0 {
        *y += used + SECTION_GAP;
    }
}

fn render_model_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    let t = p.theme;
    if *y + CAPTION_H + 4.0 + INPUT_H > max_y + 0.5 {
        return;
    }

    p.caption(x, *y, w, "MODEL");
    *y += CAPTION_H + 4.0;

    if !model.models.is_empty() && *y + CHIP_H + 6.0 + INPUT_H <= max_y + 0.5 {
        let model_items: Vec<(String, String, PillStyle)> = model
            .models
            .iter()
            .enumerate()
            .map(|(idx, choice)| {
                let active = model.selected_model == Some(idx);
                let style = if !choice.available {
                    PillStyle {
                        fill: if active {
                            t.bg_selected.with_alpha(0.52)
                        } else {
                            t.bg_bar.with_alpha(0.42)
                        },
                        border: if active {
                            t.border_urgent.with_alpha(0.60)
                        } else {
                            t.border_subtle.with_alpha(0.28)
                        },
                        border_width: 1.0,
                        text: if active {
                            t.text_primary.with_alpha(0.78)
                        } else {
                            t.text_muted.with_alpha(0.56)
                        },
                    }
                } else if active {
                    PillStyle {
                        fill: t.bg_selected,
                        border: t.accent.with_alpha(0.78),
                        border_width: 1.0,
                        text: t.text_primary,
                    }
                } else if choice.is_recent {
                    PillStyle {
                        fill: t.bg_raised.with_alpha(0.56),
                        border: t.accent.with_alpha(0.32),
                        border_width: 1.0,
                        text: t.text_primary.with_alpha(0.88),
                    }
                } else {
                    PillStyle {
                        fill: t.bg_raised.with_alpha(0.52),
                        border: Color([0.0; 4]),
                        border_width: 0.0,
                        text: t.text_primary.with_alpha(0.86),
                    }
                };
                (
                    join_prefix_u64("spawn:model:", idx as u64),
                    choice.chip_label(),
                    style,
                )
            })
            .collect();
        let chips_max_y = (max_y - INPUT_H - 6.0).max(*y);
        let used = p.chip_rows(
            ChipFlow {
                x,
                y: *y,
                max_w: w,
                max_y: chips_max_y,
                row_h: CHIP_H,
                font_px: p.tiny_px,
                max_rows: 4,
            },
            &model_items,
        );
        if used > 0.0 {
            *y += used + 6.0;
        }
    } else if model.models.is_empty() && *y + CHIP_H + 6.0 + INPUT_H <= max_y + 0.5 {
        let notice = if model.roster_loading {
            Some("Loading host roster...")
        } else {
            model
                .roster_error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if let Some(msg) = notice {
            if let Some(bar) = p.flat(
                [x, *y, w, CHIP_H],
                t.bg_bar.with_alpha(0.50),
                t.radius_sm,
                0.16,
            ) {
                p.text(
                    [bar[0] + 10.0, text_y_centered(bar, p.tiny_px)],
                    msg,
                    t.text_muted,
                    p.tiny_px,
                    (bar[2] - 20.0).max(0.0),
                    0.22,
                );
            }
            *y += CHIP_H + 6.0;
        }
    }

    // Editable model ID input directly underneath the model chips.
    if *y + INPUT_H <= max_y + 0.5 {
        let placeholder = if model.model_placeholder.trim().is_empty() {
            DEFAULT_MODEL_PLACEHOLDER
        } else {
            model.model_placeholder.trim()
        };
        p.text_input(
            [x, *y, w, INPUT_H],
            "spawn:field:model",
            &model.model_input,
            model.model_cursor,
            placeholder,
            model.focused_field == SpawnField::Model,
        );
        *y += INPUT_H + SECTION_GAP;
    }
}

fn render_effort_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    let t = p.theme;
    if *y + CAPTION_H + 4.0 + CHIP_H > max_y + 0.5 {
        return;
    }
    p.caption(x, *y, w, "EFFORT");
    *y += CAPTION_H + 4.0;

    let style_for = |level: &str| {
        let active = effort_is_active(model.selected_effort.as_deref(), level);
        if active {
            PillStyle {
                fill: t.bg_selected,
                border: t.accent.with_alpha(0.78),
                border_width: 1.0,
                text: t.text_primary,
            }
        } else {
            PillStyle {
                fill: t.bg_raised.with_alpha(0.46),
                border: Color([0.0; 4]),
                border_width: 0.0,
                text: t.text_muted,
            }
        }
    };

    if w >= 280.0 {
        let count = DEFAULT_EFFORT_LEVELS.len();
        let total_gap = CHIP_GAP * (count - 1) as f32;
        let seg_w = ((w - total_gap) / count as f32).max(24.0);
        let mut cx = x;
        for (i, &level) in DEFAULT_EFFORT_LEVELS.iter().enumerate() {
            let pw = if i + 1 == count {
                (x + w - cx).max(24.0)
            } else {
                seg_w
            };
            p.pill(
                [cx, *y, pw, CHIP_H],
                Some(join_prefix_str("spawn:effort:", level)),
                level,
                p.tiny_px,
                style_for(level),
                0.18,
            );
            cx += seg_w + CHIP_GAP;
        }
        *y += CHIP_H + SECTION_GAP;
    } else {
        let items: Vec<(String, String, PillStyle)> = DEFAULT_EFFORT_LEVELS
            .iter()
            .map(|&level| {
                (
                    join_prefix_str("spawn:effort:", level),
                    level.to_owned(),
                    style_for(level),
                )
            })
            .collect();
        let used = p.chip_rows(
            ChipFlow {
                x,
                y: *y,
                max_w: w,
                max_y,
                row_h: CHIP_H,
                font_px: p.tiny_px,
                max_rows: 2,
            },
            &items,
        );
        if used > 0.0 {
            *y += used + SECTION_GAP;
        }
    }
}

fn render_agent_options_row(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    let t = p.theme;
    if *y + OPTIONS_H > max_y + 0.5 {
        return;
    }
    if model.selected_host_is_local() {
        let style_for = |checked: bool| {
            if checked {
                PillStyle {
                    fill: t.bg_selected.with_alpha(0.78),
                    border: t.accent.with_alpha(0.70),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.42),
                    border: t.border_subtle.with_alpha(0.40),
                    border_width: 1.0,
                    text: t.text_muted,
                }
            }
        };
        let trust_label = checkbox_label(model.trust_workspace, "Trust workspace");
        let skip_label = checkbox_label(model.skip_permissions, "Skip permissions");
        let trust_w = pill_width(&trust_label, p.small_px, 20.0, 110.0, w);
        let skip_w = pill_width(&skip_label, p.small_px, 20.0, 110.0, w);
        let gap = 8.0;

        if trust_w + gap + skip_w <= w + 0.5 {
            p.pill(
                [x, *y, trust_w, OPTIONS_H],
                Some("spawn:toggle_trust".to_owned()),
                &trust_label,
                p.small_px,
                style_for(model.trust_workspace),
                0.18,
            );
            p.pill(
                [x + trust_w + gap, *y, skip_w, OPTIONS_H],
                Some("spawn:toggle_skip_perms".to_owned()),
                &skip_label,
                p.small_px,
                style_for(model.skip_permissions),
                0.18,
            );
            *y += OPTIONS_H + SECTION_GAP;
        } else {
            p.pill(
                [x, *y, trust_w, OPTIONS_H],
                Some("spawn:toggle_trust".to_owned()),
                &trust_label,
                p.small_px,
                style_for(model.trust_workspace),
                0.18,
            );
            *y += OPTIONS_H + ROW_GAP;
            if *y + OPTIONS_H <= max_y + 0.5 {
                p.pill(
                    [x, *y, skip_w, OPTIONS_H],
                    Some("spawn:toggle_skip_perms".to_owned()),
                    &skip_label,
                    p.small_px,
                    style_for(model.skip_permissions),
                    0.18,
                );
                *y += OPTIONS_H + SECTION_GAP;
            }
        }
    } else {
        if let Some(note) = p.flat(
            [x, *y, w, OPTIONS_H],
            t.bg_bar.with_alpha(0.46),
            t.radius_sm,
            0.16,
        ) {
            p.text(
                [note[0] + 10.0, text_y_centered(note, p.tiny_px)],
                REMOTE_OPTIONS_NOTICE,
                t.text_muted,
                p.tiny_px,
                (note[2] - 20.0).max(0.0),
                0.22,
            );
        }
        *y += OPTIONS_H + SECTION_GAP;
    }
}

fn render_shell_body(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    let t = p.theme;

    // Namespace input + quick served-namespace chips.
    if *y + CAPTION_H + 4.0 + INPUT_H <= max_y + 0.5 {
        p.caption(x, *y, w, "NAMESPACE");
        *y += CAPTION_H + 4.0;
        p.text_input(
            [x, *y, w, INPUT_H],
            "spawn:field:ns",
            &model.namespace,
            model.namespace_cursor,
            "default",
            model.focused_field == SpawnField::Namespace,
        );
        *y += INPUT_H + 5.0;

        if !model.namespace_chips.is_empty() && *y + CHIP_H <= max_y + 0.5 {
            let items: Vec<(String, String, PillStyle)> = model
                .namespace_chips
                .iter()
                .enumerate()
                .filter_map(|(idx, raw)| {
                    let label = raw.trim();
                    if label.is_empty() {
                        return None;
                    }
                    let active = model.namespace.trim() == label;
                    let style = if active {
                        PillStyle {
                            fill: t.bg_selected,
                            border: t.accent.with_alpha(0.75),
                            border_width: 1.0,
                            text: t.text_primary,
                        }
                    } else {
                        PillStyle {
                            fill: t.bg_raised.with_alpha(0.44),
                            border: Color([0.0; 4]),
                            border_width: 0.0,
                            text: t.text_muted,
                        }
                    };
                    Some((
                        join_prefix_u64("spawn:ns_chip:", idx as u64),
                        label.to_owned(),
                        style,
                    ))
                })
                .collect();
            let used = p.chip_rows(
                ChipFlow {
                    x,
                    y: *y,
                    max_w: w,
                    max_y,
                    row_h: CHIP_H,
                    font_px: p.tiny_px,
                    max_rows: 2,
                },
                &items,
            );
            if used > 0.0 {
                *y += used + SECTION_GAP;
            } else {
                *y += SECTION_GAP - 5.0;
            }
        } else {
            *y += SECTION_GAP - 5.0;
        }
    }

    // Optional CWD input + quick repo chips.
    render_cwd_section(p, model, x, y, w, max_y);

    // Optional initial command input.
    if *y + CAPTION_H + 4.0 + INPUT_H <= max_y + 0.5 {
        p.caption(x, *y, w, "COMMAND (OPTIONAL)");
        *y += CAPTION_H + 4.0;
        p.text_input(
            [x, *y, w, INPUT_H],
            "spawn:field:cmd",
            &model.command,
            model.command_cursor,
            "interactive login shell",
            model.focused_field == SpawnField::Command,
        );
        *y += INPUT_H + SECTION_GAP;
    }
}

fn render_cwd_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: &mut f32,
    w: f32,
    max_y: f32,
) {
    let t = p.theme;
    if *y + CAPTION_H + 4.0 + INPUT_H > max_y + 0.5 {
        return;
    }
    let caption = match model.mode {
        SpawnMode::Agent => "WORKING DIRECTORY",
        SpawnMode::Shell => "WORKING DIRECTORY (OPTIONAL)",
    };
    p.caption(x, *y, w, caption);
    *y += CAPTION_H + 4.0;
    p.text_input(
        [x, *y, w, INPUT_H],
        "spawn:field:cwd",
        &model.cwd,
        model.cwd_cursor,
        "~/dev",
        model.focused_field == SpawnField::Cwd,
    );
    *y += INPUT_H + 5.0;

    if !model.cwd_chips.is_empty() && *y + CHIP_H <= max_y + 0.5 {
        let items: Vec<(String, String, PillStyle)> = model
            .cwd_chips
            .iter()
            .enumerate()
            .filter_map(|(idx, raw)| {
                let label = raw.trim();
                if label.is_empty() {
                    return None;
                }
                let active = model.cwd.trim() == label;
                let style = if active {
                    PillStyle {
                        fill: t.bg_selected,
                        border: t.accent.with_alpha(0.75),
                        border_width: 1.0,
                        text: t.text_primary,
                    }
                } else {
                    PillStyle {
                        fill: t.bg_raised.with_alpha(0.44),
                        border: Color([0.0; 4]),
                        border_width: 0.0,
                        text: t.text_muted,
                    }
                };
                Some((
                    join_prefix_u64("spawn:cwd_chip:", idx as u64),
                    label.to_owned(),
                    style,
                ))
            })
            .collect();
        let used = p.chip_rows(
            ChipFlow {
                x,
                y: *y,
                max_w: w,
                max_y,
                row_h: CHIP_H,
                font_px: p.tiny_px,
                max_rows: 2,
            },
            &items,
        );
        if used > 0.0 {
            *y += used + SECTION_GAP;
            return;
        }
    }
    *y += SECTION_GAP - 5.0;
}

fn render_footer(p: &mut ModalPainter<'_>, model: &SpawnModalModel, x: f32, y: f32, w: f32) {
    let t = p.theme;
    let submit_label = match (model.mode, model.submitting) {
        (SpawnMode::Agent, false) => "Spawn Agent",
        (SpawnMode::Agent, true) => "Spawning...",
        (SpawnMode::Shell, false) => "Open Shell",
        (SpawnMode::Shell, true) => "Opening...",
    };
    let submit_w = pill_width(submit_label, p.small_px, 28.0, 108.0, w);
    let submit_x = (x + w - submit_w).max(x);
    let submit_style = PillStyle {
        fill: if model.submitting {
            t.bg_raised
        } else {
            t.bg_selected
        },
        border: t
            .accent
            .with_alpha(if model.submitting { 0.45 } else { 0.90 }),
        border_width: 1.25,
        text: t.text_primary,
    };
    p.pill(
        [submit_x, y, submit_w, FOOTER_H],
        Some("spawn:submit".to_owned()),
        submit_label,
        p.small_px,
        submit_style,
        0.22,
    );

    let hint_w = (submit_x - x - 12.0).max(0.0);
    if hint_w > 48.0 {
        let full_hint = "Tab field · Enter spawn · Esc close";
        let hint = if approx_text_width(full_hint, p.tiny_px) <= hint_w {
            full_hint
        } else {
            "Tab · Enter · Esc"
        };
        p.text(
            [x, text_y_centered([x, y, hint_w, FOOTER_H], p.tiny_px)],
            hint,
            t.text_muted.with_alpha(0.85),
            p.tiny_px,
            hint_w,
            0.22,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_draw_list;

    fn center_of(r: [f32; 4]) -> (f32, f32) {
        (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5)
    }

    fn sample_agent_model() -> SpawnModalModel {
        SpawnModalModel {
            mode: SpawnMode::Agent,
            focused_field: SpawnField::Name,
            hosts: vec![
                SpawnHostChoice {
                    host: "local-box".into(),
                    is_local: true,
                    online: true,
                    roster_count: 6,
                },
                SpawnHostChoice {
                    host: "peer-a".into(),
                    is_local: false,
                    online: true,
                    roster_count: 3,
                },
                SpawnHostChoice {
                    host: "peer-off".into(),
                    is_local: false,
                    online: false,
                    roster_count: 0,
                },
            ],
            selected_host: 0,
            harnesses: vec![
                SpawnHarnessChoice {
                    backend: "claude".into(),
                    label: "Claude".into(),
                    model_count: 4,
                    available: true,
                },
                SpawnHarnessChoice {
                    backend: "agy".into(),
                    label: "AGY".into(),
                    model_count: 3,
                    available: true,
                },
                SpawnHarnessChoice {
                    backend: "codex".into(),
                    label: "Codex".into(),
                    model_count: 1,
                    available: false,
                },
            ],
            selected_harness: Some(0),
            models: vec![
                SpawnModelChoice {
                    model: String::new(),
                    label: "default".into(),
                    default_effort: None,
                    available: true,
                    is_recent: false,
                },
                SpawnModelChoice {
                    model: "opus".into(),
                    label: "opus".into(),
                    default_effort: Some("high".into()),
                    available: true,
                    is_recent: false,
                },
                SpawnModelChoice {
                    model: "sonnet".into(),
                    label: "sonnet".into(),
                    default_effort: Some("medium".into()),
                    available: true,
                    is_recent: false,
                },
                SpawnModelChoice {
                    model: "haiku".into(),
                    label: "haiku".into(),
                    default_effort: Some("low".into()),
                    available: false,
                    is_recent: false,
                },
                SpawnModelChoice {
                    model: "claude-4-custom".into(),
                    label: "claude-4-custom".into(),
                    default_effort: None,
                    available: true,
                    is_recent: true,
                },
            ],
            selected_model: Some(1),
            model_input: "opus".into(),
            selected_effort: Some("high".into()),
            name: String::new(),
            name_placeholder: "stage-feature-1".into(),
            cwd: "~/dev/app".into(),
            cwd_chips: vec!["~/dev/app".into(), "~/dev/tools".into()],
            trust_workspace: true,
            skip_permissions: true,
            ..SpawnModalModel::default()
        }
    }

    #[test]
    fn agent_mode_manual_emits_harness_model_effort_options_and_validates() {
        let theme = ThemeTokens::dark();
        let model = sample_agent_model();

        for (w, h) in [(1280.0, 800.0), (1600.0, 1000.0), (1280.0, 720.0)] {
            let dl = build_spawn_modal(&model, (w, h), &theme);
            validate_draw_list(&dl).unwrap_or_else(|e| panic!("invalid at {w}x{h}: {e}"));

            let expected = [
                "spawn:backdrop",
                "spawn:card",
                "spawn:close",
                "spawn:mode:agent",
                "spawn:mode:shell",
                "spawn:host:0",
                "spawn:host:1",
                "spawn:host:2",
                "spawn:refresh_roster",
                "spawn:harness:0",
                "spawn:harness:1",
                "spawn:harness:2",
                "spawn:harness:custom",
                "spawn:harness:auto",
                "spawn:model:0",
                "spawn:model:1",
                "spawn:model:2",
                "spawn:model:3",
                "spawn:model:4",
                "spawn:field:model",
                "spawn:effort:default",
                "spawn:effort:low",
                "spawn:effort:medium",
                "spawn:effort:high",
                "spawn:effort:xhigh",
                "spawn:effort:max",
                "spawn:field:name",
                "spawn:field:cwd",
                "spawn:cwd_chip:0",
                "spawn:cwd_chip:1",
                "spawn:toggle_trust",
                "spawn:toggle_skip_perms",
                "spawn:submit",
            ];
            for id in expected {
                let hb = dl
                    .hit_boxes
                    .iter()
                    .find(|hb| hb.id == id)
                    .unwrap_or_else(|| panic!("missing hit box '{id}' at {w}x{h}"));
                if id != "spawn:backdrop" && id != "spawn:card" {
                    let (cx, cy) = center_of(hb.rect);
                    assert_eq!(
                        dl.hit_test(cx, cy),
                        Some(id),
                        "center of '{id}' should win hit_test at {w}x{h}"
                    );
                }
            }

            // Manual mode must NOT emit --pick chips or backend field when custom is inactive.
            assert!(!dl
                .hit_boxes
                .iter()
                .any(|hb| hb.id.starts_with("spawn:pick:")));
            assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:backend"));

            // Clicking outside the card hits `spawn:backdrop`.
            assert_eq!(dl.hit_test(4.0, 4.0), Some("spawn:backdrop"));
            // Host pills mark (local), offline status, and roster counts.
            assert!(dl.texts.iter().any(|t| t.text == "local-box (local) · 6"));
            assert!(dl.texts.iter().any(|t| t.text == "peer-a · 3"));
            assert!(dl.texts.iter().any(|t| t.text == "peer-off (offline)"));
            // Harness pills show clean labels + counts.
            assert!(dl.texts.iter().any(|t| t.text == "Claude · 4"));
            assert!(dl.texts.iter().any(|t| t.text == "AGY · 3"));
            assert!(dl.texts.iter().any(|t| t.text == "+ custom"));
            assert!(dl.texts.iter().any(|t| t.text == "Auto (--pick)"));
            // Clean short model chips (no redundant harness/ or speed/cost clutter).
            assert!(dl.texts.iter().any(|t| t.text == "default"));
            assert!(dl.texts.iter().any(|t| t.text == "opus"));
            assert!(dl.texts.iter().any(|t| t.text == "haiku"));
            // Both checkboxes render side-by-side on the same row.
            let trust_hb = dl
                .hit_boxes
                .iter()
                .find(|hb| hb.id == "spawn:toggle_trust")
                .unwrap();
            let skip_hb = dl
                .hit_boxes
                .iter()
                .find(|hb| hb.id == "spawn:toggle_skip_perms")
                .unwrap();
            assert!((trust_hb.rect[1] - skip_hb.rect[1]).abs() < 0.5);
            assert!(skip_hb.rect[0] > trust_hb.rect[0] + trust_hb.rect[2]);
            assert!(dl.texts.iter().any(|t| t.text == "[✓] Trust workspace"));
            assert!(dl.texts.iter().any(|t| t.text == "[✓] Skip permissions"));
            assert!(dl.texts.iter().any(|t| t.text == "Spawn Agent"));
        }
    }

    #[test]
    fn custom_harness_shows_backend_input_alongside_model_and_effort() {
        let theme = ThemeTokens::dark();
        let mut model = sample_agent_model();
        model.custom_harness_active = true;
        model.custom_harness = "kimi".into();
        model.focused_field = SpawnField::Backend;
        model.models = vec![SpawnModelChoice {
            model: String::new(),
            label: "default".into(),
            ..Default::default()
        }];
        model.selected_model = Some(0);
        model.model_input.clear();

        let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        validate_draw_list(&dl).expect("valid custom harness modal");
        for id in [
            "spawn:harness:custom",
            "spawn:field:backend",
            "spawn:model:0",
            "spawn:field:model",
            "spawn:effort:default",
            "spawn:toggle_trust",
            "spawn:toggle_skip_perms",
        ] {
            let hb = dl
                .hit_boxes
                .iter()
                .find(|hb| hb.id == id)
                .unwrap_or_else(|| panic!("missing hit box '{id}'"));
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id));
        }
        assert!(dl.texts.iter().any(|t| t.text == "kimi"));
        assert!(dl.texts.iter().any(|t| t.text == DEFAULT_MODEL_PLACEHOLDER));
    }

    #[test]
    fn auto_pick_mode_shows_pick_chips_and_hides_model_and_effort() {
        let theme = ThemeTokens::dark();
        let mut model = sample_agent_model();
        model.auto_pick_active = true;
        model.selected_pick = Some("review".into());

        let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        validate_draw_list(&dl).expect("valid auto-pick modal");

        for kind in DEFAULT_PICK_KINDS {
            let id = format!("spawn:pick:{kind}");
            let hb = dl
                .hit_boxes
                .iter()
                .find(|hb| hb.id == id)
                .unwrap_or_else(|| panic!("missing pick hit box '{id}'"));
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id.as_str()));
        }
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|hb| hb.id.starts_with("spawn:model:")));
        assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:model"));
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|hb| hb.id.starts_with("spawn:effort:")));
        assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:backend"));
    }

    #[test]
    fn model_chips_support_up_to_four_rows_without_truncating_many_models() {
        let theme = ThemeTokens::dark();
        let mut model = sample_agent_model();
        model.models = (0..14)
            .map(|i| SpawnModelChoice {
                model: if i == 0 {
                    String::new()
                } else {
                    format!("model-tier-{i}")
                },
                label: if i == 0 {
                    "default".into()
                } else {
                    format!("model-tier-{i}")
                },
                default_effort: None,
                available: i % 5 != 4,
                is_recent: i >= 12,
            })
            .collect();
        model.selected_model = Some(0);
        model.model_input.clear();

        let dl = build_spawn_modal(&model, (1600.0, 1000.0), &theme);
        validate_draw_list(&dl).expect("valid many-models modal");
        for i in 0..14 {
            let id = format!("spawn:model:{i}");
            let hb = dl
                .hit_boxes
                .iter()
                .find(|hb| hb.id == id)
                .unwrap_or_else(|| panic!("model chip '{id}' should not be clipped"));
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id.as_str()));
        }
    }

    #[test]
    fn remote_host_replaces_both_option_toggles_with_remote_notice() {
        let theme = ThemeTokens::dark();
        let mut model = sample_agent_model();
        model.selected_host = 1; // remote peer-a

        let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        validate_draw_list(&dl).expect("valid remote agent modal");
        assert!(
            !dl.hit_boxes.iter().any(|hb| hb.id == "spawn:toggle_trust"),
            "remote hosts must not expose spawn:toggle_trust"
        );
        assert!(
            !dl.hit_boxes
                .iter()
                .any(|hb| hb.id == "spawn:toggle_skip_perms"),
            "remote hosts must not expose spawn:toggle_skip_perms"
        );
        assert!(
            dl.texts.iter().any(|t| t.text == REMOTE_OPTIONS_NOTICE),
            "remote hosts must render trust & permission notice"
        );
    }

    #[test]
    fn shell_mode_renders_namespace_cwd_command_and_chips() {
        let theme = ThemeTokens::dark();
        let model = SpawnModalModel {
            mode: SpawnMode::Shell,
            focused_field: SpawnField::Namespace,
            hosts: vec![
                SpawnHostChoice {
                    host: "local-box".into(),
                    is_local: true,
                    online: true,
                    roster_count: 3,
                },
                SpawnHostChoice {
                    host: "remote-box".into(),
                    is_local: false,
                    online: true,
                    roster_count: 1,
                },
            ],
            selected_host: 1,
            namespace: "work".into(),
            namespace_chips: vec!["default".into(), "work".into(), "agents".into()],
            cwd: "~/dev".into(),
            cwd_chips: vec!["~/dev".into(), "~/notes".into()],
            command: "htop".into(),
            ..SpawnModalModel::default()
        };

        let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        validate_draw_list(&dl).expect("valid shell modal");

        for id in [
            "spawn:backdrop",
            "spawn:card",
            "spawn:close",
            "spawn:mode:agent",
            "spawn:mode:shell",
            "spawn:host:0",
            "spawn:host:1",
            "spawn:field:ns",
            "spawn:ns_chip:0",
            "spawn:ns_chip:1",
            "spawn:ns_chip:2",
            "spawn:field:cwd",
            "spawn:cwd_chip:0",
            "spawn:cwd_chip:1",
            "spawn:field:cmd",
            "spawn:submit",
        ] {
            let hb = dl
                .hit_boxes
                .iter()
                .find(|hb| hb.id == id)
                .unwrap_or_else(|| panic!("missing shell hit box '{id}'"));
            if id != "spawn:backdrop" && id != "spawn:card" {
                let (cx, cy) = center_of(hb.rect);
                assert_eq!(dl.hit_test(cx, cy), Some(id));
            }
        }
        assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:name"));
        assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:model"));
        assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:toggle_trust"));
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|hb| hb.id == "spawn:toggle_skip_perms"));
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|hb| hb.id == "spawn:refresh_roster"));
        assert!(dl.texts.iter().any(|t| t.text == "Open Shell"));
    }

    #[test]
    fn loading_empty_roster_and_error_banner_states_render_cleanly() {
        let theme = ThemeTokens::warm();
        let mut model = SpawnModalModel {
            roster_loading: true,
            error: Some("Host 'peer-off' is offline".into()),
            ..SpawnModalModel::default()
        };

        let loading_dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        validate_draw_list(&loading_dl).expect("valid loading modal");
        assert!(loading_dl
            .texts
            .iter()
            .any(|t| t.text == "Loading host roster..."));
        assert!(loading_dl
            .texts
            .iter()
            .any(|t| t.text == "Host 'peer-off' is offline"));
        // Model input remains editable even while roster is loading.
        assert!(loading_dl
            .hit_boxes
            .iter()
            .any(|hb| hb.id == "spawn:field:model"));

        model.roster_loading = false;
        model.roster_error = Some("roster timed out".into());
        let empty_err_dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        validate_draw_list(&empty_err_dl).expect("valid empty-roster error modal");
        assert!(empty_err_dl
            .texts
            .iter()
            .any(|t| t.text == "roster timed out"));
    }

    #[test]
    fn degenerate_and_narrow_viewports_always_validate() {
        let theme = ThemeTokens::high_contrast();
        let mut model = sample_agent_model();
        model.custom_harness_active = true;
        model.error = Some("Validation failed".into());

        for (w, h) in [
            (0.0, 0.0),
            (-10.0, 100.0),
            (f32::NAN, 400.0),
            (100.0, 80.0),
            (320.0, 240.0),
            (480.0, 360.0),
            (800.0, 600.0),
            (1280.0, 800.0),
            (1920.0, 1080.0),
        ] {
            let dl = build_spawn_modal(&model, (w, h), &theme);
            validate_draw_list(&dl)
                .unwrap_or_else(|e| panic!("spawn modal failed validation at ({w}, {h}): {e}"));
        }
    }

    #[test]
    fn serde_roundtrip_and_defaults() {
        let empty: SpawnModalModel = serde_json::from_str("{}").expect("default json");
        assert_eq!(empty.mode, SpawnMode::Agent);
        assert_eq!(empty.focused_field, SpawnField::Name);
        assert_eq!(empty.pick_kinds.len(), DEFAULT_PICK_KINDS.len());
        assert!(!empty.auto_pick_active);
        assert!(!empty.custom_harness_active);
        assert!(empty.trust_workspace);
        assert!(empty.skip_permissions);

        assert_eq!(SpawnField::Backend.as_str(), "backend");
        assert_eq!(SpawnField::Model.as_str(), "model");
        assert_eq!(
            DEFAULT_EFFORT_LEVELS,
            ["default", "low", "medium", "high", "xhigh", "max"]
        );

        let host: SpawnHostChoice = serde_json::from_str(r#"{"host":"node1"}"#).expect("host");
        assert!(host.online);
        assert!(!host.is_local);

        let harness: SpawnHarnessChoice =
            serde_json::from_str(r#"{"backend":"claude","model_count":4}"#).expect("harness");
        assert!(harness.available);
        assert_eq!(harness.pill_label(), "claude · 4");

        let default_model: SpawnModelChoice = serde_json::from_str("{}").expect("default model");
        assert!(default_model.available);
        assert_eq!(default_model.chip_label(), "default");

        let custom_model: SpawnModelChoice =
            serde_json::from_str(r#"{"model":"gemini-4-helium"}"#).expect("custom model");
        assert_eq!(custom_model.chip_label(), "gemini-4-helium");

        let full = sample_agent_model();
        let json = serde_json::to_string(&full).expect("serialize");
        let back: SpawnModalModel = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, full);
    }

    #[test]
    fn caret_position_card_shield_and_selected_effort_and_model_styling() {
        let theme = ThemeTokens::dark();
        let mut model = sample_agent_model();
        model.selected_model = Some(1);
        model.selected_effort = None; // None highlights "default"
        model.name = "builder-agent".into();
        model.name_cursor = Some(3);

        let dl_mid = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        validate_draw_list(&dl_mid).expect("valid mid-caret modal");

        // Dead space inside card corner is shielded by `spawn:card`.
        let card = dl_mid
            .hit_boxes
            .iter()
            .find(|hb| hb.id == "spawn:card")
            .expect("card hit box");
        assert_eq!(
            dl_mid.hit_test(card.rect[0] + 4.0, card.rect[1] + 4.0),
            Some("spawn:card")
        );

        // Selected model chip and `"default"` effort pill get `bg_selected` fill.
        for id in ["spawn:model:1", "spawn:effort:default"] {
            let hb = dl_mid
                .hit_boxes
                .iter()
                .find(|hb| hb.id == id)
                .unwrap_or_else(|| panic!("missing '{id}'"));
            let rect = dl_mid
                .rects
                .iter()
                .find(|r| r.rect == hb.rect)
                .unwrap_or_else(|| panic!("missing rect for '{id}'"));
            assert_eq!(rect.fill, theme.bg_selected.0);
        }

        // Caret rect sits inside `spawn:field:name` and advances rightward when cursor moves to end.
        let name_hb = dl_mid
            .hit_boxes
            .iter()
            .find(|hb| hb.id == "spawn:field:name")
            .expect("name field hit box");
        let find_caret_x = |dl: &UiDrawList| -> f32 {
            dl.rects
                .iter()
                .find(|r| {
                    (r.rect[2] - 1.5).abs() < 0.05
                        && r.rect[0] >= name_hb.rect[0]
                        && r.rect[0] <= name_hb.rect[0] + name_hb.rect[2]
                        && r.rect[1] >= name_hb.rect[1]
                        && r.rect[1] <= name_hb.rect[1] + name_hb.rect[3]
                })
                .expect("focused input caret rect")
                .rect[0]
        };
        let mid_x = find_caret_x(&dl_mid);

        model.name_cursor = None;
        let dl_end = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        let end_x = find_caret_x(&dl_end);
        assert!(
            end_x > mid_x,
            "end-of-text caret ({end_x}) should be right of mid-text caret ({mid_x})"
        );
    }

    #[test]
    fn submitting_state_updates_primary_cta_label() {
        let theme = ThemeTokens::dark();
        let mut model = sample_agent_model();
        model.submitting = true;
        let dl_agent = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        assert!(dl_agent.texts.iter().any(|t| t.text == "Spawning..."));

        model.mode = SpawnMode::Shell;
        let dl_shell = build_spawn_modal(&model, (1280.0, 800.0), &theme);
        assert!(dl_shell.texts.iter().any(|t| t.text == "Opening..."));
    }
}
