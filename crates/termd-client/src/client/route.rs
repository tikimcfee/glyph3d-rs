//! Inbound frame routing (`REPLY`, `OUTPUT`, `REPAINT`, `CELLS`, `EVENT`), JSON event decoding,
//! and wire-ordered pending-effect application.

use super::reader::push_event;
use super::state::{send_fire_and_forget, PendingEffect, Shared};
use super::types::{Error, Event, TerminalsFollowEvent};
use crate::frame::{self, ty, Frame};
use crate::msg::{
    Event as WireEvent, HandleOnly, Op, RepaintOp, ReplyHead, TerminalChange, WireError,
};
use crate::Subscription;
use local_sock::sync::Locked;
use serde::Deserialize;
use std::sync::{mpsc, Arc};

fn apply_pending_effect(shared: &Shared, effect: PendingEffect, outcome: &Result<Vec<u8>, Error>) {
    match effect {
        PendingEffect::None => {}
        PendingEffect::Subscribe(track) => {
            if let Ok(payload) = outcome {
                if let Ok(sub) = serde_json::from_slice::<Subscription>(payload) {
                    let mut table = shared.subs.locked();
                    table.insert_subscription(track.into_tracked(&sub));
                }
            }
        }
        PendingEffect::Unsubscribe { handle } => {
            if outcome.is_ok() {
                shared.subs.locked().remove_handle(handle);
            }
        }
        PendingEffect::Viewport { handle, viewport } => {
            if outcome.is_ok() {
                shared.subs.locked().set_viewport(handle, viewport);
            }
        }
        PendingEffect::Suspend {
            handle,
            all,
            suspended,
        } => {
            if outcome.is_ok() {
                shared.subs.locked().set_suspend(handle, all, suspended);
            }
        }
        PendingEffect::SetPace { handle, all, hz } => {
            if outcome.is_ok() {
                shared.subs.locked().set_pace(handle, all, hz);
            }
        }
        PendingEffect::StatusFollow { interval_ms } => {
            if outcome.is_ok() {
                shared.subs.locked().status_follow = Some(interval_ms);
            }
        }
        PendingEffect::StatusUnfollow => {
            if outcome.is_ok() {
                shared.subs.locked().status_follow = None;
            }
        }
        PendingEffect::TerminalsFollow { tx } => {
            if outcome.is_ok() {
                {
                    let mut slot = shared.terminals_follow_tx.locked();
                    *slot = Some(tx);
                }
                shared.subs.locked().terminals_follow = true;
            }
        }
        PendingEffect::TerminalsUnfollow => {
            if outcome.is_ok() {
                {
                    let mut slot = shared.terminals_follow_tx.locked();
                    *slot = None;
                }
                shared.subs.locked().terminals_follow = false;
            }
        }
    }
}

pub(super) fn push_terminals_follow_event(
    shared: &Arc<Shared>,
    wake: &(dyn Fn() + Send),
    ev: TerminalsFollowEvent,
) {
    let mut slot = shared.terminals_follow_tx.locked();
    if let Some(tx) = slot.as_ref() {
        if tx.send(ev).is_ok() {
            drop(slot);
            wake();
        } else {
            // The follower dropped its receiver: stop the daemon's feed so it is not re-followed
            // on every reconnect.
            *slot = None;
            drop(slot);
            shared.subs.locked().terminals_follow = false;
            send_fire_and_forget(shared, Op::TerminalsUnfollow);
        }
    }
}

