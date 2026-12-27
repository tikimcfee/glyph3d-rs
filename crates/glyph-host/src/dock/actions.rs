//! Dock sidebar action enum, hit-box parsing, context-menu targeting, and resize-edge geometry.

use glam::Vec2;
use glyph_ui::{DockSide, DockTab, DOCK_RESIZE_EDGE_PX};
use glyph_wm::{Rect2D, WindowId, WmAction};

use crate::context_menu::MenuTarget;
use crate::input::{parse_hud_hit_action, HostKeyCommand};

/// High-level action emitted by [`DockController`](super::DockController) in response to pointer
/// clicks/drags.
#[derive(Clone, Debug, PartialEq)]
pub enum DockAction {
    Wm(WmAction),
    /// Direct host command forwarded straight to `StageApp::dispatch_host_key_command`.
    Host(HostKeyCommand),
    FocusSurface(WindowId),
    CloseSurface(WindowId),
    AttachHidden(String),
    KillHidden(String),
    /// Fold or unfold a group in the list.
    FoldGroup(String),
    /// Fold or unfold a machine section in the list (`dock:machine:<host>`).
    ToggleMachine(String),
    /// Open the Spawn Modal pre-targeted to `<host>` (`dock:spawn_host:<host>`).
    SpawnOnHost(String),
    /// Toggle visibility of hidden (unmounted/background) terminal rows (`dock:toggle_hidden_terminals`).
    ToggleHiddenTerminals,
    /// Cycle the `GROUPS` tree sort mode (`Host -> Active -> Name`, `dock:cycle_group_sort`).
    CycleGroupSort,
    /// Cycle the dock row style (`Cards -> 2-line -> Adapt -> Compact -> Classic`,
    /// `dock:cycle_row_style`).
    CycleRowStyle,
    /// Two-step stop of a whole group.
    StopGroup(String),
    ToggleCollapse,
    FlipSide,
    SetSide(DockSide),
    SetWidth(f32),
    ToggleMinimap,
    /// Switch active sidebar tab (`Workspace` or `Apps`).
    SetTab(DockTab),
    /// Toggle Pause/Resume (`enabled`) on a loaded resident live program.
    ToggleLiveApp(String),
    /// Toggle Keep/Drop persistence on a loaded resident live program (`live/<name>.rs`).
    ToggleKeepLiveApp(String),
    /// Unload a resident live program with immediate teardown.
    UnloadLiveApp(String),
    /// A right-click on a window or terminal row: the context menu for it.
    ContextMenu(MenuTarget),
}

/// Test whether `screen_px` lies on the expanded dock's inner resize edge.
#[must_use]
pub fn is_on_dock_resize_edge(side: DockSide, dock_rect: Rect2D, screen_px: Vec2) -> bool {
    if !dock_rect.contains(screen_px) || dock_rect.width <= 0.0 || dock_rect.height <= 0.0 {
        return false;
    }
    let edge_w = DOCK_RESIZE_EDGE_PX.min(dock_rect.width * 0.25);
    match side {
        DockSide::Left => screen_px.x >= dock_rect.right() - edge_w,
        DockSide::Right => screen_px.x <= dock_rect.x + edge_w,
    }
}

/// Parse a dock hit-box id emitted by `glyph_ui::build_dock_sidebar` / `build_dock_collapsed_tab`.
#[must_use]
pub fn parse_dock_hit_action(hit_id: &str) -> Option<DockAction> {
    match hit_id {
        "dock:toggle_collapse" => return Some(DockAction::ToggleCollapse),
        "dock:flip_side" => return Some(DockAction::FlipSide),
        "dock:toggle_fit_all" => return Some(DockAction::Wm(WmAction::ToggleFitAllOverview)),
        "dock:toggle_minimap" => return Some(DockAction::ToggleMinimap),
        "dock:toggle_settings" => return Some(DockAction::Host(HostKeyCommand::ToggleSettings)),
        "dock:toggle_hidden_terminals" => return Some(DockAction::ToggleHiddenTerminals),
        "dock:cycle_group_sort" => return Some(DockAction::CycleGroupSort),
        "dock:cycle_row_style" => return Some(DockAction::CycleRowStyle),
        "dock:spawn_terminal" => return Some(DockAction::Host(HostKeyCommand::SpawnTerminal)),
        "dock:spawn_agent" => {
            return Some(DockAction::Host(HostKeyCommand::OpenSpawnModal {
                mode: Some(glyph_ui::SpawnMode::Agent),
                host: None,
            }))
        }
        "dock:spawn_repo" => return Some(DockAction::Host(HostKeyCommand::SpawnRepoScene)),
        "dock:toggle_palette" => return Some(DockAction::Host(HostKeyCommand::TogglePalette)),
        "dock:tab:workspace" => return Some(DockAction::SetTab(DockTab::Workspace)),
        "dock:tab:apps" => return Some(DockAction::SetTab(DockTab::Apps)),
        _ => {}
    }
    if let Some(rest) = hit_id.strip_prefix("dock:machine:") {
        return (!rest.is_empty()).then(|| DockAction::ToggleMachine(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:spawn_host:") {
        return (!rest.is_empty()).then(|| DockAction::SpawnOnHost(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:stream_desk:") {
        return (!rest.is_empty()).then(|| {
            DockAction::Host(HostKeyCommand::ConnectRemoteStream(format!(
                "desk://{rest}"
            )))
        });
    }
    if let Some(rest) = hit_id.strip_prefix("dock:stream_virtual:") {
        return (!rest.is_empty()).then(|| {
            DockAction::Host(HostKeyCommand::ConnectRemoteStream(format!(
                "desk://{rest}/virtual"
            )))
        });
    }
    if let Some(rest) = hit_id.strip_prefix("dock:app:toggle:") {
        return (!rest.is_empty()).then(|| DockAction::ToggleLiveApp(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:app:keep:") {
        return (!rest.is_empty()).then(|| DockAction::ToggleKeepLiveApp(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:app:unload:") {
        return (!rest.is_empty()).then(|| DockAction::UnloadLiveApp(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:win:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(DockAction::FocusSurface(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:close:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(DockAction::CloseSurface(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:attach:") {
        if !rest.is_empty() {
            return Some(DockAction::AttachHidden(rest.to_owned()));
        }
        return None;
    }
    if let Some(rest) = hit_id.strip_prefix("dock:group:") {
        return (!rest.is_empty()).then(|| DockAction::FoldGroup(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:spawn_group:") {
        return (!rest.is_empty())
            .then(|| DockAction::Host(HostKeyCommand::SpawnInGroup(rest.to_owned())));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:stop_group:") {
        return (!rest.is_empty()).then(|| DockAction::StopGroup(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:kill_hidden:") {
        if !rest.is_empty() {
            return Some(DockAction::KillHidden(rest.to_owned()));
        }
        return None;
    }
    parse_hud_hit_action(hit_id).map(DockAction::Wm)
}

/// What a right-click on dock hit id `hit_id` opens the context menu on: a terminal row of the
/// group list (`dock:attach:<group>/<id>`, with or without a window, or its kill button) or a
/// row of the window list (`dock:win:<id>`, or its close button).
pub(super) fn context_menu_target(hit_id: &str) -> Option<MenuTarget> {
    match parse_dock_hit_action(hit_id)? {
        DockAction::AttachHidden(key) | DockAction::KillHidden(key) => {
            Some(MenuTarget::DockTerminal(key))
        }
        DockAction::FocusSurface(win) | DockAction::CloseSurface(win) => {
            Some(MenuTarget::DockWindow(win))
        }
        _ => None,
    }
}
