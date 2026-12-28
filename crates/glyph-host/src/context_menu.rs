//! The right-click context menu's state, Stage's side of `glyph_ui::build_context_menu`.
//!
//! [`ContextMenu`] is pure: what it was opened on, where, its rows and the selected one. The app
//! gathers [`TargetFacts`] about the target, [`menu_items`] turns them into rows, and the app
//! runs the [`MenuAction`] a click or `Enter` returns. It knows nothing of `winit`, termd or the
//! WM beyond ids; `app/context.rs` applies it and `app/input/route.rs` decides when it gets an
//! event (while open, it is modal: every key and button goes to it).

use glyph_port::SurfaceInput;
use glyph_ui::{ContextMenuItem, ContextMenuModel};
use glyph_wm::{OutputId, WindowId};

/// What a menu was opened on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    /// A window: its title bar, or a terminal's body.
    Window(WindowId),
    /// A window row (or its close button) in the dock.
    DockWindow(WindowId),
    /// A terminal's row in the dock's group list, by its dock key (`<group>/<id>`), with or
    /// without a window.
    DockTerminal(String),
}

/// What the app knows about a menu's target, read again each time the menu is drawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TargetFacts {
    /// The target's name, shown above the rows.
    pub title: String,
    /// The window showing the target, if any.
    pub window: Option<WindowId>,
    /// That window has keyboard focus.
    pub focused: bool,
    /// That window shows a terminal: Copy and Paste apply.
    pub terminal_window: bool,
    /// The terminal has a selection to copy.
    pub has_selection: bool,
    /// A termd terminal stands behind the target: it can be renamed and killed.
    pub terminal: bool,
    /// The target's two-step kill is armed: the next Kill confirms it.
    pub kill_armed: bool,
    /// Opened from the dock (not from the window itself).
    pub from_dock: bool,
    /// Cross-output move targets (`(target_output_id, label)`), empty when single-output.
    pub move_targets: Vec<(OutputId, String)>,
    /// Fleet-matched terminal that does not yet have a mounted Agent Chat companion.
    pub can_open_chat: bool,
    /// Window currently shares a Pane Z-Stack with at least one companion layer.
    pub in_z_stack: bool,
    /// Popped-out companion whose home pane is still live (`"TERM"`, etc.).
    pub z_stack_restack_label: Option<String>,
    /// Adjacent tiled pane in the same workspace this pane can stack behind (`AttachToZStack`).
    pub z_stack_attach_target: Option<(WindowId, String)>,
}

/// One thing the menu can do; the app runs it against the menu's target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuAction {
    /// Copy the terminal's selection (and clear it).
    Copy,
    /// Paste the clipboard into the terminal.
    Paste,
    /// Open the rename prompt for the terminal's shared label.
    Rename,
    /// A new terminal to the right of the window.
    SplitRight,
    /// A new terminal below the window.
    SplitDown,
    /// Lazily mount & flip to the fleet-matched terminal's live Agent Chat layer.
    OpenAgentChat,
    /// Cycle the pane's Z-stack to the next layer.
    CycleZStack,
    /// Pop the companion layer out side-by-side into its own column.
    PopOutZStack,
    /// Tuck a popped-out companion back behind its home pane.
    RestackZStack,
    /// Stack this pane behind an adjacent tiled pane (`AttachToZStack`).
    AttachToZStack(WindowId),
    /// Move the window onto another Stage output window.
    MoveToOutput(OutputId),
    /// Open a window for a terminal that has none.
    Open,
    /// Focus the terminal's window.
    Focus,
    /// Close the window (a terminal's keeps running, listed in the dock).
    CloseWindow,
    /// The two-step kill: the first arms it, the second (within 3 s) kills.
    Kill,
}

