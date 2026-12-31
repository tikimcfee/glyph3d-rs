# Glyph App Protocol & Native GPU UI Architecture (`PROTOCOL.md`)

**Status:** Approved — ready for Stage 1 (synthesized from `01-app-surface-and-wire.md`, `02-kit-host-and-theme.md`, and cross-model reviews).  
**Scope:** Unifies standalone native GPU desktop tools, Stage-embedded panes, `cdylib` hot-reload surfaces, and multi-device remote vector UI streams (`glyph.ui.surface/v1`) on a single pure-Rust foundation inside `glyph3d-rs`—zero `egui`, zero `makepad`, zero `relax`.

> **Conventions:** Existing verified types in `glyph3d-rs` are referenced by their real crate paths; every proposed addition is tagged **`[NEW]`**. All protocol names, config paths, and wire schemas are portable and free of private hostnames or local paths.

---

## 1. Architecture & Core Invariants

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 3 — Authoring Kits & Declarative DSL (pure Rust, zero winit/wgpu)      │
│   glyph_ui::kit (GlyphApp, Canvas, 12 widgets)  |  UiTemplate  |  Future DSL │
│                          │                                                   │
│                 KitSurface<A: GlyphApp>  (1 adapter -> dyn AppSurface)       │
├──────────────────────────▼───────────────────────────────────────────────────┤
│ Layer 2 — Execution & Transport Hosts (1 protocol trait, 4 targets)          │
│   Standalone (glyph-app) | Stage Pane (glyph-host) | Dev cdylib | Remote UI  │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 1 — Pure Surface Contract (glyph_ui::surface [NEW])                    │
│   AppSurface (object-safe) | SurfaceEvent | SurfaceEnv | GrantedCapabilities │
│   WakeRequest / WakeHandle | SurfaceAction | SurfaceFrame | ResolvedTheme    │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 0 — GPU-Ready Vector Draw IR & Wire (glyph_ui::{draw,plugin_wire,wire})│
│   UiDrawList (UiRect, UiShadow, UiText[+style/+ellipsize/+fx],               │
│               UiClipRegion[+scroll_meta], UiHitBox, [+UiCustomPass])         │
│   glyph.ui.surface/v1 framing ([len:u32 LE][kind:u8][body])                  │
└──────────────────────────────────────────────────────────────────────────────┘
```

### Crate Dependency Graph

```
glyph-unicode, serde, serde_json (+ optional flate2 via feature `wire-deflate`)
  └──> glyph-ui          (Layer 0 + Layer 1 + Layer 3 kit/theme/audit/inspect/wire; NO GPU/OS/I/O)
         ├──> glyph-compose (wgpu Slug + shapes + dynamic FieldParams + Stage 4d custom pass)
         ├──> glyph-app     (thin standalone host: winit 0.30, wgpu 30, clap, libc watcher; NO glyph-host)
         └──> glyph-host    (Stage: HostProvider::AppSurface + HostProvider::RemoteUi)
glyph-port stays FREE of glyph-ui (stagectl never rebuilds on UI changes; wire grammar is shared).
glyph3d-native stays FREE of glyph-app (`cargo glyph gate cargo-check-no-ui` remains 100% green).
```

### Non-Negotiable Invariants

1. **Zero `winit`, zero `wgpu`, zero `std::time::Instant` in app/protocol code.** All timing enters via host-supplied `dt_secs: f32` and monotonic `timestamp_ms: u64`, guaranteeing deterministic replay in `UiTape` / `SurfaceTestHarness` across local and remote runs.
2. **One protocol trait, one ergonomic kit adapter.** Layer 1 `AppSurface` is object-safe (`Box<dyn AppSurface>`) and universal across all four host modes. Layer 3 `GlyphApp` bridges directly onto `AppSurface` via `KitSurface<A>`, so any `GlyphApp` runs standalone (`glyph-app`), embedded in Stage (zero extra GPU context), hot-reloaded (`cdylib`), or streamed over `glyph.ui.surface/v1` without code changes.
3. **Strict 0 Hz idle.** Hosts park in `ControlFlow::Wait` on `WakeRequest::Idle`, arm one-shot timers on `WakeRequest::AfterMs`, and suspend continuous `NextFrame` ticks whenever `visible == false` (and pause background pollers / cursor blink on `Focus { focused: false }`). Identical frames skip present (local) and wire send (remote) via `DamageTracker`.
4. **No `Android.Context()` god-object.** Capabilities are explicit, orthogonal, opt-in POD structs (`CapabilityRequest` → `GrantedCapabilities`). Neither `wgpu::Device`, `winit::Window`, nor compositor pipeline internals (`AnalyticSlug` vs `CachedAtlas`, GLES quirks) are ever exposed to surfaces.
5. **Layout vs. paint separation.** Layout-affecting typography (`UiText::style: Option<TextStyle>`) and host-authoritative truncation (`UiText::ellipsize`) are strictly separate from paint-only GPU text parameters (`UiTextFx`). Weight quantization (`FontMetricsSnapshot::quantized_weights`) is shared so producer and host never drift on carets, ellipses, or hit boxes.
6. **Stage output-neutrality & golden-gate isolation.** Stage's existing chrome continues using `pub(crate) UiCanvas` and `AuditConfig::strict()` defaults (`check_contrast: false`). `glyph-config` (`config/defaults.toml`) and `cargo glyph test render` baselines remain byte/pixel-identical throughout Stages 1–4.
7. **Declarative DSL stays strictly above Layer 1.** `UiTemplate` and any future SwiftUI-like reactive DSL live at Layer 3 and compile down to `AppSurface` / `UiDrawList`; no widget tree, DOM, CSS cascade, or layout AST crosses the wire.

---

## 2. Layer 0 & Layer 1 Rust Contracts (`glyph-ui`)

### 2.1 Layer 0: Draw IR Extensions (`glyph_ui::draw` & `glyph_ui::plugin_wire`)

All new fields use `#[serde(default, skip_serializing_if = ...)]` for byte-identical backward compatibility:

- **Promoted `pub` geometry helpers (`glyph_ui::draw`, re-exported in `glyph_ui::kit::geom`):**
  `intersect_rects`, `clip_to_bounds`, `text_y_centered`, `safe_radius`, `safe_border`, `clean_finite`, `clean_color`, plus `rect_contains_pt(r, x, y) -> bool` `[NEW]`. (`UiCanvas` remains `pub(crate)`.)
- **`UiText` additions `[NEW]`:**
  - `pub style: Option<TextStyle>` — layout-affecting typography reusing existing `glyph_ui::text_measure::TextStyle` (`None` == monospace Regular, identical to today). Animating `weight` per frame is **forbidden**; both producer and host snap `weight` to `FontMetricsSnapshot::quantized_weights` when non-empty.
  - `pub ellipsize: bool` — when `true` and `max_width` is `Some(w)`, host `glyph-compose` truncates on a grapheme boundary with a trailing `…` instead of dropping trailing glyphs silently.
  - `pub fx: Option<UiTextFx>` — strictly paint-only GPU text parameters: `{ dilate_px: Option<f32> [-0.5..=1.5], softness: Option<f32> [0.8..=2.0], gamma: Option<f32> [0.5..=2.5], offset_px: Option<[f32; 2]> [-16.0..=16.0] }`.
