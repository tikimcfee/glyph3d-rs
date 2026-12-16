//! Popups and subsurfaces of a Wayland window: their frames, where they sit, their overlays, and which one the pointer is over.

use super::*;

impl WaylandSurfaceProvider {
    pub(super) fn drop_child(&mut self, k: SurfaceKey) {
        let Some(c) = self.children.remove(&k) else {
            return;
        };
        for token in [c.pending.and_then(|(_, t)| t), c.in_flight]
            .into_iter()
            .flatten()
        {
            self.buffer_done_immediate(k, token);
        }
        if let Some(displayed) = c.displayed {
            self.retire_displayed_buffer(k, displayed);
        }
        self.stale_textures.extend(c.texture_id);
    }

    /// How the toplevel's shown texture maps onto its content rect.
    pub(super) fn shown_view(&self) -> Option<ContentView> {
        self.shown_meta.map(|m| m.view(self.window_geometry))
    }

    /// Where the content rect's top-left sits in the toplevel's surface coordinates: the window
    /// geometry's origin (frames are cropped to it, `wl_shm` on the CPU, the rest by
    /// [`SurfaceProvider::texture_src_rect`]).
    pub(super) fn content_origin(&self) -> (f64, f64) {
        self.shown_view().map_or(self.geo_origin, |v| v.origin)
    }

    /// Texture-space position of a surface's window-geometry origin.
    pub(super) fn geometry_origin(&self, k: SurfaceKey, depth: u8) -> (f64, f64) {
        if k == self.key {
            let c = self.content_origin();
            return (self.geo_origin.0 - c.0, self.geo_origin.1 - c.1);
        }
        match self.popup(k) {
            Some(p) if depth < 16 => {
                let buf = self.popup_buffer_origin(p, depth);
                let g = p
                    .geometry
                    .map_or((0.0, 0.0), |g| (f64::from(g.0), f64::from(g.1)));
                (buf.0 + g.0, buf.1 + g.1)
            }
            _ => (0.0, 0.0),
        }
    }

    /// Texture-space position of a popup's buffer origin.
    pub(super) fn popup_buffer_origin(&self, p: &PopupState, depth: u8) -> (f64, f64) {
        let parent = self.geometry_origin(p.parent, depth + 1);
        let g = p
            .geometry
            .map_or((0.0, 0.0), |g| (f64::from(g.0), f64::from(g.1)));
        (
            parent.0 + f64::from(p.rect.0) - g.0,
            parent.1 + f64::from(p.rect.1) - g.1,
        )
    }

    pub(super) fn popup(&self, k: SurfaceKey) -> Option<&PopupState> {
        self.popups.iter().find(|(pk, _)| *pk == k).map(|(_, p)| p)
    }

    /// The surfaces drawn for `k` in stacking order with texture-space offsets: `k`'s own
    /// content is `(k, pos, true)`, its subsurfaces (recursively) around it.
    pub(super) fn flatten(
        &self,
        k: SurfaceKey,
        pos: (f64, f64),
        depth: u8,
        out: &mut Vec<(SurfaceKey, (f64, f64), bool)>,
    ) {
        let own = [None];
        let stack = self.trees.get(&k).map_or(&own[..], Vec::as_slice);
        for entry in stack {
            match entry {
                None => out.push((k, pos, true)),
                Some((c, (x, y))) if depth < 16 => {
                    self.flatten(
                        *c,
                        (pos.0 + f64::from(*x), pos.1 + f64::from(*y)),
                        depth + 1,
                        out,
                    );
                }
                Some(_) => {}
            }
        }
    }

    pub(super) fn overlay(
        &self,
        k: SurfaceKey,
        pos: (f64, f64),
        clipped: bool,
        z: i32,
    ) -> Option<SurfaceOverlay> {
        let c = self.children.get(&k)?;
        let texture_id = c.texture_id.filter(|_| c.presented)?;
        let (w, h) = c.logical();
        Some(SurfaceOverlay {
            texture_id,
            offset: (pos.0 as f32, pos.1 as f32),
            size: (w as f32, h as f32),
            size_px: c.size_px,
            src_rect: c.src_rect(),
            premultiplied: c.premultiplied,
            clipped_to_parent: clipped,
            z_order: z,
        })
    }

