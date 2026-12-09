//! Pure canvas-chrome builders turning plain descriptions into [`Shape`]s and
//! [`Label`]s (`wall/TitleBar.js`, `wall/GroupFrame.js`, `wall/SelectionOverlay.js`,
//! `wall/MapLabels.js`, `wall/WallFullscreen.js`, `wall/StatusWindow.jsx`, and
//! `wall/main.jsx`).
//!
//! Every pixel size in [`ChromeStyle`] is specified in logical CSS pixels and
//! multiplied by [`ChromeView::scale_factor`] (`1.0` standard, `2.0` Retina)
//! when converted to physical screen pixels (`stroke_px`, `corner_radius_px`,
//! `DashStyle`, `LabelHeight::ScreenPx`) or to world units (`px * scale / zoom`).

use std::collections::HashMap;

use glam::Vec2;
use glyph_font::{FamilyId, FontAtlas};
use term_cells::{attrs, rgb, Cursor, CursorShape, Screen};
use wall_core::conn::{PanelConnOverlay, PanelOverlayAction, PanelOverlayTone};
use wall_core::labels::{
    place_labels, Candidate, LabelItem, LabelView, Leader, Placement, ScreenBox,
};
use wall_core::sidebar::AgentStatus;

use super::camera::WallCamera;
use super::labels::{measure_label_width, Label, LabelHeight};
use super::metrics::{CellMetrics, WorldRect};
use super::paper::PaperStyle;
use super::shapes::{
    Corners, DashStyle, DotShape, LeaderShape, PathShape, PolygonShape, RectShape, Shape,
};
use super::srgb_hex;
use super::test_pattern::{write_run, RunStyle, TestPatternChrome, TestPatternTerminal};

/// Visual sizes (in logical CSS pixels unless noted as world units or fractions)
/// and sRGB RGBA colours for all in-scene wall chrome, defaulting to the exact
/// values from the JS wall.
#[derive(Clone, Debug, PartialEq)]
pub struct ChromeStyle {
    // ── Title bar (`wall/TitleBar.js` + `wall/WallNames.js`) ──────────────────
    /// Logical on-screen height of a title bar or group header (`TITLE_BAR_PX = 22`).
    pub title_bar_px: f32,
    /// Maximum world height of a standard title bar (`BAR_ROOM = 1.6` cell rows).
    pub bar_max_world: f32,
    /// Smallest logical pixel height a terminal bar's text may shrink to before
    /// handing off to a map label (`MIN_TEXT_PX = 8`).
    pub min_text_px: f32,
    /// Hysteresis multiplier when returning from map label to bar (`FIT_HYSTERESIS = 1.1`).
    pub fit_hysteresis: f32,
    /// Natural text height as a fraction of bar height (`TEXT_FRACTION = 0.6`).
    pub title_text_fraction: f32,
    /// Horizontal text inset on each end in multiples of bar height (`TEXT_INSET = 0.45`).
    pub title_text_inset: f32,
    /// Extra right-hand room reserved for hover bar buttons, in bar heights (`BAR_BUTTON_ROOM = 3.15`).
    pub title_hover_reserve_bars: f32,
    /// Corner radius of a title bar's top corners, in logical px (`0` = square;
    /// the `cornerRadius` knob, matched by the body's bottom corners).
    pub bar_corner_radius_px: f32,
    pub bar_fill_idle: [f32; 4],
    pub bar_fill_focused: [f32; 4],
    pub bar_fill_hovered: [f32; 4],
    pub bar_fill_focused_hovered: [f32; 4],
    pub bar_text_idle: [f32; 4],
    pub bar_text_focused: [f32; 4],
    pub bar_text_hovered: [f32; 4],
    pub bar_hover_stroke: [f32; 4],
    pub bar_agent_sep_color: [f32; 4],

    // ── Group frame & header (`wall/GroupFrame.js`) ──────────────────────────
    /// World Z offset of a group's header strip above its backdrop (`HEADER_Z_OFFSET = 0.2`).
    pub group_header_z_offset: f32,
    pub group_backdrop_fill: [f32; 4],
    pub group_border_color: [f32; 4],
    pub group_border_px: f32,
    pub group_header_fill_idle: [f32; 4],
    pub group_header_fill_focused: [f32; 4],
    pub group_header_fill_hovered: [f32; 4],
    pub group_header_text_idle: [f32; 4],
    pub group_header_text_focused: [f32; 4],
    pub group_header_text_hovered: [f32; 4],

    // ── Selection outline, lasso & drop preview (`wall/SelectionOverlay.js`) ─
    /// Logical gap outside a selected window (`OUTLINE_GAP = 3`).
    pub selection_gap_px: f32,
    pub selection_stroke_px: f32,
    pub selection_corner_radius_px: f32,
    pub selection_color: [f32; 4],

    // ── Agent-status border ──────────────────────────────────────────────────
    /// Logical width of the coloured band hugging a window whose agent is busy, blocked or
    /// failed ([`AgentStatus::shows_border`]).
    pub status_border_px: f32,

    pub lasso_fill: [f32; 4],
    pub lasso_stroke: [f32; 4],
    pub lasso_stroke_px: f32,
    pub lasso_dash_px: f32,
    pub lasso_gap_px: f32,

    pub drop_stroke_px: f32,
    pub drop_corner_radius_px: f32,
    pub drop_ok_fill: [f32; 4],
    pub drop_ok_stroke: [f32; 4],
    pub drop_refused_fill: [f32; 4],
    pub drop_refused_stroke: [f32; 4],
    pub drop_refused_dash_px: f32,
    pub drop_refused_gap_px: f32,

    // ── Map labels (`wall/MapLabels.js`) ─────────────────────────────────────
    pub map_label_font_px: f32,
    pub map_label_height_px: f32,
    pub map_label_pad_x_px: f32,
    pub map_label_border_px: f32,
    pub map_label_corner_radius_px: f32,
    pub leader_width_px: f32,
    pub leader_dot_radius_px: f32,
    pub map_idle_fill: [f32; 4],
    pub map_idle_border: [f32; 4],
    pub map_idle_text: [f32; 4],
    pub map_idle_leader: [f32; 4],
    pub map_hovered_fill: [f32; 4],
    pub map_hovered_border: [f32; 4],
    pub map_hovered_text: [f32; 4],
    pub map_hovered_leader: [f32; 4],
    pub map_focused_fill: [f32; 4],
    pub map_focused_border: [f32; 4],
    pub map_focused_text: [f32; 4],
    pub map_focused_leader: [f32; 4],

    // ── Notice banner (`wall/main.jsx` + `wall/StatusWindow.jsx`) ────────────
    pub notice_top_px: f32,
    pub notice_edge_margin_px: f32,
    pub notice_max_width_fraction: f32,
    pub notice_font_px: f32,
    pub notice_pad_x_px: f32,
    pub notice_pad_y_px: f32,
    pub notice_border_px: f32,
    pub notice_corner_radius_px: f32,
    pub notice_amber_fill: [f32; 4],
    pub notice_amber_border: [f32; 4],
    pub notice_amber_text: [f32; 4],
    pub notice_red_fill: [f32; 4],
    pub notice_red_border: [f32; 4],
    pub notice_red_text: [f32; 4],

    // ── Fullscreen veil (`wall/WallFullscreen.js` + `wall/index.html`) ───────
    /// Veil RGBA colour (`#07080b` at `BACKDROP_OPACITY = 0.90`).
    pub veil_fill: [f32; 4],
}

impl Default for ChromeStyle {
    fn default() -> Self {
        Self {
            title_bar_px: 22.0,
            bar_max_world: 1.6,
            min_text_px: 8.0,
            fit_hysteresis: 1.1,
            title_text_fraction: 0.60,
            title_text_inset: 0.45,
            title_hover_reserve_bars: 3.15,
            bar_corner_radius_px: 0.0,
            bar_fill_idle: srgb_hex(0x1f2633, 1.0),
            bar_fill_focused: srgb_hex(0x16402c, 1.0),
            bar_fill_hovered: srgb_hex(0x273042, 1.0),
            bar_fill_focused_hovered: srgb_hex(0x1c4f37, 1.0),
            bar_text_idle: srgb_hex(0xc4ccd8, 1.0),
            bar_text_focused: srgb_hex(0x8ef0b8, 1.0),
            bar_text_hovered: srgb_hex(0xe6e9ef, 1.0),
            bar_hover_stroke: srgb_hex(0x4e596f, 0.95),
            bar_agent_sep_color: srgb_hex(0x6b7383, 1.0),

            group_header_z_offset: 0.2,
            group_backdrop_fill: srgb_hex(0x0d1017, 1.0),
            group_border_color: srgb_hex(0x262d3a, 1.0),
            group_border_px: 1.0,
            group_header_fill_idle: srgb_hex(0x121722, 1.0),
            group_header_fill_focused: srgb_hex(0x12261d, 1.0),
            group_header_fill_hovered: srgb_hex(0x181f2e, 1.0),
            group_header_text_idle: srgb_hex(0x8b95a7, 1.0),
            group_header_text_focused: srgb_hex(0x8ef0b8, 1.0),
            group_header_text_hovered: srgb_hex(0xc4ccd8, 1.0),

            selection_gap_px: 3.0,
            selection_stroke_px: 1.25,
            selection_corner_radius_px: 3.0,
            selection_color: srgb_hex(0x8ab4f8, 0.85),

            status_border_px: 2.0,

            lasso_fill: srgb_hex(0x8ab4f8, 0.06),
            lasso_stroke: srgb_hex(0x8ab4f8, 0.85),
            lasso_stroke_px: 1.0,
            lasso_dash_px: 4.0,
            lasso_gap_px: 3.0,

            drop_stroke_px: 2.0,
            drop_corner_radius_px: 3.0,
            drop_ok_fill: srgb_hex(0x8ab4f8, 0.14),
            drop_ok_stroke: srgb_hex(0x8ab4f8, 0.85),
            drop_refused_fill: srgb_hex(0xf08070, 0.08),
            drop_refused_stroke: srgb_hex(0xf08070, 0.85),
            drop_refused_dash_px: 6.0,
            drop_refused_gap_px: 4.0,

            map_label_font_px: 12.0,
            map_label_height_px: 18.0,
            map_label_pad_x_px: 6.0,
            map_label_border_px: 1.0,
            map_label_corner_radius_px: 4.0,
            leader_width_px: 1.0,
            leader_dot_radius_px: 2.0,
            map_idle_fill: srgb_hex(0x181d27, 0.94),
            map_idle_border: srgb_hex(0x323b4c, 1.0),
            map_idle_text: srgb_hex(0xc4ccd8, 1.0),
            map_idle_leader: srgb_hex(0x8c9bb4, 0.65),
            map_hovered_fill: srgb_hex(0x1f2634, 0.96),
            map_hovered_border: srgb_hex(0x4e596f, 1.0),
            map_hovered_text: srgb_hex(0xe6e9ef, 1.0),
            map_hovered_leader: srgb_hex(0xb4c3dc, 0.80),
            map_focused_fill: srgb_hex(0x102c1f, 0.95),
            map_focused_border: srgb_hex(0x2f7a52, 1.0),
            map_focused_text: srgb_hex(0x8ef0b8, 1.0),
            map_focused_leader: srgb_hex(0x6ee7a0, 0.80),

            notice_top_px: 44.0,
            notice_edge_margin_px: 12.0,
            notice_max_width_fraction: 0.80,
            notice_font_px: 12.0,
            notice_pad_x_px: 10.0,
            notice_pad_y_px: 5.0,
            notice_border_px: 1.0,
            notice_corner_radius_px: 5.0,
            notice_amber_fill: srgb_hex(0x2a1a12, 0.96),
            notice_amber_border: srgb_hex(0x5a3422, 1.0),
            notice_amber_text: srgb_hex(0xf0b089, 1.0),
            notice_red_fill: srgb_hex(0x2a1416, 0.96),
            notice_red_border: srgb_hex(0x6e2b32, 1.0),
            notice_red_text: srgb_hex(0xf28b82, 1.0),

            veil_fill: srgb_hex(0x07080b, 0.90),
        }
    }
}

/// Camera zoom and display scale factor shared across chrome builders.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeView {
    /// Physical screen pixels per world unit (`WallCamera::zoom`).
    pub zoom: f32,
    /// Display backing scale factor (`1.0` standard, `2.0` Retina).
    pub scale_factor: f32,
}

impl ChromeView {
    pub const fn new(zoom: f32, scale_factor: f32) -> Self {
        Self { zoom, scale_factor }
    }

    #[inline]
    pub fn safe_zoom(self) -> f32 {
        if self.zoom.is_finite() && self.zoom > 0.0 {
            self.zoom
        } else {
            24.0
        }
    }

    #[inline]
    pub fn safe_scale(self) -> f32 {
        if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
            self.scale_factor
        } else {
            1.0
        }
    }

    /// Convert a logical CSS-pixel measurement to physical screen pixels.
    #[inline]
    pub fn phys_px(self, css_px: f32) -> f32 {
        css_px * self.safe_scale()
    }

    /// Convert a logical CSS-pixel measurement to world units at `zoom`.
    #[inline]
    pub fn css_to_world(self, css_px: f32) -> f32 {
        self.phys_px(css_px) / self.safe_zoom()
    }
}

impl Default for ChromeView {
    fn default() -> Self {
        Self {
            zoom: 24.0,
            scale_factor: 1.0,
        }
    }
}

/// Font metrics, mutable [`FontAtlas`], and active [`FamilyId`] bundled for
/// chrome builders that measure or emit text [`Label`]s.
pub struct ChromeFonts<'a> {
    pub metrics: CellMetrics,
    pub atlas: &'a mut FontAtlas,
    pub family: FamilyId,
}

impl<'a> ChromeFonts<'a> {
    pub fn new(metrics: CellMetrics, atlas: &'a mut FontAtlas, family: FamilyId) -> Self {
        Self {
            metrics,
            atlas,
            family,
        }
    }
}

fn agent_status_srgb(status: AgentStatus) -> [f32; 4] {
    match status {
        AgentStatus::Waiting => srgb_hex(0xf2b45a, 1.0),
        AgentStatus::Error => srgb_hex(0xef6f6c, 1.0),
        AgentStatus::Processing => srgb_hex(0x7fb0ff, 1.0),
        AgentStatus::Idle => srgb_hex(0x8ef0b8, 1.0),
        AgentStatus::Offline => srgb_hex(0xe3b341, 1.0),
        AgentStatus::Unknown => srgb_hex(0x8b95a7, 1.0),
        AgentStatus::Ended => srgb_hex(0x5d6574, 1.0),
    }
}

/// Unproject a physical-pixel screen rectangle (`left <= right`, `top <= bottom`,
/// origin top-left, `+Y` down) into a [`WorldRect`] (`+Y` up).
pub fn phys_screen_rect_to_world(
    camera: &WallCamera,
    viewport: (u32, u32),
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
) -> WorldRect {
    let tl = camera.screen_to_world(Vec2::new(left, top), viewport);
    let br = camera.screen_to_world(Vec2::new(right, bottom), viewport);
    WorldRect::new(Vec2::new(tl.x, br.y), Vec2::new(br.x, tl.y))
}

/// Unproject a logical CSS-pixel [`ScreenBox`] (from `wall_core::labels` or
/// `wall_core::camera`) into a [`WorldRect`], multiplying by `scale_factor`.
pub fn screen_box_to_world_rect(
    box_css: ScreenBox,
    camera: &WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
) -> WorldRect {
    let s = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    phys_screen_rect_to_world(
        camera,
        viewport,
        box_css.left as f32 * s,
        box_css.top as f32 * s,
        box_css.right as f32 * s,
        box_css.bottom as f32 * s,
    )
}

/// Project a [`WorldRect`] (`+Y` up) into a logical CSS-pixel [`ScreenBox`]
/// (`+Y` down) for [`wall_core::labels::place_labels`], dividing physical
/// screen coordinates by `scale_factor`.
pub fn world_rect_to_screen_box(
    rect: WorldRect,
    camera: &WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
) -> ScreenBox {
    let inv_s = if scale_factor.is_finite() && scale_factor > 0.0 {
        1.0 / f64::from(scale_factor)
    } else {
        1.0
    };
    let tl = camera.world_to_screen(Vec2::new(rect.min.x, rect.max.y), viewport);
    let br = camera.world_to_screen(Vec2::new(rect.max.x, rect.min.y), viewport);
    ScreenBox::new(
        f64::from(tl.x) * inv_s,
        f64::from(tl.y) * inv_s,
        f64::from(br.x) * inv_s,
        f64::from(br.y) * inv_s,
    )
}

// ── 1. Title Bar (`wall/TitleBar.js` + `wall/WallNames.js` + `TerminalWall.js`) ──

/// Format an agent-attached terminal's combined title (`<name> · <status>`,
/// matching `TerminalWall.titleOf` in `wall/TerminalWall.js`).
pub fn format_agent_title(name: &str, status: AgentStatus) -> String {
    let suffix = format!(" · {}", status.word());
    if name.ends_with(&suffix) {
        name.to_string()
    } else {
        format!("{name}{suffix}")
    }
}