pub(super) fn route_frame(
    shared: &Arc<Shared>,
    frame: Frame,
    events_tx: &mpsc::Sender<Event>,
    wake: &(dyn Fn() + Send),
) -> bool {
    match frame.ty {
        ty::REPLY => {
            if let Ok(head) = serde_json::from_slice::<ReplyHead>(&frame.payload) {
                let (waiter, abandoned) = {
                    let mut state = shared.conn.locked();
                    let waiter = state.take_pending(head.req);
                    let abandoned =
                        waiter.is_none() && state.abandoned_subscribes.remove(&head.req);
                    (waiter, abandoned)
                };
                if abandoned && head.ok {
                    // Granted after its caller gave up: nobody holds this subscription, and
                    // until it is dropped the daemon streams the terminal to this connection
                    // and answers a new subscribe of it with `already_subscribed`.
                    if let Ok(sub) = serde_json::from_slice::<Subscription>(&frame.payload) {
                        send_fire_and_forget(
                            shared,
                            Op::Unsubscribe(HandleOnly { handle: sub.handle }),
                        );
                    }
                }
                if let Some(pending) = waiter {
                    let outcome = if head.ok {
                        Ok(frame.payload)
                    } else {
                        let wire_err = head.error.unwrap_or_else(|| {
                            WireError::new("unknown", "reply ok=false without error object")
                        });
                        Err(Error::Wire(wire_err))
                    };
                    apply_pending_effect(shared, pending.effect, &outcome);
                    pending.reply.deliver(outcome);
                }
            }
            true
        }
        ty::OUTPUT => {
            if let Some((seq, bytes)) = frame::parse_output(&frame.payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Output {
                        handle: frame.stream,
                        seq,
                        bytes: bytes.to_vec(),
                    },
                );
            }
            true
        }
        ty::REPAINT => {
            if let Some((head, bytes)) = frame::parse_repaint(&frame.payload) {
                let is_view = (head.flags & frame::REPAINT_FLAG_VIEW) != 0;
                return push_event(
                    events_tx,
                    wake,
                    Event::Repaint {
                        handle: frame.stream,
                        seq: head.seq,
                        cols: head.cols,
                        rows: head.rows,
                        view: is_view,
                        bytes: bytes.to_vec(),
                    },
                );
            }
            true
        }
        ty::CELLS => push_event(
            events_tx,
            wake,
            Event::Cells {
                handle: frame.stream,
                payload: frame.payload,
            },
        ),
        ty::EVENT => route_json_event(shared, frame.stream, &frame.payload, events_tx, wake),
        _ => true,
    }
}

#[derive(Deserialize)]
struct EvTag {
    ev: String,
}

