//! Pure capture state derivation and OS-fullscreen ownership rules for streamed desktops
//! (`desk://`).
//!
//! Capture intent (`StageApp::input_capture`) is stored once; whether capture or relative mouse
//! lock is currently in effect is always derived from [`CaptureView`] so OS blur, modals, and
//! macOS Space animations pause and resume capture automatically without scattered exit hooks.

use glam::{Vec2, Vec3};
use glyph_ui::{ThemeTokens, UiDrawList, UiRect, UiText};
use glyph_wm::{OutputId, WindowId};

use super::StageApp;
use crate::media::RemoteMediaProvider;
use crate::providers::HostProvider;

/// Canonical check for whether a [`RemoteMediaProvider`] is a streamed desktop (`desk://`)
/// surface eligible for sibling-monitor (`DeskMonitors`) handling and host-wide `stage.desk.rt/v1`.
#[must_use]
pub(in crate::app) fn is_desk_media_provider(media: &RemoteMediaProvider) -> bool {
    media.app_id() == "glyph.desk" || media.label().contains("/stage.desk.")
}

/// Canonical check for whether a [`RemoteMediaProvider`] is a streamed single remote app
/// (`stage.app.*` / `glyph.app`).
#[must_use]
pub(in crate::app) fn is_app_media_provider(media: &RemoteMediaProvider) -> bool {
    media.app_id() == "glyph.app" || media.label().contains("/stage.app.")
}

/// Whether a [`RemoteMediaProvider`] is eligible for Stage input capture, `Cmd+Enter` OS
/// fullscreen, and relative mouse lock (`desk://` or remote GPU `stage.app.*` panes).
#[must_use]
pub(in crate::app) fn is_capturable_media_provider(media: &RemoteMediaProvider) -> bool {
    is_desk_media_provider(media) || is_app_media_provider(media)
}

/// Read-only view deciding whether input capture and relative pointer lock are in effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct CaptureView {
    /// Window the user chose to capture (`StageApp::input_capture`).
    pub(in crate::app) captured_window: Option<WindowId>,
    /// Whether `captured_window` is still an open `desk://` stream.
    pub(in crate::app) captured_is_open_desk: bool,
    /// Current Stage keyboard focus (`wm.seat.keyboard_focus`).
    pub(in crate::app) focused_window: Option<WindowId>,
    /// Output owning `captured_window`.
    pub(in crate::app) captured_output: Option<OutputId>,
    /// Output holding OS keyboard focus (`app_os_focused_output`).
    pub(in crate::app) os_focused_output: Option<OutputId>,
    /// Whether `captured_window` is shown on the active workspace (not hidden).
    pub(in crate::app) window_shown: bool,
    /// Whether any Stage modal (palette, spawn modal, context menu, viewer, guide, settings)
    /// is open on `captured_output`.
    pub(in crate::app) modal_open: bool,
    /// Whether the remote desktop currently hides its pointer (`cursor_hidden()`).
    pub(in crate::app) remote_cursor_hidden: bool,
    /// `live_config.desk.auto_relative_mouse`.
    pub(in crate::app) auto_relative_mouse: bool,
    /// Explicit user relative-mouse toggle (`ToggleRelativeMouse`).
    pub(in crate::app) manual_relative_mouse: bool,
}

/// Derive the `(OutputId, WindowId)` where input capture is currently in effect, if any.
///
/// Never stored: OS blur and open Stage modals pause capture (`None`) while keeping
/// `captured_window` set so focus returning to the same window resumes automatically.
#[must_use]
pub(in crate::app) fn active_capture(v: &CaptureView) -> Option<(OutputId, WindowId)> {
    let win = v.captured_window?;
    let out = v.captured_output?;
    (v.captured_is_open_desk
        && v.focused_window == Some(win)
        && v.os_focused_output == Some(out)
        && v.window_shown
        && !v.modal_open)
        .then_some((out, win))
}

/// Derive whether relative pointer lock (`CursorGrabMode::Locked` + `set_pointer_relative(true)`)
/// is currently in effect, returning the `(OutputId, WindowId)` to lock.
#[must_use]
pub(in crate::app) fn active_relative_mouse(v: &CaptureView) -> Option<(OutputId, WindowId)> {
    let active = active_capture(v)?;
    (v.manual_relative_mouse || (v.auto_relative_mouse && v.remote_cursor_hidden)).then_some(active)
}

/// Whether `captured_window` should be permanently cleared (as opposed to paused).
///
/// Blur and modals pause capture; closing the window, losing the stream, or moving Stage focus
/// onto a different window ends it.
#[must_use]
pub(in crate::app) fn should_clear_capture(
    captured_window: Option<WindowId>,
    captured_is_open_desk: bool,
    focused_window: Option<WindowId>,
) -> bool {
    let Some(win) = captured_window else {
        return false;
    };
    !captured_is_open_desk || focused_window != Some(win)
}

/// Action to take on one output's OS window fullscreen state after Stage fullscreen updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum OsFullscreenEffect {
    None,
    /// Enter OS borderless fullscreen on this output and mark ownership `true`.
    Enter,
    /// Exit OS borderless fullscreen on this output and clear ownership `false`.
    Exit,
}

