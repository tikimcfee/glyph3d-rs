//! Single host authority (`DisplayController`) inside `g3d-desk serve` owning the live virtual
//! display 2D grid, preserved physical monitor baseline, owned virtual `mapping_id` set, and
//! serialized [`DisplayBackend`] commits (`0 MiB` VRAM idle and active).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::layout_solver::{
    plan_layout, solve_layout_patches, solve_teardown_preserve_patches, PhysicalPolicy,
};
use super::types::{
    CompositorOutput, DisplayBackend, GridCoord, OutputKind, VirtualSlotId, VirtualSlotSpec,
};

const DEFAULT_TEARDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(600);
const DEFAULT_TEARDOWN_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_TEARDOWN_POLL_ITERATIONS: usize = 16;

struct SlotEntry {
    epoch: u64,
    coord: GridCoord,
    /// Virtual output names already present in the compositor before this worker opened its portal
    /// session so hintless registration never hijacks a pre-existing unmanaged `Virtual-*` output.
    pre_spawn_virtual_names: HashSet<String>,
    /// `None` while the worker is still opening the portal session; `Some` once registered.
    spec: Option<VirtualSlotSpec>,
}

struct DisplayState {
    topology_gen: u64,
    next_epoch: u64,
    slots: BTreeMap<VirtualSlotId, SlotEntry>,
    /// Preserved physical baseline used ONLY by `register_virtual` startup fixup (refreshed when
    /// spawning additional virtuals mid-session so user physical changes are respected).
    physical_baseline: Option<Vec<CompositorOutput>>,
    /// Immutable physical baseline captured at the `0 -> 1` transition so `1 -> 0` teardown
    /// preservation still detects mid-session user toggles even if `virt-2..N` spawned afterwards.
    session_initial_physical_baseline: Option<Vec<CompositorOutput>>,
    before_close_snapshots: HashMap<(VirtualSlotId, u64), Vec<CompositorOutput>>,
}

