//! Window native titlebar surface builder (app badge, tabs/title, status badge, close button).

use serde::{Deserialize, Serialize};

use crate::draw::{
    clean_finite, clip_to_bounds, safe_border, safe_radius, text_y_centered, UiDrawList,
    UiDrawListWriter, UiRect,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Hit-box prefix for clicking a Z-stack layer pill in the titlebar (`"zlayer:<window_id>"`).
pub const TITLEBAR_ZLAYER_HIT_PREFIX: &str = "zlayer:";
/// Hit-box prefix for lazily opening an agent's Chat layer from its terminal titlebar
/// (`"zchat:<window_id>"`).
pub const TITLEBAR_ZCHAT_HIT_PREFIX: &str = "zchat:";
/// Hit-box prefix for popping a Z-stack companion layer out side-by-side (`"zpop:<window_id>"`).
pub const TITLEBAR_ZPOP_HIT_PREFIX: &str = "zpop:";
/// Hit-box prefix for tucking a popped-out companion pane back into its home Z-stack
/// (`"zrestack:<window_id>"`).
pub const TITLEBAR_ZRESTACK_HIT_PREFIX: &str = "zrestack:";

/// One compact layer pill representing a window in a pane's Z-stack.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleBarZLayer {
    pub window_id: u64,
    pub label: String,
    pub active: bool,
    #[serde(default)]
    pub urgent: bool,
}

/// Pop-out / linked-companion affordance shown in the titlebar of a Z-stacked or popped-out pane.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleBarZPopout {
    /// Unstacked standalone pane with no home stack.
    #[default]
    None,
    /// Stacked pane with `>= 2` layers that can pop a companion out side-by-side (`Mod+Alt+Z`).
    CanPopOut,
    /// Popped-out companion pane linked to its parent stack (click or `Mod+Alt+Z` tucks it back).
    PoppedOut { home_label: String },
}

/// Data model for one window's native titlebar surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TitleBarModel {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub focused: bool,
    pub urgent: bool,
    pub tabs: Vec<(u64, String, bool)>,
    /// Optional status pill rendered next to the close button: `(label, sRGB accent color)`.
    #[serde(default)]
    pub status_badge: Option<(String, [f32; 4])>,
    /// Optional leading horizontal inset (logical px) shifting titlebar contents right to clear
    /// native macOS window traffic lights when the dock is collapsed or on the right.
    #[serde(default)]
    pub leading_inset: f32,
    /// True while this window is floating above the tiled strip.
    #[serde(default)]
    pub floating: bool,
    /// True when a floating window is parked on a single workspace instead of following the
    /// active viewport as a visitor.
    #[serde(default)]
    pub float_pinned: bool,
    /// Ordered Z-stack companion layer pills (`len >= 2` when stacked behind this pane).
    #[serde(default)]
    pub z_layers: Vec<TitleBarZLayer>,
    /// Quiet lazy-attach chip label (e.g. `"CHAT"`) on a fleet-matched terminal without a Chat
    /// layer mounted yet.
    #[serde(default)]
    pub z_chat_action: Option<String>,
    /// Pop-out or popped-out-link affordance chip for Z-stack side-by-side toggling.
    #[serde(default)]
    pub z_popout: TitleBarZPopout,
}

/// One laid-out Z-stack layer pill in the titlebar.
#[derive(Clone, Copy)]
struct ZLayerChip<'a> {
    window_id: u64,
    label: &'a str,
    active: bool,
    urgent: bool,
    width: f32,
}

impl ZLayerChip<'_> {
    const EMPTY: ZLayerChip<'static> = ZLayerChip {
        window_id: 0,
        label: "",
        active: false,
        urgent: false,
        width: 0.0,
    };
}

/// Inline stack-backed list of Z-stack layer pills avoiding heap allocations for `<= 16` layers
/// while transparently spilling to `Vec` if a titlebar carries more.
struct SmallZLayers<'a> {
    inline: [ZLayerChip<'a>; 16],
    inline_len: usize,
    overflow: Vec<ZLayerChip<'a>>,
}

