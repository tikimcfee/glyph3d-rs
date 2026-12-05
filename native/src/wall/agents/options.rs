//! What the wall's agent feeds run and how ([`WallAgentsOptions`]), and the termd
//! metadata the wall hands in per live terminal ([`LiveTerminalMeta`]).

use std::time::Duration;

use agent_feed::{AgentCli, HostFilter};

use super::{FLEET_INITIAL_BACKOFF, FLEET_MAX_BACKOFF, VIEW_READ_TIMEOUT};
#[cfg(test)]
use super::{MUTATION_ACTION_TIMEOUT, MUTATION_TERM_GRACE};

/// Options controlling how [`WallAgents`](super::WallAgents) locates `agent` and filters its background feed.
#[derive(Clone, Debug)]
pub struct WallAgentsOptions {
    /// How to invoke rmuxai's `agent` CLI (`PATH`, `~/.local/bin/agent`, or explicit binary +
    /// `--backend-config` session directory overrides).
    pub cli: AgentCli,
    /// Which hosts to include in the projected fleet snapshot and message stream
    /// (from `launch_config.toml`'s `agent_hosts`; defaults to [`HostFilter::All`]).
    pub host_filter: HostFilter,
    /// Initial fallback reconnect / failed-read retry delay while active.
    pub initial_backoff: Duration,
    /// Upper cap on exponential fallback reconnect / failed-read retry backoff while active.
    pub max_backoff: Duration,
    /// Timeout for a single `agent manage view` subprocess (defaults to [`VIEW_READ_TIMEOUT`]).
    pub view_read_timeout: Duration,
    /// Safety ceiling for mutating `agent` actions (defaults to [`MUTATION_ACTION_TIMEOUT`]).
    #[cfg(test)]
    pub mutation_timeout: Duration,
    /// SIGTERM-before-SIGKILL grace period for interrupted mutations (defaults to [`MUTATION_TERM_GRACE`]).
    #[cfg(test)]
    pub mutation_term_grace: Duration,
    /// Test-only delay injected after a read thread pushes its `*Done` message and calls
    /// `cvar.notify_one()`, right before returning from the thread closure, so regression tests
    /// can deterministically force the worker to wake while `handle.is_finished()` is still false.
    #[cfg(test)]
    pub post_read_notify_delay: Duration,
}

impl Default for WallAgentsOptions {
    fn default() -> Self {
        Self {
            cli: AgentCli::discover(),
            host_filter: HostFilter::All,
            initial_backoff: FLEET_INITIAL_BACKOFF,
            max_backoff: FLEET_MAX_BACKOFF,
            view_read_timeout: VIEW_READ_TIMEOUT,
            #[cfg(test)]
            mutation_timeout: MUTATION_ACTION_TIMEOUT,
            #[cfg(test)]
            mutation_term_grace: MUTATION_TERM_GRACE,
            #[cfg(test)]
            post_read_notify_delay: Duration::ZERO,
        }
    }
}

/// Live per-terminal metadata sampled from [`term_session::Sessions`] on the window thread.
///
/// Enriches `wall.termd()` (and stands in for it until `DaemonEvent::Status` is surfaced in
/// `term_session::News`), providing `OSC 7` `pwd` for directory-based session pairing plus
/// primary-screen `(scrollback_rows, view, cursor_row)` for write-time jump anchors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveTerminalMeta {
    pub scrollback_rows: u64,
    pub view: u64,
    pub cursor_row: u32,
    pub alt_screen: bool,
    pub pwd: String,
    pub title: String,
}
