//! Introspection: `ListPorts`, `Inspect` inputs and JSON, and the surface tree.

use std::collections::BTreeMap;
use std::time::Instant;

use glyph_compose::StageCompositor;

use super::templates::RegisteredProbe;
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
            "control_socket": self.opts.control_socket.as_ref().map(|p| p.display().to_string()),
            "surface_socket": self
                .frame_ring
                .as_ref()
                .map(|r| r.socket_path().display().to_string()),
            "wayland_display": self.wayland.display(),
            "dmabuf_enabled": self.wayland.dmabuf_enabled(),
            "dmabuf_frames_presented": dmabuf_frames,
            "state_path": self.state_path.display().to_string(),
            "termd_ns": self.opts.termd_ns,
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
            config_error: self.config_error.clone(),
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
                        serde_json::json!({
                            "layer_id": hr.layer_id.0,
                            "kind": kind,
                            "rect": [hr.rect.x, hr.rect.y, hr.rect.width, hr.rect.height],
                            "rects": hr.draw_list.rects.len(),
                            "texts": hr.draw_list.texts.len(),
                            "hit_boxes": hit_boxes,
                        })
                    })
                    .collect();
                if let Some(perf_dl) = state.and_then(|o| o.perf_hud.as_ref()) {
                    let card_rect = perf_dl
                        .rects
                        .first()
                        .map_or([0.0, 0.0, out.logical_size.0, out.logical_size.1], |r| r.rect);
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
                            .filter_map(|wid| {
                                let w = self.wm.windows.get(&wid)?;
                                let anim = self.animator.visual_window(w);
                                let provider = self.providers.get(&w.surface);
                                let provider_kind = match provider {
                                    Some(HostProvider::Terminal(_)) => "terminal",
                                    Some(HostProvider::Scene3D(_)) => "scene3d",
                                    Some(HostProvider::Wayland(_)) => "wayland",
                                    Some(HostProvider::ExternalRing(_)) => "external_ring",
                                    Some(HostProvider::RemoteStream(_)) => "remote_stream",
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
                                        let scr = provider
                                            .and_then(|p| p.as_provider().cell_screen());
                                        Some(serde_json::json!({
                                            "termd_id": t.termd_id(),
                                            "cols": scr.as_ref().map_or(0, |s| s.cols),
                                            "rows": scr.as_ref().map_or(0, |s| s.rows),
                                            "generation": scr.as_ref().map_or(0, |s| s.generation),
                                            "waiting": t.waiting_why(),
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
                                    "floating": ws.floating.contains(&wid),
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
                            })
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
                serde_json::json!({
                    "id": out.id.0,
                    "name": out.name,
                    "logical_size": [out.logical_size.0, out.logical_size.1],
                    "scale_factor": out.scale_factor,
                    "position": [out.position.0, out.position.1],
                    "active_workspace": out.active_workspace.0,
                    "overview": out.overview,
                    "projection": self.wm.projection,
                    "working_area": [working_area.x, working_area.y, working_area.width, working_area.height],
                    "workspaces": workspaces,
                    "hud_layers": hud_layers,
                })
            })
            .collect();
        let now = Instant::now();
        let hidden_terminals: Vec<serde_json::Value> = self
            .build_hidden_terminal_entries(now)
            .into_iter()
            .map(|h| {
                serde_json::json!({
                    "termd_id": h.termd_id,
                    "title": h.title,
                    "subtitle": h.subtitle,
                    "kill_armed_progress": h.kill_armed_progress,
                })
            })
            .collect();
        serde_json::json!({
            "active_output": self.wm.seat.active_output.map(|o| o.0),
            "keyboard_focus": self.wm.seat.keyboard_focus.map(|w| w.0),
            "debug_overlay": self.debug_overlay,
            "hidden_terminals": hidden_terminals,
            "outputs": outputs,
        })
    }
}
