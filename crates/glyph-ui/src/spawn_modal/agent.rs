//! Agent-mode form sections: harness selector, `--pick` task-kind picker, model chips & input,
//! reasoning effort pills, agent name, and local trust/permission toggles.

use super::model::{SpawnField, SpawnModalModel, DEFAULT_EFFORT_LEVELS};
use super::painter::{
    checkbox_label, effort_is_active, pill_width, ModalPainter, PillStyle, SectionCursor,
    CAPTION_H, CHIP_GAP, CHIP_H, DEFAULT_BACKEND_PLACEHOLDER, DEFAULT_MODEL_PLACEHOLDER, INPUT_H,
    OPTIONS_H, PILL_H, REMOTE_OPTIONS_NOTICE, ROW_GAP, SECTION_GAP,
};
use super::sections::render_cwd_section;
use crate::draw::{join_prefix_str, join_prefix_u64, text_y_centered};
use crate::theme::Color;

pub(super) fn render_agent_body(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    pick_kinds: &[String],
    cursor: &mut SectionCursor,
) {
    // 1. HARNESS section (+ Refresh + optional custom harness input).
    render_harness_section(p, model, cursor);

    // 2. Either Auto (--pick) task-kind picker OR manual Model (chips + input) + Effort.
    if model.auto_pick_active {
        render_auto_pick_section(p, model, pick_kinds, cursor);
    } else {
        render_model_section(p, model, cursor);
        render_effort_section(p, model, cursor);
    }

    // 3. Name input.
    if cursor.fits(CAPTION_H + 4.0 + INPUT_H) {
        p.caption(cursor.x, cursor.y, cursor.width, "NAME");
        cursor.advance(CAPTION_H + 4.0);
        let placeholder = if model.name_placeholder.trim().is_empty() {
            "auto-suggested agent name"
        } else {
            model.name_placeholder.trim()
        };
        p.text_input(
            [cursor.x, cursor.y, cursor.width, INPUT_H],
            "spawn:field:name",
            &model.name,
            model.name_cursor,
            placeholder,
            model.focused_field == SpawnField::Name,
        );
        cursor.advance(INPUT_H + SECTION_GAP);
    }

    // 4. Working directory input + quick repo chips.
    render_cwd_section(p, model, cursor);

    // 5. Local side-by-side options (`Trust workspace` + `Skip permissions`) OR remote notice.
    render_agent_options_row(p, model, cursor);
}

