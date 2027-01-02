//! Who gets a keyboard or pointer event, decided from a read-only view of Stage's state.
//!
//! Each `route_*` function is pure: it takes a small view and returns where the event goes,
//! in precedence order. `input.rs` builds the view and applies the result. A pointer route is
//! a list because several receivers (Settings, the dock, window drags) decide for themselves
//! whether they consume the event; `apply` offers it to each in turn and stops at the first that
//! takes it. A stage that always consumes ends the list.

use glyph_port::Modifiers;
use winit::keyboard::KeyCode;

use glyph_wm::WmAction;

use crate::input::HostKeyCommand;
use crate::keybinds::is_modifier_keycode;

/// What a key event's routing depends on.
#[derive(Clone, Debug, Default)]
pub(super) struct KeyView {
    pub(super) pressed: bool,
    pub(super) repeat: bool,
    pub(super) code: Option<KeyCode>,
    pub(super) mods: Modifiers,
    /// The key's press was taken by Stage, so its release (and repeats) must not leak.
    pub(super) swallowed: bool,
    pub(super) palette_open: bool,
    /// The native Fleet Spawn Modal is open: modal backdrop & text focus.
    pub(super) spawn_modal_open: bool,
    /// The palette is open as the terminal rename prompt.
    pub(super) rename_open: bool,
    /// The right-click context menu is open: it is modal.
    pub(super) context_menu_open: bool,
    pub(super) viewer_open: bool,
    /// File Viewer takes this key (scroll nav, back history, section switch, or search typing).
    pub(super) viewer_key: bool,
    pub(super) guide_open: bool,
    /// Guide takes this key (scroll nav, section switch, or active search typing).
    pub(super) guide_key: bool,
    pub(super) settings_open: bool,
    pub(super) settings_recording: bool,
    pub(super) settings_editing_text: bool,
    /// Settings' fuzzy search takes this key.
    pub(super) settings_search_key: bool,
    /// A Stage UI text input is focused (command palette, Settings inline editor / search,
    /// Guide search, or File Viewer search).
    pub(super) ui_text_focused: bool,
    pub(super) kill_armed: bool,
    pub(super) dock_dragging: bool,
    pub(super) window_dragging: bool,
    /// The host command bound to this chord.
    pub(super) keybind: Option<HostKeyCommand>,
    /// Keyboard focus moved since this key's press reached a window.
    pub(super) focus_moved_since_press: bool,
    /// The focused window got this key's press and not yet its release.
    pub(super) focused_has_press: bool,
    /// Input capture is currently in effect on this output (derived, never stored).
    pub(super) input_captured: bool,
    /// This key matches the configured capture toggle / release chord (`ToggleInputCapture`).
    pub(super) is_capture_toggle: bool,
}

/// Clipboard / line-editing chord intercepted when a Stage UI text field has focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UiTextChord {
    Copy,
    Paste,
    Cut,
    ClearLine,
    /// Swallowed so `Cmd+A`/`Ctrl+A` in a single-line Stage UI text field never triggers a WM chord.
    SelectAll,
}

/// Where a key event goes.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum KeyRoute {
    /// Settings is recording a keybind: every press and release goes there.
    SettingsRecord,
    /// The release of a key whose press Stage took.
    ReleaseSwallowed,
    /// The open context menu takes every press (arrows, `Enter`, `Escape`; others do nothing).
    ContextMenu,
    /// A clipboard or text-editing chord inside a focused Stage UI text field.
    UiTextEdit(UiTextChord),
    /// Settings' inline editor takes the press; a release goes nowhere.
    SettingsEdit,
    /// Escape disarms a pending kill.
    CancelKillArm,
    /// Escape cancels a dock resize or move.
    CancelDockDrag,
    /// Escape cancels a window drag.
    CancelWindowDrag,
    /// A bare Escape closes or clears search in the floating File Viewer modal.
    ViewerEscape,
    /// A bare Escape closes or clears search in the floating Guide window.
    GuideEscape,
    /// A bare Escape closes or backs out of Settings.
    SettingsEscape,
    /// A bound chord runs its host command.
    Keybind(HostKeyCommand),
    /// An auto-repeat of a command that must run once per press (see [`command_repeats`]).
    IgnoreCommandRepeat,
    /// An auto-repeat after focus moved off the window that got the press: dropped until
    /// the key is released, so a held key never carries on into the next window.
    IgnoreMovedRepeat,
    /// The floating File Viewer modal takes the key (scroll, back, section tab, or search).
    Viewer,
    /// The floating Guide window takes the key (scroll, section tab, or search).
    Guide,
    /// Settings' fuzzy search takes the key.
    SettingsSearch,
    /// The command palette takes the press; a release goes nowhere.
    Palette,
    /// The native Fleet Spawn Modal takes the press; a release goes nowhere.
    SpawnModal,
    /// An auto-repeat of a key whose press Stage took.
    IgnoreSwallowedRepeat,
    /// The focused window gets the key.
    Focused,
}

