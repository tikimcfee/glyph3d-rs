//! The raw test client lives in `crate::linux::test_client` (shared with the `test-client`
//! feature's [`crate::test_client::ShmClient`]).
pub(super) use crate::linux::test_client::{find_iface, Client, Ev};
