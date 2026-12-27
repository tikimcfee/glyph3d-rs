//! The UI gallery's scenes: Stage's chrome built from [`crate::fixtures`] and placed in a
//! viewport where Stage places it, with an audit and a table of every element.
//!
//! [`build_scene`] returns a [`GalleryFrame`]: draw lists with their rects in the viewport, in
//! paint order. It draws nothing itself. `glyph-host`'s `ui_gallery` example hands a frame to
//! `glyph-compose` for a PNG; [`report`] turns one into a [`SceneReport`] (audit findings by
//! kind, every hit box and text run in viewport coordinates) without a GPU, so a test or an
//! input-injecting harness can name an element by its hit id and know where it is.
//!
//! Compiled for this crate's tests and, for other crates, behind the `test-support` feature.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::audit::{audit_draw_list, AuditConfig, AuditWarning};
use crate::chrome::build_title_bar;
use crate::context_menu::{build_context_menu, context_menu_rect};
use crate::dock::{build_dock_sidebar, DockRowStyle, DockSidebarModel};
use crate::draw::{UiDrawList, UiRect, UiText};
use crate::fixtures;
use crate::palette::{build_palette, PaletteModel};
use crate::spawn_modal::build_spawn_modal;
use crate::theme::{Color, ThemePresetSpec, ThemeTokens};

/// The dock's default width (`glyph-host`'s `DOCK_DEFAULT_WIDTH`).
pub const DOCK_DEFAULT_WIDTH: f32 = 240.0;
/// The narrowest a dock gets (`glyph-host`'s `DOCK_MIN_WIDTH`).
pub const DOCK_MIN_WIDTH: f32 = 180.0;
/// The widest a dock gets (`glyph-host`'s `DOCK_MAX_WIDTH`).
pub const DOCK_MAX_WIDTH: f32 = 480.0;
/// The share of a viewport's width a dock may take (`glyph-host`'s `DOCK_MAX_VIEWPORT_FRACTION`).
pub const DOCK_MAX_VIEWPORT_FRACTION: f32 = 0.45;
/// The window manager's default gap between windows and padding around them (`glyph-wm`'s
/// `WmConfig::default`).
pub const WM_GAP: f32 = 8.0;

/// One scene of the gallery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GalleryScene {
    DockWorkspace,
    /// The Workspace tab with the pointer on an agent's row.
    DockWorkspaceHover,
    DockApps,
    PaletteBrowse,
    PaletteSearch,
    PaletteRename,
    SpawnAgent,
    ContextMenu,
    TitleBars,
}

impl GalleryScene {
    /// Every scene, in the order the gallery lists them.
    pub const ALL: [Self; 9] = [
        Self::DockWorkspace,
        Self::DockWorkspaceHover,
        Self::DockApps,
        Self::PaletteBrowse,
        Self::PaletteSearch,
        Self::PaletteRename,
        Self::SpawnAgent,
        Self::ContextMenu,
        Self::TitleBars,
    ];

    /// The scene's name on the command line and in file names.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DockWorkspace => "dock-workspace",
            Self::DockWorkspaceHover => "dock-workspace-hover",
            Self::DockApps => "dock-apps",
            Self::PaletteBrowse => "palette-browse",
            Self::PaletteSearch => "palette-search",
            Self::PaletteRename => "palette-rename",
            Self::SpawnAgent => "spawn-agent",
            Self::ContextMenu => "context-menu",
            Self::TitleBars => "titlebars",
        }
    }

    /// What the scene shows, in one line.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::DockWorkspace => {
                "dock, Workspace tab: 4 workspaces, 10 windows, 3 machines, agents with status pills"
            }
            Self::DockWorkspaceHover => {
                "dock, Workspace tab, the pointer on an idle agent's row (the quiet row styles show it)"
            }
            Self::DockApps => "dock, Apps tab: running, paused and faulted resident apps",
            Self::PaletteBrowse => "command palette, every scope, grouped browsing, over the dock",
            Self::PaletteSearch => "command palette, `tog` typed: 8 hits with glyphs and keycaps",
            Self::PaletteRename => "command palette as a terminal's rename prompt",
            Self::SpawnAgent => "spawn modal, Agent mode, roster loaded, over the dock",
            Self::ContextMenu => "right-click menu of an agent's dock row",
            Self::TitleBars => "three windows: focused tabs, urgent tabs with a pill, a long title",
        }
    }

    /// The scene of that name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name.trim())
    }
}

