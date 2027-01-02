//! Host input to Wayland: W3C key codes and mouse buttons to Linux evdev codes, and cursor shapes back to the host's cursor.

use super::*;

/// Linux `BTN_LEFT`.
pub const BTN_LEFT: u32 = 0x110;
/// Linux `BTN_RIGHT`.
pub const BTN_RIGHT: u32 = 0x111;
/// Linux `BTN_MIDDLE`.
pub const BTN_MIDDLE: u32 = 0x112;
/// Linux `BTN_SIDE` (browser back).
pub const BTN_SIDE: u32 = 0x113;
/// Linux `BTN_EXTRA` (browser forward).
pub const BTN_EXTRA: u32 = 0x114;

/// Map a W3C `KeyboardEvent.code` (as winit names it, `Super*` included) to a Linux evdev
/// keycode (`input-event-codes.h`; XKB adds 8 on the server side): the canonical table,
/// [`glyph_media::keymap::w3c_code_to_evdev`].
#[must_use]
pub fn w3c_code_to_evdev(code: &str) -> Option<u32> {
    glyph_media::keymap::w3c_code_to_evdev(code)
}

/// Map a pointer button to its Linux `BTN_*` code (winit's back/forward arrive as `Other(8|9)`).
#[must_use]
pub fn mouse_button_to_linux(button: MouseButton) -> Option<u32> {
    match button {
        MouseButton::Left => Some(BTN_LEFT),
        MouseButton::Right => Some(BTN_RIGHT),
        MouseButton::Middle => Some(BTN_MIDDLE),
        MouseButton::Other(8) => Some(BTN_SIDE),
        MouseButton::Other(9) => Some(BTN_EXTRA),
        MouseButton::Other(_) => None,
    }
}

/// Map a [`glyph_port::CursorShape`] (all 34 CSS / `wp_cursor_shape_device_v1` names) to winit's
/// [`winit::window::CursorIcon`].
#[must_use]
pub const fn cursor_shape_to_winit(shape: glyph_port::CursorShape) -> winit::window::CursorIcon {
    use glyph_port::CursorShape as S;
    use winit::window::CursorIcon as C;
    match shape {
        S::Default => C::Default,
        S::ContextMenu => C::ContextMenu,
        S::Help => C::Help,
        S::Pointer => C::Pointer,
        S::Progress => C::Progress,
        S::Wait => C::Wait,
        S::Cell => C::Cell,
        S::Crosshair => C::Crosshair,
        S::Text => C::Text,
        S::VerticalText => C::VerticalText,
        S::Alias => C::Alias,
        S::Copy => C::Copy,
        S::Move => C::Move,
        S::NoDrop => C::NoDrop,
        S::NotAllowed => C::NotAllowed,
        S::Grab => C::Grab,
        S::Grabbing => C::Grabbing,
        S::EResize => C::EResize,
        S::NResize => C::NResize,
        S::NeResize => C::NeResize,
        S::NwResize => C::NwResize,
        S::SResize => C::SResize,
        S::SeResize => C::SeResize,
        S::SwResize => C::SwResize,
        S::WResize => C::WResize,
        S::EwResize => C::EwResize,
        S::NsResize => C::NsResize,
        S::NeswResize => C::NeswResize,
        S::NwseResize => C::NwseResize,
        S::ColResize => C::ColResize,
        S::RowResize => C::RowResize,
        S::AllScroll => C::AllScroll,
        S::ZoomIn => C::ZoomIn,
        S::ZoomOut => C::ZoomOut,
    }
}

/// Map a `wp_cursor_shape_device_v1` shape (`1..=34`) to the host window's cursor; unknown
/// values fall back to the default arrow.
#[cfg(test)]
#[must_use]
pub const fn wayland_cursor_shape_to_winit(shape: u32) -> winit::window::CursorIcon {
    cursor_shape_to_winit(glyph_port::CursorShape::from_wayland_shape(shape))
}