/// Plain-data description of a terminal's title bar.
#[derive(Clone, Debug, PartialEq)]
pub struct TitleBarDesc<'a> {
    /// World rectangle of the terminal's body panel (`strip` sits immediately above `body_rect.max.y`).
    pub body_rect: WorldRect,
    /// Exact world rectangle of the title bar strip from `wall-core` (`None` computes it from
    /// `body_rect`, `style`, `view`, and `max_world_height` for standalone pattern callers).
    pub strip_rect: Option<WorldRect>,
    /// World depth of the terminal.
    pub z: f32,
    /// Base title string (or pre-formatted title).
    pub title: &'a str,
    /// Optional rmuxai agent status when attached (`Some(status)` renders `<name> · <status>` with coloured status word).
    pub agent_status: Option<AgentStatus>,
    /// Whether this terminal holds keyboard focus.
    pub focused: bool,
    /// Whether the pointer currently hovers this terminal.
    pub hovered: bool,
    /// Whether this terminal belongs to the multi-terminal selection.
    pub selected: bool,
    /// Whether the bar should draw its text (`false` when a map label carries the name instead).
    pub name_visible: bool,
    /// Previous frame's fit state for `FIT_HYSTERESIS` (`true` on first frame).
    pub prev_fits: bool,
    /// Optional per-terminal world height cap (e.g. split `bar_room`; `Some(0.0)` suppresses the bar; `None` uses `style.bar_max_world`).
    pub max_world_height: Option<f32>,
    /// Reserve right-hand space for hover bar buttons (`true` reserves `style.title_hover_reserve_bars * bar_h`; automatically enabled when `hovered`).
    pub reserve_button_room: bool,
    /// Optional non-`Live` connection-state badge rendered on the right of the title bar
    /// `(label, tone, clickable)`. `None` for live terminals.
    pub conn_pill: Option<(&'a str, PanelOverlayTone, bool)>,
    /// Whether the pointer currently hovers this title bar's clickable connection badge.
    pub conn_pill_hovered: bool,
}

impl<'a> TitleBarDesc<'a> {
    pub fn new(body_rect: WorldRect, z: f32, title: &'a str) -> Self {
        Self {
            body_rect,
            strip_rect: None,
            z,
            title,
            agent_status: None,
            focused: false,
            hovered: false,
            selected: false,
            name_visible: true,
            prev_fits: true,
            max_world_height: None,
            reserve_button_room: false,
            conn_pill: None,
            conn_pill_hovered: false,
        }
    }
}

/// Computed geometry and fit verdict returned by [`push_title_bar`] / [`build_title_bar`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TitleBarLayoutOut {
    /// World rectangle occupied by the title bar strip (`height == 0` when hidden by `max_world_height == Some(0.0)`).
    pub strip_rect: WorldRect,
    /// Combined window rectangle (`body_rect` union `strip_rect`).
    pub window_rect: WorldRect,
    /// Resolved world line height of the title text (`0.0` if empty or zero room).
    pub text_world_height: f32,
    /// Whether the full title fits at or above `min_text_px` (with `fit_hysteresis`).
    pub name_fits: bool,
    /// World rectangle of the clickable non-`Live` title-bar badge, when emitted and clickable.
    pub conn_pill_rect: Option<WorldRect>,
}

/// Compute a title bar's world height (`min(title_bar_px * scale_factor / zoom, max_world)`).
pub fn title_bar_world_height(
    style: &ChromeStyle,
    view: ChromeView,
    max_world_override: Option<f32>,
) -> f32 {
    let cap = max_world_override.unwrap_or(style.bar_max_world);
    if !cap.is_finite() || cap <= 0.0 {
        return 0.0;
    }
    view.css_to_world(style.title_bar_px).min(cap)
}

/// Append a terminal title bar's [`Shape`] and [`Label`]s into `shapes` and `labels`.
pub fn push_title_bar(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &TitleBarDesc<'_>,
) -> TitleBarLayoutOut {
    let (strip, bar_h) = match desc.strip_rect {
        Some(r) => (r, r.height()),
        None => {
            let h = title_bar_world_height(style, view, desc.max_world_height);
            let r = WorldRect::new(
                Vec2::new(desc.body_rect.min.x, desc.body_rect.max.y),
                Vec2::new(desc.body_rect.max.x, desc.body_rect.max.y + h),
            );
            (r, h)
        }
    };
    if bar_h <= 0.0 || strip.width() <= 0.0 {
        let collapsed = WorldRect::new(
            Vec2::new(desc.body_rect.min.x, desc.body_rect.max.y),
            Vec2::new(desc.body_rect.max.x, desc.body_rect.max.y),
        );
        return TitleBarLayoutOut {
            strip_rect: collapsed,
            window_rect: desc.body_rect,
            text_world_height: 0.0,
            name_fits: false,
            conn_pill_rect: None,
        };
    }
    let fill = match (desc.focused, desc.hovered) {
        (true, true) => style.bar_fill_focused_hovered,
        (true, false) => style.bar_fill_focused,
        (false, true) => style.bar_fill_hovered,
        (false, false) => style.bar_fill_idle,
    };
    let text_color = if desc.focused {
        style.bar_text_focused
    } else if desc.hovered {
        style.bar_text_hovered
    } else {
        style.bar_text_idle
    };
    shapes.push(Shape::Rect(RectShape {
        rect: strip,
        z: desc.z,
        fill: Some(fill),
        stroke: None,
        stroke_px: 0.0,
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(style.bar_corner_radius_px),
        corners: Corners::TOP,
    }));

    let full_title = match desc.agent_status {
        Some(st) => format_agent_title(desc.title, st),
        None => desc.title.to_string(),
    };
    let inset = bar_h * style.title_text_inset;
    let reserve = if desc.hovered || desc.reserve_button_room {
        style.title_hover_reserve_bars * bar_h
    } else {
        0.0
    };

    // Optional compact non-`Live` connection-state badge placed left of the hover-button reserve.
    let mut conn_pill_reserve = 0.0_f32;
    let mut conn_pill_rect = None;
    if let Some((pill_text, tone, clickable)) = desc.conn_pill {
        let pill_text_h = bar_h * 0.50;
        let pill_h = bar_h * 0.72;
        let pill_pad_x = bar_h * 0.30;
        let text_w = measure_label_width(
            fonts.metrics,
            fonts.atlas,
            fonts.family,
            pill_text,
            pill_text_h,
        );
        let pill_w = text_w + 2.0 * pill_pad_x;
        let avail_for_pill = (strip.width() - reserve - 2.0 * inset).max(0.0);
        if desc.name_visible && pill_w > 0.0 && pill_w <= avail_for_pill {
            let gap = bar_h * 0.30;
            let pill_max_x = strip.max.x - reserve - gap;
            let pill_min_x = pill_max_x - pill_w;
            let pill_mid_y = strip.center().y;
            let rect = WorldRect::new(
                Vec2::new(pill_min_x, pill_mid_y - 0.5 * pill_h),
                Vec2::new(pill_max_x, pill_mid_y + 0.5 * pill_h),
            );
            let (p_fill, p_border, p_text) = conn_tone_colors(tone, desc.conn_pill_hovered);
            let z_pill = desc.z + 0.01;
            shapes.push(Shape::Rect(RectShape {
                rect,
                z: z_pill,
                fill: Some(p_fill),
                stroke: Some(p_border),
                stroke_px: view.phys_px(1.0),
                dash: DashStyle::SOLID,
                corner_radius_px: view.phys_px(3.0),
                corners: Corners::ALL,
            }));
            labels.push(
                Label::new(
                    pill_text.to_string(),
                    Vec2::new(rect.min.x + pill_pad_x, pill_mid_y + 0.5 * pill_text_h),
                    LabelHeight::World(pill_text_h),
                    p_text,
                    z_pill,
                )
                .with_clip(rect),
            );
            conn_pill_reserve = pill_w + gap;
            if clickable {
                conn_pill_rect = Some(rect);
            }
        }
    }

    let room = (strip.width() - 2.0 * inset - reserve - conn_pill_reserve).max(0.0);
    let natural_h = bar_h * style.title_text_fraction;
    let full_w = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        &full_title,
        natural_h,
    );
    let text_h = if room <= 0.0 {
        0.0
    } else if full_w > room && full_w > 1e-6 {
        natural_h * (room / full_w)
    } else {
        natural_h
    };

    let phys_line_px = text_h * view.safe_zoom();
    let floor_phys_px = view.phys_px(style.min_text_px)
        * if desc.prev_fits {
            1.0
        } else {
            style.fit_hysteresis
        };
    let name_fits = full_title.is_empty() || (room > 0.0 && phys_line_px >= floor_phys_px);

    if desc.name_visible && name_fits && text_h > 1e-5 && !full_title.is_empty() {
        let x0 = strip.min.x + inset;
        let top_y = strip.center().y + 0.5 * text_h;
        let clip_rect = WorldRect::new(
            Vec2::new(strip.min.x, strip.min.y),
            Vec2::new(
                (strip.max.x - reserve - conn_pill_reserve).max(strip.min.x),
                strip.max.y,
            ),
        );
        if let Some(st) = desc.agent_status {
            let suffix = format!(" · {}", st.word());
            let base_name = full_title.strip_suffix(&suffix).unwrap_or(desc.title);
            let w_name =
                measure_label_width(fonts.metrics, fonts.atlas, fonts.family, base_name, text_h);
            let sep = " · ";
            let w_sep = measure_label_width(fonts.metrics, fonts.atlas, fonts.family, sep, text_h);
            if !base_name.is_empty() {
                labels.push(
                    Label::new(
                        base_name.to_string(),
                        Vec2::new(x0, top_y),
                        LabelHeight::World(text_h),
                        text_color,
                        desc.z,
                    )
                    .with_clip(clip_rect),
                );
            }
            labels.push(
                Label::new(
                    sep,
                    Vec2::new(x0 + w_name, top_y),
                    LabelHeight::World(text_h),
                    style.bar_agent_sep_color,
                    desc.z,
                )
                .with_clip(clip_rect),
            );
            labels.push(
                Label::new(
                    st.word(),
                    Vec2::new(x0 + w_name + w_sep, top_y),
                    LabelHeight::World(text_h),
                    agent_status_srgb(st),
                    desc.z,
                )
                .with_clip(clip_rect),
            );
        } else {
            labels.push(
                Label::new(
                    full_title,
                    Vec2::new(x0, top_y),
                    LabelHeight::World(text_h),
                    text_color,
                    desc.z,
                )
                .with_clip(clip_rect),
            );
        }
    }

    TitleBarLayoutOut {
        strip_rect: strip,
        window_rect: desc.body_rect.union(strip),
        text_world_height: text_h,
        name_fits,
        conn_pill_rect,
    }
}

/// Standalone title-bar builder returning `(TitleBarLayoutOut, Vec<Shape>, Vec<Label<'static>>)`.
pub fn build_title_bar(
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &TitleBarDesc<'_>,
) -> (TitleBarLayoutOut, Vec<Shape>, Vec<Label<'static>>) {
    let mut shapes = Vec::with_capacity(1);
    let mut labels = Vec::with_capacity(3);
    let layout = push_title_bar(&mut shapes, &mut labels, fonts, style, view, desc);
    (layout, shapes, labels)
}

// ── 2. Group Frame & Header (`wall/GroupFrame.js`) ────────────────────────────

/// Plain-data description of a group's backdrop frame and header strip.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupFrameDesc<'a> {
    /// Padded world rectangle enclosing the group's shown member windows (`backdrop` rect).
    pub backdrop_rect: WorldRect,
    /// Exact world rectangle of the group's header strip from `wall-core` (`None` computes it
    /// above `backdrop_rect` from `style` and `view` for standalone pattern callers).
    pub header_rect: Option<WorldRect>,
    /// World depth of the backdrop (`header` sits at `z + style.group_header_z_offset`).
    pub z: f32,
    /// Group header title string.
    pub name: &'a str,
    /// True when one of the group's members holds focus.
    pub focused: bool,
    /// True when the pointer hovers the group's header strip.
    pub hovered: bool,
    /// How many groups hold this one (0 when it is not nested): each level's
    /// backdrop is a shade lighter than the one it sits in.
    pub level: usize,
    /// Where the title must end, world x: a team's chips start there.
    pub title_right: Option<f32>,
}

/// How much lighter, per sRGB channel, each nested level's backdrop is.
const NEST_LIFT: f32 = 0.035;

/// Geometry returned by [`push_group_frame`] / [`build_group_frame`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroupFrameLayoutOut {
    pub backdrop_rect: WorldRect,
    pub header_rect: WorldRect,
    pub full_rect: WorldRect,
}

/// Append a group's backdrop rectangle, header strip, and shrunk-to-fit header
/// [`Label`] into `shapes` and `labels`.
pub fn push_group_frame(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &GroupFrameDesc<'_>,
) -> GroupFrameLayoutOut {
    let border_px = view.phys_px(style.group_border_px);
    shapes.push(Shape::Rect(RectShape {
        rect: desc.backdrop_rect,
        z: desc.z,
        fill: Some({
            let [r, g, b, a] = style.group_backdrop_fill;
            let lift = NEST_LIFT * desc.level.min(8) as f32;
            [
                (r + lift).min(1.0),
                (g + lift).min(1.0),
                (b + lift).min(1.0),
                a,
            ]
        }),
        stroke: Some(style.group_border_color),
        stroke_px: border_px,
        dash: DashStyle::SOLID,
        corner_radius_px: 0.0,
        corners: Corners::ALL,
    }));

    let (header_rect, bar_h) = match desc.header_rect {
        Some(r) => (r, r.height()),
        None => {
            let h = title_bar_world_height(style, view, None);
            let r = WorldRect::new(
                Vec2::new(desc.backdrop_rect.min.x, desc.backdrop_rect.max.y),
                Vec2::new(desc.backdrop_rect.max.x, desc.backdrop_rect.max.y + h),
            );
            (r, h)
        }
    };
    let header_z = desc.z + style.group_header_z_offset;
    let header_fill = if desc.focused {
        style.group_header_fill_focused
    } else if desc.hovered {
        style.group_header_fill_hovered
    } else {
        style.group_header_fill_idle
    };
    let header_text = if desc.focused {
        style.group_header_text_focused
    } else if desc.hovered {
        style.group_header_text_hovered
    } else {
        style.group_header_text_idle
    };
    let header_stroke = if desc.hovered {
        style.bar_hover_stroke
    } else {
        style.group_border_color
    };

    if bar_h > 0.0 && header_rect.width() > 0.0 {
        shapes.push(Shape::Rect(RectShape {
            rect: header_rect,
            z: header_z,
            fill: Some(header_fill),
            stroke: Some(header_stroke),
            stroke_px: border_px,
            dash: DashStyle::SOLID,
            corner_radius_px: 0.0,
            corners: Corners::ALL,
        }));

        // `GroupFrame.js` passes `minTextPx: 0`, so a group header always shrinks
        // its title to fit rather than handing off to a map label.
        let inset = bar_h * style.title_text_inset;
        let right = desc
            .title_right
            .map_or(header_rect.max.x, |r| r.min(header_rect.max.x));
        let room = (right - header_rect.min.x - 2.0 * inset).max(0.0);
        let natural_h = bar_h * style.title_text_fraction;
        let full_w = measure_label_width(
            fonts.metrics,
            fonts.atlas,
            fonts.family,
            desc.name,
            natural_h,
        );
        let text_h = if room <= 0.0 {
            0.0
        } else if full_w > room && full_w > 1e-6 {
            natural_h * (room / full_w)
        } else {
            natural_h
        };
        if text_h > 1e-5 && !desc.name.is_empty() {
            labels.push(
                Label::new(
                    desc.name.to_string(),
                    Vec2::new(
                        header_rect.min.x + inset,
                        header_rect.center().y + 0.5 * text_h,
                    ),
                    LabelHeight::World(text_h),
                    header_text,
                    header_z,
                )
                .with_clip(header_rect),
            );
        }
    }

    GroupFrameLayoutOut {
        backdrop_rect: desc.backdrop_rect,
        header_rect,
        full_rect: desc.backdrop_rect.union(header_rect),
    }
}

/// Standalone group-frame builder returning `(GroupFrameLayoutOut, Vec<Shape>, Vec<Label<'static>>)`.
pub fn build_group_frame(
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &GroupFrameDesc<'_>,
) -> (GroupFrameLayoutOut, Vec<Shape>, Vec<Label<'static>>) {
    let mut shapes = Vec::with_capacity(2);
    let mut labels = Vec::with_capacity(1);
    let layout = push_group_frame(&mut shapes, &mut labels, fonts, style, view, desc);
    (layout, shapes, labels)
}

// ── 2b. Team chips (`wall_core::team_chips`, 2026-12-05) ─────────────────────

/// One team chip as chrome draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct TeamChipDesc<'a> {
    pub rect: WorldRect,
    /// Its text (empty: a bare pill) and that text's world height.
    pub label: &'a str,
    pub text_height: f32,
    /// The task's state (`open`, `in_progress`, `review`, `green`, `blocked`;
    /// empty for the "+N" chip).
    pub state: &'a str,
    pub blocked_by_decision: bool,
    /// Hovered: its `full` title is shown above it.
    pub hovered: bool,
    pub full: &'a str,
    /// The fleet's work is stale: drawn dimmed.
    pub stale: bool,
}

/// A chip's fill for a task state.
pub fn team_chip_fill(state: &str) -> [f32; 4] {
    match state {
        "open" => [0.36, 0.42, 0.52, 0.95],
        "in_progress" => [0.24, 0.45, 0.80, 0.95],
        "review" => [0.52, 0.36, 0.80, 0.95],
        "green" => [0.24, 0.62, 0.38, 0.95],
        "blocked" => [0.78, 0.30, 0.28, 0.95],
        _ => [0.30, 0.32, 0.36, 0.9],
    }
}

