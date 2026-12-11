//! Translates a `wall_core::wall::WallFrame` description into [`Shape`]s,
//! [`Label`]s, and [`PaperStyle`] by delegating every element to [`super::chrome`].

use std::collections::HashMap;

use glam::Vec2;
use wall_core::conn::{PanelOverlayAction, PanelOverlayTone};
use wall_core::geom::{Point, Rect};
use wall_core::labels::{Candidate, Placement};
use wall_core::layout::BAR_ROOM;
use wall_core::status::StatusTone;
use wall_core::wall::{TerminalFrame, WallFrame as DescribedFrame};

use super::camera::WallCamera;
use super::chrome::{
    push_clip, push_conn_overlay, push_drop_preview, push_fullscreen_veil, push_graph_edge,
    push_group_frame, push_lasso, push_map_label, push_message_flight, push_notice,
    push_resize_confirm_card, push_scrollback_indicator, push_selection_outline,
    push_status_border, push_team_chips, push_tie_line, push_tie_mark, push_title_bar, ChromeFonts,
    ChromeStyle, ChromeView, ClipDesc, ConnOverlayDesc, DropPreviewDesc, FullscreenVeilDesc,
    GraphEdgeDesc, GraphEdgeStyle, GroupFrameDesc, LassoDesc, MapLabelDesc, MapLabelGeometry,
    MessageFlightDesc, NoticeDesc, NoticeKind, ResizeConfirmCardDesc, ScrollbackIndicatorDesc,
    SelectionOutlineDesc, StatusBorderDesc, TeamChipDesc, TitleBarDesc,
};

/// Plain-data scrollback view position supplied per terminal by the host session layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalScrollback {
    pub offset: u64,
    pub max: u64,
    pub viewing: bool,
}

/// Hit region of a rendered scrolled-back jump-to-live pill, in both world units
/// and logical CSS screen pixels (`[min_x, min_y, max_x, max_y]`, Y down).
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollbackPillHit {
    pub terminal_id: String,
    pub world_rect: WorldRect,
    pub screen_rect: [f64; 4],
}

impl ScrollbackPillHit {
    /// Whether logical screen point `(x, y)` lies inside this pill's hit rect.
    pub fn contains_screen(&self, x: f64, y: f64) -> bool {
        let [x0, y0, x1, y1] = self.screen_rect;
        x >= x0 && x <= x1 && y >= y0 && y <= y1
    }
}

/// Click action attached to a title-bar pill (non-`Live` connection pill or non-owner Take badge)
/// or an in-panel overlay / confirmation card button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConnActionKind {
    /// Explicit reconnect / probe retry (`terminal.retry <id>`).
    Retry,
    /// Explicit card dismissal (`terminal.dismiss <id>`).
    Dismiss,
    /// Explicit durable ownership take from a non-owner title-bar badge (`terminal.take <id> --force`).
    Take,
    /// Confirm a pending 2-step `"Owned by <device> · Take & resize?"` prompt.
    ConfirmTakeResize,
    /// Cancel a pending 2-step `"Owned by <device> · Take & resize?"` prompt.
    CancelTakeResize,
    /// Non-button backdrop of the floating 2-step resize-confirm card (consumes pointer clicks so
    /// clicking card text/padding does not fall through to the terminal underneath).
    ConfirmTakeResizeBackdrop,
}

impl ConnActionKind {
    /// Whether hovering this hit should display a clickable pointer cursor.
    pub fn is_interactive_button(self) -> bool {
        !matches!(self, Self::ConfirmTakeResizeBackdrop)
    }
}

impl From<PanelOverlayAction> for ConnActionKind {
    fn from(value: PanelOverlayAction) -> Self {
        match value {
            PanelOverlayAction::Retry => Self::Retry,
            PanelOverlayAction::Dismiss => Self::Dismiss,
        }
    }
}

/// Hit region of a clickable non-`Live` connection badge or overlay button, in both world units
/// and logical CSS screen pixels (`[min_x, min_y, max_x, max_y]`, Y down), ordered back-to-front
/// by terminal `z`.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnActionHit {
    pub terminal_id: String,
    pub kind: ConnActionKind,
    pub z: f32,
    pub world_rect: WorldRect,
    pub screen_rect: [f64; 4],
}

impl ConnActionHit {
    /// Whether logical screen point `(x, y)` lies inside this action's hit rect.
    pub fn contains_screen(&self, x: f64, y: f64) -> bool {
        let [x0, y0, x1, y1] = self.screen_rect;
        x >= x0 && x <= x1 && y >= y0 && y <= y1
    }
}
use super::labels::Label;
use super::metrics::WorldRect;
use super::paper::PaperStyle;
use super::shapes::Shape;
use super::srgb_hex;

/// Depth for multi-terminal selection outlines: above the canvas Z-stack
/// (`Z_MAX_STACK = 420`), below the fullscreen veil (`FULLSCREEN_BACKDROP_Z = 459`).
const Z_SELECTION: f32 = 430.0;

/// Depth for screen-space overlays (lasso, drop preview, map labels, notice):
/// above fullscreen terminals (`FULLSCREEN_Z = 460`) and inside `WallCamera::DEFAULT_Z_MAX` (`1000`).
const Z_OVERLAY: f32 = 900.0;

/// Parse `#rrggbb` or `#rgb` into normalized sRGB RGBA (`0.0..=1.0`), falling
/// back to loud magenta on invalid input.
pub fn css_color(s: &str, alpha: f32) -> [f32; 4] {
    let h = s.trim().trim_start_matches('#').as_bytes();
    let hex_digit = |b: u8| -> Option<u32> {
        match b {
            b'0'..=b'9' => Some(u32::from(b - b'0')),
            b'a'..=b'f' => Some(u32::from(b - b'a' + 10)),
            b'A'..=b'F' => Some(u32::from(b - b'A' + 10)),
            _ => None,
        }
    };
    let parsed = match h.len() {
        3 => (|| {
            let r = hex_digit(h[0])?;
            let g = hex_digit(h[1])?;
            let b = hex_digit(h[2])?;
            Some(((r * 17) << 16) | ((g * 17) << 8) | (b * 17))
        })(),
        6 => (|| {
            let mut v = 0u32;
            for &b in h {
                v = (v << 4) | hex_digit(b)?;
            }
            Some(v)
        })(),
        _ => None,
    };
    match parsed {
        Some(v) => srgb_hex(v, alpha),
        None => [1.0, 0.0, 1.0, alpha],
    }
}

#[inline]
/// The smallest rect holding every point, if there is one.
fn points_bounds(points: &[Vec2]) -> Option<WorldRect> {
    let first = *points.first()?;
    let (lo, hi) = points
        .iter()
        .fold((first, first), |(lo, hi), p| (lo.min(*p), hi.max(*p)));
    Some(WorldRect::new(lo, hi))
}

fn to_world_rect(r: Rect) -> WorldRect {
    WorldRect::new(
        Vec2::new(r.min_x as f32, r.min_y as f32),
        Vec2::new(r.max_x as f32, r.max_y as f32),
    )
}

#[inline]
/// The corner radius (logical px) a window is drawn with, so a band hugging it follows its
/// curve: the body's corners clamp to a quarter of the panel and three text insets
/// (`fs_panel` in `wall_cells.wgsl`), a title strip's to half its height (`wall_shapes.wgsl`).
/// The smaller of the two, so the band never cuts inside a corner.
fn drawn_window_corner_px(
    corner_radius_px: f32,
    view: ChromeView,
    body: WorldRect,
    cell_origin: Vec2,
    strip: Option<WorldRect>,
) -> f32 {
    let px_per_world = 1.0 / view.css_to_world(1.0).max(1e-9);
    let size = body.max - body.min;
    let inset = (cell_origin.x - body.min.x).min(body.max.y - cell_origin.y);
    let mut r = corner_radius_px
        .min(0.25 * size.x.min(size.y) * px_per_world)
        .min(3.0 * inset * px_per_world);
    if let Some(strip) = strip {
        let strip_size = strip.max - strip.min;
        r = r.min(0.5 * strip_size.x.min(strip_size.y) * px_per_world);
    }
    r.max(0.0)
}

