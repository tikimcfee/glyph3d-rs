//! Thread-safe [`TermdHandle`]: RPC request/reply transport, subscriptions, lifecycle, and follow ops.

use super::state::{
    encode_request, fail_all_pending, AwaitedReply, Burst, PendingEffect, PendingReq, ReplyTo,
    Shared, SubscribeTrack, MAX_UNANSWERED_INPUT,
};
use super::types::{subscribe_raw, Error, TerminalsFollow, WelcomeExt};
use crate::code;
use crate::frame;
use crate::msg::{
    Create, CreateReply, Empty, HandleOnly, Kill, ListReply, Mode, Op, Role, SetLabel,
    SetLabelReply, StatusFollow, StatusFollowReply, Subscribe, TermInfo, TerminalsFollowReply,
    Upgrade, UpgradeReply, Welcome, WireError, WrittenReply,
};
use crate::paths;
use crate::Subscription;
use local_sock::sync::Locked;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, PoisonError};
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct RawStatusReply {
    status: serde_json::Value,
}

/// Thread-safe (`Clone + Send + Sync`) request handle onto a [`Termd`](crate::Termd) connection.
#[derive(Clone)]
pub struct TermdHandle {
    pub(super) shared: Arc<Shared>,
}

impl TermdHandle {
    pub(super) fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    /// Latest `WELCOME` handshake received from the daemon (updated across reconnects).
    pub fn welcome(&self) -> Welcome {
        self.shared.welcome.locked().clone()
    }

    /// Lists all live terminals in the connected namespace.
    pub fn list(&self) -> Result<Vec<TermInfo>, Error> {
        let reply: ListReply = self.request(Op::List)?;
        Ok(reply.terminals)
    }

