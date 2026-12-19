//! Stage G — CPU picking + live instance/group manipulation: the pick
//! types, the one-entry re-derived-file cache, ray/hit resolution and the
//! verb write-back path. Extracted from `glyph_scene.rs` in the 2026-09
//! code-shape refactor — a pure move; `pub(super)` stands in for the
//! same-module privacy these items had. The pick contract itself (why
//! CPU-side, the resolution order) lives in the `glyph_scene.rs` header.

use glam::DVec3;

use super::{fov_y_deg, CameraMode, GlyphScene, GroupRow, Selection};
use glyph_field::GlyphPlacement;
use glyph_layout::layout::GlyphRecord;
use glyph_scene_data::{PickCommand, PickGlyph, PickHit, Verb};

/// Per-file pick cache: the re-derived records plus the CPU-side walks over
/// the file bytes, all indexed by record (== leader) index.
pub(super) struct PickCacheEntry {
    view: u32,
    records: Vec<GlyphRecord>,
    /// (byte offset, codepoint) per record.
    leaders: Vec<(usize, u32)>,
    /// Source line per record.
    lines: Vec<u32>,
    /// Global arena slot per record; u32::MAX for blank/missing (no instance).
    slot_of: Vec<u32>,
}

impl GlyphScene {
    /// Ensure the one-entry pick cache holds `view`'s re-derived file data:
    /// records (bit-identical engine re-run) + the CPU byte walks. The fold
    /// cross-check (CPU row/col vs engine ROW/COL lanes, every record) is the
    /// standing pick-correctness gate and runs on every cache fill.
    fn ensure_pick_cache(&mut self, view: u32) -> bool {
        if self.cache.as_ref().is_some_and(|c| c.view == view) {
            return true;
        }
        let Some(pctx) = &self.pick else { return false };
        let Some(info) = pctx.files.get(view as usize) else {
            return false;
        };
        let slots = self.views.slots(view);
        let t = std::time::Instant::now();
        let bytes: std::sync::Arc<Vec<u8>> = if let Some(owned) = pctx
            .content
            .as_ref()
            .and_then(|m| m.get(&info.rel_path))
            .cloned()
        {
            owned
        } else {
            match std::fs::read(pctx.root.join(&info.rel_path)) {
                Ok(bytes) => std::sync::Arc::new(bytes),
                Err(_) => {
                    log::warn!("pick: failed to read {}", info.rel_path);
                    return false;
                }
            }
        };
        let Ok(records) =
            glyph_layout::repo::rederive_cached(&bytes, &info.item, self.trie.as_ref())
        else {
            log::warn!("pick: failed to re-run {}", info.rel_path);
            return false;
        };
        let (leaders, rows, cols, lines) =
            glyph_text::text::fold_leaders(&bytes, info.item.wrap_width, info.item.wrap_mode);
        let mut mismatch = 0usize;
        if leaders.len() != records.len() {
            mismatch += 1;
        } else {
            for (i, r) in records.iter().enumerate() {
                if r.row() != rows[i] || r.col() != cols[i] {
                    mismatch += 1;
                }
            }
        }
        let mut slot_of = vec![u32::MAX; records.len()];
        let mut k = slots.start;
        for (i, r) in records.iter().enumerate() {
            if r.glyph_id() != 0 {
                slot_of[i] = k;
                k += 1;
            }
        }
        // The bytes must re-derive the slots the layout placed, or a verb on
        // this file would write into the next file's slots: a file laid out
        // empty past a Derived lane (`layout_hyper::derived_lane_overflow`)
        // keeps its bytes but owns none (2026-10-31; a debug assert until then).
        if k != slots.end {
            log::warn!(
                "pick: {} re-derives {} glyph slots but the layout placed {}: not pickable",
                info.rel_path,
                k - slots.start,
                slots.end - slots.start
            );
            return false;
        }
        log::info!(
            "pick cache: {} — {} records re-derived in {:.1?} ({} B) | fold cross-check: {} ({} mismatch)",
            info.rel_path,
            records.len(),
            t.elapsed(),
            bytes.len(),
            if mismatch == 0 { "PASS" } else { "FAIL" },
            mismatch,
        );
        if mismatch != 0 {
            log::warn!(
                "pick: fold/engine row-col mismatch on {} — char resolution unreliable",
                info.rel_path
            );
        }
        self.cache = Some(PickCacheEntry {
            view,
            records,
            leaders,
            lines,
            slot_of,
        });
        true
    }

    /// Build a PickGlyph for record `rec` of the cached view `view`.
    fn make_glyph(&self, view: u32, rec: usize) -> Option<PickGlyph> {
        let c = self.cache.as_ref().filter(|c| c.view == view)?;
        let r = c.records.get(rec)?;
        let (byte_off, cp) = c.leaders[rec];
        Some(PickGlyph {
            record: rec,
            slot: (c.slot_of[rec] != u32::MAX).then_some(c.slot_of[rec]),
            row: r.row(),
            col: r.col(),
            line: c.lines[rec],
            byte_off,
            ch: char::from_u32(cp).unwrap_or('\u{FFFD}'),
            pos: [r.x(), r.y(), r.z()],
            advance: r.advance(),
            height: r.height(),
        })
    }

