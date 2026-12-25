//! Semantic style interning, palette/theme resolution, row style diffing, and compaction for the
//! `mode: "cells"` consumer.

use glyph_vt::Theme;
use std::collections::HashMap;
use term_cells::{
    attrs, rgb, union_col_span, Cell, ColorSpec as CellColorSpec, Screen, SemanticStyle,
    StyleEntry, StyleResolver, CLUSTER_BASE,
};
use termd_client::cells::{cell_attrs, ColorOverrides, ColorSpec, WireStyle, CELLS_CLUSTER_BASE};

// Compile-time contract (C1): `term_cells::attrs` and `CLUSTER_BASE` MUST remain bit-for-bit
// identical to the wire codec's `termd_client::cells::cell_attrs` and `CELLS_CLUSTER_BASE`.
const _: () = {
    assert!(attrs::BOLD == cell_attrs::BOLD);
    assert!(attrs::DIM == cell_attrs::DIM);
    assert!(attrs::ITALIC == cell_attrs::ITALIC);
    assert!(attrs::BLINK == cell_attrs::BLINK);
    assert!(attrs::INVERSE == cell_attrs::INVERSE);
    assert!(attrs::CONCEAL == cell_attrs::CONCEAL);
    assert!(attrs::STRIKE == cell_attrs::STRIKE);
    assert!(attrs::OVERLINE == cell_attrs::OVERLINE);
    assert!(attrs::UNDERLINE_SHIFT == cell_attrs::UNDERLINE_SHIFT);
    assert!(attrs::UNDERLINE_MASK == cell_attrs::UNDERLINE_MASK);
    assert!(attrs::UNDERLINE_COLOR == cell_attrs::UNDERLINE_COLOR);
    assert!(attrs::UNDERLINE_NONE == cell_attrs::UNDERLINE_NONE);
    assert!(attrs::UNDERLINE_SINGLE == cell_attrs::UNDERLINE_SINGLE);
    assert!(attrs::UNDERLINE_DOUBLE == cell_attrs::UNDERLINE_DOUBLE);
    assert!(attrs::UNDERLINE_CURLY == cell_attrs::UNDERLINE_CURLY);
    assert!(attrs::UNDERLINE_DOTTED == cell_attrs::UNDERLINE_DOTTED);
    assert!(attrs::UNDERLINE_DASHED == cell_attrs::UNDERLINE_DASHED);
    assert!(CLUSTER_BASE == CELLS_CLUSTER_BASE);
};

/// Style table size at which unused styles are compacted on deltas.
pub(super) const STYLE_COMPACT_MIN: usize = 4096;

/// `pack_rgb(unpack_rgb(c))`: the color with alpha forced opaque.
const fn opaque(c: u32) -> u32 {
    c | 0xff00_0000
}

#[inline]
const fn wire_color_to_cell(spec: ColorSpec) -> CellColorSpec {
    match spec {
        ColorSpec::Default => CellColorSpec::Default,
        ColorSpec::Palette(i) => CellColorSpec::Palette(i),
        ColorSpec::Rgb(r, g, b) => CellColorSpec::Rgb(r, g, b),
    }
}

#[inline]
pub(super) const fn wire_style_to_semantic(s: &WireStyle) -> SemanticStyle {
    let has_ul = attrs::underline(s.attrs) != attrs::UNDERLINE_NONE;
    let ul = if has_ul {
        wire_color_to_cell(s.ul)
    } else {
        CellColorSpec::Default
    };
    let mut cell_attrs = s.attrs & !attrs::UNDERLINE_COLOR;
    if has_ul && !matches!(ul, CellColorSpec::Default) {
        cell_attrs |= attrs::UNDERLINE_COLOR;
    }
    SemanticStyle {
        fg: wire_color_to_cell(s.fg),
        bg: wire_color_to_cell(s.bg),
        ul,
        attrs: cell_attrs,
    }
}

