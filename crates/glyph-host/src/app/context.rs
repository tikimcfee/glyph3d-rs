//! The right-click context menu and the terminal rename prompt, applied to the app.
//!
//! `crate::context_menu` holds the menu's state and rows; `app/input/route.rs` decides when a
//! right-click opens it and that it is modal while open; this file gathers the facts it shows,
//! runs what it returns, and renames terminals. A terminal's label is termd's (protocol 1.13
//! `set_label`): Stage asks for the change and shows the `labeled` event that comes back, so a
//! rename from `g3d rename` or another client shows the same way.

use std::time::Instant;

use glam::Vec2;
use glyph_port::MouseButton;
use glyph_ui::{build_context_menu, context_menu_rect, parse_context_menu_hit};
use glyph_wm::{OutputId, Rect2D, SplitPlacement, WindowId, WmAction};
use term_session::Target;

use super::terminals::group_key;
use super::{PasteTarget, StageApp};
use crate::clipboard::ClipboardTarget;
use crate::context_menu::{MenuAction, MenuOutcome, MenuTarget, TargetFacts};
use crate::input::{resolve_hit, HoverOwner};
use crate::kill_arm::{ArmedKillTarget, KillArmOutcome};
use crate::palette::RenamePrompt;
use crate::providers::HostProvider;

/// What a right-click on a window lands on, as far as the menu is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextSpot {
    /// A window's title bar: the menu, whatever the window shows.
    TitleBar(WindowId),
    /// A terminal's body; `reports_mouse` when its program asked for mouse reports.
    TerminalBody {
        window: WindowId,
        reports_mouse: bool,
    },
}

impl StageApp {
    /// What a right-click at `pt` on `output_id` would open the menu on, before any routing.
    pub(super) fn context_spot(&self, output_id: OutputId, pt: Vec2) -> Option<ContextSpot> {
        let screen = self.screens.get(output_id)?;
        let popups = self.active_popup_hit_regions(output_id);
        let (owner, _, _) = resolve_hit(
            output_id,
            pt,
            screen.logical_size,
            &screen.camera,
            &self.wm,
            super::output::hit_regions(&self.outputs, output_id),
            &popups,
            self.live_config.theme.titlebar_height,
        );
        match owner? {
            HoverOwner::WindowTitleBar(win) => Some(ContextSpot::TitleBar(win)),
            HoverOwner::WindowSurface(win, sid) => match self.providers.get(&sid)? {
                // A popup is the client's own surface, even over a terminal.
                HostProvider::Terminal(t) if self.wm.surface_window.get(&sid) == Some(&win) => {
                    Some(ContextSpot::TerminalBody {
                        window: win,
                        reports_mouse: t.reports_mouse(),
                    })
                }
                _ => None,
            },
            HoverOwner::HudLayer(_) => None,
        }
    }

    /// Opens the menu at `pt` on `output_id` for `target`. Right-clicking a window focuses it
    /// first, so what the menu does lands where the user is looking.
    pub(super) fn open_context_menu(&mut self, output_id: OutputId, pt: Vec2, target: MenuTarget) {
        if let MenuTarget::Window(win) = &target {
            if self.wm.seat.keyboard_focus != Some(*win) {
                self.focus_and_raise(*win);
                self.drain_wm_effects();
            }
        }
        let Some(facts) = self.context_facts(output_id, &target) else {
            return;
        };
        self.close_context_menu();
        self.dismiss_grabbing_popups_except(None);
        self.settings.on_blur();
        self.guide.on_blur();
        self.viewer.on_blur();
        self.leave_hover();
        self.clear_hovered_terminal_link();
        self.set_output_cursor(output_id, winit::window::CursorIcon::Default);
        self.context_menu
            .open(output_id, (pt.x, pt.y), target, &facts);
        self.sync_capture_state();
        self.screens.mark_redraw_all();
    }

    /// Closes the menu; a kill it armed and did not confirm is disarmed.
    pub(super) fn close_context_menu(&mut self) {
        let Some(target) = self.context_menu.close() else {
            return;
        };
        self.finish_context_menu_close(&target);
        self.sync_capture_state();
    }

    fn finish_context_menu_close(&mut self, target: &MenuTarget) {
        if let Some(kill) = self.menu_kill_target(target) {
            if self.kill_arm.cancel_target(&kill) {
                tracing::info!(target: "glyph_host::action", "context menu closed: kill disarmed");
            }
        }
        self.screens.mark_redraw_all();
    }

