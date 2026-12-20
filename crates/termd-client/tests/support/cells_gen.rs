//! Shared `CELLS` frame generator and byte mutator for the fuzz harnesses (termd-client's
//! `cells_wire_fuzz` and term-session's `cells::fuzz`, which includes this file by path).
//! Deterministic: a seeded xorshift64*, no dependencies.

#![allow(dead_code, reason = "each including harness uses a different subset")]

use termd_client::cells::{
    cell_attrs, cells_flags, CellsFrame, CellsHeader, ColorOverrides, ColorSpec, PaletteOverride,
    ScrollShift, WireCell, WireCursorShape, WireHyperlinks, WireLinkSpan, WireRow, WireStyle,
    CELLS_CLUSTER_BASE, CELLS_FORMAT_VER,
};

/// xorshift64* (no dependency, reproducible from the printed seed).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self((seed ^ 0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }

    /// Inclusive range.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }

    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        self.below(den) < num
    }

    pub fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }
}

pub fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

const NARROW: &[char] = &[
    'a', 'b', 'z', 'A', '0', '~', ' ', '─', 'é', '\u{301}', 'λ', '\u{200d}', '\u{fe0f}',
];
const WIDE: &[char] = &['中', '😀', '한', '\u{1f468}'];
const CLUSTER_PARTS: &[&str] = &[
    "e\u{301}",
    "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
    "\u{1f1fa}\u{1f1f8}",
    "a",
    "中",
    "\u{301}",
    "x\u{308}\u{301}",
    "o\u{302}!",
];

fn gen_color(rng: &mut Rng) -> ColorSpec {
    match rng.below(4) {
        0 | 1 => ColorSpec::Default,
        2 => ColorSpec::Palette(rng.next() as u8),
        _ => ColorSpec::Rgb(rng.next() as u8, rng.next() as u8, rng.next() as u8),
    }
}

fn gen_override(rng: &mut Rng) -> ColorSpec {
    if rng.chance(1, 2) {
        ColorSpec::Default
    } else {
        ColorSpec::Rgb(rng.next() as u8, rng.next() as u8, rng.next() as u8)
    }
}

fn gen_style(rng: &mut Rng) -> WireStyle {
    let mut attrs = (rng.next() as u16) & 0xff;
    if rng.chance(1, 3) {
        attrs &= !cell_attrs::CONCEAL;
    }
    attrs |= (rng.below(6) as u16) << cell_attrs::UNDERLINE_SHIFT;
    if rng.chance(1, 3) {
        attrs |= cell_attrs::UNDERLINE_COLOR;
    }
    WireStyle {
        fg: gen_color(rng),
        bg: gen_color(rng),
        ul: gen_color(rng),
        attrs,
    }
}

fn gen_cluster_text(rng: &mut Rng) -> String {
    if rng.chance(1, 50) {
        // A long cluster, close to the 1024-byte wire ceiling.
        let mut s = String::from("a");
        let n = rng.range(1, 500);
        for _ in 0..n {
            s.push('\u{301}');
        }
        return s;
    }
    let parts = rng.range(1, 3);
    let mut s = String::new();
    for _ in 0..parts {
        s.push_str(rng.pick(CLUSTER_PARTS));
    }
    s
}

