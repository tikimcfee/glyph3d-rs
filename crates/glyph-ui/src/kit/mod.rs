//! Layer-3 pure-Rust immediate-mode authoring kit (`glyph_ui::kit`).
//!
//! Zero `winit`, zero `wgpu`, and zero `std::time::Instant`. Provides:
//! - [`geom`] geometry helpers & [`z`] semantic depth layers
//! - [`FrameCtx`] / [`BuiltFrame`] and clip-stack-safe [`Canvas`]
//! - Oklab WCAG-AA contrast calibration ([`style`])
//! - First-frame-safe [`Canvas::scroll_box`] and anchor-aware [`ScrollInput`]
//! - Overlap-free [`RowCursor`] & [`WrapRow`]
//! - AltGr/IME-safe [`FocusManager`] & text/numeric input helpers
//! - 12 core widgets + 4 pure-SDF audio/parameter widgets ([`audio_widgets`])
//! - [`GlyphApp`], [`HostCtx`], [`EventSink`], [`PollerControl`], [`DragEvent`], and
//!   [`KitSurface`] bridging directly onto Layer-1 [`crate::AppSurface`].

pub mod app;
pub mod audio_widgets;
pub mod canvas;
pub mod focus;
pub mod frame;
pub mod layout_helpers;
pub mod modal;
pub mod scroll_box;
pub mod settings_modal;
pub mod style;
pub mod table;
pub mod widgets;

#[cfg(test)]
mod tests;

/// Promoted pure geometry & path-fitting helpers shared across `glyph_ui::kit` apps.
pub mod geom {
    use std::borrow::Cow;

    use crate::display_width::{display_width, grapheme_clusters};
    use crate::theme::ThemeTokens;

    pub use crate::draw::{
        clean_color, clean_finite, clip_to_bounds, intersect_rects, rect_contains_pt, safe_border,
        safe_radius, text_y_centered,
    };

    /// Fit a filesystem or config path inside `max_w`, preserving trailing path components
    /// (`…/dir/file`) when truncation is needed so filenames remain recognizable.
    #[must_use]
    pub fn fit_path_tail<'a>(
        path: &'a str,
        max_w: f32,
        font_px: f32,
        theme: &ThemeTokens,
    ) -> Cow<'a, str> {
        if path.is_empty() || !max_w.is_finite() || theme.text_width(path, font_px) <= max_w + 0.01
        {
            return Cow::Borrowed(path);
        }
        let max_cols = theme.cols_in(max_w.max(0.0), font_px);
        if max_cols == 0 {
            return Cow::Borrowed("");
        }
        if max_cols == 1 {
            return Cow::Borrowed("…");
        }

        // Prefer keeping whole trailing `/segment` components after `…`.
        let sep = if path.contains('/') {
            Some('/')
        } else if path.contains('\\') {
            Some('\\')
        } else {
            None
        };
        if let Some(ch) = sep {
            let parts: Vec<&str> = path.split(ch).collect();
            let mut kept_rev: Vec<&str> = Vec::new();
            let mut used_cols = 1usize; // leading '…'
            for &part in parts.iter().rev() {
                if part.is_empty() && kept_rev.is_empty() {
                    continue;
                }
                let add_cols = 1 + display_width(part); // sep + segment
                if used_cols + add_cols <= max_cols {
                    kept_rev.push(part);
                    used_cols += add_cols;
                } else {
                    break;
                }
            }
            if !kept_rev.is_empty() {
                kept_rev.reverse();
                let mut out = String::with_capacity(path.len().min(max_cols * 4));
                out.push('…');
                for seg in kept_rev {
                    out.push(ch);
                    out.push_str(seg);
                }
                return Cow::Owned(out);
            }
        }

        // Fallback: keep trailing grapheme clusters fitting inside `max_cols - 1` columns.
        let clusters: Vec<(&str, usize)> = grapheme_clusters(path).collect();
        let budget = max_cols - 1;
        let mut used = 0usize;
        let mut start_idx = clusters.len();
        for i in (0..clusters.len()).rev() {
            let w = clusters[i].1;
            if used + w > budget {
                break;
            }
            used += w;
            start_idx = i;
        }
        let mut out = String::new();
        out.push('…');
        for &(g, _) in &clusters[start_idx..] {
            out.push_str(g);
        }
        Cow::Owned(out)
    }
}

/// Semantic Z-layer depth constants replacing ad-hoc floating-point layer offsets.
pub mod z {
    // Main workspace layer.
    pub const BG: f32 = 0.00;
    pub const CARD: f32 = 0.04;
    pub const CARD_HEADER: f32 = 0.06;
    pub const CONTROL: f32 = 0.10;
    pub const CONTENT: f32 = 0.14;
    pub const FLOATING: f32 = 0.22;
    pub const SCROLLBAR: f32 = 0.30;

    // Modal / popover overlay layer.
    pub const MODAL_SCRIM: f32 = 0.05;
    pub const MODAL_SHADOW: f32 = 0.10;
    pub const MODAL_CARD: f32 = 0.14;
    pub const MODAL_HEADER: f32 = 0.16;
    pub const MODAL_CONTENT: f32 = 0.20;
    pub const MODAL_SCROLLBAR: f32 = 0.30;
}

pub use crate::surface::KeyMods;
pub use crate::theme::{DesktopThemeBase, ResolvedTheme, ThemePatch, ThemePreference, ThemeState};

pub use app::{
    DragEvent, DragPhase, EventSink, GlyphApp, HostCtx, KitSurface, PollerControl,
    DRAG_THRESHOLD_PX,
};
pub use audio_widgets::{knob_step_from_drag, slider_norm_from_x, waveform_pos_from_x};
pub use canvas::Canvas;
pub use focus::{
    apply_ime_commit, apply_numeric_text_edit, apply_text_edit, translate_text_edit_key,
    FocusManager, FocusTransition, KeyInput, KeyOutcome, LogicalKey, NamedKey, TextEditAction,
};
pub use frame::{BuiltFrame, FrameCtx};
pub use layout_helpers::{RowCursor, WrapRow};
pub use modal::ModalGeom;
pub use scroll_box::{resolve_content_height, ScrollInput, ScrollMetrics, ScrollView};
pub use settings_modal::{
    build_settings_modal, parse_settings_hit, SettingsAction, SettingsChoice, SettingsExtraRow,
    SettingsModalView, ShortcutEntry,
};
pub use style::{
    badge_style, button_style, chip_style, chip_style_tinted, composite_over, ensure_contrast,
    ghost_btn_style, ink_on, pill_width, rich_button_fill, solid_btn_style, subtle_btn_style,
    tinted_btn_style, ButtonTone, PillStyle, SemanticColors, BUTTON_INK_DARK, BUTTON_INK_LIGHT,
    WCAG_AA_TEXT_RATIO,
};
pub use table::{
    ColAlign, ColWidth, ColumnSpec, SolvedColumn, SolvedColumns, DEFAULT_TABLE_COL_GAP_PX,
};
pub use widgets::{
    BannerTone, BarSegment, ChoiceItem, ChoiceStyle, ConfirmOutcome, ConfirmState, ReserveMarker,
};