fn to_vec2(p: Point) -> Vec2 {
    Vec2::new(p.x as f32, p.y as f32)
}

/// Append all in-scene chrome (`groups`, `title_bars`, `selection_outlines`,
/// `lasso`, `drop_preview`, `fullscreen_backdrop`, `map_labels`, `status_notice`,
/// and `notice`) from `described` into `shapes` and `labels`, and return the
/// frame's [`PaperStyle`].
///
/// `camera.zoom` is in physical screen pixels per world unit (`described.camera.zoom * scale_factor`),
/// `viewport` is physical `(width, height)`, and world units follow `wall_core`
/// (`WORLD_CELL_HEIGHT = 2.4`, `BAR_ROOM = 9.6`).
pub fn describe_frame_chrome(
    described: &DescribedFrame,
    camera: &WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
    fonts: &mut ChromeFonts<'_>,
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
) -> PaperStyle {
    describe_frame_chrome_with_scrollback(
        described,
        camera,
        viewport,
        scale_factor,
        fonts,
        shapes,
        labels,
        |_| None,
    )
}

/// Same as [`describe_frame_chrome`], plus per-terminal scrollback indicators
/// whenever `scrollback(id)` reports a scrolled-back terminal (`viewing || offset > 0`).
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors describe_frame_chrome with one callback for session scrollback state"
)]
pub fn describe_frame_chrome_with_scrollback(
    described: &DescribedFrame,
    camera: &WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
    fonts: &mut ChromeFonts<'_>,
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    scrollback: impl Fn(&str) -> Option<TerminalScrollback>,
) -> PaperStyle {
    let mut unused_hits = Vec::new();
    describe_frame_chrome_with_scrollback_hits(
        described,
        camera,
        viewport,
        scale_factor,
        fonts,
        shapes,
        labels,
        scrollback,
        None,
        &mut unused_hits,
    )
}

/// Same as [`describe_frame_chrome_with_scrollback`], also highlighting
/// `hovered_pill` and appending each emitted badge's hit rectangle to `pill_hits`
/// (in back-to-front terminal order, so callers hit-test `.iter().rev()`).
#[expect(
    clippy::too_many_arguments,
    reason = "extends describe_frame_chrome_with_scrollback with hover state and pill hit output"
)]
pub fn describe_frame_chrome_with_scrollback_hits(
    described: &DescribedFrame,
    camera: &WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
    fonts: &mut ChromeFonts<'_>,
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    scrollback: impl Fn(&str) -> Option<TerminalScrollback>,
    hovered_pill: Option<&str>,
    pill_hits: &mut Vec<ScrollbackPillHit>,
) -> PaperStyle {
    describe_frame_chrome_with_options(
        described,
        camera,
        viewport,
        scale_factor,
        fonts,
        shapes,
        labels,
        scrollback,
        hovered_pill,
        pill_hits,
        true,
    )
}

/// Same as [`describe_frame_chrome_with_scrollback_hits`], with `draw_status_notice`
/// controlling whether `described.status_notice` is painted on the canvas layer
/// (set `false` when `egui-ui` paints the interactive dismissible banner in `status::show_notice`,
/// while still reserving top spacing so transient notices stack cleanly underneath it).
#[expect(
    clippy::too_many_arguments,
    reason = "extends describe_frame_chrome_with_scrollback_hits with canvas status-notice toggle"
)]
pub fn describe_frame_chrome_with_options(
    described: &DescribedFrame,
    camera: &WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
    fonts: &mut ChromeFonts<'_>,
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    scrollback: impl Fn(&str) -> Option<TerminalScrollback>,
    hovered_pill: Option<&str>,
    pill_hits: &mut Vec<ScrollbackPillHit>,
    draw_status_notice: bool,
) -> PaperStyle {
    let mut unused_conn_hits = Vec::new();
    describe_frame_chrome_full(
        described,
        camera,
        viewport,
        scale_factor,
        fonts,
        shapes,
        labels,
        scrollback,
        hovered_pill,
        pill_hits,
        None,
        &mut unused_conn_hits,
        None,
        draw_status_notice,
    )
}

