//! Command palette catalog items, category classification, built-in commands, path expansion,
//! hit-id parsing, and session MRU command storage.

use std::path::{Path, PathBuf};

use glyph_wm::WmAction;

use crate::input::HostKeyCommand;
use crate::launcher::{AppEntry, TrackedAppInfo};
use crate::StageModKey;

/// Ranking tier for live Stage jump targets so front-of-stack / active-tab panes take precedence
/// over back-of-stack / inactive-tab layers within the same match tier without preventing a more
/// specific query from flipping straight to a back layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LiveTargetKind {
    #[default]
    None,
    /// Open Stage window that is currently the front layer of its Z-stack AND the active tab if
    /// inside a tabbed column (or a floating window).
    OpenFront,
    /// Open Stage window tucked behind another layer in a Z-stack or an inactive tab in a tabbed
    /// column.
    OpenBack,
    /// Detached live `g3d-termd` terminal that can be re-attached.
    HiddenAttach,
}

/// One live dynamic entry supplied to [`crate::palette::CommandPalette::set_dynamic_entries`].
#[derive(Clone, Debug, PartialEq)]
pub struct PaletteDynamicEntry {
    pub command: PaletteCommand,
    pub search_blob: Option<String>,
    pub live_kind: LiveTargetKind,
}

impl PaletteDynamicEntry {
    #[must_use]
    pub fn plain(command: PaletteCommand) -> Self {
        Self {
            command,
            search_blob: None,
            live_kind: LiveTargetKind::None,
        }
    }

    #[must_use]
    pub fn with_blob(command: PaletteCommand, search_blob: Option<String>) -> Self {
        Self {
            command,
            search_blob,
            live_kind: LiveTargetKind::None,
        }
    }
}

/// Maximum number of recently executed commands surfaced in the `Recent` browsing group.
pub const PALETTE_MAX_RECENT: usize = 4;

/// Logical category bucket for grouped Command Palette browsing and right-side search tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PaletteCategory {
    Recent,
    FleetAndTerminals,
    WindowsAndLayout,
    ViewAndWorkspaces,
    ReposAndDocs,
    AppsAndStage,
}

impl PaletteCategory {
    /// Fixed browsing order for non-recent catalog sections.
    pub const CATALOG_ORDER: [Self; 5] = [
        Self::FleetAndTerminals,
        Self::WindowsAndLayout,
        Self::ViewAndWorkspaces,
        Self::ReposAndDocs,
        Self::AppsAndStage,
    ];

    /// Display heading / search tag name for this category.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::FleetAndTerminals => "Fleet & Terminals",
            Self::WindowsAndLayout => "Windows & Layout",
            Self::ViewAndWorkspaces => "View & Workspaces",
            Self::ReposAndDocs => "Repos & Docs",
            Self::AppsAndStage => "Apps & Stage",
        }
    }
}

/// One scope of the palette's scope row: which commands the list shows. Each but `All` is one
/// [`PaletteCategory`]; four have a query prefix that selects them while typed (`@`, `#`, `/`,
/// `>`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PaletteScope {
    /// Every command; browsing groups them by category.
    #[default]
    All,
    Recent,
    Fleet,
    Layout,
    View,
    Repos,
    Run,
}

impl PaletteScope {
    /// The scope row, left to right: `Tab` walks it, `Alt+1`..`Alt+7` jump into it.
    pub const ORDER: [Self; 7] = [
        Self::All,
        Self::Recent,
        Self::Fleet,
        Self::Layout,
        Self::View,
        Self::Repos,
        Self::Run,
    ];

