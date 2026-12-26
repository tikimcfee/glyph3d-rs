//! Card measurement and top-level draw-list assembly for [`build_spawn_modal`].

use super::agent::render_agent_body;
use super::model::{SpawnModalModel, SpawnMode, DEFAULT_EFFORT_LEVELS};
use super::painter::{
    checkbox_label, host_pill_label, measure_wrapped_height, pill_width, resolve_pick_kinds,
    ModalPainter, SectionCursor, CAPTION_H, CARD_MAX_W, CARD_MIN_W, CHIP_GAP, CHIP_H, ERROR_H,
    FOOTER_H, HEADER_H, INPUT_H, OPTIONS_H, PILL_H, ROW_GAP, SECTION_GAP,
};
use super::sections::{
    render_error_banner, render_footer, render_header, render_host_section, render_shell_body,
};
use crate::draw::UiDrawList;
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Pre-measured geometry for the centered modal card.
struct CardLayout {
    card_rect: [f32; 4],
    pad_x: f32,
    pad_y: f32,
    inner_w: f32,
    has_error: bool,
}

/// Vertical reserve boundaries inside the clipped modal card rectangle.
struct CardVerticalBounds {
    start_y: f32,
    body_max_y: f32,
    error_y: f32,
    footer_div_y: f32,
    footer_y: f32,
}

impl CardLayout {
    fn measure(
        model: &SpawnModalModel,
        viewport: (f32, f32),
        p: &ModalPainter<'_>,
        pick_kinds: &[String],
    ) -> Self {
        let (w, h) = viewport;
        let margin_x = 24.0_f32.min(w * 0.08);
        let margin_y = 20.0_f32.min(h * 0.06);
        let card_w = CARD_MAX_W.min((w - margin_x * 2.0).max(CARD_MIN_W)).min(w);
        let pad_x = 18.0_f32.min((card_w * 0.06).max(8.0));
        let pad_y = 12.0_f32.min((h * 0.04).max(8.0));
        let inner_w = (card_w - pad_x * 2.0).max(0.0);
        let has_error = model.error.as_deref().is_some_and(|e| !e.trim().is_empty());

        let host_widths: Vec<f32> = model
            .hosts
            .iter()
            .map(|h_choice| {
                let lbl = host_pill_label(h_choice, model.mode);
                pill_width(p.theme, &lbl, p.small_px, 16.0, 34.0, inner_w)
            })
            .collect();
        let host_rows_h = if host_widths.is_empty() {
            PILL_H
        } else {
            measure_wrapped_height(&host_widths, inner_w, PILL_H, CHIP_GAP, ROW_GAP, 2)
        };

        let cwd_chip_widths: Vec<f32> = model
            .cwd_chips
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .map(|c| pill_width(p.theme, c, p.tiny_px, 16.0, 34.0, inner_w))
            .collect();
        let cwd_chips_h =
            measure_wrapped_height(&cwd_chip_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2);

        let body_natural_h = match model.mode {
            SpawnMode::Agent => {
                measure_agent_body_height(model, p, pick_kinds, inner_w, cwd_chips_h)
            }
            SpawnMode::Shell => measure_shell_body_height(model, p, inner_w, cwd_chips_h),
        };

        let header_block_h = HEADER_H + 8.0 + 1.0 + 9.0;
        let host_sec_h = CAPTION_H + 4.0 + host_rows_h + SECTION_GAP;
        let error_block_h = if has_error { ERROR_H + 8.0 } else { 0.0 };
        let footer_block_h = 1.0 + 9.0 + FOOTER_H;
        let natural_h = pad_y * 2.0
            + header_block_h
            + host_sec_h
            + body_natural_h
            + error_block_h
            + footer_block_h;
        let card_h = natural_h.min((h - margin_y * 2.0).max(160.0)).min(h);
        let card_x = ((w - card_w) * 0.5).floor().max(0.0);
        let card_y = ((h - card_h) * 0.5).floor().max(0.0);

        Self {
            card_rect: [card_x, card_y, card_w, card_h],
            pad_x,
            pad_y,
            inner_w,
            has_error,
        }
    }

    fn vertical_bounds(&self, card: [f32; 4]) -> CardVerticalBounds {
        let start_y = card[1] + self.pad_y;
        let card_bottom = card[1] + card[3] - self.pad_y;
        let footer_y = (card_bottom - FOOTER_H).max(start_y);
        let footer_div_y = (footer_y - 9.0).max(start_y);
        let error_y = if self.has_error {
            (footer_div_y - 8.0 - ERROR_H).max(start_y)
        } else {
            footer_div_y
        };
        let body_max_y = if self.has_error {
            (error_y - 5.0).max(start_y)
        } else {
            (footer_div_y - 3.0).max(start_y)
        };
        CardVerticalBounds {
            start_y,
            body_max_y,
            error_y,
            footer_div_y,
            footer_y,
        }
    }
}

