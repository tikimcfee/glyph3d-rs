//! Pure, zero-I/O 2D contiguous grid layout solver, minimal-diff patch planner, teardown
//! preservation planner, and physical-stream filter.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::types::{
    is_virtual_output_name, CompositorOutput, OutputKind, OutputPatch, VirtualSlotId,
    VirtualSlotSpec,
};

/// Controls whether [`plan_layout`] / [`solve_layout_patches`] reconciles physical outputs back
/// to `physical_baseline` (startup fixup only) or leaves live physical outputs untouched
/// (mid-session resize, compaction, and grid reorder).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalPolicy {
    /// Reconcile connected physical outputs against `physical_baseline` (used exclusively by
    /// `register_virtual` startup fixup right after a portal virtual output spawns).
    RestoreBaseline,
    /// Hands-off physical outputs: emit zero physical patches and compute `anchor_x` solely from
    /// live enabled physical outputs (used by resize/scale, compaction, and grid reorder).
    RespectLive,
}

/// Result of planning the target layout for physical outputs and the 2D virtual grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutPlan {
    /// Minimal-diff patches containing ONLY outputs/fields that differ from `live`.
    pub patches: Vec<OutputPatch>,
    /// Target `(x, y)` coordinates for every slot in `active_virtuals` in row-major order.
    pub virtual_positions: Vec<(VirtualSlotId, (i32, i32))>,
}