impl KeyRoute {
    /// Whether Stage takes the key's press, so its release and repeats must not leak.
    pub(super) fn swallows_press(&self) -> bool {
        matches!(
            self,
            Self::SettingsRecord
                | Self::ContextMenu
                | Self::UiTextEdit(_)
                | Self::SettingsEdit
                | Self::CancelKillArm
                | Self::CancelDockDrag
                | Self::CancelWindowDrag
                | Self::ViewerEscape
                | Self::GuideEscape
                | Self::SettingsEscape
                | Self::Keybind(_)
                | Self::Viewer
                | Self::Guide
                | Self::SettingsSearch
                | Self::Palette
                | Self::SpawnModal
        )
    }
}

/// Whether holding a chord repeats its command: moving, resizing, and content zoom in/out do.
/// Anything else (a new terminal, a kill, a toggle, zoom reset) runs once per press.
pub(super) fn command_repeats(cmd: &HostKeyCommand) -> bool {
    matches!(
        cmd,
        HostKeyCommand::ContentZoomIn
            | HostKeyCommand::ContentZoomOut
            | HostKeyCommand::Wm(
                WmAction::FocusDir(_)
                    | WmAction::MoveDir(_)
                    | WmAction::MoveFloating { .. }
                    | WmAction::ResizeFloating { .. }
                    | WmAction::ResizeFocusedCoupled { .. }
                    | WmAction::CycleWidthPreset { .. }
                    | WmAction::CycleHeightPreset { .. }
            )
    )
}

/// Detect a clipboard / line-editing chord when a Stage UI text input is focused.
pub(super) fn detect_ui_text_chord(
    code: Option<KeyCode>,
    mods: Modifiers,
    keybind: Option<&HostKeyCommand>,
    is_macos: bool,
) -> Option<UiTextChord> {
    if matches!(keybind, Some(HostKeyCommand::Copy)) {
        return Some(UiTextChord::Copy);
    }
    if matches!(keybind, Some(HostKeyCommand::Paste)) {
        return Some(UiTextChord::Paste);
    }
    let primary_mod = if is_macos {
        mods.super_key && !mods.ctrl && !mods.alt
    } else {
        mods.ctrl && !mods.super_key && !mods.alt
    };
    if primary_mod && !mods.shift {
        match code {
            Some(KeyCode::KeyC) => return Some(UiTextChord::Copy),
            Some(KeyCode::KeyV) => return Some(UiTextChord::Paste),
            Some(KeyCode::KeyX) => return Some(UiTextChord::Cut),
            Some(KeyCode::KeyA) => return Some(UiTextChord::SelectAll),
            Some(KeyCode::Backspace) if is_macos => return Some(UiTextChord::ClearLine),
            _ => {}
        }
    }
    if mods.ctrl && !mods.super_key && !mods.alt && !mods.shift && code == Some(KeyCode::KeyU) {
        return Some(UiTextChord::ClearLine);
    }
    None
}

/// Route a key event. `dismiss_notice` is whether the press also dismisses a transient notice.
pub(super) fn route_key(v: &KeyView) -> (KeyRoute, bool) {
    route_key_for_os(v, cfg!(target_os = "macos"))
}

