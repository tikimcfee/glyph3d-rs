//! Protocol 1.11 `CELLS` (`0x86`) consumer: the semantic cell mirror behind a `mode: "cells"`
//! session.
//!
//! `g3d-termd` owns VT parsing; a cells subscription receives its visible grid as `CELLS`
//! frames carrying *semantic* colors (theme default, palette index, or RGB) and style bits.
//! [`CellsState`] keeps one compact [`SemanticCell`] per grid cell (~20 B) so a local
//! [`Theme`] switch, `bold_is_bright`, an OSC 4/10/11/12 override change (`HAS_COLORS`) or
//! DECSCNM (`REVERSE_VIDEO`) re-resolves the whole [`Screen`] at zero round trips.
//!
//! Resolution is cell-for-cell `glyph-vt`'s (`Vt::fill` / `resolve_styled_cell`):
//! - the 256-color palette is the theme's 16 colors, the xterm 6×6×6 cube and the gray ramp,
//!   overlaid by the program's OSC 4 entries;
//! - panel fg/bg are the OSC 10/11 overrides or the theme's, swapped under DECSCNM;
//! - `fg` Default → panel fg, palette `0..8` brightened under bold when `bold_is_bright`;
//!   `bg` Default → `0` (no fill); `ul` only under an active underline with a named color;
//! - INVERSE swaps after that, CONCEAL blanks the content, a wide tail copies its head's style;
//! - blank and omitted cells are `default_resolved_cell` (`fg = panel fg`, everything else 0).
//!
//! Ordering and recovery: deltas must carry `frame_id == last + 1` at the mirror's size. A gap,
//! a size mismatch or an undecodable payload logs loudly and asks for exactly one `Op::Repaint`
//! ([`CellsStep::RequestRepaint`]); deltas are then dropped until the next `FULL` frame.

use crate::session::ScreenFillDelta;
use glyph_vt::Theme;
use std::collections::HashMap;
use term_cells::{attrs, rgb, Cell, Cursor, CursorShape, LinkSpan, Screen, CLUSTER_BASE};
use termd_client::cells::{
    decode_cells, CellsFrame, ColorOverrides, ColorSpec, ScrollShift, WireCursorShape, WireStyle,
    CELLS_CLUSTER_BASE,
};

/// Most multi-codepoint clusters interned into [`Screen::clusters`] (`glyph-vt`'s limit); past
/// it a cluster falls back to its first scalar, as `glyph-vt` does.
const CLUSTER_LIMIT: usize = 65_536;
/// Interned clusters below this count are never compacted.
const CLUSTER_COMPACT_MIN: usize = 4096;
/// Maximum total grid cells accepted by the viewer mirror (2 Mi cells, matching the 16 MiB
/// wire frame ceiling at 8 B/cell; bounds untrusted 52-byte `4096x4096` FULL allocation bombs).
const MAX_VIEWER_CELLS: usize = 2 * 1024 * 1024;

/// One grid cell as the daemon described it, before theme resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SemanticCell {
    /// `0`, a Unicode scalar, or `CLUSTER_BASE + index` into [`Screen::clusters`] (already
    /// interned; `0` under CONCEAL).
    pub(crate) content: u32,
    pub(crate) fg: ColorSpec,
    pub(crate) bg: ColorSpec,
    pub(crate) ul: ColorSpec,
    pub(crate) attrs: u16,
    pub(crate) width: u8,
}

impl SemanticCell {
    pub(crate) const BLANK: Self = Self {
        content: 0,
        fg: ColorSpec::Default,
        bg: ColorSpec::Default,
        ul: ColorSpec::Default,
        attrs: 0,
        width: 1,
    };
}

/// Theme + overrides resolved into the colors a [`Cell`] carries.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Resolver {
    palette: [u32; 256],
    panel_fg: u32,
    panel_bg: u32,
    cursor_color: u32,
    bold_is_bright: bool,
}

impl Resolver {
    fn new(theme: &Theme, overrides: &ColorOverrides, reverse_video: bool) -> Self {
        let mut palette = base_palette(theme);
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
        Self {
            palette,
            panel_fg,
            panel_bg,
            cursor_color,
            bold_is_bright: theme.bold_is_bright,
        }
    }

