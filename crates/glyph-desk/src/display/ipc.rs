//! Supervisor <-> ephemeral worker JSON-line control channel over the existing anonymous
//! `UnixStream::pair()` FD handoff socket (zero new sockets, zero `/tmp` files).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::controller::DisplayController;
use super::types::VirtualSlotId;

/// Hard line cap for supervisor <-> worker display IPC frames.
pub const MAX_DISPLAY_IPC_LINE_BYTES: usize = 64 * 1024;

const SUPERVISOR_IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Initial topology handshake sent from supervisor to a `screen` or `virtual` worker right after
/// the `b"G3DW"` FD handoff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorInit {
    pub topology_gen: u64,
    pub assigned_slot: Option<VirtualSlotId>,
    pub excluded_mapping_ids: Vec<String>,
}

/// Request sent from an ephemeral worker to the supervisor's [`DisplayController`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerDisplayReq {
    GetExcludedVirtuals,
    RegisterVirtual {
        slot: VirtualSlotId,
        mapping_id_hint: Option<String>,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    },
    UpdateVirtualGeometry {
        slot: VirtualSlotId,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    },
    PrepareVirtualClose {
        slot: VirtualSlotId,
    },
    FinishVirtualClose {
        slot: VirtualSlotId,
    },
}

/// Reply returned by the supervisor's [`DisplayController`] for each [`WorkerDisplayReq`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SupervisorDisplayReply {
    ExcludedVirtuals {
        topology_gen: u64,
        mapping_ids: Vec<String>,
    },
    Registered {
        topology_gen: u64,
        mapping_id: String,
        pos: (i32, i32),
    },
    Ack {
        topology_gen: u64,
    },
    Error {
        message: String,
    },
}

/// Write one `\n`-delimited JSON line bounded by [`MAX_DISPLAY_IPC_LINE_BYTES`].
///
/// # Errors
/// Returns an error if serialization fails, the payload exceeds the cap, or I/O fails.
pub fn write_display_ipc_line<T: Serialize, W: Write>(w: &mut W, value: &T) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| format!("encode display ipc: {e}"))?;
    if bytes.len() >= MAX_DISPLAY_IPC_LINE_BYTES {
        return Err(format!(
            "display ipc line {} bytes exceeds cap {MAX_DISPLAY_IPC_LINE_BYTES}",
            bytes.len()
        ));
    }
    bytes.push(b'\n');
    w.write_all(&bytes)
        .and_then(|()| w.flush())
        .map_err(|e| format!("write display ipc: {e}"))
}