/// Compute both minimal-diff compositor patches and target 2D grid positions for all active
/// virtual slots.
///
/// Layout invariants:
/// - Under [`PhysicalPolicy::RestoreBaseline`]: connected physical outputs in `physical_baseline`
///   keep their baseline enabled state and position. An output with `!live.can_disable` is NEVER
///   issued `enable: Some(false)` unless this same atomic commit enables at least one other
///   connected physical output (guaranteeing `>= 1` physical monitor stays enabled post-commit).
///   Enable patches are ordered ahead of disable patches.
/// - Under [`PhysicalPolicy::RespectLive`]: emit zero physical patches and compute `anchor_x`
///   strictly from live connected, enabled physical outputs so mid-session user moves or toggles
///   are never fought or reverted.
/// - The virtual 2D grid anchors at `anchor_x = max(p.pos.0 + p.logical_size().0)` across all
///   target-enabled physical outputs (or `0` when none are enabled), `anchor_y = 0`.
/// - Active virtual slots are grouped by `coord.row` ascending and sorted by `(coord.col, slot)`
///   within each row. Each row packs contiguously left-to-right starting at `anchor_x` (`0`-pixel
///   gap), and the next row starts at `y + max(logical_h in row)` (`0` overlap).
/// - Minimal-diff: outputs whose live state already matches target state produce zero patches.
#[must_use]
pub fn plan_layout(
    physical_baseline: &[CompositorOutput],
    active_virtuals: &[VirtualSlotSpec],
    live: &[CompositorOutput],
    physical_policy: PhysicalPolicy,
) -> LayoutPlan {
    let live_by_name: HashMap<&str, &CompositorOutput> =
        live.iter().map(|o| (o.name.as_str(), o)).collect();

    let mut patches = Vec::new();
    let mut target_enabled_physical_right_edges: Vec<i32> = Vec::new();

    match physical_policy {
        PhysicalPolicy::RespectLive => {
            for live_out in live
                .iter()
                .filter(|o| o.kind == OutputKind::Physical && o.connected && o.enabled)
            {
                let (lw, _) = live_out.logical_size();
                target_enabled_physical_right_edges.push(live_out.pos.0.saturating_add(lw));
            }
        }
        PhysicalPolicy::RestoreBaseline => {
            let mut baseline_seen: HashSet<&str> = HashSet::new();

            // If this atomic commit enables at least one currently-disabled connected physical
            // monitor, the resulting state keeps >= 1 physical monitor enabled, so disabling
            // another physical monitor that was sole-enabled (`!live.can_disable`) is valid.
            let enables_any_physical = physical_baseline
                .iter()
                .filter(|b| b.kind == OutputKind::Physical && b.connected && b.enabled)
                .any(|b| {
                    live_by_name
                        .get(b.name.as_str())
                        .is_some_and(|l| l.connected && !l.enabled)
                });

            let mut enable_or_move_patches = Vec::new();
            let mut disable_patches = Vec::new();

            for base in physical_baseline
                .iter()
                .filter(|o| o.kind == OutputKind::Physical && o.connected)
            {
                baseline_seen.insert(base.name.as_str());
                let Some(&live_out) = live_by_name.get(base.name.as_str()) else {
                    continue;
                };
                if !live_out.connected {
                    continue;
                }

                let target_enabled = base.enabled
                    || (live_out.enabled && !live_out.can_disable && !enables_any_physical);
                let target_pos = if base.enabled { base.pos } else { live_out.pos };

                if target_enabled {
                    let (lw, _) = live_out.logical_size();
                    target_enabled_physical_right_edges.push(target_pos.0.saturating_add(lw));
                }

                let enable = (live_out.enabled != target_enabled).then_some(target_enabled);
                let pos = (target_enabled && (!live_out.enabled || live_out.pos != target_pos))
                    .then_some(target_pos);
                let patch = OutputPatch {
                    name: live_out.name.clone(),
                    enable,
                    pos,
                    scale_pct: None,
                };
                if !patch.is_empty() {
                    if patch.enable == Some(false) {
                        disable_patches.push(patch);
                    } else {
                        enable_or_move_patches.push(patch);
                    }
                }
            }

            patches.extend(enable_or_move_patches);
            patches.extend(disable_patches);

            // Any live connected physical output not present in `physical_baseline` (e.g.
            // hotplugged mid-session or empty baseline) is left untouched, and if enabled still
            // contributes to `anchor_x` so virtual displays never overlap it.
            for live_out in live
                .iter()
                .filter(|o| o.kind == OutputKind::Physical && o.connected && o.enabled)
            {
                if !baseline_seen.contains(live_out.name.as_str()) {
                    let (lw, _) = live_out.logical_size();
                    target_enabled_physical_right_edges.push(live_out.pos.0.saturating_add(lw));
                }
            }
        }
    }

    let anchor_x = target_enabled_physical_right_edges
        .into_iter()
        .max()
        .unwrap_or(0);
    let anchor_y = 0i32;

    // Pack active virtual slots into a contiguous row-major 2D grid starting at `(anchor_x, anchor_y)`.
    let mut rows: BTreeMap<u32, Vec<&VirtualSlotSpec>> = BTreeMap::new();
    for spec in active_virtuals {
        rows.entry(spec.coord.row).or_default().push(spec);
    }

    let mut virtual_positions = Vec::with_capacity(active_virtuals.len());
    let mut cur_y = anchor_y;
    for mut row_slots in rows.into_values() {
        row_slots.sort_by_key(|s| (s.coord.col, s.slot));
        let mut cur_x = anchor_x;
        let mut row_max_h = 0i32;
        for spec in row_slots {
            let (logical_w, logical_h) = spec.logical_size();
            let target_pos = (cur_x, cur_y);
            virtual_positions.push((spec.slot, target_pos));

            if let Some(&live_out) = live_by_name.get(spec.mapping_id.as_str()) {
                let enable = (!live_out.enabled).then_some(true);
                let pos = (!live_out.enabled || live_out.pos != target_pos).then_some(target_pos);
                let scale_pct = (spec.scale_pct > 0 && live_out.scale_pct != spec.scale_pct)
                    .then_some(spec.scale_pct);
                let patch = OutputPatch {
                    name: live_out.name.clone(),
                    enable,
                    pos,
                    scale_pct,
                };
                if !patch.is_empty() {
                    patches.push(patch);
                }
            }

            cur_x = cur_x.saturating_add(logical_w);
            row_max_h = row_max_h.max(logical_h);
        }
        cur_y = cur_y.saturating_add(row_max_h);
    }

    LayoutPlan {
        patches,
        virtual_positions,
    }
}

