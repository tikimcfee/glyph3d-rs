//! Zero-permission macOS input capture helpers:
//!
//! 1. One-shot startup removal of winit's three default `NSMenu` key equivalents (`Cmd+H`,
//!    `Cmd+Opt+H`, `Cmd+Q`), leaving the clickable macOS menu bar intact while letting Stage's
//!    normal keybind & capture-yield routing own `QuitStage` (`Cmd+Q`) and `HideStage` (`Cmd+H`)
//!    with zero mutable OS state to restore.
//! 2. `NSApplication::hide:` backing `HostKeyCommand::HideStage`.
//! 3. A local `NSEvent::addLocalMonitorForEventsMatchingMask(FlagsChanged)` monitor (no
//!    Accessibility or Input Monitoring permission required) that detects `CapsLock` toggles
//!    (`keyCode == 0x39`), which `winit 0.30.13`'s `WinitView::update_modifiers` omits.
//!
//! All non-macOS targets compile clean no-op stubs while keeping the pure selector filter and
//! `CapsLock` toggle state machine cross-platform and unit-tested everywhere.

use winit::event_loop::EventLoopProxy;

use crate::app::HostUserEvent;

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
}
