//! The element table: what is on an output that a pointer can act on, in the output's logical
//! pixels. It is read off the frame's own draw lists (every HUD layer, modal ones included, and
//! the title bars of the windows drawn), so it lists what the frame shows and nothing else.
//!
//! `stagectl elements` prints it, `stagectl tree` carries the same rects and labels on each
//! layer's hit boxes, and synthetic input (`app/input/inject.rs`) resolves an element id against
//! it. Nothing here acts: finding the element at a point follows the order pointer routing uses
//! (HUD layers topmost first, then windows by ray), and says so.

use std::sync::Arc;

use glam::{Vec2, Vec3};
use glyph_compose::StageCamera;
use glyph_ui::{UiDrawList, UiHitBox};
use glyph_wm::{LayerSurfaceId, OutputId, WindowId};
use serde::Serialize;

use super::render::{BuiltHudLayer, PreparedWindow};
use super::StageApp;
use crate::input::{HoverOwner, HudHitRegion};

/// Longest label an element carries, in characters.
const MAX_LABEL_CHARS: usize = 80;

/// Where to try an element, as fractions of its rect: the centre first, then toward the edges
/// (a nested button may cover the centre of the row it is on).
const SAMPLE_POINTS: [(f32, f32); 13] = [
    (0.5, 0.5),
    (0.25, 0.5),
    (0.75, 0.5),
    (0.5, 0.25),
    (0.5, 0.75),
    (0.25, 0.25),
    (0.75, 0.25),
    (0.25, 0.75),
    (0.75, 0.75),
    (0.1, 0.5),
    (0.9, 0.5),
    (0.5, 0.1),
    (0.5, 0.9),
];

/// One window's title bar as the newest frame drew it.
#[derive(Clone, Debug)]
pub(super) struct FrameTitleBar {
    pub(super) window: WindowId,
    pub(super) draw_list: Arc<UiDrawList>,
}

/// One thing a pointer can act on.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct UiElement {
    pub(super) output: u64,
    /// What the element is part of: `dock`, `minimap`, `palette`, `settings`, `guide`,
    /// `viewer`, `spawn_modal`, `context_menu`, `perf_hud`, `empty_cue`, `template`, `live`,
    /// `hud`, `titlebar`, or `window` (a window's body, under a point only).
    pub(super) layer: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) layer_id: Option<u64>,
    /// The window a `titlebar` or `window` element belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) window: Option<u64>,
    /// The hit box id; absent under a point that is on a layer or window but on no hit box.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
    /// `[x, y, width, height]` in the output's logical pixels.
    pub(super) rect: [f32; 4],
    /// The text drawn inside the rect, outside any smaller hit box.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) label: Option<String>,
}

impl UiElement {
    /// Whether `other` is this element: same layer, window and id (rects may differ by a frame).
    fn same_as(&self, other: &Self) -> bool {
        self.layer == other.layer
            && self.layer_id == other.layer_id
            && self.window == other.window
            && self.id == other.id
    }

    /// `layer id` for messages.
    pub(super) fn name(&self) -> String {
        match (&self.id, self.window) {
            (Some(id), _) => format!("{} {id}", self.layer),
            (None, Some(w)) => format!("{} of window {w}", self.layer),
            (None, None) => self.layer.to_owned(),
        }
    }
}

fn rect_contains(rect: [f32; 4], x: f32, y: f32) -> bool {
    x >= rect[0] && x <= rect[0] + rect[2] && y >= rect[1] && y <= rect[1] + rect[3]
}