pub(super) fn route_key_for_os(v: &KeyView, is_macos: bool) -> (KeyRoute, bool) {
    let dismiss_notice = v.pressed && !v.palette_open && !v.code.is_some_and(is_modifier_keycode);
    if v.settings_recording && !v.palette_open {
        return (KeyRoute::SettingsRecord, false);
    }
    // Whatever Stage has opened since the press: a remote machine would hold the key down.
    if !v.pressed && v.focused_has_press {
        return (KeyRoute::Focused, false);
    }
    if !v.pressed && v.swallowed {
        return (KeyRoute::ReleaseSwallowed, false);
    }
    // Input capture: every key goes straight to the captured stream except the one release chord.
    // Runs above kill-arm, dock-drag, window-drag Escape and all other Stage keybinds.
    if v.input_captured {
        if v.pressed && v.is_capture_toggle {
            if v.repeat {
                return (KeyRoute::IgnoreCommandRepeat, dismiss_notice);
            }
            return (
                KeyRoute::Keybind(HostKeyCommand::ToggleInputCapture),
                dismiss_notice,
            );
        }
        if v.pressed && v.repeat && v.focus_moved_since_press {
            return (KeyRoute::IgnoreMovedRepeat, dismiss_notice);
        }
        if v.pressed && v.repeat && v.swallowed {
            return (KeyRoute::IgnoreSwallowedRepeat, dismiss_notice);
        }
        return (KeyRoute::Focused, dismiss_notice);
    }
    // macOS app-lifecycle shortcuts (`QuitStage` / `HideStage`) work regardless of what modal,
    // context menu, or text input Stage has open (only Settings keybind recording and active
    // desktop capture above take precedence).
    if v.pressed {
        if let Some(cmd @ (HostKeyCommand::QuitStage | HostKeyCommand::HideStage)) = &v.keybind {
            if v.repeat {
                return (KeyRoute::IgnoreCommandRepeat, dismiss_notice);
            }
            return (KeyRoute::Keybind(cmd.clone()), dismiss_notice);
        }
    }
    // The menu is modal and topmost: no key reaches a window, a chord or an arm under it.
    if v.pressed && v.context_menu_open && !v.palette_open {
        return (KeyRoute::ContextMenu, dismiss_notice);
    }
    // Escape in the rename prompt cancels the rename before anything else it could mean.
    if v.pressed && v.rename_open && v.code == Some(KeyCode::Escape) {
        return (KeyRoute::Palette, dismiss_notice);
    }
    if v.pressed && v.ui_text_focused {
        if let Some(chord) = detect_ui_text_chord(v.code, v.mods, v.keybind.as_ref(), is_macos) {
            if v.repeat {
                return (KeyRoute::IgnoreCommandRepeat, dismiss_notice);
            }
            return (KeyRoute::UiTextEdit(chord), dismiss_notice);
        }
    }
    if v.spawn_modal_open && !v.palette_open {
        return (KeyRoute::SpawnModal, dismiss_notice);
    }
    if v.settings_editing_text && !v.palette_open {
        return (KeyRoute::SettingsEdit, false);
    }
    if v.pressed {
        let escape = v.code == Some(KeyCode::Escape);
        if escape && v.kill_armed {
            return (KeyRoute::CancelKillArm, dismiss_notice);
        }
        if escape && v.dock_dragging {
            return (KeyRoute::CancelDockDrag, dismiss_notice);
        }
        if escape && v.window_dragging {
            return (KeyRoute::CancelWindowDrag, dismiss_notice);
        }
        let bare = !(v.mods.ctrl || v.mods.alt || v.mods.shift || v.mods.super_key);
        if escape && !v.palette_open && v.viewer_open && bare {
            return (KeyRoute::ViewerEscape, dismiss_notice);
        }
        if escape && !v.palette_open && v.guide_open && bare {
            return (KeyRoute::GuideEscape, dismiss_notice);
        }
        if escape && !v.palette_open && v.settings_open && bare {
            return (KeyRoute::SettingsEscape, dismiss_notice);
        }
        if let (Some(_), Some(cmd)) = (v.code, &v.keybind) {
            if v.repeat && !command_repeats(cmd) {
                return (KeyRoute::IgnoreCommandRepeat, dismiss_notice);
            }
            return (KeyRoute::Keybind(cmd.clone()), dismiss_notice);
        }
        if !v.palette_open && v.viewer_key {
            return (KeyRoute::Viewer, dismiss_notice);
        }
        if !v.palette_open && v.guide_key {
            return (KeyRoute::Guide, dismiss_notice);
        }
        if !v.palette_open && v.settings_search_key {
            return (KeyRoute::SettingsSearch, dismiss_notice);
        }
    }
    if v.palette_open {
        return (KeyRoute::Palette, dismiss_notice);
    }
    if v.pressed && v.repeat && v.focus_moved_since_press {
        return (KeyRoute::IgnoreMovedRepeat, dismiss_notice);
    }
    if v.pressed && v.repeat && v.swallowed {
        return (KeyRoute::IgnoreSwallowedRepeat, dismiss_notice);
    }
    (KeyRoute::Focused, dismiss_notice)
}

