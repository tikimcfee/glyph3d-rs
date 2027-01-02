//! macOS input capture helpers:
//!
//! 1. One-shot startup removal of winit's three default `NSMenu` key equivalents (`Cmd+H`,
//!    `Cmd+Opt+H`, `Cmd+Q`), leaving the clickable macOS menu bar intact while letting Stage's
//!    normal keybind & capture-yield routing own `QuitStage` (`Cmd+Q`) and `HideStage` (`Cmd+H`)
//!    with zero mutable OS state to restore.
//! 2. `NSApplication::hide:` backing `HostKeyCommand::HideStage`.
//! 3. A zero-permission local `NSEvent::addLocalMonitorForEventsMatchingMask(FlagsChanged)` monitor
//!    that detects `CapsLock` toggles (`keyCode == 0x39`), which `winit 0.30.13`'s
//!    `WinitView::update_modifiers` omits.
//! 4. Opt-in `CGEventTap` (`desk.macos_event_tap`, off by default, requires Accessibility
//!    permission) active strictly while input capture is in effect so macOS-intercepted keys
//!    (`Ctrl+Arrows`, `Cmd+Space`, `Cmd+Shift+3/4/5`, system F-keys) reach the remote desktop
//!    through `StageApp::on_key_parts` while `Cmd+Tab` stays with macOS.
//!
//! **Single-delivery invariant:** Every key intercepted by the tap returns `NULL` from the
//! `CGEventTap` callback (preventing WindowServer, Dock, Spotlight, and winit's `NSView` from
//! seeing it) and forwards once via `EventLoopProxy`; every other key returns the unmodified
//! `CGEventRef` and is never sent via `EventLoopProxy`. [`EventTapState::taken_keys`] pairs every
//! swallowed `KeyDown` with its repeats and matching `KeyUp` even if modifiers change before
//! key-up, so no physical key is ever delivered twice or split across both paths.
//!
//! All non-macOS targets compile clean no-op stubs while keeping every pure filter and state
//! machine cross-platform and unit-tested everywhere.

#[cfg(any(target_os = "macos", test))]
use std::collections::HashSet;

use glyph_port::Modifiers;
use winit::event::ElementState;
use winit::event_loop::EventLoopProxy;
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

use crate::app::HostUserEvent;
use crate::input::KeyParts;
#[cfg(any(target_os = "macos", test))]
use crate::keybinds::{is_modifier_keycode, KeyChord};

/// macOS `HIToolbox` virtual keycode (`kVK_CapsLock`) reported in `NSEvent::keyCode()`.
#[cfg(any(target_os = "macos", test))]
pub(crate) const MACOS_VK_CAPS_LOCK: u16 = 0x39;

/// Whether an `NSMenuItem` action selector belongs to winit's three default macOS menu shortcuts
/// whose key equivalents Stage strips once at startup so captured streams receive them.
#[cfg(any(target_os = "macos", test))]
#[must_use]
pub(crate) fn should_strip_menu_selector(selector: &str) -> bool {
    matches!(selector, "hide:" | "hideOtherApplications:" | "terminate:")
}

/// Pure edge-detector for macOS `FlagsChanged` `CapsLock` transitions.
///
/// macOS delivers one `FlagsChanged` event per physical toggle of `CapsLock` (when the lock LED
/// changes state), never a separate physical key-up, and may also emit `FlagsChanged` for other
/// modifiers while `CapsLock` stays active. Returning `true` only when `key_code == 0x39` and the
/// lock bit actually flipped prevents duplicate events when pressing Shift/Ctrl under Caps Lock.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CapsLockTracker {
    last_active: Option<bool>,
}

#[cfg(any(target_os = "macos", test))]
impl CapsLockTracker {
    /// Observe one macOS `FlagsChanged` event. Returns `true` when it represents a genuine
    /// `CapsLock` toggle that should emit a synthetic `CapsLock` press+release tap.
    #[must_use]
    pub(crate) fn on_flags_changed(&mut self, key_code: u16, caps_active: bool) -> bool {
        if key_code != MACOS_VK_CAPS_LOCK {
            return false;
        }
        let changed = self.last_active != Some(caps_active);
        self.last_active = Some(caps_active);
        changed
    }

    /// Forget the last observed `CapsLock` state (called when Stage regains OS focus so a toggle
    /// made while another app was active cannot cause the next real press in Stage to be dropped).
    pub(crate) fn reset(&mut self) {
        self.last_active = None;
    }
}

/// Owned handle to the macOS local `NSEvent` `FlagsChanged` monitor for `CapsLock`.
/// Automatically calls `NSEvent::removeMonitor:` on drop (no-op on non-macOS).
#[derive(Default)]
pub(crate) struct MacosCapsLockMonitor {
    #[cfg(target_os = "macos")]
    monitor: Option<objc2::rc::Retained<objc2::runtime::AnyObject>>,
    #[cfg(any(target_os = "macos", test))]
    tracker: std::rc::Rc<std::cell::Cell<CapsLockTracker>>,
}

impl MacosCapsLockMonitor {
    /// Install the zero-permission local `FlagsChanged` monitor on macOS, forwarding genuine
    /// `CapsLock` toggles to `proxy` as [`HostUserEvent::MacosCapsLock`].
    #[must_use]
    pub(crate) fn install(proxy: EventLoopProxy<HostUserEvent>) -> Self {
        #[cfg(target_os = "macos")]
        {
            use std::cell::Cell;
            use std::ptr::NonNull;
            use std::rc::Rc;

            use block2::RcBlock;
            use objc2_app_kit::{NSEvent, NSEventMask, NSEventModifierFlags};

            let tracker = Rc::new(Cell::new(CapsLockTracker::default()));
            let tracker_for_block = Rc::clone(&tracker);
            let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
                // SAFETY: AppKit passes a valid non-null `NSEvent` pointer to the monitor block.
                let ev = unsafe { event.as_ref() };
                let mut state = tracker_for_block.get();
                let caps_active = ev.modifierFlags().contains(NSEventModifierFlags::CapsLock);
                if state.on_flags_changed(ev.keyCode(), caps_active) {
                    let _ = proxy.send_event(HostUserEvent::MacosCapsLock);
                }
                tracker_for_block.set(state);
                event.as_ptr()
            });
            // SAFETY: Installed on the main thread during `on_resumed`; the block returns the
            // unmodified non-null `event` pointer unchanged.
            let monitor = unsafe {
                NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                    NSEventMask::FlagsChanged,
                    &block,
                )
            };
            Self { monitor, tracker }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = proxy;
            Self::default()
        }
    }

    /// Forget cached `CapsLock` state when Stage regains OS focus so a toggle performed while
    /// another application was focused never suppresses the next real toggle inside Stage.
    pub(crate) fn reset(&self) {
        #[cfg(any(target_os = "macos", test))]
        {
            let mut state = self.tracker.get();
            state.reset();
            self.tracker.set(state);
        }
    }

    /// Drive the monitor's shared [`CapsLockTracker`] directly in headless tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn observe_flags_changed_for_test(&self, key_code: u16, caps_active: bool) -> bool {
        let mut state = self.tracker.get();
        let fired = state.on_flags_changed(key_code, caps_active);
        self.tracker.set(state);
        fired
    }

    /// Remove the installed monitor explicitly (also invoked on [`Drop`]).
    pub(crate) fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(monitor) = self.monitor.take() {
            // SAFETY: `monitor` was returned by `addLocalMonitorForEventsMatchingMask:handler:`.
            unsafe {
                objc2_app_kit::NSEvent::removeMonitor(&monitor);
            }
        }
    }
}

