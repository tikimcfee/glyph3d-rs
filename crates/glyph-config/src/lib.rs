//! Settings: every named, tunable value the renderer and UI read — colors,
//! spacings, speeds — as distinct from CONTRACTS (layout metrics, slot and
//! atlas formats, anything a reference check was computed against), which
//! stay compiled constants because a config edit must never be able to
//! silently disagree with a fixture. The rule is
//! `.agents/rules/rust-engineering.md` §10.
//!
//! Two layers, one schema:
//! - `config/defaults.toml`, compiled in with `include_str!`. COMPLETE: every
//!   field is required, so a key missing from it fails to parse (the
//!   `defaults_parse` test, and first access) instead of reading as zero.
//! - Runtime overrides: the `[section]` tables of `launch_config.toml`,
//!   deep-merged over the defaults before deserializing. Partial; an unknown
//!   section or key is an error naming it.
//!
//! Screenshot runs — every gate that launches the binary — never auto-discover
//! `launch_config.toml` (`cli::args::parse_cli_from`), so they read the
//! compiled defaults only. That is what keeps a personal override out of the
//! golden views.

use std::sync::OnceLock;

/// The compiled-in defaults, verbatim.
pub const DEFAULTS_TOML: &str = include_str!("../../../config/defaults.toml");

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub glyph_scene: GlyphSceneSettings,
    pub lod: LodSettings,
    pub layout: LayoutSettings,
    pub camera: CameraSettings,
    pub repo: RepoSettings,
    pub agent_cards: AgentCardSettings,
    pub ui: UiSettings,
    pub agent_text: AgentTextSettings,
    pub environment: EnvironmentSettings,
    pub verbs: VerbSettings,
    pub quad_demo: QuadDemoSettings,
    pub library: LibrarySettings,
    pub gpu: GpuSettings,
}

/// The glyph field view (`--render-file`, `--load-repo`, windowed).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlyphSceneSettings {
    /// RGBA the glyph field pass clears to (`wgpu::Color`).
    pub clear_color: [f64; 4],
    /// File card background RGBA when `--file-backgrounds` is on and no
    /// `--file-bg-color` / launch `file_bg_color` was given.
    pub file_bg_color: [f32; 4],
    /// Selection tint over the picked glyphs/file (windowed): RGB, A = strength.
    pub selection_tint: [f32; 4],
    /// Slots per host block of the Derived field, its chunk capacity
    /// (2026-10-26): the unit of an edit's upload and of a draw item.
    pub derived_block_slots: u32,
}

/// Far-LOD substitution (`glyph_scene::cull`) and text detail (the glyph
/// shaders' greeking). Every threshold is px per text row — how many
/// on-screen pixels tall a row appears — fixed, never camera-adapted; the
/// Debug panel keeps them ordered `text_detail_px >= show_glyphs_px`
/// (`UiProbeState::keep_lod_order`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LodSettings {
    /// "Show glyphs": at or above this a segment is drawn as glyphs; below
    /// it, its backdrop rectangle. Default for
    /// `--show-glyphs-px`. Was `min_px` until 2026-10-10 (C26); the old key
    /// in a launch_config.toml `[lod]` section is renamed before the merge
    /// (`RENAMED_SETTINGS_KEYS`).
    pub show_glyphs_px: f32,
    /// "Text detail": at or above this glyphs render with full curve detail;
    /// below it the shader fuzzes their windings progressively (greeking;
    /// `--no-greeking` / `--greek-smooth`). Default for `--text-detail-px`.
    pub text_detail_px: f32,
    /// Backdrop coverage gain: backdrop alpha = ink fraction x gain.
    pub backdrop_gain: f32,
}

/// The layout recipe's defaults for a repo load (`repo::RepoParams`, and
/// from it each file's `layout::ItemParams`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutSettings {
    /// Tab stops, in display cells (`fold::TabWidth`, 2026-10-11): 1 is a
    /// tab of one cell, the layout before stops. Default for `--tab-width`.
    pub tab_width_cells: u32,
    /// Tab stops for `--render-file`, a one-item repo load (2026-10-11):
    /// 4, what the CPU text stager it replaced laid out. Default for
    /// `--tab-width` there.
    pub render_file_tab_width_cells: u32,
}

impl LayoutSettings {
    /// [`Self::tab_width_cells`] as the layout's type (validated when the
    /// settings load).
    pub fn tab_width(&self) -> glyph_text::fold::TabWidth {
        glyph_text::fold::TabWidth::new(self.tab_width_cells)
            .expect("[layout] tab_width_cells is validated at load")
    }

    /// [`Self::render_file_tab_width_cells`] as the layout's type (validated
    /// when the settings load).
    pub fn render_file_tab_width(&self) -> glyph_text::fold::TabWidth {
        glyph_text::fold::TabWidth::new(self.render_file_tab_width_cells)
            .expect("[layout] render_file_tab_width_cells is validated at load")
    }
}