/// The label of each hit box of `dl`, by index: every visible text run goes to the smallest hit
/// box that holds its anchor, so a row's label is its own text and not that of the list it is
/// in. Runs are joined in draw order, whitespace collapsed, cut at [`MAX_LABEL_CHARS`].
pub(super) fn hit_box_labels(dl: &UiDrawList) -> Vec<Option<String>> {
    let runs = dl.texts.iter().map(|t| (t, None)).chain(
        dl.clips
            .iter()
            .flat_map(|c| c.texts.iter().map(move |t| (t, Some(c.rect)))),
    );
    let mut parts: Vec<Vec<&str>> = vec![Vec::new(); dl.hit_boxes.len()];
    for (t, clip) in runs {
        let [x, y] = t.pos;
        if clip.is_some_and(|c| !rect_contains(c, x, y)) {
            continue;
        }
        let owner = dl
            .hit_boxes
            .iter()
            .enumerate()
            .filter(|(_, hb)| rect_contains(hb.rect, x, y))
            .min_by(|(_, a), (_, b)| (a.rect[2] * a.rect[3]).total_cmp(&(b.rect[2] * b.rect[3])));
        if let Some((idx, _)) = owner {
            parts[idx].push(t.text.as_str());
        }
    }
    parts
        .into_iter()
        .map(|runs| {
            let joined = runs
                .iter()
                .flat_map(|r| r.split_whitespace())
                .collect::<Vec<_>>()
                .join(" ");
            if joined.is_empty() {
                None
            } else if joined.chars().count() > MAX_LABEL_CHARS {
                let cut: String = joined.chars().take(MAX_LABEL_CHARS - 1).collect();
                Some(format!("{cut}…"))
            } else {
                Some(joined)
            }
        })
        .collect()
}

/// A window's title bar on screen: where a title-bar-local point lands in the output.
struct TitleBarProjection {
    view_proj: glam::Mat4,
    viewport: (f32, f32),
    pose: glyph_wm::Transform3D,
}

impl TitleBarProjection {
    /// Title-bar-local `(x, y)` (top-left origin, +Y down) in the output's logical pixels;
    /// `None` behind the camera.
    fn point(&self, x: f32, y: f32) -> Option<Vec2> {
        let world = self.pose.transform_point(Vec3::new(x, -y, 0.0));
        let clip = self.view_proj * world.extend(1.0);
        if clip.w <= 1e-6 {
            return None;
        }
        let ndc = clip.truncate() / clip.w;
        Some(Vec2::new(
            (ndc.x * 0.5 + 0.5) * self.viewport.0,
            (0.5 - ndc.y * 0.5) * self.viewport.1,
        ))
    }

    /// The bounding box of a title-bar-local rect on screen.
    fn rect(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        let [x, y, w, h] = rect;
        let corners = [
            self.point(x, y)?,
            self.point(x + w, y)?,
            self.point(x, y + h)?,
            self.point(x + w, y + h)?,
        ];
        let min = corners.iter().fold(Vec2::INFINITY, |a, c| a.min(*c));
        let max = corners.iter().fold(Vec2::NEG_INFINITY, |a, c| a.max(*c));
        Some([min.x, min.y, max.x - min.x, max.y - min.y])
    }
}

/// How much of the output a layer takes a left press on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Takes {
    /// Every point of the output: the layer is modal while it is open.
    Output,
    /// Every point of its rect.
    Rect,
    /// Its card (the first rect it draws) and its hit boxes: the layer spans the output but
    /// draws one card on it.
    Card,
    /// Its hit boxes alone.
    HitBoxes,
}

/// Where button routing offers a left press to a layer of this kind when nothing holds a
/// capture, and how much of the output the layer takes: `route_button`'s order
/// (`app/input/route.rs`) written as a table. A lower rank is offered the press first; among
/// layers of one rank the one drawn last is. Cards a guest or a template draws and the perf HUD
/// are in it although they are kept out of the WM's `hit_regions`: routing reaches them through
/// its own stages (`Template`, `PerfHud`), ahead of the dock, by `live_hud_hit` (anywhere on a
/// guest's card), `template_hit` (on a template's hit boxes) and `perf_hud_hit` (on the card).
fn routing_of(kind: &str) -> (u8, Takes) {
    match kind {
        "palette" => (0, Takes::Output),
        "context_menu" => (1, Takes::Output),
        "spawn_modal" => (2, Takes::Output),
        "viewer" => (3, Takes::Rect),
        "guide" => (4, Takes::Rect),
        "settings" => (5, Takes::Rect),
        "live" => (6, Takes::Rect),
        // A template card takes a press on the hit boxes its nodes declare and nowhere else.
        "template" => (7, Takes::HitBoxes),
        "perf_hud" => (8, Takes::Card),
        "dock" => (9, Takes::Rect),
        "empty_cue" => (10, Takes::HitBoxes),
        // The minimap and any other WM layer: the pointer router's, topmost first.
        _ => (11, Takes::Rect),
    }
}