    /// Re-reads the menu's target so its rows are current (a selection made, a kill armed or
    /// expired); closes it when the target is gone.
    pub(super) fn refresh_context_menu(&mut self) {
        let Some(menu_output) = self.context_menu.output() else {
            return;
        };
        let Some(target) = self.context_menu.target().cloned() else {
            return;
        };
        match self.context_facts(menu_output, &target) {
            Some(facts) => self.context_menu.refresh(&facts),
            None => {
                let _ = self.context_menu.close();
            }
        }
    }

    /// Cross-output move targets for `window` when the context menu was opened on `menu_output`.
    /// Empty in single-output mode (preserving identical menus).
    fn move_targets_for_window(
        &self,
        menu_output: OutputId,
        window: Option<WindowId>,
    ) -> Vec<(OutputId, String)> {
        if self.wm.outputs.len() <= 1 {
            return Vec::new();
        }
        let Some(win_id) = window else {
            return Vec::new();
        };
        let Some(win_output) = self.output_of_window(win_id) else {
            return Vec::new();
        };
        if win_output != menu_output {
            return vec![(menu_output, "Move Here".to_owned())];
        }
        self.wm
            .outputs
            .values()
            .filter(|o| o.id != win_output)
            .map(|o| (o.id, format!("Move to {}", o.name)))
            .collect()
    }

    /// What the menu shows for `target` on `menu_output`; `None` once it is gone.
    fn context_facts(&self, menu_output: OutputId, target: &MenuTarget) -> Option<TargetFacts> {
        let now = Instant::now();
        let z_stack_facts = |win: WindowId, from_dock: bool| {
            let siblings = self.wm.z_stack_siblings(win);
            let in_z_stack = siblings.len() >= 2;
            let z_stack_restack_label = (!in_z_stack)
                .then(|| {
                    self.wm
                        .windows
                        .get(&win)
                        .and_then(|w| w.z_stack_home)
                        .filter(|h| self.wm.windows.contains_key(h))
                        .map(|h| self.z_stack_short_label(h))
                })
                .flatten();
            let fleet = self.fleet.view();
            let can_open_chat = !in_z_stack
                && !self.wm.is_floating_window(win)
                && self.find_agent_chat_for_window(win).is_none()
                && self.match_fleet_agent_for_window(&fleet, win).is_some();
            let z_stack_attach_target = if !from_dock
                && !in_z_stack
                && z_stack_restack_label.is_none()
                && self.wm.windows.get(&win).is_some_and(|w| !w.flags.floating)
            {
                self.wm
                    .window_workspace
                    .get(&win)
                    .and_then(|ws_id| self.wm.workspaces.get(ws_id))
                    .and_then(|ws| {
                        let mut front_tiled = Vec::new();
                        ws.layout.for_each_window(&mut |wid| {
                            if self
                                .wm
                                .windows
                                .get(&wid)
                                .is_some_and(|w| w.z_stack_depth == 0)
                            {
                                front_tiled.push(wid);
                            }
                        });
                        let idx = front_tiled.iter().position(|&wid| wid == win)?;
                        let neighbor = if idx > 0 {
                            Some(front_tiled[idx - 1])
                        } else {
                            front_tiled.get(idx + 1).copied()
                        }?;
                        Some((neighbor, self.z_stack_short_label(neighbor)))
                    })
            } else {
                None
            };
            (
                can_open_chat,
                in_z_stack,
                z_stack_restack_label,
                z_stack_attach_target,
            )
        };
        match target {
            MenuTarget::Window(win) | MenuTarget::DockWindow(win) => {
                let surface = self.wm.windows.get(win)?.surface;
                let term = match self.providers.get(&surface) {
                    Some(HostProvider::Terminal(t)) => Some(t),
                    _ => None,
                };
                let title = self.wm.windows.get(win).map(|w| w.title.clone());
                let from_dock = matches!(target, MenuTarget::DockWindow(_));
                let (can_open_chat, in_z_stack, z_stack_restack_label, z_stack_attach_target) =
                    z_stack_facts(*win, from_dock);
                Some(TargetFacts {
                    title: match term {
                        Some(t) => terminal_heading(title.as_deref(), t.target(), t.id()),
                        None => title.unwrap_or_default(),
                    },
                    window: Some(*win),
                    focused: self.wm.seat.keyboard_focus == Some(*win),
                    terminal_window: term.is_some(),
                    has_selection: term.is_some_and(|t| t.has_selection()),
                    terminal: term.is_some(),
                    kill_armed: self.kill_arm.armed_target(now)
                        == Some(&self.window_kill_target(*win)),
                    from_dock,
                    move_targets: self.move_targets_for_window(menu_output, Some(*win)),
                    can_open_chat,
                    in_z_stack,
                    z_stack_restack_label,
                    z_stack_attach_target,
                })
            }
            MenuTarget::DockTerminal(key) => {
                let (group, id) = self.terms.terminal_key(key)?;
                let info = self.terms.terminals_of(&group).iter().find(|t| t.id == id);
                let sid = self.terminal_surface(&group, &id);
                if info.is_none() && sid.is_none() {
                    return None;
                }
                let window = sid.and_then(|s| self.wm.surface_window.get(&s).copied());
                let term = sid.and_then(|s| match self.providers.get(&s) {
                    Some(HostProvider::Terminal(t)) => Some(t),
                    _ => None,
                });
                let shown = info.map(|i| {
                    if i.label.trim().is_empty() {
                        i.title.clone()
                    } else {
                        i.label.clone()
                    }
                });
                let (can_open_chat, in_z_stack, z_stack_restack_label, z_stack_attach_target) =
                    window.map_or((false, false, None, None), |w| z_stack_facts(w, true));
                Some(TargetFacts {
                    title: terminal_heading(shown.as_deref(), &group, &id),
                    window,
                    focused: window.is_some() && self.wm.seat.keyboard_focus == window,
                    terminal_window: window.is_some(),
                    has_selection: term.is_some_and(|t| t.has_selection()),
                    terminal: true,
                    kill_armed: self.kill_arm.armed_target(now)
                        == Some(&ArmedKillTarget::Terminal(group, id)),
                    from_dock: true,
                    move_targets: self.move_targets_for_window(menu_output, window),
                    can_open_chat,
                    in_z_stack,
                    z_stack_restack_label,
                    z_stack_attach_target,
                })
            }
        }
    }

