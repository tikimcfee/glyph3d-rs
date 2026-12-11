//! M1 native chrome surface builders (status bar, window titlebar, minimap, command palette).
//!
//! Stage 0 baseline implementations; Lane B refines these with full `layout::solve_layout`
//! integration, rich badges/tab strips, interactive hit boxes, and unit tests.

use crate::draw::{UiDrawList, UiHitBox, UiRect, UiText};
use crate::theme::ThemeTokens;

/// Data model for the top/bottom status bar layer surface.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatusBarModel {
    pub output_name: String,
    pub workspaces: Vec<(u64, String, bool)>,
    pub focused_title: String,
    pub projection_label: String,
    pub overview: bool,
    pub window_count: usize,
}

/// Data model for one window's native titlebar surface.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TitleBarModel {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub focused: bool,
    pub urgent: bool,
    pub tabs: Vec<(u64, String, bool)>,
}

/// One window entry inside a minimap workspace row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MinimapWindow {
    pub window_id: u64,
    pub rect: [f32; 4],
    pub focused: bool,
    pub urgent: bool,
}

/// One workspace row in the minimap HUD surface.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MinimapWorkspace {
    pub workspace_id: u64,
    pub name: String,
    pub active: bool,
    pub view_offset: f32,
    pub view_width: f32,
    pub windows: Vec<MinimapWindow>,
}

/// Data model for the minimap overlay HUD surface.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MinimapModel {
    pub workspaces: Vec<MinimapWorkspace>,
}

/// Data model for the command palette overlay surface.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaletteModel {
    pub query: String,
    pub items: Vec<(String, String)>,
    pub selected: usize,
}

#[must_use]
pub fn build_status_bar(model: &StatusBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    let h = theme.bar_height;
    let mut dl = UiDrawList::new(width, h);
    dl.rects.push(UiRect {
        rect: [0.0, 0.0, width, h],
        fill: theme.bg_bar.0,
        border: theme.border_subtle.0,
        border_width: 1.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    let mut x = theme.spacing;
    for (id, name, active) in &model.workspaces {
        let pill_w = (name.len() as f32 * 8.0 + 18.0).max(28.0);
        dl.rects.push(UiRect {
            rect: [x, 4.0, pill_w, (h - 8.0).max(4.0)],
            fill: if *active {
                theme.bg_selected.0
            } else {
                theme.bg_raised.0
            },
            border: if *active {
                theme.border_focused.0
            } else {
                theme.border_subtle.0
            },
            border_width: 1.0,
            radius: theme.radius_sm,
            corners: 0,
            z: 0.1,
        });
        dl.texts.push(UiText {
            pos: [x + 8.0, 6.0],
            text: name.clone(),
            color: theme.text_primary.0,
            font_px: theme.font_px,
            max_width: Some(pill_w - 8.0),
            z: 0.2,
        });
        dl.hit_boxes.push(UiHitBox {
            id: format!("ws:{id}"),
            rect: [x, 4.0, pill_w, (h - 8.0).max(4.0)],
        });
        x += pill_w + 6.0;
    }
    let summary = format!(
        "{}  |  {}  |  {} win",
        model.focused_title, model.projection_label, model.window_count
    );
    dl.texts.push(UiText {
        pos: [x + 8.0, 6.0],
        text: summary,
        color: theme.text_muted.0,
        font_px: theme.font_px,
        max_width: Some((width - x - 16.0).max(0.0)),
        z: 0.2,
    });
    dl
}

#[must_use]
pub fn build_title_bar(model: &TitleBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    let h = theme.titlebar_height;
    let mut dl = UiDrawList::new(width, h);
    let border = if model.urgent {
        theme.border_urgent.0
    } else if model.focused {
        theme.border_focused.0
    } else {
        theme.border_subtle.0
    };
    dl.rects.push(UiRect {
        rect: [0.0, 0.0, width, h],
        fill: if model.focused {
            theme.bg_raised.0
        } else {
            theme.bg_panel.0
        },
        border,
        border_width: theme.border_width,
        radius: theme.radius_sm,
        corners: 4 | 8,
        z: 0.0,
    });
    dl.texts.push(UiText {
        pos: [8.0, 5.0],
        text: model.title.clone(),
        color: theme.text_primary.0,
        font_px: theme.font_px,
        max_width: Some((width - 36.0).max(0.0)),
        z: 0.2,
    });
    dl.hit_boxes.push(UiHitBox {
        id: format!("titlebar:{}", model.window_id),
        rect: [0.0, 0.0, (width - 24.0).max(0.0), h],
    });
    dl.hit_boxes.push(UiHitBox {
        id: format!("close:{}", model.window_id),
        rect: [(width - 24.0).max(0.0), 0.0, 24.0, h],
    });
    dl
}

#[must_use]
pub fn build_minimap(model: &MinimapModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let mut dl = UiDrawList::new(size.0, size.1);
    dl.rects.push(UiRect {
        rect: [0.0, 0.0, size.0, size.1],
        fill: theme.bg_panel.0,
        border: theme.border_subtle.0,
        border_width: 1.0,
        radius: theme.radius_md,
        corners: 0,
        z: 0.0,
    });
    let row_h = 22.0;
    for (idx, ws) in model.workspaces.iter().enumerate() {
        let y = 8.0 + idx as f32 * (row_h + 6.0);
        if y + row_h > size.1 {
            break;
        }
        dl.rects.push(UiRect {
            rect: [8.0, y, (size.0 - 16.0).max(4.0), row_h],
            fill: if ws.active {
                theme.bg_selected.0
            } else {
                theme.bg_raised.0
            },
            border: if ws.active {
                theme.border_focused.0
            } else {
                theme.border_subtle.0
            },
            border_width: 1.0,
            radius: theme.radius_sm,
            corners: 0,
            z: 0.1,
        });
        dl.hit_boxes.push(UiHitBox {
            id: format!("minimap:ws:{}", ws.workspace_id),
            rect: [8.0, y, (size.0 - 16.0).max(4.0), row_h],
        });
    }
    dl
}

#[must_use]
pub fn build_palette(model: &PaletteModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let mut dl = UiDrawList::new(size.0, size.1);
    dl.rects.push(UiRect {
        rect: [0.0, 0.0, size.0, size.1],
        fill: theme.bg_panel.0,
        border: theme.border_focused.0,
        border_width: theme.border_width,
        radius: theme.radius_md,
        corners: 0,
        z: 0.0,
    });
    dl.texts.push(UiText {
        pos: [12.0, 10.0],
        text: format!("> {}", model.query),
        color: theme.text_primary.0,
        font_px: theme.font_px + 1.0,
        max_width: Some((size.0 - 24.0).max(0.0)),
        z: 0.2,
    });
    dl
}