    /// Stable id in the chip's hit box (`palette:scope:<id>`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Recent => "recent",
            Self::Fleet => "fleet",
            Self::Layout => "layout",
            Self::View => "view",
            Self::Repos => "repos",
            Self::Run => "run",
        }
    }

    /// The chip's label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Recent => "Recent",
            Self::Fleet => "Fleet",
            Self::Layout => "Layout",
            Self::View => "View",
            Self::Repos => "Repos",
            Self::Run => "Run",
        }
    }

    /// The query prefix that selects this scope while typed, if it has one.
    #[must_use]
    pub const fn prefix(self) -> Option<char> {
        match self {
            Self::Fleet => Some('@'),
            Self::View => Some('#'),
            Self::Repos => Some('/'),
            Self::Run => Some('>'),
            Self::All | Self::Recent | Self::Layout => None,
        }
    }

    /// The category this scope shows; `None` for `All`, which shows every one.
    #[must_use]
    pub const fn category(self) -> Option<PaletteCategory> {
        match self {
            Self::All => None,
            Self::Recent => Some(PaletteCategory::Recent),
            Self::Fleet => Some(PaletteCategory::FleetAndTerminals),
            Self::Layout => Some(PaletteCategory::WindowsAndLayout),
            Self::View => Some(PaletteCategory::ViewAndWorkspaces),
            Self::Repos => Some(PaletteCategory::ReposAndDocs),
            Self::Run => Some(PaletteCategory::AppsAndStage),
        }
    }

    /// The scope whose chip has `id`.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ORDER.into_iter().find(|s| s.id() == id)
    }

    /// The scope a query's first character selects (`@`, `#`, `/`, `>`), and the query after it.
    #[must_use]
    pub fn from_query(query: &str) -> Option<(Self, &str)> {
        let first = query.chars().next()?;
        let scope = Self::ORDER
            .into_iter()
            .find(|s| s.prefix() == Some(first))?;
        Some((scope, &query[first.len_utf8()..]))
    }

    /// The `n`th scope of the row, counted from 1.
    #[must_use]
    pub fn nth(n: usize) -> Option<Self> {
        n.checked_sub(1).and_then(|i| Self::ORDER.get(i).copied())
    }

    fn position(self) -> usize {
        Self::ORDER.iter().position(|s| *s == self).unwrap_or(0)
    }

    /// The next scope to the right, wrapping round.
    #[must_use]
    pub fn next(self) -> Self {
        Self::ORDER[(self.position() + 1) % Self::ORDER.len()]
    }

    /// The next scope to the left, wrapping round.
    #[must_use]
    pub fn prev(self) -> Self {
        Self::ORDER[(self.position() + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }
}

/// The glyph drawn before a command in the palette's list: what it acts on at a glance.
#[must_use]
pub fn command_glyph(command: &HostKeyCommand, label: &str) -> &'static str {
    match command {
        HostKeyCommand::SpawnTerminal | HostKeyCommand::TogglePalette => "›",
        HostKeyCommand::RenameTerminal => "✎",
        HostKeyCommand::SplitTerminalVertical => "◧",
        HostKeyCommand::SplitTerminalHorizontal => "⬓",
        HostKeyCommand::OpenSpawnModal { .. } | HostKeyCommand::SpawnInGroup(_) => "◆",
        HostKeyCommand::AttachHiddenTerminal(_) if label.starts_with("Agent:") => "◆",
        HostKeyCommand::AttachHiddenTerminal(_) => "→",
        HostKeyCommand::ConnectRemoteStream(_) => "⇄",
        HostKeyCommand::ToggleRemoteAudioMute => "◔",
        HostKeyCommand::ToggleInputCapture => "▣",
        HostKeyCommand::ToggleRelativeMouse => "◎",
        HostKeyCommand::QuitStage => "×",
        HostKeyCommand::HideStage => "−",
        HostKeyCommand::StopGroup(_) => "■",
        HostKeyCommand::Wm(WmAction::FocusWindow(_)) if label.starts_with("Agent:") => "◆",
        HostKeyCommand::Wm(WmAction::FocusWindow(_)) if label.starts_with("Terminal:") => "›",
        HostKeyCommand::Wm(WmAction::FocusWindow(_)) if label.starts_with("Chat:") => "▤",
        HostKeyCommand::Wm(WmAction::FocusWindow(_)) if label.starts_with("Repo:") => "⎇",
        HostKeyCommand::Wm(WmAction::FocusWindow(_))
            if label.starts_with("Desk:") || label.starts_with("Stream:") =>
        {
            "⇄"
        }
        HostKeyCommand::Wm(WmAction::FocusWindow(_))
            if label.starts_with("Window:") || label.starts_with("Pane:") =>
        {
            "▣"
        }
        HostKeyCommand::Wm(WmAction::FocusWindow(_)) => "→",
        HostKeyCommand::Wm(WmAction::ToggleProjection) => "◐",
        HostKeyCommand::Wm(WmAction::ToggleOverview | WmAction::SwitchWorkspace(_)) => "▦",
        HostKeyCommand::Wm(WmAction::ToggleFitAllOverview) => "⊞",
        HostKeyCommand::Wm(WmAction::ToggleTabbed)
        | HostKeyCommand::CycleZStack { .. }
        | HostKeyCommand::ToggleZStackPopOut => "▤",
        HostKeyCommand::Wm(WmAction::ToggleFullscreen) => "▢",
        HostKeyCommand::Wm(WmAction::ToggleFloating) => "❐",
        HostKeyCommand::Wm(WmAction::CloseFocused) => "×",
        HostKeyCommand::Wm(_) => "▭",
        HostKeyCommand::KillFocused | HostKeyCommand::KillApp(_) => "⊗",
        HostKeyCommand::ResetCamera | HostKeyCommand::ContentZoomReset => "◎",
        HostKeyCommand::ContentZoomIn => "⊕",
        HostKeyCommand::ContentZoomOut => "⊖",
        HostKeyCommand::ToggleNavigationMode => "↔",
        // `⧉` is missing from Cousine/Meslo/DejaVu; `❐` is covered across all bundled fonts.
        HostKeyCommand::AddOutputWindow | HostKeyCommand::Copy | HostKeyCommand::Paste => "❐",
        HostKeyCommand::ToggleDock => "▥",
        HostKeyCommand::ToggleMinimap => "◫",
        // `⑂` is in no bundled font; `⎇` is (DejaVu Sans).
        HostKeyCommand::SpawnRepoScene | HostKeyCommand::SpawnRepoAt(_) => "⎇",
        HostKeyCommand::ToggleGuide => "≡",
        HostKeyCommand::LaunchApp(_) | HostKeyCommand::LaunchTerminalApp { .. } => "▣",
        HostKeyCommand::OpenUrl(_) => "↗",
        HostKeyCommand::ToggleSettings => "⚙",
        HostKeyCommand::TogglePerfHud => "◔",
        HostKeyCommand::SaveState => "↓",
        HostKeyCommand::RefreshAppCache => "↻",
    }
}