/// What a scene is painted with: the theme tokens and the colours around the chrome.
#[derive(Clone, Debug, PartialEq)]
pub struct GalleryLook {
    pub theme: ThemeTokens,
    /// The canvas behind everything (`compose.clear_color`).
    pub clear_color: [f32; 4],
    pub terminal_bg: [f32; 4],
    pub terminal_fg: [f32; 4],
    /// How the dock's rows are drawn.
    pub dock_rows: DockRowStyle,
}

impl GalleryLook {
    /// A preset as Stage applies it: its tokens, canvas and terminal colours.
    #[must_use]
    pub fn from_preset(preset: &ThemePresetSpec) -> Self {
        Self {
            theme: (preset.build_tokens)(),
            clear_color: preset.clear_color,
            terminal_bg: preset.terminal_bg,
            terminal_fg: preset.terminal_fg,
            dock_rows: DockRowStyle::default(),
        }
    }

    /// This look with the dock's rows drawn in `style`.
    #[must_use]
    pub fn with_dock_rows(mut self, style: DockRowStyle) -> Self {
        self.dock_rows = style;
        self
    }

    /// This look measuring text with `char_aspect`, the advance in em of the font it will be
    /// drawn with (the tokens' own is the default family's).
    #[must_use]
    pub fn with_char_aspect(mut self, char_aspect: f32) -> Self {
        self.theme = self.theme.with_char_aspect(char_aspect);
        self
    }
}

/// The window a title-bar layer belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct GalleryWindow {
    pub id: u64,
    /// The whole window, title bar included, in the viewport.
    pub rect: [f32; 4],
    pub focused: bool,
    pub urgent: bool,
    /// Lines the window's terminal shows.
    pub body: Vec<String>,
}

/// One draw list and where it goes.
#[derive(Clone, Debug, PartialEq)]
pub struct GalleryLayer {
    /// `dock`, `palette`, `spawn-modal`, `context-menu`, or `titlebar:<window id>`.
    pub name: String,
    /// Where the draw list's origin and size are in the viewport, `[x, y, width, height]`.
    pub rect: [f32; 4],
    pub draw_list: UiDrawList,
    /// What the scene is about, as opposed to its backdrop.
    pub main: bool,
    /// `Some`: this is a window's title bar, drawn on that window instead of as a HUD layer.
    pub window: Option<GalleryWindow>,
}

/// A scene built for one viewport: its layers in paint order.
#[derive(Clone, Debug, PartialEq)]
pub struct GalleryFrame {
    pub scene: GalleryScene,
    pub viewport: (f32, f32),
    pub clear_color: [f32; 4],
    pub terminal_bg: [f32; 4],
    pub terminal_fg: [f32; 4],
    /// The advance in em its text was measured with (`ThemeTokens::char_aspect`).
    pub char_aspect: f32,
    pub layers: Vec<GalleryLayer>,
    /// A tight rect around what the scene is about (a modal's card, not its scrim).
    pub crop: [f32; 4],
}

/// The width Stage gives a dock of the default width on a viewport `viewport_width` wide:
/// `glyph-host`'s `effective_dock_width(DOCK_DEFAULT_WIDTH, viewport_width)`, written again
/// here because this crate cannot depend on that one. `glyph-host`'s
/// `examples_tests::the_gallery_gives_the_dock_the_width_stage_gives_it` holds the two, and the
/// four constants above, equal.
#[must_use]
pub fn dock_width_for(viewport_width: f32) -> f32 {
    let widest = if !viewport_width.is_finite() || viewport_width <= 0.0 {
        DOCK_MAX_WIDTH
    } else if viewport_width * 0.8 < DOCK_MIN_WIDTH {
        // Too narrow for the narrowest dock: four fifths of what there is.
        (viewport_width * 0.8).max(1.0)
    } else {
        (viewport_width * DOCK_MAX_VIEWPORT_FRACTION).clamp(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH)
    };
    DOCK_DEFAULT_WIDTH.clamp(DOCK_MIN_WIDTH.min(widest), widest)
}

