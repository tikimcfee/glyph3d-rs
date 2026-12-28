//! Visual-only closing-pane ghost snapshots and exit animations, decoupled from `WmState`.
//!
//! `WmState` removes closed windows on Frame 0 so focus, layout, PTY teardown, and `stagectl tree`
//! stay instant. [`ClosingGhostSet`] retains a lightweight read-only snapshot (reusing the window's
//! last `Arc<UiDrawList>` title bar and `Arc<term_cells::Screen>` with zero cell copies) under a
//! unique synthetic ghost [`WindowId`] (`0xF000_0000_0000_0000 | seq`) and animates a short cubic
//! ease-out exit matching [`PaneTransitionMode`]. Expired, evicted, and cleared ghost IDs are
//! returned to the host so it can call `StageCompositor::forget_window(ghost_id)` with zero GPU
//! terminal-cache leaks.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use glam::{Quat, Vec3};
use glyph_ui::UiDrawList;
use glyph_wm::{Bounds3D, ClipBox, OutputId, Transform3D, WindowId};
use term_cells::Screen;

use crate::anim::{pivot_centered_scale, PaneTransitionMode};

/// Maximum simultaneous closing ghosts retained per output (evicts oldest on overflow).
pub(crate) const MAX_GHOSTS_PER_OUTPUT: usize = 12;

/// High-bit prefix separating synthetic closing-ghost [`WindowId`]s from monotonic `WmState` IDs.
const GHOST_WINDOW_ID_BASE: u64 = 0xF000_0000_0000_0000;
const GHOST_SEQ_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;

/// Exit duration fraction of the user's configured spring duration, clamped to keep closes snappy.
const EXIT_DURATION_SCALE: f32 = 0.72;
const EXIT_DURATION_MIN_SECS: f32 = 0.10;
const EXIT_DURATION_MAX_SECS: f32 = 0.35;
const EXIT_DURATION_FALLBACK_SECS: f32 = 0.22;

/// Minimum opacity required to spawn a closing ghost or keep it alive across frames.
const GHOST_SPAWN_MIN_OPACITY: f32 = 0.01;
const GHOST_ALIVE_MIN_OPACITY: f32 = 0.005;

/// Small `-Z` push applied to tiled closing ghosts so expanding tiled neighbors glide cleanly over
/// them while floating ghosts stay at their own elevated Z layer.
const TILED_GHOST_Z_OFFSET: f32 = 2.0;

/// ScaleFade close parameters (`scale: 1.0 -> 0.90`, `y: 0 -> -6 px`).
const SCALE_FADE_END_SCALE: f32 = 0.90;
const SCALE_FADE_Y_DRIFT: f32 = -6.0;

/// Pop3d close parameters (`scale: 1.0 -> 0.88`, `z: 0 -> -28.0`, `pitch: 0° -> -6°`).
const POP3D_END_SCALE: f32 = 0.88;
const POP3D_Z_DIP: f32 = -28.0;
const POP3D_TILT_DEG: f32 = -6.0;

/// Captured visual state of a window right before `close_surface` tears down its provider.
#[derive(Clone, Debug)]
pub(crate) struct ClosingGhostSnapshot {
    pub output_id: OutputId,
    pub window_id: WindowId,
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub focused: bool,
    pub floating: bool,
    pub fullscreen: bool,
    pub opacity: f32,
    pub title_bar: Arc<UiDrawList>,
    pub screen: Option<(Arc<Screen>, (f32, f32))>,
    pub ui_draw_list: Option<Arc<UiDrawList>>,
    pub label: String,
}

/// Ready-to-render animated closing-ghost slab for `app/render/prepare.rs` to convert into a
/// `WindowDraw` (preserving `focused` so closing the focused pane never pops into unfocused
/// blur/dim on Frame 0, with `urgent: false`, `kill_arm_progress: 0.0`, `selection: None`,
/// `overlays: &[]`).
#[derive(Clone, Debug)]
pub(crate) struct ClosingGhostDraw {
    pub ghost_id: WindowId,
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub focused: bool,
    pub floating: bool,
    pub fullscreen: bool,
    pub opacity: f32,
    pub title_bar: Arc<UiDrawList>,
    pub screen: Option<(Arc<Screen>, (f32, f32))>,
    pub ui_draw_list: Option<Arc<UiDrawList>>,
    pub label: String,
}

