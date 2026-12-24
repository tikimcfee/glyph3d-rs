//! Reconnect redialing and 1-RTT pipelined subscription/follow restoration.

use super::connect::{dial_for_reconnect, DialOutcome, Dialed};
use super::reader::read_next_frame;
use super::state::{encode_request, DisconnectFatal, RestorePlan, Shared, TrackedSub};
use super::types::{Error, WelcomeExt};
use crate::code;
use crate::frame::{ty, Frame, FrameDecoder};
use crate::msg::{
    EndedInfo, Mode, Op, ReplyHead, Role, StatusFollow, Subscribe, SubscribeReply, Suspend,
    TermInfo, TerminalsFollowReply, Welcome, WireError,
};
use crate::paths::Target;
use local_sock::sync::Locked;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Bound on consecutive immediate bare-EOF handshake drops during local reconnect before giving up
/// against a non-termd peer that accepts and closes immediately.
const MAX_HANDSHAKE_EOF_RETRIES: usize = 8;

/// Longest a reconnecting reader waits on one read or write while it restores subscriptions.
const RESTORE_IO_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) type ClosedHandleNotice = (u32, Option<EndedInfo>);

pub(super) struct RestoreOutcome {
    pub(super) sock: UnixStream,
    pub(super) decoder: FrameDecoder,
    pub(super) instance: Option<String>,
    pub(super) generation: Option<u64>,
    pub(super) closed_handles: Vec<ClosedHandleNotice>,
    pub(super) terminals_snapshot: Option<Vec<TermInfo>>,
    pub(super) early_frames: VecDeque<Frame>,
}

/// Replaces a dropped connection: redial, put every subscription and follow back, hand over.
/// `Ok(None)` means the client closed meanwhile; an error ends the connection for good.
pub(super) fn reconnect_and_restore(
    shared: &Shared,
    target: &Target,
    client_name: &str,
    prev_instance: Option<&str>,
) -> Result<Option<RestoreOutcome>, DisconnectFatal> {
    let Some(dialed) = redial_instance(shared, target, client_name, prev_instance)? else {
        return Ok(None);
    };
    let mut restore = Restore::new(shared, dialed);
    if let Err(fatal) = restore
        .send_requests()
        .and_then(|()| restore.read_replies())
    {
        let _ = restore.sock.shutdown(Shutdown::Both);
        return Err(fatal);
    }
    restore.hand_over()
}

/// Dials until the daemon says `WELCOME`. Only a daemon that hangs up mid-handshake is dialed
/// again (it is restarting); every other failure is final, see [`redial_fatal`].
fn redial_instance(
    shared: &Shared,
    target: &Target,
    client_name: &str,
    prev_instance: Option<&str>,
) -> Result<Option<Dialed>, DisconnectFatal> {
    let socket_path = target
        .resolve_socket()
        .map_err(|msg| DisconnectFatal::new(None, msg))?;
    let is_bus = target.bus_stream_target().is_some();
    let max_hangups = if is_bus { 1 } else { MAX_HANDSHAKE_EOF_RETRIES };
    let mut hangups = 0usize;
    loop {
        match dial_for_reconnect(shared, target, &socket_path, client_name) {
            Ok(DialOutcome::Closed) => return Ok(None),
            Ok(DialOutcome::Redial) => hangups = 0,
            Ok(DialOutcome::Connected(dialed)) => {
                let (sock, _, welcome) = &*dialed;
                if prev_instance.is_some() && welcome.instance.as_deref() != prev_instance {
                    let _ = sock.shutdown(Shutdown::Both);
                    return Err(DisconnectFatal::new(
                        Some(code::NAMESPACE_RESET),
                        "a different termd namespace instance answered: previous terminals are gone",
                    ));
                }
                return Ok(Some(*dialed));
            }
            Err(err) => {
                hangups += usize::from(is_hangup(&err));
                if !is_hangup(&err) || hangups >= max_hangups {
                    return Err(redial_fatal(&err, is_bus));
                }
            }
        }
    }
}

