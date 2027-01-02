//! Pure capture state derivation and OS-fullscreen ownership rules for streamed desktops
//! (`desk://`).
//!
//! Capture intent (`StageApp::input_capture`) is stored once; whether capture or relative mouse
//! lock is currently in effect is always derived from [`CaptureView`] so OS blur, modals, and
//! macOS Space animations pause and resume capture automatically without scattered exit hooks.

use glyph_wm::{OutputId, WindowId};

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
/// - Entering Stage fullscreen takes OS fullscreen only if the output is not already OS-fullscreen
///   (manual green-button fullscreen is never stolen or later undone).
/// - While Stage fullscreen stays active, ownership is preserved across asynchronous Wayland
///   configure and macOS Space animations.
/// - Leaving Stage fullscreen exits OS fullscreen only if `Cmd+Enter` was what entered it.
#[must_use]
pub(in crate::app) const fn reconcile_os_fullscreen(
    stage_fullscreen_active: bool,
    os_fullscreen_now: bool,
    owned_by_cmd_enter: bool,
    just_entered_stage_fullscreen: bool,
) -> (OsFullscreenEffect, bool) {
    if stage_fullscreen_active {
        if just_entered_stage_fullscreen && !os_fullscreen_now {
            (OsFullscreenEffect::Enter, true)
        } else {
            (OsFullscreenEffect::None, owned_by_cmd_enter)
        }
    } else if owned_by_cmd_enter {
        (OsFullscreenEffect::Exit, false)
    } else {
        (OsFullscreenEffect::None, false)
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
        // Windowed -> Cmd+Enter enters OS fullscreen and takes ownership.
        assert_eq!(
            reconcile_os_fullscreen(true, false, false, true),
            (OsFullscreenEffect::Enter, true)
        );
        // While async Wayland configure or macOS Space animation runs, ownership sticks.
        assert_eq!(
            reconcile_os_fullscreen(true, false, true, false),
            (OsFullscreenEffect::None, true)
        );
        // Leaving Stage fullscreen exits owned OS fullscreen.
        assert_eq!(
            reconcile_os_fullscreen(false, true, true, false),
            (OsFullscreenEffect::Exit, false)
        );

        // Already in manual OS fullscreen (green button) -> Cmd+Enter does NOT own it.
        assert_eq!(
            reconcile_os_fullscreen(true, true, false, true),
            (OsFullscreenEffect::None, false)
        );
        // Leaving Stage fullscreen leaves manual OS fullscreen untouched.
        assert_eq!(
            reconcile_os_fullscreen(false, true, false, false),
            (OsFullscreenEffect::None, false)
        );
    }
}