/// Compute minimal-diff [`OutputPatch`]es reconciling the 2D virtual display grid (and physical
/// monitors when `physical_policy == PhysicalPolicy::RestoreBaseline`) against `live`.
#[must_use]
pub fn solve_layout_patches(
    physical_baseline: &[CompositorOutput],
    active_virtuals: &[VirtualSlotSpec],
    live: &[CompositorOutput],
    physical_policy: PhysicalPolicy,
) -> Vec<OutputPatch> {
    plan_layout(physical_baseline, active_virtuals, live, physical_policy).patches
}

/// Pure teardown preservation planner for the last virtual slot (`1 -> 0`) close.
///
/// Hands off (`Vec::new()`) unless the user deliberately toggled at least one physical monitor's
/// `enabled` state mid-session (`baseline -> before_close`) AND the compositor reverted that
/// physical toggle upon virtual output removal (`before_close -> after_close`). Emits only
/// minimal-diff patches and respects `after_close.can_disable` (allowing disable when this same
/// atomic commit enables at least one other connected physical output).
#[must_use]
pub fn solve_teardown_preserve_patches(
    baseline: &[CompositorOutput],
    before_close: &[CompositorOutput],
    after_close: &[CompositorOutput],
) -> Vec<OutputPatch> {
    let start_phys: HashMap<&str, &CompositorOutput> = baseline
        .iter()
        .filter(|o| o.kind == OutputKind::Physical && o.connected)
        .map(|o| (o.name.as_str(), o))
        .collect();
    let close_phys: Vec<&CompositorOutput> = before_close
        .iter()
        .filter(|o| o.kind == OutputKind::Physical && o.connected)
        .collect();
    let after_phys: HashMap<&str, &CompositorOutput> = after_close
        .iter()
        .filter(|o| o.kind == OutputKind::Physical && o.connected)
        .map(|o| (o.name.as_str(), o))
        .collect();

    let user_toggled_physical = close_phys.iter().any(|c| {
        start_phys
            .get(c.name.as_str())
            .is_some_and(|s| s.enabled != c.enabled)
    });
    if !user_toggled_physical {
        return Vec::new();
    }

    let compositor_reverted = close_phys.iter().any(|c| {
        after_phys
            .get(c.name.as_str())
            .is_some_and(|a| a.enabled != c.enabled)
    });
    if !compositor_reverted {
        return Vec::new();
    }

    let enables_any_physical = close_phys.iter().filter(|c| c.enabled).any(|c| {
        after_phys
            .get(c.name.as_str())
            .is_some_and(|a| a.connected && !a.enabled)
    });

    let mut enable_or_move_patches = Vec::new();
    let mut disable_patches = Vec::new();
    for c in close_phys {
        let Some(&after) = after_phys.get(c.name.as_str()) else {
            continue;
        };
        let target_enabled =
            c.enabled || (after.enabled && !after.can_disable && !enables_any_physical);
        let enable = (after.enabled != target_enabled).then_some(target_enabled);
        let pos = (target_enabled && (!after.enabled || after.pos != c.pos)).then_some(c.pos);
        let patch = OutputPatch {
            name: after.name.clone(),
            enable,
            pos,
            scale_pct: None,
        };
        if !patch.is_empty() {
            if patch.enable == Some(false) {
                disable_patches.push(patch);
            } else {
                enable_or_move_patches.push(patch);
            }
        }
    }
    enable_or_move_patches.extend(disable_patches);
    enable_or_move_patches
}

