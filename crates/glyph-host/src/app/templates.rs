//! Live HUD templates and telemetry probes (Tier 3a): their registry types, the ControlPort
//! commands that install and list them, rendering the cards, hit-testing them for the
//! pointer, evaluating probes, and the probe redraw gate.

use std::collections::{BTreeMap, HashMap};

use glam::Vec2;
use glyph_port::{ControlResponse, WmEvent};
use glyph_ui::{
    CompiledProbe, ProbeRule, ProbeSeverity, ProbeStatus, ThemeTokens, UiDrawList, UiTemplate,
};
use glyph_wm::{LayerSurfaceId, OutputId, Rect2D};

use super::output::OutputState;
use super::StageApp;

/// Maximum simultaneously installed declarative [`UiTemplate`] HUD cards.
pub(super) const MAX_LIVE_TEMPLATES: usize = 16;
/// Maximum simultaneously installed live telemetry [`ProbeRule`] predicates.
pub(super) const MAX_LIVE_PROBES: usize = 32;

pub(super) struct RegisteredProbe {
    pub(super) compiled: CompiledProbe,
    pub(super) active: bool,
    pub(super) label: String,
    pub(super) color: [f32; 4],
    pub(super) trigger_count: u64,
    pub(super) last_error: Option<String>,
}

/// Gate probe-triggered follow-up redraws per output so a frame caused by a probe can NEVER
/// schedule another probe-caused frame — even with 2+ outputs and parity expressions like
/// `round(total_frames / 2) * 2 == total_frames` whose `active` state flips on every frame.
///
/// When `active_transition && !was_probe_redraw`, EVERY output is marked pending (matching
/// `mark_redraw_all()`), so another output rendering first cannot clear this output's flag.
pub(super) fn consume_probe_redraw_gate(
    output_id: OutputId,
    active_transition: bool,
    outputs: &mut HashMap<OutputId, OutputState>,
) -> bool {
    let was_probe_redraw = outputs
        .get_mut(&output_id)
        .is_some_and(|o| std::mem::take(&mut o.probe_redraw_pending));
    if active_transition && !was_probe_redraw {
        for out in outputs.values_mut() {
            out.probe_redraw_pending = true;
        }
        true
    } else {
        false
    }
}

/// Evaluate all registered probes against `inspect_json`.
///
/// Returns `(transition_events, active_transition)` where `active_transition` is `true` strictly
/// when at least one probe flipped `active` state (`false -> true` or `true -> false`). Label-only
/// changes (e.g. `{{total_frames}}` or `{{fps}}`) still update `entry.label` for the next natural
/// frame without returning `true`, preventing `render_output -> mark_redraw_all` spin loops.
pub(super) fn evaluate_probe_map(
    probes: &mut BTreeMap<String, RegisteredProbe>,
    inspect_json: &serde_json::Value,
    theme: &ThemeTokens,
) -> (Vec<WmEvent>, bool) {
    let mut events = Vec::new();
    let mut active_transition = false;
    for (id, entry) in probes.iter_mut() {
        let eval = entry.compiled.evaluate(inspect_json, theme);
        let was_active = entry.active;
        if eval.active && !was_active {
            entry.trigger_count = entry.trigger_count.saturating_add(1);
        }
        if eval.active != was_active {
            events.push(WmEvent::ProbeTriggered {
                id: id.clone(),
                active: eval.active,
                label: eval.label.clone(),
                severity: entry.compiled.rule().severity.as_str().to_owned(),
            });
            active_transition = true;
        }
        entry.active = eval.active;
        entry.label = eval.label;
        entry.color = eval.color;
        entry.last_error = eval.error;
    }
    (events, active_transition)
}

impl RegisteredProbe {
    pub(super) fn status(&self) -> ProbeStatus {
        ProbeStatus {
            id: self.compiled.rule().id.clone(),
            active: self.active,
            label: self.label.clone(),
            severity: self.compiled.rule().severity,
            trigger_count: self.trigger_count,
            last_error: self.last_error.clone(),
        }
    }
}

#[derive(Clone)]
pub(super) struct RenderedTemplate {
    pub(super) id: String,
    pub(super) layer_id: LayerSurfaceId,
    pub(super) rect: Rect2D,
    pub(super) draw_list: UiDrawList,
}

impl StageApp {
    /// Re-evaluate all registered [`ProbeRule`]s against live `Inspect` telemetry, emitting
    /// `WmEvent::ProbeTriggered` on state transitions. Returns `true` ONLY on `active` state
    /// transitions (never on dynamic label-only changes like `{{total_frames}}` or `{{fps}}`, so
    /// `render_output -> evaluate_probes -> mark_redraw_all` can never self-loop while idle).
    pub(super) fn evaluate_probes(&mut self) -> bool {
        if self.probes.is_empty() {
            return false;
        }
        let inspect_json = self.build_inspect_json(false);
        let (events, active_transition) =
            evaluate_probe_map(&mut self.probes, &inspect_json, &self.live_config.theme);
        if let Some(srv) = self.control_server.as_ref() {
            for ev in &events {
                srv.broadcast_event(ev);
            }
        }
        active_transition
    }