    fn blank(&self) -> Cell {
        Cell {
            content: 0,
            fg: self.panel_fg,
            bg: 0,
            ul: 0,
            attrs: 0,
            width: 1,
            _pad: 0,
        }
    }

    fn color(&self, spec: ColorSpec) -> Option<u32> {
        match spec {
            ColorSpec::Default => None,
            ColorSpec::Palette(i) => Some(self.palette[usize::from(i)]),
            ColorSpec::Rgb(r, g, b) => Some(rgb(r, g, b)),
        }
    }

    fn resolve(&self, sc: &SemanticCell) -> Cell {
        let mut cell_attrs = sc.attrs & !attrs::UNDERLINE_COLOR;
        let has_ul_color =
            attrs::underline(sc.attrs) != attrs::UNDERLINE_NONE && sc.ul != ColorSpec::Default;
        if has_ul_color {
            cell_attrs |= attrs::UNDERLINE_COLOR;
        }
        let bold = cell_attrs & attrs::BOLD != 0;
        let mut fg = match sc.fg {
            ColorSpec::Palette(i) if self.bold_is_bright && bold && i < 8 => {
                self.palette[usize::from(i) + 8]
            }
            spec => self.color(spec).unwrap_or(self.panel_fg),
        };
        let mut bg = self.color(sc.bg).unwrap_or(0);
        let ul = if has_ul_color {
            self.color(sc.ul).unwrap_or(0)
        } else {
            0
        };
        if cell_attrs & attrs::INVERSE != 0 {
            let text_color = if bg != 0 { bg } else { self.panel_bg };
            bg = fg;
            fg = text_color;
        }
        Cell {
            content: if cell_attrs & attrs::CONCEAL != 0 {
                0
            } else {
                sc.content
            },
            fg,
            bg,
            ul,
            attrs: cell_attrs,
            width: sc.width,
            _pad: 0,
        }
    }

    /// Resolves one semantic row into `out`, copying each wide head's style onto its tail
    /// (`glyph-vt` `resolve_row`).
    fn resolve_row(&self, row: &[SemanticCell], out: &mut Vec<Cell>) {
        out.clear();
        out.extend(row.iter().map(|sc| self.resolve(sc)));
        for x in 1..out.len() {
            if out[x].width == 0 && out[x - 1].width == 2 {
                out[x] = Cell {
                    content: 0,
                    width: 0,
                    ..out[x - 1]
                };
            }
        }
    }
}

/// `pack_rgb(unpack_rgb(c))`: the color with alpha forced opaque.
const fn opaque(c: u32) -> u32 {
    c | 0xff00_0000
}

