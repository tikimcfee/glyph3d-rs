//! Zero-dependency Unicode display-column width, extended grapheme clustering, and
//! cluster-safe truncation for `glyph-ui`.
//!
//! Uses embedded Unicode Character Database 15.1.0 range tables (East Asian Wide/Fullwidth,
//! Emoji Presentation, combining/format zero-width codepoints, and UAX #29 extended grapheme
//! break classes including GB9c Indic conjuncts, GB11 Extended Pictographic ZWJ sequences,
//! GB12/GB13 Regional Indicator flag pairs, and Ghostty-aligned skin-tone attachment).
//!
//! # Display-column rules
//! - Printable ASCII (`U+0020..=U+007E`): `1` column (fast path).
//! - C0/C1/DEL control characters, combining marks (`Mn`/`Me`), and format characters (`Cf`,
//!   `ZWJ`, `ZWNJ`, `U+200B`, variation selectors, Hangul V/T jamo, tag chars): `0` columns.
//! - East Asian Wide / Fullwidth (CJK, Hiragana, Katakana, Hangul syllables, fullwidth forms)
//!   and `Emoji_Presentation` codepoints: `2` columns.
//! - `VS16` (`U+FE0F`) widens a pictographic/emoji base (e.g. `❤️`, `☀️`, `©️`) and emoji
//!   keycaps (`1️⃣`, `#️⃣`, `*️⃣`) to `2` columns; `VS15` (`U+FE0E`) forces an emoji base
//!   (e.g. `❤︎`, `⌚︎`) to `1` column.
//! - Emoji ZWJ sequences (`👨‍👩‍👧`, `👨‍👩‍👧‍👦`, `👩🏽‍💻`, `🏴‍☠️`, `❤️‍🔥`) collapse to `2` columns.
//! - Skin-tone modifiers (`U+1F3FB..=U+1F3FF`) attach to an `Emoji_Modifier_Base` with `0`
//!   extra columns (`👍🏽` = `2`, `☝🏽` = `2`), and stand as a `2`-column patch alone.
//! - Regional Indicator pairs (`🇺🇸`) collapse to `2` columns per flag pair.

use std::borrow::Cow;

/// Returns the monospace display-column width of `s`.
///
/// Uses a single-pass printable-ASCII fast path (`0x20..=0x7E`), and otherwise sums extended
/// grapheme cluster widths across `s`.
#[must_use]
pub fn display_width(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        return s.len();
    }
    if s.is_ascii() {
        return s.bytes().filter(|&b| (0x20..0x7F).contains(&b)).count();
    }
    grapheme_clusters(s).map(|(_, width)| width).sum()
}

/// Returns the longest prefix of `s` whose [`display_width`] is at most `max_cols`, never
/// splitting inside a UTF-8 codepoint or extended grapheme cluster (combining marks, ZWJ
/// emoji sequences, skin-tone modifiers, variation selectors, keycaps, tag sequences, or
/// regional indicator flag pairs).
#[must_use]
pub fn truncate_to_cols(s: &str, max_cols: usize) -> &str {
    if max_cols == 0 || s.is_empty() {
        return "";
    }
    if s.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        return &s[..s.len().min(max_cols)];
    }

    let base_ptr = s.as_ptr() as usize;
    let mut used = 0usize;
    let mut end_byte = 0usize;
    for (cluster, width) in grapheme_clusters(s) {
        if used + width > max_cols {
            break;
        }
        used += width;
        end_byte = (cluster.as_ptr() as usize - base_ptr) + cluster.len();
    }
    &s[..end_byte]
}

/// Truncates `s` to fit within `max_cols` display columns, appending `"…"` (`U+2026`, width 1)
/// only when truncation occurs.
///
/// Returns `Cow::Borrowed(s)` without allocating when `display_width(s) <= max_cols`.
#[must_use]
pub fn truncate_with_ellipsis(s: &str, max_cols: usize) -> Cow<'_, str> {
    if s.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        if s.len() <= max_cols {
            return Cow::Borrowed(s);
        }
        if max_cols == 0 {
            return Cow::Borrowed("");
        }
        let prefix = &s[..max_cols - 1];
        let mut out = String::with_capacity(prefix.len() + '…'.len_utf8());
        out.push_str(prefix);
        out.push('…');
        return Cow::Owned(out);
    }

    let base_ptr = s.as_ptr() as usize;
    let keep_budget = max_cols.saturating_sub(1);
    let mut used = 0usize;
    let mut keep_end_byte = 0usize;
    for (cluster, width) in grapheme_clusters(s) {
        if used + width > max_cols {
            if max_cols == 0 {
                return Cow::Borrowed("");
            }
            let prefix = &s[..keep_end_byte];
            let mut out = String::with_capacity(prefix.len() + '…'.len_utf8());
            out.push_str(prefix);
            out.push('…');
            return Cow::Owned(out);
        }
        used += width;
        if used <= keep_budget {
            keep_end_byte = (cluster.as_ptr() as usize - base_ptr) + cluster.len();
        }
    }
    Cow::Borrowed(s)
}

/// Common single-column non-combining UI glyphs (`×`, `·`, `…`, `—`, `–`, `▸`, `▾`, `●`, `↑`,
/// `↓`, `↵`) guaranteed width 1 with no UAX #29 continuation when followed by printable ASCII or
/// end-of-string.
#[inline]
const fn is_fast_narrow_scalar(cp: u32) -> bool {
    (cp >= 0x20 && cp < 0x7F)
        || matches!(
            cp,
            0x00B7
                | 0x00D7
                | 0x2013
                | 0x2014
                | 0x2026
                | 0x2191
                | 0x2193
                | 0x21B5
                | 0x25B8
                | 0x25BE
                | 0x25CF
        )
}

/// Iterates over the extended grapheme clusters of `s`, yielding `(cluster_slice, col_width)`
/// pairs without allocating.
#[must_use]
pub fn grapheme_clusters(s: &str) -> GraphemeClusters<'_> {
    GraphemeClusters { rest: s }
}

/// Zero-allocation iterator yielding `(cluster, display_cols)` pairs for each extended
/// grapheme cluster in a string slice.
#[derive(Clone, Debug)]
pub struct GraphemeClusters<'a> {
    rest: &'a str,
}

impl<'a> Iterator for GraphemeClusters<'a> {
    type Item = (&'a str, usize);

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let mut chars = self.rest.char_indices();
        let (_, first) = chars.next()?;
        let first_cp = first as u32;
        let mut end = first.len_utf8();

        // Fast path: printable ASCII or verified narrow UI glyph followed by printable ASCII
        // (or end of string) can never join under UAX #29.
        if is_fast_narrow_scalar(first_cp) {
            match self.rest.as_bytes().get(end) {
                None => {
                    let cluster = &self.rest[..end];
                    self.rest = &self.rest[end..];
                    return Some((cluster, 1));
                }
                Some(&b) if (0x20..0x7F).contains(&b) => {
                    let cluster = &self.rest[..end];
                    self.rest = &self.rest[end..];
                    return Some((cluster, 1));
                }
                Some(_) => {}
            }
        }

        let mut state = GraphemeState::default();
        let mut prev_cp = first_cp;
        let mut max_w = char_width(first_cp);
        let mut has_zwj_emoji = false;
        let mut has_keycap_mark = false;
        let mut last_emoji_vs: Option<u32> = None;

        for (byte_idx, ch) in chars {
            let cp = ch as u32;
            let (breaks, joined_zwj_emoji) = grapheme_break(prev_cp, cp, &mut state);
            if breaks {
                break;
            }
            if joined_zwj_emoji {
                has_zwj_emoji = true;
            }
            if cp == 0x20E3 {
                has_keycap_mark = true;
            }
            if cp == 0xFE0F || cp == 0xFE0E {
                last_emoji_vs = Some(cp);
            }
            let w = char_width(cp);
            if w > max_w {
                max_w = w;
            }
            end = byte_idx + ch.len_utf8();
            prev_cp = cp;
        }

        let cluster = &self.rest[..end];
        self.rest = &self.rest[end..];
        let width = cluster_display_width(
            first_cp,
            max_w,
            has_zwj_emoji,
            has_keycap_mark,
            last_emoji_vs,
        );
        Some((cluster, width))
    }
}

/// Computes the display-column width (`0`, `1`, or `2`) of a single grapheme cluster from its
/// base codepoint, widest scalar width, ZWJ-emoji flag, keycap mark, and emoji variation
/// selector.
#[inline]
fn cluster_display_width(
    first_cp: u32,
    max_w: u8,
    has_zwj_emoji: bool,
    has_keycap_mark: bool,
    last_emoji_vs: Option<u32>,
) -> usize {
    // Emoji ZWJ sequences (including text-presentation pictographs like 👁‍🗨) render as wide
    // 2-column emoji glyphs.
    if has_zwj_emoji {
        return 2;
    }
    // UTS #51 emoji_keycap_sequence: [0-9#*] + VS16 + U+20E3.
    if has_keycap_mark && last_emoji_vs == Some(0xFE0F) && is_keycap_base(first_cp) {
        return 2;
    }
    // VS16 widens a pictographic/emoji base to 2 columns; VS15 forces it to 1 column.
    if let Some(vs) = last_emoji_vs {
        if is_extended_pictographic(first_cp) {
            return if vs == 0xFE0F { 2 } else { 1 };
        }
    }
    usize::from(max_w)
}

#[inline]
fn is_keycap_base(cp: u32) -> bool {
    matches!(cp, 0x30..=0x39 | 0x23 | 0x2A)
}

#[inline]
fn is_extended_pictographic(cp: u32) -> bool {
    range_contains(&GB_EXTENDED_PICTOGRAPHIC, cp)
}

