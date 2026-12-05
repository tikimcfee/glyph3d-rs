//! Agent session event model and beat types, read from rmuxai's `agent` event stream.

pub mod agent_cli;
pub mod events;
#[doc(hidden)]
pub mod test_stream;
pub mod types;

#[cfg(test)]
mod tests;

pub use agent_cli::AgentCli;
pub use events::{AgentSession, HarnessKind, SessionInfo};
pub use types::{DiffHunkRecord, FileActionRecord, TranscriptEvent, TranscriptEventKind};

/// A session read and its file revisions built: what an Agent Carrel shows.
pub type LoadedSession = std::sync::Arc<(AgentSession, crate::revision::RevisionEngine)>;

/// Read one session through `agent transcript` and build its revisions.
pub fn load_session(agent: &AgentCli, session: &str) -> Result<LoadedSession, String> {
    let session = agent.transcript(session)?;
    let engine = crate::revision::RevisionEngine::for_session(&session);
    Ok(std::sync::Arc::new((session, engine)))
}