fn is_hangup(err: &Error) -> bool {
    matches!(err, Error::Io(io_err) if matches!(
        io_err.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
    ))
}

fn is_timeout(err: &Error) -> bool {
    matches!(err, Error::Io(io_err) if matches!(
        io_err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ))
}

/// What a failed reconnect dial tells the user.
fn redial_fatal(err: &Error, is_bus: bool) -> DisconnectFatal {
    match err {
        // `stream.sock` answered with a structured bus error (`host_offline`, `not_ready`,
        // `bus_down`, `timeout`, `refused`, ...): `BusLinkWatcher` (or manual Retry on `timeout`)
        // drives recovery.
        Error::BusDial(dial_err) => DisconnectFatal::new(Some(&dial_err.code), &dial_err.message),
        Error::Wire(wire) => DisconnectFatal::new(Some(&wire.code), &wire.message),
        _ if err.is_not_running() && is_bus => {
            DisconnectFatal::new(Some(code::BUS_DOWN), "bus stream socket is unavailable")
        }
        _ if err.is_not_running() => DisconnectFatal::new(
            Some(code::HOLDER_LOST),
            "nothing listens any more: the namespace and its terminals are gone",
        ),
        // On `Target::BusStream` too: `stream.sock` already answered `{"ok":true}`, so the bus is
        // up and no `Bus(up)` edge will arrive. Never call this `BUS_DOWN`.
        _ if is_hangup(err) => DisconnectFatal::new(
            Some(code::HOLDER_LOST),
            format!("daemon closed during reconnect handshake: {err}"),
        ),
        _ if is_timeout(err) => DisconnectFatal::new(
            Some(code::TIMEOUT),
            format!("reconnect handshake timed out: {err}"),
        ),
        Error::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied => {
            DisconnectFatal::new(None, format!("unsafe socket on reconnect: {io_err}"))
        }
        _ => DisconnectFatal::new(err.code(), err.to_string()),
    }
}

/// A fresh connection taking over from a dropped one: what it was asked, what came back, and the
/// frames that arrived in between.
struct Restore<'a> {
    shared: &'a Shared,
    sock: UnixStream,
    decoder: FrameDecoder,
    welcome: Welcome,
    suspend_req: Option<u64>,
    status_req: Option<u64>,
    terminals_req: Option<u64>,
    /// Re-subscribes still waiting for their reply, by request id.
    unanswered: HashMap<u64, TrackedSub>,
    /// The old connection had a terminals follower.
    terminals_follow: bool,
    subs: BTreeMap<u32, TrackedSub>,
    closed_handles: Vec<ClosedHandleNotice>,
    terminals_snapshot: Option<Vec<TermInfo>>,
    early_frames: VecDeque<Frame>,
}

impl<'a> Restore<'a> {
    fn new(shared: &'a Shared, (sock, decoder, welcome): Dialed) -> Self {
        Self {
            shared,
            sock,
            decoder,
            welcome,
            suspend_req: None,
            status_req: None,
            terminals_req: None,
            unanswered: HashMap::new(),
            terminals_follow: false,
            subs: BTreeMap::new(),
            closed_handles: Vec::new(),
            terminals_snapshot: None,
            early_frames: VecDeque::new(),
        }
    }

