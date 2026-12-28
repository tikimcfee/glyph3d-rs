//! Layer surfaces, per-output arranged-layer cache, working area, and pinned layout area
//! management for [`WmState`].

use super::*;

/// Cached per-output arranged layers and resulting live working area, invalidated whenever
/// layer surfaces or output geometry change.
struct OutputLayerCache {
    output_size: (f32, f32),
    working_area: Rect2D,
    placed: Vec<PlacedLayer>,
}

/// Owns cached per-output arranged layer surfaces and the last announced working area per output.
#[derive(Default)]
pub(super) struct LayerCache {
    /// The working area last announced per output (`WorkingAreaChanged` fires on a change).
    working_areas: BTreeMap<OutputId, Rect2D>,
    /// Cached arranged layers & live working area per output.
    entries: BTreeMap<OutputId, OutputLayerCache>,
}

impl LayerCache {
    pub(super) fn new() -> Self {
        Self {
            working_areas: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }

    pub(super) fn remove_output(&mut self, output: OutputId) {
        self.working_areas.remove(&output);
        self.entries.remove(&output);
    }

    /// Recompute and store cached `(working_area, placed)` for `output`, or remove the cache entry
    /// when `output_size` is `None`.
    pub(super) fn rebuild_for(
        &mut self,
        output: OutputId,
        output_size: Option<(f32, f32)>,
        layers: &BTreeMap<LayerSurfaceId, LayerSurface>,
    ) {
        let Some(output_size) = output_size else {
            self.entries.remove(&output);
            return;
        };
        let (working_area, placed) = Self::compute_layers_for_output(output, output_size, layers);
        self.entries.insert(
            output,
            OutputLayerCache {
                output_size,
                working_area,
                placed,
            },
        );
    }

    /// Return the live working area for `output`, falling back to a zero-allocation uncached scan
    /// when the cache is absent or invalidated by an out-of-band output resize.
    pub(super) fn working_area(
        &self,
        output: OutputId,
        output_size: (f32, f32),
        layers: &BTreeMap<LayerSurfaceId, LayerSurface>,
    ) -> Rect2D {
        if let Some(cached) = self.entries.get(&output) {
            if cached.output_size == output_size {
                return cached.working_area;
            }
        }
        Self::compute_working_area_uncached(output, output_size, layers)
    }

    /// Borrow the cached `(working_area, &[PlacedLayer])` for `output` with zero allocations.
    pub(super) fn layers_cached(
        &self,
        output: OutputId,
        output_size: (f32, f32),
        layers: &BTreeMap<LayerSurfaceId, LayerSurface>,
    ) -> (Rect2D, &[PlacedLayer]) {
        if let Some(cached) = self.entries.get(&output) {
            if cached.output_size == output_size {
                return (cached.working_area, &cached.placed);
            }
        }
        (
            Self::compute_working_area_uncached(output, output_size, layers),
            &[],
        )
    }

    /// Return `(working_area, Vec<PlacedLayer>)` for `output`, cloning the cached vector when
    /// valid or arranging layers on demand.
    pub(super) fn layers_cloned(
        &self,
        output: OutputId,
        output_size: (f32, f32),
        layers: &BTreeMap<LayerSurfaceId, LayerSurface>,
    ) -> (Rect2D, Vec<PlacedLayer>) {
        if let Some(cached) = self.entries.get(&output) {
            if cached.output_size == output_size {
                return (cached.working_area, cached.placed.clone());
            }
        }
        Self::compute_layers_for_output(output, output_size, layers)
    }

    /// Record `live_working_area` for `output` and return a [`WmEffect::WorkingAreaChanged`] when
    /// it differs from the previously announced value.
    pub(super) fn record_announced_working_area(
        &mut self,
        output: OutputId,
        live_working_area: Rect2D,
    ) -> Option<WmEffect> {
        if self.working_areas.get(&output) == Some(&live_working_area) {
            return None;
        }
        let first = !self.working_areas.contains_key(&output);
        self.working_areas.insert(output, live_working_area);
        (!first).then_some(WmEffect::WorkingAreaChanged {
            output,
            working_area: live_working_area,
        })
    }

    /// Compute `working_area` directly without heap allocations when `layer_cache` is absent or
    /// invalidated by an out-of-band output resize.
    fn compute_working_area_uncached(
        output: OutputId,
        output_size: (f32, f32),
        layers: &BTreeMap<LayerSurfaceId, LayerSurface>,
    ) -> Rect2D {
        let (mut left, mut right, mut top, mut bottom) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
        for ls in layers.values() {
            if ls.output != output || !ls.visible || ls.exclusive_zone <= 0.0 {
                continue;
            }
            let [mt, mr, mb, ml] = ls.margin;
            if ls.anchor.top && !ls.anchor.bottom {
                top += ls.exclusive_zone + mt;
            } else if ls.anchor.bottom && !ls.anchor.top {
                bottom += ls.exclusive_zone + mb;
            } else if ls.anchor.left && !ls.anchor.right {
                left += ls.exclusive_zone + ml;
            } else if ls.anchor.right && !ls.anchor.left {
                right += ls.exclusive_zone + mr;
            }
        }
        Rect2D::new(
            left,
            top,
            (output_size.0 - left - right).max(0.0),
            (output_size.1 - top - bottom).max(0.0),
        )
    }

    /// Arrange `output`'s layer surfaces into `(working_area, placed)` without caching.
    fn compute_layers_for_output(
        output: OutputId,
        output_size: (f32, f32),
        layers: &BTreeMap<LayerSurfaceId, LayerSurface>,
    ) -> (Rect2D, Vec<PlacedLayer>) {
        const STACK_CAP: usize = 16;
        let mut stack: [Option<&LayerSurface>; STACK_CAP] = [None; STACK_CAP];
        let mut count = 0usize;
        let mut overflow: Vec<&LayerSurface> = Vec::new();
        for ls in layers.values() {
            if ls.output != output {
                continue;
            }
            if overflow.is_empty() && count < STACK_CAP {
                stack[count] = Some(ls);
                count += 1;
            } else {
                if overflow.is_empty() {
                    overflow.reserve(STACK_CAP + 4);
                    for s in stack[..count].iter().flatten() {
                        overflow.push(s);
                    }
                }
                overflow.push(ls);
            }
        }
        if overflow.is_empty() {
            let mut refs: [&LayerSurface; STACK_CAP] = match stack[0] {
                Some(first) => [first; STACK_CAP],
                None => return arrange_layers(output_size, &[]),
            };
            for i in 1..count {
                if let Some(s) = stack[i] {
                    refs[i] = s;
                }
            }
            let slice = &mut refs[..count];
            slice.sort_by_key(|ls| (ls.layer, ls.id));
            arrange_layers(output_size, slice)
        } else {
            overflow.sort_by_key(|ls| (ls.layer, ls.id));
            arrange_layers(output_size, &overflow)
        }
    }
}

impl WmState {
    // --- working area & pinned layout insets ---