/// `glyph-vt`'s base palette: the theme's 16 colors, the xterm 6×6×6 cube, the gray ramp.
fn base_palette(theme: &Theme) -> [u32; 256] {
    let mut p = [0u32; 256];
    for (dst, &src) in p.iter_mut().zip(theme.palette.iter()) {
        *dst = opaque(src);
    }
    let level = |v: usize| -> u8 {
        if v == 0 {
            0
        } else {
            (v * 40 + 55) as u8
        }
    };
    for r in 0..6usize {
        for g in 0..6usize {
            for b in 0..6usize {
                p[16 + r * 36 + g * 6 + b] = rgb(level(r), level(g), level(b));
            }
        }
    }
    for i in 0..24usize {
        let v = (i * 10 + 8) as u8;
        p[232 + i] = rgb(v, v, v);
    }
    p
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

/// The per-session semantic mirror of a `mode: "cells"` subscription (single writer: the
/// session worker thread).
pub(crate) struct CellsState {
    cols: u16,
    rows: u16,
    color_overrides: ColorOverrides,
    reverse_video: bool,
    cells: Vec<SemanticCell>,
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
    resolver: Resolver,
    /// Interned cluster text → `CLUSTER_BASE + index` into [`Screen::clusters`].
    cluster_ids: HashMap<String, u32>,
    /// `screen.clusters.len()` as this mirror last left it; any other length means someone else
    /// (`glyph-vt`, a disconnect clear) rewrote the list and the interning map is stale.
    clusters_len: usize,
    /// True once any cluster-bearing cell has been overwritten or scrolled off since the last
    /// compaction scan, so dead clusters can be reclaimed even without new clusters arriving.
    clusters_dropped: bool,
    cluster_limit: usize,
    cluster_compact_min: usize,
    /// Interned hyperlink URI → index into [`Screen::hyperlinks`] (`O(1)` delta lookup).
    hyperlink_ids: HashMap<String, u32>,
    /// `screen.hyperlinks.len()` as this mirror last left it.
    hyperlinks_len: usize,
    row_scratch: Vec<Cell>,
    rewritten_scratch: Vec<(u16, u16)>,
}

impl CellsState {
    pub(crate) fn new(theme: &Theme) -> Self {
        let color_overrides = ColorOverrides::default();
        Self {
            cols: 0,
            rows: 0,
            resolver: Resolver::new(theme, &color_overrides, false),
            color_overrides,
            reverse_video: false,
            cells: Vec::new(),
            last_frame_id: None,
            last_cells_seq: None,
            sync_active: false,
            awaiting_resync: false,
            lag_resync_pending: false,
            consecutive_decode_failures: 0,
            theme: theme.clone(),
            cluster_ids: HashMap::new(),
            clusters_len: 0,
            clusters_dropped: false,
            cluster_limit: CLUSTER_LIMIT,
            cluster_compact_min: CLUSTER_COMPACT_MIN,
            hyperlink_ids: HashMap::new(),
            hyperlinks_len: 0,
            row_scratch: Vec::new(),
            rewritten_scratch: Vec::new(),
        }
    }

    /// Forgets the stream position and the mirror (leaving `Live`, or falling back to raw):
    /// the next frame must be a `FULL`.
    pub(crate) fn reset(&mut self) {
        self.cols = 0;
        self.rows = 0;
        self.cells.clear();
        self.color_overrides = ColorOverrides::default();
        self.reverse_video = false;
        self.resolver = Resolver::new(&self.theme, &self.color_overrides, false);
        self.last_frame_id = None;
        self.last_cells_seq = None;
        self.sync_active = false;
        self.awaiting_resync = false;
        self.lag_resync_pending = false;
        self.consecutive_decode_failures = 0;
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
                _ => CursorShape::Block,
            },
            blink: h.cursor_blink(),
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
        CellsStep::Applied(Applied {
            full: h.is_full(),
            view: h.is_view(),
            seq: h.seq,
            sync_active: h.is_sync_active(),
            changed: screen.generation != gen0,
            fill,
        })
    }

    /// Re-resolves the whole screen under `theme` (0 RTT). Returns the fill delta when any
    /// cell or default color changed.
    pub(crate) fn re_resolve_theme(
        &mut self,
        theme: &Theme,
        screen: &mut Screen,
    ) -> Option<ScreenFillDelta> {
        self.theme = theme.clone();
        let next = Resolver::new(&self.theme, &self.color_overrides, self.reverse_video);
        if next == self.resolver {
            return None;
        }
        self.resolver = next;
        if !self.mirrors(screen) {
            return None;
        }
        let gen0 = screen.generation;
        let mut rewritten = std::mem::take(&mut self.rewritten_scratch);
        rewritten.clear();
        rewritten.resize(usize::from(self.rows), (0u16, 0u16));
        for r in 0..self.rows {
            rewritten[usize::from(r)] = self.resolve_into_screen(r, screen, None);
        }
        if self.store_defaults(screen) && screen.generation == gen0 {
            screen.generation += 1;
        }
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
            && self.cells.len() == usize::from(self.cols) * usize::from(self.rows)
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
        let next = Resolver::new(&self.theme, &self.color_overrides, self.reverse_video);
        if next == self.resolver {
            false
        } else {
            self.resolver = next;
            true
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
        self.cells.clear();
        self.cells
            .resize(usize::from(cols) * usize::from(rows), SemanticCell::BLANK);
        self.set_colors(frame.colors.as_ref(), true, h.is_reverse_video());

        let mut wrapped = vec![false; usize::from(rows)];
        let mut cluster_map = vec![None; frame.clusters.len()];
        for row in &frame.rows {
            self.store_wire_row(row, frame, screen, &mut cluster_map);
            wrapped[usize::from(row.row_y)] = row.is_soft_wrapped();
        }
        let mut rewritten = std::mem::take(&mut self.rewritten_scratch);
        rewritten.clear();
        rewritten.resize(usize::from(rows), (0u16, 0u16));
        for r in 0..rows {
            rewritten[usize::from(r)] =
                self.resolve_into_screen(r, screen, Some(wrapped[usize::from(r)]));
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

        // Compact on demand before interning new delta clusters so reaching `cluster_limit`
        // after earlier clusters scrolled off or cleared never wedges future interning.
        if !frame.clusters.is_empty()
            && screen.clusters.len().saturating_add(frame.clusters.len()) > self.cluster_limit
        {
            self.compact_clusters(screen, Some(&mut rewritten[..]), true);
        }

        let mut cluster_map = vec![None; frame.clusters.len()];
        for row in &frame.rows {
            self.store_wire_row(row, frame, screen, &mut cluster_map);
        }
        let mut wrapped_by_row = frame.rows.iter().map(|r| (r.row_y, r.is_soft_wrapped()));
        let mut next_dirty = wrapped_by_row.next();
        for r in 0..rows {
            let wrapped = match next_dirty {
                Some((y, w)) if y == r => {
                    next_dirty = wrapped_by_row.next();
                    Some(w)
                }
                _ => None,
            };
            if wrapped.is_none() && !recolor {
                continue;
            }
            let span = self.resolve_into_screen(r, screen, wrapped);
            let slot = &mut rewritten[usize::from(r)];
            *slot = union_span(*slot, span);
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
                    *slot = match self.hyperlink_ids.get(uri.as_str()) {
                        Some(&id) => id,
                        None => {
                            let id = screen.hyperlinks.len() as u32;
                            screen.hyperlinks.push(uri.clone());
                            self.hyperlink_ids.insert(uri.clone(), id);
                            id
                        }
                    };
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

    /// Shifts rows `[top, bottom)` by `delta` in the mirror, the screen's cells, soft-wrap
    /// flags and link spans, blanking the vacated rows and stamping every row in the region.
    fn apply_scroll(&mut self, s: ScrollShift, screen: &mut Screen) {
        let cols = usize::from(self.cols);
        let (top, bottom) = (usize::from(s.top), usize::from(s.bottom));
        let k = usize::from(s.delta.unsigned_abs());
        let blank = self.resolver.blank();
        let (src, dst, vacated) = if s.delta < 0 {
            (top + k..bottom, top, bottom - k..bottom)
        } else {
            (top..bottom - k, top + k, top..top + k)
        };
        let cell_src = src.start * cols..src.end * cols;
        self.cells.copy_within(cell_src.clone(), dst * cols);
        screen.cells.copy_within(cell_src, dst * cols);
        screen.wrapped.copy_within(src, dst);
        self.cells[vacated.start * cols..vacated.end * cols].fill(SemanticCell::BLANK);
        screen.cells[vacated.start * cols..vacated.end * cols].fill(blank);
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

    /// Writes one wire row into the mirror (columns past `cell_count` become blank).
    fn store_wire_row(
        &mut self,
        row: &termd_client::cells::WireRow,
        frame: &CellsFrame,
        screen: &mut Screen,
        cluster_map: &mut [Option<u32>],
    ) {
        let cols = usize::from(self.cols);
        let base = usize::from(row.row_y) * cols;
        for x in 0..cols {
            let sc = match row.cells.get(x) {
                None => SemanticCell::BLANK,
                Some(wc) => {
                    let style: &WireStyle = &frame.styles[usize::from(wc.style_idx)];
                    let content = if wc.content == 0 || style.attrs & attrs::CONCEAL != 0 {
                        0
                    } else if wc.content < CELLS_CLUSTER_BASE {
                        wc.content
                    } else {
                        let idx = (wc.content - CELLS_CLUSTER_BASE) as usize;
                        match cluster_map[idx] {
                            Some(c) => c,
                            None => {
                                let c = self.intern(&frame.clusters[idx], screen);
                                cluster_map[idx] = Some(c);
                                c
                            }
                        }
                    };
                    SemanticCell {
                        content,
                        fg: style.fg,
                        bg: style.bg,
                        ul: style.ul,
                        attrs: style.attrs,
                        width: wc.width,
                    }
                }
            };
            if self.cells[base + x].content >= CLUSTER_BASE {
                self.clusters_dropped = true;
            }
            self.cells[base + x] = sc;
        }
    }

    /// `glyph-vt` cluster rule: one scalar stays a scalar, more are interned (stable index),
    /// past the limit the first scalar stands in.
    fn intern(&mut self, text: &str, screen: &mut Screen) -> u32 {
        let mut chars = text.chars();
        let first = chars.next().map_or(0, u32::from);
        if chars.next().is_none() {
            return first;
        }
        if let Some(&id) = self.cluster_ids.get(text) {
            return id;
        }
        if screen.clusters.len() >= self.cluster_limit {
            return first;
        }
        let id = CLUSTER_BASE + screen.clusters.len() as u32;
        screen.clusters.push(text.to_owned());
        self.cluster_ids.insert(text.to_owned(), id);
        id
    }

    /// Rebuilds the interning map from `screen.clusters` when someone else (`glyph-vt` before a
    /// raw → cells switch, a disconnect clear) rewrote the list, so new clusters append to it
    /// and existing indices stay valid.
    fn adopt_clusters(&mut self, screen: &Screen) {
        if screen.clusters.len() == self.clusters_len && self.cluster_ids.len() <= self.clusters_len
        {
            return;
        }
        self.cluster_ids.clear();
        for (i, text) in screen.clusters.iter().enumerate() {
            self.cluster_ids
                .entry(text.clone())
                .or_insert(CLUSTER_BASE + i as u32);
        }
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
        self.hyperlink_ids.clear();
        for (i, uri) in screen.hyperlinks.iter().enumerate() {
            self.hyperlink_ids.entry(uri.clone()).or_insert(i as u32);
        }
        self.hyperlinks_len = screen.hyperlinks.len();
    }

    /// Compacts `screen.clusters` once it is large and mostly unreferenced, remapping the mirror
    /// and the screen and stamping every remapped row.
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
        for sc in &self.cells {
            if sc.content >= CLUSTER_BASE {
                let i = (sc.content - CLUSTER_BASE) as usize;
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
        self.cluster_ids.clear();
        for (i, text) in screen.clusters.iter().enumerate() {
            self.cluster_ids
                .insert(text.clone(), CLUSTER_BASE + i as u32);
        }
        self.clusters_len = screen.clusters.len();
        let cols = usize::from(self.cols);
        for r in 0..self.rows {
            let range = usize::from(r) * cols..(usize::from(r) + 1) * cols;
            let mut min_x: Option<usize> = None;
            let mut max_x: usize = 0;
            for (x, (sc, cell)) in self.cells[range.clone()]
                .iter_mut()
                .zip(screen.cells[range].iter_mut())
                .enumerate()
            {
                if sc.content >= CLUSTER_BASE {
                    let idx = (sc.content - CLUSTER_BASE) as usize;
                    if idx < n {
                        let mapped = remap[idx];
                        if cell.content == sc.content {
                            cell.content = mapped;
                        }
                        sc.content = mapped;
                        if min_x.is_none() {
                            min_x = Some(x);
                        }
                        max_x = x;
                    }
                }
            }
            if let Some(lo) = min_x {
                screen.touch_row(r);
                if let Some(rw) = rewritten.as_deref_mut() {
                    let mut hi = max_x + 1;
                    if hi < cols && self.cells[usize::from(r) * cols + max_x].width == 2 {
                        hi += 1;
                    }
                    let slot = &mut rw[usize::from(r)];
                    *slot = union_span(*slot, (lo as u16, hi as u16));
                }
            }
        }
    }

    /// Resolves mirror row `r` into the screen (and its soft-wrap flag when `wrapped` is
    /// given), touching it when it changed. Returns the rewritten column span (`glyph-vt`
    /// `diff_row_span`).
    fn resolve_into_screen(
        &mut self,
        r: u16,
        screen: &mut Screen,
        wrapped: Option<bool>,
    ) -> (u16, u16) {
        let cols = usize::from(self.cols);
        let base = usize::from(r) * cols;
        let mut scratch = std::mem::take(&mut self.row_scratch);
        self.resolver
            .resolve_row(&self.cells[base..base + cols], &mut scratch);
        let y = usize::from(r);
        let next_wrapped = wrapped.unwrap_or(screen.wrapped[y]);
        let span = diff_row_span(&scratch, screen.row(r), next_wrapped, screen.wrapped[y]);
        if span.0 < span.1 {
            screen.row_mut(r).copy_from_slice(&scratch);
            screen.wrapped[y] = next_wrapped;
            screen.touch_row(r);
        }
        self.row_scratch = scratch;
        span
    }
}

/// `glyph-vt`'s `diff_row_span`: the half-open column range that differs (widened over a wide
/// head), plus the last column when the soft-wrap flag flipped.
fn diff_row_span(
    next: &[Cell],
    prev: &[Cell],
    next_wrapped: bool,
    prev_wrapped: bool,
) -> (u16, u16) {
    let cols = next.len();
    let mut span = (0u16, 0u16);
    if let Some(lo) = (0..cols).find(|&x| next[x] != prev[x]) {
        let hi_inclusive = (lo..cols).rev().find(|&x| next[x] != prev[x]).unwrap_or(lo);
        let mut hi = hi_inclusive + 1;
        if hi < cols && (next[hi_inclusive].width == 2 || prev[hi_inclusive].width == 2) {
            hi += 1;
        }
        span = (lo as u16, hi as u16);
    }
    if next_wrapped != prev_wrapped && cols > 0 {
        span = union_span(span, ((cols - 1) as u16, cols as u16));
    }
    span
}

fn union_span(a: (u16, u16), b: (u16, u16)) -> (u16, u16) {
    if a.0 >= a.1 {
        b
    } else if b.0 >= b.1 {
        a
    } else {
        (a.0.min(b.0), a.1.max(b.1))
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
                assert_eq!(
                    cells.row(r)[c],
                    vt.row(r)[c],
                    "cell ({c},{r}) differs: cells {:?} vs vt {:?}",
                    cells.content_str(&cells.row(r)[c]),
                    vt.content_str(&vt.row(r)[c])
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
        let red_before = screen.row(0)[0].fg;
        let fg_before = screen.row(1)[0].fg;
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
        assert_eq!(screen.row(0)[0].fg, rgb(7, 7, 7));
        assert_eq!(screen.row(1)[0].fg, rgb(9, 9, 9));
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
        assert_eq!(screen.row(1)[0].fg, rgb(9, 9, 9));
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
        assert_eq!(got.row(0)[3].bg, got.row(0)[2].bg, "tail fill");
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
                .cursor(3, 1, WireCursorShape::BlockHollow, true)
                .flags(cells_flags::SYNC_ACTIVE),
        );
        assert!(ap.sync_active && state.sync_active);
        assert_eq!(
            screen.cursor,
            Cursor {
                col: 3,
                row: 1,
                visible: true,
                shape: CursorShape::Block,
                blink: true
            }
        );
        applied(
            &mut state,
            &mut screen,
            Fb::delta(4, 2, 2).cursor(1, 0, WireCursorShape::Bar, false),
        );
        assert_eq!(screen.cursor.shape, CursorShape::Bar);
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
            // Every cluster/hyperlink index stored in `screen` must be in bounds.
            for cell in &screen.cells {
                if cell.content >= CLUSTER_BASE {
                    assert!(((cell.content - CLUSTER_BASE) as usize) < screen.clusters.len());
                }
            }
            for sp in &screen.link_spans {
                assert!((sp.link_id as usize) < screen.hyperlinks.len());
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod fuzz;
#[cfg(test)]
mod verify_cells;
