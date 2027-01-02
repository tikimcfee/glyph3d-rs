//! Single host authority (`DisplayController`) inside `g3d-desk serve` owning the live virtual
//! display 2D grid, preserved physical monitor baseline, owned virtual `mapping_id` set, and
//! serialized [`DisplayBackend`] commits (`0 MiB` VRAM idle and active).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::layout_solver::{plan_layout, solve_layout_patches, solve_teardown_preserve_patches};
use super::types::{
    CompositorOutput, DisplayBackend, GridCoord, OutputKind, VirtualSlotId, VirtualSlotSpec,
};

const DEFAULT_TEARDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(600);
const DEFAULT_TEARDOWN_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_TEARDOWN_POLL_ITERATIONS: usize = 16;

struct SlotEntry {
    coord: GridCoord,
    /// `None` while the worker is still opening the portal session; `Some` once registered.
    spec: Option<VirtualSlotSpec>,
}

struct DisplayState {
    topology_gen: u64,
    slots: BTreeMap<VirtualSlotId, SlotEntry>,
    /// Preserved physical baseline used by `solve_layout_patches` (refreshed if the user
    /// deliberately toggles a physical monitor mid-session before spawning additional virtuals).
    physical_baseline: Option<Vec<CompositorOutput>>,
    /// Immutable physical baseline captured at the `0 -> 1` transition so `1 -> 0` teardown
    /// preservation still detects mid-session user toggles even if `virt-2..N` spawned afterwards.
    session_initial_physical_baseline: Option<Vec<CompositorOutput>>,
    before_close_snapshots: HashMap<VirtualSlotId, Vec<CompositorOutput>>,
}

/// Thread-safe, GPU-free display topology controller owned by `g3d-desk serve`.
pub struct DisplayController {
    backend: Arc<dyn DisplayBackend>,
    state: Mutex<DisplayState>,
    teardown_wait_timeout: Duration,
    teardown_poll_interval: Duration,
}

