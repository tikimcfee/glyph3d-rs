//! Chrome panels drawn with `egui` over the terminal wall (`out/wall-port/briefs/P-panels.md`).
//!
//! Each panel is a pure `show(ctx, state, input, out)` function backed by its
//! model in `wall_core`. Panels read plain data from `input`, hold only their
//! own view state in `state`, and emit CLI verb lines into `out` (such as
//! `"wall.reveal t3"` or `"wall.sidebar float 24 40"`) without touching
//! terminals, the store, or the daemon.

// The settings panel and the status window arrived with a shared kit of
// their own (docked.rs); they are re-exported here under their plain names.
pub mod docked;
// The right-click menu and the help panel, with their own kit (menus.rs).
pub mod menus;
// The Agent View companion card, anchored to its terminal in the world.
pub mod agent_view;
// The buttons on a terminal's title bar, and the bar across the top of the window.
pub mod bar_buttons;
// A framed card (title, key/value rows, bars, actions) and a wrapping grid of them.
pub mod card;
pub mod palette;
pub(crate) mod text;
// The grips on a panel's edges: drag to resize, double-click for the default.
pub mod resize;
pub mod selection_bar;
pub mod sidebar;
pub(crate) mod theme;
pub mod topbar;
pub use docked::{fleet, settings, status};
pub use menus::{context_menu, help};

use std::path::Path;

/// Where each kind of `egui` layer stacks (2026-11-28), lowest first: what
/// is anchored in the world under every panel, the panels over it, and what a
/// panel pops up over them. Until then the sidebar was `Middle` beside the
/// world's Agent View cards (and a focused card `Foreground`), so a card could
/// draw over the sidebar's rows and take their clicks (Ivan: the agent history
/// floated above the terminal list).
pub mod layer {
    /// Drawn with the world and moving with it: Agent View cards, a
    /// terminal's title-bar buttons, the selection's action bar.
    pub const WORLD: egui::Order = egui::Order::Middle;
    /// The window's chrome: the sidebar, the top bar, the docked and floating
    /// panels, the palette.
    pub const CHROME: egui::Order = egui::Order::Foreground;
    /// What chrome pops up over itself: the right-click menu, notices.
    pub const POPUP: egui::Order = egui::Order::Tooltip;
}

use wall_core::dock::DockSide;

/// Format a `wall.*` command argv slice into a single verb line parseable by
/// [`wall_core::router::CommandRouter::parse_line`].
///
/// Thin wrapper over [`wall_core::router::format_verb_line`]: plain tokens pass
/// through verbatim; empty tokens and tokens containing any whitespace (including
/// CR and Unicode whitespace), quotes, or backslashes are quoted and escaped.
pub fn format_verb_line(argv: &[String]) -> String {
    wall_core::router::format_verb_line(argv)
}

/// Replace macOS modifier glyphs absent from egui's bundled `Hack` font (`⇧`,
/// `⌥`, `⌃`, which otherwise draw dotted missing-glyph boxes; `⌘` IS present in
/// `Hack`) with readable ASCII equivalents.
pub(crate) fn sanitize_egui_text(text: &str) -> String {
    if !text.contains(['⇧', '⌥', '⌃']) {
        return text.to_string();
    }
    text.replace('⇧', "Shift+")
        .replace('⌥', "Opt+")
        .replace('⌃', "Ctrl+")
}

/// `text` as the fonts can draw it: whole when the wall's fonts loaded (they have the
/// keycaps), else with `⇧⌥⌃` spelled out ([`sanitize_egui_text`]).
pub(crate) fn keycaps_for_fonts(text: &str) -> std::borrow::Cow<'_, str> {
    keycaps_for(text, crate::ui::wall_fonts_missing())
}

fn keycaps_for(text: &str, fonts_missing: bool) -> std::borrow::Cow<'_, str> {
    if fonts_missing {
        std::borrow::Cow::Owned(sanitize_egui_text(text))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Lay out `text` on a single line, truncating with `…` if it exceeds `max_width`.
pub(crate) fn layout_elided(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let clean = sanitize_egui_text(text);
    let full = painter.layout_no_wrap(clean.clone(), font.clone(), color);
    if full.size().x <= max_width || max_width <= 8.0 {
        return full;
    }
    // O(1) monospace ASCII fast path: estimate exact prefix length from measured advance
    // instead of running 5-7 binary-search `layout_no_wrap` shaping passes per label.
    if font.family == egui::FontFamily::Monospace && clean.is_ascii() && !clean.is_empty() {
        let char_w = (full.size().x / clean.len() as f32).max(1.0);
        let mut keep = ((max_width / char_w).floor() as usize)
            .saturating_sub(1)
            .min(clean.len().saturating_sub(1));
        loop {
            let candidate = if keep == 0 {
                "…".to_string()
            } else {
                format!("{}…", &clean[..keep])
            };
            let g = painter.layout_no_wrap(candidate, font.clone(), color);
            if g.size().x <= max_width || keep == 0 {
                return g;
            }
            keep -= 1;
        }
    }
    let chars: Vec<char> = clean.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let g = painter.layout_no_wrap(candidate, font.clone(), color);
        if g.size().x <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let truncated = if lo == 0 {
        "…".to_string()
    } else {
        chars[..lo].iter().collect::<String>() + "…"
    };
    painter.layout_no_wrap(truncated, font, color)
}

/// Parse a `#rrggbb` hex colour string into RGB bytes.
///
/// Trims surrounding whitespace and requires a leading `'#'` followed by
/// exactly 6 ASCII hex digits (case-insensitive); returns `None` otherwise
/// (no 3-digit shorthand, no alpha, no leading `'+'`, never panics on
/// multi-byte UTF-8).
pub(crate) fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let raw = s.trim().strip_prefix('#')?;
    if raw.len() != 6 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(raw, 16).ok()?;
    Some([
        ((val >> 16) & 0xFF) as u8,
        ((val >> 8) & 0xFF) as u8,
        (val & 0xFF) as u8,
    ])
}

