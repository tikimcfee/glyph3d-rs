//! Live command palette (`Mod+K` / `Mod+Space`): a native `glyph-ui` overlay that filters
//! the host's commands as you type and runs the selected one.
//!
//! [`CommandPalette`] is pure state: the app feeds it key events and `palette:<idx>` clicks
//! and acts on the returned [`PaletteOutcome`]; [`CommandPalette::model`] is what
//! `glyph_ui::build_palette` draws.

use glyph_port::SurfaceInput;
use glyph_ui::PaletteModel;
use glyph_wm::WmAction;

use crate::input::HostKeyCommand;
use crate::StageModKey;

/// One palette entry.
#[derive(Clone, Debug, PartialEq)]
pub struct PaletteCommand {
    pub label: String,
    pub shortcut: String,
    pub command: HostKeyCommand,
}

/// What the app should do after feeding the palette an event.
#[derive(Clone, Debug, PartialEq)]
pub enum PaletteOutcome {
    /// The palette consumed the event without visible change.
    Ignored,
    /// Query or selection changed: redraw.
    Updated,
    /// The palette closed without running anything.
    Closed,
    /// Run this command (the palette has closed).
    Execute(HostKeyCommand),
}

/// Modifier label shown in shortcut hints.
#[must_use]
pub fn mod_label(wm_mod: StageModKey) -> &'static str {
    match wm_mod {
        StageModKey::Super => "Super",
        StageModKey::CtrlAlt => "Ctrl+Alt",
    }
}

/// The host's built-in palette commands, with shortcut hints for `wm_mod` and DMA-BUF-aware
/// `mpv` launch arguments (`--vo=gpu` when DMA-BUF is enabled, `--vo=wlshm` fallback).
#[must_use]
pub fn builtin_commands_with_dmabuf(
    wm_mod: StageModKey,
    dmabuf_enabled: bool,
) -> Vec<PaletteCommand> {
    let m = mod_label(wm_mod);
    let cmd = |label: &str, keys: &str, command: HostKeyCommand| PaletteCommand {
        label: label.to_owned(),
        shortcut: if keys.is_empty() {
            String::new()
        } else {
            format!("{m}+{keys}")
        },
        command,
    };
    let launch = |label: &str, argv: &[&str]| PaletteCommand {
        label: label.to_owned(),
        shortcut: String::new(),
        command: HostKeyCommand::LaunchApp(argv.iter().map(|s| (*s).to_owned()).collect()),
    };
    vec![
        cmd(
            "Toggle 3D Perspective",
            "3",
            HostKeyCommand::Wm(WmAction::ToggleProjection),
        ),
        cmd(
            "Toggle Overview",
            "O",
            HostKeyCommand::Wm(WmAction::ToggleOverview),
        ),
        cmd("New Terminal", "N", HostKeyCommand::SpawnTerminal),
        cmd("Open 3D Repo", "B", HostKeyCommand::SpawnRepoScene),
        cmd(
            "Toggle Tabbed Column",
            "T",
            HostKeyCommand::Wm(WmAction::ToggleTabbed),
        ),
        cmd(
            "Toggle Fullscreen",
            "Enter",
            HostKeyCommand::Wm(WmAction::ToggleFullscreen),
        ),
        cmd(
            "Toggle Floating",
            "Shift+F",
            HostKeyCommand::Wm(WmAction::ToggleFloating),
        ),
        cmd(
            "Cycle Width Preset",
            "R",
            HostKeyCommand::Wm(WmAction::CycleWidthPreset { forward: true }),
        ),
        cmd(
            "Full Width",
            "F",
            HostKeyCommand::Wm(WmAction::ToggleFullWidth),
        ),
        cmd(
            "Close Window",
            "W",
            HostKeyCommand::Wm(WmAction::CloseFocused),
        ),
        cmd(
            "Open Second Output",
            "Shift+O",
            HostKeyCommand::AddOutputWindow,
        ),
        launch("Launch Alacritty (Wayland)", &["alacritty"]),
        launch("Launch Kate (Wayland)", &["kate"]),
        PaletteCommand {
            label: "Launch mpv (Wayland)".to_owned(),
            shortcut: String::new(),
            command: HostKeyCommand::LaunchApp(crate::providers::wayland::mpv_launch_argv(
                dmabuf_enabled,
            )),
        },
        cmd("Reset Camera", "0", HostKeyCommand::ResetCamera),
        cmd("Save Layout State", "", HostKeyCommand::SaveState),
    ]
}