/// Glyph-scene cameras (`glyph_scene::camera`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraSettings {
    /// Vertical field of view, degrees, every camera mode.
    pub fov_y_deg: f32,
    /// Front framing: fit distance = half-extent / tan(fov/2) x margin + pad.
    pub frame_margin: f32,
    pub frame_pad: f32,
    /// Fly mouse-look, radians per pixel.
    pub look_sensitivity: f32,
    /// Fly speed at start, and its scroll range, as fractions of the fit distance.
    pub fly_speed: f32,
    pub fly_speed_min: f32,
    pub fly_speed_max: f32,
    /// Fly speed multiplier per scroll line.
    pub fly_scroll_step: f32,
    /// Fly velocity damping rate, 1/s (~63% of the way to target per 1/rate s).
    pub fly_damping: f32,
    /// Fly near plane, world units.
    pub fly_near: f32,
    /// Fly far plane = distance to field center + fit x fly_far_fit, clamped.
    pub fly_far_fit: f32,
    pub fly_far_min: f32,
    pub fly_far_max: f32,
    /// Fly pitch limit, radians either side of level.
    pub fly_pitch_limit: f32,
    /// Front and orbit depth range: near = distance x front_near_fraction,
    /// far = distance x front_far_factor.
    pub front_near_fraction: f32,
    pub front_far_factor: f32,
    /// Orbit (legacy windowed demo): radius in fit distances, angular rate
    /// (rad/s), and eye height as a fraction of the radius.
    pub orbit_radius_fit: f32,
    pub orbit_rate: f32,
    pub orbit_height_fraction: f32,
}

/// Repo scenes (`repo::shelf`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoSettings {
    /// Per-directory group tints, multiplied with the glyph colours; a
    /// directory hashes (FNV-1a) to one entry. The `tint-cycle` verb walks
    /// the same list. Must be non-empty.
    pub dir_tints: Vec<[f32; 3]>,
    /// Far-LOD backdrop tint by file extension (flat colour mode). First
    /// entry listing the extension wins.
    pub extension_tints: Vec<ExtensionTint>,
    /// Backdrop tint for an extension no entry lists.
    pub extension_tint_fallback: [f32; 3],
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionTint {
    pub extensions: Vec<String>,
    pub tint: [f32; 3],
}

/// Agent-transcript turn cards and workdesk plates (`spatial_scene`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCardSettings {
    /// Banner pair (mind page, impact page) for a card given no event colours.
    pub default_banners: [[f32; 4]; 2],
    pub mind_page: [f32; 4],
    pub impact_page: [f32; 4],
    pub spine: [f32; 4],
    /// Sliding window limit for Agent Carrel turn/beat deck (`--deck-window-limit`, >= 1).
    pub deck_window_limit: usize,
    /// Sliding window limit for Agent Carrel workdesk file revisions (`--desk-revision-limit`, >= 1).
    pub desk_revision_limit: usize,
    /// Maximum number of file stacks placed on the Agent Carrel workdesk (`--max-file-stacks`, >= 1).
    pub max_file_stacks: usize,
    pub banners: CardBanners,
    pub workdesk: WorkdeskAccents,
}

/// Banner pair (mind page, impact page) per transcript event kind.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardBanners {
    pub user_prompt: [[f32; 4]; 2],
    pub thinking: [[f32; 4]; 2],
    pub file_read: [[f32; 4]; 2],
    pub file_edit: [[f32; 4]; 2],
    pub file_write: [[f32; 4]; 2],
    pub command: [[f32; 4]; 2],
    pub tool_invocation: [[f32; 4]; 2],
    pub assistant_response: [[f32; 4]; 2],
    /// A harness record (turn timing, compaction, an API error, ...).
    pub system: [[f32; 4]; 2],
    /// A bookkeeping tool's beat (the tool table's `noise`).
    pub noise: [[f32; 4]; 2],
}

/// Workdesk plate accent per file action kind.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkdeskAccents {
    pub read: [f32; 4],
    pub edit: [f32; 4],
    pub write: [f32; 4],
}

/// Transcript card text (`agent_transcript::staging`), sRGB 0-255. Colour
/// identifies the event KIND (section headings take the kind's accent; the
/// banner quads carry its hue); everything else draws from a few neutral roles.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTextSettings {
    /// Card titles ("TURN n: ...", "BEAT n: ...", "ARTIFACT: ...").
    pub title: [u8; 3],
    /// The second header line of every page.
    pub subtitle: [u8; 3],
    /// Section headings not tied to one kind (e.g. TOUCHED FILES).
    pub heading: [u8; 3],
    /// The horizontal separator rules.
    pub rule: [u8; 3],
    /// Prose, payloads and file content.
    pub body: [u8; 3],
    /// Metadata lines: sizes, lengths, tool ids, summaries.
    pub meta: [u8; 3],
    /// The subject of a spec: target path, created file, tool name.
    pub emphasis: [u8; 3],
    /// Empty states ("(No ... recorded)").
    pub muted: [u8; 3],
    pub ok: [u8; 3],
    pub error: [u8; 3],
    pub diff_add: [u8; 3],
    pub diff_remove: [u8; 3],
    pub diff_hunk: [u8; 3],
    pub diff_context: [u8; 3],
    pub kinds: AgentKindAccents,
}

/// One accent per transcript event kind (and per file action kind, which
/// share the read/edit/write entries).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentKindAccents {
    pub user_prompt: [u8; 3],
    pub thinking: [u8; 3],
    pub file_read: [u8; 3],
    pub file_edit: [u8; 3],
    pub file_write: [u8; 3],
    pub command: [u8; 3],
    pub tool_invocation: [u8; 3],
    pub assistant_response: [u8; 3],
    pub system: [u8; 3],
    pub noise: [u8; 3],
}

/// Minimum supported OpenType `wght` optical weight for `[ui] ui_font_weight`.
pub const MIN_UI_FONT_WEIGHT: f32 = 100.0;
/// Maximum supported OpenType `wght` optical weight for `[ui] ui_font_weight`.
pub const MAX_UI_FONT_WEIGHT: f32 = 900.0;
/// Default OpenType `wght` optical weight (`Regular`) when `[ui] ui_font_weight` is unset.
pub const DEFAULT_UI_FONT_WEIGHT: f32 = 400.0;

