//! Platform-unified `Super`/`⌘` (or `Ctrl+Alt`) WM keymap, winit key/button conversion, and
//! ray-plane pointer router with HUD-first hit-testing and guaranteed `PointerLeave` handoff.

mod commands;
mod hit_test;
mod keyboard;
mod remote_modifiers;
mod router;

#[cfg(test)]
mod tests;

pub use self::commands::*;
pub(crate) use self::hit_test::resolve_hit;
pub use self::hit_test::*;
pub(crate) use self::keyboard::typed_text;
pub use self::keyboard::*;
pub use self::remote_modifiers::RemoteModifiers;
pub use self::router::*;

#[cfg(test)]
use self::commands::MAX_PITCH_RAD;