/// One random, valid frame (it passes `encode_cells_payload`'s validation).
pub fn gen_frame(
    rng: &mut Rng,
    cols: u16,
    rows: u16,
    full: bool,
    frame_id: u64,
    seq: u64,
) -> CellsFrame {
    let view = full && rng.chance(1, 12);
    let mut flags = if full { cells_flags::FULL } else { 0 };
    if view {
        flags |= cells_flags::VIEW;
    }
    if rng.chance(1, 8) {
        flags |= cells_flags::SYNC_ACTIVE;
    }
    if rng.chance(1, 10) {
        flags |= cells_flags::REVERSE_VIDEO;
    }
    let scroll = if !full && rows >= 2 && rng.chance(1, 4) {
        let top = if rng.chance(1, 2) {
            0
        } else {
            rng.range(0, u64::from(rows) - 2) as u16
        };
        let bottom = if rng.chance(1, 2) {
            rows
        } else {
            rng.range(u64::from(top) + 2, u64::from(rows)) as u16
        };
        let span = bottom - top;
        let mag = rng.range(1, u64::from(span) - 1) as i16;
        let delta = if rng.chance(2, 3) { -mag } else { mag };
        flags |= cells_flags::HAS_SCROLL;
        Some(ScrollShift { top, bottom, delta })
    } else {
        None
    };
    let colors = if rng.chance(1, 6) {
        flags |= cells_flags::HAS_COLORS;
        let mut palette = Vec::new();
        let n = if rng.chance(1, 20) { 256 } else { rng.below(6) };
        let mut idx = 0u16;
        while palette.len() < n as usize && idx < 256 {
            if n == 256 || rng.chance(1, 8) {
                palette.push(PaletteOverride {
                    idx: idx as u8,
                    r: rng.next() as u8,
                    g: rng.next() as u8,
                    b: rng.next() as u8,
                });
            }
            idx += 1;
        }
        Some(ColorOverrides {
            fg: gen_override(rng),
            bg: gen_override(rng),
            cursor: gen_override(rng),
            palette,
        })
    } else {
        None
    };
    let style_n = rng.range(1, 6) as usize;
    let styles: Vec<WireStyle> = (0..style_n).map(|_| gen_style(rng)).collect();

    let density = match rng.below(4) {
        0 => 0,
        1 => 2,
        2 => 8,
        _ => 16,
    };
    let mut wire_rows = Vec::new();
    let mut clusters: Vec<String> = Vec::new();
    for y in 0..rows {
        let pick = if full {
            rng.below(16) < density
        } else {
            rng.below(32) < density
        };
        if !pick {
            continue;
        }
        let cell_count = match rng.below(4) {
            0 => 0,
            1 => cols,
            _ => rng.range(0, u64::from(cols)) as u16,
        };
        let mut cells = Vec::with_capacity(usize::from(cell_count));
        let mut x = 0u16;
        while x < cell_count {
            let style_idx = rng.below(style_n as u64) as u16;
            let room_wide = x + 1 < cell_count;
            let kind = rng.below(10);
            let (content, width) = match kind {
                0 | 1 => (0, 1),
                2..=4 => (u32::from(*rng.pick(NARROW)), 1),
                5 | 6 if room_wide => (u32::from(*rng.pick(WIDE)), 2),
                7 | 8 => {
                    let idx = if !clusters.is_empty() && rng.chance(1, 2) {
                        rng.below(clusters.len() as u64) as usize
                    } else {
                        clusters.push(gen_cluster_text(rng));
                        clusters.len() - 1
                    };
                    let w = if room_wide && rng.chance(1, 2) { 2 } else { 1 };
                    (CELLS_CLUSTER_BASE + idx as u32, w)
                }
                _ => (u32::from(rng.range(0x21, 0x7e) as u8), 1),
            };
            cells.push(WireCell {
                content,
                style_idx,
                width,
            });
            x += 1;
            if width == 2 {
                cells.push(WireCell {
                    content: 0,
                    style_idx,
                    width: 0,
                });
                x += 1;
            }
        }
        let rflags = u8::from(rng.chance(1, 4));
        wire_rows.push(WireRow {
            row_y: y,
            flags: rflags,
            cells,
        });
    }

    let hyperlinks = if !wire_rows.is_empty() && rng.chance(1, 4) {
        flags |= cells_flags::HAS_HYPERLINKS;
        let uri_n = rng.range(1, 3) as usize;
        let uris: Vec<String> = (0..uri_n)
            .map(|i| {
                if rng.chance(1, 40) {
                    "h".repeat(rng.range(1, 4096) as usize)
                } else {
                    format!("https://example.org/{i}/{}", rng.below(4))
                }
            })
            .collect();
        let mut spans = Vec::new();
        for r in &wire_rows {
            if !rng.chance(1, 2) {
                continue;
            }
            let mut pos = 0u16;
            for _ in 0..rng.range(1, 3) {
                if pos >= cols {
                    break;
                }
                let start = rng.range(u64::from(pos), u64::from(cols) - 1) as u16;
                let end = rng.range(u64::from(start) + 1, u64::from(cols)) as u16;
                spans.push(WireLinkSpan {
                    row: r.row_y,
                    start_col: start,
                    end_col: end,
                    uri_idx: rng.below(uri_n as u64) as u16,
                });
                pos = end;
            }
        }
        Some(WireHyperlinks { uris, spans })
    } else {
        None
    };

    let (cursor_col, cursor_row, cursor_flags) = if view {
        (
            0,
            0,
            CellsHeader::pack_cursor_flags(
                false,
                rng.chance(1, 2),
                false,
                WireCursorShape::from_bits(rng.below(4) as u8).unwrap(),
                false,
            ),
        )
    } else {
        (
            rng.below(u64::from(cols)) as u16,
            rng.below(u64::from(rows)) as u16,
            CellsHeader::pack_cursor_flags(
                rng.chance(3, 4),
                rng.chance(1, 2),
                rng.chance(1, 8),
                WireCursorShape::from_bits(rng.below(4) as u8).unwrap(),
                rng.chance(1, 8),
            ),
        )
    };
    CellsFrame {
        header: CellsHeader {
            seq,
            frame_id,
            cols,
            rows,
            flags,
            cursor_col,
            cursor_row,
            cursor_flags,
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: wire_rows.len() as u16,
        },
        scroll,
        colors,
        styles,
        rows: wire_rows,
        clusters,
        hyperlinks,
    }
}