/// The menu's rows for `facts`, in order, each with the action it runs.
#[must_use]
pub fn menu_items(facts: &TargetFacts) -> Vec<(MenuAction, ContextMenuItem)> {
    let window = facts.window.is_some();
    let mut groups: Vec<Vec<(MenuAction, String, bool, bool)>> = Vec::new();
    if window && facts.terminal_window {
        groups.push(vec![
            (
                MenuAction::Copy,
                "Copy".to_owned(),
                facts.has_selection,
                false,
            ),
            (MenuAction::Paste, "Paste".to_owned(), true, false),
        ]);
    }
    if facts.terminal {
        groups.push(vec![(
            MenuAction::Rename,
            "Rename…".to_owned(),
            true,
            false,
        )]);
    }
    if window {
        groups.push(vec![
            (
                MenuAction::SplitRight,
                "Split Right".to_owned(),
                true,
                false,
            ),
            (MenuAction::SplitDown, "Split Down".to_owned(), true, false),
        ]);
        let mut z_group = Vec::new();
        if facts.can_open_chat {
            z_group.push((
                MenuAction::OpenAgentChat,
                "Open Agent Chat".to_owned(),
                true,
                false,
            ));
        }
        if facts.in_z_stack {
            z_group.push((
                MenuAction::CycleZStack,
                "Cycle Z-Stack Layer".to_owned(),
                true,
                false,
            ));
            z_group.push((
                MenuAction::PopOutZStack,
                "Pop Out Side-by-Side".to_owned(),
                true,
                false,
            ));
        } else if let Some(home_label) = &facts.z_stack_restack_label {
            z_group.push((
                MenuAction::RestackZStack,
                format!("Re-Stack Behind {home_label}"),
                true,
                false,
            ));
        } else if let Some((target_win, target_label)) = &facts.z_stack_attach_target {
            z_group.push((
                MenuAction::AttachToZStack(*target_win),
                format!("Stack Behind {target_label}"),
                true,
                false,
            ));
        }
        if !z_group.is_empty() {
            groups.push(z_group);
        }
    }
    if window && !facts.move_targets.is_empty() {
        groups.push(
            facts
                .move_targets
                .iter()
                .map(|(out_id, label)| {
                    (
                        MenuAction::MoveToOutput(*out_id),
                        label.clone(),
                        true,
                        false,
                    )
                })
                .collect(),
        );
    }
    if !window && facts.terminal {
        groups.push(vec![(MenuAction::Open, "Open".to_owned(), true, false)]);
    } else if window && facts.from_dock && !facts.focused {
        groups.push(vec![(MenuAction::Focus, "Focus".to_owned(), true, false)]);
    }
    let mut ending = Vec::new();
    if window {
        let close = if facts.terminal {
            "Hide Window"
        } else {
            "Close Window"
        };
        ending.push((MenuAction::CloseWindow, close.to_owned(), true, false));
    }
    if window || facts.terminal {
        let kill = if facts.terminal {
            "Kill Terminal"
        } else {
            "Kill Window"
        };
        ending.push((MenuAction::Kill, kill.to_owned(), true, true));
    }
    groups.push(ending);

    let mut rows = Vec::new();
    for group in groups.into_iter().filter(|g| !g.is_empty()) {
        let separator_before = !rows.is_empty();
        for (i, (action, label, enabled, danger)) in group.into_iter().enumerate() {
            rows.push((
                action,
                ContextMenuItem {
                    label,
                    hint: kill_hint(action, facts.kill_armed).to_owned(),
                    enabled,
                    danger,
                    separator_before: separator_before && i == 0,
                },
            ));
        }
    }
    rows
}

/// The kill row's hint: it takes two clicks, and once armed the second is due within 3 s. Both
/// hints are the same width, so arming never resizes the card under the pointer.
fn kill_hint(action: MenuAction, armed: bool) -> &'static str {
    match (action, armed) {
        (MenuAction::Kill, false) => KILL_HINT,
        (MenuAction::Kill, true) => KILL_ARMED_HINT,
        _ => "",
    }
}

const KILL_HINT: &str = "click 2×";
const KILL_ARMED_HINT: &str = "again 3s";

/// What the app should do after feeding the menu an event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuOutcome {
    /// Nothing visible changed (the event is still the menu's).
    Ignored,
    /// The selection moved: redraw.
    Updated,
    /// The menu closed without running anything, returning the target it had so the app can
    /// disarm any pending kill and request a redraw.
    Closed(MenuTarget),
    /// Run this action on the menu's target. The menu is still open: the app closes it, or
    /// (an armed kill) keeps it.
    Run(MenuAction),
}

#[derive(Clone, Debug)]
struct OpenMenu {
    output: OutputId,
    anchor: (f32, f32),
    target: MenuTarget,
    title: String,
    rows: Vec<(MenuAction, ContextMenuItem)>,
    selected: Option<usize>,
}

