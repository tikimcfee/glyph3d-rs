//! Native Fleet Spawn Modal controller: state machine, keyboard/cursor editing, mouse hit-testing,
//! **Harness → Model (chips + free-text input + remembered recents) → Effort** selection, smart
//! host/CWD/namespace defaults, and submit validation.
//!
//! Renders purely via [`glyph_ui::build_spawn_modal`] so `glyph-ui` stays zero-dependency (`serde`
//! + `serde_json`).

use std::collections::BTreeMap;

use glam::Vec2;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::{
    build_spawn_modal, SpawnField, SpawnHarnessChoice, SpawnHostChoice, SpawnModalModel, SpawnMode,
    SpawnModelChoice, ThemeTokens, UiDrawList, DEFAULT_EFFORT_LEVELS, DEFAULT_PICK_KINDS,
};
use glyph_wm::Rect2D;
use winit::keyboard::KeyCode;
use winit::window::CursorIcon;

use crate::fleet_bridge::FleetHostInfo;
use crate::fleet_spawn::{
    build_agent_spawn_cmd, AgentModelSelection, AgentSpawnRequest, BuiltAgentSpawnCmd,
    RosterSnapshot,
};
use crate::state_store::{
    record_recent_spawn_model, sanitize_recent_spawn_models, SavedSpawnChoice,
};

/// Validated submission emitted when the user submits [`SpawnMode::Shell`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellSpawnSubmit {
    pub host: String,
    pub is_local: bool,
    pub namespace: String,
    pub cwd: Option<String>,
    pub command: Option<Vec<String>>,
}

/// Action returned by [`SpawnModalWindow`] input handlers for [`crate::app::StageApp`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnModalOutcome {
    Ignored,
    Redraw,
    Closed,
    RefreshRoster,
    SubmitAgent(BuiltAgentSpawnCmd),
    SubmitShell(ShellSpawnSubmit),
}

/// Interactive state machine for Stage's native Fleet Spawn Modal (`Agent | Shell`).
pub struct SpawnModalWindow {
    open: bool,
    mode: SpawnMode,
    focused_field: SpawnField,
    hosts: Vec<FleetHostInfo>,
    selected_host: usize,
    /// Ordered harness choices currently projected for `selected_host`.
    harnesses: Vec<SpawnHarnessChoice>,
    selected_harness: Option<usize>,
    custom_harness_active: bool,
    custom_harness: String,
    custom_harness_cursor: usize,
    auto_pick_active: bool,
    pick_kinds: Vec<String>,
    selected_pick: Option<String>,
    /// Deduplicated model chips currently projected for `(selected_host, active_harness)`.
    models: Vec<SpawnModelChoice>,
    model_input: String,
    model_cursor: usize,
    model_user_edited: bool,
    selected_effort: Option<String>,
    /// Persisted per-harness MRU models (mirrored to/from `state.json`).
    recent_models: BTreeMap<String, Vec<String>>,
    /// Persisted last-submitted explicit agent harness/model/effort choice.
    last_choice: Option<SavedSpawnChoice>,
    roster_loading: bool,
    roster_error: Option<String>,
    name: String,
    name_cursor: usize,
    name_placeholder: String,
    cwd: String,
    cwd_cursor: usize,
    cwd_user_edited: bool,
    local_default_cwd: String,
    local_cwd_chips: Vec<String>,
    trust_workspace: bool,
    skip_permissions: bool,
    namespace: String,
    namespace_cursor: usize,
    namespace_user_edited: bool,
    local_default_ns: String,
    command: String,
    command_cursor: usize,
    error: Option<String>,
    submitting: bool,
    last_draw: Option<UiDrawList>,
    last_viewport: (f32, f32),
}