impl<'a> SmallZLayers<'a> {
    fn new() -> Self {
        Self {
            inline: [ZLayerChip::EMPTY; 16],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn len(&self) -> usize {
        if self.overflow.is_empty() {
            self.inline_len
        } else {
            self.overflow.len()
        }
    }

    fn as_slice(&self) -> &[ZLayerChip<'a>] {
        if self.overflow.is_empty() {
            &self.inline[..self.inline_len]
        } else {
            &self.overflow
        }
    }

    fn as_mut_slice(&mut self) -> &mut [ZLayerChip<'a>] {
        if self.overflow.is_empty() {
            &mut self.inline[..self.inline_len]
        } else {
            &mut self.overflow
        }
    }

    fn push(&mut self, item: ZLayerChip<'a>) {
        if self.overflow.is_empty() {
            if self.inline_len < self.inline.len() {
                self.inline[self.inline_len] = item;
                self.inline_len += 1;
                return;
            }
            self.overflow.reserve(self.inline.len() + 1);
            self.overflow.extend_from_slice(&self.inline);
        }
        self.overflow.push(item);
    }
}

/// Laid-out pop-out or linked-companion affordance chip in the titlebar.
enum ZPopoutChip<'a> {
    None,
    CanPopOut { width: f32 },
    PoppedOut { home: &'a str, width: f32 },
}

impl ZPopoutChip<'_> {
    fn width(&self) -> f32 {
        match self {
            Self::None => 0.0,
            Self::CanPopOut { width } | Self::PoppedOut { width, .. } => *width,
        }
    }

    fn is_some(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Compact narrow-width fallback badge shown when a Z-stack has `>= 2` layers that cannot each
/// fit their own 26px pill, preserving stack visibility and one-click cycling (`Z·N`).
#[derive(Clone, Copy)]
struct ZCompactStackChip {
    target_window_id: u64,
    layer_count: usize,
    urgent: bool,
    width: f32,
}

/// Format `"Z·<count>"` into a stack buffer with zero heap allocation.
fn format_compact_stack_label(count: usize, buf: &mut [u8; 20]) -> &str {
    use std::io::Write;
    let mut cursor = std::io::Cursor::new(&mut buf[..]);
    let _ = write!(cursor, "Z\u{00B7}{count}");
    let len = cursor.position() as usize;
    std::str::from_utf8(&buf[..len]).unwrap_or("Z")
}

/// Complete laid-out Z-stack pill cluster (either `>= 2` layer pills, compact narrow `Z·N` badge,
/// or lazy chat chip, plus optional pop-out / linked-companion badge).
struct ZChipPlan<'a> {
    layers: SmallZLayers<'a>,
    compact_stack: Option<ZCompactStackChip>,
    chat_action: Option<(&'a str, f32)>,
    popout: ZPopoutChip<'a>,
    pill_gap: f32,
    total_w: f32,
}

impl<'a> ZChipPlan<'a> {
    fn empty() -> Self {
        Self {
            layers: SmallZLayers::new(),
            compact_stack: None,
            chat_action: None,
            popout: ZPopoutChip::None,
            pill_gap: 3.0,
            total_w: 0.0,
        }
    }

    fn is_empty(&self) -> bool {
        self.layers.is_empty()
            && self.compact_stack.is_none()
            && self.chat_action.is_none()
            && !self.popout.is_some()
    }

    fn chip_count(&self) -> usize {
        self.layers.len()
            + usize::from(self.compact_stack.is_some())
            + usize::from(self.chat_action.is_some())
            + usize::from(self.popout.is_some())
    }

    fn compute(
        model: &'a TitleBarModel,
        inner_w: f32,
        inner_h: f32,
        badge_font_px: f32,
        gap: f32,
        budget: f32,
        theme: &ThemeTokens,
    ) -> Self {
        if inner_w < 160.0 || inner_h < 6.0 || budget < 24.0 {
            return Self::empty();
        }
        let pill_gap = 3.0_f32.min(gap);

        let mut popout = match &model.z_popout {
            TitleBarZPopout::None => ZPopoutChip::None,
            TitleBarZPopout::CanPopOut => ZPopoutChip::CanPopOut {
                width: inner_h.clamp(18.0, 22.0),
            },
            TitleBarZPopout::PoppedOut { home_label } => {
                let home = home_label.trim();
                let est = if home.is_empty() {
                    theme.text_width("↩", badge_font_px)
                } else {
                    theme.cols_width(2 + crate::display_width::display_width(home), badge_font_px)
                };
                let width = (est + 10.0).clamp(26.0, 112.0);
                ZPopoutChip::PoppedOut { home, width }
            }
        };

        // Deduplicate non-empty layer pills by `window_id` so malformed models never produce
        // duplicate `zlayer:<id>` hit boxes.
        let mut raw_layers: SmallZLayers<'a> = SmallZLayers::new();
        for layer in &model.z_layers {
            let label = layer.label.trim();
            if label.is_empty()
                || raw_layers
                    .as_slice()
                    .iter()
                    .any(|l| l.window_id == layer.window_id)
            {
                continue;
            }
            let dot_w = if !layer.active && layer.urgent {
                8.0
            } else {
                0.0
            };
            let est = theme.text_width(label, badge_font_px);
            let width = (est + 10.0 + dot_w).clamp(24.0, 96.0);
            raw_layers.push(ZLayerChip {
                window_id: layer.window_id,
                label,
                active: layer.active,
                urgent: layer.urgent,
                width,
            });
        }

        let mut layers: SmallZLayers<'a> = SmallZLayers::new();
        let mut compact_stack: Option<ZCompactStackChip> = None;
        let mut chat_action: Option<(&'a str, f32)> = None;

        if raw_layers.len() >= 2 {
            let n = raw_layers.len();
            let layer_gaps = pill_gap * (n - 1) as f32;
            let raw_sum: f32 = raw_layers.as_slice().iter().map(|l| l.width).sum();
            let pop_extra = if popout.is_some() {
                popout.width() + pill_gap
            } else {
                0.0
            };
            if raw_sum + layer_gaps + pop_extra <= budget {
                layers = raw_layers;
            } else {
                // First try compacting each layer pill equally while keeping popout.
                let avail_with_pop = budget - pop_extra - layer_gaps;
                let cap_with_pop = (avail_with_pop / n as f32).floor();
                if popout.is_some() && cap_with_pop >= 26.0 {
                    for l in raw_layers.as_mut_slice() {
                        l.width = l.width.min(cap_with_pop);
                    }
                    layers = raw_layers;
                } else {
                    // Drop `CanPopOut` before compacting or collapsing Z-layer pills on tight widths.
                    if matches!(popout, ZPopoutChip::CanPopOut { .. }) {
                        popout = ZPopoutChip::None;
                    }
                    let rem_pop = if popout.is_some() {
                        popout.width() + pill_gap
                    } else {
                        0.0
                    };
                    let avail_no_pop = budget - rem_pop - layer_gaps;
                    let cap_no_pop = (avail_no_pop / n as f32).floor();
                    if raw_sum + layer_gaps + rem_pop <= budget {
                        layers = raw_layers;
                    } else if cap_no_pop >= 26.0 {
                        for l in raw_layers.as_mut_slice() {
                            l.width = l.width.min(cap_no_pop);
                        }
                        layers = raw_layers;
                    } else if matches!(popout, ZPopoutChip::PoppedOut { .. }) {
                        if let ZPopoutChip::PoppedOut { width, .. } = &mut popout {
                            *width = (*width).min(budget);
                        }
                    } else {
                        popout = ZPopoutChip::None;
                        // Narrow-pane fallback: keep one compact `Z·N` cycle pill whenever budget
                        // fits at least 26px so stacked back layers never disappear silently.
                        if budget >= 26.0 {
                            let slice = raw_layers.as_slice();
                            let urgent_target = slice
                                .iter()
                                .find(|l| !l.active && l.urgent)
                                .map(|l| l.window_id);
                            let active_pos = slice.iter().position(|l| l.active).unwrap_or(0);
                            let next_target = slice[(active_pos + 1) % slice.len()].window_id;
                            let target_window_id = urgent_target.unwrap_or(next_target);
                            let any_urgent = urgent_target.is_some();
                            let mut buf = [0u8; 20];
                            let label = format_compact_stack_label(n, &mut buf);
                            let dot_w = if any_urgent { 8.0 } else { 0.0 };
                            let est = theme.text_width(label, badge_font_px);
                            let width = (est + 10.0 + dot_w).clamp(26.0, budget);
                            compact_stack = Some(ZCompactStackChip {
                                target_window_id,
                                layer_count: n,
                                urgent: any_urgent,
                                width,
                            });
                        }
                    }
                }
            }
        } else {
            let lazy = model
                .z_chat_action
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|label| {
                    let est = theme.text_width(label, badge_font_px);
                    let cw = (est + 12.0).clamp(28.0, 76.0);
                    (label, cw)
                });
            match (lazy, &mut popout) {
                (Some((label, cw)), ZPopoutChip::None) => {
                    if cw <= budget {
                        chat_action = Some((label, cw));
                    }
                }
                (Some((label, cw)), ZPopoutChip::CanPopOut { width }) => {
                    if cw + pill_gap + *width <= budget {
                        chat_action = Some((label, cw));
                    } else if cw <= budget {
                        chat_action = Some((label, cw));
                        popout = ZPopoutChip::None;
                    } else {
                        popout = ZPopoutChip::None;
                    }
                }
                (Some((label, cw)), ZPopoutChip::PoppedOut { width, .. }) => {
                    if cw + pill_gap + *width <= budget {
                        chat_action = Some((label, cw));
                    } else if budget - cw - pill_gap >= 26.0 {
                        *width = (budget - cw - pill_gap).floor();
                        chat_action = Some((label, cw));
                    } else if budget >= 26.0 {
                        *width = (*width).min(budget).floor();
                    } else {
                        popout = ZPopoutChip::None;
                    }
                }
                (None, ZPopoutChip::CanPopOut { width }) => {
                    if *width > budget {
                        popout = ZPopoutChip::None;
                    }
                }
                (None, ZPopoutChip::PoppedOut { width, .. }) => {
                    if *width > budget {
                        if budget >= 26.0 {
                            *width = budget.floor();
                        } else {
                            popout = ZPopoutChip::None;
                        }
                    }
                }
                (None, ZPopoutChip::None) => {}
            }
        }

        let mut total_w = 0.0_f32;
        let mut count = 0usize;
        for l in layers.as_slice() {
            total_w += l.width;
            count += 1;
        }
        if let Some(cs) = compact_stack {
            total_w += cs.width;
            count += 1;
        }
        if let Some((_, cw)) = chat_action {
            total_w += cw;
            count += 1;
        }
        if popout.is_some() {
            total_w += popout.width();
            count += 1;
        }
        if count > 1 {
            total_w += pill_gap * (count - 1) as f32;
        }
        Self {
            layers,
            compact_stack,
            chat_action,
            popout,
            pill_gap,
            total_w,
        }
    }
}

/// Precomputed horizontal row geometry for a single titlebar frame.
struct TitleBarMetrics<'a> {
    w: f32,
    h: f32,
    font_px: f32,
    badge_font_px: f32,
    tab_font_px: f32,
    leading: f32,
    gap: f32,
    inner_x: f32,
    inner_y: f32,
    inner_h: f32,
    close_sz: f32,
    show_app_badge: bool,
    show_pin: bool,
    has_tabs: bool,
    has_close: bool,
    app_est_w: f32,
    app_badge_w: f32,
    status_est_w: f32,
    status_badge_w: f32,
    pin_est_w: f32,
    pin_w: f32,
    z_chips: ZChipPlan<'a>,
    center_w: f32,
}

impl<'a> TitleBarMetrics<'a> {
    fn compute(
        model: &'a TitleBarModel,
        w: f32,
        h: f32,
        theme: &ThemeTokens,
    ) -> (Self, Option<(&'a str, [f32; 4])>) {
        let font_px = clean_non_neg(theme.font_px).max(8.0);
        let badge_font_px = (font_px - 2.0).max(8.0);
        let tab_font_px = (font_px - 1.0).max(8.0);
        let pad_x = 10.0_f32.min(w * 0.25);
        let leading = clean_non_neg(model.leading_inset).min((w * 0.5).max(0.0));
        let pad_y = 3.0_f32.min(h * 0.25);
        let gap = 6.0_f32.min(w * 0.1);
        let inner_x = pad_x + leading;
        let inner_y = pad_y;
        let inner_w = (w - pad_x * 2.0 - leading).max(0.0);
        let inner_h = (h - pad_y * 2.0).max(0.0);

        let close_sz = (h - pad_y * 2.0).clamp(0.0, 20.0).min(inner_w);
        let show_app_badge = !model.app_id.is_empty() && inner_w >= 60.0;
        let status_badge = model
            .status_badge
            .as_ref()
            .filter(|(label, _)| !label.is_empty() && inner_w >= 100.0)
            .map(|(label, color)| (label.as_str(), *color));
        let has_tabs = model.tabs.len() > 1;
        let has_close = close_sz > 0.0;

        // Direct 1D horizontal row layout matching `Flow::Row`, `Align::Center`, `Edges::xy(pad_x, pad_y)`.
        let (app_est_w, app_badge_w) = if show_app_badge {
            let est = theme.text_width(&model.app_id, badge_font_px);
            (est, (est + 12.0).clamp(24.0, (w * 0.28).max(24.0)))
        } else {
            (0.0, 0.0)
        };
        // A status pill is never cut: `name: STATUS` whole when a quarter of the bar holds it,
        // else `STATUS` alone, at its own width.
        let status_badge = status_badge.map(|(label, color)| {
            let whole_w = theme.text_width(label, badge_font_px) + 12.0;
            if whole_w <= (w * 0.25).max(24.0) {
                (label, color)
            } else {
                let status = label.rsplit_once(": ").map_or(label, |(_, s)| s).trim();
                (status, color)
            }
        });
        let (status_est_w, status_badge_w) = if let Some((badge_label, _)) = status_badge {
            let est = theme.text_width(badge_label, badge_font_px);
            (est, (est + 12.0).max(24.0))
        } else {
            (0.0, 0.0)
        };

        let base_child_count = 1
            + usize::from(show_app_badge)
            + usize::from(status_badge.is_some())
            + usize::from(has_close);
        let base_gaps = if base_child_count > 1 {
            gap * (base_child_count - 1) as f32
        } else {
            0.0
        };
        let base_used_w =
            base_gaps + app_badge_w + status_badge_w + if has_close { close_sz } else { 0.0 };

        let pin_label = if model.float_pinned { "PIN" } else { "FLT" };
        let raw_pin_est_w = theme.text_width(pin_label, badge_font_px);
        let raw_pin_w = (raw_pin_est_w + 10.0).max(26.0);
        let show_pin = model.floating
            && inner_h >= 6.0
            && inner_w >= 88.0
            && (inner_w - base_used_w) >= raw_pin_w + gap + 12.0;
        let (pin_est_w, pin_w) = if show_pin {
            (raw_pin_est_w, raw_pin_w)
        } else {
            (0.0, 0.0)
        };

        let non_z_child_count = base_child_count + usize::from(show_pin);
        let non_z_gaps = if non_z_child_count > 1 {
            gap * (non_z_child_count - 1) as f32
        } else {
            0.0
        };
        let non_z_used_w = non_z_gaps
            + app_badge_w
            + status_badge_w
            + pin_w
            + if has_close { close_sz } else { 0.0 };

        let min_center_w = if !model.title.is_empty() || has_tabs {
            44.0
        } else {
            0.0
        };
        let z_budget = (inner_w - non_z_used_w - gap - min_center_w)
            .max(0.0)
            .min(inner_w * 0.56);
        let z_chips =
            ZChipPlan::compute(model, inner_w, inner_h, badge_font_px, gap, z_budget, theme);

        let used_w = if z_chips.is_empty() {
            non_z_used_w
        } else {
            non_z_used_w + gap + z_chips.total_w
        };
        let center_w = (inner_w - used_w).max(0.0);

        let metrics = Self {
            w,
            h,
            font_px,
            badge_font_px,
            tab_font_px,
            leading,
            gap,
            inner_x,
            inner_y,
            inner_h,
            close_sz,
            show_app_badge,
            show_pin,
            has_tabs,
            has_close,
            app_est_w,
            app_badge_w,
            status_est_w,
            status_badge_w,
            pin_est_w,
            pin_w,
            z_chips,
            center_w,
        };
        (metrics, status_badge)
    }
}

/// Focused emitter for titlebar background, pills, tab chips, and close control.
struct TitleBarPainter<'a, 'b> {
    writer: UiDrawListWriter<'b>,
    theme: &'a ThemeTokens,
    m: TitleBarMetrics<'a>,
}

impl TitleBarPainter<'_, '_> {
    fn bounds(&self) -> (f32, f32) {
        (self.m.w, self.m.h)
    }

    fn draw_chrome(&mut self, bar_rect: [f32; 4], model: &TitleBarModel) {
        let theme = self.theme;
        // Tonal surface elevation distinguishes focused/urgent titlebars without duplicating the
        // slab's outer focus frame as a second full-box border.
        let fill = if model.urgent {
            let b = theme.bg_raised.0;
            let u = theme.border_urgent.0;
            [
                b[0] + (u[0] - b[0]) * 0.16,
                b[1] + (u[1] - b[1]) * 0.16,
                b[2] + (u[2] - b[2]) * 0.16,
                b[3].max(0.96),
            ]
        } else if model.focused {
            theme.bg_raised.0
        } else {
            theme.bg_bar.with_alpha(0.96).0
        };

        self.writer.push_rect(UiRect {
            rect: bar_rect,
            fill,
            border: [0.0; 4],
            border_width: 0.0,
            radius: safe_radius(theme.radius_md, bar_rect),
            corners: 4 | 8,
            z: 0.0,
        });

        // Subtle bottom hairline separating titlebar chrome from window content.
        if self.m.h >= 4.0 {
            let sep_color = if model.urgent {
                theme.border_urgent.with_alpha(0.65).0
            } else if model.focused {
                theme.border_subtle.with_alpha(0.55).0
            } else {
                theme.border_subtle.with_alpha(0.30).0
            };
            if let Some(sep_rect) =
                clip_to_bounds([0.0, self.m.h - 1.0, self.m.w, 1.0], self.bounds())
            {
                self.writer.push_rect(UiRect {
                    rect: sep_rect,
                    fill: sep_color,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    corners: 0,
                    z: 0.05,
                });
            }
        }

        // Slim left accent indicator on focused or urgent windows (pad_x keeps text aligned whether lit or not).
        if (model.focused || model.urgent) && self.m.w >= 16.0 && self.m.h >= 10.0 {
            let stripe_color = if model.urgent {
                theme.border_urgent.0
            } else {
                theme.accent.with_alpha(0.78).0
            };
            let inset_y = (self.m.h * 0.24).clamp(3.0, 6.0);
            let stripe_h = (self.m.h - inset_y * 2.0).max(2.0);
            if let Some(stripe_rect) = clip_to_bounds(
                [4.0 + self.m.leading, inset_y, 2.0, stripe_h],
                self.bounds(),
            ) {
                self.writer.push_rect(UiRect {
                    rect: stripe_rect,
                    fill: stripe_color,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: safe_radius(1.0, stripe_rect),
                    corners: 0,
                    z: 0.08,
                });
            }
        }

        // Base drag handle hit box starts past any leading inset (e.g. macOS native window
        // traffic lights) so hovering over those controls does not show Stage's Grab cursor or
        // steal clicks; tab chips and close button are pushed afterwards so reverse-order
        // hit_test gives them priority over dragging.
        let drag_w = (self.m.w - self.m.leading).max(0.0);
        if let Some(drag_rect) =
            clip_to_bounds([self.m.leading, 0.0, drag_w, self.m.h], self.bounds())
        {
            self.writer
                .push_hit_prefix_u64("titlebar:", model.window_id, drag_rect);
        }
    }

    fn draw_app_badge(&mut self, x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let raw_rect = [x, self.m.inner_y, self.m.app_badge_w, self.m.inner_h];
        if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
            self.writer.push_rect(UiRect {
                rect,
                fill: if model.focused {
                    theme.bg_selected.with_alpha(0.55).0
                } else {
                    theme.bg_panel.with_alpha(0.65).0
                },
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let tx = rect[0] + ((rect[2] - self.m.app_est_w).max(0.0) * 0.5).min(6.0);
                let max_w = (rect[2] - 8.0).max(0.0);
                let color = if model.focused {
                    theme.accent.with_alpha(0.95).0
                } else {
                    theme.text_muted.with_alpha(0.75).0
                };
                self.writer.push_fitted_text(
                    [tx, text_y_centered(rect, self.m.badge_font_px)],
                    &model.app_id,
                    max_w,
                    self.m.badge_font_px,
                    theme.effective_char_aspect(),
                    color,
                    0.2,
                );
            }
        }
    }

    fn draw_tabs(&mut self, center_x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let tab_gap = 4.0_f32.min(self.m.w * 0.05);
        let tab_count = model.tabs.len();
        let tab_total_gaps = tab_gap * (tab_count - 1) as f32;
        let tab_w = ((self.m.center_w - tab_total_gaps).max(0.0) / tab_count as f32).min(180.0);
        let char_aspect = theme.effective_char_aspect();
        let mut tx = center_x;
        for (tab_id, tab_label, tab_active) in &model.tabs {
            let raw_tab = [tx, self.m.inner_y, tab_w, self.m.inner_h];
            tx += tab_w + tab_gap;
            if let Some(rect) = clip_to_bounds(raw_tab, self.bounds()) {
                let (tab_fill, tab_border, tab_bw, tab_text) = if *tab_active {
                    let (b, bw) = if model.urgent {
                        (theme.border_urgent.0, 1.0)
                    } else {
                        ([0.0; 4], 0.0)
                    };
                    (theme.bg_selected.0, b, bw, theme.text_primary.0)
                } else {
                    (
                        theme.bg_panel.with_alpha(0.55).0,
                        [0.0; 4],
                        0.0,
                        theme.text_muted.0,
                    )
                };
                self.writer.push_rect(UiRect {
                    rect,
                    fill: tab_fill,
                    border: tab_border,
                    border_width: safe_border(tab_bw, rect),
                    radius: safe_radius(theme.radius_sm, rect),
                    corners: 0,
                    z: 0.12,
                });
                if rect[2] > 8.0 && !tab_label.is_empty() {
                    let max_w = (rect[2] - 12.0).max(0.0);
                    self.writer.push_fitted_text(
                        [rect[0] + 6.0, text_y_centered(rect, self.m.tab_font_px)],
                        tab_label,
                        max_w,
                        self.m.tab_font_px,
                        char_aspect,
                        tab_text,
                        0.2,
                    );
                }
                self.writer.push_hit_prefix_u64("tab:", *tab_id, rect);
            }
        }
    }

    fn draw_title(&mut self, center_x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        if let Some(rect) = clip_to_bounds(
            [center_x, self.m.inner_y, self.m.center_w, self.m.inner_h],
            self.bounds(),
        ) {
            if rect[2] > 4.0 {
                let max_w = (rect[2] - 4.0).max(0.0);
                let color = if model.focused {
                    theme.text_primary.0
                } else {
                    theme.text_muted.0
                };
                self.writer.push_fitted_text(
                    [rect[0] + 2.0, text_y_centered(rect, self.m.font_px)],
                    &model.title,
                    max_w,
                    self.m.font_px,
                    theme.effective_char_aspect(),
                    color,
                    0.2,
                );
            }
        }
    }

    fn draw_z_chips(&mut self, mut x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let pill_gap = self.m.z_chips.pill_gap;
        let badge_px = self.m.badge_font_px;
        let char_aspect = theme.effective_char_aspect();

        for i in 0..self.m.z_chips.layers.len() {
            let (window_id, label, active, urgent, width) = {
                let l = &self.m.z_chips.layers.as_slice()[i];
                (l.window_id, l.label, l.active, l.urgent, l.width)
            };
            let raw_rect = [x, self.m.inner_y, width, self.m.inner_h];
            x += width + pill_gap;
            let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) else {
                continue;
            };
            let back_urgent = !active && urgent;
            let (fill, border, text_color) = if active {
                if model.focused {
                    (
                        theme.accent.with_alpha(0.22).0,
                        theme.accent.with_alpha(0.68).0,
                        theme.text_primary.0,
                    )
                } else {
                    (
                        theme.bg_selected.with_alpha(0.72).0,
                        theme.border_subtle.with_alpha(0.45).0,
                        theme.text_primary.with_alpha(0.85).0,
                    )
                }
            } else if back_urgent {
                (
                    theme.border_urgent.with_alpha(0.20).0,
                    theme.border_urgent.with_alpha(0.75).0,
                    theme.border_urgent.with_alpha(0.98).0,
                )
            } else {
                (
                    theme.bg_panel.with_alpha(0.44).0,
                    theme.border_subtle.with_alpha(0.36).0,
                    theme.text_muted.with_alpha(0.84).0,
                )
            };
            self.writer.push_rect(UiRect {
                rect,
                fill,
                border,
                border_width: safe_border(1.0, rect),
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.13,
            });
            let mut left_pad = 5.0;
            if back_urgent && rect[2] >= 16.0 && rect[3] >= 6.0 {
                let dot_sz = 4.0_f32.min(rect[3] - 2.0);
                let dot_rect = [
                    rect[0] + 4.0,
                    rect[1] + (rect[3] - dot_sz) * 0.5,
                    dot_sz,
                    dot_sz,
                ];
                if let Some(dr) = clip_to_bounds(dot_rect, self.bounds()) {
                    self.writer.push_rect(UiRect {
                        rect: dr,
                        fill: theme.border_urgent.0,
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: safe_radius(dot_sz * 0.5, dr),
                        corners: 0,
                        z: 0.21,
                    });
                    left_pad = 10.0;
                }
            }
            let avail = (rect[2] - left_pad - 5.0).max(0.0);
            if avail > 2.0 {
                let ty = text_y_centered(rect, badge_px);
                self.writer.push_fitted_text_aligned(
                    label,
                    avail,
                    badge_px,
                    char_aspect,
                    text_color,
                    0.23,
                    true,
                    |fitted| {
                        let fitted_w = theme.text_width(fitted, badge_px).min(avail);
                        let tx = rect[0] + left_pad + ((avail - fitted_w) * 0.5).max(0.0);
                        [tx, ty]
                    },
                );
            }
            self.writer
                .push_hit_prefix_u64(TITLEBAR_ZLAYER_HIT_PREFIX, window_id, rect);
        }

        if let Some(cs) = self.m.z_chips.compact_stack {
            let raw_rect = [x, self.m.inner_y, cs.width, self.m.inner_h];
            x += cs.width + pill_gap;
            if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
                let (fill, border, text_color) = if cs.urgent {
                    (
                        theme.border_urgent.with_alpha(0.20).0,
                        theme.border_urgent.with_alpha(0.75).0,
                        theme.border_urgent.with_alpha(0.98).0,
                    )
                } else if model.focused {
                    (
                        theme.accent.with_alpha(0.20).0,
                        theme.accent.with_alpha(0.62).0,
                        theme.text_primary.0,
                    )
                } else {
                    (
                        theme.bg_panel.with_alpha(0.48).0,
                        theme.border_subtle.with_alpha(0.42).0,
                        theme.text_muted.with_alpha(0.88).0,
                    )
                };
                self.writer.push_rect(UiRect {
                    rect,
                    fill,
                    border,
                    border_width: safe_border(1.0, rect),
                    radius: safe_radius(theme.radius_sm, rect),
                    corners: 0,
                    z: 0.13,
                });
                let mut left_pad = 5.0;
                if cs.urgent && rect[2] >= 16.0 && rect[3] >= 6.0 {
                    let dot_sz = 4.0_f32.min(rect[3] - 2.0);
                    let dot_rect = [
                        rect[0] + 4.0,
                        rect[1] + (rect[3] - dot_sz) * 0.5,
                        dot_sz,
                        dot_sz,
                    ];
                    if let Some(dr) = clip_to_bounds(dot_rect, self.bounds()) {
                        self.writer.push_rect(UiRect {
                            rect: dr,
                            fill: theme.border_urgent.0,
                            border: [0.0; 4],
                            border_width: 0.0,
                            radius: safe_radius(dot_sz * 0.5, dr),
                            corners: 0,
                            z: 0.21,
                        });
                        left_pad = 10.0;
                    }
                }
                let avail = (rect[2] - left_pad - 5.0).max(0.0);
                if avail > 2.0 {
                    let mut buf = [0u8; 20];
                    let label = format_compact_stack_label(cs.layer_count, &mut buf);
                    let ty = text_y_centered(rect, badge_px);
                    self.writer.push_fitted_text_aligned(
                        label,
                        avail,
                        badge_px,
                        char_aspect,
                        text_color,
                        0.23,
                        true,
                        |fitted| {
                            let fitted_w = theme.text_width(fitted, badge_px).min(avail);
                            let tx = rect[0] + left_pad + ((avail - fitted_w) * 0.5).max(0.0);
                            [tx, ty]
                        },
                    );
                }
                self.writer.push_hit_prefix_u64(
                    TITLEBAR_ZLAYER_HIT_PREFIX,
                    cs.target_window_id,
                    rect,
                );
            }
        }

        if let Some((label, cw)) = self.m.z_chips.chat_action {
            let raw_rect = [x, self.m.inner_y, cw, self.m.inner_h];
            x += cw + pill_gap;
            if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
                self.writer.push_rect(UiRect {
                    rect,
                    fill: theme.bg_panel.with_alpha(0.45).0,
                    border: theme.border_subtle.with_alpha(0.42).0,
                    border_width: safe_border(1.0, rect),
                    radius: safe_radius(theme.radius_sm, rect),
                    corners: 0,
                    z: 0.13,
                });
                let avail = (rect[2] - 8.0).max(0.0);
                if avail > 2.0 {
                    let ty = text_y_centered(rect, badge_px);
                    self.writer.push_fitted_text_aligned(
                        label,
                        avail,
                        badge_px,
                        char_aspect,
                        theme.text_muted.with_alpha(0.88).0,
                        0.23,
                        true,
                        |fitted| {
                            let fitted_w = theme.text_width(fitted, badge_px).min(avail);
                            let tx = rect[0] + 4.0 + ((avail - fitted_w) * 0.5).max(0.0);
                            [tx, ty]
                        },
                    );
                }
                self.writer
                    .push_hit_prefix_u64(TITLEBAR_ZCHAT_HIT_PREFIX, model.window_id, rect);
            }
        }

        match self.m.z_chips.popout {
            ZPopoutChip::None => {}
            ZPopoutChip::CanPopOut { width } => {
                if let Some(rect) =
                    clip_to_bounds([x, self.m.inner_y, width, self.m.inner_h], self.bounds())
                {
                    self.writer.push_rect(UiRect {
                        rect,
                        fill: theme.bg_panel.with_alpha(0.45).0,
                        border: theme.border_subtle.with_alpha(0.42).0,
                        border_width: safe_border(1.0, rect),
                        radius: safe_radius(theme.radius_sm, rect),
                        corners: 0,
                        z: 0.13,
                    });
                    if rect[2] >= 6.0 && rect[3] >= 6.0 {
                        let glyph_px = (rect[3] * 0.68).min(badge_px).max(7.0);
                        let gw = theme.text_width("↗", glyph_px);
                        let gx = rect[0] + ((rect[2] - gw).max(0.0) * 0.5);
                        self.writer.push_text_str(
                            [gx, text_y_centered(rect, glyph_px)],
                            "↗",
                            theme.text_muted.with_alpha(0.88).0,
                            glyph_px,
                            Some(rect[2]),
                            0.23,
                        );
                    }
                    self.writer.push_hit_prefix_u64(
                        TITLEBAR_ZPOP_HIT_PREFIX,
                        model.window_id,
                        rect,
                    );
                }
            }
            ZPopoutChip::PoppedOut { home, width } => {
                if let Some(rect) =
                    clip_to_bounds([x, self.m.inner_y, width, self.m.inner_h], self.bounds())
                {
                    self.writer.push_rect(UiRect {
                        rect,
                        fill: theme.accent.with_alpha(0.14).0,
                        border: theme.accent.with_alpha(0.58).0,
                        border_width: safe_border(1.0, rect),
                        radius: safe_radius(theme.radius_sm, rect),
                        corners: 0,
                        z: 0.13,
                    });
                    let avail = (rect[2] - 8.0).max(0.0);
                    if avail > 2.0 {
                        let ty = text_y_centered(rect, badge_px);
                        self.writer.push_composed_fitted_text_aligned(
                            avail,
                            badge_px,
                            char_aspect,
                            theme.accent.with_alpha(0.96).0,
                            0.23,
                            true,
                            |buf| {
                                if home.is_empty() {
                                    buf.push('↩');
                                } else {
                                    buf.push_str("↩ ");
                                    buf.push_str(home);
                                }
                            },
                            |fitted| {
                                let fitted_w = theme.text_width(fitted, badge_px).min(avail);
                                let tx = rect[0] + 4.0 + ((avail - fitted_w) * 0.5).max(0.0);
                                [tx, ty]
                            },
                        );
                    }
                    self.writer.push_hit_prefix_u64(
                        TITLEBAR_ZRESTACK_HIT_PREFIX,
                        model.window_id,
                        rect,
                    );
                }
            }
        }
    }