/// Read one `\n`-delimited JSON line from a persistent buffered reader, returning `Ok(None)` on
/// clean EOF and capping each line at [`MAX_DISPLAY_IPC_LINE_BYTES`].
///
/// # Errors
/// Returns an error on I/O failure, oversized/truncated line, or malformed JSON.
pub fn read_display_ipc_line<T: for<'de> Deserialize<'de>, R: BufRead>(
    reader: &mut R,
) -> Result<Option<T>, String> {
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take((MAX_DISPLAY_IPC_LINE_BYTES + 1) as u64)
        .read_line(&mut line)
        .map_err(|e| format!("read display ipc: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > MAX_DISPLAY_IPC_LINE_BYTES || !line.ends_with('\n') {
        return Err(format!(
            "display ipc line exceeded cap of {MAX_DISPLAY_IPC_LINE_BYTES} bytes or lacked newline"
        ));
    }
    let parsed =
        serde_json::from_str(line.trim_end()).map_err(|e| format!("decode display ipc: {e}"))?;
    Ok(Some(parsed))
}

/// Serve one worker's display IPC loop on the supervisor's reaper thread after `b"G3DW"`.
///
/// Sends [`SupervisorInit`], then serves [`WorkerDisplayReq`] frames against `controller` until
/// the worker closes the socket or exits (EOF). Enforces strict per-worker slot ownership so a
/// worker can only mutate its own `assigned_slot`.
///
/// # Errors
/// Returns an error only if the initial `SupervisorInit` handshake cannot be written.
pub fn serve_worker_display_ipc(
    mut parent_ipc: UnixStream,
    controller: &DisplayController,
    assigned_slot: Option<VirtualSlotId>,
) -> Result<(), String> {
    let _ = parent_ipc.set_write_timeout(Some(SUPERVISOR_IPC_WRITE_TIMEOUT));
    let init = SupervisorInit {
        topology_gen: controller.topology_gen(),
        assigned_slot,
        excluded_mapping_ids: controller.excluded_virtual_mapping_ids(),
    };
    write_display_ipc_line(&mut parent_ipc, &init)?;

    let mut writer = parent_ipc
        .try_clone()
        .map_err(|e| format!("clone supervisor display ipc stream: {e}"))?;
    let mut reader = BufReader::new(parent_ipc);

    loop {
        let req: WorkerDisplayReq = match read_display_ipc_line(&mut reader) {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(err) => {
                log::warn!("g3d-desk display ipc read ended: {err}");
                break;
            }
        };

        let reply = dispatch_worker_req(controller, assigned_slot, req);
        if let Err(err) = write_display_ipc_line(&mut writer, &reply) {
            log::warn!("g3d-desk display ipc write failed: {err}");
            break;
        }
    }
    Ok(())
}

fn dispatch_worker_req(
    controller: &DisplayController,
    assigned_slot: Option<VirtualSlotId>,
    req: WorkerDisplayReq,
) -> SupervisorDisplayReply {
    let check_owned = |slot: VirtualSlotId| -> Result<(), SupervisorDisplayReply> {
        if assigned_slot == Some(slot) {
            Ok(())
        } else {
            Err(SupervisorDisplayReply::Error {
                message: format!(
                    "worker is not authorized for virtual slot {} (assigned={assigned_slot:?})",
                    slot.0
                ),
            })
        }
    };

    match req {
        WorkerDisplayReq::GetExcludedVirtuals => SupervisorDisplayReply::ExcludedVirtuals {
            topology_gen: controller.topology_gen(),
            mapping_ids: controller.excluded_virtual_mapping_ids(),
        },
        WorkerDisplayReq::RegisterVirtual {
            slot,
            mapping_id_hint,
            physical_w,
            physical_h,
            scale_pct,
        } => {
            if let Err(reply) = check_owned(slot) {
                return reply;
            }
            match controller.register_virtual(
                slot,
                mapping_id_hint.as_deref(),
                physical_w,
                physical_h,
                scale_pct,
            ) {
                Ok((topology_gen, mapping_id, pos)) => SupervisorDisplayReply::Registered {
                    topology_gen,
                    mapping_id,
                    pos,
                },
                Err(message) => SupervisorDisplayReply::Error { message },
            }
        }
        WorkerDisplayReq::UpdateVirtualGeometry {
            slot,
            physical_w,
            physical_h,
            scale_pct,
        } => {
            if let Err(reply) = check_owned(slot) {
                return reply;
            }
            match controller.update_virtual_geometry(slot, physical_w, physical_h, scale_pct) {
                Ok(topology_gen) => SupervisorDisplayReply::Ack { topology_gen },
                Err(message) => SupervisorDisplayReply::Error { message },
            }
        }
        WorkerDisplayReq::PrepareVirtualClose { slot } => {
            if let Err(reply) = check_owned(slot) {
                return reply;
            }
            controller.prepare_virtual_close(slot);
            SupervisorDisplayReply::Ack {
                topology_gen: controller.topology_gen(),
            }
        }
        WorkerDisplayReq::FinishVirtualClose { slot } => {
            if let Err(reply) = check_owned(slot) {
                return reply;
            }
            controller.finish_virtual_close(slot);
            SupervisorDisplayReply::Ack {
                topology_gen: controller.topology_gen(),
            }
        }
    }
}

#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "worker display IPC client wired on Linux; macOS lands in Phase 3"
    )
)]
struct WorkerIpcConn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    last_geometry: Option<(u32, u32, u16)>,
}

