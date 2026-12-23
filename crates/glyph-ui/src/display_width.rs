//! Zero-dependency Unicode display-column width, extended grapheme clustering, and
//! cluster-safe truncation for `glyph-ui`.
//!
//! Re-exports the canonical UCD 15.1.0 implementation from `glyph-unicode`.

pub use glyph_unicode::{
    display_width, grapheme_clusters, truncate_to_cols, truncate_with_ellipsis, GraphemeClusters,
};

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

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
        assert_eq!(display_width("ＡＢ"), 4);
        assert_eq!(display_width("あいう"), 6);
        assert_eq!(display_width("カタカナ"), 8);
        assert_eq!(display_width("한글"), 4);
        assert_eq!(display_width("\u{1100}\u{1161}\u{11A8}"), 2);
        assert_eq!(grapheme_clusters("\u{1100}\u{1161}\u{11A8}").count(), 1);
    }

    #[test]
    fn emoji_zwj_skin_tone_vs16_vs15_flags_and_keycaps() {
        assert_eq!(display_width("🔥"), 2);
        assert_eq!(display_width("😀"), 2);
        assert_eq!(display_width("🔥🔥"), 4);

        let family3 = "👨‍👩‍👧";
        assert_eq!(family3.chars().count(), 5);
        assert_eq!(display_width(family3), 2);
        assert_eq!(grapheme_clusters(family3).count(), 1);

        let family4 = "👨‍👩‍👧‍👦";
        assert_eq!(family4.chars().count(), 7);
        assert_eq!(display_width(family4), 2);
        assert_eq!(grapheme_clusters(family4).count(), 1);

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

        assert_eq!(display_width("👍🏽"), 2);
        assert_eq!(grapheme_clusters("👍🏽").count(), 1);
        assert_eq!(display_width("☝🏽"), 2);
        assert_eq!(grapheme_clusters("☝🏽").count(), 1);
        assert_eq!(display_width("a🏽"), 3);
        assert_eq!(grapheme_clusters("a🏽").count(), 2);

        assert_eq!(display_width("❤"), 1);
        assert_eq!(display_width("❤️"), 2);
        assert_eq!(display_width("❤︎"), 1);
        assert_eq!(display_width("☀️"), 2);
        assert_eq!(display_width("☀︎"), 1);
        assert_eq!(display_width("©️"), 2);
        assert_eq!(display_width("®️"), 2);
        assert_eq!(display_width("⌚"), 2);
        assert_eq!(display_width("⌚︎"), 1);
        assert_eq!(display_width("a\u{FE0F}"), 1);
        assert_eq!(display_width("漢\u{FE0E}"), 2);

        assert_eq!(display_width("🇺🇸"), 2);
        assert_eq!(grapheme_clusters("🇺🇸").count(), 1);
        assert_eq!(display_width("🇺🇸🇯🇵"), 4);
        assert_eq!(grapheme_clusters("🇺🇸🇯🇵").count(), 2);
        assert_eq!(display_width("🇺🇸🇺"), 4);
        assert_eq!(grapheme_clusters("🇺🇸🇺").count(), 2);

        let england = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
        assert_eq!(display_width(england), 2);
        assert_eq!(grapheme_clusters(england).count(), 1);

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

        let conjunct = "\u{0915}\u{094D}\u{0924}";
        assert_eq!(grapheme_clusters(conjunct).count(), 1);
        assert_eq!(display_width(conjunct), 1);
    }

    #[test]
    fn truncate_to_cols_respects_odd_even_boundaries_and_clusters() {
        assert_eq!(truncate_to_cols("abcdef", 0), "");
        assert_eq!(truncate_to_cols("abcdef", 3), "abc");
        assert_eq!(truncate_to_cols("abcdef", 10), "abcdef");

        assert_eq!(truncate_to_cols("漢a", 0), "");
        assert_eq!(truncate_to_cols("漢a", 1), "");
        assert_eq!(truncate_to_cols("漢a", 2), "漢");
        assert_eq!(truncate_to_cols("漢a", 3), "漢a");
        assert_eq!(truncate_to_cols("a漢b", 1), "a");
        assert_eq!(truncate_to_cols("a漢b", 2), "a");
        assert_eq!(truncate_to_cols("a漢b", 3), "a漢");
        assert_eq!(truncate_to_cols("a漢b", 4), "a漢b");

        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 0), "");
        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 1), "");
        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 2), "👨‍👩‍👧");
        assert_eq!(truncate_to_cols("👨‍👩‍👧x", 3), "👨‍👩‍👧x");
        assert_eq!(truncate_to_cols("a👨‍👩‍👧‍👦b", 2), "a");
        assert_eq!(truncate_to_cols("a👨‍👩‍👧‍👦b", 3), "a👨‍👩‍👧‍👦");

        assert_eq!(truncate_to_cols("a👍🏽b", 1), "a");
        assert_eq!(truncate_to_cols("a👍🏽b", 2), "a");
        assert_eq!(truncate_to_cols("a👍🏽b", 3), "a👍🏽");

        assert_eq!(truncate_to_cols("❤️x", 1), "");
        assert_eq!(truncate_to_cols("❤️x", 2), "❤️");
        assert_eq!(truncate_to_cols("❤︎x", 1), "❤︎");
        assert_eq!(truncate_to_cols("❤︎x", 2), "❤︎x");

        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 1), "");
        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 2), "🇺🇸");
        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 3), "🇺🇸");
        assert_eq!(truncate_to_cols("🇺🇸🇯🇵", 4), "🇺🇸🇯🇵");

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
            let with_comb = format!("{glyph}\u{0301}");
            assert_eq!(display_width(&with_comb), 1, "combining {with_comb:?}");
        }
        assert_eq!(display_width("↑\u{FE0F}"), 1);
        assert_eq!(display_width("↔\u{FE0F}"), 2);
    }
}