#[inline]
fn range_contains(table: &[(u32, u32)], cp: u32) -> bool {
    table
        .binary_search_by(|&(first, last)| {
            if cp < first {
                std::cmp::Ordering::Greater
            } else if cp > last {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Monospace cell width of a single Unicode scalar: `0`, `1`, or `2`.
#[inline]
fn char_width(cp: u32) -> u8 {
    if cp < 0x20 || (0x7F..=0x9F).contains(&cp) {
        return 0;
    }
    if cp < 0x7F {
        return 1;
    }
    if range_contains(&ZERO, cp) {
        return 0;
    }
    if range_contains(&WIDE, cp) {
        return 2;
    }
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphemeClass {
    Other,
    Cr,
    Lf,
    Control,
    Extend,
    Zwj,
    RegionalIndicator,
    Prepend,
    SpacingMark,
    L,
    V,
    T,
    Lv,
    Lvt,
    ExtendedPictographic,
    EmojiModifier,
}

fn grapheme_class(cp: u32) -> GraphemeClass {
    use GraphemeClass::{
        Control, Cr, EmojiModifier, Extend, ExtendedPictographic, Lf, Lv, Lvt, Other, Prepend,
        RegionalIndicator, SpacingMark, Zwj, L, T, V,
    };

    if cp < 0x300 {
        return match cp {
            0x0D => Cr,
            0x0A => Lf,
            0x00..=0x1F | 0x7F..=0x9F | 0xAD => Control,
            0x00A9 | 0x00AE => ExtendedPictographic,
            _ => Other,
        };
    }

    // Hangul syllables U+AC00..=U+D7A3 partition mathematically into LV (T == 0) and LVT (T > 0).
    if (0xAC00..=0xD7A3).contains(&cp) {
        return if (cp - 0xAC00).is_multiple_of(28) {
            Lv
        } else {
            Lvt
        };
    }

    if cp == 0x200D {
        return Zwj;
    }
    if (0x1F3FB..=0x1F3FF).contains(&cp) {
        return EmojiModifier;
    }
    if (0x1F1E6..=0x1F1FF).contains(&cp) {
        return RegionalIndicator;
    }
    if matches!(cp, 0x1100..=0x115F | 0xA960..=0xA97C) {
        return L;
    }
    if matches!(cp, 0x1160..=0x11A7 | 0xD7B0..=0xD7C6) {
        return V;
    }
    if matches!(cp, 0x11A8..=0x11FF | 0xD7CB..=0xD7FB) {
        return T;
    }
    if range_contains(&GB_EXTEND, cp) {
        return Extend;
    }
    if range_contains(&GB_SPACINGMARK, cp) {
        return SpacingMark;
    }
    if range_contains(&GB_PREPEND, cp) {
        return Prepend;
    }
    if range_contains(&GB_CONTROL, cp) {
        return Control;
    }
    if range_contains(&GB_EXTENDED_PICTOGRAPHIC, cp) {
        return ExtendedPictographic;
    }
    Other
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GraphemeState {
    bits: u8,
}

const STATE_EXTENDED_PICTOGRAPHIC: u8 = 1 << 0;
const STATE_REGIONAL_INDICATOR: u8 = 1 << 1;
const STATE_INCB_CONSONANT: u8 = 1 << 2;
const STATE_INCB_LINKER: u8 = 1 << 3;

impl GraphemeState {
    #[inline]
    fn get(&self, mask: u8) -> bool {
        self.bits & mask != 0
    }

    #[inline]
    fn set(&mut self, mask: u8, on: bool) {
        if on {
            self.bits |= mask;
        } else {
            self.bits &= !mask;
        }
    }
}

/// Evaluates UAX #29 extended grapheme cluster boundaries between `cp1` and `cp2`.
///
/// Returns `(breaks, joined_zwj_emoji)` where `breaks` is `true` if a boundary sits between
/// `cp1` and `cp2`, and `joined_zwj_emoji` is `true` when GB11 joined an `Extended_Pictographic`
/// across a `ZWJ`.
fn grapheme_break(cp1: u32, cp2: u32, state: &mut GraphemeState) -> (bool, bool) {
    use GraphemeClass::{
        Control, Cr, EmojiModifier, Extend, ExtendedPictographic, Lf, Lv, Lvt, Prepend,
        RegionalIndicator, SpacingMark, Zwj, L, T, V,
    };

    let c1 = grapheme_class(cp1);
    let c2 = grapheme_class(cp2);

    // GB11 bookkeeping: `Extended_Pictographic (Extend | EmojiModifier)* ZWJ x Extended_Pictographic`.
    let ext_pict_before_zwj = state.get(STATE_EXTENDED_PICTOGRAPHIC) && c1 == Zwj;
    if c1 == ExtendedPictographic {
        state.set(STATE_EXTENDED_PICTOGRAPHIC, true);
    } else if !matches!(c1, Extend | EmojiModifier) {
        state.set(STATE_EXTENDED_PICTOGRAPHIC, false);
    }

    // GB9c bookkeeping: `Consonant [Extend | Linker]* Linker [Extend | Linker]* x Consonant`.
    let in_conjunct = state.bits & (STATE_INCB_CONSONANT | STATE_INCB_LINKER) != 0;
    if cp1 < 0x300 {
        state.set(STATE_INCB_CONSONANT | STATE_INCB_LINKER, false);
    } else if range_contains(&INCB_CONSONANT, cp1) {
        state.set(STATE_INCB_CONSONANT, true);
        state.set(STATE_INCB_LINKER, false);
    } else if in_conjunct && range_contains(&INCB_LINKER, cp1) {
        state.set(STATE_INCB_LINKER, true);
    } else if !(in_conjunct && range_contains(&INCB_EXTEND, cp1)) {
        state.set(STATE_INCB_CONSONANT | STATE_INCB_LINKER, false);
    }

    // GB3: CR x LF
    if c1 == Cr && c2 == Lf {
        return (false, false);
    }
    // GB4: (Control | CR | LF) ÷ any
    if matches!(c1, Control | Cr | Lf) {
        return (true, false);
    }
    // GB5: any ÷ (Control | CR | LF)
    if matches!(c2, Control | Cr | Lf) {
        return (true, false);
    }
    // GB6: L x (L | V | LV | LVT)
    if c1 == L && matches!(c2, L | V | Lv | Lvt) {
        return (false, false);
    }
    // GB7: (LV | V) x (V | T)
    if matches!(c1, Lv | V) && matches!(c2, V | T) {
        return (false, false);
    }
    // GB8: (LVT | T) x T
    if matches!(c1, Lvt | T) && c2 == T {
        return (false, false);
    }
    // GB9b: Prepend x any
    if c1 == Prepend {
        return (false, false);
    }
    // GB9a: any x SpacingMark
    if c2 == SpacingMark {
        return (false, false);
    }
    // GB9: any x (Extend | ZWJ)
    if matches!(c2, Extend | Zwj) {
        return (false, false);
    }
    // GB9c: Indic conjunct
    if state.get(STATE_INCB_LINKER) && range_contains(&INCB_CONSONANT, cp2) {
        return (false, false);
    }
    // Ghostty refinement of GB9 for emoji skin-tone modifiers: attach only to an
    // Emoji_Modifier_Base so stray skin-tone modifiers render as their own 2-col patch.
    if c2 == EmojiModifier {
        return (!range_contains(&EMOJI_MODIFIER_BASE, cp1), false);
    }
    // GB11: Extended_Pictographic (Extend | EmojiModifier)* ZWJ x Extended_Pictographic
    if ext_pict_before_zwj && c2 == ExtendedPictographic {
        return (false, true);
    }
    // GB12/GB13: Regional Indicators pair up, breaking after every pair.
    if c1 == RegionalIndicator && c2 == RegionalIndicator {
        let paired = state.get(STATE_REGIONAL_INDICATOR);
        state.set(STATE_REGIONAL_INDICATOR, !paired);
        return (paired, false);
    }
    // GB999: otherwise, break.
    (true, false)
}

// ================================================================================================
// Embedded Unicode 15.1.0 range tables (sorted, merged inclusive `(first, last)` ranges).
// Derived from Unicode Character Database 15.1.0 (EastAsianWidth.txt, DerivedCoreProperties.txt,
// DerivedGeneralCategory.txt, GraphemeBreakProperty.txt, emoji-data.txt), matching `glyph-vt`.
// ================================================================================================

/// East_Asian_Width W/F, plus Emoji_Presentation.
static WIDE: [(u32, u32); 120] = [
    (0x1100, 0x115F),
    (0x231A, 0x231B),
    (0x2329, 0x232A),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3),
    (0x2F00, 0x2FD5),
    (0x2FF0, 0x303E),
    (0x3041, 0x3096),
    (0x3099, 0x30FF),
    (0x3105, 0x312F),
    (0x3131, 0x318E),
    (0x3190, 0x31E3),
    (0x31EF, 0x321E),
    (0x3220, 0x3247),
    (0x3250, 0x4DBF),
    (0x4E00, 0xA48C),
    (0xA490, 0xA4C6),
    (0xA960, 0xA97C),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE52),
    (0xFE54, 0xFE66),
    (0xFE68, 0xFE6B),
    (0xFF01, 0xFF60),
    (0xFFE0, 0xFFE6),
    (0x16FE0, 0x16FE4),
    (0x16FF0, 0x16FF1),
    (0x17000, 0x187F7),
    (0x18800, 0x18CD5),
    (0x18D00, 0x18D08),
    (0x1AFF0, 0x1AFF3),
    (0x1AFF5, 0x1AFFB),
    (0x1AFFD, 0x1AFFE),
    (0x1B000, 0x1B122),
    (0x1B132, 0x1B132),
    (0x1B150, 0x1B152),
    (0x1B155, 0x1B155),
    (0x1B164, 0x1B167),
    (0x1B170, 0x1B2FB),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1E6, 0x1F202),
    (0x1F210, 0x1F23B),
    (0x1F240, 0x1F248),
    (0x1F250, 0x1F251),
    (0x1F260, 0x1F265),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA88),
    (0x1FA90, 0x1FABD),
    (0x1FABF, 0x1FAC5),
    (0x1FACE, 0x1FADB),
    (0x1FAE0, 0x1FAE8),
    (0x1FAF0, 0x1FAF8),
    (0x20000, 0x2FFFD),
    (0x30000, 0x3FFFD),
];

/// Combining marks, format characters, variation selectors, and Hangul V/T jamo.
static ZERO: [(u32, u32); 355] = [
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C7),
    (0x0610, 0x061A),
    (0x061C, 0x061C),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DC),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x0711, 0x0711),
    (0x0730, 0x074A),
    (0x07A6, 0x07B0),
    (0x07EB, 0x07F3),
    (0x07FD, 0x07FD),
    (0x0816, 0x0819),
    (0x081B, 0x0823),
    (0x0825, 0x0827),
    (0x0829, 0x082D),
    (0x0859, 0x085B),
    (0x0898, 0x089F),
    (0x08CA, 0x08E1),
    (0x08E3, 0x0902),
    (0x093A, 0x093A),
    (0x093C, 0x093C),
    (0x0941, 0x0948),
    (0x094D, 0x094D),
    (0x0951, 0x0957),
    (0x0962, 0x0963),
    (0x0981, 0x0981),
    (0x09BC, 0x09BC),
    (0x09C1, 0x09C4),
    (0x09CD, 0x09CD),
    (0x09E2, 0x09E3),
    (0x09FE, 0x09FE),
    (0x0A01, 0x0A02),
    (0x0A3C, 0x0A3C),
    (0x0A41, 0x0A42),
    (0x0A47, 0x0A48),
    (0x0A4B, 0x0A4D),
    (0x0A51, 0x0A51),
    (0x0A70, 0x0A71),
    (0x0A75, 0x0A75),
    (0x0A81, 0x0A82),
    (0x0ABC, 0x0ABC),
    (0x0AC1, 0x0AC5),
    (0x0AC7, 0x0AC8),
    (0x0ACD, 0x0ACD),
    (0x0AE2, 0x0AE3),
    (0x0AFA, 0x0AFF),
    (0x0B01, 0x0B01),
    (0x0B3C, 0x0B3C),
    (0x0B3F, 0x0B3F),
    (0x0B41, 0x0B44),
    (0x0B4D, 0x0B4D),
    (0x0B55, 0x0B56),
    (0x0B62, 0x0B63),
    (0x0B82, 0x0B82),
    (0x0BC0, 0x0BC0),
    (0x0BCD, 0x0BCD),
    (0x0C00, 0x0C00),
    (0x0C04, 0x0C04),
    (0x0C3C, 0x0C3C),
    (0x0C3E, 0x0C40),
    (0x0C46, 0x0C48),
    (0x0C4A, 0x0C4D),
    (0x0C55, 0x0C56),
    (0x0C62, 0x0C63),
    (0x0C81, 0x0C81),
    (0x0CBC, 0x0CBC),
    (0x0CBF, 0x0CBF),
    (0x0CC6, 0x0CC6),
    (0x0CCC, 0x0CCD),
    (0x0CE2, 0x0CE3),
    (0x0D00, 0x0D01),
    (0x0D3B, 0x0D3C),
    (0x0D41, 0x0D44),
    (0x0D4D, 0x0D4D),
    (0x0D62, 0x0D63),
    (0x0D81, 0x0D81),
    (0x0DCA, 0x0DCA),
    (0x0DD2, 0x0DD4),
    (0x0DD6, 0x0DD6),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x0EB1, 0x0EB1),
    (0x0EB4, 0x0EBC),
    (0x0EC8, 0x0ECE),
    (0x0F18, 0x0F19),
    (0x0F35, 0x0F35),
    (0x0F37, 0x0F37),
    (0x0F39, 0x0F39),
    (0x0F71, 0x0F7E),
    (0x0F80, 0x0F84),
    (0x0F86, 0x0F87),
    (0x0F8D, 0x0F97),
    (0x0F99, 0x0FBC),
    (0x0FC6, 0x0FC6),
    (0x102D, 0x1030),
    (0x1032, 0x1037),
    (0x1039, 0x103A),
    (0x103D, 0x103E),
    (0x1058, 0x1059),
    (0x105E, 0x1060),
    (0x1071, 0x1074),
    (0x1082, 0x1082),
    (0x1085, 0x1086),
    (0x108D, 0x108D),
    (0x109D, 0x109D),
    (0x1160, 0x11FF),
    (0x135D, 0x135F),
    (0x1712, 0x1714),
    (0x1732, 0x1733),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17B4, 0x17B5),
    (0x17B7, 0x17BD),
    (0x17C6, 0x17C6),
    (0x17C9, 0x17D3),
    (0x17DD, 0x17DD),
    (0x180B, 0x180F),
    (0x1885, 0x1886),
    (0x18A9, 0x18A9),
    (0x1920, 0x1922),
    (0x1927, 0x1928),
    (0x1932, 0x1932),
    (0x1939, 0x193B),
    (0x1A17, 0x1A18),
    (0x1A1B, 0x1A1B),
    (0x1A56, 0x1A56),
    (0x1A58, 0x1A5E),
    (0x1A60, 0x1A60),
    (0x1A62, 0x1A62),
    (0x1A65, 0x1A6C),
    (0x1A73, 0x1A7C),
    (0x1A7F, 0x1A7F),
    (0x1AB0, 0x1ACE),
    (0x1B00, 0x1B03),
    (0x1B34, 0x1B34),
    (0x1B36, 0x1B3A),
    (0x1B3C, 0x1B3C),
    (0x1B42, 0x1B42),
    (0x1B6B, 0x1B73),
    (0x1B80, 0x1B81),
    (0x1BA2, 0x1BA5),
    (0x1BA8, 0x1BA9),
    (0x1BAB, 0x1BAD),
    (0x1BE6, 0x1BE6),
    (0x1BE8, 0x1BE9),
    (0x1BED, 0x1BED),
    (0x1BEF, 0x1BF1),
    (0x1C2C, 0x1C33),
    (0x1C36, 0x1C37),
    (0x1CD0, 0x1CD2),
    (0x1CD4, 0x1CE0),
    (0x1CE2, 0x1CE8),
    (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4),
    (0x1CF8, 0x1CF9),
    (0x1DC0, 0x1DFF),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0x20D0, 0x20F0),
    (0x2CEF, 0x2CF1),
    (0x2D7F, 0x2D7F),
    (0x2DE0, 0x2DFF),
    (0x302A, 0x302D),
    (0x3099, 0x309A),
    (0xA66F, 0xA672),
    (0xA674, 0xA67D),
    (0xA69E, 0xA69F),
    (0xA6F0, 0xA6F1),
    (0xA802, 0xA802),
    (0xA806, 0xA806),
    (0xA80B, 0xA80B),
    (0xA825, 0xA826),
    (0xA82C, 0xA82C),
    (0xA8C4, 0xA8C5),
    (0xA8E0, 0xA8F1),
    (0xA8FF, 0xA8FF),
    (0xA926, 0xA92D),
    (0xA947, 0xA951),
    (0xA980, 0xA982),
    (0xA9B3, 0xA9B3),
    (0xA9B6, 0xA9B9),
    (0xA9BC, 0xA9BD),
    (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA2E),
    (0xAA31, 0xAA32),
    (0xAA35, 0xAA36),
    (0xAA43, 0xAA43),
    (0xAA4C, 0xAA4C),
    (0xAA7C, 0xAA7C),
    (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8),
    (0xAABE, 0xAABF),
    (0xAAC1, 0xAAC1),
    (0xAAEC, 0xAAED),
    (0xAAF6, 0xAAF6),
    (0xABE5, 0xABE5),
    (0xABE8, 0xABE8),
    (0xABED, 0xABED),
    (0xD7B0, 0xD7C6),
    (0xD7CB, 0xD7FB),
    (0xFB1E, 0xFB1E),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x101FD, 0x101FD),
    (0x102E0, 0x102E0),
    (0x10376, 0x1037A),
    (0x10A01, 0x10A03),
    (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0F),
    (0x10A38, 0x10A3A),
    (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6),
    (0x10D24, 0x10D27),
    (0x10EAB, 0x10EAC),
    (0x10EFD, 0x10EFF),
    (0x10F46, 0x10F50),
    (0x10F82, 0x10F85),
    (0x11001, 0x11001),
    (0x11038, 0x11046),
    (0x11070, 0x11070),
    (0x11073, 0x11074),
    (0x1107F, 0x11081),
    (0x110B3, 0x110B6),
    (0x110B9, 0x110BA),
    (0x110C2, 0x110C2),
    (0x11100, 0x11102),
    (0x11127, 0x1112B),
    (0x1112D, 0x11134),
    (0x11173, 0x11173),
    (0x11180, 0x11181),
    (0x111B6, 0x111BE),
    (0x111C9, 0x111CC),
    (0x111CF, 0x111CF),
    (0x1122F, 0x11231),
    (0x11234, 0x11234),
    (0x11236, 0x11237),
    (0x1123E, 0x1123E),
    (0x11241, 0x11241),
    (0x112DF, 0x112DF),
    (0x112E3, 0x112EA),
    (0x11300, 0x11301),
    (0x1133B, 0x1133C),
    (0x11340, 0x11340),
    (0x11366, 0x1136C),
    (0x11370, 0x11374),
    (0x11438, 0x1143F),
    (0x11442, 0x11444),
    (0x11446, 0x11446),
    (0x1145E, 0x1145E),
    (0x114B3, 0x114B8),
    (0x114BA, 0x114BA),
    (0x114BF, 0x114C0),
    (0x114C2, 0x114C3),
    (0x115B2, 0x115B5),
    (0x115BC, 0x115BD),
    (0x115BF, 0x115C0),
    (0x115DC, 0x115DD),
    (0x11633, 0x1163A),
    (0x1163D, 0x1163D),
    (0x1163F, 0x11640),
    (0x116AB, 0x116AB),
    (0x116AD, 0x116AD),
    (0x116B0, 0x116B5),
    (0x116B7, 0x116B7),
    (0x1171D, 0x1171F),
    (0x11722, 0x11725),
    (0x11727, 0x1172B),
    (0x1182F, 0x11837),
    (0x11839, 0x1183A),
    (0x1193B, 0x1193C),
    (0x1193E, 0x1193E),
    (0x11943, 0x11943),
    (0x119D4, 0x119D7),
    (0x119DA, 0x119DB),
    (0x119E0, 0x119E0),
    (0x11A01, 0x11A0A),
    (0x11A33, 0x11A38),
    (0x11A3B, 0x11A3E),
    (0x11A47, 0x11A47),
    (0x11A51, 0x11A56),
    (0x11A59, 0x11A5B),
    (0x11A8A, 0x11A96),
    (0x11A98, 0x11A99),
    (0x11C30, 0x11C36),
    (0x11C38, 0x11C3D),
    (0x11C3F, 0x11C3F),
    (0x11C92, 0x11CA7),
    (0x11CAA, 0x11CB0),
    (0x11CB2, 0x11CB3),
    (0x11CB5, 0x11CB6),
    (0x11D31, 0x11D36),
    (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D),
    (0x11D3F, 0x11D45),
    (0x11D47, 0x11D47),
    (0x11D90, 0x11D91),
    (0x11D95, 0x11D95),
    (0x11D97, 0x11D97),
    (0x11EF3, 0x11EF4),
    (0x11F00, 0x11F01),
    (0x11F36, 0x11F3A),
    (0x11F40, 0x11F40),
    (0x11F42, 0x11F42),
    (0x13430, 0x13440),
    (0x13447, 0x13455),
    (0x16AF0, 0x16AF4),
    (0x16B30, 0x16B36),
    (0x16F4F, 0x16F4F),
    (0x16F8F, 0x16F92),
    (0x16FE4, 0x16FE4),
    (0x1BC9D, 0x1BC9E),
    (0x1BCA0, 0x1BCA3),
    (0x1CF00, 0x1CF2D),
    (0x1CF30, 0x1CF46),
    (0x1D167, 0x1D169),
    (0x1D173, 0x1D182),
    (0x1D185, 0x1D18B),
    (0x1D1AA, 0x1D1AD),
    (0x1D242, 0x1D244),
    (0x1DA00, 0x1DA36),
    (0x1DA3B, 0x1DA6C),
    (0x1DA75, 0x1DA75),
    (0x1DA84, 0x1DA84),
    (0x1DA9B, 0x1DA9F),
    (0x1DAA1, 0x1DAAF),
    (0x1E000, 0x1E006),
    (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021),
    (0x1E023, 0x1E024),
    (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F),
    (0x1E130, 0x1E136),
    (0x1E2AE, 0x1E2AE),
    (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF),
    (0x1E8D0, 0x1E8D6),
    (0x1E944, 0x1E94A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
    (0xE0100, 0xE01EF),
];