impl Drop for MacosCapsLockMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Strip key equivalents (`Cmd+H`, `Cmd+Opt+H`, `Cmd+Q`) from winit's default macOS `NSMenu`
/// items once at startup so the clickable menu bar stays intact while Stage's normal keybind &
/// capture routing owns those chords. Returns the number of menu items stripped.
pub(crate) fn strip_macos_menu_equivalents() -> usize {
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu};
        use objc2_foundation::ns_string;

        fn strip_menu(menu: &NSMenu, depth: usize) -> usize {
            if depth > 4 {
                return 0;
            }
            let mut stripped = 0;
            let count = menu.numberOfItems();
            for i in 0..count {
                let Some(item) = menu.itemAtIndex(i) else {
                    continue;
                };
                if let Some(sel) = item.action() {
                    if should_strip_menu_selector(sel.name().to_str().unwrap_or("")) {
                        item.setKeyEquivalent(ns_string!(""));
                        item.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());
                        stripped += 1;
                    }
                }
                if let Some(sub) = item.submenu() {
                    stripped += strip_menu(&sub, depth + 1);
                }
            }
            stripped
        }

        let Some(mtm) = MainThreadMarker::new() else {
            return 0;
        };
        let app = NSApplication::sharedApplication(mtm);
        let Some(menu) = app.mainMenu() else {
            return 0;
        };
        strip_menu(&menu, 0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

/// Key event intercepted by the opt-in macOS `CGEventTap` and forwarded through
/// `StageApp::on_key_parts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TapKeyEvent {
    pub(crate) code: KeyCode,
    pub(crate) mods: Modifiers,
    pub(crate) pressed: bool,
    pub(crate) repeat: bool,
}

/// Decision returned by [`EventTapState`] for one `CGEventTap` callback invocation.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TapAction {
    /// Leave the OS event untouched (return `event` non-null; never send via `EventLoopProxy`).
    PassThrough,
    /// Swallow the OS event (return `NULL`) and forward once through `StageApp::on_key_parts`.
    TakeAndForward(TapKeyEvent),
    /// Release chord matched: disable the tap inside the callback, swallow the event (`NULL`),
    /// and notify Stage to release capture and swallow trailing key-ups.
    ReleaseCapture { code: KeyCode },
    /// macOS disabled the tap (`TapDisabledByTimeout` / `TapDisabledByUserInput`): leave disabled,
    /// pass the event through, and notify Stage to end capture with a notice.
    DisabledByOs,
}

/// Whether a `CGEvent`'s `kCGEventTargetUnixProcessID` (`target_pid`) may be inspected by Stage
/// (`own_pid`).
///
/// `0` means WindowServer has not stamped a target PID (unknown): treat as ours. Any other
/// non-matching PID belongs to another application and must pass through untouched so other apps'
/// shortcuts are never intercepted during a focus switch or main-thread stall.
#[cfg(any(target_os = "macos", test))]
#[must_use]
pub(crate) const fn is_tap_target_pid(target_pid: i64, own_pid: u32) -> bool {
    target_pid == 0 || target_pid == own_pid as i64
}

/// Pure classifier deciding whether the macOS `CGEventTap` should intercept `(code, mods)`.
///
/// Takes ONLY chords macOS WindowServer / Dock / Spotlight / `screencapture` intercepts before
/// Stage's `NSView` would see them; everything else (normal typing, `WASD`, `Space`, `Cmd+K`,
/// `Cmd+Q`, `Cmd+H`, `Cmd+Enter`, `Cmd+Tab` / `Cmd+Shift+Tab`, modifiers, `Cmd+Opt+Escape`,
/// `Ctrl+Cmd+Q`) returns `false` and passes through untouched so no key is ever delivered twice.
#[cfg(any(target_os = "macos", test))]
#[must_use]
pub(crate) fn should_tap_take_key(code: KeyCode, mods: Modifiers) -> bool {
    if is_modifier_keycode(code) || matches!(code, KeyCode::CapsLock | KeyCode::Fn) {
        return false;
    }
    // `Cmd+Tab` / `Cmd+Shift+Tab` always stays with macOS.
    if code == KeyCode::Tab && mods.super_key && !mods.ctrl && !mods.alt {
        return false;
    }
    // Never attempt to intercept Force Quit (`Cmd+Opt+Esc`) or Lock Screen (`Ctrl+Cmd+Q`).
    if (code == KeyCode::Escape && mods.super_key && mods.alt)
        || (code == KeyCode::KeyQ && mods.super_key && mods.ctrl)
    {
        return false;
    }
    match code {
        // Mission Control & Spaces (`Ctrl+Arrows`, including `Shift`/`Alt` variants; `Cmd+Arrows`
        // already reach Stage without a tap).
        KeyCode::ArrowUp | KeyCode::ArrowDown | KeyCode::ArrowLeft | KeyCode::ArrowRight => {
            mods.ctrl && !mods.super_key
        }
        // Mission Control "Switch to Desktop 1..=9" (`Ctrl+1..=9`).
        KeyCode::Digit1
        | KeyCode::Digit2
        | KeyCode::Digit3
        | KeyCode::Digit4
        | KeyCode::Digit5
        | KeyCode::Digit6
        | KeyCode::Digit7
        | KeyCode::Digit8
        | KeyCode::Digit9 => {
            // Screenshots: `Cmd+Shift+3/4/5/6` (and `Ctrl+Cmd+Shift+3/4/5/6` to clipboard).
            let screenshot = mods.super_key
                && mods.shift
                && !mods.alt
                && matches!(
                    code,
                    KeyCode::Digit3 | KeyCode::Digit4 | KeyCode::Digit5 | KeyCode::Digit6
                );
            let switch_space = mods.ctrl && !mods.super_key && !mods.alt && !mods.shift;
            screenshot || switch_space
        }
        // Spotlight (`Cmd+Space`, `Cmd+Opt+Space`) and Input Source switching (`Ctrl+Space`,
        // `Ctrl+Opt+Space`). Plain/Shift/Alt `Space` passes straight through to winit.
        KeyCode::Space => {
            (mods.super_key && !mods.ctrl && !mods.shift)
                || (mods.ctrl && !mods.super_key && !mods.shift)
        }
        // macOS "Move focus to next window" (`Cmd+`` / `Cmd+Shift+``).
        KeyCode::Backquote => mods.super_key && !mods.ctrl && !mods.alt,
        // macOS system-bound function keys:
        // - Mission Control / Launchpad / Show Desktop / Dashboard (`F3`, `F4`, `F9`..=`F12`)
        // - Full Keyboard Access (`Ctrl+F1`..=`Ctrl+F8`)
        // - VoiceOver & Accessibility Shortcuts (`Cmd+F5`, `Cmd+Opt+F5`).
        KeyCode::F3 | KeyCode::F4 | KeyCode::F9 | KeyCode::F10 | KeyCode::F11 | KeyCode::F12 => {
            !mods.super_key && !mods.alt
        }
        KeyCode::F1 | KeyCode::F2 | KeyCode::F6 | KeyCode::F7 | KeyCode::F8 => {
            mods.ctrl && !mods.super_key
        }
        KeyCode::F5 => {
            (mods.ctrl && !mods.super_key) || (mods.super_key && !mods.ctrl && !mods.shift)
        }
        _ => false,
    }
}

