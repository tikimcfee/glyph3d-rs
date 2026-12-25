//! Protocol 1.11 `CELLS` (`0x86`) consumer: the style-indexed cell consumer behind a
//! `mode: "cells"` session.
//!
//! `g3d-termd` owns VT parsing; a cells subscription receives its visible grid as `CELLS`
//! frames carrying *semantic* colors (theme default, palette index, or RGB) and style bits.
//! [`CellsState`] writes compact 8-byte [`Cell`]s and [`StyleEntry`] palettes directly into
//! [`Screen`], storing each style's [`SemanticStyle`] alongside its resolved sRGB colours so a
//! local [`Theme`] switch, `bold_is_bright`, an OSC 4/10/11/12 override change (`HAS_COLORS`) or
//! DECSCNM (`REVERSE_VIDEO`) re-resolves [`Screen::styles`] in place in `O(styles.len())` at
//! zero round trips.
//!
//! Resolution is cell-for-cell `glyph-vt`'s (both share [`term_cells::StyleResolver`]):
//! - the 256-color palette is the theme's 16 colors, the xterm 6×6×6 cube and the gray ramp,
//!   overlaid by the program's OSC 4 entries;
//! - panel fg/bg are the OSC 10/11 overrides or the theme's, swapped under DECSCNM;
//! - `fg` Default → panel fg, palette `0..8` brightened under bold when `bold_is_bright`;
//!   `bg` Default → `0` (no fill); `ul` only under an active underline with a named color;
//! - INVERSE swaps after that, CONCEAL blanks the content, a wide tail copies its head's style;
//! - blank and omitted cells are [`Cell::BLANK`] (`style = 0`, `SemanticStyle::BLANK`).
//!
//! Ordering and recovery: deltas must carry `frame_id == last + 1` at the screen's size. A gap,
//! a size mismatch or an undecodable payload logs loudly and asks for exactly one `Op::Repaint`
//! ([`CellsStep::RequestRepaint`]); deltas are then dropped until the next `FULL` frame.

use crate::session::ScreenFillDelta;
use glyph_vt::Theme;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;
use term_cells::{
    attrs, diff_row_span, rgb, union_col_span, Cell, ColorSpec as CellColorSpec, Cursor,
    CursorShape, LinkSpan, Screen, SemanticStyle, StyleEntry, StyleResolver, CLUSTER_BASE,
};
use termd_client::cells::{
    cell_attrs, decode_cells, CellsFrame, ColorOverrides, ColorSpec, ScrollShift, WireCursorShape,
    WireStyle, CELLS_CLUSTER_BASE,
};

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

/// Most multi-codepoint clusters interned into [`Screen::clusters`] (`glyph-vt`'s limit); past
/// it a cluster falls back to its first scalar, as `glyph-vt` does.
const CLUSTER_LIMIT: usize = 65_536;
/// Interned clusters below this count are never compacted.
const CLUSTER_COMPACT_MIN: usize = 4096;
/// Style table size at which unused styles are compacted on deltas.
const STYLE_COMPACT_MIN: usize = 4096;
/// Maximum total grid cells accepted by the viewer mirror (2 Mi cells, matching the 16 MiB
/// wire frame ceiling at 8 B/cell; bounds untrusted 52-byte `4096x4096` FULL allocation bombs).
const MAX_VIEWER_CELLS: usize = 2 * 1024 * 1024;

/// Hash-bucket index over an external `Vec<String>` that eliminates double `String` allocations
/// when interning grapheme clusters or hyperlink URIs.
#[derive(Default)]
struct StrIndex {
    hasher: RandomState,
    primary: HashMap<u64, u32>,
    collisions: Vec<(u64, u32)>,
}

impl StrIndex {
    #[inline]
    fn hash_str(&self, s: &str) -> u64 {
        self.hasher.hash_one(s)
    }

