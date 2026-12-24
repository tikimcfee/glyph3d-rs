//! Background framing reader loop, low-level frame reads, and connection drop classification.

use super::reconnect::reconnect_and_restore;
use super::route::{push_terminals_follow_event, route_frame};
use super::state::{begin_reconnecting, fail_all_pending, DisconnectFatal, Shared};
use super::types::{namespace_left, Error, Event, TerminalsFollowEvent};
use crate::code;
use crate::frame::{ty, Frame, FrameDecoder};
use crate::msg::WireError;
use crate::paths::Target;
use local_sock::sync::Locked;
use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};

pub(super) fn read_next_frame(
    sock: &mut UnixStream,
    decoder: &mut FrameDecoder,
) -> Result<Frame, Error> {
    let mut scratch = [0u8; 64 * 1024];
    loop {
        match decoder.next_frame() {
            Ok(Some(frame)) => {
                if frame.ty == ty::ERROR {
                    let wire_err: WireError = serde_json::from_slice(&frame.payload)
                        .map_err(|err| Error::Protocol(format!("ERROR JSON: {err}")))?;
                    return Err(Error::Wire(wire_err));
                }
                return Ok(frame);
            }
            Ok(None) => {}
            Err(err) => return Err(Error::Protocol(err.to_string())),
        }
        match sock.read(&mut scratch) {
            Ok(0) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the connection",
                )));
            }
            Ok(count) => decoder.feed(&scratch[..count]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }
}

pub(super) fn push_event(tx: &mpsc::Sender<Event>, wake: &(dyn Fn() + Send), event: Event) -> bool {
    if tx.send(event).is_err() {
        return false;
    }
    wake();
    true
}

pub(super) fn reader_loop(
    shared: Arc<Shared>,
    target: Target,
    client_name: String,
    mut sock: UnixStream,
    mut decoder: FrameDecoder,
    events_tx: mpsc::Sender<Event>,
    wake: Box<dyn Fn() + Send>,
) {
    let mut buffered: VecDeque<Frame> = VecDeque::new();

    loop {
        let frame_res = if let Some(queued) = buffered.pop_front() {
            Ok(queued)
        } else {
            read_next_frame(&mut sock, &mut decoder)
        };

        let frame = match frame_res {
            Ok(frame) => frame,
            Err(drop_err) => {
                if shared.dial_ctl.is_closed() || shared.stopping.load(Ordering::Acquire) {
                    fail_all_pending(&shared, false, None, "client closed", true);
                    return;
                }

                let verdict = drop_verdict(&shared, &drop_err);
                {
                    let mut writer_guard = shared.writer.locked();
                    *writer_guard = None;
                }
                shared.dial_ctl.clear();
                // On `Target::BusStream`, with nothing registered to restore, end the connection:
                // the caller (term-session's `TerminalDirectory`) owns redialing.
                let bus_stream_nothing_to_restore = target.bus_stream_target().is_some()
                    && !shared.subs.locked().has_restore_targets();
                if !verdict.recoverable || bus_stream_nothing_to_restore {
                    let fatal = DisconnectFatal {
                        restart: verdict.planned,
                        code: verdict.code,
                        message: verdict.reason,
                    };
                    end_connection(&shared, &events_tx, wake.as_ref(), fatal);
                    return;
                }

                begin_reconnecting(
                    &shared,
                    verdict.planned,
                    verdict.code.as_deref(),
                    &verdict.reason,
                );
                if !push_event(
                    &events_tx,
                    wake.as_ref(),
                    Event::Reconnecting {
                        planned: verdict.planned,
                        code: verdict.code.clone(),
                        reason: verdict.reason.clone(),
                    },
                ) {
                    return;
                }
                let prev_instance = shared.welcome.locked().instance.clone();

                match reconnect_and_restore(
                    &shared,
                    &target,
                    &client_name,
                    prev_instance.as_deref(),
                ) {
                    Ok(Some(restored)) => {
                        sock = restored.sock;
                        decoder = restored.decoder;
                        buffered = restored.early_frames;
                        if !push_event(
                            &events_tx,
                            wake.as_ref(),
                            Event::Reconnected {
                                restart: verdict.planned,
                                instance: restored.instance,
                                generation: restored.generation,
                            },
                        ) {
                            return;
                        }
                        if let Some(terminals) = restored.terminals_snapshot {
                            push_terminals_follow_event(
                                &shared,
                                wake.as_ref(),
                                TerminalsFollowEvent::Snapshot(terminals),
                            );
                        }
                        for (dead_handle, ended) in restored.closed_handles {
                            if !push_event(
                                &events_tx,
                                wake.as_ref(),
                                Event::Closed {
                                    handle: dead_handle,
                                    ended,
                                },
                            ) {
                                return;
                            }
                        }
                        continue;
                    }
                    Ok(None) => {
                        fail_all_pending(&shared, false, None, "client closed", true);
                        return;
                    }
                    Err(fatal) => {
                        shared.dial_ctl.clear();
                        if shared.dial_ctl.is_closed() {
                            fail_all_pending(&shared, false, None, "client closed", true);
                            return;
                        }
                        end_connection(&shared, &events_tx, wake.as_ref(), fatal);
                        return;
                    }
                }
            }
        };

        if !route_frame(&shared, frame, &events_tx, wake.as_ref()) {
            return;
        }
    }
}