/// Grapheme_Cluster_Break=Extend.
static GB_EXTEND: [(u32, u32); 364] = [
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C7),
    (0x0610, 0x061A),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DC),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x0711, 0x0711),
    (0x0730, 0x074A),
    (0x07A6, 0x07B0),
    (0x07EB, 0x07F3),
    (0x07FD, 0x07FD),
    (0x0816, 0x0819),
    (0x081B, 0x0823),
    (0x0825, 0x0827),
    (0x0829, 0x082D),
    (0x0859, 0x085B),
    (0x0898, 0x089F),
    (0x08CA, 0x08E1),
    (0x08E3, 0x0902),
    (0x093A, 0x093A),
    (0x093C, 0x093C),
    (0x0941, 0x0948),
    (0x094D, 0x094D),
    (0x0951, 0x0957),
    (0x0962, 0x0963),
    (0x0981, 0x0981),
    (0x09BC, 0x09BC),
    (0x09BE, 0x09BE),
    (0x09C1, 0x09C4),
    (0x09CD, 0x09CD),
    (0x09D7, 0x09D7),
    (0x09E2, 0x09E3),
    (0x09FE, 0x09FE),
    (0x0A01, 0x0A02),
    (0x0A3C, 0x0A3C),
    (0x0A41, 0x0A42),
    (0x0A47, 0x0A48),
    (0x0A4B, 0x0A4D),
    (0x0A51, 0x0A51),
    (0x0A70, 0x0A71),
    (0x0A75, 0x0A75),
    (0x0A81, 0x0A82),
    (0x0ABC, 0x0ABC),
    (0x0AC1, 0x0AC5),
    (0x0AC7, 0x0AC8),
    (0x0ACD, 0x0ACD),
    (0x0AE2, 0x0AE3),
    (0x0AFA, 0x0AFF),
    (0x0B01, 0x0B01),
    (0x0B3C, 0x0B3C),
    (0x0B3E, 0x0B3F),
    (0x0B41, 0x0B44),
    (0x0B4D, 0x0B4D),
    (0x0B55, 0x0B57),
    (0x0B62, 0x0B63),
    (0x0B82, 0x0B82),
    (0x0BBE, 0x0BBE),
    (0x0BC0, 0x0BC0),
    (0x0BCD, 0x0BCD),
    (0x0BD7, 0x0BD7),
    (0x0C00, 0x0C00),
    (0x0C04, 0x0C04),
    (0x0C3C, 0x0C3C),
    (0x0C3E, 0x0C40),
    (0x0C46, 0x0C48),
    (0x0C4A, 0x0C4D),
    (0x0C55, 0x0C56),
    (0x0C62, 0x0C63),
    (0x0C81, 0x0C81),
    (0x0CBC, 0x0CBC),
    (0x0CBF, 0x0CBF),
    (0x0CC2, 0x0CC2),
    (0x0CC6, 0x0CC6),
    (0x0CCC, 0x0CCD),
    (0x0CD5, 0x0CD6),
    (0x0CE2, 0x0CE3),
    (0x0D00, 0x0D01),
    (0x0D3B, 0x0D3C),
    (0x0D3E, 0x0D3E),
    (0x0D41, 0x0D44),
    (0x0D4D, 0x0D4D),
    (0x0D57, 0x0D57),
    (0x0D62, 0x0D63),
    (0x0D81, 0x0D81),
    (0x0DCA, 0x0DCA),
    (0x0DCF, 0x0DCF),
    (0x0DD2, 0x0DD4),
    (0x0DD6, 0x0DD6),
    (0x0DDF, 0x0DDF),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x0EB1, 0x0EB1),
    (0x0EB4, 0x0EBC),
    (0x0EC8, 0x0ECE),
    (0x0F18, 0x0F19),
    (0x0F35, 0x0F35),
    (0x0F37, 0x0F37),
    (0x0F39, 0x0F39),
    (0x0F71, 0x0F7E),
    (0x0F80, 0x0F84),
    (0x0F86, 0x0F87),
    (0x0F8D, 0x0F97),
    (0x0F99, 0x0FBC),
    (0x0FC6, 0x0FC6),
    (0x102D, 0x1030),
    (0x1032, 0x1037),
    (0x1039, 0x103A),
    (0x103D, 0x103E),
    (0x1058, 0x1059),
    (0x105E, 0x1060),
    (0x1071, 0x1074),
    (0x1082, 0x1082),
    (0x1085, 0x1086),
    (0x108D, 0x108D),
    (0x109D, 0x109D),
    (0x135D, 0x135F),
    (0x1712, 0x1714),
    (0x1732, 0x1733),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17B4, 0x17B5),
    (0x17B7, 0x17BD),
    (0x17C6, 0x17C6),
    (0x17C9, 0x17D3),
    (0x17DD, 0x17DD),
    (0x180B, 0x180D),
    (0x180F, 0x180F),
    (0x1885, 0x1886),
    (0x18A9, 0x18A9),
    (0x1920, 0x1922),
    (0x1927, 0x1928),
    (0x1932, 0x1932),
    (0x1939, 0x193B),
    (0x1A17, 0x1A18),
    (0x1A1B, 0x1A1B),
    (0x1A56, 0x1A56),
    (0x1A58, 0x1A5E),
    (0x1A60, 0x1A60),
    (0x1A62, 0x1A62),
    (0x1A65, 0x1A6C),
    (0x1A73, 0x1A7C),
    (0x1A7F, 0x1A7F),
    (0x1AB0, 0x1ACE),
    (0x1B00, 0x1B03),
    (0x1B34, 0x1B3A),
    (0x1B3C, 0x1B3C),
    (0x1B42, 0x1B42),
    (0x1B6B, 0x1B73),
    (0x1B80, 0x1B81),
    (0x1BA2, 0x1BA5),
    (0x1BA8, 0x1BA9),
    (0x1BAB, 0x1BAD),
    (0x1BE6, 0x1BE6),
    (0x1BE8, 0x1BE9),
    (0x1BED, 0x1BED),
    (0x1BEF, 0x1BF1),
    (0x1C2C, 0x1C33),
    (0x1C36, 0x1C37),
    (0x1CD0, 0x1CD2),
    (0x1CD4, 0x1CE0),
    (0x1CE2, 0x1CE8),
    (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4),
    (0x1CF8, 0x1CF9),
    (0x1DC0, 0x1DFF),
    (0x200C, 0x200C),
    (0x20D0, 0x20F0),
    (0x2CEF, 0x2CF1),
    (0x2D7F, 0x2D7F),
    (0x2DE0, 0x2DFF),
    (0x302A, 0x302F),
    (0x3099, 0x309A),
    (0xA66F, 0xA672),
    (0xA674, 0xA67D),
    (0xA69E, 0xA69F),
    (0xA6F0, 0xA6F1),
    (0xA802, 0xA802),
    (0xA806, 0xA806),
    (0xA80B, 0xA80B),
    (0xA825, 0xA826),
    (0xA82C, 0xA82C),
    (0xA8C4, 0xA8C5),
    (0xA8E0, 0xA8F1),
    (0xA8FF, 0xA8FF),
    (0xA926, 0xA92D),
    (0xA947, 0xA951),
    (0xA980, 0xA982),
    (0xA9B3, 0xA9B3),
    (0xA9B6, 0xA9B9),
    (0xA9BC, 0xA9BD),
    (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA2E),
    (0xAA31, 0xAA32),
    (0xAA35, 0xAA36),
    (0xAA43, 0xAA43),
    (0xAA4C, 0xAA4C),
    (0xAA7C, 0xAA7C),
    (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8),
    (0xAABE, 0xAABF),
    (0xAAC1, 0xAAC1),
    (0xAAEC, 0xAAED),
    (0xAAF6, 0xAAF6),
    (0xABE5, 0xABE5),
    (0xABE8, 0xABE8),
    (0xABED, 0xABED),
    (0xFB1E, 0xFB1E),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0xFF9E, 0xFF9F),
    (0x101FD, 0x101FD),
    (0x102E0, 0x102E0),
    (0x10376, 0x1037A),
    (0x10A01, 0x10A03),
    (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0F),
    (0x10A38, 0x10A3A),
    (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6),
    (0x10D24, 0x10D27),
    (0x10EAB, 0x10EAC),
    (0x10EFD, 0x10EFF),
    (0x10F46, 0x10F50),
    (0x10F82, 0x10F85),
    (0x11001, 0x11001),
    (0x11038, 0x11046),
    (0x11070, 0x11070),
    (0x11073, 0x11074),
    (0x1107F, 0x11081),
    (0x110B3, 0x110B6),
    (0x110B9, 0x110BA),
    (0x110C2, 0x110C2),
    (0x11100, 0x11102),
    (0x11127, 0x1112B),
    (0x1112D, 0x11134),
    (0x11173, 0x11173),
    (0x11180, 0x11181),
    (0x111B6, 0x111BE),
    (0x111C9, 0x111CC),
    (0x111CF, 0x111CF),
    (0x1122F, 0x11231),
    (0x11234, 0x11234),
    (0x11236, 0x11237),
    (0x1123E, 0x1123E),
    (0x11241, 0x11241),
    (0x112DF, 0x112DF),
    (0x112E3, 0x112EA),
    (0x11300, 0x11301),
    (0x1133B, 0x1133C),
    (0x1133E, 0x1133E),
    (0x11340, 0x11340),
    (0x11357, 0x11357),
    (0x11366, 0x1136C),
    (0x11370, 0x11374),
    (0x11438, 0x1143F),
    (0x11442, 0x11444),
    (0x11446, 0x11446),
    (0x1145E, 0x1145E),
    (0x114B0, 0x114B0),
    (0x114B3, 0x114B8),
    (0x114BA, 0x114BA),
    (0x114BD, 0x114BD),
    (0x114BF, 0x114C0),
    (0x114C2, 0x114C3),
    (0x115AF, 0x115AF),
    (0x115B2, 0x115B5),
    (0x115BC, 0x115BD),
    (0x115BF, 0x115C0),
    (0x115DC, 0x115DD),
    (0x11633, 0x1163A),
    (0x1163D, 0x1163D),
    (0x1163F, 0x11640),
    (0x116AB, 0x116AB),
    (0x116AD, 0x116AD),
    (0x116B0, 0x116B5),
    (0x116B7, 0x116B7),
    (0x1171D, 0x1171F),
    (0x11722, 0x11725),
    (0x11727, 0x1172B),
    (0x1182F, 0x11837),
    (0x11839, 0x1183A),
    (0x11930, 0x11930),
    (0x1193B, 0x1193C),
    (0x1193E, 0x1193E),
    (0x11943, 0x11943),
    (0x119D4, 0x119D7),
    (0x119DA, 0x119DB),
    (0x119E0, 0x119E0),
    (0x11A01, 0x11A0A),
    (0x11A33, 0x11A38),
    (0x11A3B, 0x11A3E),
    (0x11A47, 0x11A47),
    (0x11A51, 0x11A56),
    (0x11A59, 0x11A5B),
    (0x11A8A, 0x11A96),
    (0x11A98, 0x11A99),
    (0x11C30, 0x11C36),
    (0x11C38, 0x11C3D),
    (0x11C3F, 0x11C3F),
    (0x11C92, 0x11CA7),
    (0x11CAA, 0x11CB0),
    (0x11CB2, 0x11CB3),
    (0x11CB5, 0x11CB6),
    (0x11D31, 0x11D36),
    (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D),
    (0x11D3F, 0x11D45),
    (0x11D47, 0x11D47),
    (0x11D90, 0x11D91),
    (0x11D95, 0x11D95),
    (0x11D97, 0x11D97),
    (0x11EF3, 0x11EF4),
    (0x11F00, 0x11F01),
    (0x11F36, 0x11F3A),
    (0x11F40, 0x11F40),
    (0x11F42, 0x11F42),
    (0x13440, 0x13440),
    (0x13447, 0x13455),
    (0x16AF0, 0x16AF4),
    (0x16B30, 0x16B36),
    (0x16F4F, 0x16F4F),
    (0x16F8F, 0x16F92),
    (0x16FE4, 0x16FE4),
    (0x1BC9D, 0x1BC9E),
    (0x1CF00, 0x1CF2D),
    (0x1CF30, 0x1CF46),
    (0x1D165, 0x1D165),
    (0x1D167, 0x1D169),
    (0x1D16E, 0x1D172),
    (0x1D17B, 0x1D182),
    (0x1D185, 0x1D18B),
    (0x1D1AA, 0x1D1AD),
    (0x1D242, 0x1D244),
    (0x1DA00, 0x1DA36),
    (0x1DA3B, 0x1DA6C),
    (0x1DA75, 0x1DA75),
    (0x1DA84, 0x1DA84),
    (0x1DA9B, 0x1DA9F),
    (0x1DAA1, 0x1DAAF),
    (0x1E000, 0x1E006),
    (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021),
    (0x1E023, 0x1E024),
    (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F),
    (0x1E130, 0x1E136),
    (0x1E2AE, 0x1E2AE),
    (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF),
    (0x1E8D0, 0x1E8D6),
    (0x1E944, 0x1E94A),
    (0x1F3FB, 0x1F3FF),
    (0xE0020, 0xE007F),
    (0xE0100, 0xE01EF),
];