/// Append a team header's chips: a rounded pill per chip, filled by its
/// task's state, its label, an amber dot when it waits on a decision, and the
/// full title above a hovered one.
pub fn push_team_chips(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    view: ChromeView,
    chips: &[TeamChipDesc<'_>],
    z: f32,
) {
    for c in chips {
        let dim = |mut rgba: [f32; 4]| {
            if c.stale {
                rgba[3] *= 0.45;
            }
            rgba
        };
        shapes.push(Shape::Rect(RectShape {
            rect: c.rect,
            z,
            fill: Some(dim(team_chip_fill(c.state))),
            stroke: c.hovered.then_some([0.95, 0.97, 1.0, 0.9]),
            stroke_px: view.phys_px(1.0),
            dash: DashStyle::SOLID,
            corner_radius_px: view.phys_px(4.0),
            corners: Corners::ALL,
        }));
        if !c.label.is_empty() && c.text_height > 0.0 {
            let pad = (c.rect.height() - c.text_height) * 0.5;
            labels.push(
                Label::new(
                    c.label.to_string(),
                    Vec2::new(
                        c.rect.min.x + pad.max(c.rect.height() * 0.2),
                        c.rect.center().y + 0.5 * c.text_height,
                    ),
                    LabelHeight::World(c.text_height),
                    dim([0.97, 0.98, 1.0, 1.0]),
                    z + 0.002,
                )
                .with_clip(c.rect),
            );
        }
        if c.blocked_by_decision {
            shapes.push(Shape::Dot(DotShape {
                center: Vec2::new(c.rect.max.x, c.rect.max.y),
                z: z + 0.003,
                color: [0.98, 0.74, 0.24, 1.0],
                radius_px: view.phys_px(3.0),
            }));
        }
        if c.hovered && !c.full.is_empty() {
            // The full title in a pill just above the chip, a fixed size on
            // screen (readable even when the chip is a bare pill).
            let h = view.css_to_world(20.0);
            let text_h = view.css_to_world(12.0);
            let w = measure_label_width(fonts.metrics, fonts.atlas, fonts.family, c.full, text_h)
                + h * 0.8;
            let min = Vec2::new(c.rect.min.x, c.rect.max.y + h * 0.25);
            let tip = WorldRect::new(min, min + Vec2::new(w, h));
            shapes.push(Shape::Rect(RectShape {
                rect: tip,
                z: z + 0.01,
                fill: Some([0.10, 0.11, 0.14, 0.96]),
                stroke: Some([0.55, 0.60, 0.70, 0.9]),
                stroke_px: view.phys_px(1.0),
                dash: DashStyle::SOLID,
                corner_radius_px: view.phys_px(4.0),
                corners: Corners::ALL,
            }));
            labels.push(Label::new(
                c.full.to_string(),
                Vec2::new(tip.min.x + h * 0.4, tip.center().y + 0.5 * text_h),
                LabelHeight::World(text_h),
                [0.95, 0.96, 0.98, 1.0],
                z + 0.012,
            ));
        }
    }
}

// ── 3. Selection Outline (`wall/SelectionOverlay.js`) ─────────────────────────

/// Plain-data description of a selection outline around one selected window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SelectionOutlineDesc {
    /// World rectangle of the selected window (typically `body_rect.union(strip_rect)`).
    pub window_rect: WorldRect,
    /// World depth of the outline.
    pub z: f32,
}

/// Append a selection outline (`selection_gap_px` outside `window_rect`) to `shapes`,
/// returning the expanded outline world rectangle.
pub fn push_selection_outline(
    shapes: &mut Vec<Shape>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: SelectionOutlineDesc,
) -> WorldRect {
    let gap_world = view.css_to_world(style.selection_gap_px);
    let rect = desc.window_rect.expand(gap_world);
    shapes.push(Shape::Rect(RectShape {
        rect,
        z: desc.z,
        fill: None,
        stroke: Some(style.selection_color),
        stroke_px: view.phys_px(style.selection_stroke_px),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(style.selection_corner_radius_px),
        corners: Corners::ALL,
    }));
    rect
}

/// Standalone selection-outline builder returning `Vec<Shape>`.
pub fn build_selection_outline(
    style: &ChromeStyle,
    view: ChromeView,
    desc: SelectionOutlineDesc,
) -> Vec<Shape> {
    let mut shapes = Vec::with_capacity(1);
    push_selection_outline(&mut shapes, style, view, desc);
    shapes
}

// ── 3b. Agent-status border ───────────────────────────────────────────────────

/// Plain-data description of the status border around one terminal window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StatusBorderDesc {
    /// World rectangle of the window (body, plus its title strip when one shows).
    pub window_rect: WorldRect,
    /// Status of the agent the terminal runs or is attached to.
    pub status: AgentStatus,
    /// World depth (the terminal's own, so a window stacked above covers it).
    pub z: f32,
    /// Logical corner radius of the window the band hugs.
    pub window_corner_radius_px: f32,
}

/// Append a band of `style.status_border_px` in the status colour hugging `window_rect` from
/// outside, returning its outer world rectangle; `None` (and nothing drawn) for a status that
/// keeps the plain border ([`AgentStatus::shows_border`]).
pub fn push_status_border(
    shapes: &mut Vec<Shape>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: StatusBorderDesc,
) -> Option<WorldRect> {
    if !desc.status.shows_border() || style.status_border_px <= 0.0 {
        return None;
    }
    // A rect's stroke is drawn inward from its edge: grow the rect by the band so the band
    // sits just outside the window and never over its cells or title.
    let rect = desc
        .window_rect
        .expand(view.css_to_world(style.status_border_px));
    shapes.push(Shape::Rect(RectShape {
        rect,
        z: desc.z,
        fill: None,
        stroke: Some(agent_status_srgb(desc.status)),
        stroke_px: view.phys_px(style.status_border_px),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(desc.window_corner_radius_px + style.status_border_px),
        corners: Corners::ALL,
    }));
    Some(rect)
}

// ── 4. Lasso (`wall/SelectionOverlay.js`) ─────────────────────────────────────

/// Plain-data description of an active selection lasso polygon in world space.
#[derive(Clone, Debug, PartialEq)]
pub struct LassoDesc<'a> {
    pub points: &'a [Vec2],
    pub z: f32,
}

/// Append a translucent dashed selection lasso polygon to `shapes`.
pub fn push_lasso(
    shapes: &mut Vec<Shape>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: LassoDesc<'_>,
) {
    if desc.points.len() < 2 {
        return;
    }
    shapes.push(Shape::Polygon(PolygonShape {
        points: desc.points.to_vec(),
        z: desc.z,
        fill: Some(style.lasso_fill),
        stroke: style.lasso_stroke,
        stroke_px: view.phys_px(style.lasso_stroke_px),
        dash: DashStyle::new(
            view.phys_px(style.lasso_dash_px),
            view.phys_px(style.lasso_gap_px),
        ),
    }));
}

/// Standalone lasso builder returning `Vec<Shape>`.
pub fn build_lasso(style: &ChromeStyle, view: ChromeView, desc: LassoDesc<'_>) -> Vec<Shape> {
    let mut shapes = Vec::with_capacity(1);
    push_lasso(&mut shapes, style, view, desc);
    shapes
}

// ── 5. Drop Preview (`wall/SelectionOverlay.js`) ──────────────────────────────

/// Plain-data description of a tile/split drop-target preview rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DropPreviewDesc {
    pub rect: WorldRect,
    pub z: f32,
    /// `true` = accepted (solid blue border + blue tint); `false` = refused (dashed red border + coral tint).
    pub accepted: bool,
}

/// Append an accepted or refused drop-preview rectangle to `shapes`.
pub fn push_drop_preview(
    shapes: &mut Vec<Shape>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: DropPreviewDesc,
) {
    if desc.rect.width() <= 0.0 || desc.rect.height() <= 0.0 {
        return;
    }
    let (fill, stroke, dash) = if desc.accepted {
        (style.drop_ok_fill, style.drop_ok_stroke, DashStyle::SOLID)
    } else {
        (
            style.drop_refused_fill,
            style.drop_refused_stroke,
            DashStyle::new(
                view.phys_px(style.drop_refused_dash_px),
                view.phys_px(style.drop_refused_gap_px),
            ),
        )
    };
    shapes.push(Shape::Rect(RectShape {
        rect: desc.rect,
        z: desc.z,
        fill: Some(fill),
        stroke: Some(stroke),
        stroke_px: view.phys_px(style.drop_stroke_px),
        dash,
        corner_radius_px: view.phys_px(style.drop_corner_radius_px),
        corners: Corners::ALL,
    }));
}

/// Standalone drop-preview builder returning `Vec<Shape>`.
pub fn build_drop_preview(
    style: &ChromeStyle,
    view: ChromeView,
    desc: DropPreviewDesc,
) -> Vec<Shape> {
    let mut shapes = Vec::with_capacity(1);
    push_drop_preview(&mut shapes, style, view, desc);
    shapes
}

// ── 5b. Graph edges (`wall.graph`, 2026-11-28) ──────────────────────────────────

/// What a graph edge says, as chrome draws it (`wall_core::graph::EdgeKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphEdgeStyle {
    /// Solid slate: `to` was spawned by `from`.
    Spawn,
    /// Faint dashed green, thicker the more were sent: the history of messages
    /// `from` sent `to` (`messageHistory`; a message itself travels as a flight).
    Message,
    /// Dotted amber: drawn on purpose.
    Link,
}

/// One relationship between two windows: its curve in world units, routed by
/// `wall_core::bundle` from `from`'s window to `to`'s.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphEdgeDesc<'a> {
    pub points: &'a [Vec2],
    pub z: f32,
    pub style: GraphEdgeStyle,
    /// Messages sent (1 for spawn and link).
    pub count: u32,
    /// A tie line being drawn crosses it: drawn bright.
    pub lit: bool,
}

/// Append a graph edge: its curve and a dot where it arrives.
pub fn push_graph_edge(shapes: &mut Vec<Shape>, view: ChromeView, desc: &GraphEdgeDesc<'_>) {
    let (color, width, dash) = match desc.style {
        GraphEdgeStyle::Spawn => ([0.56, 0.66, 0.86, 0.55], 1.5, DashStyle::SOLID),
        GraphEdgeStyle::Message => (
            [0.43, 0.90, 0.63, 0.28],
            1.25 + (desc.count.max(1) as f32).log2().min(3.0) * 0.4,
            DashStyle::new(view.phys_px(6.0), view.phys_px(4.0)),
        ),
        GraphEdgeStyle::Link => (
            [0.96, 0.76, 0.36, 0.75],
            1.75,
            DashStyle::new(view.phys_px(2.0), view.phys_px(3.0)),
        ),
    };
    let Some(&end) = desc.points.last() else {
        return;
    };
    let (color, width) = if desc.lit {
        ([0.95, 0.97, 1.0, 0.95], width + 1.5)
    } else {
        (color, width)
    };
    shapes.push(Shape::Path(PathShape {
        points: desc.points.to_vec(),
        z: desc.z,
        color,
        width_px: view.phys_px(width),
        dash,
    }));
    shapes.push(Shape::Dot(DotShape {
        center: end,
        z: desc.z,
        color: [color[0], color[1], color[2], (color[3] + 0.35).min(0.9)],
        radius_px: view.phys_px(if desc.style == GraphEdgeStyle::Message {
            2.0
        } else {
            3.0
        }),
    }));
}

/// One message travelling between two windows, where it is this frame
/// (`wall_core::wall::MessageFlightFrame`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MessageFlightDesc<'a> {
    /// The stretch of its route just behind it, ending at `head`.
    pub trail: &'a [Vec2],
    pub head: Vec2,
    /// `1.0` while it travels, fading to `0.0` once it has arrived.
    pub alpha: f32,
    pub z: f32,
}

/// Append a message in flight: a bright head and the trail it leaves along its
/// route, both fading as it arrives. (Room for the message object, with a from
/// and a to, to be drawn here later.)
pub fn push_message_flight(
    shapes: &mut Vec<Shape>,
    view: ChromeView,
    desc: &MessageFlightDesc<'_>,
) {
    let a = desc.alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    if desc.trail.len() >= 2 {
        shapes.push(Shape::Path(PathShape {
            points: desc.trail.to_vec(),
            z: desc.z,
            color: [0.43, 0.90, 0.63, 0.7 * a],
            width_px: view.phys_px(2.5),
            dash: DashStyle::SOLID,
        }));
    }
    shapes.push(Shape::Dot(DotShape {
        center: desc.head,
        z: desc.z + 0.005,
        color: [0.75, 1.0, 0.85, 0.95 * a],
        radius_px: view.phys_px(5.0),
    }));
}

/// A clip on the graph's wires (`wall.clip.*`), as chrome draws it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipDesc {
    /// The bar's two ends, across its wires.
    pub a: Vec2,
    pub b: Vec2,
    pub z: f32,
    pub pinned: bool,
    /// No wire runs through it this frame.
    pub ghosted: bool,
}

/// Append a clip: a thick bar across its wires (faint and dashed when no wire
/// runs through it), with a dot at its middle when it is pinned.
pub fn push_clip(shapes: &mut Vec<Shape>, view: ChromeView, desc: &ClipDesc) {
    let (color, dash) = if desc.ghosted {
        (
            [0.82, 0.86, 0.94, 0.35],
            DashStyle::new(view.phys_px(3.0), view.phys_px(3.0)),
        )
    } else {
        ([0.86, 0.90, 0.97, 0.95], DashStyle::SOLID)
    };
    shapes.push(Shape::Path(PathShape {
        points: vec![desc.a, desc.b],
        z: desc.z,
        color,
        width_px: view.phys_px(5.0),
        dash,
    }));
    if desc.pinned {
        shapes.push(Shape::Dot(DotShape {
            center: (desc.a + desc.b) * 0.5,
            z: desc.z + 0.005,
            color: [0.96, 0.76, 0.36, color[3]],
            radius_px: view.phys_px(3.0),
        }));
    }
}

/// Append the tie line being drawn: dashed white, or red when letting go
/// would remove a clip.
pub fn push_tie_line(
    shapes: &mut Vec<Shape>,
    view: ChromeView,
    a: Vec2,
    b: Vec2,
    removes: bool,
    z: f32,
) {
    shapes.push(Shape::Path(PathShape {
        points: vec![a, b],
        z,
        color: if removes {
            [0.96, 0.36, 0.36, 0.95]
        } else {
            [0.95, 0.97, 1.0, 0.9]
        },
        width_px: view.phys_px(2.0),
        dash: DashStyle::new(view.phys_px(5.0), view.phys_px(4.0)),
    }));
}

/// Append a tie mark across the wires sharing a run between two clips.
pub fn push_tie_mark(shapes: &mut Vec<Shape>, view: ChromeView, a: Vec2, b: Vec2, z: f32) {
    shapes.push(Shape::Path(PathShape {
        points: vec![a, b],
        z,
        color: [0.86, 0.90, 0.97, 0.7],
        width_px: view.phys_px(2.0),
        dash: DashStyle::SOLID,
    }));
}

// ── 6. Map Label with Pill and Leader (`wall/MapLabels.js` + `wall_core::labels`) ──

/// Measure the logical CSS-pixel `(width, height)` of a map-label pill for `text`,
/// ready to pass into [`wall_core::labels::LabelItem`].
pub fn measure_map_label_css(
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    text: &str,
) -> (f64, f64) {
    let text_w_css = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        text,
        style.map_label_font_px,
    );
    let w = (f64::from(text_w_css).ceil()) + 2.0 * f64::from(style.map_label_pad_x_px) + 2.0;
    (w, f64::from(style.map_label_height_px))
}

/// How a map label's pill and optional leader line are positioned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MapLabelGeometry {
    /// Already resolved in world space (`pill_min` is the bottom-left corner of
    /// the pill in world units, or pass `pill_rect` via [`MapLabelGeometry::WorldPill`];
    /// `leader` is `(from_on_pill, to_on_target)`).
    WorldPill {
        pill_rect: WorldRect,
        leader: Option<(Vec2, Vec2)>,
    },
    /// World bottom-left corner of the pill, auto-sizing width/height from the
    /// text and `ChromeStyle` at `view`.
    WorldAutoSize {
        pill_min: Vec2,
        leader_to: Option<Vec2>,
    },
    /// Logical CSS-pixel [`Placement`] produced by `wall_core::labels::place_labels`,
    /// unprojected through `camera` and `viewport` (physical px).
    Placed {
        placement: Placement,
        camera: WallCamera,
        viewport: (u32, u32),
    },
}

/// Plain-data description of one map label.
#[derive(Clone, Debug, PartialEq)]
pub struct MapLabelDesc<'a> {
    pub text: &'a str,
    pub focused: bool,
    pub hovered: bool,
    /// World depth of the pill (`leader` draws slightly behind at `z - 0.1`).
    pub z: f32,
    pub geometry: MapLabelGeometry,
}