    /// Unproject a physical pixel to a world ray under the CURRENT camera.
    ///
    /// ANALYTIC, in f64 — deliberately NOT the inverse of the f32 view-proj.
    /// The Fly projection spans near=0.05 … far=(fit·50).max(20000); at the
    /// full-field fit (far≈1.7e6) the near/far ratio is past f32 epsilon, so
    /// the inverted matrix unprojects the far-plane point to w≈0 and EVERY
    /// pick returned None (windowed clicks always MISSed); even at
    /// far=20000 the inverse's angular error grows linearly with distance
    /// and crosses the 0.8-world-unit acceptance at D≈50 (measured; see
    /// tools/repro_pick_oblique.py). The ray is derived exactly from the
    /// same eye/target the view matrix is built from — right/up/back basis +
    /// fov/aspect — so there is no matrix to invert and no near/far
    /// conditioning at all. (The GPU's forward f32 projection of a world
    /// point differs from this ray by ≲1e-4 px — subpixel.)
    pub(super) fn pixel_ray(&self, x: f32, y: f32) -> Option<(DVec3, DVec3)> {
        let (w, h) = self.viewport.get();
        if w == 0 || h == 0 {
            return None;
        }
        let aspect = w as f64 / h as f64;
        let (eye, target) = self.camera_eye_target(0.0, (w as f32) / (h as f32));
        // Forward direction WITHOUT the big-coordinate f32 roundtrip: for
        // Fly, `target` was formed as eye+fwd in f32, so eye−target loses
        // ~1e-3 rad to cancellation at field-scale coordinates — use the
        // camera's own forward (the same one camera_frame's look_to uses).
        let fwd = match self.camera_mode {
            CameraMode::Fly => self.fly.forward(),
            _ => (target - eye).normalize(),
        };
        let eye = eye.as_dvec3();
        let back = -fwd.as_dvec3().normalize(); // view z axis (backward)
        if back.length_squared() < 1e-24 {
            return None;
        }
        let right = DVec3::Y.cross(back).normalize(); // view x axis
        let up = back.cross(right); // view y axis
        let tan = (fov_y_deg() as f64 * 0.5).to_radians().tan();
        let nx = (x as f64 / w as f64) * 2.0 - 1.0;
        let ny = 1.0 - (y as f64 / h as f64) * 2.0;
        // View-space ray (nx·tan·aspect, ny·tan, −1) rotated to world.
        let dir = (right * (nx * tan * aspect) + up * (ny * tan) - back).normalize();
        Some((eye, dir))
    }

    /// Nearest non-hidden view whose live world AABB the ray pierces: the
    /// view, and the ray's entry t.
    fn ray_file(&self, ro: DVec3, rd: DVec3) -> Option<(u32, f64)> {
        let pctx = self.pick.as_ref()?;
        let mut best: Option<(u32, f64)> = None;
        for (view, info) in pctx.files.iter().enumerate() {
            let view = view as u32;
            let group_row = self.views.group_row(view);
            if self.group_hidden(group_row) {
                continue;
            }
            let Some(affine) = self.group_affine(group_row) else {
                continue;
            };
            let inv_affine = affine.inverse();

            let ro_f32 = glam::Vec3::new(ro.x as f32, ro.y as f32, ro.z as f32);
            let rd_f32 = glam::Vec3::new(rd.x as f32, rd.y as f32, rd.z as f32);
            let ro_local = inv_affine.transform_point3(ro_f32);
            let rd_local = inv_affine.transform_vector3(rd_f32);
            let ro_loc_d = DVec3::new(ro_local.x as f64, ro_local.y as f64, ro_local.z as f64);
            let rd_loc_d = DVec3::new(rd_local.x as f64, rd_local.y as f64, rd_local.z as f64);

            let b_min = DVec3::new(
                info.aabb_min[0] as f64,
                info.aabb_min[1] as f64,
                info.aabb_min[2] as f64,
            );
            let b_max = DVec3::new(
                info.aabb_max[0] as f64,
                info.aabb_max[1] as f64,
                info.aabb_max[2] as f64,
            );
            let min = b_min.min(b_max);
            let max = b_min.max(b_max);
            if let Some(t) = ray_aabb(ro_loc_d, rd_loc_d, min, max) {
                if best.is_none_or(|(_, bt)| t < bt) {
                    best = Some((view, t));
                }
            }
        }
        best
    }

