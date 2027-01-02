//! Native `glyph-ui` disconnected-stream card rendered in-place inside a `RemoteMediaProvider`
//! pane when a remote desktop or media stream ends unexpectedly (instead of silently closing the
//! pane and losing the user's grid slot and failure reason).

use glyph_ui::{
    safe_border, safe_radius, text_y_centered, truncate_with_ellipsis, ThemeTokens, UiDrawList,
    UiHitBox, UiRect, UiText,
};

/// Hit-box ID for the clickable `Reconnect` pill on a disconnected remote media pane.
pub const MEDIA_RECONNECT_HIT_ID: &str = "media:reconnect";

/// Hit-box ID for the clickable `Close` pill on a disconnected remote media pane.
pub const MEDIA_CLOSE_HIT_ID: &str = "media:close";

const BADGE_ERROR_TEXT: [f32; 4] = [0.98, 0.44, 0.40, 1.0];
const BADGE_ERROR_BG: [f32; 4] = [0.96, 0.34, 0.28, 0.16];
const BADGE_ERROR_BORDER: [f32; 4] = [0.96, 0.34, 0.28, 0.45];

/// Inputs for building a disconnected remote media pane card.
pub struct DisconnectedMediaModel<'a> {
    pub title: &'a str,
    pub label: &'a str,
    pub reason: &'a str,
    pub can_reconnect: bool,
    pub hovered_hit: Option<&'a str>,
}

/// Word-wrap `text` into at most `max_lines` lines of `max_cols` characters (truncating the final
/// line with an ellipsis when needed).
fn wrap_reason_lines(text: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    if max_cols == 0 || max_lines == 0 {
        return Vec::new();
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return vec!["Stream disconnected".to_owned()];
    }

    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_cols = 0usize;
    let mut overflowed = false;

    for word in trimmed.split_whitespace() {
        let word_cols = word.chars().count();
        if current.is_empty() {
            if word_cols <= max_cols {
                current.push_str(word);
                current_cols = word_cols;
            } else {
                let mut rest = word;
                while !rest.is_empty() {
                    if lines.len() + 1 >= max_lines {
                        current = truncate_with_ellipsis(rest, max_cols).into_owned();
                        overflowed = rest.chars().count() > max_cols;
                        break;
                    }
                    let split_byte = rest
                        .char_indices()
                        .nth(max_cols)
                        .map_or(rest.len(), |(idx, _)| idx);
                    let chunk = &rest[..split_byte];
                    rest = &rest[split_byte..];
                    if rest.is_empty() {
                        current.push_str(chunk);
                        current_cols = chunk.chars().count();
                    } else {
                        lines.push(chunk.to_owned());
                    }
                }
                if overflowed {
                    break;
                }
            }
        } else if current_cols + 1 + word_cols <= max_cols {
            current.push(' ');
            current.push_str(word);
            current_cols += 1 + word_cols;
        } else if lines.len() + 1 < max_lines {
            lines.push(std::mem::take(&mut current));
            if word_cols <= max_cols {
                current.push_str(word);
                current_cols = word_cols;
            } else {
                let mut rest = word;
                while !rest.is_empty() {
                    if lines.len() + 1 >= max_lines {
                        current = truncate_with_ellipsis(rest, max_cols).into_owned();
                        overflowed = rest.chars().count() > max_cols;
                        break;
                    }
                    let split_byte = rest
                        .char_indices()
                        .nth(max_cols)
                        .map_or(rest.len(), |(idx, _)| idx);
                    let chunk = &rest[..split_byte];
                    rest = &rest[split_byte..];
                    if rest.is_empty() {
                        current.push_str(chunk);
                        current_cols = chunk.chars().count();
                    } else {
                        lines.push(chunk.to_owned());
                    }
                }
                if overflowed {
                    break;
                }
            }
        } else {
            let combined = format!("{current} {word}");
            current = truncate_with_ellipsis(&combined, max_cols).into_owned();
            overflowed = true;
            break;
        }
    }

    if !current.is_empty() && lines.len() < max_lines {
        if overflowed && !current.ends_with('…') {
            current = truncate_with_ellipsis(&format!("{current}…"), max_cols).into_owned();
        }
        lines.push(current);
    }
    lines
}

