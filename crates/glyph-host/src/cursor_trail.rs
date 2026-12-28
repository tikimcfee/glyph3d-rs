//! Per-output terminal cursor comet-trail spring tracker (`CursorTrailController`).
//!
//! Resolves the focused terminal's active cursor rectangle into Stage world space (`+X` right,
//! `+Y` up) and drives a Rex-style fast-head / lagged-tapering-tail comet trail using
//! `glyph-motion` closed-form critically damped springs:
//! - Cross-pane focus switches (`prev.window_id != cur.window_id`) always launch a comet from the
//!   previous cursor center to the new cursor center (when world distance `>= 2.0 px`).
//! - Intra-pane moves launch ONLY when cell Manhattan distance `|dc| + |dr| >= 2`, keeping
//!   character-by-character typing completely noise-free while lighting up `Ctrl+L`, Enter-to-col-0,
//!   Home/End, Vim jumps, and mouse-click jumps.
//! - Chained mid-flight jumps preserve the live tail position and velocity via
//!   [`glyph_motion::retarget_at`], and `WmEffect::WorldOriginShift` translates all stored world
//!   coordinates and active spring segments uniformly without perturbing velocity or settle clock.
//! - Once the tail converges within `0.75 px` (and settled velocity, or [`MAX_SETTLE`]), the trail
//!   clears and returns `false` for strict 0 Hz idle at rest.

#![cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into app/ during t705 integration")
)]

use glam::{Mat4, Vec3};
use glyph_compose::batch::{slab_model, unpack_rgba, z};
use glyph_compose::CursorTrailDraw;
use glyph_motion::{omega, pose, retarget_at, segment, Segment, Spring, MAX_SETTLE};
use glyph_wm::{Transform3D, WindowId};
use term_cells::{CursorShape, Screen};

use crate::live_config::CursorTrailMode;

/// Minimum world-space jump distance (logical px) required to launch a comet trail.
const MIN_TRIGGER_DIST_PX: f32 = 2.0;

/// Distance threshold (logical px) below which the tail has converged to the head and draws nothing.
const SETTLE_DIST_PX: f32 = 0.75;

/// Remaining tail-to-head distance (logical px) over which opacity linearly dissolves to `0.0`.
const FADE_OUT_DIST_PX: f32 = 12.0;

/// Tail tip width fraction relative to head directional radius (`CursorTrailDraw::tail_scale`).
const DEFAULT_TAIL_SCALE: f32 = 0.08;

/// Soft outer halo width in logical px (`CursorTrailDraw::glow_px`).
const DEFAULT_GLOW_PX: f32 = 3.5;

/// Maximum per-step time delta (seconds) so frame hiccups cannot teleport past the animation.
const MAX_STEP_DT_SECS: f32 = 0.1;

/// Minimum allowed comet spring settle duration (seconds).
const MIN_DURATION_SECS: f32 = 0.02;

/// Maximum allowed comet spring settle duration (seconds).
const MAX_DURATION_SECS: f32 = 2.0;

/// Fallback comet spring settle duration (seconds) when given non-finite input.
const DEFAULT_DURATION_SECS: f32 = 0.18;

/// Squared live velocity floor (`(px/s)^2`) keeping an already-moving mid-flight tail active if a
/// rapid reversal aims back near its current position.
const MIN_MIDFLIGHT_SPEED_SQ: f32 = 1.0;

/// Squared center delta (`px^2`) below which a stationary head skips re-segmenting an active trail.
const HEAD_TARGET_EPS_SQ: f32 = 1e-6;

/// Snapshot of the focused terminal's cursor rectangle in Stage world space (`+X` right, `+Y` up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ObservedCursor {
    pub window_id: WindowId,
    /// Resolved head column (already snapped left for wide-glyph trailing cells).
    pub col: u16,
    pub row: u16,
    /// Column span (`1` for narrow cells, `2` for wide glyphs).
    pub span_cols: u8,
    /// Exact world-space top-left origin `(x, y, z)` (`+X` right, `+Y` up) of the cursor rectangle.
    pub head_origin: Vec3,
    /// Logical `(width, height)` of the cursor rectangle.
    pub head_size: (f32, f32),
    /// sRGB RGBA cursor color in `[0.0, 1.0]`.
    pub color: [f32; 4],
}

impl ObservedCursor {
    /// World-space center `(x, y, z)` of this cursor rectangle (`+X` right, `+Y` up).
    #[inline]
    #[must_use]
    pub fn head_center(&self) -> Vec3 {
        rect_center(self.head_origin, self.head_size)
    }

    #[inline]
    fn is_valid(&self) -> bool {
        self.head_origin.is_finite()
            && self.head_size.0.is_finite()
            && self.head_size.1.is_finite()
            && self.head_size.0 > 0.0
            && self.head_size.1 > 0.0
            && self.color.iter().all(|c| c.is_finite())
    }
}

#[inline]
fn rect_center(origin: Vec3, size: (f32, f32)) -> Vec3 {
    Vec3::new(origin.x + 0.5 * size.0, origin.y - 0.5 * size.1, origin.z)
}

