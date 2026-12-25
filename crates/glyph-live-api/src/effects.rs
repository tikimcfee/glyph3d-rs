//! Unified [`LiveEffect`] emission syscalls and phase-gated `Event` / `Command` helpers.

use crate::abi::{
    opt_non_empty, sanitize_color, truncate_utf8, HookKind, Text512, Text64, EVENT_COMMAND,
    EVENT_NONE, MAX_LIVE_PATH_BYTES, MAX_LIVE_TEXT_BYTES, MAX_LIVE_TOPIC_BYTES,
};
use crate::ctx::{LiveCtx, LiveEffect};
use crate::Host;

/// Sanitizing writer copying borrowed guest arguments onto the host heap before enqueueing
/// them into [`LiveCtx::effects`].
struct EffectWriter<'a> {
    ctx: &'a mut LiveCtx,
}

impl<'a> EffectWriter<'a> {
    fn new(ctx: &'a mut LiveCtx) -> Self {
        Self { ctx }
    }

    fn notice(&mut self, label: &str, color: [f32; 4]) {
        self.ctx.push_effect(LiveEffect::Notice {
            label: truncate_utf8(label, MAX_LIVE_TEXT_BYTES).to_owned(),
            color: sanitize_color(color),
        });
    }

    fn reply(&mut self, text: &str) {
        if matches!(self.ctx.phase, HookKind::Event | HookKind::Command) {
            let clipped = truncate_utf8(text, MAX_LIVE_TEXT_BYTES).to_owned();
            self.ctx.reply = Some(clipped.clone());
            self.ctx.push_effect(LiveEffect::Reply(clipped));
        }
    }

    fn focus_window(&mut self, window_id: u64) {
        if window_id != 0 {
            self.ctx.push_effect(LiveEffect::FocusWindow(window_id));
        }
    }

