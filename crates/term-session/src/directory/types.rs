//! Public snapshot/request types and small internal coordination types for [`TerminalDirectory`].

use std::collections::BTreeMap;

use termd_client::{CaptureReply, Error, Target, TermInfo, TerminalsFollow};

#[cfg(doc)]
use super::TerminalDirectory;
use crate::hub::SessionHub;
use crate::session::TerminalSession;

/// What one namespace holds, as far as the directory knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NsState {
    /// Watched, and the first connection attempt has not finished.
    Connecting,
    /// Connected and following: the namespace's terminals, sorted by id (possibly none).
    Live(Vec<TermInfo>),
    /// Not connected, and why. Holds no terminals: a down namespace's are unknown.
    Down(String),
}

/// An immutable view of every watched namespace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Rises by one with every published change.
    pub version: u64,
    pub namespaces: BTreeMap<Target, NsState>,
}

/// Names one [`TerminalDirectory::spawn`], [`TerminalDirectory::attach`] or
/// [`TerminalDirectory::capture`] request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(pub u64);

/// A finished spawn or attach.
pub struct Done {
    pub ticket: Ticket,
    pub target: Target,
    pub result: Result<TerminalSession, String>,
}

/// A finished kill or stop: `Ok` once termd accepted it (the list changes when termd reports
/// the terminals closed), `Err` with why it refused.
pub struct Acked {
    pub ticket: Ticket,
    pub target: Target,
    pub result: Result<(), String>,
}

/// A finished capture.
pub struct Captured {
    pub ticket: Ticket,
    pub target: Target,
    pub result: Result<CaptureReply, String>,
}

/// Refreshes in flight for one namespace: calls during one cause at most one more.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Refresh {
    #[default]
    Idle,
    Running,
    Again,
}

/// Identifies one live connection (`conn`) within one watched place lifecycle (`generation`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PlaceConn {
    pub(super) generation: u64,
    pub(super) conn: u64,
}

/// Connection attempt state captured atomically before a controller dials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AttemptStart {
    pub(super) attempt: u64,
    pub(super) start_wanted: bool,
    pub(super) as_of: u64,
}

/// A refresh's replacement `terminals_follow` stream and its pre-RPC sequence watermark, handed
/// from the refresh thread to the namespace controller when the old feed ends.
pub(super) struct RefreshHandoff {
    pub(super) follow: TerminalsFollow,
    pub(super) as_of: u64,
}

/// One scheduled namespace refresh pass dispatched onto a worker thread.
pub(super) struct RefreshTask {
    pub(super) key: Target,
    pub(super) hub: SessionHub,
    pub(super) place_conn: PlaceConn,
    pub(super) as_of: u64,
}

/// How a connection attempt failed.
pub(super) enum Failure {
    Error(Error),
    /// `g3d-termd --daemon` exited 0 but its socket is not there yet (a systemd user service can
    /// return before binding). The socket's appearance is the next attempt's cue, and that
    /// attempt keeps the start request. A non-zero exit (another starter holding the namespace
    /// lock included: it exits 1) is an [`Failure::Error`] at once.
    StartPending,
}

pub(super) fn label(target: &Target) -> String {
    match target {
        Target::Namespace(ns) | Target::NamespaceIn { ns, .. } => ns.clone(),
        Target::Socket(path) => path.display().to_string(),
        Target::BusStream { host, ns, .. } => format!("{host}/{ns}"),
    }
}