#[inline]
fn sanitize_spring(duration_secs: f32) -> Spring {
    let d = if duration_secs.is_finite() {
        duration_secs.clamp(MIN_DURATION_SECS, MAX_DURATION_SECS)
    } else {
        DEFAULT_DURATION_SECS
    };
    Spring::new(d, 0.0)
}

/// Resolve the focused terminal's active cursor rectangle into Stage world space (`+X` right,
/// `+Y` up), matching `glyph-compose`'s exact slab model and wide-glyph snapping rules.
///
/// Returns `None` if the cursor is hidden, out of bounds, has non-finite/non-positive cell size
/// or transform scale, or has a degenerate/non-finite transform.
#[must_use]
pub(crate) fn resolve_terminal_cursor_world(
    win_id: WindowId,
    transform: Transform3D,
    content_origin: (f32, f32),
    screen: &Screen,
    cell_size: (f32, f32),
) -> Option<ObservedCursor> {
    let cursor = screen.cursor;
    let (cw, ch) = cell_size;
    if !cursor.visible
        || screen.cols == 0
        || screen.rows == 0
        || cursor.col >= screen.cols
        || cursor.row >= screen.rows
        || !cw.is_finite()
        || !ch.is_finite()
        || cw <= 0.0
        || ch <= 0.0
        || !content_origin.0.is_finite()
        || !content_origin.1.is_finite()
        || !transform.translation.is_finite()
        || !transform.rotation.is_finite()
        || !transform.scale.is_finite()
        || transform.scale <= 0.0
    {
        return None;
    }
    let rot_len_sq = transform.rotation.length_squared();
    if !rot_len_sq.is_finite() || rot_len_sq <= 1e-12 {
        return None;
    }
    let rotation = transform.rotation.normalize();
    let safe_transform = Transform3D {
        rotation,
        ..transform
    };

    let cols = usize::from(screen.cols);
    let row = usize::from(cursor.row);
    let col = usize::from(cursor.col);
    let row_start = row.checked_mul(cols)?;
    let row_end = row_start.checked_add(cols)?;
    let cells = screen.cells.get(row_start..row_end)?;
    let cell = cells.get(col)?;

    let (head_col, span_cols) = if cursor.wide_tail && cursor.col > 0 {
        (cursor.col - 1, 2u8)
    } else if cell.width == 2 {
        (cursor.col, 2u8)
    } else if cell.width == 0 && col > 0 && cells[col - 1].width == 2 {
        (cursor.col - 1, 2u8)
    } else {
        (cursor.col, 1u8)
    };

    let x = f32::from(head_col) * cw;
    let y = f32::from(cursor.row) * ch;
    let span = f32::from(span_cols.max(1));
    let (local_x, local_y, local_w, local_h) = match cursor.shape {
        CursorShape::Block | CursorShape::BlockHollow => (x, y, span * cw, ch),
        // Give Bar cursors a crisp, visibly substantial comet head without exceeding the cell.
        CursorShape::Bar => (x, y, (0.25 * cw).max(2.0).min(cw), ch),
        CursorShape::Underline => {
            let h = (0.12 * ch).max(2.0).min(ch);
            (x, y + (ch - h), span * cw, h)
        }
    };

    let local_z = z::CONTENT + z::TERM_CURSOR;
    let model = slab_model(safe_transform)
        * Mat4::from_translation(Vec3::new(content_origin.0, content_origin.1, 0.0));
    let world_center = model.transform_point3(Vec3::new(
        local_x + 0.5 * local_w,
        local_y + 0.5 * local_h,
        local_z,
    ));
    let head_size = (
        local_w * safe_transform.scale,
        local_h * safe_transform.scale,
    );
    let head_origin = Vec3::new(
        world_center.x - 0.5 * head_size.0,
        world_center.y + 0.5 * head_size.1,
        world_center.z,
    );
    if !world_center.is_finite()
        || !head_origin.is_finite()
        || !head_size.0.is_finite()
        || !head_size.1.is_finite()
        || head_size.0 <= 0.0
        || head_size.1 <= 0.0
    {
        return None;
    }

    let packed_color = if screen.cursor_color >> 24 != 0 {
        screen.cursor_color
    } else {
        screen.default_fg | 0xFF00_0000
    };
    let color = unpack_rgba(packed_color);

    Some(ObservedCursor {
        window_id: win_id,
        col: head_col,
        row: cursor.row,
        span_cols,
        head_origin,
        head_size,
        color,
    })
}

#[derive(Clone, Copy, Debug)]
struct ActiveTrail {
    head_origin: Vec3,
    head_size: (f32, f32),
    color: [f32; 4],
    tail_center: Vec3,
    tail_segs: [Segment; 3],
    elapsed: f32,
    spring: Spring,
}

impl ActiveTrail {
    #[inline]
    fn head_center(&self) -> Vec3 {
        rect_center(self.head_origin, self.head_size)
    }

    #[inline]
    fn sample_tail(&self) -> (Vec3, Vec3) {
        let px = pose(self.tail_segs[0], self.elapsed);
        let py = pose(self.tail_segs[1], self.elapsed);
        let pz = pose(self.tail_segs[2], self.elapsed);
        (Vec3::new(px.x, py.x, pz.x), Vec3::new(px.v, py.v, pz.v))
    }