fn route_json_event(
    shared: &Arc<Shared>,
    handle: u32,
    payload: &[u8],
    events_tx: &mpsc::Sender<Event>,
    wake: &(dyn Fn() + Send),
) -> bool {
    // Keep `Event::Status` as untyped `serde_json::Value` so callers and partial-status tests
    // continue consuming arbitrary status fields without strict schema coupling.
    if let Ok(tag) = serde_json::from_slice::<EvTag>(payload) {
        if tag.ev == "status" {
            if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(payload) {
                if doc
                    .pointer("/daemon/exiting")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                {
                    let exit_reason = doc
                        .pointer("/daemon/exit_reason")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    shared.namespace_exit.record(exit_reason);
                }
                return push_event(events_tx, wake, Event::Status(doc));
            }
            return true;
        }
    }

    let Ok(ev) = serde_json::from_slice::<WireEvent>(payload) else {
        return true;
    };
    match ev {
        WireEvent::State(state) => {
            shared.subs.locked().update_from_state_event(handle, &state);
            push_event(events_tx, wake, Event::State { handle, state })
        }
        WireEvent::Size { cols, rows, seq } => push_event(
            events_tx,
            wake,
            Event::Size {
                handle,
                cols,
                rows,
                seq,
            },
        ),
        WireEvent::Title { title } => push_event(events_tx, wake, Event::Title { handle, title }),
        WireEvent::Modes(m) => push_event(
            events_tx,
            wake,
            Event::Modes {
                handle,
                alt: m.alt,
                mouse: m.mouse,
                mouse_sgr: m.mouse_sgr,
                bracketed_paste: m.bracketed_paste,
                app_cursor: m.app_cursor,
                focus: m.focus,
            },
        ),
        WireEvent::Bell => push_event(events_tx, wake, Event::Bell { handle }),
        WireEvent::Clipboard { selection, text } => {
            if text.len() > g3d_wire::msg::MAX_CLIPBOARD_BYTES {
                return true;
            }
            push_event(
                events_tx,
                wake,
                Event::Clipboard {
                    handle,
                    selection,
                    text,
                },
            )
        }
        WireEvent::Pwd { pwd } => push_event(events_tx, wake, Event::Pwd { handle, pwd }),
        WireEvent::Role { role, reason } => {
            shared.subs.locked().update_legacy_role(handle, role);
            push_event(
                events_tx,
                wake,
                Event::Role {
                    handle,
                    role,
                    reason,
                },
            )
        }
        WireEvent::Owner { owner, .. } => {
            push_event(events_tx, wake, Event::Owner { handle, owner })
        }
        WireEvent::Writer { writer } => {
            push_event(events_tx, wake, Event::Writer { handle, writer })
        }
        WireEvent::Lagged { dropped, seq } => {
            let alive = push_event(
                events_tx,
                wake,
                Event::Lagged {
                    handle,
                    dropped,
                    seq,
                },
            );
            // A 1.11 daemon resyncs a lagged `cells` subscriber itself (`EVENT lagged` ->
            // `EVENT state` -> `CELLS (FULL)`); an extra `Op::Repaint` would only send a second
            // FULL frame.
            let is_cells = shared.subs.locked().is_cells_handle(handle);
            if !is_cells {
                send_fire_and_forget(
                    shared,
                    Op::Repaint(RepaintOp {
                        handle,
                        history_rows: None,
                    }),
                );
            }
            alive
        }
        WireEvent::Exit {
            code, signal, seq, ..
        } => push_event(
            events_tx,
            wake,
            Event::Exit {
                handle,
                code,
                signal,
                seq,
            },
        ),
        WireEvent::Closed { .. } => {
            shared.subs.locked().remove_handle(handle);
            push_event(
                events_tx,
                wake,
                Event::Closed {
                    handle,
                    ended: None,
                },
            )
        }
        WireEvent::Error { code, message } => push_event(
            events_tx,
            wake,
            Event::TermError {
                handle,
                code,
                message,
            },
        ),
        WireEvent::UpgradeFailed { message } => {
            push_event(events_tx, wake, Event::UpgradeFailed { message })
        }
        WireEvent::Namespace {
            exiting: true,
            exit_reason,
        } => {
            shared.namespace_exit.record(exit_reason.clone());
            push_terminals_follow_event(
                shared,
                wake,
                TerminalsFollowEvent::NamespaceExiting { exit_reason },
            );
            true
        }
        WireEvent::Terminal(change) => {
            let ev = match change {
                TerminalChange::Created(info) => {
                    Some(TerminalsFollowEvent::Created(Box::new(info)))
                }
                TerminalChange::Exited {
                    id,
                    handle,
                    code,
                    signal,
                    seq,
                } => Some(TerminalsFollowEvent::Exited {
                    id,
                    handle,
                    code,
                    signal,
                    seq,
                }),
                TerminalChange::Closed { id, handle } => {
                    Some(TerminalsFollowEvent::Closed { id, handle })
                }
                TerminalChange::Labeled { id, handle, label } => {
                    Some(TerminalsFollowEvent::Labeled { id, handle, label })
                }
                TerminalChange::Unknown => None,
            };
            if let Some(ev) = ev {
                push_terminals_follow_event(shared, wake, ev);
            }
            true
        }
        WireEvent::TerminalsLagged => {
            push_terminals_follow_event(shared, wake, TerminalsFollowEvent::Lagged);
            true
        }
        WireEvent::Status(_) | WireEvent::Namespace { exiting: false, .. } | WireEvent::Unknown => {
            true
        }
    }
}
