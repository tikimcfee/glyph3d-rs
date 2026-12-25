//! View-model data structures, defaults, and serde wire layout for the Fleet Spawn modal.

use serde::{Deserialize, Serialize};

/// Default `--pick` task kinds offered when `Auto (--pick)` is active in [`SpawnMode::Agent`].
pub const DEFAULT_PICK_KINDS: [&str; 5] = ["feature", "bugfix", "review", "research", "edit"];

/// Canonical reasoning effort levels rendered in [`SpawnMode::Agent`].
pub const DEFAULT_EFFORT_LEVELS: [&str; 6] = ["default", "low", "medium", "high", "xhigh", "max"];

fn default_true() -> bool {
    true
}

pub(super) fn default_pick_kinds() -> Vec<String> {
    DEFAULT_PICK_KINDS.iter().map(|s| (*s).to_owned()).collect()
}

/// Active mode tab inside the Fleet Spawn modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnMode {
    #[default]
    Agent,
    Shell,
}

impl SpawnMode {
    /// Canonical lowercase name (`"agent"` or `"shell"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Shell => "shell",
        }
    }

    /// Parse `"agent"` or `"shell"` case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agent" => Some(Self::Agent),
            "shell" => Some(Self::Shell),
            _ => None,
        }
    }
}

/// Which text input currently owns keyboard focus inside the Fleet Spawn modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnField {
    #[default]
    Name,
    Backend,
    Model,
    Cwd,
    Namespace,
    Command,
}

impl SpawnField {
    /// Canonical lowercase field identifier matching `spawn:field:<id>`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Backend => "backend",
            Self::Model => "model",
            Self::Cwd => "cwd",
            Self::Namespace => "ns",
            Self::Command => "cmd",
        }
    }
}

/// One candidate host displayed in the modal's `HOST` selector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnHostChoice {
    /// Canonical host name (e.g. `"workstation"` or `"laptop"`).
    pub host: String,
    /// True when this choice represents the local host running Stage.
    pub is_local: bool,
    /// True when the host is reachable on the fleet bus (`false` displays offline styling).
    #[serde(default = "default_true")]
    pub online: bool,
    /// Number of available roster entries reported for this host.
    pub roster_count: usize,
}

impl Default for SpawnHostChoice {
    fn default() -> Self {
        Self {
            host: String::new(),
            is_local: false,
            online: true,
            roster_count: 0,
        }
    }
}

/// One harness / CLI backend choice displayed in the `HARNESS` selector of [`SpawnMode::Agent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnHarnessChoice {
    /// Canonical backend/harness identifier (e.g. `"claude"`, `"agy"`, `"codex"`).
    pub backend: String,
    /// Human-readable pill label (falls back to `backend` when empty).
    pub label: String,
    /// Number of models advertised for this harness on the selected host.
    pub model_count: usize,
    /// True when this harness is currently available on the selected host.
    #[serde(default = "default_true")]
    pub available: bool,
}

impl Default for SpawnHarnessChoice {
    fn default() -> Self {
        Self {
            backend: String::new(),
            label: String::new(),
            model_count: 0,
            available: true,
        }
    }
}

impl SpawnHarnessChoice {
    /// Compact pill text combining display label and optional model count.
    #[must_use]
    pub fn pill_label(&self) -> String {
        let base = if !self.label.trim().is_empty() {
            self.label.trim()
        } else if !self.backend.trim().is_empty() {
            self.backend.trim()
        } else {
            "harness"
        };
        if self.model_count > 0 {
            format!("{base} · {}", self.model_count)
        } else {
            base.to_owned()
        }
    }
}

/// One short deduplicated model chip displayed under the selected harness in [`SpawnMode::Agent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnModelChoice {
    /// Model identifier (`""` represents the harness's `"default"` chip).
    pub model: String,
    /// Short clean chip label (falls back to `model` or `"default"` when empty).
    pub label: String,
    /// Optional default reasoning effort associated with this model (e.g. `"high"`).
    #[serde(default)]
    pub default_effort: Option<String>,
    /// True when this model is currently available on the selected host (unavailable models stay
    /// clickable with softer text/border styling).
    #[serde(default = "default_true")]
    pub available: bool,
    /// True when this chip originates from the user's recent models list.
    #[serde(default)]
    pub is_recent: bool,
}

impl Default for SpawnModelChoice {
    fn default() -> Self {
        Self {
            model: String::new(),
            label: String::new(),
            default_effort: None,
            available: true,
            is_recent: false,
        }
    }
}

impl SpawnModelChoice {
    /// Clean short chip text without redundant harness prefixes or speed/cost clutter.
    #[must_use]
    pub fn chip_label(&self) -> String {
        let lbl = self.label.trim();
        if !lbl.is_empty() {
            lbl.to_owned()
        } else {
            let m = self.model.trim();
            if m.is_empty() {
                "default".to_owned()
            } else {
                m.to_owned()
            }
        }
    }
}

