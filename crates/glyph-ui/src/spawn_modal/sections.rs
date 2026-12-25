//! Shared modal chrome (header, host selector, CWD input/chips, error banner, footer) and
//! Shell-mode form sections.

use super::model::{SpawnField, SpawnModalModel, SpawnMode};
use super::painter::{
    host_pill_label, pill_width, ModalPainter, PillStyle, SectionCursor, CAPTION_H, CHIP_H,
    ERROR_H, FOOTER_H, HEADER_H, INPUT_H, PILL_H, SECTION_GAP,
};
use crate::draw::{approx_text_width, join_prefix_u64, text_y_centered};
use crate::theme::Color;

pub(super) fn render_header(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: f32,
    w: f32,
) {
    let t = p.theme;
    let close_size = 24.0_f32.min(HEADER_H);
    let close_x = (x + w - close_size).max(x);
    let close_y = y + (HEADER_H - close_size) * 0.5;
    p.pill(
        [close_x, close_y, close_size, close_size],
        Some("spawn:close".to_owned()),
        "×",
        p.font_px,
        PillStyle {
            fill: t.bg_raised.with_alpha(0.45),
            border: Color([0.0; 4]),
            border_width: 0.0,
            text: t.text_muted,
        },
        0.18,
    );

    // Segmented `Agent | Shell` track tucked cleanly beside the title or centered.
    let seg_w = 156.0_f32.min((w - close_size - 16.0).max(88.0));
    let seg_h = 26.0;
    let seg_y = y + (HEADER_H - seg_h) * 0.5;
    let title = match model.mode {
        SpawnMode::Agent => "Spawn Agent",
        SpawnMode::Shell => "Open Shell",
    };
    let title_w = approx_text_width(title, p.font_px) + 12.0;
    let show_title = w >= seg_w + close_size + title_w + 18.0;
    let seg_x = if show_title {
        p.text(
            [x, text_y_centered([x, y, title_w, HEADER_H], p.font_px)],
            title,
            t.text_primary,
            p.font_px,
            title_w,
            0.22,
        );
        (close_x - 10.0 - seg_w).max(x + title_w + 6.0)
    } else {
        x
    };

    if let Some(track) = p.flat(
        [seg_x, seg_y, seg_w, seg_h],
        t.bg_bar.with_alpha(0.78),
        t.radius_sm,
        0.16,
    ) {
        let pad = 2.0;
        let gap = 2.0;
        let tab_w = ((track[2] - pad * 2.0 - gap) * 0.5).max(0.0);
        let tab_h = (track[3] - pad * 2.0).max(8.0);
        let tab_y = track[1] + pad;

        let tabs = [
            (
                track[0] + pad,
                "spawn:mode:agent",
                "Agent",
                model.mode == SpawnMode::Agent,
            ),
            (
                track[0] + pad + tab_w + gap,
                "spawn:mode:shell",
                "Shell",
                model.mode == SpawnMode::Shell,
            ),
        ];

        for (tx, hit_id, label, active) in tabs {
            let style = if active {
                PillStyle {
                    fill: t.bg_selected,
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_primary,
                }
            } else {
                PillStyle {
                    fill: Color([0.0; 4]),
                    border: Color([0.0; 4]),
                    border_width: 0.0,
                    text: t.text_muted,
                }
            };
            if let Some(r) = p.pill(
                [tx, tab_y, tab_w, tab_h],
                Some(hit_id.to_owned()),
                label,
                p.small_px,
                style,
                0.20,
            ) {
                if active && r[2] > 14.0 {
                    let bar_w = (r[2] - 18.0).max(10.0).min(r[2] - 4.0);
                    let bar_x = r[0] + (r[2] - bar_w) * 0.5;
                    p.flat([bar_x, r[1] + r[3] - 2.0, bar_w, 2.0], t.accent, 1.0, 0.28);
                }
            }
        }
    }
}

