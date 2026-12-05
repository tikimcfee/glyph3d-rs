//! Agent View panel input/state types, colour/style helpers, and shared micro-widgets.

use std::collections::BTreeMap;

use wall_core::agent_views::{
    AgentViewDescriptor, AgentViews, AgentViewsHost, ScreenPlacement, VisibleScreenPlacement,
};
use wall_core::camera::WallCamera as CoreWallCamera;
use wall_core::config::AgentSide;
use wall_core::geom::Rect as CoreRect;

use super::logic::{
    pick_side_for_screen_box, placement_rect_dims, status_spec, CardMetrics, CardUiState,
    PlacementUnits, EDGE_GRIP_PX,
};

/// One open Agent View card to draw this frame.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentViewCardInput {
    /// Snapshot descriptor from [`AgentViews::describe`].
    pub view: AgentViewDescriptor,
    /// Per-frame screen placement from [`AgentViews::screen_placement_of`].
    pub placement: VisibleScreenPlacement,
    /// Optional screen rectangle of the attached terminal window (body + title bar, in the same
    /// [`PlacementUnits`] as `placement`), enabling header-drag side picking and drop-ghost
    /// preview in addition to the header's `L`/`R`/`T`/`B` side buttons.
    pub terminal_screen_rect: Option<egui::Rect>,
}

/// Plain-data frame input for [`super::show`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentViewPanelInput {
    /// Visible Agent View cards in canvas draw order.
    pub cards: Vec<AgentViewCardInput>,
    /// When `true` (single-pane or group fullscreen active), no Agent View cards are drawn.
    pub fullscreen: bool,
    /// Coordinate units of `placement` and `terminal_screen_rect`.
    pub units: PlacementUnits,
}

/// Alias matching the uniform `<Panel>Input` naming across `crates/wall-ui/src/panels/`.
pub type Input = AgentViewPanelInput;