/// Reconcile OS fullscreen ownership for one output.
///
/// - Entering Stage fullscreen via `Cmd+Enter` on `win` takes OS fullscreen only if no window
///   currently owns it and the output is not already in manual OS fullscreen (green-button
///   fullscreen is never stolen or later undone).
/// - Ownership tracks *which* window took OS fullscreen, so switching to another workspace while
///   `owner` stays its workspace's `fullscreen_window` preserves OS fullscreen.
/// - Leaving OS fullscreen happens only when `owner` stops being its workspace's
///   `fullscreen_window` on this output or closes.
#[must_use]
pub(in crate::app) const fn reconcile_os_fullscreen(
    owner: Option<WindowId>,
    owner_still_fullscreen: bool,
    os_fullscreen_now: bool,
    cmd_enter_entered_window: Option<WindowId>,
) -> (OsFullscreenEffect, Option<WindowId>) {
    if let Some(win) = cmd_enter_entered_window {
        if owner.is_none() && !os_fullscreen_now {
            return (OsFullscreenEffect::Enter, Some(win));
        }
        return (OsFullscreenEffect::None, owner);
    }
    match owner {
        Some(w) if owner_still_fullscreen => (OsFullscreenEffect::None, Some(w)),
        Some(_) => (OsFullscreenEffect::Exit, None),
        None => (OsFullscreenEffect::None, None),
    }
}

impl StageApp {
    /// Look up the [`RemoteMediaProvider`] backing `win_id`, if any.
    pub(in crate::app) fn remote_media_for_window(
        &self,
        win_id: WindowId,
    ) -> Option<&RemoteMediaProvider> {
        let sid = self.wm.windows.get(&win_id)?.surface;
        match self.providers.get(&sid)? {
            HostProvider::RemoteMedia(m) => Some(m),
            _ => None,
        }
    }

    /// Mutable counterpart to [`Self::remote_media_for_window`].
    pub(in crate::app) fn remote_media_for_window_mut(
        &mut self,
        win_id: WindowId,
    ) -> Option<&mut RemoteMediaProvider> {
        let sid = self.wm.windows.get(&win_id)?.surface;
        match self.providers.get_mut(&sid)? {
            HostProvider::RemoteMedia(m) => Some(m),
            _ => None,
        }
    }

    /// Whether `win_id` is an open `desk://` or remote GPU app (`stage.app.*`) stream eligible
    /// for input capture.
    #[must_use]
    pub(in crate::app) fn is_open_desk_window(&self, win_id: WindowId) -> bool {
        self.remote_media_for_window(win_id)
            .is_some_and(|m| m.is_open() && is_capturable_media_provider(m))
    }

    /// Whether any Stage modal overlay is open on `output_id` (pausing capture while open).
    #[must_use]
    pub(in crate::app) fn any_modal_open_on(&self, output_id: OutputId) -> bool {
        self.palette_open_on(output_id)
            || self.spawn_modal_open_on(output_id)
            || (self.context_menu.is_open() && self.context_menu.output() == Some(output_id))
            || self.viewer_open_on(output_id)
            || self.guide_open_on(output_id)
            || self.settings_open_on(output_id)
    }

    /// The Stage fullscreen window currently presented on `output_id`'s active workspace, if any.
    #[must_use]
    pub(in crate::app) fn fullscreen_window_on_output(
        &self,
        output_id: OutputId,
    ) -> Option<WindowId> {
        let out = self.wm.outputs.get(&output_id)?;
        let ws = self.wm.workspaces.get(&out.active_workspace)?;
        ws.fullscreen_window
    }

    /// Build the read-only [`CaptureView`] used to derive active capture & relative mouse state.
    #[must_use]
    pub(in crate::app) fn capture_view(&self) -> CaptureView {
        let captured_window = self.input_capture;
        let captured_is_open_desk = captured_window.is_some_and(|w| self.is_open_desk_window(w));
        let captured_output = captured_window.and_then(|w| self.output_of_window(w));
        let remote_cursor_hidden = captured_window
            .and_then(|w| self.remote_media_for_window(w))
            .is_some_and(RemoteMediaProvider::cursor_hidden);
        CaptureView {
            captured_window,
            captured_is_open_desk,
            focused_window: self.wm.seat.keyboard_focus,
            captured_output,
            os_focused_output: self.app_os_focused_output,
            window_shown: captured_window.is_some_and(|w| self.wm.window_shown(w)),
            modal_open: captured_output.is_some_and(|o| self.any_modal_open_on(o)),
            remote_cursor_hidden,
            auto_relative_mouse: self.live_config.desk.auto_relative_mouse,
            manual_relative_mouse: self.manual_relative_mouse,
        }
    }

    /// Derived `(OutputId, WindowId)` where input capture is currently in effect.
    #[must_use]
    pub(in crate::app) fn active_capture_window(&self) -> Option<(OutputId, WindowId)> {
        active_capture(&self.capture_view())
    }