/// Grapheme_Cluster_Break=SpacingMark.
static GB_SPACINGMARK: [(u32, u32); 165] = [
    (0x0903, 0x0903),
    (0x093B, 0x093B),
    (0x093E, 0x0940),
    (0x0949, 0x094C),
    (0x094E, 0x094F),
    (0x0982, 0x0983),
    (0x09BF, 0x09C0),
    (0x09C7, 0x09C8),
    (0x09CB, 0x09CC),
    (0x0A03, 0x0A03),
    (0x0A3E, 0x0A40),
    (0x0A83, 0x0A83),
    (0x0ABE, 0x0AC0),
    (0x0AC9, 0x0AC9),
    (0x0ACB, 0x0ACC),
    (0x0B02, 0x0B03),
    (0x0B40, 0x0B40),
    (0x0B47, 0x0B48),
    (0x0B4B, 0x0B4C),
    (0x0BBF, 0x0BBF),
    (0x0BC1, 0x0BC2),
    (0x0BC6, 0x0BC8),
    (0x0BCA, 0x0BCC),
    (0x0C01, 0x0C03),
    (0x0C41, 0x0C44),
    (0x0C82, 0x0C83),
    (0x0CBE, 0x0CBE),
    (0x0CC0, 0x0CC1),
    (0x0CC3, 0x0CC4),
    (0x0CC7, 0x0CC8),
    (0x0CCA, 0x0CCB),
    (0x0CF3, 0x0CF3),
    (0x0D02, 0x0D03),
    (0x0D3F, 0x0D40),
    (0x0D46, 0x0D48),
    (0x0D4A, 0x0D4C),
    (0x0D82, 0x0D83),
    (0x0DD0, 0x0DD1),
    (0x0DD8, 0x0DDE),
    (0x0DF2, 0x0DF3),
    (0x0E33, 0x0E33),
    (0x0EB3, 0x0EB3),
    (0x0F3E, 0x0F3F),
    (0x0F7F, 0x0F7F),
    (0x1031, 0x1031),
    (0x103B, 0x103C),
    (0x1056, 0x1057),
    (0x1084, 0x1084),
    (0x1715, 0x1715),
    (0x1734, 0x1734),
    (0x17B6, 0x17B6),
    (0x17BE, 0x17C5),
    (0x17C7, 0x17C8),
    (0x1923, 0x1926),
    (0x1929, 0x192B),
    (0x1930, 0x1931),
    (0x1933, 0x1938),
    (0x1A19, 0x1A1A),
    (0x1A55, 0x1A55),
    (0x1A57, 0x1A57),
    (0x1A6D, 0x1A72),
    (0x1B04, 0x1B04),
    (0x1B3B, 0x1B3B),
    (0x1B3D, 0x1B41),
    (0x1B43, 0x1B44),
    (0x1B82, 0x1B82),
    (0x1BA1, 0x1BA1),
    (0x1BA6, 0x1BA7),
    (0x1BAA, 0x1BAA),
    (0x1BE7, 0x1BE7),
    (0x1BEA, 0x1BEC),
    (0x1BEE, 0x1BEE),
    (0x1BF2, 0x1BF3),
    (0x1C24, 0x1C2B),
    (0x1C34, 0x1C35),
    (0x1CE1, 0x1CE1),
    (0x1CF7, 0x1CF7),
    (0xA823, 0xA824),
    (0xA827, 0xA827),
    (0xA880, 0xA881),
    (0xA8B4, 0xA8C3),
    (0xA952, 0xA953),
    (0xA983, 0xA983),
    (0xA9B4, 0xA9B5),
    (0xA9BA, 0xA9BB),
    (0xA9BE, 0xA9C0),
    (0xAA2F, 0xAA30),
    (0xAA33, 0xAA34),
    (0xAA4D, 0xAA4D),
    (0xAAEB, 0xAAEB),
    (0xAAEE, 0xAAEF),
    (0xAAF5, 0xAAF5),
    (0xABE3, 0xABE4),
    (0xABE6, 0xABE7),
    (0xABE9, 0xABEA),
    (0xABEC, 0xABEC),
    (0x11000, 0x11000),
    (0x11002, 0x11002),
    (0x11082, 0x11082),
    (0x110B0, 0x110B2),
    (0x110B7, 0x110B8),
    (0x1112C, 0x1112C),
    (0x11145, 0x11146),
    (0x11182, 0x11182),
    (0x111B3, 0x111B5),
    (0x111BF, 0x111C0),
    (0x111CE, 0x111CE),
    (0x1122C, 0x1122E),
    (0x11232, 0x11233),
    (0x11235, 0x11235),
    (0x112E0, 0x112E2),
    (0x11302, 0x11303),
    (0x1133F, 0x1133F),
    (0x11341, 0x11344),
    (0x11347, 0x11348),
    (0x1134B, 0x1134D),
    (0x11362, 0x11363),
    (0x11435, 0x11437),
    (0x11440, 0x11441),
    (0x11445, 0x11445),
    (0x114B1, 0x114B2),
    (0x114B9, 0x114B9),
    (0x114BB, 0x114BC),
    (0x114BE, 0x114BE),
    (0x114C1, 0x114C1),
    (0x115B0, 0x115B1),
    (0x115B8, 0x115BB),
    (0x115BE, 0x115BE),
    (0x11630, 0x11632),
    (0x1163B, 0x1163C),
    (0x1163E, 0x1163E),
    (0x116AC, 0x116AC),
    (0x116AE, 0x116AF),
    (0x116B6, 0x116B6),
    (0x11726, 0x11726),
    (0x1182C, 0x1182E),
    (0x11838, 0x11838),
    (0x11931, 0x11935),
    (0x11937, 0x11938),
    (0x1193D, 0x1193D),
    (0x11940, 0x11940),
    (0x11942, 0x11942),
    (0x119D1, 0x119D3),
    (0x119DC, 0x119DF),
    (0x119E4, 0x119E4),
    (0x11A39, 0x11A39),
    (0x11A57, 0x11A58),
    (0x11A97, 0x11A97),
    (0x11C2F, 0x11C2F),
    (0x11C3E, 0x11C3E),
    (0x11CA9, 0x11CA9),
    (0x11CB1, 0x11CB1),
    (0x11CB4, 0x11CB4),
    (0x11D8A, 0x11D8E),
    (0x11D93, 0x11D94),
    (0x11D96, 0x11D96),
    (0x11EF5, 0x11EF6),
    (0x11F03, 0x11F03),
    (0x11F34, 0x11F35),
    (0x11F3E, 0x11F3F),
    (0x11F41, 0x11F41),
    (0x16F51, 0x16F87),
    (0x16FF0, 0x16FF1),
    (0x1D166, 0x1D166),
    (0x1D16D, 0x1D16D),
];

