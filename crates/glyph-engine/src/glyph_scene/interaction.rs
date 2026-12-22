use super::{CameraMode, GlyphScene};
use glam::{DVec3, Vec3};
use glyph_scene_data::{PickCommand, Verb};

impl GlyphScene {
    pub fn set_cam_pose(&mut self, eye: [f32; 3], yaw: f32, pitch: f32) {
        self.camera_mode = CameraMode::Fly;
        self.fly.eye = Vec3::new(eye[0], eye[1], eye[2]);
        self.fly.yaw = yaw;
        self.fly.pitch = pitch;
        self.fly.vel = Vec3::ZERO;
        self.fly.keys = 0;
        log::debug!(
            "cam pose: eye=({:.2},{:.2},{:.2}) yaw={yaw:.4} pitch={pitch:.4} (Fly)",
            eye[0],
            eye[1],
            eye[2]
        );
    }

    /// Windowed click: pick at the pixel and return the log line. Stage L
    /// (L4): the click-flash hack is gone — `apply_pick` now drives the
    /// selection mask instead (no instance-byte writes, nothing to restore).
    pub fn click_pick(&mut self, x: f32, y: f32) -> Option<String> {
        self.apply_pick(&PickCommand::Pixel { x, y })
    }

    /// Windowed cursor move: while a group or carrel is grabbed (`g` or `c`),
    /// note the drag; `apply_drag` moves it once per frame (from `animate`).
    /// `GLYPH_DRAG_PER_EVENT=1` applies every move as it arrives, as before
    /// 2026-10-10 — the A/B for the drag instrument.
    pub fn cursor_moved(&mut self, x: f32, y: f32) {
        let prev = self.cursor;
        self.cursor = (x, y);
        if (x - prev.0).abs() + (y - prev.1).abs() < 1e-3 {
            return;
        }
        if self.grabbed_zone.is_none() && self.grabbed_group.is_none() {
            return;
        }
        self.drag_pending = Some(match self.drag_pending {
            Some((from, n)) => (from, n + 1),
            None => (prev, 1),
        });
        if std::env::var_os("GLYPH_DRAG_PER_EVENT").is_some() {
            self.apply_drag();
        }
    }

    /// Apply the pending grab drag: the cursor's whole path since the last
    /// frame as ONE move in the view plane through the grabbed thing's
    /// centre (two rays' hits on one plane: the sum of the per-event
    /// deltas, since every delta lies in that plane). `GLYPH_DRAG_TIMING=1`
    /// prints a `DRAGTIME` line per applied drag.
    pub(super) fn apply_drag(&mut self) {
        let Some((prev, events)) = self.drag_pending.take() else {
            return;
        };
        let to = self.cursor;
        let t0 = std::time::Instant::now();
        let mut stages = DragStages::default();
        let kind = if self.grabbed_zone.is_some() {
            "zone"
        } else {
            "file"
        };
        self.drag_from_to(prev, to, &mut stages);
        if std::env::var_os("GLYPH_DRAG_TIMING").is_some() {
            println!(
                "DRAGTIME kind={kind} events={events} groups={} move_ms={:.4} (propagate {:.4} extract {:.4}) sync_ms={:.4} upload_ms={:.4} seg_ms={:.4} total_ms={:.4}",
                stages.groups,
                stages.move_ms,
                stages.propagate_ms,
                stages.extract_ms,
                stages.sync_ms,
                stages.upload_ms,
                stages.seg_ms,
                t0.elapsed().as_secs_f64() * 1e3,
            );
        }
    }

    /// The controller's moved groups to the GPU: rows, then segments.
    fn sync_controller_groups(&mut self, stages: &mut DragStages) {
        let Some(ctrl) = &mut self.controller else {
            return;
        };
        let t = std::time::Instant::now();
        let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
        stages.sync_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = std::time::Instant::now();
        self.write_group_rows(&updated_gids);
        stages.upload_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = std::time::Instant::now();
        for &gid in &updated_gids {
            self.sync_segment(gid);
        }
        stages.seg_ms = t.elapsed().as_secs_f64() * 1e3;
        stages.groups = updated_gids.len();
        if let Some(ctrl) = &self.controller {
            stages.propagate_ms = ctrl.scene.last_update.propagate_ms;
            stages.extract_ms = ctrl.scene.last_update.extract_ms;
        }
    }