- **`UiClipRegion` additions `[NEW]`:**
  - `pub scroll_meta: Option<ScrollViewportMeta>` — opt-in Tier-2 host-local scroll physics metadata (`scroll_id: u32`, `committed_offset: [f32; 2]`, `content_size: [f32; 2]`, `prebuffer_px: [f32; 2]`, `axes: u8`).
  - `pub custom_passes: Vec<UiCustomPass>` (also `UiDrawList::custom_passes: Vec<UiCustomPass>`) — Stage 4d sandboxed WGSL fragment passes.
- **`validate_surface_frame(&SurfaceFrame)` `[NEW]` in `glyph_ui::plugin_wire`:**
  Budgets primitive counts across **`main + overlay` combined** against existing caps (`<= 4,096` rects+shadows, `<= 4,096` texts, `<= 65,536` total text bytes, `<= 2,048` hit boxes, `<= 64` clips, `<= 16,384 px` canvas), plus `<= 8` distinct `(dilate_px, softness, gamma)` `UiTextFx` tuples per frame, `<= 8` `UiCustomPass`es (`<= 4` `fallback_rects` each, finite params), and printable non-control UTF-8 (`<= 256 B`) on `UiHitBox::id`.

### 2.2 Layer 1: `AppSurface`, `SurfaceEvent`, `SurfaceEnv`, and `WakeHandle` (`glyph_ui::surface` `[NEW]`)

