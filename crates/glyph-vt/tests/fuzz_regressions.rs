//! Minimised failures from the deep fuzz pass (`tests/fuzz_deep.rs`,
//! 2026-12-19). Each test is named for what it shows and fails on the code
//! it was found against.

use glyph_vt::{Theme, Vt};
use term_cells::Screen;

fn screen_of(cols: u16, rows: u16, chunks: &[&[u8]]) -> (Vt, Screen) {
    let mut vt = Vt::new(cols, rows, &Theme::default());
    for c in chunks {
        vt.feed(c);
    }
    let mut s = Screen::new(cols, rows);
    vt.fill(&mut s);
    (vt, s)
}

/// Every width-2 cell is followed by its width-0 tail and every tail follows
/// a width-2 head: what the compositor and selection assume.
fn wide_pairs_intact(s: &Screen) -> Result<(), String> {
    for r in 0..s.rows {
        let row = s.row(r);
        for (x, cell) in row.iter().enumerate() {
            match cell.width {
                2 if row.get(x + 1).map(|c| c.width) != Some(0) => {
                    return Err(format!("wide head at ({x},{r}) without its tail"));
                }
                0 if x == 0 || row[x - 1].width != 2 => {
                    return Err(format!("tail at ({x},{r}) without its head"));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn row_string(s: &Screen, r: u16) -> String {
    s.row(r)
        .iter()
        .map(|c| match c.width {
            0 => String::new(),
            _ if c.content == 0 => " ".to_owned(),
            _ => s.content_str(c).into_owned(),
        })
        .collect()
}

// --- OSC colour specs: a panic on a program's output -----------------------

/// `#` followed by a multi-byte character whose byte length is a multiple of
/// three slices the spec mid-character in `parse_color_spec`
/// (`term/color.rs`, `&hex[0..d]`): the feeding thread panics.
#[test]
fn osc11_hash_spec_with_multibyte_char_does_not_panic() {
    let mut vt = Vt::new(80, 24, &Theme::default());
    vt.feed("\x1b]11;#€\x07".as_bytes());
}

#[test]
fn osc4_hash_spec_with_multibyte_chars_does_not_panic() {
    let mut vt = Vt::new(80, 24, &Theme::default());
    vt.feed("\x1b]4;1;#€€\x07".as_bytes());
}

/// The same through an invalid byte: lossy decoding turns 0x9c (8-bit ST,
/// which is data inside a UTF-8 OSC) into U+FFFD, three bytes.
#[test]
fn osc10_hash_spec_with_invalid_byte_does_not_panic() {
    let mut vt = Vt::new(80, 24, &Theme::default());
    vt.feed(b"\x1b]10;#fff\x9c\x1b\\");
}

// --- ICH / insert mode around wide characters ------------------------------

/// ICH with the cursor on the right half of a wide character blanks the left
/// half but shifts the tail, leaving a tail with no head.
#[test]
fn ich_on_wide_tail_leaves_no_orphan_tail() {
    let (_, s) = screen_of(5, 1, &["a😀\x1b[1;3H\x1b[@".as_bytes()]);
    wide_pairs_intact(&s).unwrap();
}

/// ICH with the cursor on the left half of a wide character blanks its tail
/// and then shifts the head alone: a head with no tail.
#[test]
fn ich_on_wide_head_keeps_the_pair() {
    let (_, s) = screen_of(10, 1, &["テスト\r\x1b[@".as_bytes()]);
    wide_pairs_intact(&s).unwrap();
    assert_eq!(row_string(&s, 0), " テスト   ");
}

/// Shifting a wide character so its tail lands on the right margin: the
/// final `split_wide_at(right)` blanks the head and keeps the tail.
#[test]
fn ich_shifting_wide_char_to_right_edge_leaves_no_orphan_tail() {
    let (_, s) = screen_of(6, 1, &["abc漢d\r\x1b[@".as_bytes()]);
    wide_pairs_intact(&s).unwrap();
}

/// DCH has the same right-margin split: with a wide character's tail on the
/// right margin, `split_wide_at(right)` blanks the head, the tail shifts left
/// and stays.
#[test]
fn dch_with_wide_char_on_right_edge_leaves_no_orphan_tail() {
    let (_, s) = screen_of(6, 1, &["abcd漢\r\x1b[P".as_bytes()]);
    wide_pairs_intact(&s).unwrap();
}

/// Insert mode (IRM, `CSI 4 h`) runs every printed character through ICH, so
/// typing in front of CJK text (a line editor in insert mode) breaks pairs.
#[test]
fn insert_mode_typing_before_cjk_keeps_pairs() {
    let (_, s) = screen_of(10, 1, &["テスト\r\x1b[4hx".as_bytes()]);
    wide_pairs_intact(&s).unwrap();
    assert_eq!(row_string(&s, 0), "xテスト   ");
}

/// The orphan tail makes the screen depend on how the bytes were chunked:
/// the ASCII fast path splits at the end of its run, the per-byte path at
/// each byte, and the orphan tail at column 3 erases the `2` only when the
/// `7` arrives in a later read.
#[test]
fn same_bytes_in_different_reads_give_the_same_screen_after_ich_on_wide_tail() {
    let stream = "a😀\x1b[1;3H\x1b[@27".as_bytes();
    let (_, whole) = screen_of(5, 1, &[stream]);
    let bytes: Vec<&[u8]> = stream.chunks(1).collect();
    let (_, split) = screen_of(5, 1, &bytes);
    assert_eq!(row_string(&whole, 0), row_string(&split, 0));
}

// --- Interned clusters ------------------------------------------------------

/// `Vt`'s cluster table only grows (no reset, resize or RIS clears it). After
/// 65,536 distinct clusters have been on screen over a terminal's life, every
/// new cluster renders as its first scalar alone, for as long as the terminal
/// lives, and a full reset (`ESC c`) does not recover it.
#[test]
fn clusters_still_render_after_many_distinct_clusters_and_a_reset() {
    let (cols, rows) = (240u16, 70u16);
    let mut vt = Vt::new(cols, rows, &Theme::default());
    let mut s = Screen::new(cols, rows);
    let mut buf = String::new();
    for i in 0..80_000u32 {
        buf.push(char::from_u32(0x4e00 + i % 20_000).unwrap());
        buf.push(char::from_u32(0x300 + i / 20_000).unwrap());
        if buf.len() > 30_000 {
            vt.feed(buf.as_bytes());
            vt.fill(&mut s);
            buf.clear();
        }
    }
    vt.feed(b"\x1bc");
    vt.feed("q\u{30a}\u{30b}".as_bytes());
    vt.fill(&mut s);
    assert_eq!(s.content_str(&s.row(0)[0]), "q\u{30a}\u{30b}");
}

// --- Left/right margins that cut a wide character (found in review, 2026-12-20) ----------

/// With DECLRMM margins a wide character can start on the right margin, its second half outside
/// the span. DCH used to clear only that second half and shift the first one left alone.
#[test]
fn dch_with_a_wide_char_across_the_right_margin_leaves_neither_half() {
    // "abcdefghi" then a wide char at cols 9-10; margins 1..10 put its head on the margin.
    let (_, s) = screen_of(
        12,
        1,
        &["abcdefghi中\x1b[?69h\x1b[1;10s\x1b[1;1H\x1b[P".as_bytes()],
    );
    wide_pairs_intact(&s).unwrap();
    assert_eq!(row_string(&s, 0), "bcdefghi    ");
}

#[test]
fn ich_with_a_wide_char_across_the_right_margin_leaves_neither_half() {
    let (_, s) = screen_of(
        12,
        1,
        &["abcdefghi中\x1b[?69h\x1b[1;10s\x1b[1;1H\x1b[@".as_bytes()],
    );
    wide_pairs_intact(&s).unwrap();
    assert_eq!(row_string(&s, 0), " abcdefghi  ");
}