/// Build a centered, themed disconnected-stream card inside a pane of logical `size`.
#[must_use]
pub fn build_disconnected_media_card(
    model: &DisconnectedMediaModel<'_>,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = if size.0.is_finite() {
        size.0.max(0.0)
    } else {
        0.0
    };
    let h = if size.1.is_finite() {
        size.1.max(0.0)
    } else {
        0.0
    };
    let mut dl = UiDrawList::new(w, h);
    if w < 4.0 || h < 4.0 {
        return dl;
    }

    let char_aspect = theme.effective_char_aspect();

    // Pane canvas fill.
    dl.rects.push(UiRect {
        rect: [0.0, 0.0, w, h],
        fill: theme.bg_panel.0,
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });

    if w < 96.0 || h < 64.0 {
        let font = 11.0_f32;
        let max_cols = ((w - 16.0) / (font * char_aspect).max(1.0))
            .floor()
            .max(1.0) as usize;
        let msg = truncate_with_ellipsis("Disconnected", max_cols).into_owned();
        dl.texts.push(UiText::plain(
            [8.0, text_y_centered([0.0, 0.0, w, h], font)],
            msg,
            BADGE_ERROR_TEXT,
            font,
            Some((w - 16.0).max(0.0)),
            1.0,
        ));
        return dl;
    }

    let outer_margin = 20.0_f32.min(w * 0.08).min(h * 0.08);
    let card_w = (w - 2.0 * outer_margin).clamp(96.0, 560.0).min(w - 8.0);
    let pad_x = 20.0_f32.min(card_w * 0.08);
    let pad_y = 18.0_f32.min(h * 0.08);
    let inner_w = (card_w - 2.0 * pad_x).max(40.0);

    let badge_font = 11.0_f32;
    let badge_h = 22.0_f32;
    let title_font = 16.0_f32;
    let body_font = 13.0_f32;
    let body_line_h = 19.0_f32;
    let meta_font = 11.5_f32;
    let btn_font = 12.5_f32;
    let btn_h = 30.0_f32;

    let body_adv = (body_font * char_aspect).max(1.0);
    let body_cols = (inner_w / body_adv).floor().max(12.0) as usize;
    let reason_lines = wrap_reason_lines(model.reason, body_cols, 4);

    let show_meta = !model.label.trim().is_empty() && h >= 200.0;
    let show_title = !model.title.trim().is_empty() && h >= 140.0;

    let mut content_h = badge_h;
    if show_title {
        content_h += 10.0 + title_font + 4.0;
    }
    if !reason_lines.is_empty() {
        content_h += 10.0 + (reason_lines.len() as f32) * body_line_h;
    }
    if show_meta {
        content_h += 8.0 + meta_font + 4.0;
    }
    content_h += 16.0 + btn_h;

    let card_h = (content_h + 2.0 * pad_y).min((h - 2.0 * outer_margin).max(btn_h + 24.0));
    let card_x = ((w - card_w) * 0.5).round();
    let card_y = ((h - card_h) * 0.5).round();
    let card_rect = [card_x, card_y, card_w, card_h];
    let card_radius = safe_radius(theme.radius_md.max(8.0), card_rect);

    dl.push_shadow(
        [card_x, card_y + 4.0, card_w, card_h],
        [0.0, 0.0, 0.0, 0.28],
        card_radius,
        16.0,
        0.5,
    );
    dl.rects.push(UiRect {
        rect: card_rect,
        fill: theme.bg_raised.0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, card_rect),
        radius: card_radius,
        corners: 0,
        z: 1.0,
    });

    let left_x = card_x + pad_x;
    let mut cursor_y = card_y + pad_y;
    let buttons_y = (card_y + card_h - pad_y - btn_h).max(cursor_y);

    // 1. Status pill: DISCONNECTED
    let badge_label = "DISCONNECTED";
    let badge_adv = (badge_font * char_aspect).max(1.0);
    let badge_w = ((badge_label.len() as f32) * badge_adv + 18.0).min(inner_w);
    if cursor_y + badge_h <= buttons_y - 6.0 {
        let badge_rect = [left_x, cursor_y, badge_w, badge_h];
        dl.rects.push(UiRect {
            rect: badge_rect,
            fill: BADGE_ERROR_BG,
            border: BADGE_ERROR_BORDER,
            border_width: safe_border(1.0, badge_rect),
            radius: safe_radius(6.0, badge_rect),
            corners: 0,
            z: 2.0,
        });
        dl.texts.push(UiText::plain(
            [left_x + 9.0, text_y_centered(badge_rect, badge_font)],
            badge_label,
            BADGE_ERROR_TEXT,
            badge_font,
            Some((badge_w - 12.0).max(0.0)),
            3.0,
        ));
        cursor_y += badge_h + 10.0;
    }

    // 2. Title
    if show_title && cursor_y + title_font + 4.0 <= buttons_y - 6.0 {
        let title_adv = (title_font * char_aspect).max(1.0);
        let title_cols = (inner_w / title_adv).floor().max(6.0) as usize;
        let title_text = truncate_with_ellipsis(model.title.trim(), title_cols).into_owned();
        dl.texts.push(UiText::plain(
            [left_x, cursor_y],
            title_text,
            theme.text_primary.0,
            title_font,
            Some(inner_w),
            3.0,
        ));
        cursor_y += title_font + 14.0;
    }

    // 3. Wrapped disconnect reason
    for line in reason_lines {
        if cursor_y + body_line_h > buttons_y - 6.0 {
            break;
        }
        dl.texts.push(UiText::plain(
            [left_x, cursor_y],
            line,
            theme.text_primary.with_alpha(0.86).0,
            body_font,
            Some(inner_w),
            3.0,
        ));
        cursor_y += body_line_h;
    }

    // 4. Stream label whisper
    if show_meta && cursor_y + meta_font + 8.0 <= buttons_y - 8.0 {
        cursor_y += 6.0;
        let meta_adv = (meta_font * char_aspect).max(1.0);
        let meta_cols = (inner_w / meta_adv).floor().max(6.0) as usize;
        let label_text = truncate_with_ellipsis(model.label.trim(), meta_cols).into_owned();
        dl.texts.push(UiText::plain(
            [left_x, cursor_y],
            label_text,
            theme.text_muted.0,
            meta_font,
            Some(inner_w),
            3.0,
        ));
    }

    // 5. Action pills: [Reconnect (Enter)] + [Close]
    let btn_adv = (btn_font * char_aspect).max(1.0);
    let mut btn_x = left_x;
    if model.can_reconnect {
        let rec_label = if inner_w >= 260.0 {
            "Reconnect (Enter)"
        } else {
            "Reconnect"
        };
        let rec_w = ((rec_label.len() as f32) * btn_adv + 24.0).min(inner_w * 0.68);
        let rec_rect = [btn_x, buttons_y, rec_w, btn_h];
        let hovered = model.hovered_hit == Some(MEDIA_RECONNECT_HIT_ID);
        let fill = theme.accent.with_alpha(if hovered { 0.30 } else { 0.20 }).0;
        let border = theme.accent.with_alpha(if hovered { 0.90 } else { 0.60 }).0;
        dl.rects.push(UiRect {
            rect: rec_rect,
            fill,
            border,
            border_width: safe_border(1.0, rec_rect),
            radius: safe_radius(theme.radius_sm.max(6.0), rec_rect),
            corners: 0,
            z: 2.0,
        });
        dl.texts.push(UiText::plain(
            [btn_x + 12.0, text_y_centered(rec_rect, btn_font)],
            rec_label,
            theme.text_primary.0,
            btn_font,
            Some((rec_w - 16.0).max(0.0)),
            3.0,
        ));
        dl.hit_boxes.push(UiHitBox {
            id: MEDIA_RECONNECT_HIT_ID.to_owned(),
            rect: rec_rect,
        });
        btn_x += rec_w + 10.0;
    }

    let close_avail = (left_x + inner_w - btn_x).max(0.0);
    if close_avail >= 48.0 {
        let close_label = "Close";
        let close_w = ((close_label.len() as f32) * btn_adv + 24.0).min(close_avail);
        let close_rect = [btn_x, buttons_y, close_w, btn_h];
        let hovered = model.hovered_hit == Some(MEDIA_CLOSE_HIT_ID);
        let fill = if hovered {
            theme.bg_selected.0
        } else {
            theme.bg_bar.0
        };
        dl.rects.push(UiRect {
            rect: close_rect,
            fill,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, close_rect),
            radius: safe_radius(theme.radius_sm.max(6.0), close_rect),
            corners: 0,
            z: 2.0,
        });
        dl.texts.push(UiText::plain(
            [btn_x + 12.0, text_y_centered(close_rect, btn_font)],
            close_label,
            theme.text_muted.0,
            btn_font,
            Some((close_w - 16.0).max(0.0)),
            3.0,
        ));
        dl.hit_boxes.push(UiHitBox {
            id: MEDIA_CLOSE_HIT_ID.to_owned(),
            rect: close_rect,
        });
    }

    dl
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_card_shows_reason_and_reconnect_and_close_hitboxes() {
        let theme = ThemeTokens::default();
        let dl = build_disconnected_media_card(
            &DisconnectedMediaModel {
                title: "workstation desktop",
                label: "media:workstation/stage.desk.screen/v1",
                reason: "remote host: PipeWire capture error (monitor 0): no more input formats",
                can_reconnect: true,
                hovered_hit: Some(MEDIA_RECONNECT_HIT_ID),
            },
            (960.0, 640.0),
            &theme,
        );

        let all_text: String = dl
            .texts
            .iter()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all_text.contains("DISCONNECTED"));
        assert!(all_text.contains("workstation desktop"));
        assert!(all_text.contains("PipeWire capture error"));
        assert!(
            dl.hit_boxes.iter().any(|h| h.id == MEDIA_RECONNECT_HIT_ID),
            "reconnectable card must expose Reconnect hitbox"
        );
        assert!(
            dl.hit_boxes.iter().any(|h| h.id == MEDIA_CLOSE_HIT_ID),
            "card must expose Close hitbox"
        );
    }

    #[test]
    fn non_reconnectable_card_omits_reconnect_button_and_handles_tiny_bounds() {
        let theme = ThemeTokens::default();
        let dl = build_disconnected_media_card(
            &DisconnectedMediaModel {
                title: "workstation monitor 2",
                label: "media:workstation/stage.desk.mon.1234.1/v1",
                reason: "the remote host ended the session",
                can_reconnect: false,
                hovered_hit: None,
            },
            (640.0, 480.0),
            &theme,
        );
        assert!(
            !dl.hit_boxes.iter().any(|h| h.id == MEDIA_RECONNECT_HIT_ID),
            "non-reconnectable card must omit Reconnect hitbox"
        );
        assert!(dl.hit_boxes.iter().any(|h| h.id == MEDIA_CLOSE_HIT_ID));

        for tiny in [(0.0, 0.0), (40.0, 20.0), (110.0, 72.0), (f32::NAN, 100.0)] {
            let small = build_disconnected_media_card(
                &DisconnectedMediaModel {
                    title: "host",
                    label: "media:host/cap",
                    reason: "very_long_unbroken_token_without_spaces_0123456789abcdef",
                    can_reconnect: true,
                    hovered_hit: None,
                },
                tiny,
                &theme,
            );
            for r in &small.rects {
                assert!(
                    r.rect[0].is_finite()
                        && r.rect[1].is_finite()
                        && r.rect[2] >= 0.0
                        && r.rect[3] >= 0.0
                );
            }
        }
    }
}