/// The host's built-in palette commands, with shortcut hints for `wm_mod`.
#[must_use]
pub fn builtin_commands(wm_mod: StageModKey) -> Vec<PaletteCommand> {
    builtin_commands_with_dmabuf(wm_mod, false)
}

/// Parse a `glyph_ui::build_palette` hit id (`palette:<idx>` or `palette:<idx>:name|hint`)
/// into the filtered-row index.
#[must_use]
pub fn parse_palette_hit(hit_id: &str) -> Option<usize> {
    let rest = hit_id.strip_prefix("palette:")?;
    let idx = rest.split(':').next()?;
    idx.parse().ok()
}

/// Palette state: open flag, query, selection over the filtered commands.
#[derive(Clone, Debug)]
pub struct CommandPalette {
    open: bool,
    query: String,
    selected: usize,
    commands: Vec<PaletteCommand>,
}

impl CommandPalette {
    #[must_use]
    pub fn new(wm_mod: StageModKey) -> Self {
        Self::with_commands(builtin_commands(wm_mod))
    }

    #[must_use]
    pub fn new_with_dmabuf(wm_mod: StageModKey, dmabuf_enabled: bool) -> Self {
        Self::with_commands(builtin_commands_with_dmabuf(wm_mod, dmabuf_enabled))
    }