    /// The window a menu target shows in, if any.
    fn menu_window(&self, target: &MenuTarget) -> Option<WindowId> {
        match target {
            MenuTarget::Window(win) | MenuTarget::DockWindow(win) => {
                self.wm.windows.contains_key(win).then_some(*win)
            }
            MenuTarget::DockTerminal(key) => {
                let (group, id) = self.terms.terminal_key(key)?;
                let sid = self.terminal_surface(&group, &id)?;
                self.wm.surface_window.get(&sid).copied()
            }
        }
    }

    /// The terminal (group and id) window `win` shows, if it shows one.
    pub(super) fn window_terminal(&self, win: WindowId) -> Option<(Target, String)> {
        self.menu_terminal(&MenuTarget::Window(win))
    }

    /// The terminal (group and id) behind a menu target, if any.
    fn menu_terminal(&self, target: &MenuTarget) -> Option<(Target, String)> {
        match target {
            MenuTarget::Window(win) | MenuTarget::DockWindow(win) => {
                let sid = self.wm.windows.get(win)?.surface;
                match self.providers.get(&sid)? {
                    HostProvider::Terminal(t) => Some((t.target().clone(), t.id().to_owned())),
                    _ => None,
                }
            }
            MenuTarget::DockTerminal(key) => self.terms.terminal_key(key),
        }
    }

    /// What the menu's Kill arms for `target`: the same target `Mod+X` and the dock's × arm.
    fn menu_kill_target(&self, target: &MenuTarget) -> Option<ArmedKillTarget> {
        if let Some(win) = self.menu_window(target) {
            return Some(self.window_kill_target(win));
        }
        self.menu_terminal(target)
            .map(|(group, id)| ArmedKillTarget::Terminal(group, id))
    }

    /// Hands a key press to the open menu.
    pub(super) fn context_menu_key(
        &mut self,
        output_id: OutputId,
        input: &glyph_port::SurfaceInput,
    ) {
        let outcome = self.context_menu.handle_key(input);
        self.apply_context_outcome(output_id, outcome);
    }

    /// A button event while the menu is open: a press on an enabled row runs it, a press
    /// elsewhere closes the menu. The press is the menu's either way, and so is its release.
    pub(super) fn context_menu_button(
        &mut self,
        output_id: OutputId,
        pt: Vec2,
        pressed: bool,
        btn: MouseButton,
    ) {
        if !pressed {
            if self.context_capture == Some(btn) {
                self.context_capture = None;
            }
            return;
        }
        self.context_capture = Some(btn);
        let row = self.context_menu_hit(output_id, pt);
        match row {
            Some(Some(row)) if btn == MouseButton::Left => {
                let outcome = self.context_menu.activate(row);
                self.apply_context_outcome(output_id, outcome);
            }
            // On the card (non-left click or not on an enabled row): nothing.
            Some(_) => {}
            None => self.close_context_menu(),
        }
    }