    fn drag_from_to(&mut self, prev: (f32, f32), (x, y): (f32, f32), stages: &mut DragStages) {
        // Branch 1: Dragging an entire Carrel / LayoutZone (`KeyC`)
        if let Some(ref zid) = self.grabbed_zone {
            let (Some((o0, d0)), Some((o1, d1))) =
                (self.pixel_ray(prev.0, prev.1), self.pixel_ray(x, y))
            else {
                return;
            };
            let (w, h) = self.viewport.get();
            let Some((_, fwd)) = self.pixel_ray(w as f32 * 0.5, h as f32 * 0.5) else {
                return;
            };

            // A library zone is a directory node of the transform tree
            // (2026-10-10); every other zone is the controller's bevy entity.
            let zone_center = if self.has_library() {
                self.library_zone_translation(zid)
            } else {
                self.controller
                    .as_ref()
                    .and_then(|c| c.zone_world_translation(zid))
            }
            .map(|t| DVec3::new(t[0] as f64, t[1] as f64, t[2] as f64));

            let Some(c) = zone_center else {
                self.grabbed_zone = None;
                return;
            };

            let hit_plane = |o: DVec3, d: DVec3| -> Option<DVec3> {
                let denom = d.dot(fwd);
                if denom.abs() < 1e-12 {
                    None
                } else {
                    Some(o + d * ((c - o).dot(fwd) / denom))
                }
            };
            let (Some(p0), Some(p1)) = (hit_plane(o0, d0), hit_plane(o1, d1)) else {
                return;
            };
            let delta = p1 - p0;
            let d_vec = glam::Vec3::new(delta.x as f32, delta.y as f32, delta.z as f32);

            let zid_str = zid.clone();
            if self.has_library() {
                if let Some((move_ms, cost)) = self.library_move_zone(&zid_str, d_vec.to_array()) {
                    stages.move_ms = move_ms;
                    stages.record(cost);
                }
                return;
            }
            let t = std::time::Instant::now();
            let moved = self
                .controller
                .as_mut()
                .is_some_and(|ctrl| ctrl.move_zone(&zid_str, d_vec));
            stages.move_ms = t.elapsed().as_secs_f64() * 1e3;
            if moved {
                self.sync_controller_groups(stages);
            }
            return;
        }

        // Branch 2: Dragging an individual file group (`KeyG`)
        let Some(gid) = self.grabbed_group else {
            return;
        };
        let (Some((o0, d0)), Some((o1, d1))) =
            (self.pixel_ray(prev.0, prev.1), self.pixel_ray(x, y))
        else {
            return;
        };
        let (w, h) = self.viewport.get();
        let Some((_, fwd)) = self.pixel_ray(w as f32 * 0.5, h as f32 * 0.5) else {
            return;
        };
        // The group's live offset and scale from the tree (O(depth)): a
        // library move's rows wait for the flush (2026-10-10).
        let Some((off, sc)) = self
            .nodes
            .world_offset_scale(gid)
            .map(|(o, s)| (Vec3::from(o), Vec3::from(s)))
        else {
            return;
        };
        // The drag plane goes through the first view drawn with the group.
        let center_local = self
            .pick
            .as_ref()
            .zip(self.views.views_drawn_with(gid).first())
            .and_then(|(p, &view)| p.files.get(view as usize))
            .map(|i| {
                [
                    (i.aabb_min[0] + i.aabb_max[0]) * 0.5,
                    (i.aabb_min[1] + i.aabb_max[1]) * 0.5,
                    (i.aabb_min[2] + i.aabb_max[2]) * 0.5,
                ]
            });
        let Some(cl) = center_local else {
            self.grabbed_group = None;
            return;
        };
        let c = DVec3::new(
            cl[0] as f64 * sc.x as f64 + off.x as f64,
            cl[1] as f64 * sc.y as f64 + off.y as f64,
            cl[2] as f64 * sc.z as f64 + off.z as f64,
        );
        let hit_plane = |o: DVec3, d: DVec3| -> Option<DVec3> {
            let denom = d.dot(fwd);
            if denom.abs() < 1e-12 {
                None
            } else {
                Some(o + d * ((c - o).dot(fwd) / denom))
            }
        };
        let (Some(p0), Some(p1)) = (hit_plane(o0, d0), hit_plane(o1, d1)) else {
            return;
        };
        let delta = p1 - p0;
        let d_vec = glam::Vec3::new(delta.x as f32, delta.y as f32, delta.z as f32);

        if let Some(ctrl) = &mut self.controller {
            if let Some(&entity) = ctrl.file_entities.get(gid as usize) {
                let t = std::time::Instant::now();
                let local = card_local_delta(&ctrl.scene, entity, d_vec);
                if let Some(mut transform) = ctrl
                    .scene
                    .world
                    .get_mut::<bevy_transform::components::Transform>(entity)
                {
                    transform.translation += local;
                }
                ctrl.scene.update_transforms();
                stages.move_ms = t.elapsed().as_secs_f64() * 1e3;
                self.sync_controller_groups(stages);
                return;
            }
        }
        // No controller entity for the group (every group of a library
        // load, whose files are tree nodes under their mounts): the drag
        // writes its node's local row — the world delta in its parent's
        // frame (E10, now through the tree).
        let t = std::time::Instant::now();
        if self.nodes.translate(gid, d_vec.to_array()) {
            stages.move_ms = t.elapsed().as_secs_f64() * 1e3;
            let h = self.nodes.node(gid).expect("translate found it");
            let cost = self.note_tree_move(&[h]);
            stages.record(cost);
            // A group outside any tree cull (every scene but a library)
            // keeps its flat cull box current here, as before.
            if self.cull.as_ref().is_none_or(|c| c.tree.is_none()) {
                self.group_node_edited(gid);
            }
        }
    }