/// Map a macOS `HIToolbox` virtual keycode (`kVK_*`, matching `winit 0.30.13`'s
/// `scancode_to_physicalkey`) to a [`KeyCode`] for keys the tap may inspect (release chords and
/// system shortcuts).
#[cfg(any(target_os = "macos", test))]
#[must_use]
pub(crate) const fn macos_keycode_to_winit(scancode: u16) -> Option<KeyCode> {
    Some(match scancode {
        0x00 => KeyCode::KeyA,
        0x01 => KeyCode::KeyS,
        0x02 => KeyCode::KeyD,
        0x03 => KeyCode::KeyF,
        0x04 => KeyCode::KeyH,
        0x05 => KeyCode::KeyG,
        0x06 => KeyCode::KeyZ,
        0x07 => KeyCode::KeyX,
        0x08 => KeyCode::KeyC,
        0x09 => KeyCode::KeyV,
        0x0b => KeyCode::KeyB,
        0x0c => KeyCode::KeyQ,
        0x0d => KeyCode::KeyW,
        0x0e => KeyCode::KeyE,
        0x0f => KeyCode::KeyR,
        0x10 => KeyCode::KeyY,
        0x11 => KeyCode::KeyT,
        0x12 => KeyCode::Digit1,
        0x13 => KeyCode::Digit2,
        0x14 => KeyCode::Digit3,
        0x15 => KeyCode::Digit4,
        0x16 => KeyCode::Digit6,
        0x17 => KeyCode::Digit5,
        0x18 => KeyCode::Equal,
        0x19 => KeyCode::Digit9,
        0x1a => KeyCode::Digit7,
        0x1b => KeyCode::Minus,
        0x1c => KeyCode::Digit8,
        0x1d => KeyCode::Digit0,
        0x1e => KeyCode::BracketRight,
        0x1f => KeyCode::KeyO,
        0x20 => KeyCode::KeyU,
        0x21 => KeyCode::BracketLeft,
        0x22 => KeyCode::KeyI,
        0x23 => KeyCode::KeyP,
        0x24 => KeyCode::Enter,
        0x25 => KeyCode::KeyL,
        0x26 => KeyCode::KeyJ,
        0x27 => KeyCode::Quote,
        0x28 => KeyCode::KeyK,
        0x29 => KeyCode::Semicolon,
        0x2a => KeyCode::Backslash,
        0x2b => KeyCode::Comma,
        0x2c => KeyCode::Slash,
        0x2d => KeyCode::KeyN,
        0x2e => KeyCode::KeyM,
        0x2f => KeyCode::Period,
        0x30 => KeyCode::Tab,
        0x31 => KeyCode::Space,
        0x32 => KeyCode::Backquote,
        0x33 => KeyCode::Backspace,
        0x35 => KeyCode::Escape,
        0x36 => KeyCode::SuperRight,
        0x37 => KeyCode::SuperLeft,
        0x38 => KeyCode::ShiftLeft,
        0x39 => KeyCode::CapsLock,
        0x3a => KeyCode::AltLeft,
        0x3b => KeyCode::ControlLeft,
        0x3c => KeyCode::ShiftRight,
        0x3d => KeyCode::AltRight,
        0x3e => KeyCode::ControlRight,
        0x3f => KeyCode::Fn,
        0x40 => KeyCode::F17,
        0x41 => KeyCode::NumpadDecimal,
        0x43 => KeyCode::NumpadMultiply,
        0x45 => KeyCode::NumpadAdd,
        0x47 => KeyCode::NumLock,
        0x4b => KeyCode::NumpadDivide,
        0x4c => KeyCode::NumpadEnter,
        0x4e => KeyCode::NumpadSubtract,
        0x4f => KeyCode::F18,
        0x50 => KeyCode::F19,
        0x51 => KeyCode::NumpadEqual,
        0x52 => KeyCode::Numpad0,
        0x53 => KeyCode::Numpad1,
        0x54 => KeyCode::Numpad2,
        0x55 => KeyCode::Numpad3,
        0x56 => KeyCode::Numpad4,
        0x57 => KeyCode::Numpad5,
        0x58 => KeyCode::Numpad6,
        0x59 => KeyCode::Numpad7,
        0x5a => KeyCode::F20,
        0x5b => KeyCode::Numpad8,
        0x5c => KeyCode::Numpad9,
        0x60 => KeyCode::F5,
        0x61 => KeyCode::F6,
        0x62 => KeyCode::F7,
        0x63 => KeyCode::F3,
        0x64 => KeyCode::F8,
        0x65 => KeyCode::F9,
        0x67 => KeyCode::F11,
        0x69 => KeyCode::F13,
        0x6a => KeyCode::F16,
        0x6b => KeyCode::F14,
        0x6d => KeyCode::F10,
        0x6f => KeyCode::F12,
        0x71 => KeyCode::F15,
        0x72 => KeyCode::Insert,
        0x73 => KeyCode::Home,
        0x74 => KeyCode::PageUp,
        0x75 => KeyCode::Delete,
        0x76 => KeyCode::F4,
        0x77 => KeyCode::End,
        0x78 => KeyCode::F2,
        0x79 => KeyCode::PageDown,
        0x7a => KeyCode::F1,
        0x7b => KeyCode::ArrowLeft,
        0x7c => KeyCode::ArrowRight,
        0x7d => KeyCode::ArrowDown,
        0x7e => KeyCode::ArrowUp,
        _ => return None,
    })
}