/// Parse a `#rrggbb` hex colour string into an opaque [`egui::Color32`].
pub(crate) fn parse_hex_color(s: &str) -> Option<egui::Color32> {
    parse_hex_rgb(s).map(|[r, g, b]| egui::Color32::from_rgb(r, g, b))
}

/// Construct an opaque [`egui::Color32`] from a `0xRRGGBB` integer literal
/// (top 8 bits ignored).
pub(crate) const fn rgb_hex(hex: u32) -> egui::Color32 {
    egui::Color32::from_rgb(
        ((hex >> 16) & 0xFF) as u8,
        ((hex >> 8) & 0xFF) as u8,
        (hex & 0xFF) as u8,
    )
}

/// Finite viewport rectangle in logical points, falling back to `1280x800` when
/// headless [`egui::RawInput`] leaves `screen_rect` unbounded.
pub(crate) fn safe_viewport_rect(ctx: &egui::Context) -> egui::Rect {
    let raw = ctx.input(|i| i.viewport_rect());
    let min_x = if raw.min.x.is_finite() {
        raw.min.x
    } else {
        0.0
    };
    let min_y = if raw.min.y.is_finite() {
        raw.min.y
    } else {
        0.0
    };
    let w = if raw.width().is_finite() && raw.width() > 0.0 && raw.width() < 32_768.0 {
        raw.width()
    } else {
        1280.0
    };
    let h = if raw.height().is_finite() && raw.height() > 0.0 && raw.height() < 32_768.0 {
        raw.height()
    } else {
        800.0
    };
    egui::Rect::from_min_size(egui::pos2(min_x, min_y), egui::vec2(w, h))
}

/// Vector chrome icons shared by side panels (`Panel.jsx` / `Sidebar.jsx`),
/// drawn directly with [`egui::Painter`] so they never depend on system font
/// glyph coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChromeIcon {
    DockLeft,
    DockFloat,
    DockRight,
    Close,
    ChevronRight,
    ChevronDown,
    AgentView,
    LeaveGroup,
    ShowCircle,
    HideDash,
    Minus,
    Plus,
    Ungroup,
}

