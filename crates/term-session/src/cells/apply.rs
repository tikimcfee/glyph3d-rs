//! `FULL`, delta, scroll, and wire-row application onto [`Screen`] for [`CellsState`].

use super::state::{trimmed_rewritten_vec, CellsState};
use super::style::{diff_row_span_resolved, wire_style_to_semantic, ResolvedPalette};
use crate::session::ScreenFillDelta;
use term_cells::{attrs, diff_row_span, union_col_span, Cell, Screen, CLUSTER_BASE};
use termd_client::cells::{CellsFrame, ScrollShift, WireRow, WireStyle, CELLS_CLUSTER_BASE};

impl CellsState {
    pub(super) fn apply_full(
        &mut self,
        frame: &CellsFrame,
        screen: &mut Screen,
    ) -> ScreenFillDelta {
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
            self.clusters.clear();
        } else if !screen.clusters.is_empty() {
            self.clusters.mark_dropped();
        }
        self.clusters.adopt(screen);
        self.cols = cols;
        self.rows = rows;
        let old_default_fg = screen.default_fg;
        let recolor = self.set_colors(frame.colors.as_ref(), true, h.is_reverse_video());

        self.scratch.wire_style_map.clear();
        self.scratch.wire_style_map.resize(frame.styles.len(), None);
        self.scratch.cluster_map.clear();
        self.scratch.cluster_map.resize(frame.clusters.len(), None);

        let mut rewritten = std::mem::take(&mut self.scratch.rewritten);
        rewritten.clear();
        rewritten.resize(usize::from(rows), (0u16, 0u16));