/// What a mouse button event's routing depends on.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ButtonView {
    pub(super) pressed: bool,
    /// The left button.
    pub(super) left: bool,
    /// The right button.
    pub(super) right: bool,
    pub(super) alt: bool,
    pub(super) shift: bool,
    pub(super) super_key: bool,
    pub(super) palette_open: bool,
    /// The native Fleet Spawn Modal is open: modal backdrop absorbs all button events.
    pub(super) spawn_modal_open: bool,
    /// The right-click context menu is open: it is modal.
    pub(super) context_menu_open: bool,
    /// The context menu took this button's press: its release is the menu's too.
    pub(super) context_release_captured: bool,
    /// The WM chord (`Mod`) is held: a right press is a window move or resize, never the menu.
    pub(super) wm_chord: bool,
    /// The pointer is on a window's title bar.
    pub(super) over_title_bar: bool,
    /// The pointer is on a terminal's body.
    pub(super) over_terminal_body: bool,
    /// That terminal's program asked for mouse reports (`MouseTracking` is not `Off`).
    pub(super) terminal_reports_mouse: bool,
    /// File Viewer is open and drawn on this output.
    pub(super) viewer_here: bool,
    /// Guide is open and drawn on this output.
    pub(super) guide_here: bool,
    /// Settings is open and drawn on this output.
    pub(super) settings_here: bool,
    /// A template card or the PerfHud took the last left press.
    pub(super) overlay_captured: bool,
    /// A `Ctrl`/`Cmd+Click` on a terminal link took the last left press (swallow its release).
    pub(super) link_click_captured: bool,
    /// `Ctrl` or `Cmd`/`Super` is held on a left press (eligible for terminal link click).
    pub(super) link_click_candidate: bool,
    /// The dock is mid resize, move or press.
    pub(super) dock_pointer_active: bool,
    /// A template card is under the pointer.
    pub(super) over_template: bool,
    /// The PerfHud card (or its close button) is under the pointer.
    pub(super) over_perf_hud: bool,
    /// The empty-viewport `+ Terminal` button is under the pointer.
    pub(super) over_empty_cue_button: bool,
    /// An Alt+drag orbit is under way.
    pub(super) orbiting: bool,
    pub(super) window_dragging: bool,
    /// A Wayland popup is under the pointer.
    pub(super) over_popup: bool,
    /// The output still has a window.
    pub(super) has_screen: bool,
    /// Capture is in effect and this button event targets the captured desktop stream (fullscreen,
    /// relative-locked, inside the captured body, or releasing a button held on the stream).
    pub(super) captured_surface: bool,
}

/// A receiver offered a mouse button event, in precedence order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ButtonStage {
    /// The command palette is modal: it takes every button event.
    Palette,
    /// The Fleet Spawn Modal is modal: it takes every button event.
    SpawnModal,
    /// The open context menu is modal: a press runs a row or dismisses it; a release it
    /// captured ends there.
    ContextMenu,
    /// Forward directly to the captured `desk://` stream (bypasses Stage pointer steals and
    /// supports multiple buttons held simultaneously).
    CapturedSurface,
    /// File Viewer ends its own drag or capture on release, if it has one.
    ViewerRelease,
    /// Guide ends its own drag or capture on release, if it has one.
    GuideRelease,
    /// Settings ends its own drag or capture on release, if it has one.
    SettingsRelease,
    /// The release that ends a template or PerfHud capture.
    OverlayCaptureRelease,
    /// The release that ends a captured terminal link click (prevents mouse-up leaking to TUIs).
    TerminalLinkRelease,
    /// The dock ends its resize, move or press on release, if it has one.
    DockRelease,
    /// A press inside the File Viewer modal.
    ViewerPress,
    /// A press inside the Guide window.
    GuidePress,
    /// A press inside the Settings window.
    SettingsPress,
    /// A template card under the pointer.
    Template,
    /// The PerfHud card under the pointer.
    PerfHud,
    /// A press on the dock.
    DockPress,
    /// A left-click on the calm empty-viewport `+ Terminal` button.
    EmptyViewportCue,
    /// Alt+left press starts an orbit.
    OrbitStart,
    /// The left release that ends an orbit.
    OrbitEnd,
    /// `Ctrl`/`Cmd+Left-Click` on a terminal link (bypasses window drags and `MouseTracking` TUIs).
    TerminalLinkClick,
    /// A right press that opens the context menu on a window (see [`opens_context_menu`]).
    ContextMenuOpen,
    /// A press that may start a window move or resize.
    DragPress,
    /// The release that ends a window move or resize.
    DragRelease,
    /// Popups, windows, title bars and the canvas.
    Router,
}