impl StageApp {
    /// Keep what the frame just built for hit-testing and the element table: the HUD layers
    /// pointer routing reads (`hit_regions`), every layer in draw order, and the title bars.
    pub(super) fn store_frame_tables(
        &mut self,
        output_id: OutputId,
        prepared: &[PreparedWindow],
        built_huds: &[BuiltHudLayer],
    ) {
        // Modal overlays, `perf_hud_layer`, live `UiTemplate` layers and sandboxed live guest
        // HUD cards stay out of the WM `hit_regions`, so a click on a guest card can never
        // reach `parse_hud_hit_action` (e.g. a guest emitting `close:7`).
        let region = |(layer_id, rect, dl): &BuiltHudLayer| HudHitRegion {
            layer_id: *layer_id,
            rect: *rect,
            draw_list: Arc::clone(dl),
        };
        let hit_regions: Vec<HudHitRegion> = built_huds
            .iter()
            .filter(|(layer_id, _, _)| self.is_wm_hud_hit_layer(*layer_id))
            .map(region)
            .collect();
        let frame_layers: Vec<HudHitRegion> = built_huds.iter().map(region).collect();
        let frame_title_bars: Vec<FrameTitleBar> = prepared
            .iter()
            .filter(|pw| !pw.fullscreen)
            .map(|pw| FrameTitleBar {
                window: pw.id,
                draw_list: Arc::clone(&pw.title_bar),
            })
            .collect();
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.hit_regions = hit_regions;
            out.frame_layers = frame_layers;
            out.frame_title_bars = frame_title_bars;
        }
    }

    /// Rebuild `output_id`'s tables from the state as it is now, without waiting for the next
    /// frame and without running a frame: for synthetic pointer input alone, which must act on
    /// what a command a moment ago put on screen. `ListElements` and `tree` never call this;
    /// they read what the last frame stored.
    ///
    /// It is not the presentation forward pass. No live guest hook runs (`arrange`, `world`,
    /// `hud`), no frame time is taken (`live_last_arrange`, the world field's dt), and no
    /// live or plugin event is flushed. What a guest drew last frame stays as it was: its HUD
    /// cards are carried over from the stored tables, in their place in the draw order. What
    /// does run is Stage's own drawing of its chrome, as every frame runs it: the title bars
    /// (`prepare_base_windows`) and the HUD layers (`build_hud_for_output`), with the caches
    /// those keep (title bars, the dock's and minimap's draw lists and scroll bounds, the
    /// palette's layout, the perf HUD and template cards, the empty-viewport cue) and, when a
    /// dev UI plugin is loaded, that plugin's draw functions.
    pub(super) fn rebuild_frame_tables_without_guests(&mut self, output_id: OutputId) {
        if !self.wm.outputs.contains_key(&output_id) {
            return;
        }
        let prepared = self.prepare_base_windows(output_id);
        // `build_hud_for_output` without a guest snapshot draws no guest card and forgets the
        // ones it had: keep them, and the tick they asked for.
        let live_cards = self
            .outputs
            .get(&output_id)
            .map(|o| o.live_hud_cards.clone())
            .unwrap_or_default();
        let wants_tick = self.live_hud_wants_tick;
        let mut built_huds = self.build_hud_for_output(output_id, None);
        self.live_hud_wants_tick = wants_tick;
        // Guest cards are drawn after template cards and under every window Stage floats.
        let above = [
            self.settings_layer,
            self.guide_layer,
            self.viewer_layer,
            self.spawn_modal_layer,
            self.palette_layer,
            self.context_menu_layer,
        ];
        let at = built_huds
            .iter()
            .position(|(id, _, _)| above.contains(id))
            .unwrap_or(built_huds.len());
        built_huds.splice(
            at..at,
            live_cards
                .iter()
                .map(|c| (c.layer_id, c.rect, Arc::clone(&c.draw_list))),
        );
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.live_hud_cards = live_cards;
        }
        self.store_frame_tables(output_id, &prepared, &built_huds);
    }

    /// `output_id`'s stored layers in the order button routing offers them a press
    /// ([`routing_of`]), each with its kind and what it takes.
    fn layers_in_routing_order(
        &self,
        output_id: OutputId,
    ) -> Vec<(&HudHitRegion, &'static str, Takes)> {
        let Some(out) = self.outputs.get(&output_id) else {
            return Vec::new();
        };
        let mut layers: Vec<(u8, &HudHitRegion, &'static str, Takes)> = out
            .frame_layers
            .iter()
            .rev()
            .map(|layer| {
                let kind = self.layer_kind(output_id, layer.layer_id);
                let (rank, takes) = routing_of(kind);
                (rank, layer, kind, takes)
            })
            .collect();
        // Stable: layers of one rank stay topmost first.
        layers.sort_by_key(|(rank, ..)| *rank);
        layers
            .into_iter()
            .map(|(_, layer, kind, takes)| (layer, kind, takes))
            .collect()
    }

    /// The name of the layer `layer_id` on `output_id`, as `elements` and `tree` report it.
    pub(super) fn layer_kind(&self, output_id: OutputId, layer_id: LayerSurfaceId) -> &'static str {
        let hud = self.outputs.get(&output_id).map(|o| o.hud);
        if hud.is_some_and(|ids| ids.dock == layer_id) {
            "dock"
        } else if hud.is_some_and(|ids| ids.minimap == layer_id) {
            "minimap"
        } else if layer_id == self.palette_layer {
            "palette"
        } else if layer_id == self.settings_layer {
            "settings"
        } else if layer_id == self.guide_layer {
            "guide"
        } else if layer_id == self.viewer_layer {
            "viewer"
        } else if layer_id == self.spawn_modal_layer {
            "spawn_modal"
        } else if layer_id == self.context_menu_layer {
            "context_menu"
        } else if layer_id == self.perf_hud_layer {
            "perf_hud"
        } else if layer_id == self.empty_viewport_layer {
            "empty_cue"
        } else if Self::is_live_hud_layer(layer_id) {
            "live"
        } else if self.templates.values().any(|(lid, _)| *lid == layer_id) {
            "template"
        } else {
            "hud"
        }
    }

    /// `output_id`'s viewport and camera, when it has a screen (or a test camera).
    pub(in crate::app) fn output_view(
        &self,
        output_id: OutputId,
    ) -> Option<((f32, f32), StageCamera)> {
        if let Some(screen) = self.screens.get(output_id) {
            return Some((screen.logical_size, screen.camera));
        }
        #[cfg(test)]
        if let Some((camera, _)) = self.screens.test_camera(output_id) {
            let size = self.wm.outputs.get(&output_id)?.logical_size;
            return Some((size, camera));
        }
        None
    }

    fn title_bar_projection(
        &self,
        output_id: OutputId,
        window: WindowId,
    ) -> Option<TitleBarProjection> {
        let (viewport, camera) = self.output_view(output_id)?;
        let win = self.wm.windows.get(&window)?;
        Some(TitleBarProjection {
            view_proj: camera.view_proj(viewport),
            viewport,
            pose: win.pose,
        })
    }

    /// The hit box `hb` of a HUD layer as an element.
    fn hud_element(
        &self,
        output_id: OutputId,
        layer: &HudHitRegion,
        hb: &UiHitBox,
        label: Option<String>,
    ) -> UiElement {
        UiElement {
            output: output_id.0,
            layer: self.layer_kind(output_id, layer.layer_id),
            layer_id: Some(layer.layer_id.0),
            window: None,
            id: Some(hb.id.clone()),
            rect: [
                layer.rect.x + hb.rect[0],
                layer.rect.y + hb.rect[1],
                hb.rect[2],
                hb.rect[3],
            ],
            label,
        }
    }

    /// The elements of one HUD layer, topmost first.
    fn layer_elements(&self, output_id: OutputId, layer: &HudHitRegion) -> Vec<UiElement> {
        let labels = hit_box_labels(&layer.draw_list);
        layer
            .draw_list
            .hit_boxes
            .iter()
            .zip(labels)
            .rev()
            .map(|(hb, label)| self.hud_element(output_id, layer, hb, label))
            .collect()
    }

    /// The elements of one title bar, topmost first; none when it cannot be placed on screen.
    fn title_bar_elements(&self, output_id: OutputId, bar: &FrameTitleBar) -> Vec<UiElement> {
        let Some(proj) = self.title_bar_projection(output_id, bar.window) else {
            return Vec::new();
        };
        let labels = hit_box_labels(&bar.draw_list);
        bar.draw_list
            .hit_boxes
            .iter()
            .zip(labels)
            .rev()
            .filter_map(|(hb, label)| title_bar_element(output_id, bar.window, &proj, hb, label))
            .collect()
    }

    /// Every element of `output_id`'s newest frame, topmost first: HUD layers from the top
    /// down, then title bars.
    pub(super) fn elements_of(&self, output_id: OutputId) -> Vec<UiElement> {
        let Some(out) = self.outputs.get(&output_id) else {
            return Vec::new();
        };
        let mut elements = Vec::new();
        for (layer, ..) in self.layers_in_routing_order(output_id) {
            elements.extend(self.layer_elements(output_id, layer));
        }
        for bar in out.frame_title_bars.iter().rev() {
            elements.extend(self.title_bar_elements(output_id, bar));
        }
        elements
    }

    /// The hit boxes of the layer `layer_id` on `output_id`, as `tree` reports them: the
    /// layer-local `rect`, `abs_rect` in the output's logical pixels, and the `label`.
    pub(super) fn layer_hit_boxes_json(
        &self,
        output_id: OutputId,
        layer_id: LayerSurfaceId,
    ) -> Vec<serde_json::Value> {
        let Some(layer) = self
            .outputs
            .get(&output_id)
            .and_then(|o| o.frame_layers.iter().find(|l| l.layer_id == layer_id))
        else {
            return Vec::new();
        };
        hit_boxes_json(&layer.draw_list, |r| {
            Some([layer.rect.x + r[0], layer.rect.y + r[1], r[2], r[3]])
        })
    }

    /// The hit boxes of `window`'s title bar, as `tree` reports them; none for a window the
    /// newest frame of its output did not draw.
    pub(super) fn title_bar_hit_boxes_json(&self, window: WindowId) -> Vec<serde_json::Value> {
        let Some((output_id, bar)) = self.outputs.iter().find_map(|(id, o)| {
            o.frame_title_bars
                .iter()
                .find(|b| b.window == window)
                .map(|b| (*id, b))
        }) else {
            return Vec::new();
        };
        let proj = self.title_bar_projection(output_id, window);
        hit_boxes_json(&bar.draw_list, |r| proj.as_ref()?.rect(r))
    }

    /// What a left press at `pt` on `output_id` lands on, by the stored tables: the first
    /// layer in routing's order ([`routing_of`]) that takes the point, with the hit box if
    /// `pt` is on one, else the title bar or window the camera's ray meets.
    ///
    /// This is a reading of the tables in routing's order, not a run of routing. It agrees
    /// with it for a plain left press with nothing captured. It does not know what routing
    /// decides from state outside the tables: a capture in progress (a drag, a dock resize, a
    /// press an overlay took, whose release goes to the capturer), a right press (the context
    /// menu opening on a title bar or a terminal), held modifiers (`Alt` orbit, the WM chord's
    /// move and resize, a `Ctrl` click on a terminal link), the resize border around a window
    /// (a press there starts a resize and reads here as the window), and whether the dock or a
    /// floating window declines a press inside its rect.
    pub(super) fn element_at(&self, output_id: OutputId, pt: Vec2) -> Option<UiElement> {
        for (layer, kind, takes) in self.layers_in_routing_order(output_id) {
            let inside = layer.rect.contains(pt);
            let local = (pt.x - layer.rect.x, pt.y - layer.rect.y);
            let hit = inside
                .then(|| {
                    layer
                        .draw_list
                        .hit_boxes
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, hb)| rect_contains(hb.rect, local.0, local.1))
                })
                .flatten();
            if let Some((idx, hb)) = hit {
                let label = hit_box_labels(&layer.draw_list).swap_remove(idx);
                return Some(self.hud_element(output_id, layer, hb, label));
            }
            let takes_it = match takes {
                Takes::Output => true,
                Takes::Rect => inside,
                Takes::Card => {
                    inside
                        && layer
                            .draw_list
                            .rects
                            .first()
                            .is_some_and(|card| rect_contains(card.rect, local.0, local.1))
                }
                Takes::HitBoxes => false,
            };
            if takes_it {
                return Some(UiElement {
                    output: output_id.0,
                    layer: kind,
                    layer_id: Some(layer.layer_id.0),
                    window: None,
                    id: None,
                    rect: [
                        layer.rect.x,
                        layer.rect.y,
                        layer.rect.width,
                        layer.rect.height,
                    ],
                    label: None,
                });
            }
        }
        self.window_element_at(output_id, pt)
    }

    /// The title bar element or window body the camera's ray through `pt` meets.
    fn window_element_at(&self, output_id: OutputId, pt: Vec2) -> Option<UiElement> {
        let (viewport, camera) = self.output_view(output_id)?;
        let popups = self.active_popup_hit_regions(output_id);
        let (owner, _, local) = crate::input::resolve_hit(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            &[],
            &popups,
            self.live_config.theme.titlebar_height,
        );
        match owner? {
            HoverOwner::WindowTitleBar(window) => {
                let bare = UiElement {
                    output: output_id.0,
                    layer: "titlebar",
                    layer_id: None,
                    window: Some(window.0),
                    id: None,
                    rect: [pt.x, pt.y, 0.0, 0.0],
                    label: None,
                };
                let on_box = || {
                    let bar = self
                        .outputs
                        .get(&output_id)?
                        .frame_title_bars
                        .iter()
                        .find(|b| b.window == window)?;
                    let local = local?;
                    let (idx, hb) = bar
                        .draw_list
                        .hit_boxes
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, hb)| rect_contains(hb.rect, local.x, local.y))?;
                    let proj = self.title_bar_projection(output_id, window)?;
                    let label = hit_box_labels(&bar.draw_list).swap_remove(idx);
                    title_bar_element(output_id, window, &proj, hb, label)
                };
                Some(on_box().unwrap_or(bare))
            }
            HoverOwner::WindowSurface(window, _) => Some(UiElement {
                output: output_id.0,
                layer: "window",
                layer_id: None,
                window: Some(window.0),
                id: None,
                rect: [pt.x, pt.y, 0.0, 0.0],
                label: self.wm.windows.get(&window).map(|w| w.title.clone()),
            }),
            HoverOwner::HudLayer(_) => None,
        }
    }

    /// A point of `output_id` that is on the element `id`, with the element: the first of
    /// [`SAMPLE_POINTS`] where the element is what [`Self::element_at`] finds, for the topmost
    /// element of that id that has one. The error says whether there is no such element or
    /// what covers it.
    pub(super) fn point_on_element(
        &self,
        output_id: OutputId,
        id: &str,
    ) -> Result<(Vec2, UiElement), String> {
        let Some(out) = self.outputs.get(&output_id) else {
            return Err(format!("no output {}", output_id.0));
        };
        let mut covered_by: Option<(UiElement, Vec2, Option<UiElement>)> = None;
        let mut try_at = |wanted: &UiElement, pt: Vec2| -> bool {
            let found = self.element_at(output_id, pt);
            if found.as_ref().is_some_and(|f| f.same_as(wanted)) {
                return true;
            }
            if covered_by.is_none() {
                covered_by = Some((wanted.clone(), pt, found));
            }
            false
        };
        // HUD layers, in the order routing offers them a press.
        for (layer, ..) in self.layers_in_routing_order(output_id) {
            let labels = hit_box_labels(&layer.draw_list);
            for (hb, label) in layer.draw_list.hit_boxes.iter().zip(labels).rev() {
                if hb.id != id {
                    continue;
                }
                let wanted = self.hud_element(output_id, layer, hb, label);
                for (fx, fy) in SAMPLE_POINTS {
                    let pt = Vec2::new(
                        wanted.rect[0] + wanted.rect[2] * fx,
                        wanted.rect[1] + wanted.rect[3] * fy,
                    );
                    if try_at(&wanted, pt) {
                        return Ok((pt, wanted));
                    }
                }
            }
        }
        // Title bars.
        for bar in out.frame_title_bars.iter().rev() {
            let Some(proj) = self.title_bar_projection(output_id, bar.window) else {
                continue;
            };
            let labels = hit_box_labels(&bar.draw_list);
            for (hb, label) in bar.draw_list.hit_boxes.iter().zip(labels).rev() {
                if hb.id != id {
                    continue;
                }
                let Some(wanted) = title_bar_element(output_id, bar.window, &proj, hb, label)
                else {
                    continue;
                };
                for (fx, fy) in SAMPLE_POINTS {
                    let local = (hb.rect[0] + hb.rect[2] * fx, hb.rect[1] + hb.rect[3] * fy);
                    let Some(pt) = proj.point(local.0, local.1) else {
                        continue;
                    };
                    if try_at(&wanted, pt) {
                        return Ok((pt, wanted));
                    }
                }
            }
        }
        Err(match covered_by {
            Some((wanted, pt, found)) => format!(
                "element '{}' is covered at {:.0},{:.0} by {}",
                wanted.name(),
                pt.x,
                pt.y,
                found.map_or_else(|| "nothing that takes the pointer".to_owned(), |f| f.name()),
            ),
            None => format!(
                "no element '{id}' on output {} (`stagectl elements` lists them)",
                output_id.0
            ),
        })
    }

    /// The reply to `ListElements`: the layers and elements of one output or of all, as the
    /// last frame drawn there stored them. It reads and changes nothing: no table is rebuilt
    /// and no frame runs, so on an output with a frame still to draw (`frame_pending`) the
    /// table is that much behind Stage's state.
    pub(super) fn elements_reply(
        &self,
        output_id: Option<OutputId>,
    ) -> Result<serde_json::Value, String> {
        let mut ids: Vec<OutputId> = match output_id {
            Some(id) if self.wm.outputs.contains_key(&id) => vec![id],
            Some(id) => return Err(format!("no output {}", id.0)),
            None => self.wm.outputs.keys().copied().collect(),
        };
        ids.sort_by_key(|id| id.0);
        let mut outputs = Vec::with_capacity(ids.len());
        let mut layers = Vec::new();
        let mut elements = Vec::new();
        for id in ids {
            let size = self.wm.outputs.get(&id).map(|o| o.logical_size);
            outputs.push(serde_json::json!({
                "id": id.0,
                "logical_size": size.map(|s| [s.0, s.1]),
                "pointer": self.pointer_position(id).map(|p| [p.x, p.y]),
                "frame_pending": self.screens.needs_redraw(id),
            }));
            for (layer, kind, _) in self.layers_in_routing_order(id) {
                layers.push(serde_json::json!({
                    "output": id.0,
                    "layer": kind,
                    "layer_id": layer.layer_id.0,
                    "rect": [layer.rect.x, layer.rect.y, layer.rect.width, layer.rect.height],
                    "elements": layer.draw_list.hit_boxes.len(),
                }));
            }
            elements.extend(self.elements_of(id));
        }
        Ok(serde_json::json!({
            "outputs": outputs,
            "layers": layers,
            "elements": elements,
        }))
    }
}