/// Classify a palette command into its canonical [`PaletteCategory`].
#[must_use]
pub fn categorize_command(command: &HostKeyCommand, label: &str) -> PaletteCategory {
    match command {
        HostKeyCommand::SpawnTerminal
        | HostKeyCommand::RenameTerminal
        | HostKeyCommand::SplitTerminalVertical
        | HostKeyCommand::SplitTerminalHorizontal
        | HostKeyCommand::OpenSpawnModal { .. }
        | HostKeyCommand::SpawnInGroup(_)
        | HostKeyCommand::AttachHiddenTerminal(_)
        | HostKeyCommand::ConnectRemoteStream(_)
        | HostKeyCommand::ToggleRemoteAudioMute
        | HostKeyCommand::ToggleInputCapture
        | HostKeyCommand::ToggleRelativeMouse
        | HostKeyCommand::StopGroup(_) => PaletteCategory::FleetAndTerminals,
        HostKeyCommand::Wm(WmAction::FocusWindow(_))
            if label.starts_with("Agent:")
                || label.starts_with("Terminal:")
                || label.starts_with("Chat:")
                || label.starts_with("Desk:")
                || label.starts_with("Stream:")
                || label.starts_with("Jump:") =>
        {
            PaletteCategory::FleetAndTerminals
        }
        HostKeyCommand::Wm(WmAction::FocusWindow(_)) if label.starts_with("Repo:") => {
            PaletteCategory::ReposAndDocs
        }
        HostKeyCommand::Wm(
            WmAction::ToggleProjection
            | WmAction::ToggleOverview
            | WmAction::ToggleFitAllOverview
            | WmAction::SwitchWorkspace(_),
        )
        | HostKeyCommand::ResetCamera
        | HostKeyCommand::ContentZoomIn
        | HostKeyCommand::ContentZoomOut
        | HostKeyCommand::ContentZoomReset
        | HostKeyCommand::ToggleNavigationMode
        | HostKeyCommand::AddOutputWindow
        | HostKeyCommand::ToggleDock
        | HostKeyCommand::ToggleMinimap => PaletteCategory::ViewAndWorkspaces,
        HostKeyCommand::Wm(_)
        | HostKeyCommand::KillFocused
        | HostKeyCommand::CycleZStack { .. }
        | HostKeyCommand::ToggleZStackPopOut => PaletteCategory::WindowsAndLayout,
        HostKeyCommand::SpawnRepoScene
        | HostKeyCommand::SpawnRepoAt(_)
        | HostKeyCommand::ToggleGuide => PaletteCategory::ReposAndDocs,
        HostKeyCommand::LaunchApp(_)
        | HostKeyCommand::LaunchTerminalApp { .. }
        | HostKeyCommand::OpenUrl(_)
        | HostKeyCommand::KillApp(_)
        | HostKeyCommand::ToggleSettings
        | HostKeyCommand::TogglePerfHud
        | HostKeyCommand::SaveState
        | HostKeyCommand::QuitStage
        | HostKeyCommand::HideStage
        | HostKeyCommand::RefreshAppCache
        | HostKeyCommand::TogglePalette
        | HostKeyCommand::Copy
        | HostKeyCommand::Paste => PaletteCategory::AppsAndStage,
    }
}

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
        cmd(
            "Move Window to Next Output",
            HostKeyCommand::Wm(WmAction::MoveFocusedToOutput { forward: true }),
        ),
        cmd(
            "Focus Next Output",
            HostKeyCommand::Wm(WmAction::FocusNextOutput { forward: true }),
        ),
        cmd("New Stage Window", HostKeyCommand::AddOutputWindow),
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
        cmd("Zoom In Content", HostKeyCommand::ContentZoomIn),
        cmd("Zoom Out Content", HostKeyCommand::ContentZoomOut),
        cmd("Reset Content Zoom", HostKeyCommand::ContentZoomReset),
        cmd("Toggle Perf HUD", HostKeyCommand::TogglePerfHud),
        cmd("Toggle Input Capture", HostKeyCommand::ToggleInputCapture),
        cmd("Toggle Relative Mouse", HostKeyCommand::ToggleRelativeMouse),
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
/// into the executable item index (`palette:scope:<id>` is a scope chip, not an item).
#[must_use]
pub fn parse_palette_hit(hit_id: &str) -> Option<usize> {
    let rest = hit_id.strip_prefix("palette:")?;
    let idx = rest.split(':').next()?;
    idx.parse().ok()
}