    /// Ray pick: nearest file AABB → ray ∩ glyph plane → nearest record cell.
    fn pick_ray(&mut self, x: f32, y: f32) -> Option<PickHit> {
        let dbg = std::env::var_os("GLYPH_PICK_DEBUG").is_some();
        let Some((ro, rd)) = self.pixel_ray(x, y) else {
            if dbg {
                println!(
                    "pickdbg: px ({x},{y}) — pixel_ray returned None (degenerate unprojection)"
                );
            }
            return None;
        };
        let Some((view, t_aabb)) = self.ray_file(ro, rd) else {
            if dbg {
                println!(
                    "pickdbg: px ({x},{y}) ro=({:.4},{:.4},{:.4}) rd=({:.6},{:.6},{:.6}) — no file AABB under the ray",
                    ro.x, ro.y, ro.z, rd.x, rd.y, rd.z
                );
            }
            return None;
        };
        let rel_path = self
            .pick
            .as_ref()?
            .files
            .get(view as usize)?
            .rel_path
            .clone();
        let group_row = self.views.group_row(view);
        let (_off, sc, _, _) = self.group_trs(group_row)?;
        if dbg {
            println!(
                "pickdbg: px ({x},{y}) ro=({:.4},{:.4},{:.4}) rd=({:.6},{:.6},{:.6}) file={rel_path}",
                ro.x, ro.y, ro.z, rd.x, rd.y, rd.z
            );
        }
        if !self.ensure_pick_cache(view) {
            return Some(PickHit {
                view,
                rel_path,
                glyph: None,
            });
        }
        let c = self
            .cache
            .as_ref()
            .expect("cache populated: ensure_pick_cache just returned true");
        if c.records.is_empty() {
            return Some(PickHit {
                view,
                rel_path,
                glyph: None,
            });
        }

        let affine = self.group_affine(group_row)?;
        let inv_affine = affine.inverse();

        let ro_f32 = glam::Vec3::new(ro.x as f32, ro.y as f32, ro.z as f32);
        let rd_f32 = glam::Vec3::new(rd.x as f32, rd.y as f32, rd.z as f32);
        let ro_local = inv_affine.transform_point3(ro_f32);
        let rd_local = inv_affine.transform_vector3(rd_f32);
        let ro_loc_d = DVec3::new(ro_local.x as f64, ro_local.y as f64, ro_local.z as f64);
        let rd_loc_d = DVec3::new(rd_local.x as f64, rd_local.y as f64, rd_local.z as f64);

        // Hit-test glyph records in 3D: for each record r, intersect the ray
        // with the plane z = r.z() in file local space.
        // Records sharing the same z avoid recomputing the ray-plane intersection.
        let mut last_z = f32::NAN;
        let mut cur_t = 0.0f64;
        let mut cur_qx = 0.0f32;
        let mut cur_qy = 0.0f32;

        struct HitCandidate {
            rec: usize,
            dist_world: f32,
            t: f64,
        }

        let mut best_direct: Option<HitCandidate> = None;
        let mut best_near: Option<HitCandidate> = None;
        let mut nearest_overall = (f32::MAX, 0usize, 0.0f32);

        for (i, r) in c.records.iter().enumerate() {
            let rz = r.z();
            if rz != last_z {
                last_z = rz;
                cur_t = if rd_loc_d.z.abs() > 1e-12 {
                    (rz as f64 - ro_loc_d.z) / rd_loc_d.z
                } else {
                    t_aabb
                };
                let p = ro_loc_d + rd_loc_d * cur_t.max(0.0);
                cur_qx = p.x as f32;
                cur_qy = p.y as f32;
            }

            let x0 = r.x();
            let x1 = x0 + r.advance();
            let y0 = r.y() - r.height() * 0.5;
            let y1 = r.y() + r.height() * 0.5;
            let dx = (x0 - cur_qx).max(0.0).max(cur_qx - x1);
            let dy = (y0 - cur_qy).max(0.0).max(cur_qy - y1);
            let d = dx * dx + dy * dy;
            let dist_world = d.sqrt() * (sc.x + sc.y) * 0.5;

            if d < nearest_overall.0 {
                nearest_overall = (d, i, dist_world);
            }

            if dist_world <= 0.8 && cur_t > 0.0 {
                if d == 0.0 {
                    match &mut best_direct {
                        None => {
                            best_direct = Some(HitCandidate {
                                rec: i,
                                dist_world,
                                t: cur_t,
                            });
                        }
                        Some(curr) => {
                            if cur_t < curr.t - 1e-5 {
                                *curr = HitCandidate {
                                    rec: i,
                                    dist_world,
                                    t: cur_t,
                                };
                            }
                        }
                    }
                } else {
                    match &mut best_near {
                        None => {
                            best_near = Some(HitCandidate {
                                rec: i,
                                dist_world,
                                t: cur_t,
                            });
                        }
                        Some(curr) => {
                            let t_diff = cur_t - curr.t;
                            let replaces = if t_diff.abs() > 0.1 {
                                (cur_t < curr.t && dist_world <= curr.dist_world + 0.1)
                                    || (cur_t > curr.t && dist_world + 0.1 < curr.dist_world)
                            } else {
                                dist_world < curr.dist_world - 1e-6
                                    || ((dist_world - curr.dist_world).abs() <= 1e-6
                                        && cur_t < curr.t - 1e-5)
                            };
                            if replaces {
                                *curr = HitCandidate {
                                    rec: i,
                                    dist_world,
                                    t: cur_t,
                                };
                            }
                        }
                    }
                }
            }
        }

        let chosen = best_direct.or(best_near);
        let (chosen_rec, chosen_dist) = match &chosen {
            Some(c) => (Some(c.rec), c.dist_world),
            None => (None, nearest_overall.2),
        };

        if dbg {
            let rec_for_dbg = chosen_rec.unwrap_or(nearest_overall.1);
            let r = c.records[rec_for_dbg];
            println!(
                "pickdbg: nearest rec={} row={} col={} cell=({:.4},{:.4}) adv={:.4} h={:.4} dist_world={chosen_dist:.4} (accept ≤ 0.8)",
                rec_for_dbg,
                r.row(),
                r.col(),
                r.x(),
                r.y(),
                r.advance(),
                r.height()
            );
        }

        let glyph = chosen_rec.and_then(|rec| self.make_glyph(view, rec));
        Some(PickHit {
            view,
            rel_path,
            glyph,
        })
    }

    /// Deterministic scripted pick: exact folded (row, col) within the first
    /// file whose path contains `file` (snaps to the nearest col on that row
    /// with a warning if there is no exact record).
    fn pick_row_col(&mut self, file: &str, row: u32, col: u32) -> Option<PickHit> {
        let pctx = self.pick.as_ref()?;
        let view = pctx.files.iter().position(|f| f.rel_path.contains(file))? as u32;
        let rel_path = pctx.files[view as usize].rel_path.clone();
        if !self.ensure_pick_cache(view) {
            return Some(PickHit {
                view,
                rel_path,
                glyph: None,
            });
        }
        let c = self
            .cache
            .as_ref()
            .expect("cache populated: ensure_pick_cache just returned true");
        let mut exact = None;
        let mut nearest: Option<(u32, usize)> = None;
        for (i, r) in c.records.iter().enumerate() {
            if r.row() == row {
                if r.col() == col {
                    exact = Some(i);
                    break;
                }
                let d = r.col().abs_diff(col);
                if nearest.is_none_or(|(bd, _)| d < bd) {
                    nearest = Some((d, i));
                }
            }
        }
        if exact.is_none() {
            match nearest {
                Some((_, i)) => {
                    let r = c.records[i];
                    log::warn!(
                        "pick: no exact record at row {row} col {col} in {rel_path}; \
                         snapped to row {} col {}",
                        r.row(),
                        r.col()
                    );
                }
                None => log::warn!("pick: no record on row {row} in {rel_path}"),
            }
        }
        let idx = exact.or(nearest.map(|(_, i)| i));
        let glyph = idx.and_then(|i| self.make_glyph(view, i));
        if std::env::var_os("GLYPH_PICK_DEBUG").is_some() {
            if let (Some((off, sc, _, _)), Some(g)) =
                (self.group_trs(self.views.group_row(view)), &glyph)
            {
                println!(
                    "pickdbg: target {rel_path} rec={} local=({:.4},{:.4}) adv={:.4} h={:.4} \
                     off=({:.4},{:.4},{:.4}) sc=({:.4},{:.4}) — world cell center ({:.4},{:.4})",
                    g.record,
                    g.pos[0],
                    g.pos[1],
                    g.advance,
                    g.height,
                    off.x,
                    off.y,
                    off.z,
                    sc.x,
                    sc.y,
                    (g.pos[0] + g.advance * 0.5) * sc.x + off.x,
                    g.pos[1] * sc.y + off.y,
                );
            }
        }
        Some(PickHit {
            view,
            rel_path,
            glyph,
        })
    }