    fn draw_status_badge(&mut self, x: f32, badge_label: &str, badge_color: [f32; 4]) {
        let raw_rect = [x, self.m.inner_y, self.m.status_badge_w, self.m.inner_h];
        if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
            let r = clean_finite(badge_color[0]).clamp(0.0, 1.0);
            let g = clean_finite(badge_color[1]).clamp(0.0, 1.0);
            let b = clean_finite(badge_color[2]).clamp(0.0, 1.0);
            self.writer.push_rect(UiRect {
                rect,
                fill: [r, g, b, 0.18],
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(self.theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let pad = ((rect[2] - self.m.status_est_w) * 0.5)
                    .max(4.0)
                    .min(rect[2] * 0.5);
                self.writer.push_text_str(
                    [rect[0] + pad, text_y_centered(rect, self.m.badge_font_px)],
                    badge_label,
                    [r, g, b, 0.95],
                    self.m.badge_font_px,
                    Some((rect[2] - 8.0).max(0.0)),
                    0.2,
                );
            }
        }
    }

    fn draw_pin_chip(&mut self, x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let raw_rect = [x, self.m.inner_y, self.m.pin_w, self.m.inner_h];
        if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
            let (fill, border, border_width, text_color, label) = if model.float_pinned {
                (
                    theme.accent.with_alpha(0.22).0,
                    theme.accent.with_alpha(0.72).0,
                    safe_border(1.0, rect),
                    theme.accent.with_alpha(0.98).0,
                    "PIN",
                )
            } else {
                (
                    theme.bg_panel.with_alpha(0.45).0,
                    theme.border_subtle.with_alpha(0.45).0,
                    safe_border(1.0, rect),
                    theme.text_muted.with_alpha(0.82).0,
                    "FLT",
                )
            };
            self.writer.push_rect(UiRect {
                rect,
                fill,
                border,
                border_width,
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.14,
            });
            if rect[2] > 6.0 {
                let pad = ((rect[2] - self.m.pin_est_w) * 0.5)
                    .max(3.0)
                    .min(rect[2] * 0.5);
                self.writer.push_text_str(
                    [rect[0] + pad, text_y_centered(rect, self.m.badge_font_px)],
                    label,
                    text_color,
                    self.m.badge_font_px,
                    Some((rect[2] - 6.0).max(0.0)),
                    0.24,
                );
            }
            self.writer
                .push_hit_prefix_u64("titlebar:pin:", model.window_id, rect);
        }
    }