/// UI overlay label colours (sRGB 0-255) and optional UI proportional font configuration.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiSettings {
    pub grab_active: [u8; 3],
    pub history_back: [u8; 3],
    pub history_live: [u8; 3],
    pub beat_summary: [u8; 3],
    pub workdesk_bullet: [u8; 3],
    pub harness_claude: [u8; 3],
    pub harness_agy: [u8; 3],
    pub harness_kimi: [u8; 3],
    pub project_name: [u8; 3],
    /// Optional UI proportional sans-serif font family override (e.g. `"noto-sans"`,
    /// `"SF Pro Text"`, `"Inter"`, `"DejaVu Sans"`). Omitted or blank uses the bundled
    /// Noto Sans Variable default (falling back to OS system sans when unbundled).
    ///
    /// Note: forward-looking schema scaffolding — parsed and validated by `glyph-config`,
    /// not yet wired into Stage panel rendering.
    #[serde(default)]
    pub ui_font_family: Option<String>,
    /// Optional UI proportional sans-serif OpenType `wght` optical weight override
    /// (`100.0..=900.0`; e.g. `400.0` regular, `500.0` medium, `600.0` semibold, `700.0` bold).
    ///
    /// Note: forward-looking schema scaffolding — parsed and validated by `glyph-config`,
    /// not yet wired into Stage panel rendering.
    #[serde(default)]
    pub ui_font_weight: Option<f32>,
}

impl UiSettings {
    /// Trimmed non-empty UI proportional sans-serif family override, or `None` to use the
    /// default bundled Noto Sans Variable / OS system sans chain.
    ///
    /// Forward-looking scaffolding: validated at config load time and ready for Stage UI
    /// consumers when panel shaping is wired.
    #[must_use]
    pub fn effective_ui_font_family(&self) -> Option<&str> {
        self.ui_font_family
            .as_deref()
            .map(str::trim)
            .filter(|family| !family.is_empty())
    }

    /// Validated UI proportional sans-serif OpenType `wght` override clamped to
    /// [`MIN_UI_FONT_WEIGHT`]..=[`MAX_UI_FONT_WEIGHT`] (`100.0..=900.0`), or `None` when unset.
    ///
    /// Forward-looking scaffolding: validated at config load time and ready for Stage UI
    /// consumers when panel shaping is wired.
    #[must_use]
    pub fn effective_ui_font_weight(&self) -> Option<f32> {
        self.ui_font_weight
            .filter(|weight| weight.is_finite())
            .map(|weight| weight.clamp(MIN_UI_FONT_WEIGHT, MAX_UI_FONT_WEIGHT))
    }

    /// Effective UI proportional sans-serif OpenType `wght` value, defaulting to
    /// [`DEFAULT_UI_FONT_WEIGHT`] (`400.0`) when unset.
    #[must_use]
    pub fn resolved_ui_font_weight(&self) -> f32 {
        self.effective_ui_font_weight()
            .unwrap_or(DEFAULT_UI_FONT_WEIGHT)
    }
}

/// Default colours of the recolor verbs (sRGB 0-255), when none is given.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerbSettings {
    /// `recolor-line` and the windowed H key.
    pub recolor_line: [u8; 3],
    /// `recolor-glyph`.
    pub recolor_glyph: [u8; 3],
}

/// Whether the glyph scene draws the ground/sky environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "clap", value(rename_all = "lower"))]
pub enum EnvironmentMode {
    /// No environment: the pass clears to `[glyph_scene] clear_color`.
    #[default]
    Off,
    /// A ground plane with a grid below the scene, and a sky gradient.
    Ground,
}

/// The ground/sky environment pass (`glyph_scene::environment`). Colours are
/// linear (the scene target is sRGB-encoded on write), like `clear_color`.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentSettings {
    /// Default for `--environment`.
    pub mode: EnvironmentMode,
    /// World units between the scene's lowest point and the ground.
    pub ground_gap: f32,
    /// Grid line spacing, world units — fixed; it never adapts to the camera.
    pub minor_spacing: f32,
    pub major_spacing: f32,
    pub line_width_px: f32,
    pub axis_width_px: f32,
    /// Grid lines are at full strength while a cell spans at least
    /// `line_fade_start_px` on screen, and gone at `line_fade_end_px`.
    pub line_fade_start_px: f32,
    pub line_fade_end_px: f32,
    /// Fog toward the horizon colour, by distance from the eye, in multiples
    /// of the scene's fit distance (fixed per scene, so it scales with the
    /// content and never moves with the camera). The end is also capped at
    /// `fog_far_fraction` of the far plane.
    pub fog_start_fit: f32,
    pub fog_end_fit: f32,
    pub fog_far_fraction: f32,
    pub ground_color: [f32; 3],
    /// RGBA: alpha is the line's strength over the ground.
    pub minor_line_color: [f32; 4],
    pub major_line_color: [f32; 4],
    /// The z = 0 line (running along x) and the x = 0 line (along z).
    pub axis_x_color: [f32; 4],
    pub axis_z_color: [f32; 4],
    pub sky_horizon_color: [f32; 3],
    pub sky_zenith_color: [f32; 3],
    /// How far above the horizon (in sin of elevation) the sky reaches zenith.
    pub sky_gradient_height: f32,
}

/// The 1M-instance quad field (`--demo`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuadDemoSettings {
    /// RGBA the quad field pass clears to (`wgpu::Color`).
    pub clear_color: [f64; 4],
    /// The demo's orbit camera: radius and height (world units), angular
    /// rate (rad/s), vertical field of view (degrees), near and far planes.
    pub orbit_radius: f32,
    pub orbit_height: f32,
    pub orbit_rate: f32,
    pub fov_y_deg: f32,
    pub near: f32,
    pub far: f32,
}