        if resized {
            // `screen.resize` already blanked `screen.cells`, cleared `wrapped`, and stamped every
            // `row_gen`; start a fresh compact style table and write dirty rows directly.
            self.styles.reset_screen_table(&self.resolver, screen);
            self.styles.clear_resolver_dirty();

            for row in &frame.rows {
                self.decode_wire_row(row, frame, screen);
                screen.row_mut(row.row_y).copy_from_slice(&self.scratch.row);
                screen.wrapped[usize::from(row.row_y)] = row.is_soft_wrapped();
            }
        } else {
            let adopted_styles = self.styles.adopt(&self.resolver, screen);
            let mut styles_mutated = false;
            if screen.styles.len().saturating_add(frame.styles.len()) >= usize::from(u16::MAX) {
                self.scratch.style.old_styles.clear();
                self.scratch
                    .style
                    .old_styles
                    .extend_from_slice(&screen.styles);
                self.styles.reset_screen_table(&self.resolver, screen);
                styles_mutated = true;
            } else if recolor || adopted_styles || self.styles.is_resolver_dirty() {
                self.scratch.style.old_styles.clear();
                self.scratch
                    .style
                    .old_styles
                    .extend_from_slice(&screen.styles);
                self.resolver.resolve_styles(&mut screen.styles);
                if screen.styles != self.scratch.style.old_styles {
                    screen.styles_gen = screen.styles_gen.wrapping_add(1);
                    styles_mutated = true;
                }
            }
            self.styles.clear_resolver_dirty();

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
                        self.scratch.row.clear();
                        self.scratch.row.resize(cols_usize, Cell::BLANK);
                        false
                    }
                };
                let span = if styles_mutated {
                    diff_row_span_resolved(
                        &self.scratch.row,
                        screen.row(r),
                        ResolvedPalette {
                            styles: &screen.styles,
                            default_fg: self.resolver.panel_fg,
                        },
                        ResolvedPalette {
                            styles: &self.scratch.style.old_styles,
                            default_fg: old_default_fg,
                        },
                        next_wrapped,
                        screen.wrapped[y],
                    )
                } else {
                    diff_row_span(
                        &self.scratch.row,
                        screen.row(r),
                        next_wrapped,
                        screen.wrapped[y],
                    )
                };
                if span.0 < span.1 {
                    screen.row_mut(r).copy_from_slice(&self.scratch.row);
                    screen.wrapped[y] = next_wrapped;
                    screen.touch_row(r);
                    rewritten[y] = span;
                }
            }

            // Reclaim any styles left unreferenced by this FULL frame and remap live cells.
            self.styles
                .compact((cols, rows), screen, Some(&mut rewritten[..]), true);
        }

        self.hyperlinks
            .apply_full(frame.hyperlinks.as_ref(), screen);
        self.clusters.maybe_compact(
            (cols, rows),
            self.cluster_limit,
            self.cluster_compact_min,
            screen,
            (!resized).then_some(&mut rewritten[..]),
        );
        let rewritten_cols = if resized {
            Vec::new()
        } else {
            trimmed_rewritten_vec(&rewritten)
        };
        self.scratch.rewritten = rewritten;

        ScreenFillDelta {
            resized,
            rewritten_cols,
            ..ScreenFillDelta::default()
        }
    }

    pub(super) fn apply_delta(
        &mut self,
        frame: &CellsFrame,
        screen: &mut Screen,
    ) -> ScreenFillDelta {
        let h = &frame.header;
        let (cols, rows) = (self.cols, self.rows);
        self.clusters.adopt(screen);
        self.hyperlinks.adopt(screen);
        let adopted_styles = self.styles.adopt(&self.resolver, screen);
        let mut rewritten = std::mem::take(&mut self.scratch.rewritten);
        rewritten.clear();
        rewritten.resize(usize::from(rows), (0u16, 0u16));
        let mut scrolled_top = 0u32;
        let mut within_margins = false;
        if let Some(s) = frame.scroll {
            self.apply_scroll(s, screen);
            if !screen.clusters.is_empty() {
                self.clusters.mark_dropped();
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
        if recolor || adopted_styles || self.styles.is_resolver_dirty() {
            self.styles.re_resolve_screen(
                (cols, rows),
                &self.resolver,
                screen,
                &mut rewritten,
                &mut self.scratch.style,
            );
            self.styles.clear_resolver_dirty();
        }

        // Compact on demand before interning new delta clusters so reaching `cluster_limit`
        // after earlier clusters scrolled off or cleared never wedges future interning.
        if !frame.clusters.is_empty()
            && screen.clusters.len().saturating_add(frame.clusters.len()) > self.cluster_limit
        {
            self.clusters
                .compact((cols, rows), screen, Some(&mut rewritten[..]), true);
        }

        // Compact styles before `u16::MAX` saturation so dead styles never block new styles.
        let mut compaction_exhausted = false;
        if !frame.styles.is_empty()
            && screen.styles.len().saturating_add(frame.styles.len()) >= usize::from(u16::MAX)
        {
            let before_len = screen.styles.len();
            self.styles
                .compact((cols, rows), screen, Some(&mut rewritten[..]), true);
            if screen.styles.len() >= before_len {
                compaction_exhausted = true;
            }
        }

        self.scratch.wire_style_map.clear();
        self.scratch.wire_style_map.resize(frame.styles.len(), None);
        self.scratch.cluster_map.clear();
        self.scratch.cluster_map.resize(frame.clusters.len(), None);

        for row in &frame.rows {
            if !compaction_exhausted
                && screen.styles.len().saturating_add(usize::from(cols)) >= usize::from(u16::MAX)
            {
                let before_len = screen.styles.len();
                self.styles
                    .compact((cols, rows), screen, Some(&mut rewritten[..]), true);
                self.scratch.wire_style_map.fill(None);
                if screen.styles.len() >= before_len {
                    compaction_exhausted = true;
                }
            }
            self.decode_wire_row(row, frame, screen);
            let r = row.row_y;
            let y = usize::from(r);
            let next_wrapped = row.is_soft_wrapped();
            let span = diff_row_span(
                &self.scratch.row,
                screen.row(r),
                next_wrapped,
                screen.wrapped[y],
            );
            if span.0 < span.1 {
                screen.row_mut(r).copy_from_slice(&self.scratch.row);
                screen.wrapped[y] = next_wrapped;
                screen.touch_row(r);
                let slot = &mut rewritten[y];
                *slot = union_col_span(*slot, span);
            }
        }

        if !compaction_exhausted && screen.styles.len() >= self.styles.compact_min {
            self.styles
                .compact((cols, rows), screen, Some(&mut rewritten[..]), false);
        }

        self.hyperlinks.apply_delta(frame, screen);
        self.clusters.maybe_compact(
            (cols, rows),
            self.cluster_limit,
            self.cluster_compact_min,
            screen,
            Some(&mut rewritten[..]),
        );
        let rewritten_cols = trimmed_rewritten_vec(&rewritten);
        self.scratch.rewritten = rewritten;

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

    /// Decodes one wire row into `self.scratch.row` (columns past `cell_count` become
    /// [`Cell::BLANK`]), interning styles and clusters directly into `screen` and copying each
    /// wide head's style onto its trailing cell.
    fn decode_wire_row(&mut self, row: &WireRow, frame: &CellsFrame, screen: &mut Screen) {
        let cols = usize::from(self.cols);
        let base = usize::from(row.row_y) * cols;
        self.scratch.row.clear();
        for x in 0..cols {
            if screen.cells[base + x].content >= CLUSTER_BASE {
                self.clusters.mark_dropped();
            }
            let cell = match row.cells.get(x) {
                None => Cell::BLANK,
                Some(wc) if wc.width == 0 && x > 0 && self.scratch.row[x - 1].width == 2 => Cell {
                    content: 0,
                    width: 0,
                    ..self.scratch.row[x - 1]
                },
                Some(wc) => {
                    let wire_style: &WireStyle = &frame.styles[usize::from(wc.style_idx)];
                    let style = match self.scratch.wire_style_map[usize::from(wc.style_idx)] {
                        Some(idx) => idx,
                        None => {
                            let semantic = wire_style_to_semantic(wire_style);
                            let idx = self.styles.intern(&self.resolver, semantic, screen);
                            self.scratch.wire_style_map[usize::from(wc.style_idx)] = Some(idx);
                            idx
                        }
                    };
                    let content = if wc.content == 0 || wire_style.attrs & attrs::CONCEAL != 0 {
                        0
                    } else if wc.content < CELLS_CLUSTER_BASE {
                        wc.content
                    } else {
                        let idx = (wc.content - CELLS_CLUSTER_BASE) as usize;
                        match self.scratch.cluster_map[idx] {
                            Some(c) => c,
                            None => {
                                let c = self.clusters.intern(
                                    &frame.clusters[idx],
                                    self.cluster_limit,
                                    screen,
                                );
                                self.scratch.cluster_map[idx] = Some(c);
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
            self.scratch.row.push(cell);
        }
    }
}