const INTERESTING_U16: &[u16] = &[
    0, 1, 2, 3, 7, 8, 0x7f, 0x80, 0xff, 0x100, 0x7fff, 0x8000, 0xfffe, 0xffff,
];
const INTERESTING_U32: &[u32] = &[
    0,
    1,
    0x7f,
    0xd800,
    0x10_ffff,
    0x11_0000,
    0x11_0001,
    0x11_00ff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
];

/// Byte-level mutation of an encoded payload: flips, interesting values at aligned and unaligned
/// offsets, truncation, extension, splicing, repetition and deletion.
pub fn mutate(rng: &mut Rng, buf: &mut Vec<u8>, donor: &[u8]) {
    let rounds = rng.range(1, 4);
    for _ in 0..rounds {
        if buf.is_empty() {
            buf.push(rng.next() as u8);
        }
        let len = buf.len() as u64;
        match rng.below(10) {
            0 => {
                let i = rng.below(len) as usize;
                buf[i] ^= 1 << rng.below(8);
            }
            1 => {
                let i = rng.below(len) as usize;
                buf[i] = rng.next() as u8;
            }
            2 => {
                let v = *rng.pick(INTERESTING_U16);
                let i = if rng.chance(1, 2) {
                    (rng.below(len) & !1) as usize
                } else {
                    rng.below(len) as usize
                };
                for (k, b) in v.to_le_bytes().iter().enumerate() {
                    if let Some(slot) = buf.get_mut(i + k) {
                        *slot = *b;
                    }
                }
            }
            3 => {
                let v = *rng.pick(INTERESTING_U32);
                let i = if rng.chance(1, 2) {
                    (rng.below(len) & !3) as usize
                } else {
                    rng.below(len) as usize
                };
                for (k, b) in v.to_le_bytes().iter().enumerate() {
                    if let Some(slot) = buf.get_mut(i + k) {
                        *slot = *b;
                    }
                }
            }
            4 => buf.truncate(rng.below(len) as usize),
            5 => {
                let n = rng.range(1, 64);
                for _ in 0..n {
                    buf.push(rng.next() as u8);
                }
            }
            6 if !donor.is_empty() => {
                // Splice: our prefix + donor's suffix.
                let cut = rng.below(len) as usize;
                let from = rng.below(donor.len() as u64) as usize;
                buf.truncate(cut);
                buf.extend_from_slice(&donor[from..]);
            }
            7 => {
                // Repeat a chunk in place.
                let a = rng.below(len) as usize;
                let b = (a + rng.range(1, 64) as usize).min(buf.len());
                let chunk = buf[a..b].to_vec();
                let times = rng.range(1, 8);
                let mut tail = buf.split_off(b);
                for _ in 0..times {
                    buf.extend_from_slice(&chunk);
                }
                buf.append(&mut tail);
            }
            8 => {
                // Delete a range.
                let a = rng.below(len) as usize;
                let b = (a + rng.range(1, 64) as usize).min(buf.len());
                buf.drain(a..b);
            }
            _ => {
                // Header field targeting: cols/rows/flags/cursor/dirty_row_count.
                const FIELDS: &[(usize, usize)] = &[
                    (8, 8),
                    (16, 2),
                    (18, 2),
                    (20, 4),
                    (24, 2),
                    (26, 2),
                    (28, 1),
                    (30, 2),
                ];
                let &(off, width) = rng.pick(FIELDS);
                if off + width <= buf.len() {
                    let v = rng.next().to_le_bytes();
                    let v = if rng.chance(1, 2) {
                        let small = rng.below(5) as u8;
                        let mut s = [0u8; 8];
                        s[0] = small;
                        s
                    } else {
                        v
                    };
                    buf[off..off + width].copy_from_slice(&v[..width]);
                }
            }
        }
    }
}