    /// Resolve a pick command, store it as the current pick, return the log line.
    pub(super) fn apply_pick(&mut self, cmd: &PickCommand) -> Option<String> {
        // The pick reads every file's live TRS from the group table: take
        // the moves a library deferred (2026-10-10).
        self.sync_group_rows();
        self.set_picked_region(None);
        if matches!(cmd, PickCommand::Clear) {
            self.selection = None;
            self.picked = None;
            return Some("pick: cleared".to_string());
        }
        if self.pick.is_none() {
            return Some("pick: this scene has no pick context (repo mode only)".to_string());
        }
        let hit = match cmd {
            PickCommand::Clear => unreachable!(),
            PickCommand::Group(group_row) => {
                let pctx = self
                    .pick
                    .as_ref()
                    .expect("pick context checked Some at apply_pick entry");
                self.views
                    .views_drawn_with(*group_row)
                    .first()
                    .map(|&view| PickHit {
                        view,
                        rel_path: pctx.files[view as usize].rel_path.clone(),
                        glyph: None,
                    })
            }
            PickCommand::File(f) => {
                let pctx = self
                    .pick
                    .as_ref()
                    .expect("pick context checked Some at apply_pick entry");
                pctx.files
                    .iter()
                    .position(|i| i.rel_path.contains(f.as_str()))
                    .map(|view| PickHit {
                        view: view as u32,
                        rel_path: pctx.files[view].rel_path.clone(),
                        glyph: None,
                    })
            }
            PickCommand::RowCol { file, row, col } => self.pick_row_col(file, *row, *col),
            PickCommand::Pixel { x, y } => self.pick_ray(*x, *y),
        };
        match hit {
            Some(h) => {
                // Stage L (L4): drive the selection mask. A glyph pick with
                // a real slot selects that glyph; a file-level pick (or a
                // blank glyph, which has no slot) selects the whole segment.
                self.selection = self.selection_from_hit(&h);
                let line = format_pick(&h, self.views.group_row(h.view));
                self.picked = Some(h);
                Some(line)
            }
            None => {
                // Stage L (L4): a miss CLEARS the selection (click on empty
                // space = deselect). `picked` is untouched — verb semantics
                // (act on the most recent pick) are unchanged.
                self.selection = None;
                // No file under the ray: the innermost library region it
                // enters, if any (content out-picks regions). A region pick
                // is the newest pick, so a verb no longer acts on an older
                // file (`picked` is dropped), and `g` drags the region.
                if let PickCommand::Pixel { x, y } = cmd {
                    if let Some(line) = self.pick_region_at(*x, *y) {
                        self.picked = None;
                        return Some(line);
                    }
                }
                Some("pick: MISS (no file under the ray / no path match)".to_string())
            }
        }
    }

    /// The library region a click at pixel (x, y) lands in when it hit no
    /// file: the tree cull's boxes refit first (a move since the last cull),
    /// then the innermost region along the ray (`RegionTable::pick`). Sets
    /// `picked_region` and returns the reply naming the directory.
    fn pick_region_at(&mut self, x: f32, y: f32) -> Option<String> {
        let (ro, rd) = self.pixel_ray(x, y)?;
        let regions = self.library_regions.as_ref()?;
        let cull = self.cull.as_ref()?;
        let mut tree = cull.tree.as_ref()?.borrow_mut();
        let t = self.nodes.tables();
        tree.refit(&t, cull);
        let mut table = regions.table.borrow_mut();
        table.sync(&mut tree);
        let (r, at) = table.pick(&t, ro, rd)?;
        let (d, depth) = table.dir_of(r);
        drop((table, tree, t));
        let lib = self.controller.as_ref()?.library.as_ref()?;
        let dir = &lib.plan.dirs[d];
        let files = dir.books.len();
        let line = format!("pick: region {}/ (dir:{}, depth {depth}, {files} file(s) on its own pages, t={at:.2}) — g drags it, scroll scales", dir.path, dir.path);
        self.set_picked_region(Some(d));
        Some(line)
    }

    /// Set (or drop) the picked region and its highlight.
    pub(super) fn set_picked_region(&mut self, d: Option<usize>) {
        self.picked_region = d;
        if let Some(regions) = &self.library_regions {
            regions.set_picked(d.and_then(|d| regions.table.borrow().region_of_dir(d)));
        }
    }

    /// The picked region's zone id (`dir:<path>`, what a `c` grab names).
    pub(super) fn picked_region_zone(&self) -> Option<String> {
        let d = self.picked_region?;
        let lib = self.controller.as_ref()?.library.as_ref()?;
        Some(format!("dir:{}", lib.plan.dirs.get(d)?.path))
    }

    /// Stage L (L4): pick hit → selection mask content.
    fn selection_from_hit(&mut self, h: &PickHit) -> Option<Selection> {
        if let Some(g) = &h.glyph {
            if let Some(slot) = g.slot {
                let chunk_capacity = self.field.chunk_capacity();
                return Some(Selection::Glyph {
                    chunk: slot / chunk_capacity,
                    local: slot % chunk_capacity,
                });
            }
        }
        // File-level (or blank-glyph) pick: the view's whole slot range.
        let slots = self.views.slots(h.view);
        Some(Selection::Segment {
            slot_base: slots.start,
            slot_count: slots.end - slots.start,
        })
    }