fn dock_layer(
    model: &DockSidebarModel,
    viewport: (f32, f32),
    look: &GalleryLook,
    main: bool,
) -> GalleryLayer {
    let size = (dock_width_for(viewport.0), viewport.1);
    let model = &DockSidebarModel {
        row_style: look.dock_rows,
        ..model.clone()
    };
    GalleryLayer {
        name: "dock".to_owned(),
        rect: [0.0, 0.0, size.0, size.1],
        draw_list: build_dock_sidebar(model, size, &look.theme),
        main,
        window: None,
    }
}

/// A layer that covers the viewport (a modal with its scrim).
fn overlay_layer(name: &str, viewport: (f32, f32), draw_list: UiDrawList) -> GalleryLayer {
    GalleryLayer {
        name: name.to_owned(),
        rect: [0.0, 0.0, viewport.0, viewport.1],
        draw_list,
        main: true,
        window: None,
    }
}

fn palette_layers(
    model: &PaletteModel,
    viewport: (f32, f32),
    look: &GalleryLook,
) -> Vec<GalleryLayer> {
    vec![
        dock_layer(&fixtures::dock_workspace_model(), viewport, look, false),
        overlay_layer(
            "palette",
            viewport,
            build_palette(model, viewport, &look.theme),
        ),
    ]
}

fn context_menu_layers(viewport: (f32, f32), look: &GalleryLook) -> Vec<GalleryLayer> {
    let dock = dock_layer(&fixtures::dock_workspace_model(), viewport, look, false);
    let row_id = format!("dock:attach:{}", fixtures::CONTEXT_MENU_TERMINAL);
    // The pointer is on the row the menu is for; a dock too short to show the row has it at
    // the dock's middle.
    let anchor = dock
        .draw_list
        .hit_boxes
        .iter()
        .find(|hb| hb.id == row_id)
        .map_or((dock.rect[2] * 0.5, viewport.1 * 0.5), |hb| {
            (hb.rect[0] + hb.rect[2] * 0.6, hb.rect[1] + hb.rect[3] * 0.5)
        });
    let model = fixtures::context_menu_model();
    let rect = context_menu_rect(&model, &look.theme, anchor, viewport);
    let menu = GalleryLayer {
        name: "context-menu".to_owned(),
        rect,
        draw_list: build_context_menu(&model, (rect[2], rect[3]), &look.theme),
        main: true,
        window: None,
    };
    vec![dock, menu]
}

/// The dock and three windows right of it: one column the full height, two stacked beside it.
fn title_bar_layers(viewport: (f32, f32), look: &GalleryLook) -> Vec<GalleryLayer> {
    let dock = dock_layer(&fixtures::dock_workspace_model(), viewport, look, false);
    let left = dock.rect[2] + WM_GAP;
    let top = WM_GAP;
    let area_w = (viewport.0 - left - WM_GAP).max(0.0);
    let area_h = (viewport.1 - top - WM_GAP).max(0.0);
    let col_w = ((area_w - WM_GAP) * 0.5).max(0.0);
    let half_h = ((area_h - WM_GAP) * 0.5).max(0.0);
    let right = left + col_w + WM_GAP;
    let rects = [
        [left, top, col_w, area_h],
        [right, top, col_w, half_h],
        [right, top + half_h + WM_GAP, col_w, half_h],
    ];
    let mut layers = vec![dock];
    for (fixture, rect) in fixtures::window_fixtures().into_iter().zip(rects) {
        let bar = build_title_bar(&fixture.title_bar, rect[2], &look.theme);
        layers.push(GalleryLayer {
            name: format!("titlebar:{}", fixture.title_bar.window_id),
            rect: [rect[0], rect[1], bar.size.0, bar.size.1],
            draw_list: bar,
            main: true,
            window: Some(GalleryWindow {
                id: fixture.title_bar.window_id,
                rect,
                focused: fixture.title_bar.focused,
                urgent: fixture.title_bar.urgent,
                body: fixture.body,
            }),
        });
    }
    layers
}

