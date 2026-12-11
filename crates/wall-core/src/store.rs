//! Port of `wall/WallStore.js`: the wall's durable state persisted as a JSON file on disk
//! in place of browser `localStorage`.
//!
//! Stores terminal positions, custom names, attached rmuxai targets, hidden flags, groups
//! (including split trees), panel placements and sizes (`sidebar`, `status`, `settings`,
//! `help`, and the palette's size), dialled configuration overrides, fullscreen state and per-terminal fullscreen text sizes,
//! and Agent View entries. Each store instance is scoped by a name passed at construction
//! (where the JS app scopes by relay port), pruned against live terminal ids on connect, and
//! written atomically via a sibling temporary file renamed into place.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::config::{AgentSide, GroupLayout};
use crate::desktop::Desktop;
use crate::dock::{DockWidths, PanelKind, PanelSize, PALETTE_LIMITS};
use crate::geom::Point;
use crate::sidebar::SidebarMode;
use crate::split::{self, SplitNode};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default directory where the native wall stores `wall-<namespace>.json` files.
///
/// Follows the scratch-daemon rule: when `$G3D_TERMD_DIR` is set and non-empty,
/// the store lives inside that directory beside `termd-<ns>.sock` and `wall-<ns>.sock`
/// so tests and probes never touch a user's saved wall. Otherwise uses
/// `~/Library/Application Support/glyph3d/wall` on macOS and
/// `${XDG_STATE_HOME:-~/.local/state}/glyph3d/wall` on Linux/Unix.
pub fn default_store_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("G3D_TERMD_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/glyph3d/wall")
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"))
            .join("glyph3d/wall")
    }
}

/// Backing persistence seam for [`WallStore`], allowing disk directories in production and
/// temporary directories or custom in-memory/failing backends in tests.
pub trait Storage {
    /// Load the raw JSON document for `scope`, returning `Ok(None)` when none exists yet.
    fn load(&self, scope: &str) -> io::Result<Option<Vec<u8>>>;

    /// Persist `bytes` whole for `scope`.
    fn save(&self, scope: &str, bytes: &[u8]) -> io::Result<()>;
}

/// File-backed [`Storage`] writing `<dir>/wall-<scope>.json` atomically via a temporary sibling
/// file followed by `fs::rename`.
#[derive(Clone, Debug)]
pub struct DiskStorage {
    dir: PathBuf,
}

impl DiskStorage {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        DiskStorage { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of the JSON file for `scope` inside this directory.
    pub fn path_for(&self, scope: &str) -> PathBuf {
        Self::file_path(&self.dir, scope)
    }

    /// Injective, path-traversal-safe filename for `scope` inside `dir`.
    pub fn file_path(dir: &Path, scope: &str) -> PathBuf {
        let mut safe = String::with_capacity(scope.len());
        if scope.is_empty() {
            safe.push_str("default");
        } else {
            for b in scope.bytes() {
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
                    safe.push(char::from(b));
                } else {
                    safe.push_str(&format!("%{b:02X}"));
                }
            }
        }
        dir.join(format!("wall-{safe}.json"))
    }
}

impl Storage for DiskStorage {
    fn load(&self, scope: &str) -> io::Result<Option<Vec<u8>>> {
        let path = self.path_for(scope);
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn save(&self, scope: &str, bytes: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let path = self.path_for(scope);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("wall-store.json");
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = self
            .dir
            .join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        if let Err(err) = fs::write(&temp_path, bytes) {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&temp_path, &path) {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
        Ok(())
    }
}

/// Scoped logical key names matching `WallStore.keys` (`glyph3d.wall.<scope>.<what>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreKeys {
    pub positions: String,
    pub names: String,
    pub hidden: String,
    pub groups: String,
    pub sidebar: String,
    pub status: String,
    pub config: String,
    pub settings: String,
    pub help: String,
    pub fullscreen: String,
    pub fullscreen_text: String,
    pub agent_views: String,
    pub attached: String,
    pub palette: String,
}

impl StoreKeys {
    pub fn new(scope: &str) -> Self {
        let k = |what: &str| format!("glyph3d.wall.{scope}.{what}");
        StoreKeys {
            positions: k("positions"),
            names: k("names"),
            hidden: k("hidden"),
            groups: k("groups"),
            sidebar: k("sidebar"),
            status: k("status"),
            config: k("config"),
            settings: k("settings"),
            help: k("help"),
            fullscreen: k("fullscreen"),
            fullscreen_text: k("fullscreenText"),
            agent_views: k("agentViews"),
            attached: k("attached"),
            palette: k("palette"),
        }
    }
}

/// Serde mirror for [`Point`] so `geom.rs` stays untouched.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct StoredPoint {
    x: f64,
    y: f64,
}

impl From<Point> for StoredPoint {
    fn from(p: Point) -> Self {
        StoredPoint { x: p.x, y: p.y }
    }
}

impl From<StoredPoint> for Point {
    fn from(p: StoredPoint) -> Self {
        Point::new(p.x, p.y)
    }
}

mod serde_point {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::StoredPoint;
    use crate::geom::Point;

    pub fn serialize<S: Serializer>(point: &Point, serializer: S) -> Result<S::Ok, S::Error> {
        StoredPoint::from(*point).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Point, D::Error> {
        StoredPoint::deserialize(deserializer).map(Point::from)
    }
}

mod serde_opt_point {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::StoredPoint;
    use crate::geom::Point;

    pub fn serialize<S: Serializer>(
        point: &Option<Point>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        point.map(StoredPoint::from).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Point>, D::Error> {
        Option::<StoredPoint>::deserialize(deserializer).map(|opt| opt.map(Point::from))
    }
}

/// Persisted split geometry and pane tree of a `split`-layout [`WallGroup`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WallSplit {
    pub w: f64,
    pub h: f64,
    pub bars: bool,
    pub tree: SplitNode,
}

/// A terminal group as persisted in [`WallStore`]: a column, one level deep
/// (the strips batch, 2026-12-11).
///
/// Loading migrates a store written before: a `tile`, `split` or
/// `freeform` group reads as a `stack` of the same members (a split's in its
/// panes' reading order), packed again from where they stand; a nested group
/// reads as a column of its own. Every group and terminal id is kept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "StoredGroup")]
pub struct WallGroup {
    pub name: String,
    pub layout: GroupLayout,
    /// The old tile grid's column count, always 1 since columns (read for nothing, never
    /// written: a store's `columns` are the desktop's).
    #[serde(skip)]
    pub columns: usize,
    pub gap: f64,
    #[serde(default, with = "serde_opt_point")]
    pub origin: Option<Point>,
    pub members: Vec<String>,
    /// The column's rect and the stack's pane tree, made again on every
    /// layout from `members` ([`crate::groups`]).
    #[serde(default)]
    pub split: Option<WallSplit>,
    /// The agent (`name@host`) whose team this group is, when agent teams
    /// formed it (`wall.agents.teams`, 2026-12-04).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// The tab a `tabs` column shows ([`WallGroup::shown_tab`]); `None`
    /// shows its first shown member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// The group as a desktop (desktops, 2026-12-11): its columns of panes, the active
    /// column, its view and size. The authority for its members' grouping and order;
    /// [`Self::members`] is derived from it ([`Self::sync_desk`]). Written flat beside the
    /// group's other fields (`columns`, `activeColumn`, `viewOffset`, …).
    #[serde(flatten)]
    pub desk: Desktop,
}

impl WallGroup {
    /// The layout the column API reports: `tabs` for a desktop that is one tabbed column
    /// (or a legacy tabs group), else `stack`.
    pub fn layout_name(&self) -> &'static str {
        let tabbed = self.desk.columns.len() == 1
            && self.desk.columns[0].display == crate::desktop::Display::Tabbed;
        if self.layout == GroupLayout::Tabs || tabbed {
            GroupLayout::Tabs.as_str()
        } else {
            GroupLayout::Stack.as_str()
        }
    }

    /// The panes the desktop shows, column by column, top to bottom, of those `shown` lets
    /// through (on the wall, not hidden): every pane of a stacked column; of a tabbed one,
    /// its active pane, else its first shown. A legacy `tabs` group shows its one tab
    /// ([`Self::shown_tab`]).
    pub fn desk_shown(&self, shown: impl Fn(&str) -> bool) -> Vec<String> {
        if self.layout == GroupLayout::Tabs {
            return self
                .shown_tab(&shown)
                .map(str::to_owned)
                .into_iter()
                .collect();
        }
        let mut out = Vec::new();
        for col in &self.desk.columns {
            match col.display {
                crate::desktop::Display::Normal => out.extend(
                    col.panes
                        .iter()
                        .filter(|p| shown(&p.id))
                        .map(|p| p.id.clone()),
                ),
                crate::desktop::Display::Tabbed => {
                    let tab = col
                        .panes
                        .get(col.active)
                        .filter(|p| shown(&p.id))
                        .or_else(|| col.panes.iter().find(|p| shown(&p.id)));
                    out.extend(tab.map(|p| p.id.clone()));
                }
            }
        }
        out
    }

    /// Bring the desktop in step with [`Self::members`] as the group API set it: a pane no
    /// longer a member leaves its column, a member in none gets a column of its own at the
    /// end (half width); panes and columns take the members' order (a column by its first
    /// pane), the active pane and column kept; then `members` reads the desktop.
    pub fn sync_desk(&mut self) {
        let gone: Vec<String> = self
            .desk
            .pane_ids()
            .filter(|id| !self.members.contains(id))
            .cloned()
            .collect();
        for id in gone {
            self.desk.remove(&id);
        }
        for m in &self.members {
            if self.desk.find(m).is_none() {
                let end = self.desk.columns.len();
                self.desk
                    .add_column(m.clone(), crate::desktop::DEFAULT_WIDTH, Some(end), false);
            }
        }
        let rank = |id: &str| {
            self.members
                .iter()
                .position(|m| m == id)
                .unwrap_or(usize::MAX)
        };
        let active = self.desk.active_pane().cloned();
        for col in &mut self.desk.columns {
            let shown = col.panes.get(col.active).map(|p| p.id.clone());
            col.panes.sort_by_key(|p| rank(&p.id));
            if let Some(shown) = shown {
                col.active = col.panes.iter().position(|p| p.id == shown).unwrap_or(0);
            }
        }
        self.desk.columns.sort_by_key(|c| {
            c.panes
                .iter()
                .map(|p| rank(&p.id))
                .min()
                .unwrap_or(usize::MAX)
        });
        if let Some(active) = active {
            self.desk.focus(&active);
        }
        self.members = self.desk.pane_ids().cloned().collect();
    }

    /// The member a `tabs` column draws: [`Self::active`] when it is a
    /// member and `shown(it)`, else the first member `shown` lets through.
    /// `None` for a stack, or when no member is shown. The one definition
    /// of the shown tab: the wall model's `tab_hidden` and
    /// [`crate::groups::Groups`] both ask it.
    pub fn shown_tab(&self, shown: impl Fn(&str) -> bool) -> Option<&str> {
        if self.layout != GroupLayout::Tabs {
            return None;
        }
        self.active
            .as_deref()
            .filter(|a| self.members.iter().any(|m| m == a) && shown(a))
            .or_else(|| self.members.iter().map(String::as_str).find(|m| shown(m)))
    }
}

/// A [`WallGroup`] as read from disk, any layout a store has ever written.
#[derive(Deserialize)]
struct StoredGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    layout: String,
    #[serde(default = "default_group_gap")]
    gap: f64,
    #[serde(default, with = "serde_opt_point")]
    origin: Option<Point>,
    #[serde(default)]
    members: Vec<String>,
    /// Read leniently: an old layout's split is only read for its panes'
    /// order and then dropped, and a column's is made again on layout, so
    /// one this build cannot read costs nothing but the old size.
    #[serde(default)]
    split: Option<serde_json::Value>,
    #[serde(default)]
    team: Option<String>,
    #[serde(default)]
    active: Option<String>,
    /// The desktop's columns (an array); a store from before desktops wrote the old tile
    /// grid's count here, a number, read as none.
    #[serde(default)]
    columns: serde_json::Value,
    #[serde(default, rename = "activeColumn")]
    active_column: usize,
    #[serde(default, rename = "viewOffset")]
    view_offset: f64,
    #[serde(default, rename = "prevOnRemoval")]
    prev_on_removal: Option<usize>,
    #[serde(default)]
    size: Option<(f64, f64)>,
    #[serde(default)]
    scale: Option<f64>,
    #[serde(default, rename = "heightPresets")]
    height_presets: Vec<f64>,
}

/// A group a store wrote without its gap gets the wall's default one.
fn default_group_gap() -> f64 {
    crate::config::WallConfig::default().group_gap
}

impl From<StoredGroup> for WallGroup {
    fn from(raw: StoredGroup) -> WallGroup {
        let split = raw
            .split
            .and_then(|v| serde_json::from_value::<WallSplit>(v).ok());
        let (layout, split, members) = match GroupLayout::parse(&raw.layout) {
            Some(layout) => (layout, split, raw.members),
            // A layout from before columns: the members stack in the order
            // they read (a split's panes as its tree has them), packed again
            // from where they stand, so no one is resized by the load.
            None => {
                let mut members = raw.members;
                if raw.layout == "split" {
                    if let Some(split) = split.as_ref() {
                        let order = crate::split::leaves(&split.tree);
                        members.sort_by_key(|m| {
                            order.iter().position(|o| o == m).unwrap_or(usize::MAX)
                        });
                    }
                }
                (GroupLayout::Stack, None, members)
            }
        };
        // The desktop: as the store wrote it, else (a store from before desktops) each
        // member a column of its own at half width, the shown tab's column active.
        let columns: Vec<crate::desktop::Column> =
            serde_json::from_value(raw.columns).unwrap_or_default();
        let migrated = columns.is_empty();
        let mut desk = Desktop {
            columns,
            active: raw.active_column,
            view_offset: raw.view_offset,
            prev_on_removal: raw.prev_on_removal,
            size: raw.size,
            scale: raw.scale.unwrap_or(1.0),
            height_presets: raw.height_presets,
        };
        if desk.active >= desk.columns.len() {
            desk.active = 0;
        }
        let mut group = WallGroup {
            name: raw.name,
            // Migrated, a tabs column's members are columns of their own, all shown.
            layout: if migrated { GroupLayout::Stack } else { layout },
            columns: 1,
            gap: raw.gap,
            origin: raw.origin,
            // Written beside the columns, they agree; a member the columns lack (or a store
            // from before desktops) gets a column of its own: no id is lost.
            members: if migrated {
                members
            } else {
                let mut all: Vec<String> = desk.pane_ids().cloned().collect();
                all.extend(members.into_iter().filter(|m| desk.find(m).is_none()));
                all
            },
            split,
            team: raw.team,
            active: raw.active,
            desk,
        };
        group.sync_desk();
        if migrated {
            if let Some(shown) = group.active.clone() {
                group.desk.focus(&shown);
            }
        }
        group
    }
}

/// Edge docking or floating mode shared by the wall's panels (unified with [`crate::dock::DockSide`]).
pub use crate::dock::DockSide as PanelSide;

