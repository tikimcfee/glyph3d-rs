//! The terminal directory: the one owner of an app's `g3d-termd` connections.
//!
//! g3d-termd owns terminals. A [`TerminalDirectory`] holds one [`SessionHub`] per namespace
//! ([`Target`]: local, test directory, or remote through the bus's `stream.sock`) and publishes
//! what each namespace holds as an immutable [`Snapshot`]:
//!
//! - Each namespace's list comes from one `terminals_follow` subscription: its snapshot replaces
//!   the list and later events edit it in order. Every published change raises `version` by one.
//! - One controller thread per namespace connects, follows and reconnects; nothing else redials.
//!   It sleeps on a [`SocketWatcher`] over the socket it dials, and a remote namespace is also
//!   nudged when the bus reports its host (or the bus itself) up, or its host serves it again.
//!   One whose reconnect finds a different daemon instance dials that one at once.
//! - Connecting, following, attaching and spawning run on directory threads. Results come back
//!   through the snapshot or [`TerminalDirectory::take_done`], after the app's `wake`.
//! - [`TerminalDirectory::refresh`] asks each live namespace for a fresh follow snapshot (termd's
//!   feed carries no title changes); it replaces the list through the same ordered path.
//! - Dropping the directory closes its connections and wakes its threads; it waits on nothing
//!   remote. A dial already under way ends on its own handshake bound and drops what it got.

mod controller;
mod handle;
mod jobs;
mod namespace_list;
mod shared;
mod types;

#[cfg(test)]
mod generation_tests;
#[cfg(test)]
mod release_tests;
#[cfg(test)]
mod request_tests;
#[cfg(test)]
mod verify_directory;

pub use handle::TerminalDirectory;
pub use types::{Acked, Captured, Done, NsState, Snapshot, Ticket};

#[cfg(doc)]
use crate::fs_watch::SocketWatcher;
#[cfg(doc)]
use crate::hub::SessionHub;
#[cfg(doc)]
use termd_client::Target;

#[cfg(test)]
use crate::hub::HubOptions;
#[cfg(test)]
use namespace_list::{Edit, NamespaceList};
#[cfg(test)]
use shared::{Place, Shared, State};
#[cfg(test)]
use termd_client::{Target, TermInfo};