/// Append a map-label pill, its `ScreenPx` [`Label`], and its optional [`LeaderShape`]
/// (segment + anchor dot) into `shapes` and `labels`, returning the pill's [`WorldRect`].
pub fn push_map_label(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &MapLabelDesc<'_>,
) -> WorldRect {
    let font_phys_px = view.phys_px(style.map_label_font_px);
    let text_h_world = font_phys_px / view.safe_zoom();
    let pad_x_world = view.css_to_world(style.map_label_pad_x_px);

    let (pill_rect, leader_pts): (WorldRect, Option<(Vec2, Vec2)>) = match desc.geometry {
        MapLabelGeometry::WorldPill { pill_rect, leader } => (pill_rect, leader),
        MapLabelGeometry::WorldAutoSize {
            pill_min,
            leader_to,
        } => {
            let text_w_world = measure_label_width(
                fonts.metrics,
                fonts.atlas,
                fonts.family,
                desc.text,
                text_h_world,
            );
            let pill_w = text_w_world + 2.0 * pad_x_world;
            let pill_h = view.css_to_world(style.map_label_height_px);
            let pill = WorldRect::new(pill_min, pill_min + Vec2::new(pill_w, pill_h));
            let leader = leader_to.map(|target_pt| {
                // Connect from nearest point on pill border to target_pt.
                let from = Vec2::new(
                    target_pt.x.clamp(pill.min.x, pill.max.x),
                    target_pt.y.clamp(pill.min.y, pill.max.y),
                );
                (from, target_pt)
            });
            (pill, leader)
        }
        MapLabelGeometry::Placed {
            placement,
            camera,
            viewport,
        } => {
            let s = view.safe_scale();
            let pill = screen_box_to_world_rect(placement.label_box, &camera, viewport, s);
            let leader = placement.leader.map(|Leader { x1, y1, x2, y2 }| {
                let from =
                    camera.screen_to_world(Vec2::new(x1 as f32 * s, y1 as f32 * s), viewport);
                let to = camera.screen_to_world(Vec2::new(x2 as f32 * s, y2 as f32 * s), viewport);
                (from, to)
            });
            (pill, leader)
        }
    };

    let (fill, border, text_col, leader_col) = if desc.focused {
        (
            style.map_focused_fill,
            style.map_focused_border,
            style.map_focused_text,
            style.map_focused_leader,
        )
    } else if desc.hovered {
        (
            style.map_hovered_fill,
            style.map_hovered_border,
            style.map_hovered_text,
            style.map_hovered_leader,
        )
    } else {
        (
            style.map_idle_fill,
            style.map_idle_border,
            style.map_idle_text,
            style.map_idle_leader,
        )
    };

    if let Some((from, to)) = leader_pts {
        shapes.push(Shape::Leader(LeaderShape {
            from,
            to,
            z: desc.z - 0.1,
            color: leader_col,
            width_px: view.phys_px(style.leader_width_px),
            dot_radius_px: view.phys_px(style.leader_dot_radius_px),
            dash: DashStyle::SOLID,
        }));
    }

    shapes.push(Shape::Rect(RectShape {
        rect: pill_rect,
        z: desc.z,
        fill: Some(fill),
        stroke: Some(border),
        stroke_px: view.phys_px(style.map_label_border_px),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(style.map_label_corner_radius_px),
        corners: Corners::ALL,
    }));

    if !desc.text.is_empty() && pill_rect.width() > 0.0 && pill_rect.height() > 0.0 {
        let text_w_world = measure_label_width(
            fonts.metrics,
            fonts.atlas,
            fonts.family,
            desc.text,
            text_h_world,
        );
        let text_x =
            (pill_rect.center().x - 0.5 * text_w_world).max(pill_rect.min.x + pad_x_world * 0.5);
        let text_top_y = pill_rect.center().y + 0.5 * text_h_world;
        labels.push(
            Label::new(
                desc.text.to_string(),
                Vec2::new(text_x, text_top_y),
                LabelHeight::ScreenPx(font_phys_px),
                text_col,
                desc.z,
            )
            .with_clip(pill_rect),
        );
    }

    pill_rect
}

/// Standalone map-label builder returning `(WorldRect, Vec<Shape>, Vec<Label<'static>>)`.
pub fn build_map_label(
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &MapLabelDesc<'_>,
) -> (WorldRect, Vec<Shape>, Vec<Label<'static>>) {
    let mut shapes = Vec::with_capacity(2);
    let mut labels = Vec::with_capacity(1);
    let rect = push_map_label(&mut shapes, &mut labels, fonts, style, view, desc);
    (rect, shapes, labels)
}

// ── 7. Notice Banner (`wall/main.jsx` + `wall/StatusWindow.jsx`) ──────────────

/// Visual severity of a top-of-wall notice banner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NoticeKind {
    /// Warm amber notice (fullscreen adoption reminder, restarting daemon, etc.).
    #[default]
    Amber,
    /// Red error/refusal notice (refused attach, refused clipboard paste, lost daemon).
    Red,
}

/// Plain-data description of a top-of-viewport notice banner.
#[derive(Clone, Debug, PartialEq)]
pub struct NoticeDesc<'a> {
    pub text: &'a str,
    pub kind: NoticeKind,
    /// Camera used to unproject the screen-pinned banner into world space.
    pub camera: WallCamera,
    /// Physical pixel viewport `(width, height)`.
    pub viewport: (u32, u32),
    /// World depth of the banner (above canvas terminals and fullscreen veil).
    pub z: f32,
    /// Optional logical CSS-pixel left inset from docked left panels (`0.0` if none).
    pub left_inset_css_px: f32,
    /// Optional logical CSS-pixel right inset from docked right panels (`0.0` if none).
    pub right_inset_css_px: f32,
    /// Optional override for logical CSS-pixel top offset (`None` = `style.notice_top_px`).
    pub top_css_px: Option<f32>,
}

impl<'a> NoticeDesc<'a> {
    pub fn new(
        text: &'a str,
        kind: NoticeKind,
        camera: WallCamera,
        viewport: (u32, u32),
        z: f32,
    ) -> Self {
        Self {
            text,
            kind,
            camera,
            viewport,
            z,
            left_inset_css_px: 0.0,
            right_inset_css_px: 0.0,
            top_css_px: None,
        }
    }
}

/// Append a screen-pinned top notice banner (`Shape::Rect` + clipped [`Label`])
/// into `shapes` and `labels`, returning the banner's [`WorldRect`].
pub fn push_notice(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &NoticeDesc<'_>,
) -> Option<WorldRect> {
    if desc.text.is_empty() || desc.viewport.0 == 0 || desc.viewport.1 == 0 {
        return None;
    }
    let vp_w = desc.viewport.0 as f32;
    let edge_px = view.phys_px(style.notice_edge_margin_px);
    let avail_left = (view.phys_px(desc.left_inset_css_px) + edge_px).min(vp_w);
    let avail_right =
        (vp_w - view.phys_px(desc.right_inset_css_px) - edge_px).max(avail_left + 32.0);
    let avail_w = (avail_right - avail_left).max(32.0);
    let max_pill_w = (avail_w * style.notice_max_width_fraction).max(32.0);

    let natural_font_px = view.phys_px(style.notice_font_px);
    let pad_x_px = view.phys_px(style.notice_pad_x_px);
    let pad_y_px = view.phys_px(style.notice_pad_y_px);

    // Measure text in physical pixels (`height_world = natural_font_px` gives width in physical px!).
    let natural_text_w_px = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        desc.text,
        natural_font_px,
    );
    let max_text_w_px = (max_pill_w - 2.0 * pad_x_px).max(16.0);
    // Shrink font slightly if the notice exceeds 80% of viewport width so the whole message stays readable.
    let font_px = if natural_text_w_px > max_text_w_px && natural_text_w_px > 1e-4 {
        (natural_font_px * (max_text_w_px / natural_text_w_px)).max(view.phys_px(8.0))
    } else {
        natural_font_px
    };
    let text_w_px =
        measure_label_width(fonts.metrics, fonts.atlas, fonts.family, desc.text, font_px)
            .min(max_text_w_px);
    let pill_w_px = (text_w_px + 2.0 * pad_x_px).min(max_pill_w);
    let pill_h_px = natural_font_px + 2.0 * pad_y_px;

    let center_x_px = 0.5 * (avail_left + avail_right);
    let left_px = center_x_px - 0.5 * pill_w_px;
    let right_px = center_x_px + 0.5 * pill_w_px;
    let top_px = view.phys_px(desc.top_css_px.unwrap_or(style.notice_top_px));
    let bottom_px = top_px + pill_h_px;

    let pill_world = phys_screen_rect_to_world(
        &desc.camera,
        desc.viewport,
        left_px,
        top_px,
        right_px,
        bottom_px,
    );

    let (fill, border, text_col) = match desc.kind {
        NoticeKind::Amber => (
            style.notice_amber_fill,
            style.notice_amber_border,
            style.notice_amber_text,
        ),
        NoticeKind::Red => (
            style.notice_red_fill,
            style.notice_red_border,
            style.notice_red_text,
        ),
    };

    shapes.push(Shape::Rect(RectShape {
        rect: pill_world,
        z: desc.z,
        fill: Some(fill),
        stroke: Some(border),
        stroke_px: view.phys_px(style.notice_border_px),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(style.notice_corner_radius_px),
        corners: Corners::ALL,
    }));

    let text_h_world = font_px / desc.camera.zoom.max(1e-4);
    let pad_x_world = pad_x_px / desc.camera.zoom.max(1e-4);
    labels.push(
        Label::new(
            desc.text.to_string(),
            Vec2::new(
                pill_world.min.x + pad_x_world,
                pill_world.center().y + 0.5 * text_h_world,
            ),
            LabelHeight::ScreenPx(font_px),
            text_col,
            desc.z,
        )
        .with_clip(pill_world),
    );

    Some(pill_world)
}

/// Standalone notice builder returning `(Option<WorldRect>, Vec<Shape>, Vec<Label<'static>>)`.
pub fn build_notice(
    fonts: &mut ChromeFonts<'_>,
    style: &ChromeStyle,
    view: ChromeView,
    desc: &NoticeDesc<'_>,
) -> (Option<WorldRect>, Vec<Shape>, Vec<Label<'static>>) {
    let mut shapes = Vec::with_capacity(1);
    let mut labels = Vec::with_capacity(1);
    let rect = push_notice(&mut shapes, &mut labels, fonts, style, view, desc);
    (rect, shapes, labels)
}

// ── 7b. Scrolled-back Indicator (pill in `AgentViewOverlay.jsx` `liveChip` palette + right-edge thumb) ──

/// Plain-data description of a terminal's scrolled-back indicator overlay.
///
/// Emits nothing when `offset == 0 && !viewing` so live terminals stay completely
/// clean (matching the JS wall's `TerminalGrid` / `TitleBar`). When scrolled into
/// history (`viewing || offset > 0`), draws a subtle right-edge thumb (when `max > 0`)
/// and a compact top-right `↑<offset>` pill styled in `wall/AgentViewOverlay.jsx`'s
/// `liveChip` palette (`#1a3026` fill, `#356b4f` border, `#8ef0b8` text).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbackIndicatorDesc {
    /// World rectangle of the terminal's body panel (`TerminalFrame::body_rect`).
    pub body_rect: WorldRect,
    /// World depth of the terminal (indicator renders slightly in front).
    pub z: f32,
    /// Rows scrolled back from the live bottom (`0` = live).
    pub offset: u64,
    /// Deepest scrollback offset currently available (`0` if unknown).
    pub max: u64,
    /// Visible row count of the terminal grid (proportions the scrollbar thumb).
    pub visible_rows: u16,
    /// `true` while showing a scrollback view (`REPAINT_FLAG_VIEW`).
    pub viewing: bool,
    /// Whether this terminal holds keyboard focus.
    pub focused: bool,
    /// Whether the pointer is currently hovering the jump-to-live badge.
    pub hovered: bool,
}

/// Append a scrolled-back position thumb and compact `↑<offset>` badge inside
/// `desc.body_rect`. Returns the badge's world rect if one was emitted.
pub fn push_scrollback_indicator(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    view: ChromeView,
    desc: &ScrollbackIndicatorDesc,
) -> Option<WorldRect> {
    if (!desc.viewing && desc.offset == 0)
        || desc.body_rect.width() <= 0.0
        || desc.body_rect.height() <= 0.0
    {
        return None;
    }

    let zoom = view.safe_zoom();
    let sf = view.safe_scale();
    let body_w_css = desc.body_rect.width() * zoom / sf;
    let body_h_css = desc.body_rect.height() * zoom / sf;

    // 1. Subtle right-edge scrollback thumb when total history depth is known.
    let mut has_thumb = false;
    if desc.max > 0 && desc.offset > 0 && body_w_css >= 28.0 && body_h_css >= 24.0 {
        let thumb_w = view.css_to_world(3.0);
        let inset_x = view.css_to_world(3.0);
        let inset_y = view.css_to_world(4.0);
        let track_h = (desc.body_rect.height() - 2.0 * inset_y).max(0.0);
        if track_h > 1e-4 {
            let vis = f32::from(desc.visible_rows.max(1));
            let total = vis + desc.max as f32;
            let min_thumb = view.css_to_world(14.0).min(track_h);
            let thumb_h = (track_h * (vis / total)).clamp(min_thumb, track_h);
            let frac_from_top =
                (desc.max.saturating_sub(desc.offset) as f32 / desc.max as f32).clamp(0.0, 1.0);
            let thumb_top = (desc.body_rect.max.y - inset_y) - frac_from_top * (track_h - thumb_h);
            let thumb_rect = WorldRect::new(
                Vec2::new(
                    desc.body_rect.max.x - inset_x - thumb_w,
                    thumb_top - thumb_h,
                ),
                Vec2::new(desc.body_rect.max.x - inset_x, thumb_top),
            );
            let thumb_fill = if desc.focused {
                srgb_hex(0x8ef0b8, 0.55)
            } else {
                srgb_hex(0x8b95a7, 0.45)
            };
            shapes.push(Shape::Rect(RectShape {
                rect: thumb_rect,
                z: desc.z + 0.02,
                fill: Some(thumb_fill),
                stroke: None,
                stroke_px: 0.0,
                dash: DashStyle::SOLID,
                corner_radius_px: view.phys_px(1.5),
                corners: Corners::ALL,
            }));
            has_thumb = true;
        }
    }

    // 2. Compact top-right scrolled badge in the JS `AgentViewOverlay` `liveChip` palette.
    if body_w_css < 96.0 || body_h_css < 36.0 {
        return None;
    }

    let badge_text = if desc.offset > 0 {
        if body_w_css >= 140.0 {
            format!("↑{} · live", desc.offset)
        } else {
            format!("↑{}", desc.offset)
        }
    } else if body_w_css >= 160.0 {
        "↑ history · live".to_string()
    } else {
        "↑ history".to_string()
    };
    let font_css = 10.5_f32;
    let font_phys = view.phys_px(font_css);
    let text_h_world = font_phys / zoom;
    let pad_x = view.css_to_world(5.0);
    let pill_h = view.css_to_world(16.0);
    let text_w = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        &badge_text,
        text_h_world,
    );
    let max_pill_w = (desc.body_rect.width() - view.css_to_world(16.0)).max(0.0);
    let pill_w = (text_w + 2.0 * pad_x).min(max_pill_w);
    if pill_w <= 2.0 * pad_x {
        return None;
    }

    let right_inset = view.css_to_world(if has_thumb { 9.0 } else { 6.0 });
    let top_inset = view.css_to_world(5.0);
    let max_x = desc.body_rect.max.x - right_inset;
    let max_y = desc.body_rect.max.y - top_inset;
    let pill_rect = WorldRect::new(
        Vec2::new(max_x - pill_w, max_y - pill_h),
        Vec2::new(max_x, max_y),
    );
    let z_pill = desc.z + 0.03;

    // Exact `wall/AgentViewOverlay.jsx` `liveChip` colours (#1a3026 / #356b4f / #8ef0b8),
    // subtly lifted on pointer hover to signal the jump-to-live click action.
    let (pill_fill, pill_border) = if desc.hovered {
        (srgb_hex(0x234435, 0.96), srgb_hex(0x4ca074, 1.0))
    } else {
        (srgb_hex(0x1a3026, 0.94), srgb_hex(0x356b4f, 1.0))
    };
    shapes.push(Shape::Rect(RectShape {
        rect: pill_rect,
        z: z_pill,
        fill: Some(pill_fill),
        stroke: Some(pill_border),
        stroke_px: view.phys_px(1.0),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(2.0),
        corners: Corners::ALL,
    }));
    labels.push(
        Label::new(
            badge_text,
            Vec2::new(
                pill_rect.min.x + pad_x,
                pill_rect.center().y + 0.5 * text_h_world,
            ),
            LabelHeight::ScreenPx(font_phys),
            srgb_hex(0x8ef0b8, 1.0),
            z_pill,
        )
        .with_clip(pill_rect),
    );

    Some(pill_rect)
}

/// Palette tuple `(fill, border, text)` for a connection-state badge, card border, or button.
fn conn_tone_colors(tone: PanelOverlayTone, hovered: bool) -> ([f32; 4], [f32; 4], [f32; 4]) {
    match tone {
        PanelOverlayTone::Amber => (
            srgb_hex(if hovered { 0x563e18 } else { 0x3d2c12 }, 0.96),
            srgb_hex(0xe3b341, 0.95),
            srgb_hex(0xf2cc60, 1.0),
        ),
        PanelOverlayTone::Red => (
            srgb_hex(if hovered { 0x572126 } else { 0x3d171a }, 0.96),
            srgb_hex(0xe5534b, 0.95),
            srgb_hex(0xff8b85, 1.0),
        ),
        PanelOverlayTone::Muted => (
            srgb_hex(if hovered { 0x323b4c } else { 0x242b38 }, 0.95),
            srgb_hex(0x637085, 0.90),
            srgb_hex(0xd6dde8, 1.0),
        ),
    }
}

/// Plain-data description of a non-`Live` cleared panel overlay or dismissible `[exited]` card.
///
/// All text, tone, and action choices come straight from `wall_core::conn::PanelConnState::overlay`;
/// this builder carries zero connection-state logic so every renderer stays thin and consistent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConnOverlayDesc<'a> {
    /// World rectangle of the cleared terminal body panel.
    pub body_rect: WorldRect,
    /// World depth of the terminal.
    pub z: f32,
    /// Precomputed overlay copy, tone, and optional action from `wall-core`.
    pub overlay: &'a PanelConnOverlay,
    /// Whether the pointer currently hovers the overlay's action button (`Retry` / `Dismiss`).
    pub action_hovered: bool,
    /// Bottom corner radius of the panel in logical CSS px (`described.corner_radius`).
    pub corner_radius_px: f32,
    /// True when the panel sits under a title bar (keeps top corners square).
    pub square_top: bool,
}