/// Complete view model rendered by [`build_spawn_modal`](super::build_spawn_modal).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnModalModel {
    /// Active modal tab (`Agent` vs `Shell`).
    pub mode: SpawnMode,
    /// Text field currently holding keyboard focus.
    pub focused_field: SpawnField,
    /// Candidate hosts (local + remote peers).
    pub hosts: Vec<SpawnHostChoice>,
    /// Index into `hosts` of the currently selected host.
    pub selected_host: usize,
    /// Available harness choices for the selected host (`spawn:harness:<idx>`).
    pub harnesses: Vec<SpawnHarnessChoice>,
    /// Index into `harnesses` when a roster/known harness pill is selected.
    pub selected_harness: Option<usize>,
    /// True when the `+ custom` harness pill (`spawn:harness:custom`) is active.
    pub custom_harness_active: bool,
    /// Free-text custom harness/backend input (`SpawnField::Backend`).
    pub custom_harness: String,
    /// Optional character-index caret inside `custom_harness` (`None` places caret at end).
    pub custom_harness_cursor: Option<usize>,
    /// True when `Auto (--pick)` (`spawn:harness:auto`) is active instead of manual Harness/Model/Effort.
    pub auto_pick_active: bool,
    /// Quick `--pick` task kinds (defaults to [`DEFAULT_PICK_KINDS`]).
    #[serde(default = "default_pick_kinds")]
    pub pick_kinds: Vec<String>,
    /// Selected `--pick` task kind when `auto_pick_active` is true.
    pub selected_pick: Option<String>,
    /// Short deduplicated model chips for the active harness (`spawn:model:<idx>`).
    pub models: Vec<SpawnModelChoice>,
    /// Highlighted chip index matching `model_input` (e.g. `Some(0)` for `"default"` when empty).
    pub selected_model: Option<usize>,
    /// Editable free-text model identifier input (`SpawnField::Model`).
    pub model_input: String,
    /// Optional character-index caret inside `model_input` (`None` places caret at end).
    pub model_cursor: Option<usize>,
    /// Placeholder shown when `model_input` is empty.
    pub model_placeholder: String,
    /// Selected reasoning effort level (`None` or `"default"` highlights the `"default"` pill).
    pub selected_effort: Option<String>,
    /// True while a roster query is currently in flight.
    pub roster_loading: bool,
    /// Optional status/error note when the roster could not be fetched or is empty.
    pub roster_error: Option<String>,
    /// Agent name text input (`SpawnField::Name`).
    pub name: String,
    /// Optional character-index caret inside `name` (`None` places caret at end).
    pub name_cursor: Option<usize>,
    /// Auto-suggested agent name placeholder displayed when `name` is empty.
    pub name_placeholder: String,
    /// Working directory input (`SpawnField::Cwd`).
    pub cwd: String,
    /// Optional character-index caret inside `cwd` (`None` places caret at end).
    pub cwd_cursor: Option<usize>,
    /// Quick repo / working-directory chips (`spawn:cwd_chip:<idx>`).
    pub cwd_chips: Vec<String>,
    /// Whether `Trust workspace` (`--trust-workspace`) is enabled for local agent spawns (ON by default).
    #[serde(default = "default_true")]
    pub trust_workspace: bool,
    /// Whether `Skip permissions` is enabled for local agent spawns (ON by default).
    #[serde(default = "default_true")]
    pub skip_permissions: bool,
    /// Target `g3d-termd` namespace input (`SpawnField::Namespace`, Shell mode).
    pub namespace: String,
    /// Optional character-index caret inside `namespace` (`None` places caret at end).
    pub namespace_cursor: Option<usize>,
    /// Quick served-namespace chips (`spawn:ns_chip:<idx>`, Shell mode).
    pub namespace_chips: Vec<String>,
    /// Optional initial command input (`SpawnField::Command`, Shell mode).
    pub command: String,
    /// Optional character-index caret inside `command` (`None` places caret at end).
    pub command_cursor: Option<usize>,
    /// Inline validation or spawn failure banner rendered above the footer when `Some`.
    pub error: Option<String>,
    /// True while a spawn invocation is running (updates submit button label).
    pub submitting: bool,
}

impl Default for SpawnModalModel {
    fn default() -> Self {
        Self {
            mode: SpawnMode::Agent,
            focused_field: SpawnField::Name,
            hosts: Vec::new(),
            selected_host: 0,
            harnesses: Vec::new(),
            selected_harness: None,
            custom_harness_active: false,
            custom_harness: String::new(),
            custom_harness_cursor: None,
            auto_pick_active: false,
            pick_kinds: default_pick_kinds(),
            selected_pick: None,
            models: Vec::new(),
            selected_model: None,
            model_input: String::new(),
            model_cursor: None,
            model_placeholder: String::new(),
            selected_effort: None,
            roster_loading: false,
            roster_error: None,
            name: String::new(),
            name_cursor: None,
            name_placeholder: String::new(),
            cwd: String::new(),
            cwd_cursor: None,
            cwd_chips: Vec::new(),
            trust_workspace: true,
            skip_permissions: true,
            namespace: String::new(),
            namespace_cursor: None,
            namespace_chips: Vec::new(),
            command: String::new(),
            command_cursor: None,
            error: None,
            submitting: false,
        }
    }
}

impl SpawnModalModel {
    /// Return the currently selected host (clamped to valid range), if `hosts` is non-empty.
    #[must_use]
    pub fn active_host(&self) -> Option<&SpawnHostChoice> {
        if self.hosts.is_empty() {
            None
        } else {
            Some(&self.hosts[self.selected_host.min(self.hosts.len() - 1)])
        }
    }

    /// True when the selected host is local (or no hosts are populated yet).
    #[must_use]
    pub fn selected_host_is_local(&self) -> bool {
        self.active_host().is_none_or(|h| h.is_local)
    }
}
