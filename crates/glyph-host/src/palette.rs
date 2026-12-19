//! Live command palette (`Mod+K` / `Mod+Space`): a native `glyph-ui` overlay that filters
//! the host's built-in, dynamic, and cached desktop app commands as you type, and supports
//! freeform command execution (`run <cmd>`, `> <cmd>`, or unmatched command lines).
//! It also serves as the terminal rename prompt ([`CommandPalette::open_rename`]): the query is
//! the new label and `Enter` returns [`PaletteOutcome::Rename`].
//!
//! [`CommandPalette`] is pure state: the app feeds it key events and `palette:<idx>` clicks
//! and acts on the returned [`PaletteOutcome`]; [`CommandPalette::model`] is what
//! `glyph_ui::build_palette` draws.

use std::path::{Path, PathBuf};

use glyph_port::SurfaceInput;
use glyph_ui::PaletteModel;
use glyph_wm::WmAction;

use crate::input::HostKeyCommand;
use crate::launcher::{parse_command_line, AppEntry, TrackedAppInfo};
use crate::StageModKey;

/// One palette entry.
#[derive(Clone, Debug, PartialEq)]
pub struct PaletteCommand {
    pub label: String,
    pub shortcut: String,
    pub command: HostKeyCommand,
}

/// Convert a discovered launcher [`AppEntry`] into a [`PaletteCommand`].
#[must_use]
pub fn app_entry_command(entry: &AppEntry) -> PaletteCommand {
    if entry.terminal {
        PaletteCommand {
            label: format!("App: {}", entry.name),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::LaunchTerminalApp {
                title: entry.name.clone(),
                argv: entry.exec.clone(),
            },
        }
    } else {
        PaletteCommand {
            label: format!("App: {}", entry.name),
            shortcut: "app".to_owned(),
            command: HostKeyCommand::LaunchApp(entry.exec.clone()),
        }
    }
}

/// Convert a tracked running child process into a `"Kill: <name> (pid <pid>)"` palette entry.
#[must_use]
pub fn running_app_command(info: &TrackedAppInfo) -> PaletteCommand {
    if info.terminating {
        PaletteCommand {
            label: format!("Force Kill: {} (pid {})", info.name, info.pid),
            shortcut: "sigkill".to_owned(),
            command: HostKeyCommand::KillApp(info.pid),
        }
    } else {
        PaletteCommand {
            label: format!("Kill: {} (pid {})", info.name, info.pid),
            shortcut: "kill".to_owned(),
            command: HostKeyCommand::KillApp(info.pid),
        }
    }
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
    /// Set the shared label of the terminal with dock key `key` (`<group>/<id>`) to `label`
    /// (empty clears it). The rename prompt has closed.
    Rename { key: String, label: String },
}

/// The rename the palette is prompting for (see [`CommandPalette::open_rename`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamePrompt {
    /// The terminal's dock key (`<group>/<id>`).
    pub key: String,
    /// Its label when the prompt opened: the query starts as this.
    pub current: String,
}