    /// Find an existing matching group row or allocate a new one (growing
    /// `params.max_groups` dynamically up to `MAX_DYNAMIC_GROUPS`) in amortized
    /// O(1) via a lazily seeded 96 B byte-keyed dedup map with live-row
    /// verification (stale entries from later group edits are evicted cleanly).
    pub(super) fn allocate_group_row(&mut self, row: crate::glyph_scene::GroupRow) -> Option<u32> {
        let max_limit = self
            .params
            .get()
            .max_groups
            .max(super::setup::MAX_DYNAMIC_GROUPS);
        let key: [u8; 96] = *bytemuck::cast_ref(&row);
        if self.group_row_dedup.is_none() {
            let rows = self.nodes.rows();
            let mut map = std::collections::HashMap::with_capacity(rows.len());
            for (i, r) in rows.iter().enumerate() {
                let k: [u8; 96] = *bytemuck::cast_ref(r);
                map.entry(k).or_insert(i as u32);
            }
            self.group_row_dedup = Some(map);
        }
        if let Some(&idx) = self
            .group_row_dedup
            .as_ref()
            .expect("just initialized")
            .get(&key)
        {
            if self
                .nodes
                .row(idx)
                .is_some_and(|live| bytemuck::bytes_of(&live) == key)
            {
                return Some(idx);
            }
            // The cached row was modified in place after indexing; evict stale key.
            self.group_row_dedup
                .as_mut()
                .expect("just initialized")
                .remove(&key);
        }
        if (self.nodes.len() as u32) < max_limit {
            let group_row = self.nodes.len() as u32;
            // The row becomes a node like every other group, and the node
            // uploads the whole row at the next flush (clip and background
            // are the row's, not the tree's). No view enters here.
            self.nodes.push_row(&row);
            self.group_row_dedup
                .as_mut()
                .expect("just initialized")
                .insert(key, group_row);
            let live_len = self.nodes.len() as u32;
            let mut params = self.params.get();
            if live_len > params.max_groups {
                params.max_groups = (self
                    .nodes
                    .len()
                    .next_power_of_two()
                    .max(super::setup::MIN_GROUP_BUF_CAPACITY)
                    as u32)
                    .min(max_limit);
                self.params.set(params);
                self.params_generation.set(self.params_generation.get() + 1);
            }
            return Some(group_row);
        }
        None
    }

    /// Rows an EXTERNAL writer (the layout controller's bevy sync: carrel
    /// zones, decks) left in the group table (`GroupNodes::external_rows`):
    /// adopt them into the group nodes, which rebuild them from the tree and
    /// upload them at the next flush (2026-10-10; before this, the rows
    /// themselves went up, min..max span or row by row). The adoption keeps
    /// a verb's tint and hide that the writer did not change
    /// (`GroupNodes::adopt`, the library probe's E4).
    pub(super) fn write_group_rows(&mut self, group_rows: &[u32]) {
        for &group_row in group_rows {
            self.nodes.adopt(group_row);
        }
    }

    /// A group verb has written group row `group_row`'s node: rebuild the
    /// row from the tables (the flush uploads it) and re-derive the cull
    /// segments that follow it.
    pub(super) fn group_node_edited(&mut self, group_row: u32) {
        self.nodes.rebuild_row(group_row);
        self.sync_segment(group_row);
    }

    /// Re-derive the cull segments that follow group row `group_row` (each
    /// one whose views all draw with it, `Views::segments_following`) from
    /// the live group TRS: the world AABB follows offset/scale, and the
    /// backdrop tint follows the group color relative to its as-staged value
    /// (so untouched segments keep their Stage F-fitted tint exactly). Until
    /// the view registry (2026-10-11) this re-derived the segment whose index
    /// was the group row's — right only while every file's segment and group
    /// row were its index. `_ctx` stays for the callers' sake.
    pub(super) fn sync_segment(&mut self, group_row: u32) {
        let Some(g) = self.nodes.row(group_row) else {
            return;
        };
        let (ox, oy, oz) = (g.cols[0][0], g.cols[0][1], g.cols[0][2]);
        let (sx, sy, sz) = (
            g.cols[3][0].max(0.0),
            g.cols[3][1].max(0.0),
            g.cols[3][2].max(0.0),
        );
        let Some(cull) = &mut self.cull else { return };
        for segment in self.views.segments_following(group_row) {
            let segment_index = segment as usize;
            if segment_index >= cull.segments.len() {
                continue;
            }
            cull.segments[segment_index].min = [
                cull.local_min[segment_index][0] * sx + ox,
                cull.local_min[segment_index][1] * sy + oy,
                cull.local_min[segment_index][2] * sz + oz,
            ];
            cull.segments[segment_index].max = [
                cull.local_max[segment_index][0] * sx + ox,
                cull.local_max[segment_index][1] * sy + oy,
                cull.local_max[segment_index][2] * sz + oz,
            ];
            if let Some(e) = cull.em_scale.get_mut(segment_index) {
                *e = sy;
            }
            if let Some(lblks) = cull.local_blocks.get(segment_index) {
                for (b_idx, lb) in lblks.iter().enumerate() {
                    if let Some(b) = cull.segments[segment_index].blocks.get_mut(b_idx) {
                        b.min = [
                            lb.min[0] * sx + ox,
                            lb.min[1] * sy + oy,
                            lb.min[2] * sz + oz,
                        ];
                        b.max = [
                            lb.max[0] * sx + ox,
                            lb.max[1] * sy + oy,
                            lb.max[2] * sz + oz,
                        ];
                    }
                }
            }
            cull.segments[segment_index].tint = super::tree_cull::backdrop_tint(
                cull.base_tint[segment_index],
                cull.orig_group_rgb[segment_index],
                g.cols[2],
            );
            // A library load culls top-down from the tree: the segment is
            // now computed there, as this synced box is (tree_cull.rs).
            if let Some(tree) = &cull.tree {
                tree.borrow_mut().segment_synced(segment_index);
            }
        }
    }