    /// Asks for everything the old connection had in one write (1 RTT) before reading any reply.
    fn send_requests(&mut self) -> Result<(), DisconnectFatal> {
        let _ = self.sock.set_read_timeout(Some(RESTORE_IO_TIMEOUT));
        let _ = self.sock.set_write_timeout(Some(RESTORE_IO_TIMEOUT));
        let RestorePlan {
            subs,
            status_follow,
            terminals_follow,
            conn_suspended,
        } = self.shared.subs.locked().snapshot_for_restore();
        self.terminals_follow = terminals_follow;

        let mut burst = Vec::with_capacity(subs.len() * 192 + 128);
        if conn_suspended && self.welcome.has_feature("suspend") {
            // Before the subscribes, so every re-subscribed handle inherits it without polluting
            // per-handle `handle_suspended` (which `all: false` cannot clear).
            let suspend_all = Op::Suspend(Suspend {
                handle: None,
                all: Some(true),
                suspended: true,
            });
            self.suspend_req = Some(self.push_request(&mut burst, suspend_all));
        }
        for tracked in subs {
            let resubscribe = Op::Subscribe(self.resubscribe(&tracked)?);
            let req = self.push_request(&mut burst, resubscribe);
            self.unanswered.insert(req, tracked);
        }
        if let Some(interval_ms) = status_follow {
            let follow = Op::StatusFollow(StatusFollow { interval_ms });
            self.status_req = Some(self.push_request(&mut burst, follow));
        }
        if self.terminals_follow && self.welcome.has_feature("terminals_follow") {
            self.terminals_req = Some(self.push_request(&mut burst, Op::TerminalsFollow));
        }
        self.sock.write_all(&burst).map_err(|err| {
            DisconnectFatal::new(None, format!("pipelined re-subscribe write failed: {err}"))
        })
    }

    fn push_request(&self, burst: &mut Vec<u8>, op: Op) -> u64 {
        let req = self.shared.next_req_id();
        burst.extend_from_slice(&encode_request(req, op));
        req
    }

    /// The request that puts `tracked` back, in terms this daemon understands.
    ///
    /// A `Mode::Cells` handle is never downgraded to `Mode::Raw`: if the reconnected daemon does
    /// not support protocol 1.15 paced cells ([`WelcomeExt::paces_cells`]), the restore fails
    /// fatally before any subscribe is written.
    fn resubscribe(&self, tracked: &TrackedSub) -> Result<Subscribe, DisconnectFatal> {
        if tracked.mode == Mode::Cells && !self.welcome.paces_cells() {
            return Err(DisconnectFatal::new(
                None,
                format!(
                    "re-subscribe `{}` failed: g3d-termd {:?} ({}) does not support protocol \
                     1.15 paced cells (feature \"cells\" at protocol 1.15): upgrade it, or \
                     subscribe raw",
                    tracked.id, self.welcome.proto, self.welcome.daemon
                ),
            ));
        }
        let role = if tracked.state_events && tracked.role != Role::Watch {
            // 1.10 handles always re-subscribe `Attach` so they repaint cleanly without stealing
            // ownership; `term-session`'s single ownership-recovery controller decides recall or
            // vacant durable reclaim from the authoritative `EVENT state`.
            Role::Attach
        } else {
            tracked.role
        };
        Ok(Subscribe {
            id: tracked.id.clone(),
            mode: tracked.mode,
            role,
            history_rows: (tracked.mode != Mode::Cells && tracked.history_rows > 0)
                .then_some(tracked.history_rows),
            flow: tracked.flow,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: tracked
                .viewport
                .filter(|_| self.welcome.has_feature("viewport")),
            state_events: (tracked.state_events && self.welcome.has_feature("state_table"))
                .then_some(true),
            suspended: (tracked.handle_suspended && self.welcome.has_feature("suspend"))
                .then_some(true),
            last_created_at: tracked.last_created_at,
            pace_hz: tracked.pace_hz.filter(|_| tracked.mode == Mode::Cells),
        })
    }

    /// Reads until every request is answered. Anything else that arrives (`EVENT state`,
    /// `REPAINT`, `OUTPUT`) is kept in exact arrival order for the reader.
    fn read_replies(&mut self) -> Result<(), DisconnectFatal> {
        while self.suspend_req.is_some()
            || self.status_req.is_some()
            || self.terminals_req.is_some()
            || !self.unanswered.is_empty()
        {
            let frame = read_next_frame(&mut self.sock, &mut self.decoder).map_err(|err| {
                let code = if is_timeout(&err) {
                    Some(code::TIMEOUT)
                } else {
                    err.code()
                };
                DisconnectFatal::new(code, format!("pipelined re-subscribe read failed: {err}"))
            })?;
            if frame.ty != ty::REPLY || !self.take_reply(&frame.payload)? {
                self.early_frames.push_back(frame);
            }
        }
        let _ = self.sock.set_read_timeout(None);
        let _ = self.sock.set_write_timeout(None);
        Ok(())
    }

