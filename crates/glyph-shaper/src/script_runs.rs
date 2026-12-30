//! UAX #29 emoji cluster splitting and UAX #24 Unicode script itemization within a visual BiDi run.

use std::ops::Range;

use glyph_unicode::{is_bmp_emoji_presentation, is_extended_pictographic, text_grapheme_clusters};
use icu_properties::props::Script as IcuScript;
use icu_properties::{CodePointMapData, PropertyNamesShort};

use crate::font_source::ShaperFontSource;

/// One item produced by splitting a directional BiDi run into emoji clusters and script-uniform
/// text segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RunItem {
    /// Text slice with a single resolved HarfBuzz script, ready for OpenType shaping.
    Text {
        byte_range: Range<usize>,
        script: harfrust::Script,
    },
    /// Color-emoji grapheme cluster routed directly to the host emoji source.
    Emoji { byte_range: Range<usize> },
}

/// Returns `true` when a grapheme cluster requests color-emoji presentation ahead of outline fonts
/// (matching `glyph-font`'s exact VS15/VS16/ZWJ/flag/keycap/skin-tone/astral precedence).
pub(crate) fn prefers_color_emoji_presentation(cluster_text: &str) -> bool {
    if cluster_text.is_empty() || cluster_text.contains('\u{FE0E}') {
        return false;
    }

    let mut has_variation_selector_16 = false;
    let mut has_zero_width_joiner = false;
    let mut has_keycap_enclosing = false;
    let mut has_skin_tone_modifier = false;
    let mut has_tag_character = false;
    let mut regional_indicator_count = 0usize;
    let mut has_pictographic_or_emoji_base = false;
    let mut first_codepoint = 0u32;

    for (scalar_index, scalar) in cluster_text.chars().enumerate() {
        let codepoint = scalar as u32;
        if scalar_index == 0 {
            first_codepoint = codepoint;
        }
        if codepoint == 0xFE0F {
            has_variation_selector_16 = true;
        } else if codepoint == 0x200D {
            has_zero_width_joiner = true;
        } else if codepoint == 0x20E3 {
            has_keycap_enclosing = true;
        } else if (0x1F3FB..=0x1F3FF).contains(&codepoint) {
            has_skin_tone_modifier = true;
        } else if (0xE0020..=0xE007F).contains(&codepoint) {
            has_tag_character = true;
        } else if (0x1F1E6..=0x1F1FF).contains(&codepoint) {
            regional_indicator_count += 1;
        }

        if codepoint >= 0x1F000
            || is_bmp_emoji_presentation(codepoint)
            || is_extended_pictographic(codepoint)
        {
            has_pictographic_or_emoji_base = true;
        }
    }

    if has_keycap_enclosing || regional_indicator_count >= 2 || has_tag_character {
        return true;
    }
    if has_skin_tone_modifier && has_pictographic_or_emoji_base {
        return true;
    }
    if has_zero_width_joiner && has_pictographic_or_emoji_base {
        return true;
    }
    if has_variation_selector_16 && has_pictographic_or_emoji_base {
        return true;
    }
    // Single-scalar or base astral emoji (`>= 0x1F000`) or BMP default-emoji presentation.
    first_codepoint >= 0x1F000 || is_bmp_emoji_presentation(first_codepoint)
}