    fn draw_close_button(&mut self, x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let close_y = self.m.inner_y + (self.m.inner_h - self.m.close_sz).max(0.0) * 0.5;
        if let Some(rect) = clip_to_bounds(
            [x, close_y, self.m.close_sz, self.m.close_sz],
            self.bounds(),
        ) {
            self.writer.push_rect(UiRect {
                rect,
                fill: if model.urgent {
                    theme.border_urgent.with_alpha(0.22).0
                } else if model.focused {
                    theme.bg_panel.with_alpha(0.55).0
                } else {
                    theme.bg_panel.with_alpha(0.32).0
                },
                border: if model.urgent {
                    theme.border_urgent.with_alpha(0.80).0
                } else {
                    [0.0; 4]
                },
                border_width: if model.urgent {
                    safe_border(1.0, rect)
                } else {
                    0.0
                },
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.15,
            });
            if rect[2] >= 6.0 && rect[3] >= 6.0 {
                let glyph_px = (rect[3] * 0.72).min(self.m.font_px).max(6.0);
                let gx = rect[0] + ((rect[2] - theme.text_width("×", glyph_px)).max(0.0) * 0.5);
                self.writer.push_text_str(
                    [gx, text_y_centered(rect, glyph_px)],
                    "×",
                    if model.urgent {
                        theme.border_urgent.0
                    } else if model.focused {
                        theme.text_primary.with_alpha(0.82).0
                    } else {
                        theme.text_muted.with_alpha(0.70).0
                    },
                    glyph_px,
                    Some(rect[2]),
                    0.25,
                );
            }
            self.writer
                .push_hit_prefix_u64("close:", model.window_id, rect);
        }
    }
}