    /// Applies the reply in `payload`, or returns `false` if it answers none of our requests.
    fn take_reply(&mut self, payload: &[u8]) -> Result<bool, DisconnectFatal> {
        let head: ReplyHead = serde_json::from_slice(payload).map_err(|err| {
            DisconnectFatal::new(None, format!("REPLY JSON during reconnect: {err}"))
        })?;
        let req = Some(head.req);
        if self.suspend_req == req {
            self.suspend_req = None;
        } else if self.status_req == req {
            self.status_req = None;
        } else if self.terminals_req == req {
            self.terminals_req = None;
            if head.ok {
                self.terminals_snapshot = serde_json::from_slice::<TerminalsFollowReply>(payload)
                    .ok()
                    .map(|reply| reply.terminals);
            }
        } else if let Some(tracked) = self.unanswered.remove(&head.req) {
            self.take_subscribe_reply(tracked, head, payload)?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// A terminal that closed while we were away is reported; any other refusal is final.
    fn take_subscribe_reply(
        &mut self,
        mut tracked: TrackedSub,
        head: ReplyHead,
        payload: &[u8],
    ) -> Result<(), DisconnectFatal> {
        if head.ok {
            let reply: SubscribeReply = serde_json::from_slice(payload).map_err(|err| {
                DisconnectFatal::new(
                    None,
                    format!("subscribe reply JSON during reconnect: {err}"),
                )
            })?;
            tracked.handle = reply.handle;
            tracked.last_created_at = reply.created_at.or(tracked.last_created_at);
            self.subs.insert(reply.handle, tracked);
            return Ok(());
        }
        let refusal = head
            .error
            .unwrap_or_else(|| WireError::new("unknown", "reply ok=false without error object"));
        if refusal.code != code::NO_TERMINAL {
            return Err(DisconnectFatal::new(
                Some(&refusal.code),
                format!("re-subscribe `{}` failed: {refusal}", tracked.id),
            ));
        }
        self.closed_handles
            .push((tracked.handle, refusal.ended.map(|ended| *ended)));
        Ok(())
    }

    /// Makes this the live connection and wakes every caller waiting to write.
    fn hand_over(self) -> Result<Option<RestoreOutcome>, DisconnectFatal> {
        let shared = self.shared;
        let clone_sock = || {
            self.sock
                .try_clone()
                .map_err(|err| DisconnectFatal::new(None, err.to_string()))
        };
        let writer = clone_sock()?;
        let ctl = clone_sock()?;
        let instance = self.welcome.instance.clone();
        let generation = self.welcome.generation;

        // The new daemon lacks `terminals_follow` or refused it: end the follower's channel so it
        // sees `Disconnected` instead of waiting on a feed that will never come.
        let follower_lost = self.terminals_follow && self.terminals_snapshot.is_none();
        {
            let mut table = shared.subs.locked();
            table.by_handle = self.subs;
            if follower_lost {
                table.terminals_follow = false;
            }
        }
        if follower_lost {
            let mut slot = shared.terminals_follow_tx.locked();
            *slot = None;
        }
        shared.update_welcome(self.welcome);
        if !shared.dial_ctl.install_live(ctl) {
            let _ = self.sock.shutdown(Shutdown::Both);
            return Ok(None);
        }
        *shared.writer.locked() = Some(writer);
        {
            let mut state = shared.conn.locked();
            state.reconnecting = false;
            shared.conn_cv.notify_all();
        }

        Ok(Some(RestoreOutcome {
            sock: self.sock,
            decoder: self.decoder,
            instance,
            generation,
            closed_handles: self.closed_handles,
            terminals_snapshot: self.terminals_snapshot,
            early_frames: self.early_frames,
        }))
    }
}