#[derive(Clone, Debug)]
struct ClosingPaneGhost {
    ghost_id: WindowId,
    source_window: WindowId,
    mode: PaneTransitionMode,
    start_transform: Transform3D,
    bounds: Bounds3D,
    clip_bounds: Bounds3D,
    had_clip: bool,
    focused: bool,
    floating: bool,
    fullscreen: bool,
    start_opacity: f32,
    elapsed: f32,
    duration: f32,
    title_bar: Arc<UiDrawList>,
    screen: Option<(Arc<Screen>, (f32, f32))>,
    ui_draw_list: Option<Arc<UiDrawList>>,
    label: String,
}

impl ClosingPaneGhost {
    #[inline]
    fn progress(&self) -> f32 {
        if self.duration <= 0.0 {
            1.0
        } else {
            (self.elapsed / self.duration).clamp(0.0, 1.0)
        }
    }

    #[inline]
    fn current_opacity(&self) -> f32 {
        let e = ease_out_cubic(self.progress());
        (self.start_opacity * (1.0 - e)).clamp(0.0, 1.0)
    }

    #[inline]
    fn is_expired(&self) -> bool {
        self.progress() >= 1.0 || self.current_opacity() <= GHOST_ALIVE_MIN_OPACITY
    }

    fn to_draw(&self) -> ClosingGhostDraw {
        let e = ease_out_cubic(self.progress());
        let opacity = (self.start_opacity * (1.0 - e)).clamp(0.0, 1.0);
        let (transform, clip) = match self.mode {
            PaneTransitionMode::ScaleFade => {
                let scale_factor = 1.0 + (SCALE_FADE_END_SCALE - 1.0) * e;
                let mut transform =
                    pivot_centered_scale(self.start_transform, self.clip_bounds, scale_factor);
                transform.translation.y += SCALE_FADE_Y_DRIFT * e;
                let clip = self
                    .had_clip
                    .then(|| ClipBox::from_slab(transform, self.clip_bounds));
                (transform, clip)
            }
            PaneTransitionMode::Unfurl => {
                let transform = self.start_transform;
                let remaining = (1.0 - e).clamp(0.0, 1.0);
                let unfurl_bounds = Bounds3D::volume(
                    (self.clip_bounds.width * remaining).max(0.0),
                    self.clip_bounds.height,
                    self.clip_bounds.depth,
                );
                let clip = Some(ClipBox::from_slab(transform, unfurl_bounds));
                (transform, clip)
            }
            PaneTransitionMode::Pop3d => {
                let scale_factor = 1.0 + (POP3D_END_SCALE - 1.0) * e;
                let pitch_rad = POP3D_TILT_DEG.to_radians() * e;
                let new_rot =
                    (Quat::from_rotation_x(pitch_rad) * self.start_transform.rotation).normalize();
                let new_scale = self.start_transform.scale * scale_factor;
                let center_local = Vec3::new(
                    self.clip_bounds.width * 0.5,
                    -self.clip_bounds.height * 0.5,
                    0.0,
                );
                let old_center = self.start_transform.transform_point(center_local);
                // Keep every corner of the pitched slab behind `start_z + POP3D_Z_DIP * e` so a
                // receding tiled ghost never pokes through active neighbors or floating windows
                // under reverse-Z depth testing.
                let z_clearance = self.clip_bounds.height * 0.5 * new_scale * pitch_rad.sin().abs();
                let z_offset = POP3D_Z_DIP * e - z_clearance;
                let new_translation = old_center + Vec3::new(0.0, 0.0, z_offset)
                    - new_rot * (center_local * new_scale);
                let transform = Transform3D {
                    translation: new_translation,
                    rotation: new_rot,
                    scale: new_scale,
                };
                let clip = self
                    .had_clip
                    .then(|| ClipBox::from_slab(transform, self.clip_bounds));
                (transform, clip)
            }
            PaneTransitionMode::Off => (
                self.start_transform,
                self.had_clip
                    .then(|| ClipBox::from_slab(self.start_transform, self.clip_bounds)),
            ),
        };
        ClosingGhostDraw {
            ghost_id: self.ghost_id,
            transform,
            bounds: self.bounds,
            clip,
            focused: self.focused,
            floating: self.floating,
            fullscreen: self.fullscreen,
            opacity,
            title_bar: Arc::clone(&self.title_bar),
            screen: self
                .screen
                .as_ref()
                .map(|(scr, cell)| (Arc::clone(scr), *cell)),
            ui_draw_list: self.ui_draw_list.as_ref().map(Arc::clone),
            label: self.label.clone(),
        }
    }
}