    /// The popups and subsurfaces to draw with the toplevel, bottom to top: subsurfaces below
    /// it (`z_order < 0`) and above it (`z_order > 0`), clipped to the window; then popups (and
    /// their subsurfaces), unclipped. Offsets are in the toplevel's texture space (CSD margins
    /// cropped from `wl_shm` frames are accounted for).
    #[must_use]
    pub fn overlays(&self) -> Vec<SurfaceOverlay> {
        let mut flat = Vec::new();
        let c = self.content_origin();
        self.flatten(self.key, (-c.0, -c.1), 0, &mut flat);
        let at = flat
            .iter()
            .position(|(k, _, own)| *own && *k == self.key)
            .unwrap_or(0);
        let mut out = Vec::new();
        for (i, (k, pos, _)) in flat.iter().enumerate() {
            if i == at {
                continue;
            }
            let z = if i < at {
                i as i32 - at as i32
            } else {
                (i - at) as i32
            };
            out.extend(self.overlay(*k, *pos, true, z));
        }
        let mut z = 1000;
        for (pk, p) in &self.popups {
            let mut flat = Vec::new();
            self.flatten(*pk, self.popup_buffer_origin(p, 0), 0, &mut flat);
            for (k, pos, _) in flat {
                out.extend(self.overlay(k, pos, false, z));
                z += 1;
            }
        }
        out
    }

    /// Open popup geometry rectangles in the toplevel's content-local coordinates (oldest first,
    /// topmost last), used by [`crate::input::PointerRouter`] so popups overhanging the parent
    /// slab remain hoverable and clickable.
    #[must_use]
    pub fn popup_overlay_rects(&self) -> Vec<Rect2D> {
        self.popups
            .iter()
            .map(|(k, p)| {
                let geo = self.geometry_origin(*k, 0);
                let (gw, gh) = p
                    .geometry
                    .filter(|g| g.2 > 0 && g.3 > 0)
                    .map_or((p.rect.2, p.rect.3), |g| (g.2, g.3));
                Rect2D::new(geo.0 as f32, geo.1 as f32, gw as f32, gh as f32)
            })
            .collect()
    }

    /// Dismiss any active grabbing popup chain (e.g., on clicks outside this window's slab/popups).
    pub fn dismiss_grab_popups(&mut self) -> bool {
        self.dismiss_grab()
    }

    /// Popup and subsurface frames waiting for upload. Allocates a texture id (`alloc_tex_id`)
    /// for a child that has none. Report each with [`WaylandSurfaceProvider::mark_child_presented`]
    /// or [`WaylandSurfaceProvider::mark_child_import_failed`].
    pub fn take_child_uploads(
        &mut self,
        alloc_tex_id: &mut dyn FnMut() -> u64,
    ) -> Vec<ChildSurfaceUpload> {
        let mut out = Vec::new();
        let mut stale = Vec::new();
        for (k, c) in &mut self.children {
            let Some((content, token)) = c.pending.take() else {
                continue;
            };
            let texture_id = *c.texture_id.get_or_insert_with(&mut *alloc_tex_id);
            c.in_flight_view = c.pending_view;
            if let Some(prev) = std::mem::replace(&mut c.in_flight, token) {
                stale.push((*k, prev));
            }
            out.push(ChildSurfaceUpload {
                texture_id,
                surface_key: *k,
                content,
            });
        }
        for (k, token) in stale {
            self.buffer_done_immediate(k, token);
        }
        out.sort_by_key(|u| (u.surface_key, u.texture_id));
        out
    }

    /// Record that `surface`'s last taken upload now backs its texture. The DMA-BUF it replaces
    /// on screen is retired to wait for GPU completion before `BufferDone` goes to the client.
    pub fn mark_child_presented(
        &mut self,
        surface: SurfaceKey,
        width: u32,
        height: u32,
        premultiplied: bool,
    ) {
        let Some(c) = self.children.get_mut(&surface) else {
            return;
        };
        c.size_px = (width, height);
        c.premultiplied = premultiplied;
        c.presented = true;
        c.view = c.in_flight_view;
        let shown = c.in_flight.take();
        if let Some(old) = std::mem::replace(&mut c.displayed, shown) {
            self.retire_displayed_buffer(surface, old);
        }
    }

    /// Release a child surface's in-flight DMA-BUF immediately when GPU import fails so the
    /// client never deadlocks waiting for its release.
    pub fn mark_child_import_failed(&mut self, surface: SurfaceKey) {
        if let Some(token) = self
            .children
            .get_mut(&surface)
            .and_then(|c| c.in_flight.take())
        {
            self.buffer_done_immediate(surface, token);
        }
    }