/// The context menu: closed, or open on one target at one point of one output.
#[derive(Clone, Debug, Default)]
pub struct ContextMenu {
    open: Option<OpenMenu>,
}

impl ContextMenu {
    /// Opens at `anchor` (logical pixels on `output`) for `target`, replacing any open menu.
    pub fn open(
        &mut self,
        output: OutputId,
        anchor: (f32, f32),
        target: MenuTarget,
        facts: &TargetFacts,
    ) {
        self.open = Some(OpenMenu {
            output,
            anchor,
            target,
            title: facts.title.clone(),
            rows: menu_items(facts),
            selected: None,
        });
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The output it is drawn on.
    #[must_use]
    pub fn output(&self) -> Option<OutputId> {
        self.open.as_ref().map(|m| m.output)
    }

    /// Where it was opened, in logical pixels of [`Self::output`].
    #[must_use]
    pub fn anchor(&self) -> Option<(f32, f32)> {
        self.open.as_ref().map(|m| m.anchor)
    }

    #[must_use]
    pub fn target(&self) -> Option<&MenuTarget> {
        self.open.as_ref().map(|m| &m.target)
    }

    /// Rebuilds the rows from fresh `facts`, keeping the selection on the same action while it
    /// is still there and enabled.
    pub fn refresh(&mut self, facts: &TargetFacts) {
        let Some(m) = self.open.as_mut() else {
            return;
        };
        let was = m.selected.and_then(|i| m.rows.get(i)).map(|(a, _)| *a);
        m.title.clone_from(&facts.title);
        m.rows = menu_items(facts);
        m.selected = was.and_then(|a| m.rows.iter().position(|(b, item)| *b == a && item.enabled));
    }

    /// Closes it; the target it had, if it was open.
    pub fn close(&mut self) -> Option<MenuTarget> {
        self.open.take().map(|m| m.target)
    }

    /// What `glyph_ui::build_context_menu` draws.
    #[must_use]
    pub fn model(&self) -> ContextMenuModel {
        self.open
            .as_ref()
            .map(|m| ContextMenuModel {
                title: m.title.clone(),
                items: m.rows.iter().map(|(_, item)| item.clone()).collect(),
                selected: m.selected,
            })
            .unwrap_or_default()
    }

    /// The pointer is over `row` (`None`: over no enabled row). `true` when the selection moved.
    pub fn hover(&mut self, row: Option<usize>) -> bool {
        let Some(m) = self.open.as_mut() else {
            return false;
        };
        let row = row.filter(|&i| m.rows.get(i).is_some_and(|(_, it)| it.enabled));
        let moved = m.selected != row;
        m.selected = row;
        moved
    }

    /// A click on `row`: runs it when it is enabled.
    pub fn activate(&mut self, row: usize) -> MenuOutcome {
        let Some(m) = self.open.as_mut() else {
            return MenuOutcome::Ignored;
        };
        match m.rows.get(row) {
            Some((action, item)) if item.enabled => {
                m.selected = Some(row);
                MenuOutcome::Run(*action)
            }
            _ => MenuOutcome::Ignored,
        }
    }

    /// A key press while open: the arrows (and `Home`/`End`) move over enabled rows, `Enter` or
    /// `Space` runs the selected one, `Escape` closes. Every other key is ignored, not passed on.
    pub fn handle_key(&mut self, input: &SurfaceInput) -> MenuOutcome {
        let Some(m) = self.open.as_mut() else {
            return MenuOutcome::Ignored;
        };
        let SurfaceInput::Key {
            key,
            code,
            pressed,
            repeat,
            ..
        } = input
        else {
            return MenuOutcome::Ignored;
        };
        if !pressed {
            return MenuOutcome::Ignored;
        }
        let named = |name: &str| key == name || code.as_deref() == Some(name);
        let enabled: Vec<usize> = (0..m.rows.len()).filter(|&i| m.rows[i].1.enabled).collect();
        let step = |forward: bool| -> Option<usize> {
            let (first, last) = (*enabled.first()?, *enabled.last()?);
            Some(match m.selected {
                None if forward => first,
                None => last,
                Some(cur) if forward => enabled.iter().copied().find(|&i| i > cur).unwrap_or(first),
                Some(cur) => enabled
                    .iter()
                    .rev()
                    .copied()
                    .find(|&i| i < cur)
                    .unwrap_or(last),
            })
        };
        if named("Escape") {
            return match self.close() {
                Some(target) => MenuOutcome::Closed(target),
                None => MenuOutcome::Ignored,
            };
        }
        let next = if named("ArrowDown") || (named("Tab") && !mods_shift(input)) {
            step(true)
        } else if named("ArrowUp") || named("Tab") {
            step(false)
        } else if named("Home") {
            enabled.first().copied()
        } else if named("End") {
            enabled.last().copied()
        } else if named("Enter") || named("NumpadEnter") || key == " " || named("Space") {
            if *repeat {
                return MenuOutcome::Ignored;
            }
            return match m.selected {
                Some(row) => self.activate(row),
                None => MenuOutcome::Ignored,
            };
        } else {
            return MenuOutcome::Ignored;
        };
        if next.is_some() && next != m.selected {
            m.selected = next;
            return MenuOutcome::Updated;
        }
        MenuOutcome::Ignored
    }
}

fn mods_shift(input: &SurfaceInput) -> bool {
    matches!(input, SurfaceInput::Key { mods, .. } if mods.shift)
}

#[cfg(test)]
mod tests {
    use glyph_port::Modifiers;