/// Thread-safe worker-side handle onto the supervisor's [`DisplayController`].
///
/// Serializes all request/reply round-trips over the inherited `UnixStream::pair()` and
/// deduplicates identical `(physical_w, physical_h, scale_pct)` geometry updates before sending
/// any IPC traffic.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "worker display IPC client wired on Linux; macOS lands in Phase 3"
    )
)]
pub struct WorkerDisplayClient {
    init: SupervisorInit,
    conn: Mutex<WorkerIpcConn>,
}

#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "worker display IPC client wired on Linux; macOS lands in Phase 3"
    )
)]
impl WorkerDisplayClient {
    /// Complete the post-`b"G3DW"` [`SupervisorInit`] handshake.
    ///
    /// Returns `Ok(None)` when the peer closed the IPC socket immediately after `b"G3DW"` (e.g.,
    /// standalone test harnesses such as `tests/worker_sigterm.rs`), preserving 100% backward
    /// compatibility.
    ///
    /// # Errors
    /// Returns an error if the supervisor sent malformed JSON or I/O failed unexpectedly.
    pub fn connect_from_ipc(ipc: UnixStream) -> Result<Option<Self>, String> {
        const WORKER_IPC_IO_TIMEOUT: Duration = Duration::from_secs(10);
        let _ = ipc.set_read_timeout(Some(WORKER_IPC_IO_TIMEOUT));
        let _ = ipc.set_write_timeout(Some(WORKER_IPC_IO_TIMEOUT));
        let writer = ipc
            .try_clone()
            .map_err(|e| format!("clone worker display ipc stream: {e}"))?;
        let mut reader = BufReader::new(ipc);
        let Some(init) = read_display_ipc_line::<SupervisorInit, _>(&mut reader)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            init,
            conn: Mutex::new(WorkerIpcConn {
                reader,
                writer,
                last_geometry: None,
            }),
        }))
    }

    #[must_use]
    pub const fn assigned_slot(&self) -> Option<VirtualSlotId> {
        self.init.assigned_slot
    }

    #[must_use]
    pub fn initial_excluded_mapping_ids(&self) -> &[String] {
        &self.init.excluded_mapping_ids
    }

    /// Fetch the latest set of active daemon-owned virtual `mapping_id`s from the supervisor.
    ///
    /// # Errors
    /// Returns an error on IPC failure or unexpected reply variant.
    pub fn get_excluded_virtuals(&self) -> Result<Vec<String>, String> {
        match self.round_trip(&WorkerDisplayReq::GetExcludedVirtuals)? {
            SupervisorDisplayReply::ExcludedVirtuals { mapping_ids, .. } => Ok(mapping_ids),
            SupervisorDisplayReply::Error { message } => Err(message),
            other => Err(format!("unexpected display reply: {other:?}")),
        }
    }

    /// Register a newly spawned virtual portal output with the supervisor's [`DisplayController`].
    ///
    /// # Errors
    /// Returns an error on IPC failure or compositor backend failure.
    pub fn register_virtual(
        &self,
        slot: VirtualSlotId,
        mapping_id_hint: Option<&str>,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    ) -> Result<(u64, String, (i32, i32)), String> {
        let eff_scale = if scale_pct > 0 {
            scale_pct.clamp(100, 300)
        } else {
            100
        };
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let req = WorkerDisplayReq::RegisterVirtual {
            slot,
            mapping_id_hint: mapping_id_hint.map(str::to_owned),
            physical_w,
            physical_h,
            scale_pct: eff_scale,
        };
        let reply = round_trip_locked(&mut conn, &req)?;
        match reply {
            SupervisorDisplayReply::Registered {
                topology_gen,
                mapping_id,
                pos,
            } => {
                if physical_w > 0 && physical_h > 0 {
                    conn.last_geometry = Some((physical_w, physical_h, eff_scale));
                }
                Ok((topology_gen, mapping_id, pos))
            }
            SupervisorDisplayReply::Error { message } => Err(message),
            other => Err(format!("unexpected display reply: {other:?}")),
        }
    }

    /// Report a virtual monitor resize and/or HiDPI scale change to the supervisor, deduplicating
    /// identical `(physical_w, physical_h, scale_pct)` calls before sending any IPC traffic.
    ///
    /// Returns `Ok(Some(topology_gen))` when an update was sent and applied, or `Ok(None)` when
    /// deduplicated locally.
    ///
    /// # Errors
    /// Returns an error on IPC failure or compositor backend failure.
    pub fn update_virtual_geometry(
        &self,
        slot: VirtualSlotId,
        physical_w: u32,
        physical_h: u32,
        scale_pct: u16,
    ) -> Result<Option<u64>, String> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let eff_w = if physical_w > 0 {
            physical_w
        } else {
            conn.last_geometry.map_or(0, |g| g.0)
        };
        let eff_h = if physical_h > 0 {
            physical_h
        } else {
            conn.last_geometry.map_or(0, |g| g.1)
        };
        let eff_scale = if scale_pct > 0 {
            scale_pct.clamp(100, 300)
        } else {
            conn.last_geometry.map_or(100, |g| g.2)
        };
        if conn.last_geometry == Some((eff_w, eff_h, eff_scale)) {
            return Ok(None);
        }

        let req = WorkerDisplayReq::UpdateVirtualGeometry {
            slot,
            physical_w: eff_w,
            physical_h: eff_h,
            scale_pct: eff_scale,
        };
        match round_trip_locked(&mut conn, &req)? {
            SupervisorDisplayReply::Ack { topology_gen } => {
                conn.last_geometry = Some((eff_w, eff_h, eff_scale));
                Ok(Some(topology_gen))
            }
            SupervisorDisplayReply::Error { message } => Err(message),
            other => Err(format!("unexpected display reply: {other:?}")),
        }
    }

    /// Ask the supervisor to snapshot live physical outputs immediately before dropping the portal.
    pub fn prepare_virtual_close(&self, slot: VirtualSlotId) {
        if let Err(err) = self.round_trip(&WorkerDisplayReq::PrepareVirtualClose { slot }) {
            log::warn!(
                "g3d-desk display: prepare_virtual_close slot {} IPC failed: {err}",
                slot.0
            );
        }
    }

    /// Notify the supervisor right after dropping the portal session so remaining virtual slots
    /// compact immediately (and mid-session physical monitor toggles are preserved on `1 -> 0`).
    pub fn finish_virtual_close(&self, slot: VirtualSlotId) {
        if let Err(err) = self.round_trip(&WorkerDisplayReq::FinishVirtualClose { slot }) {
            log::warn!(
                "g3d-desk display: finish_virtual_close slot {} IPC failed: {err}",
                slot.0
            );
        }
    }

    fn round_trip(&self, req: &WorkerDisplayReq) -> Result<SupervisorDisplayReply, String> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        round_trip_locked(&mut conn, req)
    }
}