fn measure_agent_body_height(
    model: &SpawnModalModel,
    p: &ModalPainter<'_>,
    pick_kinds: &[String],
    inner_w: f32,
    cwd_chips_h: f32,
) -> f32 {
    let mut harness_widths: Vec<f32> = Vec::with_capacity(model.harnesses.len() + 2);
    for h_choice in &model.harnesses {
        let lbl = h_choice.pill_label();
        harness_widths.push(pill_width(p.theme, &lbl, p.small_px, 16.0, 34.0, inner_w));
    }
    harness_widths.push(pill_width(
        p.theme, "+ custom", p.small_px, 16.0, 34.0, inner_w,
    ));
    harness_widths.push(pill_width(
        p.theme,
        "Auto (--pick)",
        p.small_px,
        16.0,
        34.0,
        inner_w,
    ));
    let harness_rows_h =
        measure_wrapped_height(&harness_widths, inner_w, PILL_H, CHIP_GAP, ROW_GAP, 2);
    let custom_harness_h = if model.custom_harness_active && !model.auto_pick_active {
        6.0 + CAPTION_H + 4.0 + INPUT_H
    } else {
        0.0
    };
    let harness_sec_h = 20.0 + 5.0 + harness_rows_h + custom_harness_h + SECTION_GAP;

    let picker_sec_h = if model.auto_pick_active {
        let pick_widths: Vec<f32> = pick_kinds
            .iter()
            .map(|k| pill_width(p.theme, k, p.tiny_px, 16.0, 34.0, inner_w))
            .collect();
        let pick_rows_h =
            measure_wrapped_height(&pick_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2);
        CAPTION_H + 5.0 + pick_rows_h + SECTION_GAP
    } else {
        let model_widths: Vec<f32> = model
            .models
            .iter()
            .map(|m| pill_width(p.theme, &m.chip_label(), p.tiny_px, 16.0, 34.0, inner_w))
            .collect();
        let has_status_bar = model.models.is_empty()
            && (model.roster_loading
                || model
                    .roster_error
                    .as_deref()
                    .is_some_and(|e| !e.trim().is_empty()));
        let model_chips_h = if !model_widths.is_empty() {
            measure_wrapped_height(&model_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 4) + 6.0
        } else if has_status_bar {
            CHIP_H + 6.0
        } else {
            0.0
        };
        let model_sec_h = CAPTION_H + 4.0 + model_chips_h + INPUT_H + SECTION_GAP;

        let effort_rows_h = if inner_w >= 280.0 {
            CHIP_H
        } else {
            let ew: Vec<f32> = DEFAULT_EFFORT_LEVELS
                .iter()
                .map(|lvl| pill_width(p.theme, lvl, p.tiny_px, 14.0, 34.0, inner_w))
                .collect();
            measure_wrapped_height(&ew, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2)
        };
        let effort_sec_h = CAPTION_H + 4.0 + effort_rows_h + SECTION_GAP;
        model_sec_h + effort_sec_h
    };

    let name_sec_h = CAPTION_H + 4.0 + INPUT_H + SECTION_GAP;
    let cwd_sec_h = CAPTION_H
        + 4.0
        + INPUT_H
        + if cwd_chips_h > 0.0 {
            5.0 + cwd_chips_h
        } else {
            0.0
        }
        + SECTION_GAP;
    let options_sec_h = if model.selected_host_is_local() {
        let trust_lbl = checkbox_label(model.trust_workspace, "Trust workspace");
        let skip_lbl = checkbox_label(model.skip_permissions, "Skip permissions");
        let tw = pill_width(p.theme, &trust_lbl, p.small_px, 20.0, 110.0, inner_w);
        let sw = pill_width(p.theme, &skip_lbl, p.small_px, 20.0, 110.0, inner_w);
        if tw + 8.0 + sw <= inner_w + 0.5 {
            OPTIONS_H + SECTION_GAP
        } else {
            OPTIONS_H * 2.0 + ROW_GAP + SECTION_GAP
        }
    } else {
        OPTIONS_H + SECTION_GAP
    };
    harness_sec_h + picker_sec_h + name_sec_h + cwd_sec_h + options_sec_h
}

fn measure_shell_body_height(
    model: &SpawnModalModel,
    p: &ModalPainter<'_>,
    inner_w: f32,
    cwd_chips_h: f32,
) -> f32 {
    let ns_chip_widths: Vec<f32> = model
        .namespace_chips
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(|c| pill_width(p.theme, c, p.tiny_px, 16.0, 34.0, inner_w))
        .collect();
    let ns_chips_h = measure_wrapped_height(&ns_chip_widths, inner_w, CHIP_H, CHIP_GAP, ROW_GAP, 2);

    let ns_sec_h = CAPTION_H
        + 4.0
        + INPUT_H
        + if ns_chips_h > 0.0 {
            5.0 + ns_chips_h
        } else {
            0.0
        }
        + SECTION_GAP;
    let cwd_sec_h = CAPTION_H
        + 4.0
        + INPUT_H
        + if cwd_chips_h > 0.0 {
            5.0 + cwd_chips_h
        } else {
            0.0
        }
        + SECTION_GAP;
    let cmd_sec_h = CAPTION_H + 4.0 + INPUT_H + SECTION_GAP;
    ns_sec_h + cwd_sec_h + cmd_sec_h
}