    /// Apply a manipulation verb to the current pick. All GPU writes are
    /// partial uploads; the return string is the audit log line.
    pub(super) fn apply_verb(&mut self, verb: &Verb) -> String {
        if let Verb::Library(v) = verb {
            return self.apply_library_verb(v);
        }
        // The verbs read (and copy) group rows: take any deferred moves.
        self.sync_group_rows();
        let Some(hit) = &self.picked else {
            return "verb: nothing picked yet — ignored".to_string();
        };
        let view = hit.view;
        // The group verbs edit the group row the picked view draws with.
        let group_row = self.views.group_row(view);
        let rel = hit.rel_path.clone();
        let glyph = hit.glyph.clone();
        let pack = |rgb: [u8; 3]| -> u32 {
            rgb[0] as u32 | (rgb[1] as u32) << 8 | (rgb[2] as u32) << 16 | 0xFF00_0000
        };
        match verb {
            Verb::RecolorGlyph(rgb) => {
                let rgb = &rgb.unwrap_or(glyph_config::settings().verbs.recolor_glyph);
                let Some(g) = &glyph else {
                    return format!("verb recolor-glyph: {rel} pick has no glyph");
                };
                let Some(slot) = g.slot else {
                    return format!(
                        "verb recolor-glyph: {rel} '{}' is blank (no instance)",
                        g.ch
                    );
                };
                self.field.write_color(slot, pack(*rgb));
                format!(
                    "verb recolor-glyph: {rel} row {} col {} slot {slot} -> #{:02x}{:02x}{:02x} (4 B)",
                    g.row, g.col, rgb[0], rgb[1], rgb[2]
                )
            }
            Verb::RecolorLine(rgb) => {
                let rgb = &rgb.unwrap_or(glyph_config::settings().verbs.recolor_line);
                let Some(g) = &glyph else {
                    return format!("verb recolor-line: {rel} pick has no glyph");
                };
                let row = g.row;
                if !self.ensure_pick_cache(view) {
                    return format!("verb recolor-line: {rel} pick cache unavailable");
                }
                let c = self
                    .cache
                    .as_ref()
                    .expect("cache populated: ensure_pick_cache just returned true");
                let packed = pack(*rgb);
                // Collect (slot, record) for the row, coalesce into runs of
                // CONTIGUOUS SLOTS, then rebuild the full placement for each
                // run from the cache (the color field is strided apart in
                // slot storage — a raw color-only byte range would stomp
                // neighboring fields; a rebuilt-placement range write keeps
                // it to ONE write per run, per chunk).
                let chunk_capacity = self.field.chunk_capacity();
                let mut runs: Vec<(u32, Vec<GlyphPlacement>)> = Vec::new();
                let mut total = 0usize;
                for (i, r) in c.records.iter().enumerate() {
                    if r.row() != row {
                        continue;
                    }
                    let s = c.slot_of[i];
                    if s == u32::MAX {
                        continue;
                    }
                    total += 1;
                    let (mut pos, mut advance, mut height) =
                        ([r.x(), r.y(), r.z()], r.advance(), r.height());
                    // Preserve earlier nudge/scale-glyph edits on this slot.
                    if let Some((p, a, h)) = self.geom_overrides.get(&s) {
                        pos = *p;
                        advance = *a;
                        height = *h;
                    }
                    let inst = GlyphPlacement {
                        position: pos,
                        glyph_id: r.glyph_id(),
                        color: packed,
                        group_id: group_row,
                        item: view,
                        advance,
                        height,
                    };
                    match runs.last_mut() {
                        Some((start, insts))
                            if *start + insts.len() as u32 == s
                                && *start / chunk_capacity == s / chunk_capacity =>
                        {
                            insts.push(inst);
                        }
                        _ => runs.push((s, vec![inst])),
                    }
                }
                let mut bytes = 0u64;
                for (start, insts) in &runs {
                    self.field.write_placements(*start, insts);
                    bytes += insts.len() as u64 * u64::from(self.field.slot_bytes());
                }
                format!(
                    "verb recolor-line: {rel} row {row} — {total} glyphs in {} run(s), {bytes} B uploaded",
                    runs.len()
                )
            }
            Verb::NudgeGlyph(d) => {
                let Some(g) = &glyph else {
                    return format!("verb nudge-glyph: {rel} pick has no glyph");
                };
                let Some(slot) = g.slot else {
                    return format!("verb nudge-glyph: {rel} '{}' is blank (no instance)", g.ch);
                };
                // A Derived slot stores x only (y and z derive from its item
                // in the vertex stage), so only the x component applies there;
                // the reply says what was dropped (2026-10-11: until then the
                // reply claimed all three).
                let x_only = self.field.mode() == super::GlyphFieldMode::Derived;
                let new = if x_only {
                    [g.pos[0] + d[0], g.pos[1], g.pos[2]]
                } else {
                    [g.pos[0] + d[0], g.pos[1] + d[1], g.pos[2] + d[2]]
                };
                self.field.write_position(slot, new);
                self.geom_overrides
                    .entry(slot)
                    .or_insert((new, g.advance, g.height))
                    .0 = new;
                if let Some(h) = &mut self.picked {
                    if let Some(pg) = &mut h.glyph {
                        pg.pos = new;
                    }
                }
                if x_only {
                    let dropped = if d[1] != 0.0 || d[2] != 0.0 {
                        " — y/z nudge not representable in the Derived field (the slot carries x only) — ignored"
                    } else {
                        ""
                    };
                    format!(
                        "verb nudge-glyph: {rel} slot {slot} x -> {:.2} (4 B){dropped}",
                        new[0]
                    )
                } else {
                    format!(
                        "verb nudge-glyph: {rel} slot {slot} pos -> ({:.2},{:.2},{:.2}) (12 B)",
                        new[0], new[1], new[2]
                    )
                }
            }
            Verb::ScaleGlyph(f) => {
                let Some(g) = &glyph else {
                    return format!("verb scale-glyph: {rel} pick has no glyph");
                };
                let Some(slot) = g.slot else {
                    return format!("verb scale-glyph: {rel} '{}' is blank (no instance)", g.ch);
                };
                if self.field.mode() == super::GlyphFieldMode::Derived {
                    // A Derived slot has no advance or height lane: both come
                    // from the atlas table (`write_extent` is a no-op there).
                    return format!(
                        "verb scale-glyph: {rel} slot {slot} x{f} not representable in the Derived field \
                         (advance and height come from the atlas table) — ignored"
                    );
                }
                let new_ah = [g.advance * f, g.height * f];
                self.field.write_extent(slot, new_ah[0], new_ah[1]);
                let ov = self
                    .geom_overrides
                    .entry(slot)
                    .or_insert((g.pos, g.advance, g.height));
                ov.1 = new_ah[0];
                ov.2 = new_ah[1];
                if let Some(h) = &mut self.picked {
                    if let Some(pg) = &mut h.glyph {
                        pg.advance = new_ah[0];
                        pg.height = new_ah[1];
                    }
                }
                format!(
                    "verb scale-glyph: {rel} slot {slot} advance/height -> ({:.2},{:.2}) x{f} (8 B)",
                    new_ah[0], new_ah[1]
                )
            }
            // The group verbs write the group's NODE — one table each (the
            // local row, or the appearance row) — and the row is rebuilt from
            // the tables at once; the next flush uploads it.
            Verb::MoveGroup(d) => {
                if !self.nodes.translate(group_row, *d) {
                    return format!("verb move-group: group {group_row} out of range");
                }
                self.group_node_edited(group_row);
                let off = self
                    .nodes
                    .row(group_row)
                    .expect("a moved group has a row")
                    .cols[0];
                format!(
                    "verb move-group: {rel} group {group_row} offset -> ({:.1},{:.1},{:.1}) (32 B local row)",
                    off[0], off[1], off[2]
                )
            }
            Verb::ScaleGroup(f) => {
                let Some(s) = self.nodes.scale_by(group_row, *f) else {
                    return format!("verb scale-group: group {group_row} out of range");
                };
                self.group_node_edited(group_row);
                format!(
                    "verb scale-group: {rel} group {group_row} scale -> {s:.3} (32 B local row)"
                )
            }
            Verb::TintGroup(rgb) => {
                if !self.nodes.set_tint(group_row, *rgb) {
                    return format!("verb tint-group: group {group_row} out of range");
                }
                self.group_node_edited(group_row);
                format!(
                    "verb tint-group: {rel} group {group_row} tint -> ({:.2},{:.2},{:.2}) (32 B appearance row)",
                    rgb[0], rgb[1], rgb[2]
                )
            }
            Verb::TintCycle => {
                let i = group_row as usize;
                let step = self.tint_step.get(i).copied().unwrap_or(0) + 1;
                if i < self.tint_step.len() {
                    self.tint_step[i] = step;
                }
                let tints = glyph_layout::repo::dir_tints();
                let rgb = tints[(step as usize) % tints.len()];
                let line = self.apply_verb(&Verb::TintGroup(rgb));
                format!("{line} [palette step {step}]")
            }
            Verb::SetGlyphBackground(bg_rgba) => {
                let Some(g) = &glyph else {
                    return format!("verb set-glyph-background: {rel} pick has no glyph");
                };
                let Some(slot) = g.slot else {
                    return format!(
                        "verb set-glyph-background: {rel} '{}' is blank (no instance)",
                        g.ch
                    );
                };
                // The view's group row: the new row inherits its TRS and tint.
                let mut row = self
                    .nodes
                    .row(group_row)
                    .unwrap_or(crate::glyph_scene::GroupRow::identity([0.0; 3]));
                row.cols[5] = *bg_rgba; // Set background color

                if let Some(new_group_row) = self.allocate_group_row(row) {
                    self.field.write_group_id(slot, view, new_group_row);
                    format!("verb set-glyph-background: {rel} row {} col {} slot {slot} -> group {new_group_row}", g.row, g.col)
                } else {
                    format!(
                        "verb set-glyph-background: {rel} out of groups (max {})",
                        self.params
                            .get()
                            .max_groups
                            .max(super::setup::MAX_DYNAMIC_GROUPS)
                    )
                }
            }
            Verb::SetGlyphTransform(t, q, s) => {
                let Some(g) = &glyph else {
                    return format!("verb set-glyph-transform: {rel} pick has no glyph");
                };
                let Some(slot) = g.slot else {
                    return format!(
                        "verb set-glyph-transform: {rel} '{}' is blank (no instance)",
                        g.ch
                    );
                };
                let mut row = self
                    .nodes
                    .row(group_row)
                    .unwrap_or(crate::glyph_scene::GroupRow::identity([0.0; 3]));
                row.cols[0] = [t[0], t[1], t[2], 0.0];
                row.cols[1] = *q;
                row.cols[3] = [s[0], s[1], s[2], row.cols[3][3]];

                if let Some(new_group_row) = self.allocate_group_row(row) {
                    self.field.write_group_id(slot, view, new_group_row);
                    format!("verb set-glyph-transform: {rel} row {} col {} slot {slot} -> group {new_group_row}", g.row, g.col)
                } else {
                    format!(
                        "verb set-glyph-transform: {rel} out of groups (max {})",
                        self.params
                            .get()
                            .max_groups
                            .max(super::setup::MAX_DYNAMIC_GROUPS)
                    )
                }
            }
            Verb::ResetGlyphGroup => {
                let Some(g) = &glyph else {
                    return format!("verb reset-glyph-group: {rel} pick has no glyph");
                };
                let Some(slot) = g.slot else {
                    return format!(
                        "verb reset-glyph-group: {rel} '{}' is blank (no instance)",
                        g.ch
                    );
                };
                // Back to the group row the view draws with.
                self.field.write_group_id(slot, view, group_row);
                format!(
                    "verb reset-glyph-group: {rel} row {} col {} slot {slot} -> group {group_row}",
                    g.row, g.col
                )
            }
            Verb::Library(_) => {
                unreachable!("apply_verb answers the library verbs before the pick check")
            }
            Verb::SetHidden(hide) => {
                if !self
                    .nodes
                    .set_alpha(group_row, if *hide { 0.0 } else { 1.0 })
                {
                    return format!("verb hide/show: group {group_row} out of range");
                }
                self.nodes.rebuild_row(group_row);
                // The cull skips every segment that follows the group.
                if let Some(cull) = &mut self.cull {
                    for segment in self.views.segments_following(group_row) {
                        if let Some(hidden) = cull.hidden.get_mut(segment as usize) {
                            *hidden = *hide;
                        }
                    }
                }
                format!(
                    "verb {}: {rel} group {group_row} (alpha -> {}, 32 B appearance row; cull skips the segment)",
                    if *hide { "hide-group" } else { "show-group" },
                    g_alpha(self.nodes.row(group_row).as_ref()),
                )
            }
            Verb::ToggleHidden => {
                let hidden = self.group_hidden(group_row);
                self.apply_verb(&Verb::SetHidden(!hidden))
            }
        }
    }
}