/// Persisted sidebar placement and folded group ids (`WallStore.SIDEBAR_DEFAULT`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SidebarState {
    pub open: bool,
    pub side: PanelSide,
    #[serde(with = "serde_point")]
    pub float: Point,
    pub collapsed: Vec<String>,
    /// How the list is sectioned (`wall.sidebar mode group|host`, 2026-11-27).
    /// A store written before it reads as `group`.
    #[serde(default)]
    pub mode: SidebarMode,
    /// The sizes its edges were dragged to (`wall.sidebar width|size`,
    /// 2026-11-27). A store written before it reads as the defaults.
    #[serde(default, skip_serializing_if = "PanelSize::is_default")]
    pub size: PanelSize,
}

impl Default for SidebarState {
    fn default() -> Self {
        SidebarState {
            open: false,
            side: PanelSide::Right,
            float: Point::new(80.0, 80.0),
            collapsed: Vec::new(),
            mode: SidebarMode::default(),
            size: PanelSize::default(),
        }
    }
}

/// Partial update to [`SidebarState`] (`WallStore.setSidebar`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SidebarPatch {
    pub open: Option<bool>,
    pub side: Option<PanelSide>,
    pub float: Option<Point>,
    pub collapsed: Option<Vec<String>>,
    pub mode: Option<SidebarMode>,
    pub size: Option<PanelSize>,
}

impl From<SidebarState> for SidebarPatch {
    fn from(s: SidebarState) -> Self {
        SidebarPatch {
            open: Some(s.open),
            side: Some(s.side),
            float: Some(s.float),
            collapsed: Some(s.collapsed),
            mode: Some(s.mode),
            size: Some(s.size),
        }
    }
}

/// Persisted placement of the termd status window (`WallStore.STATUS_WINDOW_DEFAULT`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusWindowState {
    pub open: bool,
    pub side: PanelSide,
    #[serde(default, with = "serde_opt_point")]
    pub float: Option<Point>,
    /// The sizes its edges were dragged to (`wall.status width|size`,
    /// 2026-11-27). A store written before it reads as the defaults.
    #[serde(default, skip_serializing_if = "PanelSize::is_default")]
    pub size: PanelSize,
}

impl Default for StatusWindowState {
    fn default() -> Self {
        StatusWindowState {
            open: false,
            side: PanelSide::Float,
            float: None,
            size: PanelSize::default(),
        }
    }
}

/// Partial update to [`StatusWindowState`] (`WallStore.setStatusWindow`).
///
/// `float: None` leaves the existing floating position untouched; `float: Some(None)` clears it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatusWindowPatch {
    pub open: Option<bool>,
    pub side: Option<PanelSide>,
    pub float: Option<Option<Point>>,
    pub size: Option<PanelSize>,
}

impl From<StatusWindowState> for StatusWindowPatch {
    fn from(s: StatusWindowState) -> Self {
        StatusWindowPatch {
            open: Some(s.open),
            side: Some(s.side),
            float: Some(s.float),
            size: Some(s.size),
        }
    }
}

/// Persisted placement and folded sections of the settings panel (`WallStore.SETTINGS_PANEL_DEFAULT`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsPanelState {
    pub open: bool,
    pub side: PanelSide,
    #[serde(default, with = "serde_opt_point")]
    pub float: Option<Point>,
    pub collapsed: Vec<String>,
    /// The sizes its edges were dragged to (`wall.settings width|size`,
    /// 2026-11-27). A store written before it reads as the defaults.
    #[serde(default, skip_serializing_if = "PanelSize::is_default")]
    pub size: PanelSize,
    /// The section the window shows (`wall.settings section <id>`,
    /// 2026-11-27); unset, or a name that is no section, shows the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
}

impl Default for SettingsPanelState {
    fn default() -> Self {
        SettingsPanelState {
            open: false,
            side: PanelSide::Float,
            float: None,
            collapsed: Vec::new(),
            size: PanelSize::default(),
            section: None,
        }
    }
}

/// Partial update to [`SettingsPanelState`] (`WallStore.setSettingsPanel`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsPanelPatch {
    pub open: Option<bool>,
    pub side: Option<PanelSide>,
    pub float: Option<Option<Point>>,
    pub collapsed: Option<Vec<String>>,
    pub size: Option<PanelSize>,
    pub section: Option<String>,
}

impl From<SettingsPanelState> for SettingsPanelPatch {
    fn from(s: SettingsPanelState) -> Self {
        SettingsPanelPatch {
            open: Some(s.open),
            side: Some(s.side),
            float: Some(s.float),
            collapsed: Some(s.collapsed),
            size: Some(s.size),
            // A patch can set the section, not unset it: a state with none
            // leaves whatever the store has.
            section: s.section,
        }
    }
}

/// Persisted placement of the help panel (`WallStore.HELP_PANEL_DEFAULT`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HelpPanelState {
    pub open: bool,
    pub side: PanelSide,
    #[serde(default, with = "serde_opt_point")]
    pub float: Option<Point>,
    /// The sizes its edges were dragged to (`wall.help width|size`,
    /// 2026-11-27). A store written before it reads as the defaults.
    #[serde(default, skip_serializing_if = "PanelSize::is_default")]
    pub size: PanelSize,
}

impl Default for HelpPanelState {
    fn default() -> Self {
        HelpPanelState {
            open: false,
            side: PanelSide::Float,
            float: None,
            size: PanelSize::default(),
        }
    }
}

/// Partial update to [`HelpPanelState`] (`WallStore.setHelpPanel`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HelpPanelPatch {
    pub open: Option<bool>,
    pub side: Option<PanelSide>,
    pub float: Option<Option<Point>>,
    pub size: Option<PanelSize>,
}

impl From<HelpPanelState> for HelpPanelPatch {
    fn from(s: HelpPanelState) -> Self {
        HelpPanelPatch {
            open: Some(s.open),
            side: Some(s.side),
            float: Some(s.float),
            size: Some(s.size),
        }
    }
}

/// Persisted placement and active tab of the docked Fleet panel (`wall.fleet`, `wall.fleet.open`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetPanelPlacement {
    pub open: bool,
    pub side: PanelSide,
    #[serde(default, with = "serde_opt_point")]
    pub float: Option<Point>,
    #[serde(default, skip_serializing_if = "PanelSize::is_default")]
    pub size: PanelSize,
    #[serde(default)]
    pub tab: crate::fleet::FleetTab,
}

impl Default for FleetPanelPlacement {
    fn default() -> Self {
        FleetPanelPlacement {
            open: false,
            side: PanelSide::Right,
            float: None,
            size: PanelSize::default(),
            tab: crate::fleet::FleetTab::Tasks,
        }
    }
}

impl FleetPanelPlacement {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Partial update to [`FleetPanelPlacement`] (`WallStore::set_fleet_panel`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FleetPanelPlacementPatch {
    pub open: Option<bool>,
    pub side: Option<PanelSide>,
    pub float: Option<Option<Point>>,
    pub size: Option<PanelSize>,
    pub tab: Option<crate::fleet::FleetTab>,
}

impl From<FleetPanelPlacement> for FleetPanelPlacementPatch {
    fn from(s: FleetPanelPlacement) -> Self {
        FleetPanelPlacementPatch {
            open: Some(s.open),
            side: Some(s.side),
            float: Some(s.float),
            size: Some(s.size),
            tab: Some(s.tab),
        }
    }
}

/// Saved pre-fullscreen canvas geometry of one terminal (`WallFullscreen.SavedCanvasPane`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedCanvasPane {
    pub cols: u32,
    pub rows: u32,
    pub x: f64,
    pub y: f64,
}

/// Orthographic camera pose saved when entering fullscreen (unified with [`crate::camera::CameraPose`]).
pub use crate::camera::CameraPose;

/// Whether fullscreen elevates a single pane or an entire group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FullscreenMode {
    Single,
    Group,
}

/// Persisted fullscreen state (`WallFullscreen.FullscreenState`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FullscreenState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<FullscreenMode>,
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solo_override: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas: Option<SavedCanvasPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<BTreeMap<String, SavedCanvasPane>>,
    pub camera: CameraPose,
    pub line_px: f64,
    pub entry_line_px: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_scale: Option<f64>,
}

fn default_agent_session() -> String {
    "auto".to_string()
}

/// Persisted per-terminal Agent View state (`WallStore._agentViews[id]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentViewState {
    pub open: bool,
    pub side: AgentSide,
    #[serde(default = "default_agent_session")]
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<BTreeMap<String, bool>>,
}

/// On-disk JSON document: the 13 section keys and shapes of `WallStore.js`, and
/// `palette`, the command palette's size (native only, 2026-11-27),
/// `teamed`, what agent teams have placed, and `clips`, the clips on the
/// graph's wires (both native only, 2026-12-04).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StoreDocumentRef<'a> {
    positions: &'a BTreeMap<String, StoredPoint>,
    names: &'a BTreeMap<String, String>,
    attached: &'a BTreeMap<String, String>,
    hidden: &'a Vec<String>,
    groups: &'a BTreeMap<String, WallGroup>,
    sidebar: &'a SidebarState,
    status: &'a StatusWindowState,
    config: &'a BTreeMap<String, serde_json::Value>,
    settings: &'a SettingsPanelState,
    help: &'a HelpPanelState,
    #[serde(skip_serializing_if = "FleetPanelPlacement::is_default")]
    fleet: &'a FleetPanelPlacement,
    fullscreen: &'a Option<FullscreenState>,
    fullscreen_text: &'a BTreeMap<String, f64>,
    agent_views: &'a BTreeMap<String, AgentViewState>,
    #[serde(skip_serializing_if = "PanelSize::is_default")]
    palette: &'a PanelSize,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    teamed: &'a BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    clips: &'a BTreeMap<String, crate::clips::Clip>,
    #[serde(skip_serializing_if = "is_default_shell")]
    shell: &'a crate::views::ShellState,
    #[serde(skip_serializing_if = "is_empty_strips")]
    strips: &'a crate::strips::StripsState,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    unnested: &'a BTreeMap<String, String>,
}

fn is_empty_strips(strips: &&crate::strips::StripsState) -> bool {
    **strips == crate::strips::StripsState::default()
}

fn is_default_shell(shell: &&crate::views::ShellState) -> bool {
    **shell == crate::views::ShellState::default()
}

/// Durable wall state scoped by name and persisted atomically through [`Storage`].
pub struct WallStore {
    scope: String,
    keys: StoreKeys,
    file_path: Option<PathBuf>,
    storage: Box<dyn Storage>,
    positions: BTreeMap<String, Point>,
    names: BTreeMap<String, String>,
    attached: BTreeMap<String, String>,
    hidden: BTreeSet<String>,
    groups: BTreeMap<String, WallGroup>,
    sidebar: SidebarState,
    status: StatusWindowState,
    config: BTreeMap<String, serde_json::Value>,
    settings: SettingsPanelState,
    help: HelpPanelState,
    fleet: FleetPanelPlacement,
    fullscreen: Option<FullscreenState>,
    fullscreen_text: BTreeMap<String, f64>,
    agent_views: BTreeMap<String, AgentViewState>,
    palette: PanelSize,
    /// What agent teams have placed once (`wall.agents.teams`, 2026-12-04):
    /// terminal ids, and `team:<lead>` for a lead's team group nested in its
    /// parent's. A team never places them again, so a person's move out of a
    /// team sticks.
    teamed: BTreeSet<String>,
    /// The clips a person placed on the wires (`wall.clip.*`, 2026-12-04), by id.
    clips: BTreeMap<String, crate::clips::Clip>,
    /// Stored clips that could not be read, and why: left out at load.
    rejected_clips: Vec<(String, String)>,
    /// What the shell shows (`wall.view*`), as far as it is kept ([`ShellState::kept`]).
    ///
    /// [`ShellState::kept`]: crate::views::ShellState::kept
    shell: crate::views::ShellState,
    /// The wall's rows and the units off them (`wall.strip.*`, 2026-12-11).
    strips: crate::strips::StripsState,
    /// Each group a store written before columns had nested, and the group
    /// it was nested in (read at load, never written): its column goes
    /// right of its old parent's ([`Self::unnested_from`]). Kept in the
    /// store until the rows have placed the column.
    unnested: BTreeMap<String, String>,
    /// Stored groups that could not be read, and why: left out at load.
    rejected_groups: Vec<(String, String)>,
}

impl WallStore {
    /// Open a disk-backed store inside `dir`, scoped by `scope` (`<dir>/wall-<scope>.json`).
    pub fn open(dir: impl Into<PathBuf>, scope: impl Into<String>) -> Self {
        let scope_str = scope.into();
        let disk = DiskStorage::new(dir);
        let path = disk.path_for(&scope_str);
        let mut store = Self::with_storage(Box::new(disk), scope_str);
        store.file_path = Some(path);
        store
    }

    /// Build a store over a custom [`Storage`] backend, scoped by `scope`.
    ///
    /// Missing or unreadable storage starts cleanly from defaults, matching `WallStore.js`
    /// when browser storage is blocked.
    pub fn with_storage(storage: Box<dyn Storage>, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        let keys = StoreKeys::new(&scope);
        let root_obj = storage
            .load(&scope)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());

        let field = |name: &str| -> Option<&serde_json::Value> {
            root_obj.as_ref()?.as_object()?.get(name)
        };

        let positions: BTreeMap<String, Point> = field("positions")
            .and_then(|v| serde_json::from_value::<BTreeMap<String, StoredPoint>>(v.clone()).ok())
            .map(|m| m.into_iter().map(|(k, p)| (k, Point::from(p))).collect())
            .unwrap_or_default();

