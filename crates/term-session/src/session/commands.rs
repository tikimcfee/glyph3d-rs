//! Synchronous RPCs and non-blocking UI dispatchers on [`TerminalSession`].

use super::async_io::AsyncCmd;
use super::types::TakeRefusal;
use super::TerminalSession;
use crate::inbox::WorkerControl;
use local_sock::sync::Locked;
use std::sync::atomic::Ordering;
use std::sync::Arc;
#[cfg(doc)]
use term_cells::Modes;
use termd_client::{
    code, Error, Key, Mouse, ReleaseReply, Role, SyncReply, TakeOptions, TakeReply, View, ViewReply,
};

impl TerminalSession {
    // ── Synchronous RPCs (replies NEVER mutate `TerminalView`) ───────────────

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.shared
            .counters
            .resizes_sent
            .fetch_add(1, Ordering::Relaxed);
        self.shared
            .flags
            .resize_asked
            .store(true, Ordering::Release);
        self.hub.termd_handle().resize(self.handle, cols, rows)
    }

    /// Sends `take` synchronously; the reply reports success/refusal only and NEVER mutates
    /// `TerminalView` (the authoritative `EVENT state` updates `TerminalView` on the worker).
    pub fn take(&mut self, opts: &TakeOptions) -> Result<TakeReply, Error> {
        if opts.size.is_some() {
            self.shared
                .flags
                .resize_asked
                .store(true, Ordering::Release);
        }
        if opts.transient && !opts.recall {
            self.shared
                .flags
                .caller_lease
                .store(true, Ordering::Release);
        }
        let reply = self.hub.termd_handle().take_with(self.handle, opts);
        if reply.is_err() && opts.transient && !opts.recall {
            self.shared
                .flags
                .caller_lease
                .store(false, Ordering::Release);
        }
        reply
    }

    /// Sends `release` synchronously; clears armed recall/durable ownership via `WorkerControl`
    /// (reset point 3) without mutating `TerminalView` from the reply.
    pub fn release(&mut self, restore: Option<(u16, u16)>) -> Result<ReleaseReply, Error> {
        self.shared
            .flags
            .caller_lease
            .store(false, Ordering::Release);
        self.inbox
            .push_control(WorkerControl::ClearOwnershipOnRelease);
        let res = self.hub.termd_handle().release(self.handle, restore);
        self.inbox
            .push_control(WorkerControl::ClearOwnershipOnRelease);
        res
    }

    pub fn viewport(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.hub.termd_handle().viewport(self.handle, cols, rows)
    }

    pub fn sync(&self) -> Result<SyncReply, Error> {
        self.hub.termd_handle().sync(self.handle)
    }

    pub fn key(&self, key: &Key) -> Result<(), Error> {
        self.hub.termd_handle().key(self.handle, key)
    }

    pub fn paste(&self, text: &str) -> Result<(), Error> {
        self.hub.termd_handle().paste(self.handle, text)
    }

    pub fn mouse(&self, mouse: &Mouse) -> Result<(), Error> {
        self.hub.termd_handle().mouse(self.handle, mouse)
    }

    pub fn input(&self, bytes: &[u8]) -> Result<(), Error> {
        self.hub.termd_handle().input(self.handle, bytes)
    }

    /// Asks the daemon for a scrollback view and waits for its answer. The offsets are known
    /// at once; whether the screen is a scrollback page (`scrollback().viewing`) changes when
    /// the whole screen the daemon sends next arrives, as it does for [`Self::send_view`].
    pub fn view(&mut self, view: View) -> Result<ViewReply, Error> {
        let reply = self.hub.termd_handle().view(self.handle, view)?;
        self.meta.scrollback.offset = reply.offset;
        self.meta.scrollback.max = reply.max.max(reply.offset);
        self.meta.scrollback.at_bottom =
            self.meta.scrollback.offset == 0 && !self.meta.scrollback.viewing;
        self.inbox.push_control(WorkerControl::ViewReply {
            offset: reply.offset,
            max: reply.max,
        });
        Ok(reply)
    }

    pub fn repaint(&self) -> Result<(), Error> {
        self.shared
            .counters
            .repaints_sent
            .fetch_add(1, Ordering::Relaxed);
        self.hub.termd_handle().repaint(self.handle)
    }

    pub fn kill(&self) -> Result<(), Error> {
        self.hub.termd_handle().kill(&self.id)
    }

    // ── Non-blocking UI dispatchers ──────────────────────────────────────────

    fn accepts_input(&self) -> bool {
        self.is_live() && self.meta.role != Role::Watch
    }

    pub fn send_key(&self, key: Key) {
        if !self.accepts_input() {
            return;
        }
        self.hub.send_async(AsyncCmd::Key {
            handle: self.handle,
            id: self.id.clone(),
            key,
        });
    }

    pub fn send_paste(&self, text: String) {
        if !self.accepts_input() || text.is_empty() {
            return;
        }
        self.hub.send_async(AsyncCmd::Paste {
            handle: self.handle,
            id: self.id.clone(),
            text,
        });
    }

    pub fn send_mouse(&self, mouse: Mouse) {
        if !self.accepts_input() {
            return;
        }
        self.hub.send_async(AsyncCmd::Mouse {
            handle: self.handle,
            id: self.id.clone(),
            mouse,
        });
    }

    pub fn send_resize(&self, cols: u16, rows: u16) {
        self.send_resize_inner(cols, rows, false, TakeOptions::default());
    }

    pub fn send_take_and_resize(&self, cols: u16, rows: u16) {
        self.send_take_and_resize_with(cols, rows, TakeOptions::default());
    }

    /// Queue a non-blocking `take` with explicit protocol 1.9/1.10 [`TakeOptions`] (e.g.
    /// `if_vacant: true, transient: true, size: Some((cols, rows))`) followed by a resize when
    /// `opts.size` is `None`. Never resizes if `take` is refused or returns a non-`Own` role.
    pub fn send_take_and_resize_with(&self, cols: u16, rows: u16, opts: TakeOptions) {
        self.send_resize_inner(cols, rows, true, opts);
    }

    fn send_resize_inner(&self, cols: u16, rows: u16, take_first: bool, take_opts: TakeOptions) {
        if self.is_awaiting_unsuspend_state()
            && (self.is_live() || self.is_pending_live())
            && self.role() != Role::Watch
        {
            if take_first {
                // Never blindly steal ownership before post-unsuspend `EVENT state` reveals the
                // current owner; emit a refusal so the host snaps any preview box back.
                {
                    let mut guard = self.shared.published.locked();
                    guard.pending_take_refusals.push(TakeRefusal {
                        code: code::BUSY.to_owned(),
                        message: "panel is refreshing after show; retry".to_owned(),
                        owner: None,
                    });
                }
                self.shared.has_news.store(true, Ordering::Release);
                (self.hub.wake_fn())();
            } else {
                self.inbox.push_control(WorkerControl::DeferredResize {
                    cols,
                    rows,
                    take_first: false,
                });
            }
            return;
        }
        if !self.accepts_input() {
            return;
        }
        self.shared
            .flags
            .resize_asked
            .store(true, Ordering::Release);
        self.hub.send_async(AsyncCmd::Resize {
            handle: self.handle,
            id: self.id.clone(),
            cols,
            rows,
            take_first,
            take_opts,
            shared: Arc::clone(&self.shared),
            wake: self.hub.wake_fn(),
        });
    }

    pub fn send_view(&self, view: View) {
        if !self.is_live() {
            return;
        }
        self.hub.send_async(AsyncCmd::View {
            handle: self.handle,
            id: self.id.clone(),
            view,
            inbox: Arc::clone(&self.inbox),
        });
    }

    /// Dispatch already-quantized whole scroll detents (`lines > 0` scrolls up / older, `lines < 0`
    /// scrolls down / newer) against this session's current [`Modes`]:
    /// - Alt-screen or mouse-tracking TUIs receive up to `max_wheel_clicks` SGR wheel button
    ///   presses at `(col, row)` with `mods`.
    /// - Primary-screen shells receive `View::Delta(lines)`.
    ///
    /// Returns `true` when at least one wire command was queued.
    pub fn send_scroll_steps(
        &self,
        lines: i64,
        col: f64,
        row: f64,
        mods: Vec<String>,
        max_wheel_clicks: u32,
    ) -> bool {
        let modes = self.modes();
        match crate::scroll::plan_scroll_dispatch(&modes, lines, max_wheel_clicks) {
            None => false,
            Some(crate::scroll::ScrollDispatch::MouseWheel { button, clicks }) => {
                for _ in 0..clicks {
                    self.send_mouse(Mouse {
                        handle: self.handle,
                        action: termd_client::MouseAction::Press,
                        button,
                        col,
                        row,
                        mods: mods.clone(),
                    });
                }
                true
            }
            Some(crate::scroll::ScrollDispatch::ViewDelta(delta)) => {
                self.send_view(View::Delta(delta));
                true
            }
        }
    }

    pub fn send_release(&self, restore: Option<(u16, u16)>) {
        if self.meta.closed || self.meta.conn_state.is_ended() {
            return;
        }
        self.shared
            .flags
            .caller_lease
            .store(false, Ordering::Release);
        self.inbox
            .push_control(WorkerControl::ClearOwnershipOnRelease);
        self.hub.send_async(AsyncCmd::Release {
            handle: self.handle,
            id: self.id.clone(),
            restore,
            inbox: Arc::clone(&self.inbox),
        });
    }

    pub fn send_viewport(&self, cols: u16, rows: u16) {
        if !self.is_live() {
            return;
        }
        self.hub.send_async(AsyncCmd::Viewport {
            handle: self.handle,
            id: self.id.clone(),
            cols,
            rows,
        });
    }

    pub fn send_input(&self, bytes: Vec<u8>) {
        if !self.accepts_input() || bytes.is_empty() {
            return;
        }
        self.hub.send_async(AsyncCmd::Input {
            handle: self.handle,
            id: self.id.clone(),
            bytes,
        });
    }
}