    /// Windowed scroll: scales the grabbed carrel or file; otherwise camera speed.
    pub(super) fn scroll_or_scale(&mut self, lines: f32) {
        if let Some(ref zid) = self.grabbed_zone {
            let f = 1.1f32.powf(lines);
            let zid_str = zid.clone();
            if self.has_library() {
                if self.library_scale_zone(&zid_str, f) {
                    println!("grab carrel: zone '{zid_str}' scaled by factor {f:.3}");
                }
                return;
            }
            if let Some(ctrl) = &mut self.controller {
                if ctrl.scale_zone(&zid_str, f) {
                    let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
                    self.write_group_rows(&updated_gids);
                    for &gid in &updated_gids {
                        self.sync_segment(gid);
                    }
                    println!("grab carrel: zone '{zid_str}' scaled by factor {f:.3}");
                }
            }
        } else if let Some(gid) = self.grabbed_group {
            let f = 1.1f32.powf(lines);
            let mut s = 0.0;
            if let Some(ctrl) = &mut self.controller {
                if let Some(&entity) = ctrl.file_entities.get(gid as usize) {
                    if let Some(mut transform) =
                        ctrl.scene
                            .world
                            .get_mut::<bevy_transform::components::Transform>(entity)
                    {
                        transform.scale *= f;
                    }
                    ctrl.scene.update_transforms();
                    let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
                    self.write_group_rows(&updated_gids);
                    for &g in &updated_gids {
                        self.sync_segment(g);
                    }
                    if let Some(g) = self.nodes.row(gid) {
                        s = g.cols[3][0];
                    }
                    println!("grab: group {gid} scale -> {s:.3}");
                    return;
                }
            }
            // No controller entity: the wheel scales the group's node.
            if let Some(ns) = self.nodes.scale_by(gid, f) {
                s = ns;
                self.group_node_edited(gid);
            }
            println!("grab: group {gid} scale -> {s:.3}");
        } else if matches!(self.camera_mode, CameraMode::Fly) {
            self.fly.on_scroll(lines);
        }
    }

