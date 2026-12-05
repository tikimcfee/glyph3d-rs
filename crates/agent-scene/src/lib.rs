//! Agent Carrel and 3D spatial scene subsystem:
//! - [`agent_transcript`]: rmuxai transcript event model and beat types (`events`, `types`).
//! - [`revision`]: $R(n)$ multi-edit file revision engine and patch algebra.
//! - [`spatial_scene`]: Bevy ECS 3D spatial scene graph (carrels, decks, workdesk, alignments).

pub mod agent_transcript;
pub mod revision;
pub mod spatial_scene;