/// Build one window's native titlebar surface into an existing [`UiDrawList`], recycling its
/// backing `Vec` and `String` capacities across warm frames for zero steady-state heap
/// allocations.
pub fn build_title_bar_into(
    model: &TitleBarModel,
    width: f32,
    theme: &ThemeTokens,
    out: &mut UiDrawList,
) {
    let w = clean_non_neg(width);
    let h = clean_non_neg(theme.titlebar_height);
    let Some(bar_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        out.reset_for_reuse(w, h);
        return;
    };

    let (m, status_badge) = TitleBarMetrics::compute(model, w, h, theme);
    let extra_tabs = if m.has_tabs { model.tabs.len() } else { 0 };
    let extra_z = m.z_chips.chip_count();
    let mut writer = out.reuse_writer(w, h);
    writer.reserve(
        4 + extra_tabs
            + extra_z * 2
            + usize::from(m.show_app_badge)
            + usize::from(status_badge.is_some())
            + usize::from(m.show_pin),
        2 + extra_tabs
            + extra_z
            + usize::from(m.show_app_badge)
            + usize::from(status_badge.is_some())
            + usize::from(m.show_pin),
        1 + extra_tabs + extra_z + usize::from(m.show_pin) + usize::from(m.has_close),
    );

    let mut painter = TitleBarPainter { writer, theme, m };
    painter.draw_chrome(bar_rect, model);

    let mut cursor_x = painter.m.inner_x;

    // Compact borderless app_id pill badge.
    if painter.m.show_app_badge {
        painter.draw_app_badge(cursor_x, model);
        cursor_x += painter.m.app_badge_w + painter.m.gap;
    }

    let center_x = cursor_x;
    cursor_x += painter.m.center_w + painter.m.gap;

    if painter.m.has_tabs {
        painter.draw_tabs(center_x, model);
    } else if !model.title.is_empty() {
        painter.draw_title(center_x, model);
    }

    // Compact Z-stack layer pills, lazy CHAT action chip, and pop-out / linked-companion badge.
    if !painter.m.z_chips.is_empty() {
        painter.draw_z_chips(cursor_x, model);
        cursor_x += painter.m.z_chips.total_w + painter.m.gap;
    }

    // Optional borderless low-contrast status pill badge right before pin/close controls.
    if let Some((badge_label, badge_color)) = status_badge {
        painter.draw_status_badge(cursor_x, badge_label, badge_color);
        cursor_x += painter.m.status_badge_w + painter.m.gap;
    }

    // Compact visitor/pin toggle chip on floating windows.
    if painter.m.show_pin {
        painter.draw_pin_chip(cursor_x, model);
        cursor_x += painter.m.pin_w + painter.m.gap;
    }

    // Quiet borderless close button (urgent retains a warm coral outline).
    if painter.m.has_close {
        painter.draw_close_button(cursor_x, model);
    }

    painter.writer.finish();
}