pub(super) fn build_resolver(
    theme: &Theme,
    overrides: &ColorOverrides,
    reverse_video: bool,
) -> StyleResolver {
    let mut palette = StyleResolver::base_palette_from_ansi16(&theme.palette);
    for p in &overrides.palette {
        palette[usize::from(p.idx)] = rgb(p.r, p.g, p.b);
    }
    let fg = match overrides.fg {
        ColorSpec::Rgb(r, g, b) => rgb(r, g, b),
        _ => opaque(theme.fg),
    };
    let bg = match overrides.bg {
        ColorSpec::Rgb(r, g, b) => rgb(r, g, b),
        _ => opaque(theme.bg),
    };
    let (panel_fg, panel_bg) = if reverse_video { (bg, fg) } else { (fg, bg) };
    let cursor_color = match overrides.cursor {
        ColorSpec::Rgb(r, g, b) => rgb(r, g, b),
        _ if theme.cursor >> 24 != 0 => opaque(theme.cursor),
        _ => 0,
    };
    StyleResolver {
        palette,
        panel_fg,
        panel_bg,
        cursor_color,
        bold_is_bright: theme.bold_is_bright,
    }
}

#[inline]
fn style_resolved_eq(a: StyleEntry, b: StyleEntry) -> bool {
    a.fg == b.fg && a.bg == b.bg && a.ul == b.ul && a.attrs == b.attrs
}

#[inline]
fn style_at(styles: &[StyleEntry], idx: u16, fallback_fg: u32) -> StyleEntry {
    styles
        .get(usize::from(idx))
        .copied()
        .unwrap_or_else(|| StyleEntry::blank(fallback_fg))
}

/// Resolved style palette paired with its panel fallback foreground for cross-table row diffs.
#[derive(Clone, Copy)]
pub(super) struct ResolvedPalette<'a> {
    pub(super) styles: &'a [StyleEntry],
    pub(super) default_fg: u32,
}

pub(super) fn diff_row_span_resolved(
    next: &[Cell],
    prev: &[Cell],
    next_palette: ResolvedPalette<'_>,
    prev_palette: ResolvedPalette<'_>,
    next_wrapped: bool,
    prev_wrapped: bool,
) -> (u16, u16) {
    let cols = next.len();
    debug_assert_eq!(cols, prev.len());
    let differs = |x: usize| -> bool {
        let a = next[x];
        let b = prev[x];
        a != b
            || !style_resolved_eq(
                style_at(next_palette.styles, a.style, next_palette.default_fg),
                style_at(prev_palette.styles, b.style, prev_palette.default_fg),
            )
    };
    let mut span = (0u16, 0u16);
    if let Some(lo) = (0..cols).find(|&x| differs(x)) {
        let hi_inclusive = (lo..cols).rev().find(|&x| differs(x)).unwrap_or(lo);
        let mut hi = hi_inclusive + 1;
        if hi < cols && (next[hi_inclusive].width == 2 || prev[hi_inclusive].width == 2) {
            hi += 1;
        }
        span = (lo as u16, hi as u16);
    }
    if next_wrapped != prev_wrapped && cols > 0 {
        span = union_col_span(span, ((cols - 1) as u16, cols as u16));
    }
    span
}

/// Reusable scratch buffers for in-place style re-resolution and full-frame style diffs.
#[derive(Default)]
pub(super) struct StyleScratch {
    pub(super) old_styles: Vec<StyleEntry>,
    pub(super) style_changed: Vec<bool>,
}

/// Interning map and generation tracker synchronizing semantic wire styles with
/// [`Screen::styles`].
pub(super) struct StyleTable {
    /// Interned [`SemanticStyle`] -> index into [`Screen::styles`] (`0` is always `BLANK`).
    ids: HashMap<SemanticStyle, u16>,
    /// `(screen.styles_gen, screen.styles.len())` as this consumer last left them.
    last_gen: u64,
    last_len: usize,
    /// True whenever `resolver` changed since `screen.styles` was last resolved for it
    /// (for example, `re_resolve_theme` called while `!self.mirrors(screen)` during a resync).
    resolver_dirty: bool,
    pub(super) compact_min: usize,
}

