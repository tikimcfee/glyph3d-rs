//! Live HUD templates and telemetry probes (Tier 3a): their registry types, evaluation
//! and redraw gate.

use super::*;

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
/// When `active_transition && !was_probe_redraw`, EVERY live output in `all_outputs` is marked
/// pending (matching `mark_redraw_all()`), so another output rendering first cannot clear this
/// output's flag.
pub(super) fn consume_probe_redraw_gate(
    output_id: OutputId,
    active_transition: bool,
    all_outputs: impl IntoIterator<Item = OutputId>,
    probe_redraw_pending: &mut HashSet<OutputId>,
) -> bool {
    let was_probe_redraw = probe_redraw_pending.remove(&output_id);
    if active_transition && !was_probe_redraw {
        probe_redraw_pending.extend(all_outputs);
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
            evaluate_probe_map(&mut self.probes, &inspect_json, &self.theme);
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
            for draws in self.template_draws.values_mut() {
                draws.retain(|d| d.id != id);
            }
            self.template_draws.retain(|_, draws| !draws.is_empty());
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&WmEvent::TemplateUpdated {
                    id: id.to_owned(),
                    active: false,
                });
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let all = [out_a, out_b];
        let mut probe_redraw_pending = HashSet::new();

        // One external cause produces frame 2 on output A (active false -> true): schedules 1
        // follow-up redraw on all outputs (both A and B marked pending).
        let (_, flip1) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 2 }),
            &theme,
        );
        assert!(flip1);
        assert!(consume_probe_redraw_gate(
            out_a,
            flip1,
            all,
            &mut probe_redraw_pending
        ));
        assert!(probe_redraw_pending.contains(&out_a));
        assert!(probe_redraw_pending.contains(&out_b));

        // Output B renders its probe-caused follow-up first (frame 3, active true -> false):
        // must consume ONLY B's entry and NOT schedule another redraw or clear A's flag.
        let (_, flip2) = evaluate_probe_map(
            &mut probes,
            &serde_json::json!({ "total_frames": 3 }),
            &theme,
        );
        assert!(flip2);
        assert!(
            !consume_probe_redraw_gate(out_b, flip2, all, &mut probe_redraw_pending),
            "output B probe-caused frame must not schedule another redraw"
        );
        assert!(
            probe_redraw_pending.contains(&out_a),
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
            !consume_probe_redraw_gate(out_a, flip3, all, &mut probe_redraw_pending),
            "output A probe-caused frame must never schedule another probe-caused frame"
        );
        assert!(probe_redraw_pending.is_empty());
    }
}