    fn set_program_enabled(&mut self, name: &str, enabled: bool) {
        if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
            self.ctx
                .push_effect(LiveEffect::SetProgramEnabled { name: n, enabled });
        }
    }

    fn set_hook_muted(&mut self, name: &str, hook: HookKind, muted: bool) {
        if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
            self.ctx.push_effect(LiveEffect::SetHookMuted {
                name: n,
                hook,
                muted,
            });
        }
    }

    fn send_message(&mut self, target: &str, topic: &str, payload: &str) {
        if let Some(t) = opt_non_empty(target, MAX_LIVE_TOPIC_BYTES) {
            self.ctx.push_effect(LiveEffect::SendMessage {
                target: t,
                topic: truncate_utf8(topic, MAX_LIVE_TOPIC_BYTES).to_owned(),
                payload: truncate_utf8(payload, MAX_LIVE_TEXT_BYTES).to_owned(),
            });
        }
    }

    fn spawn_terminal(&mut self, title: Option<&str>, cwd: Option<&str>, group: Option<&str>) {
        self.ctx.push_effect(LiveEffect::SpawnTerminal {
            title: title.and_then(|s| opt_non_empty(s, MAX_LIVE_TEXT_BYTES)),
            cwd: cwd.and_then(|s| opt_non_empty(s, MAX_LIVE_PATH_BYTES)),
            group: group.and_then(|s| opt_non_empty(s, MAX_LIVE_TOPIC_BYTES)),
        });
    }

    fn set_terminal_label(&mut self, group: &str, termd_id: &str, label: &str) {
        self.ctx.push_effect(LiveEffect::SetTerminalLabel {
            group: truncate_utf8(group.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
            termd_id: truncate_utf8(termd_id.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
            label: truncate_utf8(label, MAX_LIVE_TEXT_BYTES).to_owned(),
        });
    }

    fn focus_terminal(&mut self, group: &str, termd_id: &str) {
        if let Some(tid) = opt_non_empty(termd_id, MAX_LIVE_TOPIC_BYTES) {
            self.ctx.push_effect(LiveEffect::FocusTerminal {
                group: truncate_utf8(group.trim(), MAX_LIVE_TOPIC_BYTES).to_owned(),
                termd_id: tid,
            });
        }
    }

    fn spawn_agent(
        &mut self,
        name: &str,
        backend: Option<&str>,
        model: Option<&str>,
        cwd: Option<&str>,
    ) {
        if let Some(n) = opt_non_empty(name, MAX_LIVE_TOPIC_BYTES) {
            self.ctx.push_effect(LiveEffect::SpawnAgent {
                name: n,
                backend: backend.and_then(|s| opt_non_empty(s, MAX_LIVE_TOPIC_BYTES)),
                model: model.and_then(|s| opt_non_empty(s, MAX_LIVE_TOPIC_BYTES)),
                cwd: cwd.and_then(|s| opt_non_empty(s, MAX_LIVE_PATH_BYTES)),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Unified LiveEffect syscalls (always callable; immediate in Phase 1/2, deferred in Phase 3)
// ---------------------------------------------------------------------------

/// Emit a [`LiveEffect`] by shared reference. All strings are copied and sanitized onto the
/// host heap so sandbox arena allocations never leak to the host.
pub fn emit(h: Host<LiveCtx>, effect: &LiveEffect) {
    let _ = h.with(|c| {
        let mut w = EffectWriter::new(c);
        match effect {
            LiveEffect::Notice { label, color } => w.notice(label, *color),
            LiveEffect::Reply(text) => w.reply(text),
            LiveEffect::Redraw => w.ctx.push_effect(LiveEffect::Redraw),
            LiveEffect::FocusWindow(id) => w.focus_window(*id),
            LiveEffect::TogglePerspective => w.ctx.push_effect(LiveEffect::TogglePerspective),
            LiveEffect::FocusWorld(focused) => {
                w.ctx.push_effect(LiveEffect::FocusWorld(*focused));
            }
            LiveEffect::ToggleDock => w.ctx.push_effect(LiveEffect::ToggleDock),
            LiveEffect::SetProgramEnabled { name, enabled } => {
                w.set_program_enabled(name, *enabled);
            }
            LiveEffect::SetHookMuted { name, hook, muted } => {
                w.set_hook_muted(name, *hook, *muted);
            }
            LiveEffect::SendMessage {
                target,
                topic,
                payload,
            } => w.send_message(target, topic, payload),
            LiveEffect::SpawnTerminal { title, cwd, group } => {
                w.spawn_terminal(title.as_deref(), cwd.as_deref(), group.as_deref());
            }
            LiveEffect::SetTerminalLabel {
                group,
                termd_id,
                label,
            } => w.set_terminal_label(group, termd_id, label),
            LiveEffect::FocusTerminal { group, termd_id } => {
                w.focus_terminal(group, termd_id);
            }
            LiveEffect::SpawnAgent {
                name,
                backend,
                model,
                cwd,
            } => w.spawn_agent(name, backend.as_deref(), model.as_deref(), cwd.as_deref()),
        }
    });
}

/// Show a transient Stage HUD notice pill.
pub fn notice(h: Host<LiveCtx>, label: &str, color: [f32; 4]) {
    let _ = h.with(|c| EffectWriter::new(c).notice(label, color));
}

/// Request a Stage redraw.
pub fn redraw(h: Host<LiveCtx>) {
    let _ = h.with(|c| c.push_effect(LiveEffect::Redraw));
}

/// Request focusing a specific Stage window by its numeric `WindowId.0`.
pub fn focus_window(h: Host<LiveCtx>, window_id: u64) {
    let _ = h.with(|c| EffectWriter::new(c).focus_window(window_id));
}

/// Request toggling between 2D orthographic and 3D perspective camera projection.
pub fn toggle_perspective(h: Host<LiveCtx>) {
    let _ = h.with(|c| c.push_effect(LiveEffect::TogglePerspective));
}

/// Request routing (`true`) or releasing (`false`) WASD/first-person flight focus on the 3D world.
pub fn focus_world(h: Host<LiveCtx>, focused: bool) {
    let _ = h.with(|c| c.push_effect(LiveEffect::FocusWorld(focused)));
}

/// Request collapsing or expanding Stage's dock sidebar.
pub fn toggle_dock(h: Host<LiveCtx>) {
    let _ = h.with(|c| c.push_effect(LiveEffect::ToggleDock));
}

/// Suspend (`false`) or resume (`true`) resident program `name` (preserving `Inst` memory).
pub fn set_program_enabled(h: Host<LiveCtx>, name: &str, enabled: bool) {
    let _ = h.with(|c| EffectWriter::new(c).set_program_enabled(name, enabled));
}

/// Mute (`true`) or unmute (`false`) a single `hook` on resident program `name`.
pub fn set_hook_muted(h: Host<LiveCtx>, name: &str, hook: HookKind, muted: bool) {
    let _ = h.with(|c| EffectWriter::new(c).set_hook_muted(name, hook, muted));
}

/// Send a 0-frame in-memory IPC message to resident program `target`'s `on_event` (`EVENT_IPC`).
pub fn send_message(h: Host<LiveCtx>, target: &str, topic: &str, payload: &str) {
    let _ = h.with(|c| EffectWriter::new(c).send_message(target, topic, payload));
}

/// Spawn a real `g3d-termd` terminal window in Stage. Pass `""` for optional parameters to use
/// defaults (Stage's local group, default cwd/title).
pub fn spawn_terminal(h: Host<LiveCtx>, title: &str, cwd: &str, group: &str) {
    let _ = h.with(|c| EffectWriter::new(c).spawn_terminal(Some(title), Some(cwd), Some(group)));
}

/// Set the shared `g3d-termd` label on terminal `termd_id` in `group` (pass `""` for `group`
/// to target Stage's local group, and `""` for `termd_id` to target the focused terminal).
pub fn set_terminal_label(h: Host<LiveCtx>, group: &str, termd_id: &str, label: &str) {
    let _ = h.with(|c| EffectWriter::new(c).set_terminal_label(group, termd_id, label));
}

/// Focus (or re-attach if hidden) terminal `termd_id` in `group` (`""` = local group).
pub fn focus_terminal(h: Host<LiveCtx>, group: &str, termd_id: &str) {
    let _ = h.with(|c| EffectWriter::new(c).focus_terminal(group, termd_id));
}

/// Request spawning a fleet agent `name` (`[a-z0-9-]{1,48}`). Pass `""` for optional parameters.
/// Non-blocking; degrades cleanly to a notice when `GLYPH_NO_FLEET=1` or `agent` is unavailable.
pub fn spawn_agent(h: Host<LiveCtx>, name: &str, backend: &str, model: &str, cwd: &str) {
    let _ = h.with(|c| {
        EffectWriter::new(c).spawn_agent(name, Some(backend), Some(model), Some(cwd));
    });
}

// ---------------------------------------------------------------------------
// Phase-gated Event & Command helpers (`HookKind::Event | HookKind::Command`)
// ---------------------------------------------------------------------------

/// Event kind (`EVENT_HIT`, `EVENT_COMMAND`, `EVENT_IPC`, or `EVENT_NONE` outside Event/Command).
pub fn event_kind(h: Host<LiveCtx>) -> u32 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_kind
        } else {
            EVENT_NONE
        }
    })
    .unwrap_or(EVENT_NONE)
}

/// Sender identifier for the active event/IPC/command (e.g. peer program name, `"host"`, `"stagectl"`).
pub fn event_sender(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_sender
        } else {
            Text64::EMPTY
        }
    })
    .unwrap_or(Text64::EMPTY)
}

