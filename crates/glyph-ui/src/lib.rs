//! `glyph-ui` — native zero-`egui` GPU UI toolkit for `glyph3d-rs`.
//!
//! Emits pure GPU-ready [`draw::UiDrawList`] primitives (SDF shapes + Slug text + hit boxes)
//! used by both screen-space HUD layer surfaces and in-world window chrome/panels.

pub mod chrome;
pub mod context_menu;
pub mod display_width;
pub mod dock;
pub mod draw;
pub mod guide;
pub mod layout;
pub mod links;
pub mod markdown;
pub mod plugin_wire;
pub mod settings;
pub mod spawn_modal;
pub mod template;
pub mod theme;

pub use chrome::{
    build_empty_viewport_cue, build_minimap, build_palette, build_perf_hud, build_status_bar,
    build_status_bar_ext, build_title_bar, build_window_frame, palette_height_for_rows,
    EmptyViewportCueModel, MinimapModel, MinimapWindow, MinimapWorkspace, PaletteModel,
    PerfHudModel, StatusBarModel, TitleBarModel, EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID,
    EMPTY_VIEWPORT_SPAWN_HIT_ID,
};
pub use context_menu::{
    build_context_menu, context_menu_rect, context_menu_size, parse_context_menu_hit,
    ContextMenuItem, ContextMenuModel,
};
pub use display_width::{
    display_width, grapheme_clusters, truncate_to_cols, truncate_with_ellipsis, GraphemeClusters,
};
pub use dock::{
    build_dock_collapsed_tab, build_dock_sidebar, build_dock_sidebar_with_capacities,
    build_dock_sidebar_with_capacity, clamp_surface_scroll, DockHiddenTerminalEntry,
    DockListCapacities, DockLiveAppEntry, DockLiveSummary, DockSide, DockSidebarModel,
    DockSurfaceEntry, DockTab, DOCK_COLLAPSED_TAB_SIZE, DOCK_RESIZE_EDGE_PX,
};
pub use draw::{UiDrawList, UiHitBox, UiRect, UiText};
pub use guide::{
    build_guide, clean_inline_markdown, guide_content_width_px, guide_content_width_px_for,
    guide_link_at, guide_rendered_links, guide_visible_lines, layout_document,
    layout_guide_section, layout_markdown_snippet, layout_plain_text, parse_guide_link_hit,
    parse_guide_markdown, parse_inline_spans, slugify_heading, wrap_chars, wrap_text_with_links,
    DocumentMode, GuideBlock, GuideDisplayLine, GuideLineKind, GuideModel, GuideSection,
    GuideTabItem, InlineSpan, InlineStyle, RenderedGuideLink, WrappedLinkSpan, DEFAULT_CHAR_ASPECT,
    GUIDE_DEFAULT_SIZE,
};
pub use layout::{find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, SolvedRect, Walk};
pub use links::{
    classify_uri, decode_viewer_text, detect_document_mode, detect_oauth_loopback, document_title,
    is_same_host, link_at_byte, loaded_viewer_file, origin_for_host, percent_decode,
    resolve_file_ref, scan_links, DefaultRemoteFileFetcher, DetectedLink, FileRefTarget, LinkKind,
    LinkOrigin, LoadedViewerFile, LoopbackAuthTarget, LoopbackKind, RemoteFileFetcher,
    ResolvedFilePath, MAX_VIEWER_FILE_BYTES,
};
pub use plugin_wire::{
    validate_draw_list, MinimapInput, PaletteInput, PerfHudInput, StatusBarInput, TitleBarInput,
    WindowFrameInput,
};
pub use settings::{
    build_settings, settings_visible_rows, SettingsKeybindRow, SettingsModel, SettingsPaneContent,
    SettingsPropertyRow, SettingsPropertyValue, SettingsRecorderModel, SettingsSearchItem,
    SettingsSearchModel, SettingsStatusTone, SettingsTabItem, SETTINGS_DEFAULT_SIZE,
};
pub use spawn_modal::{
    build_spawn_modal, SpawnField, SpawnHostChoice, SpawnModalModel, SpawnMode, SpawnModelChoice,
    DEFAULT_PICK_KINDS,
};
pub use template::{
    interpolate_template_str, validate_identifier, validate_template_str, ColorRef, ColorSpec,
    CompiledProbe, ProbeEval, ProbeExpr, ProbeRule, ProbeSeverity, ProbeStatus, ProbeValue,
    TemplateAnchor, TemplateNode, UiTemplate,
};
pub use theme::{Color, ThemeTokens};