    /// Derived captured [`WindowId`] in effect on `output_id`, if any.
    #[must_use]
    pub(in crate::app) fn active_capture_on(&self, output_id: OutputId) -> Option<WindowId> {
        self.active_capture_window()
            .filter(|(o, _)| *o == output_id)
            .map(|(_, w)| w)
    }

    /// Whether `output_id` is currently fullscreen-captured (hides outer dock & minimap).
    #[must_use]
    pub(in crate::app) fn is_fullscreen_captured_on(&self, output_id: OutputId) -> bool {
        self.active_capture_on(output_id)
            .is_some_and(|win| self.fullscreen_window_on_output(output_id) == Some(win))
    }

    /// Whether OS relative pointer lock is currently engaged on `output_id`.
    #[must_use]
    pub(in crate::app) fn is_relative_mouse_locked_on(&self, output_id: OutputId) -> bool {
        self.relative_lock_active
            .is_some_and(|(o, _)| o == output_id)
    }

    /// Toggle input capture on the focused `desk://` window (no-op on other surfaces when
    /// uncaptured; always releases when capture is already set).
    pub(in crate::app) fn toggle_input_capture(&mut self) {
        if self.input_capture.is_some() {
            self.input_capture = None;
            self.manual_relative_mouse = false;
            self.sync_capture_state();
            return;
        }
        if let Some(win) = self.wm.seat.keyboard_focus {
            if self.is_open_desk_window(win) {
                self.input_capture = Some(win);
                self.sync_capture_state();
            }
        }
    }

    /// Toggle explicit relative mouse lock for the captured (or focused `desk://`) stream.
    pub(in crate::app) fn toggle_relative_mouse(&mut self) {
        self.relative_lock_refused = None;
        if self.input_capture.is_some() {
            self.manual_relative_mouse = !self.manual_relative_mouse;
            self.sync_capture_state();
            return;
        }
        if let Some(win) = self.wm.seat.keyboard_focus {
            if self.is_open_desk_window(win) {
                self.input_capture = Some(win);
                self.manual_relative_mouse = true;
                self.sync_capture_state();
            }
        }
    }

    /// Snapshot `(output_id, previous_fullscreen_window)` before executing
    /// `WmAction::ToggleFullscreen` so [`Self::after_toggle_fullscreen`] can reconcile OS
    /// fullscreen ownership and `desk://` auto-capture identically for `Cmd+Enter` and
    /// `stagectl wm fullscreen`.
    #[must_use]
    pub(in crate::app) fn toggle_fullscreen_target(&self) -> Option<(OutputId, Option<WindowId>)> {
        let out = self
            .wm
            .seat
            .keyboard_focus
            .and_then(|w| self.output_of_window(w))
            .or(self.wm.seat.active_output)?;
        Some((out, self.fullscreen_window_on_output(out)))
    }

    /// Apply post-`WmAction::ToggleFullscreen` OS-fullscreen ownership and `desk://`
    /// auto-capture (`desk.auto_capture_on_fullscreen`) on `output_id`.
    pub(in crate::app) fn after_toggle_fullscreen(
        &mut self,
        output_id: OutputId,
        was_fs_win: Option<WindowId>,
    ) {
        let now_fs_win = self.fullscreen_window_on_output(output_id);
        let entered = (was_fs_win != now_fs_win).then_some(now_fs_win).flatten();
        self.reconcile_output_os_fullscreen(output_id, entered);
        if let Some(win) = entered {
            if self.live_config.desk.auto_capture_on_fullscreen && self.is_open_desk_window(win) {
                self.input_capture = Some(win);
                self.sync_capture_state();
            }
        }
    }

    /// Dismiss the non-clickable entry/resume banner on the first discrete input forwarded to
    /// the captured stream (non-modifier key press, button press, or scroll — never motion).
    pub(in crate::app) fn dismiss_capture_banner_on_discrete_input(&mut self, output_id: OutputId) {
        if self.capture_banner_visible {
            self.capture_banner_visible = false;
            self.screens.mark_redraw(output_id);
        }
    }