/// Convert a [`TapKeyEvent`] into [`KeyParts`] suitable for `StageApp::on_key_parts`.
#[must_use]
pub(crate) fn tap_key_to_key_parts(ev: TapKeyEvent) -> KeyParts {
    let logical_key = match ev.code {
        KeyCode::ArrowLeft => Key::Named(NamedKey::ArrowLeft),
        KeyCode::ArrowRight => Key::Named(NamedKey::ArrowRight),
        KeyCode::ArrowUp => Key::Named(NamedKey::ArrowUp),
        KeyCode::ArrowDown => Key::Named(NamedKey::ArrowDown),
        KeyCode::Space => Key::Named(NamedKey::Space),
        KeyCode::Backspace => Key::Named(NamedKey::Backspace),
        KeyCode::Delete => Key::Named(NamedKey::Delete),
        KeyCode::Enter | KeyCode::NumpadEnter => Key::Named(NamedKey::Enter),
        KeyCode::Escape => Key::Named(NamedKey::Escape),
        KeyCode::Tab => Key::Named(NamedKey::Tab),
        KeyCode::Home => Key::Named(NamedKey::Home),
        KeyCode::End => Key::Named(NamedKey::End),
        KeyCode::PageUp => Key::Named(NamedKey::PageUp),
        KeyCode::PageDown => Key::Named(NamedKey::PageDown),
        KeyCode::Insert => Key::Named(NamedKey::Insert),
        KeyCode::F1 => Key::Named(NamedKey::F1),
        KeyCode::F2 => Key::Named(NamedKey::F2),
        KeyCode::F3 => Key::Named(NamedKey::F3),
        KeyCode::F4 => Key::Named(NamedKey::F4),
        KeyCode::F5 => Key::Named(NamedKey::F5),
        KeyCode::F6 => Key::Named(NamedKey::F6),
        KeyCode::F7 => Key::Named(NamedKey::F7),
        KeyCode::F8 => Key::Named(NamedKey::F8),
        KeyCode::F9 => Key::Named(NamedKey::F9),
        KeyCode::F10 => Key::Named(NamedKey::F10),
        KeyCode::F11 => Key::Named(NamedKey::F11),
        KeyCode::F12 => Key::Named(NamedKey::F12),
        KeyCode::F13 => Key::Named(NamedKey::F13),
        KeyCode::F14 => Key::Named(NamedKey::F14),
        KeyCode::F15 => Key::Named(NamedKey::F15),
        KeyCode::F16 => Key::Named(NamedKey::F16),
        KeyCode::F17 => Key::Named(NamedKey::F17),
        KeyCode::F18 => Key::Named(NamedKey::F18),
        KeyCode::F19 => Key::Named(NamedKey::F19),
        KeyCode::F20 => Key::Named(NamedKey::F20),
        KeyCode::Digit0 => Key::Character("0".into()),
        KeyCode::Digit1 => Key::Character("1".into()),
        KeyCode::Digit2 => Key::Character("2".into()),
        KeyCode::Digit3 => Key::Character("3".into()),
        KeyCode::Digit4 => Key::Character("4".into()),
        KeyCode::Digit5 => Key::Character("5".into()),
        KeyCode::Digit6 => Key::Character("6".into()),
        KeyCode::Digit7 => Key::Character("7".into()),
        KeyCode::Digit8 => Key::Character("8".into()),
        KeyCode::Digit9 => Key::Character("9".into()),
        KeyCode::Backquote => Key::Character("`".into()),
        _ => Key::Unidentified(winit::keyboard::NativeKey::Unidentified),
    };
    KeyParts {
        physical_key: PhysicalKey::Code(ev.code),
        logical_key,
        text: None,
        state: if ev.pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        },
        repeat: ev.repeat,
    }
}

/// Pure per-tap key-lifecycle state machine shared by the macOS `CGEventTap` callback and Linux
/// unit tests.
///
/// Tracks which physical keys were swallowed on `KeyDown` so their repeats and matching `KeyUp`
/// stay on the tap path even if modifiers are released before the key itself, and handles the
/// capture release chord and macOS tap-disable notifications inside the callback's own path.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug)]
pub(crate) struct EventTapState {
    release_chord: KeyChord,
    taken_keys: HashSet<KeyCode>,
    disabled: bool,
}

#[cfg(any(target_os = "macos", test))]
impl EventTapState {
    #[must_use]
    pub(crate) fn new(release_chord: KeyChord) -> Self {
        Self {
            release_chord,
            taken_keys: HashSet::new(),
            disabled: false,
        }
    }

    /// Observe `kCGEventTapDisabledByTimeout` / `kCGEventTapDisabledByUserInput`.
    #[must_use]
    pub(crate) fn on_tap_disabled(&mut self) -> TapAction {
        if self.disabled {
            return TapAction::PassThrough;
        }
        self.disabled = true;
        self.taken_keys.clear();
        TapAction::DisabledByOs
    }

    /// Observe one `KeyDown` or `KeyUp` event in the `CGEventTap` callback.
    #[must_use]
    pub(crate) fn on_key(
        &mut self,
        code: KeyCode,
        mods: Modifiers,
        pressed: bool,
        repeat: bool,
    ) -> TapAction {
        if self.disabled {
            return TapAction::PassThrough;
        }
        if pressed && !repeat {
            if self.release_chord.matches(code, mods) {
                self.disabled = true;
                self.taken_keys.clear();
                return TapAction::ReleaseCapture { code };
            }
            if should_tap_take_key(code, mods) {
                self.taken_keys.insert(code);
                return TapAction::TakeAndForward(TapKeyEvent {
                    code,
                    mods,
                    pressed: true,
                    repeat: false,
                });
            }
            return TapAction::PassThrough;
        }
        if pressed && repeat {
            if self.taken_keys.contains(&code) {
                return TapAction::TakeAndForward(TapKeyEvent {
                    code,
                    mods,
                    pressed: true,
                    repeat: true,
                });
            }
            return TapAction::PassThrough;
        }
        if self.taken_keys.remove(&code) {
            return TapAction::TakeAndForward(TapKeyEvent {
                code,
                mods,
                pressed: false,
                repeat: false,
            });
        }
        TapAction::PassThrough
    }
}

#[cfg(target_os = "macos")]
mod ax_ffi {
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub(super) static kAXTrustedCheckOptionPrompt: Option<&'static CFString>;
        pub(super) fn AXIsProcessTrusted() -> u8;
        pub(super) fn AXIsProcessTrustedWithOptions(
            options: Option<&CFDictionary<CFString, CFBoolean>>,
        ) -> u8;
    }
}

/// Non-prompting check for macOS Accessibility trust (`AXIsProcessTrusted()`).
#[cfg_attr(
    test,
    expect(
        dead_code,
        reason = "unit tests use test_accessibility_trusted instead of OS TCC"
    )
)]
#[must_use]
pub(crate) fn is_accessibility_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `AXIsProcessTrusted` is a pure C ABI query returning `Boolean` (`0` or non-zero).
        unsafe { ax_ffi::AXIsProcessTrusted() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Ask macOS once for Accessibility permission via `AXIsProcessTrustedWithOptions` with
/// `kAXTrustedCheckOptionPrompt = true`. Called strictly when the user enables
/// `desk.macos_event_tap` in Settings / live config after boot, never at startup or on capture.
#[cfg(target_os = "macos")]
#[cfg_attr(
    test,
    expect(
        dead_code,
        reason = "unit tests never trigger OS macOS Accessibility prompts"
    )
)]
#[must_use]
pub(crate) fn request_accessibility_permission() -> bool {
    use objc2_core_foundation::{kCFBooleanTrue, CFBoolean, CFDictionary, CFString};

    let (Some(key), Some(val)) = (
        // SAFETY: Static CoreFoundation constant exported by ApplicationServices.
        unsafe { ax_ffi::kAXTrustedCheckOptionPrompt },
        // SAFETY: Static CoreFoundation constant exported by CoreFoundation.
        unsafe { kCFBooleanTrue },
    ) else {
        return is_accessibility_trusted();
    };
    let dict = CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[val]);
    // SAFETY: `dict` is a valid retained `CFDictionary` for the duration of the call.
    unsafe { ax_ffi::AXIsProcessTrustedWithOptions(Some(&dict)) != 0 }
}

