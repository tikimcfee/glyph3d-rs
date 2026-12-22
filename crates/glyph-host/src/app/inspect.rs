//! Introspection: `ListPorts`, `Inspect` inputs and JSON, and the surface tree.

use std::collections::BTreeMap;
use std::time::Instant;

use glyph_compose::StageCompositor;

use super::templates::RegisteredProbe;
use glyph_wm::{Output, WindowId};

use super::{output, StageApp};
use crate::metrics::{InspectInputs, InspectTelemetry};
use crate::providers::{HostProvider, ProviderCounts};

impl StageApp {
    pub(super) fn list_ports(&self) -> serde_json::Value {
        let dmabuf_frames: u64 = self
            .providers
            .values()
            .map(HostProvider::dmabuf_frames_presented)
            .sum();
        serde_json::json!({
            "control_socket": self
                .control_server
                .as_ref()
                .map(|s| s.socket_path().display().to_string()),
            "surface_socket": self
                .frame_ring
                .as_ref()
                .map(|r| r.socket_path().display().to_string()),
            "wayland_display": self.wayland.display(),
            "dmabuf_enabled": self.wayland.dmabuf_enabled(),
            "dmabuf_frames_presented": dmabuf_frames,
            "state_path": self.state_path.display().to_string(),
            "termd_ns": self.opts.termd_ns,
            "isolated": self.opts.isolated,
            "config_path": self.config_path.as_ref().map(|p| p.display().to_string()),
            "live_dir": self.live_store.as_ref().map(|s| s.dir().display().to_string()),
            "providers": ProviderCounts::count(self.providers.values()),
        })
    }

    pub(super) fn build_inspect_inputs_readonly(&self) -> InspectInputs {
        let dmabuf_frames: u64 = self
            .providers
            .values()
            .map(HostProvider::dmabuf_frames_presented)
            .sum();
        let shm_frames: u64 = self
            .providers
            .values()
            .map(HostProvider::shm_frames_presented)
            .sum();
        let adapters = if self.fleet.is_enabled() {
            vec!["fleet".to_owned()]
        } else {
            Vec::new()
        };
        InspectInputs {
            window_count: self.wm.windows.len(),
            output_count: self.wm.outputs.len(),
            workspace_count: self.wm.workspaces.len(),
            providers: ProviderCounts::count(self.providers.values()),
            gpu_textures: self
                .compositor
                .as_ref()
                .map_or(0, StageCompositor::texture_count),
            dmabuf_enabled: self.wayland.dmabuf_enabled(),
            dmabuf_frames,
            shm_frames,
            tracked_apps: self.launcher.registry().active_count(),
            cached_apps: self.launcher.cached_entries().len(),
            adapters,
        }
    }

    pub(super) fn build_inspect_inputs(&mut self) -> InspectInputs {
        self.reap_tracked_apps();
        self.build_inspect_inputs_readonly()
    }

    pub(super) fn build_inspect_telemetry(&self) -> InspectTelemetry {
        let mut telemetry = InspectTelemetry {
            compose_stats: self
                .compositor
                .as_ref()
                .map_or_default(StageCompositor::stats),
            gpu_memory: self
                .compositor
                .as_ref()
                .map_or_default(StageCompositor::gpu_memory_stats),
            device_memory: None,
            gpu_passes_ms: self
                .compositor
                .as_ref()
                .map_or_else(BTreeMap::new, StageCompositor::last_gpu_passes_ms),
            config_gen: self.config_gen,
            shader_gen: self.shader_gen,
            shader_errors: self
                .shader_errors
                .iter()
                .map(|(k, v)| (k.as_str().to_owned(), v.clone()))
                .collect(),
            config_error: self.config_status.inspect_error().map(str::to_owned),
            plugin_gen: self.ui_plugins.plugin_gen(),
            plugin_generations_loaded: self.ui_plugins.generations_loaded(),
            plugin_error: self.ui_plugins.last_error().map(str::to_owned),
            template_count: self.templates.len(),
            active_probes: self
                .probes
                .values()
                .filter(|p| p.active)
                .map(RegisteredProbe::status)
                .collect(),
            log_path: self.diagnostics.log_path().map(str::to_owned),
            isolated: self.opts.isolated,
            config_path: self.config_path.as_ref().map(|p| p.display().to_string()),
            live_dir: self
                .live_store
                .as_ref()
                .map(|s| s.dir().display().to_string()),
            last_error: self.diagnostics.last_error().map(str::to_owned),
            recent_events: self.diagnostics.recent_events(),
        };
        if let Some(gpu) = self.gpu.as_ref() {
            telemetry = telemetry.with_adapter_memory(&gpu.adapter);
        }
        telemetry
    }