/// Grapheme_Cluster_Break=Prepend.
static GB_PREPEND: [(u32, u32); 15] = [
    (0x0600, 0x0605),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x0D4E, 0x0D4E),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x111C2, 0x111C3),
    (0x1193F, 0x1193F),
    (0x11941, 0x11941),
    (0x11A3A, 0x11A3A),
    (0x11A84, 0x11A89),
    (0x11D46, 0x11D46),
    (0x11F02, 0x11F02),
];

/// Grapheme_Cluster_Break=Control (excluding CR/LF which are handled inline).
static GB_CONTROL: [(u32, u32); 17] = [
    (0x0000, 0x001F),
    (0x007F, 0x009F),
    (0x00AD, 0x00AD),
    (0x061C, 0x061C),
    (0x180E, 0x180E),
    (0x200B, 0x200B),
    (0x200E, 0x200F),
    (0x2028, 0x202E),
    (0x2060, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF0, 0xFFFB),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0000, 0xE001F),
    (0xE0080, 0xE00FF),
    (0xE01F0, 0xE0FFF),
];

/// Extended_Pictographic where Grapheme_Cluster_Break=Other.
static GB_EXTENDED_PICTOGRAPHIC: [(u32, u32); 78] = [
    (0x00A9, 0x00A9),
    (0x00AE, 0x00AE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x2388, 0x2388),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2605),
    (0x2607, 0x2612),
    (0x2614, 0x2685),
    (0x2690, 0x2705),
    (0x2708, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2767),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F000, 0x1F0FF),
    (0x1F10D, 0x1F10F),
    (0x1F12F, 0x1F12F),
    (0x1F16C, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1AD, 0x1F1E5),
    (0x1F201, 0x1F20F),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A),
    (0x1F23C, 0x1F23F),
    (0x1F249, 0x1F3FA),
    (0x1F400, 0x1F53D),
    (0x1F546, 0x1F64F),
    (0x1F680, 0x1F6FF),
    (0x1F774, 0x1F77F),
    (0x1F7D5, 0x1F7FF),
    (0x1F80C, 0x1F80F),
    (0x1F848, 0x1F84F),
    (0x1F85A, 0x1F85F),
    (0x1F888, 0x1F88F),
    (0x1F8AE, 0x1F8FF),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1FAFF),
    (0x1FC00, 0x1FFFD),
];