/// The largest rect of `layer` that does not cover it: a modal's card, behind which only the
/// scrim is larger. The layer's own rect when there is none.
fn card_rect(layer: &GalleryLayer) -> [f32; 4] {
    let [lx, ly, lw, lh] = layer.rect;
    layer
        .draw_list
        .rects
        .iter()
        .map(|r| r.rect)
        .filter(|r| r[2] < lw - 1.0 || r[3] < lh - 1.0)
        .max_by(|a, b| (a[2] * a[3]).total_cmp(&(b[2] * b[3])))
        .map_or(layer.rect, |r| [lx + r[0], ly + r[1], r[2], r[3]])
}

/// The smallest rect holding every main layer of `layers`, a window's with its body.
fn main_bounds(layers: &[GalleryLayer], scrimmed: bool) -> [f32; 4] {
    let mut bounds: Option<[f32; 4]> = None;
    for layer in layers.iter().filter(|l| l.main) {
        let r = match &layer.window {
            Some(window) => window.rect,
            None if scrimmed => card_rect(layer),
            None => layer.rect,
        };
        bounds = Some(bounds.map_or(r, |b| {
            let x0 = b[0].min(r[0]);
            let y0 = b[1].min(r[1]);
            let x1 = (b[0] + b[2]).max(r[0] + r[2]);
            let y1 = (b[1] + b[3]).max(r[1] + r[3]);
            [x0, y0, x1 - x0, y1 - y0]
        }));
    }
    bounds.unwrap_or([0.0; 4])
}

/// `rect` grown by `margin` on every side, inside the viewport.
fn grown(rect: [f32; 4], margin: f32, viewport: (f32, f32)) -> [f32; 4] {
    let x0 = (rect[0] - margin).max(0.0);
    let y0 = (rect[1] - margin).max(0.0);
    let x1 = (rect[0] + rect[2] + margin).min(viewport.0);
    let y1 = (rect[1] + rect[3] + margin).min(viewport.1);
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// Whether `scene` is the dock alone.
fn frame_is_the_dock(scene: GalleryScene) -> bool {
    matches!(
        scene,
        GalleryScene::DockWorkspace | GalleryScene::DockWorkspaceHover | GalleryScene::DockApps
    )
}

/// Build `scene` for a `viewport` of logical pixels, painted with `look`.
#[must_use]
pub fn build_scene(scene: GalleryScene, viewport: (f32, f32), look: &GalleryLook) -> GalleryFrame {
    let theme = &look.theme;
    let (layers, scrimmed) = match scene {
        GalleryScene::DockWorkspace => (
            vec![dock_layer(
                &fixtures::dock_workspace_model(),
                viewport,
                look,
                true,
            )],
            false,
        ),
        GalleryScene::DockWorkspaceHover => (
            vec![dock_layer(
                &fixtures::dock_workspace_hover_model(),
                viewport,
                look,
                true,
            )],
            false,
        ),
        GalleryScene::DockApps => (
            vec![dock_layer(
                &fixtures::dock_apps_model(),
                viewport,
                look,
                true,
            )],
            false,
        ),
        GalleryScene::PaletteBrowse => (
            palette_layers(&fixtures::palette_browse_model(), viewport, look),
            true,
        ),
        GalleryScene::PaletteSearch => (
            palette_layers(&fixtures::palette_search_model(), viewport, look),
            true,
        ),
        GalleryScene::PaletteRename => (
            palette_layers(&fixtures::palette_rename_model(), viewport, look),
            true,
        ),
        GalleryScene::SpawnAgent => {
            let modal = build_spawn_modal(&fixtures::spawn_agent_model(), viewport, theme);
            (
                vec![
                    dock_layer(&fixtures::dock_workspace_model(), viewport, look, false),
                    overlay_layer("spawn-modal", viewport, modal),
                ],
                true,
            )
        }
        GalleryScene::ContextMenu => (context_menu_layers(viewport, look), false),
        GalleryScene::TitleBars => (title_bar_layers(viewport, look), false),
    };
    // A dock is flush with the viewport's edges, so only what floats gets a margin.
    let margin = if frame_is_the_dock(scene) { 0.0 } else { 12.0 };
    let crop = grown(main_bounds(&layers, scrimmed), margin, viewport);
    GalleryFrame {
        scene,
        viewport,
        clear_color: look.clear_color,
        terminal_bg: look.terminal_bg,
        terminal_fg: look.terminal_fg,
        char_aspect: theme.effective_char_aspect(),
        layers,
        crop,
    }
}

/// A hit box in viewport coordinates.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HitElement {
    pub id: String,
    pub rect: [f32; 4],
}

