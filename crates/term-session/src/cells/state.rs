//! Lifecycle, ordering, resync recovery, and theme re-resolution state for [`CellsState`].

use super::intern::{ClusterTable, HyperlinkTable, CLUSTER_COMPACT_MIN, CLUSTER_LIMIT};
use super::style::{build_resolver, StyleScratch, StyleTable};
use crate::session::ScreenFillDelta;
use glyph_vt::Theme;
use term_cells::{Cell, Cursor, CursorShape, Screen, StyleResolver};
use termd_client::cells::{decode_cells, CellsFrame, ColorOverrides, WireCursorShape};

/// Maximum total grid cells accepted by the viewer mirror (2 Mi cells, matching the 16 MiB
/// wire frame ceiling at 8 B/cell; bounds untrusted 52-byte `4096x4096` FULL allocation bombs).
const MAX_VIEWER_CELLS: usize = 2 * 1024 * 1024;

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

/// Reusable per-frame scratch buffers owned by [`CellsState`] to avoid steady-state allocations.
#[derive(Default)]
pub(super) struct ApplyScratch {
    pub(super) row: Vec<Cell>,
    pub(super) rewritten: Vec<(u16, u16)>,
    pub(super) style: StyleScratch,
    pub(super) wire_style_map: Vec<Option<u16>>,
    pub(super) cluster_map: Vec<Option<u32>>,
}

/// The per-session style-indexed `mode: "cells"` consumer (single writer: the session worker
/// thread). Writes 8 B [`Cell`]s and [`term_cells::StyleEntry`] palettes directly into [`Screen`].
pub(crate) struct CellsState {
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) color_overrides: ColorOverrides,
    pub(super) reverse_video: bool,
    pub(crate) last_frame_id: Option<u64>,
    /// `seq` of the last live frame counted into `bytes_parsed`.
    pub(crate) last_cells_seq: Option<u64>,
    pub(crate) sync_active: bool,
    pub(crate) awaiting_resync: bool,
    /// Set on `Event::Lagged`: daemon guarantees `EVENT state` -> `CELLS (FULL)` without any
    /// client `Op::Repaint`, so stray pre-resync deltas drop quietly and the `FULL` is a
    /// lifecycle resync boundary.
    pub(super) lag_resync_pending: bool,
    /// Consecutive decode/ceiling failures since the last successfully applied frame.
    pub(super) consecutive_decode_failures: u32,
    pub(super) theme: Theme,
    pub(super) resolver: StyleResolver,
    pub(super) styles: StyleTable,
    pub(super) clusters: ClusterTable,
    pub(super) cluster_limit: usize,
    pub(super) cluster_compact_min: usize,
    pub(super) hyperlinks: HyperlinkTable,
    pub(super) scratch: ApplyScratch,
}

impl CellsState {
    pub(crate) fn new(theme: &Theme) -> Self {
        let color_overrides = ColorOverrides::default();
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
            styles: StyleTable::new(),
            clusters: ClusterTable::default(),
            cluster_limit: CLUSTER_LIMIT,
            cluster_compact_min: CLUSTER_COMPACT_MIN,
            hyperlinks: HyperlinkTable::default(),
            scratch: ApplyScratch::default(),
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
        self.styles.reset();
        self.clusters.clear();
        self.hyperlinks.clear();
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
        self.clusters.record_len(screen);
        self.hyperlinks.record_len(screen);
        self.styles.record_screen_sync(screen);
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
        self.styles.mark_resolver_dirty();
        if !self.mirrors(screen) {
            return None;
        }
        self.styles.adopt(&self.resolver, screen);
        let gen0 = screen.generation;
        let mut rewritten = std::mem::take(&mut self.scratch.rewritten);
        rewritten.clear();
        rewritten.resize(usize::from(self.rows), (0u16, 0u16));
        self.styles.re_resolve_screen(
            (self.cols, self.rows),
            &self.resolver,
            screen,
            &mut rewritten,
            &mut self.scratch.style,
        );
        self.styles.clear_resolver_dirty();
        if self.store_defaults(screen) && screen.generation == gen0 {
            screen.generation += 1;
        }
        self.styles.record_screen_sync(screen);
        let rewritten_cols = trimmed_rewritten_vec(&rewritten);
        self.scratch.rewritten = rewritten;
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
    pub(super) fn set_colors(
        &mut self,
        colors: Option<&ColorOverrides>,
        full: bool,
        reverse: bool,
    ) -> bool {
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
            self.styles.mark_resolver_dirty();
            true
        }
    }
}

/// Drops trailing untouched rows (`ScreenFillDelta::rewritten_cols` convention) into a minimal
/// slice copy (returns an empty unallocated `Vec` when no row changed).
pub(super) fn trimmed_rewritten_vec(rw: &[(u16, u16)]) -> Vec<(u16, u16)> {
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
pub(super) fn trim_rewritten(mut rw: Vec<(u16, u16)>) -> Vec<(u16, u16)> {
    let len = rw
        .iter()
        .rposition(|&(lo, hi)| lo < hi)
        .map_or(0, |i| i + 1);
    rw.truncate(len);
    rw
}

fn loud(msg: &str) {
    log::warn!("{msg}");
    eprintln!("term-session: {msg}");
}