        let names: BTreeMap<String, String> = field("names")
            .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v.clone()).ok())
            .map(|m| m.into_iter().filter(|(_, name)| !name.is_empty()).collect())
            .unwrap_or_default();

        let attached: BTreeMap<String, String> = field("attached")
            .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v.clone()).ok())
            .map(|m| {
                m.into_iter()
                    .filter(|(_, target)| !target.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let hidden: BTreeSet<String> = field("hidden")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();

        // Each group on its own: one a store cannot read is left out and said
        // ([`Self::rejected_groups`]), never the whole map with it. A group
        // holding no terminal (an old container of nested groups) goes.
        let raw_groups = field("groups").and_then(|v| v.as_object());
        let mut groups: BTreeMap<String, WallGroup> = BTreeMap::new();
        let mut rejected_groups = Vec::new();
        for (gid, raw) in raw_groups.into_iter().flatten() {
            match serde_json::from_value::<WallGroup>(raw.clone()) {
                Ok(g) if !g.members.is_empty() => {
                    groups.insert(gid.clone(), g);
                }
                Ok(_) => {}
                Err(err) => rejected_groups.push((gid.clone(), err.to_string())),
            }
        }

        let sidebar = parse_sidebar(field("sidebar"));
        let status = parse_status_window(field("status"));

        let config: BTreeMap<String, serde_json::Value> = field("config")
            .and_then(|v| {
                serde_json::from_value::<BTreeMap<String, serde_json::Value>>(v.clone()).ok()
            })
            .unwrap_or_default();

        let settings = parse_settings_panel(field("settings"));
        let help = parse_help_panel(field("help"));
        let fleet = parse_fleet_panel(field("fleet"));

        let fullscreen: Option<FullscreenState> = field("fullscreen")
            .and_then(|v| serde_json::from_value::<Option<FullscreenState>>(v.clone()).ok())
            .flatten();

        let fullscreen_text: BTreeMap<String, f64> = field("fullscreenText")
            .and_then(|v| serde_json::from_value::<BTreeMap<String, f64>>(v.clone()).ok())
            .unwrap_or_default();

        let agent_views: BTreeMap<String, AgentViewState> = field("agentViews")
            .and_then(|v| {
                serde_json::from_value::<BTreeMap<String, AgentViewState>>(v.clone()).ok()
            })
            .unwrap_or_default();

        let palette = field("palette")
            .and_then(|v| serde_json::from_value::<PanelSize>(v.clone()).ok())
            .map(|size| size.within(&PALETTE_LIMITS))
            .unwrap_or_default();

        // One the store cannot read starts the shell as new; nothing else rides on it.
        let shell: crate::views::ShellState = field("shell")
            .and_then(|v| serde_json::from_value::<crate::views::ShellState>(v.clone()).ok())
            .map(|mut s| {
                s.apply(crate::views::ShellCmd::Width(s.width));
                s
            })
            .unwrap_or_default();

        let teamed: BTreeSet<String> = field("teamed")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            .map(|v| v.into_iter().filter(|id| !id.is_empty()).collect())
            .unwrap_or_default();

        // A store that cannot be read as rows has none: every unit is placed anew.
        let mut strips: crate::strips::StripsState = field("strips")
            .and_then(|v| serde_json::from_value::<crate::strips::StripsState>(v.clone()).ok())
            .unwrap_or_default();

        // A group a store written before columns nested (its `parent`, which
        // the load clears) becomes its own column, right of its old
        // parent's: now when the parent has a slot, else when the rows first
        // place it ([`Self::unnested_from`]).
        // A parent the load dropped (a container holding only groups) hands
        // its children to its own parent, up the chain. The hints are kept
        // in the store (`unnested`) until the rows have placed the column.
        let raw_parent: BTreeMap<String, String> = raw_groups
            .into_iter()
            .flatten()
            .filter_map(|(gid, g)| Some((gid.clone(), g.get("parent")?.as_str()?.to_string())))
            .collect();
        let mut unnested: BTreeMap<String, String> = field("unnested")
            .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v.clone()).ok())
            .unwrap_or_default();
        for (child, parent) in &raw_parent {
            let mut at = Some(parent.clone());
            for _ in 0..=raw_parent.len() {
                match at {
                    Some(ref p) if !groups.contains_key(p) => at = raw_parent.get(p).cloned(),
                    _ => break,
                }
            }
            if let Some(p) = at.filter(|p| groups.contains_key(p) && p != child) {
                unnested.entry(child.clone()).or_insert(p);
            }
        }
        unnested.retain(|child, parent| groups.contains_key(child) && groups.contains_key(parent));
        // Placed now when the parent has a slot, a chain in as many rounds
        // as it is deep.
        for _ in 0..=unnested.len() {
            let mut placed = false;
            for (child, parent) in &unnested {
                if let (Some((r, i)), false) = (strips.find(parent), strips.holds(child)) {
                    let row = strips.rows[r].id.clone();
                    strips.insert(child, &row, i + 1);
                    placed = true;
                }
            }
            if !placed {
                break;
            }
        }
        unnested.retain(|child, _| !strips.holds(child));

        // Each clip on its own: one a store cannot read is left out and said
        // ([`Self::rejected_clips`]), never the whole map with it.
        let mut clips: BTreeMap<String, crate::clips::Clip> = BTreeMap::new();
        let mut rejected_clips = Vec::new();
        let raw_clips = field("clips");
        if raw_clips.is_some_and(|v| !v.is_object() && !v.is_null()) {
            rejected_clips.push(("clips".to_string(), "not a map of clips".to_string()));
        }
        if let Some(map) = raw_clips.and_then(|v| v.as_object()) {
            for (id, raw) in map {
                match serde_json::from_value::<crate::clips::Clip>(raw.clone()) {
                    Ok(c) if c.is_sound() => {
                        clips.insert(id.clone(), c);
                    }
                    Ok(_) => {
                        rejected_clips.push((id.clone(), "a non-finite place or angle".to_string()))
                    }
                    Err(err) => rejected_clips.push((id.clone(), err.to_string())),
                }
            }
        }

        let mut store = WallStore {
            scope,
            keys,
            file_path: None,
            storage,
            positions,
            names,
            attached,
            hidden,
            groups,
            sidebar,
            status,
            config,
            settings,
            help,
            fleet,
            fullscreen,
            fullscreen_text,
            agent_views,
            palette,
            teamed,
            clips,
            rejected_clips,
            shell,
            strips,
            unnested,
            rejected_groups,
        };
        let _ = store.migrate_legacy_remote_shorthand_ids();
        store
    }

    /// The scope name passed at construction.
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Scoped key names (`glyph3d.wall.<scope>.<what>`).
    pub fn keys(&self) -> &StoreKeys {
        &self.keys
    }

    /// Underlying JSON file path when opened with [`WallStore::open`].
    pub fn path(&self) -> Option<&Path> {
        self.file_path.as_deref()
    }

    fn persist(&self) {
        // Matching WallStore.js: when storage is blocked or read-only, in-memory state keeps working.
        let _ = self.save_checked();
    }

    /// Serialize and write the store document immediately, surfacing any I/O failure.
    pub fn save_checked(&self) -> io::Result<()> {
        let positions: BTreeMap<String, StoredPoint> = self
            .positions
            .iter()
            .map(|(k, p)| (k.clone(), StoredPoint::from(*p)))
            .collect();
        let hidden: Vec<String> = self.hidden.iter().cloned().collect();
        let doc = StoreDocumentRef {
            positions: &positions,
            names: &self.names,
            attached: &self.attached,
            hidden: &hidden,
            groups: &self.groups,
            sidebar: &self.sidebar,
            status: &self.status,
            config: &self.config,
            settings: &self.settings,
            help: &self.help,
            fleet: &self.fleet,
            fullscreen: &self.fullscreen,
            fullscreen_text: &self.fullscreen_text,
            agent_views: &self.agent_views,
            palette: &self.palette,
            teamed: &self.teamed,
            clips: &self.clips,
            shell: &self.shell,
            strips: &self.strips,
            unnested: &self.unnested,
        };
        let mut bytes =
            serde_json::to_vec_pretty(&doc).expect("WallStore document always serializes");
        bytes.push(b'\n');
        self.storage.save(&self.scope, &bytes)
    }

    /// Clear all sections in memory without writing to storage yet (used by [`crate::import`]
    /// before populating a clean store and calling [`Self::save_checked`]).
    pub(crate) fn reset_in_memory(&mut self) {
        self.positions.clear();
        self.names.clear();
        self.attached.clear();
        self.hidden.clear();
        self.groups.clear();
        self.sidebar = SidebarState::default();
        self.status = StatusWindowState::default();
        self.config.clear();
        self.settings = SettingsPanelState::default();
        self.help = HelpPanelState::default();
        self.fleet = FleetPanelPlacement::default();
        self.fullscreen = None;
        self.fullscreen_text.clear();
        self.agent_views.clear();
        self.palette = PanelSize::default();
        self.teamed.clear();
        self.clips.clear();
        self.strips = crate::strips::StripsState::default();
    }

    // ── terminals ────────────────────────────────────────────────────────────

    /// Remembered canvas position of terminal `id`, if any.
    pub fn position(&self, id: &str) -> Option<Point> {
        self.positions.get(id).copied()
    }

    /// Record canvas position `p` for terminal `id`.
    pub fn set_position(&mut self, id: &str, p: Point) {
        self.positions.insert(id.to_string(), p);
        self.persist();
    }

    /// Custom name given to terminal `id`, if any.
    pub fn name(&self, id: &str) -> Option<&str> {
        self.names
            .get(id)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    /// Set custom `name` for terminal `id` (whitespace-only or empty clears it).
    pub fn set_name(&mut self, id: &str, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            self.names.remove(id);
        } else {
            self.names.insert(id.to_string(), trimmed.to_string());
        }
        self.persist();
    }

    /// The rmuxai agent (`name` or `name@host`) terminal `id` was opened to attach to, if any.
    pub fn attached(&self, id: &str) -> Option<&str> {
        self.attached
            .get(id)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    /// Record or clear (`None` / empty) the rmuxai agent target attached by terminal `id`.
    pub fn set_attached(&mut self, id: &str, target: Option<&str>) {
        match target.filter(|t| !t.is_empty()) {
            Some(t) => {
                self.attached.insert(id.to_string(), t.to_string());
            }
            None => {
                self.attached.remove(id);
            }
        }
        self.persist();
    }

    /// Whether agent teams have placed `id` (a terminal, or `team:<lead>`) once.
    pub fn teamed(&self, id: &str) -> bool {
        self.teamed.contains(id)
    }

    /// Mark `ids` as placed by agent teams; `keep_leads`, when given, drops
    /// every `team:<lead>` entry for a lead it does not hold (the wall passes
    /// the leads whose team groups exist).
    pub fn mark_teamed<S: AsRef<str>>(&mut self, ids: &[S], keep_leads: Option<&BTreeSet<String>>) {
        let before = self.teamed.len();
        let mut changed = false;
        if let Some(leads) = keep_leads {
            self.teamed
                .retain(|id| id.strip_prefix("team:").is_none_or(|l| leads.contains(l)));
            changed = self.teamed.len() != before;
        }
        for id in ids {
            changed |= self.teamed.insert(id.as_ref().to_string());
        }
        if changed {
            self.persist();
        }
    }

    /// Every terminal id currently attached to `target`.
    pub fn attached_to(&self, target: &str) -> Vec<String> {
        self.attached
            .iter()
            .filter(|(_, t)| t.as_str() == target)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Every `(terminal_id, target)` attachment pair.
    pub fn attached_entries(&self) -> Vec<(String, String)> {
        self.attached
            .iter()
            .map(|(id, target)| (id.clone(), target.clone()))
            .collect()
    }

    /// Whether terminal `id` is marked hidden.
    pub fn hidden(&self, id: &str) -> bool {
        self.hidden.contains(id)
    }

    /// Mark terminal `id` hidden or shown.
    pub fn set_hidden(&mut self, id: &str, on: bool) {
        if on == self.hidden.contains(id) {
            return;
        }
        if on {
            self.hidden.insert(id.to_string());
        } else {
            self.hidden.remove(id);
        }
        self.persist();
    }

    /// Forget terminal `id` completely: its position, name, attachment, hidden mark, group
    /// membership (collapsing split panes and removing emptied groups), fullscreen state/text,
    /// and Agent View entry.
    pub fn forget(&mut self, id: &str) {
        if self.forget_in_memory(id) {
            self.persist();
        }
    }

    fn forget_in_memory(&mut self, id: &str) -> bool {
        let mut changed = false;
        if self.positions.remove(id).is_some() {
            changed = true;
        }
        if self.names.remove(id).is_some() {
            changed = true;
        }
        if self.attached.remove(id).is_some() {
            changed = true;
        }
        if self.hidden.remove(id) {
            changed = true;
        }
        if self.teamed.remove(id) {
            changed = true;
        }
        if let Some(gid) = self.group_of(id).map(str::to_string) {
            self.drop_members_in_memory(&gid, &[id]);
            changed = true;
        }
        if self.fullscreen_text.remove(id).is_some() {
            changed = true;
        }
        if let Some(ref fs) = self.fullscreen {
            if fs.id.as_deref() == Some(id) {
                self.fullscreen = None;
                changed = true;
            } else if fs.saved.as_ref().is_some_and(|s| s.contains_key(id)) {
                let mut next_fs = fs.clone();
                if let Some(ref mut saved) = next_fs.saved {
                    saved.remove(id);
                }
                if next_fs
                    .group_id
                    .as_ref()
                    .is_some_and(|gid| !self.groups.contains_key(gid))
                {
                    self.fullscreen = None;
                } else {
                    self.fullscreen = Some(next_fs);
                }
                changed = true;
            } else if fs
                .group_id
                .as_ref()
                .is_some_and(|gid| !self.groups.contains_key(gid))
            {
                self.fullscreen = None;
                changed = true;
            }
        }
        if self.agent_views.remove(id).is_some() {
            changed = true;
        }
        // A terminal forgotten (closed, ended, pruned) gives up its slot on the rows.
        if self.strips.remove(id) {
            changed = true;
        }
        changed
    }

    /// Whether the store still keeps terminal `id` (a place, a name, an attach, a
    /// mark): one not mounted yet, or unmounted for a while, keeps its slot on the
    /// rows until it is forgotten.
    pub fn knows_terminal(&self, id: &str) -> bool {
        self.positions.contains_key(id)
            || self.names.contains_key(id)
            || self.attached.contains_key(id)
            || self.hidden.contains(id)
            || self.agent_views.contains_key(id)
            || self.teamed.contains(id)
    }

    /// Atomically moves every persisted entry for `old_id` onto `new_id` (`positions`, `names`,
    /// `attached`, `hidden`, `teamed`, `groups` including split-tree leaves, `fullscreen`,
    /// `fullscreen_text`, and `agent_views`), guaranteeing `new_id` belongs to at most one group
    /// and one split tree across the entire store, and persisting once when anything changed.
    ///
    /// When `old_id` lives in a manual (hand-placed) group and `new_id` was only placed in
    /// auto-formed agent-team group(s), `old_id`'s manual group cell, position, and custom name
    /// take precedence over the auto-placed team copy. On any collision with an already-existing
    /// `new_id`, `old_id`'s `hidden` bit is never OR'd onto a visible `new_id`.
    ///
    /// Used for idempotent in-place conversion of legacy local SSH panels (`t3` -> `<host>/<ns>/<session>`)
    /// and legacy shorthand ids (`<name>@<host>` -> `<host>/agents/agent-<name>`) without losing
    /// layout position, group membership, custom name, or hidden state (A1/A3).
    pub fn rekey_terminal(&mut self, old_id: &str, new_id: &str) -> bool {
        let changed = self.rekey_terminal_in_memory(old_id, new_id);
        if changed {
            self.persist();
        }
        changed
    }

    /// Migrates any legacy pre-Stage-2 remote agent shorthand ids (`<name>@<host>`) persisted in
    /// this store into canonical `<host>/agents/agent-<name>` keys atomically, persisting once when
    /// any key migrated (A1).
    pub fn migrate_legacy_remote_shorthand_ids(&mut self) -> Vec<(String, String)> {
        let migrations: Vec<(String, String)> = self
            .known_terminal_ids()
            .into_iter()
            .filter_map(|old_id| {
                let new_id = crate::conn::canonicalize_legacy_remote_shorthand_id(&old_id)?;
                (new_id != old_id).then_some((old_id, new_id))
            })
            .collect();
        if migrations.is_empty() {
            return Vec::new();
        }
        let mut applied = Vec::new();
        for (old_id, new_id) in migrations {
            if self.rekey_terminal_in_memory(&old_id, &new_id) {
                applied.push((old_id, new_id));
            }
        }
        if !applied.is_empty() {
            self.persist();
        }
        applied
    }

    fn rekey_terminal_in_memory(&mut self, old_id: &str, new_id: &str) -> bool {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return false;
        }
        let mut changed = false;

        let new_already_existed = self.known_terminal_ids().contains(new_id);
        let old_gids: Vec<String> = self
            .groups
            .iter()
            .filter(|(_, g)| group_contains_terminal(g, old_id))
            .map(|(gid, _)| gid.clone())
            .collect();
        let new_gids: Vec<String> = self
            .groups
            .iter()
            .filter(|(_, g)| group_contains_terminal(g, new_id))
            .map(|(gid, _)| gid.clone())
            .collect();

        // When `old_id` lives in a manual (hand-placed) group and `new_id` was only placed in
        // auto-formed agent-team group(s), preserve the user's manual group cell, position, and
        // custom name instead of dropping them in favour of the auto-placed team copy.
        let old_manual_gid = old_gids
            .iter()
            .find(|gid| self.groups.get(*gid).is_some_and(|g| g.team.is_none()))
            .cloned();
        let new_only_in_auto_team = !new_gids.is_empty()
            && new_gids
                .iter()
                .all(|gid| self.groups.get(gid).is_some_and(|g| g.team.is_some()));
        let prefer_old_layout = old_manual_gid.is_some() && new_only_in_auto_team;

        if let Some(pos) = self.positions.remove(old_id) {
            if prefer_old_layout {
                self.positions.insert(new_id.to_owned(), pos);
            } else {
                self.positions.entry(new_id.to_owned()).or_insert(pos);
            }
            changed = true;
        }
        if let Some(name) = self.names.remove(old_id) {
            if prefer_old_layout {
                self.names.insert(new_id.to_owned(), name);
            } else {
                self.names.entry(new_id.to_owned()).or_insert(name);
            }
            changed = true;
        }
        if let Some(target) = self.attached.remove(old_id) {
            self.attached.entry(new_id.to_owned()).or_insert(target);
            changed = true;
        }
        if self.hidden.remove(old_id) {
            if !new_already_existed {
                self.hidden.insert(new_id.to_owned());
            }
            changed = true;
        }
        if !old_id.starts_with("team:") && self.teamed.remove(old_id) {
            self.teamed.insert(new_id.to_owned());
            changed = true;
        }
        if let Some(fs_text) = self.fullscreen_text.remove(old_id) {
            self.fullscreen_text
                .entry(new_id.to_owned())
                .or_insert(fs_text);
            changed = true;
        }
        if let Some(view) = self.agent_views.remove(old_id) {
            self.agent_views.entry(new_id.to_owned()).or_insert(view);
            changed = true;
        }
        if self.strips.holds(old_id) {
            // The new id keeps the old one's slot, unless it holds one of its own.
            if self.strips.holds(new_id) {
                self.strips.remove(old_id);
            } else {
                for row in &mut self.strips.rows {
                    for s in &mut row.slots {
                        if s == old_id {
                            *s = new_id.to_owned();
                        }
                    }
                }
                if self.strips.floating.remove(old_id) {
                    self.strips.floating.insert(new_id.to_owned());
                }
            }
            changed = true;
        }
        if let Some(ref mut fs) = self.fullscreen {
            if fs.id.as_deref() == Some(old_id) {
                fs.id = Some(new_id.to_owned());
                changed = true;
            }
            if let Some(ref mut saved) = fs.saved {
                if let Some(pane) = saved.remove(old_id) {
                    saved.entry(new_id.to_owned()).or_insert(pane);
                    changed = true;
                }
            }
        }

        // Enforce strict global single-group / single-split-tree ownership for `new_id`.
        let winner_gid: Option<String> = if prefer_old_layout {
            old_manual_gid
        } else if let Some(first_new) = new_gids.first() {
            Some(first_new.clone())
        } else {
            old_gids.first().cloned()
        };

        let mut touched_groups = Vec::new();
        for (gid, group) in &mut self.groups {
            let mut group_changed = false;
            let is_winner = winner_gid.as_deref() == Some(gid.as_str());
            if is_winner {
                let had_old = group_contains_terminal(group, old_id);
                let had_new = group_contains_terminal(group, new_id);
                if had_old && had_new {
                    if remove_terminal_from_group(group, old_id) {
                        group_changed = true;
                    }
                } else if had_old {
                    group.desk.rename(old_id, new_id);
                    for m in &mut group.members {
                        if m == old_id {
                            *m = new_id.to_owned();
                        }
                    }
                    let mut seen_new = false;
                    group.members.retain(|m| {
                        if m == new_id {
                            if seen_new {
                                return false;
                            }
                            seen_new = true;
                        }
                        true
                    });
                    if let Some(ref mut sp) = group.split {
                        let _ = rekey_split_node(&mut sp.tree, old_id, new_id);
                    }
                    group_changed = true;
                }
            } else {
                if remove_terminal_from_group(group, old_id) {
                    group_changed = true;
                }
                if remove_terminal_from_group(group, new_id) {
                    group_changed = true;
                }
            }
            if group_changed {
                changed = true;
                group.sync_desk();
                if group.members.is_empty() {
                    touched_groups.push(gid.clone());
                }
            }
        }
        // Only prune groups actually touched by `old_id`/`new_id` that now hold no member.
        // When a group is pruned, clean up `sidebar.collapsed`, and clear `fullscreen` if its
        // `group_id` pointed at the pruned group (H6).
        for gid in touched_groups {
            let is_empty = self.groups.get(&gid).is_some_and(|g| g.members.is_empty());
            if !is_empty {
                continue;
            }
            if self.groups.remove(&gid).is_some() {
                self.uncollapse_in_memory(&gid);
                if self
                    .fullscreen
                    .as_ref()
                    .and_then(|fs| fs.group_id.as_deref())
                    == Some(gid.as_str())
                {
                    self.fullscreen = None;
                }
                changed = true;
            }
        }

        changed
    }

    /// Every terminal id referenced by any persisted map (positions, names, attached targets,
    /// groups, fullscreen, agent views, etc.).
    pub fn known_terminal_ids(&self) -> BTreeSet<String> {
        let mut known: BTreeSet<String> = BTreeSet::new();
        known.extend(self.positions.keys().cloned());
        known.extend(self.names.keys().cloned());
        known.extend(self.attached.keys().cloned());
        known.extend(self.hidden.iter().cloned());
        known.extend(self.fullscreen_text.keys().cloned());
        known.extend(self.agent_views.keys().cloned());
        known.extend(
            self.teamed
                .iter()
                .filter(|id| !id.starts_with("team:"))
                .cloned(),
        );
        if let Some(ref fs) = self.fullscreen {
            if let Some(ref id) = fs.id {
                if !id.is_empty() {
                    known.insert(id.clone());
                }
            }
            if let Some(ref saved) = fs.saved {
                known.extend(saved.keys().cloned());
            }
        }
        for group in self.groups.values() {
            known.extend(group.members.iter().cloned());
        }
        known
    }

    /// Forget every known terminal not in `live` and delete any groups left with no members,
    /// returning the forgotten terminal ids.
    pub fn prune<I, S>(&mut self, live: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let live_set: BTreeSet<String> = live.into_iter().map(|s| s.as_ref().to_string()).collect();
        let known = self.known_terminal_ids();

        let gone: Vec<String> = known
            .into_iter()
            .filter(|id| !live_set.contains(id))
            .collect();
        let mut changed = false;
        for id in &gone {
            if self.forget_in_memory(id) {
                changed = true;
            }
        }
        if changed {
            self.persist();
        }
        gone
    }

    // ── strips ───────────────────────────────────────────────────────────────

    /// The group `gid` was nested in when a store written before columns was
    /// loaded, if it was: its column's place is right of that group's.
    pub fn unnested_from(&self, gid: &str) -> Option<&str> {
        self.unnested.get(gid).map(String::as_str)
    }

    /// The rows and the units off them ([`crate::strips`]).
    pub fn strips(&self) -> &crate::strips::StripsState {
        &self.strips
    }

    /// Write the rows (a verb's change, a reconcile, or an undo), and persist.
    pub fn set_strips(&mut self, strips: crate::strips::StripsState) {
        if self.strips != strips {
            // A once-nested column the rows now hold has used its hint.
            self.unnested.retain(|child, _| !strips.holds(child));
            self.strips = strips;
            self.persist();
        }
    }

    /// Stored groups that could not be read, and why (left out at load).
    pub fn rejected_groups(&self) -> &[(String, String)] {
        &self.rejected_groups
    }

    // ── clips ────────────────────────────────────────────────────────────────

    /// Every clip by id (`wall.clip.*`).
    pub fn clips(&self) -> &BTreeMap<String, crate::clips::Clip> {
        &self.clips
    }

    /// Stored clips left out at load because they could not be read, and why.
    pub fn rejected_clips(&self) -> &[(String, String)] {
        &self.rejected_clips
    }

    /// Write every clip at once (a verb's change, or an undo), and persist.
    pub fn set_clips(&mut self, clips: BTreeMap<String, crate::clips::Clip>) {
        if self.clips != clips {
            self.clips = clips;
            self.persist();
        }
    }

    /// Write every clip without persisting (each step of a drag): the drag's
    /// end persists ([`Self::save_clips`]).
    pub fn set_clips_unsaved(&mut self, clips: BTreeMap<String, crate::clips::Clip>) {
        self.clips = clips;
    }

    /// Persist the clips as they are (a drag that moved them has ended).
    pub fn save_clips(&self) {
        self.persist();
    }

    // ── groups ───────────────────────────────────────────────────────────────

    /// Every group by id.
    pub fn groups(&self) -> &BTreeMap<String, WallGroup> {
        &self.groups
    }

    /// Look up one group by id.
    pub fn group(&self, gid: &str) -> Option<&WallGroup> {
        self.groups.get(gid)
    }

    /// The group id containing terminal `id`, if any.
    pub fn group_of(&self, id: &str) -> Option<&str> {
        self.groups
            .iter()
            .find(|(_, g)| g.members.iter().any(|m| m == id))
            .map(|(gid, _)| gid.as_str())
    }

    /// Mint the lowest unused group id (`g-1`, `g-2`, …).
    pub fn new_group_id(&self) -> String {
        let mut n: u64 = 1;
        loop {
            let candidate = format!("g-{n}");
            if !self.groups.contains_key(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Write group `gid` whole; its members leave any other group they belonged to, and any
    /// group emptied as a result is removed (and unfolded in the sidebar).
    pub fn set_group(&mut self, gid: &str, group: WallGroup) {
        let other_ids: Vec<String> = self
            .groups
            .keys()
            .filter(|other| other.as_str() != gid)
            .cloned()
            .collect();
        for other in other_ids {
            let taken: Vec<String> = self.groups[&other]
                .members
                .iter()
                .filter(|id| group.members.contains(id))
                .cloned()
                .collect();
            if !taken.is_empty() {
                let refs: Vec<&str> = taken.iter().map(String::as_str).collect();
                self.drop_members_in_memory(&other, &refs);
            }
        }
        let mut group = group;
        group.sync_desk();
        self.groups.insert(gid.to_string(), group);
        self.persist();
    }

    /// Delete group `gid` and remove it from `sidebar.collapsed`.
    pub fn delete_group(&mut self, gid: &str) {
        if self.groups.remove(gid).is_none() {
            return;
        }
        self.uncollapse_in_memory(gid);
        self.persist();
    }

    fn drop_members_in_memory(&mut self, gid: &str, ids: &[&str]) {
        let Some(group) = self.groups.get_mut(gid) else {
            return;
        };
        group.members.retain(|m| !ids.contains(&m.as_str()));
        group.sync_desk();
        if let Some(ref mut split) = group.split {
            for &id in ids {
                if let Some(next_tree) = split::remove(&split.tree, id) {
                    split.tree = next_tree;
                }
            }
        }
        if group.members.is_empty() {
            self.groups.remove(gid);
            self.uncollapse_in_memory(gid);
        }
    }

    fn uncollapse_in_memory(&mut self, gid: &str) {
        self.sidebar.collapsed.retain(|c| c != gid);
    }

    // ── the sidebar ──────────────────────────────────────────────────────────

    pub fn sidebar(&self) -> &SidebarState {
        &self.sidebar
    }

    pub fn set_sidebar(&mut self, patch: impl Into<SidebarPatch>) {
        let p = patch.into();
        if let Some(open) = p.open {
            self.sidebar.open = open;
        }
        if let Some(side) = p.side {
            self.sidebar.side = side;
        }
        if let Some(float) = p.float {
            self.sidebar.float = float;
        }
        if let Some(collapsed) = p.collapsed {
            self.sidebar.collapsed = collapsed;
        }
        if let Some(mode) = p.mode {
            self.sidebar.mode = mode;
        }
        if let Some(size) = p.size {
            self.sidebar.size = size;
        }
        self.persist();
    }

    // ── panel sizes ──────────────────────────────────────────────────────────

    /// The size set on one dockable panel (`None` fields: its defaults).
    pub fn panel_size(&self, kind: PanelKind) -> PanelSize {
        match kind {
            PanelKind::Sidebar => self.sidebar.size,
            PanelKind::Fleet => self.fleet.size,
            PanelKind::Status => self.status.size,
            PanelKind::Settings => self.settings.size,
            PanelKind::Help => self.help.size,
        }
    }

    /// How wide each panel is when docked: the width set on it, else its
    /// default ([`crate::dock::DOCK_WIDTHS`]).
    pub fn dock_widths(&self) -> DockWidths {
        let mut widths = DockWidths::default();
        for kind in PanelKind::ALL {
            if let Some(width) = self.panel_size(kind).dock_width {
                widths.set(kind, width);
            }
        }
        widths
    }

    /// The command palette's size: its floating width and height (it has no
    /// docked form).
    pub fn palette_size(&self) -> PanelSize {
        self.palette
    }

    /// What the shell shows (`wall.view*`).
    pub fn shell(&self) -> &crate::views::ShellState {
        &self.shell
    }

    /// Change what the shell shows; saved when what is kept changed.
    pub fn update_shell(&mut self, change: impl FnOnce(&mut crate::views::ShellState)) {
        let before = self.shell.kept();
        change(&mut self.shell);
        if self.shell.kept() != before {
            self.persist();
        }
    }

    /// Set the command palette's size (`wall.palette size`).
    pub fn set_palette_size(&mut self, size: PanelSize) {
        if self.palette == size {
            return;
        }
        self.palette = size;
        self.persist();
    }

    // ── the termd status window ──────────────────────────────────────────────

    pub fn status_window(&self) -> &StatusWindowState {
        &self.status
    }

    pub fn set_status_window(&mut self, patch: impl Into<StatusWindowPatch>) {
        let p = patch.into();
        if let Some(open) = p.open {
            self.status.open = open;
        }
        if let Some(side) = p.side {
            self.status.side = side;
        }
        if let Some(float) = p.float {
            self.status.float = float;
        }
        if let Some(size) = p.size {
            self.status.size = size;
        }
        self.persist();
    }

    // ── the knobs and the settings panel ─────────────────────────────────────

    /// Dialled configuration overrides (`key -> raw JSON value`), never pruned.
    pub fn config(&self) -> &BTreeMap<String, serde_json::Value> {
        &self.config
    }

    /// Remember a dialled knob override.
    pub fn set_config(&mut self, key: &str, value: impl Into<serde_json::Value>) {
        self.config.insert(key.to_string(), value.into());
        self.persist();
    }

    /// Forget a dialled knob override so it reverts to the wall's default.
    pub fn clear_config(&mut self, key: &str) {
        if self.config.remove(key).is_none() {
            return;
        }
        self.persist();
    }

    pub fn settings_panel(&self) -> &SettingsPanelState {
        &self.settings
    }

    pub fn set_settings_panel(&mut self, patch: impl Into<SettingsPanelPatch>) {
        let p = patch.into();
        if let Some(open) = p.open {
            self.settings.open = open;
        }
        if let Some(side) = p.side {
            self.settings.side = side;
        }
        if let Some(float) = p.float {
            self.settings.float = float;
        }
        if let Some(collapsed) = p.collapsed {
            self.settings.collapsed = collapsed;
        }
        if let Some(size) = p.size {
            self.settings.size = size;
        }
        if let Some(section) = p.section {
            self.settings.section = Some(section);
        }
        self.persist();
    }

    // ── the help panel ───────────────────────────────────────────────────────

    pub fn help_panel(&self) -> &HelpPanelState {
        &self.help
    }

    pub fn set_help_panel(&mut self, patch: impl Into<HelpPanelPatch>) {
        let p = patch.into();
        if let Some(open) = p.open {
            self.help.open = open;
        }
        if let Some(side) = p.side {
            self.help.side = side;
        }
        if let Some(float) = p.float {
            self.help.float = float;
        }
        if let Some(size) = p.size {
            self.help.size = size;
        }
        self.persist();
    }

    // ── the fleet panel ──────────────────────────────────────────────────────

    pub fn fleet_panel(&self) -> &FleetPanelPlacement {
        &self.fleet
    }

    pub fn set_fleet_panel(&mut self, patch: impl Into<FleetPanelPlacementPatch>) {
        let p = patch.into();
        if let Some(open) = p.open {
            self.fleet.open = open;
        }
        if let Some(side) = p.side {
            self.fleet.side = side;
        }
        if let Some(float) = p.float {
            self.fleet.float = float;
        }
        if let Some(size) = p.size {
            self.fleet.size = size;
        }
        if let Some(tab) = p.tab {
            self.fleet.tab = tab;
        }
        self.persist();
    }

    // ── fullscreen ───────────────────────────────────────────────────────────

    pub fn fullscreen(&self) -> Option<&FullscreenState> {
        self.fullscreen.as_ref()
    }

    pub fn set_fullscreen(&mut self, state: Option<FullscreenState>) {
        self.fullscreen = state;
        self.persist();
    }

    /// Remembered fullscreen text size in CSS px per row for `id`, if set.
    pub fn fullscreen_text(&self, id: &str) -> Option<f64> {
        self.fullscreen_text.get(id).copied()
    }

    /// Set or clear (`None`) a terminal's fullscreen text size.
    pub fn set_fullscreen_text(&mut self, id: &str, px: Option<f64>) {
        match px {
            None => {
                if self.fullscreen_text.remove(id).is_none() {
                    return;
                }
            }
            Some(v) => {
                self.fullscreen_text.insert(id.to_string(), v);
            }
        }
        self.persist();
    }

    // ── agent views ──────────────────────────────────────────────────────────

    pub fn agent_views(&self) -> &BTreeMap<String, AgentViewState> {
        &self.agent_views
    }

    pub fn agent_view(&self, id: &str) -> Option<&AgentViewState> {
        self.agent_views.get(id)
    }

    pub fn set_agent_view(&mut self, id: &str, state: Option<AgentViewState>) {
        match state {
            None => {
                if self.agent_views.remove(id).is_none() {
                    return;
                }
            }
            Some(mut entry) => {
                if entry.session.is_empty() {
                    entry.session = default_agent_session();
                }
                self.agent_views.insert(id.to_string(), entry);
            }
        }
        self.persist();
    }
}

fn parse_sidebar(raw: Option<&serde_json::Value>) -> SidebarState {
    let mut out = SidebarState::default();
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return out;
    };
    if let Some(open) = obj.get("open").and_then(|v| v.as_bool()) {
        out.open = open;
    }
    if let Some(side) = obj
        .get("side")
        .and_then(|v| serde_json::from_value::<PanelSide>(v.clone()).ok())
    {
        out.side = side;
    }
    if let Some(float) = obj
        .get("float")
        .and_then(|v| serde_json::from_value::<StoredPoint>(v.clone()).ok())
    {
        out.float = Point::from(float);
    }
    if let Some(collapsed) = obj
        .get("collapsed")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
    {
        out.collapsed = collapsed;
    }
    if let Some(mode) = obj
        .get("mode")
        .and_then(|v| v.as_str())
        .and_then(SidebarMode::parse)
    {
        out.mode = mode;
    }
    out.size = parse_panel_size(obj, PanelKind::Sidebar);
    out
}

/// A panel's `size` as stored, with anything outside its limits dropped.
fn parse_panel_size(
    obj: &serde_json::Map<String, serde_json::Value>,
    kind: PanelKind,
) -> PanelSize {
    obj.get("size")
        .and_then(|v| serde_json::from_value::<PanelSize>(v.clone()).ok())
        .map(|size| size.within(&kind.limits()))
        .unwrap_or_default()
}

fn parse_status_window(raw: Option<&serde_json::Value>) -> StatusWindowState {
    let mut out = StatusWindowState::default();
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return out;
    };
    if let Some(open) = obj.get("open").and_then(|v| v.as_bool()) {
        out.open = open;
    }
    if let Some(side) = obj
        .get("side")
        .and_then(|v| serde_json::from_value::<PanelSide>(v.clone()).ok())
    {
        out.side = side;
    }
    if let Some(float_val) = obj.get("float") {
        if let Ok(opt) = serde_json::from_value::<Option<StoredPoint>>(float_val.clone()) {
            out.float = opt.map(Point::from);
        }
    }
    out.size = parse_panel_size(obj, PanelKind::Status);
    out
}

fn parse_settings_panel(raw: Option<&serde_json::Value>) -> SettingsPanelState {
    let mut out = SettingsPanelState::default();
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return out;
    };
    if let Some(open) = obj.get("open").and_then(|v| v.as_bool()) {
        out.open = open;
    }
    if let Some(side) = obj
        .get("side")
        .and_then(|v| serde_json::from_value::<PanelSide>(v.clone()).ok())
    {
        out.side = side;
    }
    if let Some(float_val) = obj.get("float") {
        if let Ok(opt) = serde_json::from_value::<Option<StoredPoint>>(float_val.clone()) {
            out.float = opt.map(Point::from);
        }
    }
    if let Some(collapsed) = obj
        .get("collapsed")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
    {
        out.collapsed = collapsed;
    }
    out.size = parse_panel_size(obj, PanelKind::Settings);
    out.section = obj
        .get("section")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    out
}