#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "worker display IPC client wired on Linux; macOS lands in Phase 3"
    )
)]
fn round_trip_locked(
    conn: &mut WorkerIpcConn,
    req: &WorkerDisplayReq,
) -> Result<SupervisorDisplayReply, String> {
    write_display_ipc_line(&mut conn.writer, req)?;
    read_display_ipc_line::<SupervisorDisplayReply, _>(&mut conn.reader)?
        .ok_or_else(|| "supervisor closed display IPC channel unexpectedly".to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;
    use crate::display::types::NoopDisplayBackend;

    #[test]
    fn standalone_eof_after_g3dw_returns_none_for_backward_compat() {
        let (parent_ipc, child_ipc) = UnixStream::pair().expect("socketpair");
        drop(parent_ipc);
        let client =
            WorkerDisplayClient::connect_from_ipc(child_ipc).expect("clean EOF must not error");
        assert!(client.is_none());
    }

    #[test]
    fn supervisor_worker_ipc_round_trip_dedupe_exclusion_and_slot_auth() {
        let ctl = Arc::new(DisplayController::new(Arc::new(NoopDisplayBackend)));

        // Virtual worker 1
        let slot1 = ctl.allocate_virtual_slot();
        let (parent_v1, child_v1) = UnixStream::pair().expect("v1 socketpair");
        let ctl_v1 = Arc::clone(&ctl);
        let srv_v1 = thread::spawn(move || {
            serve_worker_display_ipc(parent_v1, &ctl_v1, Some(slot1)).expect("serve v1");
        });

        let client_v1 = WorkerDisplayClient::connect_from_ipc(child_v1)
            .expect("connect v1")
            .expect("v1 init");
        assert_eq!(client_v1.assigned_slot(), Some(VirtualSlotId(1)));
        let (gen1, mid1, pos1) = client_v1
            .register_virtual(slot1, Some("Virtual-ipc-1"), 1920, 1080, 100)
            .expect("register v1");
        assert_eq!(gen1, 1);
        assert_eq!(mid1, "Virtual-ipc-1");
        assert_eq!(pos1, (0, 0));

        // Identical geometry update is deduplicated locally (returns Ok(None) without bumping gen).
        assert_eq!(
            client_v1
                .update_virtual_geometry(slot1, 1920, 1080, 100)
                .expect("deduped update"),
            None
        );
        // Real geometry change reaches supervisor and advances topology_gen.
        assert_eq!(
            client_v1
                .update_virtual_geometry(slot1, 2560, 1440, 200)
                .expect("real update"),
            Some(2)
        );
        // Unauthorized cross-slot mutation is rejected cleanly.
        assert!(client_v1
            .update_virtual_geometry(VirtualSlotId(99), 1280, 720, 100)
            .is_err());

        // Screen worker connects and sees Virtual-ipc-1 in both init and live GetExcludedVirtuals!
        let (parent_scr, child_scr) = UnixStream::pair().expect("screen socketpair");
        let ctl_scr = Arc::clone(&ctl);
        let srv_scr = thread::spawn(move || {
            serve_worker_display_ipc(parent_scr, &ctl_scr, None).expect("serve screen");
        });
        let client_scr = WorkerDisplayClient::connect_from_ipc(child_scr)
            .expect("connect screen")
            .expect("screen init");
        assert_eq!(client_scr.assigned_slot(), None);
        assert_eq!(
            client_scr.initial_excluded_mapping_ids(),
            &["Virtual-ipc-1".to_owned()]
        );
        assert_eq!(
            client_scr.get_excluded_virtuals().expect("get excluded"),
            vec!["Virtual-ipc-1".to_owned()]
        );
        // Screen worker cannot mutate virtual slots.
        assert!(client_scr
            .register_virtual(slot1, Some("Virtual-ipc-1"), 1920, 1080, 100)
            .is_err());

        // Close v1 -> screen worker's fresh GetExcludedVirtuals sees empty list.
        client_v1.prepare_virtual_close(slot1);
        client_v1.finish_virtual_close(slot1);
        assert!(client_scr
            .get_excluded_virtuals()
            .expect("get excluded after close")
            .is_empty());

        drop(client_v1);
        drop(client_scr);
        srv_v1.join().expect("join v1 server");
        srv_scr.join().expect("join screen server");
    }

    #[test]
    fn ipc_line_reader_handles_pipelining_and_rejects_oversized_lines() {
        let mut wire = Vec::new();
        write_display_ipc_line(&mut wire, &WorkerDisplayReq::GetExcludedVirtuals).expect("w1");
        write_display_ipc_line(
            &mut wire,
            &WorkerDisplayReq::FinishVirtualClose {
                slot: VirtualSlotId(3),
            },
        )
        .expect("w2");

        let mut reader = BufReader::new(wire.as_slice());
        assert_eq!(
            read_display_ipc_line::<WorkerDisplayReq, _>(&mut reader).expect("r1"),
            Some(WorkerDisplayReq::GetExcludedVirtuals)
        );
        assert_eq!(
            read_display_ipc_line::<WorkerDisplayReq, _>(&mut reader).expect("r2"),
            Some(WorkerDisplayReq::FinishVirtualClose {
                slot: VirtualSlotId(3),
            })
        );
        assert_eq!(
            read_display_ipc_line::<WorkerDisplayReq, _>(&mut reader).expect("eof"),
            None
        );

        let oversized = vec![b'x'; MAX_DISPLAY_IPC_LINE_BYTES + 16];
        let mut bad_reader = BufReader::new(oversized.as_slice());
        assert!(read_display_ipc_line::<WorkerDisplayReq, _>(&mut bad_reader).is_err());
    }
}