/// Ends the connection for good: every waiting caller and the event stream learn why.
fn end_connection(
    shared: &Shared,
    events_tx: &mpsc::Sender<Event>,
    wake: &(dyn Fn() + Send),
    fatal: DisconnectFatal,
) {
    let DisconnectFatal {
        restart,
        code,
        message,
    } = fatal;
    fail_all_pending(shared, restart, code.as_deref(), &message, true);
    let _ = push_event(
        events_tx,
        wake,
        Event::Disconnected {
            restart,
            code,
            message,
        },
    );
}

/// [`classify_drop`], except that a namespace that announced its exit is not redialed.
fn drop_verdict(shared: &Shared, drop_err: &Error) -> DropVerdict {
    let verdict = classify_drop(drop_err);
    let Some(why) = verdict
        .recoverable
        .then(|| shared.namespace_exit.reason_if_exiting())
        .flatten()
    else {
        return verdict;
    };
    DropVerdict {
        planned: false,
        recoverable: false,
        code: Some(code::EXITING.to_owned()),
        reason: namespace_left(why.as_deref()),
    }
}

struct DropVerdict {
    planned: bool,
    recoverable: bool,
    code: Option<String>,
    reason: String,
}

fn classify_drop(err: &Error) -> DropVerdict {
    match err {
        Error::Wire(wire) => match wire.code.as_str() {
            code::RESTART => DropVerdict {
                planned: true,
                recoverable: true,
                code: Some(wire.code.clone()),
                reason: wire.message.clone(),
            },
            code::BRAIN_FAILED | code::EXITING | code::UNAVAILABLE | code::NO_DESCRIPTORS => {
                DropVerdict {
                    planned: false,
                    recoverable: false,
                    code: Some(wire.code.clone()),
                    reason: wire.message.clone(),
                }
            }
            _ => DropVerdict {
                planned: false,
                recoverable: false,
                code: Some(wire.code.clone()),
                reason: wire.to_string(),
            },
        },
        Error::Io(io_err) => DropVerdict {
            planned: false,
            recoverable: true,
            code: None,
            reason: io_err.to_string(),
        },
        Error::Protocol(msg) => DropVerdict {
            planned: false,
            recoverable: false,
            code: None,
            reason: format!("protocol: {msg}"),
        },
        other => DropVerdict {
            planned: false,
            recoverable: false,
            code: other.code().map(str::to_owned),
            reason: other.to_string(),
        },
    }
}