/// Split a visual BiDi run (`byte_range` inside `full_line`) into color-emoji clusters and
/// UAX #24 script-uniform text segments, ordered in **visual left-to-right** order.
///
/// For RTL runs (`is_rtl == true`), logical sub-items are reversed so the caller advances
/// visual `pen_x` left-to-right seamlessly across mixed Arabic/Hebrew + emoji + multi-script runs.
pub(crate) fn itemize_visual_run(
    full_line: &str,
    byte_range: Range<usize>,
    is_rtl: bool,
    font_source: &impl ShaperFontSource,
) -> Vec<RunItem> {
    let slice = &full_line[byte_range.clone()];
    if slice.is_empty() {
        return Vec::new();
    }

    // Fast path for pure ASCII: zero emoji, zero multi-script splitting.
    if slice.is_ascii() {
        let script = if slice.bytes().any(|byte| byte.is_ascii_alphabetic()) {
            harfrust::script::LATIN
        } else {
            harfrust::script::COMMON
        };
        return vec![RunItem::Text { byte_range, script }];
    }

    // Step 1: Partition into non-emoji text spans and color-emoji clusters in logical order.
    let mut items = Vec::new();
    let mut pending_text_start: Option<usize> = None;
    let base_ptr = full_line.as_ptr() as usize;

    for cluster in text_grapheme_clusters(slice) {
        let cluster_start = (cluster.as_ptr() as usize) - base_ptr;
        let cluster_end = cluster_start + cluster.len();
        let is_color_emoji =
            prefers_color_emoji_presentation(cluster) && font_source.has_emoji_cluster(cluster);

        if is_color_emoji {
            if let Some(text_start) = pending_text_start.take() {
                push_script_runs(full_line, text_start..cluster_start, &mut items);
            }
            items.push(RunItem::Emoji {
                byte_range: cluster_start..cluster_end,
            });
        } else if pending_text_start.is_none() {
            pending_text_start = Some(cluster_start);
        }
    }

    if let Some(text_start) = pending_text_start {
        push_script_runs(full_line, text_start..byte_range.end, &mut items);
    }

    // Step 2: Within an RTL directional run, visual left-to-right order reverses logical sub-items.
    if is_rtl && items.len() > 1 {
        items.reverse();
    }

    items
}

/// Partition `byte_range` into maximal contiguous UAX #24 script runs (`Common` and `Inherited`
/// characters attach to their surrounding strong script so combining marks never detach from bases).
fn push_script_runs(full_line: &str, byte_range: Range<usize>, out_items: &mut Vec<RunItem>) {
    let slice = &full_line[byte_range.clone()];
    if slice.is_empty() {
        return;
    }

    let script_map = CodePointMapData::<IcuScript>::new();
    let mut current_start = byte_range.start;
    let mut current_script: Option<IcuScript> = None;

    for (relative_offset, scalar) in slice.char_indices() {
        let absolute_offset = byte_range.start + relative_offset;
        let scalar_script = script_map.get(scalar);
        if is_transparent_script(scalar_script) {
            continue;
        }
        match current_script {
            None => {
                // Leading Common/Inherited characters adopt the first strong script.
                current_script = Some(scalar_script);
            }
            Some(active_script) if active_script == scalar_script => {}
            Some(active_script) => {
                out_items.push(RunItem::Text {
                    byte_range: current_start..absolute_offset,
                    script: icu_script_to_harfrust(active_script),
                });
                current_start = absolute_offset;
                current_script = Some(scalar_script);
            }
        }
    }

    let final_script = current_script
        .map(icu_script_to_harfrust)
        .unwrap_or(harfrust::script::COMMON);
    out_items.push(RunItem::Text {
        byte_range: current_start..byte_range.end,
        script: final_script,
    });
}

#[inline]
fn is_transparent_script(script: IcuScript) -> bool {
    matches!(
        script,
        IcuScript::Common | IcuScript::Inherited | IcuScript::Unknown
    )
}

/// Convert an `icu_properties::props::Script` to a `harfrust::Script` via its ISO 15924 4-byte tag.
pub(crate) fn icu_script_to_harfrust(icu_script: IcuScript) -> harfrust::Script {
    let short_names = PropertyNamesShort::<IcuScript>::new();
    if let Some(short_name) = short_names.get(icu_script) {
        let tag_bytes = short_name.as_bytes();
        if tag_bytes.len() == 4 {
            let tag = harfrust::Tag::new(&[tag_bytes[0], tag_bytes[1], tag_bytes[2], tag_bytes[3]]);
            if let Some(script) = harfrust::Script::from_iso15924_tag(tag) {
                return script;
            }
        }
    }
    harfrust::script::COMMON
}