pub(crate) fn paint_chrome_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: ChromeIcon,
    color: egui::Color32,
) {
    let c = rect.center();
    let stroke = egui::Stroke::new(1.35, color);
    match icon {
        ChromeIcon::DockLeft => {
            let x_bar = c.x - 4.5;
            painter.line_segment(
                [egui::pos2(x_bar, c.y - 4.5), egui::pos2(x_bar, c.y + 4.5)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x + 4.5, c.y), egui::pos2(x_bar + 1.5, c.y)],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(x_bar + 4.0, c.y - 2.6),
                    egui::pos2(x_bar + 1.4, c.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(x_bar + 4.0, c.y + 2.6),
                    egui::pos2(x_bar + 1.4, c.y),
                ],
                stroke,
            );
        }
        ChromeIcon::DockFloat => {
            let r = egui::Rect::from_center_size(c, egui::vec2(9.5, 8.0));
            painter.rect_stroke(
                r,
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.line_segment(
                [
                    egui::pos2(r.left(), r.top() + 2.5),
                    egui::pos2(r.right(), r.top() + 2.5),
                ],
                stroke,
            );
        }
        ChromeIcon::DockRight => {
            let x_bar = c.x + 4.5;
            painter.line_segment(
                [egui::pos2(x_bar, c.y - 4.5), egui::pos2(x_bar, c.y + 4.5)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x - 4.5, c.y), egui::pos2(x_bar - 1.5, c.y)],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(x_bar - 4.0, c.y - 2.6),
                    egui::pos2(x_bar - 1.4, c.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(x_bar - 4.0, c.y + 2.6),
                    egui::pos2(x_bar - 1.4, c.y),
                ],
                stroke,
            );
        }
        ChromeIcon::Close => {
            let d = 3.6;
            painter.line_segment(
                [egui::pos2(c.x - d, c.y - d), egui::pos2(c.x + d, c.y + d)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x + d, c.y - d), egui::pos2(c.x - d, c.y + d)],
                stroke,
            );
        }
        ChromeIcon::ChevronRight => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(c.x - 2.2, c.y - 3.6),
                    egui::pos2(c.x + 2.8, c.y),
                    egui::pos2(c.x - 2.2, c.y + 3.6),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        ChromeIcon::ChevronDown => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(c.x - 3.6, c.y - 2.0),
                    egui::pos2(c.x + 3.6, c.y - 2.0),
                    egui::pos2(c.x, c.y + 2.8),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        ChromeIcon::AgentView => {
            for dy in [-3.2_f32, 0.0, 3.2] {
                painter.line_segment(
                    [
                        egui::pos2(c.x - 4.0, c.y + dy),
                        egui::pos2(c.x + 4.0, c.y + dy),
                    ],
                    stroke,
                );
            }
        }
        ChromeIcon::LeaveGroup => {
            // Arrow pointing up-left out of a corner (`⇱`).
            let tl = egui::pos2(c.x - 3.6, c.y - 3.6);
            let br = egui::pos2(c.x + 3.4, c.y + 3.4);
            painter.line_segment([br, tl], stroke);
            painter.line_segment([tl, egui::pos2(tl.x + 4.2, tl.y)], stroke);
            painter.line_segment([tl, egui::pos2(tl.x, tl.y + 4.2)], stroke);
        }
        ChromeIcon::ShowCircle => {
            painter.circle_stroke(c, 3.8, stroke);
        }
        ChromeIcon::HideDash => {
            painter.line_segment(
                [egui::pos2(c.x - 3.8, c.y), egui::pos2(c.x + 3.8, c.y)],
                stroke,
            );
        }
        ChromeIcon::Minus => {
            painter.line_segment(
                [egui::pos2(c.x - 3.5, c.y), egui::pos2(c.x + 3.5, c.y)],
                stroke,
            );
        }
        ChromeIcon::Plus => {
            painter.line_segment(
                [egui::pos2(c.x - 3.5, c.y), egui::pos2(c.x + 3.5, c.y)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x, c.y - 3.5), egui::pos2(c.x, c.y + 3.5)],
                stroke,
            );
        }
        ChromeIcon::Ungroup => {
            painter.circle_stroke(c, 4.0, stroke);
            painter.line_segment(
                [
                    egui::pos2(c.x - 2.8, c.y + 2.8),
                    egui::pos2(c.x + 2.8, c.y - 2.8),
                ],
                stroke,
            );
        }
    }
}

/// Non-focusable `18x18` chrome icon button (`Btn` in `wall/Panel.jsx`).
pub(crate) fn chrome_icon_btn(
    ui: &mut egui::Ui,
    icon: ChromeIcon,
    tooltip: &str,
    active: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if active || hovered {
            let bg = if active {
                egui::Color32::from_rgb(0x1d, 0x23, 0x30)
            } else {
                egui::Color32::from_rgb(0x23, 0x2a, 0x3a)
            };
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(4), bg);
        }
        let fg = if active || hovered {
            egui::Color32::from_rgb(0xe6, 0xe9, 0xef)
        } else {
            egui::Color32::from_rgb(0x8b, 0x95, 0xa7)
        };
        paint_chrome_icon(ui.painter(), rect, icon, fg);
    }
    if hovered_for_pointer(&resp) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.on_hover_text(sanitize_egui_text(tooltip))
}

fn hovered_for_pointer(resp: &egui::Response) -> bool {
    resp.hovered()
}

/// Header dock-side and close strip (`DockButtons` in `wall/Panel.jsx`).
pub(crate) fn dock_buttons(
    ui: &mut egui::Ui,
    verb: &str,
    side: &mut DockSide,
    open: &mut bool,
    close_tooltip: &str,
    out: &mut Vec<String>,
) {
    if chrome_icon_btn(
        ui,
        ChromeIcon::DockLeft,
        "stick to the left edge",
        *side == DockSide::Left,
    )
    .clicked()
    {
        *side = DockSide::Left;
        out.push(format!("{verb} left"));
    }
    if chrome_icon_btn(ui, ChromeIcon::DockFloat, "float", *side == DockSide::Float).clicked() {
        *side = DockSide::Float;
        out.push(format!("{verb} float"));
    }
    if chrome_icon_btn(
        ui,
        ChromeIcon::DockRight,
        "stick to the right edge",
        *side == DockSide::Right,
    )
    .clicked()
    {
        *side = DockSide::Right;
        out.push(format!("{verb} right"));
    }
    if chrome_icon_btn(ui, ChromeIcon::Close, close_tooltip, false).clicked() {
        *open = false;
        out.push(format!("{verb} close"));
    }
}

/// Hold-to-close progress arc colour (`#e5534b`).
pub(crate) const HOLD_RING_COLOR: egui::Color32 = egui::Color32::from_rgb(0xe5, 0x53, 0x4b);

/// Hold-to-close faint background track ring (`#e5534b` at alpha 48/255).
pub(crate) fn hold_ring_track_color() -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(0xe5, 0x53, 0x4b, 48)
}

