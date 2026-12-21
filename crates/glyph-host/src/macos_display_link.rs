//! macOS 14+ hardware VSync binding via `NSWindow::displayLinkWithTarget:selector:`
//! (`CADisplayLink`) running on `NSRunLoop::mainRunLoop()` in `NSRunLoopCommonModes`.
//!
//! Runtime-gated via `objc2::available!(macos = 14.0)` so macOS < 14 falls back cleanly to
//! [`crate::output_sync::OutputSyncMode::TimerPaced`].
//!
//! Retain-cycle safety:
//! - `CADisplayLink` strongly retains its target.
//! - [`DisplayLinkTarget`] holds ONLY `(OutputId, EventLoopProxy<HostUserEvent>)` — never a
//!   reference back to `CADisplayLink`.
//! - [`MacosDisplayLink::invalidate`] (called explicitly in `close_window` / `clear` and in
//!   [`Drop`]) removes the link from the run loop and releases [`DisplayLinkTarget`].

use std::cell::Cell;

use glyph_wm::OutputId;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{available, define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker};
use objc2_app_kit::{NSView, NSWindow};
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{CACurrentMediaTime, CADisplayLink};
use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::app::HostUserEvent;

struct DisplayLinkIvars {
    output_id: OutputId,
    proxy: EventLoopProxy<HostUserEvent>,
}

define_class!(
    // SAFETY:
    // - `NSObject` has no special subclassing requirements.
    // - `DisplayLinkTarget` does not implement `Drop`; `objc2` automatically generates `dealloc`
    //   to drop `DisplayLinkIvars` when `CADisplayLink::invalidate()` releases the target.
    #[unsafe(super(NSObject))]
    #[ivars = DisplayLinkIvars]
    struct DisplayLinkTarget;

    unsafe impl NSObjectProtocol for DisplayLinkTarget {}

    impl DisplayLinkTarget {
        #[unsafe(method(onDisplayLink:))]
        fn on_display_link(&self, link: &CADisplayLink) {
            let ivars = self.ivars();
            let timestamp: f64 = link.timestamp();
            let duration: f64 = link.duration();
            let _ = ivars.proxy.send_event(HostUserEvent::Vsync {
                output_id: ivars.output_id,
                timestamp,
                duration,
            });
        }
    }
);

impl DisplayLinkTarget {
    fn new(output_id: OutputId, proxy: EventLoopProxy<HostUserEvent>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DisplayLinkIvars { output_id, proxy });
        // SAFETY: `this` is a freshly allocated `DisplayLinkTarget` with initialized ivars;
        // `-[NSObject init]` is the designated superclass initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// CoreAnimation monotonic clock in seconds matching `CADisplayLink::timestamp()`.
#[must_use]
pub fn current_media_time_secs() -> f64 {
    CACurrentMediaTime()
}

/// Per-output macOS 14+ `CADisplayLink` attached to an `NSWindow` on `NSRunLoop::mainRunLoop()`.
pub struct MacosDisplayLink {
    link: Retained<CADisplayLink>,
    invalidated: Cell<bool>,
}

impl MacosDisplayLink {
    /// Attach a paused `CADisplayLink` to `window`'s `NSWindow`, returning `None` on macOS < 14,
    /// off the main thread, or if the window has no `AppKit` `NSWindow` handle.
    #[must_use]
    pub fn new(
        window: &Window,
        output_id: OutputId,
        proxy: EventLoopProxy<HostUserEvent>,
    ) -> Option<Self> {
        if !available!(macos = 14.0) {
            return None;
        }
        let _mtm = MainThreadMarker::new()?;
        let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY:
        // - Main-thread execution is verified via `MainThreadMarker::new()`.
        // - `winit` guarantees `AppKitWindowHandle::ns_view` points to a live `NSView` for the
        //   duration of `&Window`; we only borrow it within this function to query its `NSWindow`.
        let ns_view: &NSView = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        let ns_window: Retained<NSWindow> = ns_view.window()?;

        let target = DisplayLinkTarget::new(output_id, proxy);
        let target_obj: &AnyObject = target.as_ref();
        // SAFETY:
        // - `ns_window` is a valid main-thread `NSWindow` and macOS 14.0+ availability was checked
        //   via `objc2::available!(macos = 14.0)` above.
        // - `target_obj` is a valid `DisplayLinkTarget` implementing `onDisplayLink:`.
        let link =
            unsafe { ns_window.displayLinkWithTarget_selector(target_obj, sel!(onDisplayLink:)) };
        link.setPaused(true);

        let run_loop = NSRunLoop::mainRunLoop();
        // SAFETY:
        // - `run_loop` is the main thread's `NSRunLoop` (verified via `MainThreadMarker::new()`).
        // - `NSRunLoopCommonModes` is Foundation's immutable run-loop mode constant.
        unsafe {
            link.addToRunLoop_forMode(&run_loop, NSRunLoopCommonModes);
        }

        Some(Self {
            link,
            invalidated: Cell::new(false),
        })
    }

    /// Pause (`true` -> 0 Hz) or resume (`false` -> hardware VSync) this display link.
    pub fn set_paused(&self, paused: bool) {
        if !self.invalidated.get() {
            self.link.setPaused(paused);
        }
    }

    /// Permanently remove this display link from `NSRunLoop` and release its target. Idempotent.
    pub fn invalidate(&self) {
        if !self.invalidated.replace(true) && MainThreadMarker::new().is_some() {
            self.link.setPaused(true);
            self.link.invalidate();
        }
    }
}

impl Drop for MacosDisplayLink {
    fn drop(&mut self) {
        if !self.invalidated.replace(true) {
            if MainThreadMarker::new().is_some() {
                self.link.setPaused(true);
                self.link.invalidate();
            } else {
                log::warn!(
                    "glyph-host: MacosDisplayLink dropped off main thread; skipping invalidate"
                );
            }
        }
    }
}
