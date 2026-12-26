//! `glyph-wm` — pure-data, 3D-by-default window manager core.
//!
//! Zero GPU, zero OS windowing, zero sockets, zero terminal or agent assumptions.
//! Workspaces hold pluggable [`layout::LayoutEngine`]s (defaulting to clean-room niri
//! scrolling strips in [`strip::StripLayout`]), windows are 3D slabs with oriented clip boxes,
//! and HUD/bar chrome lives as first-class [`layer::LayerSurface`]s with exclusive zones.

pub mod actions;
pub mod geom;
pub mod ids;
pub mod layer;
pub mod layout;
pub mod output;
pub mod seat;
pub mod state;
pub mod store;
pub mod strip;
pub mod surface;
pub mod workspace;

pub use actions::{CameraProjection, WmAction, WmEffect};
pub use geom::{Bounds3D, ClipBox, Ray3D, Rect2D, Transform3D};
pub use ids::{ConfigureSerial, LayerSurfaceId, OutputId, SurfaceId, WindowId, WorkspaceId};
pub use layer::{KeyboardInteractivity, LayerAnchor, LayerSurface, LayerZ, PlacedLayer};
pub use layout::{
    Centering, Direction, FocusResult, GutterOrientation, LayoutEngine, LayoutHint, LayoutInput,
    LayoutMode, NavigationMode, PivotOutcome, PlacedWindow, Side, SplitGutter, SplitPlacement,
};
pub use output::Output;
pub use seat::{ChromePart, HitTarget, PointerHit, Seat};
pub use state::{WindowSpec, WmConfig, WmState};
pub use store::{
    OutputSnapshot, StoreError, WindowSnapshot, WmSnapshot, WorkspaceSnapshot, STORE_VERSION,
};
pub use strip::{
    Column, ColumnSplitGroup, ColumnWidth, Display, InsertPosition, Pane, PaneHeight, PlacedPane,
    SavedColumnWidth, StripLayout, MIN_SPLIT_COL_PX, MIN_STACK_ROW_PX, SPLIT_GUTTER_MIN_BAND_PX,
};
pub use surface::{SizeConstraints, Window, WindowConfigure, WindowStateFlags};
pub use workspace::{FullWidthRestore, FullscreenRestore, Workspace};