impl SpawnModalWindow {
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: false,
            mode: SpawnMode::Agent,
            focused_field: SpawnField::Name,
            hosts: Vec::new(),
            selected_host: 0,
            harnesses: Vec::new(),
            selected_harness: None,
            custom_harness_active: false,
            custom_harness: String::new(),
            custom_harness_cursor: 0,
            auto_pick_active: false,
            pick_kinds: DEFAULT_PICK_KINDS.iter().map(|s| (*s).to_owned()).collect(),
            selected_pick: None,
            models: Vec::new(),
            model_input: String::new(),
            model_cursor: 0,
            model_user_edited: false,
            selected_effort: None,
            recent_models: BTreeMap::new(),
            last_choice: None,
            roster_loading: false,
            roster_error: None,
            name: String::new(),
            name_cursor: 0,
            name_placeholder: "agent-1".to_owned(),
            cwd: String::new(),
            cwd_cursor: 0,
            cwd_user_edited: false,
            local_default_cwd: "~/dev".to_owned(),
            local_cwd_chips: Vec::new(),
            trust_workspace: true,
            skip_permissions: true,
            namespace: "default".to_owned(),
            namespace_cursor: "default".chars().count(),
            namespace_user_edited: false,
            local_default_ns: "default".to_owned(),
            command: String::new(),
            command_cursor: 0,
            error: None,
            submitting: false,
            last_draw: None,
            last_viewport: (1280.0, 800.0),
        }
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    #[must_use]
    pub const fn mode(&self) -> SpawnMode {
        self.mode
    }

    #[must_use]
    pub fn selected_host_name(&self) -> Option<&str> {
        self.hosts.get(self.selected_host).map(|h| h.name.as_str())
    }

    /// Restore persisted recent models and last explicit spawn choice loaded from `state.json`.
    pub fn set_saved_state(
        &mut self,
        recent_models: BTreeMap<String, Vec<String>>,
        last_choice: Option<SavedSpawnChoice>,
    ) {
        self.recent_models = sanitize_recent_spawn_models(recent_models);
        self.last_choice = last_choice.and_then(|c| {
            let harness = c.harness.trim();
            if harness.is_empty() {
                None
            } else {
                let effort = c
                    .effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty() && !e.eq_ignore_ascii_case("default"))
                    .map(str::to_ascii_lowercase);
                Some(SavedSpawnChoice {
                    harness: harness.to_owned(),
                    model: c.model.trim().to_owned(),
                    effort,
                })
            }
        });
    }

    /// Persisted per-harness MRU models to serialize into `state.json`.
    #[must_use]
    pub const fn recent_models(&self) -> &BTreeMap<String, Vec<String>> {
        &self.recent_models
    }

    /// Persisted last-submitted explicit agent choice to serialize into `state.json`.
    #[must_use]
    pub const fn last_choice(&self) -> Option<&SavedSpawnChoice> {
        self.last_choice.as_ref()
    }

    pub fn close(&mut self) {
        self.open = false;
        self.error = None;
        self.submitting = false;
        self.last_draw = None;
    }

    /// Open the modal pre-populated with live fleet hosts, cached roster, and smart defaults.
    #[expect(
        clippy::too_many_arguments,
        reason = "modal open initializes all transient form state atomically from StageApp"
    )]
    pub fn open(
        &mut self,
        mode: SpawnMode,
        initial_host: Option<&str>,
        hosts: Vec<FleetHostInfo>,
        roster: &RosterSnapshot,
        roster_loading: bool,
        roster_error: Option<String>,
        local_default_cwd: String,
        local_cwd_chips: Vec<String>,
        local_default_ns: String,
        name_placeholder: String,
    ) {
        self.open = true;
        self.mode = mode;
        self.focused_field = match mode {
            SpawnMode::Agent => SpawnField::Name,
            SpawnMode::Shell => SpawnField::Namespace,
        };
        self.hosts = if hosts.is_empty() {
            vec![FleetHostInfo {
                name: "local".to_owned(),
                is_local: true,
                up: true,
                termd_namespaces: vec![local_default_ns.clone()],
            }]
        } else {
            hosts
        };
        self.selected_host = initial_host
            .and_then(|target| {
                self.hosts
                    .iter()
                    .position(|h| h.name.eq_ignore_ascii_case(target.trim()))
            })
            .unwrap_or(0);
        self.local_default_cwd = local_default_cwd;
        self.local_cwd_chips = local_cwd_chips;
        self.local_default_ns = if local_default_ns.trim().is_empty() {
            "default".to_owned()
        } else {
            local_default_ns
        };
        self.name.clear();
        self.name_cursor = 0;
        self.name_placeholder = name_placeholder;
        self.cwd_user_edited = false;
        self.namespace_user_edited = false;
        self.command.clear();
        self.command_cursor = 0;
        self.trust_workspace = true;
        self.skip_permissions = true;
        self.auto_pick_active = false;
        self.custom_harness_active = false;
        self.custom_harness.clear();
        self.custom_harness_cursor = 0;
        self.selected_harness = None;
        self.selected_pick = None;
        self.model_input.clear();
        self.model_cursor = 0;
        self.model_user_edited = false;
        self.selected_effort = None;
        self.error = None;
        self.submitting = false;

        self.apply_host_defaults();
        self.init_harness_and_model_for_open(roster, roster_loading, roster_error);
    }

    /// Refresh host list and roster entries while open (e.g., when background roster fetch returns).
    pub fn sync_live_data(
        &mut self,
        hosts: Vec<FleetHostInfo>,
        roster: &RosterSnapshot,
        roster_loading: bool,
        roster_error: Option<String>,
    ) {
        if !self.open {
            return;
        }
        let prev_host = self.selected_host_name().map(str::to_owned);
        if !hosts.is_empty() {
            self.hosts = hosts;
            if let Some(prev) = prev_host {
                if let Some(idx) = self.hosts.iter().position(|h| h.name == prev) {
                    self.selected_host = idx;
                } else {
                    self.selected_host = 0;
                }
            } else {
                self.selected_host = 0;
            }
        }
        self.refresh_roster_for_selected_host(roster, roster_loading, roster_error);
    }

    fn selected_host_info(&self) -> Option<&FleetHostInfo> {
        self.hosts.get(self.selected_host)
    }

    fn selected_host_is_local(&self) -> bool {
        self.selected_host_info().is_none_or(|h| h.is_local)
    }

    fn active_harness_name(&self) -> &str {
        if self.custom_harness_active {
            self.custom_harness.trim()
        } else {
            self.selected_harness
                .and_then(|idx| self.harnesses.get(idx))
                .map_or("", |h| h.backend.as_str())
        }
    }

    fn apply_host_defaults(&mut self) {
        let is_local = self.selected_host_is_local();
        if !self.cwd_user_edited {
            self.cwd = if is_local {
                self.local_default_cwd.clone()
            } else if self.mode == SpawnMode::Agent {
                "~".to_owned()
            } else {
                // Remote `g3d-termd` shells treat empty (`None`) as the remote user's `$HOME` and
                // reject a literal `"~"`.
                String::new()
            };
            self.cwd_cursor = self.cwd.chars().count();
        }
        if !self.namespace_user_edited {
            self.namespace = if is_local {
                self.local_default_ns.clone()
            } else {
                self.namespace_chips_for_selected_host()
                    .into_iter()
                    .find(|ns| ns != "agents")
                    .or_else(|| self.namespace_chips_for_selected_host().into_iter().next())
                    .unwrap_or_else(|| "default".to_owned())
            };
            self.namespace_cursor = self.namespace.chars().count();
        }
    }

    fn cwd_chips_for_current(&self) -> Vec<String> {
        if self.selected_host_is_local() {
            self.local_cwd_chips.clone()
        } else if self.mode == SpawnMode::Agent {
            vec!["~".to_owned()]
        } else {
            Vec::new()
        }
    }

    fn namespace_chips_for_selected_host(&self) -> Vec<String> {
        let Some(host) = self.selected_host_info() else {
            return vec![self.local_default_ns.clone()];
        };
        let mut chips = Vec::new();
        if host.is_local {
            chips.push(self.local_default_ns.clone());
        }
        for ns in &host.termd_namespaces {
            let trimmed = ns.trim();
            if !trimmed.is_empty() && !chips.iter().any(|c| c == trimmed) {
                chips.push(trimmed.to_owned());
            }
        }
        if chips.is_empty() {
            chips.push("default".to_owned());
        }
        chips.truncate(6);
        chips
    }

    fn init_harness_and_model_for_open(
        &mut self,
        roster: &RosterSnapshot,
        roster_loading: bool,
        roster_error: Option<String>,
    ) {
        self.roster_loading = roster_loading;
        self.roster_error = roster_error;
        let host_name = self.selected_host_name().unwrap_or("").to_owned();
        self.harnesses = roster.harnesses_for_host(&host_name, &self.recent_models);

        if let Some(saved) = self.last_choice.clone() {
            if let Some(idx) = self
                .harnesses
                .iter()
                .position(|h| h.backend.eq_ignore_ascii_case(&saved.harness))
            {
                self.selected_harness = Some(idx);
                self.custom_harness_active = false;
            } else {
                self.selected_harness = None;
                self.custom_harness_active = true;
                self.custom_harness = saved.harness.clone();
                self.custom_harness_cursor = self.custom_harness.chars().count();
            }
            self.models =
                roster.models_for_harness(&host_name, &saved.harness, &self.recent_models);
            self.model_input = saved.model;
            self.model_cursor = self.model_input.chars().count();
            self.selected_effort = saved.effort;
            return;
        }

        self.selected_harness = self
            .harnesses
            .iter()
            .position(|h| h.available)
            .or_else(|| (!self.harnesses.is_empty()).then_some(0));
        let active_harness = self.active_harness_name().to_owned();
        self.models = roster.models_for_harness(&host_name, &active_harness, &self.recent_models);
        self.select_default_model_for_active_harness();
    }

    fn refresh_roster_for_selected_host(
        &mut self,
        roster: &RosterSnapshot,
        roster_loading: bool,
        roster_error: Option<String>,
    ) {
        self.roster_loading = roster_loading;
        self.roster_error = roster_error;
        let prev_harness = self.active_harness_name().to_owned();
        let host_name = self.selected_host_name().unwrap_or("").to_owned();
        self.harnesses = roster.harnesses_for_host(&host_name, &self.recent_models);

        if !self.custom_harness_active {
            self.selected_harness = if !prev_harness.is_empty() {
                self.harnesses
                    .iter()
                    .position(|h| h.backend.eq_ignore_ascii_case(&prev_harness))
            } else {
                None
            }
            .or_else(|| self.harnesses.iter().position(|h| h.available))
            .or_else(|| (!self.harnesses.is_empty()).then_some(0));
        }

        let active_harness = self.active_harness_name().to_owned();
        self.models = roster.models_for_harness(&host_name, &active_harness, &self.recent_models);

        // When a fresh modal opened while the roster was still loading, auto-seed the first usable
        // model once roster entries arrive unless the user already typed or had a saved choice.
        if !self.auto_pick_active
            && !self.model_user_edited
            && self.model_input.trim().is_empty()
            && self.last_choice.is_none()
        {
            self.select_default_model_for_active_harness();
        }
    }

    fn select_default_model_for_active_harness(&mut self) {
        let active_harness = self.active_harness_name();
        if let Some(saved) = self
            .last_choice
            .as_ref()
            .filter(|s| s.harness.eq_ignore_ascii_case(active_harness))
            .cloned()
        {
            self.model_input = saved.model;
            self.model_cursor = self.model_input.chars().count();
            self.selected_effort = saved.effort;
            return;
        }
        if let Some(choice) = self
            .models
            .iter()
            .skip(1)
            .find(|m| m.available && !m.is_recent)
            .or_else(|| self.models.iter().skip(1).find(|m| m.available))
            .cloned()
        {
            self.model_input = choice.model;
            self.model_cursor = self.model_input.chars().count();
            self.selected_effort = choice.default_effort;
        } else {
            self.model_input.clear();
            self.model_cursor = 0;
            self.selected_effort = None;
        }
    }

    fn current_models(&self, roster: &RosterSnapshot) -> Vec<SpawnModelChoice> {
        let host_name = self.selected_host_name().unwrap_or("");
        let active_harness = self.active_harness_name();
        roster.models_for_harness(host_name, active_harness, &self.recent_models)
    }

    /// Build the pure `glyph-ui` view model from current state.
    #[must_use]
    pub fn model(&self, roster: &RosterSnapshot) -> SpawnModalModel {
        let hosts: Vec<SpawnHostChoice> = self
            .hosts
            .iter()
            .map(|h| SpawnHostChoice {
                host: h.name.clone(),
                is_local: h.is_local,
                online: h.up,
                roster_count: roster.usable_count_for_host(&h.name),
            })
            .collect();
        let host_name = self.selected_host_name().unwrap_or("");
        let harnesses = if self.harnesses.is_empty() {
            roster.harnesses_for_host(host_name, &self.recent_models)
        } else {
            self.harnesses.clone()
        };
        let models = self.current_models(roster);
        let trimmed_model = self.model_input.trim();
        let selected_model = if trimmed_model.is_empty() {
            models
                .first()
                .is_some_and(|m| m.model.is_empty())
                .then_some(0)
        } else {
            models
                .iter()
                .position(|m| !m.model.is_empty() && m.model.eq_ignore_ascii_case(trimmed_model))
        };
        let cwd_chips = self.cwd_chips_for_current();
        SpawnModalModel {
            mode: self.mode,
            focused_field: self.focused_field,
            hosts,
            selected_host: self.selected_host,
            harnesses,
            selected_harness: if self.custom_harness_active || self.auto_pick_active {
                None
            } else {
                self.selected_harness
            },
            custom_harness_active: self.custom_harness_active,
            custom_harness: self.custom_harness.clone(),
            custom_harness_cursor: Some(self.custom_harness_cursor),
            auto_pick_active: self.auto_pick_active,
            pick_kinds: self.pick_kinds.clone(),
            selected_pick: self.selected_pick.clone(),
            models,
            selected_model,
            model_input: self.model_input.clone(),
            model_cursor: Some(self.model_cursor),
            model_placeholder: "harness default — or type any model id".to_owned(),
            selected_effort: self.selected_effort.clone(),
            roster_loading: self.roster_loading,
            roster_error: self.roster_error.clone(),
            name: self.name.clone(),
            name_cursor: Some(self.name_cursor),
            name_placeholder: self.name_placeholder.clone(),
            cwd: self.cwd.clone(),
            cwd_cursor: Some(self.cwd_cursor),
            cwd_chips,
            trust_workspace: self.trust_workspace,
            skip_permissions: self.skip_permissions,
            namespace: self.namespace.clone(),
            namespace_cursor: Some(self.namespace_cursor),
            namespace_chips: self.namespace_chips_for_selected_host(),
            command: self.command.clone(),
            command_cursor: Some(self.command_cursor),
            error: self.error.clone(),
            submitting: self.submitting,
        }
    }

    /// Build and cache the GPU-ready [`UiDrawList`] covering the full `viewport` (backdrop scrim
    /// + centered card).
    pub fn build_draw_list(
        &mut self,
        viewport: (f32, f32),
        theme: &ThemeTokens,
        roster: &RosterSnapshot,
    ) -> (Rect2D, UiDrawList) {
        let model = self.model(roster);
        self.models = model.models.clone();
        let dl = build_spawn_modal(&model, viewport, theme);
        self.last_draw = Some(dl.clone());
        self.last_viewport = viewport;
        (Rect2D::new(0.0, 0.0, viewport.0, viewport.1), dl)
    }

    /// Return the text inside the currently focused input field (for Copy / Cut).
    #[must_use]
    pub fn active_text(&self) -> &str {
        match self.focused_field {
            SpawnField::Name => &self.name,
            SpawnField::Backend => &self.custom_harness,
            SpawnField::Model => &self.model_input,
            SpawnField::Cwd => &self.cwd,
            SpawnField::Namespace => &self.namespace,
            SpawnField::Command => &self.command,
        }
    }

    /// Clear the currently focused input field (`Ctrl+U` / `Cmd+Backspace` / `Cut`).
    pub fn clear_active_field(&mut self) -> SpawnModalOutcome {
        if !self.open {
            return SpawnModalOutcome::Ignored;
        }
        let field = self.focused_field;
        let (buf, cursor) = self.active_field_mut();
        buf.clear();
        *cursor = 0;
        self.note_field_edited(field);
        self.error = None;
        SpawnModalOutcome::Redraw
    }

    /// Insert pasted or typed single-line text at the active field's caret.
    pub fn insert_text(&mut self, text: &str) -> SpawnModalOutcome {
        if !self.open {
            return SpawnModalOutcome::Ignored;
        }
        let clean: String = text
            .chars()
            .filter(|c| !c.is_control() && *c != '\n' && *c != '\r')
            .collect();
        if clean.is_empty() {
            return SpawnModalOutcome::Ignored;
        }
        let field = self.focused_field;
        let (buf, cursor) = self.active_field_mut();
        let byte_idx = char_to_byte_idx(buf, *cursor);
        buf.insert_str(byte_idx, &clean);
        *cursor += clean.chars().count();
        self.note_field_edited(field);
        self.error = None;
        SpawnModalOutcome::Redraw
    }

    fn note_field_edited(&mut self, field: SpawnField) {
        match field {
            SpawnField::Cwd => self.cwd_user_edited = true,
            SpawnField::Namespace => self.namespace_user_edited = true,
            SpawnField::Model => self.model_user_edited = true,
            SpawnField::Name | SpawnField::Backend | SpawnField::Command => {}
        }
    }

    fn active_field_mut(&mut self) -> (&mut String, &mut usize) {
        match self.focused_field {
            SpawnField::Name => (&mut self.name, &mut self.name_cursor),
            SpawnField::Backend => (&mut self.custom_harness, &mut self.custom_harness_cursor),
            SpawnField::Model => (&mut self.model_input, &mut self.model_cursor),
            SpawnField::Cwd => (&mut self.cwd, &mut self.cwd_cursor),
            SpawnField::Namespace => (&mut self.namespace, &mut self.namespace_cursor),
            SpawnField::Command => (&mut self.command, &mut self.command_cursor),
        }
    }

    fn visible_field_order(&self) -> Vec<SpawnField> {
        match self.mode {
            SpawnMode::Agent => {
                let mut order = Vec::with_capacity(4);
                order.push(SpawnField::Name);
                if self.custom_harness_active && !self.auto_pick_active {
                    order.push(SpawnField::Backend);
                }
                if !self.auto_pick_active {
                    order.push(SpawnField::Model);
                }
                order.push(SpawnField::Cwd);
                order
            }
            SpawnMode::Shell => {
                vec![SpawnField::Namespace, SpawnField::Cwd, SpawnField::Command]
            }
        }
    }

    fn cycle_field(&mut self, backward: bool) {
        let order = self.visible_field_order();
        let pos = order
            .iter()
            .position(|&f| f == self.focused_field)
            .unwrap_or(0);
        let next = if backward {
            (pos + order.len() - 1) % order.len()
        } else {
            (pos + 1) % order.len()
        };
        self.focused_field = order[next];
    }

    /// Process a key press while the modal is open.
    pub fn handle_key_event(
        &mut self,
        code: Option<KeyCode>,
        text: Option<&str>,
        mods: Modifiers,
    ) -> SpawnModalOutcome {
        if !self.open {
            return SpawnModalOutcome::Ignored;
        }
        match code {
            Some(KeyCode::Escape) => {
                self.close();
                return SpawnModalOutcome::Closed;
            }
            Some(KeyCode::Tab) => {
                self.cycle_field(mods.shift);
                return SpawnModalOutcome::Redraw;
            }
            Some(KeyCode::Enter | KeyCode::NumpadEnter) => {
                return self.submit();
            }
            Some(KeyCode::ArrowLeft) => {
                let (_, cursor) = self.active_field_mut();
                *cursor = cursor.saturating_sub(1);
                return SpawnModalOutcome::Redraw;
            }
            Some(KeyCode::ArrowRight) => {
                let (buf, cursor) = self.active_field_mut();
                let len = buf.chars().count();
                if *cursor < len {
                    *cursor += 1;
                }
                return SpawnModalOutcome::Redraw;
            }
            Some(KeyCode::Home) => {
                let (_, cursor) = self.active_field_mut();
                *cursor = 0;
                return SpawnModalOutcome::Redraw;
            }
            Some(KeyCode::End) => {
                let (buf, cursor) = self.active_field_mut();
                *cursor = buf.chars().count();
                return SpawnModalOutcome::Redraw;
            }
            Some(KeyCode::Backspace) => {
                let field = self.focused_field;
                let (buf, cursor) = self.active_field_mut();
                if *cursor > 0 {
                    let end = char_to_byte_idx(buf, *cursor);
                    let start = char_to_byte_idx(buf, *cursor - 1);
                    buf.drain(start..end);
                    *cursor -= 1;
                    self.note_field_edited(field);
                    self.error = None;
                }
                return SpawnModalOutcome::Redraw;
            }
            Some(KeyCode::Delete) => {
                let field = self.focused_field;
                let (buf, cursor) = self.active_field_mut();
                let len = buf.chars().count();
                if *cursor < len {
                    let start = char_to_byte_idx(buf, *cursor);
                    let end = char_to_byte_idx(buf, *cursor + 1);
                    buf.drain(start..end);
                    self.note_field_edited(field);
                    self.error = None;
                }
                return SpawnModalOutcome::Redraw;
            }
            _ => {}
        }

        if !mods.ctrl && !mods.alt && !mods.super_key {
            if let Some(txt) = text {
                let out = self.insert_text(txt);
                if out != SpawnModalOutcome::Ignored {
                    return out;
                }
            }
        }
        SpawnModalOutcome::Redraw
    }

    /// Hover cursor icon for pointer `pt` inside the modal.
    #[must_use]
    pub fn hover_cursor(&self, pt: Vec2) -> CursorIcon {
        let Some(dl) = self.last_draw.as_ref() else {
            return CursorIcon::Default;
        };
        match dl.hit_test(pt.x, pt.y) {
            Some(id) if id.starts_with("spawn:field:") => CursorIcon::Text,
            Some("spawn:backdrop" | "spawn:card") | None => CursorIcon::Default,
            Some(_) => CursorIcon::Pointer,
        }
    }

    /// Process a mouse button press while the modal is open.
    pub fn handle_mouse_press(
        &mut self,
        pt: Vec2,
        btn: MouseButton,
        roster: &RosterSnapshot,
    ) -> SpawnModalOutcome {
        if !self.open {
            return SpawnModalOutcome::Ignored;
        }
        if btn != MouseButton::Left {
            return SpawnModalOutcome::Redraw;
        }
        let Some(hit_id) = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x, pt.y))
            .map(str::to_owned)
        else {
            return SpawnModalOutcome::Redraw;
        };
        self.apply_hit_id(&hit_id, roster)
    }

    /// Execute one deterministic `spawn:*` hit ID (exposed for unit tests and pointer clicks).
    pub fn apply_hit_id(&mut self, hit_id: &str, roster: &RosterSnapshot) -> SpawnModalOutcome {
        if !self.open {
            return SpawnModalOutcome::Ignored;
        }
        match hit_id {
            "spawn:backdrop" | "spawn:close" => {
                self.close();
                return SpawnModalOutcome::Closed;
            }
            "spawn:card" => return SpawnModalOutcome::Redraw,
            "spawn:mode:agent" => {
                if self.mode != SpawnMode::Agent {
                    self.mode = SpawnMode::Agent;
                    self.focused_field = SpawnField::Name;
                    self.error = None;
                    self.apply_host_defaults();
                }
                return SpawnModalOutcome::Redraw;
            }
            "spawn:mode:shell" => {
                if self.mode != SpawnMode::Shell {
                    self.mode = SpawnMode::Shell;
                    self.focused_field = SpawnField::Namespace;
                    self.error = None;
                    self.apply_host_defaults();
                }
                return SpawnModalOutcome::Redraw;
            }
            "spawn:field:name" => {
                self.focused_field = SpawnField::Name;
                self.name_cursor = self.name.chars().count();
                return SpawnModalOutcome::Redraw;
            }
            "spawn:field:backend" => {
                self.focused_field = SpawnField::Backend;
                self.custom_harness_cursor = self.custom_harness.chars().count();
                return SpawnModalOutcome::Redraw;
            }
            "spawn:field:model" => {
                self.focused_field = SpawnField::Model;
                self.model_cursor = self.model_input.chars().count();
                return SpawnModalOutcome::Redraw;
            }
            "spawn:field:cwd" => {
                self.focused_field = SpawnField::Cwd;
                self.cwd_cursor = self.cwd.chars().count();
                return SpawnModalOutcome::Redraw;
            }
            "spawn:field:ns" => {
                self.focused_field = SpawnField::Namespace;
                self.namespace_cursor = self.namespace.chars().count();
                return SpawnModalOutcome::Redraw;
            }
            "spawn:field:cmd" => {
                self.focused_field = SpawnField::Command;
                self.command_cursor = self.command.chars().count();
                return SpawnModalOutcome::Redraw;
            }
            "spawn:harness:custom" => {
                self.custom_harness_active = true;
                self.auto_pick_active = false;
                self.selected_harness = None;
                self.focused_field = SpawnField::Backend;
                self.custom_harness_cursor = self.custom_harness.chars().count();
                self.models = self.current_models(roster);
                self.error = None;
                return SpawnModalOutcome::Redraw;
            }
            "spawn:harness:auto" => {
                self.auto_pick_active = true;
                self.custom_harness_active = false;
                if self.selected_pick.is_none() {
                    self.selected_pick = Some("feature".to_owned());
                }
                if matches!(self.focused_field, SpawnField::Backend | SpawnField::Model) {
                    self.focused_field = SpawnField::Name;
                }
                self.error = None;
                return SpawnModalOutcome::Redraw;
            }
            "spawn:toggle_trust" => {
                if self.selected_host_is_local() {
                    self.trust_workspace = !self.trust_workspace;
                    self.error = None;
                }
                return SpawnModalOutcome::Redraw;
            }
            "spawn:toggle_skip_perms" => {
                if self.selected_host_is_local() {
                    self.skip_permissions = !self.skip_permissions;
                    self.error = None;
                }
                return SpawnModalOutcome::Redraw;
            }
            "spawn:refresh_roster" => {
                self.error = None;
                return SpawnModalOutcome::RefreshRoster;
            }
            "spawn:submit" => {
                return self.submit();
            }
            _ => {}
        }

        if let Some(rest) = hit_id.strip_prefix("spawn:host:") {
            if let Ok(idx) = rest.parse::<usize>() {
                if idx < self.hosts.len() && idx != self.selected_host {
                    self.selected_host = idx;
                    self.error = None;
                    self.apply_host_defaults();
                    self.refresh_roster_for_selected_host(
                        roster,
                        self.roster_loading,
                        self.roster_error.clone(),
                    );
                }
            }
            return SpawnModalOutcome::Redraw;
        }
        if let Some(rest) = hit_id.strip_prefix("spawn:harness:") {
            if let Ok(idx) = rest.parse::<usize>() {
                if idx < self.harnesses.len() {
                    self.selected_harness = Some(idx);
                    self.custom_harness_active = false;
                    self.auto_pick_active = false;
                    if self.focused_field == SpawnField::Backend {
                        self.focused_field = SpawnField::Name;
                    }
                    self.models = self.current_models(roster);
                    self.model_user_edited = false;
                    self.select_default_model_for_active_harness();
                    self.error = None;
                }
            }
            return SpawnModalOutcome::Redraw;
        }
        if let Some(kind) = hit_id.strip_prefix("spawn:pick:") {
            if !kind.is_empty() {
                self.auto_pick_active = true;
                self.custom_harness_active = false;
                self.selected_pick = Some(kind.to_owned());
                if matches!(self.focused_field, SpawnField::Backend | SpawnField::Model) {
                    self.focused_field = SpawnField::Name;
                }
                self.error = None;
            }
            return SpawnModalOutcome::Redraw;
        }
        if let Some(rest) = hit_id.strip_prefix("spawn:model:") {
            if let Ok(idx) = rest.parse::<usize>() {
                let models = self.current_models(roster);
                if let Some(choice) = models.get(idx).cloned() {
                    self.models = models;
                    self.auto_pick_active = false;
                    self.model_input = choice.model;
                    self.model_cursor = self.model_input.chars().count();
                    self.model_user_edited = true;
                    self.selected_effort = choice.default_effort;
                    self.error = None;
                }
            }
            return SpawnModalOutcome::Redraw;
        }
        if let Some(level) = hit_id.strip_prefix("spawn:effort:") {
            let trimmed = level.trim();
            if trimmed.eq_ignore_ascii_case("default") {
                self.selected_effort = None;
                self.model_user_edited = true;
                self.error = None;
            } else if DEFAULT_EFFORT_LEVELS
                .iter()
                .any(|l| l.eq_ignore_ascii_case(trimmed))
            {
                self.selected_effort = Some(trimmed.to_ascii_lowercase());
                self.model_user_edited = true;
                self.error = None;
            }
            return SpawnModalOutcome::Redraw;
        }
        if let Some(rest) = hit_id.strip_prefix("spawn:cwd_chip:") {
            if let Ok(idx) = rest.parse::<usize>() {
                let chips = self.cwd_chips_for_current();
                if let Some(chip) = chips.get(idx) {
                    self.cwd = chip.clone();
                    self.cwd_cursor = self.cwd.chars().count();
                    self.cwd_user_edited = true;
                    self.focused_field = SpawnField::Cwd;
                    self.error = None;
                }
            }
            return SpawnModalOutcome::Redraw;
        }
        if let Some(rest) = hit_id.strip_prefix("spawn:ns_chip:") {
            if let Ok(idx) = rest.parse::<usize>() {
                let chips = self.namespace_chips_for_selected_host();
                if let Some(chip) = chips.get(idx) {
                    self.namespace = chip.clone();
                    self.namespace_cursor = self.namespace.chars().count();
                    self.namespace_user_edited = true;
                    self.focused_field = SpawnField::Namespace;
                    self.error = None;
                }
            }
            return SpawnModalOutcome::Redraw;
        }
        SpawnModalOutcome::Redraw
    }

    fn record_submitted_choice(
        &mut self,
        harness: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        let harness = harness.trim();
        if harness.is_empty() {
            return;
        }
        let model_str = model.map(str::trim).unwrap_or("");
        if !model_str.is_empty() {
            record_recent_spawn_model(&mut self.recent_models, harness, model_str);
        }
        self.last_choice = Some(SavedSpawnChoice {
            harness: harness.to_owned(),
            model: model_str.to_owned(),
            effort: effort
                .map(str::trim)
                .filter(|e| !e.is_empty() && !e.eq_ignore_ascii_case("default"))
                .map(str::to_ascii_lowercase),
        });
    }

    fn submit(&mut self) -> SpawnModalOutcome {
        let Some(host_info) = self.selected_host_info().cloned() else {
            self.error = Some("No host selected".to_owned());
            return SpawnModalOutcome::Redraw;
        };

        match self.mode {
            SpawnMode::Agent => {
                if !host_info.is_local && !host_info.up {
                    self.error = Some(format!("Host '{}' is offline", host_info.name));
                    return SpawnModalOutcome::Redraw;
                }
                let raw_name = if self.name.trim().is_empty() {
                    self.name_placeholder.clone()
                } else {
                    self.name.trim().to_owned()
                };
                let selection = if self.auto_pick_active {
                    let kind = self
                        .selected_pick
                        .clone()
                        .unwrap_or_else(|| "feature".to_owned());
                    AgentModelSelection::Pick(kind)
                } else {
                    let backend = if self.custom_harness_active {
                        let b = self.custom_harness.trim().to_owned();
                        if b.is_empty() {
                            self.error = Some(
                                "Enter a harness/backend name (e.g. claude, agy, codex)".to_owned(),
                            );
                            return SpawnModalOutcome::Redraw;
                        }
                        b
                    } else {
                        self.selected_harness
                            .and_then(|idx| self.harnesses.get(idx))
                            .map(|h| h.backend.clone())
                            .unwrap_or_else(|| "claude".to_owned())
                    };
                    let model = {
                        let t = self.model_input.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    };
                    let effort = self
                        .selected_effort
                        .as_deref()
                        .map(str::trim)
                        .filter(|e| !e.is_empty() && !e.eq_ignore_ascii_case("default"))
                        .map(str::to_owned);
                    AgentModelSelection::Explicit {
                        backend,
                        model,
                        effort,
                    }
                };
                let cwd = {
                    let t = self.cwd.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                };
                let req = AgentSpawnRequest {
                    name: raw_name,
                    host: Some(host_info.name),
                    is_local: host_info.is_local,
                    selection: selection.clone(),
                    cwd,
                    trust_workspace: host_info.is_local && self.trust_workspace,
                    skip_permissions: host_info.is_local && self.skip_permissions,
                };
                match build_agent_spawn_cmd(&req) {
                    Ok(built) => {
                        if let AgentModelSelection::Explicit {
                            backend,
                            model,
                            effort,
                        } = &selection
                        {
                            self.record_submitted_choice(
                                backend,
                                model.as_deref(),
                                effort.as_deref(),
                            );
                        }
                        self.close();
                        SpawnModalOutcome::SubmitAgent(built)
                    }
                    Err(err) => {
                        self.error = Some(err);
                        SpawnModalOutcome::Redraw
                    }
                }
            }
            SpawnMode::Shell => {
                let ns = self.namespace.trim();
                let namespace = if ns.is_empty() {
                    if host_info.is_local {
                        self.local_default_ns.clone()
                    } else {
                        "default".to_owned()
                    }
                } else {
                    if ns.len() > 64
                        || ns.contains('/')
                        || ns.chars().any(|c| c.is_control() || c.is_whitespace())
                    {
                        self.error =
                            Some("Namespace must be 1..=64 chars without spaces or '/'".to_owned());
                        return SpawnModalOutcome::Redraw;
                    }
                    ns.to_owned()
                };
                let cwd = {
                    let t = self.cwd.trim();
                    if host_info.is_local {
                        if t.is_empty() {
                            None
                        } else {
                            match crate::fleet_spawn::validate_local_cwd(t) {
                                Ok(p) => Some(p.display().to_string()),
                                Err(err) => {
                                    self.error = Some(err);
                                    return SpawnModalOutcome::Redraw;
                                }
                            }
                        }
                    } else {
                        match crate::fleet_spawn::validate_remote_shell_cwd(t) {
                            Ok(opt) => opt,
                            Err(err) => {
                                self.error = Some(err);
                                return SpawnModalOutcome::Redraw;
                            }
                        }
                    }
                };
                let command = match split_shell_command(&self.command) {
                    Ok(argv) => argv,
                    Err(err) => {
                        self.error = Some(err);
                        return SpawnModalOutcome::Redraw;
                    }
                };
                self.close();
                SpawnModalOutcome::SubmitShell(ShellSpawnSubmit {
                    host: host_info.name,
                    is_local: host_info.is_local,
                    namespace,
                    cwd,
                    command,
                })
            }
        }
    }
}

