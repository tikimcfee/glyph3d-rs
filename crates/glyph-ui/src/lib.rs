//! `glyph-ui` — native zero-`egui` GPU UI toolkit for `glyph3d-rs`.
//!
//! Emits pure GPU-ready [`draw::UiDrawList`] primitives (SDF shapes + Slug text + hit boxes)
//! used by both screen-space HUD layer surfaces and in-world window chrome/panels.

pub mod audit;
pub mod chat;
pub mod chrome;
pub mod color_space;
pub mod context_menu;
pub mod display_width;
pub mod dock;
pub mod draw;
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;
#[cfg(any(test, feature = "test-support"))]
pub mod gallery;
pub mod guide;
pub mod inspect;
pub mod kit;
pub mod layout;
pub mod links;
pub mod markdown;
pub mod multiline_input;
pub mod palette;
pub mod plugin_wire;
pub mod scroll;
pub mod settings;
pub mod spawn_modal;
pub mod surface;
pub mod template;
pub mod text_input;
pub mod text_measure;
pub mod theme;

pub use audit::{audit_draw_list, AuditConfig, AuditKind, AuditWarning};
pub use chat::{
    build_agent_chat_view, build_agent_chat_view_cached, parse_chat_link_hit, AgentChatModel,
    AgentChatOutput, ChatBlock, ChatBlockKind, ChatComposerGeom, ChatCopySnippet, ChatFilterChip,
    ChatLineJoin, ChatMarkdownCache, ChatPromptRole, ChatSelectableLine, ChatTextPos,
    ChatTextSelection, ChatToolCategory, ChatToolItem, ChatToolStatus, CHAT_COMPOSER_HIT_ID,
    CHAT_COMPOSER_RESIZE_HIT_ID, CHAT_COPY_BLOCK_HIT_PREFIX, CHAT_COPY_CALL_HIT_PREFIX,
    CHAT_COPY_CODE_HIT_PREFIX, CHAT_FILTER_HIT_PREFIX, CHAT_JUMP_LATEST_HIT_ID,
    CHAT_JUMP_TERMINAL_HIT_ID, CHAT_LINK_HIT_PREFIX, CHAT_LOAD_OLDER_HIT_ID, CHAT_RETRY_HIT_ID,
    CHAT_SCROLLBAR_HIT_ID, CHAT_SEARCH_CLEAR_HIT_ID, CHAT_SEARCH_HIT_ID, CHAT_SEND_HIT_ID,
    CHAT_TOGGLE_BLOCK_HIT_PREFIX, CHAT_TOGGLE_CALL_HIT_PREFIX,
};
pub use chrome::{
    build_empty_viewport_cue, build_minimap, build_perf_hud, build_title_bar,
    EmptyViewportCueModel, MinimapModel, MinimapWindow, MinimapWorkspace, PerfHudModel,
    TitleBarModel, TitleBarZLayer, TitleBarZPopout, EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID,
    EMPTY_VIEWPORT_SPAWN_HIT_ID, TITLEBAR_ZCHAT_HIT_PREFIX, TITLEBAR_ZLAYER_HIT_PREFIX,
    TITLEBAR_ZPOP_HIT_PREFIX, TITLEBAR_ZRESTACK_HIT_PREFIX,
};
pub use color_space::{
    convert_space, from_srgb_u8, to_srgb_u8, white_balance, ColorMatrix, ColorSpace, LinearRgb,
    Oklab, Oklch, PerceptualAdjust, Primaries, Transfer,
};
pub use context_menu::{
    build_context_menu, context_menu_rect, context_menu_size, parse_context_menu_hit,
    ContextMenuItem, ContextMenuModel,
};
pub use display_width::{
    display_width, grapheme_clusters, truncate_to_cols, truncate_with_ellipsis, GraphemeClusters,
};
pub use dock::{
    build_dock_collapsed_tab, build_dock_sidebar, build_dock_sidebar_with_bounds, DockAgent,
    DockAgentState, DockHiddenTerminalEntry, DockListScrollBounds, DockRowReveal, DockRowStyle,
    DockSide, DockSidebarModel, DockSurfaceEntry, DockViewportBounds, DOCK_COLLAPSED_TAB_SIZE,
    DOCK_RESIZE_EDGE_PX,
};
pub use draw::{
    clean_color, clean_finite, clip_to_bounds, intersect_rects, rect_contains_pt, safe_border,
    safe_radius, text_y_centered, CustomBlendMode, CustomPassOrder, CustomShaderDef,
    ScrollViewportMeta, ShaderId, UiClipRegion, UiCustomPass, UiDrawList, UiHitBox, UiRect,
    UiShadow, UiText, UiTextFx,
};
pub use guide::{
    build_guide, clean_inline_markdown, content_font_sizes, content_source_gutter_width,
    guide_content_width_px, guide_content_width_px_for, guide_layout_metrics, guide_line_height,
    guide_link_at, guide_rendered_links, guide_source_gutter_width, guide_visible_lines,
    guide_visible_lines_for, layout_document, layout_guide_section,
    layout_guide_section_with_aspect, layout_markdown_snippet, layout_plain_text,
    layout_plain_text_with_aspect, parse_guide_link_hit, parse_guide_markdown, slugify_heading,
    wrap_chars, wrap_text_with_links, DocumentMode, GuideBlock, GuideDisplayLine,
    GuideLayoutMetrics, GuideLineKind, GuideModel, GuideSection, GuideTabItem, RenderedGuideLink,
    WrappedLinkSpan, CONTENT_MAX_FONT_PX, CONTENT_MIN_FONT_PX, DEFAULT_CHAR_ASPECT,
    GUIDE_DEFAULT_SIZE,
};
pub use inspect::{
    FrameReport, PointerButton, SurfaceFrameReport, SurfaceTestHarness, UiEvent, UiHarness, UiTape,
};
pub use layout::{find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, SolvedRect, Walk};
pub use links::{
    classify_uri, decode_viewer_text, detect_document_mode, detect_oauth_loopback, document_title,
    is_same_host, link_at_byte, loaded_viewer_file, origin_for_host, percent_decode,
    resolve_file_ref, scan_links, DefaultRemoteFileFetcher, DetectedLink, FileRefTarget, LinkKind,
    LinkOrigin, LoadedViewerFile, LoopbackAuthTarget, LoopbackKind, RemoteFileFetcher,
    ResolvedFilePath, MAX_VIEWER_FILE_BYTES,
};
pub use markdown::{
    autolinks_char_spans, expand_tabs, has_unescaped_pipe, is_streaming_gfm_separator,
    parse_gfm_separator_row, parse_rich_inline, scan_markdown_blocks, slice_chars,
    split_gfm_table_row, wrap_literal_line_cols, wrap_rich_text, MarkdownBlock, MarkdownBlockEvent,
    MarkdownBlockScanner, MarkdownListMarker, StyledLine, StyledRunKind, TableAlign,
    WrappedStyleSpan,
};
pub use multiline_input::{MultilineTextInput, WrappedEditorLine};
pub use palette::{
    build_palette, palette_height_for_rows, palette_list_metrics, shortcut_keys, PaletteEntry,
    PaletteListMetrics, PaletteModel, PaletteScopeChip, PALETTE_DEFAULT_HEIGHT,
    PALETTE_DEFAULT_WIDTH, PALETTE_MAX_HEIGHT, PALETTE_MAX_WIDTH, PALETTE_MIN_HEIGHT,
    PALETTE_MIN_WIDTH, PALETTE_SCOPE_HIT_PREFIX,
};
pub use plugin_wire::{
    validate_draw_list, validate_surface_frame, MinimapInput, MinimapInputRef, PaletteInput,
    PaletteInputRef, PerfHudInput, PerfHudInputRef, TitleBarInput, TitleBarInputRef,
    MAX_CUSTOM_PASSES_PER_FRAME, MAX_CUSTOM_PASS_FALLBACK_RECTS, MAX_PLUGIN_CLIPS,
    MAX_TEXT_FX_TUPLES_PER_FRAME,
};
pub use scroll::{
    paint_scrollbar, ScrollAnchor, ScrollConfig, ScrollState, ScrollbarGeom, ScrollbarMetrics,
    DEFAULT_LINE_HEIGHT_PX, DISCRETE_SCROLL_EASE_RATE, RAPID_FLICK_MAX_MULT, RAPID_FLICK_STEP,
    RAPID_FLICK_WINDOW, SCROLLBAR_GUTTER_PX, SCROLLBAR_WIDTH_PX, SCROLL_SNAP_EPSILON_PX,
};
pub use settings::{
    build_settings, settings_list_metrics, SettingsColorPickerModel, SettingsKeybindRow,
    SettingsListMetrics, SettingsModel, SettingsPaneContent, SettingsPropertyRow,
    SettingsPropertyValue, SettingsRecorderModel, SettingsSearchItem, SettingsSearchModel,
    SettingsStatusTone, SettingsTabItem, SETTINGS_DEFAULT_SIZE,
};
pub use spawn_modal::{
    build_spawn_modal, SpawnField, SpawnHarnessChoice, SpawnHostChoice, SpawnModalModel, SpawnMode,
    SpawnModelChoice, DEFAULT_EFFORT_LEVELS, DEFAULT_PICK_KINDS,
};
pub use surface::{
    service_flags, AppSurface, CapabilityRequest, CursorIcon, DisplayCapabilities,
    FontMetricsSnapshot, GrantedCapabilities, KeyMods, RenderCapabilities, ShaderCapability,
    SurfaceAction, SurfaceButton, SurfaceColorSpace, SurfaceDescriptor, SurfaceEnv, SurfaceEvent,
    SurfaceFrame, SurfaceMetrics, SurfaceScrollUnit, SurfaceStep, TextFxCapability, WakeHandle,
    WakeRequest, WakeSink,
};
pub use template::{
    interpolate_template_str, validate_identifier, validate_template_str, ColorRef, ColorSpec,
    CompiledProbe, ProbeEval, ProbeExpr, ProbeRule, ProbeSeverity, ProbeStatus, ProbeValue,
    TemplateAnchor, TemplateNode, UiTemplate,
};
pub use text_input::TextInputState;
pub use text_measure::{
    FontRole, FontWeight, MonospaceMeasure, TextMeasure, TextStyle, WrappedTextLine,
    DEFAULT_TEXT_STYLE_FONT_SIZE_PX, MAX_FONT_WEIGHT, MIN_FONT_WEIGHT,
};
pub use theme::{
    resolve_desktop_theme_json, theme_preset_by_name, Color, DesktopThemeBase, ResolvedTheme,
    ThemePatch, ThemePreference, ThemePresetSpec, ThemeState, ThemeTokens, DEFAULT_UI_CHAR_ASPECT,
    THEME_PRESETS, THEME_SCHEMA_VER,
};

pub mod slab;
pub use chrome::{build_minimap_into, build_perf_hud_into, build_title_bar_into};
pub use draw::{UiClipWriter, UiDrawListWriter};
pub use slab::{is_exact_64, DirtyFlags, NodeId, SolveStats, UiSlab};