fn render_harness_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    cursor: &mut SectionCursor,
) {
    let t = p.theme;

    // Header row: `HARNESS` caption on left, `Refresh` / `Loading...` button on right.
    if cursor.fits(20.0) {
        let refresh_label = if model.roster_loading {
            "Loading..."
        } else {
            "Refresh"
        };
        let refresh_w = pill_width(
            p.theme,
            refresh_label,
            p.tiny_px,
            14.0,
            54.0,
            (cursor.width * 0.35).max(54.0),
        );
        let caption_w = (cursor.width - refresh_w - 8.0).max(20.0);
        p.caption(cursor.x, cursor.y + 3.0, caption_w, "HARNESS");
        p.pill(
            [
                cursor.x + cursor.width - refresh_w,
                cursor.y,
                refresh_w,
                20.0,
            ],
            Some("spawn:refresh_roster".to_owned()),
            refresh_label,
            p.tiny_px,
            PillStyle {
                fill: t.bg_raised.with_alpha(0.45),
                border: Color([0.0; 4]),
                border_width: 0.0,
                text: t.text_muted,
            },
            0.18,
        );
        cursor.advance(25.0);
    }

    // Harness pills (`spawn:harness:<idx>`) + `+ custom` + `Auto (--pick)`.
    if cursor.fits(PILL_H) {
        let mut items: Vec<(String, String, PillStyle)> =
            Vec::with_capacity(model.harnesses.len() + 2);
        for (idx, choice) in model.harnesses.iter().enumerate() {
            let active = !model.auto_pick_active
                && !model.custom_harness_active
                && model.selected_harness == Some(idx);
            let style = if !choice.available {
                PillStyle {
                    fill: if active {
                        t.bg_selected.with_alpha(0.55)
                    } else {
                        t.bg_bar.with_alpha(0.45)
                    },
                    border: if active {
                        t.border_urgent.with_alpha(0.60)
                    } else {
                        t.border_subtle.with_alpha(0.28)
                    },
                    border_width: 1.0,
                    text: if active {
                        t.text_primary.with_alpha(0.80)
                    } else {
                        t.text_muted.with_alpha(0.58)
                    },
                }
            } else if active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.80),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.55),
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_primary.with_alpha(0.86),
                }
            };
            items.push((
                join_prefix_u64("spawn:harness:", idx as u64),
                choice.pill_label(),
                style,
            ));
        }

        let custom_active = !model.auto_pick_active && model.custom_harness_active;
        items.push((
            "spawn:harness:custom".to_owned(),
            "+ custom".to_owned(),
            if custom_active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.80),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.44),
                    border: t.border_subtle.with_alpha(0.35),
                    border_width: 1.0,
                    text: t.text_muted,
                }
            },
        ));

        items.push((
            "spawn:harness:auto".to_owned(),
            "Auto (--pick)".to_owned(),
            if model.auto_pick_active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.80),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.44),
                    border: t.border_subtle.with_alpha(0.35),
                    border_width: 1.0,
                    text: t.text_muted,
                }
            },
        ));

        let used = p.chip_rows(cursor.chip_flow(PILL_H, p.small_px, 2), &items);
        if used > 0.0 {
            cursor.advance(used);
        }
    }

    // Optional compact `HARNESS / BACKEND` text input when `+ custom` is active.
    if model.custom_harness_active
        && !model.auto_pick_active
        && cursor.fits(6.0 + CAPTION_H + 4.0 + INPUT_H)
    {
        cursor.advance(6.0);
        p.caption(cursor.x, cursor.y, cursor.width, "HARNESS / BACKEND");
        cursor.advance(CAPTION_H + 4.0);
        p.text_input(
            [cursor.x, cursor.y, cursor.width, INPUT_H],
            "spawn:field:backend",
            &model.custom_harness,
            model.custom_harness_cursor,
            DEFAULT_BACKEND_PLACEHOLDER,
            model.focused_field == SpawnField::Backend,
        );
        cursor.advance(INPUT_H);
    }

    cursor.advance(SECTION_GAP);
}

fn render_auto_pick_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    pick_kinds: &[String],
    cursor: &mut SectionCursor,
) {
    let t = p.theme;
    if !cursor.fits(CAPTION_H + 5.0 + CHIP_H) {
        return;
    }
    p.caption(cursor.x, cursor.y, cursor.width, "TASK KIND (--pick)");
    cursor.advance(CAPTION_H + 5.0);

    let pick_items: Vec<(String, String, PillStyle)> = pick_kinds
        .iter()
        .map(|kind| {
            let active = model
                .selected_pick
                .as_deref()
                .is_some_and(|sel| sel.eq_ignore_ascii_case(kind));
            let style = if active {
                PillStyle {
                    fill: t.bg_selected,
                    border: t.accent.with_alpha(0.78),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.46),
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_muted,
                }
            };
            (join_prefix_str("spawn:pick:", kind), kind.clone(), style)
        })
        .collect();
    let used = p.chip_rows(cursor.chip_flow(CHIP_H, p.tiny_px, 2), &pick_items);
    if used > 0.0 {
        cursor.advance(used + SECTION_GAP);
    }
}