impl Default for SpawnModalWindow {
    fn default() -> Self {
        Self::new()
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

/// Split an optional shell command string with basic single/double-quote support.
pub fn split_shell_command(raw: &str) -> Result<Option<Vec<String>>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in trimmed.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            has_token = true;
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escaped = true,
                _ => cur.push(ch),
            }
            has_token = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            c if c.is_whitespace() => {
                if has_token {
                    args.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            _ => {
                cur.push(ch);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return Err("unterminated quote in shell command".to_owned());
    }
    if escaped {
        return Err("trailing backslash in shell command".to_owned());
    }
    if has_token {
        args.push(cur);
    }
    Ok((!args.is_empty()).then_some(args))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_spawn::parse_roster_json;

    fn sample_hosts() -> Vec<FleetHostInfo> {
        vec![
            FleetHostInfo {
                name: "workstation".into(),
                is_local: true,
                up: true,
                termd_namespaces: vec!["default".into(), "agents".into()],
            },
            FleetHostInfo {
                name: "laptop".into(),
                is_local: false,
                up: true,
                termd_namespaces: vec!["agents".into(), "work".into()],
            },
            FleetHostInfo {
                name: "phone".into(),
                is_local: false,
                up: false,
                termd_namespaces: vec![],
            },
        ]
    }

    fn sample_roster() -> RosterSnapshot {
        parse_roster_json(
            r#"{
              "hosts": [
                {
                  "host": "workstation",
                  "entries": [
                    {"key":"claude/claude-opus-5-5","harness":"claude","model":"claude-opus-5-5","enabled":true,"available":true},
                    {"key":"claude/claude-sonnet-5-5","harness":"claude","model":"claude-sonnet-5-5","enabled":true,"available":true},
                    {"key":"agy/gemini-4-neon@high","harness":"agy","model":"gemini-4-neon","effort":"high","enabled":true,"available":true},
                    {"key":"agy/gemini-4-neon@xhigh","harness":"agy","model":"gemini-4-neon","effort":"xhigh","enabled":true,"available":true},
                    {"key":"agy/gemini-4-carbon@high","harness":"agy","model":"gemini-4-carbon","effort":"high","enabled":false,"available":false,"unavailable":"disabled"}
                  ]
                },
                {
                  "host": "laptop",
                  "entries": []
                }
              ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn harness_model_effort_and_both_local_toggles_work_end_to_end() {
        let dir = std::env::temp_dir();
        let roster = sample_roster();
        let mut modal = SpawnModalWindow::new();
        modal.open(
            SpawnMode::Agent,
            None,
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![dir.display().to_string()],
            "default".into(),
            "glyph-1".into(),
        );
        assert!(modal.is_open());
        assert_eq!(modal.selected_host_name(), Some("workstation"));

        let initial = modal.model(&roster);
        assert!(initial.trust_workspace);
        assert!(initial.skip_permissions);
        assert!(!initial.auto_pick_active);
        assert_eq!(initial.harnesses[0].backend, "claude");
        assert_eq!(initial.harnesses[1].backend, "agy");
        assert_eq!(initial.model_input, "claude-opus-5-5");

        // Typing into Name field + Tab cycles Name -> Model -> Cwd.
        modal.handle_key_event(None, Some("dev-worker"), Modifiers::default());
        assert_eq!(modal.active_text(), "dev-worker");
        modal.handle_key_event(Some(KeyCode::Tab), None, Modifiers::default());
        assert_eq!(modal.focused_field, SpawnField::Model);
        modal.handle_key_event(Some(KeyCode::Tab), None, Modifiers::default());
        assert_eq!(modal.focused_field, SpawnField::Cwd);
        assert_eq!(modal.active_text(), dir.display().to_string());

        // Switch harness to `agy` (index 1) -> deduplicated models, pre-fills `gemini-4-neon` + `high`.
        modal.apply_hit_id("spawn:harness:1", &roster);
        let agy_m = modal.model(&roster);
        assert_eq!(agy_m.selected_harness, Some(1));
        assert_eq!(agy_m.model_input, "gemini-4-neon");
        assert_eq!(agy_m.selected_effort.as_deref(), Some("high"));
        assert_eq!(agy_m.selected_model, Some(1));
        // Override effort to `xhigh` and submit locally -> includes BOTH `--trust-workspace` and `--skip-permissions`!
        modal.apply_hit_id("spawn:effort:xhigh", &roster);
        let SpawnModalOutcome::SubmitAgent(built) = modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("expected SubmitAgent");
        };
        assert_eq!(built.name, "dev-worker");
        assert!(built.is_local);
        assert!(built.argv.contains(&"--trust-workspace".to_owned()));
        assert!(built.argv.contains(&"--skip-permissions".to_owned()));
        assert!(built.argv.windows(2).any(|w| w == ["--backend", "agy"]));
        assert!(built
            .argv
            .windows(2)
            .any(|w| w == ["--model", "gemini-4-neon"]));
        assert!(built.argv.windows(2).any(|w| w == ["--effort", "xhigh"]));
        assert!(!modal.is_open());

        // Re-opening remembers last choice (`agy` / `gemini-4-neon` / `xhigh`), and toggling off
        // `--skip-permissions` omits only that flag while keeping `--trust-workspace`!
        modal.open(
            SpawnMode::Agent,
            None,
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![],
            "default".into(),
            "glyph-2".into(),
        );
        let reopened = modal.model(&roster);
        assert_eq!(reopened.selected_harness, Some(1));
        assert_eq!(reopened.model_input, "gemini-4-neon");
        assert_eq!(reopened.selected_effort.as_deref(), Some("xhigh"));
        modal.apply_hit_id("spawn:toggle_skip_perms", &roster);
        let SpawnModalOutcome::SubmitAgent(built_safe) =
            modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("expected SubmitAgent");
        };
        assert!(built_safe.argv.contains(&"--trust-workspace".to_owned()));
        assert!(!built_safe.argv.contains(&"--skip-permissions".to_owned()));
    }

    #[test]
    fn custom_model_and_custom_harness_submit_and_persist_in_recents() {
        let dir = std::env::temp_dir();
        let roster = sample_roster();
        let mut modal = SpawnModalWindow::new();

        // 1. Type a brand-new custom model `gemini-4-helium` under `agy`.
        modal.open(
            SpawnMode::Agent,
            None,
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![],
            "default".into(),
            "helium-1".into(),
        );
        modal.apply_hit_id("spawn:harness:1", &roster);
        modal.apply_hit_id("spawn:field:model", &roster);
        modal.clear_active_field();
        modal.insert_text("gemini-4-helium");
        modal.apply_hit_id("spawn:effort:max", &roster);
        let m = modal.model(&roster);
        assert_eq!(m.selected_model, None);
        assert_eq!(m.model_input, "gemini-4-helium");
        let SpawnModalOutcome::SubmitAgent(built) = modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("expected SubmitAgent");
        };
        assert!(built.argv.windows(2).any(|w| w == ["--backend", "agy"]));
        assert!(built
            .argv
            .windows(2)
            .any(|w| w == ["--model", "gemini-4-helium"]));
        assert!(built.argv.windows(2).any(|w| w == ["--effort", "max"]));
        assert_eq!(
            modal.recent_models().get("agy").map(Vec::as_slice),
            Some(&["gemini-4-helium".to_owned()][..])
        );

        // 2. Click `+ custom` harness, type `codex`, Tab to Model, type `gpt-5.4`, pick `high`, submit!
        modal.open(
            SpawnMode::Agent,
            None,
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![],
            "default".into(),
            "codex-1".into(),
        );
        modal.apply_hit_id("spawn:harness:custom", &roster);
        assert_eq!(modal.focused_field, SpawnField::Backend);
        modal.insert_text("codex");
        modal.handle_key_event(Some(KeyCode::Tab), None, Modifiers::default());
        assert_eq!(modal.focused_field, SpawnField::Model);
        modal.clear_active_field();
        modal.insert_text("gpt-5.4");
        modal.apply_hit_id("spawn:effort:high", &roster);
        let SpawnModalOutcome::SubmitAgent(codex_cmd) = modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("expected custom harness SubmitAgent");
        };
        assert!(codex_cmd
            .argv
            .windows(2)
            .any(|w| w == ["--backend", "codex"]));
        assert!(codex_cmd
            .argv
            .windows(2)
            .any(|w| w == ["--model", "gpt-5.4"]));
        assert!(codex_cmd.argv.windows(2).any(|w| w == ["--effort", "high"]));
        assert_eq!(
            modal.last_choice(),
            Some(&SavedSpawnChoice {
                harness: "codex".to_owned(),
                model: "gpt-5.4".to_owned(),
                effort: Some("high".to_owned()),
            })
        );

        // Re-opening now surfaces `codex` as a harness pill and `gpt-5.4` as a recent chip!
        modal.open(
            SpawnMode::Agent,
            None,
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![],
            "default".into(),
            "codex-2".into(),
        );
        let re = modal.model(&roster);
        assert!(re.harnesses.iter().any(|h| h.backend == "codex"));
        assert!(!re.custom_harness_active);
        assert_eq!(re.model_input, "gpt-5.4");
        assert!(re
            .models
            .iter()
            .any(|c| c.model == "gpt-5.4" && c.is_recent));
    }

    #[test]
    fn auto_pick_and_remote_omit_local_security_flags_and_reject_offline_host() {
        let dir = std::env::temp_dir();
        let roster = sample_roster();
        let mut modal = SpawnModalWindow::new();

        // Remote host `laptop` + Auto (--pick feature) omits both `--trust-workspace` and `--skip-permissions`.
        modal.open(
            SpawnMode::Agent,
            None,
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![],
            "default".into(),
            "glyph-2".into(),
        );
        modal.apply_hit_id("spawn:host:1", &roster);
        modal.apply_hit_id("spawn:harness:auto", &roster);
        assert!(modal.model(&roster).auto_pick_active);
        modal.apply_hit_id("spawn:pick:review", &roster);
        let SpawnModalOutcome::SubmitAgent(built) =
            modal.handle_key_event(Some(KeyCode::Enter), None, Modifiers::default())
        else {
            panic!("expected remote SubmitAgent");
        };
        assert_eq!(built.name, "glyph-2");
        assert!(!built.is_local);
        assert!(built.argv.windows(2).any(|w| w == ["--host", "laptop"]));
        assert!(built.argv.windows(2).any(|w| w == ["--pick", "review"]));
        assert!(built.argv.windows(2).any(|w| w == ["--cwd", "~"]));
        assert!(!built.argv.contains(&"--trust-workspace".to_owned()));
        assert!(!built.argv.contains(&"--skip-permissions".to_owned()));

        // Selecting offline host rejects cleanly with inline error and keeps modal open.
        modal.open(
            SpawnMode::Agent,
            Some("phone"),
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![],
            "default".into(),
            "glyph-3".into(),
        );
        let out = modal.apply_hit_id("spawn:submit", &roster);
        assert_eq!(out, SpawnModalOutcome::Redraw);
        assert!(modal.is_open());
        assert!(modal
            .model(&roster)
            .error
            .as_deref()
            .is_some_and(|e| e.contains("offline")));
    }

    #[test]
    fn disabled_roster_model_remains_clickable_and_spawnable() {
        let dir = std::env::temp_dir();
        let roster = sample_roster();
        let mut modal = SpawnModalWindow::new();
        modal.open(
            SpawnMode::Agent,
            None,
            sample_hosts(),
            &roster,
            false,
            None,
            dir.display().to_string(),
            vec![],
            "default".into(),
            "carbon-1".into(),
        );
        modal.apply_hit_id("spawn:harness:1", &roster);
        let m = modal.model(&roster);
        let carbon_idx = m
            .models
            .iter()
            .position(|c| c.model == "gemini-4-carbon")
            .expect("disabled model present");
        assert!(!m.models[carbon_idx].available);
        modal.apply_hit_id(&format!("spawn:model:{carbon_idx}"), &roster);
        let SpawnModalOutcome::SubmitAgent(built) = modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("disabled roster model must still be spawnable when explicitly selected");
        };
        assert!(built
            .argv
            .windows(2)
            .any(|w| w == ["--model", "gemini-4-carbon"]));
    }