/// Paint a hold-to-close progress ring: a faint `#e5534b` (alpha 48) full track
/// circle (`1.4 px`) and, when `progress > 0`, a clockwise `#e5534b` (`1.6 px`)
/// arc from 12 o'clock subdivided into up to 32 segments.
pub(crate) fn paint_hold_ring(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    progress: f32,
) {
    painter.circle_stroke(
        center,
        radius,
        egui::Stroke::new(1.4, hold_ring_track_color()),
    );

    let clamped = progress.clamp(0.0, 1.0);
    if clamped <= 0.0 {
        return;
    }
    let steps = ((clamped * 32.0).ceil() as usize).max(2);
    let mut points = Vec::with_capacity(steps + 1);
    for step in 0..=steps {
        let t = (step as f32 / steps as f32) * clamped;
        let angle = -std::f32::consts::FRAC_PI_2 + t * std::f32::consts::TAU;
        let (sin_a, cos_a) = angle.sin_cos();
        points.push(egui::pos2(
            center.x + radius * cos_a,
            center.y + radius * sin_a,
        ));
    }
    painter.add(egui::Shape::line(
        points,
        egui::Stroke::new(1.6, HOLD_RING_COLOR),
    ));
}

/// Drag state for a floating panel's header bar (`useHeadDrag` in `wall/Panel.jsx`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HeadDragState {
    /// Current top-left of the floating panel while a drag is in progress, or `None` when idle.
    pub drag_at: Option<egui::Pos2>,
    drag_offset: egui::Vec2,
}

/// Geometry and verb target for [`handle_head_drag`].
pub(crate) struct HeadDragSpec<'a> {
    pub is_float: bool,
    pub origin: egui::Pos2,
    pub panel_w: f32,
    pub viewport: egui::Rect,
    pub verb: &'a str,
}

/// Minimum visible vertical band (in points) kept inside the viewport bottom
/// when clamping a floating panel's top-left origin so its header stays reachable.
const FLOAT_BOTTOM_KEEP_PX: f32 = 48.0;

/// Clamp a floating panel's top-left `pos` inside `viewport` on every side:
/// `x` in `[left, right - panel_w]` and `y` in `[top, bottom - 48]`.
pub(crate) fn clamp_float_pos(pos: egui::Pos2, panel_w: f32, viewport: egui::Rect) -> egui::Pos2 {
    egui::pos2(
        pos.x.clamp(
            viewport.left(),
            (viewport.right() - panel_w).max(viewport.left()),
        ),
        pos.y.clamp(
            viewport.top(),
            (viewport.bottom() - FLOAT_BOTTOM_KEEP_PX).max(viewport.top()),
        ),
    )
}

/// JavaScript `Math.round` (`+0.5` towards `+∞`) for `float <x> <y>` verbs.
fn js_round(x: f32) -> i64 {
    (f64::from(x) + 0.5).floor() as i64
}

/// Update `drag` from a floating header drag response and push `<verb> float <x> <y>`
/// on primary-button release. Uses `CursorIcon::Grab`, responds to the primary button
/// only, and clamps the origin inside `spec.viewport` on every side. Returns the final
/// clamped position on release.
pub(crate) fn handle_head_drag(
    ui: &egui::Ui,
    head_resp: &egui::Response,
    spec: &HeadDragSpec<'_>,
    drag: &mut HeadDragState,
    out: &mut Vec<String>,
) -> Option<egui::Pos2> {
    if !spec.is_float {
        drag.drag_at = None;
        return None;
    }
    if head_resp.hovered() || head_resp.dragged_by(egui::PointerButton::Primary) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    if head_resp.drag_started_by(egui::PointerButton::Primary) {
        if let Some(ptr) = ui.ctx().input(|i| i.pointer.interact_pos()) {
            drag.drag_offset = ptr - spec.origin;
            drag.drag_at = Some(clamp_float_pos(spec.origin, spec.panel_w, spec.viewport));
        }
    }
    if head_resp.dragged_by(egui::PointerButton::Primary) {
        if let Some(ptr) = ui.ctx().input(|i| i.pointer.interact_pos()) {
            drag.drag_at = Some(clamp_float_pos(
                ptr - drag.drag_offset,
                spec.panel_w,
                spec.viewport,
            ));
        }
    }
    if head_resp.drag_stopped_by(egui::PointerButton::Primary) {
        if let Some(mut last) = drag.drag_at.take() {
            if let Some(ptr) = ui.ctx().input(|i| i.pointer.interact_pos()) {
                last = clamp_float_pos(ptr - drag.drag_offset, spec.panel_w, spec.viewport);
            }
            out.push(format!(
                "{} float {} {}",
                spec.verb,
                js_round(last.x),
                js_round(last.y)
            ));
            return Some(last);
        }
    }
    None
}