#[cfg(all(target_os = "macos", not(test)))]
fn modifiers_from_cg_flags(flags: objc2_core_graphics::CGEventFlags) -> Modifiers {
    use objc2_core_graphics::CGEventFlags;
    Modifiers {
        shift: flags.contains(CGEventFlags::MaskShift),
        ctrl: flags.contains(CGEventFlags::MaskControl),
        alt: flags.contains(CGEventFlags::MaskAlternate),
        super_key: flags.contains(CGEventFlags::MaskCommand),
    }
}

#[cfg(all(target_os = "macos", not(test)))]
struct TapCallbackCtx {
    state: EventTapState,
    own_pid: u32,
    proxy: EventLoopProxy<HostUserEvent>,
    port: Option<objc2_core_foundation::CFRetained<objc2_core_foundation::CFMachPort>>,
}

#[cfg(all(target_os = "macos", not(test)))]
unsafe extern "C-unwind" fn event_tap_callback(
    _proxy: objc2_core_graphics::CGEventTapProxy,
    event_type: objc2_core_graphics::CGEventType,
    event: std::ptr::NonNull<objc2_core_graphics::CGEvent>,
    user_info: *mut core::ffi::c_void,
) -> *mut objc2_core_graphics::CGEvent {
    use objc2_core_graphics::{CGEvent, CGEventField, CGEventType};

    let fallback = event.as_ptr();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if user_info.is_null() {
            return fallback;
        }
        // SAFETY: `user_info` was allocated via `Box::into_raw` on the dedicated tap thread,
        // runs strictly on that thread's `CFRunLoop`, and is only reclaimed on the same thread
        // after `CFRunLoop::run()` exits and both the run-loop source and Mach port are detached
        // and invalidated.
        let ctx = unsafe { &mut *(user_info as *mut TapCallbackCtx) };
        match event_type {
            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
                if ctx.state.on_tap_disabled() == TapAction::DisabledByOs {
                    let _ = ctx
                        .proxy
                        .send_event(HostUserEvent::MacosTapDisabledByTimeout);
                    if let Some(rl) = objc2_core_foundation::CFRunLoop::current() {
                        rl.stop();
                    }
                }
                fallback
            }
            CGEventType::KeyDown | CGEventType::KeyUp => {
                // SAFETY: CoreGraphics passes a valid `CGEvent` pointer for the callback duration.
                let ev_ref = unsafe { event.as_ref() };
                let target_pid = CGEvent::integer_value_field(
                    Some(ev_ref),
                    CGEventField::EventTargetUnixProcessID,
                );
                if !is_tap_target_pid(target_pid, ctx.own_pid) {
                    return fallback;
                }
                let raw_code =
                    CGEvent::integer_value_field(Some(ev_ref), CGEventField::KeyboardEventKeycode);
                let Ok(scancode) = u16::try_from(raw_code) else {
                    return fallback;
                };
                let Some(code) = macos_keycode_to_winit(scancode) else {
                    return fallback;
                };
                let mods = modifiers_from_cg_flags(CGEvent::flags(Some(ev_ref)));
                let pressed = event_type == CGEventType::KeyDown;
                let repeat = pressed
                    && CGEvent::integer_value_field(
                        Some(ev_ref),
                        CGEventField::KeyboardEventAutorepeat,
                    ) != 0;
                match ctx.state.on_key(code, mods, pressed, repeat) {
                    TapAction::PassThrough | TapAction::DisabledByOs => fallback,
                    TapAction::TakeAndForward(tap_ev) => {
                        let _ = ctx.proxy.send_event(HostUserEvent::MacosTapKey(tap_ev));
                        std::ptr::null_mut()
                    }
                    TapAction::ReleaseCapture { code } => {
                        if let Some(port) = ctx.port.as_ref() {
                            CGEvent::tap_enable(port, false);
                        }
                        let _ = ctx
                            .proxy
                            .send_event(HostUserEvent::MacosTapReleaseCapture { code });
                        if let Some(rl) = objc2_core_foundation::CFRunLoop::current() {
                            rl.stop();
                        }
                        std::ptr::null_mut()
                    }
                }
            }
            _ => fallback,
        }
    }))
    .unwrap_or(fallback)
}

#[cfg(all(target_os = "macos", not(test)))]
unsafe extern "C-unwind" fn stop_source_perform(_info: *mut core::ffi::c_void) {
    if let Some(rl) = objc2_core_foundation::CFRunLoop::current() {
        rl.stop();
    }
}

/// Cross-thread handle letting the main thread wake and stop the dedicated tap `CFRunLoop`
/// thread cleanly without timers, sleeps, or startup races (`CFRunLoopSource::signal` latches
/// even if invoked before `CFRunLoop::run()` enters its wait).
#[cfg(all(target_os = "macos", not(test)))]
struct SendTapStopHandle {
    run_loop: std::ptr::NonNull<objc2_core_foundation::CFRunLoop>,
    stop_source: std::ptr::NonNull<objc2_core_foundation::CFRunLoopSource>,
}

// SAFETY: `CFRunLoopSourceSignal`, `CFRunLoopWakeUp`, and `CFRelease` are documented by Apple
// CoreFoundation as thread-safe; no non-thread-safe operation is ever invoked through this handle.
#[cfg(all(target_os = "macos", not(test)))]
unsafe impl Send for SendTapStopHandle {}

#[cfg(all(target_os = "macos", not(test)))]
impl SendTapStopHandle {
    fn signal_stop(&self) {
        // SAFETY: Both CoreFoundation objects are retained for the lifetime of `self`; signaling
        // an invalidated source or waking an exited run loop is a documented safe no-op.
        unsafe {
            self.stop_source.as_ref().signal();
            self.run_loop.as_ref().wake_up();
        }
    }
}

#[cfg(all(target_os = "macos", not(test)))]
impl Drop for SendTapStopHandle {
    fn drop(&mut self) {
        // SAFETY: Reconstructs the `CFRetained` handles converted with `CFRetained::into_raw`
        // when constructing `Self`, releasing both refcounts via thread-safe `CFRelease`.
        unsafe {
            drop(objc2_core_foundation::CFRetained::from_raw(
                self.stop_source,
            ));
            drop(objc2_core_foundation::CFRetained::from_raw(self.run_loop));
        }
    }
}

#[cfg(all(target_os = "macos", not(test)))]
struct ActiveEventTap {
    stop_handle: SendTapStopHandle,
    join: Option<std::thread::JoinHandle<()>>,
}