/// The host's built-in palette commands, with shortcut hints from the default keybindings for
/// `wm_mod` (refreshed from the live ones by `refresh_shortcuts`) and DMA-BUF-aware
/// `mpv` launch arguments (`--vo=gpu` when DMA-BUF is enabled, `--vo=wlshm` fallback).
#[must_use]
pub fn builtin_commands_with_dmabuf(
    wm_mod: StageModKey,
    dmabuf_enabled: bool,
) -> Vec<PaletteCommand> {
    let keybinds = crate::keybinds::KeybindRegistry::default_for(wm_mod);
    let cmd = |label: &str, command: HostKeyCommand| PaletteCommand {
        label: label.to_owned(),
        shortcut: keybinds
            .shortcut_hint_for_command(&command)
            .unwrap_or_default(),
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
            HostKeyCommand::Wm(WmAction::ToggleProjection),
        ),
        cmd(
            "Toggle Overview",
            HostKeyCommand::Wm(WmAction::ToggleOverview),
        ),
        cmd(
            "Fit-All Overview",
            HostKeyCommand::Wm(WmAction::ToggleFitAllOverview),
        ),
        cmd("New Terminal", HostKeyCommand::SpawnTerminal),
        cmd("Rename Terminal…", HostKeyCommand::RenameTerminal),
        cmd(
            "Split Terminal Right (Vertical)",
            HostKeyCommand::SplitTerminalVertical,
        ),
        cmd(
            "Split Terminal Down (Horizontal)",
            HostKeyCommand::SplitTerminalHorizontal,
        ),
        cmd("Open 3D Repo", HostKeyCommand::SpawnRepoScene),
        cmd(
            "Toggle Tabbed Column",
            HostKeyCommand::Wm(WmAction::ToggleTabbed),
        ),
        cmd(
            "Toggle Fullscreen",
            HostKeyCommand::Wm(WmAction::ToggleFullscreen),
        ),
        cmd(
            "Toggle Floating",
            HostKeyCommand::Wm(WmAction::ToggleFloating),
        ),
        cmd(
            "Pivot Window Left",
            HostKeyCommand::Wm(WmAction::PivotWindow {
                dir: glyph_wm::Side::Left,
            }),
        ),
        cmd(
            "Pivot Window Right",
            HostKeyCommand::Wm(WmAction::PivotWindow {
                dir: glyph_wm::Side::Right,
            }),
        ),
        cmd(
            "Equalize Split Sizes",
            HostKeyCommand::Wm(WmAction::EqualizeSplits),
        ),
        cmd(
            "Cycle Width Preset",
            HostKeyCommand::Wm(WmAction::CycleWidthPreset { forward: true }),
        ),
        cmd("Full Width", HostKeyCommand::Wm(WmAction::ToggleFullWidth)),
        cmd("Close Window", HostKeyCommand::Wm(WmAction::CloseFocused)),
        cmd("Kill Focused (Permanent)", HostKeyCommand::KillFocused),
        cmd("Open Second Output", HostKeyCommand::AddOutputWindow),
        launch("Launch Alacritty (Wayland)", &["alacritty"]),
        launch("Launch Kate (Wayland)", &["kate"]),
        PaletteCommand {
            label: "Launch mpv (Wayland)".to_owned(),
            shortcut: String::new(),
            command: HostKeyCommand::LaunchApp(crate::providers::wayland::mpv_launch_argv(
                dmabuf_enabled,
            )),
        },
        cmd("Reset Camera", HostKeyCommand::ResetCamera),
        cmd("Toggle Perf HUD", HostKeyCommand::TogglePerfHud),
        cmd("Open Settings", HostKeyCommand::ToggleSettings),
        cmd("Open User Guide", HostKeyCommand::ToggleGuide),
        cmd("Toggle Dock Sidebar", HostKeyCommand::ToggleDock),
        cmd("Toggle Minimap", HostKeyCommand::ToggleMinimap),
        cmd(
            "Toggle Navigation Mode (Camera Pan / Row Slide)",
            HostKeyCommand::ToggleNavigationMode,
        ),
        cmd("Save Layout State", HostKeyCommand::SaveState),
        cmd("Refresh App Cache", HostKeyCommand::RefreshAppCache),
    ]
}

/// The host's built-in palette commands, with shortcut hints for `wm_mod`.
#[must_use]
pub fn builtin_commands(wm_mod: StageModKey) -> Vec<PaletteCommand> {
    builtin_commands_with_dmabuf(wm_mod, false)
}

/// Expand a leading `~` or `~/` using `$HOME` (also stripping matching outer quotes).
#[must_use]
pub fn expand_tilde_path(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    expand_tilde_path_with_home(raw, home.as_deref())
}

/// Parameterized counterpart to [`expand_tilde_path`] for deterministic tests.
#[must_use]
pub fn expand_tilde_path_with_home(raw: &str, home: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    let unquoted = if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    if let Some(home_dir) = home {
        if unquoted == "~" {
            return home_dir.to_path_buf();
        }
        if let Some(rest) = unquoted.strip_prefix("~/") {
            return home_dir.join(rest);
        }
    }
    PathBuf::from(unquoted)
}

/// Parse a `glyph_ui::build_palette` hit id (`palette:<idx>` or `palette:<idx>:name|hint`)
/// into the filtered-row index.
#[must_use]
pub fn parse_palette_hit(hit_id: &str) -> Option<usize> {
    let rest = hit_id.strip_prefix("palette:")?;
    let idx = rest.split(':').next()?;
    idx.parse().ok()
}

#[derive(Clone, Debug)]
enum ResolvedAction {
    Execute(HostKeyCommand),
    Rename,
    HintOnly,
}

#[derive(Clone, Debug)]
struct ResolvedRow {
    label: String,
    shortcut: String,
    action: ResolvedAction,
}