    /// The live unobscured screen working area of `output`: the output less visible layer
    /// surfaces' exclusive zones.
    #[must_use]
    pub fn working_area(&self, output: OutputId) -> Rect2D {
        let Some(out) = self.outputs.get(&output) else {
            return Rect2D::ZERO;
        };
        self.layer_cache
            .working_area(output, out.logical_size, &self.layers)
    }

    /// Compute non-negative exclusive-zone insets `[left, right, top, bottom]` from an output's
    /// logical size and live working area.
    fn exclusive_insets(logical_size: (f32, f32), wa: Rect2D) -> [f32; 4] {
        let (ow, oh) = (logical_size.0.max(0.0), logical_size.1.max(0.0));
        [
            wa.x.max(0.0),
            (ow - wa.right()).max(0.0),
            wa.y.max(0.0),
            (oh - wa.bottom()).max(0.0),
        ]
    }

    /// The area used to size and lay out tiled workspaces on `output`.
    ///
    /// Equals [`Self::working_area`] in normal 2D Ortho (`!overview && Ortho`). While `output` is
    /// in Overview or 3D Perspective, applies [`Output::pinned_layout_insets`] to
    /// `output.logical_size` so opening/closing/dragging a sidebar translates the camera without
    /// resizing tiled panes or PTYs, while OS window resizes (`ResizeOutput`) still scale cleanly.
    #[must_use]
    pub fn layout_area(&self, output: OutputId) -> Rect2D {
        let Some(out) = self.outputs.get(&output) else {
            return Rect2D::ZERO;
        };
        let Some([left, right, top, bottom]) = out.pinned_layout_insets else {
            return self.working_area(output);
        };
        let (ow, oh) = (out.logical_size.0.max(1.0), out.logical_size.1.max(1.0));
        let x = left.clamp(0.0, (ow - 1.0).max(0.0));
        let y = top.clamp(0.0, (oh - 1.0).max(0.0));
        let width = (ow - x - right.max(0.0)).max(1.0);
        let height = (oh - y - bottom.max(0.0)).max(1.0);
        Rect2D::new(x, y, width, height)
    }

