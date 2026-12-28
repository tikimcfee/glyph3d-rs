//! Clean v1 serializable snapshot & persistence schema for `glyph-wm`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::actions::CameraProjection;
use crate::geom::Rect2D;
use crate::ids::{OutputId, SurfaceId, WindowId, WorkspaceId};
use crate::layout::LayoutMode;

pub const STORE_VERSION: u32 = 1;

/// Serializable summary of one window for persistence and `ControlPort` inspection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowSnapshot {
    pub id: WindowId,
    pub surface: SurfaceId,
    pub workspace: WorkspaceId,
    pub title: String,
    pub app_id: String,
    pub local_rect: Rect2D,
    pub depth: f32,
    pub focused: bool,
    pub fullscreen: bool,
    pub floating: bool,
    /// Whether a floating window is parked on its owning workspace (`true`) or rides along as a
    /// visitor (`false`, default for legacy snapshots).
    #[serde(default)]
    pub float_pinned: bool,
    pub urgent: bool,
    /// Original anchor window for a popped-out or companion Z-stack layer (default `None` for
    /// legacy snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_stack_home: Option<WindowId>,
}

/// Serializable summary of one workspace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub id: WorkspaceId,
    pub name: String,
    pub output: OutputId,
    pub layout_mode: LayoutMode,
    pub view_offset: f32,
    pub fullscreen_window: Option<WindowId>,
    pub windows: Vec<WindowId>,
    pub floating: Vec<WindowId>,
    pub tags: BTreeMap<String, String>,
    /// Whether the user named it (named workspaces survive empty).
    #[serde(default)]
    pub named: bool,
    /// 0-based vertical row index in its output's 2D growing grid (absent in legacy v1 snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_row: Option<usize>,
    /// 0-based horizontal column index in its output's 2D growing grid (absent in legacy v1 snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_col: Option<usize>,
    /// The layout engine's own structure ([`crate::layout::LayoutEngine::save_state`]): for a
    /// strip, its columns, widths, heights, tabs and presets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_state: Option<serde_json::Value>,
}

/// Serializable summary of one display output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputSnapshot {
    pub id: OutputId,
    pub name: String,
    pub logical_size: (f32, f32),
    pub scale_factor: f32,
    pub active_workspace: WorkspaceId,
    pub workspaces: Vec<WorkspaceId>,
    pub overview: bool,
    pub working_area: Rect2D,
}

/// Complete v1 snapshot of [`crate::state::WmState`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WmSnapshot {
    pub version: u32,
    pub projection: CameraProjection,
    pub focused_window: Option<WindowId>,
    pub outputs: Vec<OutputSnapshot>,
    pub workspaces: Vec<WorkspaceSnapshot>,
    pub windows: Vec<WindowSnapshot>,
}

/// Why a v1 store document could not be read or written.
#[derive(Debug)]
pub enum StoreError {
    /// Not JSON, or not shaped like a [`WmSnapshot`].
    Json(serde_json::Error),
    /// A store of another schema version.
    Version { found: u32 },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(e) => write!(f, "wm store: {e}"),
            Self::Version { found } => write!(
                f,
                "wm store: version {found} is not the supported version {STORE_VERSION}"
            ),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(e) => Some(e),
            Self::Version { .. } => None,
        }
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

impl WmSnapshot {
    /// The snapshot as compact v1 JSON.
    pub fn to_json(&self) -> Result<String, StoreError> {
        Ok(serde_json::to_string(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl WmSnapshot {
        /// The snapshot as indented v1 JSON (for files people read).
        pub(crate) fn to_json_pretty(&self) -> Result<String, StoreError> {
            Ok(serde_json::to_string_pretty(self)?)
        }

        /// Read a v1 JSON store, refusing any other version before trusting the rest of its shape.
        pub(crate) fn from_json(text: &str) -> Result<Self, StoreError> {
            #[derive(Deserialize)]
            struct VersionOnly {
                version: u32,
            }
            let probe: VersionOnly = serde_json::from_str(text)?;
            if probe.version != STORE_VERSION {
                return Err(StoreError::Version {
                    found: probe.version,
                });
            }
            Ok(serde_json::from_str(text)?)
        }
    }

    fn sample() -> WmSnapshot {
        let mut tags = BTreeMap::new();
        tags.insert("host".to_owned(), "a".to_owned());
        WmSnapshot {
            version: STORE_VERSION,
            projection: CameraProjection::Perspective,
            focused_window: Some(WindowId(7)),
            outputs: vec![OutputSnapshot {
                id: OutputId(1),
                name: "main".to_owned(),
                logical_size: (1280.0, 800.0),
                scale_factor: 2.0,
                active_workspace: WorkspaceId(2),
                workspaces: vec![WorkspaceId(2)],
                overview: false,
                working_area: Rect2D::new(0.0, 24.0, 1280.0, 776.0),
            }],
            workspaces: vec![WorkspaceSnapshot {
                id: WorkspaceId(2),
                name: "code".to_owned(),
                output: OutputId(1),
                layout_mode: LayoutMode::Strip,
                view_offset: 12.5,
                fullscreen_window: None,
                windows: vec![WindowId(7)],
                floating: vec![],
                tags,
                named: true,
                grid_row: Some(0),
                grid_col: Some(0),
                layout_state: Some(serde_json::json!({"columns": []})),
            }],
            windows: vec![WindowSnapshot {
                id: WindowId(7),
                surface: SurfaceId(70),
                workspace: WorkspaceId(2),
                title: "shell".to_owned(),
                app_id: "term".to_owned(),
                local_rect: Rect2D::new(8.0, 8.0, 600.0, 760.0),
                depth: 0.0,
                focused: true,
                fullscreen: false,
                floating: false,
                float_pinned: false,
                urgent: false,
                z_stack_home: None,
            }],
        }
    }

    #[test]
    fn a_snapshot_round_trips_through_v1_json() {
        let snap = sample();
        assert_eq!(
            WmSnapshot::from_json(&snap.to_json().unwrap()).unwrap(),
            snap
        );
        assert_eq!(
            WmSnapshot::from_json(&snap.to_json_pretty().unwrap()).unwrap(),
            snap
        );
    }

    #[test]
    fn another_version_is_refused_by_name() {
        let mut v = serde_json::to_value(sample()).unwrap();
        v["version"] = serde_json::json!(2);
        let err = WmSnapshot::from_json(&v.to_string()).unwrap_err();
        assert!(matches!(err, StoreError::Version { found: 2 }), "{err}");
        assert!(matches!(
            WmSnapshot::from_json("{not json"),
            Err(StoreError::Json(_))
        ));
    }

    #[test]
    fn fields_added_after_v1_default_when_absent() {
        let mut v = serde_json::to_value(sample()).unwrap();
        let ws = v["workspaces"][0].as_object_mut().unwrap();
        ws.remove("named");
        ws.remove("grid_row");
        ws.remove("grid_col");
        ws.remove("layout_state");
        v["windows"][0]
            .as_object_mut()
            .unwrap()
            .remove("float_pinned");
        let back = WmSnapshot::from_json(&v.to_string()).unwrap();
        assert!(!back.workspaces[0].named);
        assert!(back.workspaces[0].grid_row.is_none());
        assert!(back.workspaces[0].grid_col.is_none());
        assert!(back.workspaces[0].layout_state.is_none());
        assert!(!back.windows[0].float_pinned);
    }
}
