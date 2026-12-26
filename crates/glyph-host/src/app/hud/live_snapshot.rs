//! Phase 3 immutable [`HostSnapshot`] construction, deferred render-phase effect queueing,
//! and resident live guest HUD card rendering, hit-testing, and press dispatch.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use glam::Vec2;
use glyph_live_api::{
    FleetAgentSummary, HostSnapshot, LiveEffect, TerminalSummary, Text128, Text64, WindowPoseInfo,
    EVENT_HIT,
};
use glyph_wm::{CameraProjection, LayerSurfaceId, OutputId, Rect2D, WindowId, WorkspaceId};
use term_session::NsState;

use super::live_reconcile::MAX_LIVE_RECONCILE_EFFECTS;
use crate::app::output::RenderedLiveHudCard;
use crate::app::render::PreparedWindow;
use crate::app::{terminals, StageApp};
use crate::providers::HostProvider;

/// Open terminal provider metadata indexed by `(group_key, termd_id)` while building a
/// [`HostSnapshot`] so live `termd` listings and immediately-opened windows merge cleanly.
struct OpenTerminalSnap {
    window_id: u64,
    title: String,
    focused: bool,
}

/// Collected terminal-group and terminal-row view for a single [`HostSnapshot`].
struct TerminalSnapshotData {
    local_group: String,
    groups: Vec<Text64>,
    terminals: Vec<TerminalSummary>,
}

impl StageApp {
    /// High-tag base (`"LIVE"`) keeping guest HUD layers disjoint from WM & modal IDs.
    pub(in crate::app) const LIVE_HUD_LAYER_BASE: u64 = 0x4C49_5645_0000_0000;

    /// Whether `layer_id` belongs to a sandboxed live guest HUD card (excluded from WM hit
    /// regions so guest hit IDs cannot reach `parse_hud_hit_action`).
    pub(in crate::app) const fn is_live_hud_layer(layer_id: LayerSurfaceId) -> bool {
        (layer_id.0 & 0xFFFF_FFFF_0000_0000) == Self::LIVE_HUD_LAYER_BASE
    }

    /// Build an immutable [`HostSnapshot`] capturing Stage WM state, the resident process table,
    /// `g3d-termd` groups & terminals, `fleet` agents, and 3D world telemetry.
    pub(in crate::app) fn build_live_snapshot(
        &self,
        output_id: Option<OutputId>,
        dt_s: f32,
    ) -> Arc<HostSnapshot> {
        let target_out = output_id
            .or_else(|| self.active_overlay_output())
            .or_else(|| self.wm.outputs.keys().next().copied());
        let windows = target_out
            .map(|out_id| self.collect_window_pose_infos(out_id))
            .unwrap_or_default();
        self.build_live_snapshot_inner(target_out, dt_s, windows)
    }

    /// Build a Phase 3 [`HostSnapshot`] directly from the output's prepared baseline windows so
    /// `arrange`, `world`, and `hud` all share one coherent post-effect snapshot.
    pub(in crate::app) fn build_live_snapshot_for_frame(
        &self,
        output_id: OutputId,
        dt_s: f32,
        prepared: &[PreparedWindow],
    ) -> Arc<HostSnapshot> {
        let windows = prepared
            .iter()
            .map(|pw| {
                let app_id = self
                    .wm
                    .windows
                    .get(&pw.id)
                    .map_or("", |w| w.app_id.as_str());
                WindowPoseInfo {
                    window_id: pw.id.0,
                    translation: pw.transform.translation.to_array(),
                    size: [pw.bounds.width, pw.bounds.height],
                    depth: pw.bounds.depth,
                    focused: pw.focused,
                    urgent: pw.urgent,
                    title: Text64::from_str_trunc(&pw.label),
                    app_id: Text64::from_str_trunc(app_id),
                }
            })
            .collect();
        self.build_live_snapshot_inner(Some(output_id), dt_s, windows)
    }