pub(super) fn route_button(v: &ButtonView) -> Vec<ButtonStage> {
    use ButtonStage as S;
    if v.palette_open {
        return vec![S::Palette];
    }
    if v.context_menu_open || (!v.pressed && v.context_release_captured) {
        return vec![S::ContextMenu];
    }
    if v.spawn_modal_open {
        return vec![S::SpawnModal];
    }
    if v.captured_surface {
        return vec![S::CapturedSurface];
    }
    let mut stages = Vec::new();
    if !v.pressed {
        stages.push(S::ViewerRelease);
        stages.push(S::GuideRelease);
        stages.push(S::SettingsRelease);
        if v.left && v.overlay_captured {
            stages.push(S::OverlayCaptureRelease);
            return stages;
        }
        if v.left && v.link_click_captured {
            stages.push(S::TerminalLinkRelease);
            return stages;
        }
        if v.dock_pointer_active {
            stages.push(S::DockRelease);
        }
    }
    if v.pressed && v.viewer_here {
        stages.push(S::ViewerPress);
    }
    if v.pressed && v.guide_here {
        stages.push(S::GuidePress);
    }
    if v.pressed && v.settings_here {
        stages.push(S::SettingsPress);
    }
    if v.over_template {
        stages.push(S::Template);
        return stages;
    }
    if v.over_perf_hud {
        stages.push(S::PerfHud);
        return stages;
    }
    if v.pressed {
        stages.push(S::DockPress);
    }
    if v.pressed && v.left && v.over_empty_cue_button && !v.over_popup {
        stages.push(S::EmptyViewportCue);
    }
    if v.left && v.alt && !v.super_key && !v.shift && v.pressed {
        stages.push(S::OrbitStart);
        return stages;
    }
    if v.left && !v.pressed && v.orbiting {
        stages.push(S::OrbitEnd);
        return stages;
    }
    if !v.has_screen {
        return stages;
    }
    if v.pressed && v.left && v.link_click_candidate && !v.over_popup {
        stages.push(S::TerminalLinkClick);
    }
    if opens_context_menu(v) {
        stages.push(S::ContextMenuOpen);
        return stages;
    }
    if v.pressed && !v.over_popup {
        stages.push(S::DragPress);
    } else if !v.pressed && v.window_dragging {
        stages.push(S::DragRelease);
    }
    stages.push(S::Router);
    stages
}

/// Whether a button press on a window opens Stage's context menu: a right press on a title bar,
/// or on a terminal's body unless its program asked for mouse reports (then the click is the
/// program's; `Shift` takes it back, as it does for selection). Never with the WM chord held
/// (that right press resizes) or over a Wayland popup.
pub(super) fn opens_context_menu(v: &ButtonView) -> bool {
    v.pressed
        && v.right
        && !v.wm_chord
        && !v.over_popup
        && !v.window_dragging
        && !v.orbiting
        && (v.over_title_bar || (v.over_terminal_body && (!v.terminal_reports_mouse || v.shift)))
}

/// What a pointer move's routing depends on.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MotionView {
    pub(super) palette_open: bool,
    pub(super) spawn_modal_open: bool,
    /// The context menu is open: the move only selects its row under the pointer.
    pub(super) context_menu_open: bool,
    pub(super) viewer_here: bool,
    pub(super) viewer_open: bool,
    /// File Viewer is dragging its window or holds the pointer.
    pub(super) viewer_captured: bool,
    pub(super) guide_here: bool,
    pub(super) guide_open: bool,
    /// Guide is dragging its window or holds the pointer.
    pub(super) guide_captured: bool,
    pub(super) settings_here: bool,
    pub(super) settings_open: bool,
    /// Settings is dragging its window or holds the pointer.
    pub(super) settings_captured: bool,
    /// An Alt+drag orbit started on this output.
    pub(super) orbiting_here: bool,
    pub(super) dock_pointer_active: bool,
    pub(super) window_dragging: bool,
    /// Capture is in effect and this motion targets the captured desktop stream.
    pub(super) captured_surface: bool,
}

