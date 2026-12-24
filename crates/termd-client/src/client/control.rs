//! Per-terminal control, ownership, resize, viewport, pacing, view/capture, input, and `FRAME_ACK`
//! methods on [`TermdHandle`].

use super::handle::TermdHandle;
use super::state::PendingEffect;
use super::types::{Error, TakeOptions, View, WelcomeExt};
use crate::frame::{self, ty};
use crate::msg::{
    Capture, CaptureReply, Empty, HandleOnly, Key, Mouse, Op, Paste, Release, ReleaseReply,
    RepaintOp, Resize, Role, SetPace, Size, Suspend, SyncReply, Take, TakeReply, View as WireView,
    ViewReply, Viewport, WrittenReply,
};
use crate::paths;
use local_sock::sync::Locked;
use std::io::Write;

impl TermdHandle {
    /// Promotes an `attach` subscription on `handle` to durable `own`, optionally resizing in one
    /// step.
    pub fn take(&self, handle: u32, size: Option<(u16, u16)>) -> Result<Role, Error> {
        let reply = self.take_with(
            handle,
            &TakeOptions {
                size,
                ..TakeOptions::default()
            },
        )?;
        Ok(reply.role)
    }

    /// Promotes an `attach` subscription on `handle` to `own` with protocol 1.9/1.10 options
    /// (`if_vacant`, `transient`, `lease`, `recall`, and optional atomic resize).
    pub fn take_with(&self, handle: u32, opts: &TakeOptions) -> Result<TakeReply, Error> {
        self.request(Op::Take(Take {
            handle,
            cols: opts.size.map(|pair| pair.0),
            rows: opts.size.map(|pair| pair.1),
            if_vacant: opts.if_vacant.then_some(true),
            transient: opts.transient.then_some(true),
            lease: opts.lease.clone(),
            recall: opts.recall.then_some(true),
        }))
    }

    /// (1.9, feature `release`) Gives up ownership on `handle` in place, demoting to `attach`
    /// (`lossy`), optionally restoring `restore`.
    pub fn release(&self, handle: u32, restore: Option<(u16, u16)>) -> Result<ReleaseReply, Error> {
        self.request(Op::Release(Release {
            handle,
            restore: restore.map(|(cols, rows)| Size { cols, rows }),
        }))
    }