    #[test]
    fn shell_mode_picks_remote_namespace_cwd_and_command() {
        let roster = sample_roster();
        let mut modal = SpawnModalWindow::new();
        modal.open(
            SpawnMode::Shell,
            Some("laptop"),
            sample_hosts(),
            &roster,
            false,
            None,
            "~/dev".into(),
            vec![],
            "default".into(),
            "agent-1".into(),
        );
        let m = modal.model(&roster);
        assert_eq!(m.namespace, "work");
        assert_eq!(m.cwd, "");
        assert!(m.cwd_chips.is_empty());

        modal.handle_key_event(Some(KeyCode::Tab), None, Modifiers::default());
        modal.handle_key_event(Some(KeyCode::Tab), None, Modifiers::default());
        modal.insert_text("bash -lc \"echo hi\"");
        let out = modal.apply_hit_id("spawn:submit", &roster);
        let SpawnModalOutcome::SubmitShell(shell) = out else {
            panic!("expected SubmitShell, got {out:?}");
        };
        assert_eq!(shell.host, "laptop");
        assert!(!shell.is_local);
        assert_eq!(shell.namespace, "work");
        assert_eq!(shell.cwd, None);
        assert_eq!(
            shell.command,
            Some(vec![
                "bash".to_owned(),
                "-lc".to_owned(),
                "echo hi".to_owned()
            ])
        );
    }

