//! Ownership state and sole ownership-recovery controller on [`SessionWorker`].

use super::SessionWorker;
use crate::conn::PanelConnState;
use crate::session::async_io::AsyncCmd;
use crate::session::types::{CachedLease, TakeRefusal};
use local_sock::sync::Locked;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use termd_client::{
    code, OwnerInfo, Role, StateEvent, StateReason, TakeOptions, WelcomeExt, WriterInfo,
};

/// Ownership answers that arrived out of band, applied after the events queued before them.
#[derive(Default)]
pub(super) struct Refusals {
    pub(super) released: bool,
    pub(super) recall: bool,
    pub(super) reclaim: bool,
}

/// Current role/owner/writer metadata plus cached lease / durable-ownership recovery state.
pub(super) struct OwnershipState {
    pub(super) role: Role,
    pub(super) owner: Option<OwnerInfo>,
    pub(super) writer: Option<WriterInfo>,
    pub(super) transient_own: bool,
    pub(super) last_transient_lease: Option<CachedLease>,
    pub(super) was_durable_owner: bool,
    pub(super) recall_sent_for_conn: bool,
    pub(super) reclaim_sent_for_conn: bool,
}

impl OwnershipState {
    pub(super) fn new(
        role: Role,
        transient_own: bool,
        last_transient_lease: Option<CachedLease>,
        was_durable_owner: bool,
    ) -> Self {
        Self {
            role,
            owner: None,
            writer: None,
            transient_own,
            last_transient_lease,
            was_durable_owner,
            recall_sent_for_conn: false,
            reclaim_sent_for_conn: false,
        }
    }

    pub(super) fn clear_on_end(&mut self) {
        self.owner = None;
        self.writer = None;
        // Reset point (6): `no_terminal` / `EVENT closed` / disconnect clears ownership recovery.
        self.last_transient_lease = None;
        self.was_durable_owner = false;
        self.transient_own = false;
    }

    pub(super) fn reset_on_reconnecting(&mut self) {
        self.recall_sent_for_conn = false;
        self.reclaim_sent_for_conn = false;
        self.owner = None;
        self.writer = None;
    }

    pub(super) fn invalidate_stale_lease(&mut self, gen: u64) -> bool {
        if gen > 0
            && self
                .last_transient_lease
                .as_ref()
                .is_some_and(|l| l.generation != gen)
        {
            self.last_transient_lease = None;
            self.transient_own = false;
            return true;
        }
        false
    }

    pub(super) fn clear_lease_on_hide(&mut self) -> bool {
        if self.last_transient_lease.take().is_some() {
            self.transient_own = false;
            return true;
        }
        false
    }
}

impl SessionWorker {
    /// Ownership recovery, one `EVENT state` at a time: what to remember so a lease or a durable
    /// ownership lost with the connection can be asked for again (see [`Self::recover_ownership`]).
    pub(super) fn track_lease(&mut self, state: &StateEvent) {
        // Reset point (4): generation mismatch clears any stale lease.
        if state.generation > 0
            && self
                .ownership
                .last_transient_lease
                .as_ref()
                .is_some_and(|l| l.generation != state.generation)
        {
            self.ownership.last_transient_lease = None;
        }

        match (state.you.role, state.you.transient) {
            (Role::Own, true) => {
                self.ownership.was_durable_owner = false;
                self.ownership.recall_sent_for_conn = false;
                // A lease the caller holds is its own to keep or let go:
                // never cached for a recall.
                if let Some(token) = state
                    .you
                    .lease
                    .as_ref()
                    .filter(|_| !self.shared.flags.caller_lease.load(Ordering::Acquire))
                {
                    self.ownership.last_transient_lease = Some(CachedLease {
                        generation: state.generation,
                        lease: token.clone(),
                        size: (state.cols > 0 && state.rows > 0)
                            .then_some((state.cols, state.rows)),
                    });
                }
            }
            (Role::Own, false) => {
                // Reset point (1): durable Own clears transient lease.
                self.ownership.last_transient_lease = None;
                self.ownership.was_durable_owner = true;
                self.ownership.reclaim_sent_for_conn = false;
            }
            (Role::Watch, _) => {
                // Reset point (1): Watch clears both transient and durable flags.
                self.ownership.last_transient_lease = None;
                self.ownership.was_durable_owner = false;
            }
            (Role::Attach, _) => {
                if self.link.saw_state_this_conn {
                    // Reset point (2): live preemption while connected (or while
                    // suspended -> unsuspended) by another conn clears both flags.
                    if state
                        .owner
                        .as_ref()
                        .is_some_and(|o| o.conn != state.you.conn)
                    {
                        self.ownership.last_transient_lease = None;
                        self.ownership.was_durable_owner = false;
                    }
                    if matches!(
                        state.reason,
                        Some(StateReason::Release | StateReason::Upgrade)
                    ) {
                        self.ownership.last_transient_lease = None;
                        if state.reason == Some(StateReason::Release) {
                            self.ownership.was_durable_owner = false;
                        }
                    }
                } else {
                    // First `EVENT state` on a fresh/reconnected connection:
                    // - For durable owner: if another device took while offline,
                    //   clear `was_durable_owner` and never steal.
                    if state.owner.is_some() {
                        self.ownership.was_durable_owner = false;
                    }
                    // - For transient lease: keep `last_transient_lease` even if
                    //   `prior_owner` was reinstated on EOF, UNLESS `!visible`
                    //   on wake (reset point 7).
                    if !self.visible() {
                        self.ownership.last_transient_lease = None;
                    }
                }
            }
        }
    }

