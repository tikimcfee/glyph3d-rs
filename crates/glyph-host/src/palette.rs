//! Live command palette (`Mod+K` / `Mod+Space`): a native `glyph-ui` overlay with grouped
//! browsing (`Recent` + categorized sections), multi-tier fuzzy ranking, native pixel-smooth
//! scrolling ([`glyph_ui::scroll::ScrollState`]), move-only hover, and freeform command execution
//! (`run <cmd>`, `> <cmd>`, `repo <path>`).
//!
//! It also serves as the compact terminal rename prompt ([`CommandPalette::open_rename`]): the
//! query is the new label and `Enter` returns [`PaletteOutcome::Rename`].

mod catalog;
mod controller;
mod input;
mod resolve;

#[cfg(test)]
mod tests;

pub use self::catalog::*;
pub use self::controller::*;