    /// Reconcile derived capture & relative-mouse state with OS side effects (remote
    /// `release_keys()` / `set_pointer_relative()`, OS `CursorGrabMode::Locked`, local IME,
    /// entry/resume banner, and redraws). Safe and cheap to call on every transition.
    pub(in crate::app) fn sync_capture_state(&mut self) {
        let captured_is_open_desk = self
            .input_capture
            .is_some_and(|w| self.is_open_desk_window(w));
        if should_clear_capture(
            self.input_capture,
            captured_is_open_desk,
            self.wm.seat.keyboard_focus,
        ) {
            self.input_capture = None;
            self.manual_relative_mouse = false;
        }

        let view = self.capture_view();
        let now_active = active_capture(&view);
        let now_rel = active_relative_mouse(&view);

        // Edge: capture paused or ended on a previously active `(out, win)`.
        if let Some((old_out, old_win)) = self.capture_was_active {
            if now_active != Some((old_out, old_win)) {
                self.release_relative_mouse_lock();
                if let Some(media) = self.remote_media_for_window_mut(old_win) {
                    media.release_keys();
                    media.set_pointer_relative(false);
                }
                self.captured_buttons.clear();
                self.capture_banner_visible = false;
                self.screens.set_ime_allowed(old_out, true);
                self.screens.mark_redraw(old_out);
            }
        }

        // Edge: capture entered or resumed on `(out, win)`.
        if let Some((out, win)) = now_active {
            if self.capture_was_active != Some((out, win)) {
                let _ = self.kill_arm.cancel();
                self.alt_orbit_drag = None;
                let _ = self.cancel_window_drag();
                self.leave_hover();
                self.screens.set_ime_allowed(out, false);
                self.capture_banner_visible = true;
                self.screens.mark_redraw(out);
            }
        }
        self.capture_was_active = now_active;

        // Forget a refused lock target once the desired target changes (e.g. blur/resume,
        // cursor unhide/re-hide, or switching windows) so a later transition can retry cleanly.
        if self.relative_lock_refused != now_rel {
            self.relative_lock_refused = None;
        }

        // Reconcile relative pointer lock against derived `now_rel`.
        if self.relative_lock_active != now_rel {
            if self.relative_lock_active.is_some() {
                self.release_relative_mouse_lock();
            }
            if let Some((out, win)) = now_rel {
                if self.relative_lock_refused != Some((out, win)) {
                    let warp_to_center = self.pointer_output != Some(out);
                    match self
                        .screens
                        .set_relative_pointer_lock(out, true, warp_to_center)
                    {
                        Ok(()) => {
                            if let Some(out_state) = self.outputs.get_mut(&out) {
                                out_state.cursor_hidden = true;
                            }
                            if let Some(media) = self.remote_media_for_window_mut(win) {
                                media.set_pointer_relative(true);
                            }
                            self.relative_lock_active = Some((out, win));
                        }
                        Err(err) => {
                            log::warn!(
                                "glyph-host: relative pointer lock failed on {out:?}: {err}"
                            );
                            let _ = self.screens.set_relative_pointer_lock(out, false, false);
                            if let Some(out_state) = self.outputs.get_mut(&out) {
                                out_state.cursor_hidden = false;
                            }
                            if let Some(media) = self.remote_media_for_window_mut(win) {
                                media.set_pointer_relative(false);
                            }
                            self.manual_relative_mouse = false;
                            self.relative_lock_refused = Some((out, win));
                        }
                    }
                    self.screens.mark_redraw(out);
                }
            }
        }

        // Reconcile opt-in macOS CGEventTap strictly against active capture + setting.
        let want_tap = self
            .live_config
            .desk
            .macos_event_tap
            .then_some(now_active)
            .flatten()
            .map(|(out, win)| (out, win, self.keybinds.effective_capture_release_chord()));
        let want_tap_target = want_tap.map(|(out, win, _)| (out, win));
        if self.event_tap_refused != want_tap_target {
            self.event_tap_refused = None;
        }
        if self.event_tap_active != want_tap {
            if self.event_tap_active.is_some() {
                self.stop_macos_event_tap();
            }
            if let Some((out, win, release_chord)) = want_tap {
                if self.event_tap_refused != Some((out, win)) {
                    if !self.is_macos_accessibility_trusted() {
                        // Never prompt on capture entry; surface a single notice and warning per
                        // refusal so the user knows why the opt-in tap is inactive while normal
                        // capture keeps working.
                        #[cfg(any(target_os = "macos", test))]
                        {
                            log::warn!(
                                "glyph-host: macOS system-key tap enabled without Accessibility trust on {out:?}; capture continues without the tap"
                            );
                            self.record_accessibility_needed_notice();
                        }
                        self.event_tap_refused = Some((out, win));
                    } else {
                        match self.start_macos_event_tap(release_chord) {
                            Ok(()) => {
                                self.event_tap_active = Some((out, win, release_chord));
                            }
                            Err(err) => {
                                log::warn!(
                                    "glyph-host: macOS event tap start failed on {out:?}: {err}"
                                );
                                self.stop_macos_event_tap();
                                self.event_tap_refused = Some((out, win));
                            }
                        }
                    }
                }
            }
        }

        self.sync_macos_option_as_alt();
    }

    /// Non-prompting macOS Accessibility trust check (test-injectable so tests never touch OS TCC).
    #[must_use]
    pub(in crate::app) fn is_macos_accessibility_trusted(&self) -> bool {
        #[cfg(test)]
        {
            self.test_accessibility_trusted
        }
        #[cfg(not(test))]
        {
            crate::macos_capture::is_accessibility_trusted()
        }
    }

    /// Surface the `ACCESSIBILITY` Stage notice explaining where to allow the opt-in macOS tap.
    #[cfg(any(target_os = "macos", test))]
    fn record_accessibility_needed_notice(&mut self) {
        self.record_diagnostic_notice(
            "warn",
            "desk",
            "ACCESSIBILITY",
            "Allow Stage in System Settings -> Privacy & Security -> Accessibility for the macOS system-key tap; capture works normally until allowed",
            crate::metrics::NOTICE_ACTION_WARN_COLOR,
        );
    }