fn parse_help_panel(raw: Option<&serde_json::Value>) -> HelpPanelState {
    let mut out = HelpPanelState::default();
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return out;
    };
    if let Some(open) = obj.get("open").and_then(|v| v.as_bool()) {
        out.open = open;
    }
    if let Some(side) = obj
        .get("side")
        .and_then(|v| serde_json::from_value::<PanelSide>(v.clone()).ok())
    {
        out.side = side;
    }
    if let Some(float_val) = obj.get("float") {
        if let Ok(opt) = serde_json::from_value::<Option<StoredPoint>>(float_val.clone()) {
            out.float = opt.map(Point::from);
        }
    }
    out.size = parse_panel_size(obj, PanelKind::Help);
    out
}

fn parse_fleet_panel(raw: Option<&serde_json::Value>) -> FleetPanelPlacement {
    let mut out = FleetPanelPlacement::default();
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return out;
    };
    if let Some(open) = obj.get("open").and_then(|v| v.as_bool()) {
        out.open = open;
    }
    if let Some(side) = obj
        .get("side")
        .and_then(|v| serde_json::from_value::<PanelSide>(v.clone()).ok())
    {
        out.side = side;
    }
    if let Some(float_val) = obj.get("float") {
        if let Ok(opt) = serde_json::from_value::<Option<StoredPoint>>(float_val.clone()) {
            out.float = opt.map(Point::from);
        }
    }
    if let Some(tab) = obj
        .get("tab")
        .and_then(|v| v.as_str())
        .and_then(crate::fleet::FleetTab::parse)
    {
        out.tab = tab;
    }
    out.size = parse_panel_size(obj, PanelKind::Fleet);
    out
}