/// Slab ray-AABB test; returns the entry t (0 when the origin is inside).
pub(super) fn ray_aabb(ro: DVec3, rd: DVec3, min: DVec3, max: DVec3) -> Option<f64> {
    let mut t0 = 0.0f64;
    let mut t1 = f64::MAX;
    for ax in 0..3 {
        let (o, d, lo, hi) = (ro[ax], rd[ax], min[ax], max[ax]);
        if d.abs() < 1e-15 {
            if o < lo || o > hi {
                return None;
            }
        } else {
            let inv = 1.0 / d;
            let (mut ta, mut tb) = ((lo - o) * inv, (hi - o) * inv);
            if ta > tb {
                std::mem::swap(&mut ta, &mut tb);
            }
            t0 = t0.max(ta);
            t1 = t1.min(tb);
            if t0 > t1 {
                return None;
            }
        }
    }
    Some(t0)
}

/// One-line pick report: file, view, the group row it draws with, folded
/// row/col, source line, byte offset, the actual character, and the arena
/// slot.
pub(super) fn format_pick(h: &PickHit, group_row: u32) -> String {
    match &h.glyph {
        Some(g) => format!(
            "pick: {} view={} group={} rec={} row={} col={} line={} byte={} char={:?} slot={} pos=({:.2},{:.2},{:.2})",
            h.rel_path,
            h.view,
            group_row,
            g.record,
            g.row,
            g.col,
            g.line,
            g.byte_off,
            g.ch,
            g.slot.map_or("-".to_string(), |s| s.to_string()),
            g.pos[0],
            g.pos[1],
            g.pos[2],
        ),
        None => format!(
            "pick: {} view={} group={} (file-level pick, no glyph resolved)",
            h.rel_path, h.view, group_row
        ),
    }
}