    use super::*;

    fn key(name: &str) -> SurfaceInput {
        SurfaceInput::Key {
            key: name.to_owned(),
            code: Some(name.to_owned()),
            text: None,
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        }
    }

    fn labels(rows: &[(MenuAction, ContextMenuItem)]) -> Vec<(&str, bool, bool)> {
        rows.iter()
            .map(|(_, it)| (it.label.as_str(), it.enabled, it.separator_before))
            .collect()
    }

    fn terminal_window() -> TargetFacts {
        TargetFacts {
            title: "dev/t3".to_owned(),
            window: Some(WindowId(7)),
            focused: true,
            terminal_window: true,
            has_selection: false,
            terminal: true,
            kill_armed: false,
            from_dock: false,
            move_targets: Vec::new(),
            ..TargetFacts::default()
        }
    }

    #[test]
    fn a_terminal_window_offers_every_action_copy_only_with_a_selection() {
        let mut f = terminal_window();
        assert_eq!(
            labels(&menu_items(&f)),
            [
                ("Copy", false, false),
                ("Paste", true, false),
                ("Rename…", true, true),
                ("Split Right", true, true),
                ("Split Down", true, false),
                ("Hide Window", true, true),
                ("Kill Terminal", true, false),
            ]
        );
        f.has_selection = true;
        assert!(menu_items(&f)[0].1.enabled);
        // Armed: the kill row asks for the second click and says how long it waits.
        let unarmed = menu_items(&f);
        f.kill_armed = true;
        let rows = menu_items(&f);
        let (action, kill) = rows.last().unwrap();
        assert_eq!(*action, MenuAction::Kill);
        assert_eq!(
            (kill.label.as_str(), kill.hint.as_str()),
            ("Kill Terminal", "again 3s")
        );
        assert!(kill.danger);
        // ...without resizing the card under the pointer.
        let theme = glyph_ui::ThemeTokens::default();
        let model = |rows: Vec<(MenuAction, ContextMenuItem)>| glyph_ui::ContextMenuModel {
            title: String::new(),
            items: rows.into_iter().map(|(_, it)| it).collect(),
            selected: None,
        };
        assert_eq!(
            glyph_ui::context_menu_size(&model(unarmed), &theme),
            glyph_ui::context_menu_size(&model(rows), &theme)
        );
        assert_eq!(KILL_HINT.chars().count(), KILL_ARMED_HINT.chars().count());
    }

    #[test]
    fn a_hidden_dock_terminal_offers_open_rename_and_kill_only() {
        let f = TargetFacts {
            title: "dev/t9".to_owned(),
            terminal: true,
            from_dock: true,
            ..TargetFacts::default()
        };
        let rows = menu_items(&f);
        let actions: Vec<MenuAction> = rows.iter().map(|(a, _)| *a).collect();
        assert_eq!(
            actions,
            [MenuAction::Rename, MenuAction::Open, MenuAction::Kill]
        );
        // An open dock terminal not focused offers Focus instead of Open.
        let f = TargetFacts {
            window: Some(WindowId(3)),
            terminal_window: true,
            focused: false,
            ..f
        };
        let actions: Vec<MenuAction> = menu_items(&f).iter().map(|(a, _)| *a).collect();
        assert!(actions.contains(&MenuAction::Focus) && !actions.contains(&MenuAction::Open));
    }