pub(super) fn render_host_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    cursor: &mut SectionCursor,
) {
    let theme = p.theme;
    if !cursor.fits(CAPTION_H + 4.0 + PILL_H) {
        return;
    }
    p.caption(cursor.x, cursor.y, cursor.width, "HOST");
    cursor.advance(CAPTION_H + 4.0);
    if model.hosts.is_empty() {
        p.pill(
            [cursor.x, cursor.y, cursor.width, PILL_H],
            None,
            "Local host",
            p.small_px,
            PillStyle {
                fill: theme.bg_bar.with_alpha(0.55),
                border: Color([0.0; 4]),
                border_width: 0.0,
                text: theme.text_muted,
            },
            0.16,
        );
        cursor.advance(PILL_H + SECTION_GAP);
    } else {
        let active_idx = model.selected_host.min(model.hosts.len() - 1);
        let host_items: Vec<(String, String, PillStyle)> = model
            .hosts
            .iter()
            .enumerate()
            .map(|(idx, choice)| {
                let selected = idx == active_idx;
                let label = host_pill_label(choice, model.mode);
                let style = if !choice.online {
                    PillStyle {
                        fill: if selected {
                            theme.border_urgent.with_alpha(0.14)
                        } else {
                            theme.bg_bar.with_alpha(0.45)
                        },
                        border: if selected {
                            theme.border_urgent.with_alpha(0.65)
                        } else {
                            Color([0.0; 4])
                        },
                        border_width: if selected { 1.0 } else { 0.0 },
                        text: theme.text_muted.with_alpha(0.58),
                    }
                } else if selected {
                    PillStyle {
                        fill: theme.bg_selected,
                        border: theme.accent.with_alpha(0.80),
                        border_width: 1.0,
                        text: theme.text_primary,
                    }
                } else {
                    PillStyle {
                        fill: theme.bg_raised.with_alpha(0.55),
                        border: Color([0.0; 4]),
                        border_width: 0.0,
                        text: theme.text_primary.with_alpha(0.86),
                    }
                };
                (join_prefix_u64("spawn:host:", idx as u64), label, style)
            })
            .collect();
        let used = p.chip_rows(cursor.chip_flow(PILL_H, p.small_px, 2), &host_items);
        if used > 0.0 {
            cursor.advance(used + SECTION_GAP);
        }
    }
}

pub(super) fn render_shell_body(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    cursor: &mut SectionCursor,
) {
    let t = p.theme;

    // Namespace input + quick served-namespace chips.
    if cursor.fits(CAPTION_H + 4.0 + INPUT_H) {
        p.caption(cursor.x, cursor.y, cursor.width, "NAMESPACE");
        cursor.advance(CAPTION_H + 4.0);
        p.text_input(
            [cursor.x, cursor.y, cursor.width, INPUT_H],
            "spawn:field:ns",
            &model.namespace,
            model.namespace_cursor,
            "default",
            model.focused_field == SpawnField::Namespace,
        );
        cursor.advance(INPUT_H + 5.0);

        if !model.namespace_chips.is_empty() && cursor.fits(CHIP_H) {
            let items: Vec<(String, String, PillStyle)> = model
                .namespace_chips
                .iter()
                .enumerate()
                .filter_map(|(idx, raw)| {
                    let label = raw.trim();
                    if label.is_empty() {
                        return None;
                    }
                    let active = model.namespace.trim() == label;
                    let style = if active {
                        PillStyle {
                            fill: t.bg_selected,
                            border: t.accent.with_alpha(0.75),
                            border_width: 1.0,
                            text: t.text_primary,
                        }
                    } else {
                        PillStyle {
                            fill: t.bg_raised.with_alpha(0.44),
                            border: Color([0.0; 4]),
                            border_width: 0.0,
                            text: t.text_muted,
                        }
                    };
                    Some((
                        join_prefix_u64("spawn:ns_chip:", idx as u64),
                        label.to_owned(),
                        style,
                    ))
                })
                .collect();
            let used = p.chip_rows(cursor.chip_flow(CHIP_H, p.tiny_px, 2), &items);
            if used > 0.0 {
                cursor.advance(used + SECTION_GAP);
            } else {
                cursor.advance(SECTION_GAP - 5.0);
            }
        } else {
            cursor.advance(SECTION_GAP - 5.0);
        }
    }

    // Optional CWD input + quick repo chips.
    render_cwd_section(p, model, cursor);

    // Optional initial command input.
    if cursor.fits(CAPTION_H + 4.0 + INPUT_H) {
        p.caption(cursor.x, cursor.y, cursor.width, "COMMAND (OPTIONAL)");
        cursor.advance(CAPTION_H + 4.0);
        p.text_input(
            [cursor.x, cursor.y, cursor.width, INPUT_H],
            "spawn:field:cmd",
            &model.command,
            model.command_cursor,
            "interactive login shell",
            model.focused_field == SpawnField::Command,
        );
        cursor.advance(INPUT_H + SECTION_GAP);
    }
}

