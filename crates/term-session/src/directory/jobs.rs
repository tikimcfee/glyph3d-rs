//! Off-thread directory RPC job definitions and execution (spawn, attach, capture, kill,
//! set_label, stop).

use termd_client::{Capture, CaptureReply, Error, Role, Target};

use super::shared::Shared;
use super::types::{label, PlaceConn, Ticket};
use crate::hub::{SessionHub, SpawnOptions};
use crate::session::TerminalSession;

pub(super) enum Job {
    Session(SessionJob),
    Capture(Box<Capture>),
    Kill(String),
    SetLabel {
        id: String,
        label: String,
        place_conn: PlaceConn,
        ticket: Ticket,
    },
    Stop,
}

/// A job that ends in a [`TerminalSession`].
pub(super) enum SessionJob {
    Spawn(Box<SpawnOptions>),
    Attach { id: String, pace_hz: Option<u16> },
}

/// What a job produced, for `TerminalDirectory::take_done` or
/// `TerminalDirectory::take_captured`.
#[expect(
    clippy::large_enum_variant,
    reason = "one per finished job, moved straight into its list"
)]
pub(super) enum Outcome {
    Session(Result<TerminalSession, String>),
    Capture(Result<CaptureReply, String>),
    Ack(Result<(), String>),
}

pub(super) fn run_job(shared: &Shared, key: &Target, job: Job) -> Outcome {
    match job {
        Job::Capture(req) => Outcome::Capture(shared.live_hub(key).and_then(|hub| {
            hub.client()
                .capture(&req)
                .map_err(|err| format!("capture {:?} in {}: {err}", req.id, label(key)))
        })),
        Job::Kill(id) => Outcome::Ack(shared.live_hub(key).and_then(|hub| {
            hub.client()
                .kill(&id)
                .map_err(|err| format!("kill {id:?} in {}: {err}", label(key)))
        })),
        Job::SetLabel {
            id,
            label: text,
            place_conn,
            ticket,
        } => {
            let res = shared
                .live_hub_with_meta(key)
                .and_then(|(hub, cur_place_conn)| {
                    hub.client()
                        .set_label(&id, &text)
                        .map(|reply| (reply, cur_place_conn))
                        .map_err(|err| format!("label {id:?} in {}: {err}", label(key)))
                });
            match res {
                Ok((reply, cur_place_conn)) => {
                    shared.complete_set_label(
                        key,
                        cur_place_conn.generation,
                        cur_place_conn.conn,
                        ticket,
                        Ok((reply.id, reply.label)),
                    );
                    Outcome::Ack(Ok(()))
                }
                Err(err) => {
                    shared.complete_set_label(
                        key,
                        place_conn.generation,
                        place_conn.conn,
                        ticket,
                        Err(()),
                    );
                    Outcome::Ack(Err(err))
                }
            }
        }
        Job::Stop => Outcome::Ack(shared.live_hub(key).and_then(|hub| {
            hub.stop()
                .map_err(|err| format!("stop {}: {err}", label(key)))
        })),
        Job::Session(job) => {
            let start = matches!(job, SessionJob::Spawn(_)) && key.bus_stream_target().is_none();
            Outcome::Session(
                shared
                    .wait_for_hub(key, start)
                    .and_then(|hub| run_session_job(&hub, key, job)),
            )
        }
    }
}

fn run_session_job(
    hub: &SessionHub,
    key: &Target,
    job: SessionJob,
) -> Result<TerminalSession, String> {
    match job {
        SessionJob::Spawn(opts) => hub
            .spawn(&opts)
            .map_err(|err| format!("spawn {:?} in {}: {err}", opts.id, label(key))),
        SessionJob::Attach { id, pace_hz } => {
            match hub.attach_with_role_and_pace(&id, Role::Attach, None, 0, pace_hz) {
                Err(Error::Wire(we)) if matches!(we.code.as_str(), "owned" | "read_only") => {
                    hub.attach_with_role_and_pace(&id, Role::Watch, None, 0, pace_hz)
                }
                other => other,
            }
            .map_err(|err| format!("attach {id:?} in {}: {err}", label(key)))
        }
    }
}