impl AgentViewPanelInput {
    /// Build [`AgentViewPanelInput`] directly from [`wall_core::agent_views::AgentViews`] and a
    /// [`wall_core::camera::WallCamera`] (logical points).
    pub fn from_views<S: AsRef<str>>(
        host: &dyn AgentViewsHost,
        views: &AgentViews,
        camera: &CoreWallCamera,
        order: &[S],
    ) -> Self {
        if host.fullscreen_active() {
            return Self {
                cards: Vec::new(),
                fullscreen: true,
                units: PlacementUnits::Points,
            };
        }
        let (vw, vh) = camera.view();
        let pose = camera.pose();
        let mut cards = Vec::new();
        for id_ref in order {
            let id = id_ref.as_ref();
            let ScreenPlacement::Visible(placement) =
                views.screen_placement_at(host, pose, vw, vh, id)
            else {
                continue;
            };
            let Some(view) = views.describe(host, id) else {
                continue;
            };
            let terminal_screen_rect = host.terminal(id).map(|term| {
                let bar = host.bar_height(id, pose.zoom).max(0.0);
                let win_world = CoreRect {
                    max_y: term.body_rect.max_y + bar,
                    ..term.body_rect
                };
                let sb = pose.to_screen_box(win_world, vw, vh);
                egui::Rect::from_min_max(
                    egui::pos2(sb.left as f32, sb.top as f32),
                    egui::pos2(sb.right as f32, sb.bottom as f32),
                )
            });
            cards.push(AgentViewCardInput {
                view,
                placement,
                terminal_screen_rect,
            });
        }
        Self {
            cards,
            fullscreen: false,
            units: PlacementUnits::Points,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct HeaderDragState {
    pub(super) id: String,
    pub(super) start_pos: egui::Pos2,
    pub(super) dragging: bool,
    pub(super) current_side: AgentSide,
}

/// A drag on a card's outer edge, in progress.
#[derive(Clone, Debug)]
pub(super) struct EdgeResize {
    /// The card's terminal.
    pub(super) id: String,
    pub(super) side: AgentSide,
    /// The knob's value when the drag began, in world units.
    pub(super) start: f64,
    /// Where the pointer went down.
    pub(super) from: egui::Pos2,
    /// Screen points a world unit took when the drag began.
    pub(super) zoom: f64,
    /// The value last sent, so each is sent once.
    pub(super) sent: f64,
}

/// Persistent UI state across frames for all Agent View cards on the wall.
#[derive(Clone, Debug, Default)]
pub struct AgentViewPanelState {
    pub(super) cards: BTreeMap<String, CardUiState>,
    pub(super) drag: Option<HeaderDragState>,
    /// A drag on a card's outer edge, in progress (`card_edge_grip`).
    pub(super) resize: Option<EdgeResize>,
    /// True when an open category menu drawer should capture keyboard input (`Escape` to close)
    /// rather than forwarding keys to the focused terminal.
    pub wants_keyboard: bool,
    /// True when the pointer is over any visible Agent View card/badge or dragging a card header.
    pub wants_pointer: bool,
    /// Set when the user clicks an unfocused Agent View card so the host can focus its terminal
    /// without camera-framing (`wall.focus(id)` in JS; `commands.rs` only has `wall.reveal`).
    pub clicked_focus_id: Option<String>,
    /// `(terminal_id, stick_bottom)` transitions observed from scroll/follow interactions so the
    /// host can optionally sync [`AgentViews::set_stick_bottom`].
    pub stick_bottom_changes: Vec<(String, bool)>,
    /// Per-frame interactive hit rectangles recorded by semantic key (`"<term_id>:<widget_key>"`),
    /// enabling deterministic headless click tests without brittle pixel coordinates.
    pub(super) hit_rects: BTreeMap<String, egui::Rect>,
}

/// Alias matching the uniform `<Panel>State` naming across `crates/wall-ui/src/panels/`.
pub type State = AgentViewPanelState;

impl AgentViewPanelState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrow a terminal's [`CardUiState`], if present.
    pub fn card(&self, id: &str) -> Option<&CardUiState> {
        self.cards.get(id)
    }

    /// Mutable access to a terminal's [`CardUiState`].
    pub fn card_mut(&mut self, id: &str) -> &mut CardUiState {
        self.cards.entry(id.to_string()).or_default()
    }

    /// Drain `(terminal_id, stick_bottom)` changes recorded during [`super::show`].
    pub fn take_stick_bottom_changes(&mut self) -> Vec<(String, bool)> {
        std::mem::take(&mut self.stick_bottom_changes)
    }

    /// Take the unfocused terminal ID clicked during [`super::show`], if any.
    pub fn take_clicked_focus_id(&mut self) -> Option<String> {
        self.clicked_focus_id.take()
    }

    /// Look up the last rendered screen rectangle (in egui points) for `"<term_id>:<action>"`.
    pub fn hit_rect(&self, id: &str, action: &str) -> Option<egui::Rect> {
        self.hit_rects.get(&format!("{id}:{action}")).copied()
    }
}

#[derive(Clone, Copy)]
pub(super) struct StatusDot {
    pub(super) color: egui::Color32,
    pub(super) glyph: &'static str,
    pub(super) label: &'static str,
}

pub(super) fn status_dot(view: &AgentViewDescriptor) -> StatusDot {
    let spec = status_spec(view);
    StatusDot {
        color: rgb_hex(spec.rgb),
        glyph: spec.glyph,
        label: spec.label,
    }
}

pub(super) const fn rgb_hex(hex: u32) -> egui::Color32 {
    egui::Color32::from_rgb(
        ((hex >> 16) & 0xFF) as u8,
        ((hex >> 8) & 0xFF) as u8,
        (hex & 0xFF) as u8,
    )
}

pub(super) fn parse_css_hex(s: &str) -> Option<egui::Color32> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    Some(rgb_hex(val))
}

pub(super) fn with_alpha(c: egui::Color32, alpha: f32) -> egui::Color32 {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    let next_a = ((f32::from(a) * alpha.clamp(0.0, 1.0)).round() as u8).max(1);
    egui::Color32::from_rgba_unmultiplied(r, g, b, next_a)
}

pub(super) fn apply_scaled_card_style(ui: &mut egui::Ui, m: CardMetrics) {
    let s = m.s;
    let style = ui.style_mut();
    style.spacing.interact_size = egui::Vec2::ZERO;
    style.spacing.button_padding = egui::vec2((4.0 * s).max(2.0), (1.0 * s).max(0.5));
    style.spacing.item_spacing = egui::vec2((4.0 * s).max(1.5), (2.0 * s).max(1.0));
    style.spacing.window_margin = egui::Margin::ZERO;
    style.spacing.scroll.bar_width = (5.0 * s).clamp(3.0, 8.0);
    style.spacing.scroll.floating = true;
    // The card's outer edge is a resize grip: a scroll bar stays clear of it.
    style.spacing.scroll.bar_outer_margin = EDGE_GRIP_PX;
    style.visuals.override_text_color = Some(rgb_hex(0xd4d9e4));
    style.visuals.widgets.noninteractive.bg_stroke =
        egui::Stroke::new(m.hairline, rgb_hex(0x263149));
}

#[derive(Clone, Copy)]
pub(super) struct BtnColors {
    pub(super) bg: egui::Color32,
    pub(super) fg: egui::Color32,
    pub(super) border: egui::Color32,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal compact button helper keeps visual styling, tooltip, and test-hit registration together"
)]
pub(super) fn mini_button(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    term_id: &str,
    hit_key: &str,
    label: &str,
    font_px: f32,
    pad: egui::Vec2,
    colors: BtnColors,
    hairline: f32,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    let font = egui::FontId::monospace(font_px);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, colors.fg);
    let desired = galley.size() + pad * 2.0;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (_, rect) = ui.allocate_space(desired);
    let resp = ui.interact(rect, egui::Id::new(("av_btn", term_id, hit_key)), sense);
    hits.insert(format!("{term_id}:{hit_key}"), rect);

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let fill = if hovered {
            brighten(colors.bg, 18)
        } else {
            colors.bg
        };
        let stroke_col = if hovered {
            brighten(colors.border, 24)
        } else {
            colors.border
        };
        ui.painter().rect_filled(rect, 0.0, fill);
        if colors.border != egui::Color32::TRANSPARENT && hairline > 0.0 {
            ui.painter().rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(hairline, stroke_col),
                egui::StrokeKind::Inside,
            );
        }
        let text_pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(
            text_pos,
            galley,
            if enabled {
                colors.fg
            } else {
                with_alpha(colors.fg, 0.5)
            },
        );
    }

    if !tooltip.is_empty() {
        resp.on_hover_text(tooltip)
    } else {
        resp
    }
}