    /// Prompt macOS once for Accessibility permission when `desk.macos_event_tap` is turned on
    /// after boot while untrusted, and display a Stage notice pointing to System Settings.
    /// Never called at startup or on capture entry.
    pub(in crate::app) fn maybe_prompt_macos_accessibility_once(&mut self) {
        #[cfg(any(target_os = "macos", test))]
        {
            if self.is_macos_accessibility_trusted() {
                return;
            }
            if !self.accessibility_prompted {
                self.accessibility_prompted = true;
                #[cfg(test)]
                {
                    self.test_accessibility_prompts += 1;
                }
                #[cfg(not(test))]
                {
                    let _ = crate::macos_capture::request_accessibility_permission();
                }
            }
            self.record_accessibility_needed_notice();
            // Avoid a duplicate notice from the immediately following `sync_capture_state()` when
            // the user flips the setting on while capture is already active.
            if let Some(active) = self.active_capture_window() {
                self.event_tap_refused = Some(active);
            }
        }
    }

    fn start_macos_event_tap(
        &mut self,
        release_chord: crate::keybinds::KeyChord,
    ) -> Result<(), String> {
        self.macos_event_tap
            .start(self.event_loop_proxy.clone(), release_chord)
    }

    fn stop_macos_event_tap(&mut self) {
        self.event_tap_active = None;
        self.macos_event_tap.stop();
    }

    /// Forward one key intercepted by the opt-in macOS `CGEventTap` through `StageApp::on_key_parts`
    /// so `RemoteModifiers`, banner dismissal, and release-chord routing behave identically.
    pub(in crate::app) fn on_macos_tap_key(
        &mut self,
        event_loop: Option<&winit::event_loop::ActiveEventLoop>,
        ev: crate::macos_capture::TapKeyEvent,
    ) {
        let output_id = if ev.pressed {
            // Never deliver a stale queued tap press after capture has already paused or ended.
            let Some((out, _)) = self.active_capture_window() else {
                return;
            };
            out
        } else {
            // Deliver matching key-up while captured or if a window still holds its press.
            let Some(out) = self.active_capture_window().map(|(o, _)| o).or_else(|| {
                self.key_press_window
                    .get(&ev.code)
                    .and_then(|w| self.output_of_window(*w))
            }) else {
                return;
            };
            out
        };
        // Apply the CGEvent's authoritative modifier snapshot for this one key only, then restore
        // the tracker: winit drains queued NSEvents before user events, so a tap event may arrive
        // either before a queued modifier press OR after its release, and must not leave a stale
        // modifier set for subsequent plain keys.
        let saved_modifiers = self.modifiers.clone();
        self.modifiers.on_reported(ev.mods);
        let parts = crate::macos_capture::tap_key_to_key_parts(ev);
        self.on_key_parts(event_loop, output_id, &parts);
        self.modifiers = saved_modifiers;
    }

    /// Handle a release chord matched directly inside the macOS `CGEventTap` callback: swallow
    /// trailing repeat/release for `code` (since the callback already disabled the tap in-kernel)
    /// and end capture cleanly.
    pub(in crate::app) fn on_macos_tap_release_capture(&mut self, code: winit::keyboard::KeyCode) {
        self.swallowed_keys.insert(code);
        self.input_capture = None;
        self.manual_relative_mouse = false;
        self.sync_capture_state();
    }

    /// Handle macOS disabling the active `CGEventTap` (timeout, sleep/wake, or user input):
    /// end capture, remove the tap, release remote keys/pointer lock, and surface a Stage notice.
    pub(in crate::app) fn on_macos_tap_disabled_by_timeout(&mut self) {
        self.input_capture = None;
        self.manual_relative_mouse = false;
        self.sync_capture_state();
        self.record_diagnostic_notice(
            "warn",
            "desk",
            "EVENT TAP",
            "macOS disabled the system-key tap; input capture ended",
            crate::metrics::NOTICE_ACTION_WARN_COLOR,
        );
    }

    /// Unconditionally release any active OS relative pointer lock and restore cursor visibility.
    pub(in crate::app) fn release_relative_mouse_lock(&mut self) {
        let Some((out, win)) = self.relative_lock_active.take() else {
            return;
        };
        let _ = self.screens.set_relative_pointer_lock(out, false, false);
        if let Some(out_state) = self.outputs.get_mut(&out) {
            out_state.cursor_hidden = false;
            out_state.custom_cursor_hash = None;
        }
        if let Some(media) = self.remote_media_for_window_mut(win) {
            media.set_pointer_relative(false);
        }
        self.screens.mark_redraw(out);
    }

    /// Teardown safety net (`on_exiting` / `Drop`): always stop any active macOS event tap, free
    /// and show the local pointer, and release remote keys so Stage never exits holding the
    /// keyboard or leaving the OS cursor locked or hidden.
    pub(in crate::app) fn release_capture_on_shutdown(&mut self) {
        self.stop_macos_event_tap();
        self.event_tap_refused = None;
        self.release_relative_mouse_lock();
        if let Some((out, win)) = self.capture_was_active.take() {
            if let Some(media) = self.remote_media_for_window_mut(win) {
                media.release_keys();
                media.set_pointer_relative(false);
            }
            self.screens.set_ime_allowed(out, true);
        } else if let Some(win) = self.input_capture {
            if let Some(media) = self.remote_media_for_window_mut(win) {
                media.release_keys();
                media.set_pointer_relative(false);
            }
        }
        self.input_capture = None;
        self.manual_relative_mouse = false;
        self.relative_lock_refused = None;
        self.capture_banner_visible = false;
        self.captured_buttons.clear();
    }