/// Per-output tracker for visual-only closing-pane ghosts.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClosingGhostSet {
    by_output: HashMap<OutputId, VecDeque<ClosingPaneGhost>>,
    next_seq: u64,
}

impl ClosingGhostSet {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_ghost_id(&mut self) -> WindowId {
        self.next_seq = self.next_seq.wrapping_add(1) & GHOST_SEQ_MASK;
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        WindowId(GHOST_WINDOW_ID_BASE | self.next_seq)
    }

    /// Spawn a visual-only closing ghost for a closed window.
    ///
    /// Does nothing (returning empty) when animations are disabled, `mode == Off`, opacity is
    /// already invisible (`<= 0.01`), geometry is degenerate/non-finite, or a ghost for the same
    /// `snap.window_id` is already active on `snap.output_id`.
    ///
    /// Enforces [`MAX_GHOSTS_PER_OUTPUT`] by evicting the oldest ghost(s) on `snap.output_id` and
    /// returning their synthetic `ghost_id`s so the host can call `compositor.forget_window`.
    pub fn spawn(
        &mut self,
        snap: ClosingGhostSnapshot,
        mode: PaneTransitionMode,
        duration_secs: f32,
        anim_enabled: bool,
    ) -> Vec<WindowId> {
        if !anim_enabled
            || mode == PaneTransitionMode::Off
            || !snap.opacity.is_finite()
            || snap.opacity <= GHOST_SPAWN_MIN_OPACITY
            || !snap.bounds.width.is_finite()
            || !snap.bounds.height.is_finite()
            || snap.bounds.width <= 0.0
            || snap.bounds.height <= 0.0
            || !snap.transform.translation.is_finite()
            || !snap.transform.rotation.is_finite()
            || !snap.transform.scale.is_finite()
            || snap.transform.scale <= 0.0
        {
            return Vec::new();
        }

        if self
            .by_output
            .get(&snap.output_id)
            .is_some_and(|q| q.iter().any(|g| g.source_window == snap.window_id))
        {
            return Vec::new();
        }

        let ghost_id = self.alloc_ghost_id();
        let clip_bounds = snap.clip.map_or(snap.bounds, |c| {
            extract_clip_bounds(c, snap.transform, snap.bounds)
        });
        let mut start_transform = snap.transform;
        start_transform.rotation = start_transform.rotation.normalize();
        if !snap.floating {
            start_transform.translation.z -= TILED_GHOST_Z_OFFSET;
        }

        let ghost = ClosingPaneGhost {
            ghost_id,
            source_window: snap.window_id,
            mode,
            start_transform,
            bounds: snap.bounds,
            clip_bounds,
            had_clip: snap.clip.is_some(),
            focused: snap.focused,
            floating: snap.floating,
            fullscreen: snap.fullscreen,
            start_opacity: snap.opacity.clamp(0.0, 1.0),
            elapsed: 0.0,
            duration: exit_duration(duration_secs),
            title_bar: snap.title_bar,
            screen: snap.screen,
            ui_draw_list: snap.ui_draw_list,
            label: snap.label,
        };

        let queue = self.by_output.entry(snap.output_id).or_default();
        let mut evicted = Vec::new();
        while queue.len() >= MAX_GHOSTS_PER_OUTPUT {
            if let Some(old) = queue.pop_front() {
                evicted.push(old.ghost_id);
            }
        }
        queue.push_back(ghost);
        evicted
    }