    /// Windowed verb keys: h highlight line, g grab/release the picked file
    /// or library region (g releases any grab), c grab/release carrel (a
    /// picked region's directory, else the picked file's zone),
    /// t cycle tint, x toggle hidden, b toggle the ground/sky environment; in
    /// a library load ] [ (n p . , arrows) turn pages, Home/End jump, v
    /// toggles deck/splay.
    pub(super) fn verb_key(&mut self, key: crate::scene::SceneKey) {
        use crate::scene::SceneKey as K;
        // A library load takes the deck keys for its volumes (the picked
        // file's, else every volume): the same verbs `--verb` scripts.
        if self.has_library() {
            use glyph_scene_data::{FormCmd, LibraryVerb, Page};
            let verb = match key {
                K::BracketRight | K::N | K::ArrowRight | K::Period => {
                    Some(LibraryVerb::Page(Page::Next))
                }
                K::BracketLeft | K::P | K::ArrowLeft | K::Comma => {
                    Some(LibraryVerb::Page(Page::Prev))
                }
                K::Home => Some(LibraryVerb::Page(Page::First)),
                K::End => Some(LibraryVerb::Page(Page::Last)),
                K::V => Some(LibraryVerb::Form(FormCmd::Toggle)),
                _ => None,
            };
            if let Some(v) = verb {
                println!("{}", self.apply_library_verb(&v));
                return;
            }
        }
        match key {
            K::H => {
                let line = self.apply_verb(&Verb::RecolorLine(None));
                println!("{line}");
            }
            K::T => {
                let line = self.apply_verb(&Verb::TintCycle);
                println!("{line}");
            }
            K::X => {
                let line = self.apply_verb(&Verb::ToggleHidden);
                println!("{line}");
            }
            K::B => {
                let mode = self.environment.toggle();
                println!("environment: {mode:?}");
            }
            K::G => {
                // g releases whatever is grabbed; otherwise it takes the
                // picked region (its directory and everything inside,
                // through the zone path, so the drag sticks and the wheel
                // scales it) or else the picked file.
                if let Some(zid) = self.grabbed_zone.take() {
                    println!("grab: released zone '{zid}'");
                    return;
                }
                if let Some(gid) = self.grabbed_group.take() {
                    println!("grab: released group {gid}");
                    return;
                }
                if let Some(zid) = grab_target(false, self.picked_region_zone(), None) {
                    println!("grab: region '{zid}' — mouse drags the directory and everything in it, scroll scales, g releases");
                    self.grabbed_zone = Some(zid);
                    return;
                }
                match &self.picked {
                    Some(h) => {
                        let group_row = self.views.group_row(h.view);
                        self.grabbed_group = Some(group_row);
                        println!(
                            "grab: {} (group {group_row}) — mouse drags it in the view plane, scroll scales, g releases",
                            h.rel_path
                        );
                    }
                    None => println!("grab: nothing picked (click a file or a region first)"),
                }
            }
            K::C => {
                self.grabbed_group = None;
                if let Some(zid) = self.grabbed_zone.take() {
                    println!("grab carrel: released zone '{zid}'");
                    return;
                }
                let file_zone = self.picked.as_ref().map(|h| match &self.controller {
                    Some(ctrl) => {
                        let dir = h.rel_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                        ctrl.zone_for_file(&h.rel_path, dir)
                    }
                    None => format!("group:{}", self.views.group_row(h.view)),
                });
                // A picked region IS a directory: c takes it as g does.
                let via = match (&self.picked_region, &self.picked) {
                    (Some(_), _) => "the picked region".to_string(),
                    (None, Some(h)) => format!("via {}", h.rel_path),
                    (None, None) => String::new(),
                };
                match grab_target(true, self.picked_region_zone(), file_zone) {
                    Some(zid) => {
                        println!("grab carrel: zone '{zid}' ({via}) — mouse drags the entire carrel in 3D space, scroll scales, c releases");
                        self.grabbed_zone = Some(zid);
                    }
                    None => println!("grab carrel: nothing picked (click a file first)"),
                }
            }
            K::BracketRight | K::N | K::ArrowRight | K::Period => {
                if let Some(ctrl) = &mut self.controller {
                    if let Some(msg) = ctrl.carrel_next().or_else(|| ctrl.deck_next()) {
                        let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
                        self.write_group_rows(&updated_gids);
                        for &g in &updated_gids {
                            self.sync_segment(g);
                        }
                        println!("{msg}");
                    } else {
                        println!("deck: reached end of deck (or no active deck)");
                    }
                }
            }
            K::BracketLeft | K::P | K::ArrowLeft | K::Comma => {
                if let Some(ctrl) = &mut self.controller {
                    if let Some(msg) = ctrl.carrel_prev().or_else(|| ctrl.deck_prev()) {
                        let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
                        self.write_group_rows(&updated_gids);
                        for &g in &updated_gids {
                            self.sync_segment(g);
                        }
                        println!("{msg}");
                    } else {
                        println!("deck: reached beginning of deck (or no active deck)");
                    }
                }
            }
            K::Home => {
                if let Some(ctrl) = &mut self.controller {
                    let total = ctrl.session.as_ref().map(|s| s.events.len()).unwrap_or(0);
                    if total > 0 {
                        if let Some(msg) = ctrl.carrel_set_beat(total - 1) {
                            let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
                            self.write_group_rows(&updated_gids);
                            for &g in &updated_gids {
                                self.sync_segment(g);
                            }
                            println!("{msg}");
                        }
                    }
                }
            }
            K::End => {
                if let Some(ctrl) = &mut self.controller {
                    if let Some(msg) = ctrl.carrel_set_beat(0) {
                        let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
                        self.write_group_rows(&updated_gids);
                        for &g in &updated_gids {
                            self.sync_segment(g);
                        }
                        println!("{msg}");
                    }
                }
            }
            K::V => {
                if let Some(ctrl) = &mut self.controller {
                    if let Some(msg) = ctrl.deck_toggle_mode() {
                        let updated_gids = ctrl.sync_gpu_groups(self.nodes.external_rows());
                        self.write_group_rows(&updated_gids);
                        for &g in &updated_gids {
                            self.sync_segment(g);
                        }
                        println!("{msg}");
                    }
                }
            }
            _ => {}
        }
    }
}