/// Offscreen helper: run `draw` in a fresh [`egui::Context`] over a solid
/// `clear` background and write the rendered RGBA8 image to `path` using
/// `egui_wgpu::Renderer`.
pub fn render_egui_offscreen_to_png(
    ctx: &glyph_gpu::gpu::GpuContext,
    width: u32,
    height: u32,
    pixels_per_point: f32,
    clear: wgpu::Color,
    mut draw: impl FnMut(&egui::Context),
    path: &Path,
) {
    let device = &ctx.device;
    let queue = &ctx.queue;
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut egui_renderer =
        egui_wgpu::Renderer::new(device, format, egui_wgpu::RendererOptions::default());
    let egui_ctx = egui::Context::default();

    let logical_w = (width as f32) / pixels_per_point;
    let logical_h = (height as f32) / pixels_per_point;
    let screen_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(logical_w, logical_h));

    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wall panel offscreen target"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    // Two passes let egui settle any first-frame font/area sizing.
    for pass_idx in 0..2 {
        let mut raw = egui::RawInput {
            screen_rect: Some(screen_rect),
            time: Some(f64::from(pass_idx) * (1.0 / 60.0)),
            ..egui::RawInput::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(pixels_per_point);

        let egui::FullOutput {
            mut textures_delta,
            shapes,
            pixels_per_point,
            ..
        } = egui_ctx.run_ui(raw, |root_ui| {
            draw(root_ui.ctx());
        });
        let clipped = egui_ctx.tessellate(shapes, pixels_per_point);
        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [width, height],
            pixels_per_point,
        };
        for (id, deltas) in textures_delta.set.drain() {
            for delta in deltas {
                egui_renderer.update_texture(device, queue, id, &delta);
            }
        }

        if pass_idx == 1 {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wall panel offscreen pass"),
            });
            let user_cmds =
                egui_renderer.update_buffers(device, queue, &mut encoder, &clipped, &screen_desc);
            if !user_cmds.is_empty() {
                queue.submit(user_cmds);
            }
            {
                let rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("wall panel egui pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(clear),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    ..wgpu::RenderPassDescriptor::default()
                });
                egui_renderer.render(&mut rpass.forget_lifetime(), &clipped, &screen_desc);
            }

            let unpadded_bpr = width * 4;
            let padded_bpr = unpadded_bpr.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("wall panel offscreen readback"),
                size: u64::from(padded_bpr * height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_bpr),
                        rows_per_image: Some(height),
                    },
                },
                size,
            );
            queue.submit([encoder.finish()]);

            let slice = readback.slice(..);
            glyph_field::map_read(
                device,
                &slice,
                glyph_config::settings().gpu.wait_limit(),
                "wall panel offscreen readback",
            );
            let mapped = slice
                .get_mapped_range()
                .expect("wall panel offscreen readback mapped");
            let mut rgba = Vec::with_capacity((unpadded_bpr * height) as usize);
            for row in 0..height {
                let start = (row * padded_bpr) as usize;
                rgba.extend_from_slice(&mapped[start..start + unpadded_bpr as usize]);
            }
            drop(mapped);
            readback.unmap();

            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .expect("failed to create parent directory for panel PNG");
            }
            image::save_buffer(path, &rgba, width, height, image::ColorType::Rgba8)
                .expect("failed to save panel PNG");
        }

        for id in textures_delta.free.drain() {
            egui_renderer.free_texture(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use wall_core::config::GroupLayout;
    use wall_core::dock::{dock_layout, DockPanel, DockState};
    use wall_core::input::Platform;
    use wall_core::palette::{PaletteGroup, PaletteSnapshot, PaletteTerminal};
    use wall_core::router::CommandRouter;
    use wall_core::sidebar::{
        build_sidebar, BusAgentInput, BusSnapshot, SidebarGroup, SidebarInput as CoreSidebarInput,
        SidebarMode, SidebarTerminal,
    };

    #[test]
    fn format_verb_line_round_trips_through_command_router_parse_line() {
        let plain = vec!["wall.reveal".to_string(), "term-3".to_string()];
        assert_eq!(format_verb_line(&plain), "wall.reveal term-3");
        assert_eq!(
            CommandRouter::<()>::parse_line(&format_verb_line(&plain)).unwrap(),
            plain
        );

        let spaced = vec![
            "wall.rename".to_string(),
            "term-1".to_string(),
            "api \"prod\" \\ worker".to_string(),
        ];
        let line = format_verb_line(&spaced);
        assert_eq!(CommandRouter::<()>::parse_line(&line).unwrap(), spaced);

        let cleared = vec![
            "wall.config".to_string(),
            "focusForBot".to_string(),
            String::new(),
        ];
        let cleared_line = format_verb_line(&cleared);
        assert_eq!(cleared_line, "wall.config focusForBot \"\"");
        assert_eq!(
            CommandRouter::<()>::parse_line(&cleared_line).unwrap(),
            cleared
        );
    }

    #[test]
    fn paint_hold_ring_draws_faint_track_and_32_segment_arc() {
        let ctx = egui::Context::default();
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 200.0));
        let full = crate::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(vp),
                time: Some(0.0),
                ..egui::RawInput::default()
            },
            |ui| {
                let painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new("test_hold_ring"),
                ));
                paint_hold_ring(&painter, egui::pos2(50.0, 50.0), 7.5, 1.0);
            },
        );
        let mut flat = Vec::new();
        for cs in &full.shapes {
            match &cs.shape {
                egui::Shape::Vec(v) => flat.extend(v.iter()),
                other => flat.push(other),
            }
        }
        let want_track = hold_ring_track_color();
        let has_track = flat.iter().any(|s| {
            matches!(
                s,
                egui::Shape::Circle(c)
                    if c.stroke.color == want_track
                        && (c.stroke.width - 1.4).abs() < 1e-4
                        && (c.radius - 7.5).abs() < 1e-4
            )
        });
        assert!(has_track, "expected 1.4px faint track circle");

        let want_arc = egui::epaint::ColorMode::Solid(HOLD_RING_COLOR);
        let has_arc = flat.iter().any(|s| {
            matches!(
                s,
                egui::Shape::Path(p)
                    if p.stroke.color == want_arc
                        && (p.stroke.width - 1.6).abs() < 1e-4
                        && p.points.len() == 33
            )
        });
        assert!(has_arc, "expected 1.6px 32-segment (33-point) arc");
    }

    #[test]
    fn clamp_float_pos_clamps_all_four_edges_and_small_viewports() {
        let vp = egui::Rect::from_min_max(egui::pos2(10.0, 20.0), egui::pos2(1010.0, 620.0));
        assert_eq!(
            clamp_float_pos(egui::pos2(-50.0, -30.0), 260.0, vp),
            egui::pos2(10.0, 20.0)
        );
        assert_eq!(
            clamp_float_pos(egui::pos2(950.0, 600.0), 260.0, vp),
            egui::pos2(750.0, 572.0)
        );
        // Oversized panel or tiny viewport never panics and pins to viewport top-left.
        let tiny = egui::Rect::from_min_max(egui::pos2(5.0, 5.0), egui::pos2(100.0, 30.0));
        assert_eq!(
            clamp_float_pos(egui::pos2(50.0, 20.0), 300.0, tiny),
            egui::pos2(5.0, 5.0)
        );
    }

    #[test]
    fn hex_color_parsing_and_rgb_hex_table() {
        // 23-row parser table covering all 3 previously-duplicated copies
        // (A: panels::parse_hex_color, B: settings::logic::parse_hex_rgb,
        //  C: agent_view::state::parse_css_hex). Divergent old outputs are
        // noted inline on each row where behaviour intentionally changed.
        let parse_cases: &[(&str, Option<[u8; 3]>)] = &[
            ("#000000", Some([0, 0, 0])),
            ("#ffffff", Some([255, 255, 255])),
            ("#FFFFFF", Some([255, 255, 255])),
            ("#6eE7a0", Some([0x6e, 0xe7, 0xa0])),
            // Old copies: A=None (did not trim), B=Some, C=Some.
            (" #123456 ", Some([0x12, 0x34, 0x56])),
            // Old copies: A=None (did not trim), B=Some, C=Some.
            ("\t#abcdef\n", Some([0xab, 0xcd, 0xef])),
            ("", None),
            ("#", None),
            ("123456", None),
            ("##123456", None),
            ("#abc", None),
            ("#12345", None),
            ("#1234567", None),
            ("#12345678", None),
            ("#12345g", None),
            ("# 12345", None),
            ("#-12345", None),
            // Old copies: A/B/C all accepted '+' and returned Some([1, 0x23, 0x45]).
            ("#+12345", None),
            // Old copies: A/B returned Some([10, 11, 12]), C=None.
            ("#+a+b+c", None),
            // Old copies: A/B returned Some([0x12, 3, 0x45]), C=None.
            ("#12+345", None),
            // 6 UTF-8 bytes, char-aligned; all old copies returned None.
            ("#ééé", None),
            // Old copies: A/B PANICKED slicing mid-codepoint at byte 2, C=None.
            ("#🦀ab", None),
            // Old copies: A/B PANICKED slicing mid-codepoint at bytes 2 & 4, C=None.
            ("#a🦀b", None),
        ];
        assert_eq!(parse_cases.len(), 23);
        for &(input, expected) in parse_cases {
            assert_eq!(parse_hex_rgb(input), expected, "parse_hex_rgb({input:?})");
            let expected_color = expected.map(|[r, g, b]| egui::Color32::from_rgb(r, g, b));
            assert_eq!(
                parse_hex_color(input),
                expected_color,
                "parse_hex_color({input:?})"
            );
        }

        // 3-row rgb_hex table (26 rows total); also proves const-eval.
        const RGB_CASES: &[(egui::Color32, egui::Color32)] = &[
            (rgb_hex(0x000000), egui::Color32::from_rgb(0, 0, 0)),
            (rgb_hex(0x6ee7a0), egui::Color32::from_rgb(0x6e, 0xe7, 0xa0)),
            // Top 8 bits ignored.
            (
                rgb_hex(0xff_112233),
                egui::Color32::from_rgb(0x11, 0x22, 0x33),
            ),
        ];
        assert_eq!(RGB_CASES.len(), 3);
        for &(actual, expected) in RGB_CASES {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn gpu_renders_palette_and_sidebar_panels_to_png() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));

        let bus = BusSnapshot {
            host: "laptop-2".to_string(),
            reason: String::new(),
            agents: vec![
                BusAgentInput {
                    name: "wall-lead".to_string(),
                    host: "laptop-2".to_string(),
                    live: true,
                    status: "processing".to_string(),
                    attached: Some(true),
                    detail: "merging panels".to_string(),
                    cwd: "/Users/user/localdev/glyph3d-rs".to_string(),
                    ..BusAgentInput::default()
                },
                BusAgentInput {
                    name: "wall-layout".to_string(),
                    host: "laptop-2".to_string(),
                    live: true,
                    status: "waiting".to_string(),
                    attached: Some(true),
                    detail: "reviewing PNG".to_string(),
                    ..BusAgentInput::default()
                },
                BusAgentInput {
                    name: "bench-runner".to_string(),
                    host: "workstation".to_string(),
                    live: true,
                    status: "idle".to_string(),
                    attached: None,
                    detail: "ready".to_string(),
                    ..BusAgentInput::default()
                },
                BusAgentInput {
                    name: "linux-gate".to_string(),
                    host: "workstation".to_string(),
                    live: true,
                    status: "error".to_string(),
                    attached: None,
                    ..BusAgentInput::default()
                },
            ],
            stale: None,
        };

        // The sidebar's one list: a group over two hosts (a local agent in
        // its `gx-` terminal, a hidden shell, another host's agent in an
        // attach terminal), a folded group, and agents with no terminal.
        let sb_terminal =
            |id: &str, name: &str, group: Option<&str>, attached: Option<&str>| SidebarTerminal {
                id: id.to_string(),
                name: name.to_string(),
                group: group.map(str::to_string),
                hidden: false,
                attached: attached.map(str::to_string),
                agent_view_open: false,
            };
        let raw_sb = CoreSidebarInput {
            terminals: vec![
                SidebarTerminal {
                    agent_view_open: true,
                    ..sb_terminal(
                        "gx-wall-lead",
                        "wall-lead",
                        Some("g-1"),
                        Some("wall-lead@laptop-2"),
                    )
                },
                SidebarTerminal {
                    hidden: true,
                    ..sb_terminal("term-2", "termd logs", Some("g-1"), None)
                },
                sb_terminal(
                    "term-4",
                    "bench",
                    Some("g-1"),
                    Some("bench-runner@workstation"),
                ),
                sb_terminal("term-5", "notes", Some("g-2"), None),
                sb_terminal("term-3", "zsh — glyph3d-rs", None, None),
            ],
            groups: vec![
                SidebarGroup {
                    id: "g-1".to_string(),
                    name: "fleet".to_string(),
                    layout: GroupLayout::Tile,
                    columns: 2,
                    members: vec![
                        "gx-wall-lead".to_string(),
                        "term-2".to_string(),
                        "term-4".to_string(),
                    ],
                },
                SidebarGroup {
                    id: "g-2".to_string(),
                    name: "folded docs".to_string(),
                    layout: GroupLayout::Freeform,
                    columns: 1,
                    members: vec!["term-5".to_string()],
                },
            ],
            focused_id: Some("gx-wall-lead".to_string()),
            collapsed_groups: BTreeSet::from(["g-2".to_string()]),
            bus: bus.clone(),
            mode: SidebarMode::Group,
        };
        let dock = dock_layout(&DockState {
            sidebar: DockPanel::new(true, DockSide::Left),
            ..DockState::default()
        });
        let sb_input = sidebar::SidebarInput {
            model: build_sidebar(&raw_sb),
            dock_rect: sidebar::sidebar_dock_rect(viewport, DockSide::Left, &dock),
            platform: Platform::Mac,
            close_hold_ms: 450,
        };
        let mut sb_state = sidebar::SidebarState::new(true, DockSide::Left);

        let pal_input = palette::PaletteInput::from(PaletteSnapshot {
            terminals: vec![
                PaletteTerminal {
                    id: "gx-wall-lead".to_string(),
                    name: "wall-lead".to_string(),
                    named: true,
                    group: Some("g1".to_string()),
                    hidden: false,
                    preview: "cargo build --release -p glyph3d-native".to_string(),
                    attached: Some("wall-lead@laptop-2".to_string()),
                },
                PaletteTerminal {
                    id: "term-2".to_string(),
                    name: "termd logs".to_string(),
                    named: true,
                    group: Some("g1".to_string()),
                    hidden: true,
                    preview: "listening on rs-wall.sock".to_string(),
                    attached: None,
                },
                PaletteTerminal {
                    id: "term-3".to_string(),
                    name: "zsh — glyph3d-rs".to_string(),
                    named: false,
                    group: None,
                    hidden: false,
                    preview: "git status -sb".to_string(),
                    attached: None,
                },
            ],
            groups: vec![PaletteGroup {
                id: "g1".to_string(),
                name: "Core Fleet".to_string(),
                named: true,
                layout: GroupLayout::Tile,
                columns: 2,
                members: vec!["gx-wall-lead".to_string(), "term-2".to_string()],
            }],
            focused_id: Some("gx-wall-lead".to_string()),
            selection: Vec::new(),
            sidebar_open: true,
            settings_open: false,
            snap: true,
            grid_show: true,
            platform: Platform::Mac,
            relay_port: None,
            bus,
        });
        let mut pal_state = palette::PaletteState::default();
        pal_state.open_find();
        pal_state.palette.selected = 1;

        let out_path = std::env::var_os("GLYPH_PANEL_PROOF_PNG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("glyph3d_wall_panels_proof.png"));
        let mut out_verbs = Vec::new();
        render_egui_offscreen_to_png(
            &gpu,
            1280,
            800,
            1.0,
            wgpu::Color {
                r: 0.012,
                g: 0.014,
                b: 0.022,
                a: 1.0,
            },
            |ctx| {
                sidebar::show(ctx, &mut sb_state, &sb_input, &mut out_verbs);
                palette::show(ctx, &mut pal_state, &pal_input, &mut out_verbs);
            },
            &out_path,
        );
        assert!(
            out_path.exists(),
            "expected panel proof PNG at {out_path:?}"
        );
        let img = image::open(&out_path).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (1280, 800));
        // Left docked sidebar (x=100, y=100) and centered palette (x=640, y=200) must differ from clear background.
        let clear_px = *img.get_pixel(1200, 760);
        let sb_px = *img.get_pixel(100, 100);
        let pal_px = *img.get_pixel(640, 200);
        assert_ne!(sb_px, clear_px, "sidebar region should be drawn");
        assert_ne!(pal_px, clear_px, "palette region should be drawn");

        // A member's row carries its group's chip, and each group's is its
        // own colour: g-1 the palette's blue, g-2 its orange. A row in no
        // group has none. (This helper's target darkens what egui draws, so
        // the pixels are judged by hue, not held to the hex.)
        let px = |img: &image::RgbaImage, x: f32, y: f32| *img.get_pixel(x as u32, y as u32);
        let member = sb_state.term_row_rects["term-4"];
        let chip_px = px(&img, member.left() + 11.0, member.center().y);
        let beside_px = px(&img, member.left() + 16.0, member.center().y);
        assert_ne!(chip_px, beside_px, "a member row draws its chip");
        assert!(
            chip_px[2] > chip_px[0].saturating_add(60),
            "g-1's chip is blue: {chip_px:?}"
        );
        let folded = sb_state.group_fold_rects["g-2"];
        let head_px = px(&img, folded.right() + 5.0, folded.center().y);
        assert!(
            head_px[0] > head_px[2].saturating_add(60),
            "g-2's chip is orange: {head_px:?}"
        );
        // (The target dithers: the panel's fill varies by a level.)
        let loose = sb_state.term_row_rects["term-3"];
        let (bare_px, bare_beside) = (
            px(&img, loose.left() + 11.0, loose.center().y),
            px(&img, loose.left() + 16.0, loose.center().y),
        );
        assert!(
            (0..3).all(|c| bare_px[c].abs_diff(bare_beside[c]) <= 3),
            "a row in no group has no chip: {bare_px:?} beside {bare_beside:?}"
        );

        // The same wall listed by host, on a PNG beside the first.
        let by_host_path = out_path.with_file_name(format!(
            "{}-by-host.png",
            out_path.file_stem().unwrap().to_string_lossy()
        ));
        let sb_by_host = sidebar::SidebarInput {
            model: build_sidebar(&CoreSidebarInput {
                mode: SidebarMode::Host,
                ..raw_sb
            }),
            ..sb_input
        };
        let mut sb_state = sidebar::SidebarState::new(true, DockSide::Left);
        render_egui_offscreen_to_png(
            &gpu,
            1280,
            800,
            1.0,
            wgpu::Color {
                r: 0.012,
                g: 0.014,
                b: 0.022,
                a: 1.0,
            },
            |ctx| sidebar::show(ctx, &mut sb_state, &sb_by_host, &mut out_verbs),
            &by_host_path,
        );
        let by_host = image::open(&by_host_path).unwrap().to_rgba8();
        assert_eq!(
            sb_state.rows_drawn,
            vec![
                "h:laptop-2[5]",
                "t:gx-wall-lead+wall-lead@laptop-2=processing",
                "t:term-2",
                "t:term-5",
                "t:term-3",
                "a:wall-layout@laptop-2=waiting",
                "h:workstation[2]",
                "t:term-4+bench-runner@workstation=idle",
                "a:linux-gate@workstation=error",
            ]
        );
        // Each grouped row keeps its chip under its host.
        let member = sb_state.term_row_rects["term-4"];
        let chip_px = px(&by_host, member.left() + 11.0, member.center().y);
        assert!(
            chip_px[2] > chip_px[0].saturating_add(60),
            "g-1's chip is blue by host too: {chip_px:?}"
        );
    }
}