fn g_alpha(g: Option<&GroupRow>) -> f32 {
    g.map_or(f32::NAN, |g| g.cols[2][3])
}

#[cfg(test)]
mod pick_3d_tests {
    use super::*;

    #[test]
    fn ray_aabb_3d_depth_box() {
        let ro = DVec3::new(0.0, 0.0, 10.0);
        let rd = DVec3::new(0.0, 0.0, -1.0);
        let min = DVec3::new(-1.0, -1.0, -80.0);
        let max = DVec3::new(1.0, 1.0, -20.0);
        let t = ray_aabb(ro, rd, min, max);
        assert!(t.is_some(), "ray along -Z must pierce 3D depth AABB");
        assert!((t.unwrap() - 30.0).abs() < 1e-6);
    }

    /// `allocate_group_row` deduplicates identical 96 B `GroupRow`s in amortized O(1)
    /// and evicts stale map entries when an allocated row is mutated in place.
    #[test]
    fn allocate_group_row_dedups_in_o1_and_evicts_mutated_rows() {
        use crate::atlas::EngineAtlas;
        use crate::glyph_scene::world::{build_world_blocks_scene, WorldBlockSpec};
        use glyph_field::GlyphFieldMode;

        let mut scene = build_world_blocks_scene(
            EngineAtlas::open_default(),
            &[WorldBlockSpec {
                name: "a.rs".into(),
                text: "fn main() {}\n".into(),
                ..Default::default()
            }],
            GlyphFieldMode::Derived,
        );
        let base_len = scene.nodes.len();
        let rows: Vec<GroupRow> = (1..=5u32)
            .map(|k| {
                let mut r = GroupRow::identity([k as f32 * 3.5, 0.0, 0.0]);
                r.cols[2][0] = k as f32 * 0.15;
                r
            })
            .collect();

        let mut expected = [0u32; 5];
        for (i, r) in rows.iter().enumerate() {
            expected[i] = scene.allocate_group_row(*r).expect("alloc group row");
        }
        assert_eq!(scene.nodes.len(), base_len + 5);

        // 10,000 repeated requests across the 5 distinct rows allocate 0 new rows.
        for iter in 0..10_000usize {
            let k = iter % 5;
            assert_eq!(
                scene.allocate_group_row(rows[k]),
                Some(expected[k]),
                "iter {iter} must reuse cached group row"
            );
        }
        assert_eq!(scene.nodes.len(), base_len + 5);

        // Mutate expected[2] in place and flush it into the group table (as verbs and
        // frame prepares do); re-requesting the original rows[2] must evict the stale
        // map entry and allocate a fresh row instead of returning the mutated one.
        assert!(scene.nodes.set_tint(expected[2], [0.95, 0.05, 0.05]));
        let _ = scene.nodes.prepare();
        let fresh = scene
            .allocate_group_row(rows[2])
            .expect("evict stale row and allocate fresh");
        assert_ne!(
            fresh, expected[2],
            "mutated row must not be returned for the old key"
        );
        assert_eq!(scene.nodes.len(), base_len + 6);
        assert_eq!(
            bytemuck::bytes_of(&scene.nodes.row(fresh).expect("fresh row exists")),
            bytemuck::bytes_of(&rows[2]),
            "fresh row holds the exact requested bytes"
        );
    }
}
