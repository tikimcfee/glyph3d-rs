use super::intern::{StrIndex, CLUSTER_COMPACT_MIN};
use super::state::trim_rewritten;
use super::*;
use glyph_vt::Vt;
use term_cells::{attrs as a, CursorShape};
use termd_client::cells::{
    cells_flags, encode_cells_payload, CellsHeader, ColorOverrides, ColorSpec, PaletteOverride,
    ScrollShift, WireCell, WireCursorShape, WireHyperlinks, WireLinkSpan, WireRow, WireStyle,
    CELLS_FORMAT_VER,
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
fn vt_two_fills(cols: u16, rows: u16, first: &[u8], second: &[u8]) -> (Screen, ScreenFillDelta) {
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
    state.styles.compact_min = 64;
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