impl DisplayController {
    /// Construct a new controller backed by `backend`.
    #[must_use]
    pub fn new(backend: Arc<dyn DisplayBackend>) -> Self {
        Self {
            backend,
            state: Mutex::new(DisplayState {
                topology_gen: 0,
                slots: BTreeMap::new(),
                physical_baseline: None,
                session_initial_physical_baseline: None,
                before_close_snapshots: HashMap::new(),
            }),
            teardown_wait_timeout: DEFAULT_TEARDOWN_WAIT_TIMEOUT,
            teardown_poll_interval: DEFAULT_TEARDOWN_POLL_INTERVAL,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_teardown_wait(
        backend: Arc<dyn DisplayBackend>,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Self {
        Self {
            backend,
            state: Mutex::new(DisplayState {
                topology_gen: 0,
                slots: BTreeMap::new(),
                physical_baseline: None,
                session_initial_physical_baseline: None,
                before_close_snapshots: HashMap::new(),
            }),
            teardown_wait_timeout: timeout,
            teardown_poll_interval: poll_interval,
        }
    }

    /// Current monotonic topology generation counter.
    #[must_use]
    pub fn topology_gen(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .topology_gen
    }

    /// Exact compositor `mapping_id`s of all currently registered virtual display slots.
    #[must_use]
    pub fn excluded_virtual_mapping_ids(&self) -> Vec<String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .slots
            .values()
            .filter_map(|e| e.spec.as_ref().map(|s| s.mapping_id.clone()))
            .filter(|id| !id.is_empty())
            .collect()
    }

    /// Allocate the lowest unused positive [`VirtualSlotId`] (`1..`) placed right-adjacent in row `0`
    /// (`GridCoord { row: 0, col: next_col }`), and capture or refresh `physical_baseline` before
    /// the worker opens its portal session.
    ///
    /// - On `0 -> 1` active slots: snapshots connected physical outputs as the fresh baseline.
    /// - When `>= 1` slots are already registered (steady-state mid-session, no other unregistered
    ///   spawn in flight): updates `physical_baseline` for any physical monitor whose live
    ///   `enabled` state changed outside our own commits so deliberate user toggles are preserved.
    #[must_use]
    pub fn allocate_virtual_slot(&self) -> VirtualSlotId {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if self.backend.is_available() {
            if state.slots.is_empty() {
                match self.backend.snapshot() {
                    Ok(live) => {
                        let phys = extract_connected_physical(&live);
                        state.session_initial_physical_baseline = Some(phys.clone());
                        state.physical_baseline = Some(phys);
                    }
                    Err(err) => {
                        log::warn!(
                            "g3d-desk display: baseline snapshot before virtual spawn failed: {err}"
                        );
                    }
                }
            } else {
                let any_unregistered_in_flight =
                    state.slots.values().any(|entry| entry.spec.is_none());
                if !any_unregistered_in_flight {
                    if let Ok(live) = self.backend.snapshot() {
                        refresh_physical_baseline_from_live(&mut state.physical_baseline, &live);
                    }
                }
            }
        }

        let mut next_id = 1u32;
        while state.slots.contains_key(&VirtualSlotId(next_id)) {
            next_id = next_id.saturating_add(1);
        }
        let slot = VirtualSlotId(next_id);
        let next_col = next_row0_col(&state.slots);
        state.slots.insert(
            slot,
            SlotEntry {
                coord: GridCoord {
                    row: 0,
                    col: next_col,
                },
                spec: None,
            },
        );
        slot
    }

    /// Bind a newly spawned portal virtual output to `slot`, solve the minimal-diff 2D grid
    /// layout, commit it atomically via [`DisplayBackend`], and return
    /// `(topology_gen, mapping_id, settled_pos)`.
    ///
    /// # Errors
    /// Returns an error if the compositor backend snapshot/apply fails or the virtual output
    /// cannot be identified in the live snapshot.
    pub fn register_virtual(
        &self,
        slot: VirtualSlotId,
        mapping_id_hint: Option<&str>,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    ) -> Result<(u64, String, (i32, i32)), String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if !state.slots.contains_key(&slot) {
            let next_col = next_row0_col(&state.slots);
            state.slots.insert(
                slot,
                SlotEntry {
                    coord: GridCoord {
                        row: 0,
                        col: next_col,
                    },
                    spec: None,
                },
            );
        }

        let coord = state
            .slots
            .get(&slot)
            .map_or(GridCoord { row: 0, col: 0 }, |e| e.coord);
        let claimed: HashSet<String> = state
            .slots
            .iter()
            .filter(|(&s, _)| s != slot)
            .filter_map(|(_, e)| e.spec.as_ref().map(|sp| sp.mapping_id.clone()))
            .collect();

        if !self.backend.is_available() {
            let mapping_id = mapping_id_hint
                .filter(|h| !h.is_empty())
                .map_or_else(|| format!("virtual-{}", slot.0), str::to_owned);
            let eff_w = physical_w.max(1);
            let eff_h = physical_h.max(1);
            let eff_scale = if scale_pct > 0 {
                scale_pct.clamp(100, 300)
            } else {
                100
            };
            if let Some(entry) = state.slots.get_mut(&slot) {
                entry.spec = Some(VirtualSlotSpec {
                    slot,
                    coord,
                    mapping_id: mapping_id.clone(),
                    physical_w: eff_w,
                    physical_h: eff_h,
                    scale_pct: eff_scale,
                });
            }
            let active = collect_active_specs(&state.slots);
            let plan = plan_layout(&[], &active, &[]);
            state.topology_gen = state.topology_gen.saturating_add(1);
            let pos = plan
                .virtual_positions
                .iter()
                .find(|(s, _)| *s == slot)
                .map_or((0, 0), |(_, p)| *p);
            return Ok((state.topology_gen, mapping_id, pos));
        }

        let live = match self.backend.snapshot() {
            Ok(snap) => snap,
            Err(err) => {
                // Even if compositor query fails, record any portal-provided `mapping_id_hint` so
                // `screen` workers still exclude this virtual output.
                if let Some(hint) = mapping_id_hint.filter(|h| !h.is_empty()) {
                    if let Some(entry) = state.slots.get_mut(&slot) {
                        entry.spec = Some(VirtualSlotSpec {
                            slot,
                            coord,
                            mapping_id: hint.to_owned(),
                            physical_w: physical_w.max(1),
                            physical_h: physical_h.max(1),
                            scale_pct: if scale_pct > 0 {
                                scale_pct.clamp(100, 300)
                            } else {
                                100
                            },
                        });
                    }
                }
                return Err(err);
            }
        };

        if state.physical_baseline.is_none() {
            let phys = extract_connected_physical(&live);
            if state.session_initial_physical_baseline.is_none() {
                state.session_initial_physical_baseline = Some(phys.clone());
            }
            state.physical_baseline = Some(phys);
        }

        let matched_output = mapping_id_hint
            .filter(|h| !h.is_empty())
            .and_then(|hint| live.iter().find(|o| o.name == hint))
            .or_else(|| {
                live.iter()
                    .find(|o| o.kind == OutputKind::Virtual && !claimed.contains(&o.name))
            });

        let mapping_id = if let Some(out) = matched_output {
            out.name.clone()
        } else if let Some(hint) = mapping_id_hint.filter(|h| !h.is_empty()) {
            hint.to_owned()
        } else {
            return Err(format!(
                "virtual output for slot {} not found in compositor snapshot",
                slot.0
            ));
        };

        let eff_w = if physical_w > 0 {
            physical_w
        } else {
            matched_output.map_or(1920, |o| o.physical_size.0.max(1))
        };
        let eff_h = if physical_h > 0 {
            physical_h
        } else {
            matched_output.map_or(1080, |o| o.physical_size.1.max(1))
        };
        let eff_scale = if scale_pct > 0 {
            scale_pct.clamp(100, 300)
        } else {
            matched_output.map_or(100, |o| o.scale_pct.clamp(100, 300))
        };

        if let Some(entry) = state.slots.get_mut(&slot) {
            entry.spec = Some(VirtualSlotSpec {
                slot,
                coord,
                mapping_id: mapping_id.clone(),
                physical_w: eff_w,
                physical_h: eff_h,
                scale_pct: eff_scale,
            });
        }

        let active = collect_active_specs(&state.slots);
        let baseline = state.physical_baseline.as_deref().unwrap_or(&[]);
        let plan = plan_layout(baseline, &active, &live);
        if !plan.patches.is_empty() {
            self.backend.apply(&plan.patches)?;
        }

        state.topology_gen = state.topology_gen.saturating_add(1);
        let pos = plan
            .virtual_positions
            .iter()
            .find(|(s, _)| *s == slot)
            .map_or((0, 0), |(_, p)| *p);
        Ok((state.topology_gen, mapping_id, pos))
    }

    /// Update a virtual slot's target dimensions and/or HiDPI scale, atomically applying the new
    /// scale and reflowing every neighboring/downstream slot in the 2D grid.
    ///
    /// Deduplicates unchanged `(physical_w, physical_h, scale_pct)` requests with zero backend I/O.
    ///
    /// # Errors
    /// Returns an error if `slot` is not registered or the compositor backend fails.
    pub fn update_virtual_geometry(
        &self,
        slot: VirtualSlotId,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    ) -> Result<u64, String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.slots.get_mut(&slot) else {
            return Err(format!("unknown virtual slot {}", slot.0));
        };
        let Some(spec) = entry.spec.as_mut() else {
            return Err(format!("virtual slot {} is not registered yet", slot.0));
        };

        let new_w = if physical_w > 0 {
            physical_w
        } else {
            spec.physical_w
        };
        let new_h = if physical_h > 0 {
            physical_h
        } else {
            spec.physical_h
        };
        let new_scale = if scale_pct > 0 {
            scale_pct.clamp(100, 300)
        } else {
            spec.scale_pct
        };

        if new_w == spec.physical_w && new_h == spec.physical_h && new_scale == spec.scale_pct {
            return Ok(state.topology_gen);
        }

        let prev_w = spec.physical_w;
        let prev_h = spec.physical_h;
        let prev_scale = spec.scale_pct;
        spec.physical_w = new_w;
        spec.physical_h = new_h;
        spec.scale_pct = new_scale;

        if !self.backend.is_available() {
            state.topology_gen = state.topology_gen.saturating_add(1);
            return Ok(state.topology_gen);
        }

        let live = match self.backend.snapshot() {
            Ok(snap) => snap,
            Err(err) => {
                if let Some(sp) = state.slots.get_mut(&slot).and_then(|e| e.spec.as_mut()) {
                    sp.physical_w = prev_w;
                    sp.physical_h = prev_h;
                    sp.scale_pct = prev_scale;
                }
                return Err(err);
            }
        };

        let active = collect_active_specs(&state.slots);
        let baseline = state.physical_baseline.as_deref().unwrap_or(&[]);
        let patches = solve_layout_patches(baseline, &active, &live);
        if !patches.is_empty() {
            if let Err(err) = self.backend.apply(&patches) {
                if let Some(sp) = state.slots.get_mut(&slot).and_then(|e| e.spec.as_mut()) {
                    sp.physical_w = prev_w;
                    sp.physical_h = prev_h;
                    sp.scale_pct = prev_scale;
                }
                return Err(err);
            }
        }

        state.topology_gen = state.topology_gen.saturating_add(1);
        Ok(state.topology_gen)
    }