```rust
pub trait WakeSink: Send + Sync + 'static { fn wake(&self); }

#[derive(Clone)]
pub struct WakeHandle(Arc<dyn WakeSink>);
impl WakeHandle {
    pub fn new(sink: impl WakeSink) -> Self { Self(Arc::new(sink)) }
    pub fn wake(&self) { self.0.wake(); }
}

/// Canonical keyboard modifiers shared by Layer 1 (`surface`) and Layer 3 (`kit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMods {
    #[serde(default)] pub shift: bool,
    #[serde(default)] pub ctrl: bool,
    #[serde(default)] pub alt: bool,
    #[serde(default)] pub super_key: bool,
}
impl KeyMods {
    /// True for Ctrl on Linux/Windows or Super (Cmd) on macOS.
    #[must_use] pub const fn primary(self) -> bool { self.ctrl || self.super_key }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceDescriptor {
    /// Stable dot/hyphen ID (Wayland `app_id`, X11 `WM_CLASS`, per-app config stem, remote ID).
    pub app_id: String,
    pub title: String,
    pub initial_size: (u32, u32),
    pub min_size: (f32, f32),
    pub takes_key_focus: bool,
    /// Compiled-in theme identity default (resolved by host against desktop base truth).
    #[serde(default)]
    pub default_theme: ThemePreference,
    /// Explicit opt-in capability requests (host grants subset in `SurfaceEnv::caps`).
    #[serde(default)]
    pub capabilities: CapabilityRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceMetrics {
    pub logical_size: (f32, f32), // 1.0..=16_384.0
    pub scale_factor: f32,        // physical_px / logical_px
    pub physical_px: (u32, u32),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FontMetricsSnapshot {
    pub metrics_gen: u32,             // Echoed in UiFrameHeader::metrics_gen (0 = unspecified)
    pub mono_char_aspect: f32,        // From StageCompositor::font().aspect
    pub base_font_px: f32,
    pub line_height_ratio: f32,
    pub ascent_ratio: f32,
    pub proportional_available: bool, // Remote v1 proportional uses host max_width + ellipsize
    /// Discrete OpenType `wght` tiers (e.g. `[400, 600, 700]` on cached-atlas hosts; empty = continuous).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quantized_weights: Vec<u16>,
}

/// Complete host-resolved theme snapshot carried in `SurfaceEnv`, `HelloAck`, and `ThemeUpdate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedTheme {
    #[serde(default = "default_theme_schema_ver")] pub schema_ver: u16, // currently 1
    #[serde(default)] pub preset_name: String,
    #[serde(default)] pub tokens: ThemeTokens,        // Every ThemeTokens field gets #[serde(default)]
    #[serde(default = "default_clear_color")] pub clear_color: [f32; 4],
}

/// Immutable plain-data host snapshot passed to `AppSurface` (Serializable for cdylib/remote).
/// Zero host handles, zero I/O, zero service locators.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceEnv {
    pub metrics: SurfaceMetrics,
    pub font: FontMetricsSnapshot,
    pub caps: GrantedCapabilities,
    pub theme: ResolvedTheme,
    pub desktop_theme_name: String,
    pub theme_pref: ThemePreference,
    pub focused: bool,
    pub visible: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WakeRequest {
    #[default]
    Idle,                // Strict 0 Hz idle (ControlFlow::Wait)
    AfterMs { ms: u32 }, // One-shot timer clamped 1..=60_000 ms (ControlFlow::WaitUntil)
    NextFrame,           // Negotiated pace_hz while visible (snapped if prefers_reduced_motion)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorIcon { #[default] Default, Pointer, Text, ResizeEw, ResizeNs, Grab, Grabbing }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SurfaceAction {
    SetTitle { title: String },
    SetUrgent { urgent: bool },
    SetCursor { icon: CursorIcon },
    SetImeCursorArea { rect: [f32; 4] },
    /// Gesture-gated (Section 4.3); max 32 KiB UTF-8 inline, <= 1 per control packet.
    CopyClipboard { text: String, #[serde(default)] primary: bool },
    /// Gesture-gated + scheme allowlist (`https://`, `http://`, `file://`; max 2048 B).
    OpenUri { uri: String },
    /// User changed theme preference (e.g. in SettingsModal); host persists/resolves & pushes ThemeUpdate.
    SetThemePreference { pref: ThemePreference },
    /// User toggled unfocused background-poller pause (e.g. in SettingsModal); host persists per-app pref.
    SetPauseWhenUnfocused { pause: bool },
    /// Stage 4d opt-in WGSL fragment shader registration (only if `custom_shader.supported`).
    RegisterShader(CustomShaderDef),
    UnregisterShader { id: ShaderId },
    RequestClose,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SurfaceStep {
    pub dirty: bool,
    pub wake: WakeRequest,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<SurfaceAction>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SurfaceFrame {
    pub main: UiDrawList,
    /// Modal/popover layer strictly above `main` (depth-isolated HUD layer 2 standalone;
    /// z-lifted above `main` and below `z::TITLE` on Stage 3D slabs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<UiDrawList>,
    /// Optional sRGB background clear (`None` defaults to `env.theme.clear_color`, NOT `bg_panel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_color: Option<[f32; 4]>,
    #[serde(default)]
    pub wake: WakeRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceButton { Left, Right, Middle, Other(u16) }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceScrollUnit { #[default] Lines, Pixels }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfaceEvent {
    Configure { serial: u64 },
    FontMetricsChanged,
    ThemeChanged,
    Focus { focused: bool },
    Visibility { visible: bool },
    PointerMove {
        x: f32, y: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")] hit_id: Option<String>,
        #[serde(default)] frame_seq: u32,
        #[serde(default)] mods: KeyMods,
    },
    PointerLeave,
    PointerButton {
        button: SurfaceButton, pressed: bool, x: f32, y: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")] hit_id: Option<String>,
        #[serde(default)] click_count: u8, // 1=single, 2=double, 3=triple; 0 on release
        #[serde(default)] frame_seq: u32,
        #[serde(default)] mods: KeyMods,
    },
    /// `+dy` ALWAYS scrolls downward through content. `timestamp_ms` is monotonic host ms
    /// (live wall-clock ms or `UiTape` virtual ms) for deterministic rapid-flick acceleration.
    Scroll {
        x: f32, y: f32, dx: f32, dy: f32,
        #[serde(default)] unit: SurfaceScrollUnit,
        #[serde(default)] timestamp_ms: u64,
        #[serde(default)] mods: KeyMods,
    },
    /// Tier-2 host-accelerated scroll viewport reconciliation.
    ScrollSync { scroll_id: u32, offset: [f32; 2], settling: bool },
    /// W3C `KeyboardEvent.key`/`code` strings; `text` is direct per-keystroke char (incl. AltGr/Option).
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] text: Option<String>,
        pressed: bool,
        #[serde(default)] repeat: bool,
        #[serde(default)] mods: KeyMods,
    },
    /// Committed OS IME string (distinct from `Key::text`; inline cap 32 KiB UTF-8).
    ImeCommit { text: String },
    /// Host-mediated clipboard paste (inline cap 32 KiB UTF-8).
    Paste { text: String },
    /// Host animation or `AfterMs` timer tick (strictly finite `dt_secs > 0.0`).
    Tick { dt_secs: f32 },
    /// App-owned worker thread signaled `WakeHandle::wake()`.
    Wake,
    /// Host reply (or device-loss invalidation) for `RegisterShader`.
    ShaderStatus { id: ShaderId, ok: bool, #[serde(default)] error: Option<String> },
    CloseRequested,
}

/// Core object-safe display-server-agnostic UI surface trait.
pub trait AppSurface: Send {
    fn describe(&self) -> SurfaceDescriptor;
    fn on_attach(&mut self, env: &SurfaceEnv, wake: WakeHandle) -> SurfaceStep {
        let _ = (env, wake);
        SurfaceStep { dirty: true, ..SurfaceStep::default() }
    }
    fn on_event(&mut self, event: SurfaceEvent, env: &SurfaceEnv) -> SurfaceStep;
    /// `&mut self` synchronizes derived layout caches (e.g. ScrollState bounds) without a separate
    /// hook; MUST be idempotent if called twice without intervening events (checked by test harness).
    fn render(&mut self, env: &SurfaceEnv) -> SurfaceFrame;
    /// MUST join/stop any worker threads holding `WakeHandle` before returning (C-ABI unload safety).
    fn on_detach(&mut self) {}
}
```

### 2.3 Narrow `SurfaceCapabilities` & Opt-In GPU Escape Hatch (`[NEW]`)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceColorSpace { #[default] Srgb, DisplayP3, GrayscaleEink }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayCapabilities {
    pub max_fps: u16,               // Negotiated ceiling (1..=1000)
    pub color_space: SurfaceColorSpace,
    pub input_modes: u16,           // 1=Pointer, 2=Keyboard, 4=Touch, 8=Hover, 16=Ime
    pub prefers_reduced_motion: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShaderCapability {
    pub supported: bool,            // Stage 4d; local/trusted allowlist only
    pub max_shaders: u8,            // 0..=4
    pub max_passes_per_frame: u8,   // 0..=8 (uniform block is fixed 64 B = 4 x vec4<f32>)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextFxCapability {
    pub supported: bool,            // Paint-only UiTextFx (dilate_px, softness, gamma, offset_px)
    pub animated: bool,             // True when per-frame Fx updates are cheap; false on cached/e-ink
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderCapabilities {
    pub color_emoji: bool,
    pub proportional_text: bool,
    pub shadows: bool,
    pub max_clips: u16,             // <= MAX_PLUGIN_CLIPS (64)
    pub local_scroll_physics: bool, // Tier-2 ScrollViewportMeta
    pub custom_shader: ShaderCapability,
    pub text_fx: TextFxCapability,
}

pub mod service_flags {
    pub const CLIPBOARD_WRITE: u32    = 1 << 0; // Gesture-gated
    pub const OPEN_URI: u32           = 1 << 1; // Gesture-gated + scheme allowlist
    pub const IME_CURSOR_AREA: u32    = 1 << 2;
    pub const CURSOR_ICON: u32        = 1 << 3;
    /// Opt-in for continuous intra-box coordinates (sliders, tooltips, text-area I-beam),
    /// coalesced to <= 1 PointerMove per pace_hz. Default (0) sends hover-boundary + drag only.
    pub const RAW_POINTER_MOTION: u32 = 1 << 4;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityRequest {
    #[serde(default)] pub custom_shaders: u8,
    #[serde(default)] pub text_fx: bool,
    #[serde(default)] pub local_scroll_physics: bool,
    #[serde(default)] pub services: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantedCapabilities {
    pub display: DisplayCapabilities,
    pub render: RenderCapabilities,
    pub services: u32,              // Request & host policy
}
```

#### GPU Lowering & Sandboxing Rules (`glyph-compose`)

1. **Stage 1–3 Baseline (Zero Custom Shaders Needed):** Caret glows, focus halos, and elevation shadows compose out of existing `UiShadow` + `UiRect`, working identically across desktop, mobile, e-ink, and remote links.
2. **Stage 4a Typography & Paint-Only `UiTextFx`:**
   - `UiText::style: Some(s)` routes through a new shaped/weighted emit path in `glyph-compose` (reusing `shaped_emit.rs` / `shaped_measure.rs`), snapping `weight` to `FontMetricsSnapshot::quantized_weights` on cached-atlas hosts.
   - `UiText::ellipsize: true` truncates on a grapheme boundary with `…` at `max_width`.
   - `FrameBuffers::field_params_buf` (`@group(0) @binding(1)`) becomes a **dynamic-offset `FieldParams` ring `[NEW]`** (slot `0` = frame default, so `fx: None` stays a single batched `FieldText` draw; `<= 8` distinct tuples per frame). `offset_px` applies directly to `ItemParamsGpu::origin_{x,y}` with zero extra draws.
3. **Stage 4d Sandboxed WGSL `UiCustomPass` (Opt-In Procedural Shaders):**
   - `CustomShaderDef { id: ShaderId, wgsl_body: String (<= 16 KiB), blend: PremulAlpha | Additive }` defines ONLY pure helpers and `fn eval_custom(uv: vec2<f32>, local_px: vec2<f32>, size_px: vec2<f32>, u: CustomUniform) -> vec4<f32>`.
   - `UiCustomPass { shader_id, rect: [f32; 4], z: f32, order: BeforeText | AfterText, params: [[f32; 4]; 4], fallback_rects: Vec<UiRect> (0..=4) }`.
   - **Host-prepended wrapper:** Reuses `DrawUniform` (`@group(0) @binding(0)`) + 64 B dynamic-offset `CustomUniform` (`@group(1) @binding(0)` — zero storage buffers, GLES 3.1 / Metal / Vulkan compatible); fixed vertex shader projects identically in 2D HUD and 3D Stage slabs; fixed fragment wrapper enforces oriented `FLAG_CLIP`, `FLAG_DEBUG_OVERDRAW`, clamp `[0, 1]`, slab opacity, and `premul_out()`.
   - **Static `naga` gate:** Zero extra globals/bindings/entry points, AND **rejects `naga::Statement::Loop` outright** (since `naga` lowers all `for`/`while`/`loop` to `Statement::Loop` without trip-count verification), guaranteeing O(1) fragment runtime and zero GPU TDR risk.
   - **Off-frame compile & device-loss recovery:** `naga` check + `wgpu::Device::create_render_pipeline` (under `with_validation_error_scope`) run on a background worker thread so Stage's render thread never stalls (rendering `fallback_rects` until `ShaderStatus { ok: true }` arrives). Host retains validated WGSL to recompile automatically or signal `ShaderStatus { ok: false, error: Some("device_lost") }` after device loss.
   - **Render pass order:** `Plan` adds `Cmd::CustomPass` `[NEW]` (`BeforeText` after `Cmd::Shapes`; `AfterText` after `Cmd::FieldText` / `Cmd::CellsCached` with `PipeMode::NoDepthWrite`).

---

## 3. Layer 3 Authoring Kit (`glyph_ui::kit`), `glyph-app`, and Single-Truth Theming

### 3.1 `glyph_ui::kit` — Pure-Rust Immediate-Mode Kit (Zero `winit`, Zero `wgpu`)

Lives in `glyph-ui/src/kit/` (planned Stage 1b, re-exported via `pub mod kit;`).

#### Core Primitives & Anti-Footgun Guarantees

- **`FrameCtx<'a>` & `BuiltFrame<L>` (`kit::frame`):**
  ```rust
  pub struct BuiltFrame<L = ()> { pub main: UiDrawList, pub modal: Option<UiDrawList>, pub layout: L }
  pub struct FrameCtx<'a> {
      pub viewport: (f32, f32),
      pub theme: &'a ThemeTokens,
      pub clear_color: [f32; 4],
      pub active_theme_name: &'a str,
      pub desktop_theme_name: &'a str,
      pub theme_pref: &'a ThemePreference,
      pub has_app_patch: bool,
      pub hovered: Option<&'a str>,
      pub focused: bool,
      pub caps: GrantedCapabilities,         // Connects Layer 1 capabilities to Canvas!
      pub pause_when_unfocused: Option<bool>,
  }
  ```
- **Clip-Stack-Safe `Canvas<'a>` (`kit::canvas`):**
  - Constructed via `Canvas::from_ctx(ctx)` (inherits `theme`, `hovered`, and `caps`) or `Canvas::new(bounds, theme).with_hover(hovered)`. Every interactive widget calls `self.is_hovered(id)` internally—zero manual `hov` closures.
  - All primitives pass through `clean_color`, `safe_radius`, `safe_border`, and finite/positive guards (making `NonFiniteDraw` and `ZeroSizeDraw` impossible).
  - **Lossless nested clip stack (`with_clip`):** Replaces free-floating `begin_clip`/`end_clip`. Nesting intersects `inner` with `outer`, flushes `outer` cleanly, renders `inner`, and resumes a fresh `UiClipRegion` for `outer` so siblings never escape clipping. Standard widgets never open clips internally; only `ScrollBox` and explicit `with_clip` clip.
  - **Capability-gated escape-hatch helpers on `Canvas`:**
    - `canvas.text_styled(pos, text, color, style, max_width, ellipsize, fx, z)`: strips `fx` automatically if `!caps.render.text_fx.supported`.
    - `canvas.custom_pass(pass: UiCustomPass)`: respects active clip stack; if `!caps.render.custom_shader.supported`, immediately emits `pass.fallback_rects` as sanitized `UiRect`s.
    - `canvas.scroll_box_with_id(scroll_id: Option<u32>, viewport, content_h, scroll, body)`: attaches `ScrollViewportMeta` automatically when `caps.render.local_scroll_physics == true`.
  - **Semantic Z-layers (`kit::z`):** `BG = 0.00`, `CARD = 0.04`, `CARD_HEADER = 0.06`, `CONTROL = 0.10`, `CONTENT = 0.14`, `FLOATING = 0.22`, `SCROLLBAR = 0.30`; modals: `MODAL_SCRIM = 0.05` .. `MODAL_SCROLLBAR = 0.30`.
- **Oklab Contrast Calibration (`kit::style`) & Opt-In Two-Tier Audit (`glyph_ui::audit`):**
  - `rich_button_fill(base, hovered)` caps Oklab `L` (`0.49` idle / `0.54` hover) and steps down until `contrast_ratio(BUTTON_INK_LIGHT) >= 4.5` across all 12 themes and high-chroma accents. `ensure_contrast(fg, bg, 4.5)` calibrates `SemanticColors::{success, warning}`, `tinted_btn_style`, and active `chip_style` after compositing translucent fills over `bg_panel`.
  - **`AuditKind::LowContrast` `[NEW]`:** Opt-in (`AuditConfig::with_contrast_audit()`, default `false` on `default()` and `strict()` so Stage tests stay untouched). Enforces **two tiers** (`4.5` primary text / `2.8` muted text matched via `AuditConfig::for_theme(theme)` + `with_canvas_bg(clear_color)`) using a zero-heap-allocation 8-entry stack buffer for translucent overlay compositing—passing all 12 curated Stage presets (whose `text_muted` on `bg_raised` ranges down to `2.92` on `solarized_dark`) while catching real contrast defects.
- **First-Frame-Safe `ScrollBox` & Deterministic `ScrollInput`:**
  - `ScrollState::live_view_top_px(&self, content_h, viewport_h) -> f32` `[NEW]` eliminates the 0 Hz first-frame bottom-anchor bug (and removes two-pass `--capture` hacks).
  - `ScrollState::on_line_delta_ms(&mut self, lines_y: f32, now_ms: u64) -> bool` `[NEW]` enables deterministic rapid-flick acceleration without `std::time::Instant` (existing `on_line_delta(lines, Instant)` stays intact for Stage).
  - `ScrollInput::{Pixel(f32), Line { lines: f32, now_ms: u64 }}` enforces universal content-space sign (`+dy`/`+lines` = scroll down) and `apply_to(&mut ScrollState)` automatically handles `Top` vs `Bottom` anchors.
  - `ScrollMetrics::{contains, sync}` + `Canvas::scroll_box` + `resolve_content_height(viewport, measure)`.
- **Layout & Focus Helpers:**
  - `RowCursor` (`take_right`, `take_left`, `take_remaining`) prevents sibling `InteractiveOverlap` by construction.
  - `WrapRow` (`next`, `measure_height`) shares one wrapping rule between measurement and paint.
  - `FocusManager<F>` (`focus`, `blur`, `route_click`) + `KeyInput { logical_key: LogicalKey, text: Option<String>, mods: KeyMods }` + `translate_text_edit_key` / `apply_text_edit` / `apply_ime_commit` (AltGr/Option safe: accepts printable `key.text` whenever `!mods.primary()`).

#### The 12 Standard Widgets (YAGNI Discipline — Zero Internal Clips)

| # | Widget (`glyph_ui::kit`) | Core API |
|---|---|---|
| 1 | **`Button`** | `canvas.button(rect, hit_id, label, tone: ButtonTone, disabled)` — `Solid`/`Subtle`/`Tinted`/`Ghost`, Oklab WCAG-AA fills |
| 2 | **`ConfirmButton` + `ConfirmState<K>`** | `canvas.confirm_button(&mut row, prefix, idle_lbl, ok_lbl, armed, gap)` (`<prefix>:req/:cancel/:ok`) + `ConfirmState::handle_hit` |
| 3 | **`TogglePill`** | `canvas.toggle_pill(rect, hit_id, label, active, tone)` — capsule switch or labeled toggle chip |
| 4 | **`ChoiceStrip`** | `canvas.choice_strip(rect, items, ChoiceStyle::{Tabs, Segmented}, wrap)` — merges `TabBar` + `SegmentedChoice` |
| 5 | **`TextInput`** | `canvas.text_input(rect, hit_id, &TextInputState, placeholder, focused)` — grapheme caret windowing |
| 6 | **`Card`** | `canvas.card(rect, title, accent_stripe) -> inner_rect` — panel + optional header strip & accent stripe |
| 7 | **`StatusBadge`** | `canvas.status_badge(rect, label, tone, dot)` — WCAG-calibrated badge + optional status dot |
| 8 | **`Banner`** | `canvas.banner(rect, tone, msg, action, dismiss_hit)` — full-width `RowCursor` notification strip |
| 9 | **`DataTable`** | `SolvedColumns::solve(x, w, &[ColumnSpec])` (priority-dropping) + `table_header` + `table_row_frame`; composes inside `ScrollBox` |
| 10 | **`SegmentedBar` (+ `meter_bar`)** | `canvas.segmented_bar(rect, segments, reserve_marker)` + 1-segment `canvas.meter_bar(...)` helper |
| 11 | **`ModalShell`** | `canvas.modal_shell(prefix, title, size, border) -> ModalGeom { card, body, footer }` (scrim, `UiShadow`, Close button) |
| 12 | **`SettingsModal`** | `build_settings_modal(&SettingsModalView::from_ctx(...), theme, viewport)` + `parse_settings_hit` (Desktop follow modes, 12 swatches, optional pause toggle, app extra rows, shortcuts). Distinct from Stage's `glyph_ui::settings::build_settings`. |

### 3.2 `GlyphApp` ↔ `AppSurface` Bridge (`KitSurface<A>`) & `glyph-app` (Planned Stage 2)

- **`GlyphApp` (`glyph_ui::kit::app` `[NEW]`, re-exported by `glyph_app`):** Strongly typed ergonomic trait (`type Event: Debug + Send + 'static`, `type Layout: Default`, `build_frame(&self, ctx: &FrameCtx<'_>) -> BuiltFrame<Self::Layout>`, `on_click`, `on_background_click`, `on_key`, `on_ime_commit`, `on_scroll`, `on_worker_event`, `on_focus`, `on_shutdown`, `sync_layout`, `default_theme_preference`, `capabilities`).
- **`HostCtx<E>`:** Pure host control handle owning `EventSink<E>`, `ThemeState`, `pause_when_unfocused`, and `Vec<Weak<FocusPoller>>`. `handle_settings_action(act, &mut open) -> Option<String>` applies theme changes (emitting `SurfaceAction::SetThemePreference`), syncs all registered `FocusPoller`s on pause toggles, and returns `Some(extra_id)` so app-specific rows are never swallowed.
- **`KitSurface<A: GlyphApp>` (implements `AppSurface` `[NEW]`):**
  - Creates `mpsc::channel::<A::Event>()` in `on_attach`; `EventSink::send` pushes + calls `WakeHandle::wake()`.
  - Translates `SurfaceEvent` → `GlyphApp` callbacks (`PointerButton::click_count >= 2` → `is_double`; `Key { pressed: true }` → `kit::KeyInput`; `Scroll` → `ScrollInput`; `Focus` → updates registered `FocusPoller`s + `app.on_focus`; `Wake` → drains worker channel).
  - Inside `render(&mut self, env)`, constructs `FrameCtx` from `env`, builds `BuiltFrame`, calls `app.sync_layout(&built.layout)`, and emits `SurfaceFrame { main, overlay: modal, clear_color: Some(env.theme.clear_color), wake }`.
- **Standalone host crate (`glyph-app`, `[NEW]` in Stage 2; `default = ["windowed", "cli"]`, `--no-default-features` headless):**
  - **One unified runner:** `glyph_app::run_surface(Box<dyn AppSurface>, &HostCliArgs)` drives the `winit 0.30` (`ControlFlow::Wait`) + `wgpu 30` (`StageCompositor`) event loop, Wayland `app_id` / X11 `WM_CLASS`, IME, 360 ms double-click, live `WindowRenderer::reload_font` + `char_aspect` re-stamp, and single-pass headless `--capture <out.png>`. `glyph_app::run(app: impl GlyphApp + 'static, cli)` wraps `KitSurface::with_fixture(app, cli.fixture)` (restoring persisted `pause_when_unfocused` when `!cli.fixture`) directly into `run_surface`.
  - **`HostCliArgs` (`clap::Args` mixin):** `--size <WxH>`, `--theme <preset>`, `--fixture` (`HostCliArgs::fixture_default()`), `--capture <PNG>`.
  - **Reusable workers (`glyph_app::workers`):** `FocusPoller` (blocks on `mpsc::recv()` when paused = 0% CPU; auto-controlled by `HostCtx::register_poller`) and `ConfigFileWatch` (synchronous `(mtime, len)` tracker for app config files).
  - **Canonical template (`glyph-app/examples/hello_app.rs`):** ~95-LOC complete app with `RowCursor`, `ConfirmButton`, `TextInput`, bottom-anchored `ScrollBox`, `SettingsModal`, `--capture`, and `AppTestHarness` strict + two-tier contrast test.

### 3.3 Single Theme Truth + Per-App Identity (`ThemePreference`)

- **Shared pure parser (`glyph_ui::theme` `[NEW]`):**
  - `ThemePatch` (16 optional token overrides + `ThemePatch::accent(color)` + `apply_to`), `ThemePreference::{FollowDesktop, FollowWithPatch { patch }, Preset { name, patch }}` — both **without** `deny_unknown_fields` (`#[serde(default)]` for wire & version forward-compatibility).
  - `DesktopThemeBase { preset_name, tokens, clear_color, font_family, font_weight }` + **`resolve_desktop_theme_json(&serde_json::Value) -> Result<DesktopThemeBase, String>`** shared by BOTH `glyph-host` and `glyph-app` (zero config merge drift).
- **Precedence chain (highest → lowest):**
  1. **Ephemeral CLI `--theme <preset>`:** Process-local only; never persisted; suspends desktop reload.
  2. **Per-app preference:** `$XDG_CONFIG_HOME/glyph3d/apps/<app_id>.toml` (atomic `0o600` tmp+rename owned exclusively by `<app_id>`), falling back to `SurfaceDescriptor::default_theme`.
  3. **Desktop base truth:**
     - *Mounted in Stage or Remote:* Pushed by the host in `SurfaceEnv::theme` / `ThemeUpdate`; local `stage.json` file watcher is **disabled** (zero double-sourcing or host-disk leakage).
     - *Standalone `glyph-app`:* Read-only watch of `$XDG_CONFIG_HOME/glyph3d/stage.json` (overridable via `GLYPH_DESKTOP_THEME_PATH` for isolated testing). A ~90-LOC self-contained `libc` `inotify`/`kqueue` watcher monitors the **parent directory** (surviving atomic `tmp + rename` saves), caps reads at `1 MiB`, deduplicates raw bytes (0 idle wakeups), and triggers `WindowRenderer::reload_font` + `char_aspect` update if desktop font family/weight changed. **Stage is the strict single writer of `stage.json`.**
  4. **Built-in fallback:** `THEME_PRESETS[0]` (`"dark"`).
- **Fixture & golden isolation:** `--fixture` and test harnesses never touch disk (`stage.json` or `apps/<id>.toml`), booting deterministically from `DesktopThemeBase::builtin_dark()`.

---

## 4. Hosting Adapters, Open Wire Protocol (`glyph.ui.surface/v1`), & Multi-Device Matrix

### 4.1 Four Hosting Modes, One `AppSurface`

| Mode | Host Adapter | Compositor Entry | Extra GPU Contexts | `WakeHandle` Backing |
|---|---|---|---|---|
| **1. Standalone App** | `glyph-app::run_surface` | `StageCompositor` + `HudLayerDraw` (layer 1=`main`, layer 2=`overlay`) | 1 (app-owned) | `winit::EventLoopProxy<()>` |
| **2. Embedded Stage Pane** | `HostProvider::AppSurface` `[NEW]` (`ContentKind::UiTree`) | `WindowContent::Ui(&main)` + z-lifted `overlay` (`< z::TITLE`) | **0** (shares Stage GPU + atlas) | Stage wake callback |
| **3. Dev Hot-Reload (`cdylib`)** | `PLUGIN_KIND_APP_SURFACE = 3` `[NEW]` (`glyph-plugin-abi` v2) | Same as Mode 1 or 2; JSON bytes via `HostWriteFn` | **0** | `HostWakeFn` C-ABI callback `[NEW]` |
| **4. Remote Vector UI** | `HostProvider::RemoteUi` `[NEW]` or thin `glyph-viewer` `[NEW]` | Same `StageCompositor` | 1 on viewer, **0 on producer** | Server `Condvar` / `eventfd` |

**Dev `cdylib` ABI (`glyph-plugin-abi` `[NEW]`):** Keeps `PLUGIN_ABI_VERSION = 2`, 128-bit BLAKE3 `AbiDigest`, `HotTable` (`HotHandle(u64)`), and `HostWriteFn`. Adds opcodes `OP_SURFACE_CREATE = 10`, `EVENT = 11`, `RENDER = 12`, `DESTROY = 13`, optional `SNAPSHOT = 14` / `RESTORE = 15`, plus `glyph_surface_attach_wake(handle: u64, ctx: *mut c_void, cb: HostWakeFn) -> i32`. `OP_SURFACE_DESTROY` calls `on_detach()`, which MUST join all worker threads holding `WakeHandle` before `dlclose`.

### 4.2 Open Wire Protocol (`glyph.ui.surface/v1`, `glyph_ui::wire` `[NEW]`)

- **Transport:** Fleet Data Plane (`<bus_dir>/data.sock`, QUIC mTLS, protocol `glyph.ui.surface/v1`), local Unix socket, or loopback TCP (`127.0.0.1` / `[::1]` only).
- **Framing (identical grammar to `glyph-port::remote`):** `[len: u32 LE][kind: u8][body: (len - 1) bytes]`
  - `kind = 0x01`: JSON control (`UiControlMsg`, UTF-8, `wire_len <= 64 KiB`).
  - `kind = 0x02`: *Reserved* (`glyph-port::remote` pixel `TileBatch` — zero collision).
  - `kind = 0x03`: Vector UI Frame — JSON (`[UiFrameHeader: 20 B LE][UTF-8 SurfaceFrame JSON]`).
  - `kind = 0x04`: Vector UI Frame — Deflate (`[UiFrameHeader: 20 B LE][raw RFC 1951 Deflate]`, negotiated in `HelloAck`, optional feature `wire-deflate`).
- **20-byte `UiFrameHeader` (LE):** `frame_seq: u32` (monotonic 1, 2, ...), `metrics_gen: u32`, `ack_configure: u64` (`Configure::serial`), `uncompressed_len: u32` (checked `<= max_decoded_bytes` before inflating `0x04`).
- **Control messages (`kind = 0x01`):**
  - *Producer → Host:* `Hello { proto_ver: 1, descriptor, encodings }`, `Actions { frame_seq, actions }`, `WakeHint { wake }`, `Pong { nonce }`, `Close { reason }`.
  - *Host → Producer:* `HelloAck { proto_ver: 1, granted, font, theme: ResolvedTheme, desktop_theme_name, theme_pref, encoding, inflight_window, max_wire_bytes, max_decoded_bytes }`, `Configure { serial, logical_size, scale_fp8, physical_px }`, `FontMetrics(FontMetricsSnapshot)`, `ThemeUpdate { theme: ResolvedTheme, desktop_theme_name, theme_pref }`, `Input { event: SurfaceEvent }`, `FrameAck { last_frame_seq, window }`, `FrameError { frame_seq, code, message }`, `Visibility`, `Focus`, `SetPace { hz }`, `RequestFull`, `Ping`, `Close`.
- **Non-Rust producer conformance (~50 LOC in Python/Go/TS/C):** Open socket → send `Hello` (`encodings: ["json"]`, empty `CapabilityRequest`) → read `HelloAck` (`font.mono_char_aspect`, `theme.tokens`, `theme.clear_color`, `max_decoded_bytes`) + `Configure` → emit `0x03` `[20 B header][{"main":{...}}]` → block on `Input` (0 Hz idle automatically). Non-Rust clients ignore unknown keys in `ThemeTokens` and read the stable core keys (`bg_panel`, `bg_raised`, `text_primary`, `text_muted`, `accent`, `border_subtle`, `font_px`, `spacing`, `radius_md`).

### 4.3 Wire Soundness, Security & Flow-Control Rules

1. **Font metrics & stale `metrics_gen`:** Display host is sole authority (`FontMetricsSnapshot` + `quantized_weights`). Monospace is exact via `mono_char_aspect` + `glyph-unicode`; remote v1 proportional text relies on host `max_width` + `ellipsize: true` (exact-caret inputs stay `Monospace`). Stale `metrics_gen` frames still render (no blank flash), get `FrameAck`'d, and trigger at most **one** `FontMetrics` resend per `metrics_gen`.
2. **Logical coordinates & resize fencing:** All `UiDrawList` and `SurfaceEvent` coordinates are 100% logical px (`scale_fp8` in `Configure` is informational for hairlines). While `ack_configure < pending_serial`, host renders the previous frame top-left anchored and intersects hit-testing with `min(old_size, new_size)`.
3. **Scroll physics & hover coalescing:**
   - *Tier 1:* Host coalesces wheel/touchpad deltas per `pace_hz` into `SurfaceEvent::Scroll`.
   - *Tier 2 (opt-in `local_scroll_physics`):* Host runs `ScrollState` locally on `UiClipRegion::scroll_meta` at display refresh rate (0 ms RTT lag), translating draw/hit transforms by `host_offset - committed_offset` and sending coalesced `ScrollSync`.
   - *Pointer motion:* Default sends `PointerMove` ONLY on hit-box boundary changes (plus `PointerLeave` and active drags). Continuous intra-box hover requires `service_flags::RAW_POINTER_MOTION` (still coalesced to `<= 1` per `pace_hz`).
4. **Hit-box isolation & user-activation gesture gate:**
   - `UiHitBox::id` is opaque to the host, clipped strictly to viewport / `WindowDraw::content_rect()`, and namespaced as **`surface:<surface_id>:<hit_id>`** `[NEW]` in `glyph-host/src/elements.rs`. Producers MUST validate advisory `hit_id` against active app state before destructive actions.
   - `CopyClipboard` and `OpenUri` are honored **ONLY when the surface is focused AND within `1,000 ms` of a `PointerButton { pressed: true }` or `Key { pressed: true }` delivered to it** (`OpenUri` consumes the activation token).
5. **Binding caps & deadlock-free flow control:**
   - Control packet cap: `MAX_UI_CONTROL_BYTES = 64 KiB` encoded; inline UTF-8 for `Paste`/`ImeCommit`/`CopyClipboard` capped at `32 KiB`, `<= 1` `CopyClipboard` or `RegisterShader` per `Actions`, verified pre-send via `glyph_ui::wire::encode_control_checked()` `[NEW]`.
   - Frame cap: `max_decoded_bytes` (`1 MiB` desktop / `512 KiB` constrained) is the **binding ceiling for `main + overlay` combined**, checked BEFORE JSON parse; `0x04` Deflate bounds inflation via `.take(max_decoded_bytes + 1)` (zip-bomb proof). Producers verify budgets locally via `encode_frame_checked()` `[NEW]`.
   - **Mailbox `FrameAck`:** Acknowledges receipt, validation, and ingestion into the bounded latest-wins mailbox (`MAX_QUEUED_UI_FRAMES = 2`), NOT swapchain present. Superseded unrendered frames are implicitly acked so `inflight_window = 1` never deadlocks. While `visible == false`, in-flight frames are still validated and acked (retaining at most 1 snapshot for instant resume). `4` consecutive invalid frames close the stream.

### 4.4 Multi-Device Degradation Matrix

| Dimension | Desktop GPU | macOS Laptop | Tablet / E-Ink | Phone (Touch) | 4 GB Multicore Pi | Non-Rust Producer |
|---|---|---|---|---|---|---|
| **Max Pace (`max_fps`)** | `60`–`120` Hz | `60`–`120` Hz | `4`–`15` Hz (e-ink) / `60` (LCD) | `60` Hz | `30` Hz | Host-chosen |
| **`inflight_window`** | `3` | `3` | `1` | `1` | `1` | `1`–`3` |
| **Remote Animation** | Up to `max_fps` | Up to `max_fps` | Snapped (`prefers_reduced_motion`) | RTT-paced (~12–25 fps @ 40–80 ms RTT) | `<= 30` fps | Event-driven (0 Hz) |
| **Wire Encoding** | In-mem / `0x04` | `0x04` Deflate | `0x04` Deflate | `0x04` Deflate | `0x04` Deflate | `0x03` JSON (or `0x04`) |
| **Caps (wire / decoded)** | `256 KiB` / `1 MiB` | `256 KiB` / `1 MiB` | `128 KiB` / `512 KiB` | `128 KiB` / `512 KiB` | `128 KiB` / `512 KiB` | Honors `HelloAck` |
| **`UiShadow`** | Full SDF blur | Full SDF blur | Dropped / 1 px border | Full / simplified | Simplified / off | Optional |
| **`UiCustomPass` (4d)** | Local: <=4/8 off-frame; Remote: allowlist | Local: yes; Remote: allowlist | `false` -> `fallback_rects` | `false` -> `fallback_rects` | `false` -> `fallback_rects` | `UiRect` / `UiShadow` |
| **`UiTextFx` (4a)** | `supported, animated` | `supported, animated` | `supported: false` | `supported, !animated` | `supported, !animated` | `None` |
| **`UiText::style` Weights** | Continuous `100..=900` | Continuous `100..=900` | Quantized `[400, 700]` | Quantized `[400, 600, 700]` | Quantized `[400, 600, 700]` | Monospace / `ellipsize` |
| **Scroll Physics** | Local or Tier-2 | Tier-2 local | Tier-2 page-step / snap | Tier-2 touch inertia | Tier-2 local | Tier-1 (or Tier-2) |
| **Color Space** | `Srgb` / `DisplayP3` | `DisplayP3` / `Srgb` | `GrayscaleEink` / `Srgb` | `DisplayP3` / `Srgb` | `Srgb` | Host `ResolvedTheme` |

---

## 5. Unified Testing Architecture (`UiTape`, `SurfaceTestHarness`, `AppTestHarness`)

1. **`glyph_ui::inspect::SurfaceTestHarness<S: AppSurface>` `[NEW]` (pure `glyph-ui`, zero GPU/OS):**
   - Replays serializable `UiTape` events (translating `UiEvent::Key { key, mods }` via `glyph_port::input` bitflags `1=Shift, 2=Ctrl, 4=Alt, 8=Super` into a synthesized `pressed: true` + `pressed: false` tap; `UiEvent::Tick` advances the virtual monotonic clock feeding `timestamp_ms` and double-click detection).
   - Runs **`validate_surface_frame()`** + **`audit_draw_list()` on BOTH `main` and `overlay`** with `AuditConfig::strict().for_theme(&env.theme.tokens).with_canvas_bg(effective_clear)` plus opt-in `.with_contrast_audit()` (two-tier `4.5 / 2.8`).
   - Enforces **render idempotence** (two back-to-back `render()` calls must match) and **0 Hz idle** (post-settle and `Focus { focused: false }` must yield `WakeRequest::Idle`).
   - **Wire loopback mode (`.with_wire_loopback(DeviceProfile)` `[NEW]` in Stage 4c):** Routes every `SurfaceEvent` and `SurfaceFrame` through the real `glyph_ui::wire` encoder/decoder (`0x01`/`0x03`/`0x04`) under the selected profile's negotiated caps (`Desktop`, `TabletEink`, `Phone`, `Pi4Gb`, `NonRustJson`), verifying zero `FrameError`s, clean `fallback_rects` degradation, and `quantized_weights` stability.
2. **`glyph_app::AppTestHarness<A: GlyphApp>` `[NEW]`:** Thin ergonomic wrapper over `SurfaceTestHarness<KitSurface<A>>` adding `inject_worker_event(ev)`, `set_focused(bool)`, `sweep_all_themes(viewports)`, `.with_wire_loopback(profile)`, and `assert_clean()`.

---

## 6. Staged Implementation Roadmap & Acceptance Gates

### Stage 1 — Pure Contracts & `glyph_ui::kit` (`glyph-ui` only, zero GPU/window)
- Promote 7 `pub(crate)` geometry helpers + `rect_contains_pt` in `draw.rs`; add optional `#[serde(default)]` IR fields (`UiText::{style, ellipsize, fx}`, `UiClipRegion::scroll_meta`, `UiDrawList::custom_passes`).
- Add `glyph_ui::surface` (`AppSurface`, `SurfaceEvent`, `SurfaceEnv`, `GrantedCapabilities`, `KeyMods`, `WakeHandle`), `glyph_ui::theme` (`#[serde(default)]` on every `ThemeTokens` field, `ThemePatch`, `ThemePreference`, `ResolvedTheme`, `DesktopThemeBase`, `resolve_desktop_theme_json`, `ThemeState`), `ScrollState::{live_view_top_px, on_line_delta_ms}`, opt-in two-tier `AuditKind::LowContrast`, `validate_surface_frame`, `glyph_ui::kit` (`GlyphApp`, `KitSurface`, `FrameCtx`, clip-stack `Canvas`, Oklab calibration, `RowCursor`, `WrapRow`, `ScrollBox`, `FocusManager`, 12 widgets), and `SurfaceTestHarness`.
- Wire `glyph-host/src/live_config.rs` to call `resolve_desktop_theme_json` (output-neutral refactor).
- **Acceptance Gate:** `cargo glyph check` + `cargo glyph test render` (zero golden pixel diff); unit tests pass for WCAG-AA `>= 4.5:1` solid/tinted fills across all 12 themes + extreme accents, two-tier `LowContrast`, nested `with_clip`, first-frame bottom `ScrollBox`, AltGr/IME, idempotence, and 0 Hz idle.

### Stage 2 — `glyph-app` Host Crate (`glyph3d-rs`)
- Add workspace member `glyph-app` (`default = ["windowed", "cli"]`, `--no-default-features` headless; `winit 0.30` / `wgpu 30` / `glam 0.33`).
- Implement `run_surface` + `run`, `HostCliArgs`, `WindowRenderer` (Wayland `app_id` / X11 `WM_CLASS`, live `reload_font` + `char_aspect` re-stamp, single-pass `--capture`), strict `ControlFlow::Wait` 0 Hz loop, parent-dir `libc` `stage.json` watcher, `FocusPoller`, `ConfigFileWatch`, `AppTestHarness`, and ~95-LOC `examples/hello_app.rs`.
- **Acceptance Gate:** `cargo glyph check` (incl. `cargo-check-no-ui` + `cargo check -p glyph-app --no-default-features`), `cargo glyph test render` (zero diff), `hello_app --fixture --capture` non-blank PNG + 12-theme `AppTestHarness` sweep green.

### Stage 3 — Downstream App Migrations & `machine-ui-host` Retirement
- **3a-i (`nassync-ui` host swap, ~−815 LOC):** Delete `renderer.rs` and `main.rs` winit boilerplate -> `glyph-app`; **delete manual bottom-scroll negation in `nassync-ui/src/state.rs`** when adopting `ScrollInput::apply_to` + add bottom-scroll harness test; preserve `[ui].theme` compatibility.
- **3a-ii (`nassync-ui` kit adoption, ~−1,140 LOC):** Delete private `Canvas`; adopt `ScrollBox`, `RowCursor`, `DataTable`, `ModalShell`, `Banner`, `SegmentedBar`/`meter_bar`, `TogglePill`, `StatusBadge`, `SettingsModal`, `AppTestHarness`.
- **3b (`machine-fleet`, ~−1,020 LOC):** Adopt `glyph-app` + `FocusPoller` + `glyph_ui::kit`; **delete manual bottom-scroll negation in `machine-fleet/src/state.rs`** + bottom-scroll test; one-time seed from legacy `machine-ui/prefs.toml`.
- **3c (`machine-launcher`, ~−830 LOC):** Adopt `glyph-app` + `FocusPoller` + `ConfigFileWatch` + `FocusManager` + `WrapRow` + `FollowWithPatch` green accent.
- **3d (Retire `machine-ui-host`, −2,267 LOC):** Delete `machine/crates/machine-ui-host` (~5,500–6,100 downstream LOC removed vs ~3,100–3,700 shared LOC added = **~2,400–3,000 net LOC saved across 3 apps; ~1,100+ LOC avoided per new tool**).
- **Acceptance Gate:** Each PR passes workspace `cargo test` + `clippy -D warnings`, `AppTestHarness` (strict + two-tier contrast + bottom-scroll direction), and before/after `--capture` PNG visual sign-off (accounting for intentional WCAG-AA button/badge contrast improvements).

### Stage 4 — Stage Embedding, Dev `cdylib`, Open Wire (`glyph.ui.surface/v1`), & Opt-In GPU Escape Hatch
- **4a (`glyph-compose` typography & paint FX):** Shaped/weighted `UiText::style` emit path (`quantized_weights`), host `ellipsize`, dynamic-offset `field_params_buf` ring (`<= 8` `UiTextFx` tuples), `DamageTracker` hashing.
- **4b (Stage panes & `cdylib`):** `HostProvider::AppSurface` (0 extra GPU contexts, disables local `stage.json` watch, `surface:<id>:<hit_id>` in `elements.rs`) + `PLUGIN_KIND_APP_SURFACE = 3` + `HostWakeFn` C-ABI callback in `glyph-plugin-abi`.
- **4c (Open wire & `glyph-viewer`):** `glyph_ui::wire` codec (`0x01`/`0x03`/`0x04` Deflate, `encode_frame_checked`, `encode_control_checked`, zip-bomb guard, mailbox `FrameAck`, 1,000 ms gesture gate, Tier-2 `ScrollViewportMeta`), `HostProvider::RemoteUi`, thin `glyph-viewer` binary, `SurfaceTestHarness::with_wire_loopback`, and a ~50-LOC Python conformance producer.
- **4d (Opt-in sandboxed `UiCustomPass`):** Host-prepended WGSL wrapper, `naga` loop-rejecting verifier, off-frame pipeline compilation (`fallback_rects` while compiling), device-loss WGSL retention, `Cmd::CustomPass`.
- **Acceptance Gate:** `cargo glyph check` + `cargo glyph test render` (Stage goldens unchanged); wire-loopback conformance green across all 6 device profiles (incl. fuzz, zip-bomb, `window=1` non-deadlock, stale `metrics_gen`, hidden-surface, and gesture-gate tests); Python producer smoke test green; `naga` suite rejects looped/oversized/storage-buffer shaders cleanly with `fallback_rects` rendering.

---

## 7. Resolved Design Decisions (2026-12-30)

All four design calls were approved on 2026-12-30:

1. **Standalone Desktop Theme Switching (Non-Stage Users):** Stage is the strict single writer of `stage.json`; standalone apps watch `stage.json` read-only and write exclusively to their own `$XDG_CONFIG_HOME/glyph3d/apps/<app_id>.toml` (`FollowDesktop` / `FollowWithPatch` / `Preset`), eliminating dual-writer races.
2. **Downstream Dependency Pinning (`machine` & `nassync` → `glyph3d-rs`):** After Stage 3 lands, downstream repos (`machine`, `nassync`) switch from raw sibling path deps (`../glyph3d-rs`) to git-rev pins paired with local `.cargo/host.toml` path overrides (matching `glyph3d-rs`'s existing `rmuxai`/`g3d-termd` policy—protecting sibling checkouts without forcing remote pushes during local development).
3. **Remote Custom WGSL Shaders Policy (Stage 4d):** Remote surfaces default to `ShaderCapability::supported = false` (automatically rendering `fallback_rects`), enabling remote WGSL only behind an explicit display-host opt-in flag (`allow_remote_shaders`) for trusted fleet peers—keeping onboarding lightweight and safe for new or constrained fleet machines.
4. **`UiCustomPass` Schedule:** `UiCustomPass` remains in Stage 4d; Stages 1–3 rely on existing `UiShadow` + `UiRect` for focus/caret halos, and Stage 4a introduces paint-only `UiTextFx`.