/// How a directory's books stack (`[library] stack`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stack {
    /// The VOLUME: the directory bound as one pageable book (deck or splay).
    Z,
    /// A shelf: books abreast left to right.
    X,
    /// A pile: books descending one below the other.
    Y,
}

/// Which question the sort asks of a directory's books (`[library] sort`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    /// Case-insensitive file name.
    Name,
    /// Natural content area, biggest first.
    Size,
    /// Extension (genre shelves), then name.
    Ext,
}

/// A volume's presentation form (a `z` stack only; `[library] form`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Form {
    /// The rolodex: the head fronts at z = 0, the rest recede by `gap`.
    Deck,
    /// The book laid open: every page in an m×n grid, the head lifted.
    Splay,
}

/// Where a book's content depth sits against its page (`[library]
/// depth_align`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DepthAlign {
    /// The content's front (its reading surface) on the page plane; depth
    /// recedes into the book.
    Front,
    /// The content's depth centred on the page plane (the JS scheme).
    Center,
}

/// `--layout-mode library` (`library`): every file a book contain-fitted
/// onto a uniform page, directories as volumes. World units throughout (a
/// text row is 1.25); the JS scheme's 900 x 1200 page and its gaps, scaled
/// to a page about one 100-column file page wide.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibrarySettings {
    /// The page every book presents (portrait: books, not monitors).
    pub page_w: f32,
    pub page_h: f32,
    /// A deck's full z step between pages; the gap added between shelf and
    /// pile pages.
    pub gap: f32,
    /// How a directory's books stack: "z" volume, "x" shelf, "y" pile.
    pub stack: Stack,
    /// "name", "size" (content area, biggest first) or "ext", then name.
    pub sort: Sort,
    pub reverse: bool,
    /// A volume's form at load: "deck" (rolodex) or "splay" (m x n grid).
    pub form: Form,
    /// The contain-fit may enlarge a small file up to this.
    pub max_upscale: f32,
    /// "front": the content's reading surface on the page plane, its depth
    /// (the wrap staircase) receding into the book; "center": depth centred
    /// on the page (the JS scheme, whose content was flat).
    pub depth_align: DepthAlign,
    /// Easing rate (1/s) of every page turn and relayout: each frame closes
    /// 1 - e^(-lerp*dt) of the remaining distance.
    pub lerp: f32,
    /// A node within this distance (world units, any axis) snaps home.
    pub settle: f32,
    /// Splayed volume: fixed column count (0 = from splay_aspect), gaps
    /// between grid pages, grid shape target, and the head page's lift.
    pub splay_cols: u32,
    pub splay_gap_x: f32,
    pub splay_gap_y: f32,
    pub splay_aspect: f32,
    pub splay_lift: f32,
    /// Gap between a directory's stack and its child-directory tier.
    pub dir_gap: f32,
    /// Z step back per directory level.
    pub depth_z: f32,
    /// Child-tier wrap target (width = aspect x height).
    pub aspect: f32,
    /// One quad behind each page (the scene mesh pass), premultiplied RGBA,
    /// page_face_gap behind the page plane.
    pub page_faces: bool,
    pub page_face_color: [f32; 4],
    pub page_face_gap: f32,
    /// One translucent box per directory below the root, enclosing its
    /// subtree (`glyph_scene/regions.rs`): pickable, and `g` drags it.
    pub regions: bool,
    /// Padding beyond the subtree's box at nesting level 1 (x/y, z), less
    /// by region_pad_step per level, never under region_pad_min.
    pub region_pad: f32,
    pub region_z_pad: f32,
    pub region_pad_step: f32,
    pub region_pad_min: f32,
    /// A flat directory's box still gets this much depth.
    pub region_min_thickness: f32,
    /// The depth gradient's ends (linear RGB): shallowest, deepest.
    pub region_color_a: [f32; 3],
    pub region_color_b: [f32; 3],
    /// Fill opacity per face, its per-level decay and floor; the edge
    /// hairline's opacity and width (px); a picked region's fill and edge.
    pub region_opacity: f32,
    pub region_opacity_decay: f32,
    pub region_min_opacity: f32,
    pub region_edge_opacity: f32,
    pub region_edge_px: f32,
    pub region_picked_opacity: f32,
    pub region_picked_edge_opacity: f32,
}

/// The device (2026-11-01).
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuSettings {
    /// The longest any blocking wait on the device may take (a readback,
    /// the host-block upload's batches, a profiled frame), in seconds,
    /// before it panics naming the wait (`glyph_field::wait_for`).
    /// 1..=86400.
    pub wait_timeout_secs: u32,
    /// Desired maximum swapchain frame latency passed to
    /// `wgpu::SurfaceConfiguration::desired_maximum_frame_latency`. `1..=3`,
    /// default `2`.
    pub frame_latency: u32,
}

impl GpuSettings {
    /// `wait_timeout_secs` as the limit every wait passes to
    /// `glyph_field::wait_for` and `glyph_field::map_read`.
    pub fn wait_limit(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.wait_timeout_secs))
    }

    /// `frame_latency` clamped to `1..=3` for `wgpu::SurfaceConfiguration`.
    #[must_use]
    pub fn frame_latency(&self) -> u32 {
        self.frame_latency.clamp(1, 3)
    }
}

impl Settings {
    /// The compiled defaults alone.
    pub fn defaults() -> Result<Self, String> {
        Self::with_overrides(toml::Table::new())
    }