    /// Snapshot live compositor outputs right before a virtual worker drops its portal session so
    /// deliberate mid-session physical monitor toggles can be preserved if this closes the last
    /// active virtual slot (`1 -> 0`).
    pub fn prepare_virtual_close(&self, slot: VirtualSlotId) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.slots.contains_key(&slot) || !self.backend.is_available() {
            return;
        }
        match self.backend.snapshot() {
            Ok(snap) => {
                state.before_close_snapshots.insert(slot, snap);
            }
            Err(err) => {
                log::warn!(
                    "g3d-desk display: prepare_virtual_close snapshot for slot {} failed: {err}",
                    slot.0
                );
            }
        }
    }

    /// Complete teardown for `slot`.
    ///
    /// Strictly idempotent: safe to call both from the worker's clean shutdown sequence AND from
    /// the supervisor's `ChildReaper` after unexpected worker exit or `SIGKILL`.
    pub fn finish_virtual_close(&self, slot: VirtualSlotId) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(removed) = state.slots.remove(&slot) else {
            return;
        };
        let before_close = state.before_close_snapshots.remove(&slot);
        let removed_mapping_id = removed.spec.as_ref().map(|s| s.mapping_id.clone());
        let remaining_count = state.slots.len();

        if !self.backend.is_available() {
            if remaining_count == 0 {
                state.physical_baseline = None;
                state.session_initial_physical_baseline = None;
                state.before_close_snapshots.clear();
            }
            state.topology_gen = state.topology_gen.saturating_add(1);
            return;
        }

        // Wait boundedly for the closed virtual output to vanish from compositor snapshots before
        // compacting remaining slots or checking whether the compositor reverted physical monitors.
        let mut latest_snapshot = None;
        if let Some(ref mid) = removed_mapping_id {
            if !mid.is_empty() {
                let deadline = Instant::now() + self.teardown_wait_timeout;
                for iter in 0..MAX_TEARDOWN_POLL_ITERATIONS {
                    match self.backend.snapshot() {
                        Ok(snap) => {
                            let gone = !snap.iter().any(|o| o.name == *mid);
                            latest_snapshot = Some(snap);
                            if gone {
                                break;
                            }
                        }
                        Err(err) => {
                            log::warn!(
                                "g3d-desk display: snapshot during close of slot {} failed: {err}",
                                slot.0
                            );
                            break;
                        }
                    }
                    if iter + 1 >= MAX_TEARDOWN_POLL_ITERATIONS || Instant::now() >= deadline {
                        break;
                    }
                    if !self.teardown_poll_interval.is_zero() {
                        thread::sleep(self.teardown_poll_interval);
                    }
                }
            }
        }

        if remaining_count > 0 {
            let live_opt = latest_snapshot.or_else(|| self.backend.snapshot().ok());
            if let Some(live) = live_opt {
                let active = collect_active_specs(&state.slots);
                let baseline = state.physical_baseline.as_deref().unwrap_or(&[]);
                let patches = solve_layout_patches(baseline, &active, &live);
                if !patches.is_empty() {
                    if let Err(err) = self.backend.apply(&patches) {
                        log::warn!(
                            "g3d-desk display: compacting remaining virtual slots after closing slot {} failed: {err}",
                            slot.0
                        );
                    }
                }
            }
        } else {
            let baseline = state
                .session_initial_physical_baseline
                .take()
                .or_else(|| state.physical_baseline.take());
            state.physical_baseline = None;
            state.before_close_snapshots.clear();
            if let (Some(base), Some(before)) = (baseline, before_close) {
                let after_opt = latest_snapshot.or_else(|| self.backend.snapshot().ok());
                if let Some(after) = after_opt {
                    let patches = solve_teardown_preserve_patches(&base, &before, &after);
                    if !patches.is_empty() {
                        if let Err(err) = self.backend.apply(&patches) {
                            log::warn!(
                                "g3d-desk display: preserving mid-session physical monitor toggles failed: {err}"
                            );
                        }
                    }
                }
            }
        }

        state.topology_gen = state.topology_gen.saturating_add(1);
    }

    /// Reassign 2D grid coordinates for active virtual slots and reflow immediately.
    ///
    /// Ready for Stage 3 Stage-strip adjacency synchronization.
    ///
    /// # Errors
    /// Returns an error if any requested slot is unknown/duplicated or the backend fails.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Stage 3 grid-reorder hook exercised by unit tests"
        )
    )]
    pub fn set_virtual_grid_order(
        &self,
        ordered: &[(VirtualSlotId, GridCoord)],
    ) -> Result<u64, String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::with_capacity(ordered.len());
        for &(slot, _) in ordered {
            if !seen.insert(slot) {
                return Err(format!("duplicate virtual slot {} in grid order", slot.0));
            }
            if !state.slots.contains_key(&slot) {
                return Err(format!("unknown virtual slot {} in grid order", slot.0));
            }
        }

        let previous: Vec<(VirtualSlotId, GridCoord)> = ordered
            .iter()
            .filter_map(|&(slot, _)| state.slots.get(&slot).map(|e| (slot, e.coord)))
            .collect();

        for &(slot, coord) in ordered {
            if let Some(entry) = state.slots.get_mut(&slot) {
                entry.coord = coord;
                if let Some(ref mut spec) = entry.spec {
                    spec.coord = coord;
                }
            }
        }

        if self.backend.is_available() {
            let apply_res = self.backend.snapshot().and_then(|live| {
                let active = collect_active_specs(&state.slots);
                let baseline = state.physical_baseline.as_deref().unwrap_or(&[]);
                let patches = solve_layout_patches(baseline, &active, &live);
                if patches.is_empty() {
                    Ok(())
                } else {
                    self.backend.apply(&patches)
                }
            });
            if let Err(err) = apply_res {
                for (slot, old_coord) in previous {
                    if let Some(entry) = state.slots.get_mut(&slot) {
                        entry.coord = old_coord;
                        if let Some(ref mut spec) = entry.spec {
                            spec.coord = old_coord;
                        }
                    }
                }
                return Err(err);
            }
        }

        state.topology_gen = state.topology_gen.saturating_add(1);
        Ok(state.topology_gen)
    }
}