/// Palette state: open flag, query, selection over built-in, dynamic, launcher app, and
/// synthesized freeform `Run:` commands.
#[derive(Clone, Debug)]
pub struct CommandPalette {
    open: bool,
    query: String,
    selected: usize,
    commands: Vec<PaletteCommand>,
    app_commands: Vec<PaletteCommand>,
    /// Lowercased search index parallel to `app_commands` (includes keywords/generic_name/id).
    app_search_blobs: Vec<String>,
    dynamic_commands: Vec<PaletteCommand>,
    /// Open as the rename prompt: the query is the new label.
    prompt: Option<RenamePrompt>,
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
            app_commands: Vec::new(),
            app_search_blobs: Vec::new(),
            dynamic_commands: Vec::new(),
            prompt: None,
        }
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Populate launcher application entries directly from [`AppEntry`] records, indexing
    /// display name, generic name, keywords, desktop id, and executable name for search.
    pub fn set_launcher_apps(&mut self, apps: &[AppEntry]) {
        self.app_commands.clear();
        self.app_search_blobs.clear();
        self.app_commands.reserve(apps.len());
        self.app_search_blobs.reserve(apps.len());
        for entry in apps {
            let cmd = app_entry_command(entry);
            let mut blob = cmd.label.to_lowercase();
            blob.push(' ');
            blob.push_str(&entry.id.to_lowercase());
            if let Some(generic) = &entry.generic_name {
                blob.push(' ');
                blob.push_str(&generic.to_lowercase());
            }
            for kw in &entry.keywords {
                blob.push(' ');
                blob.push_str(&kw.to_lowercase());
            }
            if let Some(exe) = entry.exec.first() {
                blob.push(' ');
                blob.push_str(&exe.to_lowercase());
            }
            self.app_commands.push(cmd);
            self.app_search_blobs.push(blob);
        }
        self.clamp_selected();
    }

    /// Replace live dynamic commands (e.g. `"Kill: firefox (pid 1234)"`, fleet agent jumps).
    pub fn set_dynamic_commands(&mut self, dynamic: Vec<PaletteCommand>) {
        self.dynamic_commands = dynamic;
        self.clamp_selected();
    }

    /// Update displayed shortcut hints on built-in commands from the active [`crate::keybinds::KeybindRegistry`].
    pub fn refresh_shortcuts(&mut self, keybinds: &crate::keybinds::KeybindRegistry) {
        for cmd in &mut self.commands {
            if let Some(hint) = keybinds.shortcut_hint_for_command(&cmd.command) {
                cmd.shortcut = hint;
            }
        }
    }

    /// Open with an empty query.
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.prompt = None;
    }

    /// Opens as the rename prompt for `prompt`, its query the current label.
    pub fn open_rename(&mut self, prompt: RenamePrompt) {
        self.open = true;
        self.query.clone_from(&prompt.current);
        self.selected = 0;
        self.prompt = Some(prompt);
    }

    /// The rename it is prompting for, while open as the rename prompt.
    #[must_use]
    pub fn rename_prompt(&self) -> Option<&RenamePrompt> {
        self.prompt.as_ref().filter(|_| self.open)
    }

    /// Open pre-populated with `prefix` (e.g. `"repo "` when `+Repo` has no default git root).
    pub fn open_prefilled(&mut self, prefix: &str) {
        self.open = true;
        self.query = prefix.to_owned();
        self.selected = 0;
        self.prompt = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected = 0;
        self.prompt = None;
    }

    fn clamp_selected(&mut self) {
        let count = self.resolved_rows().len();
        self.selected = self.selected.min(count.saturating_sub(1));
    }

    fn append_catalog_matches(&self, words: &[String], out: &mut Vec<ResolvedRow>) {
        for c in &self.commands {
            let label = c.label.to_lowercase();
            if words.iter().all(|w| label.contains(w.as_str())) {
                out.push(ResolvedRow {
                    label: c.label.clone(),
                    shortcut: c.shortcut.clone(),
                    action: ResolvedAction::Execute(c.command.clone()),
                });
            }
        }
        for c in &self.dynamic_commands {
            let label = c.label.to_lowercase();
            if words.iter().all(|w| label.contains(w.as_str())) {
                out.push(ResolvedRow {
                    label: c.label.clone(),
                    shortcut: c.shortcut.clone(),
                    action: ResolvedAction::Execute(c.command.clone()),
                });
            }
        }
        for (i, c) in self.app_commands.iter().enumerate() {
            let haystack = self
                .app_search_blobs
                .get(i)
                .map_or_else(|| c.label.to_lowercase(), Clone::clone);
            if words.iter().all(|w| haystack.contains(w.as_str())) {
                out.push(ResolvedRow {
                    label: c.label.clone(),
                    shortcut: c.shortcut.clone(),
                    action: ResolvedAction::Execute(c.command.clone()),
                });
            }
        }
    }

    fn synthesize_run_row(cmd_str: &str) -> ResolvedRow {
        match parse_command_line(cmd_str) {
            Ok(argv) if !argv.is_empty() => ResolvedRow {
                label: format!("Run: {cmd_str}"),
                shortcut: "exec".to_owned(),
                action: ResolvedAction::Execute(HostKeyCommand::LaunchApp(argv)),
            },
            Ok(_) => ResolvedRow {
                label: "Run: <command>".to_owned(),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            },
            Err(err) => ResolvedRow {
                label: format!("Run: {cmd_str} ({err})"),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            },
        }
    }

    fn resolved_rows(&self) -> Vec<ResolvedRow> {
        if let Some(prompt) = &self.prompt {
            return Self::rename_rows(prompt, self.query.trim());
        }
        let trimmed_start = self.query.trim_start();
        let trimmed = trimmed_start.trim();

        // Explicit `> <cmd>` prefix.
        if let Some(after_gt) = trimmed_start.strip_prefix('>') {
            let rest = after_gt.trim();
            if rest.is_empty() {
                return vec![ResolvedRow {
                    label: "Run: <command>".to_owned(),
                    shortcut: "hint".to_owned(),
                    action: ResolvedAction::HintOnly,
                }];
            }
            let mut rows = vec![Self::synthesize_run_row(rest)];
            let words: Vec<String> = rest.split_whitespace().map(str::to_lowercase).collect();
            self.append_catalog_matches(&words, &mut rows);
            return rows;
        }

        // Explicit `repo <path>` prefix (case-insensitive `repo `, UTF-8 boundary safe).
        if trimmed_start
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("repo "))
        {
            let rest = trimmed_start[5..].trim();
            if !rest.is_empty() {
                let expanded = expand_tilde_path(rest);
                return vec![ResolvedRow {
                    label: format!("Open 3D Repo: {}", expanded.display()),
                    shortcut: "repo".to_owned(),
                    action: ResolvedAction::Execute(HostKeyCommand::SpawnRepoAt(expanded)),
                }];
            }
            return vec![ResolvedRow {
                label: "Open 3D Repo: <path> (e.g. ~/dev/my-repo)".to_owned(),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            }];
        }

        // Explicit `run <cmd>` prefix (case-insensitive `run `, UTF-8 boundary safe).
        if trimmed_start
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("run "))
        {
            let rest = trimmed_start[4..].trim();
            if !rest.is_empty() {
                let mut rows = vec![Self::synthesize_run_row(rest)];
                let words: Vec<String> = rest.split_whitespace().map(str::to_lowercase).collect();
                self.append_catalog_matches(&words, &mut rows);
                return rows;
            }
            // `"run "` with nothing typed after it yet: match catalog items containing "run"
            // without synthesizing a bogus `Run: run` command.
            let mut rows = Vec::new();
            self.append_catalog_matches(&["run".to_owned()], &mut rows);
            return rows;
        }

        let words: Vec<String> = trimmed.split_whitespace().map(str::to_lowercase).collect();
        let mut rows = Vec::new();
        self.append_catalog_matches(&words, &mut rows);

        // Never execute arbitrary unmatched queries on accidental Enter (e.g. typos or
        // "shutdown"): require an explicit `>` or `run ` prefix and show a safe hint instead.
        if rows.is_empty() && !trimmed.is_empty() {
            rows.push(ResolvedRow {
                label: format!("No match — type '> {trimmed}' to run"),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            });
        }

        rows
    }

    /// The rename prompt's two rows: what `Enter` does, and how to cancel or clear.
    fn rename_rows(prompt: &RenamePrompt, label: &str) -> Vec<ResolvedRow> {
        let key = &prompt.key;
        let first = if label.is_empty() {
            format!("Clear the label of {key}")
        } else if label == prompt.current.trim() {
            format!("Keep {key} as “{label}”")
        } else {
            format!("Rename {key} to “{label}”")
        };
        vec![
            ResolvedRow {
                label: first,
                shortcut: "enter".to_owned(),
                action: ResolvedAction::Rename,
            },
            ResolvedRow {
                label: "Esc cancels · an empty name shows the program's own title".to_owned(),
                shortcut: String::new(),
                action: ResolvedAction::HintOnly,
            },
        ]
    }

    /// What `glyph_ui::build_palette` draws.
    #[must_use]
    pub fn model(&self) -> PaletteModel {
        let rows = self.resolved_rows();
        let len = rows.len();
        PaletteModel {
            query: self.query.clone(),
            items: rows.into_iter().map(|r| (r.label, r.shortcut)).collect(),
            selected: self.selected.min(len.saturating_sub(1)),
        }
    }

    /// Run the visible row `row` and close (or ignore if out-of-range / non-executable hint).
    pub fn execute_row(&mut self, row: usize) -> PaletteOutcome {
        let rows = self.resolved_rows();
        match rows.get(row) {
            Some(ResolvedRow {
                action: ResolvedAction::Execute(command),
                ..
            }) => {
                let command = command.clone();
                self.close();
                PaletteOutcome::Execute(command)
            }
            Some(ResolvedRow {
                action: ResolvedAction::Rename,
                ..
            }) => {
                let label = self.query.trim().to_owned();
                let key = self.prompt.take().map(|p| p.key).unwrap_or_default();
                self.close();
                PaletteOutcome::Rename { key, label }
            }
            Some(ResolvedRow {
                action: ResolvedAction::HintOnly,
                ..
            })
            | None => PaletteOutcome::Ignored,
        }
    }

    /// Run the selected row and close.
    pub fn execute_selected(&mut self) -> PaletteOutcome {
        let count = self.resolved_rows().len();
        let row = self.selected.min(count.saturating_sub(1));
        self.execute_row(row)
    }

    /// Handle a click on a `build_palette` hit box.
    pub fn click_hit(&mut self, hit_id: &str) -> PaletteOutcome {
        match parse_palette_hit(hit_id) {
            Some(row) => self.execute_row(row),
            None => PaletteOutcome::Ignored,
        }
    }

    /// Current palette query text (for Copy/Cut).
    #[must_use]
    pub fn query_text(&self) -> &str {
        &self.query
    }

    /// Clear the palette query text (returns `Updated` if non-empty).
    pub fn clear_query(&mut self) -> PaletteOutcome {
        if !self.open || self.query.is_empty() {
            return PaletteOutcome::Ignored;
        }
        self.query.clear();
        self.selected = 0;
        PaletteOutcome::Updated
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
            ..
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
        let count = self.resolved_rows().len();
        if named("ArrowDown") {
            if self.prompt.is_some() {
                self.selected = 0;
                return PaletteOutcome::Ignored;
            }
            if count > 0 {
                self.selected = (self.selected.min(count - 1) + 1) % count;
            }
            return PaletteOutcome::Updated;
        }
        if named("ArrowUp") {
            if self.prompt.is_some() {
                self.selected = 0;
                return PaletteOutcome::Ignored;
            }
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

    /// Platform-parameterized modifier label shown in shortcut hints
    /// (`"Cmd"` on macOS, `"Super"` elsewhere, or `"Ctrl+Alt"`).
    pub(crate) const fn mod_label_for(wm_mod: StageModKey, is_macos: bool) -> &'static str {
        wm_mod.display_label_for(is_macos)
    }

    /// Modifier label shown in shortcut hints for the current OS.
    pub(crate) const fn mod_label(wm_mod: StageModKey) -> &'static str {
        wm_mod.display_label()
    }

    impl CommandPalette {
        pub(crate) fn query(&self) -> &str {
            &self.query
        }

        pub(crate) fn selected(&self) -> usize {
            self.selected
        }

        pub(crate) fn commands(&self) -> &[PaletteCommand] {
            &self.commands
        }

        /// Replace the cached launcher application entries (e.g. `"App: Firefox"`).
        pub(crate) fn set_app_commands(&mut self, apps: Vec<PaletteCommand>) {
            self.app_search_blobs = apps.iter().map(|c| c.label.to_lowercase()).collect();
            self.app_commands = apps;
            self.clamp_selected();
        }

        pub(crate) fn toggle(&mut self) {
            if self.open {
                self.close();
            } else {
                self.open();
            }
        }

        /// Indices into [`Self::commands`] whose label contains every whitespace-separated query
        /// word, ignoring case, in command order.
        pub(crate) fn filtered(&self) -> Vec<usize> {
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

        /// Run visible row `row` directly (alias for [`Self::execute_row`]).
        pub(crate) fn click_item(&mut self, row: usize) -> PaletteOutcome {
            self.execute_row(row)
        }
    }

    fn press(key: &str, text: Option<&str>) -> SurfaceInput {
        SurfaceInput::Key {
            key: key.to_owned(),
            code: None,
            text: text.map(str::to_owned),
            pressed: true,
            repeat: false,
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
            "Fit-All Overview",
            "New Terminal",
            "Split Terminal Right (Vertical)",
            "Split Terminal Down (Horizontal)",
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
            "Toggle Navigation Mode (Camera Pan / Row Slide)",
            "Save Layout State",
            "Refresh App Cache",
        ] {
            assert!(labels.contains(&want), "missing {want}");
        }
        assert_eq!(cmds[0].shortcut, "Ctrl+Alt+3");
        let super_cmds = builtin_commands(StageModKey::Super);
        let sup = mod_label(StageModKey::Super);
        let by_label = |label: &str| {
            super_cmds
                .iter()
                .find(|c| c.label == label)
                .unwrap_or_else(|| panic!("missing builtin {label}"))
        };
        assert_eq!(by_label("Fit-All Overview").shortcut, format!("{sup}+G"));
        assert_eq!(by_label("New Terminal").shortcut, format!("{sup}+T"));
        assert_eq!(
            by_label("Split Terminal Right (Vertical)").shortcut,
            format!("{sup}+D")
        );
        assert_eq!(
            by_label("Split Terminal Down (Horizontal)").shortcut,
            format!("Shift+{sup}+D")
        );
        assert_eq!(by_label("Open 3D Repo").shortcut, format!("Shift+{sup}+B"));
        assert_eq!(
            by_label("Toggle Tabbed Column").shortcut,
            format!("{sup}+E")
        );
        assert_eq!(by_label("Toggle Dock Sidebar").shortcut, format!("{sup}+B"));
        assert_eq!(mod_label_for(StageModKey::Super, true), "Cmd");
        assert_eq!(mod_label_for(StageModKey::Super, false), "Super");
        assert_eq!(mod_label_for(StageModKey::CtrlAlt, true), "Ctrl+Alt");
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
        let refresh_cmd = cmds
            .iter()
            .find(|c| c.label == "Refresh App Cache")
            .expect("Refresh App Cache");
        assert_eq!(refresh_cmd.command, HostKeyCommand::RefreshAppCache);
    }

    #[test]
    fn query_filters_case_insensitively_by_every_word() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.open();
        assert_eq!(p.filtered().len(), p.commands().len());
        type_str(&mut p, "TOGGLE");
        let labels: Vec<String> = p.model().items.into_iter().map(|(l, _)| l).collect();
        assert!(labels.iter().all(|l| l.to_lowercase().contains("toggle")));
        assert!(labels.iter().any(|l| l == "Toggle Perf HUD"));
        assert!(labels.iter().any(|l| l == "Toggle Dock Sidebar"));
        assert!(labels.iter().any(|l| l == "Toggle Minimap"));
        assert!(labels
            .iter()
            .any(|l| l == "Toggle Navigation Mode (Camera Pan / Row Slide)"));
        assert_eq!(labels.len(), 9);
        type_str(&mut p, " full");
        assert_eq!(p.model().items[0].0, "Toggle Fullscreen");
        assert_eq!(p.model().items.len(), 1);
        // Backspace widens again.
        for _ in 0..5 {
            p.handle_key(&press("Backspace", None));
        }
        assert_eq!(p.query(), "TOGGLE");
        // An unmatched query without `>` / `run ` prefix yields a non-executing hint row
        // so accidental Enter on typos or system command names never spawns a binary.
        type_str(&mut p, "zzz");
        assert!(p.filtered().is_empty());
        assert_eq!(
            p.model().items,
            vec![(
                "No match — type '> TOGGLEzzz' to run".to_owned(),
                "hint".to_owned()
            )]
        );
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
        assert!(p.is_open());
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
            repeat: false,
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
            repeat: false,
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

    #[test]
    fn app_and_dynamic_commands_filter_navigate_clamp_and_execute() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.set_launcher_apps(&[
            AppEntry {
                id: "firefox.desktop".to_owned(),
                name: "Firefox".to_owned(),
                generic_name: Some("Web Browser".to_owned()),
                exec: vec!["firefox".to_owned()],
                keywords: vec!["internet".to_owned(), "mozilla".to_owned()],
                terminal: false,
                source_path: None,
                working_dir: None,
            },
            AppEntry {
                id: "gimp.desktop".to_owned(),
                name: "GIMP".to_owned(),
                generic_name: Some("Image Editor".to_owned()),
                exec: vec!["gimp".to_owned()],
                keywords: vec!["graphics".to_owned()],
                terminal: false,
                source_path: None,
                working_dir: None,
            },
        ]);
        p.set_dynamic_commands(vec![
            running_app_command(&TrackedAppInfo {
                pid: 1234,
                name: "firefox".to_owned(),
                argv: vec!["firefox".to_owned()],
                launched_at_unix_ms: 1,
                isolated_profile: None,
                log_path: None,
                terminating: false,
            }),
            PaletteCommand {
                label: "Jump: agent-lead".to_owned(),
                shortcut: "fleet".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(42))),
            },
        ]);

        // Keyword search finds Firefox via its indexed `generic_name`/`keywords`.
        p.open();
        type_str(&mut p, "browser");
        assert_eq!(
            p.model().items,
            vec![("App: Firefox".to_owned(), "app".to_owned())]
        );
        assert_eq!(
            p.click_item(0),
            PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec!["firefox".to_owned()]))
        );

        // Dynamic running app command matches and executes KillApp(1234).
        p.open();
        type_str(&mut p, "kill 1234");
        assert_eq!(
            p.model().items,
            vec![("Kill: firefox (pid 1234)".to_owned(), "kill".to_owned())]
        );
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::KillApp(1234))
        );

        // Dynamic fleet command matches and selection clamps safely when dynamic list shrinks.
        p.open();
        p.handle_key(&press("ArrowUp", None));
        assert!(p.selected() > 0);
        p.set_app_commands(Vec::new());
        p.set_dynamic_commands(Vec::new());
        assert!(p.selected() < p.model().items.len());
    }

    #[test]
    fn explicit_run_prefixes_and_unmatched_freeform_queries_execute_or_hint() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.set_app_commands(vec![PaletteCommand {
            label: "App: Firefox".to_owned(),
            shortcut: "app".to_owned(),
            command: HostKeyCommand::LaunchApp(vec!["firefox".to_owned()]),
        }]);

        // `run <cmd>` prepends top-priority Run entry even when apps match.
        p.open();
        type_str(&mut p, "run firefox --private-window");
        let items = p.model().items;
        assert_eq!(
            items[0],
            (
                "Run: firefox --private-window".to_owned(),
                "exec".to_owned()
            )
        );
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec![
                "firefox".to_owned(),
                "--private-window".to_owned(),
            ]))
        );

        // `> <cmd>` parses quoted arguments and works with click_hit too.
        p.open();
        type_str(&mut p, "> kate \"my notes.txt\"");
        assert_eq!(
            p.model().items[0],
            ("Run: kate \"my notes.txt\"".to_owned(), "exec".to_owned())
        );
        assert_eq!(
            p.click_hit("palette:0"),
            PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec![
                "kate".to_owned(),
                "my notes.txt".to_owned(),
            ]))
        );

        // Unclosed quote shows parse hint and ignores Enter without closing palette.
        p.open();
        type_str(&mut p, "run echo \"unclosed");
        assert_eq!(p.model().items[0].1, "hint");
        assert!(p.model().items[0].0.contains("unclosed double quote"));
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
        assert!(p.is_open(), "palette stays open on parse hint");

        // Bare `>` does not execute a bogus `>` binary.
        p.close();
        p.open();
        type_str(&mut p, ">");
        assert_eq!(p.model().items[0].1, "hint");
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
        assert!(p.is_open());

        // `> firefox` prepends `Run: firefox` at row 0 and keeps matching `App: Firefox` at row 1.
        p.open();
        type_str(&mut p, "> firefox");
        assert_eq!(
            p.model().items[0],
            ("Run: firefox".to_owned(), "exec".to_owned())
        );
        assert_eq!(
            p.model().items[1],
            ("App: Firefox".to_owned(), "app".to_owned())
        );
        assert_eq!(
            p.handle_key(&press("ArrowDown", None)),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 1);
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec!["firefox".to_owned()]))
        );

        // Unmatched bare command `shutdown` NEVER executes without explicit `>` / `run ` prefix.
        p.close();
        p.open();
        type_str(&mut p, "shutdown");
        assert_eq!(
            p.model().items,
            vec![(
                "No match — type '> shutdown' to run".to_owned(),
                "hint".to_owned()
            )]
        );
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
        assert!(p.is_open());

        // `Terminal=true` launcher entries emit LaunchTerminalApp instead of LaunchApp.
        let term_app = AppEntry {
            id: "htop.desktop".to_owned(),
            name: "htop".to_owned(),
            generic_name: Some("Process Viewer".to_owned()),
            exec: vec!["htop".to_owned()],
            keywords: vec![],
            terminal: true,
            source_path: None,
            working_dir: None,
        };
        assert_eq!(
            app_entry_command(&term_app),
            PaletteCommand {
                label: "App: htop".to_owned(),
                shortcut: "term".to_owned(),
                command: HostKeyCommand::LaunchTerminalApp {
                    title: "htop".to_owned(),
                    argv: vec!["htop".to_owned()],
                },
            }
        );

        // Multi-byte UTF-8 where byte index 4 lies inside a char never panics.
        p.close();
        p.open();
        assert_eq!(p.handle_text("a😀b"), PaletteOutcome::Updated);
        assert_eq!(
            p.model().items,
            vec![(
                "No match — type '> a😀b' to run".to_owned(),
                "hint".to_owned()
            )]
        );
    }

    #[test]
    fn repo_command_prefill_and_tilde_expansion() {
        let home = Path::new("/tmp/test-home");
        assert_eq!(
            expand_tilde_path_with_home("~/dev/project", Some(home)),
            PathBuf::from("/tmp/test-home/dev/project")
        );
        assert_eq!(
            expand_tilde_path_with_home("~", Some(home)),
            PathBuf::from("/tmp/test-home")
        );
        assert_eq!(
            expand_tilde_path_with_home("\"/tmp/my repo\"", Some(home)),
            PathBuf::from("/tmp/my repo")
        );
        assert_eq!(
            expand_tilde_path_with_home("'/var/src/app'", Some(home)),
            PathBuf::from("/var/src/app")
        );

        let mut p = CommandPalette::new(StageModKey::Super);
        p.open_prefilled("repo ");
        assert!(p.is_open());
        assert_eq!(p.query(), "repo ");
        assert_eq!(p.model().items.len(), 1);
        assert_eq!(p.model().items[0].1, "hint");
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Ignored,
            "empty `repo ` must show hint only and not execute on Enter"
        );

        type_str(&mut p, "/tmp/demo-repo");
        assert_eq!(
            p.model().items,
            vec![("Open 3D Repo: /tmp/demo-repo".to_owned(), "repo".to_owned())]
        );
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::SpawnRepoAt(PathBuf::from("/tmp/demo-repo")))
        );
        assert!(!p.is_open());

        // Case-insensitive `REPO ` prefix works too; bare `repo` still matches built-in command.
        p.open_prefilled("REPO ");
        type_str(&mut p, "/opt/code");
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::SpawnRepoAt(PathBuf::from("/opt/code")))
        );

        p.open();
        type_str(&mut p, "repo");
        assert!(
            p.model()
                .items
                .iter()
                .any(|(label, _)| label == "Open 3D Repo"),
            "bare `repo` query must still match built-in Open 3D Repo entry"
        );
    }

    #[test]
    fn the_rename_prompt_starts_at_the_label_and_enter_returns_the_trimmed_text() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.open_rename(RenamePrompt {
            key: "dev/t3".to_owned(),
            current: "builder".to_owned(),
        });
        assert_eq!(p.query_text(), "builder");
        let model = p.model();
        assert_eq!(model.items[0].0, "Keep dev/t3 as “builder”");
        assert!(model.items[1].0.starts_with("Esc cancels"));

        // Typing edits the label; the commands are not searched.
        let key = |k: &str, text: Option<&str>| SurfaceInput::Key {
            key: k.to_owned(),
            code: None,
            text: text.map(str::to_owned),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        };
        for _ in 0..7 {
            let _ = p.handle_key(&key("Backspace", None));
        }
        let _ = p.handle_text(" split ");
        assert_eq!(p.model().items.len(), 2, "{:?}", p.model().items);
        assert_eq!(p.model().items[0].0, "Rename dev/t3 to “split”");
        // The hint row does nothing, and arrows never move selection off row 0.
        assert_eq!(p.execute_row(1), PaletteOutcome::Ignored);
        assert_eq!(
            p.handle_key(&key("ArrowDown", None)),
            PaletteOutcome::Ignored
        );
        assert_eq!(p.handle_key(&key("ArrowUp", None)), PaletteOutcome::Ignored);
        assert_eq!(p.model().selected, 0);
        assert_eq!(
            p.handle_key(&key("Enter", None)),
            PaletteOutcome::Rename {
                key: "dev/t3".to_owned(),
                label: "split".to_owned(),
            }
        );
        assert!(!p.is_open() && p.rename_prompt().is_none());

        // Emptied, Enter clears the label; Escape cancels without renaming.
        p.open_rename(RenamePrompt {
            key: "dev/t3".to_owned(),
            current: "x".to_owned(),
        });
        let _ = p.clear_query();
        assert_eq!(p.model().items[0].0, "Clear the label of dev/t3");
        assert_eq!(
            p.click_hit("palette:0"),
            PaletteOutcome::Rename {
                key: "dev/t3".to_owned(),
                label: String::new(),
            }
        );
        p.open_rename(RenamePrompt {
            key: "dev/t3".to_owned(),
            current: "x".to_owned(),
        });
        assert_eq!(p.handle_key(&key("Escape", None)), PaletteOutcome::Closed);
        assert!(p.rename_prompt().is_none());

        // Opening the palette normally leaves rename mode behind.
        p.open_rename(RenamePrompt {
            key: "dev/t3".to_owned(),
            current: String::new(),
        });
        p.open();
        assert!(p.rename_prompt().is_none());
        assert!(p.model().items.iter().any(|(l, _)| l == "Rename Terminal…"));
    }
}