    #[inline]
    fn target_center(&self) -> Vec3 {
        Vec3::new(
            self.tail_segs[0].target,
            self.tail_segs[1].target,
            self.tail_segs[2].target,
        )
    }

    fn launch(cur: ObservedCursor, start_tail: Vec3, spring: Spring) -> Self {
        let target = cur.head_center().to_array();
        let start = start_tail.to_array();
        Self {
            head_origin: cur.head_origin,
            head_size: cur.head_size,
            color: cur.color,
            tail_center: start_tail,
            tail_segs: [
                segment(spring, start[0], 0.0, target[0]),
                segment(spring, start[1], 0.0, target[1]),
                segment(spring, start[2], 0.0, target[2]),
            ],
            elapsed: 0.0,
            spring,
        }
    }

    fn retarget(&mut self, cur: ObservedCursor, spring: Spring) {
        let (live_pos, _) = self.sample_tail();
        let target = cur.head_center().to_array();
        self.tail_segs = [
            retarget_at(spring, self.tail_segs[0], self.elapsed, target[0]),
            retarget_at(spring, self.tail_segs[1], self.elapsed, target[1]),
            retarget_at(spring, self.tail_segs[2], self.elapsed, target[2]),
        ];
        self.elapsed = 0.0;
        self.spring = spring;
        self.head_origin = cur.head_origin;
        self.head_size = cur.head_size;
        self.color = cur.color;
        self.tail_center = live_pos;
    }
}

/// Per-output host-side cursor comet-trail state machine driven by `glyph-motion` analytical
/// springs. Strictly 0 Hz at rest (`step` returns `false` and `is_animating()` is `false`).
#[derive(Clone, Debug, Default)]
pub(crate) struct CursorTrailController {
    last_cursor: Option<ObservedCursor>,
    active: Option<ActiveTrail>,
}