    /// Reset points (3) and (5): a release or a refused take ends recovery, after any
    /// `EVENT state` that was still queued when it ran.
    pub(super) fn apply_refusals(&mut self, refusals: &Refusals) {
        if refusals.released {
            // Reset point (3): explicit release clears transient recall and durable reclaim even
            // if a pre-release `EVENT state` was still queued in `inbox` when release ran.
            if self.ownership.last_transient_lease.take().is_some()
                || self.ownership.was_durable_owner
                || self.ownership.transient_own
            {
                self.ownership.was_durable_owner = false;
                self.ownership.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        }
        if refusals.recall {
            // Reset point (5): any take(recall) refusal clears cached lease immediately.
            if self.ownership.last_transient_lease.take().is_some() || self.ownership.transient_own
            {
                self.ownership.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        }
        if refusals.reclaim && self.ownership.was_durable_owner {
            self.ownership.was_durable_owner = false;
            self.meta_dirty = true;
            self.coalescer.mark_dirty();
        }
    }

    /// The sole ownership-recovery controller. Runs only once `Live`, with an `EVENT state` from
    /// this connection, no unsuspend pending and every queued event applied.
    pub(super) fn recover_ownership(&mut self) {
        let PanelConnState::Live { generation, .. } = self.link.conn_state else {
            return;
        };
        if self.inbox.has_queued_items() || self.link.awaiting_unsuspend_state {
            return;
        }
        self.flush_deferred_resize();
        if !self.visible() {
            if self.ownership.clear_lease_on_hide() {
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        } else if self.ownership.role == Role::Attach && self.link.saw_state_this_conn {
            if let Some(lease) = self.ownership.last_transient_lease.clone() {
                if !self.ownership.recall_sent_for_conn {
                    self.recall_lease(lease, generation);
                }
            } else if self.ownership.was_durable_owner && !self.ownership.reclaim_sent_for_conn {
                self.reclaim_durable();
            }
        }
    }

    /// Sends the resize asked for while an unsuspend was pending, using the role and owner that
    /// came with it: never silently dropped.
    fn flush_deferred_resize(&mut self) {
        if !self.visible() || self.meta.closed || self.meta.exit_info.is_some() {
            return;
        }
        if let Some((cols, rows, take_first)) = self.link.deferred_unsuspend_resize.take() {
            if self.ownership.role == Role::Own || take_first {
                self.shared
                    .flags
                    .resize_asked
                    .store(true, Ordering::Release);
                if let Some(hub) = self.hub_weak.upgrade() {
                    hub.send_async(AsyncCmd::Resize {
                        handle: self.handle,
                        id: self.session_id.clone(),
                        cols,
                        rows,
                        take_first,
                        take_opts: TakeOptions::default(),
                        shared: Arc::clone(&self.shared),
                        wake: hub.wake_fn(),
                    });
                }
            } else {
                // Demoted while hidden: push a refusal so the host snaps the
                // preview box back and offers ownership confirmation cleanly.
                {
                    let mut guard = self.shared.published.locked();
                    guard.pending_take_refusals.push(TakeRefusal {
                        code: code::NOT_OWNER.to_owned(),
                        message: "only the owner resizes; use take".to_owned(),
                        owner: self.ownership.owner.clone(),
                    });
                }
                self.shared.has_news.store(true, Ordering::Release);
                (self.wake)();
            }
        }
    }

    fn recall_lease(&mut self, lease: CachedLease, generation: u64) {
        if generation > 0 && lease.generation == generation {
            self.ownership.recall_sent_for_conn = true;
            if let Some(hub) = self.hub_weak.upgrade() {
                if hub.termd_handle().welcome().has_feature("lease_recall") {
                    hub.send_async(AsyncCmd::Take {
                        handle: self.handle,
                        id: self.session_id.clone(),
                        opts: TakeOptions {
                            size: lease.size,
                            if_vacant: true,
                            transient: true,
                            lease: Some(lease.lease),
                            recall: true,
                        },
                        silent_refusal: true,
                        reclaim_durable: false,
                        shared: Arc::clone(&self.shared),
                        inbox: Arc::clone(&self.inbox),
                        wake: hub.wake_fn(),
                    });
                } else {
                    self.ownership.last_transient_lease = None;
                    self.meta_dirty = true;
                    self.coalescer.mark_dirty();
                }
            }
        } else {
            self.ownership.last_transient_lease = None;
            self.meta_dirty = true;
            self.coalescer.mark_dirty();
        }
    }

    fn reclaim_durable(&mut self) {
        if self.ownership.owner.is_none() {
            self.ownership.reclaim_sent_for_conn = true;
            if let Some(hub) = self.hub_weak.upgrade() {
                hub.send_async(AsyncCmd::Take {
                    handle: self.handle,
                    id: self.session_id.clone(),
                    opts: TakeOptions {
                        size: None,
                        if_vacant: true,
                        transient: false,
                        lease: None,
                        recall: false,
                    },
                    silent_refusal: true,
                    reclaim_durable: true,
                    shared: Arc::clone(&self.shared),
                    inbox: Arc::clone(&self.inbox),
                    wake: hub.wake_fn(),
                });
            }
        } else {
            self.ownership.was_durable_owner = false;
            self.meta_dirty = true;
            self.coalescer.mark_dirty();
        }
    }
}
