//! Live command palette (`Mod+K` / `Mod+Space`): a native `glyph-ui` overlay with grouped
//! browsing (`Recent` + categorized sections), multi-tier fuzzy ranking, native pixel-smooth
//! scrolling ([`ScrollState`]), move-only hover, and freeform command execution (`run <cmd>`,
//! `> <cmd>`, `repo <path>`).
//!
//! It also serves as the compact terminal rename prompt ([`CommandPalette::open_rename`]): the
//! query is the new label and `Enter` returns [`PaletteOutcome::Rename`].

use std::path::{Path, PathBuf};
use std::time::Instant;

use glam::Vec2;
use glyph_port::SurfaceInput;
use glyph_ui::scroll::ScrollState;
use glyph_ui::{
    palette_list_metrics, PaletteEntry, PaletteListMetrics, PaletteModel, ThemeTokens,
    PALETTE_DEFAULT_HEIGHT, PALETTE_DEFAULT_WIDTH,
};
use glyph_wm::WmAction;
use winit::window::CursorIcon;

use crate::input::HostKeyCommand;
use crate::launcher::{parse_command_line, AppEntry, TrackedAppInfo};
use crate::StageModKey;

/// Maximum number of recently executed commands surfaced in the `Recent` browsing group.
pub const PALETTE_MAX_RECENT: usize = 4;

/// Minimum pointer movement distance (logical px) required before mouse hover updates the
/// highlighted row, keeping a stationary cursor from stealing selection during keyboard
/// navigation or wheel scrolling.
pub const PALETTE_HOVER_MOVE_THRESHOLD_PX: f32 = 0.5;