    pub(super) fn build_inspect_json(&self, include_probes: bool) -> serde_json::Value {
        let inputs = self.build_inspect_inputs_readonly();
        let mut telemetry = self.build_inspect_telemetry();
        if !include_probes {
            telemetry.active_probes.clear();
        }
        let snapshot = self.metrics.snapshot_with_telemetry(inputs, telemetry);
        serde_json::to_value(snapshot).unwrap_or(serde_json::Value::Null)
    }

    pub(super) fn build_surface_tree(&self) -> serde_json::Value {
        let outputs: Vec<serde_json::Value> = self
            .wm
            .outputs
            .values()
            .map(|out| {
                let (working_area, _) = self.wm.layers_for_output(out.id);
                let layout_area = self.wm.layout_area(out.id);
                let hud_layers = self.hud_layers_json(out);

                let workspaces: Vec<serde_json::Value> = out
                    .workspaces
                    .iter()
                    .filter_map(|ws_id| {
                        let ws = self.wm.workspaces.get(ws_id)?;
                        let windows: Vec<serde_json::Value> = ws
                            .layout
                            .windows()
                            .into_iter()
                            .chain(ws.floating.iter().copied())
                            .filter_map(|wid| self.window_json(wid))
                            .collect();
                        Some(serde_json::json!({
                            "id": ws.id.0,
                            "name": ws.name,
                            "active": *ws_id == out.active_workspace,
                            "view_offset": ws.view_offset,
                            "target_view_offset": ws.target_view_offset,
                            "fullscreen_window": ws.fullscreen_window.map(|w| w.0),
                            "windows": windows,
                        }))
                    })
                    .collect();
                let acquire_hold = self.screens.acquire_hold_cause(out.id);
                let mut out_json = serde_json::json!({
                    "id": out.id.0,
                    "name": out.name,
                    "logical_size": [out.logical_size.0, out.logical_size.1],
                    "scale_factor": out.scale_factor,
                    "position": [out.position.0, out.position.1],
                    "active_workspace": out.active_workspace.0,
                    "overview": out.overview,
                    "projection": self.wm.projection,
                    "working_area": [working_area.x, working_area.y, working_area.width, working_area.height],
                    "layout_area": [layout_area.x, layout_area.y, layout_area.width, layout_area.height],
                    "acquire_held": acquire_hold.is_some(),
                    "workspaces": workspaces,
                    "hud_layers": hud_layers,
                });
                if let Some(cause) = acquire_hold {
                    out_json["acquire_hold_cause"] = serde_json::json!(cause.as_str());
                }
                out_json
            })
            .collect();
        let now = Instant::now();
        // The dock's group list: each group with its state, and its terminals (folded groups
        // list only those with a window), each saying whether it has a window.
        let mut groups: Vec<serde_json::Value> = Vec::new();
        for row in self.build_hidden_terminal_entries(now, &[]) {
            if row.machine.is_some() {
                continue;
            }
            if row.group.is_some() {
                groups.push(serde_json::json!({
                    "group": row.termd_id,
                    "state": row.subtitle,
                    "folded": row.group,
                    "hidden_count": row.hidden_count,
                    "stop_armed_progress": row.kill_armed_progress,
                    "terminals": [],
                }));
            } else if let Some(terms) = groups
                .last_mut()
                .and_then(|g| g["terminals"].as_array_mut())
            {
                terms.push(serde_json::json!({
                    "key": row.termd_id,
                    "title": row.title,
                    "cwd": row.subtitle,
                    "open": row.open,
                    "kill_armed_progress": row.kill_armed_progress,
                }));
            }
        }
        serde_json::json!({
            "active_output": self.wm.seat.active_output.map(|o| o.0),
            "keyboard_focus": self.wm.seat.keyboard_focus.map(|w| w.0),
            "debug_overlay": self.debug_overlay,
            "groups": groups,
            "outputs": outputs,
        })
    }