    /// The compiled defaults with `overrides` deep-merged over them.
    pub fn with_overrides(mut overrides: toml::Table) -> Result<Self, String> {
        let mut table: toml::Table =
            toml::from_str(DEFAULTS_TOML).map_err(|e| format!("config/defaults.toml: {e}"))?;
        rename_old_keys(&mut overrides);
        merge(&mut table, overrides);
        Self::deserialize_table(table)
    }

    fn deserialize_table(table: toml::Table) -> Result<Self, String> {
        let s: Self = serde::Deserialize::deserialize(toml::Value::Table(table))
            .map_err(|e: toml::de::Error| e.to_string())?;
        if s.repo.dir_tints.is_empty() {
            return Err("[repo] dir_tints must not be empty".into());
        }
        if !(1..=1 << 24).contains(&s.glyph_scene.derived_block_slots) {
            return Err("[glyph_scene] derived_block_slots must be 1..=16777216".into());
        }
        if !(1..=86_400).contains(&s.gpu.wait_timeout_secs) {
            return Err("[gpu] wait_timeout_secs must be 1..=86400".into());
        }
        if !(1..=3).contains(&s.gpu.frame_latency) {
            return Err("[gpu] frame_latency must be 1..=3".into());
        }
        glyph_text::fold::TabWidth::new(s.layout.tab_width_cells)
            .map_err(|e| format!("[layout] tab_width_cells: {e}"))?;
        glyph_text::fold::TabWidth::new(s.layout.render_file_tab_width_cells)
            .map_err(|e| format!("[layout] render_file_tab_width_cells: {e}"))?;
        let l = &s.library;
        if !(l.page_w > 0.0
            && l.page_h > 0.0
            && l.max_upscale > 0.0
            && l.splay_aspect > 0.0
            && l.aspect > 0.0)
        {
            return Err(
                "[library] page_w, page_h, max_upscale, splay_aspect and aspect must be > 0".into(),
            );
        }
        if !(l.gap >= 0.0
            && l.lerp >= 0.0
            && l.settle >= 0.0
            && l.dir_gap >= 0.0
            && l.depth_z >= 0.0)
        {
            return Err("[library] gap, lerp, settle, dir_gap and depth_z must be >= 0".into());
        }
        if !(l.region_pad >= 0.0
            && l.region_z_pad >= 0.0
            && l.region_pad_step >= 0.0
            && l.region_pad_min >= 0.0
            && l.region_min_thickness >= 0.0
            && l.region_edge_px >= 0.0)
        {
            return Err("[library] region_pad, region_z_pad, region_pad_step, region_pad_min, region_min_thickness and region_edge_px must be >= 0".into());
        }
        if s.agent_cards.deck_window_limit == 0
            || s.agent_cards.desk_revision_limit == 0
            || s.agent_cards.max_file_stacks == 0
        {
            return Err(
                "[agent_cards] deck_window_limit, desk_revision_limit and max_file_stacks must be >= 1"
                    .into(),
            );
        }
        if let Some(weight) = s.ui.ui_font_weight {
            if !weight.is_finite() || !(MIN_UI_FONT_WEIGHT..=MAX_UI_FONT_WEIGHT).contains(&weight) {
                return Err(format!(
                    "[ui] ui_font_weight must be a finite number in {MIN_UI_FONT_WEIGHT}..={MAX_UI_FONT_WEIGHT} (got {weight})"
                ));
            }
        }
        Ok(s)
    }
}

/// Settings keys renamed since a launch_config.toml may have been written:
/// (section, old key, new key). The old spelling is moved to the new one
/// BEFORE the merge, so it replaces the defaults' key instead of landing
/// beside it (serde would then refuse the pair as a duplicate field). When a
/// file carries both, the new key wins.
const RENAMED_SETTINGS_KEYS: &[(&str, &str, &str)] = &[
    // C26 (2026-10-10): "Show glyphs" got its plain name.
    ("lod", "min_px", "show_glyphs_px"),
];

fn rename_old_keys(overrides: &mut toml::Table) {
    for (section, old, new) in RENAMED_SETTINGS_KEYS {
        if let Some(toml::Value::Table(t)) = overrides.get_mut(*section) {
            if let Some(v) = t.remove(*old) {
                t.entry((*new).to_string()).or_insert(v);
            }
        }
    }
}

/// Deep merge: tables merge key by key, anything else replaces. A key the
/// defaults do not have is inserted as-is, so `deny_unknown_fields` sees —
/// and names — it.
fn merge(base: &mut toml::Table, over: toml::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(key, v);
            }
        }
    }
}

#[cfg(feature = "wgpu")]
/// An `[r, g, b, a]` setting as a `wgpu::Color`.
pub fn wgpu_color([r, g, b, a]: [f64; 4]) -> wgpu::Color {
    wgpu::Color { r, g, b, a }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// The process's settings. Defaults unless [`install`] ran first.
pub fn settings() -> &'static Settings {
    SETTINGS.get_or_init(|| {
        Settings::defaults().unwrap_or_else(|e| panic!("compiled config defaults: {e}"))
    })
}