impl StyleTable {
    pub(super) fn new() -> Self {
        let mut ids = HashMap::new();
        ids.insert(SemanticStyle::BLANK, 0);
        Self {
            ids,
            last_gen: 0,
            last_len: 0,
            resolver_dirty: true,
            compact_min: STYLE_COMPACT_MIN,
        }
    }

    pub(super) fn reset(&mut self) {
        self.ids.clear();
        self.ids.insert(SemanticStyle::BLANK, 0);
        self.last_gen = 0;
        self.last_len = 0;
        self.resolver_dirty = true;
    }

    pub(super) fn mark_resolver_dirty(&mut self) {
        self.resolver_dirty = true;
    }

    pub(super) fn clear_resolver_dirty(&mut self) {
        self.resolver_dirty = false;
    }

    pub(super) fn is_resolver_dirty(&self) -> bool {
        self.resolver_dirty
    }

    pub(super) fn record_screen_sync(&mut self, screen: &Screen) {
        self.last_gen = screen.styles_gen;
        self.last_len = screen.styles.len();
    }

    pub(super) fn reset_screen_table(&mut self, resolver: &StyleResolver, screen: &mut Screen) {
        screen.styles.clear();
        screen.styles.push(resolver.resolve(SemanticStyle::BLANK));
        screen.styles_gen = screen.styles_gen.wrapping_add(1);
        self.ids.clear();
        self.ids.insert(SemanticStyle::BLANK, 0);
    }

    #[inline]
    pub(super) fn intern(
        &mut self,
        resolver: &StyleResolver,
        semantic: SemanticStyle,
        screen: &mut Screen,
    ) -> u16 {
        if semantic == SemanticStyle::BLANK {
            return 0;
        }
        if let Some(&idx) = self.ids.get(&semantic) {
            return idx;
        }
        if screen.styles.len() >= usize::from(u16::MAX) {
            return 0;
        }
        let idx = screen.styles.len() as u16;
        screen.styles.push(resolver.resolve(semantic));
        screen.styles_gen = screen.styles_gen.wrapping_add(1);
        self.ids.insert(semantic, idx);
        idx
    }

    /// Rebuilds the style interning map from `screen.styles` when someone else (`Screen::new`,
    /// `glyph-vt`, `clear_screen_cells`) rewrote `screen.styles`. Returns `true` if `screen.styles`
    /// changed externally since this consumer last wrote it.
    pub(super) fn adopt(&mut self, resolver: &StyleResolver, screen: &mut Screen) -> bool {
        if screen.styles.is_empty() || screen.styles[0].semantic != SemanticStyle::BLANK {
            self.reset_screen_table(resolver, screen);
            self.last_gen = screen.styles_gen;
            self.last_len = 1;
            return true;
        }
        if screen.styles_gen == self.last_gen
            && screen.styles.len() == self.last_len
            && self.ids.contains_key(&SemanticStyle::BLANK)
        {
            return false;
        }
        self.ids.clear();
        for (i, entry) in screen.styles.iter().enumerate() {
            self.ids.entry(entry.semantic).or_insert(i as u16);
        }
        self.last_gen = screen.styles_gen;
        self.last_len = screen.styles.len();
        true
    }