pub(super) fn render_cwd_section(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    cursor: &mut SectionCursor,
) {
    let t = p.theme;
    if !cursor.fits(CAPTION_H + 4.0 + INPUT_H) {
        return;
    }
    let caption = match model.mode {
        SpawnMode::Agent => "WORKING DIRECTORY",
        SpawnMode::Shell => "WORKING DIRECTORY (OPTIONAL)",
    };
    p.caption(cursor.x, cursor.y, cursor.width, caption);
    cursor.advance(CAPTION_H + 4.0);
    p.text_input(
        [cursor.x, cursor.y, cursor.width, INPUT_H],
        "spawn:field:cwd",
        &model.cwd,
        model.cwd_cursor,
        "~/dev",
        model.focused_field == SpawnField::Cwd,
    );
    cursor.advance(INPUT_H + 5.0);

    if !model.cwd_chips.is_empty() && cursor.fits(CHIP_H) {
        let items: Vec<(String, String, PillStyle)> = model
            .cwd_chips
            .iter()
            .enumerate()
            .filter_map(|(idx, raw)| {
                let label = raw.trim();
                if label.is_empty() {
                    return None;
                }
                let active = model.cwd.trim() == label;
                let style = if active {
                    PillStyle {
                        fill: t.bg_selected,
                        border: t.accent.with_alpha(0.75),
                        border_width: 1.0,
                        text: t.text_primary,
                    }
                } else {
                    PillStyle {
                        fill: t.bg_raised.with_alpha(0.44),
                        border: Color([0.0; 4]),
                        border_width: 0.0,
                        text: t.text_muted,
                    }
                };
                Some((
                    join_prefix_u64("spawn:cwd_chip:", idx as u64),
                    label.to_owned(),
                    style,
                ))
            })
            .collect();
        let used = p.chip_rows(cursor.chip_flow(CHIP_H, p.tiny_px, 2), &items);
        if used > 0.0 {
            cursor.advance(used + SECTION_GAP);
            return;
        }
    }
    cursor.advance(SECTION_GAP - 5.0);
}

pub(super) fn render_error_banner(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    error_y: f32,
    w: f32,
    footer_div_y: f32,
) {
    let theme = p.theme;
    let Some(err) = model
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if error_y + ERROR_H <= footer_div_y + 1.0 {
        if let Some(banner) = p.boxed(
            [x, error_y, w, ERROR_H],
            theme.border_urgent.with_alpha(0.16),
            theme.border_urgent.with_alpha(0.75),
            1.0,
            theme.radius_sm,
            0.20,
        ) {
            p.flat(
                [
                    banner[0] + 2.0,
                    banner[1] + 4.0,
                    2.0,
                    (banner[3] - 8.0).max(2.0),
                ],
                theme.border_urgent,
                1.0,
                0.22,
            );
            p.text(
                [banner[0] + 10.0, text_y_centered(banner, p.small_px)],
                err,
                theme.text_primary,
                p.small_px,
                (banner[2] - 16.0).max(0.0),
                0.26,
            );
        }
    }
}

pub(super) fn render_footer(
    p: &mut ModalPainter<'_>,
    model: &SpawnModalModel,
    x: f32,
    y: f32,
    w: f32,
) {
    let t = p.theme;
    let submit_label = match (model.mode, model.submitting) {
        (SpawnMode::Agent, false) => "Spawn Agent",
        (SpawnMode::Agent, true) => "Spawning...",
        (SpawnMode::Shell, false) => "Open Shell",
        (SpawnMode::Shell, true) => "Opening...",
    };
    let submit_w = pill_width(submit_label, p.small_px, 28.0, 108.0, w);
    let submit_x = (x + w - submit_w).max(x);
    let submit_style = PillStyle {
        fill: if model.submitting {
            t.bg_raised
        } else {
            t.bg_selected
        },
        border: t
            .accent
            .with_alpha(if model.submitting { 0.45 } else { 0.90 }),
        border_width: 1.25,
        text: t.text_primary,
    };
    p.pill(
        [submit_x, y, submit_w, FOOTER_H],
        Some("spawn:submit".to_owned()),
        submit_label,
        p.small_px,
        submit_style,
        0.22,
    );

    let hint_w = (submit_x - x - 12.0).max(0.0);
    if hint_w > 48.0 {
        let full_hint = "Tab field · Enter spawn · Esc close";
        let hint = if approx_text_width(full_hint, p.tiny_px) <= hint_w {
            full_hint
        } else {
            "Tab · Enter · Esc"
        };
        p.text(
            [x, text_y_centered([x, y, hint_w, FOOTER_H], p.tiny_px)],
            hint,
            t.text_muted.with_alpha(0.85),
            p.tiny_px,
            hint_w,
            0.22,
        );
    }
}