/// Append a cleared dark panel surface, tone-colored border, centered status/exit card, and
/// optional clickable `Retry` / `Dismiss` button inside `desc.body_rect`.
///
/// Returns the clickable button's world rectangle when emitted.
pub fn push_conn_overlay(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    view: ChromeView,
    desc: &ConnOverlayDesc<'_>,
) -> Option<WorldRect> {
    if desc.body_rect.width() <= 0.0 || desc.body_rect.height() <= 0.0 {
        return None;
    }

    let (_, accent_border, heading_color) = conn_tone_colors(desc.overlay.tone, false);
    let panel_corners = if desc.square_top {
        Corners::BOTTOM
    } else {
        Corners::ALL
    };
    let z_panel = desc.z + 0.01;
    // Solid dark cleared panel surface + tone accent border (zero faded ghost text).
    shapes.push(Shape::Rect(RectShape {
        rect: desc.body_rect,
        z: z_panel,
        fill: Some(srgb_hex(0x0d1016, 0.96)),
        stroke: Some([accent_border[0], accent_border[1], accent_border[2], 0.80]),
        stroke_px: view.phys_px(1.5),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(desc.corner_radius_px),
        corners: panel_corners,
    }));

    let zoom = view.safe_zoom();
    let sf = view.safe_scale();
    let body_w_css = desc.body_rect.width() * zoom / sf;
    let body_h_css = desc.body_rect.height() * zoom / sf;
    if body_w_css < 90.0 || body_h_css < 48.0 {
        return None;
    }

    let margin_w = view.css_to_world(12.0);
    let max_card_w = (desc.body_rect.width() - 2.0 * margin_w).max(0.0);
    let max_card_h = (desc.body_rect.height() - 2.0 * margin_w).max(0.0);
    if max_card_w <= 1e-4 || max_card_h <= 1e-4 {
        return None;
    }

    let pad_x = view.css_to_world(16.0);
    let pad_y = view.css_to_world(12.0);
    let gap_y = view.css_to_world(6.0);
    let head_natural = view.css_to_world(13.0);
    let detail_natural = view.css_to_world(11.0);
    let btn_text_h = view.css_to_world(11.0);
    let btn_h = view.css_to_world(22.0);
    let btn_pad_x = view.css_to_world(12.0);

    let head_w_nat = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        &desc.overlay.heading,
        head_natural,
    );
    let detail_w_nat = if desc.overlay.detail.is_empty() {
        0.0
    } else {
        measure_label_width(
            fonts.metrics,
            fonts.atlas,
            fonts.family,
            &desc.overlay.detail,
            detail_natural,
        )
    };
    let btn_label = desc.overlay.action.map(|a| match a {
        PanelOverlayAction::Retry => "Retry",
        PanelOverlayAction::Dismiss => "Dismiss",
    });
    let btn_w = btn_label.map_or(0.0, |lbl| {
        measure_label_width(fonts.metrics, fonts.atlas, fonts.family, lbl, btn_text_h)
            + 2.0 * btn_pad_x
    });

    let desired_inner_w = head_w_nat
        .max(detail_w_nat)
        .max(btn_w)
        .max(view.css_to_world(120.0));
    let card_w = (desired_inner_w + 2.0 * pad_x).min(max_card_w);
    let inner_w = (card_w - 2.0 * pad_x).max(1e-4);

    let head_h = if head_w_nat > inner_w && head_w_nat > 1e-6 {
        head_natural * (inner_w / head_w_nat)
    } else {
        head_natural
    };
    let detail_h = if desc.overlay.detail.is_empty() {
        0.0
    } else if detail_w_nat > inner_w && detail_w_nat > 1e-6 {
        detail_natural * (inner_w / detail_w_nat)
    } else {
        detail_natural
    };
    let show_detail = !desc.overlay.detail.is_empty()
        && detail_h > 1e-5
        && (head_h + gap_y + detail_h + 2.0 * pad_y <= max_card_h);
    let base_h = head_h + if show_detail { gap_y + detail_h } else { 0.0 };
    let show_btn = btn_label.is_some()
        && body_h_css >= 76.0
        && btn_w <= inner_w
        && (base_h + gap_y * 1.4 + btn_h + 2.0 * pad_y <= max_card_h);

    let mut content_h = base_h;
    if show_btn {
        content_h += gap_y * 1.4 + btn_h;
    }
    let card_h = (content_h + 2.0 * pad_y).min(max_card_h);
    let center = desc.body_rect.center();
    let card_rect = WorldRect::new(
        Vec2::new(center.x - 0.5 * card_w, center.y - 0.5 * card_h),
        Vec2::new(center.x + 0.5 * card_w, center.y + 0.5 * card_h),
    );
    let z_card = desc.z + 0.02;
    shapes.push(Shape::Rect(RectShape {
        rect: card_rect,
        z: z_card,
        fill: Some(srgb_hex(0x131822, 0.96)),
        stroke: Some([accent_border[0], accent_border[1], accent_border[2], 0.55]),
        stroke_px: view.phys_px(1.0),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(6.0),
        corners: Corners::ALL,
    }));

    let mut cursor_y = center.y + 0.5 * content_h;
    let head_w = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        &desc.overlay.heading,
        head_h,
    );
    labels.push(
        Label::new(
            desc.overlay.heading.clone(),
            Vec2::new(center.x - 0.5 * head_w, cursor_y),
            LabelHeight::World(head_h),
            heading_color,
            z_card + 0.01,
        )
        .with_clip(card_rect),
    );
    cursor_y -= head_h;

    if show_detail {
        cursor_y -= gap_y;
        let det_w = measure_label_width(
            fonts.metrics,
            fonts.atlas,
            fonts.family,
            &desc.overlay.detail,
            detail_h,
        );
        labels.push(
            Label::new(
                desc.overlay.detail.clone(),
                Vec2::new(center.x - 0.5 * det_w, cursor_y),
                LabelHeight::World(detail_h),
                srgb_hex(0x9aa5b5, 1.0),
                z_card + 0.01,
            )
            .with_clip(card_rect),
        );
        cursor_y -= detail_h;
    }

    if let (true, Some(lbl)) = (show_btn, btn_label) {
        cursor_y -= gap_y * 1.4;
        let btn_rect = WorldRect::new(
            Vec2::new(center.x - 0.5 * btn_w, cursor_y - btn_h),
            Vec2::new(center.x + 0.5 * btn_w, cursor_y),
        );
        let (btn_fill, btn_border, btn_text) =
            conn_tone_colors(desc.overlay.tone, desc.action_hovered);
        let z_btn = z_card + 0.015;
        shapes.push(Shape::Rect(RectShape {
            rect: btn_rect,
            z: z_btn,
            fill: Some(btn_fill),
            stroke: Some(btn_border),
            stroke_px: view.phys_px(1.0),
            dash: DashStyle::SOLID,
            corner_radius_px: view.phys_px(4.0),
            corners: Corners::ALL,
        }));
        let lbl_w = measure_label_width(fonts.metrics, fonts.atlas, fonts.family, lbl, btn_text_h);
        labels.push(
            Label::new(
                lbl.to_string(),
                Vec2::new(
                    center.x - 0.5 * lbl_w,
                    btn_rect.center().y + 0.5 * btn_text_h,
                ),
                LabelHeight::World(btn_text_h),
                btn_text,
                z_btn + 0.005,
            )
            .with_clip(btn_rect),
        );
        return Some(btn_rect);
    }

    None
}

/// Plain-data description of a 2-step resize-take confirmation prompt floated over a live
/// non-owner terminal panel when the user drags a border owned by another device.
#[derive(Clone, Copy, Debug)]
pub struct ResizeConfirmCardDesc<'a> {
    pub body_rect: WorldRect,
    pub z: f32,
    pub confirm: &'a wall_core::conn::ResizeTakeConfirm,
    pub confirm_hovered: bool,
    pub cancel_hovered: bool,
}

/// Hit rectangles of the `"Take & resize"` and `"Cancel"` buttons emitted by
/// [`push_resize_confirm_card`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResizeConfirmCardHits {
    pub card_rect: WorldRect,
    pub confirm_rect: WorldRect,
    pub cancel_rect: WorldRect,
}

/// Append a compact floating 2-step `"Owned by <device> · Take & resize?"` confirmation card
/// inside `desc.body_rect` above the live terminal cells, returning the hit rects of both buttons.
pub fn push_resize_confirm_card(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    view: ChromeView,
    desc: &ResizeConfirmCardDesc<'_>,
) -> Option<ResizeConfirmCardHits> {
    if desc.body_rect.width() <= 0.0 || desc.body_rect.height() <= 0.0 {
        return None;
    }
    let zoom = view.safe_zoom();
    let sf = view.safe_scale();
    let body_w_css = desc.body_rect.width() * zoom / sf;
    let body_h_css = desc.body_rect.height() * zoom / sf;
    if body_w_css < 110.0 || body_h_css < 64.0 {
        return None;
    }

    let margin_w = view.css_to_world(10.0);
    let max_card_w = (desc.body_rect.width() - 2.0 * margin_w).max(0.0);
    let max_card_h = (desc.body_rect.height() - 2.0 * margin_w).max(0.0);
    if max_card_w <= 1e-4 || max_card_h <= 1e-4 {
        return None;
    }

    let pad_x = view.css_to_world(14.0);
    let pad_y = view.css_to_world(10.0);
    let gap_y = view.css_to_world(6.0);
    let btn_gap = view.css_to_world(8.0);
    let head_natural = view.css_to_world(12.5);
    let detail_natural = view.css_to_world(10.5);
    let btn_text_h = view.css_to_world(11.0);
    let btn_h = view.css_to_world(22.0);
    let btn_pad_x = view.css_to_world(10.0);

    let detail = format!("Resize to {}×{}", desc.confirm.cols, desc.confirm.rows);
    let confirm_lbl = "Take & resize";
    let cancel_lbl = "Cancel";

    let head_w_nat = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        &desc.confirm.prompt,
        head_natural,
    );
    let detail_w_nat = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        &detail,
        detail_natural,
    );
    let confirm_lbl_w = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        confirm_lbl,
        btn_text_h,
    );
    let cancel_lbl_w = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        cancel_lbl,
        btn_text_h,
    );
    let confirm_btn_w = confirm_lbl_w + 2.0 * btn_pad_x;
    let cancel_btn_w = cancel_lbl_w + 2.0 * btn_pad_x;
    let buttons_w = confirm_btn_w + btn_gap + cancel_btn_w;

    let desired_inner_w = head_w_nat
        .max(detail_w_nat)
        .max(buttons_w)
        .max(view.css_to_world(140.0));
    let card_w = (desired_inner_w + 2.0 * pad_x).min(max_card_w);
    let inner_w = (card_w - 2.0 * pad_x).max(1e-4);

    let head_h = if head_w_nat > inner_w && head_w_nat > 1e-6 {
        head_natural * (inner_w / head_w_nat)
    } else {
        head_natural
    };
    let detail_h = if detail_w_nat > inner_w && detail_w_nat > 1e-6 {
        detail_natural * (inner_w / detail_w_nat)
    } else {
        detail_natural
    };
    let show_detail = detail_h > 1e-5
        && (head_h + gap_y + detail_h + gap_y * 1.3 + btn_h + 2.0 * pad_y <= max_card_h);
    let base_h = head_h + if show_detail { gap_y + detail_h } else { 0.0 };
    let content_h = base_h + gap_y * 1.3 + btn_h;
    if content_h + 2.0 * pad_y > max_card_h + 1e-5 {
        return None;
    }

    let card_h = (content_h + 2.0 * pad_y).min(max_card_h);
    let center = desc.body_rect.center();
    let card_rect = WorldRect::new(
        Vec2::new(center.x - 0.5 * card_w, center.y - 0.5 * card_h),
        Vec2::new(center.x + 0.5 * card_w, center.y + 0.5 * card_h),
    );
    let (_, accent_border, heading_color) = conn_tone_colors(PanelOverlayTone::Amber, false);
    let z_card = desc.z + 0.08;
    shapes.push(Shape::Rect(RectShape {
        rect: card_rect,
        z: z_card,
        fill: Some(srgb_hex(0x131822, 0.96)),
        stroke: Some([accent_border[0], accent_border[1], accent_border[2], 0.80]),
        stroke_px: view.phys_px(1.2),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(6.0),
        corners: Corners::ALL,
    }));

    let mut cursor_y = center.y + 0.5 * content_h;
    let head_w = measure_label_width(
        fonts.metrics,
        fonts.atlas,
        fonts.family,
        &desc.confirm.prompt,
        head_h,
    );
    labels.push(
        Label::new(
            desc.confirm.prompt.clone(),
            Vec2::new(center.x - 0.5 * head_w, cursor_y),
            LabelHeight::World(head_h),
            heading_color,
            z_card + 0.01,
        )
        .with_clip(card_rect),
    );
    cursor_y -= head_h;

    if show_detail {
        cursor_y -= gap_y;
        let det_w =
            measure_label_width(fonts.metrics, fonts.atlas, fonts.family, &detail, detail_h);
        labels.push(
            Label::new(
                detail,
                Vec2::new(center.x - 0.5 * det_w, cursor_y),
                LabelHeight::World(detail_h),
                srgb_hex(0x9aa5b5, 1.0),
                z_card + 0.01,
            )
            .with_clip(card_rect),
        );
        cursor_y -= detail_h;
    }

    cursor_y -= gap_y * 1.3;
    let btn_scale = if buttons_w > inner_w && buttons_w > 1e-6 {
        inner_w / buttons_w
    } else {
        1.0
    };
    let c_w = confirm_btn_w * btn_scale;
    let x_w = cancel_btn_w * btn_scale;
    let b_gap = btn_gap * btn_scale;
    let row_w = c_w + b_gap + x_w;
    let row_x0 = center.x - 0.5 * row_w;
    let confirm_rect = WorldRect::new(
        Vec2::new(row_x0, cursor_y - btn_h),
        Vec2::new(row_x0 + c_w, cursor_y),
    );
    let cancel_rect = WorldRect::new(
        Vec2::new(row_x0 + c_w + b_gap, cursor_y - btn_h),
        Vec2::new(row_x0 + row_w, cursor_y),
    );
    let z_btn = z_card + 0.015;
    let eff_btn_text_h = btn_text_h * btn_scale;

    let (c_fill, c_border, c_text) =
        conn_tone_colors(PanelOverlayTone::Amber, desc.confirm_hovered);
    shapes.push(Shape::Rect(RectShape {
        rect: confirm_rect,
        z: z_btn,
        fill: Some(c_fill),
        stroke: Some(c_border),
        stroke_px: view.phys_px(1.0),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(4.0),
        corners: Corners::ALL,
    }));
    let c_lbl_w = confirm_lbl_w * btn_scale;
    labels.push(
        Label::new(
            confirm_lbl.to_string(),
            Vec2::new(
                confirm_rect.center().x - 0.5 * c_lbl_w,
                confirm_rect.center().y + 0.5 * eff_btn_text_h,
            ),
            LabelHeight::World(eff_btn_text_h),
            c_text,
            z_btn + 0.005,
        )
        .with_clip(confirm_rect),
    );

    let (x_fill, x_border, x_text) = conn_tone_colors(PanelOverlayTone::Muted, desc.cancel_hovered);
    shapes.push(Shape::Rect(RectShape {
        rect: cancel_rect,
        z: z_btn,
        fill: Some(x_fill),
        stroke: Some(x_border),
        stroke_px: view.phys_px(1.0),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(4.0),
        corners: Corners::ALL,
    }));
    let x_lbl_w = cancel_lbl_w * btn_scale;
    labels.push(
        Label::new(
            cancel_lbl.to_string(),
            Vec2::new(
                cancel_rect.center().x - 0.5 * x_lbl_w,
                cancel_rect.center().y + 0.5 * eff_btn_text_h,
            ),
            LabelHeight::World(eff_btn_text_h),
            x_text,
            z_btn + 0.005,
        )
        .with_clip(cancel_rect),
    );

    Some(ResizeConfirmCardHits {
        card_rect,
        confirm_rect,
        cancel_rect,
    })
}

/// Plain-data description of an active inline IME composition preview drawn at
/// the focused terminal's cursor cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImePreeditDesc<'a> {
    /// Active uncommitted composition string (e.g. `"´"` or `"你好"`).
    pub text: &'a str,
    /// Top-left corner of the focused terminal's cursor cell in world coordinates.
    pub cursor_top_left: Vec2,
    /// World-space `(cell_width, cell_height)` already scaled by the terminal's scale.
    pub cell_size: Vec2,
    /// World-space terminal body rectangle (clamps and clips the preedit overlay inside it).
    pub body_rect: WorldRect,
    /// World depth (`term.z + 0.05` so it renders cleanly above the terminal's cursor).
    pub z: f32,
}