fn next_row0_col(slots: &BTreeMap<VirtualSlotId, SlotEntry>) -> u32 {
    slots
        .values()
        .filter(|e| e.coord.row == 0)
        .map(|e| e.coord.col)
        .max()
        .map_or(0, |c| c.saturating_add(1))
}

fn extract_connected_physical(outputs: &[CompositorOutput]) -> Vec<CompositorOutput> {
    outputs
        .iter()
        .filter(|o| o.kind == OutputKind::Physical && o.connected)
        .cloned()
        .collect()
}

fn refresh_physical_baseline_from_live(
    baseline_opt: &mut Option<Vec<CompositorOutput>>,
    live: &[CompositorOutput],
) {
    let live_phys = extract_connected_physical(live);
    let Some(ref mut baseline) = baseline_opt else {
        *baseline_opt = Some(live_phys);
        return;
    };

    let live_by_name: HashMap<&str, &CompositorOutput> =
        live_phys.iter().map(|o| (o.name.as_str(), o)).collect();
    for base in baseline.iter_mut() {
        if let Some(&live_out) = live_by_name.get(base.name.as_str()) {
            if live_out.enabled != base.enabled {
                base.enabled = live_out.enabled;
                base.pos = live_out.pos;
                base.physical_size = live_out.physical_size;
                base.scale_pct = live_out.scale_pct;
            }
        }
    }
    for live_out in &live_phys {
        if !baseline.iter().any(|b| b.name == live_out.name) {
            baseline.push(live_out.clone());
        }
    }
}