/// Build one window's native titlebar surface (with optional `app_id` pill, tab chips, drag handle,
/// and close button).
#[must_use]
pub fn build_title_bar(model: &TitleBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    let mut dl = UiDrawList::new(0.0, 0.0);
    build_title_bar_into(model, width, theme, &mut dl);
    dl
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center_of(rect: [f32; 4]) -> (f32, f32) {
        (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
    }

    fn rects_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
        let eps = 1e-3;
        a[0] + eps < b[0] + b[2]
            && b[0] + eps < a[0] + a[2]
            && a[1] + eps < b[1] + b[3]
            && b[1] + eps < a[1] + a[3]
    }

    fn assert_all_in_bounds(dl: &UiDrawList) {
        let eps = 1e-3;
        for r in &dl.rects {
            assert!(r.rect.iter().all(|v| v.is_finite() && *v >= 0.0));
            assert!(r.rect[0] + r.rect[2] <= dl.size.0 + eps);
            assert!(r.rect[1] + r.rect[3] <= dl.size.1 + eps);
        }
        for hb in &dl.hit_boxes {
            assert!(hb.rect.iter().all(|v| v.is_finite() && *v >= 0.0));
            assert!(hb.rect[0] + hb.rect[2] <= dl.size.0 + eps);
            assert!(hb.rect[1] + hb.rect[3] <= dl.size.1 + eps);
        }
    }

    #[test]
    fn non_floating_windows_are_unchanged_and_emit_no_pin_hitbox() {
        let theme = ThemeTokens::dark();
        let tiled = TitleBarModel {
            window_id: 77,
            title: "Shell".into(),
            app_id: "term".into(),
            focused: true,
            floating: false,
            float_pinned: false,
            ..TitleBarModel::default()
        };
        let tiled_with_stale_pin = TitleBarModel {
            float_pinned: true,
            ..tiled.clone()
        };
        let dl = build_title_bar(&tiled, 480.0, &theme);
        let dl_stale = build_title_bar(&tiled_with_stale_pin, 480.0, &theme);
        assert_all_in_bounds(&dl);
        assert_eq!(dl, dl_stale);
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|h| h.id.starts_with("titlebar:pin:")));
        assert!(!dl.texts.iter().any(|t| t.text == "PIN" || t.text == "FLT"));
    }

    #[test]
    fn floating_pin_chip_emits_hitbox_distinguishes_states_and_never_overlaps() {
        let theme = ThemeTokens::dark();
        let visitor = TitleBarModel {
            window_id: 42,
            title: "Floating Shell".into(),
            app_id: "term".into(),
            focused: true,
            floating: true,
            float_pinned: false,
            status_badge: Some(("RUN".into(), [0.2, 0.8, 0.5, 1.0])),
            tabs: vec![(42, "shell-1".into(), true), (43, "shell-2".into(), false)],
            ..TitleBarModel::default()
        };
        let parked = TitleBarModel {
            float_pinned: true,
            ..visitor.clone()
        };

        let dl_vis = build_title_bar(&visitor, 520.0, &theme);
        let dl_pin = build_title_bar(&parked, 520.0, &theme);
        assert_all_in_bounds(&dl_vis);
        assert_all_in_bounds(&dl_pin);

        // Pin hit box wins reverse-order hit_test over base drag handle `titlebar:42`.
        let vis_hb = dl_vis
            .hit_boxes
            .iter()
            .find(|h| h.id == "titlebar:pin:42")
            .expect("visitor pin hitbox");
        let (px, py) = center_of(vis_hb.rect);
        assert_eq!(dl_vis.hit_test(px, py), Some("titlebar:pin:42"));

        let pin_hb = dl_pin
            .hit_boxes
            .iter()
            .find(|h| h.id == "titlebar:pin:42")
            .expect("parked pin hitbox");
        let (ppx, ppy) = center_of(pin_hb.rect);
        assert_eq!(dl_pin.hit_test(ppx, ppy), Some("titlebar:pin:42"));

        // Distinct muted visitor (`FLT`) vs accent parked (`PIN`) styling.
        let vis_text = dl_vis.texts.iter().find(|t| t.text == "FLT").unwrap();
        let pin_text = dl_pin.texts.iter().find(|t| t.text == "PIN").unwrap();
        assert_ne!(vis_text.color, pin_text.color);
        assert_eq!(pin_text.color, theme.accent.with_alpha(0.98).0);

        // No overlap with close button, status badge, or tabs.
        let close_hb = dl_vis
            .hit_boxes
            .iter()
            .find(|h| h.id == "close:42")
            .unwrap();
        assert!(!rects_overlap(vis_hb.rect, close_hb.rect));
        assert!(vis_hb.rect[0] + vis_hb.rect[2] <= close_hb.rect[0] + 1e-3);
        for tab_hb in dl_vis.hit_boxes.iter().filter(|h| h.id.starts_with("tab:")) {
            assert!(!rects_overlap(vis_hb.rect, tab_hb.rect));
        }
        let status_rect = dl_vis
            .rects
            .iter()
            .find(|r| r.fill == [0.2, 0.8, 0.5, 0.18])
            .expect("status badge");
        assert!(!rects_overlap(vis_hb.rect, status_rect.rect));
        assert!(status_rect.rect[0] + status_rect.rect[2] <= vis_hb.rect[0] + 1e-3);
    }

    #[test]
    fn floating_pin_chip_omits_gracefully_on_ultra_narrow_titlebars() {
        let theme = ThemeTokens::dark();
        let narrow_float = TitleBarModel {
            window_id: 9,
            title: "Tiny".into(),
            app_id: "term".into(),
            focused: true,
            floating: true,
            float_pinned: true,
            ..TitleBarModel::default()
        };
        for width in [0.0, 20.0, 60.0, 80.0] {
            let dl = build_title_bar(&narrow_float, width, &theme);
            assert_all_in_bounds(&dl);
            assert!(
                !dl.hit_boxes
                    .iter()
                    .any(|h| h.id.starts_with("titlebar:pin:")),
                "width {width} should omit pin chip cleanly"
            );
        }
    }
}