fn group_contains_terminal(group: &WallGroup, id: &str) -> bool {
    group.members.iter().any(|m| m == id)
        || group
            .split
            .as_ref()
            .is_some_and(|sp| split::leaves(&sp.tree).iter().any(|leaf| leaf == id))
}

fn remove_terminal_from_group(group: &mut WallGroup, id: &str) -> bool {
    let mut changed = false;
    let before = group.members.len();
    group.members.retain(|m| m != id);
    group.desk.remove(id);
    if group.members.len() != before {
        changed = true;
    }
    if let Some(ref mut sp) = group.split {
        if split::leaves(&sp.tree).iter().any(|leaf| leaf == id) {
            if let Some(pruned) = split::remove(&sp.tree, id) {
                sp.tree = pruned;
            } else {
                group.split = None;
            }
            changed = true;
        }
    }
    changed
}

fn rekey_split_node(node: &mut SplitNode, old_id: &str, new_id: &str) -> bool {
    match node {
        SplitNode::Leaf { id } => {
            if id == old_id {
                *id = new_id.to_owned();
                true
            } else {
                false
            }
        }
        SplitNode::Branch { a, b, .. } => {
            let ca = rekey_split_node(a, old_id, new_id);
            let cb = rekey_split_node(b, old_id, new_id);
            ca || cb
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::split::SplitDir;

    /// A group from before desktops reads as a desktop with each member a column of its own
    /// at half width, every id kept, a tabs column's shown tab the active column; written
    /// and read again it comes back the same, `members` beside the columns for old readers.
    #[test]
    fn an_old_group_migrates_to_a_desktop_of_half_width_columns_and_round_trips() {
        use crate::desktop::Width;
        let read: WallGroup = serde_json::from_value(serde_json::json!({
            "name": "w", "layout": "tabs", "columns": 1, "members": ["a", "b", "c"], "active": "b"
        }))
        .expect("an old group");
        assert_eq!(read.members, ["a", "b", "c"]);
        let panes: Vec<&str> = read.desk.pane_ids().map(String::as_str).collect();
        assert_eq!(panes, ["a", "b", "c"]);
        assert!(read
            .desk
            .columns
            .iter()
            .all(|c| c.panes.len() == 1 && c.width == Width::Proportion(0.5)));
        assert_eq!(read.desk.active_pane().map(String::as_str), Some("b"));

        let json = serde_json::to_value(&read).expect("written");
        assert!(json["columns"].is_array(), "the desktop's columns: {json}");
        assert_eq!(json["activeColumn"], 1);
        assert_eq!(json["members"], serde_json::json!(["a", "b", "c"]));
        let back: WallGroup = serde_json::from_value(json).expect("read again");
        assert_eq!(back, read);
    }

    /// The desktop as written wins over `members` for grouping and order; a member it lacks
    /// still gets a column (no id lost).
    #[test]
    fn a_written_desktop_wins_and_a_member_it_lacks_gets_a_column() {
        let read: WallGroup = serde_json::from_value(serde_json::json!({
            "layout": "stack",
            "members": ["x", "b", "a"],
            "columns": [
                { "panes": [{ "id": "a", "height": { "auto": 1.0 } }, { "id": "b", "height": { "auto": 1.0 } }], "width": { "proportion": 0.5 } }
            ],
            "activeColumn": 0
        }))
        .expect("a desktop");
        assert_eq!(read.members, ["a", "b", "x"]);
        assert_eq!(read.desk.columns.len(), 2);
        assert_eq!(read.desk.find("x"), Some((1, 0)));
    }

    /// The group API's member list and the desktop stay one: a member gone leaves its pane,
    /// a new one gets a column, the order follows the list.
    #[test]
    fn sync_desk_follows_the_member_list() {
        let mut g: WallGroup = serde_json::from_value(
            serde_json::json!({ "layout": "stack", "members": ["a", "b", "c"] }),
        )
        .expect("a group");
        g.members = vec!["c".into(), "a".into(), "d".into()];
        g.sync_desk();
        let panes: Vec<&str> = g.desk.pane_ids().map(String::as_str).collect();
        assert_eq!(panes, ["c", "a", "d"]);
        assert_eq!(g.members, ["c", "a", "d"]);
        // Inside a column too: the panes take the list's order.
        g.desk.focus("c");
        g.desk.consume_or_expel(crate::desktop::Side::Right);
        assert_eq!(g.desk.columns[0].panes.len(), 2);
        let order = |g: &WallGroup| -> Vec<String> {
            g.desk.columns[0]
                .panes
                .iter()
                .map(|p| p.id.clone())
                .collect()
        };
        assert_eq!(order(&g), ["a", "c"]);
        g.members = vec!["c".into(), "a".into(), "d".into()];
        g.sync_desk();
        assert_eq!(order(&g), ["c", "a"]);
    }

    /// A terminal rekeyed keeps its pane where it is in its column.
    #[test]
    fn a_rekeyed_terminal_keeps_its_place_in_its_column() {
        let mut s =
            WallStore::with_storage(Box::new(crate::model::MemoryStorage::new()), "rekey-desk");
        let mut g: WallGroup =
            serde_json::from_value(serde_json::json!({ "layout": "stack", "members": ["a", "b"] }))
                .expect("a group");
        g.desk.focus("b");
        g.desk.consume_or_expel(crate::desktop::Side::Left);
        s.set_group("g1", g);
        assert!(s.rekey_terminal("a", "z"));
        let g = s.group("g1").expect("kept");
        assert_eq!(g.desk.find("z"), Some((0, 0)), "{:?}", g.desk);
        assert_eq!(g.desk.find("b"), Some((0, 1)));
    }

    /// Every copy of the group spacing defaults is the wall's own
    /// ([`crate::config::WallConfig`]): a group a store wrote without its gap, the
    /// group, pointer and agent-view configs' defaults (rvr #8).
    #[test]
    fn group_spacing_defaults_are_the_walls() {
        let wall = crate::config::WallConfig::default();
        let read: WallGroup =
            serde_json::from_value(serde_json::json!({ "layout": "stack", "members": ["a", "b"] }))
                .expect("a stored group");
        assert_eq!(read.gap, wall.group_gap);
        let groups = crate::groups::GroupConfig::default();
        assert_eq!(
            (groups.group_gap, groups.group_pad),
            (wall.group_gap, wall.group_pad)
        );
        assert_eq!(
            crate::pointer::PointerConfig::default().group_pad,
            wall.group_pad
        );
        assert_eq!(
            crate::agent_views::AgentViewsConfig::default().group_gap,
            wall.group_gap
        );
    }

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wall-core-store-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            ScratchDir(path)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_group(members: &[&str]) -> WallGroup {
        WallGroup {
            desk: Default::default(),
            team: None,
            active: None,
            name: String::new(),
            layout: GroupLayout::Stack,
            columns: 1,
            gap: 2.0,
            origin: Some(Point::new(0.0, 0.0)),
            members: members.iter().map(|s| (*s).to_string()).collect(),
            split: None,
        }
    }

    #[test]
    fn each_scope_has_its_own_names_and_spots() {
        let dir = ScratchDir::new("scopes");
        let mut a = WallStore::open(&dir.0, "relay-8099");
        let b = WallStore::open(&dir.0, "relay-8093");
        a.set_name("term-1", "build");
        a.set_position("term-1", Point::new(3.0, -4.0));
        assert_eq!(b.name("term-1"), None);
        assert_eq!(b.position("term-1"), None);
        assert_eq!(
            WallStore::open(&dir.0, "relay-8099").name("term-1"),
            Some("build")
        );

        let disk_json: serde_json::Value =
            serde_json::from_slice(&fs::read(a.path().unwrap()).unwrap()).unwrap();
        assert_eq!(
            disk_json["positions"],
            serde_json::json!({ "term-1": { "x": 3.0, "y": -4.0 } })
        );
        assert_ne!(a.keys().names, b.keys().names);
        assert_ne!(a.path(), b.path());

        // Atomic write leaves no `.tmp` sibling behind.
        let entries: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(entries.iter().all(|name| !name.ends_with(".tmp")));
    }

    #[test]
    fn prune_forgets_every_terminal_no_longer_live_and_keeps_live_ones() {
        let dir = ScratchDir::new("prune");
        let mut s = WallStore::open(&dir.0, "8099");
        s.set_name("term-1", "build");
        s.set_position("term-1", Point::new(1.0, 1.0));
        s.set_name("term-2", "logs");
        s.set_position("term-3", Point::new(2.0, 2.0));
        let mut pruned = s.prune(["term-2"]);
        pruned.sort();
        assert_eq!(pruned, vec!["term-1", "term-3"]);
        assert_eq!(s.name("term-1"), None);
        assert_eq!(s.position("term-1"), None);
        assert_eq!(s.position("term-3"), None);
        assert_eq!(s.name("term-2"), Some("logs"));

        let again = WallStore::open(&dir.0, "8099");
        assert_eq!(again.name("term-1"), None);
        assert_eq!(again.name("term-2"), Some("logs"));
    }

    #[test]
    fn forget_drops_one_terminal_now() {
        let dir = ScratchDir::new("forget");
        let mut s = WallStore::open(&dir.0, "8099");
        s.set_name("term-5", "db");
        s.set_position("term-5", Point::new(0.0, 0.0));
        s.forget("term-5");
        assert_eq!(s.name("term-5"), None);
        assert_eq!(s.position("term-5"), None);
    }

    #[test]
    fn hidden_terminals_groups_and_sidebar_round_trip_per_scope() {
        let dir = ScratchDir::new("round-trip");
        let mut s = WallStore::open(&dir.0, "8099");
        s.set_hidden("term-2", true);
        let gid1 = s.new_group_id();
        s.set_group(
            &gid1,
            WallGroup {
                active: None,
                name: "build".to_string(),
                ..make_group(&["term-1", "term-2"])
            },
        );
        let gid2 = s.new_group_id();
        s.set_group(
            &gid2,
            WallGroup {
                layout: GroupLayout::Stack,
                origin: None,
                ..make_group(&["term-3"])
            },
        );
        s.set_sidebar(SidebarPatch {
            open: Some(true),
            side: Some(PanelSide::Left),
            collapsed: Some(vec!["g-1".to_string()]),
            mode: Some(SidebarMode::Host),
            ..Default::default()
        });

        let back = WallStore::open(&dir.0, "8099");
        assert!(back.hidden("term-2"));
        assert!(!back.hidden("term-1"));
        let mut expected_groups = BTreeMap::new();
        expected_groups.insert(
            "g-1".to_string(),
            WallGroup {
                active: None,
                name: "build".to_string(),
                ..make_group(&["term-1", "term-2"])
            },
        );
        expected_groups.insert(
            "g-2".to_string(),
            WallGroup {
                layout: GroupLayout::Stack,
                origin: None,
                ..make_group(&["term-3"])
            },
        );
        for g in expected_groups.values_mut() {
            g.sync_desk();
        }
        assert_eq!(back.groups(), &expected_groups);
        assert_eq!(back.group_of("term-3"), Some("g-2"));
        assert_eq!(
            back.sidebar(),
            &SidebarState {
                open: true,
                side: PanelSide::Left,
                float: Point::new(80.0, 80.0),
                collapsed: vec!["g-1".to_string()],
                mode: SidebarMode::Host,
                size: PanelSize::default(),
            }
        );
        assert!(WallStore::open(&dir.0, "8093").groups().is_empty());
        assert!(!WallStore::open(&dir.0, "8093").sidebar().open);
        assert_eq!(
            WallStore::open(&dir.0, "8093").sidebar().mode,
            SidebarMode::Group
        );

        // A store written before the sidebar had a mode lists by group, and
        // a mode it does not know is ignored, not a reason to drop the rest.
        let path = back
            .path()
            .expect("a disk-backed store has a path")
            .to_owned();
        let mut root: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["sidebar"]["mode"], "host");
        root["sidebar"].as_object_mut().unwrap().remove("mode");
        fs::write(&path, serde_json::to_string(&root).unwrap()).unwrap();
        let old = WallStore::open(&dir.0, "8099");
        assert_eq!(old.sidebar().mode, SidebarMode::Group);
        assert!(old.sidebar().open);
        root["sidebar"]["mode"] = serde_json::json!("sideways");
        fs::write(&path, serde_json::to_string(&root).unwrap()).unwrap();
        let odd = WallStore::open(&dir.0, "8099");
        assert_eq!(odd.sidebar().mode, SidebarMode::Group);
        assert_eq!(odd.sidebar().collapsed, vec!["g-1".to_string()]);
        assert_eq!(back.new_group_id(), "g-3");
    }

    #[test]
    fn status_window_keeps_its_own_place_beside_sidebar_per_scope() {
        let dir = ScratchDir::new("status");
        let mut s = WallStore::open(&dir.0, "8099");
        assert_eq!(
            s.status_window(),
            &StatusWindowState {
                open: false,
                side: PanelSide::Float,
                float: None,
                size: PanelSize::default(),
            }
        );
        s.set_sidebar(SidebarPatch {
            open: Some(true),
            side: Some(PanelSide::Right),
            ..Default::default()
        });
        s.set_status_window(StatusWindowPatch {
            open: Some(true),
            side: Some(PanelSide::Float),
            float: Some(Some(Point::new(40.0, 60.0))),
            ..Default::default()
        });
        s.set_status_window(StatusWindowPatch {
            side: Some(PanelSide::Right),
            ..Default::default()
        });

        let mut back = WallStore::open(&dir.0, "8099");
        assert_eq!(
            back.status_window(),
            &StatusWindowState {
                open: true,
                side: PanelSide::Right,
                float: Some(Point::new(40.0, 60.0)),
                size: PanelSize::default(),
            }
        );
        assert_eq!(
            back.sidebar(),
            &SidebarState {
                open: true,
                side: PanelSide::Right,
                float: Point::new(80.0, 80.0),
                collapsed: Vec::new(),
                mode: SidebarMode::Group,
                size: PanelSize::default(),
            }
        );
        assert_ne!(back.keys().status, back.keys().sidebar);
        assert!(!WallStore::open(&dir.0, "8093").status_window().open);
        back.prune([] as [&str; 0]);
        assert!(WallStore::open(&dir.0, "8099").status_window().open);
    }

    #[test]
    fn terminal_is_in_one_group_at_most_and_emptied_group_goes() {
        let dir = ScratchDir::new("one-group");
        let mut s = WallStore::open(&dir.0, "8099");
        s.set_group("g-1", make_group(&["term-1", "term-2"]));
        s.set_group("g-2", make_group(&["term-3"]));
        s.set_group("g-2", make_group(&["term-3", "term-2"]));
        assert_eq!(s.group("g-1").unwrap().members, vec!["term-1"]);

        s.set_sidebar(SidebarPatch {
            collapsed: Some(vec!["g-1".to_string()]),
            ..Default::default()
        });
        s.set_group("g-2", make_group(&["term-3", "term-2", "term-1"]));
        assert_eq!(s.group("g-1"), None);
        assert!(s.sidebar().collapsed.is_empty());
        assert_eq!(WallStore::open(&dir.0, "8099").group("g-1"), None);
    }

    #[test]
    fn prune_drops_dead_members_from_groups_emptied_groups_and_dead_hidden_marks() {
        let dir = ScratchDir::new("prune-groups");
        let mut s = WallStore::open(&dir.0, "8099");
        s.set_group("g-1", make_group(&["term-1", "term-2"]));
        s.set_group("g-2", make_group(&["term-3"]));
        s.set_hidden("term-2", true);
        s.set_hidden("term-4", true);
        let mut pruned = s.prune(["term-1"]);
        pruned.sort();
        assert_eq!(pruned, vec!["term-2", "term-3", "term-4"]);
        assert_eq!(s.group("g-1").unwrap().members, vec!["term-1"]);
        assert_eq!(s.group("g-2"), None);
        assert!(!s.hidden("term-2"));
        assert!(!s.hidden("term-4"));

        let again = WallStore::open(&dir.0, "8099");
        let group_ids: Vec<&str> = again.groups().keys().map(String::as_str).collect();
        assert_eq!(group_ids, vec!["g-1"]);
        assert!(!again.hidden("term-4"));
    }

    #[test]
    fn forget_takes_terminal_out_of_its_group_and_unhides_it() {
        let dir = ScratchDir::new("forget-group");
        let mut s = WallStore::open(&dir.0, "8099");
        s.set_group("g-1", make_group(&["term-1"]));
        s.set_hidden("term-1", true);
        s.forget("term-1");
        assert_eq!(s.group("g-1"), None);
        assert!(!s.hidden("term-1"));
        assert_eq!(s.group_of("term-1"), None);
    }

    #[test]
    fn what_agent_teams_placed_round_trips_and_goes_with_its_terminal() {
        let dir = ScratchDir::new("teamed");
        let mut s = WallStore::open(&dir.0, "rs-wall");
        s.mark_teamed(&["t1", "t2", "team:ui@host-a", "team:gone@host-a"], None);
        let leads: BTreeSet<String> = ["ui@host-a".to_string()].into();
        s.mark_teamed::<&str>(&[], Some(&leads));
        assert!(!s.teamed("team:gone@host-a"), "a lead not kept is dropped");
        let mut reloaded = WallStore::open(&dir.0, "rs-wall");
        assert!(
            reloaded.teamed("t1") && reloaded.teamed("t2") && reloaded.teamed("team:ui@host-a")
        );
        reloaded.prune(["t2"]);
        assert!(!reloaded.teamed("t1"), "an ended terminal is forgotten");
        assert!(reloaded.teamed("t2") && reloaded.teamed("team:ui@host-a"));
    }

    #[test]
    fn split_tree_fullscreen_attached_config_and_agent_views_round_trip_and_prune() {
        let dir = ScratchDir::new("extras");
        let mut s = WallStore::open(&dir.0, "rs-wall");

        let tree = SplitNode::Branch {
            dir: SplitDir::Row,
            ratio: 0.5,
            a: Box::new(SplitNode::Leaf {
                id: "t1".to_string(),
            }),
            b: Box::new(SplitNode::Leaf {
                id: "t2".to_string(),
            }),
        };
        s.set_group(
            "g-1",
            WallGroup {
                desk: Default::default(),
                team: None,
                active: None,
                name: "pair".to_string(),
                layout: GroupLayout::Stack,
                columns: 2,
                gap: 0.5,
                origin: Some(Point::new(10.0, 20.0)),
                members: vec!["t1".to_string(), "t2".to_string()],
                split: Some(WallSplit {
                    w: 100.0,
                    h: 50.0,
                    bars: true,
                    tree,
                }),
            },
        );
        s.set_attached("t1", Some("helper@workstation"));
        s.set_config("background", "#203040");
        s.set_settings_panel(SettingsPanelPatch {
            open: Some(true),
            side: Some(PanelSide::Right),
            collapsed: Some(vec!["groups".to_string()]),
            ..Default::default()
        });
        s.set_help_panel(HelpPanelPatch {
            open: Some(true),
            ..Default::default()
        });
        let mut saved = BTreeMap::new();
        saved.insert(
            "t1".to_string(),
            SavedCanvasPane {
                cols: 80,
                rows: 24,
                x: 0.0,
                y: 0.0,
            },
        );
        saved.insert(
            "t2".to_string(),
            SavedCanvasPane {
                cols: 80,
                rows: 24,
                x: 50.0,
                y: 0.0,
            },
        );
        s.set_fullscreen(Some(FullscreenState {
            mode: Some(FullscreenMode::Group),
            id: None,
            group_id: Some("g-1".to_string()),
            return_group: None,
            solo_override: None,
            canvas: None,
            saved: Some(saved),
            camera: CameraPose {
                x: 0.0,
                y: 0.0,
                zoom: 4.0,
            },
            line_px: 16.0,
            entry_line_px: 14.0,
            zoom_scale: Some(1.0),
        }));
        s.set_fullscreen_text("t2", Some(18.0));
        s.set_agent_view(
            "t1",
            Some(AgentViewState {
                open: true,
                side: AgentSide::Right,
                session: String::new(),
                filters: None,
            }),
        );

        let mut reloaded = WallStore::open(&dir.0, "rs-wall");
        let on_disk: serde_json::Value =
            serde_json::from_slice(&fs::read(reloaded.path().unwrap()).unwrap()).unwrap();
        assert_eq!(
            on_disk["groups"]["g-1"]["split"]["tree"],
            serde_json::json!({
                "dir": "row",
                "ratio": 0.5,
                "a": { "id": "t1" },
                "b": { "id": "t2" },
            })
        );
        assert_eq!(reloaded.attached("t1"), Some("helper@workstation"));
        assert_eq!(reloaded.attached_to("helper@workstation"), vec!["t1"]);
        assert_eq!(
            reloaded.agent_view("t1").unwrap().session,
            "auto",
            "empty session normalizes to 'auto'"
        );
        assert_eq!(
            reloaded.config().get("background"),
            Some(&serde_json::json!("#203040"))
        );
        assert!(reloaded.settings_panel().open);
        assert!(reloaded.help_panel().open);

        // Pruning t2 collapses the split tree to Leaf("t1"), removes t2 from fullscreen.saved,
        // and leaves dialled config and chrome untouched.
        assert_eq!(reloaded.prune(["t1"]), vec!["t2"]);
        assert_eq!(
            reloaded.group("g-1").unwrap().split.as_ref().unwrap().tree,
            SplitNode::Leaf {
                id: "t1".to_string()
            }
        );
        assert!(!reloaded
            .fullscreen()
            .unwrap()
            .saved
            .as_ref()
            .unwrap()
            .contains_key("t2"));
        assert_eq!(reloaded.fullscreen_text("t2"), None);
        assert_eq!(
            reloaded.config().get("background"),
            Some(&serde_json::json!("#203040"))
        );

        reloaded.clear_config("background");
        assert!(WallStore::open(&dir.0, "rs-wall").config().is_empty());
    }

    /// The shell opens as it was left (its view, page, folds, rail and width), and what a person
    /// was mid-way through (the filter, a dialog, a draft) is not kept; a width out of range
    /// in the file reads within it, and a shell the store can't read starts as new.
    #[test]
    fn the_shell_keeps_its_view_and_width_and_not_what_was_mid_way() {
        use crate::views::{Confirm, ShellCmd, ShellView, PANEL_MAX_WIDTH};

        let dir = ScratchDir::new("shell");
        let mut s = WallStore::open(&dir.0, "8102");
        assert_eq!(*s.shell(), crate::views::ShellState::default());
        s.update_shell(|sh| {
            sh.apply(ShellCmd::Item(ShellView::Friction, "hub/14".into()));
            sh.apply(ShellCmd::Width(Some(512)));
            sh.apply(ShellCmd::Rail(Some(true)));
            sh.apply(ShellCmd::Fold("friction:hub".into()));
            sh.apply(ShellCmd::Filter("wait".into()));
            sh.apply(ShellCmd::Note {
                item: "hub/14".into(),
                text: "fixed".into(),
            });
            sh.apply(ShellCmd::Confirm(Confirm::Resolve("hub/14".into())));
        });
        let back = WallStore::open(&dir.0, "8102");
        let shell = back.shell();
        assert_eq!(shell.view, Some(ShellView::Friction));
        assert_eq!(shell.detail.as_deref(), Some("hub/14"));
        assert_eq!(shell.width, Some(512));
        assert!(shell.rail_wide);
        assert!(shell.folded.contains("friction:hub"));
        assert_eq!(shell.filter, "");
        assert_eq!(shell.note.text, "");
        assert_eq!(shell.confirm, None);

        // A width written by hand past the limit reads as the limit; an unreadable shell as new.
        let path = back.path().expect("a disk store").to_path_buf();
        let mut doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        doc["shell"]["width"] = serde_json::json!(90_000);
        fs::write(&path, doc.to_string()).unwrap();
        assert_eq!(
            WallStore::open(&dir.0, "8102").shell().width,
            Some(PANEL_MAX_WIDTH)
        );
        doc["shell"] = serde_json::json!("sideways");
        fs::write(&path, doc.to_string()).unwrap();
        assert_eq!(
            *WallStore::open(&dir.0, "8102").shell(),
            crate::views::ShellState::default()
        );
    }

    #[test]
    fn panel_sizes_round_trip_per_panel_and_a_bad_one_reads_as_the_default() {
        use crate::dock::DOCK_WIDTHS;

        let dir = ScratchDir::new("sizes");
        let mut s = WallStore::open(&dir.0, "8101");
        // Nothing set: every panel docks at its standard width.
        assert_eq!(s.dock_widths(), DOCK_WIDTHS);
        assert!(s.palette_size().is_default());

        let sidebar = PanelSize {
            dock_width: Some(320.0),
            ..PanelSize::default()
        };
        let settings = PanelSize {
            dock_width: None,
            float_width: Some(760.0),
            float_height: Some(540.0),
        };
        s.set_sidebar(SidebarPatch {
            size: Some(sidebar),
            ..Default::default()
        });
        s.set_settings_panel(SettingsPanelPatch {
            size: Some(settings),
            ..Default::default()
        });
        s.set_palette_size(PanelSize {
            float_width: Some(700.0),
            ..PanelSize::default()
        });
        // A patch that names no size leaves it alone.
        s.set_sidebar(SidebarPatch {
            open: Some(true),
            ..Default::default()
        });

        let back = WallStore::open(&dir.0, "8101");
        assert_eq!(back.sidebar().size, sidebar);
        assert_eq!(back.panel_size(PanelKind::Sidebar), sidebar);
        assert_eq!(back.settings_panel().size, settings);
        assert_eq!(back.status_window().size, PanelSize::default());
        assert_eq!(back.help_panel().size, PanelSize::default());
        assert_eq!(back.palette_size().float_width, Some(700.0));
        let widths = back.dock_widths();
        assert_eq!(widths.sidebar, 320.0);
        // A floating size does not change the docked width.
        assert_eq!(widths.settings, DOCK_WIDTHS.settings);
        assert_eq!(widths.status, DOCK_WIDTHS.status);

        // On disk: only what was set, under each panel's own key.
        let text = fs::read_to_string(back.path().unwrap()).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            doc["sidebar"]["size"],
            serde_json::json!({ "dockWidth": 320.0 })
        );
        assert_eq!(
            doc["settings"]["size"],
            serde_json::json!({ "floatWidth": 760.0, "floatHeight": 540.0 })
        );
        assert!(doc["status"].get("size").is_none());
        assert_eq!(doc["palette"], serde_json::json!({ "floatWidth": 700.0 }));

        // A file edited by hand: sizes no panel may have, and one that is
        // not a size at all, read as the defaults; the rest of the panel's
        // state is kept.
        let mut edited = doc.clone();
        edited["sidebar"]["size"] = serde_json::json!({ "dockWidth": 3.0, "floatWidth": 400.0 });
        edited["settings"]["size"] = serde_json::json!("wide");
        edited["palette"] = serde_json::json!({ "floatWidth": 1.0, "floatHeight": 300.0 });
        fs::write(back.path().unwrap(), serde_json::to_vec(&edited).unwrap()).unwrap();
        let hand = WallStore::open(&dir.0, "8101");
        assert!(hand.sidebar().open);
        assert_eq!(
            hand.sidebar().size,
            PanelSize {
                dock_width: None,
                float_width: Some(400.0),
                float_height: None
            }
        );
        assert_eq!(hand.settings_panel().size, PanelSize::default());
        assert_eq!(
            hand.palette_size(),
            PanelSize {
                dock_width: None,
                float_width: None,
                float_height: Some(300.0)
            }
        );

        // A store written before sizes existed reads as the defaults.
        let old = WallStore::open(&dir.0, "8102");
        assert_eq!(old.dock_widths(), DOCK_WIDTHS);
    }

    /// A store as a wall before columns wrote it: a tile, a split, a
    /// freeform and a nested tile group, with or without rows.
    fn old_store(strips: Option<serde_json::Value>) -> WallStore {
        let split_tree = serde_json::json!({
            "dir": "row", "ratio": 0.5,
            "a": { "id": "s2" },
            "b": { "dir": "col", "ratio": 0.5, "a": { "id": "s3" }, "b": { "id": "s1" } }
        });
        let mut doc = serde_json::json!({
            "groups": {
                "g-1": { "name": "team", "layout": "tile", "columns": 2, "gap": 2.0,
                         "origin": { "x": 0.0, "y": 0.0 }, "members": ["t1", "t2"],
                         "split": { "w": 100.0, "h": 50.0, "bars": true,
                                    "tree": { "dir": "row", "ratio": 0.5, "a": { "id": "t1" }, "b": { "id": "t2" } } },
                         "team": "lead@host" },
                "g-2": { "name": "", "layout": "tile", "columns": 1, "gap": 2.0,
                         "members": ["t3", "t4"], "parent": "g-1" },
                "g-3": { "name": "", "layout": "split", "columns": 2, "gap": 2.0,
                         "origin": { "x": 300.0, "y": 0.0 }, "members": ["s1", "s2", "s3"],
                         "split": { "w": 100.0, "h": 50.0, "bars": true, "tree": split_tree } },
                "g-4": { "name": "loose", "layout": "freeform", "columns": 2, "gap": 2.0,
                         "members": ["f1", "f2"] }
            }
        });
        if let Some(strips) = strips {
            doc["strips"] = strips;
        }
        let mem = crate::model::MemoryStorage::new();
        mem.save("old", &serde_json::to_vec(&doc).unwrap()).unwrap();
        WallStore::with_storage(Box::new(mem), "old")
    }

    #[test]
    fn an_old_stores_groups_load_as_one_level_stacks_every_id_kept() {
        let s = old_store(None);
        let groups = s.groups();
        assert_eq!(
            groups.keys().cloned().collect::<Vec<_>>(),
            ["g-1", "g-2", "g-3", "g-4"],
            "every group kept"
        );
        for g in groups.values() {
            assert_eq!(g.layout, GroupLayout::Stack);
            assert_eq!(g.columns, 1);
        }
        assert_eq!(groups["g-1"].members, ["t1", "t2"]);
        assert_eq!(groups["g-1"].team.as_deref(), Some("lead@host"));
        assert_eq!(
            groups["g-1"].split, None,
            "packed again from where they stand"
        );
        assert_eq!(groups["g-2"].members, ["t3", "t4"]);
        assert_eq!(
            groups["g-3"].members,
            ["s2", "s3", "s1"],
            "a split's members in its panes' order"
        );
        assert_eq!(groups["g-4"].members, ["f1", "f2"]);
        assert_eq!(s.unnested_from("g-2"), Some("g-1"));
        assert_eq!(s.unnested_from("g-1"), None);

        // Written back, it reads the same, and the nesting is not written.
        let mem = crate::model::MemoryStorage::new();
        let mut copy = WallStore::with_storage(Box::new(mem.clone()), "copy");
        for (gid, g) in groups {
            copy.set_group(gid, g.clone());
        }
        let raw: serde_json::Value =
            serde_json::from_slice(&mem.load("copy").unwrap().unwrap()).unwrap();
        assert!(raw["groups"]["g-2"].get("parent").is_none());
        assert_eq!(raw["groups"]["g-2"]["layout"], "stack");
        let again = WallStore::with_storage(Box::new(mem), "copy");
        assert_eq!(again.groups(), groups);
    }

    #[test]
    fn a_nested_group_goes_right_of_its_old_parent_on_the_rows() {
        let s = old_store(Some(serde_json::json!({
            "rows": [{ "id": "host:", "slots": ["g-3", "g-1", "x"] }]
        })));
        assert_eq!(
            s.strips().rows[0].slots,
            ["g-3", "g-1", "g-2", "x"],
            "the old nested group takes the slot right of its parent's"
        );
    }

    /// A store from raw JSON, in memory, and the storage to reopen it from.
    fn raw_store(doc: serde_json::Value) -> (WallStore, crate::model::MemoryStorage) {
        let mem = crate::model::MemoryStorage::new();
        mem.save("raw", &serde_json::to_vec(&doc).unwrap()).unwrap();
        (WallStore::with_storage(Box::new(mem.clone()), "raw"), mem)
    }

    #[test]
    fn one_unreadable_group_is_left_out_alone_and_an_old_split_is_read_leniently() {
        let (s, _) = raw_store(serde_json::json!({
            "groups": {
                "g-1": { "name": "ok", "layout": "tile", "gap": 2.0, "members": ["a", "b"] },
                "g-2": { "name": "bad", "layout": "tile", "gap": "wide", "members": ["c"] },
                "g-3": { "layout": "freeform", "members": ["d", "e"],
                         "split": { "w": "?", "tree": 7 } },
                "g-4": { "name": "", "layout": "split", "gap": 2.0, "members": ["f", "g"],
                         "split": { "nonsense": true } }
            }
        }));
        let ids: Vec<&String> = s.groups().keys().collect();
        assert_eq!(ids, ["g-1", "g-3", "g-4"]);
        assert_eq!(s.groups()["g-3"].members, ["d", "e"]);
        assert_eq!(s.groups()["g-4"].members, ["f", "g"]);
        assert_eq!(s.rejected_groups().len(), 1);
        assert_eq!(s.rejected_groups()[0].0, "g-2");
    }

    #[test]
    fn an_old_parent_hint_lasts_until_the_rows_place_the_column() {
        let doc = serde_json::json!({
            "groups": {
                "g-1": { "name": "", "layout": "tile", "gap": 2.0, "members": ["a"] },
                "g-2": { "name": "", "layout": "tile", "gap": 2.0, "members": ["b"],
                         "parent": "g-1" }
            }
        });
        let (mut s, mem) = raw_store(doc);
        assert_eq!(s.unnested_from("g-2"), Some("g-1"));
        // A first session places g-1 but not g-2 (its terminal not back yet).
        s.set_strips(crate::strips::StripsState {
            rows: vec![crate::strips::StripRow {
                id: "shells".into(),
                slots: vec!["g-1".into()],
            }],
            ..Default::default()
        });
        let raw: serde_json::Value =
            serde_json::from_slice(&mem.load("raw").unwrap().unwrap()).unwrap();
        assert!(
            raw["groups"]["g-2"].get("parent").is_none(),
            "no parent written"
        );
        assert_eq!(
            raw["unnested"]["g-2"], "g-1",
            "the hint is kept in the store"
        );
        // Reopened (the parent is gone from the groups now), g-2 still lands
        // right of g-1, and the hint is spent.
        let mut again = WallStore::with_storage(Box::new(mem.clone()), "raw");
        assert_eq!(again.strips().rows[0].slots, ["g-1", "g-2"]);
        assert_eq!(again.unnested_from("g-2"), None);
        again.set_name("a", "touch");
        let raw: serde_json::Value =
            serde_json::from_slice(&mem.load("raw").unwrap().unwrap()).unwrap();
        assert!(raw.get("unnested").is_none());
    }

    #[test]
    fn an_old_memberless_container_goes_and_a_chain_lands_in_order() {
        let (s, _) = raw_store(serde_json::json!({
            "groups": {
                "g-1": { "name": "", "layout": "tile", "gap": 2.0, "members": ["c"],
                         "parent": "g-5" },
                "g-5": { "name": "", "layout": "tile", "gap": 2.0, "members": ["m"],
                         "parent": "g-8" },
                "g-8": { "name": "", "layout": "tile", "gap": 2.0, "members": [],
                         "parent": "g-9" },
                "g-9": { "name": "", "layout": "tile", "gap": 2.0, "members": ["r"] }
            },
            "strips": { "rows": [{ "id": "shells", "slots": ["g-9", "x"] }] }
        }));
        let ids: Vec<&String> = s.groups().keys().collect();
        assert_eq!(ids, ["g-1", "g-5", "g-9"], "the memberless container went");
        assert_eq!(
            s.strips().rows[0].slots,
            ["g-9", "g-5", "g-1", "x"],
            "a chain lands child after parent, the container's child after its parent"
        );
    }

    #[test]
    fn unavailable_storage_falls_back_in_memory_without_panicking() {
        struct BlockedStorage;
        impl Storage for BlockedStorage {
            fn load(&self, _scope: &str) -> io::Result<Option<Vec<u8>>> {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "blocked"))
            }
            fn save(&self, _scope: &str, _bytes: &[u8]) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "blocked"))
            }
        }

        let mut s = WallStore::with_storage(Box::new(BlockedStorage), "blocked");
        s.set_name("term-1", "ephemeral");
        assert_eq!(s.name("term-1"), Some("ephemeral"));
    }

    #[test]
    fn rekey_terminal_moves_every_section_atomically_and_is_idempotent() {
        let dir = ScratchDir::new("rekey");
        let mut s = WallStore::open(&dir.0, "rekey-scope");
        let old = "t3";
        let new = "peer-a/agents/agent-lead";
        let peer = "t4";

        s.set_position(old, Point::new(12.5, -4.0));
        s.set_name(old, "Lead");
        s.set_attached(old, Some("lead@peer-a"));
        s.set_hidden(old, true);
        s.mark_teamed(&[old], None);
        s.set_fullscreen_text(old, Some(18.0));
        s.set_agent_view(
            old,
            Some(AgentViewState {
                open: true,
                side: AgentSide::Right,
                session: "auto".into(),
                filters: None,
            }),
        );
        let mut saved = BTreeMap::new();
        saved.insert(
            old.to_owned(),
            SavedCanvasPane {
                x: 12.5,
                y: -4.0,
                cols: 100,
                rows: 30,
            },
        );
        s.set_fullscreen(Some(FullscreenState {
            mode: Some(FullscreenMode::Group),
            id: Some(old.to_owned()),
            group_id: Some("g1".into()),
            return_group: None,
            solo_override: None,
            canvas: None,
            saved: Some(saved),
            camera: CameraPose {
                x: 0.0,
                y: 0.0,
                zoom: 1.0,
            },
            line_px: 14.0,
            entry_line_px: 14.0,
            zoom_scale: None,
        }));
        s.set_group(
            "g1",
            WallGroup {
                desk: Default::default(),
                active: None,
                name: "Team".into(),
                layout: GroupLayout::Stack,
                columns: 2,
                gap: 1.0,
                origin: Some(Point::new(0.0, 0.0)),
                members: vec![old.to_owned(), peer.to_owned()],
                split: Some(WallSplit {
                    w: 100.0,
                    h: 50.0,
                    bars: true,
                    tree: SplitNode::branch(
                        crate::split::SplitDir::Row,
                        0.5,
                        SplitNode::leaf(old),
                        SplitNode::leaf(peer),
                    ),
                }),
                team: Some("lead@peer-a".into()),
            },
        );

        assert!(s.rekey_terminal(old, new));
        // Second call is an idempotent no-op.
        assert!(!s.rekey_terminal(old, new));
        assert!(!s.rekey_terminal(new, new));

        let reloaded = WallStore::open(&dir.0, "rekey-scope");
        assert_eq!(reloaded.position(old), None);
        assert_eq!(reloaded.position(new), Some(Point::new(12.5, -4.0)));
        assert_eq!(reloaded.name(old), None);
        assert_eq!(reloaded.name(new), Some("Lead"));
        assert_eq!(reloaded.attached(old), None);
        assert_eq!(reloaded.attached(new), Some("lead@peer-a"));
        assert!(!reloaded.hidden(old));
        assert!(reloaded.hidden(new));
        assert!(!reloaded.teamed(old));
        assert!(reloaded.teamed(new));
        assert_eq!(reloaded.fullscreen_text(old), None);
        assert_eq!(reloaded.fullscreen_text(new), Some(18.0));
        assert!(reloaded.agent_view(old).is_none());
        assert!(reloaded.agent_view(new).is_some_and(|v| v.open));
        let fs = reloaded.fullscreen().expect("fullscreen preserved");
        assert_eq!(fs.id.as_deref(), Some(new));
        assert!(fs.saved.as_ref().unwrap().contains_key(new));
        assert!(!fs.saved.as_ref().unwrap().contains_key(old));
        let g = reloaded.groups().get("g1").expect("group preserved");
        assert_eq!(g.members, vec![new.to_owned(), peer.to_owned()]);
        assert_eq!(
            split::leaves(&g.split.as_ref().unwrap().tree),
            vec![new.to_owned(), peer.to_owned()]
        );
    }

    #[test]
    fn rekey_terminal_deduplicates_when_canonical_key_already_exists() {
        let dir = ScratchDir::new("rekey-dedup");
        let mut s = WallStore::open(&dir.0, "dedup");
        let old = "t5";
        let new = "peer-a/agents/agent-a";
        s.set_position(old, Point::new(1.0, 2.0));
        s.set_position(new, Point::new(9.0, 10.0));
        s.set_name(old, "OldName");
        s.set_name(new, "NewName");
        s.set_group(
            "g1",
            WallGroup {
                desk: Default::default(),
                active: None,
                name: "Team".into(),
                layout: GroupLayout::Stack,
                columns: 2,
                gap: 1.0,
                origin: None,
                members: vec![old.to_owned(), new.to_owned()],
                split: Some(WallSplit {
                    w: 100.0,
                    h: 50.0,
                    bars: true,
                    tree: SplitNode::branch(
                        crate::split::SplitDir::Row,
                        0.5,
                        SplitNode::leaf(old),
                        SplitNode::leaf(new),
                    ),
                }),
                team: None,
            },
        );

        assert!(s.rekey_terminal(old, new));
        assert_eq!(s.position(old), None);
        assert_eq!(s.position(new), Some(Point::new(9.0, 10.0)));
        assert_eq!(s.name(new), Some("NewName"));
        let g = s.groups().get("g1").unwrap();
        assert_eq!(g.members, vec![new.to_owned()]);
        assert_eq!(
            split::leaves(&g.split.as_ref().unwrap().tree),
            vec![new.to_owned()]
        );
    }

    #[test]
    fn rekey_terminal_deduplicates_across_groups_and_preserves_manual_group_over_auto_team() {
        let dir = ScratchDir::new("rekey-cross-group");
        let mut s = WallStore::open(&dir.0, "cross-group");
        let old = "t5";
        let new = "peer-a/agents/agent-x";
        let peer_manual = "t4";
        let peer_team = "peer-a/agents/agent-y";

        // Manual split group `g1` holds legacy `t5` (with hand-placed pos, custom name, hidden);
        // auto-team split group `g2` already holds visible canonical `new`.
        s.set_position(old, Point::new(42.0, -18.0));
        s.set_position(new, Point::new(500.0, 600.0));
        s.set_name(old, "My X");
        s.set_name(new, "Auto X");
        s.set_hidden(old, true);
        s.mark_teamed(&[new], None);
        s.set_group(
            "g1",
            WallGroup {
                desk: Default::default(),
                active: None,
                name: "Workspace".into(),
                layout: GroupLayout::Stack,
                columns: 2,
                gap: 1.0,
                origin: Some(Point::new(0.0, 0.0)),
                members: vec![old.to_owned(), peer_manual.to_owned()],
                split: Some(WallSplit {
                    w: 100.0,
                    h: 50.0,
                    bars: true,
                    tree: SplitNode::branch(
                        SplitDir::Row,
                        0.5,
                        SplitNode::leaf(old),
                        SplitNode::leaf(peer_manual),
                    ),
                }),
                team: None,
            },
        );
        s.set_group(
            "g2",
            WallGroup {
                desk: Default::default(),
                active: None,
                name: "Team".into(),
                layout: GroupLayout::Stack,
                columns: 2,
                gap: 1.0,
                origin: Some(Point::new(200.0, 0.0)),
                members: vec![new.to_owned(), peer_team.to_owned()],
                split: Some(WallSplit {
                    w: 100.0,
                    h: 50.0,
                    bars: true,
                    tree: SplitNode::branch(
                        SplitDir::Row,
                        0.5,
                        SplitNode::leaf(new),
                        SplitNode::leaf(peer_team),
                    ),
                }),
                team: Some("lead@peer-a".into()),
            },
        );

        assert!(s.rekey_terminal(old, new));
        // `new` must belong to strictly ONE group (`g1` manual wins over auto-team `g2`), and
        // appear in strictly ONE split tree!
        let groups_with_new: Vec<&str> = s
            .groups()
            .iter()
            .filter(|(_, g)| group_contains_terminal(g, new))
            .map(|(gid, _)| gid.as_str())
            .collect();
        assert_eq!(groups_with_new, vec!["g1"]);
        let g1 = s.groups().get("g1").expect("manual group survives");
        assert_eq!(g1.members, vec![new.to_owned(), peer_manual.to_owned()]);
        assert_eq!(
            split::leaves(&g1.split.as_ref().unwrap().tree),
            vec![new.to_owned(), peer_manual.to_owned()]
        );
        let g2 = s.groups().get("g2").expect("team group keeps other member");
        assert_eq!(g2.members, vec![peer_team.to_owned()]);
        assert_eq!(
            split::leaves(&g2.split.as_ref().unwrap().tree),
            vec![peer_team.to_owned()]
        );
        // Manual position & custom name preserved; visible canonical panel NOT hidden by old flag!
        assert_eq!(s.position(new), Some(Point::new(42.0, -18.0)));
        assert_eq!(s.name(new), Some("My X"));
        assert!(!s.hidden(new));
        assert!(s.teamed(new));
    }

    #[test]
    fn rekey_terminal_deduplicates_across_two_manual_groups_and_prunes_empty_group() {
        let dir = ScratchDir::new("rekey-two-manual");
        let mut s = WallStore::open(&dir.0, "two-manual");
        let old = "t5";
        let new = "peer-a/agents/agent-z";
        let other = "t8";

        s.set_group(
            "g1",
            WallGroup {
                desk: Default::default(),
                name: "OldManual".into(),
                layout: GroupLayout::Stack,
                columns: 1,
                gap: 1.0,
                origin: None,
                members: vec![old.to_owned()],
                split: None,
                team: None,
                active: None,
            },
        );
        s.set_group(
            "g2",
            WallGroup {
                desk: Default::default(),
                active: None,
                name: "NewManual".into(),
                layout: GroupLayout::Stack,
                columns: 2,
                gap: 1.0,
                origin: None,
                members: vec![new.to_owned(), other.to_owned()],
                split: Some(WallSplit {
                    w: 100.0,
                    h: 50.0,
                    bars: true,
                    tree: SplitNode::branch(
                        SplitDir::Row,
                        0.5,
                        SplitNode::leaf(new),
                        SplitNode::leaf(other),
                    ),
                }),
                team: None,
            },
        );

        assert!(s.rekey_terminal(old, new));
        // Empty `g1` is pruned; `new` stays strictly in `g2`.
        assert!(s.groups().get("g1").is_none());
        let g2 = s.groups().get("g2").expect("g2 kept");
        assert_eq!(g2.members, vec![new.to_owned(), other.to_owned()]);
        assert_eq!(
            split::leaves(&g2.split.as_ref().unwrap().tree),
            vec![new.to_owned(), other.to_owned()]
        );
    }

    #[test]
    fn open_migrates_legacy_shorthand_remote_ids_to_canonical_keys_atomically() {
        let dir = ScratchDir::new("shorthand-migrate");
        let legacy_json = serde_json::json!({
            "positions": { "coder@peer-a": { "x": 14.0, "y": -9.0 }, "t1": { "x": 0.0, "y": 0.0 } },
            "names": { "coder@peer-a": "Coder" },
            "hidden": ["coder@peer-a"],
            "groups": {
                "g1": {
                    "name": "Dev",
                    "layout": "tile",
                    "columns": 2,
                    "gap": 1.0,
                    "origin": null,
                    "members": ["coder@peer-a", "t1"]
                }
            }
        });
        let path = dir.0.join("wall-shorthand.json");
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(&path, serde_json::to_vec(&legacy_json).unwrap()).unwrap();

        let store = WallStore::open(&dir.0, "shorthand");
        let canonical = "peer-a/agents/agent-coder";
        assert!(!store.known_terminal_ids().contains("coder@peer-a"));
        assert!(store.known_terminal_ids().contains(canonical));
        assert_eq!(store.position(canonical), Some(Point::new(14.0, -9.0)));
        assert_eq!(store.name(canonical), Some("Coder"));
        assert!(store.hidden(canonical));
        assert_eq!(store.group_of(canonical), Some("g1"));

        // Second open is 100% idempotent with persisted canonical keys.
        let mut reloaded = WallStore::open(&dir.0, "shorthand");
        assert!(reloaded.migrate_legacy_remote_shorthand_ids().is_empty());
        assert_eq!(reloaded.position(canonical), Some(Point::new(14.0, -9.0)));
        assert_eq!(reloaded.name(canonical), Some("Coder"));
        assert!(reloaded.hidden(canonical));
        assert_eq!(reloaded.group_of(canonical), Some("g1"));
    }

    #[test]
    fn rekey_prunes_only_a_touched_emptied_group_and_cleans_collapsed_and_fullscreen() {
        // H6 regression: a group the rekey empties is pruned (its sidebar fold and a
        // fullscreen naming it cleaned up); an untouched memberless one stays.
        let dir = ScratchDir::new("h6-rekey");
        let mut s = WallStore::open(&dir.0, "h6");
        let make_group = |name: &str, members: Vec<&str>| WallGroup {
            desk: Default::default(),
            name: name.into(),
            layout: GroupLayout::Stack,
            columns: 1,
            gap: 1.0,
            origin: Some(Point::new(0.0, 0.0)),
            members: members.into_iter().map(str::to_owned).collect(),
            split: None,
            team: None,
            active: None,
        };
        s.set_group("g-idle", make_group("Idle", vec![]));
        s.set_group(
            "g-manual",
            make_group("Manual", vec!["peer-a/agents/agent-a"]),
        );
        s.set_group("g-loser", make_group("Loser", vec!["t-lose"]));
        s.set_group(
            "g-winner",
            make_group("Winner", vec!["peer-a/agents/agent-b"]),
        );
        s.set_sidebar(SidebarPatch {
            collapsed: Some(vec!["g-idle".into(), "g-loser".into()]),
            ..SidebarPatch::default()
        });
        s.set_fullscreen(Some(FullscreenState {
            mode: Some(FullscreenMode::Group),
            id: None,
            group_id: Some("g-loser".into()),
            return_group: None,
            solo_override: None,
            canvas: None,
            saved: None,
            camera: CameraPose::new(0.0, 0.0, 1.0),
            line_px: 14.0,
            entry_line_px: 14.0,
            zoom_scale: None,
        }));

        assert!(s.rekey_terminal("t-lose", "peer-a/agents/agent-b"));
        assert!(
            s.groups().contains_key("g-idle"),
            "an untouched group stays"
        );
        assert!(!s.groups().contains_key("g-loser"));
        assert_eq!(s.sidebar().collapsed, vec!["g-idle".to_owned()]);
        assert!(
            s.fullscreen().is_none(),
            "H6: fullscreen pointing at pruned group must be cleared"
        );
    }
}