    /// Whether `output_id` currently has any active closing-pane ghosts awaiting frames.
    #[must_use]
    pub fn has_pending(&self, output_id: OutputId) -> bool {
        self.by_output
            .get(&output_id)
            .is_some_and(|q| !q.is_empty())
    }

    /// Advance all closing ghosts on `output_id` by `dt_secs`, leaving sibling outputs untouched.
    ///
    /// Returns `(still_pending, expired_ghost_ids)`:
    /// - `still_pending` is `true` iff at least one ghost remains active on `output_id` after the
    ///   step (`false` when settled or when `!anim_enabled`).
    /// - `expired_ghost_ids` lists every ghost dropped on this step so the host can call
    ///   `StageCompositor::forget_window(ghost_id)` immediately with zero GPU cache leaks.
    pub fn step_output(
        &mut self,
        output_id: OutputId,
        dt_secs: f32,
        anim_enabled: bool,
    ) -> (bool, Vec<WindowId>) {
        if !anim_enabled {
            return (false, self.clear_output(output_id));
        }
        let Some(queue) = self.by_output.get_mut(&output_id) else {
            return (false, Vec::new());
        };
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs
        } else {
            0.0
        };
        let mut expired = Vec::new();
        queue.retain_mut(|ghost| {
            ghost.elapsed += dt;
            if ghost.is_expired() {
                expired.push(ghost.ghost_id);
                false
            } else {
                true
            }
        });
        let still_pending = !queue.is_empty();
        if !still_pending {
            self.by_output.remove(&output_id);
        }
        (still_pending, expired)
    }

    /// Shift all active ghosts on `output_id` uniformly by `delta` when `WmState` emits
    /// `WorldOriginShift` so closing ghosts stay screen-locked with zero visual jump.
    pub fn shift_output(&mut self, output_id: OutputId, delta: Vec3) {
        if !delta.is_finite() || delta == Vec3::ZERO {
            return;
        }
        if let Some(queue) = self.by_output.get_mut(&output_id) {
            for ghost in queue.iter_mut() {
                ghost.start_transform.translation += delta;
            }
        }
    }

    /// Drop every closing ghost on `output_id` and return their synthetic `ghost_id`s.
    pub fn clear_output(&mut self, output_id: OutputId) -> Vec<WindowId> {
        self.by_output
            .remove(&output_id)
            .map(|q| q.into_iter().map(|g| g.ghost_id).collect())
            .unwrap_or_default()
    }

    /// Drop every closing ghost across all outputs and return their synthetic `ghost_id`s.
    pub fn clear_all(&mut self) -> Vec<WindowId> {
        let mut expired = Vec::new();
        for (_, queue) in self.by_output.drain() {
            expired.extend(queue.into_iter().map(|g| g.ghost_id));
        }
        expired
    }

    /// Build animated draw snapshots for every active ghost on `output_id` (oldest first).
    #[must_use]
    pub fn draws_for_output(&self, output_id: OutputId) -> Vec<ClosingGhostDraw> {
        self.by_output
            .get(&output_id)
            .map(|q| q.iter().map(ClosingPaneGhost::to_draw).collect())
            .unwrap_or_default()
    }
}