/// Thread-safe, GPU-free display topology controller owned by `g3d-desk serve`.
///
/// Locking invariant (deadlock-free by construction):
/// - `state` protects strictly in-memory topology data and is NEVER held across compositor
///   subprocess I/O (`snapshot`/`apply`) or teardown wait sleeps, so `excluded_virtual_mapping_ids`,
///   `topology_gen`, and `allocate_virtual_slot` never block on `kscreen-doctor` or teardown waits.
/// - `commit_lock` serializes compositor `snapshot -> solve -> apply` transactions and is ALWAYS
///   acquired before `state` whenever both are needed.
pub struct DisplayController {
    backend: Arc<dyn DisplayBackend>,
    state: Mutex<DisplayState>,
    commit_lock: Mutex<()>,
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
                next_epoch: 1,
                slots: BTreeMap::new(),
                physical_baseline: None,
                session_initial_physical_baseline: None,
                before_close_snapshots: HashMap::new(),
            }),
            commit_lock: Mutex::new(()),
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
                next_epoch: 1,
                slots: BTreeMap::new(),
                physical_baseline: None,
                session_initial_physical_baseline: None,
                before_close_snapshots: HashMap::new(),
            }),
            commit_lock: Mutex::new(()),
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

    /// Allocate the lowest unused positive [`VirtualSlotId`] (`1..`) with a fresh monotonic
    /// allocation `epoch`, placed right-adjacent in row `0` (`GridCoord { row: 0, col: next_col }`).
    ///
    /// Serialized under `commit_lock` (matching `commit_lock -> state` order everywhere) and checks
    /// for in-flight unregistered spawns both before and after `backend.snapshot()` so a concurrent
    /// portal spawn's temporary compositor mutation can never be adopted as `physical_baseline`:
    /// - On `0 -> 1` active slots, captures `physical_baseline` + `session_initial_physical_baseline`.
    /// - When `>= 1` slots are already registered (steady-state mid-session, no spawn in flight),
    ///   refreshes `physical_baseline` for any physical monitor toggled or moved by the user.
    /// - Records pre-existing virtual output names so hintless registration never hijacks an
    ///   unmanaged `Virtual-*` output.
    #[must_use]
    pub fn allocate_virtual_slot(&self) -> (VirtualSlotId, u64) {
        let _commit = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let had_unregistered_before = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.slots.values().any(|entry| entry.spec.is_none())
        };
        let pre_snap = if self.backend.is_available() {
            match self.backend.snapshot() {
                Ok(live) => Some(live),
                Err(err) => {
                    log::warn!(
                        "g3d-desk display: baseline snapshot before virtual spawn failed: {err}"
                    );
                    None
                }
            }
        } else {
            None
        };

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref live) = pre_snap {
            if state.slots.is_empty() {
                let phys = extract_connected_physical(live);
                state.session_initial_physical_baseline = Some(phys.clone());
                state.physical_baseline = Some(phys);
            } else if !had_unregistered_before
                && !state.slots.values().any(|entry| entry.spec.is_none())
            {
                refresh_physical_baseline_from_live(&mut state.physical_baseline, live);
            }
        }

        let mut pre_spawn_virtual_names: HashSet<String> = pre_snap
            .iter()
            .flat_map(|live| live.iter())
            .filter(|o| o.kind == OutputKind::Virtual)
            .map(|o| o.name.clone())
            .collect();
        for entry in state.slots.values() {
            if let Some(ref spec) = entry.spec {
                pre_spawn_virtual_names.insert(spec.mapping_id.clone());
            }
        }

        let mut next_id = 1u32;
        while state.slots.contains_key(&VirtualSlotId(next_id)) {
            next_id = next_id.saturating_add(1);
        }
        let slot = VirtualSlotId(next_id);
        let epoch = state.next_epoch;
        state.next_epoch = state.next_epoch.saturating_add(1);
        let next_col = next_row0_col(&state.slots);
        state.slots.insert(
            slot,
            SlotEntry {
                epoch,
                coord: GridCoord {
                    row: 0,
                    col: next_col,
                },
                pre_spawn_virtual_names,
                spec: None,
            },
        );
        (slot, epoch)
    }

    /// Bind a newly spawned portal virtual output to `(slot, epoch)`, run startup physical
    /// baseline fixup + 2D grid packing, commit atomically via [`DisplayBackend`], and return
    /// `(topology_gen, mapping_id, settled_pos)`.
    ///
    /// # Errors
    /// Returns an error if `(slot, epoch)` is stale/unknown, hintless virtual matching finds 0 or
    /// >1 newly appeared candidates, or the compositor backend snapshot/apply fails.
    pub fn register_virtual(
        &self,
        slot: VirtualSlotId,
        epoch: u64,
        mapping_id_hint: Option<&str>,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    ) -> Result<(u64, String, (i32, i32)), String> {
        // Fast reject stale/unknown allocations before touching the backend.
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = state.slots.get(&slot) else {
                return Err(format!("unknown virtual slot {} (epoch {epoch})", slot.0));
            };
            if entry.epoch != epoch {
                return Err(format!(
                    "stale virtual slot {} epoch {epoch} (current {})",
                    slot.0, entry.epoch
                ));
            }
            if !self.backend.is_available() {
                let coord = entry.coord;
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
                if let Some(entry_mut) = state.slots.get_mut(&slot) {
                    entry_mut.spec = Some(VirtualSlotSpec {
                        slot,
                        coord,
                        mapping_id: mapping_id.clone(),
                        physical_w: eff_w,
                        physical_h: eff_h,
                        scale_pct: eff_scale,
                    });
                }
                let active = collect_active_specs(&state.slots);
                let plan = plan_layout(&[], &active, &[], PhysicalPolicy::RespectLive);
                state.topology_gen = state.topology_gen.saturating_add(1);
                let pos = plan
                    .virtual_positions
                    .iter()
                    .find(|(s, _)| *s == slot)
                    .map_or((0, 0), |(_, p)| *p);
                return Ok((state.topology_gen, mapping_id, pos));
            }
        }

        let _commit = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let live = match self.backend.snapshot() {
            Ok(snap) => snap,
            Err(err) => {
                // Even if compositor query fails, record any portal-provided `mapping_id_hint` so
                // `screen` workers still exclude this virtual output.
                if let Some(hint) = mapping_id_hint.filter(|h| !h.is_empty()) {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = state.slots.get_mut(&slot).filter(|e| e.epoch == epoch) {
                        let coord = entry.coord;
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

        let (mapping_id, baseline, active) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = state.slots.get(&slot) else {
                return Err(format!("unknown virtual slot {} (epoch {epoch})", slot.0));
            };
            if entry.epoch != epoch {
                return Err(format!(
                    "stale virtual slot {} epoch {epoch} (current {})",
                    slot.0, entry.epoch
                ));
            }
            let coord = entry.coord;
            let pre_spawn_virtual_names = entry.pre_spawn_virtual_names.clone();
            let claimed: HashSet<String> = state
                .slots
                .iter()
                .filter(|(&s, _)| s != slot)
                .filter_map(|(_, e)| e.spec.as_ref().map(|sp| sp.mapping_id.clone()))
                .collect();

            if state.physical_baseline.is_none() {
                let phys = extract_connected_physical(&live);
                if state.session_initial_physical_baseline.is_none() {
                    state.session_initial_physical_baseline = Some(phys.clone());
                }
                state.physical_baseline = Some(phys);
            }

            let (matched_output, mapping_id) = if let Some(hint) =
                mapping_id_hint.filter(|h| !h.is_empty())
            {
                let matched = live.iter().find(|o| o.name == hint);
                (matched, hint.to_owned())
            } else {
                // Hintless match: strictly require a unique newly appeared unclaimed virtual
                // output so we never hijack a pre-existing unmanaged `Virtual-*` or race
                // another concurrent spawn.
                let candidates: Vec<&CompositorOutput> = live
                    .iter()
                    .filter(|o| {
                        o.kind == OutputKind::Virtual
                            && !claimed.contains(&o.name)
                            && !pre_spawn_virtual_names.contains(&o.name)
                    })
                    .collect();
                match candidates.as_slice() {
                    [only] => (Some(*only), only.name.clone()),
                    [] => {
                        return Err(format!(
                            "no newly appeared virtual output found for slot {} (epoch {epoch})",
                            slot.0
                        ));
                    }
                    many => {
                        return Err(format!(
                                "ambiguous hintless virtual output match for slot {} ({} newly appeared candidates)",
                                slot.0,
                                many.len()
                            ));
                    }
                }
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

            if let Some(entry_mut) = state.slots.get_mut(&slot) {
                entry_mut.spec = Some(VirtualSlotSpec {
                    slot,
                    coord,
                    mapping_id: mapping_id.clone(),
                    physical_w: eff_w,
                    physical_h: eff_h,
                    scale_pct: eff_scale,
                });
            }

            let active = collect_active_specs(&state.slots);
            let baseline = state.physical_baseline.clone().unwrap_or_default();
            (mapping_id, baseline, active)
        };

        let plan = plan_layout(&baseline, &active, &live, PhysicalPolicy::RestoreBaseline);
        if !plan.patches.is_empty() {
            self.backend.apply(&plan.patches)?;
        }

        let topology_gen = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.topology_gen = state.topology_gen.saturating_add(1);
            state.topology_gen
        };
        let pos = plan
            .virtual_positions
            .iter()
            .find(|(s, _)| *s == slot)
            .map_or((0, 0), |(_, p)| *p);
        Ok((topology_gen, mapping_id, pos))
    }

    /// Update a virtual slot's target dimensions and/or HiDPI scale, atomically applying the new
    /// scale and reflowing neighboring/downstream virtual slots while leaving live physical
    /// monitors untouched ([`PhysicalPolicy::RespectLive`]).
    ///
    /// Fast paths (zero backend calls):
    /// - Identical `(physical_w, physical_h, scale_pct)` is deduplicated immediately.
    /// - Single active virtual slot (`slots.len() == 1`) with unchanged `scale_pct` updates stored
    ///   dimensions in memory and skips `backend.snapshot()` / `backend.apply()` completely.
    ///
    /// # Errors
    /// Returns an error if `(slot, epoch)` is stale/unregistered or the compositor backend fails.
    pub fn update_virtual_geometry(
        &self,
        slot: VirtualSlotId,
        epoch: u64,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    ) -> Result<u64, String> {
        // Fast check & single-virtual same-scale / noop-backend fast path under short state lock.
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let slot_count = state.slots.len();
            let Some(entry) = state.slots.get_mut(&slot) else {
                return Err(format!("unknown virtual slot {} (epoch {epoch})", slot.0));
            };
            if entry.epoch != epoch {
                return Err(format!(
                    "stale virtual slot {} epoch {epoch} (current {})",
                    slot.0, entry.epoch
                ));
            }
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

            // Single virtual slot + unchanged scale needs no compositor layout commit (no
            // neighboring virtual slots to reflow and physical monitors are hands-off).
            if !self.backend.is_available() || (slot_count == 1 && new_scale == spec.scale_pct) {
                spec.physical_w = new_w;
                spec.physical_h = new_h;
                spec.scale_pct = new_scale;
                state.topology_gen = state.topology_gen.saturating_add(1);
                return Ok(state.topology_gen);
            }
        }

        let _commit = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (prev_geom, active) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let slot_count = state.slots.len();
            let Some(entry) = state.slots.get_mut(&slot) else {
                return Err(format!("unknown virtual slot {} (epoch {epoch})", slot.0));
            };
            if entry.epoch != epoch {
                return Err(format!(
                    "stale virtual slot {} epoch {epoch} (current {})",
                    slot.0, entry.epoch
                ));
            }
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
            if slot_count == 1 && new_scale == spec.scale_pct {
                spec.physical_w = new_w;
                spec.physical_h = new_h;
                state.topology_gen = state.topology_gen.saturating_add(1);
                return Ok(state.topology_gen);
            }

            let prev = (spec.physical_w, spec.physical_h, spec.scale_pct);
            spec.physical_w = new_w;
            spec.physical_h = new_h;
            spec.scale_pct = new_scale;
            let active = collect_active_specs(&state.slots);
            (prev, active)
        };

        let commit_res = self.backend.snapshot().and_then(|live| {
            let patches = solve_layout_patches(&[], &active, &live, PhysicalPolicy::RespectLive);
            if patches.is_empty() {
                Ok(())
            } else {
                self.backend.apply(&patches)
            }
        });

        if let Err(err) = commit_res {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sp) = state
                .slots
                .get_mut(&slot)
                .filter(|e| e.epoch == epoch)
                .and_then(|e| e.spec.as_mut())
            {
                sp.physical_w = prev_geom.0;
                sp.physical_h = prev_geom.1;
                sp.scale_pct = prev_geom.2;
            }
            return Err(err);
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.topology_gen = state.topology_gen.saturating_add(1);
        Ok(state.topology_gen)
    }

    /// Snapshot live compositor outputs right before a virtual worker drops its portal session so
    /// deliberate mid-session physical monitor toggles can be preserved if this closes the last
    /// active virtual slot (`1 -> 0`).
    pub fn prepare_virtual_close(&self, slot: VirtualSlotId, epoch: u64) {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.slots.get(&slot).is_some_and(|e| e.epoch == epoch)
                || !self.backend.is_available()
            {
                return;
            }
        }
        match self.backend.snapshot() {
            Ok(snap) => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.slots.get(&slot).is_some_and(|e| e.epoch == epoch) {
                    state.before_close_snapshots.insert((slot, epoch), snap);
                }
            }
            Err(err) => {
                log::warn!(
                    "g3d-desk display: prepare_virtual_close snapshot for slot {} failed: {err}",
                    slot.0
                );
            }
        }
    }

    /// Complete teardown for `(slot, epoch)`.
    ///
    /// Strictly epoch-guarded and idempotent: safe to call both from the worker's clean shutdown
    /// IPC AND from the supervisor's `VirtualSlotLease::drop` after unexpected exit or `SIGKILL`,
    /// without ever releasing a newer worker that reused `slot` under a newer epoch.
    ///
    /// Never holds `state` (or `commit_lock`) across the bounded virtual-output disappearance wait.
    pub fn finish_virtual_close_for_epoch(&self, slot: VirtualSlotId, epoch: u64) {
        let (removed_mapping_id, before_close, initial_baseline, gen_at_remove) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.slots.get(&slot).is_some_and(|e| e.epoch == epoch) {
                return;
            }
            let removed = state.slots.remove(&slot).expect("slot verified present");
            let before_close = state.before_close_snapshots.remove(&(slot, epoch));
            let removed_mapping_id = removed.spec.as_ref().map(|s| s.mapping_id.clone());
            let initial_baseline = if state.slots.is_empty() {
                state.physical_baseline = None;
                state.before_close_snapshots.clear();
                state.session_initial_physical_baseline.take()
            } else {
                None
            };
            if !self.backend.is_available() {
                state.topology_gen = state.topology_gen.saturating_add(1);
                return;
            }
            (
                removed_mapping_id,
                before_close,
                initial_baseline,
                state.topology_gen,
            )
        };

        // Wait boundedly OUTSIDE both locks for the closed virtual output to vanish from
        // compositor snapshots so other workers' queries and allocations never block here.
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

        let _commit = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (active, slots_now_empty, gen_unchanged) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                collect_active_specs(&state.slots),
                state.slots.is_empty(),
                state.topology_gen == gen_at_remove,
            )
        };

        let cached_snap = if gen_unchanged { latest_snapshot } else { None };
        if !active.is_empty() {
            let live_opt = cached_snap.or_else(|| self.backend.snapshot().ok());
            if let Some(live) = live_opt {
                let patches =
                    solve_layout_patches(&[], &active, &live, PhysicalPolicy::RespectLive);
                if !patches.is_empty() {
                    if let Err(err) = self.backend.apply(&patches) {
                        log::warn!(
                            "g3d-desk display: compacting remaining virtual slots after closing slot {} failed: {err}",
                            slot.0
                        );
                    }
                }
            }
        } else if slots_now_empty {
            if let (Some(base), Some(before)) = (initial_baseline, before_close) {
                let after_opt = cached_snap.or_else(|| self.backend.snapshot().ok());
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

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.topology_gen = state.topology_gen.saturating_add(1);
    }

    /// Reassign 2D grid coordinates for active virtual slots and reflow virtuals immediately
    /// while leaving live physical monitors untouched ([`PhysicalPolicy::RespectLive`]).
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
        let _commit = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (previous, active) = {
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

            let previous: Vec<(VirtualSlotId, u64, GridCoord)> = ordered
                .iter()
                .filter_map(|&(slot, _)| state.slots.get(&slot).map(|e| (slot, e.epoch, e.coord)))
                .collect();

            for &(slot, coord) in ordered {
                if let Some(entry) = state.slots.get_mut(&slot) {
                    entry.coord = coord;
                    if let Some(ref mut spec) = entry.spec {
                        spec.coord = coord;
                    }
                }
            }
            (previous, collect_active_specs(&state.slots))
        };

        if self.backend.is_available() {
            let apply_res = self.backend.snapshot().and_then(|live| {
                let patches =
                    solve_layout_patches(&[], &active, &live, PhysicalPolicy::RespectLive);
                if patches.is_empty() {
                    Ok(())
                } else {
                    self.backend.apply(&patches)
                }
            });
            if let Err(err) = apply_res {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                for (slot, old_epoch, old_coord) in previous {
                    if let Some(entry) = state.slots.get_mut(&slot).filter(|e| e.epoch == old_epoch)
                    {
                        entry.coord = old_coord;
                        if let Some(ref mut spec) = entry.spec {
                            spec.coord = old_coord;
                        }
                    }
                }
                return Err(err);
            }
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
            if live_out.enabled != base.enabled
                || (live_out.enabled
                    && (live_out.pos != base.pos
                        || live_out.physical_size != base.physical_size
                        || live_out.scale_pct != base.scale_pct))
            {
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    use super::*;
    use crate::display::types::{NoopDisplayBackend, OutputPatch};

    struct MockBackendState {
        outputs: Vec<CompositorOutput>,
        applied: Vec<Vec<OutputPatch>>,
        snapshot_calls: usize,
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
                    snapshot_calls: 0,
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

        fn snapshot_call_count(&self) -> usize {
            self.state.lock().expect("mock lock").snapshot_calls
        }
    }

    impl DisplayBackend for MockDisplayBackend {
        fn snapshot(&self) -> Result<Vec<CompositorOutput>, String> {
            let mut st = self.state.lock().expect("mock lock");
            st.snapshot_calls += 1;
            Ok(st.outputs.clone())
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

        let (s1, e1) = ctl.allocate_virtual_slot();
        assert_eq!(s1, VirtualSlotId(1));
        backend.add_output(virt("Virtual-virtual-xdp-kde-", (0, 0), (1920, 1080)));
        let (gen1, mid1, pos1) = ctl
            .register_virtual(s1, e1, Some("Virtual-virtual-xdp-kde-"), 1920, 1080, 100)
            .expect("register virt-1");
        assert_eq!(gen1, 1);
        assert_eq!(mid1, "Virtual-virtual-xdp-kde-");
        assert_eq!(pos1, (1920, 0));
        assert_eq!(backend.output_pos(&mid1), Some((1920, 0)));

        let batches = backend.applied_batches();
        assert_eq!(batches.len(), 1);
        assert!(
            batches[0]
                .iter()
                .all(|p| p.name == "Virtual-virtual-xdp-kde-"),
            "unexpected physical churn: {:?}",
            batches[0]
        );

        let (s2, e2) = ctl.allocate_virtual_slot();
        assert_eq!(s2, VirtualSlotId(2));
        backend.add_output(virt("Virtual-virtual-xdp-kde--1", (0, 0), (1280, 720)));
        let (gen2, mid2, pos2) = ctl
            .register_virtual(s2, e2, Some("Virtual-virtual-xdp-kde--1"), 1280, 720, 100)
            .expect("register virt-2");
        assert_eq!(gen2, 2);
        assert_eq!(pos2, (3840, 0));
        assert_eq!(backend.output_pos(&mid2), Some((3840, 0)));

        assert_eq!(
            ctl.excluded_virtual_mapping_ids(),
            vec![mid1.clone(), mid2.clone()]
        );

        let before_apply_count = backend.applied_batches().len();
        let gen_noop = ctl
            .update_virtual_geometry(s1, e1, 1920, 1080, 100)
            .expect("deduped geometry");
        assert_eq!(gen_noop, gen2);
        assert_eq!(backend.applied_batches().len(), before_apply_count);

        let gen3 = ctl
            .update_virtual_geometry(s1, e1, 3000, 2000, 200)
            .expect("resize+scale virt-1");
        assert_eq!(gen3, 3);
        assert_eq!(backend.applied_batches().len(), before_apply_count + 1);
        assert_eq!(backend.output_scale(&mid1), Some(200));
        assert_eq!(backend.output_pos(&mid2), Some((3420, 0)));

        let gen4 = ctl
            .set_virtual_grid_order(&[
                (s2, GridCoord { row: 0, col: 0 }),
                (s1, GridCoord { row: 0, col: 1 }),
            ])
            .expect("reorder grid");
        assert_eq!(gen4, 4);
        assert_eq!(backend.output_pos(&mid2), Some((1920, 0)));
        assert_eq!(backend.output_pos(&mid1), Some((3200, 0)));

        ctl.set_virtual_grid_order(&[
            (s1, GridCoord { row: 0, col: 0 }),
            (s2, GridCoord { row: 0, col: 1 }),
        ])
        .expect("restore order");
        assert_eq!(backend.output_pos(&mid2), Some((3420, 0)));

        backend.remove_output(&mid1);
        ctl.finish_virtual_close_for_epoch(s1, e1);
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec![mid2.clone()]);
        assert_eq!(backend.output_pos(&mid2), Some((1920, 0)));

        let apply_after_compact = backend.applied_batches().len();
        ctl.finish_virtual_close_for_epoch(s1, e1);
        assert_eq!(backend.applied_batches().len(), apply_after_compact);
    }

    #[test]
    fn probe_p2_mid_session_user_physical_changes_survive_resize_compaction_and_reorder() {
        let backend = MockDisplayBackend::new(vec![
            phys("DP-5", true, (0, 0), (1920, 1080)),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080)),
        ]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        let (s1, e1) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-1", (1920, 0), (1920, 1080)));
        ctl.register_virtual(s1, e1, Some("Virtual-1"), 1920, 1080, 100)
            .expect("register v1");

        let (s2, e2) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-2", (3840, 0), (1280, 720)));
        ctl.register_virtual(s2, e2, Some("Virtual-2"), 1280, 720, 100)
            .expect("register v2");

        // Mid-session user turns HDMI-A-2 ON at (-1920, 0) AND moves DP-5 to (0, 500)!
        backend.set_output_enabled("HDMI-A-2", true, (-1920, 0));
        backend.set_output_enabled("DP-5", true, (0, 500));

        // 1. Viewer resize + scale on virt-1 MUST preserve both HDMI-A-2 and DP-5!
        ctl.update_virtual_geometry(s1, e1, 2560, 1440, 200)
            .expect("resize v1");
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
        assert_eq!(backend.output_pos("DP-5"), Some((0, 500)));

        // 2. Grid reorder MUST preserve both HDMI-A-2 and DP-5!
        ctl.set_virtual_grid_order(&[
            (s2, GridCoord { row: 0, col: 0 }),
            (s1, GridCoord { row: 0, col: 1 }),
        ])
        .expect("reorder");
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
        assert_eq!(backend.output_pos("DP-5"), Some((0, 500)));

        // 3. Compaction on virt-2 close MUST preserve both HDMI-A-2 and DP-5!
        backend.remove_output("Virtual-2");
        ctl.finish_virtual_close_for_epoch(s2, e2);
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
        assert_eq!(backend.output_pos("DP-5"), Some((0, 500)));
        assert_eq!(backend.output_pos("Virtual-1"), Some((1920, 0)));
    }

    #[test]
    fn probe_p1_and_p1b_stale_epoch_close_never_removes_reused_slot_or_wipes_baseline() {
        let backend = MockDisplayBackend::new(vec![
            phys("DP-5", true, (0, 0), (1920, 1080)),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080)),
        ]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        // Probe P1 (slot reused + registered):
        let (sa, ea) = ctl.allocate_virtual_slot();
        assert_eq!(sa, VirtualSlotId(1));
        backend.add_output(virt("Virtual-A", (1920, 0), (1920, 1080)));
        ctl.register_virtual(sa, ea, Some("Virtual-A"), 1920, 1080, 100)
            .expect("register A");
        backend.remove_output("Virtual-A");
        ctl.finish_virtual_close_for_epoch(sa, ea);

        // Worker B reconnects and reuses slot 1 under a newer epoch.
        let (sb, eb) = ctl.allocate_virtual_slot();
        assert_eq!(sb, VirtualSlotId(1));
        assert!(eb > ea);
        backend.add_output(virt("Virtual-B", (1920, 0), (1920, 1080)));
        ctl.register_virtual(sb, eb, Some("Virtual-B"), 1920, 1080, 100)
            .expect("register B");

        // Stale lease drop for worker A calls finish_virtual_close_for_epoch(sa, ea) -> no-op!
        ctl.finish_virtual_close_for_epoch(sa, ea);
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec!["Virtual-B"]);
        ctl.update_virtual_geometry(sb, eb, 2560, 1440, 200)
            .expect("B must remain registered and resizable");

        // Next allocation gets slot 2, NOT slot 1.
        let (sc, ec) = ctl.allocate_virtual_slot();
        assert_eq!(sc, VirtualSlotId(2));
        ctl.finish_virtual_close_for_epoch(sc, ec);
        backend.remove_output("Virtual-B");
        ctl.finish_virtual_close_for_epoch(sb, eb);

        // Probe P1b (slot reused + still unregistered when stale lease drops -> baseline preserved):
        let (sa2, ea2) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-A2", (1920, 0), (1920, 1080)));
        ctl.register_virtual(sa2, ea2, Some("Virtual-A2"), 1920, 1080, 100)
            .expect("register A2");
        backend.remove_output("Virtual-A2");
        ctl.finish_virtual_close_for_epoch(sa2, ea2);

        // Worker B2 allocates slot 1 (capturing baseline with HDMI-A-2 OFF) before opening portal.
        let (sb2, eb2) = ctl.allocate_virtual_slot();
        assert_eq!(sb2, VirtualSlotId(1));
        assert!(eb2 > ea2);

        // Portal opens and KWin spuriously re-enables HDMI-A-2 and stacks Virtual-B2 at (0,0).
        backend.set_output_enabled("HDMI-A-2", true, (-1920, 0));
        backend.add_output(virt("Virtual-B2", (0, 0), (1920, 1080)));

        // Worker A2's stale lease drops BEFORE B2 registers -> MUST NOT remove slot 1 or wipe baseline!
        ctl.finish_virtual_close_for_epoch(sa2, ea2);

        // B2 registers and startup fixup MUST still disable spurious HDMI-A-2 and unoverlap B2!
        ctl.register_virtual(sb2, eb2, Some("Virtual-B2"), 1920, 1080, 100)
            .expect("register B2");
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(false));
        assert_eq!(backend.output_pos("Virtual-B2"), Some((1920, 0)));
    }

    #[test]
    fn probe_p3_hintless_register_never_hijacks_preexisting_or_ambiguous_virtuals() {
        let backend = MockDisplayBackend::new(vec![
            phys("DP-5", true, (0, 0), (1920, 1080)),
            virt("Virtual-unmanaged-krfb", (1920, 0), (1280, 720)),
        ]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        let (s1, e1) = ctl.allocate_virtual_slot();
        let applies_before = backend.applied_batches().len();

        // Case A: 0 newly appeared virtual outputs -> MUST return Err and NEVER touch krfb!
        assert!(ctl.register_virtual(s1, e1, None, 1920, 1080, 100).is_err());
        assert_eq!(backend.applied_batches().len(), applies_before);
        assert_eq!(
            backend.output_pos("Virtual-unmanaged-krfb"),
            Some((1920, 0))
        );

        // Case B: 2 newly appeared virtual outputs -> ambiguous, MUST return Err!
        backend.add_output(virt("Virtual-new-a", (0, 0), (1920, 1080)));
        backend.add_output(virt("Virtual-new-b", (0, 0), (1920, 1080)));
        assert!(ctl.register_virtual(s1, e1, None, 1920, 1080, 100).is_err());
        assert_eq!(backend.applied_batches().len(), applies_before);

        // Case C: exactly 1 newly appeared virtual output alongside krfb -> matches ONLY the new one!
        backend.remove_output("Virtual-new-b");
        let (_, mid, pos) = ctl
            .register_virtual(s1, e1, None, 1920, 1080, 100)
            .expect("unique new virtual output");
        assert_eq!(mid, "Virtual-new-a");
        assert_eq!(pos, (1920, 0));
        assert_eq!(backend.output_pos("Virtual-new-a"), Some((1920, 0)));
    }

    #[test]
    fn single_virtual_same_scale_resize_skips_backend_while_two_virtual_resize_reflows() {
        let backend = MockDisplayBackend::new(vec![phys("DP-5", true, (0, 0), (1920, 1080))]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        let (s1, e1) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-1", (1920, 0), (1920, 1080)));
        ctl.register_virtual(s1, e1, Some("Virtual-1"), 1920, 1080, 100)
            .expect("register v1");

        let snaps_before = backend.snapshot_call_count();
        let applies_before = backend.applied_batches().len();

        // Single virtual + same scale drag-resize -> 0 snapshot calls and 0 apply calls!
        ctl.update_virtual_geometry(s1, e1, 2560, 1440, 100)
            .expect("single-virtual same-scale resize");
        assert_eq!(backend.snapshot_call_count(), snaps_before);
        assert_eq!(backend.applied_batches().len(), applies_before);

        // Single virtual + scale change -> DOES query and apply the new scale!
        ctl.update_virtual_geometry(s1, e1, 2560, 1440, 200)
            .expect("single-virtual scale change");
        assert!(backend.snapshot_call_count() > snaps_before);
        assert_eq!(backend.applied_batches().len(), applies_before + 1);
        assert_eq!(backend.output_scale("Virtual-1"), Some(200));

        // Now spawn virt-2 (anchored past updated virt-1 logical width 2560/2 = 1280 -> 1920+1280=3200).
        let (s2, e2) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-2", (0, 0), (1280, 720)));
        let (_, _, pos2) = ctl
            .register_virtual(s2, e2, Some("Virtual-2"), 1280, 720, 100)
            .expect("register v2");
        assert_eq!(pos2, (3200, 0));

        // With 2 virtuals active, same-scale resize of virt-1 (3000x1600 @ 200% -> logical 1500)
        // MUST reflow virt-2 to 1920 + 1500 = 3420!
        let applies_two = backend.applied_batches().len();
        ctl.update_virtual_geometry(s1, e1, 3000, 1600, 200)
            .expect("two-virtual same-scale resize");
        assert_eq!(backend.applied_batches().len(), applies_two + 1);
        assert_eq!(backend.output_pos("Virtual-2"), Some((3420, 0)));
    }

    #[test]
    fn teardown_wait_does_not_hold_state_mutex_for_queries_or_new_allocations() {
        struct BlockingTeardownBackend {
            entered_wait: Barrier,
            release_wait: Barrier,
            block_next_snapshot: AtomicUsize,
            outputs: Mutex<Vec<CompositorOutput>>,
        }

        impl DisplayBackend for BlockingTeardownBackend {
            fn snapshot(&self) -> Result<Vec<CompositorOutput>, String> {
                if self
                    .block_next_snapshot
                    .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.entered_wait.wait();
                    self.release_wait.wait();
                }
                Ok(self.outputs.lock().expect("lock").clone())
            }

            fn apply(&self, _patches: &[OutputPatch]) -> Result<(), String> {
                Ok(())
            }

            fn is_available(&self) -> bool {
                true
            }
        }

        let backend = Arc::new(BlockingTeardownBackend {
            entered_wait: Barrier::new(2),
            release_wait: Barrier::new(2),
            block_next_snapshot: AtomicUsize::new(0),
            outputs: Mutex::new(vec![
                phys("DP-5", true, (0, 0), (1920, 1080)),
                virt("Virtual-1", (1920, 0), (1920, 1080)),
            ]),
        });
        let ctl = Arc::new(DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        ));

        let (s1, e1) = ctl.allocate_virtual_slot();
        ctl.register_virtual(s1, e1, Some("Virtual-1"), 1920, 1080, 100)
            .expect("register v1");

        // Arm the blocking snapshot on teardown wait.
        backend
            .outputs
            .lock()
            .expect("lock")
            .retain(|o| o.name != "Virtual-1");
        backend.block_next_snapshot.store(1, Ordering::Release);

        let ctl_close = Arc::clone(&ctl);
        let closer = thread::spawn(move || {
            ctl_close.finish_virtual_close_for_epoch(s1, e1);
        });

        // Wait deterministically until finish_virtual_close_for_epoch is inside backend.snapshot().
        backend.entered_wait.wait();

        // Both excluded_virtual_mapping_ids() and allocate_virtual_slot() MUST succeed immediately
        // without blocking on the in-flight teardown wait!
        assert!(ctl.excluded_virtual_mapping_ids().is_empty());
        let (s2, e2) = ctl.allocate_virtual_slot();
        assert_eq!(s2, VirtualSlotId(1));
        assert!(e2 > e1);

        // Release the blocked teardown snapshot and join cleanly.
        backend.release_wait.wait();
        closer.join().expect("closer join");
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
                let (slot, epoch) = ctl_c.allocate_virtual_slot();
                backend_c.add_output(virt(name, (0, 0), (1600, 900)));
                let (_, mid, pos) = ctl_c
                    .register_virtual(slot, epoch, Some(name), 1600, 900, 100)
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

        let (s1, e1) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-1", (1920, 0), (1920, 1080)));
        ctl.register_virtual(s1, e1, Some("Virtual-1"), 1920, 1080, 100)
            .expect("register");

        backend.set_output_enabled("HDMI-A-2", true, (-1920, 0));
        ctl.prepare_virtual_close(s1, e1);

        backend.remove_output("Virtual-1");
        backend.set_output_enabled("HDMI-A-2", false, (-1920, 0));
        ctl.finish_virtual_close_for_epoch(s1, e1);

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

        let (s1, e1) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-1", (1920, 0), (1920, 1080)));
        ctl.register_virtual(s1, e1, Some("Virtual-1"), 1920, 1080, 100)
            .expect("register v1");

        backend.set_output_enabled("HDMI-A-2", true, (-1920, 0));
        let (s2, e2) = ctl.allocate_virtual_slot();
        backend.add_output(virt("Virtual-2", (0, 0), (1280, 720)));
        ctl.register_virtual(s2, e2, Some("Virtual-2"), 1280, 720, 100)
            .expect("register v2");
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
        assert_eq!(backend.output_pos("Virtual-2"), Some((3840, 0)));

        ctl.prepare_virtual_close(s2, e2);
        backend.remove_output("Virtual-2");
        ctl.finish_virtual_close_for_epoch(s2, e2);
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));

        ctl.prepare_virtual_close(s1, e1);
        backend.remove_output("Virtual-1");
        backend.set_output_enabled("HDMI-A-2", false, (-1920, 0));
        ctl.finish_virtual_close_for_epoch(s1, e1);
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(true));
    }

    #[test]
    fn noop_backend_still_tracks_virtual_slots_and_excluded_ids() {
        let ctl = DisplayController::new(Arc::new(NoopDisplayBackend));
        let (s1, e1) = ctl.allocate_virtual_slot();
        let (s2, e2) = ctl.allocate_virtual_slot();
        assert_eq!(s1, VirtualSlotId(1));
        assert_eq!(s2, VirtualSlotId(2));

        let (_, mid1, pos1) = ctl
            .register_virtual(s1, e1, Some("gnome-virt-1"), 1920, 1080, 100)
            .expect("register noop 1");
        let (_, mid2, pos2) = ctl
            .register_virtual(s2, e2, Some("gnome-virt-2"), 1280, 720, 100)
            .expect("register noop 2");
        assert_eq!(pos1, (0, 0));
        assert_eq!(pos2, (1920, 0));
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec![mid1, mid2]);

        ctl.finish_virtual_close_for_epoch(s1, e1);
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec!["gnome-virt-2"]);
        let (s3, e3) = ctl.allocate_virtual_slot();
        assert_eq!(s3, VirtualSlotId(1));
        assert!(e3 > e2);
    }

    #[test]
    fn allocate_during_in_flight_spawn_does_not_adopt_kwin_mutation_as_baseline() {
        // Reproduces confirm-pass C1: Worker B is allocated, KWin mutates disabled HDMI-A-2 ->
        // enabled when B's portal spawns, and Worker C calls allocate_virtual_slot while B is
        // still unregistered (and even if B registers immediately afterward). C must NOT adopt
        // HDMI-A-2=enabled into physical_baseline.
        let backend = MockDisplayBackend::new(vec![
            phys("DP-5", true, (0, 0), (1920, 1080)),
            phys("HDMI-A-2", false, (-1920, 0), (1920, 1080)),
        ]);
        let ctl = DisplayController::with_teardown_wait(
            Arc::clone(&backend) as Arc<dyn DisplayBackend>,
            Duration::from_millis(10),
            Duration::ZERO,
        );

        let (sb, eb) = ctl.allocate_virtual_slot();
        backend.set_output_enabled("HDMI-A-2", true, (0, 360));
        backend.add_output(virt("Virtual-B", (0, 0), (1920, 1080)));

        // Worker C allocates while Worker B's spawn is still unregistered and KWin is mutated.
        let (sc, ec) = ctl.allocate_virtual_slot();

        // B registers and restores HDMI-A-2 -> disabled.
        ctl.register_virtual(sb, eb, Some("Virtual-B"), 1920, 1080, 100)
            .expect("register B");
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(false));

        // C registers: physical_baseline must still have HDMI-A-2=false, NOT re-enable it.
        backend.add_output(virt("Virtual-C", (0, 0), (1280, 720)));
        ctl.register_virtual(sc, ec, Some("Virtual-C"), 1280, 720, 100)
            .expect("register C");
        assert_eq!(backend.output_enabled("HDMI-A-2"), Some(false));
        assert_eq!(backend.output_pos("Virtual-B"), Some((1920, 0)));
        assert_eq!(backend.output_pos("Virtual-C"), Some((3840, 0)));
    }
}