/// Test double recorded directly inside [`MacosEventTap::start`] and [`MacosEventTap::stop`]
/// so unit tests exercise the real seam (deleting `stop()` or `start()` breaks lifecycle tests)
/// without ever creating a live macOS `CGEventTap`.
#[cfg(test)]
#[derive(Default)]
struct TestEventTapState {
    starts: Vec<crate::keybinds::KeyChord>,
    stops: usize,
    should_fail: bool,
    running: bool,
}

/// Owned handle to the opt-in macOS `CGEventTap` (active strictly while `desk.macos_event_tap`
/// is enabled and desktop input capture is in effect). Runs on its own dedicated `CFRunLoop`
/// thread so the release chord still runs and tears down the tap when Stage's main thread is
/// stalled, while [`is_tap_target_pid`] passes through events targeted at other apps;
/// automatically disables, detaches, invalidates, and joins on [`Self::stop`] and [`Drop`].
/// No-op on non-macOS (records calls under `cfg(test)`).
#[derive(Default)]
pub(crate) struct MacosEventTap {
    #[cfg(all(target_os = "macos", not(test)))]
    active: Option<ActiveEventTap>,
    #[cfg(test)]
    test: TestEventTapState,
}

impl MacosEventTap {
    /// Install and enable a session-level `CGEventTap` on a dedicated `CFRunLoop` thread
    /// filtering `KeyDown` and `KeyUp` events according to [`EventTapState`].
    pub(crate) fn start(
        &mut self,
        proxy: Option<EventLoopProxy<HostUserEvent>>,
        release_chord: crate::keybinds::KeyChord,
    ) -> Result<(), String> {
        self.stop();
        #[cfg(test)]
        {
            let _ = proxy;
            self.test.starts.push(release_chord);
            if self.test.should_fail {
                return Err("test event tap start failure".to_owned());
            }
            self.test.running = true;
            Ok(())
        }
        #[cfg(all(target_os = "macos", not(test)))]
        {
            use objc2_core_foundation::{
                kCFRunLoopDefaultMode, CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource,
                CFRunLoopSourceContext,
            };
            use objc2_core_graphics::{
                CGEvent, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
                CGEventType,
            };

            let Some(proxy) = proxy else {
                return Err("event loop proxy unavailable".to_owned());
            };
            let own_pid = std::process::id();
            let (ready_tx, ready_rx) =
                std::sync::mpsc::sync_channel::<Result<SendTapStopHandle, String>>(1);

            let join = std::thread::Builder::new()
                .name("stage-macos-event-tap".to_owned())
                .spawn(move || {
                    let mask: CGEventMask =
                        (1u64 << CGEventType::KeyDown.0) | (1u64 << CGEventType::KeyUp.0);
                    let ctx = Box::new(TapCallbackCtx {
                        state: EventTapState::new(release_chord),
                        own_pid,
                        proxy,
                        port: None,
                    });
                    let ctx_ptr = Box::into_raw(ctx);

                    // SAFETY: `event_tap_callback` matches `CGEventTapCallBack` and `ctx_ptr`
                    // remains valid until this same thread detaches and invalidates the Mach port
                    // after `CFRunLoop::run()` returns.
                    let Some(port) = (unsafe {
                        CGEvent::tap_create(
                            CGEventTapLocation::SessionEventTap,
                            CGEventTapPlacement::HeadInsertEventTap,
                            CGEventTapOptions::Default,
                            mask,
                            Some(event_tap_callback),
                            ctx_ptr.cast(),
                        )
                    }) else {
                        // SAFETY: Tap creation failed; `ctx_ptr` was never registered with macOS.
                        drop(unsafe { Box::from_raw(ctx_ptr) });
                        let _ = ready_tx.send(Err(
                            "CGEventTapCreate returned null (Accessibility permission missing or denied)".to_owned(),
                        ));
                        return;
                    };

                    let Some(tap_source) = CFMachPort::new_run_loop_source(None, Some(&port), 0)
                    else {
                        port.invalidate();
                        drop(port);
                        // SAFETY: Port invalidated and never added to a run loop.
                        drop(unsafe { Box::from_raw(ctx_ptr) });
                        let _ = ready_tx.send(Err(
                            "CFMachPortCreateRunLoopSource returned null".to_owned(),
                        ));
                        return;
                    };

                    let mut stop_ctx = CFRunLoopSourceContext {
                        version: 0,
                        info: std::ptr::null_mut(),
                        retain: None,
                        release: None,
                        copyDescription: None,
                        equal: None,
                        hash: None,
                        schedule: None,
                        cancel: None,
                        perform: Some(stop_source_perform),
                    };
                    // SAFETY: `stop_ctx` is a valid version-0 `CFRunLoopSourceContext` with a
                    // static function pointer and null info.
                    let Some(stop_source) = (unsafe {
                        CFRunLoopSource::new(None, 0, &mut stop_ctx)
                    }) else {
                        tap_source.invalidate();
                        port.invalidate();
                        drop(tap_source);
                        drop(port);
                        // SAFETY: Port invalidated and never added to a run loop.
                        drop(unsafe { Box::from_raw(ctx_ptr) });
                        let _ = ready_tx.send(Err("CFRunLoopSourceCreate returned null".to_owned()));
                        return;
                    };

                    let Some(run_loop) = CFRunLoop::current() else {
                        stop_source.invalidate();
                        tap_source.invalidate();
                        port.invalidate();
                        drop(stop_source);
                        drop(tap_source);
                        drop(port);
                        // SAFETY: Port invalidated and never added to a run loop.
                        drop(unsafe { Box::from_raw(ctx_ptr) });
                        let _ = ready_tx.send(Err("CFRunLoopGetCurrent returned null".to_owned()));
                        return;
                    };

                    // Store a retained handle to the port BEFORE attaching to the run loop so the
                    // callback can immediately disable the tap when the release chord fires.
                    // SAFETY: Exclusive tap-thread access before `add_source`.
                    unsafe {
                        (*ctx_ptr).port = Some(port.clone());
                    }
                    // SAFETY: `kCFRunLoopDefaultMode` is a static CoreFoundation constant.
                    let default_mode = unsafe { kCFRunLoopDefaultMode };
                    run_loop.add_source(Some(&stop_source), default_mode);
                    run_loop.add_source(Some(&tap_source), default_mode);
                    CGEvent::tap_enable(&port, true);

                    let stop_handle = SendTapStopHandle {
                        run_loop: CFRetained::into_raw(run_loop.clone()),
                        stop_source: CFRetained::into_raw(stop_source.clone()),
                    };
                    if ready_tx.send(Ok(stop_handle)).is_ok() {
                        CFRunLoop::run();
                    }

                    CGEvent::tap_enable(&port, false);
                    run_loop.remove_source(Some(&tap_source), default_mode);
                    run_loop.remove_source(Some(&stop_source), default_mode);
                    tap_source.invalidate();
                    stop_source.invalidate();
                    port.invalidate();
                    drop(tap_source);
                    drop(stop_source);
                    // SAFETY: `CFRunLoop::run()` has returned and both the run-loop source and
                    // Mach port are detached and invalidated on this tap thread, so
                    // `event_tap_callback` can never be invoked again with `ctx_ptr`.
                    drop(unsafe { Box::from_raw(ctx_ptr) });
                    drop(port);
                })
                .map_err(|err| format!("spawn macOS event tap thread: {err}"))?;

            match ready_rx.recv() {
                Ok(Ok(stop_handle)) => {
                    self.active = Some(ActiveEventTap {
                        stop_handle,
                        join: Some(join),
                    });
                    Ok(())
                }
                Ok(Err(err)) => {
                    let _ = join.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = join.join();
                    Err("macOS event tap thread exited before signaling readiness".to_owned())
                }
            }
        }
        #[cfg(all(not(target_os = "macos"), not(test)))]
        {
            let _ = (proxy, release_chord);
            Ok(())
        }
    }