/// The zone a grab key takes when a library region is picked (2026-10-10,
/// `regions.rs`): `g` and `c` both take the picked region's directory
/// (`region_zone`, `dir:<path>`); `c` without one takes the picked file's
/// zone (`file_zone`), and `g` without one grabs the file itself (None
/// here: the caller's group grab).
pub(super) fn grab_target(
    key_c: bool,
    region_zone: Option<String>,
    file_zone: Option<String>,
) -> Option<String> {
    match region_zone {
        Some(z) => Some(z),
        None if key_c => file_zone,
        None => None,
    }
}

/// What one applied drag cost (`GLYPH_DRAG_TIMING`).
#[derive(Default)]
struct DragStages {
    groups: usize,
    /// The controller's move: the transform write and `update_transforms`
    /// (layout systems, bevy propagation, scene-mesh re-extraction).
    move_ms: f64,
    /// `move_ms`'s bevy propagation and scene-mesh re-extraction.
    propagate_ms: f64,
    extract_ms: f64,
    sync_ms: f64,
    upload_ms: f64,
    seg_ms: f64,
}

impl DragStages {
    /// A tree move (the library): the move's notes into `sync_ms` (its
    /// group rows wait for the flush, the tree cull computes moved boxes as it walks),
    /// no upload (the flush does it) and no segment sync.
    fn record(&mut self, cost: super::library::MoveCost) {
        self.groups = cost.nodes;
        self.sync_ms = cost.note_ms;
    }
}

/// A world-space drag delta in a file card's LOCAL frame: the inverse of its
/// parent's world transform applied to the vector (E10, 2026-10-10). A card
/// under a scaled parent — every library file sits under its page's mount,
/// which carries the contain-fit scale — moved `s` times the cursor when the
/// world delta was added to its local translation as is. A parent at the
/// identity (the shelf, the carrel) gets the delta back unchanged.
pub(crate) fn card_local_delta(
    scene: &agent_scene::spatial_scene::SpatialScene,
    card: bevy_ecs::entity::Entity,
    world: Vec3,
) -> Vec3 {
    let parent = scene
        .world
        .get::<bevy_ecs::hierarchy::ChildOf>(card)
        .map(|c| c.parent());
    match parent.and_then(|p| {
        scene
            .world
            .get::<bevy_transform::components::GlobalTransform>(p)
    }) {
        Some(g) => g.affine().inverse().transform_vector3(world),
        None => world,
    }
}

#[cfg(test)]
mod tests {
    use super::card_local_delta;
    use agent_scene::spatial_scene::SpatialScene;
    use bevy_transform::components::{GlobalTransform, Transform};
    use glam::Vec3;

    /// E10 (2026-10-10): a `g` drag moves the file by the cursor's world
    /// delta whatever its parent's scale. A library file sits under its
    /// page's mount, which carries the contain-fit scale; adding the world
    /// delta to the card's LOCAL translation moved it `s` times the cursor.
    #[test]
    fn a_drag_under_a_scaled_parent_moves_the_card_by_the_world_delta() {
        let mut scene = SpatialScene::new();
        let root = scene.spawn_root("root");
        let mount = scene.spawn_child(
            root,
            Transform {
                translation: Vec3::new(10.0, -5.0, 2.0),
                scale: Vec3::splat(0.25),
                ..Transform::IDENTITY
            },
            "mount",
        );
        let card = scene.spawn_file_card(
            mount,
            "a.rs",
            "",
            0,
            Transform::IDENTITY,
            ([0.0; 3], [1.0; 3]),
            [1.0; 3],
        );
        scene.update_transforms();
        let before = scene
            .world
            .get::<GlobalTransform>(card)
            .unwrap()
            .translation();
        let world = Vec3::new(3.0, -2.0, 0.5);
        let local = card_local_delta(&scene, card, world);
        scene.world.get_mut::<Transform>(card).unwrap().translation += local;
        scene.update_transforms();
        let moved = scene
            .world
            .get::<GlobalTransform>(card)
            .unwrap()
            .translation()
            - before;
        assert!(
            (moved - world).length() < 1e-5,
            "the card moved {moved:?} for a world delta of {world:?} under a 0.25 mount"
        );
        // Under an identity parent the delta is the world delta, unchanged.
        let flat = scene.spawn_file_card(
            root,
            "b.rs",
            "",
            1,
            Transform::IDENTITY,
            ([0.0; 3], [1.0; 3]),
            [1.0; 3],
        );
        scene.update_transforms();
        assert_eq!(card_local_delta(&scene, flat, world), world);
    }
}
