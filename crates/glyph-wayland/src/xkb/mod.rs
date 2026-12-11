//! XKB v1 keymap producer for the nested Wayland server (no `libxkbcommon`).
//!
//! A typed layout table (evdev code -> keysyms) is the single source of truth: it emits the
//! `xkb_keymap` text clients compile ([`text::keymap_bytes`]), and answers "which character does
//! this key produce" through [`Tracker::text`]. Adapted from Makepad's `libs/xkb_keymap` (MIT,
//! see the crate's `NOTICE`).
pub mod layout;
pub mod text;
pub mod tracker;

pub use layout::{by_name, Layout, Level, DE, DVORAK, FR, GB, US};
pub use tracker::{ModState, Tracker};

/// Modifier masks as clients see them in `wl_keyboard.modifiers` (real modifier indices).
pub mod mods {
    /// Shift.
    pub const SHIFT: u32 = 1 << 0;
    /// Caps Lock.
    pub const LOCK: u32 = 1 << 1;
    /// Control.
    pub const CONTROL: u32 = 1 << 2;
    /// Alt.
    pub const MOD1: u32 = 1 << 3;
    /// Num Lock.
    pub const MOD2: u32 = 1 << 4;
    /// Super.
    pub const MOD4: u32 = 1 << 6;
    /// AltGr (Level3).
    pub const MOD5: u32 = 1 << 7;
}

#[cfg(test)]
mod tests;