    /// Disable, detach, invalidate, and join the active `CGEventTap` thread, if any.
    pub(crate) fn stop(&mut self) {
        #[cfg(test)]
        {
            if self.test.running {
                self.test.running = false;
                self.test.stops += 1;
            }
        }
        #[cfg(all(target_os = "macos", not(test)))]
        if let Some(mut active) = self.active.take() {
            active.stop_handle.signal_stop();
            if let Some(join) = active.join.take() {
                let _ = join.join();
            }
            drop(active.stop_handle);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_running_for_test(&self) -> bool {
        self.test.running
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn starts_for_test(&self) -> &[crate::keybinds::KeyChord] {
        &self.test.starts
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn stops_for_test(&self) -> usize {
        self.test.stops
    }

    #[cfg(test)]
    pub(crate) fn set_should_fail_for_test(&mut self, fail: bool) {
        self.test.should_fail = fail;
    }
}

impl Drop for MacosEventTap {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Hide Stage via AppKit's `NSApplication::hide:` (backing `HostKeyCommand::HideStage` on macOS).
pub(crate) fn hide_macos_application() {
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::NSApplication;

        if let Some(mtm) = MainThreadMarker::new() {
            NSApplication::sharedApplication(mtm).hide(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_selector_filter_matches_only_winit_default_shortcuts() {
        assert!(should_strip_menu_selector("hide:"));
        assert!(should_strip_menu_selector("hideOtherApplications:"));
        assert!(should_strip_menu_selector("terminate:"));
        assert!(!should_strip_menu_selector("orderFrontStandardAboutPanel:"));
        assert!(!should_strip_menu_selector("unhideAllApplications:"));
        assert!(!should_strip_menu_selector("copy:"));
    }

    #[test]
    fn caps_lock_tracker_fires_once_per_toggle_and_ignores_other_modifiers() {
        let mut tracker = CapsLockTracker::default();
        // Other modifier keys never trigger even if CapsLock flag is set.
        assert!(!tracker.on_flags_changed(0x38, true));
        assert!(!tracker.on_flags_changed(0x3b, false));

        // First CapsLock toggle ON fires.
        assert!(tracker.on_flags_changed(MACOS_VK_CAPS_LOCK, true));
        // Duplicate FlagsChanged with same active bit does not double-fire.
        assert!(!tracker.on_flags_changed(MACOS_VK_CAPS_LOCK, true));
        // Shift pressed while CapsLock is active does not interfere.
        assert!(!tracker.on_flags_changed(0x38, true));
        // Toggle OFF fires once.
        assert!(tracker.on_flags_changed(MACOS_VK_CAPS_LOCK, false));
        assert!(!tracker.on_flags_changed(MACOS_VK_CAPS_LOCK, false));
        // Toggle ON again fires.
        assert!(tracker.on_flags_changed(MACOS_VK_CAPS_LOCK, true));
        // Reset (e.g. on Stage focus gain after an out-of-app toggle) forgets cached state so the
        // next toggle with the same bit still fires.
        tracker.reset();
        assert!(tracker.on_flags_changed(MACOS_VK_CAPS_LOCK, true));
    }

    fn mods(ctrl: bool, alt: bool, shift: bool, super_key: bool) -> Modifiers {
        Modifiers {
            ctrl,
            alt,
            shift,
            super_key,
        }
    }

    #[test]
    fn tap_filter_takes_only_macos_system_shortcuts_and_keeps_cmd_tab_and_normal_keys_local() {
        // System shortcuts macOS intercepts before Stage sees them -> TAKEN.
        for (label, code, m) in [
            (
                "Ctrl+ArrowLeft",
                KeyCode::ArrowLeft,
                mods(true, false, false, false),
            ),
            (
                "Ctrl+ArrowRight",
                KeyCode::ArrowRight,
                mods(true, false, false, false),
            ),
            (
                "Ctrl+ArrowUp",
                KeyCode::ArrowUp,
                mods(true, false, false, false),
            ),
            (
                "Ctrl+ArrowDown",
                KeyCode::ArrowDown,
                mods(true, false, false, false),
            ),
            (
                "Ctrl+Shift+ArrowUp",
                KeyCode::ArrowUp,
                mods(true, false, true, false),
            ),
            ("Ctrl+1", KeyCode::Digit1, mods(true, false, false, false)),
            ("Ctrl+9", KeyCode::Digit9, mods(true, false, false, false)),
            ("Cmd+Space", KeyCode::Space, mods(false, false, false, true)),
            (
                "Cmd+Opt+Space",
                KeyCode::Space,
                mods(false, true, false, true),
            ),
            (
                "Ctrl+Space",
                KeyCode::Space,
                mods(true, false, false, false),
            ),
            (
                "Cmd+Shift+3",
                KeyCode::Digit3,
                mods(false, false, true, true),
            ),
            (
                "Cmd+Shift+4",
                KeyCode::Digit4,
                mods(false, false, true, true),
            ),
            (
                "Cmd+Shift+5",
                KeyCode::Digit5,
                mods(false, false, true, true),
            ),
            (
                "Ctrl+Cmd+Shift+4",
                KeyCode::Digit4,
                mods(true, false, true, true),
            ),
            (
                "Cmd+Backquote",
                KeyCode::Backquote,
                mods(false, false, false, true),
            ),
            ("F3", KeyCode::F3, mods(false, false, false, false)),
            ("F4", KeyCode::F4, mods(false, false, false, false)),
            ("F11", KeyCode::F11, mods(false, false, false, false)),
            ("F12", KeyCode::F12, mods(false, false, false, false)),
            ("Ctrl+F2", KeyCode::F2, mods(true, false, false, false)),
            ("Ctrl+F8", KeyCode::F8, mods(true, false, false, false)),
            ("Cmd+F5", KeyCode::F5, mods(false, false, false, true)),
        ] {
            assert!(
                should_tap_take_key(code, m),
                "expected tap to intercept macOS system chord {label}"
            );
        }

        // Cmd+Tab, Force Quit, Lock Screen, modifiers, and keys winit already delivers -> PASSED.
        for (label, code, m) in [
            ("Cmd+Tab", KeyCode::Tab, mods(false, false, false, true)),
            (
                "Cmd+Shift+Tab",
                KeyCode::Tab,
                mods(false, false, true, true),
            ),
            (
                "Cmd+Opt+Escape",
                KeyCode::Escape,
                mods(false, true, false, true),
            ),
            ("Ctrl+Cmd+Q", KeyCode::KeyQ, mods(true, false, false, true)),
            ("plain W", KeyCode::KeyW, mods(false, false, false, false)),
            (
                "plain Space",
                KeyCode::Space,
                mods(false, false, false, false),
            ),
            (
                "Shift+Space",
                KeyCode::Space,
                mods(false, false, true, false),
            ),
            (
                "plain ArrowLeft",
                KeyCode::ArrowLeft,
                mods(false, false, false, false),
            ),
            (
                "Cmd+ArrowLeft",
                KeyCode::ArrowLeft,
                mods(false, false, false, true),
            ),
            ("Cmd+K", KeyCode::KeyK, mods(false, false, false, true)),
            ("Cmd+Q", KeyCode::KeyQ, mods(false, false, false, true)),
            ("Cmd+H", KeyCode::KeyH, mods(false, false, false, true)),
            ("Cmd+Enter", KeyCode::Enter, mods(false, false, false, true)),
            ("Cmd+3", KeyCode::Digit3, mods(false, false, false, true)),
            ("bare F1", KeyCode::F1, mods(false, false, false, false)),
            ("bare F5", KeyCode::F5, mods(false, false, false, false)),
            (
                "bare Escape",
                KeyCode::Escape,
                mods(false, false, false, false),
            ),
            (
                "ControlLeft",
                KeyCode::ControlLeft,
                mods(true, false, false, false),
            ),
            (
                "SuperLeft",
                KeyCode::SuperLeft,
                mods(false, false, false, true),
            ),
            (
                "CapsLock",
                KeyCode::CapsLock,
                mods(false, false, false, false),
            ),
        ] {
            assert!(
                !should_tap_take_key(code, m),
                "expected tap to leave {label} untouched"
            );
        }
    }

    #[test]
    fn event_tap_state_pairs_key_up_after_modifier_release_and_never_splits_paths() {
        let release = KeyChord {
            code: KeyCode::Backspace,
            ctrl: true,
            alt: true,
            shift: false,
            super_key: true,
        };
        let mut st = EventTapState::new(release);

        // Press Ctrl+ArrowLeft -> taken & forwarded; repeat -> taken & forwarded;
        // user releases Ctrl BEFORE ArrowLeft -> ArrowLeft release STILL taken & forwarded!
        let ctrl = mods(true, false, false, false);
        assert_eq!(
            st.on_key(KeyCode::ArrowLeft, ctrl, true, false),
            TapAction::TakeAndForward(TapKeyEvent {
                code: KeyCode::ArrowLeft,
                mods: ctrl,
                pressed: true,
                repeat: false,
            })
        );
        assert_eq!(
            st.on_key(KeyCode::ArrowLeft, ctrl, true, true),
            TapAction::TakeAndForward(TapKeyEvent {
                code: KeyCode::ArrowLeft,
                mods: ctrl,
                pressed: true,
                repeat: true,
            })
        );
        assert_eq!(
            st.on_key(KeyCode::ArrowLeft, Modifiers::default(), false, false),
            TapAction::TakeAndForward(TapKeyEvent {
                code: KeyCode::ArrowLeft,
                mods: Modifiers::default(),
                pressed: false,
                repeat: false,
            })
        );

        // Conversely: press bare ArrowLeft (passed to winit), hold Ctrl, release ArrowLeft ->
        // release MUST stay PassThrough (never split press-on-winit / release-on-tap!).
        assert_eq!(
            st.on_key(KeyCode::ArrowLeft, Modifiers::default(), true, false),
            TapAction::PassThrough
        );
        assert_eq!(
            st.on_key(KeyCode::ArrowLeft, ctrl, false, false),
            TapAction::PassThrough
        );
    }

    #[test]
    fn event_tap_state_handles_release_chord_and_os_timeout_disable() {
        let release = KeyChord {
            code: KeyCode::Backspace,
            ctrl: true,
            alt: true,
            shift: false,
            super_key: true,
        };
        let rel_mods = mods(true, true, false, true);

        let mut st = EventTapState::new(release);
        assert_eq!(
            st.on_key(KeyCode::Backspace, rel_mods, true, false),
            TapAction::ReleaseCapture {
                code: KeyCode::Backspace,
            }
        );
        // Once the release chord fires, the callback disables the tap and stops its run loop;
        // any further observation in the state machine passes through untouched.
        assert_eq!(
            st.on_key(KeyCode::Space, mods(false, false, false, true), true, false),
            TapAction::PassThrough
        );

        // OS disable notification disables the tap once (idempotent if repeated).
        let mut st2 = EventTapState::new(release);
        assert_eq!(st2.on_tap_disabled(), TapAction::DisabledByOs);
        assert_eq!(st2.on_tap_disabled(), TapAction::PassThrough);
        assert_eq!(
            st2.on_key(KeyCode::Space, mods(false, false, false, true), true, false),
            TapAction::PassThrough
        );
    }

    #[test]
    fn tap_target_pid_filter_passes_other_processes_and_treats_zero_as_ours() {
        let own_pid = 4242;
        assert!(
            is_tap_target_pid(0, own_pid),
            "unset target pid (0) must be treated as ours"
        );
        assert!(
            is_tap_target_pid(4242, own_pid),
            "events targeted at Stage's own pid must be inspected"
        );
        assert!(
            !is_tap_target_pid(9999, own_pid),
            "events targeted at another process must pass through untouched"
        );
        assert!(
            !is_tap_target_pid(-1, own_pid),
            "invalid negative target pid must pass through untouched"
        );
    }

    #[test]
    fn macos_keycode_mapping_covers_system_chords_and_release_key() {
        assert_eq!(macos_keycode_to_winit(0x31), Some(KeyCode::Space));
        assert_eq!(macos_keycode_to_winit(0x33), Some(KeyCode::Backspace));
        assert_eq!(macos_keycode_to_winit(0x30), Some(KeyCode::Tab));
        assert_eq!(macos_keycode_to_winit(0x7b), Some(KeyCode::ArrowLeft));
        assert_eq!(macos_keycode_to_winit(0x7c), Some(KeyCode::ArrowRight));
        assert_eq!(macos_keycode_to_winit(0x7d), Some(KeyCode::ArrowDown));
        assert_eq!(macos_keycode_to_winit(0x7e), Some(KeyCode::ArrowUp));
        assert_eq!(macos_keycode_to_winit(0x14), Some(KeyCode::Digit3));
        assert_eq!(macos_keycode_to_winit(0x15), Some(KeyCode::Digit4));
        assert_eq!(macos_keycode_to_winit(0x17), Some(KeyCode::Digit5));
        assert_eq!(macos_keycode_to_winit(0x63), Some(KeyCode::F3));
        assert_eq!(macos_keycode_to_winit(0x67), Some(KeyCode::F11));
        assert_eq!(macos_keycode_to_winit(0x6f), Some(KeyCode::F12));
        assert_eq!(macos_keycode_to_winit(0xffff), None);
    }
}