#[inline]
fn exit_duration(duration_secs: f32) -> f32 {
    let raw = if duration_secs.is_finite() {
        duration_secs * EXIT_DURATION_SCALE
    } else {
        EXIT_DURATION_FALLBACK_SECS
    };
    raw.clamp(EXIT_DURATION_MIN_SECS, EXIT_DURATION_MAX_SECS)
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Recover slot-clamped `(width, height)` extents from an existing slab [`ClipBox`] so closing
/// ghosts of oversized `min_width`/`min_height` panes never unclip into neighboring columns.
fn extract_clip_bounds(clip: ClipBox, transform: Transform3D, bounds: Bounds3D) -> Bounds3D {
    let scale = transform.scale.abs();
    if !scale.is_finite() || scale < 1e-6 {
        return bounds;
    }
    let m = clip.world_to_unit;
    let row0_len = Vec3::new(m.x_axis.x, m.y_axis.x, m.z_axis.x).length();
    let row1_len = Vec3::new(m.x_axis.y, m.y_axis.y, m.z_axis.y).length();
    let w = if row0_len.is_finite() && row0_len > 1e-6 {
        (2.0 / (row0_len * scale)).clamp(0.0, bounds.width)
    } else {
        bounds.width
    };
    let h = if row1_len.is_finite() && row1_len > 1e-6 {
        (2.0 / (row1_len * scale)).clamp(0.0, bounds.height)
    } else {
        bounds.height
    };
    Bounds3D::volume(w, h, bounds.depth)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(
        output_id: OutputId,
        window_id: WindowId,
        floating: bool,
    ) -> ClosingGhostSnapshot {
        let transform = Transform3D {
            translation: Vec3::new(120.0, -40.0, if floating { 8.0 } else { 0.0 }),
            rotation: Quat::IDENTITY,
            scale: 1.0,
        };
        let bounds = Bounds3D::flat(800.0, 600.0);
        ClosingGhostSnapshot {
            output_id,
            window_id,
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused: false,
            floating,
            fullscreen: false,
            opacity: 1.0,
            title_bar: Arc::new(UiDrawList::default()),
            screen: Some((Arc::new(Screen::new(80, 24)), (8.0, 16.0))),
            ui_draw_list: None,
            label: format!("pane-{}", window_id.0),
        }
    }

    #[test]
    fn off_mode_disabled_and_invisible_spawn_nothing() {
        let out = OutputId(1);
        let mut set = ClosingGhostSet::new();

        assert!(set
            .spawn(
                sample_snapshot(out, WindowId(1), false),
                PaneTransitionMode::Off,
                0.28,
                true,
            )
            .is_empty());
        assert!(!set.has_pending(out));

        assert!(set
            .spawn(
                sample_snapshot(out, WindowId(2), false),
                PaneTransitionMode::ScaleFade,
                0.28,
                false,
            )
            .is_empty());
        assert!(!set.has_pending(out));

        let mut invisible = sample_snapshot(out, WindowId(3), false);
        invisible.opacity = 0.005;
        assert!(set
            .spawn(invisible, PaneTransitionMode::ScaleFade, 0.28, true)
            .is_empty());
        assert!(!set.has_pending(out));
        assert!(set.draws_for_output(out).is_empty());
    }

    #[test]
    fn scale_fade_ghost_shrinks_around_visual_center_drifts_and_settles_to_zero_hz() {
        let out = OutputId(1);
        let snap = sample_snapshot(out, WindowId(10), false);
        let orig_screen = Arc::clone(&snap.screen.as_ref().unwrap().0);
        let orig_tb = Arc::clone(&snap.title_bar);
        let orig_center = snap.transform.transform_point(Vec3::new(
            snap.bounds.width * 0.5,
            -snap.bounds.height * 0.5,
            0.0,
        ));

        let mut set = ClosingGhostSet::new();
        assert!(set
            .spawn(snap.clone(), PaneTransitionMode::ScaleFade, 0.28, true)
            .is_empty());
        assert!(set.has_pending(out));

        // Frame 0: tiled ghost sits at z - 2.0, full opacity, synthetic ghost id, zero-copy Arcs.
        let d0 = set.draws_for_output(out);
        assert_eq!(d0.len(), 1);
        let ghost_id = d0[0].ghost_id;
        assert_ne!(ghost_id, WindowId(10));
        assert_eq!(ghost_id.0 & GHOST_WINDOW_ID_BASE, GHOST_WINDOW_ID_BASE);
        assert!(
            (d0[0].transform.translation.z - (snap.transform.translation.z - 2.0)).abs() < 1e-4
        );
        assert!(Arc::ptr_eq(&d0[0].title_bar, &orig_tb));
        assert!(Arc::ptr_eq(&d0[0].screen.as_ref().unwrap().0, &orig_screen));
        assert_eq!(d0[0].label, "pane-10");
        assert!(!d0[0].floating);
        assert!(!d0[0].fullscreen);

        // Mid-flight step: centered scale shrinks toward 0.90, Y drifts downward (-6 px), opacity fades.
        let (still, expired) = set.step_output(out, 0.06, true);
        assert!(still);
        assert!(expired.is_empty());
        let mid = &set.draws_for_output(out)[0];
        assert!(mid.transform.scale < 1.0 && mid.transform.scale > SCALE_FADE_END_SCALE);
        assert!(mid.opacity < 1.0 && mid.opacity > 0.0);
        let mid_center = mid.transform.transform_point(Vec3::new(
            mid.bounds.width * 0.5,
            -mid.bounds.height * 0.5,
            0.0,
        ));
        assert!(
            (mid_center.x - orig_center.x).abs() < 1e-3,
            "ScaleFade ghost must keep horizontal center invariant: {} vs {}",
            mid_center.x,
            orig_center.x
        );
        assert!(
            mid_center.y < orig_center.y && mid_center.y > orig_center.y + SCALE_FADE_Y_DRIFT,
            "ScaleFade ghost center Y should drift smoothly down by up to 6 px: {} vs {}",
            mid_center.y,
            orig_center.y
        );
        assert!(mid.clip.expect("clip").contains_world(mid_center));

        // Advance until expiry: returns ghost_id once and reaches 0 Hz idle.
        let mut all_expired = Vec::new();
        for _ in 0..40 {
            let (pending, exp) = set.step_output(out, 1.0 / 60.0, true);
            all_expired.extend(exp);
            if !pending {
                break;
            }
        }
        assert_eq!(all_expired, vec![ghost_id]);
        assert!(!set.has_pending(out));
        assert!(set.draws_for_output(out).is_empty());
        assert_eq!(set.step_output(out, 1.0 / 60.0, true), (false, Vec::new()));
    }

    #[test]
    fn unfurl_ghost_collapses_clip_width_at_crisp_1_to_1_scale() {
        let out = OutputId(2);
        let snap = sample_snapshot(out, WindowId(20), true);
        let orig_z = snap.transform.translation.z;
        let mut set = ClosingGhostSet::new();
        assert!(set
            .spawn(snap.clone(), PaneTransitionMode::Unfurl, 0.30, true)
            .is_empty());

        // Floating ghost preserves its own Z layer verbatim.
        let d0 = &set.draws_for_output(out)[0];
        assert_eq!(d0.transform.translation.z, orig_z);
        assert!(d0.floating);

        let (still, expired) = set.step_output(out, 0.08, true);
        assert!(still && expired.is_empty());
        let mid = &set.draws_for_output(out)[0];
        // Scale and translation stay 1:1 untouched (zero text distortion).
        assert_eq!(mid.transform, snap.transform);
        assert!(mid.opacity < 1.0 && mid.opacity > 0.0);

        let clip = mid.clip.expect("unfurl clip");
        let left_pt = mid.transform.transform_point(Vec3::new(10.0, -300.0, 0.0));
        let right_pt = mid.transform.transform_point(Vec3::new(780.0, -300.0, 0.0));
        assert!(
            clip.contains_world(left_pt),
            "leading left edge must stay visible mid-unfurl-close"
        );
        assert!(
            !clip.contains_world(right_pt),
            "trailing right edge must be clipped away mid-unfurl-close"
        );
    }

    #[test]
    fn pop3d_ghost_dips_in_z_tilts_negative_pitch_and_stays_behind_active_plane() {
        let out = OutputId(3);
        let snap = sample_snapshot(out, WindowId(30), false);
        let orig_center = snap.transform.transform_point(Vec3::new(
            snap.bounds.width * 0.5,
            -snap.bounds.height * 0.5,
            0.0,
        ));

        let mut set = ClosingGhostSet::new();
        assert!(set
            .spawn(snap.clone(), PaneTransitionMode::Pop3d, 0.30, true)
            .is_empty());

        let (still, expired) = set.step_output(out, 0.06, true);
        assert!(still && expired.is_empty());
        let mid = &set.draws_for_output(out)[0];
        assert!(mid.transform.scale < 1.0 && mid.transform.scale > POP3D_END_SCALE);
        assert!(mid.transform.translation.z < snap.transform.translation.z - TILED_GHOST_Z_OFFSET);
        assert!(
            mid.transform
                .rotation
                .angle_between(snap.transform.rotation)
                > 1e-3,
            "Pop3d ghost must apply pitch tilt"
        );
        // Pitch sign is negative around +X (top tilts away).
        assert!(mid.transform.rotation.x < 0.0);

        // Center XY remains locked while every corner stays strictly behind active z = 0.
        let mid_center = mid.transform.transform_point(Vec3::new(
            mid.bounds.width * 0.5,
            -mid.bounds.height * 0.5,
            0.0,
        ));
        assert!((mid_center.x - orig_center.x).abs() < 1e-3);
        assert!((mid_center.y - orig_center.y).abs() < 1e-3);
        for (lx, ly) in [
            (0.0, 0.0),
            (mid.bounds.width, 0.0),
            (0.0, -mid.bounds.height),
            (mid.bounds.width, -mid.bounds.height),
        ] {
            let corner = mid.transform.transform_point(Vec3::new(lx, ly, 0.0));
            assert!(
                corner.z < -TILED_GHOST_Z_OFFSET,
                "tilted tiled closing ghost corner ({lx}, {ly}) poked to z={} (must stay behind active z=0)",
                corner.z
            );
        }
    }

    #[test]
    fn world_origin_shift_translates_ghosts_and_clips_without_touching_sibling_outputs() {
        let out1 = OutputId(1);
        let out2 = OutputId(2);
        let mut set = ClosingGhostSet::new();
        set.spawn(
            sample_snapshot(out1, WindowId(1), false),
            PaneTransitionMode::Unfurl,
            0.30,
            true,
        );
        set.spawn(
            sample_snapshot(out2, WindowId(2), false),
            PaneTransitionMode::ScaleFade,
            0.30,
            true,
        );
        let _ = set.step_output(out1, 0.05, true);
        let _ = set.step_output(out2, 0.05, true);

        let before1 = set.draws_for_output(out1)[0].clone();
        let before2 = set.draws_for_output(out2)[0].clone();
        let probe_inside = before1
            .transform
            .transform_point(Vec3::new(20.0, -300.0, 0.0));
        assert!(before1.clip.unwrap().contains_world(probe_inside));

        let delta = Vec3::new(1400.0, -250.0, 0.0);
        set.shift_output(out1, delta);

        let after1 = &set.draws_for_output(out1)[0];
        let after2 = &set.draws_for_output(out2)[0];
        assert!(
            (after1.transform.translation - (before1.transform.translation + delta)).length()
                < 1e-4
        );
        assert!(
            after1.clip.unwrap().contains_world(probe_inside + delta),
            "shifted clip box must contain shifted interior point"
        );
        assert!(
            !after1.clip.unwrap().contains_world(probe_inside),
            "shifted clip box must no longer contain unshifted origin point"
        );
        assert_eq!(after2.transform, before2.transform);
    }

    #[test]
    fn cap_eviction_and_clear_return_evicted_and_cleared_ghost_ids() {
        let out1 = OutputId(1);
        let out2 = OutputId(2);
        let mut set = ClosingGhostSet::new();

        let mut spawned_ids = Vec::new();
        let mut evicted_ids = Vec::new();
        for i in 1..=(MAX_GHOSTS_PER_OUTPUT as u64 + 5) {
            let ev = set.spawn(
                sample_snapshot(out1, WindowId(i), false),
                PaneTransitionMode::ScaleFade,
                0.30,
                true,
            );
            evicted_ids.extend(ev);
            let draws = set.draws_for_output(out1);
            assert!(draws.len() <= MAX_GHOSTS_PER_OUTPUT);
            spawned_ids.push(draws.last().unwrap().ghost_id);
        }

        // Oldest 5 ghosts were evicted in FIFO order.
        assert_eq!(evicted_ids.len(), 5);
        assert_eq!(evicted_ids, spawned_ids[..5]);
        assert_eq!(set.draws_for_output(out1).len(), MAX_GHOSTS_PER_OUTPUT);

        // Sibling output has its own independent cap and survives clear_output(out1).
        assert!(set
            .spawn(
                sample_snapshot(out2, WindowId(99), false),
                PaneTransitionMode::Pop3d,
                0.30,
                true,
            )
            .is_empty());
        let out2_id = set.draws_for_output(out2)[0].ghost_id;

        let cleared1 = set.clear_output(out1);
        assert_eq!(cleared1, spawned_ids[5..]);
        assert!(!set.has_pending(out1));
        assert!(set.has_pending(out2));

        // Disabling animations drops remaining ghosts immediately and returns their IDs.
        let (pending, expired) = set.step_output(out2, 1.0 / 60.0, false);
        assert!(!pending);
        assert_eq!(expired, vec![out2_id]);
        assert!(!set.has_pending(out2));

        // clear_all drains across all outputs.
        set.spawn(
            sample_snapshot(out1, WindowId(200), false),
            PaneTransitionMode::ScaleFade,
            0.30,
            true,
        );
        set.spawn(
            sample_snapshot(out2, WindowId(201), false),
            PaneTransitionMode::Unfurl,
            0.30,
            true,
        );
        let cleared_all = set.clear_all();
        assert_eq!(cleared_all.len(), 2);
        assert!(!set.has_pending(out1));
        assert!(!set.has_pending(out2));
    }

    #[test]
    fn slot_clamped_clip_bounds_are_preserved_on_closing_ghosts() {
        let out = OutputId(1);
        let mut snap = sample_snapshot(out, WindowId(50), false);
        // Oversized min_width window: bounds.width = 1200, slot clip = 600.
        snap.bounds = Bounds3D::flat(1200.0, 600.0);
        snap.clip = Some(ClipBox::from_slab(
            snap.transform,
            Bounds3D::flat(600.0, 600.0),
        ));

        let mut set = ClosingGhostSet::new();
        set.spawn(snap, PaneTransitionMode::ScaleFade, 0.30, true);
        let draw = &set.draws_for_output(out)[0];
        let clip = draw.clip.expect("clip");
        let inside_slot = draw
            .transform
            .transform_point(Vec3::new(500.0, -300.0, 0.0));
        let outside_slot = draw
            .transform
            .transform_point(Vec3::new(900.0, -300.0, 0.0));
        assert!(clip.contains_world(inside_slot));
        assert!(
            !clip.contains_world(outside_slot),
            "closing ghost of min_width-clamped window must not unclip into neighbor column"
        );
    }

    #[test]
    fn duplicate_window_id_spawn_is_ignored_and_duration_clamps_bounded() {
        let out = OutputId(1);
        let mut set = ClosingGhostSet::new();
        set.spawn(
            sample_snapshot(out, WindowId(77), false),
            PaneTransitionMode::ScaleFade,
            10.0,
            true,
        );
        // Re-spawning same source window ID is a no-op.
        assert!(set
            .spawn(
                sample_snapshot(out, WindowId(77), false),
                PaneTransitionMode::ScaleFade,
                10.0,
                true,
            )
            .is_empty());
        assert_eq!(set.draws_for_output(out).len(), 1);

        // Even with duration_secs = 10.0, exit_duration clamps to 0.35s so 0.36s expires cleanly.
        let (pending, expired) = set.step_output(out, 0.36, true);
        assert!(!pending);
        assert_eq!(expired.len(), 1);
    }
}