    /// Synchronize `output.pinned_layout_insets` with its current `(overview, projection)` mode.
    ///
    /// - Entering Overview or 3D Perspective (when `pinned_layout_insets` is `None`): snapshots
    ///   live exclusive-zone insets so subsequent sidebar toggles/drags do not resize tiled panes.
    /// - Switching Overview <-> 3D Perspective (already pinned): keeps existing frozen insets.
    /// - Returning to normal 2D Ortho (`!overview && Ortho`): clears `pinned_layout_insets` and
    ///   returns `true` if `layout_area` changed relative to live `working_area`.
    pub(super) fn sync_pinned_layout_insets(&mut self, output: OutputId) -> bool {
        let Some(out) = self.outputs.get(&output) else {
            return false;
        };
        let should_pin = out.overview || self.projection == CameraProjection::Perspective;
        if should_pin {
            if out.pinned_layout_insets.is_none() {
                let wa = self.working_area(output);
                let insets = Self::exclusive_insets(out.logical_size, wa);
                if let Some(out_mut) = self.outputs.get_mut(&output) {
                    out_mut.pinned_layout_insets = Some(insets);
                }
            }
            false
        } else {
            let before = self.layout_area(output);
            let was_pinned = self
                .outputs
                .get_mut(&output)
                .and_then(|o| o.pinned_layout_insets.take())
                .is_some();
            was_pinned && before != self.working_area(output)
        }
    }

    /// The layout input for tiled workspaces on `output` (uses [`Self::layout_area`]).
    #[must_use]
    pub fn layout_input(&self, output: OutputId) -> LayoutInput {
        LayoutInput {
            working_area: self.layout_area(output),
            gap: self.gap,
            pad: self.pad,
            centering: self.centering,
            z_stack_step: (self.projection == CameraProjection::Perspective)
                .then_some(self.z_stack_step.max(1.0)),
        }
    }

    // --- layer surfaces ---

    /// Add a layer surface to `output` (visible). An `Exclusive` keyboard surface takes the
    /// seat's layer focus.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the fields of WmAction::AddLayerSurface"
    )]
    pub fn add_layer_surface(
        &mut self,
        output: OutputId,
        surface: SurfaceId,
        layer: LayerZ,
        anchor: LayerAnchor,
        size: (f32, f32),
        margin: [f32; 4],
        exclusive_zone: f32,
        keyboard: KeyboardInteractivity,
    ) -> Option<LayerSurfaceId> {
        if !self.outputs.contains_key(&output) {
            return None;
        }
        let id = LayerSurfaceId(self.alloc_id());
        self.layers.insert(
            id,
            LayerSurface {
                id,
                surface,
                output,
                layer,
                anchor,
                size,
                margin,
                exclusive_zone,
                keyboard,
                visible: true,
            },
        );
        self.after_output_change(output);
        Some(id)
    }

    /// Remove a layer surface. Whether it existed.
    pub fn remove_layer_surface(&mut self, id: LayerSurfaceId) -> bool {
        let Some(ls) = self.layers.remove(&id) else {
            return false;
        };
        self.after_output_change(ls.output);
        true
    }

    pub(super) fn set_layer_visible(&mut self, id: LayerSurfaceId, visible: bool) {
        let Some(ls) = self.layers.get_mut(&id) else {
            return;
        };
        if ls.visible == visible {
            return;
        }
        ls.visible = visible;
        let output = ls.output;
        self.after_output_change(output);
    }

    /// Re-fit all workspaces on `output` after its working area or size changed.
    pub(super) fn after_output_change(&mut self, output: OutputId) {
        self.rebuild_layer_cache_for(output);
        let ws_ids = self
            .outputs
            .get(&output)
            .map(|o| o.workspaces.clone())
            .unwrap_or_default();
        for ws in ws_ids {
            self.update_view_target(ws);
        }
        self.normalize_workspaces(output);
        self.relayout_all();
    }

    /// Recompute and store cached `(working_area, placed)` for `output`.
    pub(super) fn rebuild_layer_cache_for(&mut self, output: OutputId) {
        let output_size = self.outputs.get(&output).map(|o| o.logical_size);
        self.layer_cache
            .rebuild_for(output, output_size, &self.layers);
    }

    /// Borrow the cached `(working_area, &[PlacedLayer])` for `output` with zero allocations.
    ///
    /// Returns `(Rect2D::ZERO, &[])` when `output` is unknown or has not been laid out yet.
    #[must_use]
    pub fn layers_for_output_cached(&self, output: OutputId) -> (Rect2D, &[PlacedLayer]) {
        let Some(out) = self.outputs.get(&output) else {
            return (Rect2D::ZERO, &[]);
        };
        self.layer_cache
            .layers_cached(output, out.logical_size, &self.layers)
    }

    /// Compute working area and placed layer surfaces for `output`.
    #[must_use]
    pub fn layers_for_output(&self, output: OutputId) -> (Rect2D, Vec<PlacedLayer>) {
        let Some(out) = self.outputs.get(&output) else {
            return (Rect2D::ZERO, Vec::new());
        };
        self.layer_cache
            .layers_cloned(output, out.logical_size, &self.layers)
    }
}