/// Owned command catalog combining built-in commands, discovered launcher apps (with pre-indexed
/// search blobs), live dynamic entries, and session MRU history.
#[derive(Clone, Debug)]
pub(super) struct PaletteCatalog {
    commands: Vec<PaletteCommand>,
    app_commands: Vec<PaletteCommand>,
    /// Lowercased search index parallel to `app_commands` (includes keywords/generic_name/id).
    app_search_blobs: Vec<String>,
    dynamic_commands: Vec<PaletteCommand>,
    /// Optional lowercased search blobs parallel to `dynamic_commands` (cwd, workspace, id, kind).
    dynamic_search_blobs: Vec<Option<String>>,
    /// Live target layer hints parallel to `dynamic_commands`.
    dynamic_live_kinds: Vec<LiveTargetKind>,
    /// Session MRU command labels (newest first, capped at [`PALETTE_MAX_RECENT`]).
    recent_labels: Vec<String>,
}

impl PaletteCatalog {
    pub(super) fn new(commands: Vec<PaletteCommand>) -> Self {
        Self {
            commands,
            app_commands: Vec::new(),
            app_search_blobs: Vec::new(),
            dynamic_commands: Vec::new(),
            dynamic_search_blobs: Vec::new(),
            dynamic_live_kinds: Vec::new(),
            recent_labels: Vec::new(),
        }
    }