    /// The pointer moved while the menu is open: the row under it is selected.
    pub(super) fn context_menu_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let row = self.context_menu_hit(output_id, pt).flatten();
        if self.context_menu.hover(row) {
            self.screens.mark_redraw_all();
        }
    }

    /// `Some(row)` when `pt` is on the menu's card (`row`: the enabled row there), `None` off it.
    fn context_menu_hit(&self, output_id: OutputId, pt: Vec2) -> Option<Option<usize>> {
        if self.context_menu.output() != Some(output_id) {
            return None;
        }
        let layer = self.context_menu_layer;
        let region = super::output::hit_regions(&self.outputs, output_id)
            .iter()
            .find(|r| r.layer_id == layer)?;
        if !region.rect.contains(pt) {
            return None;
        }
        Some(
            region
                .draw_list
                .hit_test(pt.x - region.rect.x, pt.y - region.rect.y)
                .and_then(parse_context_menu_hit),
        )
    }

    fn apply_context_outcome(&mut self, output_id: OutputId, outcome: MenuOutcome) {
        match outcome {
            MenuOutcome::Ignored => {}
            MenuOutcome::Updated => self.screens.mark_redraw_all(),
            MenuOutcome::Closed(target) => self.finish_context_menu_close(&target),
            MenuOutcome::Run(action) => self.run_context_action(output_id, action),
        }
    }

    /// Runs `action` on the menu's target. The menu closes, except while a kill it armed waits
    /// for its second click.
    fn run_context_action(&mut self, output_id: OutputId, action: MenuAction) {
        let Some(target) = self.context_menu.target().cloned() else {
            return;
        };
        tracing::info!(target: "glyph_host::action", ?target, ?action, "context menu action");
        self.dismiss_transient_notice_on_user_action();
        let window = self.menu_window(&target);
        let surface = window.and_then(|w| self.wm.windows.get(&w).map(|w| w.surface));
        if action == MenuAction::Kill {
            let Some(kill) = self.menu_kill_target(&target) else {
                self.close_context_menu();
                return;
            };
            match self.kill_arm.trigger(kill.clone(), Instant::now()) {
                KillArmOutcome::Armed(_) => {
                    self.refresh_context_menu();
                    self.screens.mark_redraw_all();
                    return;
                }
                KillArmOutcome::Confirmed(_) => {
                    let _ = self.context_menu.close();
                    match (window, kill) {
                        (Some(win), _) => self.permanently_kill_window(win),
                        (None, ArmedKillTarget::Terminal(group, id)) => {
                            self.kill_terminal(&group, &id);
                        }
                        (None, _) => {}
                    }
                    self.screens.mark_redraw_all();
                    return;
                }
            }
        }
        self.close_context_menu();
        match action {
            MenuAction::Copy => {
                let copied = surface.and_then(|sid| match self.providers.get_mut(&sid) {
                    Some(HostProvider::Terminal(t)) => t.copy_and_clear_selection(),
                    _ => None,
                });
                if let Some(text) = copied {
                    self.write_stage_clipboard(text);
                }
            }
            MenuAction::Paste => {
                if let Some(sid) = surface {
                    self.queue_clipboard_paste(
                        PasteTarget::Surface(sid),
                        ClipboardTarget::Clipboard,
                    );
                }
            }
            MenuAction::Rename => {
                if let Some((group, id)) = self.menu_terminal(&target) {
                    self.open_rename_prompt(output_id, &group, &id);
                }
            }
            MenuAction::SplitRight | MenuAction::SplitDown => {
                if let Some(win) = window {
                    self.focus_and_raise(win);
                    self.drain_wm_effects();
                    let placement = if action == MenuAction::SplitRight {
                        SplitPlacement::Vertical
                    } else {
                        SplitPlacement::Horizontal
                    };
                    self.split_terminal(placement);
                }
            }
            MenuAction::OpenAgentChat => {
                if let Some(win) = window {
                    let _ = self.open_or_flip_agent_chat_for_window(win, true);
                }
            }
            MenuAction::CycleZStack => {
                if let Some(win) = window {
                    self.focus_and_raise(win);
                    self.drain_wm_effects();
                    self.dispatch_wm_action(WmAction::CycleZStack { forward: true });
                }
            }
            MenuAction::PopOutZStack | MenuAction::RestackZStack => {
                if let Some(win) = window {
                    self.focus_and_raise(win);
                    self.drain_wm_effects();
                    self.dispatch_wm_action(WmAction::ToggleZStackPopOut);
                }
            }
            MenuAction::AttachToZStack(target_win) => {
                if let Some(win) = window {
                    self.dispatch_wm_action(WmAction::AttachToZStack {
                        layer: win,
                        target: target_win,
                    });
                }
            }
            MenuAction::Open | MenuAction::Focus => {
                if let Some((group, id)) = self.menu_terminal(&target) {
                    self.attach_hidden_terminal(&format!("{}/{id}", group_key(&group)));
                }
            }
            MenuAction::MoveToOutput(target_out) => {
                if let Some(win) = window {
                    self.dispatch_wm_action(WmAction::MoveWindowToOutput {
                        window: win,
                        output: target_out,
                    });
                }
            }
            MenuAction::CloseWindow => {
                if let Some(win) = window {
                    self.dispatch_wm_action(WmAction::CloseWindow(win));
                }
            }
            MenuAction::Kill => {}
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    /// Opens the rename prompt (the palette, as a one-line field) for terminal `id` of `group`,
    /// its text the terminal's current label.
    pub(super) fn open_rename_prompt(&mut self, output_id: OutputId, group: &Target, id: &str) {
        let current = self
            .terms
            .terminals_of(group)
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.label.clone())
            .or_else(|| {
                let sid = self.terminal_surface(group, id)?;
                match self.providers.get(&sid)? {
                    HostProvider::Terminal(t) => Some(t.label().to_owned()),
                    _ => None,
                }
            })
            .unwrap_or_default();
        self.prepare_palette_open(output_id);
        self.palette.open_rename(RenamePrompt {
            key: format!("{}/{id}", group_key(group)),
            current,
        });
        self.modal_outputs.palette = Some(output_id);
        self.screens.mark_redraw_all();
    }

    /// `Rename Terminal…` (palette): the rename prompt for the focused terminal.
    pub(super) fn rename_focused_terminal(&mut self, output_id: OutputId) {
        let focused = self.wm.seat.keyboard_focus.map(MenuTarget::Window);
        match focused.and_then(|t| self.menu_terminal(&t)) {
            Some((group, id)) => self.open_rename_prompt(output_id, &group, &id),
            None => self.record_diagnostic_notice(
                "info",
                "terminal",
                "NO TERMINAL",
                "Rename Terminal needs a focused terminal window",
                crate::metrics::NOTICE_ACTION_WARN_COLOR,
            ),
        }
    }

    /// Asks termd to set (or, with `""`, clear) the shared label of terminal `id` of `group`.
    /// The label is sanitized first (termd's rule); the window and dock show it when termd's
    /// `labeled` event comes back. Returns the label sent.
    pub(super) fn rename_terminal(
        &mut self,
        group: &Target,
        id: &str,
        label: &str,
    ) -> Result<String, String> {
        let label = term_session::sanitize_label(label);
        let ticket = self.terms.dir.set_label(group, id, &label)?;
        let key = format!("{}/{id}", group_key(group));
        tracing::info!(target: "glyph_host::terminal", %key, %label, "rename terminal");
        self.terms.labels.insert(ticket, key);
        Ok(label)
    }

    /// The rename prompt's `Enter`: renames dock terminal `key`, or says why it cannot.
    pub(super) fn rename_terminal_key(&mut self, key: &str, label: &str) {
        let result = match self.terms.terminal_key(key) {
            Some((group, id)) => self.rename_terminal(&group, &id, label).map(drop),
            None => Err(format!("no terminal {key:?}")),
        };
        if let Err(err) = result {
            self.record_diagnostic_error("terminal", "LABEL ERR", err);
        }
    }

    /// Draws the open menu on its output: `(layer, rect, draw list)`.
    pub(super) fn context_menu_overlay(
        &mut self,
        output_id: OutputId,
        logical_size: (f32, f32),
    ) -> Option<(glyph_wm::LayerSurfaceId, Rect2D, glyph_ui::UiDrawList)> {
        if self.context_menu.output() != Some(output_id) {
            return None;
        }
        self.refresh_context_menu();
        let anchor = self.context_menu.anchor()?;
        let model = self.context_menu.model();
        let theme = &self.live_config.theme;
        let [x, y, w, h] = context_menu_rect(&model, theme, anchor, logical_size);
        let dl = build_context_menu(&model, (w, h), theme);
        Some((self.context_menu_layer, Rect2D::new(x, y, w, h), dl))
    }
}

/// The menu's heading for a terminal: its name, and its `<group>/<id>` when the name differs.
fn terminal_heading(shown: Option<&str>, group: &Target, id: &str) -> String {
    let key = format!("{}/{id}", group_key(group));
    match shown.map(str::trim) {
        Some(name) if !name.is_empty() && name != id => format!("{name} · {key}"),
        _ => key,
    }
}

#[cfg(test)]
mod tests;