    /// Forward raw relative mouse deltas (`DeviceEvent::MouseMotion`) while relative pointer
    /// lock is engaged on the captured desktop stream.
    pub(in crate::app) fn on_device_mouse_motion(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return;
        }
        let Some((out, win)) = self.relative_lock_active else {
            return;
        };
        if self.active_capture_on(out) != Some(win) {
            self.sync_capture_state();
            return;
        }
        if let Some(media) = self.remote_media_for_window_mut(win) {
            media.move_pointer_by(dx as f32, dy as f32);
        }
    }

    /// Whether `win` still lives on `output_id` and is its workspace's `fullscreen_window`
    /// (even if `output_id` is currently viewing another workspace).
    #[must_use]
    fn is_window_fullscreen_on_output(&self, output_id: OutputId, win: WindowId) -> bool {
        let Some(&ws_id) = self.wm.window_workspace.get(&win) else {
            return false;
        };
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return false;
        };
        out.workspaces.contains(&ws_id)
            && self
                .wm
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window == Some(win))
    }

    /// Reconcile OS fullscreen ownership on `output_id` after Stage fullscreen or window changes.
    pub(in crate::app) fn reconcile_output_os_fullscreen(
        &mut self,
        output_id: OutputId,
        cmd_enter_entered_window: Option<WindowId>,
    ) {
        let os_fs = self.screens.is_os_fullscreen(output_id);
        let owner = self
            .outputs
            .get(&output_id)
            .and_then(|o| o.os_fullscreen_owner);
        let owner_still_fs =
            owner.is_some_and(|w| self.is_window_fullscreen_on_output(output_id, w));
        let (effect, next_owner) =
            reconcile_os_fullscreen(owner, owner_still_fs, os_fs, cmd_enter_entered_window);
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.os_fullscreen_owner = next_owner;
        }
        match effect {
            OsFullscreenEffect::Enter => self.screens.set_os_fullscreen(output_id, true),
            OsFullscreenEffect::Exit => self.screens.set_os_fullscreen(output_id, false),
            OsFullscreenEffect::None => {}
        }
    }

    /// Reconcile OS fullscreen ownership across all outputs (e.g. after a fullscreen window
    /// leaves fullscreen, moves outputs, or closes).
    pub(in crate::app) fn reconcile_all_outputs_os_fullscreen(&mut self) {
        let outputs: Vec<OutputId> = self.outputs.keys().copied().collect();
        for output_id in outputs {
            self.reconcile_output_os_fullscreen(output_id, None);
        }
    }
}

/// Vertical offset (logical px) for the non-clickable input-capture entry/resume banner,
/// clearing the macOS notch and auto-hiding fullscreen menu bar.
pub(in crate::app) const CAPTURE_BANNER_Y_PX: f32 = 40.0;

/// Perimeter stroke width (logical px) for the persistent capture-accent edge.
pub(in crate::app) const CAPTURE_BORDER_WIDTH_PX: f32 = 2.0;

/// Pure draw-list builder for the non-clickable input-capture overlay:
/// - a persistent 2 px hollow accent perimeter around `border_rect` (zero interior fill/occlusion)
/// - an optional compact entry/resume banner centered at `y = 40` logical px
/// - zero hit boxes so pointer events always pass through cleanly.
#[must_use]
pub(in crate::app) fn build_capture_overlay_draw_list(
    logical_size: (f32, f32),
    border_rect: [f32; 4],
    border_radius: f32,
    banner_label: Option<&str>,
    theme: &ThemeTokens,
) -> UiDrawList {
    let mut dl = UiDrawList::with_capacity(logical_size.0, logical_size.1, 2, 1, 0);
    if border_rect[2] > 0.0 && border_rect[3] > 0.0 {
        dl.rects.push(UiRect {
            rect: border_rect,
            fill: [0.0, 0.0, 0.0, 0.0],
            border: theme.accent.0,
            border_width: CAPTURE_BORDER_WIDTH_PX,
            radius: border_radius.max(0.0),
            corners: 0,
            z: 1.0,
        });
    }
    if let Some(label) = banner_label.filter(|s| !s.is_empty()) {
        let font_px = (theme.font_px * 0.92).clamp(11.0, 14.0);
        let text_w = glyph_ui::display_width(label) as f32 * font_px * theme.char_aspect;
        let pad_x = 14.0;
        let pad_y = 7.0;
        let pill_h = (font_px + pad_y * 2.0).ceil();
        let max_w = (logical_size.0 - 24.0).max(80.0);
        let pill_w = (text_w + pad_x * 2.0).min(max_w);
        let pill_x = ((logical_size.0 - pill_w) * 0.5).max(12.0);
        let pill_y = CAPTURE_BANNER_Y_PX;
        let pill_radius = theme.radius_md.max(6.0);
        dl.push_shadow(
            [pill_x, pill_y + 3.0, pill_w, pill_h],
            [0.0, 0.0, 0.0, 0.42],
            pill_radius,
            12.0,
            9.0,
        );
        let pill_rect = [pill_x, pill_y, pill_w, pill_h];
        dl.rects.push(UiRect {
            rect: pill_rect,
            fill: theme.bg_panel.with_alpha(0.94).0,
            border: theme.accent.0,
            border_width: 1.5,
            radius: pill_radius,
            corners: 0,
            z: 10.0,
        });
        let text_y = glyph_ui::text_y_centered(pill_rect, font_px);
        let mut text = UiText::plain(
            [pill_x + pad_x, text_y],
            label,
            theme.text_primary.0,
            font_px,
            Some((pill_w - pad_x * 2.0).max(1.0)),
            11.0,
        );
        text.ellipsize = true;
        dl.texts.push(text);
    }
    dl
}