    #[test]
    fn remote_shell_cwd_handles_tilde_absolute_and_rejects_unexpandable_paths() {
        let roster = sample_roster();
        let mut modal = SpawnModalWindow::new();

        modal.open(
            SpawnMode::Agent,
            Some("laptop"),
            sample_hosts(),
            &roster,
            false,
            None,
            "/tmp".into(),
            vec!["/tmp".into()],
            "default".into(),
            "agent-1".into(),
        );
        let m_agent = modal.model(&roster);
        assert_eq!(m_agent.cwd, "~");
        assert_eq!(m_agent.cwd_chips, vec!["~"]);

        modal.apply_hit_id("spawn:mode:shell", &roster);
        let m_shell = modal.model(&roster);
        assert_eq!(m_shell.cwd, "");
        assert!(m_shell.cwd_chips.is_empty());

        modal.apply_hit_id("spawn:mode:agent", &roster);
        assert_eq!(modal.model(&roster).cwd, "~");
        assert_eq!(modal.model(&roster).cwd_chips, vec!["~"]);

        modal.apply_hit_id("spawn:mode:shell", &roster);
        modal.apply_hit_id("spawn:field:cwd", &roster);
        modal.insert_text("~");
        let SpawnModalOutcome::SubmitShell(shell_tilde) =
            modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("expected SubmitShell for bare ~");
        };
        assert_eq!(shell_tilde.cwd, None);