    /// Re-resolves every entry in `screen.styles` in place from its stored semantic fields in
    /// `O(styles.len())`, bumps `screen.styles_gen` when any resolved entry changed, and touches
    /// every row containing a cell whose resolved style changed (recording exact column spans in
    /// `rewritten`).
    pub(super) fn re_resolve_screen(
        &mut self,
        dims: (u16, u16),
        resolver: &StyleResolver,
        screen: &mut Screen,
        rewritten: &mut [(u16, u16)],
        scratch: &mut StyleScratch,
    ) {
        let (cols, rows) = dims;
        scratch.old_styles.clear();
        scratch.old_styles.extend_from_slice(&screen.styles);
        resolver.resolve_styles(&mut screen.styles);

        let mut any_style_changed = false;
        scratch.style_changed.clear();
        scratch.style_changed.reserve(screen.styles.len());
        for (old, new) in scratch.old_styles.iter().zip(screen.styles.iter()) {
            let changed = !style_resolved_eq(*old, *new);
            scratch.style_changed.push(changed);
            any_style_changed |= changed;
        }
        if !any_style_changed {
            return;
        }
        screen.styles_gen = screen.styles_gen.wrapping_add(1);

        let cols = usize::from(cols);
        for r in 0..rows {
            let row = screen.row(r);
            let changed_at = |x: usize| -> bool {
                scratch
                    .style_changed
                    .get(usize::from(row[x].style))
                    .copied()
                    .unwrap_or(false)
            };
            if let Some(lo) = (0..cols).find(|&x| changed_at(x)) {
                let hi_inc = (lo..cols).rev().find(|&x| changed_at(x)).unwrap_or(lo);
                let mut hi = hi_inc + 1;
                if hi < cols && row[hi_inc].width == 2 {
                    hi += 1;
                }
                screen.touch_row(r);
                let slot = &mut rewritten[usize::from(r)];
                *slot = union_col_span(*slot, (lo as u16, hi as u16));
            }
        }
    }

    /// Compacts unreferenced entries out of `screen.styles`, keeping index `0`
    /// (`SemanticStyle::BLANK`), bumping `screen.styles_gen`, remapping `screen.cells` in place,
    /// and touching / recording rewrites on every row whose cell style index moved.
    pub(super) fn compact(
        &mut self,
        dims: (u16, u16),
        screen: &mut Screen,
        mut rewritten: Option<&mut [(u16, u16)]>,
        force: bool,
    ) {
        let (cols, rows) = dims;
        let n = screen.styles.len();
        if n <= 1 {
            return;
        }
        let mut remap = vec![u16::MAX; n];
        remap[0] = 0;
        let mut live = 1usize;
        for cell in &screen.cells {
            let idx = usize::from(cell.style);
            if idx < n && remap[idx] == u16::MAX {
                remap[idx] = 0;
                live += 1;
            }
        }
        if live == n || (!force && n <= live.saturating_mul(2)) {
            return;
        }
        let mut next_styles = Vec::with_capacity(live);
        next_styles.push(screen.styles[0]);
        for (i, slot) in remap.iter_mut().enumerate().skip(1) {
            if *slot == 0 {
                *slot = next_styles.len() as u16;
                next_styles.push(screen.styles[i]);
            }
        }
        screen.styles = next_styles;
        screen.styles_gen = screen.styles_gen.wrapping_add(1);
        self.ids.clear();
        for (i, entry) in screen.styles.iter().enumerate() {
            self.ids.entry(entry.semantic).or_insert(i as u16);
        }
        self.last_gen = screen.styles_gen;
        self.last_len = screen.styles.len();

        let cols = usize::from(cols);
        for r in 0..rows {
            let base = usize::from(r) * cols;
            let row = &mut screen.cells[base..base + cols];
            let mut min_x: Option<usize> = None;
            let mut max_x = 0usize;
            for (x, cell) in row.iter_mut().enumerate() {
                let idx = usize::from(cell.style);
                let mapped = if idx < n { remap[idx] } else { 0 };
                let mapped = if mapped == u16::MAX { 0 } else { mapped };
                if cell.style != mapped {
                    cell.style = mapped;
                    if min_x.is_none() {
                        min_x = Some(x);
                    }
                    max_x = x;
                }
            }
            if let Some(lo) = min_x {
                let mut hi = max_x + 1;
                if hi < cols && screen.cells[base + max_x].width == 2 {
                    hi += 1;
                }
                screen.touch_row(r);
                if let Some(rw) = rewritten.as_deref_mut() {
                    let slot = &mut rw[usize::from(r)];
                    *slot = union_col_span(*slot, (lo as u16, hi as u16));
                }
            }
        }
    }
}