impl StageApp {
    /// Screen-space logical bounding rect for `window` on `output_id` (used to frame a tiled or
    /// floating captured desktop pane with the 2 px accent border).
    #[must_use]
    pub(in crate::app) fn captured_window_screen_rect(
        &self,
        output_id: OutputId,
        window: WindowId,
        logical_size: (f32, f32),
    ) -> [f32; 4] {
        let Some(win) = self.wm.windows.get(&window) else {
            return [0.0, 0.0, logical_size.0, logical_size.1];
        };
        let Some((vp, cam)) = self.output_view(output_id) else {
            return [0.0, 0.0, logical_size.0, logical_size.1];
        };
        let anim = self.animator.visual_window(win);
        let view_proj = cam.view_proj(vp);
        let project = |x: f32, y: f32| -> Option<Vec2> {
            let world = anim.transform.transform_point(Vec3::new(x, -y, 0.0));
            let clip = view_proj * world.extend(1.0);
            if clip.w <= 1e-6 {
                return None;
            }
            let ndc = clip.truncate() / clip.w;
            Some(Vec2::new(
                (ndc.x * 0.5 + 0.5) * vp.0,
                (0.5 - ndc.y * 0.5) * vp.1,
            ))
        };
        let w = anim.bounds.width;
        let h = anim.bounds.height;
        let Some(corners) = project(0.0, 0.0)
            .and_then(|tl| Some([tl, project(w, 0.0)?, project(0.0, h)?, project(w, h)?]))
        else {
            return [0.0, 0.0, logical_size.0, logical_size.1];
        };
        let min = corners.iter().fold(Vec2::INFINITY, |a, c| a.min(*c));
        let max = corners.iter().fold(Vec2::NEG_INFINITY, |a, c| a.max(*c));
        let x0 = min.x.clamp(0.0, logical_size.0);
        let y0 = min.y.clamp(0.0, logical_size.1);
        let x1 = max.x.clamp(0.0, logical_size.0);
        let y1 = max.y.clamp(0.0, logical_size.1);
        if x1 > x0 && y1 > y0 {
            [x0, y0, x1 - x0, y1 - y0]
        } else {
            [0.0, 0.0, logical_size.0, logical_size.1]
        }
    }