    /// The HUD layers drawn last frame on `out`, as `tree` reports them.
    fn hud_layers_json(&self, out: &Output) -> Vec<serde_json::Value> {
        let state = self.outputs.get(&out.id);
        let hud_ids = state.map(|o| o.hud);
        let mut hud_layers: Vec<serde_json::Value> = output::hit_regions(&self.outputs, out.id)
            .iter()
            .map(|hr| {
                let kind = if hud_ids.is_some_and(|ids| ids.dock == hr.layer_id) {
                    "dock"
                } else if hud_ids.is_some_and(|ids| ids.minimap == hr.layer_id) {
                    "minimap"
                } else if hr.layer_id == self.palette_layer {
                    "palette"
                } else {
                    "hud"
                };
                let hit_boxes: Vec<serde_json::Value> = hr
                    .draw_list
                    .hit_boxes
                    .iter()
                    .map(|hb| {
                        serde_json::json!({
                            "id": hb.id,
                            "rect": hb.rect,
                        })
                    })
                    .collect();
                let mut entry = serde_json::json!({
                    "layer_id": hr.layer_id.0,
                    "kind": kind,
                    "rect": [hr.rect.x, hr.rect.y, hr.rect.width, hr.rect.height],
                    "rects": hr.draw_list.rects.len(),
                    "texts": hr.draw_list.texts.len(),
                    "hit_boxes": hit_boxes,
                });
                if kind == "dock" {
                    entry["active_tab"] = serde_json::json!(self.dock.active_tab().as_str());
                } else if kind == "palette" {
                    entry["scroll_px"] = serde_json::json!(self.palette.scroll_px());
                }
                entry
            })
            .collect();
        if let Some(perf_dl) = state.and_then(|o| o.perf_hud.as_ref()) {
            let card_rect = perf_dl
                .rects
                .first()
                .map_or([0.0, 0.0, out.logical_size.0, out.logical_size.1], |r| {
                    r.rect
                });
            let hit_boxes: Vec<serde_json::Value> = perf_dl
                .hit_boxes
                .iter()
                .map(|hb| serde_json::json!({ "id": hb.id, "rect": hb.rect }))
                .collect();
            hud_layers.push(serde_json::json!({
                "layer_id": self.perf_hud_layer.0,
                "kind": "perf_hud",
                "rect": card_rect,
                "rects": perf_dl.rects.len(),
                "texts": perf_dl.texts.len(),
                "hit_boxes": hit_boxes,
            }));
        }
        if let Some(tpl_draws) = state.map(|o| &o.template_cards) {
            for rt in tpl_draws {
                let hit_boxes: Vec<serde_json::Value> = rt
                    .draw_list
                    .hit_boxes
                    .iter()
                    .map(|hb| serde_json::json!({ "id": hb.id, "rect": hb.rect }))
                    .collect();
                hud_layers.push(serde_json::json!({
                    "layer_id": rt.layer_id.0,
                    "kind": "template",
                    "template_id": rt.id,
                    "rect": [rt.rect.x, rt.rect.y, rt.rect.width, rt.rect.height],
                    "rects": rt.draw_list.rects.len(),
                    "texts": rt.draw_list.texts.len(),
                    "hit_boxes": hit_boxes,
                }));
            }
        }
        let active_out = self
            .wm
            .seat
            .active_output
            .or_else(|| self.screens.output_ids().first().copied());
        if self.settings.is_open() && active_out == Some(out.id) {
            let srect = self.settings.rect(out.logical_size);
            hud_layers.push(serde_json::json!({
                "layer_id": self.settings_layer.0,
                "kind": "settings",
                "tab": self.settings.active_tab().id(),
                "recording": self.settings.is_recording(),
                "rect": [srect.x, srect.y, srect.width, srect.height],
            }));
        }
        if self.guide.is_open() && active_out == Some(out.id) {
            let grect = self.guide.rect(out.logical_size);
            hud_layers.push(serde_json::json!({
                "layer_id": self.guide_layer.0,
                "kind": "guide",
                "section": self.guide.active_section_id().unwrap_or(""),
                "font_px": self.guide.effective_font_px(self.live_config.theme.font_px),
                "text_scale": self.live_config.viewer.text_scale,
                "font_px_override": self.guide.font_px_override(),
                "rect": [grect.x, grect.y, grect.width, grect.height],
            }));
        }
        if self.viewer.is_open() && active_out == Some(out.id) {
            let vrect = self.viewer.rect(out.logical_size);
            hud_layers.push(serde_json::json!({
                "layer_id": self.viewer_layer.0,
                "kind": "viewer",
                "path": self.viewer.active_path().map(|p| p.display().to_string()).unwrap_or_default(),
                "mode": self.viewer.active_mode_str().unwrap_or(""),
                "line": self.viewer.focus_line(),
                "can_go_back": self.viewer.can_go_back(),
                "font_px": self.viewer.effective_font_px(self.live_config.theme.font_px),
                "text_scale": self.live_config.viewer.text_scale,
                "font_px_override": self.viewer.font_px_override(),
                "rect": [vrect.x, vrect.y, vrect.width, vrect.height],
            }));
        }
        if self.spawn_modal.is_open() && active_out == Some(out.id) {
            hud_layers.push(serde_json::json!({
                "layer_id": self.spawn_modal_layer.0,
                "kind": "spawn_modal",
                "mode": self.spawn_modal.mode().as_str(),
                "host": self.spawn_modal.selected_host_name().unwrap_or(""),
                "rect": [0.0, 0.0, out.logical_size.0, out.logical_size.1],
            }));
        }
        hud_layers
    }

