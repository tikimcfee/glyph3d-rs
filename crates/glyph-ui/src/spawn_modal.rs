//! Native zero-`egui` modal dialog for spawning local/remote fleet agents and remote shells.
//!
//! Emits a pure GPU-ready [`UiDrawList`](crate::draw::UiDrawList) following Stage's calm
//! `ui-soft` visual language: soft scrim backdrop, opaque rounded modal card, `Agent | Shell`
//! segmented tabs, host selection pills, **Harness → Model (chips + free-text input) → Effort**
//! (or optional `Auto (--pick)` task-kind picker), focused text inputs with carets, side-by-side
//! local `Trust workspace` + `Skip permissions` toggles (or remote host notice), inline error
//! banner, and deterministic hit boxes for `glyph-host`.

mod agent;
mod layout;
mod model;
mod painter;
mod sections;

#[cfg(test)]
mod tests;

pub use layout::build_spawn_modal;
pub use model::{
    SpawnField, SpawnHarnessChoice, SpawnHostChoice, SpawnModalModel, SpawnMode, SpawnModelChoice,
    DEFAULT_EFFORT_LEVELS, DEFAULT_PICK_KINDS,
};