/// Install runtime overrides. Call once, at startup, before anything reads
/// [`settings`]: a read that happened first has already fixed the defaults
/// in place, and this refuses rather than letting the overrides vanish.
pub fn install(overrides: toml::Table) -> Result<(), String> {
    let merged = Settings::with_overrides(overrides)?;
    SETTINGS
        .set(merged)
        .map_err(|_| "settings were read before the launch config was applied".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_parse() {
        Settings::defaults().expect("config/defaults.toml must parse into Settings");
    }

    /// A `[lod] min_px` written before C26 (2026-10-10) still merges, into
    /// `show_glyphs_px`; the defaults' own key is replaced, not duplicated.
    #[test]
    fn old_lod_min_px_override_renames_to_show_glyphs_px() {
        let over: toml::Table = toml::from_str("[lod]\nmin_px = 2.5\n").unwrap();
        let s = Settings::with_overrides(over).unwrap();
        assert_eq!(s.lod.show_glyphs_px, 2.5f32);
        assert_eq!(
            s.lod.text_detail_px, 10.0f32,
            "an untouched key keeps its default"
        );
        // Both spellings: the new key wins, the old is dropped.
        let both: toml::Table =
            toml::from_str("[lod]\nmin_px = 2.5\nshow_glyphs_px = 3.0\n").unwrap();
        assert_eq!(
            Settings::with_overrides(both).unwrap().lod.show_glyphs_px,
            3.0f32
        );
    }

    /// `[layout] tab_width_cells` and `render_file_tab_width_cells` override
    /// from a launch config, each alone, and a width the layout cannot lay
    /// out is refused at load, naming the key.
    #[test]
    fn layout_tab_width_overrides_and_refuses_zero() {
        let s = Settings::defaults().unwrap();
        assert_eq!(
            (
                s.layout.tab_width().cells(),
                s.layout.render_file_tab_width().cells()
            ),
            (1, 4)
        );
        let over: toml::Table = toml::from_str("[layout]\ntab_width_cells = 4\n").unwrap();
        let s = Settings::with_overrides(over).unwrap();
        assert_eq!(
            (
                s.layout.tab_width().cells(),
                s.layout.render_file_tab_width().cells()
            ),
            (4, 4)
        );
        let over: toml::Table =
            toml::from_str("[layout]\nrender_file_tab_width_cells = 8\n").unwrap();
        let s = Settings::with_overrides(over).unwrap();
        assert_eq!(
            (
                s.layout.tab_width().cells(),
                s.layout.render_file_tab_width().cells()
            ),
            (1, 8)
        );
        for key in ["tab_width_cells", "render_file_tab_width_cells"] {
            for bad in ["0", "65"] {
                let over: toml::Table =
                    toml::from_str(&format!("[layout]\n{key} = {bad}\n")).unwrap();
                let err = Settings::with_overrides(over)
                    .expect_err("an unlayable tab width must be refused");
                assert!(err.contains(&format!("[layout] {key}:")), "{err}");
            }
        }
    }

    /// Migration pin: each value moved out of the code must come back from
    /// the defaults file bit-identical to the literal it replaced (a TOML
    /// float goes decimal -> f64 -> f32, which can land one ulp away from a
    /// decimal -> f32 literal). Only the golden views see these values, so a
    /// drift here would otherwise surface as an unexplained pixel diff.
    #[test]
    fn defaults_match_migrated_literals() {
        let s = Settings::defaults().unwrap();
        assert_eq!(s.glyph_scene.clear_color, [0.07, 0.07, 0.09, 1.0]);
        assert_eq!(s.glyph_scene.file_bg_color, [0.10f32, 0.10, 0.13, 0.85]);
        assert_eq!(s.lod.show_glyphs_px, 1.0f32);
        // 10.0 was `Params { greek_onset_px: 10.0 }` in glyph_scene/setup.rs
        // until C26 (2026-10-10).
        assert_eq!(s.lod.text_detail_px, 10.0f32);
        assert_eq!(s.lod.backdrop_gain, 0.7f32);
        // Not a migrated literal but the same standing: one cell is the tab
        // every golden view and fixture was taken under (2026-10-11).
        assert_eq!(s.layout.tab_width(), glyph_text::fold::TabWidth::ONE_CELL);
        let c = &s.camera;
        assert_eq!(c.fov_y_deg, 40f32);
        assert_eq!((c.frame_margin, c.frame_pad), (1.08f32, 2.0f32));
        assert_eq!(c.look_sensitivity, 0.0022f32);
        assert_eq!(
            (c.fly_speed, c.fly_speed_min, c.fly_speed_max),
            (0.4f32, 0.005f32, 8.0f32)
        );
        assert_eq!((c.fly_scroll_step, c.fly_damping), (1.15f32, 10.0f32));
        assert_eq!(c.fly_near, 0.05f32);
        assert_eq!(
            (c.fly_far_fit, c.fly_far_min, c.fly_far_max),
            (4.0f32, 20_000.0f32, 100_000.0f32)
        );
        assert_eq!(c.fly_pitch_limit, 1.55f32);
        assert_eq!(
            (c.front_near_fraction, c.front_far_factor),
            (0.01f32, 20.0f32)
        );
        assert_eq!(
            (c.orbit_radius_fit, c.orbit_rate, c.orbit_height_fraction),
            (1.05f32, 0.12f32, 0.18f32)
        );
        assert_eq!(s.glyph_scene.selection_tint, [1.0f32, 0.85, 0.25, 0.45]);
        let q = &s.quad_demo;
        assert_eq!(
            (q.orbit_radius, q.orbit_height, q.orbit_rate),
            (950.0f32, 620.0f32, 0.15f32)
        );
        assert_eq!((q.fov_y_deg, q.near, q.far), (60f32, 1.0f32, 5000.0f32));

        let r = &s.repo;
        let dir_tints: &[[f32; 3]] = &[
            [1.00, 1.00, 1.00],
            [1.00, 0.93, 0.87],
            [0.88, 1.00, 0.92],
            [0.88, 0.95, 1.00],
            [1.00, 0.91, 1.00],
            [0.95, 1.00, 0.88],
            [1.00, 0.97, 0.86],
            [0.92, 0.92, 1.00],
            [0.90, 1.00, 1.00],
            [1.00, 0.88, 0.88],
        ];
        assert_eq!(r.dir_tints, dir_tints);
        let ext: &[(&[&str], [f32; 3])] = &[
            (&["rs"], [0.85, 0.40, 0.20]),
            (&["js", "mjs", "cjs"], [0.95, 0.85, 0.20]),
            (&["ts", "tsx"], [0.20, 0.50, 0.85]),
            (&["json"], [0.90, 0.75, 0.30]),
            (&["md", "markdown"], [0.40, 0.60, 0.80]),
            (&["toml", "yaml", "yml"], [0.70, 0.40, 0.60]),
            (&["py"], [0.25, 0.65, 0.55]),
            (&["c", "h", "cpp", "hpp", "cc"], [0.35, 0.55, 0.85]),
            (&["go"], [0.20, 0.70, 0.85]),
            (&["sh", "bash", "zsh"], [0.45, 0.75, 0.45]),
            (&["html", "htm"], [0.90, 0.45, 0.25]),
            (&["css", "scss", "less"], [0.30, 0.55, 0.90]),
        ];
        assert_eq!(r.extension_tints.len(), ext.len());
        for (got, (exts, tint)) in r.extension_tints.iter().zip(ext) {
            assert_eq!(got.extensions, *exts);
            assert_eq!(got.tint, *tint);
        }
        assert_eq!(r.extension_tint_fallback, [0.75f32, 0.75, 0.75]);

        let a = &s.agent_cards;
        assert_eq!(
            a.default_banners,
            [[0.20f32, 0.36, 0.60, 0.95], [0.18, 0.52, 0.35, 0.95]]
        );
        assert_eq!(a.mind_page, [0.08f32, 0.10, 0.14, 0.90]);
        assert_eq!(a.impact_page, [0.10f32, 0.12, 0.17, 0.90]);
        assert_eq!(a.spine, [0.18f32, 0.22, 0.30, 0.75]);
        let b = &a.banners;
        assert_eq!(
            b.user_prompt,
            [[0.22f32, 0.38, 0.65, 0.95], [0.18, 0.28, 0.48, 0.95]]
        );
        assert_eq!(
            b.thinking,
            [[0.48f32, 0.36, 0.15, 0.95], [0.38, 0.28, 0.12, 0.95]]
        );
        assert_eq!(
            b.file_read,
            [[0.15f32, 0.38, 0.58, 0.95], [0.12, 0.30, 0.48, 0.95]]
        );
        assert_eq!(
            b.file_edit,
            [[0.65f32, 0.38, 0.12, 0.95], [0.55, 0.30, 0.10, 0.95]]
        );
        assert_eq!(
            b.file_write,
            [[0.15f32, 0.55, 0.30, 0.95], [0.12, 0.45, 0.25, 0.95]]
        );
        assert_eq!(
            b.command,
            [[0.28f32, 0.28, 0.32, 0.95], [0.20, 0.20, 0.24, 0.95]]
        );
        assert_eq!(
            b.tool_invocation,
            [[0.25f32, 0.35, 0.45, 0.95], [0.18, 0.26, 0.35, 0.95]]
        );
        assert_eq!(
            b.assistant_response,
            [[0.18f32, 0.48, 0.38, 0.95], [0.14, 0.38, 0.30, 0.95]]
        );
        assert_eq!(
            b.system,
            [[0.40f32, 0.22, 0.50, 0.95], [0.32, 0.18, 0.40, 0.95]]
        );
        assert_eq!(
            b.noise,
            [[0.16f32, 0.17, 0.20, 0.85], [0.13, 0.14, 0.16, 0.85]]
        );
        let w = &a.workdesk;
        assert_eq!(w.read, [0.15f32, 0.35, 0.55, 0.90]);
        assert_eq!(w.edit, [0.60f32, 0.40, 0.15, 0.90]);
        assert_eq!(w.write, [0.15f32, 0.50, 0.30, 0.90]);
        // [ui] is integer sRGB, exact by construction; no pin needed.
        assert_eq!(s.quad_demo.clear_color, [0.02, 0.02, 0.04, 1.0]);
    }

    /// Kind accents exist to be told apart at a glance down a scrolled deck
    /// (the old edit/thinking pair sat 14 apart and read as one colour).
    #[test]
    fn agent_kind_accents_are_mutually_distinct() {
        let k = &Settings::defaults().unwrap().agent_text.kinds;
        let all = [
            ("user_prompt", k.user_prompt),
            ("thinking", k.thinking),
            ("file_read", k.file_read),
            ("file_edit", k.file_edit),
            ("file_write", k.file_write),
            ("command", k.command),
            ("tool_invocation", k.tool_invocation),
            ("assistant_response", k.assistant_response),
            ("system", k.system),
            ("noise", k.noise),
        ];
        for (i, (a, x)) in all.iter().enumerate() {
            for (b, y) in &all[i + 1..] {
                let d2: i32 = (0..3).map(|c| (x[c] as i32 - y[c] as i32).pow(2)).sum();
                assert!(
                    d2 >= 45 * 45,
                    "{a} and {b} are too close ({:.1} < 45)",
                    (d2 as f32).sqrt()
                );
            }
        }
    }

    #[test]
    fn empty_dir_tints_refused() {
        let over: toml::Table = toml::from_str("[repo]\ndir_tints = []\n").unwrap();
        let err = Settings::with_overrides(over).unwrap_err();
        assert!(err.contains("dir_tints"), "{err}");
    }

    /// `[gpu] wait_timeout_secs` overrides from a launch config and is the
    /// limit the waits get; a limit of zero (every wait would fail) or past
    /// a day is refused at load, naming the key.
    #[test]
    fn gpu_wait_timeout_overrides_and_refuses_out_of_range() {
        assert_eq!(
            Settings::defaults().unwrap().gpu.wait_limit(),
            std::time::Duration::from_secs(60)
        );
        let over: toml::Table = toml::from_str("[gpu]\nwait_timeout_secs = 5\n").unwrap();
        assert_eq!(
            Settings::with_overrides(over).unwrap().gpu.wait_limit(),
            std::time::Duration::from_secs(5)
        );
        for bad in ["0", "86401"] {
            let over: toml::Table =
                toml::from_str(&format!("[gpu]\nwait_timeout_secs = {bad}\n")).unwrap();
            let err = Settings::with_overrides(over)
                .expect_err("an out-of-range wait limit must be refused");
            assert!(err.contains("wait_timeout_secs"), "{err}");
        }
    }

    #[test]
    fn gpu_frame_latency_overrides_and_refuses_out_of_range() {
        assert_eq!(Settings::defaults().unwrap().gpu.frame_latency(), 2);
        for ok in [1u32, 2, 3] {
            let over: toml::Table =
                toml::from_str(&format!("[gpu]\nframe_latency = {ok}\n")).unwrap();
            assert_eq!(
                Settings::with_overrides(over).unwrap().gpu.frame_latency(),
                ok
            );
        }
        for bad in ["0", "4"] {
            let over: toml::Table =
                toml::from_str(&format!("[gpu]\nframe_latency = {bad}\n")).unwrap();
            let err = Settings::with_overrides(over)
                .expect_err("out-of-range frame_latency must be refused");
            assert!(err.contains("frame_latency"), "{err}");
        }
    }

    #[test]
    fn override_merges_over_defaults() {
        let over: toml::Table =
            toml::from_str("[glyph_scene]\nclear_color = [1.0, 0.0, 0.0, 1.0]\n").unwrap();
        let s = Settings::with_overrides(over).unwrap();
        assert_eq!(s.glyph_scene.clear_color, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(s.quad_demo, Settings::defaults().unwrap().quad_demo);
    }

    #[test]
    fn unknown_override_key_is_an_error_naming_it() {
        let over: toml::Table =
            toml::from_str("[glyph_scene]\nclear_colour = [1.0, 0.0, 0.0, 1.0]\n").unwrap();
        let err = Settings::with_overrides(over).unwrap_err();
        assert!(
            err.contains("clear_colour"),
            "error should name the key: {err}"
        );
        let over: toml::Table = toml::from_str("[glyph_scen]\n").unwrap();
        let err = Settings::with_overrides(over).unwrap_err();
        assert!(
            err.contains("glyph_scen"),
            "error should name the section: {err}"
        );
    }

    #[test]
    fn ui_font_settings_default_override_validate_and_clamp() {
        let defaults = Settings::defaults().unwrap();
        assert_eq!(defaults.ui.ui_font_family, None);
        assert_eq!(defaults.ui.ui_font_weight, None);
        assert_eq!(defaults.ui.effective_ui_font_family(), None);
        assert_eq!(defaults.ui.effective_ui_font_weight(), None);
        assert_eq!(
            defaults.ui.resolved_ui_font_weight(),
            DEFAULT_UI_FONT_WEIGHT
        );

        let overrides: toml::Table =
            toml::from_str("[ui]\nui_font_family = \"  Inter  \"\nui_font_weight = 520.0\n")
                .unwrap();
        let configured = Settings::with_overrides(overrides).unwrap();
        assert_eq!(configured.ui.effective_ui_font_family(), Some("Inter"));
        assert_eq!(configured.ui.effective_ui_font_weight(), Some(520.0));
        assert_eq!(configured.ui.resolved_ui_font_weight(), 520.0);

        // Blank family string clears the override cleanly back to default bundled/OS sans.
        let blank_family: toml::Table = toml::from_str("[ui]\nui_font_family = \"   \"\n").unwrap();
        assert_eq!(
            Settings::with_overrides(blank_family)
                .unwrap()
                .ui
                .effective_ui_font_family(),
            None
        );

        // Boundary optical weights are accepted.
        for valid_weight in [
            MIN_UI_FONT_WEIGHT,
            DEFAULT_UI_FONT_WEIGHT,
            MAX_UI_FONT_WEIGHT,
        ] {
            let table: toml::Table =
                toml::from_str(&format!("[ui]\nui_font_weight = {valid_weight}\n")).unwrap();
            assert_eq!(
                Settings::with_overrides(table)
                    .unwrap()
                    .ui
                    .effective_ui_font_weight(),
                Some(valid_weight)
            );
        }

        // Out-of-range or non-finite weights are refused at load, naming the key.
        for invalid_weight in ["0.0", "99.9", "900.1", "-400.0", "nan", "inf"] {
            let table: toml::Table =
                toml::from_str(&format!("[ui]\nui_font_weight = {invalid_weight}\n")).unwrap();
            let err = Settings::with_overrides(table)
                .expect_err("out-of-range or non-finite ui_font_weight must be refused");
            assert!(err.contains("ui_font_weight"), "{err}");
        }

        // Programmatic clamping defends against direct field mutation.
        let mut mutated = defaults.ui;
        mutated.ui_font_weight = Some(50.0);
        assert_eq!(mutated.effective_ui_font_weight(), Some(MIN_UI_FONT_WEIGHT));
        mutated.ui_font_weight = Some(1200.0);
        assert_eq!(mutated.effective_ui_font_weight(), Some(MAX_UI_FONT_WEIGHT));
        mutated.ui_font_weight = Some(f32::NAN);
        assert_eq!(mutated.effective_ui_font_weight(), None);
        assert_eq!(mutated.resolved_ui_font_weight(), DEFAULT_UI_FONT_WEIGHT);
    }
}