    /// (1.9, feature `viewport`) Reports advisory viewer dimensions `(cols, rows)` without
    /// resizing the PTY.
    pub fn viewport(&self, handle: u32, cols: u16, rows: u16) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::Viewport(Viewport { handle, cols, rows }),
            PendingEffect::Viewport {
                handle,
                viewport: Size { cols, rows },
            },
        )?;
        Ok(())
    }

    /// (1.10, feature `suspend`) Suspends or unsuspends frame delivery for a single handle or all
    /// handles on this connection (`all: Some(true)`).
    pub fn suspend(&self, req: &Suspend) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::Suspend(req.clone()),
            PendingEffect::Suspend {
                handle: req.handle,
                all: req.all.unwrap_or(false),
                suspended: req.suspended,
            },
        )?;
        Ok(())
    }

    /// (1.15, feature `pace`) Updates the leading-edge frame-rate cap (`1..=1000` Hz) for a
    /// single `Mode::Cells` handle. Stored in the client's subscription table and replayed across
    /// reconnects.
    pub fn set_pace(&self, handle: u32, hz: u16) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::SetPace(SetPace {
                handle: Some(handle),
                all: None,
                hz,
            }),
            PendingEffect::SetPace {
                handle: Some(handle),
                all: false,
                hz,
            },
        )?;
        Ok(())
    }

    /// (1.15, feature `pace`) Updates the leading-edge frame-rate cap (`1..=1000` Hz) for every
    /// currently subscribed handle on this connection (`all: true`). Stored on each tracked
    /// handle and replayed across reconnects.
    pub fn set_pace_all(&self, hz: u16) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::SetPace(SetPace {
                handle: None,
                all: Some(true),
                hz,
            }),
            PendingEffect::SetPace {
                handle: None,
                all: true,
                hz,
            },
        )?;
        Ok(())
    }

    /// (1.9, feature `sync`) Input-ordered barrier answering with the terminal's `seq` once all
    /// earlier input on `handle` has entered its input queue.
    pub fn sync(&self, handle: u32) -> Result<SyncReply, Error> {
        self.request(Op::Sync(HandleOnly { handle }))
    }

    /// Resizes `handle` (requires [`Role::Own`]).
    pub fn resize(&self, handle: u32, cols: u16, rows: u16) -> Result<(), Error> {
        let _: Empty = self.request(Op::Resize(Resize { handle, cols, rows }))?;
        Ok(())
    }

    /// Requests a fresh `REPAINT` frame on `handle` (`mode: "raw"` subscriptions only).
    pub fn repaint(&self, handle: u32) -> Result<(), Error> {
        let _: Empty = self.request(Op::Repaint(RepaintOp {
            handle,
            history_rows: None,
        }))?;
        Ok(())
    }

    /// Captures terminal `opts.id`'s server-side screen (and optional scrollback).
    pub fn capture(&self, opts: &Capture) -> Result<CaptureReply, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        self.request(Op::Capture(opts.clone()))
    }

    /// Scrolls this connection's view into scrollback or returns to the live screen.
    pub fn view(&self, handle: u32, view: View) -> Result<ViewReply, Error> {
        let (delta, live) = match view {
            View::Delta(rows) => (Some(rows), None),
            View::Live => (None, Some(true)),
        };
        self.request(Op::View(WireView {
            handle,
            delta,
            live,
        }))
    }

    /// Sends one W3C key event for `g3d-termd` to encode against the terminal's live modes.
    pub fn key(&self, handle: u32, key: &Key) -> Result<(), Error> {
        let mut wire_key = key.clone();
        wire_key.handle = handle;
        let _: WrittenReply = self.request(Op::Key(wire_key))?;
        Ok(())
    }

    /// [`key`](Self::key) without the wait for the daemon's answer: returns once the event is
    /// written, so a key costs its sender one trip to the daemon and not a round trip before the
    /// next can go. Events sent this way reach the terminal in the order they were sent. A
    /// refusal, or the connection dropping before the answer, goes to `on_failed` on the reader
    /// thread, which must not block. When the daemon has fallen 64 answers behind, this waits
    /// for the answer as `key` does, and a failure is then the returned error.
    pub fn send_key(
        &self,
        handle: u32,
        key: &Key,
        on_failed: impl FnOnce(Error) + Send + 'static,
    ) -> Result<(), Error> {
        let mut wire_key = key.clone();
        wire_key.handle = handle;
        self.send_detached(Op::Key(wire_key), Box::new(on_failed))
    }

    /// [`mouse`](Self::mouse) without the wait for the daemon's answer, as
    /// [`send_key`](Self::send_key) is to `key`.
    pub fn send_mouse(
        &self,
        handle: u32,
        ev: &Mouse,
        on_failed: impl FnOnce(Error) + Send + 'static,
    ) -> Result<(), Error> {
        let mut wire_mouse = ev.clone();
        wire_mouse.handle = handle;
        self.send_detached(Op::Mouse(wire_mouse), Box::new(on_failed))
    }

    /// Pastes `text` into `handle` (`allow_unsafe: true`), streaming in chunks with `more: true`
    /// when `text` exceeds a single frame's budget.
    pub fn paste(&self, handle: u32, text: &str) -> Result<(), Error> {
        self.paste_checked(handle, text, true)
    }

    /// Pastes `text` into `handle` with explicit `allow_unsafe`.
    pub fn paste_checked(&self, handle: u32, text: &str, allow_unsafe: bool) -> Result<(), Error> {
        let welcome = self.welcome();
        let max_frame = self.shared.max_frame_bytes();
        let max_chunk = g3d_wire::paste::chunk_budget(max_frame, g3d_wire::paste::PASTE_CHUNK_MAX);

        if text.len() <= max_chunk || !welcome.has_feature("paste_stream") {
            let _: WrittenReply = self.request(Op::Paste(Paste {
                handle,
                text: text.to_owned(),
                allow_unsafe: allow_unsafe.then_some(true),
                more: None,
            }))?;
            return Ok(());
        }

        let mut chunks = g3d_wire::paste::chunk_iter(text, max_chunk);
        let mut first = true;
        while let Some(chunk) = chunks.next() {
            let has_more = chunks.has_more();
            let allow = (first && allow_unsafe).then_some(true);
            first = false;
            let result: Result<WrittenReply, Error> = self.request(Op::Paste(Paste {
                handle,
                text: chunk.to_owned(),
                allow_unsafe: allow,
                more: has_more.then_some(true),
            }));
            if let Err(err) = result {
                if has_more && matches!(err, Error::Wire(_)) {
                    let _: Result<WrittenReply, Error> = self.request(Op::Paste(Paste {
                        handle,
                        text: String::new(),
                        allow_unsafe: None,
                        more: None,
                    }));
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Sends one pointer event on `handle`.
    pub fn mouse(&self, handle: u32, ev: &Mouse) -> Result<(), Error> {
        let mut wire_mouse = ev.clone();
        wire_mouse.handle = handle;
        let _: WrittenReply = self.request(Op::Mouse(wire_mouse))?;
        Ok(())
    }

    /// Writes raw PTY input bytes to `handle` (`INPUT` data frames, chunked under `max_frame`).
    pub fn input(&self, handle: u32, bytes: &[u8]) -> Result<(), Error> {
        self.wait_until_writable()?;
        let max_payload = self.shared.max_frame_bytes().max(1);
        let mut writer_guard = self.shared.writer.locked();
        let Some(stream) = writer_guard.as_mut() else {
            return Err(self.disconnected_err());
        };
        if bytes.is_empty() {
            return Ok(());
        }
        for chunk in bytes.chunks(max_payload) {
            let encoded = frame::encode(ty::INPUT, handle, chunk);
            stream.write_all(&encoded)?;
        }
        Ok(())
    }

    /// Replenishes the daemon's IO sliding window (`FRAME_ACK`, protocol 1.15/1.16) by `count`
    /// frames for each `(handle, count)` entry in `acks`. One write for all of them, and no answer.
    ///
    /// Entries with `count == 0` are skipped; counts larger than `u16::MAX` are chunked across
    /// multiple `FRAME_ACK` frames (`add >= 1`). While the connection is down the acks are dropped,
    /// not kept: a re-subscribed handle starts with a fresh daemon window.
    pub fn frame_ack(&self, acks: &[(u32, u32)]) -> Result<(), Error> {
        if acks.is_empty() || !self.is_writable() {
            return Ok(());
        }
        let mut burst = Vec::with_capacity(acks.len() * (frame::HEADER_LEN + 2));
        for &(handle, mut count) in acks {
            while count > 0 {
                let add = count.min(u32::from(u16::MAX)) as u16;
                burst.extend_from_slice(&frame::encode_frame_ack(handle, add));
                count -= u32::from(add);
            }
        }
        if burst.is_empty() {
            return Ok(());
        }
        let mut writer_guard = self.shared.writer.locked();
        let Some(stream) = writer_guard.as_mut() else {
            return Ok(());
        };
        stream.write_all(&burst)?;
        Ok(())
    }
}