    /// Starts (or adopts, with [`IfExists::Adopt`](crate::IfExists::Adopt)) a terminal.
    pub fn create(&self, opts: &Create) -> Result<CreateReply, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        self.request(Op::Create(opts.clone()))
    }

    /// Pipelines `create` and `subscribe` in a single atomic socket write so startup `BEL`, mode,
    /// and title events are never missed in a client RTT gap.
    pub fn create_and_subscribe(
        &self,
        create_opts: &Create,
        sub_opts: &Subscribe,
    ) -> Result<(CreateReply, Subscription), Error> {
        paths::validate_name("terminal id", &create_opts.id).map_err(Error::Start)?;
        paths::validate_name("terminal id", &sub_opts.id).map_err(Error::Start)?;

        let started = Instant::now();
        self.wait_until_writable()?;
        if sub_opts.mode == Mode::Cells {
            require_cells_1_15(&self.welcome())?;
        }
        let mut burst = Burst::default();
        let create = Op::Create(create_opts.clone());
        let created = self.stage(&mut burst, create, PendingEffect::None)?;
        let subscribe = Op::Subscribe(sub_opts.clone());
        let effect = subscribe_pending_effect(sub_opts);
        let subscribed = self.stage(&mut burst, subscribe, effect)?;
        self.send(burst)?;
        let create_res = self.wait::<CreateReply>(created, started);
        let sub_res = self.wait::<Subscription>(subscribed, started);

        match (create_res, sub_res) {
            (Ok(created), Ok(sub)) => Ok((created, sub)),
            (Err(create_err), Ok(sub)) => {
                let _ = self.unsubscribe(sub.handle);
                let mut table = self.shared.subs.locked();
                table.remove_handle(sub.handle);
                Err(create_err)
            }
            (Err(create_err), Err(_)) => Err(create_err),
            (Ok(_), Err(sub_err)) => Err(sub_err),
        }
    }

    /// Subscribes to terminal `id` in `raw` mode with `role`.
    pub fn subscribe(
        &self,
        id: &str,
        role: Role,
        size: Option<(u16, u16)>,
        history_rows: u32,
    ) -> Result<Subscription, Error> {
        let opts = Subscribe {
            history_rows: (history_rows > 0).then_some(history_rows),
            cols: size.map(|pair| pair.0),
            rows: size.map(|pair| pair.1),
            ..subscribe_raw(id, role)
        };
        self.subscribe_with(&opts)
    }

    /// Subscribes with explicit [`Mode`], [`Flow`](crate::Flow), and 1.9/1.10/1.15 options.
    ///
    /// `Mode::Cells` requires a daemon advertising [`WelcomeExt::paces_cells`] (feature `cells`
    /// at protocol `1.15` or newer); older daemons are refused with an upgrade error before any
    /// request is written.
    pub fn subscribe_with(&self, opts: &Subscribe) -> Result<Subscription, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        if opts.mode == Mode::Cells {
            self.wait_until_writable()?;
            require_cells_1_15(&self.welcome())?;
        }
        self.request_with_effect(Op::Subscribe(opts.clone()), subscribe_pending_effect(opts))
    }

    /// Ends this connection's subscription on `handle`.
    pub fn unsubscribe(&self, handle: u32) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::Unsubscribe(HandleOnly { handle }),
            PendingEffect::Unsubscribe { handle },
        )?;
        Ok(())
    }

    /// Reports whether the connection is up (not reconnecting, not fatally disconnected, and not
    /// closed by the client) from its state alone: never waits on the writer, which a stalled
    /// daemon can hold for as long as it stops reading.
    pub fn is_writable(&self) -> bool {
        if self.shared.dial_ctl.is_closed() {
            return false;
        }
        let state = self.shared.conn.locked();
        !state.reconnecting && state.fatal.is_none()
    }

    /// Kills terminal `id` by the daemon's process-tree close rule.
    pub fn kill(&self, id: &str) -> Result<(), Error> {
        let _: Empty = self.request(Op::Kill(Kill {
            id: id.to_owned(),
            signal: None,
        }))?;
        Ok(())
    }

    /// Kills terminal `id` starting with `signal` (`"HUP"`, `"TERM"`, or `"KILL"`).
    pub fn kill_with_signal(&self, id: &str, signal: &str) -> Result<(), Error> {
        let _: Empty = self.request(Op::Kill(Kill {
            id: id.to_owned(),
            signal: Some(signal.to_owned()),
        }))?;
        Ok(())
    }

    /// (1.13) Sets or clears (`""`) terminal `id`'s shared display label in `g3d-termd`.
    pub fn set_label(&self, id: &str, label: &str) -> Result<SetLabelReply, Error> {
        self.request(Op::SetLabel(SetLabel {
            id: id.to_owned(),
            label: label.to_owned(),
        }))
    }

    /// Fetches the daemon's status document once.
    pub fn status(&self) -> Result<serde_json::Value, Error> {
        let reply: RawStatusReply = self.request(Op::Status)?;
        Ok(reply.status)
    }

    /// Subscribes to pushed [`Event::Status`](crate::Event::Status) documents, returning the
    /// clamped interval in ms.
    pub fn status_follow(&self, interval_ms: Option<u64>) -> Result<u64, Error> {
        let reply: StatusFollowReply = self.request_with_effect(
            Op::StatusFollow(StatusFollow { interval_ms }),
            PendingEffect::StatusFollow { interval_ms },
        )?;
        Ok(reply.interval_ms)
    }

    /// Stops pushed [`Event::Status`](crate::Event::Status) documents on this connection.
    pub fn status_unfollow(&self) -> Result<(), Error> {
        let _: Empty =
            self.request_with_effect(Op::StatusUnfollow, PendingEffect::StatusUnfollow)?;
        Ok(())
    }

    /// Subscribes to pushed terminal lifecycle events (`Op::TerminalsFollow`, protocol 1.8),
    /// returning the atomic initial terminal snapshot paired with a typed push receiver
    /// ([`TerminalsFollow`]).
    ///
    /// Automatically restores the subscription in the 1-RTT reconnect burst after a daemon
    /// restart, emitting [`TerminalsFollowEvent::Snapshot`](crate::TerminalsFollowEvent::Snapshot)
    /// with the fresh terminal set.
    pub fn terminals_follow(&self) -> Result<TerminalsFollow, Error> {
        let (tx, rx) = mpsc::channel();
        let reply: TerminalsFollowReply =
            self.request_with_effect(Op::TerminalsFollow, PendingEffect::TerminalsFollow { tx })?;
        Ok(TerminalsFollow::new(reply.terminals, rx, self.clone()))
    }

    /// Stops pushed terminal lifecycle events (`Op::TerminalsUnfollow`) and closes any active
    /// [`TerminalsFollow`] channel on this connection.
    pub fn terminals_unfollow(&self) -> Result<(), Error> {
        let _: Empty =
            self.request_with_effect(Op::TerminalsUnfollow, PendingEffect::TerminalsUnfollow)?;
        Ok(())
    }

    /// Liveness round trip (`ping`).
    pub fn ping(&self) -> Result<(), Error> {
        let _: Empty = self.request(Op::Ping)?;
        Ok(())
    }

    /// Aborts an in-flight reconnect dial (`dial_for_reconnect`) that is blocked waiting on a
    /// silent holder, causing the reader thread to close that socket and immediately dial fresh.
    pub fn redial(&self) -> bool {
        self.shared.dial_ctl.request_redial()
    }

    /// Immediately closes this client connection without waiting for [`Termd`](crate::Termd) to
    /// drop.
    pub fn close(&self) {
        self.shared.shut_down();
        fail_all_pending(&self.shared, false, None, "client closed", true);
    }

    /// Kills every terminal in the connected namespace and stops the daemon. A reconnect under
    /// way finishes first. While the stop is out the daemon's EOF that follows is no loss; a
    /// refused stop leaves the connection as it was.
    pub fn stop(&self) -> Result<(), Error> {
        self.shared.stopping.store(true, Ordering::Release);
        let reply: Result<Empty, Error> = self.request(Op::Stop);
        if reply.is_err() {
            self.shared.stopping.store(false, Ordering::Release);
        }
        reply.map(|_| ())
    }

    /// [`Self::stop`], returning once the daemon has exited: it writes its log until then, so
    /// its directory can be removed only after.
    pub fn stop_and_wait(&self) -> Result<(), Error> {
        let holder = self.welcome().holder.as_ref().map(|holder| holder.pid);
        let exit = holder.and_then(|pid| local_sock::ProcessExit::of(pid).ok());
        self.stop()?;
        if let Some(exit) = exit {
            exit.wait();
        }
        Ok(())
    }

    /// Starts an in-place daemon brain upgrade (or holder + brain with `holder = true`).
    pub fn upgrade(&self, binary: Option<&Path>, holder: bool) -> Result<u64, Error> {
        let reply: UpgradeReply = self.request(Op::Upgrade(Upgrade {
            binary: binary.map(|path| path.display().to_string()),
            holder: holder.then_some(true),
        }))?;
        Ok(reply.generation)
    }

    pub(super) fn disconnected_err(&self) -> Error {
        let state = self.shared.conn.locked();
        if let Some(ref fatal) = state.fatal {
            fatal.to_error()
        } else {
            Error::Disconnected {
                restart: false,
                code: None,
                message: "connection closed".into(),
            }
        }
    }

    pub(super) fn wait_until_writable(&self) -> Result<(), Error> {
        let timeout = self.shared.request_timeout();
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.conn.locked();
        while state.reconnecting {
            if let Some(ref fatal) = state.fatal {
                return Err(fatal.to_error());
            }
            if self.shared.dial_ctl.is_closed() {
                return Err(Error::Disconnected {
                    restart: false,
                    code: None,
                    message: "client closed".into(),
                });
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(Error::Disconnected {
                    restart: true,
                    code: Some(code::RESTART.into()),
                    message: "timed out waiting for termd reconnect".into(),
                });
            };
            let (next_state, _) = self
                .shared
                .conn_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next_state;
        }
        if let Some(ref fatal) = state.fatal {
            return Err(fatal.to_error());
        }
        Ok(())
    }

    pub(super) fn request<T: DeserializeOwned>(&self, op: Op) -> Result<T, Error> {
        self.request_with_effect(op, PendingEffect::None)
    }

    pub(super) fn request_with_effect<T: DeserializeOwned>(
        &self,
        op: Op,
        effect: PendingEffect,
    ) -> Result<T, Error> {
        let started = Instant::now();
        self.wait_until_writable()?;
        let mut burst = Burst::default();
        let reply = self.stage(&mut burst, op, effect)?;
        self.send(burst)?;
        self.wait(reply, started)
    }

    /// Adds `op` to `burst`, or refuses it if the daemon would.
    fn stage(
        &self,
        burst: &mut Burst,
        op: Op,
        effect: PendingEffect,
    ) -> Result<AwaitedReply, Error> {
        let name = op.name();
        let req = self.shared.next_req_id();
        let wire_bytes = encode_request(req, op);
        let payload_len = wire_bytes.len() - frame::HEADER_LEN;
        let max_frame = self.shared.max_frame_bytes();
        if payload_len > max_frame {
            return Err(Error::Wire(WireError::new(
                code::TOO_LARGE,
                format!(
                    "the `{name}` request is {payload_len} B as JSON; daemon max_frame is {max_frame} B"
                ),
            )));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        burst.bytes.extend_from_slice(&wire_bytes);
        burst.pending.push((
            req,
            PendingReq {
                reply: ReplyTo::Waiter(tx),
                effect,
            },
        ));
        Ok(AwaitedReply { req, name, rx })
    }

    /// Sends `op` and returns once it is written, without waiting for the daemon's answer:
    /// `on_failed` gets a refusal, or the connection's loss before the answer, on the reader
    /// thread. With [`MAX_UNANSWERED_INPUT`] of these unanswered it waits for this one's answer
    /// instead, and a failure is then the returned error.
    pub(super) fn send_detached(
        &self,
        op: Op,
        on_failed: Box<dyn FnOnce(Error) + Send>,
    ) -> Result<(), Error> {
        let behind = {
            let state = self.shared.conn.locked();
            state.detached >= MAX_UNANSWERED_INPUT
        };
        if behind {
            let _: WrittenReply = self.request(op)?;
            return Ok(());
        }
        self.wait_until_writable()?;
        let name = op.name();
        let req = self.shared.next_req_id();
        let wire_bytes = encode_request(req, op);
        let payload_len = wire_bytes.len() - frame::HEADER_LEN;
        let max_frame = self.shared.max_frame_bytes();
        if payload_len > max_frame {
            return Err(Error::Wire(WireError::new(
                code::TOO_LARGE,
                format!(
                    "the `{name}` request is {payload_len} B as JSON; daemon max_frame is {max_frame} B"
                ),
            )));
        }
        self.send(Burst {
            bytes: wire_bytes,
            pending: vec![(
                req,
                PendingReq {
                    reply: ReplyTo::Detached(on_failed),
                    effect: PendingEffect::None,
                },
            )],
        })
    }

    /// Registers every staged request, then writes them all in one go.
    fn send(&self, burst: Burst) -> Result<(), Error> {
        let reqs: Vec<u64> = burst.pending.iter().map(|(req, _)| *req).collect();
        {
            let mut state = self.shared.conn.locked();
            if let Some(ref fatal) = state.fatal {
                return Err(fatal.to_error());
            }
            state.detached += burst
                .pending
                .iter()
                .filter(|(_, pending)| pending.reply.is_detached())
                .count();
            state.pending.extend(burst.pending);
        }
        let written = {
            let mut writer_guard = self.shared.writer.locked();
            match writer_guard.as_mut() {
                Some(stream) => stream.write_all(&burst.bytes),
                None => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "socket reconnecting",
                )),
            }
        };
        let Err(io_err) = written else {
            return Ok(());
        };
        let mut state = self.shared.conn.locked();
        let mut unanswered = false;
        for req in &reqs {
            // Not written: the caller gets the error, so a detached request's callback is dropped.
            unanswered |= state.take_pending(*req).is_some();
        }
        if !unanswered {
            // The reader saw the drop first and answered them all: that answer says why.
            return Ok(());
        }
        Err(match state.fatal {
            Some(ref fatal) => fatal.to_error(),
            None => Error::Io(io_err),
        })
    }

    /// Blocks until `reply` arrives, at most the request timeout after `started`.
    pub(super) fn wait<T: DeserializeOwned>(
        &self,
        reply: AwaitedReply,
        started: Instant,
    ) -> Result<T, Error> {
        let AwaitedReply { req, name, rx } = reply;
        let timeout = self.shared.request_timeout();
        let remaining = timeout
            .saturating_sub(started.elapsed())
            .max(Duration::from_millis(1));
        match rx.recv_timeout(remaining) {
            Ok(Ok(payload)) => serde_json::from_slice(&payload)
                .map_err(|err| Error::Protocol(format!("{name} reply: {err}"))),
            Ok(Err(err)) => Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut state = self.shared.conn.locked();
                if let Some(pending) = state.take_pending(req) {
                    if matches!(pending.effect, PendingEffect::Subscribe(_)) {
                        state.abandoned_subscribes.insert(req);
                    }
                }
                Err(Error::Timeout { op: name, timeout })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.disconnected_err()),
        }
    }
}

fn require_cells_1_15(welcome: &Welcome) -> Result<(), Error> {
    if welcome.paces_cells() {
        return Ok(());
    }
    Err(Error::Protocol(format!(
        "g3d-termd {:?} ({}) does not support protocol 1.15 paced cells (feature \"cells\" at \
         protocol 1.15): upgrade it, or subscribe raw",
        welcome.proto, welcome.daemon
    )))
}

fn subscribe_pending_effect(opts: &Subscribe) -> PendingEffect {
    PendingEffect::Subscribe(Box::new(SubscribeTrack::from_subscribe(opts)))
}