    pub(super) fn remove_template_by_id(&mut self, id: &str) -> bool {
        let removed = self.templates.remove(id).is_some();
        if removed {
            for out in self.outputs.values_mut() {
                out.template_cards.retain(|d| d.id != id);
            }
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&WmEvent::TemplateUpdated {
                    id: id.to_owned(),
                    active: false,
                });
            }
        }
        removed
    }

    /// Lay out the visible template cards for an output of `output_size`. Cards draw only on
    /// the active overlay output (`on_active_output`).
    pub(super) fn render_live_templates(
        &self,
        output_size: (f32, f32),
        on_active_output: bool,
    ) -> Vec<RenderedTemplate> {
        if self.templates.is_empty() || !on_active_output {
            return Vec::new();
        }
        let inspect_json = self.build_inspect_json(true);
        let mut rendered = Vec::with_capacity(self.templates.len());
        for (id, (layer_id, tpl)) in &self.templates {
            match tpl.render(&inspect_json, output_size, &self.live_config.theme) {
                Ok(Some((rect, dl))) => rendered.push(RenderedTemplate {
                    id: id.clone(),
                    layer_id: *layer_id,
                    rect: Rect2D::new(rect[0], rect[1], rect[2], rect[3]),
                    draw_list: dl,
                }),
                Ok(None) => {}
                Err(err) => {
                    log::warn!("glyph-host: template '{id}' render failed: {err}");
                }
            }
        }
        rendered
    }

    /// The topmost template card under `pt` on `output_id`: `(template id, hit id)`, where the
    /// hit id is empty over the card's background.
    pub(super) fn template_hit(&self, output_id: OutputId, pt: Vec2) -> Option<(String, String)> {
        self.outputs
            .get(&output_id)?
            .template_cards
            .iter()
            .rev()
            .find_map(|rt| {
                let lx = pt.x - rt.rect.x;
                let ly = pt.y - rt.rect.y;
                if lx < 0.0 || ly < 0.0 || lx > rt.rect.width || ly > rt.rect.height {
                    return None;
                }
                rt.draw_list
                    .hit_test(lx, ly)
                    .map(|hid| (rt.id.clone(), hid.to_owned()))
            })
    }

    /// A left press on a template card captures the pointer; on its close button it also
    /// removes the template, while any other named hit box broadcasts `WmEvent::TemplateClicked`.
    pub(super) fn press_template(&mut self, tpl_id: &str, hit_id: &str) {
        self.template_pointer_captured = true;
        if hit_id == format!("close_template:{tpl_id}") || hit_id == "close_template" {
            self.remove_template_by_id(tpl_id);
            self.screens.mark_redraw_all();
        } else if !hit_id.is_empty() {
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&WmEvent::TemplateClicked {
                    id: tpl_id.to_owned(),
                    hit_id: hit_id.to_owned(),
                });
            }
        }
    }

    /// The most severe active probe with a label, as a status-bar notice.
    pub(super) fn probe_notice(&self) -> Option<(String, [f32; 4])> {
        let p = self
            .probes
            .values()
            .filter(|p| p.active && !p.label.trim().is_empty())
            .max_by_key(|p| match p.compiled.rule().severity {
                ProbeSeverity::Error => 3u8,
                ProbeSeverity::Warn => 2u8,
                ProbeSeverity::Info => 1u8,
            })?;
        let mut text = p.label.trim().to_owned();
        if text.chars().count() > 24 {
            text = text.chars().take(23).collect::<String>() + "…";
        }
        Some((text, p.color))
    }

    /// `UpsertTemplate { template }`.
    pub(super) fn upsert_template(
        &mut self,
        id: u64,
        template: serde_json::Value,
    ) -> ControlResponse {
        let tpl = match serde_json::from_value::<UiTemplate>(template) {
            Ok(tpl) => tpl,
            Err(e) => return ControlResponse::err(id, format!("invalid template JSON: {e}")),
        };
        if let Err(e) = tpl.validate() {
            return ControlResponse::err(id, format!("invalid template: {e}"));
        }
        let tpl_id = tpl.id.clone();
        if !self.templates.contains_key(&tpl_id) && self.templates.len() >= MAX_LIVE_TEMPLATES {
            return ControlResponse::err(
                id,
                format!(
                    "template limit reached ({MAX_LIVE_TEMPLATES}); remove one before adding '{tpl_id}'"
                ),
            );
        }
        let layer_id = self
            .templates
            .get(&tpl_id)
            .map(|(lid, _)| *lid)
            .unwrap_or_else(|| self.alloc_layer_id());
        let inspect_json = self.build_inspect_json(true);
        let visible = tpl.is_visible(&inspect_json);
        self.templates.insert(tpl_id.clone(), (layer_id, tpl));
        if let Some(srv) = self.control_server.as_ref() {
            srv.broadcast_event(&WmEvent::TemplateUpdated {
                id: tpl_id.clone(),
                active: visible,
            });
        }
        ControlResponse::ok(
            id,
            serde_json::json!({
                "id": tpl_id,
                "visible": visible,
                "active": visible,
                "count": self.templates.len(),
            }),
        )
    }

    /// `RemoveTemplate { id }`.
    pub(super) fn remove_template(&mut self, id: u64, tpl_id: String) -> ControlResponse {
        let removed = self.remove_template_by_id(&tpl_id);
        if self.templates.is_empty() {
            self.template_pointer_captured = false;
        }
        ControlResponse::ok(
            id,
            serde_json::json!({
                "id": tpl_id,
                "removed": removed,
                "count": self.templates.len(),
            }),
        )
    }

    /// `ListTemplates`.
    pub(super) fn list_templates(&self, id: u64) -> ControlResponse {
        let inspect_json = if self.templates.is_empty() {
            serde_json::Value::Null
        } else {
            self.build_inspect_json(true)
        };
        let items: Vec<serde_json::Value> = self
            .templates
            .values()
            .map(|(_, tpl)| {
                let visible = tpl.is_visible(&inspect_json);
                serde_json::json!({
                    "id": tpl.id,
                    "title": tpl.title,
                    "anchor": tpl.anchor,
                    "visible": visible,
                    "active": visible,
                })
            })
            .collect();
        ControlResponse::ok(id, serde_json::json!({ "templates": items }))
    }

    /// `UpsertProbe { probe }`.
    pub(super) fn upsert_probe(&mut self, id: u64, probe: serde_json::Value) -> ControlResponse {
        let rule = match serde_json::from_value::<ProbeRule>(probe) {
            Ok(rule) => rule,
            Err(e) => return ControlResponse::err(id, format!("invalid probe JSON: {e}")),
        };
        let compiled = match rule.compile() {
            Ok(compiled) => compiled,
            Err(e) => return ControlResponse::err(id, format!("invalid probe: {e}")),
        };
        let probe_id = compiled.rule().id.clone();
        if !self.probes.contains_key(&probe_id) && self.probes.len() >= MAX_LIVE_PROBES {
            return ControlResponse::err(
                id,
                format!(
                    "probe limit reached ({MAX_LIVE_PROBES}); remove one before adding '{probe_id}'"
                ),
            );
        }
        let inspect_json = self.build_inspect_json(false);
        let eval = compiled.evaluate(&inspect_json, &self.live_config.theme);
        let prev = self.probes.get(&probe_id);
        let was_active = prev.is_some_and(|p| p.active);
        let mut trigger_count = prev.map_or(0, |p| p.trigger_count);
        if eval.active && !was_active {
            trigger_count = trigger_count.saturating_add(1);
        }
        let severity = compiled.rule().severity;
        let active = eval.active;
        let label = eval.label.clone();
        let entry = RegisteredProbe {
            compiled,
            active,
            label: eval.label,
            color: eval.color,
            trigger_count,
            last_error: eval.error,
        };
        self.probes.insert(probe_id.clone(), entry);
        if active != was_active {
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&WmEvent::ProbeTriggered {
                    id: probe_id.clone(),
                    active,
                    label: label.clone(),
                    severity: severity.as_str().to_owned(),
                });
            }
        }
        ControlResponse::ok(
            id,
            serde_json::json!({
                "id": probe_id,
                "active": active,
                "label": label,
                "severity": severity,
                "trigger_count": trigger_count,
                "count": self.probes.len(),
            }),
        )
    }

    /// `RemoveProbe { id }`.
    pub(super) fn remove_probe(&mut self, id: u64, probe_id: String) -> ControlResponse {
        let removed_entry = self.probes.remove(&probe_id);
        let removed = removed_entry.is_some();
        if let Some(entry) = removed_entry {
            if entry.active {
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::ProbeTriggered {
                        id: probe_id.clone(),
                        active: false,
                        label: entry.label,
                        severity: entry.compiled.rule().severity.as_str().to_owned(),
                    });
                }
            }
        }
        ControlResponse::ok(
            id,
            serde_json::json!({
                "id": probe_id,
                "removed": removed,
                "count": self.probes.len(),
            }),
        )
    }

    /// `ListProbes` re-evaluates the probes first; the flag is whether any of them changed.
    pub(super) fn list_probes(&mut self, id: u64) -> (ControlResponse, bool) {
        let changed = self.evaluate_probes();
        let items: Vec<ProbeStatus> = self.probes.values().map(RegisteredProbe::status).collect();
        (
            ControlResponse::ok(id, serde_json::json!({ "probes": items })),
            changed,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::hud::OutputHudIds;

    #[test]
    fn dynamic_probe_label_does_not_self_loop_redraws() {
        let theme = ThemeTokens::dark();
        let rule: ProbeRule = serde_json::from_value(serde_json::json!({
            "id": "frame-counter",
            "expr": "total_frames > 0",
            "label": "frames {{total_frames}}",
            "severity": "info"
        }))
        .unwrap();
        let compiled = rule.compile().unwrap();
        let mut probes = BTreeMap::new();
        probes.insert(
            "frame-counter".to_owned(),
            RegisteredProbe {
                compiled,
                active: false,
                label: String::new(),
                color: theme.accent.0,
                trigger_count: 0,
                last_error: None,
            },
        );

        // Frame 1: inactive -> active requests exactly 1 follow-up redraw and emits 1 event.
        let (ev1, redraw1) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 1 }),
            &theme,
        );
        assert!(redraw1);
        assert_eq!(ev1.len(), 1);
        assert_eq!(probes["frame-counter"].label, "frames 1");
        assert_eq!(probes["frame-counter"].trigger_count, 1);

        // Frame 2 & 3: label changes every frame, but active state is unchanged -> NO redraw loop.
        let (ev2, redraw2) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 2 }),
            &theme,
        );
        assert!(
            !redraw2,
            "dynamic label update on an already-active probe must not request a redraw"
        );
        assert!(ev2.is_empty());
        assert_eq!(probes["frame-counter"].label, "frames 2");
        assert_eq!(probes["frame-counter"].trigger_count, 1);

        let (ev3, redraw3) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 3 }),
            &theme,
        );
        assert!(!redraw3);
        assert!(ev3.is_empty());
        assert_eq!(probes["frame-counter"].label, "frames 3");

        // Returning to inactive emits the clearing event and requests 1 redraw to clear the pill.
        let (ev4, redraw4) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 0 }),
            &theme,
        );
        assert!(redraw4);
        assert_eq!(ev4.len(), 1);
        assert!(!probes["frame-counter"].active);
    }

    #[test]
    fn parity_probe_flipping_every_frame_is_bounded_to_one_probe_redraw() {
        let theme = ThemeTokens::dark();
        let rule: ProbeRule = serde_json::from_value(serde_json::json!({
            "id": "parity",
            "expr": "round(total_frames / 2) * 2 == total_frames",
            "label": "even {{total_frames}}",
            "severity": "info"
        }))
        .unwrap();
        let mut probes = BTreeMap::new();
        probes.insert(
            "parity".to_owned(),
            RegisteredProbe {
                compiled: rule.compile().unwrap(),
                active: false,
                label: String::new(),
                color: theme.accent.0,
                trigger_count: 0,
                last_error: None,
            },
        );
        let out_a = OutputId(1);
        let out_b = OutputId(2);
        let hud = OutputHudIds {
            dock: LayerSurfaceId(1),
            minimap: LayerSurfaceId(2),
        };
        let mut outputs: HashMap<OutputId, OutputState> = [out_a, out_b]
            .into_iter()
            .map(|o| (o, OutputState::new(hud)))
            .collect();
        let pending =
            |outputs: &HashMap<OutputId, OutputState>, o| outputs[&o].probe_redraw_pending;

        // One external cause produces frame 2 on output A (active false -> true): schedules 1
        // follow-up redraw on all outputs (both A and B marked pending).
        let (_, flip1) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 2 }),
            &theme,
        );
        assert!(flip1);
        assert!(consume_probe_redraw_gate(out_a, flip1, &mut outputs));
        assert!(pending(&outputs, out_a));
        assert!(pending(&outputs, out_b));

        // Output B renders its probe-caused follow-up first (frame 3, active true -> false):
        // must consume ONLY B's entry and NOT schedule another redraw or clear A's flag.
        let (_, flip2) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 3 }),
            &theme,
        );
        assert!(flip2);
        assert!(
            !consume_probe_redraw_gate(out_b, flip2, &mut outputs),
            "output B probe-caused frame must not schedule another redraw"
        );
        assert!(
            pending(&outputs, out_a),
            "output B rendering must not clear output A's probe_redraw_pending flag"
        );

        // Output A now renders its probe-caused follow-up (frame 4, active false -> true):
        // A's own flag is still set, so the gate returns false and the multi-output loop halts.
        let (_, flip3) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 4 }),
            &theme,
        );
        assert!(flip3);
        assert!(
            !consume_probe_redraw_gate(out_a, flip3, &mut outputs),
            "output A probe-caused frame must never schedule another probe-caused frame"
        );
        assert!(!pending(&outputs, out_a) && !pending(&outputs, out_b));
    }
}