    /// One window as `tree` reports it.
    fn window_json(&self, wid: WindowId) -> Option<serde_json::Value> {
        let w = self.wm.windows.get(&wid)?;
        let anim = self.animator.visual_window(w);
        let provider = self.providers.get(&w.surface);
        let provider_kind = match provider {
            Some(HostProvider::Terminal(_)) => "terminal",
            Some(HostProvider::Scene3D(_)) => "scene3d",
            Some(HostProvider::Wayland(_)) => "wayland",
            Some(HostProvider::ExternalRing(_)) => "external_ring",
            Some(HostProvider::RemoteStream(_)) => "remote_stream",
            Some(HostProvider::RemoteMedia(_)) => "remote_media",
            None => "none",
        };
        let texture = provider.and_then(|p| {
            let desc = p.as_provider().external_texture()?;
            Some(serde_json::json!({
                "texture_id": desc.texture_id,
                "size_px": [desc.width, desc.height],
                "expect_px": [desc.expect_px.0, desc.expect_px.1],
                "premultiplied": desc.premultiplied,
                "src_rect": p.as_provider().texture_src_rect(),
            }))
        });
        let terminal = match provider {
            Some(HostProvider::Terminal(t)) => {
                let scr = provider.and_then(|p| p.as_provider().cell_screen());
                let (cw, ch) = t.cell_size();
                let stats = t.session_stats();
                Some(serde_json::json!({
                    "termd_id": t.termd_id(),
                    "cols": scr.as_ref().map_or(0, |s| s.cols),
                    "rows": scr.as_ref().map_or(0, |s| s.rows),
                    "cell_size": [cw, ch],
                    "font_px": t.effective_font_px(),
                    "font_px_override": t.font_size_override(),
                    "generation": scr.as_ref().map_or(0, |s| s.generation),
                    "waiting": t.waiting_why(),
                    "publishes": stats.map_or(0, |s| s.publishes),
                    "cells_frames": stats.map_or(0, |s| s.cells_frames),
                    "window_acks": stats.map_or(0, |s| s.window_acks),
                    "pace_hz": stats.map_or(0, |s| s.pace_hz),
                }))
            }
            _ => None,
        };
        let wayland = match provider {
            Some(HostProvider::Wayland(_)) => Some(serde_json::json!({
                "overlay_count": provider.map_or(0, |p| p.overlays().len()),
                "dmabuf_frames": provider.map_or(0, HostProvider::dmabuf_frames_presented),
                "shm_frames": provider.map_or(0, HostProvider::shm_frames_presented),
            })),
            _ => None,
        };
        Some(serde_json::json!({
            "id": w.id.0,
            "surface_id": w.surface.0,
            "title": w.title,
            "app_id": w.app_id,
            "visible": w.visible,
            "floating": self.wm.is_floating_window(wid),
            "focused": w.flags.focused,
            "urgent": w.flags.urgent,
            "fullscreen": w.flags.fullscreen,
            "local_rect": [w.local_rect.x, w.local_rect.y, w.local_rect.width, w.local_rect.height],
            "pose_translation": w.pose.translation.to_array(),
            "animated_translation": anim.transform.translation.to_array(),
            "bounds": [anim.bounds.width, anim.bounds.height, anim.bounds.depth],
            "has_clip": anim.clip.is_some(),
            "opacity": anim.opacity,
            "provider_kind": provider_kind,
            "texture": texture,
            "terminal": terminal,
            "wayland": wayland,
        }))
    }
}