    /// Textures of popups and subsurfaces that are gone, for the app to free.
    pub fn stale_child_texture_ids(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.stale_textures)
    }

    /// Drain both stale and any still-live child texture IDs (used on provider teardown so
    /// `unregister_gpu` never leaks textures even if called before `mark_closed`).
    pub fn drain_all_child_texture_ids(&mut self) -> Vec<u64> {
        let mut ids = std::mem::take(&mut self.stale_textures);
        for c in self.children.values_mut() {
            if let Some(id) = c.texture_id.take() {
                ids.push(id);
            }
        }
        ids
    }

    /// A child's frame arrived (latest wins; a superseded DMA-BUF goes back at once). Its input
    /// region applies at once (the server already routes by it); its viewport with the texture.
    pub(super) fn child_frame(
        &mut self,
        k: SurfaceKey,
        content: ChildContent,
        token: Option<DmabufRef>,
        view: ChildView,
        input_region: Option<Vec<InputRegionOp>>,
    ) {
        let c = self.children.entry(k).or_default();
        c.pending_view = view;
        c.input_region = input_region;
        if let Some((_, Some(old))) = c.pending.replace((content, token)) {
            self.buffer_done_immediate(k, old);
        }
    }

    pub(super) fn popup_opened(&mut self, k: SurfaceKey, state: PopupState) {
        self.popups.retain(|(pk, _)| *pk != k);
        self.popups.push((k, state));
        if state.grab && self.focused {
            self.kb_target = Some(k);
            self.outbox
                .push(WaylandCommand::KeyboardFocus { surface: Some(k) });
        }
    }

    pub(super) fn popup_closed(&mut self, k: SurfaceKey) {
        // Cascade-close `k`, any nested child popups anchored to it, and all of their subsurfaces.
        let mut gone = vec![k];
        let mut i = 0;
        while let Some(&g) = gone.get(i) {
            for (pk, p) in &self.popups {
                if p.parent == g && !gone.contains(pk) {
                    gone.push(*pk);
                }
            }
            for (c, _) in self
                .trees
                .remove(&g)
                .unwrap_or_default()
                .into_iter()
                .flatten()
            {
                if !gone.contains(&c) {
                    gone.push(c);
                }
            }
            i += 1;
        }
        self.popups.retain(|(pk, _)| !gone.contains(pk));
        for g in &gone {
            self.drop_child(*g);
            if self.pointer_target == Some(*g) {
                self.outbox
                    .push(WaylandCommand::PointerLeave { surface: *g });
                self.pointer_target = None;
                self.buttons_down.clear();
            }
        }
        if self.kb_target.is_some_and(|kb| gone.contains(&kb)) {
            let next = self
                .popups
                .iter()
                .rev()
                .find(|(_, p)| p.grab)
                .map_or(self.key, |(pk, _)| *pk);
            self.kb_target = Some(next);
            if self.focused {
                self.outbox.push(WaylandCommand::KeyboardFocus {
                    surface: Some(next),
                });
            }
        }
    }

    /// A parent's new subsurface stack: children it no longer lists (at any depth) are dropped.
    pub(super) fn tree_changed(&mut self, parent: SurfaceKey, stack: SubsurfaceStack) {
        let kids: Vec<SurfaceKey> = stack.iter().flatten().map(|(k, _)| *k).collect();
        let old = self.trees.insert(parent, stack).unwrap_or_default();
        let mut gone: Vec<SurfaceKey> = old
            .into_iter()
            .flatten()
            .map(|(k, _)| k)
            .filter(|k| !kids.contains(k))
            .collect();
        let mut i = 0;
        while let Some(&g) = gone.get(i) {
            for (c, _) in self
                .trees
                .remove(&g)
                .unwrap_or_default()
                .into_iter()
                .flatten()
            {
                if !gone.contains(&c) {
                    gone.push(c);
                }
            }
            i += 1;
        }
        for g in gone {
            self.drop_child(g);
            if self.pointer_target == Some(g) {
                self.outbox
                    .push(WaylandCommand::PointerLeave { surface: g });
                self.pointer_target = None;
                self.buttons_down.clear();
            }
        }
    }

    /// Dismiss the oldest grabbing popup (the server dismisses the popups above it first).
    pub(super) fn dismiss_grab(&mut self) -> bool {
        let Some((k, _)) = self.popups.iter().find(|(_, p)| p.grab) else {
            return false;
        };
        self.outbox
            .push(WaylandCommand::DismissPopup { surface: *k });
        true
    }

    /// The topmost surface of open popup `pk`'s tree taking input at content-space `(x, y)`,
    /// with surface-local coordinates. The popup's own surface takes it inside its window
    /// geometry (and input region); its subsurfaces by their input regions.
    pub(super) fn popup_hit(
        &self,
        pk: SurfaceKey,
        p: &PopupState,
        x: f64,
        y: f64,
    ) -> Option<(SurfaceKey, f64, f64)> {
        let mut flat = Vec::new();
        self.flatten(pk, self.popup_buffer_origin(p, 0), 0, &mut flat);
        flat.iter().rev().find_map(|&(k, pos, _)| {
            let (lx, ly) = (x - pos.0, y - pos.1);
            let hit = if k == pk {
                let geo = self.geometry_origin(pk, 0);
                let (gw, gh) = p
                    .geometry
                    .filter(|g| g.2 > 0 && g.3 > 0)
                    .map_or((p.rect.2, p.rect.3), |g| (g.2, g.3));
                let in_geometry = x >= geo.0
                    && y >= geo.1
                    && x < geo.0 + f64::from(gw)
                    && y < geo.1 + f64::from(gh);
                in_geometry
                    && self
                        .children
                        .get(&pk)
                        .filter(|c| c.presented)
                        .is_none_or(|c| c.accepts(lx, ly))
            } else {
                self.children.get(&k).is_some_and(|c| c.accepts(lx, ly))
            };
            hit.then_some((k, lx, ly))
        })
    }

    /// The surface taking pointer input at content-space `(x, y)`, with surface-local
    /// coordinates, top to bottom: open popups (topmost first, each with its subsurfaces), the
    /// toplevel's subsurfaces above it, the toplevel, those below it, each by its input region
    /// (a click-through surface is skipped). Nothing else under the point: the toplevel.
    #[must_use]
    pub fn pointer_target_at(&self, x: f64, y: f64) -> (SurfaceKey, f64, f64) {
        if let Some(hit) = self
            .popups
            .iter()
            .rev()
            .find_map(|(pk, p)| self.popup_hit(*pk, p, x, y))
        {
            return hit;
        }
        let o = self.content_origin();
        let mut flat = Vec::new();
        self.flatten(self.key, (-o.0, -o.1), 0, &mut flat);
        let toplevel_view = self.shown_view();
        let hit = flat.iter().rev().find_map(|&(k, pos, own)| {
            let (lx, ly) = (x - pos.0, y - pos.1);
            let takes = if own && k == self.key {
                toplevel_view.is_none_or(|v| {
                    region_contains(
                        self.input_region.as_deref(),
                        v.logical.0,
                        v.logical.1,
                        lx,
                        ly,
                    )
                })
            } else {
                self.children.get(&k).is_some_and(|c| c.accepts(lx, ly))
            };
            takes.then_some((k, lx, ly))
        });
        hit.unwrap_or((self.key, x + o.0, y + o.1))
    }

    /// Whether `k` is an open popup or a subsurface (at any depth) of one.
    pub(super) fn in_popup_tree(&self, mut k: SurfaceKey) -> bool {
        for _ in 0..32 {
            if self.popups.iter().any(|(pk, _)| *pk == k) {
                return true;
            }
            let parent = self.trees.iter().find_map(|(parent, stack)| {
                stack
                    .iter()
                    .flatten()
                    .any(|(c, _)| *c == k)
                    .then_some(*parent)
            });
            match parent {
                Some(p) => k = p,
                None => return false,
            }
        }
        false
    }

    /// Find `target`'s top-left buffer origin in content-local coordinates (for implicit pointer
    /// grab coordinate conversion while buttons are held across subsurface boundaries).
    pub(super) fn surface_origin_in_content(&self, target: SurfaceKey) -> Option<(f64, f64)> {
        if target == self.key {
            let o = self.content_origin();
            return Some((-o.0, -o.1));
        }
        for (pk, p) in self.popups.iter().rev() {
            let mut flat = Vec::new();
            self.flatten(*pk, self.popup_buffer_origin(p, 0), 0, &mut flat);
            if let Some(&(_, pos, _)) = flat.iter().find(|&&(k, _, _)| k == target) {
                return Some(pos);
            }
        }
        let o = self.content_origin();
        let mut flat = Vec::new();
        self.flatten(self.key, (-o.0, -o.1), 0, &mut flat);
        flat.iter()
            .find(|&&(k, _, _)| k == target)
            .map(|&(_, pos, _)| pos)
    }
}