/// Breathing lookahead margin (logical px) when scrolling to keep the keyboard-selected item
/// comfortably inside the viewport.
const PALETTE_SELECT_LOOKAHEAD_PX: f32 = 18.0;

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
        | HostKeyCommand::ConnectRemoteStream(_)
        | HostKeyCommand::ToggleRemoteAudioMute
        | HostKeyCommand::StopGroup(_) => PaletteCategory::FleetAndTerminals,
        HostKeyCommand::Wm(WmAction::FocusWindow(_))
            if label.starts_with("Agent:") || label.starts_with("Jump:") =>
        {
            PaletteCategory::FleetAndTerminals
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
        HostKeyCommand::Wm(_) | HostKeyCommand::KillFocused => PaletteCategory::WindowsAndLayout,
        HostKeyCommand::SpawnRepoScene
        | HostKeyCommand::SpawnRepoAt(_)
        | HostKeyCommand::ToggleGuide => PaletteCategory::ReposAndDocs,
        HostKeyCommand::LaunchApp(_)
        | HostKeyCommand::LaunchTerminalApp { .. }
        | HostKeyCommand::KillApp(_)
        | HostKeyCommand::ToggleSettings
        | HostKeyCommand::TogglePerfHud
        | HostKeyCommand::SaveState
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

/// What the app should do after feeding the palette an event.
#[derive(Clone, Debug, PartialEq)]
pub enum PaletteOutcome {
    /// The palette consumed the event without visible change.
    Ignored,
    /// Query, cursor, selection, hover, or scroll changed: redraw.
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
        cmd("Zoom In Content", HostKeyCommand::ContentZoomIn),
        cmd("Zoom Out Content", HostKeyCommand::ContentZoomOut),
        cmd("Reset Content Zoom", HostKeyCommand::ContentZoomReset),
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
/// into the executable item index.
#[must_use]
pub fn parse_palette_hit(hit_id: &str) -> Option<usize> {
    let rest = hit_id.strip_prefix("palette:")?;
    let idx = rest.split(':').next()?;
    idx.parse().ok()
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

/// True when `word` appears at a word boundary inside `haystack` (start of string or preceded by
/// a non-alphanumeric separator).
fn matches_word_boundary(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return true;
    }
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(word) {
        let pos = start + rel;
        let boundary = pos == 0
            || haystack[..pos]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        if boundary {
            return true;
        }
        let step = haystack[pos..].chars().next().map_or(1, char::len_utf8);
        start = pos + step;
    }
    false
}

/// Ordered character subsequence fuzzy match score on lowercased strings (`None` when `needle`
/// is not an ordered subsequence of `haystack`). Rewards word-start hits and contiguous runs.
fn fuzzy_subsequence_score(needle: &str, haystack: &str) -> Option<i32> {
    let n_chars: Vec<char> = needle.chars().collect();
    if n_chars.len() < 2 {
        return None;
    }
    let h_chars: Vec<char> = haystack.chars().collect();
    let mut ni = 0usize;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;
    for (hi, &hc) in h_chars.iter().enumerate() {
        if hc == n_chars[ni] {
            let at_boundary = hi == 0 || !h_chars[hi - 1].is_alphanumeric();
            if at_boundary {
                score += 24;
            }
            if let Some(prev) = prev_match {
                if hi == prev + 1 {
                    score += 18;
                } else {
                    score -= ((hi - prev - 1) as i32).min(12);
                }
            } else if hi == 0 {
                score += 30;
            }
            prev_match = Some(hi);
            ni += 1;
            if ni == n_chars.len() {
                // Penalize very long labels slightly so concise matches rank higher.
                score -= (h_chars.len() as i32 / 3).min(40);
                return Some(score);
            }
        }
    }
    None
}

/// Multi-tier fuzzy ranker:
/// exact (`5000`) > prefix (`4000`) > word-boundary (`3000`) > substring (`2000`) >
/// fuzzy subsequence (`1100`) > category / metadata keyword match (`900`).
fn score_catalog_match(
    query_lower: &str,
    words: &[String],
    label: &str,
    category: PaletteCategory,
    extra_blob: Option<&str>,
) -> Option<i32> {
    let lbl = label.to_lowercase();
    let cat = category.label().to_lowercase();

    if words.is_empty() {
        return Some(0);
    }

    if lbl == query_lower {
        return Some(5000);
    }
    if lbl.starts_with(query_lower) {
        return Some(4000 - (lbl.len() as i32).min(200));
    }

    let all_label_word_boundary = words.iter().all(|w| matches_word_boundary(&lbl, w));
    if all_label_word_boundary {
        let len_pen = (lbl.len() as i32).min(150);
        return Some(3000 - len_pen);
    }

    let all_label_substring = words.iter().all(|w| lbl.contains(w.as_str()));
    if all_label_substring {
        let boundary_bonus = words
            .iter()
            .filter(|w| matches_word_boundary(&lbl, w))
            .count() as i32
            * 40;
        let len_pen = (lbl.len() as i32).min(150);
        return Some(2000 + boundary_bonus - len_pen);
    }

    // Fuzzy subsequence on label when every word matches via substring or subsequence.
    let mut fuzzy_sum = 0i32;
    let mut all_label_fuzzy = true;
    for w in words {
        if lbl.contains(w.as_str()) {
            fuzzy_sum += 50;
        } else if let Some(fs) = fuzzy_subsequence_score(w, &lbl) {
            fuzzy_sum += fs;
        } else {
            all_label_fuzzy = false;
            break;
        }
    }
    if all_label_fuzzy {
        return Some(1100 + fuzzy_sum.clamp(-200, 500));
    }

    // Category + app metadata / keyword search (e.g. `"fleet"`, `"app fire"`, `"browser"`).
    let combined = match extra_blob {
        Some(blob) => format!("{lbl} {cat} {blob}"),
        None => format!("{lbl} {cat}"),
    };
    let all_meta_substring = words.iter().all(|w| combined.contains(w.as_str()));
    if all_meta_substring {
        let label_hits = words.iter().filter(|w| lbl.contains(w.as_str())).count() as i32;
        let cat_exact = i32::from(cat.starts_with(query_lower)) * 120;
        return Some(900 + label_hits * 60 + cat_exact - (lbl.len() as i32).min(120));
    }

    None
}

#[derive(Clone, Debug)]
enum ResolvedAction {
    Execute {
        command: HostKeyCommand,
        record_label: Option<String>,
    },
    Rename,
    HintOnly,
}

#[derive(Clone, Debug)]
struct ResolvedRow {
    label: String,
    category: String,
    shortcut: String,
    action: ResolvedAction,
}

struct ResolvedView {
    entries: Vec<PaletteEntry>,
    rows: Vec<ResolvedRow>,
    filtered_count: usize,
    total_count: usize,
    show_category_tags: bool,
}

/// Palette state: open flag, Unicode-aware query + caret, grouped browsing + session MRU
/// `recent_labels`, multi-tier fuzzy ranking, move-only hover, and native [`ScrollState`].
#[derive(Clone, Debug)]
pub struct CommandPalette {
    open: bool,
    query: String,
    query_cursor: usize,
    selected: usize,
    hovered: Option<usize>,
    last_pointer_pt: Option<Vec2>,
    scroll: ScrollState,
    card_size: (f32, f32),
    viewport_size: (f32, f32),
    last_metrics: PaletteListMetrics,
    commands: Vec<PaletteCommand>,
    app_commands: Vec<PaletteCommand>,
    /// Lowercased search index parallel to `app_commands` (includes keywords/generic_name/id).
    app_search_blobs: Vec<String>,
    dynamic_commands: Vec<PaletteCommand>,
    /// Session MRU command labels (newest first, capped at [`PALETTE_MAX_RECENT`]).
    recent_labels: Vec<String>,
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
            query_cursor: 0,
            selected: 0,
            hovered: None,
            last_pointer_pt: None,
            scroll: ScrollState::new(),
            card_size: (PALETTE_DEFAULT_WIDTH, PALETTE_DEFAULT_HEIGHT),
            viewport_size: (1280.0, 800.0),
            last_metrics: PaletteListMetrics::default(),
            commands,
            app_commands: Vec::new(),
            app_search_blobs: Vec::new(),
            dynamic_commands: Vec::new(),
            recent_labels: Vec::new(),
            prompt: None,
        }
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Current vertical pixel scroll offset inside the list viewport.
    #[must_use]
    pub fn scroll_px(&self) -> f32 {
        self.scroll.offset_px()
    }

    /// Session MRU recently executed command labels (newest first, max 4).
    #[must_use]
    pub fn recent_labels(&self) -> &[String] {
        &self.recent_labels
    }

    /// Restore persisted recent command labels (deduplicated and capped to [`PALETTE_MAX_RECENT`]).
    pub fn set_recent_labels(&mut self, labels: Vec<String>) {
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

    /// Record a command label at the head of the session MRU list.
    pub fn record_recent(&mut self, label: &str) {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent_labels.retain(|r| r != trimmed);
        self.recent_labels.insert(0, trimmed.to_owned());
        self.recent_labels.truncate(PALETTE_MAX_RECENT);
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

    /// Record the current pointer position when opening so a stationary cursor sitting over the
    /// palette card does not steal hover highlight until the user actually moves the mouse.
    pub fn seed_pointer(&mut self, pt: Option<Vec2>) {
        self.last_pointer_pt = pt;
        self.hovered = None;
    }

    /// Open with an empty query.
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.query_cursor = 0;
        self.selected = 0;
        self.hovered = None;
        self.scroll.reset();
        self.prompt = None;
    }

    /// Opens as the rename prompt for `prompt`, its query the current label.
    pub fn open_rename(&mut self, prompt: RenamePrompt) {
        self.open = true;
        self.query.clone_from(&prompt.current);
        self.query_cursor = self.query.chars().count();
        self.selected = 0;
        self.hovered = None;
        self.scroll.reset();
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
        self.query_cursor = self.query.chars().count();
        self.selected = 0;
        self.hovered = None;
        self.scroll.reset();
        self.prompt = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.query_cursor = 0;
        self.selected = 0;
        self.hovered = None;
        self.last_pointer_pt = None;
        self.scroll.reset();
        self.prompt = None;
    }

    /// Synchronize shared `glyph-ui` layout metrics (`card_rect`, `viewport_rect`,
    /// `content_height`, item spans) and clamp [`ScrollState`] bounds.
    pub fn sync_layout(
        &mut self,
        viewport: (f32, f32),
        card_size: (f32, f32),
        theme: &ThemeTokens,
    ) -> PaletteListMetrics {
        self.viewport_size = viewport;
        self.card_size = card_size;
        let model = self.model();
        let metrics = palette_list_metrics(&model, viewport, theme);
        self.scroll
            .set_bounds(metrics.content_height, metrics.viewport_rect[3]);
        self.last_metrics = metrics.clone();
        metrics
    }

    /// Direct 1:1 zero-lag trackpad / continuous pixel scroll (`delta_down_px > 0` scrolls down).
    /// Never alters keyboard `selected`.
    pub fn on_pixel_scroll(&mut self, delta_down_px: f32) -> bool {
        if !self.open {
            return false;
        }
        self.hovered = None;
        self.scroll.on_pixel_delta(delta_down_px)
    }

    /// Discrete mouse-wheel scroll (`lines_down > 0` scrolls down) with snappy ease-out &
    /// rapid-flick acceleration. Never alters keyboard `selected`.
    pub fn on_line_scroll(&mut self, lines_down: f32, now: Instant) -> bool {
        if !self.open {
            return false;
        }
        self.hovered = None;
        self.scroll.on_line_delta(lines_down, now)
    }

    /// Whether the palette scroll ease is currently animating.
    #[must_use]
    pub fn is_scroll_animating(&self) -> bool {
        self.open && self.scroll.is_animating()
    }

    /// Advance discrete/keyboard scroll ease by `dt_secs`, returning `(moved, still_animating)`.
    /// `moved` is `true` even on the final snapping frame so hosts always paint the settled offset.
    pub fn step_scroll(&mut self, dt_secs: f32) -> (bool, bool) {
        if !self.open {
            return (false, false);
        }
        self.scroll.step_with_change(dt_secs)
    }

    /// Snap any in-flight scroll ease immediately (used when `anim.enabled == false`).
    pub fn snap_scroll(&mut self) -> bool {
        self.scroll.snap()
    }

    /// Handle pointer motion over the palette. Only updates `hovered` when the pointer actually
    /// moved (`> 0.5px`) so a stationary mouse cursor never steals highlight during keyboard
    /// navigation or wheel scrolling.
    pub fn on_pointer_move(&mut self, pt: Vec2, hit_id: Option<&str>) -> (bool, CursorIcon) {
        if !self.open {
            return (false, CursorIcon::Default);
        }
        let cursor = match hit_id {
            Some(id) if parse_palette_hit(id).is_some() => CursorIcon::Pointer,
            Some("palette:query") => CursorIcon::Text,
            _ => CursorIcon::Default,
        };
        let moved = self
            .last_pointer_pt
            .is_none_or(|prev| prev.distance(pt) > PALETTE_HOVER_MOVE_THRESHOLD_PX);
        if !moved {
            return (false, cursor);
        }
        self.last_pointer_pt = Some(pt);
        let next_hover = hit_id.and_then(parse_palette_hit);
        let changed = self.hovered != next_hover;
        self.hovered = next_hover;
        (changed, cursor)
    }

    /// Bring the currently selected row (plus lookahead) smoothly into the scroll viewport.
    pub fn ensure_selected_visible(&mut self, animate: bool) -> bool {
        if let Some((y0, y1)) = self.last_metrics.item_y_span(self.selected) {
            self.scroll
                .ensure_visible(y0, y1, PALETTE_SELECT_LOOKAHEAD_PX, animate)
        } else {
            false
        }
    }

    fn clamp_selected(&mut self) {
        let count = self.resolve_view().rows.len();
        self.selected = self.selected.min(count.saturating_sub(1));
        if let Some(h) = self.hovered {
            if h >= count {
                self.hovered = None;
            }
        }
    }

    fn total_catalog_count(&self) -> usize {
        self.commands.len() + self.dynamic_commands.len() + self.app_commands.len()
    }

    /// Collect all live catalog items with their category and optional extra search blob.
    fn all_catalog_items(&self) -> Vec<(&PaletteCommand, PaletteCategory, Option<&str>)> {
        let mut items = Vec::with_capacity(self.total_catalog_count());
        for c in &self.commands {
            items.push((c, categorize_command(&c.command, &c.label), None));
        }
        for c in &self.dynamic_commands {
            items.push((c, categorize_command(&c.command, &c.label), None));
        }
        for (i, c) in self.app_commands.iter().enumerate() {
            let blob = self.app_search_blobs.get(i).map(String::as_str);
            items.push((c, categorize_command(&c.command, &c.label), blob));
        }
        items
    }

    fn find_catalog_by_label(&self, label: &str) -> Option<(&PaletteCommand, PaletteCategory)> {
        self.commands
            .iter()
            .chain(self.dynamic_commands.iter())
            .chain(self.app_commands.iter())
            .find(|c| c.label == label)
            .map(|c| (c, categorize_command(&c.command, &c.label)))
    }

    fn append_ranked_matches(&self, query_str: &str, out: &mut Vec<ResolvedRow>) {
        let q_lower = query_str.trim().to_lowercase();
        let words: Vec<String> = q_lower.split_whitespace().map(str::to_owned).collect();
        let mut scored: Vec<(i32, usize, ResolvedRow)> = Vec::new();
        for (ord, (c, cat, blob)) in self.all_catalog_items().into_iter().enumerate() {
            if let Some(score) = score_catalog_match(&q_lower, &words, &c.label, cat, blob) {
                scored.push((
                    score,
                    ord,
                    ResolvedRow {
                        label: c.label.clone(),
                        category: cat.label().to_owned(),
                        shortcut: c.shortcut.clone(),
                        action: ResolvedAction::Execute {
                            command: c.command.clone(),
                            record_label: Some(c.label.clone()),
                        },
                    },
                ));
            }
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.2.label.len().cmp(&b.2.label.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        out.extend(scored.into_iter().map(|(_, _, r)| r));
    }

    fn synthesize_run_row(cmd_str: &str) -> ResolvedRow {
        match parse_command_line(cmd_str) {
            Ok(argv) if !argv.is_empty() => ResolvedRow {
                label: format!("Run: {cmd_str}"),
                category: PaletteCategory::AppsAndStage.label().to_owned(),
                shortcut: "exec".to_owned(),
                action: ResolvedAction::Execute {
                    command: HostKeyCommand::LaunchApp(argv),
                    record_label: None,
                },
            },
            Ok(_) => ResolvedRow {
                label: "Run: <command>".to_owned(),
                category: PaletteCategory::AppsAndStage.label().to_owned(),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            },
            Err(err) => ResolvedRow {
                label: format!("Run: {cmd_str} ({err})"),
                category: PaletteCategory::AppsAndStage.label().to_owned(),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            },
        }
    }

    fn flat_view(
        rows: Vec<ResolvedRow>,
        total_count: usize,
        show_category_tags: bool,
    ) -> ResolvedView {
        let filtered_count = rows
            .iter()
            .filter(|r| !matches!(r.action, ResolvedAction::HintOnly))
            .count();
        let entries = rows
            .iter()
            .enumerate()
            .map(|(index, r)| PaletteEntry::Item {
                index,
                label: r.label.clone(),
                category: r.category.clone(),
                shortcut: r.shortcut.clone(),
            })
            .collect();
        ResolvedView {
            entries,
            rows,
            filtered_count,
            total_count,
            show_category_tags,
        }
    }

    fn grouped_browse_view(&self) -> ResolvedView {
        let total_count = self.total_catalog_count();
        let mut entries = Vec::new();
        let mut rows = Vec::new();

        // 1. `Recent` section first when non-empty (only live catalog entries).
        let recent_cmds: Vec<(&PaletteCommand, PaletteCategory)> = self
            .recent_labels
            .iter()
            .filter_map(|lbl| self.find_catalog_by_label(lbl))
            .take(PALETTE_MAX_RECENT)
            .collect();
        if !recent_cmds.is_empty() {
            entries.push(PaletteEntry::Header(
                PaletteCategory::Recent.label().to_owned(),
            ));
            for (c, _) in recent_cmds {
                let index = rows.len();
                entries.push(PaletteEntry::Item {
                    index,
                    label: c.label.clone(),
                    category: PaletteCategory::Recent.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                });
                rows.push(ResolvedRow {
                    label: c.label.clone(),
                    category: PaletteCategory::Recent.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                    action: ResolvedAction::Execute {
                        command: c.command.clone(),
                        record_label: Some(c.label.clone()),
                    },
                });
            }
        }

        // 2. Categorized catalog sections in canonical order.
        let catalog = self.all_catalog_items();
        for cat in PaletteCategory::CATALOG_ORDER {
            let group: Vec<&PaletteCommand> = catalog
                .iter()
                .filter(|(_, c_cat, _)| *c_cat == cat)
                .map(|(cmd, _, _)| *cmd)
                .collect();
            if group.is_empty() {
                continue;
            }
            entries.push(PaletteEntry::Header(cat.label().to_owned()));
            for c in group {
                let index = rows.len();
                entries.push(PaletteEntry::Item {
                    index,
                    label: c.label.clone(),
                    category: cat.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                });
                rows.push(ResolvedRow {
                    label: c.label.clone(),
                    category: cat.label().to_owned(),
                    shortcut: c.shortcut.clone(),
                    action: ResolvedAction::Execute {
                        command: c.command.clone(),
                        record_label: Some(c.label.clone()),
                    },
                });
            }
        }

        ResolvedView {
            entries,
            rows,
            filtered_count: total_count,
            total_count,
            show_category_tags: false,
        }
    }

    fn resolve_view(&self) -> ResolvedView {
        if let Some(prompt) = &self.prompt {
            let rows = Self::rename_rows(prompt, self.query.trim());
            return Self::flat_view(rows, 1, false);
        }
        let total_count = self.total_catalog_count();
        let trimmed_start = self.query.trim_start();
        let trimmed = trimmed_start.trim();

        // Empty query -> grouped browsing view (`Recent` + categorized sections).
        if trimmed.is_empty() {
            return self.grouped_browse_view();
        }

        // Explicit `> <cmd>` prefix.
        if let Some(after_gt) = trimmed_start.strip_prefix('>') {
            let rest = after_gt.trim();
            if rest.is_empty() {
                return Self::flat_view(
                    vec![ResolvedRow {
                        label: "Run: <command>".to_owned(),
                        category: PaletteCategory::AppsAndStage.label().to_owned(),
                        shortcut: "hint".to_owned(),
                        action: ResolvedAction::HintOnly,
                    }],
                    total_count,
                    false,
                );
            }
            let mut rows = vec![Self::synthesize_run_row(rest)];
            self.append_ranked_matches(rest, &mut rows);
            return Self::flat_view(rows, total_count, true);
        }

        // Explicit `repo <path>` prefix (case-insensitive `repo `, UTF-8 boundary safe).
        if trimmed_start
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("repo "))
        {
            let rest = trimmed_start[5..].trim();
            if !rest.is_empty() {
                let expanded = expand_tilde_path(rest);
                return Self::flat_view(
                    vec![ResolvedRow {
                        label: format!("Open 3D Repo: {}", expanded.display()),
                        category: PaletteCategory::ReposAndDocs.label().to_owned(),
                        shortcut: "repo".to_owned(),
                        action: ResolvedAction::Execute {
                            command: HostKeyCommand::SpawnRepoAt(expanded),
                            record_label: None,
                        },
                    }],
                    total_count,
                    true,
                );
            }
            return Self::flat_view(
                vec![ResolvedRow {
                    label: "Open 3D Repo: <path> (e.g. ~/dev/my-repo)".to_owned(),
                    category: PaletteCategory::ReposAndDocs.label().to_owned(),
                    shortcut: "hint".to_owned(),
                    action: ResolvedAction::HintOnly,
                }],
                total_count,
                false,
            );
        }

        // Explicit `run <cmd>` prefix (case-insensitive `run `, UTF-8 boundary safe).
        if trimmed_start
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("run "))
        {
            let rest = trimmed_start[4..].trim();
            if !rest.is_empty() {
                let mut rows = vec![Self::synthesize_run_row(rest)];
                self.append_ranked_matches(rest, &mut rows);
                return Self::flat_view(rows, total_count, true);
            }
            // `"run "` with nothing typed after it yet: match catalog items containing "run"
            // without synthesizing a bogus `Run: run` command.
            let mut rows = Vec::new();
            self.append_ranked_matches("run", &mut rows);
            return Self::flat_view(rows, total_count, true);
        }

        // Standard non-empty query -> flat fuzzy-ranked list with category tags.
        let mut rows = Vec::new();
        self.append_ranked_matches(trimmed, &mut rows);

        // Never execute arbitrary unmatched queries on accidental Enter (e.g. typos or
        // "shutdown"): require an explicit `>` or `run ` prefix and show a safe hint instead.
        if rows.is_empty() {
            rows.push(ResolvedRow {
                label: format!("No match — type '> {trimmed}' to run"),
                category: String::new(),
                shortcut: "hint".to_owned(),
                action: ResolvedAction::HintOnly,
            });
        }

        Self::flat_view(rows, total_count, true)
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
                category: String::new(),
                shortcut: "enter".to_owned(),
                action: ResolvedAction::Rename,
            },
            ResolvedRow {
                label: "Esc cancels · an empty name shows the program's own title".to_owned(),
                category: String::new(),
                shortcut: String::new(),
                action: ResolvedAction::HintOnly,
            },
        ]
    }

    /// What `glyph_ui::build_palette` draws.
    #[must_use]
    pub fn model(&self) -> PaletteModel {
        let view = self.resolve_view();
        let len = view.rows.len();
        let rename_mode = self.prompt.is_some();
        let placeholder = if rename_mode {
            "New terminal label (empty clears)…".to_owned()
        } else {
            "Type a command, category, or '> cmd'…".to_owned()
        };
        let footer_hint = if rename_mode {
            "↵ save  ·  Esc cancel".to_owned()
        } else {
            "↑↓ move  ·  ↵ run  ·  Esc close".to_owned()
        };
        PaletteModel {
            query: self.query.clone(),
            query_cursor: Some(self.query_cursor.min(self.query.chars().count())),
            placeholder,
            entries: view.entries,
            selected: self.selected.min(len.saturating_sub(1)),
            hovered: self.hovered.filter(|&h| h < len),
            scroll_px: self.scroll.offset_px(),
            filtered_count: view.filtered_count,
            total_count: view.total_count,
            show_category_tags: view.show_category_tags,
            footer_hint,
            rename_mode,
            card_width: self.card_size.0,
            card_height: self.card_size.1,
        }
    }

    /// Run the visible row `row` and close (or ignore if out-of-range / non-executable hint).
    pub fn execute_row(&mut self, row: usize) -> PaletteOutcome {
        let view = self.resolve_view();
        match view.rows.get(row) {
            Some(ResolvedRow {
                action:
                    ResolvedAction::Execute {
                        command,
                        record_label,
                    },
                ..
            }) => {
                let command = command.clone();
                if let Some(lbl) = record_label.as_deref() {
                    self.record_recent(lbl);
                }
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
        let count = self.resolve_view().rows.len();
        let row = self.selected.min(count.saturating_sub(1));
        self.execute_row(row)
    }

    /// Handle a click on a `build_palette` hit box (`palette:backdrop` closes, `palette:<idx>`
    /// executes that row, interior `palette:card` / `palette:query` / `palette:scroll_area` absorb).
    pub fn click_hit(&mut self, hit_id: &str) -> PaletteOutcome {
        if hit_id == "palette:backdrop" {
            self.close();
            return PaletteOutcome::Closed;
        }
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

    /// Current character-index caret inside `query`.
    #[must_use]
    pub fn query_cursor(&self) -> usize {
        self.query_cursor.min(self.query.chars().count())
    }

    /// Clear the palette query text (returns `Updated` if non-empty).
    pub fn clear_query(&mut self) -> PaletteOutcome {
        if !self.open || self.query.is_empty() {
            return PaletteOutcome::Ignored;
        }
        self.query.clear();
        self.query_cursor = 0;
        self.selected = 0;
        self.hovered = None;
        self.scroll.reset();
        PaletteOutcome::Updated
    }

    /// Insert committed IME/composed or pasted text at the current cursor position while open.
    pub fn handle_text(&mut self, text: &str) -> PaletteOutcome {
        if !self.open {
            return PaletteOutcome::Ignored;
        }
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return PaletteOutcome::Ignored;
        }
        let cur = self.query_cursor();
        let byte_idx = char_to_byte_idx(&self.query, cur);
        self.query.insert_str(byte_idx, &clean);
        self.query_cursor = cur + clean.chars().count();
        self.selected = 0;
        self.hovered = None;
        self.scroll.reset();
        PaletteOutcome::Updated
    }

    fn delete_prev_word(&mut self) -> bool {
        let cur = self.query_cursor();
        if cur == 0 {
            return false;
        }
        let chars: Vec<char> = self.query.chars().collect();
        let mut new_cur = cur;
        while new_cur > 0 && chars[new_cur - 1].is_whitespace() {
            new_cur -= 1;
        }
        while new_cur > 0 && !chars[new_cur - 1].is_whitespace() {
            new_cur -= 1;
        }
        let start_b = char_to_byte_idx(&self.query, new_cur);
        let end_b = char_to_byte_idx(&self.query, cur);
        self.query.replace_range(start_b..end_b, "");
        self.query_cursor = new_cur;
        self.selected = 0;
        self.hovered = None;
        self.scroll.reset();
        true
    }

    fn page_step(&self) -> usize {
        let vh = self.scroll.viewport_height();
        if vh > 0.0 {
            (vh / 34.0).floor().max(1.0) as usize
        } else {
            8
        }
    }

    fn move_selection(&mut self, count: usize, next: usize) -> PaletteOutcome {
        if self.prompt.is_some() {
            self.selected = 0;
            return PaletteOutcome::Ignored;
        }
        if count > 0 {
            self.selected = next.min(count - 1);
            self.hovered = None;
            let _ = self.ensure_selected_visible(true);
        }
        PaletteOutcome::Updated
    }

    /// Handle one key event while open:
    /// - Selection: `Up`/`Down`, `Ctrl+N`/`Ctrl+P`, `Ctrl+J`/`Ctrl+K` (wrap-around), `PageUp`/`PageDown`
    /// - Cursor & editing: `Left`/`Right`/`Home`/`End`, `Backspace`, `Delete`, `Ctrl+U`, `Ctrl+W`, typing
    /// - Actions: `Enter` runs, `Escape` closes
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
        let ctrl_only = mods.ctrl && !mods.alt && !mods.super_key && !mods.shift;
        let letter = |ch: &str, keycode: &str| {
            key.eq_ignore_ascii_case(ch) || code.as_deref() == Some(keycode)
        };

        if named("Escape") {
            self.close();
            return PaletteOutcome::Closed;
        }
        if named("Enter") || named("NumpadEnter") {
            return self.execute_selected();
        }

        let count = self.resolve_view().rows.len();

        // Selection navigation (`Up`/`Down`, `Ctrl+N`/`Ctrl+P`, `Ctrl+J`/`Ctrl+K`, `PageUp`/`PageDown`).
        if named("ArrowDown") || (ctrl_only && (letter("n", "KeyN") || letter("j", "KeyJ"))) {
            let next = if count > 0 {
                (self.selected.min(count - 1) + 1) % count
            } else {
                0
            };
            return self.move_selection(count, next);
        }
        if named("ArrowUp") || (ctrl_only && (letter("p", "KeyP") || letter("k", "KeyK"))) {
            let next = if count > 0 {
                let cur = self.selected.min(count - 1);
                if cur == 0 {
                    count - 1
                } else {
                    cur - 1
                }
            } else {
                0
            };
            return self.move_selection(count, next);
        }
        if named("PageDown") {
            let next = if count > 0 {
                (self.selected.min(count - 1) + self.page_step()).min(count - 1)
            } else {
                0
            };
            return self.move_selection(count, next);
        }
        if named("PageUp") {
            let next = if count > 0 {
                self.selected
                    .min(count - 1)
                    .saturating_sub(self.page_step())
            } else {
                0
            };
            return self.move_selection(count, next);
        }

        // Line-editing Ctrl chords (`Ctrl+U` clear query, `Ctrl+W` delete previous word).
        if ctrl_only && letter("u", "KeyU") {
            return self.clear_query();
        }
        if ctrl_only && letter("w", "KeyW") {
            return if self.delete_prev_word() {
                PaletteOutcome::Updated
            } else {
                PaletteOutcome::Ignored
            };
        }

        // Query caret movement (`Left`/`Right`/`Home`/`End`).
        let char_len = self.query.chars().count();
        let cur = self.query_cursor.min(char_len);
        if named("ArrowLeft") {
            if cur > 0 {
                self.query_cursor = cur - 1;
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }
        if named("ArrowRight") {
            if cur < char_len {
                self.query_cursor = cur + 1;
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }
        if named("Home") {
            if cur > 0 {
                self.query_cursor = 0;
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }
        if named("End") {
            if cur < char_len {
                self.query_cursor = char_len;
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }

        // `Backspace` and `Delete` around `query_cursor`.
        if named("Backspace") {
            if cur > 0 {
                let start_b = char_to_byte_idx(&self.query, cur - 1);
                let end_b = char_to_byte_idx(&self.query, cur);
                self.query.replace_range(start_b..end_b, "");
                self.query_cursor = cur - 1;
                self.selected = 0;
                self.hovered = None;
                self.scroll.reset();
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }
        if named("Delete") {
            if cur < char_len {
                let start_b = char_to_byte_idx(&self.query, cur);
                let end_b = char_to_byte_idx(&self.query, cur + 1);
                self.query.replace_range(start_b..end_b, "");
                self.selected = 0;
                self.hovered = None;
                self.scroll.reset();
                return PaletteOutcome::Updated;
            }
            return PaletteOutcome::Ignored;
        }

        if mods.ctrl || mods.alt || mods.super_key {
            return PaletteOutcome::Ignored;
        }
        match text.as_deref() {
            Some(t) if !t.is_empty() && !t.chars().any(char::is_control) => self.handle_text(t),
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

    fn model_items(model: &PaletteModel) -> Vec<(String, String)> {
        model
            .entries
            .iter()
            .filter_map(|e| match e {
                PaletteEntry::Item {
                    label, shortcut, ..
                } => Some((label.clone(), shortcut.clone())),
                PaletteEntry::Header(_) => None,
            })
            .collect()
    }

    fn model_headers(model: &PaletteModel) -> Vec<String> {
        model
            .entries
            .iter()
            .filter_map(|e| match e {
                PaletteEntry::Header(h) => Some(h.clone()),
                PaletteEntry::Item { .. } => None,
            })
            .collect()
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

    fn press_ctrl(key: &str, code: &str) -> SurfaceInput {
        SurfaceInput::Key {
            key: key.to_owned(),
            code: Some(code.to_owned()),
            text: None,
            pressed: true,
            repeat: false,
            mods: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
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
    fn grouped_browsing_and_recent_promotion_order_sections_cleanly() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.open();
        let m = p.model();
        assert!(!m.show_category_tags);
        assert_eq!(
            model_headers(&m),
            vec![
                "Fleet & Terminals",
                "Windows & Layout",
                "View & Workspaces",
                "Repos & Docs",
                "Apps & Stage",
            ]
        );

        // Execute "Reset Camera" then "Open Settings" -> both promote to `Recent` (newest first).
        type_str(&mut p, "Reset Camera");
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::ResetCamera)
        );
        p.open();
        type_str(&mut p, "Open Settings");
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::ToggleSettings)
        );

        p.open();
        let m2 = p.model();
        assert_eq!(model_headers(&m2)[0], "Recent");
        let items = model_items(&m2);
        assert_eq!(items[0].0, "Open Settings");
        assert_eq!(items[1].0, "Reset Camera");

        // Cap at PALETTE_MAX_RECENT (4) and deduplicate on repeat execution.
        p.record_recent("Toggle Overview");
        p.record_recent("New Terminal");
        p.record_recent("Save Layout State");
        assert_eq!(p.recent_labels().len(), PALETTE_MAX_RECENT);
        assert_eq!(p.recent_labels()[0], "Save Layout State");
    }

    #[test]
    fn query_filters_case_insensitively_and_ranks_fuzzy_and_category_queries() {
        let mut p = CommandPalette::new(StageModKey::Super);
        p.open();
        assert_eq!(p.filtered().len(), p.commands().len());
        type_str(&mut p, "TOGGLE");
        let m = p.model();
        assert!(m.show_category_tags);
        assert!(model_headers(&m).is_empty());
        let labels: Vec<String> = model_items(&m).into_iter().map(|(l, _)| l).collect();
        assert!(labels.iter().all(|l| l.to_lowercase().contains("toggle")));
        assert!(labels.iter().any(|l| l == "Toggle Perf HUD"));
        assert!(labels.iter().any(|l| l == "Toggle Dock Sidebar"));
        assert!(labels.iter().any(|l| l == "Toggle Minimap"));
        assert!(labels
            .iter()
            .any(|l| l == "Toggle Navigation Mode (Camera Pan / Row Slide)"));
        assert_eq!(labels.len(), 9);
        type_str(&mut p, " full");
        assert_eq!(model_items(&p.model())[0].0, "Toggle Fullscreen");
        assert_eq!(model_items(&p.model()).len(), 1);

        // Backspace widens again.
        for _ in 0..5 {
            p.handle_key(&press("Backspace", None));
        }
        assert_eq!(p.query(), "TOGGLE");

        // Unmatched query yields a safe non-executing hint row.
        type_str(&mut p, "zzz");
        assert!(p.filtered().is_empty());
        assert_eq!(
            model_items(&p.model()),
            vec![(
                "No match — type '> TOGGLEzzz' to run".to_owned(),
                "hint".to_owned()
            )]
        );
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
        assert!(p.is_open());

        // Category search (`"fleet"`) surfaces `Fleet & Terminals` items with category tags.
        p.clear_query();
        type_str(&mut p, "fleet");
        let fleet_m = p.model();
        assert!(fleet_m.show_category_tags);
        let fleet_labels: Vec<String> = model_items(&fleet_m).into_iter().map(|(l, _)| l).collect();
        assert!(fleet_labels.iter().any(|l| l == "New Terminal"));
        assert!(fleet_labels
            .iter()
            .any(|l| l == "Split Terminal Right (Vertical)"));

        // Fuzzy subsequence (`"t3d"`) finds `"Toggle 3D Perspective"`.
        p.clear_query();
        type_str(&mut p, "t3d");
        assert_eq!(model_items(&p.model())[0].0, "Toggle 3D Perspective");
    }

    #[test]
    fn keyboard_ergonomics_ctrl_nav_word_delete_caret_and_page_jumps_work() {
        let mut p = CommandPalette::new(StageModKey::Super);
        let theme = ThemeTokens::default();
        p.open();
        p.sync_layout((1280.0, 800.0), (480.0, 520.0), &theme);

        // Ctrl+N / Ctrl+J advance; Ctrl+P / Ctrl+K go back and wrap.
        assert_eq!(p.selected(), 0);
        assert_eq!(
            p.handle_key(&press_ctrl("n", "KeyN")),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 1);
        assert_eq!(
            p.handle_key(&press_ctrl("j", "KeyJ")),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 2);
        assert_eq!(
            p.handle_key(&press_ctrl("p", "KeyP")),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 1);
        assert_eq!(
            p.handle_key(&press_ctrl("k", "KeyK")),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 0);
        assert_eq!(
            p.handle_key(&press_ctrl("p", "KeyP")),
            PaletteOutcome::Updated
        );
        let last = model_items(&p.model()).len() - 1;
        assert_eq!(p.selected(), last);

        // PageUp / PageDown move by viewport page without panicking.
        assert_eq!(
            p.handle_key(&press("PageUp", None)),
            PaletteOutcome::Updated
        );
        assert!(p.selected() < last);
        assert_eq!(
            p.handle_key(&press("PageDown", None)),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), last);

        // Cursor editing: Left, Right, Home, End, Delete, Ctrl+W, Ctrl+U.
        type_str(&mut p, "alpha beta");
        assert_eq!(p.query(), "alpha beta");
        assert_eq!(p.query_cursor(), 10);
        p.handle_key(&press("Home", None));
        assert_eq!(p.query_cursor(), 0);
        p.handle_key(&press("Delete", None));
        assert_eq!(p.query(), "lpha beta");
        p.handle_key(&press("ArrowRight", None));
        assert_eq!(p.query_cursor(), 1);
        p.handle_key(&press("End", None));
        assert_eq!(p.query_cursor(), 9);
        assert_eq!(
            p.handle_key(&press_ctrl("w", "KeyW")),
            PaletteOutcome::Updated
        );
        assert_eq!(p.query(), "lpha ");
        assert_eq!(
            p.handle_key(&press_ctrl("u", "KeyU")),
            PaletteOutcome::Updated
        );
        assert_eq!(p.query(), "");
        assert_eq!(p.query_cursor(), 0);
    }

    #[test]
    fn move_only_hover_wheel_isolation_and_backdrop_dismiss_work() {
        let mut p = CommandPalette::new(StageModKey::Super);
        let theme = ThemeTokens::default();
        p.open();
        p.seed_pointer(Some(Vec2::new(640.0, 260.0)));
        p.sync_layout((1280.0, 800.0), (480.0, 420.0), &theme);

        // Stationary pointer (delta <= 0.5px) must NOT steal hover.
        let (changed, _) = p.on_pointer_move(Vec2::new(640.2, 260.1), Some("palette:3"));
        assert!(!changed);
        assert_eq!(p.model().hovered, None);

        // Real pointer move (> 0.5px) highlights the hovered row and shows Pointer cursor.
        let (changed, cursor) = p.on_pointer_move(Vec2::new(644.0, 262.0), Some("palette:3"));
        assert!(changed);
        assert_eq!(cursor, CursorIcon::Pointer);
        assert_eq!(p.model().hovered, Some(3));

        // Keyboard navigation clears hover without changing `last_pointer_pt`.
        assert_eq!(
            p.handle_key(&press("ArrowDown", None)),
            PaletteOutcome::Updated
        );
        assert_eq!(p.selected(), 1);
        assert_eq!(p.model().hovered, None);

        // Wheel scrolling scrolls pixels cleanly without changing keyboard `selected`.
        assert!(p.on_pixel_scroll(84.5));
        assert!((p.scroll_px() - 84.5).abs() < 1e-3);
        assert_eq!(p.selected(), 1);

        // Clicking interior card absorbs; clicking backdrop dismisses.
        assert_eq!(p.click_hit("palette:card"), PaletteOutcome::Ignored);
        assert!(p.is_open());
        assert_eq!(p.click_hit("palette:backdrop"), PaletteOutcome::Closed);
        assert!(!p.is_open());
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
        let expected_cmd = match p.execute_row(1) {
            PaletteOutcome::Execute(cmd) => cmd,
            other => panic!("expected execute, got {other:?}"),
        };
        assert!(matches!(expected_cmd, HostKeyCommand::LaunchApp(_)));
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
        let dl = build_palette(&p.model(), (1280.0, 800.0), &theme);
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
            model_items(&p.model()),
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
            model_items(&p.model()),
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
        assert!(p.selected() < model_items(&p.model()).len());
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
        let items = model_items(&p.model());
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
            model_items(&p.model())[0],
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
        let items = model_items(&p.model());
        assert_eq!(items[0].1, "hint");
        assert!(items[0].0.contains("unclosed double quote"));
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
        assert!(p.is_open(), "palette stays open on parse hint");

        // Bare `>` does not execute a bogus `>` binary.
        p.close();
        p.open();
        type_str(&mut p, ">");
        assert_eq!(model_items(&p.model())[0].1, "hint");
        assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
        assert!(p.is_open());

        // `> firefox` prepends `Run: firefox` at row 0 and keeps matching `App: Firefox` at row 1.
        p.open();
        type_str(&mut p, "> firefox");
        let items = model_items(&p.model());
        assert_eq!(items[0], ("Run: firefox".to_owned(), "exec".to_owned()));
        assert_eq!(items[1], ("App: Firefox".to_owned(), "app".to_owned()));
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
            model_items(&p.model()),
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
            model_items(&p.model()),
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
        assert_eq!(model_items(&p.model()).len(), 1);
        assert_eq!(model_items(&p.model())[0].1, "hint");
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Ignored,
            "empty `repo ` must show hint only and not execute on Enter"
        );

        type_str(&mut p, "/tmp/demo-repo");
        assert_eq!(
            model_items(&p.model()),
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
            model_items(&p.model())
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
        assert!(model.rename_mode);
        let items = model_items(&model);
        assert_eq!(items[0].0, "Keep dev/t3 as “builder”");
        assert!(items[1].0.starts_with("Esc cancels"));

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
        let items = model_items(&p.model());
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0].0, "Rename dev/t3 to “split”");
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
        assert_eq!(model_items(&p.model())[0].0, "Clear the label of dev/t3");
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
        assert!(!p.model().rename_mode);
        assert!(model_items(&p.model())
            .iter()
            .any(|(l, _)| l == "Rename Terminal…"));
    }
}