    pub(super) fn recent_labels(&self) -> &[String] {
        &self.recent_labels
    }

    pub(super) fn set_recent_labels(&mut self, labels: Vec<String>) {
        self.recent_labels.clear();
        for lbl in labels {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() && !self.recent_labels.iter().any(|r| r == trimmed) {
                self.recent_labels.push(trimmed.to_owned());
                if self.recent_labels.len() >= PALETTE_MAX_RECENT {
                    break;
                }
            }
        }
    }

    pub(super) fn record_recent(&mut self, label: &str) {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent_labels.retain(|r| r != trimmed);
        self.recent_labels.insert(0, trimmed.to_owned());
        self.recent_labels.truncate(PALETTE_MAX_RECENT);
    }

    pub(super) fn set_launcher_apps(&mut self, apps: &[AppEntry]) {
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
    }

    pub(super) fn set_dynamic_entries(&mut self, dynamic: Vec<PaletteDynamicEntry>) {
        self.dynamic_commands.clear();
        self.dynamic_search_blobs.clear();
        self.dynamic_live_kinds.clear();
        self.dynamic_commands.reserve(dynamic.len());
        self.dynamic_search_blobs.reserve(dynamic.len());
        self.dynamic_live_kinds.reserve(dynamic.len());
        for entry in dynamic {
            self.dynamic_commands.push(entry.command);
            self.dynamic_search_blobs.push(entry.search_blob);
            self.dynamic_live_kinds.push(entry.live_kind);
        }
    }

    pub(super) fn refresh_shortcuts(&mut self, keybinds: &crate::keybinds::KeybindRegistry) {
        for cmd in &mut self.commands {
            if let Some(hint) = keybinds.shortcut_hint_for_command(&cmd.command) {
                cmd.shortcut = hint;
            }
        }
    }

    pub(super) fn total_count(&self) -> usize {
        self.commands.len() + self.dynamic_commands.len() + self.app_commands.len()
    }

    /// Collect all live catalog items with their category, optional extra search blob, and live
    /// target ranking hint.
    pub(super) fn all_items(
        &self,
    ) -> Vec<(
        &PaletteCommand,
        PaletteCategory,
        Option<&str>,
        LiveTargetKind,
    )> {
        let mut items = Vec::with_capacity(self.total_count());
        for c in &self.commands {
            items.push((
                c,
                categorize_command(&c.command, &c.label),
                None,
                LiveTargetKind::None,
            ));
        }
        for (i, c) in self.dynamic_commands.iter().enumerate() {
            let blob = self.dynamic_search_blobs.get(i).and_then(Option::as_deref);
            let kind = self
                .dynamic_live_kinds
                .get(i)
                .copied()
                .unwrap_or(LiveTargetKind::None);
            items.push((c, categorize_command(&c.command, &c.label), blob, kind));
        }
        for (i, c) in self.app_commands.iter().enumerate() {
            let blob = self.app_search_blobs.get(i).map(String::as_str);
            items.push((
                c,
                categorize_command(&c.command, &c.label),
                blob,
                LiveTargetKind::None,
            ));
        }
        items
    }

    pub(super) fn is_recent(&self, label: &str) -> bool {
        self.recent_labels.iter().any(|r| r == label)
    }

    pub(super) fn find_by_label(&self, label: &str) -> Option<(&PaletteCommand, PaletteCategory)> {
        self.commands
            .iter()
            .chain(self.dynamic_commands.iter())
            .chain(self.app_commands.iter())
            .find(|c| c.label == label)
            .map(|c| (c, categorize_command(&c.command, &c.label)))
    }

    #[cfg(test)]
    pub(super) fn commands(&self) -> &[PaletteCommand] {
        &self.commands
    }

    #[cfg(test)]
    pub(super) fn set_app_commands(&mut self, apps: Vec<PaletteCommand>) {
        self.app_search_blobs = apps.iter().map(|c| c.label.to_lowercase()).collect();
        self.app_commands = apps;
    }
}