/// A text run in viewport coordinates.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TextElement {
    pub text: String,
    pub pos: [f32; 2],
    pub font_px: f32,
    /// `#rrggbb`, or `#rrggbbaa` when not opaque.
    pub color: String,
    pub max_width: Option<f32>,
    /// The scroll viewport the run is clipped to, when it is in one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip: Option<[f32; 4]>,
}

/// A drawn rect (a card, a pill, a rail, a caret) in viewport coordinates.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BoxElement {
    pub rect: [f32; 4],
    /// `#rrggbb`, or `#rrggbbaa` when not opaque.
    pub fill: String,
    /// The scroll viewport the rect is clipped to, when it is in one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip: Option<[f32; 4]>,
}

/// One layer's elements.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LayerReport {
    pub name: String,
    pub rect: [f32; 4],
    pub main: bool,
    /// Every rect the layer draws, in paint order, its clipped ones last.
    pub boxes: Vec<BoxElement>,
    pub hit_boxes: Vec<HitElement>,
    pub texts: Vec<TextElement>,
}

impl LayerReport {
    /// The smallest drawn rect that holds the point `at`.
    #[must_use]
    pub fn box_at(&self, at: [f32; 2]) -> Option<&BoxElement> {
        self.boxes
            .iter()
            .filter(|b| {
                let [x, y, w, h] = b.rect;
                at[0] >= x && at[0] <= x + w && at[1] >= y && at[1] <= y + h
            })
            .min_by(|a, b| (a.rect[2] * a.rect[3]).total_cmp(&(b.rect[2] * b.rect[3])))
    }
}

/// One audit finding, with the layer it is in.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditFinding {
    pub layer: String,
    pub kind: String,
    pub target: String,
    pub detail: String,
    /// The text run a `text:<n>` target names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The offending rect, in the layer's own coordinates as the audit reports it.
    pub rect: [f32; 4],
}

/// The text of the run an audit target names (`text:<n>` or `clip:<c>/text:<n>`).
fn target_text(dl: &UiDrawList, target: &str) -> Option<String> {
    let index = |s: &str, prefix: &str| s.strip_prefix(prefix)?.parse::<usize>().ok();
    let texts = match target.split_once('/') {
        Some((clip, rest)) => (&dl.clips.get(index(clip, "clip:")?)?.texts, rest),
        None => (&dl.texts, target),
    };
    Some(texts.0.get(index(texts.1, "text:")?)?.text.clone())
}

/// A frame's audit: how many findings of each kind, and each of them.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AuditSummary {
    pub total: usize,
    pub by_kind: BTreeMap<String, usize>,
    pub findings: Vec<AuditFinding>,
}

/// A frame's audit and elements.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SceneReport {
    pub scene: String,
    pub viewport: [f32; 2],
    pub crop: [f32; 4],
    pub audit: AuditSummary,
    pub layers: Vec<LayerReport>,
}