pub(super) fn brighten(c: egui::Color32, delta: u8) -> egui::Color32 {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    egui::Color32::from_rgba_unmultiplied(
        r.saturating_add(delta),
        g.saturating_add(delta),
        b.saturating_add(delta),
        a,
    )
}

pub(super) fn truncate_to_width(
    painter: &egui::Painter,
    text: &str,
    font: &egui::FontId,
    max_w: f32,
) -> String {
    if text.is_empty() || max_w <= 4.0 {
        return String::new();
    }
    let full = painter.layout_no_wrap(text.to_string(), font.clone(), egui::Color32::WHITE);
    if full.size().x <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let g = painter.layout_no_wrap(candidate, font.clone(), egui::Color32::WHITE);
        if g.size().x <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        chars[..lo].iter().collect::<String>() + "…"
    }
}

/// Convert a screen-space pointer position (origin top-left, +Y down) relative to a terminal's
/// screen-space window rectangle into an [`AgentSide`] via [`wall_core::agent_view::pick_agent_side`]
/// (which operates in world space where +Y is up).
pub fn pick_side_screen_space(term_screen_rect: egui::Rect, pointer: egui::Pos2) -> AgentSide {
    pick_side_for_screen_box(
        term_screen_rect.min.x,
        term_screen_rect.min.y,
        term_screen_rect.max.x,
        term_screen_rect.max.y,
        pointer.x,
        pointer.y,
    )
}

pub(super) fn preview_ghost_screen_rect(
    term_rect: egui::Rect,
    current_card_rect: egui::Rect,
    side: AgentSide,
    s: f32,
) -> egui::Rect {
    let gap = (6.0 * s).max(2.0);
    let w = current_card_rect.width().max(48.0 * s);
    let h = current_card_rect.height().max(48.0 * s);
    match side {
        AgentSide::Left => egui::Rect::from_min_max(
            egui::pos2(term_rect.min.x - gap - w, term_rect.min.y),
            egui::pos2(term_rect.min.x - gap, term_rect.max.y),
        ),
        AgentSide::Right => egui::Rect::from_min_max(
            egui::pos2(term_rect.max.x + gap, term_rect.min.y),
            egui::pos2(term_rect.max.x + gap + w, term_rect.max.y),
        ),
        AgentSide::Top => egui::Rect::from_min_max(
            egui::pos2(term_rect.min.x, term_rect.min.y - gap - h),
            egui::pos2(term_rect.max.x, term_rect.min.y - gap),
        ),
        AgentSide::Bottom => egui::Rect::from_min_max(
            egui::pos2(term_rect.min.x, term_rect.max.y + gap),
            egui::pos2(term_rect.max.x, term_rect.max.y + gap + h),
        ),
    }
}

pub(super) fn draw_dashed_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    stroke: egui::Stroke,
    dash: f32,
    gap: f32,
) {
    let corners = [
        (rect.left_top(), rect.right_top()),
        (rect.right_top(), rect.right_bottom()),
        (rect.right_bottom(), rect.left_bottom()),
        (rect.left_bottom(), rect.left_top()),
    ];
    let step = (dash + gap).max(2.0);
    for (a, b) in corners {
        let dir = b - a;
        let len = dir.length();
        if len <= 1e-3 {
            continue;
        }
        let unit = dir / len;
        let mut t = 0.0;
        while t < len {
            let t_end = (t + dash).min(len);
            painter.line_segment([a + unit * t, a + unit * t_end], stroke);
            t += step;
        }
    }
}

pub(super) fn placement_in_points(
    p: &VisibleScreenPlacement,
    units: PlacementUnits,
    ppp: f32,
) -> (egui::Rect, f32, bool) {
    let (left, top, width, height, scale, badge_mode) = placement_rect_dims(p, units, ppp);
    (
        egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(width, height)),
        scale,
        badge_mode,
    )
}

pub(super) fn scroll_card_to_tail(state: &mut AgentViewPanelState, id: &str) {
    let cs = state.cards.entry(id.to_string()).or_default();
    let changed = !cs.stick_bottom || cs.local_unread > 0;
    cs.stick_bottom = true;
    cs.last_host_stick_bottom = Some(true);
    cs.local_unread = 0;
    cs.scroll_to_tail_next = true;
    if changed {
        state.stick_bottom_changes.push((id.to_string(), true));
    }
}