fn render_model_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    cursor: &mut SectionCursor,
) {
    let t = p.theme;
    if !cursor.fits(CAPTION_H + 4.0 + INPUT_H) {
        return;
    }

    p.caption(cursor.x, cursor.y, cursor.width, "MODEL");
    cursor.advance(CAPTION_H + 4.0);

    if !model.models.is_empty() && cursor.fits(CHIP_H + 6.0 + INPUT_H) {
        let model_items: Vec<(String, String, PillStyle)> = model
            .models
            .iter()
            .enumerate()
            .map(|(idx, choice)| {
                let active = model.selected_model == Some(idx);
                let style = if !choice.available {
                    PillStyle {
                        fill: if active {
                            t.bg_selected.with_alpha(0.52)
                        } else {
                            t.bg_bar.with_alpha(0.42)
                        },
                        border: if active {
                            t.border_urgent.with_alpha(0.60)
                        } else {
                            t.border_subtle.with_alpha(0.28)
                        },
                        border_width: 1.0,
                        text: if active {
                            t.text_primary.with_alpha(0.78)
                        } else {
                            t.text_muted.with_alpha(0.56)
                        },
                    }
                } else if active {
                    PillStyle {
                        fill: t.bg_selected,
                        border: t.accent.with_alpha(0.78),
                        border_width: 1.0,
                        text: t.text_primary,
                    }
                } else if choice.is_recent {
                    PillStyle {
                        fill: t.bg_raised.with_alpha(0.56),
                        border: t.accent.with_alpha(0.32),
                        border_width: 1.0,
                        text: t.text_primary.with_alpha(0.88),
                    }
                } else {
                    PillStyle {
                        fill: t.bg_raised.with_alpha(0.52),
                        border: Color([0.0; 4]),
                        border_width: 0.0,
                        text: t.text_primary.with_alpha(0.86),
                    }
                };
                (
                    join_prefix_u64("spawn:model:", idx as u64),
                    choice.chip_label(),
                    style,
                )
            })
            .collect();
        let chips_max_y = (cursor.max_y - INPUT_H - 6.0).max(cursor.y);
        let used = p.chip_rows(
            cursor.chip_flow_bounded(chips_max_y, CHIP_H, p.tiny_px, 4),
            &model_items,
        );
        if used > 0.0 {
            cursor.advance(used + 6.0);
        }
    } else if model.models.is_empty() && cursor.fits(CHIP_H + 6.0 + INPUT_H) {
        let notice = if model.roster_loading {
            Some("Loading host roster...")
        } else {
            model
                .roster_error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if let Some(msg) = notice {
            if let Some(bar) = p.flat(
                [cursor.x, cursor.y, cursor.width, CHIP_H],
                t.bg_bar.with_alpha(0.50),
                t.radius_sm,
                0.16,
            ) {
                p.text(
                    [bar[0] + 10.0, text_y_centered(bar, p.tiny_px)],
                    msg,
                    t.text_muted,
                    p.tiny_px,
                    (bar[2] - 20.0).max(0.0),
                    0.22,
                );
            }
            cursor.advance(CHIP_H + 6.0);
        }
    }

    // Editable model ID input directly underneath the model chips.
    if cursor.fits(INPUT_H) {
        let placeholder = if model.model_placeholder.trim().is_empty() {
            DEFAULT_MODEL_PLACEHOLDER
        } else {
            model.model_placeholder.trim()
        };
        p.text_input(
            [cursor.x, cursor.y, cursor.width, INPUT_H],
            "spawn:field:model",
            &model.model_input,
            model.model_cursor,
            placeholder,
            model.focused_field == SpawnField::Model,
        );
        cursor.advance(INPUT_H + SECTION_GAP);
    }
}

fn render_effort_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    cursor: &mut SectionCursor,
) {
    let t = p.theme;
    if !cursor.fits(CAPTION_H + 4.0 + CHIP_H) {
        return;
    }
    p.caption(cursor.x, cursor.y, cursor.width, "EFFORT");
    cursor.advance(CAPTION_H + 4.0);

    let style_for = |level: &str| {
        let active = effort_is_active(model.selected_effort.as_deref(), level);
        if active {
            PillStyle {
                fill: t.bg_selected,
                border: t.accent.with_alpha(0.78),
                border_width: 1.0,
                text: t.text_primary,
            }
        } else {
            PillStyle {
                fill: t.bg_raised.with_alpha(0.46),
                border: Color([0.0; 4]),
                border_width: 0.0,
                text: t.text_muted,
            }
        }
    };

    if cursor.width >= 280.0 {
        let count = DEFAULT_EFFORT_LEVELS.len();
        let total_gap = CHIP_GAP * (count - 1) as f32;
        let seg_w = ((cursor.width - total_gap) / count as f32).max(24.0);
        let mut cx = cursor.x;
        for (i, &level) in DEFAULT_EFFORT_LEVELS.iter().enumerate() {
            let pw = if i + 1 == count {
                (cursor.x + cursor.width - cx).max(24.0)
            } else {
                seg_w
            };
            p.pill(
                [cx, cursor.y, pw, CHIP_H],
                Some(join_prefix_str("spawn:effort:", level)),
                level,
                p.tiny_px,
                style_for(level),
                0.18,
            );
            cx += seg_w + CHIP_GAP;
        }
        cursor.advance(CHIP_H + SECTION_GAP);
    } else {
        let items: Vec<(String, String, PillStyle)> = DEFAULT_EFFORT_LEVELS
            .iter()
            .map(|&level| {
                (
                    join_prefix_str("spawn:effort:", level),
                    level.to_owned(),
                    style_for(level),
                )
            })
            .collect();
        let used = p.chip_rows(cursor.chip_flow(CHIP_H, p.tiny_px, 2), &items);
        if used > 0.0 {
            cursor.advance(used + SECTION_GAP);
        }
    }
}