impl SceneReport {
    /// Where the hit box `id` of the layer named `layer` is in the viewport.
    #[must_use]
    pub fn hit_rect(&self, layer: &str, id: &str) -> Option<[f32; 4]> {
        self.layers
            .iter()
            .find(|l| l.name == layer)?
            .hit_boxes
            .iter()
            .find(|hb| hb.id == id)
            .map(|hb| hb.rect)
    }
}

fn text_element(t: &UiText, origin: [f32; 2], clip: Option<[f32; 4]>) -> TextElement {
    TextElement {
        text: t.text.clone(),
        pos: [origin[0] + t.pos[0], origin[1] + t.pos[1]],
        font_px: t.font_px,
        color: Color(t.color).to_hex(),
        max_width: t.max_width,
        clip: clip.map(|c| [origin[0] + c[0], origin[1] + c[1], c[2], c[3]]),
    }
}

fn box_element(r: &UiRect, origin: [f32; 2], clip: Option<[f32; 4]>) -> BoxElement {
    BoxElement {
        rect: [
            origin[0] + r.rect[0],
            origin[1] + r.rect[1],
            r.rect[2],
            r.rect[3],
        ],
        fill: Color(r.fill).to_hex(),
        clip: clip.map(|c| [origin[0] + c[0], origin[1] + c[1], c[2], c[3]]),
    }
}

fn layer_report(layer: &GalleryLayer) -> LayerReport {
    let dl = &layer.draw_list;
    let origin = [layer.rect[0], layer.rect[1]];
    let mut boxes: Vec<BoxElement> = dl
        .rects
        .iter()
        .map(|r| box_element(r, origin, None))
        .collect();
    for clip in &dl.clips {
        boxes.extend(
            clip.rects
                .iter()
                .map(|r| box_element(r, origin, Some(clip.rect))),
        );
    }
    let mut texts: Vec<TextElement> = dl
        .texts
        .iter()
        .map(|t| text_element(t, origin, None))
        .collect();
    for clip in &dl.clips {
        texts.extend(
            clip.texts
                .iter()
                .map(|t| text_element(t, origin, Some(clip.rect))),
        );
    }
    LayerReport {
        name: layer.name.clone(),
        rect: layer.rect,
        main: layer.main,
        boxes,
        hit_boxes: dl
            .hit_boxes
            .iter()
            .map(|hb| HitElement {
                id: hb.id.clone(),
                rect: [
                    origin[0] + hb.rect[0],
                    origin[1] + hb.rect[1],
                    hb.rect[2],
                    hb.rect[3],
                ],
            })
            .collect(),
        texts,
    }
}

/// Audit every layer of `frame` with `cfg`, measuring text as the frame was built to.
#[must_use]
pub fn audit(frame: &GalleryFrame, cfg: &AuditConfig) -> AuditSummary {
    let cfg = &AuditConfig {
        char_aspect: frame.char_aspect,
        ..*cfg
    };
    let mut summary = AuditSummary::default();
    let mut warnings: Vec<AuditWarning> = Vec::new();
    for layer in &frame.layers {
        warnings.clear();
        audit_draw_list(&layer.draw_list, cfg, &mut warnings);
        for w in &warnings {
            *summary.by_kind.entry(w.kind.slug().to_owned()).or_default() += 1;
            summary.findings.push(AuditFinding {
                layer: layer.name.clone(),
                kind: w.kind.slug().to_owned(),
                target: w.target.clone(),
                detail: w.detail.clone(),
                text: target_text(&layer.draw_list, &w.target),
                rect: w.rect,
            });
        }
    }
    summary.total = summary.findings.len();
    summary
}

/// `frame`'s audit under `cfg`, and every hit box and text run in viewport coordinates.
#[must_use]
pub fn report(frame: &GalleryFrame, cfg: &AuditConfig) -> SceneReport {
    SceneReport {
        scene: frame.scene.name().to_owned(),
        viewport: [frame.viewport.0, frame.viewport.1],
        crop: frame.crop,
        audit: audit(frame, cfg),
        layers: frame.layers.iter().map(layer_report).collect(),
    }
}

#[cfg(test)]
mod rows_tests;
#[cfg(test)]
mod tests;