    /// Forget `Cmd+Enter` OS fullscreen ownership on `output_id` after the user manually left
    /// OS fullscreen (e.g. macOS green button).
    pub(in crate::app) fn clear_os_fullscreen_ownership(&mut self, output_id: OutputId) {
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.os_fullscreen_owner = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_view() -> CaptureView {
        CaptureView {
            captured_window: Some(WindowId(7)),
            captured_is_open_desk: true,
            focused_window: Some(WindowId(7)),
            captured_output: Some(OutputId(1)),
            os_focused_output: Some(OutputId(1)),
            window_shown: true,
            modal_open: false,
            remote_cursor_hidden: false,
            auto_relative_mouse: true,
            manual_relative_mouse: false,
        }
    }

    #[test]
    fn active_capture_requires_open_desk_focus_os_focus_shown_and_no_modal() {
        let base = active_view();
        assert_eq!(active_capture(&base), Some((OutputId(1), WindowId(7))));

        // Blur pauses capture without clearing captured_window.
        let blurred = CaptureView {
            os_focused_output: None,
            ..base
        };
        assert_eq!(active_capture(&blurred), None);
        assert!(!should_clear_capture(
            blurred.captured_window,
            blurred.captured_is_open_desk,
            blurred.focused_window
        ));

        // Focus on another OS output pauses capture on output 1.
        let other_out = CaptureView {
            os_focused_output: Some(OutputId(2)),
            ..base
        };
        assert_eq!(active_capture(&other_out), None);

        // Any open modal pauses capture without clearing it.
        let modal = CaptureView {
            modal_open: true,
            ..base
        };
        assert_eq!(active_capture(&modal), None);
        assert!(!should_clear_capture(
            modal.captured_window,
            modal.captured_is_open_desk,
            modal.focused_window
        ));

        // Hidden window (e.g. inactive workspace) pauses/blocks capture.
        let hidden = CaptureView {
            window_shown: false,
            ..base
        };
        assert_eq!(active_capture(&hidden), None);

        // Non-desk or closed stream is ineligible and clears capture.
        let closed = CaptureView {
            captured_is_open_desk: false,
            ..base
        };
        assert_eq!(active_capture(&closed), None);
        assert!(should_clear_capture(
            closed.captured_window,
            closed.captured_is_open_desk,
            closed.focused_window
        ));

        // Focusing a different Stage window ends capture.
        let other_win = CaptureView {
            focused_window: Some(WindowId(8)),
            ..base
        };
        assert_eq!(active_capture(&other_win), None);
        assert!(should_clear_capture(
            other_win.captured_window,
            other_win.captured_is_open_desk,
            other_win.focused_window
        ));
    }

    #[test]
    fn relative_mouse_follows_hidden_cursor_or_manual_toggle_only_while_captured() {
        let base = active_view();
        assert_eq!(active_relative_mouse(&base), None);

        // Auto lock on hidden remote cursor.
        let hidden = CaptureView {
            remote_cursor_hidden: true,
            ..base
        };
        assert_eq!(
            active_relative_mouse(&hidden),
            Some((OutputId(1), WindowId(7)))
        );

        // Auto-relative setting off suppresses cursor-hidden lock unless manual is on.
        let auto_off = CaptureView {
            auto_relative_mouse: false,
            ..hidden
        };
        assert_eq!(active_relative_mouse(&auto_off), None);

        let manual = CaptureView {
            manual_relative_mouse: true,
            ..auto_off
        };
        assert_eq!(
            active_relative_mouse(&manual),
            Some((OutputId(1), WindowId(7)))
        );

        // Blur or modal drops relative mouse even when manual toggle is set.
        assert_eq!(
            active_relative_mouse(&CaptureView {
                os_focused_output: None,
                ..manual
            }),
            None
        );
        assert_eq!(
            active_relative_mouse(&CaptureView {
                modal_open: true,
                ..manual
            }),
            None
        );
    }

    #[test]
    fn os_fullscreen_reconcile_only_exits_what_cmd_enter_entered() {
        let w1 = WindowId(1);
        // Windowed -> Cmd+Enter enters OS fullscreen and records w1 as owner.
        assert_eq!(
            reconcile_os_fullscreen(None, false, false, Some(w1)),
            (OsFullscreenEffect::Enter, Some(w1))
        );
        // While async Wayland configure or macOS Space animation runs, ownership sticks.
        assert_eq!(
            reconcile_os_fullscreen(Some(w1), true, false, None),
            (OsFullscreenEffect::None, Some(w1))
        );
        // Switching to another workspace keeps OS fullscreen as long as w1 stays fullscreen.
        assert_eq!(
            reconcile_os_fullscreen(Some(w1), true, true, None),
            (OsFullscreenEffect::None, Some(w1))
        );
        // Once w1 leaves fullscreen or closes, owned OS fullscreen exits.
        assert_eq!(
            reconcile_os_fullscreen(Some(w1), false, true, None),
            (OsFullscreenEffect::Exit, None)
        );

        // Already in manual OS fullscreen (green button) -> Cmd+Enter does NOT own it.
        assert_eq!(
            reconcile_os_fullscreen(None, false, true, Some(w1)),
            (OsFullscreenEffect::None, None)
        );
        // Leaving Stage fullscreen leaves manual OS fullscreen untouched.
        assert_eq!(
            reconcile_os_fullscreen(None, false, true, None),
            (OsFullscreenEffect::None, None)
        );
    }

    #[test]
    fn capture_overlay_draw_list_has_hollow_2px_accent_border_y40_banner_and_zero_hit_boxes() {
        let theme = ThemeTokens::dark();
        let with_banner = build_capture_overlay_draw_list(
            (1280.0, 800.0),
            [0.0, 0.0, 1280.0, 800.0],
            0.0,
            Some("INPUT CAPTURED · Ctrl+Alt+Super+Backspace to release"),
            &theme,
        );
        assert!(with_banner.hit_boxes.is_empty());
        assert_eq!(with_banner.rects.len(), 2);
        let border = &with_banner.rects[0];
        assert_eq!(border.rect, [0.0, 0.0, 1280.0, 800.0]);
        assert_eq!(border.fill, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(border.border, theme.accent.0);
        assert_eq!(border.border_width, CAPTURE_BORDER_WIDTH_PX);
        let banner = &with_banner.rects[1];
        assert_eq!(banner.rect[1], CAPTURE_BANNER_Y_PX);
        assert_eq!(with_banner.texts.len(), 1);
        assert!(with_banner.texts[0].text.contains("INPUT CAPTURED"));

        let border_only = build_capture_overlay_draw_list(
            (1280.0, 800.0),
            [100.0, 50.0, 600.0, 400.0],
            6.0,
            None,
            &theme,
        );
        assert!(border_only.hit_boxes.is_empty());
        assert_eq!(border_only.rects.len(), 1);
        assert!(border_only.texts.is_empty());
        assert_eq!(border_only.rects[0].rect, [100.0, 50.0, 600.0, 400.0]);
        assert_eq!(border_only.rects[0].fill, [0.0, 0.0, 0.0, 0.0]);
    }
}