/// Full chrome description including clickable non-`Live` title-bar badges, cleared panel
/// `Reconnecting` / `Lost` overlays, and dismissible `[exited]` cards with local clock formatting.
#[expect(
    clippy::too_many_arguments,
    reason = "single entry point translating WallFrame chrome, scrollback pills, and conn-state cards"
)]
pub fn describe_frame_chrome_full(
    described: &DescribedFrame,
    camera: &WallCamera,
    viewport: (u32, u32),
    scale_factor: f32,
    fonts: &mut ChromeFonts<'_>,
    shapes: &mut Vec<Shape>,
    labels: &mut Vec<Label<'static>>,
    scrollback: impl Fn(&str) -> Option<TerminalScrollback>,
    hovered_pill: Option<&str>,
    pill_hits: &mut Vec<ScrollbackPillHit>,
    hovered_conn_action: Option<(&str, ConnActionKind)>,
    conn_action_hits: &mut Vec<ConnActionHit>,
    format_clock: Option<&dyn Fn(u64) -> String>,
    draw_status_notice: bool,
) -> PaperStyle {
    let view = ChromeView::new(camera.zoom, scale_factor);
    let mut style = ChromeStyle {
        bar_max_world: BAR_ROOM as f32,
        // `WallNames` in `wall-core` has already made the bar-vs-map-label
        // decision (with hysteresis) and exposed it in `bar.text_visible`.
        min_text_px: 0.0,
        bar_corner_radius_px: described.corner_radius as f32,
        ..ChromeStyle::default()
    };
    if let Some(veil) = &described.fullscreen_backdrop {
        style.veil_fill = css_color(&veil.background, veil.opacity as f32);
    }

    let visible = camera
        .visible_world_rect(viewport)
        .expand(4.0 / camera.zoom.max(1e-3));

    let term_by_id: HashMap<&str, &TerminalFrame> = described
        .terminals
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let bar_by_id: HashMap<&str, (&str, bool)> = described
        .title_bars
        .iter()
        .map(|b| {
            (
                b.terminal_id.as_str(),
                (b.name.as_str(), b.rect.height() > 0.0),
            )
        })
        .collect();

    // 1. Group frames & headers (behind member terminals), culled to visible world bounds.
    for group in &described.groups {
        let backdrop_rect = to_world_rect(group.frame_rect);
        let header_rect = to_world_rect(group.header_rect);
        let group_bounds = backdrop_rect.union(header_rect);
        if !group_bounds.intersects(visible) {
            continue;
        }
        push_group_frame(
            shapes,
            labels,
            fonts,
            &style,
            view,
            &GroupFrameDesc {
                backdrop_rect,
                header_rect: Some(header_rect),
                z: group.z as f32,
                name: &group.name,
                focused: group.focused,
                hovered: group.hovered,
                level: group.level,
                title_right: group
                    .chips
                    .first()
                    .map(|c| c.rect.min_x as f32)
                    .or_else(|| group.tabs.first().map(|t| t.rect.min_x as f32)),
            },
        );
        if !group.chips.is_empty() {
            let chips: Vec<TeamChipDesc<'_>> = group
                .chips
                .iter()
                .map(|c| TeamChipDesc {
                    rect: to_world_rect(c.rect),
                    label: &c.label,
                    text_height: c.text_height as f32,
                    state: &c.state,
                    blocked_by_decision: c.blocked_by_decision,
                    hovered: c.hovered,
                    full: &c.full,
                    stale: c.stale,
                })
                .collect();
            push_team_chips(
                shapes,
                labels,
                fonts,
                view,
                &chips,
                group.z as f32 + style.group_header_z_offset + 0.01,
            );
        }
        // A tabs column's tabs, drawn as the header's chips are: the shown
        // one lit.
        if !group.tabs.is_empty() {
            let tabs: Vec<TeamChipDesc<'_>> = group
                .tabs
                .iter()
                .map(|t| TeamChipDesc {
                    rect: to_world_rect(t.rect),
                    label: &t.label,
                    text_height: t.text_height as f32,
                    state: if t.shown { "tab-shown" } else { "tab" },
                    blocked_by_decision: false,
                    hovered: false,
                    full: "",
                    stale: false,
                })
                .collect();
            push_team_chips(
                shapes,
                labels,
                fonts,
                view,
                &tabs,
                group.z as f32 + style.group_header_z_offset + 0.01,
            );
        }
    }

    let inv_sf = 1.0 / f64::from(view.safe_scale());
    let project_screen_rect = |world_rect: WorldRect| -> [f64; 4] {
        let tl = camera.world_to_screen(Vec2::new(world_rect.min.x, world_rect.max.y), viewport);
        let br = camera.world_to_screen(Vec2::new(world_rect.max.x, world_rect.min.y), viewport);
        [
            f64::from(tl.x) * inv_sf,
            f64::from(tl.y) * inv_sf,
            f64::from(br.x) * inv_sf,
            f64::from(br.y) * inv_sf,
        ]
    };

    // 2. Terminal title bars (always reserving `BAR_BUTTON_ROOM` on the right, matching `WallNames.js`).
    for bar in &described.title_bars {
        let strip_world = to_world_rect(bar.rect);
        if !strip_world.intersects(visible) {
            continue;
        }

        let (body_rect, selected) = match term_by_id.get(bar.terminal_id.as_str()) {
            Some(tf) => (to_world_rect(tf.body_rect), tf.selected),
            None => (
                WorldRect::new(
                    Vec2::new(strip_world.min.x, strip_world.min.y - 1.0),
                    Vec2::new(strip_world.max.x, strip_world.min.y),
                ),
                false,
            ),
        };
        let mut desc = TitleBarDesc::new(body_rect, bar.z as f32, &bar.name);
        desc.strip_rect = Some(strip_world);
        desc.agent_status = bar.agent_status;
        desc.focused = bar.focused;
        desc.hovered = bar.hovered;
        desc.selected = selected;
        desc.name_visible = bar.text_visible;
        desc.max_world_height = Some(bar.rect.height() as f32);
        desc.reserve_button_room = true;
        let conn_badge_action = if !bar.conn_state.is_live() {
            let ov = bar.conn_state.overlay(&bar.name, format_clock);
            let kind = ov.as_ref().and_then(|o| o.action).map(ConnActionKind::from);
            if let (Some(pill_text), Some(overlay)) = (bar.conn_state.title_pill(), ov.as_ref()) {
                desc.conn_pill = Some((pill_text, overlay.tone, kind.is_some()));
                desc.conn_pill_hovered = kind
                    .is_some_and(|k| hovered_conn_action == Some((bar.terminal_id.as_str(), k)));
            }
            kind
        } else if let Some(badge) = bar.owner_badge.as_ref() {
            let tone = if badge.read_only || badge.owner_label.is_none() {
                PanelOverlayTone::Muted
            } else {
                PanelOverlayTone::Amber
            };
            desc.conn_pill = Some((badge.text.as_str(), tone, badge.can_take));
            desc.conn_pill_hovered = badge.can_take
                && hovered_conn_action == Some((bar.terminal_id.as_str(), ConnActionKind::Take));
            badge.can_take.then_some(ConnActionKind::Take)
        } else {
            None
        };
        let layout = push_title_bar(shapes, labels, fonts, &style, view, &desc);
        if let (Some(world_rect), Some(kind)) = (layout.conn_pill_rect, conn_badge_action) {
            conn_action_hits.push(ConnActionHit {
                terminal_id: bar.terminal_id.clone(),
                kind,
                z: bar.z as f32,
                world_rect,
                screen_rect: project_screen_rect(world_rect),
            });
        }
    }

    // 2a. Agent-status borders: a coloured band around each window (body and title strip)
    //     whose agent is working, blocked on a prompt, or failed. Idle draws nothing.
    let strip_by_id: HashMap<&str, WorldRect> = described
        .title_bars
        .iter()
        .filter(|b| b.rect.height() > 0.0)
        .map(|b| (b.terminal_id.as_str(), to_world_rect(b.rect)))
        .collect();
    let status_pad = style.status_border_px * view.safe_scale() / camera.zoom.max(1e-3);
    for term in &described.terminals {
        let Some(status) = term.agent_status.filter(|s| s.shows_border()) else {
            continue;
        };
        let body_rect = to_world_rect(term.body_rect);
        let strip = strip_by_id.get(term.id.as_str()).copied();
        let window_rect = strip.map_or(body_rect, |strip| body_rect.union(strip));
        if !window_rect.expand(status_pad).intersects(visible) {
            continue;
        }
        push_status_border(
            shapes,
            &style,
            view,
            StatusBorderDesc {
                window_rect,
                status,
                z: term.z as f32,
                window_corner_radius_px: drawn_window_corner_px(
                    described.corner_radius as f32,
                    view,
                    body_rect,
                    to_vec2(term.cell_origin),
                    strip,
                ),
            },
        );
    }

    // 2b. Per-terminal cleared non-`Live` overlays / `[exited]` cards, or scrolled-back indicators
    //     on live terminals (silent on live bottom or off-screen terminals).
    for term in &described.terminals {
        let body_rect = to_world_rect(term.body_rect);
        if !body_rect.intersects(visible) {
            continue;
        }
        if !term.conn_state.is_live() {
            let (label, square_top) = bar_by_id
                .get(term.id.as_str())
                .copied()
                .unwrap_or((term.id.as_str(), false));
            if let Some(overlay) = term.conn_state.overlay(label, format_clock) {
                let kind = overlay.action.map(ConnActionKind::from);
                let action_hovered =
                    kind.is_some_and(|k| hovered_conn_action == Some((term.id.as_str(), k)));
                if let Some(world_rect) = push_conn_overlay(
                    shapes,
                    labels,
                    fonts,
                    view,
                    &ConnOverlayDesc {
                        body_rect,
                        z: term.z as f32,
                        overlay: &overlay,
                        action_hovered,
                        corner_radius_px: described.corner_radius as f32,
                        square_top,
                    },
                ) {
                    if let Some(kind) = kind {
                        conn_action_hits.push(ConnActionHit {
                            terminal_id: term.id.clone(),
                            kind,
                            z: term.z as f32,
                            world_rect,
                            screen_rect: project_screen_rect(world_rect),
                        });
                    }
                }
            }
            continue;
        }
        if let Some(confirm) = term.resize_confirm.as_ref() {
            if let Some(hits) = push_resize_confirm_card(
                shapes,
                labels,
                fonts,
                view,
                &ResizeConfirmCardDesc {
                    body_rect,
                    z: term.z as f32,
                    confirm,
                    confirm_hovered: hovered_conn_action
                        == Some((term.id.as_str(), ConnActionKind::ConfirmTakeResize)),
                    cancel_hovered: hovered_conn_action
                        == Some((term.id.as_str(), ConnActionKind::CancelTakeResize)),
                },
            ) {
                // Push backdrop first so `hits.iter().rev()` resolves the foreground buttons
                // (`ConfirmTakeResize` / `CancelTakeResize`) ahead of the card background while
                // still absorbing clicks on the card's text/padding.
                conn_action_hits.push(ConnActionHit {
                    terminal_id: term.id.clone(),
                    kind: ConnActionKind::ConfirmTakeResizeBackdrop,
                    z: term.z as f32 + 0.08,
                    world_rect: hits.card_rect,
                    screen_rect: project_screen_rect(hits.card_rect),
                });
                conn_action_hits.push(ConnActionHit {
                    terminal_id: term.id.clone(),
                    kind: ConnActionKind::ConfirmTakeResize,
                    z: term.z as f32 + 0.095,
                    world_rect: hits.confirm_rect,
                    screen_rect: project_screen_rect(hits.confirm_rect),
                });
                conn_action_hits.push(ConnActionHit {
                    terminal_id: term.id.clone(),
                    kind: ConnActionKind::CancelTakeResize,
                    z: term.z as f32 + 0.095,
                    world_rect: hits.cancel_rect,
                    screen_rect: project_screen_rect(hits.cancel_rect),
                });
            }
        }
        if let Some(sb) = scrollback(&term.id) {
            if sb.viewing || sb.offset > 0 {
                if let Some(world_rect) = push_scrollback_indicator(
                    shapes,
                    labels,
                    fonts,
                    view,
                    &ScrollbackIndicatorDesc {
                        body_rect,
                        z: term.z as f32,
                        offset: sb.offset,
                        max: sb.max,
                        visible_rows: term.rows.min(u32::from(u16::MAX)) as u16,
                        viewing: sb.viewing,
                        focused: term.focused,
                        hovered: hovered_pill == Some(term.id.as_str()),
                    },
                ) {
                    pill_hits.push(ScrollbackPillHit {
                        terminal_id: term.id.clone(),
                        world_rect,
                        screen_rect: project_screen_rect(world_rect),
                    });
                }
            }
        }
    }
    conn_action_hits.sort_by(|a, b| a.z.total_cmp(&b.z));

    // 3. Multi-terminal selection outlines (`3px` outside each visible selected window).
    let sel_pad = (style.selection_gap_px + style.selection_stroke_px) * view.safe_scale()
        / camera.zoom.max(1e-3);
    for (idx, sel) in described.selection_outlines.iter().enumerate() {
        let window_rect = to_world_rect(sel.rect);
        if !window_rect.expand(sel_pad).intersects(visible) {
            continue;
        }
        push_selection_outline(
            shapes,
            &style,
            view,
            SelectionOutlineDesc {
                window_rect,
                z: Z_SELECTION + idx as f32 * 0.01,
            },
        );
    }

    // 4. Shift-drag lasso polygon.
    if let Some(lasso) = &described.lasso {
        if lasso.len() >= 2 {
            let pts: Vec<Vec2> = lasso.iter().copied().map(to_vec2).collect();
            push_lasso(
                shapes,
                &style,
                view,
                LassoDesc {
                    points: &pts,
                    z: Z_OVERLAY,
                },
            );
        }
    }

    // 5. Tile / split drop preview (solid blue when accepted, dashed red when refused).
    if let Some(drop) = &described.drop_preview {
        push_drop_preview(
            shapes,
            &style,
            view,
            DropPreviewDesc {
                rect: to_world_rect(drop.rect),
                z: Z_OVERLAY + 1.0,
                accepted: drop.ok,
            },
        );
    }

    // 5b. Graph edges (`wall.graph`): under the windows they join, each along
    // its routed curve, culled by the curve's bounds; then each message in flight.
    for edge in &described.graph_edges {
        let points: Vec<Vec2> = edge.points.iter().map(|p| to_vec2(*p)).collect();
        if !points_bounds(&points).is_some_and(|b| b.intersects(visible)) {
            continue;
        }
        push_graph_edge(
            shapes,
            view,
            &GraphEdgeDesc {
                points: &points,
                z: edge.z as f32,
                style: match edge.kind {
                    wall_core::graph::EdgeKind::Spawn => GraphEdgeStyle::Spawn,
                    wall_core::graph::EdgeKind::Message => GraphEdgeStyle::Message,
                    wall_core::graph::EdgeKind::Link => GraphEdgeStyle::Link,
                },
                count: edge.count,
                lit: edge.lit,
            },
        );
    }
    // The tie line being drawn, over everything on the canvas.
    if let Some(t) = &described.tie_line {
        push_tie_line(
            shapes,
            view,
            to_vec2(t.from),
            to_vec2(t.to),
            matches!(t.would, wall_core::clips::CutPreview::Remove(_)),
            Z_OVERLAY + 1.0,
        );
    }
    // Tie marks along the runs clips share, then the clips themselves.
    for tie in &described.tie_marks {
        let (a, b) = (to_vec2(tie.mark.a), to_vec2(tie.mark.b));
        if !WorldRect::new(a.min(b), a.max(b)).intersects(visible) {
            continue;
        }
        push_tie_mark(shapes, view, a, b, tie.z as f32);
    }
    for clip in &described.clips {
        let (a, b) = (to_vec2(clip.bar.a), to_vec2(clip.bar.b));
        if !WorldRect::new(a.min(b), a.max(b)).intersects(visible) {
            continue;
        }
        push_clip(
            shapes,
            view,
            &ClipDesc {
                a,
                b,
                z: clip.z as f32,
                pinned: clip.bar.pinned,
                ghosted: clip.bar.ghosted,
            },
        );
    }
    for flight in &described.message_flights {
        let trail: Vec<Vec2> = flight.trail.iter().map(|p| to_vec2(*p)).collect();
        let head = to_vec2(flight.head);
        let bounds = points_bounds(&trail).unwrap_or(WorldRect::new(head, head));
        if !bounds.union(WorldRect::new(head, head)).intersects(visible) {
            continue;
        }
        push_message_flight(
            shapes,
            view,
            &MessageFlightDesc {
                trail: &trail,
                head,
                alpha: flight.alpha as f32,
                z: flight.z as f32,
            },
        );
    }

    // 6. Fullscreen dimming veil with disjoint cutout strips around the active pane(s).
    if let Some(veil) = &described.fullscreen_backdrop {
        let holes: Vec<WorldRect> = veil.cutouts.iter().copied().map(to_world_rect).collect();
        push_fullscreen_veil(
            shapes,
            &style,
            &FullscreenVeilDesc {
                bounds: camera.visible_world_rect(viewport),
                holes: &holes,
                z: veil.z as f32,
            },
        );
    }

    // 7. Screen-placed map labels & leader lines for zoomed-out / narrow terminals.
    for (idx, ml) in described.map_labels.iter().enumerate() {
        let placement = Placement {
            label_box: ml.label_box,
            cand: Candidate::Above,
            leader: ml.leader,
        };
        push_map_label(
            shapes,
            labels,
            fonts,
            &style,
            view,
            &MapLabelDesc {
                text: &ml.text,
                focused: ml.focused,
                hovered: ml.hovered,
                z: Z_OVERLAY + 2.0 + idx as f32 * 0.02,
                geometry: MapLabelGeometry::Placed {
                    placement,
                    camera: *camera,
                    viewport,
                },
            },
        );
    }

    // 8. Top-of-wall daemon status notice and/or transient wall notice, centered
    //    between any docked side panels.
    let mut next_notice_top: Option<f32> = None;
    if let Some(sn) = described
        .status_notice
        .as_ref()
        .filter(|n| !n.text.is_empty())
    {
        if draw_status_notice {
            let kind = match sn.tone {
                StatusTone::Red => NoticeKind::Red,
                StatusTone::Amber | StatusTone::Ok | StatusTone::Muted => NoticeKind::Amber,
            };
            let mut notice = NoticeDesc::new(&sn.text, kind, *camera, viewport, Z_OVERLAY + 10.0);
            notice.left_inset_css_px = described.panels.dock.inset.left as f32;
            notice.right_inset_css_px = described.panels.dock.inset.right as f32;
            push_notice(shapes, labels, fonts, &style, view, &notice);
        }
        next_notice_top =
            Some(style.notice_top_px + style.notice_font_px + 2.0 * style.notice_pad_y_px + 6.0);
    }
    if let Some(text) = described.notice.as_deref().filter(|s| !s.is_empty()) {
        let mut notice =
            NoticeDesc::new(text, NoticeKind::Amber, *camera, viewport, Z_OVERLAY + 10.5);
        notice.left_inset_css_px = described.panels.dock.inset.left as f32;
        notice.right_inset_css_px = described.panels.dock.inset.right as f32;
        notice.top_css_px = next_notice_top;
        push_notice(shapes, labels, fonts, &style, view, &notice);
    }

    PaperStyle {
        show: described.paper.grid_show,
        background: css_color(&described.paper.background, 1.0),
        minor_color: css_color(&described.paper.minor_color, 1.0),
        major_color: css_color(&described.paper.major_color, 1.0),
        minor_spacing: described.paper.grid.grid_minor as f32,
        major_every: described.paper.grid.grid_major_every,
        line_px: described.paper.line_px as f32 * view.safe_scale(),
        min_px: described.paper.grid.grid_min_px as f32 * view.safe_scale(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_font::{FamilyId, FontAtlas};
    use wall_core::layout::Size;
    use wall_core::model::CellGeometry;
    use wall_core::wall::{TerminalAppeared, Wall, WallOptions};

    use crate::metrics::CellMetrics;

    fn load_test_fonts() -> (CellMetrics, FontAtlas, FamilyId) {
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

    /// Answer the spawn the wall just asked for with terminal `id`, as termd would.
    fn answer_spawn(wall: &mut Wall, id: &str) {
        let request = wall
            .drain_effects()
            .into_iter()
            .find_map(|e| match e {
                wall_core::model::WallEffect::SpawnTerminal { request, .. }
                | wall_core::model::WallEffect::ReattachTerminal { request, .. } => Some(request),
                _ => None,
            })
            .expect("the wall asked for a terminal");
        wall.terminal_appeared(TerminalAppeared::new(id, 80, 24).answering(request));
    }

    fn make_wall(metrics: CellMetrics) -> Wall {
        let cell_scale = 2.4 / metrics.cell_height;
        let opts = WallOptions {
            geometry: CellGeometry::with_padding(
                f64::from(metrics.cell_width * cell_scale),
                2.4,
                0.3,
                0.3,
            ),
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 2.0,
            ..WallOptions::default()
        };
        let mut wall = Wall::in_memory(opts);
        // These scenes place terminals on a free canvas: rows off.
        let reply = wall.run("wall.config strips false");
        assert!(!reply.is_err(), "{}", reply.text);
        wall
    }

    #[test]
    fn describe_maps_groups_bars_selection_map_labels_and_notice_on_retina() {
        let (metrics, mut atlas, family) = load_test_fonts();
        let mut wall = make_wall(metrics);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("build-runner"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("log-watcher"));
        let _ = wall.run("wall.group t1 t2");
        let _ = wall.run("wall.select t1");
        let _ = wall.run("wall.fit");
        let _ = wall.tick(1.0, 1000.0);

        let described = wall.frame();
        let sf = 2.0_f32;
        let vp = (3200, 2000);
        let cam = WallCamera::new(
            Vec2::new(described.camera.x as f32, described.camera.y as f32),
            described.camera.zoom as f32 * sf,
        );

        let mut shapes = Vec::new();
        let mut labels = Vec::new();
        let paper = {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(
                &described,
                &cam,
                vp,
                sf,
                &mut fonts,
                &mut shapes,
                &mut labels,
            )
        };
        assert!(paper.show);
        // 1 group (2 rects) + 2 title bars (2 rects) + 1 selection outline (1 rect) = 5 shapes.
        assert_eq!(described.groups.len(), 1);
        assert_eq!(described.title_bars.len(), 2);
        assert_eq!(described.selection_outlines.len(), 1);
        assert_eq!(shapes.len(), 5);
        assert_eq!(labels.len(), 3, "1 group header + 2 terminal title bars");

        // Zoom far out so terminals hand off from title bars to map labels, and
        // trigger a refused-attach notice to exercise dock-inset notice rendering.
        wall.pinch(800.0, 500.0, 0.08);
        let _ = wall.run("wall.attach");
        let _ = wall.run("wall.sidebar left");
        let far = wall.frame();
        assert!(
            !far.map_labels.is_empty(),
            "far zoom should emit map labels"
        );
        let far_cam = WallCamera::new(
            Vec2::new(far.camera.x as f32, far.camera.y as f32),
            far.camera.zoom as f32 * sf,
        );
        shapes.clear();
        labels.clear();
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(&far, &far_cam, vp, sf, &mut fonts, &mut shapes, &mut labels);
        }
        assert!(
            labels
                .iter()
                .any(|l| matches!(l.height, crate::labels::LabelHeight::ScreenPx(_))),
            "map labels must render in constant ScreenPx height"
        );
    }

    #[test]
    fn describe_cuts_disjoint_holes_in_fullscreen_veil_for_single_and_group() {
        let (metrics, mut atlas, family) = load_test_fonts();
        let mut wall = make_wall(metrics);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("pane-left"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("pane-right"));
        let _ = wall.run("wall.group t1 t2");
        let gid = wall
            .groups()
            .ids()
            .into_iter()
            .next()
            .expect("created group");

        // Maximize the 2-terminal column, applying ResizeTerminal effects
        // and stepping camera easing just as `app.rs` does!
        let _ = wall.run("wall.sidebar left");
        let reply = wall.run(format!("wall.maximize on {gid}"));
        assert!(
            reply.text.starts_with("OK:"),
            "maximize failed: {}",
            reply.text
        );
        for effect in wall.drain_effects() {
            if let wall_core::model::WallEffect::ResizeTerminal { id, cols, rows, .. } = effect {
                wall.terminal_resized(&id, cols, rows);
            }
        }
        for step in 1..=30 {
            let _ = wall.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }
        let fs_frame = wall.frame();
        assert!(fs_frame.fullscreen_backdrop.is_some());

        let sf = 2.0_f32;
        let vp = (3200, 2000);
        let cam = WallCamera::new(
            Vec2::new(fs_frame.camera.x as f32, fs_frame.camera.y as f32),
            fs_frame.camera.zoom as f32 * sf,
        );
        let mut shapes = Vec::new();
        let mut labels = Vec::new();
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(
                &fs_frame,
                &cam,
                vp,
                sf,
                &mut fonts,
                &mut shapes,
                &mut labels,
            );
        }

        let veil_z = fs_frame.fullscreen_backdrop.as_ref().unwrap().z as f32;
        let veil_rects: Vec<WorldRect> = shapes
            .iter()
            .filter_map(|s| match s {
                Shape::Rect(r) if (r.z - veil_z).abs() < 1e-3 => Some(r.rect),
                _ => None,
            })
            .collect();
        assert!(
            veil_rects.len() >= 2,
            "veil with interior fullscreen cutout should decompose into border strips, got {}",
            veil_rects.len()
        );
        for t in fs_frame.terminals.iter().filter(|t| t.fullscreen) {
            let center = to_world_rect(t.body_rect).center();
            for vr in &veil_rects {
                assert!(
                    !vr.contains(center),
                    "veil strip {vr:?} must not cover fullscreen pane {} centre {center:?}",
                    t.id
                );
            }
        }
    }

    #[test]
    fn describe_emits_scrollback_pill_hit_rect_in_logical_screen_px() {
        let (metrics, mut atlas, family) = load_test_fonts();
        let mut wall = make_wall(metrics);
        wall.set_viewport(1200.0, 800.0, 2.0);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }
        let frame = wall.frame();
        let sf = 2.0_f32;
        let vp = (2400, 1600);
        let cam = WallCamera::new(
            Vec2::new(frame.camera.x as f32, frame.camera.y as f32),
            frame.camera.zoom as f32 * sf,
        );
        let mut shapes = Vec::new();
        let mut labels = Vec::new();
        let mut hits = Vec::new();
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome_with_scrollback_hits(
                &frame,
                &cam,
                vp,
                sf,
                &mut fonts,
                &mut shapes,
                &mut labels,
                |id| {
                    (id == "t1").then_some(TerminalScrollback {
                        offset: 25,
                        max: 150,
                        viewing: true,
                    })
                },
                Some("t1"),
                &mut hits,
            );
        }
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].terminal_id, "t1");
        let [x0, y0, x1, y1] = hits[0].screen_rect;
        assert!(
            x0 < x1 && y0 < y1,
            "screen_rect must be ordered: {:?}",
            hits[0].screen_rect
        );
        assert!(
            x1 <= 1200.0 && y1 <= 800.0,
            "screen_rect must sit inside logical viewport"
        );
        assert!(hits[0].contains_screen(0.5 * (x0 + x1), 0.5 * (y0 + y1)));
        assert!(!hits[0].contains_screen(x0 - 5.0, y0));
        assert!(labels.iter().any(|l| l.text == "↑25 · live"));
    }

    #[test]
    fn describe_wires_group_hover_agent_three_span_map_hover_and_status_notice() {
        use wall_core::bus::{AgentRecord, AgentsSnapshot};
        use wall_core::input::Mods;
        use wall_core::pointer::{Buttons, PointerEvent};
        use wall_core::wall::NoScreens;

        let (metrics, mut atlas, family) = load_test_fonts();
        let mut wall = make_wall(metrics);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("one"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("two"));
        let _ = wall.run("wall.group t1 t2");
        wall.set_bus_snapshot(
            Some(AgentsSnapshot {
                gen: 1,
                host: Some("local".to_owned()),
                agents: vec![AgentRecord {
                    name: "helper".to_owned(),
                    host: Some("local".to_owned()),
                    live: true,
                    status: Some("waiting".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            "",
        );
        let _ = wall.run("wall.attach helper");
        answer_spawn(&mut wall, "t3");
        let _ = wall.run("wall.fit");
        let _ = wall.tick(2.0, 2000.0);

        // Hover group header.
        let f0 = wall.frame();
        let hdr = f0.groups[0].header_rect;
        let hdr_pt = f0.camera.to_screen(
            Point::new(0.5 * (hdr.min_x + hdr.max_x), 0.5 * (hdr.min_y + hdr.max_y)),
            f0.viewport.w,
            f0.viewport.h,
        );
        wall.pointer_move(
            &PointerEvent {
                pointer_id: 1,
                x: hdr_pt.x,
                y: hdr_pt.y,
                button: None,
                buttons: Buttons::NONE,
                mods: Mods::default(),
                time_ms: 2100.0,
            },
            &NoScreens,
        );
        // Trigger a Red daemon status notice alongside the group hover and agent-attached title bar.
        wall.on_termd_brain_failed(2100);
        let f1 = wall.frame();
        assert!(f1.groups[0].hovered);
        assert!(f1.status_notice.is_some());

        let sf = 2.0_f32;
        let vp = (3200, 2000);
        let cam = WallCamera::new(
            Vec2::new(f1.camera.x as f32, f1.camera.y as f32),
            f1.camera.zoom as f32 * sf,
        );
        let mut shapes = Vec::new();
        let mut labels = Vec::new();
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(&f1, &cam, vp, sf, &mut fonts, &mut shapes, &mut labels);
        }
        // Three-span agent title emits separate `helper@local`, ` · `, and `waiting` labels.
        assert!(labels.iter().any(|l| l.text == "helper@local"));
        assert!(labels.iter().any(|l| l.text == " · "));
        assert!(labels.iter().any(|l| l.text == "waiting"));
        // Red status notice emits a label with the daemon outage text and red notice fill shape.
        assert!(labels
            .iter()
            .any(|l| l.text.contains("termd's engine is down")));
        let style = ChromeStyle::default();
        assert!(shapes.iter().any(|s| matches!(
            s,
            Shape::Rect(r) if r.fill == Some(style.group_header_fill_hovered)
        )));
        assert!(shapes.iter().any(|s| matches!(
            s,
            Shape::Rect(r) if r.fill == Some(style.notice_red_fill)
        )));
    }

    /// Only the window whose agent is busy wears a status band (idle and plain ones don't),
    /// hugging the whole window from outside; zoomed far out, the band's corners follow the
    /// panel's clamped corners instead of cutting inside them.
    #[test]
    fn describe_bands_only_a_busy_window_and_follows_its_drawn_corners() {
        use wall_core::bus::{AgentRecord, AgentsSnapshot};

        let (metrics, mut atlas, family) = load_test_fonts();
        let mut wall = make_wall(metrics);
        let agent = |name: &str, status: &str| AgentRecord {
            name: name.to_owned(),
            host: Some("local".to_owned()),
            live: true,
            status: Some(status.to_owned()),
            ..Default::default()
        };
        wall.set_bus_snapshot(
            Some(AgentsSnapshot {
                gen: 1,
                host: Some("local".to_owned()),
                agents: vec![agent("busy", "processing"), agent("idler", "idle")],
                ..Default::default()
            }),
            "",
        );
        wall.terminal_appeared(TerminalAppeared::new("plain", 80, 24));
        let _ = wall.run("wall.attach busy");
        answer_spawn(&mut wall, "t-busy");
        let _ = wall.run("wall.attach idler");
        answer_spawn(&mut wall, "t-idle");
        let _ = wall.run("wall.fit");
        let _ = wall.tick(2.0, 2000.0);

        let sf = 2.0_f32;
        let processing = srgb_hex(0x7fb0ff, 1.0);
        let mut bands = |frame: &DescribedFrame| -> Vec<crate::shapes::RectShape> {
            let cam = WallCamera::new(
                Vec2::new(frame.camera.x as f32, frame.camera.y as f32),
                frame.camera.zoom as f32 * sf,
            );
            let mut shapes = Vec::new();
            let mut labels = Vec::new();
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(
                frame,
                &cam,
                (3200, 2000),
                sf,
                &mut fonts,
                &mut shapes,
                &mut labels,
            );
            shapes
                .into_iter()
                .filter_map(|s| match s {
                    Shape::Rect(r) if r.fill.is_none() && r.stroke == Some(processing) => Some(r),
                    _ => None,
                })
                .collect()
        };

        let near = wall.frame();
        let near_bands = bands(&near);
        let [band] = near_bands.as_slice() else {
            panic!("one band, around t-busy only: {near_bands:?}");
        };
        let window = |frame: &DescribedFrame, id: &str| {
            let body = to_world_rect(
                frame
                    .terminals
                    .iter()
                    .find(|t| t.id == id)
                    .expect(id)
                    .body_rect,
            );
            frame
                .title_bars
                .iter()
                .find(|b| b.terminal_id == id && b.rect.height() > 0.0)
                .map_or(body, |b| body.union(to_world_rect(b.rect)))
        };
        let busy = window(&near, "t-busy");
        let band_world =
            ChromeStyle::default().status_border_px * sf / (near.camera.zoom as f32 * sf);
        assert!(
            (band.rect.min.x - (busy.min.x - band_world)).abs() < 1e-3
                && (band.rect.max.y - (busy.max.y + band_world)).abs() < 1e-3,
            "the band hugs t-busy's window (title strip included) from outside: {:?} vs {busy:?}",
            band.rect
        );
        for other in ["plain", "t-idle"] {
            let w = window(&near, other);
            assert!(!band.rect.contains(w.center()), "{other} wears no band");
        }

        // Far out, the panel's corners clamp to a quarter of its size and three insets: the
        // band's inner arc follows them rather than the configured radius.
        wall.pinch(800.0, 500.0, 0.05);
        let _ = wall.tick(2.0, 4000.0);
        let far = wall.frame();
        let far_bands = bands(&far);
        let [far_band] = far_bands.as_slice() else {
            panic!("one band far out: {far_bands:?}");
        };
        let configured = sf * (near.corner_radius as f32 + ChromeStyle::default().status_border_px);
        assert!(
            far_band.corner_radius_px < configured - 0.5,
            "far out the band's corners clamp with the panel's ({} vs configured {configured})",
            far_band.corner_radius_px
        );
    }

    #[test]
    fn describe_culls_offscreen_groups_bars_scrollback_and_selection_outlines() {
        let (metrics, mut atlas, family) = load_test_fonts();
        let mut wall = make_wall(metrics);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("near-term"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("far-term"));
        let _ = wall.run("terminal.move t2 5000 0");
        let _ = wall.run("wall.group t2");
        let _ = wall.run("wall.select t1 t2");
        let _ = wall.run("wall.reveal t1");
        let _ = wall.tick(2.0, 2000.0);

        let described = wall.frame();
        assert_eq!(described.groups.len(), 1);
        assert_eq!(described.title_bars.len(), 2);
        assert_eq!(described.selection_outlines.len(), 2);

        let sf = 2.0_f32;
        let vp = (3200, 2000);
        let cam = WallCamera::new(
            Vec2::new(described.camera.x as f32, described.camera.y as f32),
            described.camera.zoom as f32 * sf,
        );
        let mut shapes = Vec::new();
        let mut labels = Vec::new();
        let mut hits = Vec::new();
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome_with_scrollback_hits(
                &described,
                &cam,
                vp,
                sf,
                &mut fonts,
                &mut shapes,
                &mut labels,
                |_| {
                    Some(TerminalScrollback {
                        offset: 12,
                        max: 100,
                        viewing: true,
                    })
                },
                None,
                &mut hits,
            );
        }

        // Only t1's title bar, scrollback pill, and selection outline survive;
        // t2's group, title bar, scrollback pill, and selection outline are culled.
        assert_eq!(
            hits.len(),
            1,
            "only visible terminal's scrollback pill emits"
        );
        assert_eq!(hits[0].terminal_id, "t1");
        assert!(labels.iter().any(|l| l.text == "near-term"));
        assert!(!labels.iter().any(|l| l.text == "far-term"));
        // 1 title bar + 1 selection outline + t1's scrollback track/thumb/pill shapes (no t2 group/bar/sel).
        let sel_shapes = shapes
            .iter()
            .filter(|s| matches!(s, Shape::Rect(r) if (r.z - Z_SELECTION).abs() < 1.0))
            .count();
        assert_eq!(
            sel_shapes, 1,
            "offscreen terminal's selection outline must be culled"
        );
    }

    #[test]
    fn describe_conn_state_live_is_neutral_and_non_live_emits_cards_badges_and_click_hits() {
        use wall_core::conn::{LostReason, PanelConnState, PanelExitInfo, ReconnectReason};

        let (metrics, mut atlas, family) = load_test_fonts();
        let mut wall = make_wall(metrics);
        wall.set_viewport(1400.0, 900.0, 2.0);
        wall.terminal_appeared(TerminalAppeared::new("t-live", 80, 24).with_title("shell"));
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }
        let live_frame = wall.frame();
        let sf = 2.0_f32;
        let vp = (2800, 1800);
        let cam = WallCamera::new(
            Vec2::new(live_frame.camera.x as f32, live_frame.camera.y as f32),
            live_frame.camera.zoom as f32 * sf,
        );

        // 1. Live panel: `describe_frame_chrome_full` produces exact same shapes/labels as
        //    `describe_frame_chrome` and ZERO connection action hits (golden-neutral).
        let (mut shapes_base, mut labels_base) = (Vec::new(), Vec::new());
        let (mut shapes_full, mut labels_full, mut pills, mut conn_hits) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(
                &live_frame,
                &cam,
                vp,
                sf,
                &mut fonts,
                &mut shapes_base,
                &mut labels_base,
            );
            describe_frame_chrome_full(
                &live_frame,
                &cam,
                vp,
                sf,
                &mut fonts,
                &mut shapes_full,
                &mut labels_full,
                |_| None,
                None,
                &mut pills,
                None,
                &mut conn_hits,
                None,
                true,
            );
        }
        assert_eq!(shapes_full, shapes_base);
        assert_eq!(labels_full, labels_base);
        assert!(conn_hits.is_empty());

        // 2. Non-live states (`Reconnecting`, `Lost(BrainFailed)`, dismissible `[exited]` card):
        //    each emits cleared panel overlay + card + title-bar pill + clickable hit rects,
        //    and the `[exited]` card uses the supplied clock formatter.
        let mut wall2 = make_wall(metrics);
        wall2.set_viewport(1400.0, 900.0, 2.0);
        wall2.terminal_appeared(
            TerminalAppeared::new("peer-a/rs-wall/t1", 80, 24)
                .with_title("t1")
                .with_conn_state(PanelConnState::Reconnecting {
                    reason: ReconnectReason::HostOffline,
                    host: Some("peer-a".into()),
                }),
        );
        wall2.terminal_appeared(
            TerminalAppeared::new("t-brain", 80, 24)
                .with_title("brain")
                .with_conn_state(PanelConnState::Lost {
                    reason: LostReason::BrainFailed,
                    host: None,
                    detail: "engine crashed".into(),
                }),
        );
        wall2.terminal_appeared(
            TerminalAppeared::new("peer-a/agents/agent-done", 80, 24)
                .with_title("done")
                .with_conn_state(PanelConnState::Ended {
                    exit: Some(PanelExitInfo {
                        code: Some(0),
                        signal: None,
                    }),
                    ended_at_ms: Some(1_796_662_800_000),
                    ended_at_approx: false,
                    dismissible: true,
                }),
        );
        let _ = wall2.run("wall.fit");
        for step in 1..=30 {
            let _ = wall2.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }
        let non_live_frame = wall2.frame();
        let cam2 = WallCamera::new(
            Vec2::new(
                non_live_frame.camera.x as f32,
                non_live_frame.camera.y as f32,
            ),
            non_live_frame.camera.zoom as f32 * sf,
        );
        let (mut shapes2, mut labels2, mut pills2, mut hits2) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let fixed_clock = |_ms: u64| "14:25".to_string();
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome_full(
                &non_live_frame,
                &cam2,
                vp,
                sf,
                &mut fonts,
                &mut shapes2,
                &mut labels2,
                |_| {
                    // Scrollback indicators must be suppressed on non-live panels.
                    Some(TerminalScrollback {
                        offset: 10,
                        max: 50,
                        viewing: true,
                    })
                },
                None,
                &mut pills2,
                Some(("peer-a/agents/agent-done", ConnActionKind::Dismiss)),
                &mut hits2,
                Some(&fixed_clock),
                true,
            );
        }
        assert!(
            pills2.is_empty(),
            "non-live panels must suppress scrollback jump pills"
        );
        // Each of the 3 non-live panels has at least one clickable action target (title pill
        // and/or card button) with valid ordered screen coordinates.
        assert!(hits2
            .iter()
            .any(|h| h.terminal_id == "peer-a/rs-wall/t1" && h.kind == ConnActionKind::Retry));
        assert!(hits2
            .iter()
            .any(|h| h.terminal_id == "t-brain" && h.kind == ConnActionKind::Retry));
        assert!(hits2
            .iter()
            .any(|h| h.terminal_id == "peer-a/agents/agent-done"
                && h.kind == ConnActionKind::Dismiss));
        for h in &hits2 {
            let [x0, y0, x1, y1] = h.screen_rect;
            assert!(x0 < x1 && y0 < y1, "bad hit rect: {h:?}");
            assert!(h.contains_screen(0.5 * (x0 + x1), 0.5 * (y0 + y1)));
        }
        assert!(
            labels2.iter().any(|l| l.text == "offline"),
            "expected offline title-bar pill"
        );
        assert!(
            labels2.iter().any(|l| l.text == "brain failed"),
            "expected brain failed title-bar pill"
        );
        assert!(
            labels2.iter().any(|l| l.text == "exited"),
            "expected exited title-bar pill"
        );
        assert!(
            labels2.iter().any(|l| l.text.contains("14:25")),
            "expected formatted local clock in [exited] card detail: {:?}",
            labels2.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
        assert!(labels2.iter().any(|l| l.text == "Retry"));
        assert!(labels2.iter().any(|l| l.text == "Dismiss"));
    }

    #[test]
    fn owner_badge_and_resize_confirm_card_emit_expected_chrome_and_hit_targets() {
        use wall_core::conn::{OwnerInfo, Role};
        use wall_core::wall::TerminalAppeared;

        let (metrics, mut atlas, family) = load_test_fonts();

        let sf = 2.0_f32;
        let vp = (2800, 1800);
        let mut wall = make_wall(metrics);
        wall.set_viewport(1400.0, 900.0, 2.0);
        wall.terminal_appeared(
            TerminalAppeared::new("peer-a/rs-wall/t1", 127, 40)
                .with_title("shell")
                .with_role(Role::Attach)
                .with_owner(Some(OwnerInfo {
                    conn: 5,
                    client: "handset".into(),
                    transient: true,
                })),
        );
        wall.terminal_resized("peer-a/rs-wall/t1", 48, 28);
        wall.terminal_appeared(
            TerminalAppeared::new("peer-a/rs-wall/watch1", 80, 24)
                .with_title("watch")
                .with_role(Role::Watch),
        );
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }

        // 1. Live non-owner panels draw compact owner badges; Attach exposes Take hit target,
        //    Watch draws the badge without a Take hit target.
        let frame1 = wall.frame();
        let cam1 = WallCamera::new(
            Vec2::new(frame1.camera.x as f32, frame1.camera.y as f32),
            frame1.camera.zoom as f32 * sf,
        );
        let (mut shapes1, mut labels1, mut pills1, mut hits1) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome_full(
                &frame1,
                &cam1,
                vp,
                sf,
                &mut fonts,
                &mut shapes1,
                &mut labels1,
                |_| None,
                None,
                &mut pills1,
                Some(("peer-a/rs-wall/t1", ConnActionKind::Take)),
                &mut hits1,
                None,
                true,
            );
        }
        assert!(
            labels1.iter().any(|l| l.text == "48×28 · handset"),
            "expected handset owner badge in title bar labels: {:?}",
            labels1.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
        assert!(
            labels1.iter().any(|l| l.text == "80×24 · read-only"),
            "expected read-only watch badge in title bar labels: {:?}",
            labels1.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
        assert!(hits1
            .iter()
            .any(|h| h.terminal_id == "peer-a/rs-wall/t1" && h.kind == ConnActionKind::Take));
        assert!(
            !hits1
                .iter()
                .any(|h| h.terminal_id == "peer-a/rs-wall/watch1"),
            "Watch badge must not register a clickable Take hit target"
        );

        // 2. Attempting to resize actively owned Attach panel opens the 2-step confirm card with
        //    clickable ConfirmTakeResize ("Take & resize") and CancelTakeResize ("Cancel") rects.
        let _ = wall.run("terminal.resize peer-a/rs-wall/t1 140 42");
        let frame2 = wall.frame();
        assert!(frame2.resize_confirm.is_some());
        let (mut shapes2, mut labels2, mut pills2, mut hits2) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome_full(
                &frame2,
                &cam1,
                vp,
                sf,
                &mut fonts,
                &mut shapes2,
                &mut labels2,
                |_| None,
                None,
                &mut pills2,
                Some(("peer-a/rs-wall/t1", ConnActionKind::ConfirmTakeResize)),
                &mut hits2,
                None,
                true,
            );
        }
        assert!(
            labels2
                .iter()
                .any(|l| l.text == "Owned by handset · Take & resize?"),
            "expected 2-step confirm prompt label: {:?}",
            labels2.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
        assert!(labels2.iter().any(|l| l.text == "Take & resize"));
        assert!(labels2.iter().any(|l| l.text == "Cancel"));
        let confirm_hit = hits2
            .iter()
            .find(|h| {
                h.terminal_id == "peer-a/rs-wall/t1" && h.kind == ConnActionKind::ConfirmTakeResize
            })
            .expect("ConfirmTakeResize hit");
        let cancel_hit = hits2
            .iter()
            .find(|h| {
                h.terminal_id == "peer-a/rs-wall/t1" && h.kind == ConnActionKind::CancelTakeResize
            })
            .expect("CancelTakeResize hit");
        let backdrop_hit = hits2
            .iter()
            .find(|h| {
                h.terminal_id == "peer-a/rs-wall/t1"
                    && h.kind == ConnActionKind::ConfirmTakeResizeBackdrop
            })
            .expect("ConfirmTakeResizeBackdrop hit");
        assert!(
            backdrop_hit.screen_rect[0] <= confirm_hit.screen_rect[0]
                && backdrop_hit.screen_rect[2] >= cancel_hit.screen_rect[2]
                && backdrop_hit.screen_rect[1] <= confirm_hit.screen_rect[1]
                && backdrop_hit.screen_rect[3] >= cancel_hit.screen_rect[3],
            "card backdrop must enclose both buttons: backdrop={:?} confirm={:?} cancel={:?}",
            backdrop_hit.screen_rect,
            confirm_hit.screen_rect,
            cancel_hit.screen_rect
        );
        assert!(
            confirm_hit.screen_rect[2] <= cancel_hit.screen_rect[0],
            "Take & resize and Cancel buttons must not overlap: confirm={:?} cancel={:?}",
            confirm_hit.screen_rect,
            cancel_hit.screen_rect
        );

        // 3. Downgrading the owned Attach panel to Watch clears the confirm card, swaps its badge
        //    to "48×28 · handset · read-only" in Muted tone (not Amber), and drops the Take hit.
        //    Restoring Watch -> Attach returns to "48×28 · handset" with Amber tone and Take hit.
        let amber_label = labels1
            .iter()
            .find(|l| l.text == "48×28 · handset")
            .expect("amber attach label")
            .color;
        let muted_label = labels1
            .iter()
            .find(|l| l.text == "80×24 · read-only")
            .expect("muted watch label")
            .color;
        assert_ne!(
            amber_label, muted_label,
            "Amber and Muted pill label colors must differ"
        );

        assert!(wall.terminal_role("peer-a/rs-wall/t1", Role::Watch));
        let frame3 = wall.frame();
        assert!(
            frame3.resize_confirm.is_none(),
            "downgrading Attach -> Watch must dismiss pending confirm card"
        );
        let (mut shapes3, mut labels3, mut pills3, mut hits3) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome_full(
                &frame3,
                &cam1,
                vp,
                sf,
                &mut fonts,
                &mut shapes3,
                &mut labels3,
                |_| None,
                None,
                &mut pills3,
                None,
                &mut hits3,
                None,
                true,
            );
        }
        let downgraded = labels3
            .iter()
            .find(|l| l.text == "48×28 · handset · read-only")
            .expect("owned Watch badge must show read-only label");
        assert_eq!(
            downgraded.color, muted_label,
            "owned Watch badge must render with Muted tone, not Amber"
        );
        assert!(
            !hits3.iter().any(|h| h.terminal_id == "peer-a/rs-wall/t1"),
            "downgraded Watch panel must not register a Take hit target"
        );

        assert!(wall.terminal_role("peer-a/rs-wall/t1", Role::Attach));
        let frame4 = wall.frame();
        let (mut shapes4, mut labels4, mut pills4, mut hits4) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome_full(
                &frame4,
                &cam1,
                vp,
                sf,
                &mut fonts,
                &mut shapes4,
                &mut labels4,
                |_| None,
                None,
                &mut pills4,
                None,
                &mut hits4,
                None,
                true,
            );
        }
        let restored = labels4
            .iter()
            .find(|l| l.text == "48×28 · handset")
            .expect("restored Attach badge");
        assert_eq!(restored.color, amber_label);
        assert!(hits4
            .iter()
            .any(|h| h.terminal_id == "peer-a/rs-wall/t1" && h.kind == ConnActionKind::Take));
    }
}
