//! Agent session event model and beat types, read from rmuxai's `agent` event stream.

pub mod events;
#[doc(hidden)]
pub mod test_stream;
pub mod types;

#[cfg(test)]
mod tests;

pub use events::{AgentSession, HarnessKind, SessionInfo};
pub use types::{DiffHunkRecord, FileActionRecord, TranscriptEvent, TranscriptEventKind};

/// A session read and its file revisions built: what an Agent Carrel shows.
pub type LoadedSession = std::sync::Arc<(AgentSession, crate::revision::RevisionEngine)>;