        modal.open(
            SpawnMode::Shell,
            Some("laptop"),
            sample_hosts(),
            &roster,
            false,
            None,
            "/tmp".into(),
            vec![],
            "default".into(),
            "agent-2".into(),
        );
        modal.apply_hit_id("spawn:field:cwd", &roster);
        modal.insert_text("/srv/work");
        let SpawnModalOutcome::SubmitShell(shell_abs) = modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("expected SubmitShell for /srv/work");
        };
        assert_eq!(shell_abs.cwd.as_deref(), Some("/srv/work"));

        for bad in ["~/sub", "~other", "rel/dir", "/srv/../etc"] {
            modal.open(
                SpawnMode::Shell,
                Some("laptop"),
                sample_hosts(),
                &roster,
                false,
                None,
                "/tmp".into(),
                vec![],
                "default".into(),
                "agent-3".into(),
            );
            modal.apply_hit_id("spawn:field:cwd", &roster);
            modal.insert_text(bad);
            let out = modal.apply_hit_id("spawn:submit", &roster);
            assert_eq!(
                out,
                SpawnModalOutcome::Redraw,
                "remote shell must reject {bad:?} inline"
            );
            assert!(modal.is_open(), "modal must stay open on rejected {bad:?}");
            let err = modal
                .model(&roster)
                .error
                .expect("inline error must be set");
            if bad != "/srv/../etc" {
                assert!(
                    err.contains("Remote shell cwd must be empty (home) or an absolute /path"),
                    "unexpected error for {bad:?}: {err}"
                );
            }
        }
    }

    #[test]
    fn local_shell_mode_expands_tilde_cwd_to_absolute_path() {
        let Some(home) = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_dir())
        else {
            return;
        };
        let roster = sample_roster();
        let mut modal = SpawnModalWindow::new();
        modal.open(
            SpawnMode::Shell,
            Some("workstation"),
            sample_hosts(),
            &roster,
            false,
            None,
            "~".into(),
            vec!["~".into()],
            "default".into(),
            "agent-1".into(),
        );
        let SpawnModalOutcome::SubmitShell(shell) = modal.apply_hit_id("spawn:submit", &roster)
        else {
            panic!("expected SubmitShell for local ~");
        };
        let expected = std::fs::canonicalize(&home).unwrap_or(home);
        let got = shell.cwd.expect("local ~ must resolve to an absolute path");
        assert_ne!(got, "~");
        assert!(
            std::path::Path::new(&got).is_absolute(),
            "expected absolute local shell cwd, got {got:?}"
        );
        assert_eq!(std::path::Path::new(&got), expected.as_path());
    }
}
