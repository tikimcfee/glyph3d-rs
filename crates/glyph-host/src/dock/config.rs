//! Dock sidebar configuration, validation, viewport width clamping, and WM layer synchronization.

use glyph_ui::{DockRowStyle, DockSide, DOCK_COLLAPSED_TAB_SIZE};
use glyph_wm::{LayerAnchor, LayerSurfaceId, WmAction, WmState};
use serde::{Deserialize, Serialize};

/// Minimum expanded dock sidebar width in logical pixels.
pub const DOCK_MIN_WIDTH: f32 = 180.0;
/// Maximum expanded dock sidebar width in logical pixels.
pub const DOCK_MAX_WIDTH: f32 = 480.0;
/// Default expanded dock sidebar width in logical pixels.
pub const DOCK_DEFAULT_WIDTH: f32 = 240.0;
/// Maximum share of output logical width the expanded dock may occupy on narrow viewports.
pub const DOCK_MAX_VIEWPORT_FRACTION: f32 = 0.45;
/// Pointer drag distance (logical px) before a header press becomes a Left <-> Right move drag.
pub const DOCK_MOVE_DEADZONE_PX: f32 = 6.0;

/// The environment variable that picks the dock's row style for a Stage process:
/// `classic` (the default), `compact`, `two-line` or `adaptive`.
pub const DOCK_ROWS_ENV: &str = "GLYPH_STAGE_DOCK_ROWS";

/// The row style [`DOCK_ROWS_ENV`] names, read once; the classic rows when it is unset or
/// names none. Not a stage.json key yet: the quiet styles are being compared, and a key
/// brings a Settings row with it.
#[must_use]
pub fn dock_row_style_from_env() -> DockRowStyle {
    static STYLE: std::sync::OnceLock<DockRowStyle> = std::sync::OnceLock::new();
    *STYLE.get_or_init(|| {
        let raw = std::env::var(DOCK_ROWS_ENV).unwrap_or_default();
        if raw.trim().is_empty() {
            return DockRowStyle::default();
        }
        DockRowStyle::parse(&raw).unwrap_or_else(|| {
            tracing::warn!(
                target: "glyph_host::dock",
                "{DOCK_ROWS_ENV}={raw:?} names no row style; using the classic rows"
            );
            DockRowStyle::default()
        })
    })
}

/// Sorting mode for the Stage dock sidebar's Machine -> Group -> Terminal tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DockGroupSort {
    /// Local machine first, then remote machines A-Z (online before offline); within each
    /// machine `default` -> `agents` -> A-Z groups; open panes first, then hidden A-Z.
    #[default]
    Host,
    /// Machines and groups containing the focused or active-workspace pane bubble to the top,
    /// then other open-pane groups, then hidden-only / empty groups.
    Active,
    /// Alphabetical A-Z by machine name, group name, and terminal display title.
    Name,
}

impl DockGroupSort {
    /// Cycle to the next sort mode (`Host -> Active -> Name -> Host`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Host => Self::Active,
            Self::Active => Self::Name,
            Self::Name => Self::Host,
        }
    }

    /// Short display label rendered on the `GROUPS` sort chip.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Host => "Host",
            Self::Active => "Active",
            Self::Name => "Name",
        }
    }

    /// Canonical lowercase serialization token (`"host"`, `"active"`, `"name"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Active => "active",
            Self::Name => "name",
        }
    }

    /// Parse a case-insensitive sort mode name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "host" => Some(Self::Host),
            "active" => Some(Self::Active),
            "name" => Some(Self::Name),
            _ => None,
        }
    }
}

impl Serialize for DockGroupSort {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DockGroupSort {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "invalid dock.group_sort {raw:?} (expected 'host', 'active', or 'name')"
            ))
        })
    }
}

/// Live-patchable and persistable configuration for the Stage dock sidebar and minimap toggle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockConfig {
    /// Which screen edge the dock sidebar attaches to (`left` or `right`).
    pub side: DockSide,
    /// Expanded sidebar width in logical pixels (`180.0..=480.0`).
    pub width: f32,
    /// Whether the dock sidebar is collapsed to its compact edge pull-tab.
    pub collapsed: bool,
    /// Whether the Stage minimap overlay is visible.
    pub minimap_visible: bool,
    /// Whether hidden (unmounted/background) terminal rows are shown in the dock `GROUPS` tree.
    #[serde(default)]
    pub show_hidden_terminals: bool,
    /// Ordering mode for machines, groups, and terminals in the dock `GROUPS` tree.
    #[serde(default)]
    pub group_sort: DockGroupSort,
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            side: DockSide::Left,
            width: DOCK_DEFAULT_WIDTH,
            collapsed: false,
            minimap_visible: true,
            show_hidden_terminals: false,
            group_sort: DockGroupSort::Host,
        }
    }
}