/// Append an inline underlined IME preedit overlay at the focused terminal's cursor cell.
/// Returns the overlay's world rectangle, or `None` when `desc.text` is empty or cell size is invalid.
pub fn push_ime_preedit(
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    fonts: &mut ChromeFonts<'_>,
    view: ChromeView,
    desc: &ImePreeditDesc<'_>,
) -> Option<WorldRect> {
    if desc.text.is_empty()
        || !desc.cell_size.x.is_finite()
        || !desc.cell_size.y.is_finite()
        || desc.cell_size.x <= 0.0
        || desc.cell_size.y <= 0.0
    {
        return None;
    }
    let cw = desc.cell_size.x;
    let ch = desc.cell_size.y;
    let pad_x = (cw * 0.15).min(ch * 0.25);
    let measured_w =
        measure_label_width(fonts.metrics, fonts.atlas, fonts.family, desc.text, ch).max(cw);
    let max_box_w = desc.body_rect.width().max(cw);
    let box_w = (measured_w + 2.0 * pad_x).min(max_box_w);

    let mut x0 = desc.cursor_top_left.x;
    if x0 + box_w > desc.body_rect.max.x {
        x0 = (desc.body_rect.max.x - box_w).max(desc.body_rect.min.x);
    }
    let x1 = (x0 + box_w).min(desc.body_rect.max.x);
    let y_top = desc.cursor_top_left.y.min(desc.body_rect.max.y);
    let y_bot = (y_top - ch).max(desc.body_rect.min.y);
    if x1 <= x0 || y_top <= y_bot {
        return None;
    }

    let pill = WorldRect::new(Vec2::new(x0, y_bot), Vec2::new(x1, y_top));
    // Opaque dark composition backdrop so preedit reads clearly over cursor/cells.
    shapes.push(Shape::Rect(RectShape {
        rect: pill,
        z: desc.z,
        fill: Some(srgb_hex(0x1b2333, 0.96)),
        stroke: Some(srgb_hex(0x6ee7a0, 0.45)),
        stroke_px: view.phys_px(1.0),
        dash: DashStyle::SOLID,
        corner_radius_px: view.phys_px(1.5),
        corners: Corners::ALL,
    }));
    // Crisp underline along the bottom edge of the active composition text.
    let ul_h = (view.css_to_world(1.75)).max(ch * 0.07).min(ch * 0.2);
    let ul_x0 = (x0 + pad_x * 0.5).min(x1);
    let ul_x1 = (x1 - pad_x * 0.5).max(ul_x0);
    if ul_x1 > ul_x0 {
        shapes.push(Shape::Rect(RectShape {
            rect: WorldRect::new(
                Vec2::new(ul_x0, y_bot + ul_h * 0.25),
                Vec2::new(ul_x1, (y_bot + ul_h * 1.25).min(y_top)),
            ),
            z: desc.z + 0.01,
            fill: Some(srgb_hex(0x6ee7a0, 0.95)),
            stroke: None,
            stroke_px: 0.0,
            dash: DashStyle::SOLID,
            corner_radius_px: 0.0,
            corners: Corners::ALL,
        }));
    }
    labels.push(
        Label::new(
            desc.text.to_string(),
            Vec2::new(x0 + pad_x, y_top),
            LabelHeight::World(ch),
            srgb_hex(0xf0f4fa, 1.0),
            desc.z + 0.02,
        )
        .with_clip(pill),
    );
    Some(pill)
}

/// Standalone scrolled-back indicator builder returning `(Option<WorldRect>, Vec<Shape>, Vec<Label<'static>>)`.
pub fn build_scrollback_indicator(
    fonts: &mut ChromeFonts<'_>,
    view: ChromeView,
    desc: &ScrollbackIndicatorDesc,
) -> (Option<WorldRect>, Vec<Shape>, Vec<Label<'static>>) {
    let mut shapes = Vec::with_capacity(2);
    let mut labels = Vec::with_capacity(1);
    let rect = push_scrollback_indicator(&mut shapes, &mut labels, fonts, view, desc);
    (rect, shapes, labels)
}

// ── 8. Fullscreen Veil (`wall/WallFullscreen.js` `backdropClipPath`) ──────────

/// Plain-data description of a fullscreen dimming veil over `bounds` with
/// rectangular `holes` left completely uncovered.
#[derive(Clone, Debug, PartialEq)]
pub struct FullscreenVeilDesc<'a> {
    /// Outer world rectangle covered by the veil (typically `camera.visible_world_rect(viewport)`).
    pub bounds: WorldRect,
    /// Uncovered cutout rectangles in world space (single fullscreen pane, split union, or group member windows).
    pub holes: &'a [WorldRect],
    /// World depth of the veil (above canvas windows, below elevated fullscreen windows).
    pub z: f32,
}

/// Decompose `bounds \ union(holes)` into mutually disjoint, edge-sharing
/// [`WorldRect`]s so translucent alpha (`0.90`) blends strictly once everywhere
/// outside `holes` with zero seam overlap, even when `holes` overlap each other.
pub fn fullscreen_veil_rects(bounds: WorldRect, holes: &[WorldRect]) -> Vec<WorldRect> {
    const EPS: f32 = 1e-5;
    if bounds.width() <= EPS || bounds.height() <= EPS {
        return Vec::new();
    }

    let mut clamped: Vec<WorldRect> = Vec::with_capacity(holes.len());
    let mut ys: Vec<f32> = Vec::with_capacity(2 + holes.len() * 2);
    ys.push(bounds.min.y);
    ys.push(bounds.max.y);

    for h in holes {
        let min_x = h.min.x.clamp(bounds.min.x, bounds.max.x);
        let max_x = h.max.x.clamp(bounds.min.x, bounds.max.x);
        let min_y = h.min.y.clamp(bounds.min.y, bounds.max.y);
        let max_y = h.max.y.clamp(bounds.min.y, bounds.max.y);
        if max_x - min_x > EPS && max_y - min_y > EPS {
            clamped.push(WorldRect::new(
                Vec2::new(min_x, min_y),
                Vec2::new(max_x, max_y),
            ));
            ys.push(min_y);
            ys.push(max_y);
        }
    }

    if clamped.is_empty() {
        return vec![bounds];
    }

    ys.sort_by(f32::total_cmp);
    ys.dedup_by(|a, b| (*a - *b).abs() <= EPS);

    let mut strips: Vec<WorldRect> = Vec::new();
    let mut x_spans: Vec<(f32, f32)> = Vec::new();

    for band in ys.windows(2) {
        let (y0, y1) = (band[0], band[1]);
        if y1 - y0 <= EPS {
            continue;
        }
        let y_mid = 0.5 * (y0 + y1);
        x_spans.clear();
        for h in &clamped {
            if h.min.y <= y_mid && h.max.y >= y_mid {
                x_spans.push((h.min.x, h.max.x));
            }
        }
        x_spans.sort_by(|a, b| a.0.total_cmp(&b.0));

        // Merge overlapping or touching X hole intervals in this horizontal band.
        let mut merged: Vec<(f32, f32)> = Vec::with_capacity(x_spans.len());
        for (l, r) in x_spans.iter().copied() {
            if let Some(last) = merged.last_mut() {
                if l <= last.1 + EPS {
                    last.1 = last.1.max(r);
                    continue;
                }
            }
            merged.push((l, r));
        }

        // Emit complement intervals in `[bounds.min.x, bounds.max.x]`, coalescing
        // vertically with any strip from the previous band that has identical X bounds.
        let mut cursor_x = bounds.min.x;
        for (hl, hr) in merged {
            if hl - cursor_x > EPS {
                push_or_coalesce_strip(&mut strips, cursor_x, hl, y0, y1, EPS);
            }
            cursor_x = cursor_x.max(hr);
        }
        if bounds.max.x - cursor_x > EPS {
            push_or_coalesce_strip(&mut strips, cursor_x, bounds.max.x, y0, y1, EPS);
        }
    }

    strips
}

fn push_or_coalesce_strip(
    strips: &mut Vec<WorldRect>,
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    eps: f32,
) {
    if let Some(prev) = strips.iter_mut().find(|s| {
        (s.max.y - y0).abs() <= eps && (s.min.x - x0).abs() <= eps && (s.max.x - x1).abs() <= eps
    }) {
        prev.max.y = y1;
    } else {
        strips.push(WorldRect::new(Vec2::new(x0, y0), Vec2::new(x1, y1)));
    }
}

/// Append fullscreen veil rectangles covering `desc.bounds` except `desc.holes`
/// into `shapes`, returning the number of `RectShape`s emitted.
pub fn push_fullscreen_veil(
    shapes: &mut Vec<Shape>,
    style: &ChromeStyle,
    desc: &FullscreenVeilDesc<'_>,
) -> usize {
    let rects = fullscreen_veil_rects(desc.bounds, desc.holes);
    let count = rects.len();
    for rect in rects {
        shapes.push(Shape::Rect(RectShape {
            rect,
            z: desc.z,
            fill: Some(style.veil_fill),
            stroke: None,
            stroke_px: 0.0,
            dash: DashStyle::SOLID,
            corner_radius_px: 0.0,
            corners: Corners::ALL,
        }));
    }
    count
}

/// Standalone fullscreen-veil builder returning `Vec<Shape>`.
pub fn build_fullscreen_veil(style: &ChromeStyle, desc: &FullscreenVeilDesc<'_>) -> Vec<Shape> {
    let mut shapes = Vec::new();
    push_fullscreen_veil(&mut shapes, style, desc);
    shapes
}

// ── Showcase Pattern (`--wall-chrome-pattern --screenshot OUT.png`) ───────────

fn make_card_screen(cols: u16, rows: u16, title: &str, bg: u32, lines: &[(&str, u32)]) -> Screen {
    let mut s = Screen::new(cols, rows);
    s.default_fg = rgb(0xd4, 0xd9, 0xe2);
    s.default_bg = bg;
    s.title = title.to_string();
    for (idx, &(text, fg)) in lines.iter().enumerate() {
        let r = (idx as u16) * 2 + 1;
        if r >= rows {
            break;
        }
        let st = if idx == 0 {
            RunStyle::fg(fg).with_attrs(attrs::BOLD)
        } else {
            RunStyle::fg(fg)
        };
        write_run(&mut s, r, 1, text, st);
    }
    s.cursor = Cursor {
        col: 1,
        row: (rows.saturating_sub(2)).max(1),
        visible: true,
        shape: CursorShape::Block,
        blink: false,
    };
    s
}

/// Build the terminals for `--wall-chrome-pattern`, exercising every chrome
/// element and state across a clean two-zone layout:
///
/// - **Left/Centre Canvas Zone**:
///   - `id = 1`: Focused terminal inside Focused Group A (`core-checks`).
///   - `id = 2`: Agent-attached (`waiting`) + Selected terminal inside Focused Group A.
///   - `id = 3`: Hovered terminal with long shrunk title inside Idle Group B (`bg-workers`).
///   - `id = 4`: Agent-attached (`processing`) terminal inside Idle Group B.
///   - `id = 5`: Loose Idle + Selected terminal (inside Hovered Group C `staging`).
///   - `id = 6`: Small `0.35x` unfocused terminal carrying a detached **Idle Map Label** + leader.
///   - `id = 7`: Small `0.35x` focused-style terminal carrying a detached **Focused Map Label** + leader.
///   - `id = 8`: Small `0.35x` terminal carrying an **Adjacent (touching, no-leader) Map Label**.
/// - **Right Fullscreen Veil Zone**:
///   - `id = 9`: Dimmed background terminal (`z = 1.0`) underneath the `90%` fullscreen veil (`z = 15.0`), partially visible outside and crisply un-dimmed inside a secondary hole!
///   - `id = 10`: Elevated fullscreen terminal (`z = 25.0`) sitting inside its exact cutout hole in the veil.
pub fn build_chrome_pattern_terminals(metrics: CellMetrics) -> Vec<TestPatternTerminal> {
    let cw = metrics.cell_width;
    let ch = metrics.cell_height;

    let mint = rgb(0x8e, 0xf0, 0xb8);
    let amber = rgb(0xf2, 0xb4, 0x5a);
    let blue = rgb(0x7f, 0xb0, 0xff);
    let slate = rgb(0xc4, 0xcc, 0xd8);
    let coral = rgb(0xf0, 0x80, 0x70);

    let s1 = make_card_screen(
        34,
        9,
        "cargo test -p wall-core",
        rgb(0x13, 0x18, 0x22),
        &[
            ("T1: FOCUSED BAR", mint),
            ("in focused group A", slate),
            ("158 passed; 0 failed", mint),
        ],
    );
    let s2 = make_card_screen(
        34,
        9,
        "wall-layout",
        rgb(0x16, 0x19, 0x24),
        &[
            ("T2: AGENT WAITING + SELECTED", amber),
            ("bar: wall-layout · waiting", amber),
            ("3px selection outline", blue),
        ],
    );
    let s3 = make_card_screen(
        34,
        9,
        "hovered-worker — long-shrunk-title-in-bar-reserving-buttons",
        rgb(0x17, 0x1c, 0x28),
        &[
            ("T3: HOVERED BAR (SHRUNK)", rgb(0xe6, 0xe9, 0xef)),
            ("reserves 3.15x bar button room", slate),
            ("in idle group B", slate),
        ],
    );
    let s4 = make_card_screen(
        34,
        9,
        "wall-lead",
        rgb(0x14, 0x18, 0x24),
        &[
            ("T4: AGENT PROCESSING", blue),
            ("bar: wall-lead · processing", blue),
            ("idle bar + blue status word", slate),
        ],
    );
    let s5 = make_card_screen(
        34,
        8,
        "zsh — ~/glyph3d-rs [8x34]",
        rgb(0x15, 0x19, 0x23),
        &[
            ("T5: IDLE + SELECTED", slate),
            ("in hovered group C", blue),
            ("drop previews to the right ->", coral),
        ],
    );

    let s6 = make_card_screen(
        26,
        8,
        "tiny-idle-watcher",
        rgb(0x18, 0x1d, 0x27),
        &[
            ("T6 (0.35x)", slate),
            ("idle map label", slate),
            ("+ leader + dot", amber),
        ],
    );
    let s7 = make_card_screen(
        26,
        8,
        "tiny-focused-probe",
        rgb(0x12, 0x22, 0x1a),
        &[
            ("T7 (0.35x)", mint),
            ("focused map label", mint),
            ("+ green leader", mint),
        ],
    );
    let s8 = make_card_screen(
        26,
        8,
        "touching-hovered",
        rgb(0x1a, 0x1e, 0x2a),
        &[
            ("T8 (0.35x)", blue),
            ("touching pill", slate),
            ("(no leader line)", slate),
        ],
    );

    let s9 = make_card_screen(
        40,
        18,
        "background-under-veil",
        rgb(0x1d, 0x24, 0x36),
        &[
            ("T9: CANVAS TERMINAL UNDER VEIL", coral),
            ("90% dimmed outside holes;", slate),
            ("crisp inside cutout window below:", amber),
            ("CUTOUT-WINDOW-CRISP-CHECK-LINE-1", mint),
            ("CUTOUT-WINDOW-CRISP-CHECK-LINE-2", blue),
            ("DIMMED-OUTSIDE-THE-TWO-HOLES-3", coral),
            ("DIMMED-OUTSIDE-THE-TWO-HOLES-4", amber),
        ],
    );
    let s10 = make_card_screen(
        34,
        11,
        "fullscreen-pane",
        rgb(0x14, 0x22, 0x1c),
        &[
            ("T10: ELEVATED FULLSCREEN HOLE", mint),
            ("z = 25 above z = 15 veil", slate),
            ("veil cut cleanly around this pane", mint),
            ("no dim over cells or border!", blue),
        ],
    );

    vec![
        // Top-left: Focused Group A (T1 + T2)
        TestPatternTerminal {
            id: 1,
            title: s1.title.clone(),
            screen: s1,
            position: Vec2::new(0.0, 18.0 * ch),
            z: 2.0,
            scale: 1.0,
            focused: true,
            border_color: None,
            selection: None,
        },
        TestPatternTerminal {
            id: 2,
            title: s2.title.clone(),
            screen: s2,
            position: Vec2::new(38.0 * cw, 18.0 * ch),
            z: 2.2,
            scale: 1.0,
            focused: false,
            border_color: None,
            selection: None,
        },
        // Middle-left: Idle Group B (T3 + T4)
        TestPatternTerminal {
            id: 3,
            title: s3.title.clone(),
            screen: s3,
            position: Vec2::new(0.0, 4.0 * ch),
            z: 2.0,
            scale: 1.0,
            focused: false,
            border_color: Some(rgb(0x4e, 0x59, 0x6f)),
            selection: None,
        },
        TestPatternTerminal {
            id: 4,
            title: s4.title.clone(),
            screen: s4,
            position: Vec2::new(38.0 * cw, 4.0 * ch),
            z: 2.1,
            scale: 1.0,
            focused: false,
            border_color: None,
            selection: None,
        },
        // Bottom-left: Hovered Group C (T5)
        TestPatternTerminal {
            id: 5,
            title: s5.title.clone(),
            screen: s5,
            position: Vec2::new(0.0, -9.5 * ch),
            z: 2.0,
            scale: 1.0,
            focused: false,
            border_color: None,
            selection: None,
        },
        // Bottom-centre: 3 small 0.35x terminals with Map Labels (T6, T7, T8)
        TestPatternTerminal {
            id: 6,
            title: s6.title.clone(),
            screen: s6,
            position: Vec2::new(40.0 * cw, -14.5 * ch),
            z: 2.0,
            scale: 0.35,
            focused: false,
            border_color: None,
            selection: None,
        },
        TestPatternTerminal {
            id: 7,
            title: s7.title.clone(),
            screen: s7,
            position: Vec2::new(54.0 * cw, -14.5 * ch),
            z: 2.2,
            scale: 0.35,
            focused: false,
            border_color: Some(mint),
            selection: None,
        },
        TestPatternTerminal {
            id: 8,
            title: s8.title.clone(),
            screen: s8,
            position: Vec2::new(68.0 * cw, -14.5 * ch),
            z: 2.0,
            scale: 0.35,
            focused: false,
            border_color: None,
            selection: None,
        },
        // Right zone: Fullscreen Veil demonstration (T9 behind veil at z=1, T10 in hole at z=25)
        TestPatternTerminal {
            id: 9,
            title: s9.title.clone(),
            screen: s9,
            position: Vec2::new(88.0 * cw, 16.0 * ch),
            z: 1.0,
            scale: 1.0,
            focused: false,
            border_color: None,
            selection: None,
        },
        TestPatternTerminal {
            id: 10,
            title: s10.title.clone(),
            screen: s10,
            position: Vec2::new(92.0 * cw, 3.5 * ch),
            z: 25.0,
            scale: 1.0,
            focused: false,
            border_color: Some(mint),
            selection: None,
        },
    ]
}