    #[inline]
    fn get_with_hash(&self, table: &[String], hash: u64, s: &str) -> Option<u32> {
        let &first = self.primary.get(&hash)?;
        if table.get(first as usize).is_some_and(|t| t == s) {
            return Some(first);
        }
        for &(h, idx) in &self.collisions {
            if h == hash && table.get(idx as usize).is_some_and(|t| t == s) {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    fn insert_hash(&mut self, hash: u64, idx: u32) {
        if let std::collections::hash_map::Entry::Vacant(v) = self.primary.entry(hash) {
            v.insert(idx);
        } else {
            self.collisions.push((hash, idx));
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.primary.len() + self.collisions.len()
    }

    fn clear(&mut self) {
        self.primary.clear();
        self.collisions.clear();
    }

    fn rebuild(&mut self, table: &[String]) {
        self.clear();
        for (i, text) in table.iter().enumerate() {
            let h = self.hash_str(text);
            if self.get_with_hash(table, h, text).is_none() {
                self.insert_hash(h, i as u32);
            }
        }
    }
}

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
const fn wire_style_to_semantic(s: &WireStyle) -> SemanticStyle {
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

fn build_resolver(theme: &Theme, overrides: &ColorOverrides, reverse_video: bool) -> StyleResolver {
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

#[inline]
fn intern_style(
    styles: &mut Vec<StyleEntry>,
    styles_gen: &mut u64,
    style_ids: &mut HashMap<SemanticStyle, u16>,
    resolver: &StyleResolver,
    semantic: SemanticStyle,
) -> u16 {
    if semantic == SemanticStyle::BLANK {
        return 0;
    }
    if let Some(&idx) = style_ids.get(&semantic) {
        return idx;
    }
    if styles.len() >= usize::from(u16::MAX) {
        return 0;
    }
    let idx = styles.len() as u16;
    styles.push(resolver.resolve(semantic));
    *styles_gen = styles_gen.wrapping_add(1);
    style_ids.insert(semantic, idx);
    idx
}

#[expect(
    clippy::too_many_arguments,
    reason = "compares next vs prev row across differing style tables"
)]
fn diff_row_span_resolved(
    next: &[Cell],
    prev: &[Cell],
    new_styles: &[StyleEntry],
    old_styles: &[StyleEntry],
    new_fg: u32,
    old_fg: u32,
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
                style_at(new_styles, a.style, new_fg),
                style_at(old_styles, b.style, old_fg),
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

/// What one received `CELLS` payload did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CellsStep {
    /// The frame was applied to the mirror and the screen.
    Applied(Applied),
    /// Dropped: a delta while a resync or lag recovery is pending.
    Dropped,
    /// Out of order or malformed: the caller sends one `Op::Repaint`.
    RequestRepaint,
    /// Persistent decode or ceiling failure (second+ consecutive error): caller surfaces a
    /// visible error state without issuing a repaint storm.
    DecodeFailed(String),
}

/// Summary of an applied frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Applied {
    pub(crate) full: bool,
    pub(crate) view: bool,
    pub(crate) seq: u64,
    pub(crate) sync_active: bool,
    /// The screen's cells, cursor, colors or links changed.
    pub(crate) changed: bool,
    pub(crate) fill: ScreenFillDelta,
}

/// The per-session style-indexed `mode: "cells"` consumer (single writer: the session worker
/// thread). Writes 8 B [`Cell`]s and [`StyleEntry`] palettes directly into [`Screen`].
pub(crate) struct CellsState {
    cols: u16,
    rows: u16,
    color_overrides: ColorOverrides,
    reverse_video: bool,
    pub(crate) last_frame_id: Option<u64>,
    /// `seq` of the last live frame counted into `bytes_parsed`.
    pub(crate) last_cells_seq: Option<u64>,
    pub(crate) sync_active: bool,
    pub(crate) awaiting_resync: bool,
    /// Set on `Event::Lagged`: daemon guarantees `EVENT state` -> `CELLS (FULL)` without any
    /// client `Op::Repaint`, so stray pre-resync deltas drop quietly and the `FULL` is a
    /// lifecycle resync boundary.
    lag_resync_pending: bool,
    /// Consecutive decode/ceiling failures since the last successfully applied frame.
    consecutive_decode_failures: u32,
    theme: Theme,
    resolver: StyleResolver,
    /// Interned [`SemanticStyle`] → index into [`Screen::styles`] (`0` is always `BLANK`).
    style_ids: HashMap<SemanticStyle, u16>,
    /// `(screen.styles_gen, screen.styles.len())` as this consumer last left them.
    styles_gen: u64,
    styles_len: usize,
    /// True whenever `self.resolver` changed since `screen.styles` was last resolved for it
    /// (for example, `re_resolve_theme` called while `!self.mirrors(screen)` during a resync).
    styles_resolver_dirty: bool,
    style_compact_min: usize,
    /// Hash-bucket index over [`Screen::clusters`] (no duplicated `String` keys).
    cluster_ids: StrIndex,
    /// `screen.clusters.len()` as this consumer last left it; any other length means someone else
    /// (`glyph-vt`, a disconnect clear) rewrote the list and the interning map is stale.
    clusters_len: usize,
    /// True once any cluster-bearing cell has been overwritten or scrolled off since the last
    /// compaction scan, so dead clusters can be reclaimed even without new clusters arriving.
    clusters_dropped: bool,
    cluster_limit: usize,
    cluster_compact_min: usize,
    /// Hash-bucket index over [`Screen::hyperlinks`] (no duplicated `String` keys).
    hyperlink_ids: StrIndex,
    /// `screen.hyperlinks.len()` as this consumer last left it.
    hyperlinks_len: usize,
    row_scratch: Vec<Cell>,
    rewritten_scratch: Vec<(u16, u16)>,
    old_styles_scratch: Vec<StyleEntry>,
    style_changed_scratch: Vec<bool>,
    wire_style_map_scratch: Vec<Option<u16>>,
    cluster_map_scratch: Vec<Option<u32>>,
}

impl CellsState {
    pub(crate) fn new(theme: &Theme) -> Self {
        let color_overrides = ColorOverrides::default();
        let mut style_ids = HashMap::new();
        style_ids.insert(SemanticStyle::BLANK, 0);
        Self {
            cols: 0,
            rows: 0,
            resolver: build_resolver(theme, &color_overrides, false),
            color_overrides,
            reverse_video: false,
            last_frame_id: None,
            last_cells_seq: None,
            sync_active: false,
            awaiting_resync: false,
            lag_resync_pending: false,
            consecutive_decode_failures: 0,
            theme: theme.clone(),
            style_ids,
            styles_gen: 0,
            styles_len: 0,
            styles_resolver_dirty: true,
            style_compact_min: STYLE_COMPACT_MIN,
            cluster_ids: StrIndex::default(),
            clusters_len: 0,
            clusters_dropped: false,
            cluster_limit: CLUSTER_LIMIT,
            cluster_compact_min: CLUSTER_COMPACT_MIN,
            hyperlink_ids: StrIndex::default(),
            hyperlinks_len: 0,
            row_scratch: Vec::new(),
            rewritten_scratch: Vec::new(),
            old_styles_scratch: Vec::new(),
            style_changed_scratch: Vec::new(),
            wire_style_map_scratch: Vec::new(),
            cluster_map_scratch: Vec::new(),
        }
    }

    /// Forgets the stream position and interning caches (leaving `Live`, or falling back to raw):
    /// the next frame must be a `FULL`.
    pub(crate) fn reset(&mut self) {
        self.cols = 0;
        self.rows = 0;
        self.color_overrides = ColorOverrides::default();
        self.reverse_video = false;
        self.resolver = build_resolver(&self.theme, &self.color_overrides, false);
        self.last_frame_id = None;
        self.last_cells_seq = None;
        self.sync_active = false;
        self.awaiting_resync = false;
        self.lag_resync_pending = false;
        self.consecutive_decode_failures = 0;
        self.style_ids.clear();
        self.style_ids.insert(SemanticStyle::BLANK, 0);
        self.styles_gen = 0;
        self.styles_len = 0;
        self.styles_resolver_dirty = true;
        self.cluster_ids.clear();
        self.clusters_len = 0;
        self.clusters_dropped = false;
        self.hyperlink_ids.clear();
        self.hyperlinks_len = 0;
    }

    /// Marks the stream as awaiting the daemon's post-lag `CELLS (FULL)` resync frame.
    /// Does not request an `Op::Repaint` because `g3d-termd` already queues `EVENT state`
    /// followed by `CELLS (FULL)` after `EVENT lagged`.
    pub(crate) fn on_lagged(&mut self) {
        self.last_frame_id = None;
        self.lag_resync_pending = true;
    }

    /// Frames of this stream were dropped before they got here (the session's inbox
    /// overflowed): no delta follows what the mirror holds, so every one is dropped until a
    /// `FULL` arrives. The session thread asks for that `FULL` itself (its `Gap`), because the
    /// one already asked for may be among the frames that were dropped.
    pub(crate) fn on_frames_dropped(&mut self) {
        self.last_frame_id = None;
        self.awaiting_resync = true;
        // A lag's own resync `FULL` may be among them, so it is no longer waited for as one the
        // daemon sends unasked: left set, it would drop every delta for good once the session
        // thread stopped asking.
        self.lag_resync_pending = false;
    }

    /// Clears `awaiting_resync` when the requested `Op::Repaint` failed (e.g. timeout or
    /// refusal), so the next out-of-order delta can retry instead of latching frozen forever.
    pub(crate) fn on_repaint_failed(&mut self) {
        self.awaiting_resync = false;
    }

    /// Decodes one payload and enforces the viewer cell-count ceiling. The first failure logs
    /// loudly and yields [`CellsStep::RequestRepaint`]; persistent consecutive failures return
    /// [`CellsStep::DecodeFailed`] so the caller surfaces a visible error without a repaint storm.
    pub(crate) fn decode(&mut self, id: &str, payload: &[u8]) -> Result<CellsFrame, CellsStep> {
        let err_msg = match decode_cells(payload) {
            Ok(frame) => {
                let total_cells = usize::from(frame.header.cols) * usize::from(frame.header.rows);
                if total_cells <= MAX_VIEWER_CELLS {
                    return Ok(frame);
                }
                format!(
                    "CELLS grid {}x{} ({total_cells} cells) exceeds viewer limit ({MAX_VIEWER_CELLS})",
                    frame.header.cols, frame.header.rows
                )
            }
            Err(err) => err.to_string(),
        };
        self.consecutive_decode_failures = self.consecutive_decode_failures.saturating_add(1);
        if self.consecutive_decode_failures == 1 {
            loud(&format!(
                "terminal {id}: malformed CELLS frame ({} B): {err_msg}; resyncing with a repaint",
                payload.len()
            ));
            return Err(self.request_resync());
        }
        if self.consecutive_decode_failures == 2 {
            loud(&format!(
                "terminal {id}: persistent CELLS decode failure ({} B): {err_msg}",
                payload.len()
            ));
        }
        self.awaiting_resync = true;
        Err(CellsStep::DecodeFailed(err_msg))
    }

    fn request_resync(&mut self) -> CellsStep {
        if self.awaiting_resync {
            CellsStep::Dropped
        } else {
            self.awaiting_resync = true;
            CellsStep::RequestRepaint
        }
    }

    /// Applies a decoded frame to the mirror and to `screen`.
    pub(crate) fn apply(&mut self, id: &str, frame: CellsFrame, screen: &mut Screen) -> CellsStep {
        let h = frame.header;
        if !h.is_full() {
            if self.awaiting_resync || self.lag_resync_pending {
                return CellsStep::Dropped;
            }
            let expected = self.last_frame_id.map(|f| f.wrapping_add(1));
            let dims_ok = (h.cols, h.rows) == (self.cols, self.rows)
                && (screen.cols, screen.rows) == (self.cols, self.rows);
            if expected != Some(h.frame_id) || !dims_ok {
                loud(&format!(
                    "terminal {id}: CELLS delta frame_id {} at {}x{} does not follow {:?} at \
                     {}x{}; dropping it and resyncing with a repaint",
                    h.frame_id, h.cols, h.rows, self.last_frame_id, self.cols, self.rows
                ));
                return self.request_resync();
            }
        }
        self.awaiting_resync = false;
        self.lag_resync_pending = false;
        self.consecutive_decode_failures = 0;
        self.last_frame_id = Some(h.frame_id);
        self.sync_active = h.is_sync_active();
        let gen0 = screen.generation;
        let fill = if h.is_full() {
            self.apply_full(&frame, screen)
        } else {
            self.apply_delta(&frame, screen)
        };
        let cursor = Cursor {
            col: h.cursor_col,
            row: h.cursor_row,
            visible: h.cursor_visible() && !h.is_view(),
            shape: match h.cursor_shape() {
                Some(WireCursorShape::Bar) => CursorShape::Bar,
                Some(WireCursorShape::Underline) => CursorShape::Underline,
                Some(WireCursorShape::BlockHollow) => CursorShape::BlockHollow,
                _ => CursorShape::Block,
            },
            blink: h.cursor_blink(),
            wide_tail: h.cursor_wide_tail(),
        };
        let mut meta_changed = self.store_defaults(screen);
        if screen.cursor != cursor {
            screen.cursor = cursor;
            meta_changed = true;
        }
        if meta_changed && screen.generation == gen0 {
            screen.generation += 1;
        }
        self.clusters_len = screen.clusters.len();
        self.hyperlinks_len = screen.hyperlinks.len();
        self.styles_gen = screen.styles_gen;
        self.styles_len = screen.styles.len();
        CellsStep::Applied(Applied {
            full: h.is_full(),
            view: h.is_view(),
            seq: h.seq,
            sync_active: h.is_sync_active(),
            changed: screen.generation != gen0,
            fill,
        })
    }

    /// Re-resolves [`Screen::styles`] in place under `theme` in `O(styles.len())` (0 RTT).
    /// Returns the fill delta when any cell's resolved style or default color changed.
    pub(crate) fn re_resolve_theme(
        &mut self,
        theme: &Theme,
        screen: &mut Screen,
    ) -> Option<ScreenFillDelta> {
        self.theme = theme.clone();
        let next = build_resolver(&self.theme, &self.color_overrides, self.reverse_video);
        if next == self.resolver {
            return None;
        }
        self.resolver = next;
        self.styles_resolver_dirty = true;
        if !self.mirrors(screen) {
            return None;
        }
        self.adopt_styles(screen);
        let gen0 = screen.generation;
        let mut rewritten = std::mem::take(&mut self.rewritten_scratch);
        rewritten.clear();
        rewritten.resize(usize::from(self.rows), (0u16, 0u16));
        self.re_resolve_screen_styles(screen, &mut rewritten);
        self.styles_resolver_dirty = false;
        if self.store_defaults(screen) && screen.generation == gen0 {
            screen.generation += 1;
        }
        self.styles_gen = screen.styles_gen;
        self.styles_len = screen.styles.len();
        let rewritten_cols = trimmed_rewritten_vec(&rewritten);
        self.rewritten_scratch = rewritten;
        (screen.generation != gen0).then(|| ScreenFillDelta {
            rewritten_cols,
            ..ScreenFillDelta::default()
        })
    }

    fn mirrors(&self, screen: &Screen) -> bool {
        self.last_frame_id.is_some()
            && self.cols == screen.cols
            && self.rows == screen.rows
            && screen.cells.len() == usize::from(self.cols) * usize::from(self.rows)
    }

    fn store_defaults(&self, screen: &mut Screen) -> bool {
        let mut changed = false;
        if screen.default_fg != self.resolver.panel_fg {
            screen.default_fg = self.resolver.panel_fg;
            changed = true;
        }
        if screen.default_bg != self.resolver.panel_bg {
            screen.default_bg = self.resolver.panel_bg;
            changed = true;
        }
        if screen.cursor_color != self.resolver.cursor_color {
            screen.cursor_color = self.resolver.cursor_color;
            changed = true;
        }
        changed
    }

    /// Sets the override/DECSCNM state from a frame; true when the resolver changed.
    fn set_colors(&mut self, colors: Option<&ColorOverrides>, full: bool, reverse: bool) -> bool {
        match colors {
            Some(c) => self.color_overrides.clone_from(c),
            None if full => self.color_overrides = ColorOverrides::default(),
            None => {}
        }
        self.reverse_video = reverse;
        let next = build_resolver(&self.theme, &self.color_overrides, self.reverse_video);
        if next == self.resolver {
            false
        } else {
            self.resolver = next;
            self.styles_resolver_dirty = true;
            true
        }
    }

    /// Re-resolves every entry in `screen.styles` in place from its stored semantic fields in
    /// `O(styles.len())`, bumps `screen.styles_gen` when any resolved entry changed, and touches
    /// every row containing a cell whose resolved style changed (recording exact column spans in
    /// `rewritten`).
    fn re_resolve_screen_styles(&mut self, screen: &mut Screen, rewritten: &mut [(u16, u16)]) {
        self.old_styles_scratch.clear();
        self.old_styles_scratch.extend_from_slice(&screen.styles);
        self.resolver.resolve_styles(&mut screen.styles);

        let mut any_style_changed = false;
        self.style_changed_scratch.clear();
        self.style_changed_scratch.reserve(screen.styles.len());
        for (old, new) in self.old_styles_scratch.iter().zip(screen.styles.iter()) {
            let changed = !style_resolved_eq(*old, *new);
            self.style_changed_scratch.push(changed);
            any_style_changed |= changed;
        }
        if !any_style_changed {
            return;
        }
        screen.styles_gen = screen.styles_gen.wrapping_add(1);

        let cols = usize::from(self.cols);
        for r in 0..self.rows {
            let row = screen.row(r);
            let changed_at = |x: usize| -> bool {
                self.style_changed_scratch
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

    fn apply_full(&mut self, frame: &CellsFrame, screen: &mut Screen) -> ScreenFillDelta {
        let h = &frame.header;
        let (cols, rows) = (h.cols, h.rows);
        let resized = screen.cols != cols || screen.rows != rows;
        let clear_clusters = resized
            || screen.clusters.len() > self.cluster_compact_min
            || screen.clusters.len().saturating_add(frame.clusters.len()) > self.cluster_limit;
        if resized {
            screen.resize(cols, rows);
        }
        if clear_clusters {
            if !resized && !screen.clusters.is_empty() {
                // Invalidate cluster-bearing cells in `screen.cells` before clearing the cluster
                // table so `diff_row_span` never treats a newly interned cluster at the same
                // index as unchanged.
                for cell in &mut screen.cells {
                    if cell.content >= CLUSTER_BASE {
                        cell.content = u32::MAX;
                    }
                }
            }
            screen.clusters.clear();
            self.cluster_ids.clear();
            self.clusters_len = 0;
            self.clusters_dropped = false;
        } else if !screen.clusters.is_empty() {
            self.clusters_dropped = true;
        }
        self.adopt_clusters(screen);
        self.cols = cols;
        self.rows = rows;
        let old_default_fg = screen.default_fg;
        let recolor = self.set_colors(frame.colors.as_ref(), true, h.is_reverse_video());

        self.wire_style_map_scratch.clear();
        self.wire_style_map_scratch.resize(frame.styles.len(), None);
        self.cluster_map_scratch.clear();
        self.cluster_map_scratch.resize(frame.clusters.len(), None);

        let mut rewritten = std::mem::take(&mut self.rewritten_scratch);
        rewritten.clear();
        rewritten.resize(usize::from(rows), (0u16, 0u16));

        if resized {
            // `screen.resize` already blanked `screen.cells`, cleared `wrapped`, and stamped every
            // `row_gen`; start a fresh compact style table and write dirty rows directly.
            screen.styles.clear();
            screen
                .styles
                .push(self.resolver.resolve(SemanticStyle::BLANK));
            screen.styles_gen = screen.styles_gen.wrapping_add(1);
            self.style_ids.clear();
            self.style_ids.insert(SemanticStyle::BLANK, 0);
            self.styles_resolver_dirty = false;

            for row in &frame.rows {
                self.decode_wire_row(row, frame, screen);
                screen.row_mut(row.row_y).copy_from_slice(&self.row_scratch);
                screen.wrapped[usize::from(row.row_y)] = row.is_soft_wrapped();
            }
        } else {
            let adopted_styles = self.adopt_styles(screen);
            let mut styles_mutated = false;
            if screen.styles.len().saturating_add(frame.styles.len()) >= usize::from(u16::MAX) {
                self.old_styles_scratch.clear();
                self.old_styles_scratch.extend_from_slice(&screen.styles);
                screen.styles.clear();
                screen
                    .styles
                    .push(self.resolver.resolve(SemanticStyle::BLANK));
                screen.styles_gen = screen.styles_gen.wrapping_add(1);
                self.style_ids.clear();
                self.style_ids.insert(SemanticStyle::BLANK, 0);
                styles_mutated = true;
            } else if recolor || adopted_styles || self.styles_resolver_dirty {
                self.old_styles_scratch.clear();
                self.old_styles_scratch.extend_from_slice(&screen.styles);
                self.resolver.resolve_styles(&mut screen.styles);
                if screen.styles != self.old_styles_scratch {
                    screen.styles_gen = screen.styles_gen.wrapping_add(1);
                    styles_mutated = true;
                }
            }
            self.styles_resolver_dirty = false;

            let cols_usize = usize::from(cols);
            let mut wire_rows = frame.rows.iter().peekable();
            for r in 0..rows {
                let y = usize::from(r);
                let next_wrapped = match wire_rows.peek() {
                    Some(wr) if wr.row_y == r => {
                        let wr = wire_rows.next().unwrap();
                        self.decode_wire_row(wr, frame, screen);
                        wr.is_soft_wrapped()
                    }
                    _ => {
                        self.row_scratch.clear();
                        self.row_scratch.resize(cols_usize, Cell::BLANK);
                        false
                    }
                };
                let span = if styles_mutated {
                    diff_row_span_resolved(
                        &self.row_scratch,
                        screen.row(r),
                        &screen.styles,
                        &self.old_styles_scratch,
                        self.resolver.panel_fg,
                        old_default_fg,
                        next_wrapped,
                        screen.wrapped[y],
                    )
                } else {
                    diff_row_span(
                        &self.row_scratch,
                        screen.row(r),
                        next_wrapped,
                        screen.wrapped[y],
                    )
                };
                if span.0 < span.1 {
                    screen.row_mut(r).copy_from_slice(&self.row_scratch);
                    screen.wrapped[y] = next_wrapped;
                    screen.touch_row(r);
                    rewritten[y] = span;
                }
            }

            // Reclaim any styles left unreferenced by this FULL frame and remap live cells.
            self.compact_styles(screen, Some(&mut rewritten[..]), true);
        }

        let mut uris: Vec<String> = Vec::new();
        let mut spans = Vec::new();
        if let Some(links) = &frame.hyperlinks {
            let mut remap = vec![u32::MAX; links.uris.len()];
            for sp in &links.spans {
                let slot = &mut remap[usize::from(sp.uri_idx)];
                if *slot == u32::MAX {
                    *slot = uris.len() as u32;
                    uris.push(links.uris[usize::from(sp.uri_idx)].clone());
                }
                spans.push(LinkSpan {
                    row: sp.row,
                    start_col: sp.start_col,
                    end_col: sp.end_col,
                    link_id: *slot,
                });
            }
        }
        if screen.hyperlinks != uris || screen.link_spans != spans {
            screen.hyperlinks = uris;
            screen.link_spans = spans;
            screen.generation += 1;
            self.rebuild_hyperlink_ids(screen);
        } else {
            self.adopt_hyperlinks(screen);
        }
        self.maybe_compact_clusters(screen, (!resized).then_some(&mut rewritten[..]));
        let rewritten_cols = if resized {
            Vec::new()
        } else {
            trimmed_rewritten_vec(&rewritten)
        };
        self.rewritten_scratch = rewritten;

        ScreenFillDelta {
            resized,
            rewritten_cols,
            ..ScreenFillDelta::default()
        }
    }

    fn apply_delta(&mut self, frame: &CellsFrame, screen: &mut Screen) -> ScreenFillDelta {
        let h = &frame.header;
        let (cols, rows) = (self.cols, self.rows);
        self.adopt_clusters(screen);
        self.adopt_hyperlinks(screen);
        let adopted_styles = self.adopt_styles(screen);
        let mut rewritten = std::mem::take(&mut self.rewritten_scratch);
        rewritten.clear();
        rewritten.resize(usize::from(rows), (0u16, 0u16));
        let mut scrolled_top = 0u32;
        let mut within_margins = false;
        if let Some(s) = frame.scroll {
            self.apply_scroll(s, screen);
            if !screen.clusters.is_empty() {
                self.clusters_dropped = true;
            }
            if s.top == 0 && s.bottom == rows && s.delta < 0 {
                scrolled_top = u32::from(s.delta.unsigned_abs());
            } else {
                within_margins = true;
                for r in s.top..s.bottom {
                    rewritten[usize::from(r)] = (0, cols);
                }
            }
        }
        let recolor = self.set_colors(frame.colors.as_ref(), false, h.is_reverse_video());
        if recolor || adopted_styles || self.styles_resolver_dirty {
            self.re_resolve_screen_styles(screen, &mut rewritten);
            self.styles_resolver_dirty = false;
        }

        // Compact on demand before interning new delta clusters so reaching `cluster_limit`
        // after earlier clusters scrolled off or cleared never wedges future interning.
        if !frame.clusters.is_empty()
            && screen.clusters.len().saturating_add(frame.clusters.len()) > self.cluster_limit
        {
            self.compact_clusters(screen, Some(&mut rewritten[..]), true);
        }

        // Compact styles before `u16::MAX` saturation so dead styles never block new styles.
        let mut compaction_exhausted = false;
        if !frame.styles.is_empty()
            && screen.styles.len().saturating_add(frame.styles.len()) >= usize::from(u16::MAX)
        {
            let before_len = screen.styles.len();
            self.compact_styles(screen, Some(&mut rewritten[..]), true);
            if screen.styles.len() >= before_len {
                compaction_exhausted = true;
            }
        }

        self.wire_style_map_scratch.clear();
        self.wire_style_map_scratch.resize(frame.styles.len(), None);
        self.cluster_map_scratch.clear();
        self.cluster_map_scratch.resize(frame.clusters.len(), None);

        for row in &frame.rows {
            if !compaction_exhausted
                && screen.styles.len().saturating_add(usize::from(cols)) >= usize::from(u16::MAX)
            {
                let before_len = screen.styles.len();
                self.compact_styles(screen, Some(&mut rewritten[..]), true);
                self.wire_style_map_scratch.fill(None);
                if screen.styles.len() >= before_len {
                    compaction_exhausted = true;
                }
            }
            self.decode_wire_row(row, frame, screen);
            let r = row.row_y;
            let y = usize::from(r);
            let next_wrapped = row.is_soft_wrapped();
            let span = diff_row_span(
                &self.row_scratch,
                screen.row(r),
                next_wrapped,
                screen.wrapped[y],
            );
            if span.0 < span.1 {
                screen.row_mut(r).copy_from_slice(&self.row_scratch);
                screen.wrapped[y] = next_wrapped;
                screen.touch_row(r);
                let slot = &mut rewritten[y];
                *slot = union_col_span(*slot, span);
            }
        }

        if !compaction_exhausted && screen.styles.len() >= self.style_compact_min {
            self.compact_styles(screen, Some(&mut rewritten[..]), false);
        }

        let mut links_changed = false;
        if !frame.rows.is_empty() && !screen.link_spans.is_empty() {
            let before = screen.link_spans.len();
            screen.link_spans.retain(|sp| {
                frame
                    .rows
                    .binary_search_by_key(&sp.row, |r| r.row_y)
                    .is_err()
            });
            links_changed |= screen.link_spans.len() != before;
        }
        if let Some(links) = &frame.hyperlinks {
            let mut remap = vec![u32::MAX; links.uris.len()];
            for sp in &links.spans {
                let slot = &mut remap[usize::from(sp.uri_idx)];
                if *slot == u32::MAX {
                    let uri = &links.uris[usize::from(sp.uri_idx)];
                    *slot = self.intern_hyperlink(uri, screen);
                }
                screen.link_spans.push(LinkSpan {
                    row: sp.row,
                    start_col: sp.start_col,
                    end_col: sp.end_col,
                    link_id: *slot,
                });
                links_changed = true;
            }
            screen.link_spans.sort_by_key(|sp| (sp.row, sp.start_col));
        }
        if screen.hyperlinks.len() > 2 * screen.link_spans.len().max(16) {
            gc_hyperlinks(screen);
            self.rebuild_hyperlink_ids(screen);
            links_changed = true;
        }
        if links_changed {
            screen.generation += 1;
        }
        self.maybe_compact_clusters(screen, Some(&mut rewritten[..]));
        let rewritten_cols = trimmed_rewritten_vec(&rewritten);
        self.rewritten_scratch = rewritten;

        ScreenFillDelta {
            resized: false,
            scrolled_top,
            within_margins,
            rewritten_cols,
            vt_errors: 0,
            scrollback_repaint: false,
        }
    }

    /// Shifts rows `[top, bottom)` by `delta` in the screen's cells, soft-wrap flags and link
    /// spans, blanking the vacated rows and stamping every row in the region.
    fn apply_scroll(&mut self, s: ScrollShift, screen: &mut Screen) {
        let cols = usize::from(self.cols);
        let (top, bottom) = (usize::from(s.top), usize::from(s.bottom));
        let k = usize::from(s.delta.unsigned_abs());
        let (src, dst, vacated) = if s.delta < 0 {
            (top + k..bottom, top, bottom - k..bottom)
        } else {
            (top..bottom - k, top + k, top..top + k)
        };
        let cell_src = src.start * cols..src.end * cols;
        screen.cells.copy_within(cell_src, dst * cols);
        screen.wrapped.copy_within(src, dst);
        screen.cells[vacated.start * cols..vacated.end * cols].fill(Cell::BLANK);
        screen.wrapped[vacated].fill(false);
        for r in s.top..s.bottom {
            screen.touch_row(r);
        }
        screen.link_spans.retain_mut(|sp| {
            if sp.row < s.top || sp.row >= s.bottom {
                return true;
            }
            let moved = i32::from(sp.row) + i32::from(s.delta);
            if moved < i32::from(s.top) || moved >= i32::from(s.bottom) {
                return false;
            }
            sp.row = moved as u16;
            true
        });
    }

    /// Decodes one wire row into `self.row_scratch` (columns past `cell_count` become
    /// [`Cell::BLANK`]), interning styles and clusters directly into `screen` and copying each
    /// wide head's style onto its trailing cell.
    fn decode_wire_row(
        &mut self,
        row: &termd_client::cells::WireRow,
        frame: &CellsFrame,
        screen: &mut Screen,
    ) {
        let cols = usize::from(self.cols);
        let base = usize::from(row.row_y) * cols;
        self.row_scratch.clear();
        for x in 0..cols {
            if screen.cells[base + x].content >= CLUSTER_BASE {
                self.clusters_dropped = true;
            }
            let cell = match row.cells.get(x) {
                None => Cell::BLANK,
                Some(wc) if wc.width == 0 && x > 0 && self.row_scratch[x - 1].width == 2 => Cell {
                    content: 0,
                    width: 0,
                    ..self.row_scratch[x - 1]
                },
                Some(wc) => {
                    let wire_style: &WireStyle = &frame.styles[usize::from(wc.style_idx)];
                    let style = match self.wire_style_map_scratch[usize::from(wc.style_idx)] {
                        Some(idx) => idx,
                        None => {
                            let semantic = wire_style_to_semantic(wire_style);
                            let idx = intern_style(
                                &mut screen.styles,
                                &mut screen.styles_gen,
                                &mut self.style_ids,
                                &self.resolver,
                                semantic,
                            );
                            self.wire_style_map_scratch[usize::from(wc.style_idx)] = Some(idx);
                            idx
                        }
                    };
                    let content = if wc.content == 0 || wire_style.attrs & attrs::CONCEAL != 0 {
                        0
                    } else if wc.content < CELLS_CLUSTER_BASE {
                        wc.content
                    } else {
                        let idx = (wc.content - CELLS_CLUSTER_BASE) as usize;
                        match self.cluster_map_scratch[idx] {
                            Some(c) => c,
                            None => {
                                let c = self.intern(&frame.clusters[idx], screen);
                                self.cluster_map_scratch[idx] = Some(c);
                                c
                            }
                        }
                    };
                    Cell {
                        content,
                        style,
                        width: wc.width,
                        _pad: 0,
                    }
                }
            };
            self.row_scratch.push(cell);
        }
    }

    /// `glyph-vt` cluster rule: one scalar stays a scalar, more are interned (stable index,
    /// single `String` allocation via `StrIndex`), past the limit the first scalar stands in.
    fn intern(&mut self, text: &str, screen: &mut Screen) -> u32 {
        let mut chars = text.chars();
        let first = chars.next().map_or(0, u32::from);
        if chars.next().is_none() {
            return first;
        }
        let hash = self.cluster_ids.hash_str(text);
        if let Some(idx) = self.cluster_ids.get_with_hash(&screen.clusters, hash, text) {
            return CLUSTER_BASE + idx;
        }
        if screen.clusters.len() >= self.cluster_limit {
            return first;
        }
        let idx = screen.clusters.len() as u32;
        screen.clusters.push(text.to_owned());
        self.cluster_ids.insert_hash(hash, idx);
        CLUSTER_BASE + idx
    }

    /// Interns an `OSC 8` hyperlink URI into `screen.hyperlinks` without a duplicate `String`
    /// allocation in the side index.
    fn intern_hyperlink(&mut self, uri: &str, screen: &mut Screen) -> u32 {
        let hash = self.hyperlink_ids.hash_str(uri);
        if let Some(idx) = self
            .hyperlink_ids
            .get_with_hash(&screen.hyperlinks, hash, uri)
        {
            return idx;
        }
        let idx = screen.hyperlinks.len() as u32;
        screen.hyperlinks.push(uri.to_owned());
        self.hyperlink_ids.insert_hash(hash, idx);
        idx
    }

    /// Rebuilds the style interning map from `screen.styles` when someone else (`Screen::new`,
    /// `glyph-vt`, `clear_screen_cells`) rewrote `screen.styles`. Returns `true` if `screen.styles`
    /// changed externally since this consumer last wrote it.
    fn adopt_styles(&mut self, screen: &mut Screen) -> bool {
        if screen.styles.is_empty() || screen.styles[0].semantic != SemanticStyle::BLANK {
            screen.styles.clear();
            screen
                .styles
                .push(self.resolver.resolve(SemanticStyle::BLANK));
            screen.styles_gen = screen.styles_gen.wrapping_add(1);
            self.style_ids.clear();
            self.style_ids.insert(SemanticStyle::BLANK, 0);
            self.styles_gen = screen.styles_gen;
            self.styles_len = 1;
            return true;
        }
        if screen.styles_gen == self.styles_gen
            && screen.styles.len() == self.styles_len
            && self.style_ids.contains_key(&SemanticStyle::BLANK)
        {
            return false;
        }
        self.style_ids.clear();
        for (i, entry) in screen.styles.iter().enumerate() {
            self.style_ids.entry(entry.semantic).or_insert(i as u16);
        }
        self.styles_gen = screen.styles_gen;
        self.styles_len = screen.styles.len();
        true
    }

    /// Rebuilds the cluster index from `screen.clusters` when someone else (`glyph-vt` before a
    /// raw → cells switch, a disconnect clear) rewrote the list, so new clusters append to it
    /// and existing indices stay valid.
    fn adopt_clusters(&mut self, screen: &Screen) {
        if screen.clusters.len() == self.clusters_len && self.cluster_ids.len() <= self.clusters_len
        {
            return;
        }
        self.cluster_ids.rebuild(&screen.clusters);
        self.clusters_len = screen.clusters.len();
    }

    fn adopt_hyperlinks(&mut self, screen: &Screen) {
        if screen.hyperlinks.len() == self.hyperlinks_len
            && self.hyperlink_ids.len() <= self.hyperlinks_len
        {
            return;
        }
        self.rebuild_hyperlink_ids(screen);
    }

    fn rebuild_hyperlink_ids(&mut self, screen: &Screen) {
        self.hyperlink_ids.rebuild(&screen.hyperlinks);
        self.hyperlinks_len = screen.hyperlinks.len();
    }

    /// Compacts unreferenced entries out of `screen.styles`, keeping index `0`
    /// (`SemanticStyle::BLANK`), bumping `screen.styles_gen`, remapping `screen.cells` in place,
    /// and touching / recording rewrites on every row whose cell style index moved.
    fn compact_styles(
        &mut self,
        screen: &mut Screen,
        mut rewritten: Option<&mut [(u16, u16)]>,
        force: bool,
    ) {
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
        self.style_ids.clear();
        for (i, entry) in screen.styles.iter().enumerate() {
            self.style_ids.entry(entry.semantic).or_insert(i as u16);
        }
        self.styles_gen = screen.styles_gen;
        self.styles_len = screen.styles.len();

        let cols = usize::from(self.cols);
        for r in 0..self.rows {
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

    /// Compacts `screen.clusters` once it is large and mostly unreferenced, remapping the screen
    /// and stamping every remapped row.
    fn maybe_compact_clusters(
        &mut self,
        screen: &mut Screen,
        rewritten: Option<&mut [(u16, u16)]>,
    ) {
        let n = screen.clusters.len();
        if n <= self.cluster_compact_min
            || (n == self.clusters_len && !self.clusters_dropped && n < self.cluster_limit)
        {
            return;
        }
        self.compact_clusters(screen, rewritten, false);
    }

    fn compact_clusters(
        &mut self,
        screen: &mut Screen,
        mut rewritten: Option<&mut [(u16, u16)]>,
        force: bool,
    ) {
        let n = screen.clusters.len();
        self.clusters_dropped = false;
        if n == 0 {
            return;
        }
        let mut remap = vec![u32::MAX; n];
        let mut live = 0usize;
        for cell in &screen.cells {
            if cell.content >= CLUSTER_BASE {
                let i = (cell.content - CLUSTER_BASE) as usize;
                if i < n && remap[i] == u32::MAX {
                    remap[i] = 0;
                    live += 1;
                }
            }
        }
        if live == n || (!force && n <= 2 * live) {
            return;
        }
        let mut next = Vec::with_capacity(live);
        for (i, slot) in remap.iter_mut().enumerate() {
            if *slot == 0 {
                *slot = CLUSTER_BASE + next.len() as u32;
                next.push(std::mem::take(&mut screen.clusters[i]));
            }
        }
        screen.clusters = next;
        self.cluster_ids.rebuild(&screen.clusters);
        self.clusters_len = screen.clusters.len();
        let cols = usize::from(self.cols);
        for r in 0..self.rows {
            let base = usize::from(r) * cols;
            let row = &mut screen.cells[base..base + cols];
            let mut min_x: Option<usize> = None;
            let mut max_x: usize = 0;
            for (x, cell) in row.iter_mut().enumerate() {
                if cell.content >= CLUSTER_BASE {
                    let idx = (cell.content - CLUSTER_BASE) as usize;
                    if idx < n {
                        let mapped = remap[idx];
                        if cell.content != mapped {
                            cell.content = mapped;
                            if min_x.is_none() {
                                min_x = Some(x);
                            }
                            max_x = x;
                        }
                    }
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

/// Drops trailing untouched rows (`ScreenFillDelta::rewritten_cols` convention) into a minimal
/// slice copy (returns an empty unallocated `Vec` when no row changed).
fn trimmed_rewritten_vec(rw: &[(u16, u16)]) -> Vec<(u16, u16)> {
    let len = rw
        .iter()
        .rposition(|&(lo, hi)| lo < hi)
        .map_or(0, |i| i + 1);
    if len == 0 {
        Vec::new()
    } else {
        rw[..len].to_vec()
    }
}

/// Drops trailing untouched rows (`ScreenFillDelta::rewritten_cols` convention).
#[cfg(test)]
fn trim_rewritten(mut rw: Vec<(u16, u16)>) -> Vec<(u16, u16)> {
    let len = rw
        .iter()
        .rposition(|&(lo, hi)| lo < hi)
        .map_or(0, |i| i + 1);
    rw.truncate(len);
    rw
}

/// Keeps only the URIs some span references, in first-reference order.
fn gc_hyperlinks(screen: &mut Screen) {
    let mut remap = vec![u32::MAX; screen.hyperlinks.len()];
    let mut kept = Vec::new();
    for sp in &mut screen.link_spans {
        let i = sp.link_id as usize;
        if remap[i] == u32::MAX {
            remap[i] = kept.len() as u32;
            kept.push(std::mem::take(&mut screen.hyperlinks[i]));
        }
        sp.link_id = remap[i];
    }
    screen.hyperlinks = kept;
}

fn loud(msg: &str) {
    log::warn!("{msg}");
    eprintln!("term-session: {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_vt::Vt;
    use term_cells::attrs as a;
    use termd_client::cells::{
        cells_flags, encode_cells_payload, CellsHeader, PaletteOverride, WireCell, WireHyperlinks,
        WireLinkSpan, WireRow, CELLS_FORMAT_VER,
    };

    const D: ColorSpec = ColorSpec::Default;

    fn st(fg: ColorSpec, bg: ColorSpec, ul: ColorSpec, attrs: u16) -> WireStyle {
        WireStyle { fg, bg, ul, attrs }
    }

    fn plain() -> WireStyle {
        WireStyle::DEFAULT
    }

    /// Hand-built `CELLS` frame, round-tripped through the real codec before use.
    struct Fb {
        f: CellsFrame,
    }

    impl Fb {
        fn new(cols: u16, rows: u16, frame_id: u64, flags: u32) -> Self {
            Self {
                f: CellsFrame {
                    header: CellsHeader {
                        seq: frame_id * 10,
                        frame_id,
                        cols,
                        rows,
                        flags,
                        cursor_col: 0,
                        cursor_row: 0,
                        cursor_flags: 0,
                        format_ver: CELLS_FORMAT_VER,
                        dirty_row_count: 0,
                    },
                    scroll: None,
                    colors: None,
                    styles: vec![WireStyle::DEFAULT],
                    rows: Vec::new(),
                    clusters: Vec::new(),
                    hyperlinks: None,
                },
            }
        }

        fn full(cols: u16, rows: u16) -> Self {
            Self::new(cols, rows, 1, cells_flags::FULL)
        }

        fn delta(cols: u16, rows: u16, frame_id: u64) -> Self {
            Self::new(cols, rows, frame_id, 0)
        }

        fn style(&mut self, s: WireStyle) -> u16 {
            match self.f.styles.iter().position(|x| *x == s) {
                Some(i) => i as u16,
                None => {
                    self.f.styles.push(s);
                    (self.f.styles.len() - 1) as u16
                }
            }
        }

        fn cluster(&mut self, text: &str) -> u32 {
            self.f.clusters.push(text.to_owned());
            CELLS_CLUSTER_BASE + (self.f.clusters.len() - 1) as u32
        }

        /// `cells`: `(content, style, width)`.
        fn row(mut self, y: u16, wrapped: bool, cells: &[(u32, WireStyle, u8)]) -> Self {
            let cells = cells
                .iter()
                .map(|&(content, s, width)| WireCell {
                    content,
                    style_idx: self.style(s),
                    width,
                })
                .collect();
            self.f.rows.push(WireRow {
                row_y: y,
                flags: u8::from(wrapped),
                cells,
            });
            self
        }

        fn text(self, y: u16, text: &str, s: WireStyle) -> Self {
            let cells: Vec<_> = text.chars().map(|c| (u32::from(c), s, 1)).collect();
            self.row(y, false, &cells)
        }

        fn cursor(mut self, col: u16, row: u16, shape: WireCursorShape, blink: bool) -> Self {
            self.f.header.cursor_col = col;
            self.f.header.cursor_row = row;
            self.f.header.cursor_flags =
                CellsHeader::pack_cursor_flags(true, blink, false, shape, false);
            self
        }

        fn cursor_wide_tail(
            mut self,
            col: u16,
            row: u16,
            shape: WireCursorShape,
            blink: bool,
            wide_tail: bool,
        ) -> Self {
            self.f.header.cursor_col = col;
            self.f.header.cursor_row = row;
            self.f.header.cursor_flags =
                CellsHeader::pack_cursor_flags(true, blink, wide_tail, shape, false);
            self
        }

        fn flags(mut self, flags: u32) -> Self {
            self.f.header.flags |= flags;
            self
        }

        fn colors(mut self, c: ColorOverrides) -> Self {
            self.f.colors = Some(c);
            self.f.header.flags |= cells_flags::HAS_COLORS;
            self
        }

        fn scroll(mut self, top: u16, bottom: u16, delta: i16) -> Self {
            self.f.scroll = Some(ScrollShift { top, bottom, delta });
            self.f.header.flags |= cells_flags::HAS_SCROLL;
            self
        }

        fn links(mut self, uris: &[&str], spans: &[(u16, u16, u16, u16)]) -> Self {
            self.f.hyperlinks = Some(WireHyperlinks {
                uris: uris.iter().map(|u| (*u).to_owned()).collect(),
                spans: spans
                    .iter()
                    .map(|&(row, start_col, end_col, uri_idx)| WireLinkSpan {
                        row,
                        start_col,
                        end_col,
                        uri_idx,
                    })
                    .collect(),
            });
            self.f.header.flags |= cells_flags::HAS_HYPERLINKS;
            self
        }

        fn payload(mut self) -> Vec<u8> {
            self.f.rows.sort_by_key(|r| r.row_y);
            self.f.header.dirty_row_count = self.f.rows.len() as u16;
            encode_cells_payload(&self.f).expect("valid test frame")
        }
    }

    fn feed(state: &mut CellsState, screen: &mut Screen, payload: &[u8]) -> CellsStep {
        match state.decode("t", payload) {
            Ok(frame) => state.apply("t", frame, screen),
            Err(step) => step,
        }
    }

    fn applied(state: &mut CellsState, screen: &mut Screen, fb: Fb) -> Applied {
        match feed(state, screen, &fb.payload()) {
            CellsStep::Applied(a) => a,
            other => panic!("expected an applied frame, got {other:?}"),
        }
    }

    fn vt_screen(cols: u16, rows: u16, theme: &Theme, bytes: &[u8]) -> (Vt, Screen) {
        let mut vt = Vt::new(cols, rows, theme);
        vt.feed(bytes);
        let mut screen = Screen::new(cols, rows);
        vt.fill(&mut screen);
        (vt, screen)
    }

    fn assert_same_grid(cells: &Screen, vt: &Screen) {
        assert_eq!((cells.cols, cells.rows), (vt.cols, vt.rows));
        for r in 0..vt.rows {
            for c in 0..usize::from(vt.cols) {
                let cc = &cells.row(r)[c];
                let vc = &vt.row(r)[c];
                let cs = cells.cell_style(cc);
                let vs = vt.cell_style(vc);
                assert_eq!(
                    cells.content_str(cc),
                    vt.content_str(vc),
                    "cell ({c},{r}) content differs"
                );
                assert_eq!(
                    (cc.width, cs.fg, cs.bg, cs.ul, cs.attrs),
                    (vc.width, vs.fg, vs.bg, vs.ul, vs.attrs),
                    "cell ({c},{r}) style/width differs: cells {:?} vs vt {:?}",
                    cells.content_str(cc),
                    vt.content_str(vc)
                );
            }
        }
        assert_eq!(cells.wrapped, vt.wrapped, "soft-wrap flags");
        assert_eq!(cells.default_fg, vt.default_fg, "default_fg");
        assert_eq!(cells.default_bg, vt.default_bg, "default_bg");
        assert_eq!(cells.cursor_color, vt.cursor_color, "cursor_color");
        assert_eq!(cells.hyperlinks, vt.hyperlinks, "hyperlink URIs");
        assert_eq!(cells.link_spans, vt.link_spans, "link spans");
    }

    fn odd_theme(bold_is_bright: bool) -> Theme {
        let mut t = Theme {
            fg: rgb(0x11, 0x22, 0x33),
            bg: rgb(0x44, 0x55, 0x66),
            cursor: rgb(0x77, 0x88, 0x99),
            bold_is_bright,
            ..Theme::default()
        };
        t.palette[1] = rgb(0xa1, 0x01, 0x01);
        t.palette[9] = rgb(0xf9, 0x09, 0x09);
        t
    }

    /// One row of every SGR resolution rule, plus an erased row with a fill.
    const SGR_BYTES: &[u8] =
        b"\x1b[1;31mAB\x1b[0m\x1b[4:3m\x1b[58:2::1:2:3mU\x1b[0m\x1b[58:5:9mN\x1b[0m\
\x1b[7mI\x1b[7;44mJ\x1b[0m\x1b[8mC\x1b[0m\x1b[2mD\x1b[0m\x1b[38;5;196mX\x1b[48;5;240mY\x1b[0m\
\x1b[38;2;10;20;30mZ\x1b[0m\x1b[1;7;32mW\x1b[0m\r\n\x1b[44m\x1b[K\x1b[0m";

    fn sgr_frame() -> Fb {
        let p = ColorSpec::Palette;
        let fill: Vec<_> = (0..16).map(|_| (0, st(D, p(4), D, 0), 1)).collect();
        Fb::full(16, 3)
            .row(
                0,
                false,
                &[
                    (u32::from('A'), st(p(1), D, D, a::BOLD), 1),
                    (u32::from('B'), st(p(1), D, D, a::BOLD), 1),
                    (
                        u32::from('U'),
                        st(D, D, ColorSpec::Rgb(1, 2, 3), (3 << 8) | a::UNDERLINE_COLOR),
                        1,
                    ),
                    (u32::from('N'), st(D, D, p(9), 0), 1),
                    (u32::from('I'), st(D, D, D, a::INVERSE), 1),
                    (u32::from('J'), st(D, p(4), D, a::INVERSE), 1),
                    (u32::from('C'), st(D, D, D, a::CONCEAL), 1),
                    (u32::from('D'), st(D, D, D, a::DIM), 1),
                    (u32::from('X'), st(p(196), D, D, 0), 1),
                    (u32::from('Y'), st(p(196), p(240), D, 0), 1),
                    (u32::from('Z'), st(ColorSpec::Rgb(10, 20, 30), D, D, 0), 1),
                    (u32::from('W'), st(p(2), D, D, a::BOLD | a::INVERSE), 1),
                ],
            )
            .row(1, false, &fill)
            .cursor(0, 1, WireCursorShape::Block, false)
    }

    #[test]
    fn full_frame_resolves_every_sgr_rule_like_glyph_vt() {
        for theme in [Theme::default(), odd_theme(false), odd_theme(true)] {
            let (_vt, want) = vt_screen(16, 3, &theme, SGR_BYTES);
            let mut state = CellsState::new(&theme);
            let mut got = Screen::new(16, 3);
            let ap = applied(&mut state, &mut got, sgr_frame());
            assert!(ap.full && ap.changed && !ap.view);
            assert_same_grid(&got, &want);
            assert_eq!(got.cursor, want.cursor);
        }
    }

    #[test]
    fn a_theme_switch_re_resolves_the_mirror_without_a_frame() {
        let (a_theme, b_theme) = (Theme::default(), odd_theme(true));
        let (mut vt, mut want) = vt_screen(16, 3, &a_theme, SGR_BYTES);
        vt.set_theme(&b_theme);
        vt.fill(&mut want);

        let mut state = CellsState::new(&a_theme);
        let mut got = Screen::new(16, 3);
        applied(&mut state, &mut got, sgr_frame());
        let gen_before = got.generation;
        let delta = state
            .re_resolve_theme(&b_theme, &mut got)
            .expect("a new palette changes cells");
        assert_same_grid(&got, &want);
        assert!(got.generation > gen_before);
        assert!(!delta.resized);
        assert!(delta.rewritten_cols.iter().any(|&(lo, hi)| lo < hi));
        // The same theme again is a no-op.
        assert_eq!(state.re_resolve_theme(&b_theme, &mut got), None);
    }

    #[test]
    fn osc_overrides_and_decscnm_resolve_like_glyph_vt() {
        let theme = odd_theme(false);
        let bytes = b"\x1b]4;1;rgb:12/34/56\x07\x1b]10;rgb:aa/bb/cc\x07\x1b]11;rgb:01/02/03\x07\
\x1b]12;rgb:ff/00/ff\x07\x1b[31mR\x1b[0mQ\x1b[7mV\x1b[0m\x1b[?5h";
        let (_vt, want) = vt_screen(8, 2, &theme, bytes);
        let colors = ColorOverrides {
            fg: ColorSpec::Rgb(0xaa, 0xbb, 0xcc),
            bg: ColorSpec::Rgb(1, 2, 3),
            cursor: ColorSpec::Rgb(0xff, 0, 0xff),
            palette: vec![PaletteOverride {
                idx: 1,
                r: 0x12,
                g: 0x34,
                b: 0x56,
            }],
        };
        let frame = || {
            Fb::full(8, 2)
                .row(
                    0,
                    false,
                    &[
                        (u32::from('R'), st(ColorSpec::Palette(1), D, D, 0), 1),
                        (u32::from('Q'), plain(), 1),
                        (u32::from('V'), st(D, D, D, a::INVERSE), 1),
                    ],
                )
                .cursor(3, 0, WireCursorShape::Block, false)
                .colors(colors.clone())
                .flags(cells_flags::REVERSE_VIDEO)
        };
        let mut state = CellsState::new(&theme);
        let mut got = Screen::new(8, 2);
        applied(&mut state, &mut got, frame());
        assert_same_grid(&got, &want);

        // A FULL without HAS_COLORS drops every override; without REVERSE_VIDEO, DECSCNM ends.
        let (_vt, plain_want) = vt_screen(8, 2, &theme, b"\x1b[31mR\x1b[0mQ\x1b[7mV\x1b[0m");
        let mut again = Fb::full(8, 2)
            .row(
                0,
                false,
                &[
                    (u32::from('R'), st(ColorSpec::Palette(1), D, D, 0), 1),
                    (u32::from('Q'), plain(), 1),
                    (u32::from('V'), st(D, D, D, a::INVERSE), 1),
                ],
            )
            .cursor(3, 0, WireCursorShape::Block, false);
        again.f.header.frame_id = 1;
        applied(&mut state, &mut got, again);
        assert_same_grid(&got, &plain_want);
    }

    #[test]
    fn a_colors_delta_recolors_rows_it_does_not_carry() {
        let theme = Theme::default();
        let mut state = CellsState::new(&theme);
        let mut screen = Screen::new(4, 2);
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 2)
                .text(0, "R", st(ColorSpec::Palette(1), D, D, 0))
                .text(1, "d", plain()),
        );
        let red_before = screen.cell_style(&screen.row(0)[0]).fg;
        let fg_before = screen.cell_style(&screen.row(1)[0]).fg;
        let styles_gen_before = screen.styles_gen;
        let ap = applied(
            &mut state,
            &mut screen,
            Fb::delta(4, 2, 2).colors(ColorOverrides {
                fg: ColorSpec::Rgb(9, 9, 9),
                palette: vec![PaletteOverride {
                    idx: 1,
                    r: 7,
                    g: 7,
                    b: 7,
                }],
                ..ColorOverrides::default()
            }),
        );
        assert!(ap.changed);
        assert!(screen.styles_gen > styles_gen_before);
        assert_eq!(screen.cell_style(&screen.row(0)[0]).fg, rgb(7, 7, 7));
        assert_eq!(screen.cell_style(&screen.row(1)[0]).fg, rgb(9, 9, 9));
        assert_ne!(red_before, rgb(7, 7, 7));
        assert_ne!(fg_before, rgb(9, 9, 9));
        assert_eq!(screen.default_fg, rgb(9, 9, 9));
        // The panel fg moved too, so every blank cell of both rows was rewritten (as
        // `Vt::set_theme` + `fill` reports it).
        assert_eq!(ap.fill.rewritten_cols, vec![(0, 4), (0, 4)]);
        // Overrides persist across a delta without HAS_COLORS.
        applied(
            &mut state,
            &mut screen,
            Fb::delta(4, 2, 3).text(1, "e", plain()),
        );
        assert_eq!(screen.cell_style(&screen.row(1)[0]).fg, rgb(9, 9, 9));
    }

    #[test]
    fn wide_tails_take_their_heads_style_and_clusters_intern_like_glyph_vt() {
        let theme = Theme::default();
        let bytes = "中\x1b[41m文\x1b[0me\u{301}x中\u{301}\x1b[8m語\x1b[0m".as_bytes();
        let (_vt, want) = vt_screen(12, 2, &theme, bytes);
        let mut fb = Fb::full(12, 2);
        let accent = fb.cluster("e\u{301}");
        let thumb = fb.cluster("中\u{301}");
        let red_bg = st(D, ColorSpec::Palette(1), D, 0);
        let fb = fb
            .row(
                0,
                false,
                &[
                    (u32::from('中'), plain(), 2),
                    (0, plain(), 0),
                    (u32::from('文'), red_bg, 2),
                    (0, plain(), 0),
                    (accent, plain(), 1),
                    (u32::from('x'), plain(), 1),
                    (thumb, plain(), 2),
                    (0, plain(), 0),
                    (u32::from('語'), st(D, D, D, a::CONCEAL), 2),
                    (0, plain(), 0),
                ],
            )
            .cursor(10, 0, WireCursorShape::Block, false);
        let mut state = CellsState::new(&theme);
        let mut got = Screen::new(12, 2);
        applied(&mut state, &mut got, fb);
        assert_same_grid(&got, &want);
        assert_eq!(got.clusters, want.clusters);
        assert_eq!(
            got.cell_style(&got.row(0)[3]).bg,
            got.cell_style(&got.row(0)[2]).bg,
            "tail fill"
        );
        assert_eq!(got.row(0)[8].content, 0, "concealed wide head");
        assert_eq!(got.row(0)[8].width, 2);
    }

    #[test]
    fn a_one_scalar_cluster_unwraps_and_clusters_are_stable_across_frames() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 1);
        let mut fb = Fb::full(4, 1);
        let q = fb.cluster("q");
        let acc = fb.cluster("a\u{301}");
        applied(
            &mut state,
            &mut screen,
            fb.row(0, false, &[(q, plain(), 1), (acc, plain(), 1)]),
        );
        assert_eq!(screen.row(0)[0].content, u32::from('q'));
        assert_eq!(screen.row(0)[1].content, CLUSTER_BASE);
        // The same cluster in a later delta reuses its index.
        let mut fb = Fb::delta(4, 1, 2);
        let acc2 = fb.cluster("a\u{301}");
        applied(
            &mut state,
            &mut screen,
            fb.row(
                0,
                false,
                &[(u32::from('z'), plain(), 1), (acc2, plain(), 1)],
            ),
        );
        assert_eq!(screen.row(0)[1].content, CLUSTER_BASE);
        assert_eq!(screen.clusters, vec!["a\u{301}".to_owned()]);
    }

    #[test]
    fn clusters_compact_once_mostly_unreferenced_and_remapped_rows_are_stamped() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(2, 1);
        applied(&mut state, &mut screen, Fb::full(2, 1));
        let mut last = String::new();
        for i in 0..5000u32 {
            let mut fb = Fb::delta(2, 1, u64::from(i) + 2);
            last = format!("{}\u{301}", char::from_u32(0x4e00 + i).unwrap());
            let c = fb.cluster(&last);
            let gen_before = screen.row_gen[0];
            applied(
                &mut state,
                &mut screen,
                fb.row(0, false, &[(c, plain(), 1)]),
            );
            assert!(screen.row_gen[0] > gen_before);
            assert!(
                screen.clusters.len() <= CLUSTER_COMPACT_MIN + 1,
                "at {i}: {}",
                screen.clusters.len()
            );
            assert_eq!(screen.content_str(&screen.row(0)[0]), last.as_str());
        }
        assert_eq!(screen.content_str(&screen.row(0)[0]), last.as_str());
        // Interning still dedups after a compaction.
        let mut fb = Fb::delta(2, 1, 5002);
        let c = fb.cluster(&last);
        let before = screen.clusters.len();
        applied(
            &mut state,
            &mut screen,
            fb.row(0, false, &[(c, plain(), 1), (c, plain(), 1)]),
        );
        assert_eq!(screen.clusters.len(), before);
    }

    #[test]
    fn hyperlinks_on_a_full_frame_match_glyph_vt_order_and_spans() {
        let theme = Theme::default();
        let bytes = b"\x1b]8;;http://a\x07ln\x1b]8;;\x07 \x1b]8;;http://b\x07b\x1b]8;;\x07\
\x1b]8;;http://a\x07z\x1b]8;;\x07";
        let (_vt, want) = vt_screen(8, 2, &theme, bytes);
        let fb = Fb::full(8, 2)
            .text(0, "ln bz", plain())
            .cursor(5, 0, WireCursorShape::Block, false)
            .links(
                &["http://b", "http://a"],
                &[(0, 0, 2, 1), (0, 3, 4, 0), (0, 4, 5, 1)],
            );
        let mut state = CellsState::new(&theme);
        let mut got = Screen::new(8, 2);
        applied(&mut state, &mut got, fb);
        assert_same_grid(&got, &want);
        assert_eq!(got.hyperlink_at(1, 0), Some("http://a"));
        assert_eq!(got.hyperlink_at(3, 0), Some("http://b"));
        assert_eq!(got.hyperlink_at(2, 0), None);
    }

    #[test]
    fn delta_links_replace_dirty_rows_shift_with_scroll_and_gc_unreferenced_uris() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(6, 3);
        applied(
            &mut state,
            &mut screen,
            Fb::full(6, 3)
                .text(0, "r0", plain())
                .text(1, "r1", plain())
                .text(2, "r2", plain())
                .links(
                    &["u0", "u1", "u2"],
                    &[(0, 0, 2, 0), (1, 0, 2, 1), (2, 0, 2, 2)],
                ),
        );
        // Scroll up one: row 0's link leaves, rows 1 and 2 move up; the new row 2 has no link.
        applied(
            &mut state,
            &mut screen,
            Fb::delta(6, 3, 2).scroll(0, 3, -1).text(2, "r3", plain()),
        );
        assert_eq!(screen.hyperlink_at(0, 0), Some("u1"));
        assert_eq!(screen.hyperlink_at(0, 1), Some("u2"));
        assert_eq!(screen.hyperlink_at(0, 2), None);
        // A dirty row without spans loses its link; one with spans replaces it.
        applied(
            &mut state,
            &mut screen,
            Fb::delta(6, 3, 3)
                .text(0, "n0", plain())
                .text(1, "n1", plain())
                .links(&["u9"], &[(1, 1, 2, 0)]),
        );
        assert_eq!(screen.hyperlink_at(0, 0), None);
        assert_eq!(screen.hyperlink_at(0, 1), None);
        assert_eq!(screen.hyperlink_at(1, 1), Some("u9"));
        // Many replaced URIs on one row stay bounded.
        for i in 0..100u64 {
            let uri = format!("http://x/{i}");
            applied(
                &mut state,
                &mut screen,
                Fb::delta(6, 3, 4 + i)
                    .text(2, "zz", plain())
                    .links(&[uri.as_str()], &[(2, 0, 2, 0)]),
            );
            assert_eq!(screen.hyperlink_at(1, 2), Some(uri.as_str()));
        }
        assert!(
            screen.hyperlinks.len() <= 2 * 16,
            "{}",
            screen.hyperlinks.len()
        );
        assert_eq!(screen.hyperlink_at(1, 1), Some("u9"));
    }

    /// Feeds `first` then `second` to a `Vt` (filling after each), and returns the final screen
    /// with the second fill's delta.
    fn vt_two_fills(
        cols: u16,
        rows: u16,
        first: &[u8],
        second: &[u8],
    ) -> (Screen, ScreenFillDelta) {
        let theme = Theme::default();
        let mut vt = Vt::new(cols, rows, &theme);
        let mut screen = Screen::new(cols, rows);
        vt.feed(first);
        vt.fill(&mut screen);
        vt.feed(second);
        vt.fill(&mut screen);
        let d = vt.last_fill_delta();
        (
            screen,
            ScreenFillDelta {
                resized: d.resized,
                scrolled_top: d.scrolled_top,
                within_margins: d.within_margins(),
                rewritten_cols: trim_rewritten(d.rewritten_cols().to_vec()),
                vt_errors: 0,
                scrollback_repaint: false,
            },
        )
    }

    #[test]
    fn a_full_screen_scroll_delta_matches_glyph_vt_cells_and_fill_delta() {
        let (want, want_delta) = vt_two_fills(6, 3, b"aa\r\nbb\r\ncc", b"\r\ndd");
        let mut state = CellsState::new(&Theme::default());
        let mut got = Screen::new(6, 3);
        applied(
            &mut state,
            &mut got,
            Fb::full(6, 3)
                .text(0, "aa", plain())
                .text(1, "bb", plain())
                .text(2, "cc", plain())
                .cursor(2, 2, WireCursorShape::Block, false),
        );
        let ap = applied(
            &mut state,
            &mut got,
            Fb::delta(6, 3, 2)
                .scroll(0, 3, -1)
                .text(2, "dd", plain())
                .cursor(2, 2, WireCursorShape::Block, false),
        );
        assert_same_grid(&got, &want);
        assert_eq!(got.cursor, want.cursor);
        assert_eq!(ap.fill, want_delta);
        assert_eq!(ap.fill.scrolled_top, 1);
        assert!(!ap.fill.within_margins);
    }

    #[test]
    fn margin_scrolls_up_and_down_match_glyph_vt_cells() {
        let setup = b"r0\r\nr1\r\nr2\r\nr3";
        let full = || {
            Fb::full(4, 4)
                .text(0, "r0", plain())
                .text(1, "r1", plain())
                .text(2, "r2", plain())
                .text(3, "r3", plain())
                .cursor(2, 3, WireCursorShape::Block, false)
        };
        // Region rows 1..=2 scrolls up (LF at the bottom margin).
        let (want_up, _) = vt_two_fills(4, 4, setup, b"\x1b[2;3r\x1b[3;1H\n");
        let mut state = CellsState::new(&Theme::default());
        let mut got = Screen::new(4, 4);
        applied(&mut state, &mut got, full());
        let ap = applied(
            &mut state,
            &mut got,
            Fb::delta(4, 4, 2)
                .scroll(1, 3, -1)
                .cursor(0, 2, WireCursorShape::Block, false),
        );
        assert_same_grid(&got, &want_up);
        assert!(ap.fill.within_margins);
        assert_eq!(ap.fill.scrolled_top, 0);

        // Region rows 1..=2 scrolls down (RI at the top margin).
        let (want_down, _) = vt_two_fills(4, 4, setup, b"\x1b[2;3r\x1b[2;1H\x1bM");
        let mut state = CellsState::new(&Theme::default());
        let mut got = Screen::new(4, 4);
        applied(&mut state, &mut got, full());
        let ap = applied(
            &mut state,
            &mut got,
            Fb::delta(4, 4, 2)
                .scroll(1, 3, 1)
                .cursor(0, 1, WireCursorShape::Block, false),
        );
        assert_same_grid(&got, &want_down);
        assert!(ap.fill.within_margins);
    }

    #[test]
    fn a_delta_rewrites_only_changed_columns_and_a_resize_full_reports_resized() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(8, 2);
        // `Screen::new` holds `Cell::BLANK` (fg 0): the first frame rewrites every resolved
        // blank, exactly as `glyph-vt`'s first fill does.
        let first = applied(&mut state, &mut screen, Fb::full(8, 2));
        assert_eq!(first.fill.rewritten_cols, vec![(0, 8), (0, 8)]);
        let mut again = Fb::full(8, 2).text(0, "hello", plain());
        again.f.header.frame_id = 1;
        let second = applied(&mut state, &mut screen, again);
        assert!(!second.fill.resized, "same size: a repaint-like diff");
        assert_eq!(second.fill.rewritten_cols, vec![(0, 5)]);
        let ap = applied(
            &mut state,
            &mut screen,
            Fb::delta(8, 2, 2).text(0, "help!", plain()),
        );
        assert_eq!(ap.fill.rewritten_cols, vec![(3, 5)]);
        let gen1 = screen.row_gen[1];
        let ap = applied(
            &mut state,
            &mut screen,
            Fb::delta(8, 2, 3).text(0, "help!", plain()),
        );
        assert!(!ap.changed, "an identical row is not a change");
        assert_eq!(screen.row_gen[1], gen1);
        let ap = applied(
            &mut state,
            &mut screen,
            Fb::full(10, 3).text(2, "big", plain()),
        );
        assert!(ap.fill.resized && ap.fill.rewritten_cols.is_empty());
        assert_eq!((screen.cols, screen.rows), (10, 3));
        assert_eq!(crate::screen_text::row_text(&screen, 2), "big");
        assert_eq!(crate::screen_text::row_text(&screen, 0), "");
    }

    #[test]
    fn a_frame_id_gap_requests_one_repaint_and_drops_deltas_until_a_full() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 1);
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 1).text(0, "a", plain()),
        );
        applied(
            &mut state,
            &mut screen,
            Fb::delta(4, 1, 2).text(0, "b", plain()),
        );
        assert_eq!(
            feed(
                &mut state,
                &mut screen,
                &Fb::delta(4, 1, 4).text(0, "x", plain()).payload()
            ),
            CellsStep::RequestRepaint
        );
        assert!(state.awaiting_resync);
        assert_eq!(
            feed(
                &mut state,
                &mut screen,
                &Fb::delta(4, 1, 5).text(0, "y", plain()).payload()
            ),
            CellsStep::Dropped
        );
        assert_eq!(crate::screen_text::row_text(&screen, 0), "b");
        let ap = applied(
            &mut state,
            &mut screen,
            Fb::full(4, 1).text(0, "c", plain()),
        );
        assert!(ap.full && !state.awaiting_resync);
        applied(
            &mut state,
            &mut screen,
            Fb::delta(4, 1, 2).text(0, "d", plain()),
        );
        assert_eq!(crate::screen_text::row_text(&screen, 0), "d");
    }

    #[test]
    fn deltas_before_any_full_or_at_the_wrong_size_resync() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 1);
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 1, 2).payload()),
            CellsStep::RequestRepaint
        );
        let mut state = CellsState::new(&Theme::default());
        applied(&mut state, &mut screen, Fb::full(4, 1));
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(5, 1, 2).payload()),
            CellsStep::RequestRepaint
        );
    }

    #[test]
    fn a_malformed_payload_requests_one_repaint_and_never_panics() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 1);
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 1).text(0, "ok", plain()),
        );
        let mut bad = Fb::delta(4, 1, 2).text(0, "zz", plain()).payload();
        bad.truncate(bad.len() - 3);
        assert_eq!(
            feed(&mut state, &mut screen, &bad),
            CellsStep::RequestRepaint
        );
        assert!(matches!(
            feed(&mut state, &mut screen, b"garbage"),
            CellsStep::DecodeFailed(_)
        ));
        assert!(matches!(
            feed(&mut state, &mut screen, &[]),
            CellsStep::DecodeFailed(_)
        ));
        assert_eq!(crate::screen_text::row_text(&screen, 0), "ok");
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 1).text(0, "ok2", plain()),
        );
        assert!(!state.awaiting_resync);
    }

    #[test]
    fn cursor_shapes_blink_view_and_sync_flags_come_from_the_header() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 2);
        let ap = applied(
            &mut state,
            &mut screen,
            Fb::full(4, 2)
                .cursor_wide_tail(3, 1, WireCursorShape::BlockHollow, true, true)
                .flags(cells_flags::SYNC_ACTIVE),
        );
        assert!(ap.sync_active && state.sync_active);
        assert_eq!(
            screen.cursor,
            Cursor {
                col: 3,
                row: 1,
                visible: true,
                shape: CursorShape::BlockHollow,
                blink: true,
                wide_tail: true,
            }
        );
        applied(
            &mut state,
            &mut screen,
            Fb::delta(4, 2, 2).cursor(1, 0, WireCursorShape::Bar, false),
        );
        assert_eq!(screen.cursor.shape, CursorShape::Bar);
        assert!(!screen.cursor.wide_tail);
        assert!(!state.sync_active);
        applied(
            &mut state,
            &mut screen,
            Fb::delta(4, 2, 3).cursor(1, 0, WireCursorShape::Underline, false),
        );
        assert_eq!(screen.cursor.shape, CursorShape::Underline);
        let ap = applied(
            &mut state,
            &mut screen,
            Fb::full(4, 2)
                .text(0, "old", plain())
                .flags(cells_flags::VIEW),
        );
        assert!(ap.view);
        assert!(!screen.cursor.visible);
    }

    #[test]
    fn a_theme_without_a_cursor_color_resolves_to_none_unless_osc_12() {
        let theme = Theme {
            cursor: 0,
            ..Theme::default()
        };
        let mut state = CellsState::new(&theme);
        let mut screen = Screen::new(2, 1);
        applied(&mut state, &mut screen, Fb::full(2, 1));
        assert_eq!(screen.cursor_color, 0);
        let mut fb = Fb::full(2, 1).colors(ColorOverrides {
            cursor: ColorSpec::Rgb(1, 2, 3),
            ..ColorOverrides::default()
        });
        fb.f.header.frame_id = 1;
        applied(&mut state, &mut screen, fb);
        assert_eq!(screen.cursor_color, rgb(1, 2, 3));
    }

    #[test]
    fn reset_forgets_the_stream_and_the_mirror() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 1);
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 1).text(0, "a", plain()),
        );
        state.last_cells_seq = Some(7);
        state.reset();
        assert_eq!(state.last_frame_id, None);
        assert_eq!(state.last_cells_seq, None);
        assert!(!state.awaiting_resync && !state.sync_active);
        assert_eq!(state.re_resolve_theme(&odd_theme(true), &mut screen), None);
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 1, 2).payload()),
            CellsStep::RequestRepaint
        );
    }

    #[test]
    fn cluster_compaction_never_wedges_at_limit_via_delta_or_same_size_full() {
        // Test with a small limit (8) so both delta-clear and same-size-FULL paths hit the
        // exact limit while >50% live, then clear, then intern brand-new graphemes cleanly.
        let mut state = CellsState::new(&Theme::default());
        state.cluster_limit = 8;
        state.cluster_compact_min = 4;
        let mut screen = Screen::new(8, 2);

        // Fill all 8 slots on row 0 (live == 8 == limit; n <= 2*live so post-apply skips compact).
        let mut fb = Fb::full(8, 2);
        let style_idx = fb.style(plain());
        let mut row0_cells = Vec::new();
        for i in 0..8u32 {
            let c = format!("e\u{0301}{}", char::from_u32('a' as u32 + i).unwrap());
            let cid = fb.cluster(&c);
            row0_cells.push(WireCell {
                content: cid,
                style_idx,
                width: 1,
            });
        }
        fb.f.rows.push(WireRow {
            row_y: 0,
            flags: 0,
            cells: row0_cells,
        });
        applied(&mut state, &mut screen, fb);
        assert_eq!(screen.clusters.len(), 8);

        // Path 1: clear row 0 via a delta (live becomes 0), then arrive with a brand-new cluster
        // in another delta: compaction MUST run on demand and intern the full grapheme!
        let mut clear_delta = Fb::delta(8, 2, 2);
        clear_delta.f.rows.push(WireRow {
            row_y: 0,
            flags: 0,
            cells: vec![],
        });
        applied(&mut state, &mut screen, clear_delta);
        assert_eq!(
            screen.clusters.len(),
            0,
            "dead clusters reclaimed after delta clear"
        );

        let mut new_delta = Fb::delta(8, 2, 3);
        let si = new_delta.style(plain());
        let cid = new_delta.cluster("👨‍👩‍👧‍👦");
        new_delta.f.rows.push(WireRow {
            row_y: 0,
            flags: 0,
            cells: vec![
                WireCell {
                    content: cid,
                    style_idx: si,
                    width: 2,
                },
                WireCell {
                    content: 0,
                    style_idx: si,
                    width: 0,
                },
            ],
        });
        applied(&mut state, &mut screen, new_delta);
        assert_eq!(screen.content_str(&screen.row(0)[0]), "👨‍👩‍👧‍👦");

        // Path 2: refill to limit again, then overwrite via same-size FULL with a DIFFERENT
        // cluster landing at index 0: must not wedge AND must mark cell (0,0) rewritten (no alias!).
        let mut refill = Fb::full(8, 2);
        let si2 = refill.style(plain());
        let mut cells2 = Vec::new();
        for i in 0..8u32 {
            let c = format!("a\u{0308}{}", char::from_u32('A' as u32 + i).unwrap());
            let cid = refill.cluster(&c);
            cells2.push(WireCell {
                content: cid,
                style_idx: si2,
                width: 1,
            });
        }
        refill.f.rows.push(WireRow {
            row_y: 0,
            flags: 0,
            cells: cells2,
        });
        applied(&mut state, &mut screen, refill);
        assert_eq!(screen.clusters.len(), 8);

        let mut same_size_full = Fb::full(8, 2);
        let si3 = same_size_full.style(plain());
        let cid3 = same_size_full.cluster("o\u{0302}!");
        same_size_full.f.rows.push(WireRow {
            row_y: 0,
            flags: 0,
            cells: vec![WireCell {
                content: cid3,
                style_idx: si3,
                width: 1,
            }],
        });
        let ap = applied(&mut state, &mut screen, same_size_full);
        assert!(
            ap.changed,
            "same-size FULL with different cluster at idx 0 must mark changed"
        );
        assert_eq!(screen.content_str(&screen.row(0)[0]), "o\u{0302}!");
        assert_eq!(screen.clusters.len(), 1);
        assert!(
            !ap.fill.rewritten_cols.is_empty() && ap.fill.rewritten_cols[0].0 == 0,
            "rewritten_cols must include column 0 when cluster index 0 changed: {:?}",
            ap.fill.rewritten_cols
        );
    }

    #[test]
    fn repaint_failure_unlocks_resync_and_persistent_decode_failure_surfaces_error() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 2);
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 2).text(0, "ok", plain()),
        );

        // Gap requests repaint once, then drops further deltas.
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 2, 5).payload()),
            CellsStep::RequestRepaint
        );
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 2, 6).payload()),
            CellsStep::Dropped
        );
        // If Op::Repaint fails, on_repaint_failed() unlocks retry on the next delta.
        state.on_repaint_failed();
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 2, 7).payload()),
            CellsStep::RequestRepaint
        );

        // Two consecutive malformed payloads surface DecodeFailed (no storm, visible error).
        state.on_repaint_failed();
        assert_eq!(
            feed(&mut state, &mut screen, &[0u8; 4]),
            CellsStep::RequestRepaint
        );
        assert!(matches!(
            feed(&mut state, &mut screen, &[0u8; 4]),
            CellsStep::DecodeFailed(_)
        ));
        // Valid FULL recovers cleanly.
        assert!(matches!(
            feed(
                &mut state,
                &mut screen,
                &Fb::full(4, 2).text(0, "back", plain()).payload()
            ),
            CellsStep::Applied(_)
        ));
        assert_eq!(state.consecutive_decode_failures, 0);

        // Oversized 4096x4096 FULL (52 B) is refused before allocating 16.7M cells.
        let huge = Fb::full(4096, 4096).payload();
        assert_eq!(
            feed(&mut state, &mut screen, &huge),
            CellsStep::RequestRepaint
        );
        assert!(matches!(
            feed(&mut state, &mut screen, &huge),
            CellsStep::DecodeFailed(ref msg) if msg.contains("viewer limit")
        ));
    }

    /// A daemon lag whose resync `FULL` was among the frames an overflow dropped, and a session
    /// thread that then gave up asking (three refusals): the next delta asks for the screen,
    /// because nobody else will.
    #[test]
    fn a_gap_given_up_on_after_a_lag_asks_at_the_next_delta() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 2);
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 2).text(0, "old", plain()),
        );
        state.on_lagged();
        state.on_frames_dropped();
        // While the session thread is asking, deltas are dropped without a request of their own.
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 2, 6).payload()),
            CellsStep::Dropped
        );
        state.on_repaint_failed();
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 2, 7).payload()),
            CellsStep::RequestRepaint,
            "a delta with no base is dropped and nobody asks for the screen"
        );
    }

    #[test]
    fn on_lagged_drops_stray_deltas_without_repaint_and_marks_resync_full() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(4, 2);
        applied(
            &mut state,
            &mut screen,
            Fb::full(4, 2).text(0, "old", plain()),
        );
        state.on_lagged();
        assert_eq!(state.last_frame_id, None);
        // Stray delta before daemon's post-lag FULL drops without requesting a duplicate repaint.
        assert_eq!(
            feed(&mut state, &mut screen, &Fb::delta(4, 2, 2).payload()),
            CellsStep::Dropped
        );
        // Daemon's resync FULL applies and restores delta tracking.
        assert!(matches!(
            feed(
                &mut state,
                &mut screen,
                &Fb::full(4, 2).text(0, "new", plain()).payload()
            ),
            CellsStep::Applied(Applied { full: true, .. })
        ));
        assert!(matches!(
            feed(
                &mut state,
                &mut screen,
                &Fb::delta(4, 2, 2).text(1, "d2", plain()).payload()
            ),
            CellsStep::Applied(Applied { full: false, .. })
        ));
    }

    #[test]
    fn hyperlink_deltas_use_o1_index_and_stay_consistent_across_gc() {
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(80, 4);
        applied(&mut state, &mut screen, Fb::full(80, 4));
        // Add 200 distinct URIs across deltas and verify reuse + GC stays exact.
        for step in 0..200u64 {
            let mut fb = Fb::delta(80, 4, step + 2).text(0, "link", plain());
            let uri = format!("https://example.org/item/{step}");
            fb.f.header.flags |= cells_flags::HAS_HYPERLINKS;
            fb.f.hyperlinks = Some(WireHyperlinks {
                uris: vec![uri.clone()],
                spans: vec![WireLinkSpan {
                    row: 0,
                    start_col: 0,
                    end_col: 4,
                    uri_idx: 0,
                }],
            });
            applied(&mut state, &mut screen, fb);
            assert_eq!(screen.hyperlink_at(0, 0), Some(uri.as_str()));
        }
        assert!(
            screen.hyperlinks.len() <= 34,
            "gc_hyperlinks must keep table bounded, got {}",
            screen.hyperlinks.len()
        );
    }

    #[test]
    fn arbitrary_decoded_frames_never_panic_in_apply() {
        // Fuzz CellsState::apply across varied dimensions, scrolls, styles, clusters, and links.
        let mut state = CellsState::new(&Theme::default());
        let mut screen = Screen::new(16, 6);
        let mut rng: u64 = 0x517c_c1b7_2722_0a95;
        let mut next = || {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            rng.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let mut fid = 0u64;
        let mut cur_cols = 16u16;
        let mut cur_rows = 6u16;
        for step in 0..250u64 {
            let is_full = step == 0 || (next() % 5 == 0);
            if is_full {
                cur_cols = 4 + (next() % 20) as u16;
                cur_rows = 2 + (next() % 10) as u16;
                fid = 1;
            } else {
                fid += 1;
            }
            let mut fb = if is_full {
                Fb::full(cur_cols, cur_rows)
            } else {
                Fb::delta(cur_cols, cur_rows, fid)
            };
            if !is_full && cur_rows >= 2 && next() % 2 == 0 {
                let top = (next() % u64::from(cur_rows - 1)) as u16;
                let bot = top + 2 + (next() % u64::from(cur_rows - top - 1)) as u16;
                let span = bot - top;
                let mag = 1 + (next() % u64::from(span - 1)) as i16;
                let delta = if next() & 1 == 0 { -mag } else { mag };
                fb = fb.scroll(top, bot, delta);
            }
            let st_idx = fb.style(plain());
            let mut links = Vec::new();
            let mut uris = Vec::new();
            for y in 0..cur_rows {
                if next() % 2 == 0 {
                    continue;
                }
                let mut cells = Vec::new();
                let mut x = 0u16;
                while x < cur_cols {
                    match next() % 4 {
                        0 => {
                            cells.push(WireCell {
                                content: 'a' as u32 + (next() % 26) as u32,
                                style_idx: st_idx,
                                width: 1,
                            });
                            x += 1;
                        }
                        1 if x + 2 <= cur_cols => {
                            let cid = fb.cluster(if next() & 1 == 0 {
                                "👨‍👩‍👧‍👦"
                            } else {
                                "e\u{0301}"
                            });
                            cells.push(WireCell {
                                content: cid,
                                style_idx: st_idx,
                                width: 2,
                            });
                            cells.push(WireCell {
                                content: 0,
                                style_idx: st_idx,
                                width: 0,
                            });
                            x += 2;
                        }
                        _ => {
                            cells.push(WireCell {
                                content: 0,
                                style_idx: st_idx,
                                width: 1,
                            });
                            x += 1;
                        }
                    }
                }
                fb.f.rows.push(WireRow {
                    row_y: y,
                    flags: 0,
                    cells,
                });
                if next() % 3 == 0 {
                    let uid = uris.len() as u16;
                    uris.push(format!("https://ex/{step}/{y}"));
                    links.push(WireLinkSpan {
                        row: y,
                        start_col: 0,
                        end_col: 1,
                        uri_idx: uid,
                    });
                }
            }
            if !links.is_empty() {
                fb.f.header.flags |= cells_flags::HAS_HYPERLINKS;
                fb.f.hyperlinks = Some(WireHyperlinks { uris, spans: links });
            }
            let payload = fb.payload();
            let step_res = feed(&mut state, &mut screen, &payload);
            assert!(matches!(step_res, CellsStep::Applied(_)));
            // Every cluster, style, and hyperlink index stored in `screen` must be in bounds.
            assert!(!screen.styles.is_empty());
            for cell in &screen.cells {
                assert!(usize::from(cell.style) < screen.styles.len());
                if cell.content >= CLUSTER_BASE {
                    assert!(((cell.content - CLUSTER_BASE) as usize) < screen.clusters.len());
                }
            }
            for sp in &screen.link_spans {
                assert!((sp.link_id as usize) < screen.hyperlinks.len());
            }
        }
    }

    #[test]
    fn style_compaction_runs_on_full_frames_and_at_threshold_preserving_live_styles() {
        let mut state = CellsState::new(&Theme::default());
        state.style_compact_min = 64;
        let mut screen = Screen::new(4, 2);

        let kept = st(
            ColorSpec::Rgb(11, 22, 33),
            ColorSpec::Rgb(44, 55, 66),
            D,
            a::BOLD,
        );
        applied(&mut state, &mut screen, Fb::full(4, 2).text(1, "K", kept));

        // Churn 100 distinct styles on row 0 across deltas -> triggers compaction at 64.
        for i in 0..100u8 {
            let s = st(ColorSpec::Rgb(i, i.wrapping_mul(3), 99), D, D, 0);
            applied(
                &mut state,
                &mut screen,
                Fb::delta(4, 2, u64::from(i) + 2).text(0, "X", s),
            );
            assert!(
                screen.styles.len() < 64,
                "styles should compact below threshold at step {i}, got {}",
                screen.styles.len()
            );
            let k_st = screen.cell_style(&screen.row(1)[0]);
            assert_eq!(k_st.fg, rgb(11, 22, 33));
            assert_eq!(k_st.bg, rgb(44, 55, 66));
            assert_eq!(k_st.attrs, a::BOLD);
        }

        // A FULL frame dropping row 0's style compacts immediately and bumps styles_gen.
        let gen_before = screen.styles_gen;
        let len_before = screen.styles.len();
        assert!(len_before >= 3);
        applied(&mut state, &mut screen, Fb::full(4, 2).text(1, "K", kept));
        assert_eq!(screen.styles.len(), 2, "only BLANK and kept should remain");
        assert!(screen.styles_gen > gen_before);
        let k_st = screen.cell_style(&screen.row(1)[0]);
        assert_eq!(k_st.fg, rgb(11, 22, 33));
        assert_eq!(k_st.bg, rgb(44, 55, 66));
    }

    #[test]
    fn str_index_handles_hash_collisions_and_rebuild_without_cloning_keys() {
        let table = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let mut idx = StrIndex::default();
        idx.insert_hash(7, 0);
        idx.insert_hash(7, 1);
        idx.insert_hash(7, 2);
        assert_eq!(idx.len(), 3);
        assert_eq!(idx.get_with_hash(&table, 7, "a"), Some(0));
        assert_eq!(idx.get_with_hash(&table, 7, "b"), Some(1));
        assert_eq!(idx.get_with_hash(&table, 7, "c"), Some(2));
        assert_eq!(idx.get_with_hash(&table, 7, "d"), None);
        idx.rebuild(&table);
        assert_eq!(idx.len(), 3);
        for (i, s) in table.iter().enumerate() {
            let h = idx.hash_str(s);
            assert_eq!(idx.get_with_hash(&table, h, s), Some(i as u32));
        }
    }
}

#[cfg(test)]
pub(crate) mod fuzz;
#[cfg(test)]
mod verify_cells;