/// Filter out daemon-owned virtual outputs (and unmanaged `Virtual-*` outputs by fallback) from a
/// physical `stage.desk.screen/v1` portal stream list, **provided** at least one non-virtual stream
/// remains.
///
/// If every returned stream is virtual (e.g., a headless virtual-only host), returns all streams
/// unchanged so capture never fails with an empty stream set. Returns `(kept, dropped_names)`.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(dead_code, reason = "used by Linux ScreenCast physical stream filter")
)]
#[must_use]
pub fn filter_physical_streams<T>(
    streams: Vec<T>,
    mapping_id_of: impl Fn(&T) -> Option<&str>,
    excluded_mapping_ids: &[String],
) -> (Vec<T>, Vec<String>) {
    let excluded_name = |item: &T| -> Option<String> {
        let mid = mapping_id_of(item)?;
        if excluded_mapping_ids.iter().any(|ex| ex == mid) || is_virtual_output_name(mid) {
            Some(mid.to_owned())
        } else {
            None
        }
    };

    let any_physical = streams.iter().any(|s| excluded_name(s).is_none());
    if !any_physical {
        return (streams, Vec::new());
    }

    let mut kept = Vec::with_capacity(streams.len());
    let mut dropped = Vec::new();
    for stream in streams {
        if let Some(name) = excluded_name(&stream) {
            dropped.push(name);
        } else {
            kept.push(stream);
        }
    }
    (kept, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::types::GridCoord;

    fn phys(
        name: &str,
        enabled: bool,
        pos: (i32, i32),
        size: (u32, u32),
        scale_pct: u16,
        can_disable: bool,
    ) -> CompositorOutput {
        CompositorOutput {
            name: name.to_owned(),
            kind: OutputKind::Physical,
            connected: true,
            enabled,
            pos,
            physical_size: size,
            scale_pct,
            can_disable,
        }
    }

    fn virt_out(
        name: &str,
        enabled: bool,
        pos: (i32, i32),
        size: (u32, u32),
        scale_pct: u16,
    ) -> CompositorOutput {
        CompositorOutput {
            name: name.to_owned(),
            kind: OutputKind::Virtual,
            connected: true,
            enabled,
            pos,
            physical_size: size,
            scale_pct,
            can_disable: true,
        }
    }

    fn slot_spec(
        id: u32,
        row: u32,
        col: u32,
        name: &str,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    ) -> VirtualSlotSpec {
        VirtualSlotSpec {
            slot: VirtualSlotId(id),
            coord: GridCoord { row, col },
            mapping_id: name.to_owned(),
            physical_w,
            physical_h,
            scale_pct,
        }
    }

    const fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
        a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
    }

    #[test]
    fn untouched_physical_outputs_emit_zero_patches_even_when_virtual_overlaps() {
        let baseline = vec![
            phys("DP-5", true, (0, 0), (1920, 1080), 100, false),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080), 100, true),
        ];
        let v1_spec = slot_spec(1, 0, 0, "Virtual-1", 1920, 1080, 100);

        let live_clean = vec![
            phys("DP-5", true, (0, 0), (1920, 1080), 100, false),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080), 100, true),
            virt_out("Virtual-1", true, (1920, 0), (1920, 1080), 100),
        ];
        assert!(solve_layout_patches(
            &baseline,
            std::slice::from_ref(&v1_spec),
            &live_clean,
            PhysicalPolicy::RestoreBaseline,
        )
        .is_empty());

        let live_overlap = vec![
            phys("DP-5", true, (0, 0), (1920, 1080), 100, false),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080), 100, true),
            virt_out("Virtual-1", true, (0, 0), (1920, 1080), 100),
        ];
        let patches = solve_layout_patches(
            &baseline,
            &[v1_spec],
            &live_overlap,
            PhysicalPolicy::RestoreBaseline,
        );
        assert_eq!(
            patches,
            vec![OutputPatch {
                name: "Virtual-1".to_owned(),
                enable: None,
                pos: Some((1920, 0)),
                scale_pct: None,
            }]
        );
    }

    #[test]
    fn physical_monitor_with_can_disable_false_is_never_disabled_and_anchors_virtuals() {
        let baseline = vec![phys("DP-5", false, (0, 0), (1920, 1080), 100, false)];
        let live = vec![
            phys("DP-5", true, (0, 0), (1920, 1080), 100, false),
            virt_out("Virtual-1", true, (0, 0), (1920, 1080), 100),
        ];
        let v1 = slot_spec(1, 0, 0, "Virtual-1", 1920, 1080, 100);
        let patches =
            solve_layout_patches(&baseline, &[v1], &live, PhysicalPolicy::RestoreBaseline);
        assert!(
            !patches
                .iter()
                .any(|p| p.name == "DP-5" && p.enable == Some(false)),
            "must never emit enable: Some(false) when no other physical is enabled: {patches:?}"
        );
        assert_eq!(
            patches,
            vec![OutputPatch {
                name: "Virtual-1".to_owned(),
                enable: None,
                pos: Some((1920, 0)),
                scale_pct: None,
            }]
        );
    }

    #[test]
    fn probe_p5_swapped_physical_enables_a_and_disables_sole_enabled_b_atomically() {
        // Baseline: A enabled at (0,0), B disabled.
        // Live: A disabled, B sole enabled physical at (0,0) (so live marked B `!can_disable`).
        let baseline = vec![
            phys("DP-A", true, (0, 0), (1920, 1080), 100, false),
            phys("HDMI-B", false, (1920, 0), (2560, 1440), 100, true),
        ];
        let live = vec![
            phys("DP-A", false, (0, 0), (1920, 1080), 100, true),
            phys("HDMI-B", true, (0, 0), (2560, 1440), 100, false),
            virt_out("Virtual-1", true, (2560, 0), (1920, 1080), 100),
        ];
        let v1 = slot_spec(1, 0, 0, "Virtual-1", 1920, 1080, 100);
        let plan = plan_layout(&baseline, &[v1], &live, PhysicalPolicy::RestoreBaseline);

        // Because DP-A is enabled in the same atomic commit, HDMI-B MUST be disabled (after DP-A
        // enable) and Virtual-1 must anchor strictly at DP-A's right edge (1920), NOT HDMI-B's 2560!
        assert_eq!(plan.virtual_positions, vec![(VirtualSlotId(1), (1920, 0))]);
        assert_eq!(
            plan.patches,
            vec![
                OutputPatch {
                    name: "DP-A".to_owned(),
                    enable: Some(true),
                    pos: Some((0, 0)),
                    scale_pct: None,
                },
                OutputPatch {
                    name: "HDMI-B".to_owned(),
                    enable: Some(false),
                    pos: None,
                    scale_pct: None,
                },
                OutputPatch {
                    name: "Virtual-1".to_owned(),
                    enable: None,
                    pos: Some((1920, 0)),
                    scale_pct: None,
                },
            ]
        );
    }

    #[test]
    fn respect_live_emits_zero_physical_patches_and_anchors_to_live_physicals() {
        // Baseline had DP-5 at (0,0) and HDMI-A-2 disabled; mid-session the user moved DP-5 to
        // (0,500) and enabled HDMI-A-2 at (1920,0).
        let baseline = vec![
            phys("DP-5", true, (0, 0), (1920, 1080), 100, false),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080), 100, true),
        ];
        let live = vec![
            phys("DP-5", true, (0, 500), (1920, 1080), 100, true),
            phys("HDMI-A-2", true, (1920, 0), (1920, 1080), 100, true),
            virt_out("Virtual-1", true, (1920, 0), (1920, 1080), 100),
        ];
        let v1 = slot_spec(1, 0, 0, "Virtual-1", 1920, 1080, 200);
        let plan = plan_layout(&baseline, &[v1], &live, PhysicalPolicy::RespectLive);

        // Anchor must be max(0+1920, 1920+1920) = 3840, with ZERO patches touching physicals!
        assert_eq!(plan.virtual_positions, vec![(VirtualSlotId(1), (3840, 0))]);
        assert_eq!(
            plan.patches,
            vec![OutputPatch {
                name: "Virtual-1".to_owned(),
                enable: None,
                pos: Some((3840, 0)),
                scale_pct: Some(200),
            }]
        );
    }

    #[test]
    fn one_two_three_virtual_slots_in_row0_pack_contiguously_with_zero_gap_and_reflow_on_resize_and_scale(
    ) {
        let baseline = vec![phys("DP-1", true, (0, 0), (3840, 2160), 150, true)];
        let v1 = slot_spec(1, 0, 0, "Virtual-1", 1920, 1080, 100);
        let v2 = slot_spec(2, 0, 1, "Virtual-2", 1280, 720, 100);
        let v3 = slot_spec(3, 0, 2, "Virtual-3", 1600, 900, 100);

        let live_1 = vec![
            phys("DP-1", true, (0, 0), (3840, 2160), 150, true),
            virt_out("Virtual-1", true, (0, 0), (1920, 1080), 100),
        ];
        let plan_1 = plan_layout(
            &baseline,
            std::slice::from_ref(&v1),
            &live_1,
            PhysicalPolicy::RestoreBaseline,
        );
        assert_eq!(
            plan_1.virtual_positions,
            vec![(VirtualSlotId(1), (2560, 0))]
        );

        let live_3 = vec![
            phys("DP-1", true, (0, 0), (3840, 2160), 150, true),
            virt_out("Virtual-1", true, (2560, 0), (1920, 1080), 100),
            virt_out("Virtual-2", true, (4480, 0), (1280, 720), 100),
            virt_out("Virtual-3", true, (5760, 0), (1600, 900), 100),
        ];
        let plan_3 = plan_layout(
            &baseline,
            &[v1.clone(), v2.clone(), v3.clone()],
            &live_3,
            PhysicalPolicy::RespectLive,
        );
        assert_eq!(
            plan_3.virtual_positions,
            vec![
                (VirtualSlotId(1), (2560, 0)),
                (VirtualSlotId(2), (4480, 0)),
                (VirtualSlotId(3), (5760, 0)),
            ]
        );
        assert!(plan_3.patches.is_empty());

        let mut v1_wide = v1.clone();
        v1_wide.physical_w = 2560;
        let patches_wide = solve_layout_patches(
            &baseline,
            &[v1_wide.clone(), v2.clone(), v3.clone()],
            &live_3,
            PhysicalPolicy::RespectLive,
        );
        assert_eq!(
            patches_wide,
            vec![
                OutputPatch {
                    name: "Virtual-2".to_owned(),
                    enable: None,
                    pos: Some((5120, 0)),
                    scale_pct: None,
                },
                OutputPatch {
                    name: "Virtual-3".to_owned(),
                    enable: None,
                    pos: Some((6400, 0)),
                    scale_pct: None,
                },
            ]
        );

        let mut v1_narrow = v1_wide.clone();
        v1_narrow.physical_w = 1280;
        let plan_narrow = plan_layout(
            &baseline,
            &[v1_narrow, v2.clone(), v3.clone()],
            &live_3,
            PhysicalPolicy::RespectLive,
        );
        assert_eq!(
            plan_narrow.virtual_positions,
            vec![
                (VirtualSlotId(1), (2560, 0)),
                (VirtualSlotId(2), (3840, 0)),
                (VirtualSlotId(3), (5120, 0)),
            ]
        );

        let mut v1_hidpi = v1_wide;
        v1_hidpi.physical_h = 1440;
        v1_hidpi.scale_pct = 200;
        let patches_hidpi = solve_layout_patches(
            &baseline,
            &[v1_hidpi, v2.clone(), v3.clone()],
            &live_3,
            PhysicalPolicy::RespectLive,
        );
        assert_eq!(
            patches_hidpi,
            vec![
                OutputPatch {
                    name: "Virtual-1".to_owned(),
                    enable: None,
                    pos: None,
                    scale_pct: Some(200),
                },
                OutputPatch {
                    name: "Virtual-2".to_owned(),
                    enable: None,
                    pos: Some((3840, 0)),
                    scale_pct: None,
                },
                OutputPatch {
                    name: "Virtual-3".to_owned(),
                    enable: None,
                    pos: Some((5120, 0)),
                    scale_pct: None,
                },
            ]
        );

        let live_after_v1_close = vec![
            phys("DP-1", true, (0, 0), (3840, 2160), 150, true),
            virt_out("Virtual-2", true, (4480, 0), (1280, 720), 100),
        ];
        let compact = solve_layout_patches(
            &baseline,
            &[v2],
            &live_after_v1_close,
            PhysicalPolicy::RespectLive,
        );
        assert_eq!(
            compact,
            vec![OutputPatch {
                name: "Virtual-2".to_owned(),
                enable: None,
                pos: Some((2560, 0)),
                scale_pct: None,
            }]
        );
    }

    #[test]
    fn two_by_two_virtual_grid_with_mixed_scales_has_zero_overlap_and_exact_seams() {
        let baseline = vec![phys("DP-1", true, (0, 0), (1920, 1080), 100, false)];
        let specs = vec![
            slot_spec(1, 0, 0, "Virtual-1", 3840, 2160, 200),
            slot_spec(2, 0, 1, "Virtual-2", 2880, 1800, 150),
            slot_spec(3, 1, 0, "Virtual-3", 1280, 720, 100),
            slot_spec(4, 1, 1, "Virtual-4", 2560, 1440, 100),
        ];
        let live = vec![
            phys("DP-1", true, (0, 0), (1920, 1080), 100, false),
            virt_out("Virtual-1", true, (0, 0), (3840, 2160), 100),
            virt_out("Virtual-2", true, (0, 0), (2880, 1800), 100),
            virt_out("Virtual-3", true, (0, 0), (1280, 720), 100),
            virt_out("Virtual-4", true, (0, 0), (2560, 1440), 100),
        ];

        let plan = plan_layout(&baseline, &specs, &live, PhysicalPolicy::RestoreBaseline);
        assert_eq!(
            plan.virtual_positions,
            vec![
                (VirtualSlotId(1), (1920, 0)),
                (VirtualSlotId(2), (3840, 0)),
                (VirtualSlotId(3), (1920, 1200)),
                (VirtualSlotId(4), (3200, 1200)),
            ]
        );

        let mut rects = vec![(0, 0, 1920, 1080)];
        for (slot_id, pos) in &plan.virtual_positions {
            let spec = specs.iter().find(|s| s.slot == *slot_id).expect("spec");
            let (lw, lh) = spec.logical_size();
            rects.push((pos.0, pos.1, lw, lh));
        }
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                assert!(
                    !rects_overlap(rects[i], rects[j]),
                    "rects {i}={:?} and {j}={:?} overlap",
                    rects[i],
                    rects[j]
                );
            }
        }
    }

    #[test]
    fn teardown_preserve_is_hands_off_without_user_toggle_and_minimal_diff_when_reverted() {
        let start = vec![
            phys("DP-1", true, (0, 0), (3840, 2160), 150, true),
            phys("DP-3", true, (2560, 360), (1920, 1080), 100, true),
            phys("HDMI-A-1", false, (-1920, 360), (1920, 1080), 100, true),
        ];
        let close_same = vec![
            phys("DP-1", true, (0, 0), (3840, 2160), 150, true),
            phys("DP-3", true, (2560, 360), (1920, 1080), 100, true),
            phys("HDMI-A-1", false, (-1920, 360), (1920, 1080), 100, true),
            virt_out("Virtual-1", true, (4480, 0), (1920, 1080), 100),
        ];
        assert!(solve_teardown_preserve_patches(&start, &close_same, &start).is_empty());

        let close_user_enabled = vec![
            phys("DP-1", true, (0, 0), (3840, 2160), 150, true),
            phys("DP-3", true, (2560, 360), (1920, 1080), 100, true),
            phys("HDMI-A-1", true, (-1920, 360), (1920, 1080), 100, true),
            virt_out("Virtual-1", true, (4480, 0), (1920, 1080), 100),
        ];
        let patches = solve_teardown_preserve_patches(&start, &close_user_enabled, &start);
        assert_eq!(
            patches,
            vec![OutputPatch {
                name: "HDMI-A-1".to_owned(),
                enable: Some(true),
                pos: Some((-1920, 360)),
                scale_pct: None,
            }]
        );
    }

    #[test]
    fn filter_physical_streams_drops_excluded_and_unmanaged_virtuals_with_headless_fallback() {
        #[derive(Debug, PartialEq, Eq)]
        struct FakeStream {
            node: u32,
            mapping_id: Option<&'static str>,
        }

        let streams = vec![
            FakeStream {
                node: 101,
                mapping_id: Some("DP-5"),
            },
            FakeStream {
                node: 102,
                mapping_id: Some("Virtual-virtual-xdp-kde-"),
            },
            FakeStream {
                node: 103,
                mapping_id: Some("custom-virt-slot"),
            },
            FakeStream {
                node: 104,
                mapping_id: Some("Virtual-unmanaged"),
            },
        ];
        let excluded = vec![
            "Virtual-virtual-xdp-kde-".to_owned(),
            "custom-virt-slot".to_owned(),
        ];
        let (kept, dropped) = filter_physical_streams(streams, |s| s.mapping_id, &excluded);
        assert_eq!(
            kept,
            vec![FakeStream {
                node: 101,
                mapping_id: Some("DP-5"),
            }]
        );
        assert_eq!(
            dropped,
            vec![
                "Virtual-virtual-xdp-kde-".to_owned(),
                "custom-virt-slot".to_owned(),
                "Virtual-unmanaged".to_owned(),
            ]
        );

        let virt_only = vec![
            FakeStream {
                node: 201,
                mapping_id: Some("Virtual-1"),
            },
            FakeStream {
                node: 202,
                mapping_id: Some("Virtual-2"),
            },
        ];
        let (kept_v, dropped_v) =
            filter_physical_streams(virt_only, |s| s.mapping_id, &["Virtual-1".to_owned()]);
        assert_eq!(kept_v.len(), 2);
        assert!(dropped_v.is_empty());
    }

    #[test]
    fn kwin_four_output_regression_disables_re_enabled_physical_and_restores_positions() {
        let baseline = vec![
            phys("DP-1", true, (0, 0), (3840, 2160), 150, true),
            phys("DP-3", true, (2560, 360), (1920, 1080), 100, true),
            phys("HDMI-A-1", false, (-7040, -827), (1920, 1080), 100, true),
        ];
        let live = vec![
            phys("DP-1", true, (1920, 0), (3840, 2160), 150, true),
            phys("HDMI-A-1", true, (0, 360), (1920, 1080), 100, true),
            phys("DP-3", true, (4480, 0), (1920, 1080), 100, true),
            virt_out(
                "Virtual-virtual-xdp-kde-",
                true,
                (4480, 0),
                (1920, 1080),
                100,
            ),
        ];
        let v1 = slot_spec(1, 0, 0, "Virtual-virtual-xdp-kde-", 1920, 1080, 100);
        let patches =
            solve_layout_patches(&baseline, &[v1], &live, PhysicalPolicy::RestoreBaseline);
        assert_eq!(
            patches,
            vec![
                OutputPatch {
                    name: "DP-1".to_owned(),
                    enable: None,
                    pos: Some((0, 0)),
                    scale_pct: None,
                },
                OutputPatch {
                    name: "DP-3".to_owned(),
                    enable: None,
                    pos: Some((2560, 360)),
                    scale_pct: None,
                },
                OutputPatch {
                    name: "HDMI-A-1".to_owned(),
                    enable: Some(false),
                    pos: None,
                    scale_pct: None,
                },
            ]
        );
    }
}