/// Emoji_Modifier_Base: codepoints to which skin-tone modifiers (`U+1F3FB..=U+1F3FF`) attach.
static EMOJI_MODIFIER_BASE: [(u32, u32); 40] = [
    (0x261D, 0x261D),
    (0x26F9, 0x26F9),
    (0x270A, 0x270D),
    (0x1F385, 0x1F385),
    (0x1F3C2, 0x1F3C4),
    (0x1F3C7, 0x1F3C7),
    (0x1F3CA, 0x1F3CC),
    (0x1F442, 0x1F443),
    (0x1F446, 0x1F450),
    (0x1F466, 0x1F478),
    (0x1F47C, 0x1F47C),
    (0x1F481, 0x1F483),
    (0x1F485, 0x1F487),
    (0x1F48F, 0x1F48F),
    (0x1F491, 0x1F491),
    (0x1F4AA, 0x1F4AA),
    (0x1F574, 0x1F575),
    (0x1F57A, 0x1F57A),
    (0x1F590, 0x1F590),
    (0x1F595, 0x1F596),
    (0x1F645, 0x1F647),
    (0x1F64B, 0x1F64F),
    (0x1F6A3, 0x1F6A3),
    (0x1F6B4, 0x1F6B6),
    (0x1F6C0, 0x1F6C0),
    (0x1F6CC, 0x1F6CC),
    (0x1F90C, 0x1F90C),
    (0x1F90F, 0x1F90F),
    (0x1F918, 0x1F91F),
    (0x1F926, 0x1F926),
    (0x1F930, 0x1F939),
    (0x1F93C, 0x1F93E),
    (0x1F977, 0x1F977),
    (0x1F9B5, 0x1F9B6),
    (0x1F9B8, 0x1F9B9),
    (0x1F9BB, 0x1F9BB),
    (0x1F9CD, 0x1F9CF),
    (0x1F9D1, 0x1F9DD),
    (0x1FAC3, 0x1FAC5),
    (0x1FAF0, 0x1FAF8),
];

/// Indic_Conjunct_Break=Consonant, for GB9c.
static INCB_CONSONANT: [(u32, u32); 26] = [
    (0x0915, 0x0939),
    (0x0958, 0x095F),
    (0x0978, 0x097F),
    (0x0995, 0x09A8),
    (0x09AA, 0x09B0),
    (0x09B2, 0x09B2),
    (0x09B6, 0x09B9),
    (0x09DC, 0x09DD),
    (0x09DF, 0x09DF),
    (0x09F0, 0x09F1),
    (0x0A95, 0x0AA8),
    (0x0AAA, 0x0AB0),
    (0x0AB2, 0x0AB3),
    (0x0AB5, 0x0AB9),
    (0x0AF9, 0x0AF9),
    (0x0B15, 0x0B28),
    (0x0B2A, 0x0B30),
    (0x0B32, 0x0B33),
    (0x0B35, 0x0B39),
    (0x0B5C, 0x0B5D),
    (0x0B5F, 0x0B5F),
    (0x0B71, 0x0B71),
    (0x0C15, 0x0C28),
    (0x0C2A, 0x0C39),
    (0x0C58, 0x0C5A),
    (0x0D15, 0x0D3A),
];