fn render_agent_options_row(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    cursor: &mut SectionCursor,
) {
    let t = p.theme;
    if !cursor.fits(OPTIONS_H) {
        return;
    }
    if model.selected_host_is_local() {
        let style_for = |checked: bool| {
            if checked {
                PillStyle {
                    fill: t.bg_selected.with_alpha(0.78),
                    border: t.accent.with_alpha(0.70),
                    border_width: 1.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: t.bg_raised.with_alpha(0.42),
                    border: t.border_subtle.with_alpha(0.40),
                    border_width: 1.0,
                    text: t.text_muted,
                }
            }
        };
        let trust_label = checkbox_label(model.trust_workspace, "Trust workspace");
        let skip_label = checkbox_label(model.skip_permissions, "Skip permissions");
        let trust_w = pill_width(p.theme, &trust_label, p.small_px, 20.0, 110.0, cursor.width);
        let skip_w = pill_width(p.theme, &skip_label, p.small_px, 20.0, 110.0, cursor.width);
        let gap = 8.0;

        if trust_w + gap + skip_w <= cursor.width + 0.5 {
            p.pill(
                [cursor.x, cursor.y, trust_w, OPTIONS_H],
                Some("spawn:toggle_trust".to_owned()),
                &trust_label,
                p.small_px,
                style_for(model.trust_workspace),
                0.18,
            );
            p.pill(
                [cursor.x + trust_w + gap, cursor.y, skip_w, OPTIONS_H],
                Some("spawn:toggle_skip_perms".to_owned()),
                &skip_label,
                p.small_px,
                style_for(model.skip_permissions),
                0.18,
            );
            cursor.advance(OPTIONS_H + SECTION_GAP);
        } else {
            p.pill(
                [cursor.x, cursor.y, trust_w, OPTIONS_H],
                Some("spawn:toggle_trust".to_owned()),
                &trust_label,
                p.small_px,
                style_for(model.trust_workspace),
                0.18,
            );
            cursor.advance(OPTIONS_H + ROW_GAP);
            if cursor.fits(OPTIONS_H) {
                p.pill(
                    [cursor.x, cursor.y, skip_w, OPTIONS_H],
                    Some("spawn:toggle_skip_perms".to_owned()),
                    &skip_label,
                    p.small_px,
                    style_for(model.skip_permissions),
                    0.18,
                );
                cursor.advance(OPTIONS_H + SECTION_GAP);
            }
        }
    } else {
        if let Some(note) = p.flat(
            [cursor.x, cursor.y, cursor.width, OPTIONS_H],
            t.bg_bar.with_alpha(0.46),
            t.radius_sm,
            0.16,
        ) {
            p.text(
                [note[0] + 10.0, text_y_centered(note, p.tiny_px)],
                REMOTE_OPTIONS_NOTICE,
                t.text_muted,
                p.tiny_px,
                (note[2] - 20.0).max(0.0),
                0.22,
            );
        }
        cursor.advance(OPTIONS_H + SECTION_GAP);
    }
}
