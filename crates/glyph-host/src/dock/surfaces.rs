//! Open-surface enumeration and provider badge formatting for the Stage dock sidebar.

use std::collections::HashSet;

use glyph_ui::DockSurfaceEntry;
use glyph_wm::{OutputId, Window, WindowId, WmState};

use crate::providers::HostProvider;

/// Compact uppercase kind badge for a host surface provider.
#[must_use]
pub fn provider_kind_badge(provider: Option<&HostProvider>, app_id: &str) -> String {
    match provider {
        Some(HostProvider::Terminal(t)) => {
            if t.is_remote() {
                "RMT".to_owned()
            } else {
                "TERM".to_owned()
            }
        }
        Some(HostProvider::Scene3D(_)) => "REPO".to_owned(),
        Some(HostProvider::AgentChat(_)) => "CHAT".to_owned(),
        Some(HostProvider::Wayland(_)) => "APP".to_owned(),
        Some(HostProvider::ExternalRing(_)) => "RING".to_owned(),
        Some(HostProvider::RemoteStream(_)) => "STRM".to_owned(),
        Some(HostProvider::RemoteMedia(m)) => {
            if m.app_id() == "glyph.desk" {
                "DESK".to_owned()
            } else {
                "VID".to_owned()
            }
        }
        None => {
            let clean: String = app_id
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .take(4)
                .collect::<String>()
                .to_ascii_uppercase();
            if clean.is_empty() {
                "WIN".to_owned()
            } else {
                clean
            }
        }
    }
}

/// Enumerate every open window/surface hosted on `output_id` (across all workspaces, including
/// inactive tabs in tabbed columns and floating windows) in deterministic workspace order.
#[must_use]
pub fn collect_dock_surfaces<F>(
    wm: &WmState,
    output_id: OutputId,
    mut describe: F,
) -> Vec<DockSurfaceEntry>
where
    F: FnMut(&Window) -> (String, Option<(String, [f32; 4])>),
{
    let Some(out) = wm.outputs.get(&output_id) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut seen: HashSet<WindowId> = HashSet::new();

    for &ws_id in &out.workspaces {
        let Some(ws) = wm.workspaces.get(&ws_id) else {
            continue;
        };
        let on_active_workspace = ws_id == out.active_workspace;

        ws.layout.for_each_window(&mut |wid| {
            if !seen.insert(wid) {
                return;
            }
            let Some(win) = wm.windows.get(&wid) else {
                return;
            };
            let (kind_badge, status_badge) = describe(win);
            entries.push(DockSurfaceEntry {
                window_id: wid.0,
                workspace_id: ws_id.0,
                workspace_name: ws.name.clone(),
                on_active_workspace,
                title: win.title.clone(),
                kind_badge,
                focused: win.flags.focused,
                urgent: win.flags.urgent,
                floating: false,
                inactive_tab: !win.visible,
                status_badge,
                kill_armed_progress: 0.0,
                reveal: None,
            });
        });

        for &wid in &ws.floating {
            if !seen.insert(wid) {
                continue;
            }
            let Some(win) = wm.windows.get(&wid) else {
                continue;
            };
            let (kind_badge, status_badge) = describe(win);
            entries.push(DockSurfaceEntry {
                window_id: wid.0,
                workspace_id: ws_id.0,
                workspace_name: ws.name.clone(),
                on_active_workspace,
                title: win.title.clone(),
                kind_badge,
                focused: win.flags.focused,
                urgent: win.flags.urgent,
                floating: true,
                inactive_tab: false,
                status_badge,
                kill_armed_progress: 0.0,
                reveal: None,
            });
        }
    }

    entries
}