impl DockConfig {
    /// Validate this dock config directly without constructing a full `StageLiveConfig`.
    pub fn validate(&self) -> Result<(), String> {
        if self.width.is_finite() && (DOCK_MIN_WIDTH..=DOCK_MAX_WIDTH).contains(&self.width) {
            Ok(())
        } else {
            Err(format!(
                "dock.width must be in [{DOCK_MIN_WIDTH}, {DOCK_MAX_WIDTH}] (got {})",
                self.width
            ))
        }
    }
}

/// Effective upper width limit for an output of logical width `viewport_width`.
#[must_use]
pub fn max_dock_width_for_viewport(viewport_width: f32) -> f32 {
    if !viewport_width.is_finite() || viewport_width <= 0.0 {
        return DOCK_MAX_WIDTH;
    }
    let viewport_cap = (viewport_width * DOCK_MAX_VIEWPORT_FRACTION).min(DOCK_MAX_WIDTH);
    if viewport_width * 0.8 < DOCK_MIN_WIDTH {
        (viewport_width * 0.8).max(1.0)
    } else {
        viewport_cap.max(DOCK_MIN_WIDTH)
    }
}

/// Effective rendered/exclusive width for `configured_width` on an output of `viewport_width`.
#[must_use]
pub fn effective_dock_width(configured_width: f32, viewport_width: f32) -> f32 {
    let base = if configured_width.is_finite() {
        configured_width.clamp(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH)
    } else {
        DOCK_DEFAULT_WIDTH
    };
    let hi = max_dock_width_for_viewport(viewport_width);
    let lo = DOCK_MIN_WIDTH.min(hi);
    base.clamp(lo, hi)
}

/// Compute `(anchor, size, exclusive_zone)` for the dock's `LayerSurface` on an output of
/// `viewport_width`.
#[must_use]
pub fn dock_layer_layout(cfg: &DockConfig, viewport_width: f32) -> (LayerAnchor, (f32, f32), f32) {
    if cfg.collapsed {
        let anchor = LayerAnchor {
            top: false,
            bottom: false,
            left: cfg.side == DockSide::Left,
            right: cfg.side == DockSide::Right,
        };
        (anchor, DOCK_COLLAPSED_TAB_SIZE, 0.0)
    } else {
        let anchor = match cfg.side {
            DockSide::Left => LayerAnchor::LEFT_RAIL,
            DockSide::Right => LayerAnchor::RIGHT_RAIL,
        };
        let w = effective_dock_width(cfg.width, viewport_width);
        (anchor, (w, 0.0), w)
    }
}

/// Update one output's dock `LayerSurface` geometry (`anchor`, `size`, `exclusive_zone`,
/// `visible`) for a target `viewport_width` WITHOUT calling `wm.relayout_all()`.
///
/// Used before `WmAction::ResizeOutput` so one OS window resize computes layout once with the
/// already-clamped dock exclusive zone instead of emitting Configure #1 (old dock width) followed
/// by Configure #2 (new clamped dock width).
pub fn sync_output_dock_layer_for_width(
    wm: &mut WmState,
    dock_layer_id: LayerSurfaceId,
    cfg: &DockConfig,
    viewport_width: f32,
) -> bool {
    let (anchor, size, exclusive_zone) = dock_layer_layout(cfg, viewport_width);
    let Some(layer) = wm.layers.get_mut(&dock_layer_id) else {
        return false;
    };
    let geom_changed = layer.anchor != anchor
        || (layer.size.0 - size.0).abs() > 1e-3
        || (layer.size.1 - size.1).abs() > 1e-3
        || (layer.exclusive_zone - exclusive_zone).abs() > 1e-3
        || !layer.visible;
    if geom_changed {
        layer.anchor = anchor;
        layer.size = size;
        layer.exclusive_zone = exclusive_zone;
        layer.visible = true;
    }
    geom_changed
}

/// Synchronize one output's dock and minimap `LayerSurface` entries in `wm` to match `cfg`.
///
/// Returns `true` when any layer geometry or visibility changed.
pub fn sync_output_dock_and_minimap_layers(
    wm: &mut WmState,
    dock_layer_id: LayerSurfaceId,
    minimap_layer_id: LayerSurfaceId,
    cfg: &DockConfig,
) -> bool {
    let mut changed = false;

    if let Some(output_id) = wm.layers.get(&dock_layer_id).map(|l| l.output) {
        let viewport_w = wm
            .outputs
            .get(&output_id)
            .map_or(1600.0, |o| o.logical_size.0);
        changed |= sync_output_dock_layer_for_width(wm, dock_layer_id, cfg, viewport_w);
    }

    if wm
        .layers
        .get(&minimap_layer_id)
        .is_some_and(|l| l.visible != cfg.minimap_visible)
    {
        wm.dispatch(WmAction::SetLayerVisible {
            id: minimap_layer_id,
            visible: cfg.minimap_visible,
        });
        changed = true;
    }

    if changed {
        wm.relayout_all();
    }
    changed
}