impl CursorTrailController {
    /// Construct an idle controller with no prior cursor observation.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_cursor: None,
            active: None,
        }
    }

    /// Observe the focused terminal cursor for the current frame.
    ///
    /// - When `!enabled || mode == CursorTrailMode::Off`: drops any active trail immediately while
    ///   recording `last_cursor = cursor` so re-enabling never fires a stale jump.
    /// - When `cursor` is `None` (no focused terminal cursor): clears both active trail and
    ///   `last_cursor` so returning from a non-terminal pane never launches a surprise comet.
    /// - Cross-pane switches (`prev.window_id != cur.window_id`) always trigger (when distance
    ///   `>= 2.0 px`); intra-pane moves trigger only when Manhattan distance
    ///   `|cur.col - prev.col| + |cur.row - prev.row| >= 2`.
    pub fn observe(
        &mut self,
        cursor: Option<ObservedCursor>,
        enabled: bool,
        mode: CursorTrailMode,
        duration_secs: f32,
    ) {
        let cursor = cursor.filter(ObservedCursor::is_valid);
        if !enabled || mode == CursorTrailMode::Off {
            self.active = None;
            self.last_cursor = cursor;
            return;
        }
        let Some(cur) = cursor else {
            self.active = None;
            self.last_cursor = None;
            return;
        };

        let Some(prev) = self.last_cursor else {
            self.active = None;
            self.last_cursor = Some(cur);
            return;
        };

        let spring = sanitize_spring(duration_secs);
        let cross_pane = prev.window_id != cur.window_id;
        let cell_dist =
            u32::from(cur.col.abs_diff(prev.col)) + u32::from(cur.row.abs_diff(prev.row));
        let should_trigger = cross_pane || cell_dist >= 2;
        let cur_center = cur.head_center();

        if should_trigger {
            if let Some(mut active) = self.active {
                let (live_pos, live_vel) = active.sample_tail();
                let dist = (cur_center - live_pos).length();
                if live_pos.is_finite()
                    && live_vel.is_finite()
                    && dist.is_finite()
                    && (dist >= MIN_TRIGGER_DIST_PX
                        || live_vel.length_squared() > MIN_MIDFLIGHT_SPEED_SQ)
                {
                    active.retarget(cur, spring);
                    self.active = Some(active);
                } else {
                    self.active = None;
                }
            } else {
                let start_tail = prev.head_center();
                let dist = (cur_center - start_tail).length();
                if dist.is_finite() && dist >= MIN_TRIGGER_DIST_PX {
                    self.active = Some(ActiveTrail::launch(cur, start_tail, spring));
                } else {
                    self.active = None;
                }
            }
        } else if let Some(active) = self.active.as_mut() {
            // 1-cell typing step or target pane sliding while a trail is already in flight:
            // track the new head cleanly without re-launching or popping the live tail.
            let target_changed =
                (cur_center - active.target_center()).length_squared() > HEAD_TARGET_EPS_SQ;
            let spring_changed = active.spring != spring;
            if target_changed || spring_changed {
                active.retarget(cur, spring);
            } else {
                active.head_origin = cur.head_origin;
                active.head_size = cur.head_size;
                active.color = cur.color;
            }
        }

        self.last_cursor = Some(cur);
    }

    /// Advance the active tail spring by `dt_secs` (clamped to `[0.0, 0.1]`).
    ///
    /// Returns `true` while the trail is still animating and `false` once converged to rest
    /// (guaranteeing strict 0 Hz idle).
    pub fn step(&mut self, dt_secs: f32) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let dt = if dt_secs.is_finite() {
            dt_secs.clamp(0.0, MAX_STEP_DT_SECS)
        } else {
            0.0
        };
        if dt > 0.0 {
            active.elapsed += dt;
        }
        let (tail_pos, tail_vel) = active.sample_tail();
        active.tail_center = tail_pos;

        let head_center = active.head_center();
        let dist = (tail_pos - head_center).length();
        let speed = tail_vel.length();
        let vel_snap = SETTLE_DIST_PX * omega(active.spring);
        if !dist.is_finite()
            || !speed.is_finite()
            || active.elapsed >= MAX_SETTLE
            || (dist <= SETTLE_DIST_PX && speed <= vel_snap)
        {
            self.active = None;
            return false;
        }
        true
    }

    /// Whether a cursor comet trail is currently animating.
    #[inline]
    #[must_use]
    pub const fn is_animating(&self) -> bool {
        self.active.is_some()
    }

    /// Translate all tracked world-space cursor coordinates and active spring trajectories
    /// uniformly by `delta` on `WmEffect::WorldOriginShift`, preserving exact tail velocity and
    /// elapsed settle clock.
    pub fn shift_origin(&mut self, delta: Vec3) {
        if !delta.is_finite() || delta == Vec3::ZERO {
            return;
        }
        if let Some(last) = self.last_cursor.as_mut() {
            let shifted = last.head_origin + delta;
            if shifted.is_finite() {
                last.head_origin = shifted;
            } else {
                self.last_cursor = None;
            }
        }
        if let Some(active) = self.active.as_mut() {
            let shifted_head = active.head_origin + delta;
            let shifted_tail = active.tail_center + delta;
            let d = delta.to_array();
            let mut segs = active.tail_segs;
            let mut ok = shifted_head.is_finite() && shifted_tail.is_finite();
            for axis in 0..3 {
                if d[axis] != 0.0 {
                    segs[axis].x0 += d[axis];
                    segs[axis].target += d[axis];
                    ok &= segs[axis].x0.is_finite() && segs[axis].target.is_finite();
                }
            }
            if ok {
                active.head_origin = shifted_head;
                active.tail_center = shifted_tail;
                active.tail_segs = segs;
            } else {
                self.active = None;
            }
        }
    }

    /// Drop any active trail and clear prior cursor state (e.g. when animations are disabled or
    /// an output resets).
    pub fn clear(&mut self) {
        self.active = None;
        self.last_cursor = None;
    }

    /// Current world-space [`CursorTrailDraw`] for `StageCompositor::set_cursor_trails`, or `None`
    /// when idle or when the remaining tail distance is `<= 0.75 px`.
    #[must_use]
    pub fn active_draw(&self) -> Option<CursorTrailDraw> {
        let active = self.active?;
        let head_center = active.head_center();
        let dist = (active.tail_center - head_center).length();
        if !dist.is_finite() || dist <= SETTLE_DIST_PX {
            return None;
        }
        let opacity = (dist / FADE_OUT_DIST_PX).clamp(0.0, 1.0);
        Some(CursorTrailDraw {
            head_origin: active.head_origin,
            head_size: active.head_size,
            tail_center: active.tail_center,
            tail_scale: DEFAULT_TAIL_SCALE,
            color: active.color,
            opacity,
            glow_px: DEFAULT_GLOW_PX,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Quat;
    use term_cells::{rgb, rgba, Cell, Cursor};

    const EPS: f32 = 1e-3;
    const AMBER: [f32; 4] = [1.0, 0.7, 0.15, 1.0];

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() <= EPS, "{a} != {b} (eps={EPS})");
    }

    fn close_vec3(a: Vec3, b: Vec3) {
        assert!((a - b).length() <= EPS, "{a:?} != {b:?} (eps={EPS})");
    }

    fn obs(window: u64, col: u16, row: u16, origin: Vec3) -> ObservedCursor {
        ObservedCursor {
            window_id: WindowId(window),
            col,
            row,
            span_cols: 1,
            head_origin: origin,
            head_size: (10.0, 20.0),
            color: AMBER,
        }
    }

    #[test]
    fn resolve_terminal_cursor_world_handles_shapes_wide_cells_transforms_and_colors() {
        let mut screen = Screen::new(10, 4);
        screen.default_fg = rgb(220, 230, 245);
        screen.cursor_color = rgba(255, 180, 40, 255);
        screen.row_mut(1)[2] = Cell {
            content: '漢' as u32,
            width: 2,
            ..Cell::BLANK
        };
        screen.row_mut(1)[3] = Cell {
            content: 0,
            width: 0,
            ..Cell::BLANK
        };

        let tf = Transform3D::from_translation(Vec3::new(100.0, -50.0, 5.0));
        let content_origin = (4.0, 24.0);
        let cell_size = (10.0, 20.0);
        let expected_z = 5.0 + z::CONTENT + z::TERM_CURSOR;

        // 1. Narrow Block cursor at (col=3, row=2).
        screen.cursor = Cursor {
            col: 3,
            row: 2,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
            wide_tail: false,
        };
        let got =
            resolve_terminal_cursor_world(WindowId(1), tf, content_origin, &screen, cell_size)
                .expect("visible narrow block cursor");
        assert_eq!(got.window_id, WindowId(1));
        assert_eq!((got.col, got.row, got.span_cols), (3, 2, 1));
        close_vec3(
            got.head_origin,
            Vec3::new(100.0 + 4.0 + 30.0, -50.0 - (24.0 + 40.0), expected_z),
        );
        assert_eq!(got.head_size, (10.0, 20.0));
        assert_eq!(got.color, unpack_rgba(screen.cursor_color));

        // 2. Bar cursor uses max(2.0, 0.25 * cw) width so the comet head stays visibly substantial.
        screen.cursor.shape = CursorShape::Bar;
        let bar =
            resolve_terminal_cursor_world(WindowId(1), tf, content_origin, &screen, cell_size)
                .expect("bar cursor");
        close(bar.head_size.0, 2.5);
        close(bar.head_size.1, 20.0);
        close_vec3(bar.head_origin, got.head_origin);

        // Bar on narrow 6px cells clamps up to 2.0px.
        let bar_narrow =
            resolve_terminal_cursor_world(WindowId(1), tf, content_origin, &screen, (6.0, 14.0))
                .expect("narrow bar cursor");
        close(bar_narrow.head_size.0, 2.0);

        // 3. Underline cursor sits at bottom of cell.
        screen.cursor.shape = CursorShape::Underline;
        let ul = resolve_terminal_cursor_world(WindowId(1), tf, content_origin, &screen, cell_size)
            .expect("underline cursor");
        close(ul.head_size.0, 10.0);
        close(ul.head_size.1, 2.4);
        close_vec3(
            ul.head_origin,
            Vec3::new(100.0 + 4.0 + 30.0, -50.0 - (24.0 + 40.0 + 17.6), expected_z),
        );

        // 4. Wide cell head (`width == 2`), trailing spacer (`width == 0`), and `wide_tail: true`.
        for (col, wide_tail) in [(2u16, false), (3u16, false), (3u16, true)] {
            screen.cursor = Cursor {
                col,
                row: 1,
                visible: true,
                shape: CursorShape::BlockHollow,
                blink: false,
                wide_tail,
            };
            let wide =
                resolve_terminal_cursor_world(WindowId(1), tf, content_origin, &screen, cell_size)
                    .expect("wide cursor");
            assert_eq!((wide.col, wide.row, wide.span_cols), (2, 1, 2));
            assert_eq!(wide.head_size, (20.0, 20.0));
            close_vec3(
                wide.head_origin,
                Vec3::new(100.0 + 4.0 + 20.0, -50.0 - (24.0 + 20.0), expected_z),
            );
        }

        // `wide_tail: true` at `col == 0` must not underflow.
        screen.cursor = Cursor {
            col: 0,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
            wide_tail: true,
        };
        let col0 =
            resolve_terminal_cursor_world(WindowId(1), tf, content_origin, &screen, cell_size)
                .expect("col 0 cursor");
        assert_eq!((col0.col, col0.span_cols), (0, 1));

        // 5. Scaled + rotated 3D slab transforms cursor center accurately.
        let tf_3d = Transform3D {
            translation: Vec3::new(200.0, 100.0, 10.0),
            rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            scale: 2.0,
        };
        screen.cursor = Cursor {
            col: 1,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
            wide_tail: false,
        };
        let rot =
            resolve_terminal_cursor_world(WindowId(2), tf_3d, (0.0, 0.0), &screen, (10.0, 20.0))
                .expect("rotated 3D cursor");
        // Local center in slab +Y-up: (15, -10, 0.23), scaled x2 -> (30, -20, 0.46),
        // rotated +90 deg around Z -> (20, 30, 0.46), + translation -> (220, 130, 10.46).
        close_vec3(
            rot.head_center(),
            Vec3::new(220.0, 130.0, 10.0 + 2.0 * (z::CONTENT + z::TERM_CURSOR)),
        );
        assert_eq!(rot.head_size, (20.0, 40.0));

        // 6. Unset `cursor_color` (alpha 0) falls back to `default_fg | 0xFF00_0000`.
        screen.cursor_color = 0;
        let fb = resolve_terminal_cursor_world(WindowId(1), tf, content_origin, &screen, cell_size)
            .expect("fallback color cursor");
        assert_eq!(fb.color, unpack_rgba(screen.default_fg | 0xFF00_0000));
    }

    #[test]
    fn resolve_terminal_cursor_world_rejects_hidden_oob_and_degenerate_inputs_without_panic() {
        let mut screen = Screen::new(8, 4);
        let tf = Transform3D::IDENTITY;

        // Hidden cursor -> None.
        screen.cursor.visible = false;
        assert!(
            resolve_terminal_cursor_world(WindowId(1), tf, (0.0, 0.0), &screen, (10.0, 20.0))
                .is_none()
        );

        // Out-of-bounds col/row -> None.
        screen.cursor.visible = true;
        screen.cursor.col = 8;
        assert!(
            resolve_terminal_cursor_world(WindowId(1), tf, (0.0, 0.0), &screen, (10.0, 20.0))
                .is_none()
        );
        screen.cursor.col = 0;
        screen.cursor.row = 4;
        assert!(
            resolve_terminal_cursor_world(WindowId(1), tf, (0.0, 0.0), &screen, (10.0, 20.0))
                .is_none()
        );

        // Valid cursor with invalid cell size / content_origin / transform -> None (zero panic!).
        screen.cursor.row = 0;
        for bad_cell in [
            (0.0, 20.0),
            (10.0, -1.0),
            (f32::NAN, 20.0),
            (10.0, f32::INFINITY),
        ] {
            assert!(
                resolve_terminal_cursor_world(WindowId(1), tf, (0.0, 0.0), &screen, bad_cell)
                    .is_none()
            );
        }
        assert!(resolve_terminal_cursor_world(
            WindowId(1),
            tf,
            (f32::NAN, 0.0),
            &screen,
            (10.0, 20.0)
        )
        .is_none());
        assert!(resolve_terminal_cursor_world(
            WindowId(1),
            Transform3D { scale: 0.0, ..tf },
            (0.0, 0.0),
            &screen,
            (10.0, 20.0)
        )
        .is_none());
        // Zero quaternion must NOT trip `debug-glam-assert`!
        assert!(resolve_terminal_cursor_world(
            WindowId(1),
            Transform3D {
                rotation: Quat::from_xyzw(0.0, 0.0, 0.0, 0.0),
                ..tf
            },
            (0.0, 0.0),
            &screen,
            (10.0, 20.0)
        )
        .is_none());

        // Truncated screen.cells buffer -> None without panic.
        screen.cells.truncate(2);
        screen.cursor.row = 1;
        assert!(
            resolve_terminal_cursor_world(WindowId(1), tf, (0.0, 0.0), &screen, (10.0, 20.0))
                .is_none()
        );
    }

    #[test]
    fn trigger_rules_suppress_single_cell_typing_and_fire_on_jumps_and_pane_switches() {
        let mut ctrl = CursorTrailController::new();
        assert!(!ctrl.is_animating());
        assert!(ctrl.active_draw().is_none());

        // First observation establishes baseline with no animation.
        ctrl.observe(
            Some(obs(1, 5, 2, Vec3::new(50.0, -40.0, 0.23))),
            true,
            CursorTrailMode::Comet,
            0.18,
        );
        assert!(!ctrl.is_animating());

        // 1-cell horizontal typing (`+1 col`) does NOT trigger.
        ctrl.observe(
            Some(obs(1, 6, 2, Vec3::new(60.0, -40.0, 0.23))),
            true,
            CursorTrailMode::Comet,
            0.18,
        );
        assert!(!ctrl.is_animating(), "1-cell horizontal step must not fire");

        // 1-cell vertical move (`+1 row`) does NOT trigger.
        ctrl.observe(
            Some(obs(1, 6, 3, Vec3::new(60.0, -60.0, 0.23))),
            true,
            CursorTrailMode::Comet,
            0.18,
        );
        assert!(!ctrl.is_animating(), "1-cell vertical step must not fire");

        // Same cell while window translates (`cell_dist == 0`) does NOT falsely trigger.
        ctrl.observe(
            Some(obs(1, 6, 3, Vec3::new(160.0, -60.0, 0.23))),
            true,
            CursorTrailMode::Comet,
            0.18,
        );
        assert!(
            !ctrl.is_animating(),
            "window slide at same cell must not fire"
        );

        // Intra-pane Manhattan distance == 2 (diagonal `col+1, row+1` or `col+2`) DOES trigger!
        ctrl.observe(
            Some(obs(1, 7, 4, Vec3::new(170.0, -80.0, 0.23))),
            true,
            CursorTrailMode::Comet,
            0.18,
        );
        assert!(ctrl.is_animating(), "Manhattan distance 2 must trigger");
        let draw = ctrl.active_draw().expect("active draw immediately on jump");
        close_vec3(draw.head_origin, Vec3::new(170.0, -80.0, 0.23));
        close_vec3(draw.tail_center, Vec3::new(165.0, -70.0, 0.23));
        assert_eq!(draw.tail_scale, DEFAULT_TAIL_SCALE);
        assert_eq!(draw.glow_px, DEFAULT_GLOW_PX);

        // Settle completely.
        while ctrl.step(1.0 / 60.0) {}
        assert!(!ctrl.is_animating());

        // Cross-pane switch with identical `(col, row) = (7, 4)` ALWAYS triggers!
        ctrl.observe(
            Some(obs(2, 7, 4, Vec3::new(770.0, -80.0, 0.23))),
            true,
            CursorTrailMode::Comet,
            0.18,
        );
        assert!(ctrl.is_animating(), "cross-pane switch must always trigger");
        let cross = ctrl.active_draw().expect("cross-pane draw");
        close_vec3(cross.tail_center, Vec3::new(175.0, -90.0, 0.23));
        close_vec3(cross.head_origin, Vec3::new(770.0, -80.0, 0.23));
        close(cross.opacity, 1.0);

        // Cross-pane switch with world distance < 2.0 px does not launch a degenerate trail.
        while ctrl.step(1.0 / 60.0) {}
        ctrl.observe(
            Some(obs(3, 7, 4, Vec3::new(771.0, -80.0, 0.23))),
            true,
            CursorTrailMode::Comet,
            0.18,
        );
        assert!(
            !ctrl.is_animating(),
            "sub-2px cross-pane switch must not launch degenerate trail"
        );
    }

    #[test]
    fn spring_converges_monotonically_fades_opacity_and_reaches_zero_hz_idle() {
        let mut ctrl = CursorTrailController::new();
        let a = obs(1, 0, 0, Vec3::new(0.0, 0.0, 0.23));
        let b = obs(2, 0, 0, Vec3::new(600.0, -240.0, 0.23));
        ctrl.observe(Some(a), true, CursorTrailMode::Comet, 0.18);
        ctrl.observe(Some(b), true, CursorTrailMode::Comet, 0.18);

        let target_center = b.head_center();
        let mut prev_dist = f32::INFINITY;
        let mut saw_faded_opacity = false;
        let mut steps = 0usize;

        while ctrl.is_animating() {
            // Re-observing the same stationary cursor every frame must NOT stall convergence!
            ctrl.observe(Some(b), true, CursorTrailMode::Comet, 0.18);
            if let Some(d) = ctrl.active_draw() {
                let dist = (d.tail_center - target_center).length();
                assert!(
                    dist <= prev_dist + 1e-3,
                    "critically damped comet must approach monotonically: {dist} > {prev_dist}"
                );
                assert!(
                    d.tail_center.x <= target_center.x + 1e-3
                        && d.tail_center.y >= target_center.y - 1e-3,
                    "critically damped comet must not overshoot head: {:?}",
                    d.tail_center
                );
                if dist < FADE_OUT_DIST_PX {
                    assert!(d.opacity < 1.0 && d.opacity > 0.0);
                    saw_faded_opacity = true;
                }
                prev_dist = dist;
            }
            let still_going = ctrl.step(1.0 / 120.0);
            steps += 1;
            assert!(steps < 500, "trail failed to settle within 4s");
            assert_eq!(still_going, ctrl.is_animating());
        }

        assert!(
            saw_faded_opacity,
            "must smoothly fade opacity in final 12px"
        );
        assert!(!ctrl.is_animating());
        assert!(ctrl.active_draw().is_none());
        assert!(!ctrl.step(1.0 / 60.0), "strict 0 Hz idle once settled");
    }

    #[test]
    fn midflight_chained_jumps_preserve_position_and_velocity_and_typing_updates_head() {
        let mut ctrl = CursorTrailController::new();
        let p1 = obs(1, 0, 0, Vec3::new(0.0, 0.0, 0.23));
        let p2 = obs(2, 0, 0, Vec3::new(400.0, 0.0, 0.23));
        let p3 = obs(3, 0, 0, Vec3::new(800.0, -200.0, 0.23));

        ctrl.observe(Some(p1), true, CursorTrailMode::Comet, 0.20);
        ctrl.observe(Some(p2), true, CursorTrailMode::Comet, 0.20);
        // Advance partway so tail is mid-flight with strong +X velocity.
        assert!(ctrl.step(0.04));
        let before_chain = ctrl.active_draw().expect("mid-flight before chain");
        let pos_before = before_chain.tail_center;
        assert!(pos_before.x > p1.head_center().x + 20.0 && pos_before.x < p2.head_center().x);

        // Chain immediately to Pane 3!
        ctrl.observe(Some(p3), true, CursorTrailMode::Comet, 0.20);
        let at_chain = ctrl.active_draw().expect("mid-flight at chain");
        close_vec3(at_chain.tail_center, pos_before);
        close_vec3(at_chain.head_origin, p3.head_origin);

        // Verify live +X velocity survived retarget (next tiny step advances X faster than rest).
        let mut fresh = CursorTrailController::new();
        let p_mid = obs(
            2,
            0,
            0,
            Vec3::new(pos_before.x - 5.0, pos_before.y + 10.0, 0.23),
        );
        fresh.observe(Some(p_mid), true, CursorTrailMode::Comet, 0.20);
        fresh.observe(Some(p3), true, CursorTrailMode::Comet, 0.20);
        ctrl.step(0.01);
        fresh.step(0.01);
        let chained_x = ctrl
            .active_draw()
            .expect("chained after 10ms")
            .tail_center
            .x;
        let fresh_x = fresh.active_draw().expect("fresh after 10ms").tail_center.x;
        assert!(
            chained_x > fresh_x + 15.0,
            "preserved +X velocity must carry tail further than zero-vel start: {chained_x} vs {fresh_x}"
        );

        // 1-cell typing step in Pane 3 while trail is mid-flight tracks new head with zero tail pop.
        let tail_before_type = ctrl.active_draw().expect("before typing").tail_center;
        let p3_typed = obs(3, 1, 0, Vec3::new(810.0, -200.0, 0.23));
        ctrl.observe(Some(p3_typed), true, CursorTrailMode::Comet, 0.20);
        let after_type = ctrl.active_draw().expect("after typing");
        close_vec3(after_type.tail_center, tail_before_type);
        close_vec3(after_type.head_origin, p3_typed.head_origin);
    }

    #[test]
    fn shift_origin_translates_live_trail_and_preserves_exact_velocity() {
        let mut ctrl_shifted = CursorTrailController::new();
        let mut ctrl_ref = CursorTrailController::new();
        let a = obs(1, 0, 0, Vec3::new(50.0, -40.0, 0.23));
        let b = obs(2, 0, 0, Vec3::new(550.0, -140.0, 0.23));

        for c in [&mut ctrl_shifted, &mut ctrl_ref] {
            c.observe(Some(a), true, CursorTrailMode::Comet, 0.20);
            c.observe(Some(b), true, CursorTrailMode::Comet, 0.20);
            assert!(c.step(0.03));
        }

        let delta = Vec3::new(1280.0, -720.0, 0.0);
        ctrl_shifted.shift_origin(delta);
        // Non-finite and zero shifts are safe no-ops.
        ctrl_shifted.shift_origin(Vec3::ZERO);
        ctrl_shifted.shift_origin(Vec3::new(f32::NAN, 0.0, 0.0));

        for _ in 0..8 {
            let s_go = ctrl_shifted.step(1.0 / 60.0);
            let r_go = ctrl_ref.step(1.0 / 60.0);
            assert_eq!(s_go, r_go);
            if let (Some(ds), Some(dr)) = (ctrl_shifted.active_draw(), ctrl_ref.active_draw()) {
                close_vec3(ds.head_origin, dr.head_origin + delta);
                close_vec3(ds.tail_center, dr.tail_center + delta);
                close(ds.opacity, dr.opacity);
            }
        }

        // After settling, a new jump from shifted pane B starts at shifted B (no phantom jump!).
        while ctrl_shifted.step(1.0 / 60.0) {}
        let c_shifted = obs(3, 0, 0, b.head_origin + delta + Vec3::new(200.0, 0.0, 0.0));
        ctrl_shifted.observe(Some(c_shifted), true, CursorTrailMode::Comet, 0.20);
        let d_next = ctrl_shifted.active_draw().expect("post-shift jump draw");
        close_vec3(d_next.tail_center, b.head_center() + delta);
    }

    #[test]
    fn disable_off_none_and_clear_drop_trails_and_prevent_stale_relaunch() {
        let mut ctrl = CursorTrailController::new();
        let a = obs(1, 0, 0, Vec3::new(0.0, 0.0, 0.23));
        let b = obs(2, 0, 0, Vec3::new(400.0, 0.0, 0.23));
        let c = obs(3, 0, 0, Vec3::new(800.0, 0.0, 0.23));

        // 1. Disabling mid-flight clears immediately and records current cursor.
        ctrl.observe(Some(a), true, CursorTrailMode::Comet, 0.18);
        ctrl.observe(Some(b), true, CursorTrailMode::Comet, 0.18);
        assert!(ctrl.is_animating());

        ctrl.observe(Some(c), false, CursorTrailMode::Comet, 0.18);
        assert!(!ctrl.is_animating());
        assert!(ctrl.active_draw().is_none());

        // Re-enabling at `c` must NOT launch a stale jump from `b` or `a`!
        ctrl.observe(Some(c), true, CursorTrailMode::Comet, 0.18);
        assert!(!ctrl.is_animating());

        // 2. `CursorTrailMode::Off` clears active trail and tracks cursor without launching.
        ctrl.observe(Some(a), true, CursorTrailMode::Comet, 0.18);
        assert!(ctrl.is_animating());
        ctrl.observe(Some(b), true, CursorTrailMode::Off, 0.18);
        assert!(!ctrl.is_animating());
        ctrl.observe(Some(b), true, CursorTrailMode::Comet, 0.18);
        assert!(!ctrl.is_animating());

        // 3. `observe(None, ...)` clears active trail AND `last_cursor` (returning to a terminal
        //    after focusing a non-terminal pane does not launch a surprise comet).
        ctrl.observe(Some(c), true, CursorTrailMode::Comet, 0.18);
        assert!(ctrl.is_animating());
        ctrl.observe(None, true, CursorTrailMode::Comet, 0.18);
        assert!(!ctrl.is_animating());
        ctrl.observe(Some(a), true, CursorTrailMode::Comet, 0.18);
        assert!(
            !ctrl.is_animating(),
            "returning from None must establish fresh baseline without launching"
        );

        // 4. `clear()` drops active trail and baseline cleanly.
        ctrl.observe(Some(b), true, CursorTrailMode::Comet, 0.18);
        assert!(ctrl.is_animating());
        ctrl.clear();
        assert!(!ctrl.is_animating());
        assert!(ctrl.active_draw().is_none());
        ctrl.observe(Some(c), true, CursorTrailMode::Comet, 0.18);
        assert!(!ctrl.is_animating());

        // 5. Non-finite dt and non-finite duration_secs never panic or poison state.
        ctrl.observe(Some(a), true, CursorTrailMode::Comet, f32::NAN);
        assert!(ctrl.is_animating());
        assert!(ctrl.step(f32::NAN));
        assert!(ctrl.step(-5.0));
        assert!(ctrl.step(10.0)); // clamped to 0.1s
        while ctrl.step(0.05) {}
        assert!(!ctrl.is_animating());
    }
}