/// Indic_Conjunct_Break=Linker, for GB9c.
static INCB_LINKER: [(u32, u32); 6] = [
    (0x094D, 0x094D),
    (0x09CD, 0x09CD),
    (0x0ACD, 0x0ACD),
    (0x0B4D, 0x0B4D),
    (0x0C4D, 0x0C4D),
    (0x0D4D, 0x0D4D),
];

/// Indic_Conjunct_Break=Extend, for GB9c.
static INCB_EXTEND: [(u32, u32); 169] = [
    (0x0300, 0x034E),
    (0x0350, 0x036F),
    (0x0483, 0x0487),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C7),
    (0x0610, 0x061A),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DC),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x0711, 0x0711),
    (0x0730, 0x074A),
    (0x07EB, 0x07F3),
    (0x07FD, 0x07FD),
    (0x0816, 0x0819),
    (0x081B, 0x0823),
    (0x0825, 0x0827),
    (0x0829, 0x082D),
    (0x0859, 0x085B),
    (0x0898, 0x089F),
    (0x08CA, 0x08E1),
    (0x08E3, 0x08FF),
    (0x093C, 0x093C),
    (0x0951, 0x0954),
    (0x09BC, 0x09BC),
    (0x09FE, 0x09FE),
    (0x0A3C, 0x0A3C),
    (0x0ABC, 0x0ABC),
    (0x0B3C, 0x0B3C),
    (0x0C3C, 0x0C3C),
    (0x0C55, 0x0C56),
    (0x0CBC, 0x0CBC),
    (0x0D3B, 0x0D3C),
    (0x0E38, 0x0E3A),
    (0x0E48, 0x0E4B),
    (0x0EB8, 0x0EBA),
    (0x0EC8, 0x0ECB),
    (0x0F18, 0x0F19),
    (0x0F35, 0x0F35),
    (0x0F37, 0x0F37),
    (0x0F39, 0x0F39),
    (0x0F71, 0x0F72),
    (0x0F74, 0x0F74),
    (0x0F7A, 0x0F7D),
    (0x0F80, 0x0F80),
    (0x0F82, 0x0F84),
    (0x0F86, 0x0F87),
    (0x0FC6, 0x0FC6),
    (0x1037, 0x1037),
    (0x1039, 0x103A),
    (0x108D, 0x108D),
    (0x135D, 0x135F),
    (0x1714, 0x1714),
    (0x17D2, 0x17D2),
    (0x17DD, 0x17DD),
    (0x18A9, 0x18A9),
    (0x1939, 0x193B),
    (0x1A17, 0x1A18),
    (0x1A60, 0x1A60),
    (0x1A75, 0x1A7C),
    (0x1A7F, 0x1A7F),
    (0x1AB0, 0x1ABD),
    (0x1ABF, 0x1ACE),
    (0x1B34, 0x1B34),
    (0x1B6B, 0x1B73),
    (0x1BAB, 0x1BAB),
    (0x1BE6, 0x1BE6),
    (0x1C37, 0x1C37),
    (0x1CD0, 0x1CD2),
    (0x1CD4, 0x1CE0),
    (0x1CE2, 0x1CE8),
    (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4),
    (0x1CF8, 0x1CF9),
    (0x1DC0, 0x1DFF),
    (0x200D, 0x200D),
    (0x20D0, 0x20DC),
    (0x20E1, 0x20E1),
    (0x20E5, 0x20F0),
    (0x2CEF, 0x2CF1),
    (0x2D7F, 0x2D7F),
    (0x2DE0, 0x2DFF),
    (0x302A, 0x302F),
    (0x3099, 0x309A),
    (0xA66F, 0xA66F),
    (0xA674, 0xA67D),
    (0xA69E, 0xA69F),
    (0xA6F0, 0xA6F1),
    (0xA82C, 0xA82C),
    (0xA8E0, 0xA8F1),
    (0xA92B, 0xA92D),
    (0xA9B3, 0xA9B3),
    (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8),
    (0xAABE, 0xAABF),
    (0xAAC1, 0xAAC1),
    (0xAAF6, 0xAAF6),
    (0xABED, 0xABED),
    (0xFB1E, 0xFB1E),
    (0xFE20, 0xFE2F),
    (0x101FD, 0x101FD),
    (0x102E0, 0x102E0),
    (0x10376, 0x1037A),
    (0x10A0D, 0x10A0D),
    (0x10A0F, 0x10A0F),
    (0x10A38, 0x10A3A),
    (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6),
    (0x10D24, 0x10D27),
    (0x10EAB, 0x10EAC),
    (0x10EFD, 0x10EFF),
    (0x10F46, 0x10F50),
    (0x10F82, 0x10F85),
    (0x11070, 0x11070),
    (0x1107F, 0x1107F),
    (0x110BA, 0x110BA),
    (0x11100, 0x11102),
    (0x11133, 0x11134),
    (0x11173, 0x11173),
    (0x111CA, 0x111CA),
    (0x11236, 0x11236),
    (0x112E9, 0x112EA),
    (0x1133B, 0x1133C),
    (0x11366, 0x1136C),
    (0x11370, 0x11374),
    (0x11446, 0x11446),
    (0x1145E, 0x1145E),
    (0x114C3, 0x114C3),
    (0x115C0, 0x115C0),
    (0x116B7, 0x116B7),
    (0x1172B, 0x1172B),
    (0x1183A, 0x1183A),
    (0x1193E, 0x1193E),
    (0x11943, 0x11943),
    (0x11A34, 0x11A34),
    (0x11A47, 0x11A47),
    (0x11A99, 0x11A99),
    (0x11D42, 0x11D42),
    (0x11D44, 0x11D45),
    (0x11D97, 0x11D97),
    (0x11F42, 0x11F42),
    (0x16AF0, 0x16AF4),
    (0x16B30, 0x16B36),
    (0x1BC9E, 0x1BC9E),
    (0x1D165, 0x1D165),
    (0x1D167, 0x1D169),
    (0x1D16E, 0x1D172),
    (0x1D17B, 0x1D182),
    (0x1D185, 0x1D18B),
    (0x1D1AA, 0x1D1AD),
    (0x1D242, 0x1D244),
    (0x1E000, 0x1E006),
    (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021),
    (0x1E023, 0x1E024),
    (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F),
    (0x1E130, 0x1E136),
    (0x1E2AE, 0x1E2AE),
    (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF),
    (0x1E8D0, 0x1E8D6),
    (0x1E944, 0x1E94A),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_tables_are_sorted_and_non_overlapping() {
        for (name, table) in [
            ("WIDE", &WIDE[..]),
            ("ZERO", &ZERO[..]),
            ("GB_EXTEND", &GB_EXTEND[..]),
            ("GB_SPACINGMARK", &GB_SPACINGMARK[..]),
            ("GB_PREPEND", &GB_PREPEND[..]),
            ("GB_CONTROL", &GB_CONTROL[..]),
            ("GB_EXTENDED_PICTOGRAPHIC", &GB_EXTENDED_PICTOGRAPHIC[..]),
            ("EMOJI_MODIFIER_BASE", &EMOJI_MODIFIER_BASE[..]),
            ("INCB_CONSONANT", &INCB_CONSONANT[..]),
            ("INCB_LINKER", &INCB_LINKER[..]),
            ("INCB_EXTEND", &INCB_EXTEND[..]),
        ] {
            assert!(!table.is_empty(), "{name} is empty");
            for (i, &(first, last)) in table.iter().enumerate() {
                assert!(first <= last, "{name}[{i}] inverted");
                assert!(last <= 0x10_FFFF, "{name}[{i}] out of range");
                if i > 0 {
                    assert!(
                        table[i - 1].1 + 1 < first,
                        "{name}[{i}] touches or overlaps predecessor"
                    );
                }
            }
        }
    }

    #[test]
    fn ascii_and_control_widths() {
        assert_eq!(display_width(""), 0);
        assert_eq!(display_width("hello"), 5);
        assert_eq!(display_width(" !~"), 3);
        assert_eq!(display_width("\x00\x1b\r\n\t\x7f"), 0);
        assert_eq!(display_width("a\nb\r\nc"), 3);
        assert_eq!(display_width("é"), 1);
        assert_eq!(display_width("─│┌┐"), 4);
        assert_eq!(display_width("⌘→…"), 3);
    }

    #[test]
    fn cjk_fullwidth_and_hangul_widths() {
        assert_eq!(display_width("漢"), 2);
        assert_eq!(display_width("日本語"), 6);
        assert_eq!(display_width("ＡＢ"), 4); // Fullwidth Latin
        assert_eq!(display_width("あいう"), 6); // Hiragana
        assert_eq!(display_width("カタカナ"), 8); // Katakana
        assert_eq!(display_width("한글"), 4); // Hangul syllables
                                              // Decomposed Hangul jamo L+V+T collapses into one 2-column cluster.
        assert_eq!(display_width("\u{1100}\u{1161}\u{11A8}"), 2);
        assert_eq!(grapheme_clusters("\u{1100}\u{1161}\u{11A8}").count(), 1);
    }

    #[test]
    fn emoji_zwj_skin_tone_vs16_vs15_flags_and_keycaps() {
        // Single emoji presentation codepoints.
        assert_eq!(display_width("🔥"), 2);
        assert_eq!(display_width("😀"), 2);
        assert_eq!(display_width("🔥🔥"), 4);

        // ZWJ family & profession sequences collapse to 2 columns (1 cluster).
        let family3 = "👨‍👩‍👧"; // 5 scalars
        assert_eq!(family3.chars().count(), 5);
        assert_eq!(display_width(family3), 2);
        assert_eq!(grapheme_clusters(family3).count(), 1);

        let family4 = "👨‍👩‍👧‍👦"; // 7 scalars
        assert_eq!(family4.chars().count(), 7);
        assert_eq!(display_width(family4), 2);
        assert_eq!(grapheme_clusters(family4).count(), 1);

        // Complex ZWJ sequences: skin tone + ZWJ, VS16 + ZWJ, text-presentation ZWJ.
        assert_eq!(display_width("👩🏽‍💻"), 2);
        assert_eq!(grapheme_clusters("👩🏽‍💻").count(), 1);
        assert_eq!(display_width("🏴‍☠️"), 2);
        assert_eq!(grapheme_clusters("🏴‍☠️").count(), 1);
        assert_eq!(display_width("🏳️‍🌈"), 2);
        assert_eq!(grapheme_clusters("🏳️‍🌈").count(), 1);
        assert_eq!(display_width("❤️‍🔥"), 2);
        assert_eq!(grapheme_clusters("❤️‍🔥").count(), 1);
        assert_eq!(display_width("👁‍🗨"), 2);
        assert_eq!(grapheme_clusters("👁‍🗨").count(), 1);

        // Skin-tone modifiers attach with 0 extra cols; lone modifier stands as 2 cols.
        assert_eq!(display_width("👍🏽"), 2);
        assert_eq!(grapheme_clusters("👍🏽").count(), 1);
        assert_eq!(display_width("☝🏽"), 2); // U+261D (text base) + skin tone -> 2
        assert_eq!(grapheme_clusters("☝🏽").count(), 1);
        assert_eq!(display_width("a🏽"), 3); // non-base + lone skin tone -> 1 + 2
        assert_eq!(grapheme_clusters("a🏽").count(), 2);

        // VS16 widens emoji base to 2; VS15 forces 1; bare text-presentation stays 1.
        assert_eq!(display_width("❤"), 1);
        assert_eq!(display_width("❤️"), 2);
        assert_eq!(display_width("❤︎"), 1);
        assert_eq!(display_width("☀️"), 2);
        assert_eq!(display_width("☀︎"), 1);
        assert_eq!(display_width("©️"), 2);
        assert_eq!(display_width("®️"), 2);
        assert_eq!(display_width("⌚"), 2);
        assert_eq!(display_width("⌚︎"), 1);
        // Non-emoji bases ignore VS16/VS15 width changes.
        assert_eq!(display_width("a\u{FE0F}"), 1);
        assert_eq!(display_width("漢\u{FE0E}"), 2);

        // Regional indicator flag pairs.
        assert_eq!(display_width("🇺🇸"), 2);
        assert_eq!(grapheme_clusters("🇺🇸").count(), 1);
        assert_eq!(display_width("🇺🇸🇯🇵"), 4);
        assert_eq!(grapheme_clusters("🇺🇸🇯🇵").count(), 2);
        assert_eq!(display_width("🇺🇸🇺"), 4);
        assert_eq!(grapheme_clusters("🇺🇸🇺").count(), 2);

        // Tag-sequence subdivision flag (England).
        let england = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
        assert_eq!(display_width(england), 2);
        assert_eq!(grapheme_clusters(england).count(), 1);

        // Keycap sequences.
        assert_eq!(display_width("1️⃣"), 2);
        assert_eq!(display_width("#️⃣"), 2);
        assert_eq!(display_width("*️⃣"), 2);
        assert_eq!(grapheme_clusters("1️⃣").count(), 1);
    }

    #[test]
    fn combining_marks_zero_width_and_indic_conjuncts() {
        assert_eq!(display_width("e\u{0301}"), 1);
        assert_eq!(grapheme_clusters("e\u{0301}").count(), 1);
        assert_eq!(display_width("e\u{0301}\u{0308}"), 1);
        assert_eq!(display_width("caf\u{0065}\u{0301}"), 4);
        assert_eq!(display_width("漢\u{0301}"), 2);
        assert_eq!(display_width("\u{0301}"), 0);
        assert_eq!(display_width("a\u{200B}b"), 2);
        assert_eq!(display_width("\u{FEFF}hi"), 2);

        // GB9c Devanagari conjunct stays one cluster.
        let conjunct = "\u{0915}\u{094D}\u{0924}";
        assert_eq!(grapheme_clusters(conjunct).count(), 1);
        assert_eq!(display_width(conjunct), 1);
    }

    #[test]
    fn truncate_to_cols_respects_odd_even_boundaries_and_clusters() {
        // ASCII
        assert_eq!(truncate_to_cols("abcdef", 0), "");
        assert_eq!(truncate_to_cols("abcdef", 3), "abc");
        assert_eq!(truncate_to_cols("abcdef", 10), "abcdef");

        // CJK wide boundaries
        assert_eq!(truncate_to_cols("漢a", 0), "");
        assert_eq!(truncate_to_cols("漢a", 1), "");
        assert_eq!(truncate_to_cols("漢a", 2), "漢");
        assert_eq!(truncate_to_cols("漢a", 3), "漢a");
        assert_eq!(truncate_to_cols("a漢b", 1), "a");
        assert_eq!(truncate_to_cols("a漢b", 2), "a");
        assert_eq!(truncate_to_cols("a漢b", 3), "a漢");
        assert_eq!(truncate_to_cols("a漢b", 4), "a漢b");

        // ZWJ family never split mid-sequence
        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 0), "");
        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 1), "");
        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 2), "👨‍👩‍👧");
        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 3), "👨‍👩‍👧x");
        assert_eq!(truncate_to_cols("a👨‍👩‍👧‍👦b", 2), "a");
        assert_eq!(truncate_to_cols("a👨‍👩‍👧‍👦b", 3), "a👨‍👩‍👧‍👦");

        // Skin tone modifier never orphaned
        assert_eq!(truncate_to_cols("a👍🏽b", 1), "a");
        assert_eq!(truncate_to_cols("a👍🏽b", 2), "a");
        assert_eq!(truncate_to_cols("a👍🏽b", 3), "a👍🏽");

        // VS16 / VS15 never detached from base
        assert_eq!(truncate_to_cols("❤️x", 1), "");
        assert_eq!(truncate_to_cols("❤️x", 2), "❤️");
        assert_eq!(truncate_to_cols("❤︎x", 1), "❤︎");
        assert_eq!(truncate_to_cols("❤︎x", 2), "❤︎x");

        // Regional indicator flags never split into lone indicator
        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 1), "");
        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 2), "🇺🇸");
        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 3), "🇺🇸");
        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 4), "🇺🇸🇯🇵");

        // Combining marks stay attached to their base
        assert_eq!(truncate_to_cols("e\u{0301}x", 1), "e\u{0301}");
        assert_eq!(truncate_to_cols("e\u{0301}x", 2), "e\u{0301}x");
    }

    #[test]
    fn truncate_with_ellipsis_invariant_holds_for_mixed_unicode() {
        let samples = [
            "",
            "hello",
            "漢語日本語",
            "🔥👨‍👩‍👧👍🏽❤️❤︎🇺🇸e\u{0301}x",
            "a漢b👨‍👩‍👧‍👦c🇺🇸🇯🇵d",
        ];
        for s in samples {
            let full = display_width(s);
            for max_cols in 0..=(full + 2) {
                let t = truncate_to_cols(s, max_cols);
                assert!(
                    display_width(t) <= max_cols,
                    "truncate_to_cols({s:?}, {max_cols}) = {t:?} exceeded budget"
                );
                if full <= max_cols && max_cols > 0 {
                    assert_eq!(t, s);
                }

                let e = truncate_with_ellipsis(s, max_cols);
                assert!(
                    display_width(&e) <= max_cols,
                    "truncate_with_ellipsis({s:?}, {max_cols}) = {e:?} exceeded budget"
                );
                if full <= max_cols {
                    assert!(matches!(e, Cow::Borrowed(_)));
                    assert_eq!(e.as_ref(), s);
                } else if max_cols > 0 {
                    assert!(e.ends_with('…'));
                } else {
                    assert_eq!(e.as_ref(), "");
                }
            }
        }
        assert_eq!(truncate_with_ellipsis("漢ab", 3), "漢…");
        assert_eq!(truncate_with_ellipsis("漢ab", 2), "…");
        assert_eq!(truncate_with_ellipsis("👨‍👩‍👧ab", 3), "👨‍👩‍👧…");
    }

    #[test]
    fn fast_narrow_ui_glyphs_preserve_uax29_combining_and_vs16_rules() {
        for glyph in ["×", "·", "…", "—", "–", "▸", "▾", "●", "↑", "↓", "↵"] {
            assert_eq!(display_width(glyph), 1, "standalone {glyph:?}");
            let with_ascii = format!("{glyph} abc");
            assert_eq!(display_width(&with_ascii), 5, "ascii tail {with_ascii:?}");
            // Combining acute accent must still join its base glyph (total width stays 1).
            let with_comb = format!("{glyph}\u{0301}");
            assert_eq!(display_width(&with_comb), 1, "combining {with_comb:?}");
        }
        // Non-pictographic arrows stay width 1 even with VS16; pictographic bases widen to 2.
        assert_eq!(display_width("↑\u{FE0F}"), 1);
        assert_eq!(display_width("↔\u{FE0F}"), 2);
    }
}