fn collect_active_specs(slots: &BTreeMap<VirtualSlotId, SlotEntry>) -> Vec<VirtualSlotSpec> {
    slots.values().filter_map(|e| e.spec.clone()).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;
    use crate::display::types::{NoopDisplayBackend, OutputPatch};

    struct MockBackendState {
        outputs: Vec<CompositorOutput>,
        applied: Vec<Vec<OutputPatch>>,
    }

    struct MockDisplayBackend {
        state: Mutex<MockBackendState>,
    }

    impl MockDisplayBackend {
        fn new(outputs: Vec<CompositorOutput>) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MockBackendState {
                    outputs,
                    applied: Vec::new(),
                }),
            })
        }

        fn add_output(&self, out: CompositorOutput) {
            self.state.lock().expect("mock lock").outputs.push(out);
        }

        fn remove_output(&self, name: &str) {
            self.state
                .lock()
                .expect("mock lock")
                .outputs
                .retain(|o| o.name != name);
        }

        fn set_output_enabled(&self, name: &str, enabled: bool, pos: (i32, i32)) {
            let mut st = self.state.lock().expect("mock lock");
            if let Some(out) = st.outputs.iter_mut().find(|o| o.name == name) {
                out.enabled = enabled;
                out.pos = pos;
            }
        }

        fn output_pos(&self, name: &str) -> Option<(i32, i32)> {
            self.state
                .lock()
                .expect("mock lock")
                .outputs
                .iter()
                .find(|o| o.name == name)
                .map(|o| o.pos)
        }

        fn output_scale(&self, name: &str) -> Option<u16> {
            self.state
                .lock()
                .expect("mock lock")
                .outputs
                .iter()
                .find(|o| o.name == name)
                .map(|o| o.scale_pct)
        }

        fn output_enabled(&self, name: &str) -> Option<bool> {
            self.state
                .lock()
                .expect("mock lock")
                .outputs
                .iter()
                .find(|o| o.name == name)
                .map(|o| o.enabled)
        }

        fn applied_batches(&self) -> Vec<Vec<OutputPatch>> {
            self.state.lock().expect("mock lock").applied.clone()
        }
    }

    impl DisplayBackend for MockDisplayBackend {
        fn snapshot(&self) -> Result<Vec<CompositorOutput>, String> {
            Ok(self.state.lock().expect("mock lock").outputs.clone())
        }

        fn apply(&self, patches: &[OutputPatch]) -> Result<(), String> {
            let mut st = self.state.lock().expect("mock lock");
            st.applied.push(patches.to_vec());
            for patch in patches {
                if let Some(out) = st.outputs.iter_mut().find(|o| o.name == patch.name) {
                    if let Some(en) = patch.enable {
                        out.enabled = en;
                    }
                    if let Some(pos) = patch.pos {
                        out.pos = pos;
                    }
                    if let Some(scale) = patch.scale_pct {
                        out.scale_pct = scale;
                    }
                }
            }
            Ok(())
        }

        fn is_available(&self) -> bool {
            true
        }
    }

    fn phys(name: &str, enabled: bool, pos: (i32, i32), size: (u32, u32)) -> CompositorOutput {
        CompositorOutput {
            name: name.to_owned(),
            kind: OutputKind::Physical,
            connected: true,
            enabled,
            pos,
            physical_size: size,
            scale_pct: 100,
            can_disable: true,
        }
    }

    fn virt(name: &str, pos: (i32, i32), size: (u32, u32)) -> CompositorOutput {
        CompositorOutput {
            name: name.to_owned(),
            kind: OutputKind::Virtual,
            connected: true,
            enabled: true,
            pos,
            physical_size: size,
            scale_pct: 100,
            can_disable: true,
        }
    }

    #[test]
    fn sequential_spawn_resize_scale_reorder_and_crash_compaction() {
        let backend = MockDisplayBackend::new(vec![
            phys("DP-5", true, (0, 0), (1920, 1080)),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080)),
        ]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        // Spawn virt-1 (KWin drops it on top of DP-5 at (0,0)).
        let s1 = ctl.allocate_virtual_slot();
        assert_eq!(s1, VirtualSlotId(1));
        backend.add_output(virt("Virtual-virtual-xdp-kde-", (0, 0), (1920, 1080)));
        let (gen1, mid1, pos1) = ctl
            .register_virtual(s1, Some("Virtual-virtual-xdp-kde-"), 1920, 1080, 100)
            .expect("register virt-1");
        assert_eq!(gen1, 1);
        assert_eq!(mid1, "Virtual-virtual-xdp-kde-");
        assert_eq!(pos1, (1920, 0));
        assert_eq!(backend.output_pos(&mid1), Some((1920, 0)));

        // Untouched physicals received ZERO patches.
        let batches = backend.applied_batches();
        assert_eq!(batches.len(), 1);
        assert!(
            batches[0]
                .iter()
                .all(|p| p.name == "Virtual-virtual-xdp-kde-"),
            "unexpected physical churn: {:?}",
            batches[0]
        );

        // Spawn virt-2 right-adjacent.
        let s2 = ctl.allocate_virtual_slot();
        assert_eq!(s2, VirtualSlotId(2));
        backend.add_output(virt("Virtual-virtual-xdp-kde--1", (0, 0), (1280, 720)));
        let (gen2, mid2, pos2) = ctl
            .register_virtual(s2, Some("Virtual-virtual-xdp-kde--1"), 1280, 720, 100)
            .expect("register virt-2");
        assert_eq!(gen2, 2);
        assert_eq!(pos2, (3840, 0));
        assert_eq!(backend.output_pos(&mid2), Some((3840, 0)));

        let excluded = ctl.excluded_virtual_mapping_ids();
        assert_eq!(excluded, vec![mid1.clone(), mid2.clone()]);

        // Unchanged geometry triggers ZERO backend apply calls.
        let before_apply_count = backend.applied_batches().len();
        let gen_noop = ctl
            .update_virtual_geometry(s1, 1920, 1080, 100)
            .expect("deduped geometry");
        assert_eq!(gen_noop, gen2);
        assert_eq!(backend.applied_batches().len(), before_apply_count);

        // Resize + HiDPI scale on virt-1 (3840x2160 @ 200% -> logical 1920 -> wait, let's test
        // 3000x2000 @ 200% -> logical 1500x1000 so virt-2 reflows from 3840 -> 3420 in ONE apply!).
        let gen3 = ctl
            .update_virtual_geometry(s1, 3000, 2000, 200)
            .expect("resize+scale virt-1");
        assert_eq!(gen3, 3);
        assert_eq!(backend.applied_batches().len(), before_apply_count + 1);
        assert_eq!(backend.output_scale(&mid1), Some(200));
        assert_eq!(backend.output_pos(&mid2), Some((3420, 0)));

        // Reorder grid: swap [virt-2, virt-1] -> virt-2 at (1920, 0), virt-1 at (1920+1280=3200, 0).
        let gen4 = ctl
            .set_virtual_grid_order(&[
                (s2, GridCoord { row: 0, col: 0 }),
                (s1, GridCoord { row: 0, col: 1 }),
            ])
            .expect("reorder grid");
        assert_eq!(gen4, 4);
        assert_eq!(backend.output_pos(&mid2), Some((1920, 0)));
        assert_eq!(backend.output_pos(&mid1), Some((3200, 0)));

        // Swap back so virt-1 is left and virt-2 is right, then simulate virt-1 crash (no
        // prepare_virtual_close): virt-2 must compact flush to (1920, 0) and idempotency holds!
        ctl.set_virtual_grid_order(&[
            (s1, GridCoord { row: 0, col: 0 }),
            (s2, GridCoord { row: 0, col: 1 }),
        ])
        .expect("restore order");
        assert_eq!(backend.output_pos(&mid2), Some((3420, 0)));

        backend.remove_output(&mid1);
        ctl.finish_virtual_close(s1);
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec![mid2.clone()]);
        assert_eq!(backend.output_pos(&mid2), Some((1920, 0)));

        // Duplicate finish_virtual_close (e.g. ChildReaper after clean close) is an idempotent no-op.
        let apply_after_compact = backend.applied_batches().len();
        ctl.finish_virtual_close(s1);
        assert_eq!(backend.applied_batches().len(), apply_after_compact);
    }

    #[test]
    fn concurrent_virtual_spawns_get_distinct_slots_and_adjacent_positions() {
        let backend = MockDisplayBackend::new(vec![phys("DP-5", true, (0, 0), (1920, 1080))]);
        let ctl = Arc::new(DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        ));
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::new();
        for name in ["Virtual-a", "Virtual-b"] {
            let ctl_c = Arc::clone(&ctl);
            let backend_c = Arc::clone(&backend);
            let bar_c = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar_c.wait();
                let slot = ctl_c.allocate_virtual_slot();
                backend_c.add_output(virt(name, (0, 0), (1600, 900)));
                let (_, mid, pos) = ctl_c
                    .register_virtual(slot, Some(name), 1600, 900, 100)
                    .expect("concurrent register");
                (slot, mid, pos)
            }));
        }

        let mut results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join"))
            .collect();
        results.sort_by_key(|(slot, _, _)| *slot);
        assert_eq!(results[0].0, VirtualSlotId(1));
        assert_eq!(results[1].0, VirtualSlotId(2));

        // Final settled positions in mock backend MUST be contiguous (1920, 0) and (3520, 0).
        let p0 = backend.output_pos(&results[0].1).expect("p0");
        let p1 = backend.output_pos(&results[1].1).expect("p1");
        assert_eq!(p0, (1920, 0));
        assert_eq!(p1, (3520, 0));
        assert_eq!(ctl.excluded_virtual_mapping_ids().len(), 2);
    }

    #[test]
    fn last_virtual_close_preserves_mid_session_user_physical_toggle() {
        let backend = MockDisplayBackend::new(vec![
            phys("DP-5", true, (0, 0), (1920, 1080)),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080)),
        ]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        let s1 = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-1", (1920, 0), (1920, 1080)));
        ctl.register_virtual(s1, Some("Virtual-1"), 1920, 1080, 100)
            .expect("register");

        // User turns HDMI-A-2 ON mid-session.
        backend.set_output_enabled("HDMI-A-2", true, (-1920, 0));
        ctl.prepare_virtual_close(s1);

        // Portal closes Virtual-1 and KWin reverts HDMI-A-2 back OFF!
        backend.remove_output("Virtual-1");
        backend.set_output_enabled("HDMI-A-2", false, (-1920, 0));
        ctl.finish_virtual_close(s1);

        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
        assert_eq!(backend.output_pos("HDMI-A-2"), Some((-1920, 0)));
    }

    #[test]
    fn mid_session_user_toggle_is_respected_across_second_virtual_spawn_and_final_teardown() {
        let backend = MockDisplayBackend::new(vec![
            phys("DP-5", true, (0, 0), (1920, 1080)),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080)),
        ]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        // Spawn virt-1 while HDMI-A-2 is OFF.
        let s1 = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-1", (1920, 0), (1920, 1080)));
        ctl.register_virtual(s1, Some("Virtual-1"), 1920, 1080, 100)
            .expect("register v1");

        // User turns HDMI-A-2 ON mid-session, then spawns virt-2.
        backend.set_output_enabled("HDMI-A-2", true, (-1920, 0));
        let s2 = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-2", (0, 0), (1280, 720)));
        ctl.register_virtual(s2, Some("Virtual-2"), 1280, 720, 100)
            .expect("register v2");
        // Spawning virt-2 MUST NOT turn off HDMI-A-2!
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
        assert_eq!(backend.output_pos("Virtual-2"), Some((3840, 0)));

        // Close virt-2 cleanly (2 -> 1).
        ctl.prepare_virtual_close(s2);
        backend.remove_output("Virtual-2");
        ctl.finish_virtual_close(s2);
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));

        // Close virt-1 (1 -> 0); KWin reverts HDMI-A-2 OFF -> teardown MUST still restore it ON!
        ctl.prepare_virtual_close(s1);
        backend.remove_output("Virtual-1");
        backend.set_output_enabled("HDMI-A-2", false, (-1920, 0));
        ctl.finish_virtual_close(s1);
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
    }

    #[test]
    fn noop_backend_still_tracks_virtual_slots_and_excluded_ids() {
        let ctl = DisplayController::new(Arc::new(NoopDisplayBackend));
        let s1 = ctl.allocate_virtual_slot();
        let s2 = ctl.allocate_virtual_slot();
        assert_eq!(s1, VirtualSlotId(1));
        assert_eq!(s2, VirtualSlotId(2));

        let (_, mid1, pos1) = ctl
            .register_virtual(s1, Some("gnome-virt-1"), 1920, 1080, 100)
            .expect("register noop 1");
        let (_, mid2, pos2) = ctl
            .register_virtual(s2, Some("gnome-virt-2"), 1280, 720, 100)
            .expect("register noop 2");
        assert_eq!(pos1, (0, 0));
        assert_eq!(pos2, (1920, 0));
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec![mid1, mid2]);

        ctl.finish_virtual_close(s1);
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec!["gnome-virt-2"]);
        // Lowest free slot 1 is reused next.
        assert_eq!(ctl.allocate_virtual_slot(), VirtualSlotId(1));
    }
}
