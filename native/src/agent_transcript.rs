//! Agent sessions, read from rmuxai's `agent` CLI and staged as an Agent Carrel.
//!
//! rmuxai is the one reader of agent transcripts (Claude Code, agy, Kimi
//! Code); this renderer reads only what its `agent` CLI prints, and nothing
//! here opens a harness's transcript or scans a harness's directories.
//! - [`agent_cli`]: runs `agent sessions --json` (the session list) and
//!   `agent transcript <session>` (one session's events).
//! - [`events`]: the event stream (rmuxai's `docs/EVENTS.md`) folded into an
//!   [`AgentSession`]: events in stream order, updates applied in place.
//! - [`types`]: beats, one per event (`AgentSession::linearize_events`).
//! - [`staging`]: beats and file revisions staged as glyph records.
//!
//! The first three are UI-free: the terminal launcher, the F7 session
//! browser and any other view call the same functions. They and
//! [`load_session`] are `agent-scene`'s, [`staging`] is `glyph-engine`'s; this
//! module re-exports them beside [`agent_cli_from_launch_config`], which reads
//! the launch config only this crate knows.

use std::path::PathBuf;

use crate::launch_config::LaunchConfig;

pub use agent_scene::agent_transcript::*;
pub use glyph_engine::staging;
pub use glyph_engine::staging::{stage_agent_session, stage_agent_session_with_options};

/// The `agent` a launch config names (else `agent` on PATH), with its
/// session directories, if it sets any, written into an rmuxai app
/// config in the temp dir, named by its content's hash so two
/// renderers with different configs never share one.
pub fn agent_cli_from_launch_config(cfg: &LaunchConfig) -> Result<AgentCli, String> {
    let mut cli = AgentCli::new(
        cfg.agent_binary
            .clone()
            .unwrap_or_else(|| PathBuf::from("agent")),
    );
    let mut dirs = serde_json::Map::new();
    for (key, dir) in [
        ("claude_projects_dir", &cfg.claude_projects_dir),
        ("agy_brain_dir", &cfg.agy_brain_dir),
        ("kimi_sessions_dir", &cfg.kimi_sessions_dir),
    ] {
        if let Some(dir) = dir {
            // As written: rmuxai expands a leading `~` itself.
            dirs.insert(
                key.to_string(),
                serde_json::Value::String(dir.to_string_lossy().into_owned()),
            );
        }
    }
    if dirs.is_empty() {
        return Ok(cli);
    }
    let json = serde_json::to_string_pretty(&serde_json::Value::Object(dirs))
        .expect("a JSON map serializes");
    let hash = json.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    });
    let path = std::env::temp_dir().join(format!("glyph3d-rmuxai-{hash:016x}.json"));
    std::fs::write(&path, json).map_err(|e| {
        format!(
            "could not write the agent CLI's app config {}: {e}",
            path.display()
        )
    })?;
    cli.app_config = Some(path);
    Ok(cli)
}