/// The hit box `hb` of `window`'s title bar as an element; `None` behind the camera.
fn title_bar_element(
    output_id: OutputId,
    window: WindowId,
    proj: &TitleBarProjection,
    hb: &UiHitBox,
    label: Option<String>,
) -> Option<UiElement> {
    Some(UiElement {
        output: output_id.0,
        layer: "titlebar",
        layer_id: None,
        window: Some(window.0),
        id: Some(hb.id.clone()),
        rect: proj.rect(hb.rect)?,
        label,
    })
}

/// `dl`'s hit boxes as `tree` reports them, with `abs` placing a local rect in the output.
pub(super) fn hit_boxes_json(
    dl: &UiDrawList,
    abs: impl Fn([f32; 4]) -> Option<[f32; 4]>,
) -> Vec<serde_json::Value> {
    dl.hit_boxes
        .iter()
        .zip(hit_box_labels(dl))
        .map(|(hb, label)| {
            let mut entry = serde_json::json!({ "id": hb.id, "rect": hb.rect });
            if let Some(rect) = abs(hb.rect) {
                entry["abs_rect"] = serde_json::json!(rect);
            }
            if let Some(label) = label {
                entry["label"] = serde_json::json!(label);
            }
            entry
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use glyph_ui::{UiClipRegion, UiDrawList, UiHitBox, UiText};

    use super::{hit_box_labels, MAX_LABEL_CHARS};

    fn text(x: f32, y: f32, s: &str) -> UiText {
        UiText {
            pos: [x, y],
            text: s.to_owned(),
            color: [1.0; 4],
            font_px: 12.0,
            max_width: None,
            z: 0.0,
        }
    }

    fn hit(id: &str, rect: [f32; 4]) -> UiHitBox {
        UiHitBox {
            id: id.to_owned(),
            rect,
        }
    }

    #[test]
    fn a_label_is_the_text_in_the_box_and_not_in_a_smaller_box_inside_it() {
        let mut dl = UiDrawList::new(200.0, 200.0);
        dl.hit_boxes = vec![
            hit("list", [0.0, 0.0, 200.0, 200.0]),
            hit("row:1", [0.0, 20.0, 200.0, 20.0]),
            hit("row:1:kill", [170.0, 22.0, 20.0, 16.0]),
            hit("row:2", [0.0, 40.0, 200.0, 20.0]),
            hit("icon", [0.0, 100.0, 16.0, 16.0]),
        ];
        dl.texts = vec![
            text(4.0, 2.0, "Terminals"),
            text(4.0, 22.0, "build   worker"),
            text(60.0, 22.0, "~/src"),
            text(172.0, 24.0, "x"),
            text(4.0, 42.0, "shell"),
            text(4.0, 62.0, "  "),
            text(500.0, 500.0, "off the list"),
        ];
        dl.clips = vec![UiClipRegion {
            rect: [0.0, 40.0, 200.0, 20.0],
            texts: vec![
                text(100.0, 44.0, "idle"),
                // Scrolled out of its viewport: drawn nowhere, so part of no label.
                text(100.0, 90.0, "hidden"),
            ],
            ..UiClipRegion::default()
        }];
        let labels = hit_box_labels(&dl);
        assert_eq!(
            labels,
            vec![
                Some("Terminals".to_owned()),
                Some("build worker ~/src".to_owned()),
                Some("x".to_owned()),
                Some("shell idle".to_owned()),
                None,
            ]
        );
    }

    #[test]
    fn a_long_label_is_cut_at_a_character_boundary() {
        let mut dl = UiDrawList::new(100.0, 100.0);
        dl.hit_boxes = vec![hit("a", [0.0, 0.0, 100.0, 100.0])];
        dl.texts = vec![text(1.0, 1.0, &"é".repeat(MAX_LABEL_CHARS + 20))];
        let label = hit_box_labels(&dl).remove(0).expect("a label");
        assert_eq!(label.chars().count(), MAX_LABEL_CHARS);
        assert!(label.ends_with('…'));
        dl.texts = vec![text(1.0, 1.0, &"é".repeat(MAX_LABEL_CHARS))];
        let label = hit_box_labels(&dl).remove(0).expect("a label");
        assert_eq!(label, "é".repeat(MAX_LABEL_CHARS));
    }
}