    fn collect_window_pose_infos(&self, output_id: OutputId) -> Vec<WindowPoseInfo> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let single = [out.active_workspace];
        let ws_slice: &[WorkspaceId] =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                out.workspaces.as_slice()
            } else {
                &single
            };
        let mut windows = Vec::new();
        let mut push_win = |win_id: WindowId| {
            let Some(win) = self.wm.windows.get(&win_id) else {
                return;
            };
            if !win.visible {
                return;
            }
            let anim = self.animator.visual_window(win);
            windows.push(WindowPoseInfo {
                window_id: win.id.0,
                translation: anim.transform.translation.to_array(),
                size: [anim.bounds.width, anim.bounds.height],
                depth: anim.bounds.depth,
                focused: win.flags.focused,
                urgent: win.flags.urgent,
                title: Text64::from_str_trunc(&win.title),
                app_id: Text64::from_str_trunc(&win.app_id),
            });
        };
        for &ws_id in ws_slice {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            ws.layout.for_each_window(&mut push_win);
            for &win_id in &ws.floating {
                push_win(win_id);
            }
        }
        windows
    }

    fn collect_terminal_snapshot(&self, focused_window: u64) -> TerminalSnapshotData {
        // Host-OS `termd` capability snapshot (live namespaces + immediately opened unborn windows).
        let local_group = terminals::group_key(&self.terms.local);
        let mut group_set = BTreeSet::new();
        group_set.insert(local_group.clone());
        let mut open_terms: HashMap<(String, String), OpenTerminalSnap> = HashMap::new();
        for (&sid, provider) in &self.providers {
            if let HostProvider::Terminal(term) = provider {
                let gkey = terminals::group_key(term.target());
                group_set.insert(gkey.clone());
                let win_id = self.wm.surface_window.get(&sid).map_or(0, |w| w.0);
                let title = self
                    .wm
                    .surface_window
                    .get(&sid)
                    .and_then(|w| self.wm.windows.get(w))
                    .map_or_else(|| term.id().to_owned(), |w| w.title.clone());
                let focused = win_id != 0 && win_id == focused_window;
                open_terms.insert(
                    (gkey, term.id().to_owned()),
                    OpenTerminalSnap {
                        window_id: win_id,
                        title,
                        focused,
                    },
                );
            }
        }

        let mut terminals_out: Vec<TerminalSummary> = Vec::new();
        let mut seen_terms: HashSet<(String, String)> = HashSet::new();
        for (target, ns_state) in &self.terms.snapshot().namespaces {
            let gkey = terminals::group_key(target);
            group_set.insert(gkey.clone());
            let is_local = *target == self.terms.local;
            if let NsState::Live(infos) = ns_state {
                for info in infos {
                    let key = (gkey.clone(), info.id.clone());
                    seen_terms.insert(key.clone());
                    let (window_id, open, focused) = match open_terms.get(&key) {
                        Some(snap) => (snap.window_id, snap.window_id != 0, snap.focused),
                        None => (0, false, false),
                    };
                    terminals_out.push(TerminalSummary {
                        group: Text64::from_str_trunc(&gkey),
                        termd_id: Text64::from_str_trunc(&info.id),
                        label: Text64::from_str_trunc(&info.label),
                        title: Text64::from_str_trunc(&info.title),
                        cwd: Text128::from_str_trunc(&info.cwd),
                        window_id,
                        open,
                        focused,
                        local: is_local,
                    });
                }
            }
        }
        // Include newly spawned open terminals immediately (0-frame visibility before termd lists).
        for ((gkey, tid), snap) in open_terms {
            if seen_terms.contains(&(gkey.clone(), tid.clone())) {
                continue;
            }
            let is_local = gkey == local_group;
            terminals_out.push(TerminalSummary {
                group: Text64::from_str_trunc(&gkey),
                termd_id: Text64::from_str_trunc(&tid),
                label: Text64::EMPTY,
                title: Text64::from_str_trunc(&snap.title),
                cwd: Text128::EMPTY,
                window_id: snap.window_id,
                open: snap.window_id != 0,
                focused: snap.focused,
                local: is_local,
            });
        }
        terminals_out.sort_by(|a, b| {
            b.local
                .cmp(&a.local)
                .then_with(|| a.group.as_str().cmp(b.group.as_str()))
                .then_with(|| a.termd_id.as_str().cmp(b.termd_id.as_str()))
        });
        let groups = group_set
            .into_iter()
            .map(|g| Text64::from_str_trunc(&g))
            .collect();
        TerminalSnapshotData {
            local_group,
            groups,
            terminals: terminals_out,
        }
    }

    fn build_live_snapshot_inner(
        &self,
        output_id: Option<OutputId>,
        dt_s: f32,
        windows: Vec<WindowPoseInfo>,
    ) -> Arc<HostSnapshot> {
        let now = Instant::now();
        let viewport = output_id
            .and_then(|id| self.wm.outputs.get(&id))
            .map_or([1600.0, 1000.0], |o| [o.logical_size.0, o.logical_size.1]);
        let focused_window = self.wm.seat.keyboard_focus.map_or(0, |w| w.0);

        let term_snap = self.collect_terminal_snapshot(focused_window);

        // Host-OS `fleet` capability snapshot (single lock acquisition via FleetView).
        let fleet_enabled = self.fleet.is_enabled();
        let fleet_view = self.fleet.view();
        let fleet_connected = fleet_enabled && fleet_view.is_connected();
        let local_host_opt = fleet_view.local_host();
        let fleet_agents: Vec<FleetAgentSummary> = fleet_view
            .agents()
            .iter()
            .map(|a| {
                let is_local = local_host_opt
                    .filter(|h| !h.is_empty())
                    .is_none_or(|lh| a.host.is_empty() || a.host == lh);
                FleetAgentSummary {
                    name: Text64::from_str_trunc(&a.name),
                    host: Text64::from_str_trunc(&a.host),
                    status: Text64::from_str_trunc(a.status.as_str()),
                    backend: Text64::from_str_trunc(&a.backend),
                    session: Text64::from_str_trunc(&a.session),
                    local: is_local,
                }
            })
            .collect();

        let plugin_count = u32::try_from(self.live.loaded_count()).unwrap_or(u32::MAX);
        let plugin_rev = self.live.guest_code_revision();

        Arc::new(HostSnapshot {
            viewport,
            time_s: self.start_time.elapsed().as_secs_f32(),
            dt_s,
            fps: self.metrics.fps_at(now) as f32,
            frame_ms: self.metrics.render_stats().p50_ms as f32,
            perspective: self.wm.projection == CameraProjection::Perspective,
            dock_collapsed: output_id.map_or(self.live_config.dock.collapsed, |id| {
                self.dock_config_for(id).collapsed
            }),
            focused_window,
            windows,
            programs: self.live.program_summaries(),
            local_terminal_group: Text64::from_str_trunc(&term_snap.local_group),
            terminal_groups: term_snap.groups,
            terminals: term_snap.terminals,
            fleet_enabled,
            fleet_connected,
            fleet_local_host: local_host_opt.map_or(Text64::EMPTY, Text64::from_str_trunc),
            fleet_agents,
            world_stats: self.world_field.stats_snapshot(plugin_count, plugin_rev),
            world_input: self.world_field.peek_frame_input(),
        })
    }

    /// Queue any rare effects emitted during Phase 3 (`arrange`/`world`/`hud`) for safe Phase 2
    /// reconciliation on the next tick and schedule a redraw.
    pub(in crate::app) fn push_deferred_live_effects(
        &mut self,
        batch: Vec<(String, Vec<LiveEffect>)>,
    ) {
        if batch.is_empty() {
            return;
        }
        let existing: usize = self
            .deferred_live_effects
            .iter()
            .map(|(_, fx)| fx.len())
            .sum();
        let mut budget = MAX_LIVE_RECONCILE_EFFECTS.saturating_sub(existing);
        let mut added = false;
        for (sender, mut effects) in batch {
            if budget == 0 {
                break;
            }
            if effects.len() > budget {
                effects.truncate(budget);
            }
            if !effects.is_empty() {
                budget = budget.saturating_sub(effects.len());
                self.deferred_live_effects.push((sender, effects));
                added = true;
            }
        }
        if added {
            self.screens.mark_redraw_all();
        }
    }

    /// Phase 3c: render all enabled, hud-unmuted resident HUD cards for the active output.
    pub(super) fn render_live_hud_cards(
        &mut self,
        on_active_output: bool,
        frame_snapshot: Option<Arc<HostSnapshot>>,
    ) -> Vec<RenderedLiveHudCard> {
        if !cfg!(relax) || !on_active_output || !self.live.has_renderable_hud() {
            self.live_hud_wants_tick = false;
            return Vec::new();
        }
        let Some(frame_snapshot) = frame_snapshot else {
            self.live_hud_wants_tick = false;
            return Vec::new();
        };
        let pass = self.live.run_huds(frame_snapshot);
        self.push_deferred_live_effects(pass.deferred_effects);
        self.live_hud_wants_tick = pass.wants_tick;
        pass.cards
            .into_iter()
            .enumerate()
            .filter_map(|(idx, card)| {
                let (w, h) = card.draw_list.size;
                let has_content = !card.draw_list.rects.is_empty()
                    || !card.draw_list.texts.is_empty()
                    || !card.draw_list.hit_boxes.is_empty();
                if !has_content || w <= 0.0 || h <= 0.0 {
                    return None;
                }
                Some(RenderedLiveHudCard {
                    name: card.name,
                    layer_id: LayerSurfaceId(Self::LIVE_HUD_LAYER_BASE | (idx as u64 + 1)),
                    rect: Rect2D::new(card.origin[0], card.origin[1], w, h),
                    draw_list: Arc::new(card.draw_list),
                })
            })
            .collect()
    }

    /// Topmost live guest HUD card under `pt` on `output_id`: `(module_name, hit_id)` (where
    /// `hit_id` is empty when clicking the card body outside a named button).
    pub(in crate::app) fn live_hud_hit(
        &self,
        output_id: OutputId,
        pt: Vec2,
    ) -> Option<(String, String)> {
        self.outputs
            .get(&output_id)?
            .live_hud_cards
            .iter()
            .rev()
            .find_map(|card| {
                let lx = pt.x - card.rect.x;
                let ly = pt.y - card.rect.y;
                if lx < 0.0 || ly < 0.0 || lx > card.rect.width || ly > card.rect.height {
                    return None;
                }
                let hit_id = card.draw_list.hit_test(lx, ly).unwrap_or_default();
                Some((card.name.clone(), hit_id.to_owned()))
            })
    }

    /// Handle a left-press on a live resident HUD card: Phase 1 `on_event(EVENT_HIT)` ->
    /// Phase 2 immediate `reconcile_live_effects` (0-frame intra-frame latency!).
    pub(in crate::app) fn press_live_hud(&mut self, mod_name: &str, hit_id: &str) {
        self.live_pointer_captured = true;
        if hit_id.is_empty() {
            return;
        }
        let snap = self.build_live_snapshot(None, 0.0);
        match self
            .live
            .dispatch_event(mod_name, EVENT_HIT, "host", "hit", hit_id, snap)
        {
            Ok((effects, _reply)) => {
                self.reconcile_live_effects(vec![(mod_name.to_owned(), effects)]);
                self.screens.mark_redraw_all();
            }
            Err(err) => {
                let _ = self.flush_live_fault_events();
                log::warn!("glyph-host: live program '{mod_name}' hit '{hit_id}' failed: {err}");
            }
        }
    }
}