/// Build every piece of chrome for `--wall-chrome-pattern` using the functions
/// in this module (`push_title_bar`, `push_group_frame`, `push_selection_outline`,
/// `push_lasso`, `push_drop_preview`, `push_map_label` driven by
/// `wall_core::labels::place_labels`, `push_notice`, and `push_fullscreen_veil`).
pub fn build_chrome_pattern_scene(
    fonts: &mut ChromeFonts<'_>,
    panel_padding: f32,
    camera: WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
    terminals: &[TestPatternTerminal],
) -> TestPatternChrome {
    let style = ChromeStyle::default();
    let view = ChromeView::new(camera.zoom, scale_factor);
    let paper = PaperStyle::default();

    let mut shapes = Vec::new();
    let mut labels = Vec::new();
    let mut bounds: Option<WorldRect> = None;
    let mut include = |r: WorldRect| {
        bounds = Some(match bounds {
            Some(acc) => acc.union(r),
            None => r,
        });
    };

    let mut group_a: Option<WorldRect> = None;
    let mut group_b: Option<WorldRect> = None;
    let mut group_c: Option<WorldRect> = None;
    let mut t5_win: Option<WorldRect> = None;
    let mut t9_win: Option<WorldRect> = None;
    let mut t10_panel: Option<WorldRect> = None;
    let mut obstacle_world_rects: Vec<WorldRect> = Vec::new();

    struct MapCandidate {
        id: u64,
        text: String,
        window_rect: WorldRect,
        focused: bool,
        hovered: bool,
    }
    let mut map_candidates: Vec<MapCandidate> = Vec::new();

    for t in terminals {
        let panel = fonts.metrics.terminal_panel_rect(
            t.position,
            t.screen.cols,
            t.screen.rows,
            panel_padding,
            t.scale,
        );
        include(panel);

        // T10 is a solo fullscreen pane (no title bar in solo fullscreen).
        if t.id == 10 {
            t10_panel = Some(panel);
            obstacle_world_rects.push(panel);
            continue;
        }

        let mut bar_desc = TitleBarDesc::new(panel, t.z, &t.title);
        match t.id {
            1 => {
                bar_desc.focused = true;
            }
            2 => {
                bar_desc.agent_status = Some(AgentStatus::Waiting);
                bar_desc.selected = true;
            }
            3 => {
                bar_desc.hovered = true;
            }
            4 => {
                bar_desc.agent_status = Some(AgentStatus::Processing);
            }
            5 => {
                bar_desc.selected = true;
            }
            7 => {
                bar_desc.focused = true;
            }
            8 => {
                bar_desc.hovered = true;
            }
            _ => {}
        }

        let out = push_title_bar(&mut shapes, &mut labels, fonts, &style, view, &bar_desc);
        include(out.window_rect);
        obstacle_world_rects.push(out.window_rect);

        // Any canvas terminal (`id <= 8`) whose bar text fell below `min_text_px`
        // (T6..T8 at 1x; all of T1..T8 at 0.14x!) hands its name to `place_labels`.
        if t.id <= 8 && !out.name_fits {
            let text = match bar_desc.agent_status {
                Some(st) => format_agent_title(&t.title, st),
                None => t.title.clone(),
            };
            map_candidates.push(MapCandidate {
                id: t.id,
                text,
                window_rect: out.window_rect,
                focused: bar_desc.focused,
                hovered: bar_desc.hovered,
            });
        }

        if matches!(t.id, 2 | 5) {
            let sel = push_selection_outline(
                &mut shapes,
                &style,
                view,
                SelectionOutlineDesc {
                    window_rect: out.window_rect,
                    z: 8.0,
                },
            );
            include(sel);
        }

        match t.id {
            1 | 2 => {
                group_a = Some(match group_a {
                    Some(u) => u.union(out.window_rect),
                    None => out.window_rect,
                });
            }
            3 | 4 => {
                group_b = Some(match group_b {
                    Some(u) => u.union(out.window_rect),
                    None => out.window_rect,
                });
            }
            5 => {
                group_c = Some(out.window_rect);
                t5_win = Some(out.window_rect);
            }
            9 => t9_win = Some(out.window_rect),
            _ => {}
        }
    }

    // Three group frames: Focused (A), Idle (B), and Hovered (C).
    if let Some(ga) = group_a {
        let g = push_group_frame(
            &mut shapes,
            &mut labels,
            fonts,
            &style,
            view,
            &GroupFrameDesc {
                backdrop_rect: ga.expand_xy(1.1, 0.9),
                header_rect: None,
                z: 0.2,
                name: "group: core-checks (focused)",
                focused: true,
                hovered: false,
                level: 0,
                title_right: None,
            },
        );
        include(g.full_rect);
        obstacle_world_rects.push(g.header_rect);
    }
    if let Some(gb) = group_b {
        let g = push_group_frame(
            &mut shapes,
            &mut labels,
            fonts,
            &style,
            view,
            &GroupFrameDesc {
                backdrop_rect: gb.expand_xy(1.1, 0.9),
                header_rect: None,
                z: 0.2,
                name: "group: background-jobs (idle)",
                focused: false,
                hovered: false,
                level: 0,
                title_right: None,
            },
        );
        include(g.full_rect);
        obstacle_world_rects.push(g.header_rect);
    }
    if let Some(gc) = group_c {
        let g = push_group_frame(
            &mut shapes,
            &mut labels,
            fonts,
            &style,
            view,
            &GroupFrameDesc {
                backdrop_rect: gc.expand_xy(1.1, 0.9),
                header_rect: None,
                z: 0.2,
                name: "group: staging (hovered)",
                focused: false,
                hovered: true,
                level: 0,
                title_right: None,
            },
        );
        include(g.full_rect);
        obstacle_world_rects.push(g.header_rect);
    }

    // Accepted + Refused drop previews + Lasso below/beside Group C.
    if let Some(t5) = t5_win {
        let cw = fonts.metrics.cell_width;
        let ch = fonts.metrics.cell_height;
        let ok_rect = WorldRect::new(
            Vec2::new(t5.max.x + 3.0 * cw, t5.min.y + 4.5 * ch),
            Vec2::new(t5.max.x + 18.0 * cw, t5.max.y),
        );
        push_drop_preview(
            &mut shapes,
            &style,
            view,
            DropPreviewDesc {
                rect: ok_rect,
                z: 9.0,
                accepted: true,
            },
        );
        include(ok_rect);
        obstacle_world_rects.push(ok_rect);

        let refused_rect = WorldRect::new(
            Vec2::new(t5.max.x + 20.0 * cw, t5.min.y + 4.5 * ch),
            Vec2::new(t5.max.x + 35.0 * cw, t5.max.y),
        );
        push_drop_preview(
            &mut shapes,
            &style,
            view,
            DropPreviewDesc {
                rect: refused_rect,
                z: 9.0,
                accepted: false,
            },
        );
        include(refused_rect);
        obstacle_world_rects.push(refused_rect);

        let lasso_pts = vec![
            Vec2::new(t5.min.x - 1.5 * cw, t5.min.y - 1.5 * ch),
            Vec2::new(t5.min.x + 14.0 * cw, t5.min.y - 0.6 * ch),
            Vec2::new(t5.min.x + 22.0 * cw, t5.min.y - 3.6 * ch),
            Vec2::new(t5.min.x + 16.0 * cw, t5.min.y - 6.0 * ch),
            Vec2::new(t5.min.x + 2.0 * cw, t5.min.y - 5.2 * ch),
        ];
        for &pt in &lasso_pts {
            include(WorldRect::new(pt, pt));
        }
        push_lasso(
            &mut shapes,
            &style,
            view,
            LassoDesc {
                points: &lasso_pts,
                z: 9.5,
            },
        );
    }

    // Fullscreen veil over the right-hand zone (`z = 15.0`) with TWO holes:
    // 1) around elevated T10 (`z = 25.0`), and
    // 2) a crisp inspection window over rows 3..5 of T9 (`z = 1.0`) so multi-hole
    //    strip decomposition and 90% dimming are both directly visible!
    if let (Some(t9), Some(t10)) = (t9_win, t10_panel) {
        let veil_bounds = t9.union(t10).expand_xy(2.2, 2.0);
        let inspect_hole = WorldRect::new(
            Vec2::new(t9.min.x + 1.2, t9.max.y - 10.2),
            Vec2::new(t9.max.x - 1.2, t9.max.y - 6.8),
        );
        push_fullscreen_veil(
            &mut shapes,
            &style,
            &FullscreenVeilDesc {
                bounds: veil_bounds,
                holes: &[t10, inspect_hole],
                z: 15.0,
            },
        );
        // Subtle hairline around veil zone so its extent is obvious on dark paper.
        shapes.push(Shape::Rect(RectShape {
            rect: veil_bounds,
            z: 15.1,
            fill: None,
            stroke: Some(srgb_hex(0x2a303c, 0.7)),
            stroke_px: view.phys_px(1.0),
            dash: DashStyle::new(view.phys_px(4.0), view.phys_px(4.0)),
            corner_radius_px: 0.0,
            corners: Corners::ALL,
        }));
        include(veil_bounds);
        obstacle_world_rects.push(veil_bounds);
    }

    // Place map labels via `wall_core::labels::place_labels` (`MapLabels.js` priority:
    // focused first, hovered second, then id). Seed `prev` so at 1x T6 & T7 exercise
    // detached `Below2` leader lines + anchor dots while T8 exercises an adjacent
    // `Above` touching pill without a leader!
    if !map_candidates.is_empty() && viewport.0 > 0 && viewport.1 > 0 {
        map_candidates.sort_by_key(|c| (!c.focused, !c.hovered, c.id));
        let inv_s = 1.0 / f64::from(view.safe_scale());
        let label_view =
            LabelView::new(f64::from(viewport.0) * inv_s, f64::from(viewport.1) * inv_s);
        let obstacles: Vec<ScreenBox> = obstacle_world_rects
            .iter()
            .map(|&r| world_rect_to_screen_box(r, &camera, viewport, view.safe_scale()))
            .collect();
        let mut prev: HashMap<String, Candidate> = HashMap::new();
        prev.insert("6".to_string(), Candidate::Below2);
        prev.insert("7".to_string(), Candidate::Below2);
        prev.insert("8".to_string(), Candidate::Above);

        let items: Vec<LabelItem> = map_candidates
            .iter()
            .map(|c| {
                let (w, h) = measure_map_label_css(fonts, &style, &c.text);
                LabelItem {
                    id: c.id.to_string(),
                    target: world_rect_to_screen_box(
                        c.window_rect,
                        &camera,
                        viewport,
                        view.safe_scale(),
                    ),
                    w,
                    h,
                }
            })
            .collect();
        let placements = place_labels(&items, label_view, &prev, Some(&obstacles));
        for (idx, c) in map_candidates.iter().enumerate() {
            let Some(Some(placement)) = placements.get(&c.id.to_string()).copied() else {
                continue;
            };
            let pill_world = push_map_label(
                &mut shapes,
                &mut labels,
                fonts,
                &style,
                view,
                &MapLabelDesc {
                    text: &c.text,
                    focused: c.focused,
                    hovered: c.hovered,
                    z: 30.0 + (map_candidates.len() - idx) as f32 * 0.05,
                    geometry: MapLabelGeometry::Placed {
                        placement,
                        camera,
                        viewport,
                    },
                },
            );
            // Include map label bounds during 1x camera framing (`zoom >= 10`) so
            // T6 & T7's bottom leader pills stay comfortably inside the 1x frame.
            if camera.zoom >= 10.0 {
                include(pill_world);
            }
        }
    }

    // Screen-pinned top Notices (both Amber and Red!) — not added to `bounds`
    // because notices follow the viewport top at any camera zoom!
    let mut amber_notice = NoticeDesc::new(
        "fullscreen: core-checks — Cmd+Enter shows the whole wall again",
        NoticeKind::Amber,
        camera,
        viewport,
        40.0,
    );
    amber_notice.top_css_px = Some(14.0);
    push_notice(&mut shapes, &mut labels, fonts, &style, view, &amber_notice);

    let mut red_notice = NoticeDesc::new(
        "refused attach: agent has no live session · clipboard paste refused",
        NoticeKind::Red,
        camera,
        viewport,
        40.0,
    );
    red_notice.top_css_px = Some(44.0);
    push_notice(&mut shapes, &mut labels, fonts, &style, view, &red_notice);

    // Leave extra headroom at the top of `chrome_bounds` so the two top notices sit
    // cleanly above the canvas groups at 1x framing.
    let chrome_bounds = bounds
        .map(|b| {
            WorldRect::new(
                Vec2::new(b.min.x, b.min.y - 1.0),
                Vec2::new(b.max.x, b.max.y + 5.0),
            )
        })
        .unwrap_or_else(|| WorldRect::new(Vec2::ZERO, Vec2::ONE));

    TestPatternChrome {
        paper,
        shapes,
        labels,
        chrome_bounds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_test_atlas() -> (CellMetrics, FontAtlas, FamilyId) {
        let specs = glyph_font::default_font_chain(&crate::glyph_assets::default_fonts_dir());
        let atlas = FontAtlas::load(&specs).expect("load default font chain");
        let family = atlas
            .family_id(glyph_font::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| atlas.default_family());
        let fm = atlas.family_metrics(family);
        let raw_w = (f64::from(fm.advance_fu) * f64::from(glyph_text::text::CELL_HEIGHT_WORLD)
            / fm.extents.em_height()) as f32;
        let metrics = CellMetrics::snapped(raw_w, glyph_text::text::CELL_HEIGHT_WORLD);
        (metrics, atlas, family)
    }

    #[test]
    fn a_graph_edge_draws_its_curve_and_an_arrival_dot_and_history_draws_faint() {
        let view = ChromeView::new(10.0, 2.0);
        let pts = [
            Vec2::new(40.0, 15.0),
            Vec2::new(70.0, 20.0),
            Vec2::new(100.0, 15.0),
        ];
        let desc = |style, count| GraphEdgeDesc {
            points: &pts,
            z: 3.0,
            style,
            count,
            lit: false,
        };
        let mut shapes = Vec::new();
        push_graph_edge(&mut shapes, view, &desc(GraphEdgeStyle::Spawn, 1));
        assert_eq!(shapes.len(), 2);
        let Shape::Path(spawn) = &shapes[0] else {
            panic!("{:?}", shapes[0])
        };
        assert_eq!(spawn.points, pts.to_vec());
        assert!(!spawn.dash.is_dashed());
        assert!(matches!(shapes[1], Shape::Dot(d) if d.center == Vec2::new(100.0, 15.0)));
        let mut shapes = Vec::new();
        push_graph_edge(&mut shapes, view, &desc(GraphEdgeStyle::Message, 4));
        let Shape::Path(history) = &shapes[0] else {
            panic!("{:?}", shapes[0])
        };
        assert!(history.dash.is_dashed());
        assert!(
            history.color[3] < spawn.color[3],
            "history is fainter than a spawn"
        );
        let mut none = Vec::new();
        push_graph_edge(
            &mut none,
            view,
            &GraphEdgeDesc {
                points: &[],
                z: 0.0,
                style: GraphEdgeStyle::Link,
                count: 1,
                lit: false,
            },
        );
        assert!(none.is_empty());
    }

    #[test]
    fn a_message_in_flight_draws_its_trail_and_head_and_fades_to_nothing() {
        let view = ChromeView::new(10.0, 2.0);
        let trail = [Vec2::new(0.0, 0.0), Vec2::new(5.0, 0.0)];
        let desc = |alpha| MessageFlightDesc {
            trail: &trail,
            head: Vec2::new(5.0, 0.0),
            alpha,
            z: 1.0,
        };
        let mut shapes = Vec::new();
        push_message_flight(&mut shapes, view, &desc(1.0));
        assert_eq!(shapes.len(), 2);
        assert!(matches!(shapes[1], Shape::Dot(d) if d.center == Vec2::new(5.0, 0.0)));
        let mut half = Vec::new();
        push_message_flight(&mut half, view, &desc(0.5));
        let (Shape::Dot(full), Shape::Dot(faded)) = (&shapes[1], &half[1]) else {
            panic!()
        };
        assert!(faded.color[3] < full.color[3]);
        let mut gone = Vec::new();
        push_message_flight(&mut gone, view, &desc(0.0));
        assert!(gone.is_empty());
    }

    #[test]
    fn a_clip_draws_a_bar_ghosted_when_empty_and_a_pin_dot_when_pinned() {
        let view = ChromeView::new(10.0, 2.0);
        let desc = |ghosted, pinned| ClipDesc {
            a: Vec2::new(0.0, -1.0),
            b: Vec2::new(0.0, 1.0),
            z: 2.0,
            pinned,
            ghosted,
        };
        let mut live = Vec::new();
        push_clip(&mut live, view, &desc(false, false));
        assert_eq!(live.len(), 1);
        let Shape::Path(bar) = &live[0] else {
            panic!("{:?}", live[0])
        };
        assert!(!bar.dash.is_dashed() && bar.points.len() == 2);
        let mut ghost = Vec::new();
        push_clip(&mut ghost, view, &desc(true, true));
        assert_eq!(ghost.len(), 2, "bar and pin dot");
        let Shape::Path(faint) = &ghost[0] else {
            panic!("{:?}", ghost[0])
        };
        assert!(faint.dash.is_dashed() && faint.color[3] < bar.color[3]);
        let mut tie = Vec::new();
        push_tie_mark(&mut tie, view, Vec2::ZERO, Vec2::new(1.0, 0.0), 1.0);
        assert!(matches!(&tie[0], Shape::Path(p) if p.points.len() == 2));
    }

    #[test]
    fn a_tie_line_is_white_and_red_when_it_would_remove_a_clip() {
        let view = ChromeView::new(10.0, 2.0);
        let (a, b) = (Vec2::ZERO, Vec2::new(0.0, 5.0));
        let mut ties = Vec::new();
        push_tie_line(&mut ties, view, a, b, false, 9.0);
        push_tie_line(&mut ties, view, a, b, true, 9.0);
        let (Shape::Path(tie), Shape::Path(cut)) = (&ties[0], &ties[1]) else {
            panic!("{ties:?}")
        };
        assert!(tie.dash.is_dashed() && tie.points == vec![a, b]);
        assert!(tie.color[1] > 0.9 && cut.color[1] < 0.5, "white, then red");
    }

    #[test]
    fn team_chips_draw_a_pill_per_chip_a_label_a_decision_dot_and_a_hover_title() {
        let (metrics, mut atlas, family) = load_test_atlas();
        let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
        let view = ChromeView::new(20.0, 2.0);
        let chip = |label, state, blocked, hovered| TeamChipDesc {
            rect: WorldRect::new(Vec2::new(0.0, 0.0), Vec2::new(4.0, 1.0)),
            label,
            text_height: 0.6,
            state,
            blocked_by_decision: blocked,
            hovered,
            full: "plan the release · lead@m2 (review)",
            stale: false,
        };
        let (mut shapes, mut labels) = (Vec::new(), Vec::new());
        push_team_chips(
            &mut shapes,
            &mut labels,
            &mut fonts,
            view,
            &[chip("plan", "review", false, false)],
            5.0,
        );
        assert_eq!((shapes.len(), labels.len()), (1, 1));
        let Shape::Rect(pill) = &shapes[0] else {
            panic!("{:?}", shapes[0])
        };
        assert_eq!(pill.fill, Some(team_chip_fill("review")));
        assert_ne!(team_chip_fill("review"), team_chip_fill("blocked"));
        let (mut shapes, mut labels) = (Vec::new(), Vec::new());
        push_team_chips(
            &mut shapes,
            &mut labels,
            &mut fonts,
            view,
            &[chip("", "blocked", true, true)],
            5.0,
        );
        // Pill, decision dot, hover pill; only the hover title is text.
        assert_eq!((shapes.len(), labels.len()), (3, 1));
        assert!(matches!(shapes[1], Shape::Dot(_)));
        assert_eq!(labels[0].text, "plan the release · lead@m2 (review)");
        // The tooltip's text is a fixed size on screen, whatever the chip's.
        let LabelHeight::World(tip_h) = labels[0].height else {
            panic!("{:?}", labels[0].height)
        };
        assert!((tip_h - view.css_to_world(12.0)).abs() < 1e-6);
        // Stale work is drawn dimmed.
        let (mut shapes, mut labels) = (Vec::new(), Vec::new());
        let mut stale = chip("plan", "review", false, false);
        stale.stale = true;
        push_team_chips(&mut shapes, &mut labels, &mut fonts, view, &[stale], 5.0);
        let Shape::Rect(dim) = &shapes[0] else {
            panic!("{:?}", shapes[0])
        };
        assert!(dim.fill.unwrap()[3] < team_chip_fill("review")[3]);
    }

    #[test]
    fn title_bar_scales_with_retina_shrinks_text_and_splits_agent_status() {
        let (metrics, mut atlas, family) = load_test_atlas();
        let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
        let style = ChromeStyle::default();
        let body = WorldRect::new(Vec2::new(0.0, 0.0), Vec2::new(20.0, 10.0));

        // 1x vs 2x Retina at zoom=44: 1x bar is 22/44 = 0.5 world units; 2x Retina is 44/44 = 1.0 world unit!
        let (out_1x, _, _) = build_title_bar(
            &mut fonts,
            &style,
            ChromeView::new(44.0, 1.0),
            &TitleBarDesc::new(body, 2.0, "zsh"),
        );
        let (out_2x, _, _) = build_title_bar(
            &mut fonts,
            &style,
            ChromeView::new(44.0, 2.0),
            &TitleBarDesc::new(body, 2.0, "zsh"),
        );
        assert!((out_1x.strip_rect.height() - 0.5).abs() < 1e-5);
        assert!((out_2x.strip_rect.height() - 1.0).abs() < 1e-5);

        // Agent-attached `<name> · <status>` emits 3 aligned label spans (name, ` · `, status word).
        let mut agent_desc = TitleBarDesc::new(body, 2.0, "wall-layout");
        agent_desc.agent_status = Some(AgentStatus::Waiting);
        let (agent_out, shapes, labels) =
            build_title_bar(&mut fonts, &style, ChromeView::new(24.0, 1.0), &agent_desc);
        assert!(agent_out.name_fits);
        assert_eq!(shapes.len(), 1);
        assert_eq!(labels.len(), 3);
        assert_eq!(labels[0].text, "wall-layout");
        assert_eq!(labels[1].text, " · ");
        assert_eq!(labels[2].text, "waiting");
        assert_eq!(labels[2].color, srgb_hex(0xf2b45a, 1.0));

        // Zero split bar_room suppresses the bar cleanly.
        let mut hidden_bar = TitleBarDesc::new(body, 2.0, "pane");
        hidden_bar.max_world_height = Some(0.0);
        let (zero_out, z_shapes, z_labels) =
            build_title_bar(&mut fonts, &style, ChromeView::new(24.0, 1.0), &hidden_bar);
        assert_eq!(zero_out.strip_rect.height(), 0.0);
        assert!(z_shapes.is_empty() && z_labels.is_empty());
    }

    #[test]
    fn group_selection_lasso_drop_map_label_and_notice_emit_expected_primitives() {
        let (metrics, mut atlas, family) = load_test_atlas();
        let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
        let style = ChromeStyle::default();
        let view = ChromeView::new(20.0, 2.0); // Retina 2x

        // Group frame: backdrop + elevated header + 1 label.
        let (gf, gf_shapes, gf_labels) = build_group_frame(
            &mut fonts,
            &style,
            view,
            &GroupFrameDesc {
                backdrop_rect: WorldRect::new(Vec2::ZERO, Vec2::new(30.0, 15.0)),
                header_rect: None,
                z: -4.0,
                name: "fleet",
                focused: true,
                hovered: false,
                level: 0,
                title_right: None,
            },
        );
        assert!(gf.header_rect.min.y >= gf.backdrop_rect.max.y - 1e-5);
        assert_eq!(gf_shapes.len(), 2);
        assert_eq!(gf_labels.len(), 1);
        assert!(gf_shapes[1].z() > gf_shapes[0].z());

        // Selection outline: expands by `3 * 2 / 20 = 0.3` world units on Retina 2x.
        let sel = build_selection_outline(
            &style,
            view,
            SelectionOutlineDesc {
                window_rect: WorldRect::new(Vec2::new(1.0, 2.0), Vec2::new(11.0, 8.0)),
                z: 10.0,
            },
        );
        let Shape::Rect(sel_r) = &sel[0] else {
            panic!("expected rect");
        };
        assert!((sel_r.rect.min.x - 0.7).abs() < 1e-5);
        assert!((sel_r.corner_radius_px - 6.0).abs() < 1e-5);

        // Status border: a busy, blocked or failed agent's window wears a band of its status
        // colour just outside it (`2 * 2 / 20 = 0.2` world units on Retina 2x); idle, ended
        // and the rest draw nothing.
        let window_rect = WorldRect::new(Vec2::new(1.0, 2.0), Vec2::new(11.0, 8.0));
        let status_border = |status| {
            let mut shapes = Vec::new();
            let rect = push_status_border(
                &mut shapes,
                &style,
                view,
                StatusBorderDesc {
                    window_rect,
                    status,
                    z: 10.0,
                    window_corner_radius_px: 6.0,
                },
            );
            (rect, shapes)
        };
        for status in [
            AgentStatus::Idle,
            AgentStatus::Ended,
            AgentStatus::Unknown,
            AgentStatus::Offline,
        ] {
            assert_eq!(status_border(status), (None, Vec::new()), "{status:?}");
        }
        for status in [
            AgentStatus::Processing,
            AgentStatus::Waiting,
            AgentStatus::Error,
        ] {
            let (rect, shapes) = status_border(status);
            let Some(rect) = rect else {
                panic!("{status:?} draws a border");
            };
            assert!((rect.min.x - 0.8).abs() < 1e-5 && (rect.max.y - 8.2).abs() < 1e-5);
            let [Shape::Rect(band)] = shapes.as_slice() else {
                panic!("{status:?}: one rect, got {shapes:?}");
            };
            assert_eq!(band.fill, None, "the band never covers the window");
            assert_eq!(band.stroke, Some(agent_status_srgb(status)));
            assert!((band.stroke_px - 4.0).abs() < 1e-5);
            assert!((band.corner_radius_px - 16.0).abs() < 1e-5);
        }

        // Drop preview: accepted is solid blue, refused is dashed red.
        let ok = build_drop_preview(
            &style,
            view,
            DropPreviewDesc {
                rect: WorldRect::new(Vec2::ZERO, Vec2::new(5.0, 4.0)),
                z: 9.0,
                accepted: true,
            },
        );
        let no = build_drop_preview(
            &style,
            view,
            DropPreviewDesc {
                rect: WorldRect::new(Vec2::ZERO, Vec2::new(5.0, 4.0)),
                z: 9.0,
                accepted: false,
            },
        );
        let (Shape::Rect(ok_r), Shape::Rect(no_r)) = (&ok[0], &no[0]) else {
            panic!("expected drop rects");
        };
        assert!(!ok_r.dash.is_dashed());
        assert!(no_r.dash.is_dashed());
        assert_ne!(ok_r.stroke, no_r.stroke);

        // Map label from `wall_core::labels::Placement` with leader + round-trip ScreenBox helper.
        let cam = WallCamera::new(Vec2::ZERO, 20.0);
        let vp = (1280, 800);
        let orig_world = WorldRect::new(Vec2::new(-5.0, -3.0), Vec2::new(7.0, 4.0));
        let sbox = world_rect_to_screen_box(orig_world, &cam, vp, 2.0);
        let round_trip = screen_box_to_world_rect(sbox, &cam, vp, 2.0);
        assert!((round_trip.min - orig_world.min).length() < 1e-4);
        assert!((round_trip.max - orig_world.max).length() < 1e-4);

        let placement = Placement {
            cand: Candidate::Right,
            label_box: ScreenBox::from_top_left(300.0, 200.0, 96.0, 18.0),
            leader: Some(Leader {
                x1: 300.0,
                y1: 209.0,
                x2: 280.0,
                y2: 209.0,
            }),
        };
        let (_, ml_shapes, ml_labels) = build_map_label(
            &mut fonts,
            &style,
            ChromeView::new(cam.zoom, 1.0),
            &MapLabelDesc {
                text: "worker-2",
                focused: false,
                hovered: false,
                z: 12.0,
                geometry: MapLabelGeometry::Placed {
                    placement,
                    camera: cam,
                    viewport: vp,
                },
            },
        );
        assert_eq!(ml_shapes.len(), 2, "leader + pill");
        assert!(matches!(ml_shapes[0], Shape::Leader(_)));
        assert_eq!(ml_labels.len(), 1);

        // Notice: Amber vs Red.
        let (amber_rect, n_shapes, n_labels) = build_notice(
            &mut fonts,
            &style,
            ChromeView::new(cam.zoom, 1.0),
            &NoticeDesc::new("paste refused by clipboard", NoticeKind::Red, cam, vp, 50.0),
        );
        assert!(amber_rect.is_some());
        assert_eq!(n_shapes.len(), 1);
        assert_eq!(n_labels.len(), 1);

        // Scrollback indicator: silent when live, draws thumb + badge when scrolled back.
        let body = WorldRect::new(Vec2::new(0.0, -24.0), Vec2::new(40.0, 0.0));
        let (live_pill, live_s, live_l) = build_scrollback_indicator(
            &mut fonts,
            ChromeView::new(20.0, 1.0),
            &ScrollbackIndicatorDesc {
                body_rect: body,
                z: 2.0,
                offset: 0,
                max: 200,
                visible_rows: 24,
                viewing: false,
                focused: true,
                hovered: false,
            },
        );
        assert!(live_pill.is_none());
        assert!(live_s.is_empty() && live_l.is_empty());

        let (sb_pill, sb_s, sb_l) = build_scrollback_indicator(
            &mut fonts,
            ChromeView::new(20.0, 1.0),
            &ScrollbackIndicatorDesc {
                body_rect: body,
                z: 2.0,
                offset: 42,
                max: 200,
                visible_rows: 24,
                viewing: true,
                focused: true,
                hovered: false,
            },
        );
        assert!(sb_pill.is_some());
        assert_eq!(sb_s.len(), 2, "thumb + badge rect");
        assert_eq!(sb_l.len(), 1);
        assert_eq!(sb_l[0].text, "↑42 · live");
    }

    #[test]
    fn fullscreen_veil_covers_complement_of_disjoint_and_overlapping_holes_without_overlap() {
        let bounds = WorldRect::new(Vec2::new(0.0, 0.0), Vec2::new(100.0, 80.0));
        let total_area = bounds.width() * bounds.height();

        // Single interior hole (20..60, 10..50) -> area 40*40 = 1600; 4 coalesced strips!
        let h1 = WorldRect::new(Vec2::new(20.0, 10.0), Vec2::new(60.0, 50.0));
        let single = fullscreen_veil_rects(bounds, &[h1]);
        assert_eq!(
            single.len(),
            4,
            "single interior hole should coalesce into 4 strips"
        );
        let veil_area: f32 = single.iter().map(|r| r.width() * r.height()).sum();
        assert!(
            (veil_area - (total_area - 1600.0)).abs() < 1e-2,
            "veil area {veil_area} != {}",
            total_area - 1600.0
        );
        for (i, a) in single.iter().enumerate() {
            assert!(!a.contains(h1.center()), "veil strip must not cover hole");
            for b in &single[i + 1..] {
                let ix = (a.max.x.min(b.max.x) - a.min.x.max(b.min.x)).max(0.0);
                let iy = (a.max.y.min(b.max.y) - a.min.y.max(b.min.y)).max(0.0);
                assert!(ix * iy < 1e-4, "veil strips {a:?} and {b:?} overlap!");
            }
        }

        // Two overlapping holes: union area = (40*40) + (40*40) - (20*20) = 2800.
        let h2 = WorldRect::new(Vec2::new(40.0, 30.0), Vec2::new(80.0, 70.0));
        let overlap = fullscreen_veil_rects(bounds, &[h1, h2]);
        let overlap_area: f32 = overlap.iter().map(|r| r.width() * r.height()).sum();
        assert!(
            (overlap_area - (total_area - 2800.0)).abs() < 1e-2,
            "overlapping-holes veil area {overlap_area} != {}",
            total_area - 2800.0
        );
        for (i, a) in overlap.iter().enumerate() {
            for b in &overlap[i + 1..] {
                let ix = (a.max.x.min(b.max.x) - a.min.x.max(b.min.x)).max(0.0);
                let iy = (a.max.y.min(b.max.y) - a.min.y.max(b.min.y)).max(0.0);
                assert!(ix * iy < 1e-4, "veil strips {a:?} and {b:?} overlap!");
            }
        }
    }

    #[test]
    fn ime_preedit_draws_underlined_label_clamped_inside_terminal_body() {
        let (metrics, mut atlas, family) = load_test_atlas();
        let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
        let view = ChromeView::new(24.0, 2.0);
        let body = WorldRect::new(Vec2::new(0.0, -50.0), Vec2::new(100.0, 0.0));
        let mut shapes = Vec::new();
        let mut labels = Vec::new();

        // Empty text emits nothing.
        assert!(push_ime_preedit(
            &mut shapes,
            &mut labels,
            &mut fonts,
            view,
            &ImePreeditDesc {
                text: "",
                cursor_top_left: Vec2::new(10.0, -4.0),
                cell_size: Vec2::new(1.2, 2.4),
                body_rect: body,
                z: 5.05,
            },
        )
        .is_none());
        assert!(shapes.is_empty() && labels.is_empty());

        // Near right edge clamps inside body_rect and emits backdrop + underline + label.
        let pill = push_ime_preedit(
            &mut shapes,
            &mut labels,
            &mut fonts,
            view,
            &ImePreeditDesc {
                text: "你好",
                cursor_top_left: Vec2::new(99.0, -4.0),
                cell_size: Vec2::new(1.2, 2.4),
                body_rect: body,
                z: 5.05,
            },
        )
        .expect("non-empty preedit should emit overlay rect");
        assert!(pill.min.x >= body.min.x && pill.max.x <= body.max.x);
        assert_eq!(shapes.len(), 2, "expected backdrop rect + underline bar");
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text, "你好");
    }
}