    #[test]
    fn a_non_terminal_window_offers_splits_close_and_kill_but_no_rename() {
        let f = TargetFacts {
            title: "firefox".to_owned(),
            window: Some(WindowId(2)),
            ..TargetFacts::default()
        };
        assert_eq!(
            labels(&menu_items(&f)),
            [
                ("Split Right", true, false),
                ("Split Down", true, false),
                ("Close Window", true, true),
                ("Kill Window", true, false),
            ]
        );
    }

    #[test]
    fn keys_move_over_enabled_rows_run_the_selected_one_and_escape_closes() {
        let mut menu = ContextMenu::default();
        menu.open(
            OutputId(1),
            (10.0, 20.0),
            MenuTarget::Window(WindowId(7)),
            &terminal_window(),
        );
        // Copy (row 0) is disabled: the first Down lands on Paste.
        assert_eq!(menu.handle_key(&key("ArrowDown")), MenuOutcome::Updated);
        assert_eq!(menu.model().selected, Some(1));
        // Up from the first enabled row wraps to the last.
        assert_eq!(menu.handle_key(&key("ArrowUp")), MenuOutcome::Updated);
        assert_eq!(menu.model().selected, Some(6));
        assert_eq!(menu.handle_key(&key("Home")), MenuOutcome::Updated);
        assert_eq!(menu.handle_key(&key("ArrowDown")), MenuOutcome::Updated);
        assert_eq!(
            menu.handle_key(&key("Enter")),
            MenuOutcome::Run(MenuAction::Rename)
        );
        // Running leaves the menu open: the app decides when it closes.
        assert!(menu.is_open());
        // A letter is the menu's too, but does nothing.
        assert_eq!(menu.handle_key(&key("a")), MenuOutcome::Ignored);
        assert_eq!(
            menu.handle_key(&key("Escape")),
            MenuOutcome::Closed(MenuTarget::Window(WindowId(7)))
        );
        assert!(!menu.is_open());
        assert_eq!(menu.handle_key(&key("Enter")), MenuOutcome::Ignored);
    }

    #[test]
    fn clicks_and_hover_only_take_enabled_rows_and_refresh_keeps_the_selection() {
        let mut menu = ContextMenu::default();
        let mut facts = terminal_window();
        menu.open(
            OutputId(1),
            (0.0, 0.0),
            MenuTarget::Window(WindowId(7)),
            &facts,
        );
        assert_eq!(menu.activate(0), MenuOutcome::Ignored, "Copy is disabled");
        assert!(!menu.hover(Some(0)));
        assert_eq!(menu.activate(99), MenuOutcome::Ignored);
        assert!(menu.hover(Some(6)));
        assert_eq!(menu.activate(6), MenuOutcome::Run(MenuAction::Kill));
        // The kill armed: the rows rebuild, the selection stays on Kill.
        facts.kill_armed = true;
        menu.refresh(&facts);
        let model = menu.model();
        assert_eq!(model.selected, Some(6));
        assert_eq!(model.items[6].hint, "again 3s");
        assert!(menu.hover(None));
        assert_eq!(menu.close(), Some(MenuTarget::Window(WindowId(7))));
        assert_eq!(menu.close(), None);
    }

    #[test]
    fn repeat_enter_and_space_do_not_bypass_kill_guard() {
        let mut menu = ContextMenu::default();
        menu.open(
            OutputId(1),
            (0.0, 0.0),
            MenuTarget::Window(WindowId(7)),
            &terminal_window(),
        );
        assert!(menu.hover(Some(6)));
        let repeat_enter = SurfaceInput::Key {
            key: "Enter".into(),
            code: Some("Enter".into()),
            text: None,
            pressed: true,
            repeat: true,
            mods: Modifiers::default(),
        };
        let repeat_space = SurfaceInput::Key {
            key: " ".into(),
            code: Some("Space".into()),
            text: Some(" ".into()),
            pressed: true,
            repeat: true,
            mods: Modifiers::default(),
        };
        assert_eq!(menu.handle_key(&repeat_enter), MenuOutcome::Ignored);
        assert_eq!(menu.handle_key(&repeat_space), MenuOutcome::Ignored);
    }
}