/// Build the centered Fleet Spawn modal surface (`Agent | Shell`) over a soft scrim.
///
/// Hit box IDs emitted deterministically:
/// - Backdrop & shell: `spawn:backdrop`, `spawn:card`, `spawn:close`
/// - Mode tabs: `spawn:mode:agent`, `spawn:mode:shell`
/// - Hosts: `spawn:host:<idx>`
/// - Agent mode:
///   - Harness row: `spawn:refresh_roster`, `spawn:harness:<idx>`, `spawn:harness:custom`,
///     `spawn:harness:auto` (+ `spawn:field:backend` when `custom_harness_active` is true)
///   - When `auto_pick_active`: `spawn:pick:<kind>`
///   - When manual (default): `spawn:model:<idx>`, `spawn:field:model`, `spawn:effort:<level>`
///   - Common agent fields: `spawn:field:name`, `spawn:field:cwd`, `spawn:cwd_chip:<idx>`
///   - Local options (emitted only when `selected_host_is_local()`): `spawn:toggle_trust`,
///     `spawn:toggle_skip_perms`
/// - Shell mode: `spawn:field:ns`, `spawn:ns_chip:<idx>`, `spawn:field:cwd`,
///   `spawn:cwd_chip:<idx>`, `spawn:field:cmd`
/// - Primary submit button: `spawn:submit`
#[must_use]
pub fn build_spawn_modal(
    model: &SpawnModalModel,
    viewport: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = clean_non_neg(viewport.0);
    let h = clean_non_neg(viewport.1);
    if w <= 0.0 || h <= 0.0 {
        return UiDrawList::new(w, h);
    }
    let mut p = ModalPainter::new((w, h), theme, model);

    // 1. Soft full-viewport scrim (registered first so clicking outside the card dismisses).
    if let Some(bg) = p.flat([0.0, 0.0, w, h], theme.bg_scrim, 0.0, 0.0) {
        p.hit("spawn:backdrop", bg);
    }

    let pick_kinds = resolve_pick_kinds(model);
    // Pre-measure natural vertical content height so the card hugs its contents tightly
    // without wasted dead space while still capping cleanly inside the viewport.
    let layout = CardLayout::measure(model, (w, h), &p, &pick_kinds);

    // 2. Centered opaque modal card (registered second to absorb interior dead-space clicks).
    let Some(card) = p.boxed(
        layout.card_rect,
        theme.bg_panel.with_alpha(1.0),
        theme.border_subtle.with_alpha(0.58),
        1.0,
        theme.radius_md.max(8.0),
        0.10,
    ) else {
        return p.finish();
    };
    p.hit("spawn:card", card);

    if card[2] < 80.0 || card[3] < 80.0 {
        return p.finish();
    }

    // Reserve bottom chrome (footer + optional inline error banner) so submit/errors stay reachable
    // even on compact viewports.
    let vbounds = layout.vertical_bounds(card);
    let mut cursor = SectionCursor {
        x: card[0] + layout.pad_x,
        y: vbounds.start_y,
        width: layout.inner_w,
        max_y: vbounds.body_max_y,
    };

    // 3. Header: title + segmented `Agent | Shell` tabs + `×` close button.
    render_header(&mut p, model, cursor.x, cursor.y, cursor.width);
    cursor.advance(HEADER_H + 8.0);
    if cursor.y + 1.0 < cursor.max_y {
        p.divider(cursor.x, cursor.y, cursor.width);
        cursor.advance(10.0);
    }

    // 4. Host selector section (shared by Agent & Shell modes).
    render_host_section(&mut p, model, &mut cursor);

    // 5. Mode-specific body sections.
    match model.mode {
        SpawnMode::Agent => render_agent_body(&mut p, model, &pick_kinds, &mut cursor),
        SpawnMode::Shell => render_shell_body(&mut p, model, &mut cursor),
    }

    // 6. Optional inline error banner.
    render_error_banner(
        &mut p,
        model,
        cursor.x,
        vbounds.error_y,
        cursor.width,
        vbounds.footer_div_y,
    );

    // 7. Footer divider, keyboard hints, and primary submit CTA button.
    if vbounds.footer_y >= vbounds.start_y + HEADER_H {
        p.divider(cursor.x, vbounds.footer_div_y, cursor.width);
        render_footer(&mut p, model, cursor.x, vbounds.footer_y, cursor.width);
    }

    p.finish()
}