/// Topic of the active event/IPC message (empty outside `Event`/`Command`).
pub fn event_topic(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_topic
        } else {
            Text64::EMPTY
        }
    })
    .unwrap_or(Text64::EMPTY)
}

/// Payload string of the active event/IPC/hit/command (empty outside `Event`/`Command`).
pub fn event_payload(h: Host<LiveCtx>) -> Text512 {
    h.with(|c| {
        if matches!(c.phase, HookKind::Event | HookKind::Command) {
            c.event_payload
        } else {
            Text512::EMPTY
        }
    })
    .unwrap_or(Text512::EMPTY)
}

/// Command payload string (populated in `HookKind::Command` or `EVENT_COMMAND`; empty otherwise).
pub fn command_payload(h: Host<LiveCtx>) -> Text512 {
    h.with(|c| {
        if c.phase == HookKind::Command
            || (c.phase == HookKind::Event && c.event_kind == EVENT_COMMAND)
        {
            c.event_payload
        } else {
            Text512::EMPTY
        }
    })
    .unwrap_or(Text512::EMPTY)
}

/// Attach a text reply returned to `stagectl live call` / `eval` / `send`.
/// Phase-gated: only records during `HookKind::Event` or `HookKind::Command`; no-ops elsewhere.
pub fn reply(h: Host<LiveCtx>, text: &str) {
    let _ = h.with(|c| EffectWriter::new(c).reply(text));
}
