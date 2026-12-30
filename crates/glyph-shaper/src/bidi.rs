//! Unicode Bidirectional Algorithm (UAX #9) line analysis with a zero-allocation ASCII fast path.

use std::ops::Range;

use unicode_bidi::{ParagraphBidiInfo, LTR_LEVEL, RTL_LEVEL};

use crate::BaseDirection;

/// One visual-order directional run produced by UAX #9 line reordering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisualBidiRun {
    /// Logical byte range within the analyzed line `&str`.
    pub byte_range: Range<usize>,
    /// Resolved UAX #9 embedding level (even = LTR, odd = RTL).
    pub embedding_level: u8,
    /// True when `embedding_level` is odd (right-to-left).
    pub is_rtl: bool,
}

/// Result of UAX #9 directional analysis for a single line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BidiLineAnalysis {
    /// Directional runs ordered visually from left to right.
    pub visual_runs: Vec<VisualBidiRun>,
    /// True when the paragraph's base embedding level is odd (RTL).
    pub paragraph_is_rtl: bool,
    /// True when the paragraph or any visual run is right-to-left.
    pub has_rtl: bool,
}

/// Analyze a single line under UAX #9 and return its visual-order directional runs.
///
/// Pure ASCII lines with `BaseDirection::Auto` or `BaseDirection::LeftToRight` take a fast
/// single-run path with zero Unicode Bidi table lookups.
pub fn compute_visual_runs(text: &str, base_direction: BaseDirection) -> BidiLineAnalysis {
    if text.is_empty() {
        return BidiLineAnalysis {
            visual_runs: Vec::new(),
            paragraph_is_rtl: matches!(base_direction, BaseDirection::RightToLeft),
            has_rtl: matches!(base_direction, BaseDirection::RightToLeft),
        };
    }

    if text.is_ascii() && base_direction != BaseDirection::RightToLeft {
        return BidiLineAnalysis {
            visual_runs: vec![VisualBidiRun {
                byte_range: 0..text.len(),
                embedding_level: 0,
                is_rtl: false,
            }],
            paragraph_is_rtl: false,
            has_rtl: false,
        };
    }

    let default_level = match base_direction {
        BaseDirection::Auto => None,
        BaseDirection::LeftToRight => Some(LTR_LEVEL),
        BaseDirection::RightToLeft => Some(RTL_LEVEL),
    };

    let bidi_info = ParagraphBidiInfo::new(text, default_level);
    let paragraph_is_rtl = bidi_info.paragraph_level.is_rtl();

    if bidi_info.is_pure_ltr && !paragraph_is_rtl {
        return BidiLineAnalysis {
            visual_runs: vec![VisualBidiRun {
                byte_range: 0..text.len(),
                embedding_level: 0,
                is_rtl: false,
            }],
            paragraph_is_rtl: false,
            has_rtl: false,
        };
    }

    let (reordered_levels, level_runs) = bidi_info.visual_runs(0..text.len());
    let mut visual_runs = Vec::with_capacity(level_runs.len());
    let mut has_rtl = paragraph_is_rtl;
    for byte_range in level_runs {
        if byte_range.is_empty() {
            continue;
        }
        let level = reordered_levels[byte_range.start];
        let is_rtl = level.is_rtl();
        if is_rtl {
            has_rtl = true;
        }
        visual_runs.push(VisualBidiRun {
            byte_range,
            embedding_level: level.number(),
            is_rtl,
        });
    }

    BidiLineAnalysis {
        visual_runs,
        paragraph_is_rtl,
        has_rtl,
    }
}