    #[must_use]
    pub fn with_commands(commands: Vec<PaletteCommand>) -> Self {
        Self {
            open: false,
            query: String::new(),
            selected: 0,
            commands,
        }
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    #[must_use]
    pub fn selected(&self) -> usize {
        self.selected
    }

    #[must_use]
    pub fn commands(&self) -> &[PaletteCommand] {
        &self.commands
    }

    /// Open with an empty query.
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected = 0;
    }

    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Indices into [`Self::commands`] whose label contains every whitespace-separated query
    /// word, ignoring case, in command order.
    #[must_use]
    pub fn filtered(&self) -> Vec<usize> {
        let words: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.commands
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                let label = c.label.to_lowercase();
                words.iter().all(|w| label.contains(w.as_str()))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// What `glyph_ui::build_palette` draws.
    #[must_use]
    pub fn model(&self) -> PaletteModel {
        let filtered = self.filtered();
        PaletteModel {
            query: self.query.clone(),
            items: filtered
                .iter()
                .map(|&i| {
                    let c = &self.commands[i];
                    (c.label.clone(), c.shortcut.clone())
                })
                .collect(),
            selected: self.selected.min(filtered.len().saturating_sub(1)),
        }
    }

    /// Run the filtered row `row` and close.
    pub fn execute_row(&mut self, row: usize) -> PaletteOutcome {
        let filtered = self.filtered();
        match filtered.get(row) {
            Some(&i) => {
                let command = self.commands[i].command.clone();
                self.close();
                PaletteOutcome::Execute(command)
            }
            None => PaletteOutcome::Ignored,
        }
    }

    /// Run the selected row and close.
    pub fn execute_selected(&mut self) -> PaletteOutcome {
        self.execute_row(self.selected)
    }

    /// Handle a click on a `build_palette` hit box.
    pub fn click_hit(&mut self, hit_id: &str) -> PaletteOutcome {
        match parse_palette_hit(hit_id) {
            Some(row) => self.execute_row(row),
            None => PaletteOutcome::Ignored,
        }
    }

    /// Append committed IME/composed text into the palette query while open.
    pub fn handle_text(&mut self, text: &str) -> PaletteOutcome {
        if !self.open {
            return PaletteOutcome::Ignored;
        }
        let mut added = false;
        for ch in text.chars() {
            if !ch.is_control() {
                self.query.push(ch);
                added = true;
            }
        }
        if added {
            self.selected = 0;
            PaletteOutcome::Updated
        } else {
            PaletteOutcome::Ignored
        }
    }

    /// Handle one key event while open: typing filters, `ArrowUp`/`ArrowDown` move the
    /// selection (wrapping), `Enter` runs, `Escape` closes, `Backspace` deletes.
    pub fn handle_key(&mut self, input: &SurfaceInput) -> PaletteOutcome {
        if !self.open {
            return PaletteOutcome::Ignored;
        }
        let SurfaceInput::Key {
            key,
            code,
            text,
            pressed,
            mods,
        } = input
        else {
            return PaletteOutcome::Ignored;
        };
        if !pressed {
            return PaletteOutcome::Ignored;
        }
        let named = |name: &str| key == name || code.as_deref() == Some(name);
        if named("Escape") {
            self.close();
            return PaletteOutcome::Closed;
        }
        if named("Enter") || named("NumpadEnter") {
            return self.execute_selected();
        }
        let count = self.filtered().len();
        if named("ArrowDown") {
            if count > 0 {
                self.selected = (self.selected.min(count - 1) + 1) % count;
            }
            return PaletteOutcome::Updated;
        }
        if named("ArrowUp") {
            if count > 0 {
                let cur = self.selected.min(count - 1);
                self.selected = if cur == 0 { count - 1 } else { cur - 1 };
            }
            return PaletteOutcome::Updated;
        }
        if named("Backspace") {
            if self.query.pop().is_some() {
                self.selected = 0;
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return PaletteOutcome::Ignored;
        }
        match text.as_deref() {
            Some(t) if !t.is_empty() && !t.chars().any(char::is_control) => {
                self.query.push_str(t);
                self.selected = 0;
                PaletteOutcome::Updated
            }
            _ => PaletteOutcome::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::Modifiers;
    use glyph_ui::{build_palette, ThemeTokens};

    use super::*;

    fn press(key: &str, text: Option<&str>) -> SurfaceInput {
        SurfaceInput::Key {
            key: key.to_owned(),
            code: None,
            text: text.map(str::to_owned),
            pressed: true,
            mods: Modifiers::default(),
        }
    }

    fn type_str(p: &mut CommandPalette, s: &str) {
        for ch in s.chars() {
            let t = ch.to_string();
            assert_eq!(p.handle_key(&press(&t, Some(&t))), PaletteOutcome::Updated);
        }
    }

    #[test]
    fn builtins_cover_brief_commands_with_mod_hints() {
        let cmds = builtin_commands(StageModKey::CtrlAlt);
        let labels: Vec<&str> = cmds.iter().map(|c| c.label.as_str()).collect();
        for want in [
            "Toggle 3D Perspective",
            "Toggle Overview",
            "New Terminal",
            "Open 3D Repo",
            "Toggle Tabbed Column",
            "Toggle Fullscreen",
            "Toggle Floating",
            "Cycle Width Preset",
            "Full Width",
            "Close Window",
            "Open Second Output",
            "Launch Alacritty (Wayland)",
            "Launch Kate (Wayland)",
            "Launch mpv (Wayland)",
            "Reset Camera",
            "Save Layout State",
        ] {
            assert!(labels.contains(&want), "missing {want}");
        }
        assert_eq!(cmds[0].shortcut, "Ctrl+Alt+3");
        assert_eq!(builtin_commands(StageModKey::Super)[4].shortcut, "Super+T");
        let float_cmd = cmds
            .iter()
            .find(|c| c.label == "Toggle Floating")
            .expect("Toggle Floating");
        assert_eq!(float_cmd.shortcut, "Ctrl+Alt+Shift+F");
        let save_cmd = cmds
            .iter()
            .find(|c| c.label == "Save Layout State")
            .expect("Save Layout State");
        assert_eq!(save_cmd.command, HostKeyCommand::SaveState);
    }

    #[test]
    fn query_filters_case_insensitively_by_every_word() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.open();
        assert_eq!(p.filtered().len(), p.commands().len());
        type_str(&mut p, "TOGGLE");
        let labels: Vec<String> = p.model().items.into_iter().map(|(l, _)| l).collect();
        assert!(labels.iter().all(|l| l.to_lowercase().contains("toggle")));
        assert_eq!(labels.len(), 5);
        type_str(&mut p, " full");
        assert_eq!(p.model().items[0].0, "Toggle Fullscreen");
        assert_eq!(p.model().items.len(), 1);
        // Backspace widens again.
        for _ in 0..5 {
            p.handle_key(&press("Backspace", None));
        }
        assert_eq!(p.query(), "TOGGLE");
        type_str(&mut p, "zzz");
        assert!(p.model().items.is_empty());
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
    }

    #[test]
    fn selection_wraps_and_enter_executes_and_closes() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.open();
        type_str(&mut p, "launch");
        assert_eq!(p.filtered().len(), 3);
        assert_eq!(
            p.handle_key(&press("ArrowUp", None)),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 2);
        assert_eq!(
            p.handle_key(&press("ArrowDown", None)),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 0);
        p.handle_key(&press("ArrowDown", None));
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec!["kate".to_owned()]))
        );
        assert!(!p.is_open());
        assert_eq!(p.query(), "");
    }

    #[test]
    fn escape_closes_modified_and_release_keys_are_ignored() {
        let mut p = CommandPalette::new(StageModKey::Super);
        assert_eq!(
            p.handle_key(&press("a", Some("a"))),
            PaletteOutcome::Ignored
        );
        p.toggle();
        assert!(p.is_open());
        let ctrl_a = SurfaceInput::Key {
            key: "a".to_owned(),
            code: Some("KeyA".to_owned()),
            text: Some("a".to_owned()),
            pressed: true,
            mods: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        };
        assert_eq!(p.handle_key(&ctrl_a), PaletteOutcome::Ignored);
        let release = SurfaceInput::Key {
            key: "a".to_owned(),
            code: Some("KeyA".to_owned()),
            text: None,
            pressed: false,
            mods: Modifiers::default(),
        };
        assert_eq!(p.handle_key(&release), PaletteOutcome::Ignored);
        assert_eq!(p.query(), "");
        assert_eq!(p.handle_key(&press("Escape", None)), PaletteOutcome::Closed);
        assert!(!p.is_open());
    }

    #[test]
    fn handle_text_appends_ime_commit_and_filters_commands() {
        let mut p = CommandPalette::new(StageModKey::Super);
        assert_eq!(p.handle_text("term"), PaletteOutcome::Ignored);
        p.open();
        assert_eq!(p.handle_text("term\n"), PaletteOutcome::Updated);
        assert_eq!(p.query(), "term");
        assert!(!p.filtered().is_empty());
    }

    #[test]
    fn clicks_on_built_rows_execute_the_filtered_command() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.open();
        type_str(&mut p, "camera");
        let theme = ThemeTokens::default();
        let dl = build_palette(&p.model(), (520.0, 320.0), &theme);
        let row = dl
            .hit_boxes
            .iter()
            .find(|hb| parse_palette_hit(&hb.id) == Some(0))
            .expect("row 0 hit box");
        let hit = dl
            .hit_test(
                row.rect[0] + row.rect[2] * 0.5,
                row.rect[1] + row.rect[3] * 0.5,
            )
            .expect("hit inside row")
            .to_owned();
        assert_eq!(
            p.click_hit(&hit),
            PaletteOutcome::Execute(HostKeyCommand::ResetCamera)
        );
        assert!(!p.is_open());
        assert_eq!(parse_palette_hit("palette:3:hint"), Some(3));
        assert_eq!(parse_palette_hit("palette:query"), None);
        assert_eq!(parse_palette_hit("ws:1"), None);
    }
}