/// A receiver offered a pointer move, in precedence order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MotionStage {
    /// The palette is open: the move only updates the pointer position.
    Palette,
    /// The Fleet Spawn Modal is open: updates hover cursor over modal controls.
    SpawnModal,
    /// The context menu is open: the move selects the row under the pointer.
    ContextMenu,
    /// Forward directly to the captured `desk://` stream (or suppress while relative-locked).
    CapturedSurface,
    /// File Viewer's own drag or capture.
    ViewerCapture,
    /// Guide's own drag or capture.
    GuideCapture,
    /// Settings' own drag or capture.
    SettingsCapture,
    /// The orbit follows the pointer.
    Orbit,
    /// The dock's resize or move follows the pointer.
    DockDrag,
    /// The window move or resize follows the pointer.
    WindowDrag,
    /// Hovering the File Viewer modal.
    ViewerHover,
    /// Hovering the Guide window.
    GuideHover,
    /// Hovering the Settings window.
    SettingsHover,
    /// Hover cursors and pointer focus for popups, windows, the dock and the canvas.
    Hover,
}

pub(super) fn route_motion(v: &MotionView) -> Vec<MotionStage> {
    use MotionStage as S;
    if v.palette_open {
        return vec![S::Palette];
    }
    if v.context_menu_open {
        return vec![S::ContextMenu];
    }
    if v.spawn_modal_open {
        return vec![S::SpawnModal];
    }
    if v.captured_surface {
        return vec![S::CapturedSurface];
    }
    let mut stages = Vec::new();
    if v.viewer_here && v.viewer_captured {
        stages.push(S::ViewerCapture);
    }
    if v.guide_here && v.guide_captured {
        stages.push(S::GuideCapture);
    }
    if v.settings_here && v.settings_captured {
        stages.push(S::SettingsCapture);
    }
    if v.orbiting_here {
        stages.push(S::Orbit);
        return stages;
    }
    if v.dock_pointer_active {
        stages.push(S::DockDrag);
        return stages;
    }
    if v.window_dragging {
        stages.push(S::WindowDrag);
        return stages;
    }
    if v.viewer_here && v.viewer_open {
        stages.push(S::ViewerHover);
    }
    if v.guide_here && v.guide_open {
        stages.push(S::GuideHover);
    }
    if v.settings_here && v.settings_open {
        stages.push(S::SettingsHover);
    }
    stages.push(S::Hover);
    stages
}

/// What a wheel event's routing depends on.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WheelView {
    pub(super) palette_open: bool,
    pub(super) spawn_modal_open: bool,
    /// The context menu is open: the wheel goes nowhere.
    pub(super) context_menu_open: bool,
    /// File Viewer is open and drawn on this output.
    pub(super) viewer_here: bool,
    /// Guide is open and drawn on this output.
    pub(super) guide_here: bool,
    /// Settings is open and drawn on this output.
    pub(super) settings_here: bool,
    pub(super) alt: bool,
    pub(super) has_screen: bool,
    /// Capture is in effect and this wheel event targets the captured desktop stream.
    pub(super) captured_surface: bool,
}

/// A receiver offered a wheel event, in precedence order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WheelStage {
    /// The modal Command Palette consumes every wheel event while open (scrolling its list and
    /// blocking windows underneath).
    Palette,
    /// Forward directly to the captured `desk://` stream (bypasses Dock scroll and Alt+zoom).
    CapturedSurface,
    /// The File Viewer modal scrolls when the pointer is over it.
    Viewer,
    /// The guide window scrolls when the pointer is over it.
    Guide,
    /// The settings window scrolls when the pointer is over it.
    Settings,
    /// The dock's lists scroll when the pointer is over them.
    Dock,
    /// Alt+wheel zooms the 3D camera.
    AltZoom,
    /// Popups and windows under the pointer.
    Router,
}

pub(super) fn route_wheel(v: &WheelView) -> Vec<WheelStage> {
    use WheelStage as S;
    if v.palette_open {
        return vec![S::Palette];
    }
    if v.context_menu_open || v.spawn_modal_open {
        return Vec::new();
    }
    if v.captured_surface {
        return vec![S::CapturedSurface];
    }
    let mut stages = Vec::new();
    if v.viewer_here {
        stages.push(S::Viewer);
    }
    if v.guide_here {
        stages.push(S::Guide);
    }
    if v.settings_here {
        stages.push(S::Settings);
    }
    stages.push(S::Dock);
    if v.alt {
        stages.push(S::AltZoom);
        return stages;
    }
    if v.has_screen {
        stages.push(S::Router);
    }
    stages
}

#[cfg(test)]
mod tests;
