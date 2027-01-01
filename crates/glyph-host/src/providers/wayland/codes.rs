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

/// Map a `wp_cursor_shape_device_v1` shape (`1..=34`) to the host window's cursor; unknown
/// values fall back to the default arrow.
#[must_use]
pub fn wayland_cursor_shape_to_winit(shape: u32) -> winit::window::CursorIcon {
    use winit::window::CursorIcon as C;
    match shape {
        2 => C::ContextMenu,
        3 => C::Help,
        4 => C::Pointer,
        5 => C::Progress,
        6 => C::Wait,
        7 => C::Cell,
        8 => C::Crosshair,
        9 => C::Text,
        10 => C::VerticalText,
        11 => C::Alias,
        12 => C::Copy,
        13 => C::Move,
        14 => C::NoDrop,
        15 => C::NotAllowed,
        16 => C::Grab,
        17 => C::Grabbing,
        18 => C::EResize,
        19 => C::NResize,
        20 => C::NeResize,
        21 => C::NwResize,
        22 => C::SResize,
        23 => C::SeResize,
        24 => C::SwResize,
        25 => C::WResize,
        26 => C::EwResize,
        27 => C::NsResize,
        28 => C::NeswResize,
        29 => C::NwseResize,
        30 => C::ColResize,
        31 => C::RowResize,
        32 => C::AllScroll,
        33 => C::ZoomIn,
        34 => C::ZoomOut,
        _ => C::Default,
    }
}
