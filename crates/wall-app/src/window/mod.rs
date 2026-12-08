//! Window lifecycle for the native wall (`crates/wall-app/src/app/`).
//!
//! Keeps OS window citizenship out of `app.rs` so the main event bridge stays
//! compact and pure lifecycle logic can be unit-tested without opening a real
//! display server window:
//!
//! 1. **Scale factor changes (`ScaleFactorChanged`)** — tracks the live backing
//!    scale factor and propagates it to every physical-pixel consumer
//!    (`Wall::set_viewport`, `WallStyle`'s physical-px border/cursor/greeking
//!    thresholds, surface/depth configuration, chrome px, and `egui`).
//! 2. **Live resize & zero/minimise safety** — skips `0×0` and minimised
//!    surface reconfigurations so `wgpu` never panics and `about_to_wait`
//!    sleeps instead of spinning, while redrawing synchronously inside macOS's
//!    modal edge-resize callback so frames never freeze or stretch.
//! 3. **Window persistence (`window-<ns>.json`)** — remembers normal windowed
//!    logical size, desktop position, OS fullscreen/zoom state, and monitor
//!    beside `wall-<ns>.json`, falling back cleanly when a monitor is unplugged
//!    or rearranged.
//! 4. **Native OS fullscreen & zoom vs `wall.fullscreen`** — handles `⌃⌘F` on
//!    macOS and `F11` elsewhere for OS window fullscreen (`Fullscreen::Borderless`),
//!    keeping it distinct from `wall.fullscreen` (`⌘↵` / `Ctrl+Alt+↵`) and
//!    `wall.fullscreen.pane` (`⌘⇧↵` / `Ctrl+Alt+⇧+↵`).
//! 5. **Window focus (`Focused(bool)`)** — draws the focused terminal's cursor
//!    hollow and pauses cursor-blink wakeups while the OS window is not key,
//!    and releases stuck modifiers, active drags, and close-holds on blur.
//! 6. **Cursor icons (`WallEffect::SetCursor`)** — maps all 13 `wall_core`
//!    cursor variants to `winit::window::CursorIcon` and restores the wall's
//!    cursor whenever an open `egui` panel yields the pointer back to the canvas.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wall_core::geom::Point;
use wall_core::input::{KeyEvent, Mods, Platform};
use wall_core::layout::ResizeCursor;
use wall_core::pointer::{Buttons, CursorIcon, PointerEvent};
use wall_core::wall::{screen_lookup, Wall};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, KeyEvent as WinitKeyEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorIcon as WinitCursorIcon, Fullscreen, Window, WindowAttributes};

use wall_render::style::WallStyle;

mod placement;

pub use placement::{
    load_saved_window, resolve_window_placement, save_window_atomic, window_store_path,
    MonitorInfo, SavedWindow, WindowPlacement, DEFAULT_LOGICAL_HEIGHT, DEFAULT_LOGICAL_WIDTH,
    MIN_LOGICAL_HEIGHT, MIN_LOGICAL_WIDTH,
};

/// Delay after the last move/resize before flushing `window-<ns>.json` during idle wait.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(200);

/// Hover border colour for unfocused terminals (`#5a6b86`), matching `app.rs`.
const HOVER_BORDER_RGB: (u8, u8, u8) = (0x5a, 0x6b, 0x86);

/// Quiet focus-green border (`#2f7a52`, matching the focused title bar's border)
/// shown on the wall's focused terminal while the OS window itself is unfocused.
const UNFOCUSED_WINDOW_ACTIVE_BORDER_RGB: (u8, u8, u8) = (0x2f, 0x7a, 0x52);

/// Non-zero physical and logical dimensions produced by [`sync_viewport_and_style`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportSync {
    pub physical_width: u32,
    pub physical_height: u32,
    pub logical_width: f64,
    pub logical_height: f64,
    pub scale_factor: f64,
}

/// One row of the complete `wall_core` → `winit` cursor mapping table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorMapping {
    pub wall: CursorIcon,
    pub css: &'static str,
    pub winit: WinitCursorIcon,
}

/// Exhaustive table of every [`CursorIcon`] `wall-core` can emit and the
/// [`winit::window::CursorIcon`] the native window sets for it.
pub const CURSOR_TABLE: [CursorMapping; 13] = [
    CursorMapping {
        wall: CursorIcon::Default,
        css: "default",
        winit: WinitCursorIcon::Default,
    },
    CursorMapping {
        wall: CursorIcon::Text,
        css: "text",
        winit: WinitCursorIcon::Text,
    },
    CursorMapping {
        wall: CursorIcon::Pointer,
        css: "pointer",
        winit: WinitCursorIcon::Pointer,
    },
    CursorMapping {
        wall: CursorIcon::Move,
        css: "move",
        winit: WinitCursorIcon::Move,
    },
    CursorMapping {
        wall: CursorIcon::Grab,
        css: "grab",
        winit: WinitCursorIcon::Grab,
    },
    CursorMapping {
        wall: CursorIcon::Crosshair,
        css: "crosshair",
        winit: WinitCursorIcon::Crosshair,
    },
    CursorMapping {
        wall: CursorIcon::Copy,
        css: "copy",
        winit: WinitCursorIcon::Copy,
    },
    CursorMapping {
        wall: CursorIcon::ColResize,
        css: "col-resize",
        winit: WinitCursorIcon::ColResize,
    },
    CursorMapping {
        wall: CursorIcon::RowResize,
        css: "row-resize",
        winit: WinitCursorIcon::RowResize,
    },
    CursorMapping {
        wall: CursorIcon::Resize(ResizeCursor::NwseResize),
        css: "nwse-resize",
        winit: WinitCursorIcon::NwseResize,
    },
    CursorMapping {
        wall: CursorIcon::Resize(ResizeCursor::NeswResize),
        css: "nesw-resize",
        winit: WinitCursorIcon::NeswResize,
    },
    CursorMapping {
        wall: CursorIcon::Resize(ResizeCursor::EwResize),
        css: "ew-resize",
        winit: WinitCursorIcon::EwResize,
    },
    CursorMapping {
        wall: CursorIcon::Resize(ResizeCursor::NsResize),
        css: "ns-resize",
        winit: WinitCursorIcon::NsResize,
    },
];

/// Translate a `wall_core` [`CursorIcon`] to its `winit` counterpart.
pub const fn cursor_of(c: CursorIcon) -> WinitCursorIcon {
    match c {
        CursorIcon::Default => WinitCursorIcon::Default,
        CursorIcon::Text => WinitCursorIcon::Text,
        CursorIcon::Pointer => WinitCursorIcon::Pointer,
        CursorIcon::Move => WinitCursorIcon::Move,
        CursorIcon::Grab => WinitCursorIcon::Grab,
        CursorIcon::Crosshair => WinitCursorIcon::Crosshair,
        CursorIcon::Copy => WinitCursorIcon::Copy,
        CursorIcon::ColResize => WinitCursorIcon::ColResize,
        CursorIcon::RowResize => WinitCursorIcon::RowResize,
        CursorIcon::Resize(ResizeCursor::NwseResize) => WinitCursorIcon::NwseResize,
        CursorIcon::Resize(ResizeCursor::NeswResize) => WinitCursorIcon::NeswResize,
        CursorIcon::Resize(ResizeCursor::EwResize) => WinitCursorIcon::EwResize,
        CursorIcon::Resize(ResizeCursor::NsResize) => WinitCursorIcon::NsResize,
    }
}

/// Sanitize a window or monitor backing scale factor so `0`, negative, or `NaN`
/// values never poison coordinate conversions.
pub fn sanitize_scale_factor(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

/// Scale every physical-pixel field in [`WallStyle`] from logical-px `base`
/// values by `scale_factor` (`border_width_px`, `cursor_border_px`, `greek_px`,
/// `show_glyphs_px`), leaving live-tuned world-space fields (`panel_padding`,
/// `line_thickness_scale`, `underline_raise`, `curly_amplitude`, `dim_alpha`)
/// untouched.
pub fn apply_scale_to_wall_style(style: &mut WallStyle, base: &WallStyle, scale_factor: f32) {
    let sf = sanitize_scale_factor(f64::from(scale_factor)) as f32;
    style.border_width_px = base.border_width_px * sf;
    style.cursor_border_px = base.cursor_border_px * sf;
    style.greek_px = base.greek_px * sf;
    style.show_glyphs_px = base.show_glyphs_px * sf;
}

/// Shared scale-factor + viewport update path called on window open, resize,
/// and `ScaleFactorChanged`. Returns `None` when `physical_width == 0` or
/// `physical_height == 0` (minimised / collapsed window) so callers skip `0×0`
/// surface creation.
pub fn sync_viewport_and_style(
    physical_width: u32,
    physical_height: u32,
    scale_factor: f64,
    base_style: &WallStyle,
    renderer_style: &mut WallStyle,
    wall: Option<&mut Wall>,
) -> Option<ViewportSync> {
    if physical_width == 0 || physical_height == 0 {
        return None;
    }
    let sf = sanitize_scale_factor(scale_factor);
    apply_scale_to_wall_style(renderer_style, base_style, sf as f32);
    let logical_width = f64::from(physical_width) / sf;
    let logical_height = f64::from(physical_height) / sf;
    if let Some(w) = wall {
        w.set_viewport(logical_width, logical_height, sf);
    }
    Some(ViewportSync {
        physical_width,
        physical_height,
        logical_width,
        logical_height,
        scale_factor: sf,
    })
}

/// True when a key press is the host platform's native OS window fullscreen
/// shortcut (`⌃⌘F` on macOS, plain `F11` on Linux/Windows) — kept separate from
/// `wall.fullscreen` (`⌘↵` / `Ctrl+Alt+↵`) and `wall.fullscreen.pane` (`⌘⇧↵` / `Ctrl+Alt+⇧+↵`).
pub fn is_os_fullscreen_shortcut(
    platform: Platform,
    modifiers: ModifiersState,
    code: KeyCode,
    state: ElementState,
    repeat: bool,
) -> bool {
    if !matches!(state, ElementState::Pressed) || repeat {
        return false;
    }
    match platform {
        Platform::Mac => {
            modifiers.super_key()
                && modifiers.control_key()
                && !modifiers.alt_key()
                && !modifiers.shift_key()
                && matches!(code, KeyCode::KeyF)
        }
        Platform::Other => {
            !modifiers.super_key()
                && !modifiers.control_key()
                && !modifiers.alt_key()
                && !modifiers.shift_key()
                && matches!(code, KeyCode::F11)
        }
    }
}

/// Live window citizenship state owned by `App`.
pub struct WindowLifecycle {
    store_path: Option<PathBuf>,
    saved: SavedWindow,
    dirty_save_since: Option<Instant>,
    scale_factor: f64,
    window_focused: bool,
    minimized_or_zero: bool,
    wall_cursor: CursorIcon,
    base_style: WallStyle,
}

impl Default for WindowLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowLifecycle {
    pub fn new() -> Self {
        Self {
            store_path: None,
            saved: SavedWindow::default(),
            dirty_save_since: None,
            scale_factor: 1.0,
            window_focused: true,
            minimized_or_zero: false,
            wall_cursor: CursorIcon::Default,
            base_style: WallStyle::default(),
        }
    }

    /// Current backing scale factor (`1.0` on standard displays, `2.0` on Retina, etc.).
    pub fn scale_factor(&self) -> f64 {
        self.scale_factor
    }

    /// True when the window has `0×0` inner size or is minimised to the Dock / taskbar.
    pub fn is_minimized_or_zero(&self) -> bool {
        self.minimized_or_zero
    }

    /// True when the OS window currently holds key focus.
    pub fn is_window_focused(&self) -> bool {
        self.window_focused
    }

    /// Update the OS key-window focus flag (solid vs hollow cursor).
    pub fn set_window_focused(&mut self, focused: bool) {
        self.window_focused = focused;
    }

    /// Current cursor icon requested by `wall-core`.
    pub fn wall_cursor(&self) -> CursorIcon {
        self.wall_cursor
    }

    /// Update the cached backing scale factor from `WindowEvent::ScaleFactorChanged`.
    pub fn set_scale_factor(&mut self, scale_factor: f64) {
        self.scale_factor = sanitize_scale_factor(scale_factor);
    }

    /// Update the logical-px `greek_px` baseline so subsequent resizes or DPI
    /// scale-factor changes preserve the user's live `greekPx` setting.
    pub fn set_base_greek_px(&mut self, greek_px: f32) {
        self.base_style.greek_px = greek_px;
    }

    /// Load `window-<ns>.json` (if any), match against connected monitors, and
    /// build initial [`WindowAttributes`] plus whether OS fullscreen should be
    /// entered right after window creation (preserving the normal windowed frame).
    pub fn prepare_open(
        &mut self,
        event_loop: &ActiveEventLoop,
        store_dir: &Path,
        namespace: Option<&str>,
    ) -> (WindowAttributes, bool) {
        self.store_path = window_store_path(store_dir, namespace);
        let loaded = self.store_path.as_deref().and_then(load_saved_window);
        let monitors: Vec<MonitorInfo> = event_loop
            .available_monitors()
            .map(|m| MonitorInfo::from_handle(&m))
            .collect();
        let primary = event_loop
            .primary_monitor()
            .map(|m| MonitorInfo::from_handle(&m));
        let placement = resolve_window_placement(loaded.as_ref(), &monitors, primary.as_ref());

        if let Some(prev) = loaded {
            self.saved = prev;
        }
        self.saved.width = placement.width;
        self.saved.height = placement.height;
        if placement.position.is_some() {
            self.saved.position = placement.position;
        }
        self.saved.fullscreen = placement.fullscreen;
        self.saved.maximized = placement.maximized;

        let mut attrs = Window::default_attributes()
            .with_title("glyph3d — the wall")
            .with_inner_size(LogicalSize::new(placement.width, placement.height))
            .with_maximized(placement.maximized && !placement.fullscreen);
        if let Some([x, y]) = placement.position {
            attrs = attrs.with_position(PhysicalPosition::new(x, y));
        }
        (attrs, placement.fullscreen)
    }

    /// Complete initialization once the `Window` and `WallRenderer` exist:
    /// records initial scale factor, window focus, scaled [`WallStyle`], and
    /// flushes the initial `window-<ns>.json`.
    pub fn finish_open(
        &mut self,
        window: &Window,
        base_style: WallStyle,
        renderer_style: &mut WallStyle,
    ) -> f64 {
        self.base_style = base_style;
        self.scale_factor = sanitize_scale_factor(window.scale_factor());
        self.window_focused = window.has_focus();
        let size = window.inner_size();
        self.minimized_or_zero =
            size.width == 0 || size.height == 0 || window.is_minimized() == Some(true);
        apply_scale_to_wall_style(renderer_style, &self.base_style, self.scale_factor as f32);
        self.record_window_state(window);
        self.flush_save_now();
        self.scale_factor
    }

    /// Hot-apply a live-reloaded [`wall_core::live_config::WallStyleConfig`] onto both the
    /// logical-px `base_style` and the active physical-px `renderer_style`, preserving current
    /// HiDPI scaling across future resizes and monitor moves (`t120`).
    pub fn apply_style_config(
        &mut self,
        cfg: &wall_core::live_config::WallStyleConfig,
        renderer_style: &mut WallStyle,
    ) {
        self.base_style.apply_style_config(cfg);
        renderer_style.apply_style_config(cfg);
        apply_scale_to_wall_style(renderer_style, &self.base_style, self.scale_factor as f32);
    }

    /// Handle a window resize (or scale-factor resize), returning `None` when
    /// `width == 0 || height == 0` or the window is minimised so `app.rs` skips
    /// `0×0` surface reconfiguration.
    pub fn on_resize(
        &mut self,
        window: &Window,
        width: u32,
        height: u32,
        renderer_style: &mut WallStyle,
        wall: Option<&mut Wall>,
    ) -> Option<ViewportSync> {
        self.scale_factor = sanitize_scale_factor(window.scale_factor());
        if width == 0 || height == 0 || window.is_minimized() == Some(true) {
            self.minimized_or_zero = true;
            return None;
        }
        self.minimized_or_zero = false;
        let sync = sync_viewport_and_style(
            width,
            height,
            self.scale_factor,
            &self.base_style,
            renderer_style,
            wall,
        );
        self.record_window_state(window);
        sync
    }

    /// Record a window move (`WindowEvent::Moved`).
    pub fn on_moved(&mut self, window: &Window) {
        self.scale_factor = sanitize_scale_factor(window.scale_factor());
        self.record_window_state(window);
    }

    /// Snapshot current size, outer position, fullscreen/maximize state, and
    /// monitor from `window` without clobbering the remembered windowed rect
    /// while fullscreen, maximized, or minimised.
    pub fn record_window_state(&mut self, window: &Window) {
        if window.is_minimized() == Some(true) {
            return;
        }
        let sf = sanitize_scale_factor(window.scale_factor());
        let inner = window.inner_size();
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let fullscreen = window.fullscreen().is_some();
        let maximized = window.is_maximized();
        let monitor = window
            .current_monitor()
            .map(|m| MonitorInfo::from_handle(&m));

        let mut next = self.saved.clone();
        next.fullscreen = fullscreen;
        next.maximized = maximized;
        if monitor.is_some() {
            next.monitor = monitor;
        }
        if !fullscreen && !maximized {
            next.width = f64::from(inner.width) / sf;
            next.height = f64::from(inner.height) / sf;
            if let Ok(pos) = window.outer_position() {
                next.position = Some([pos.x, pos.y]);
            }
        }
        if next != self.saved {
            self.saved = next;
            self.dirty_save_since.get_or_insert_with(Instant::now);
        }
    }

    /// Flush `window-<ns>.json` if a geometry change settled past the 200 ms debounce.
    pub fn flush_save_if_due(&mut self) {
        if self
            .dirty_save_since
            .is_some_and(|since| since.elapsed() >= SAVE_DEBOUNCE)
        {
            self.flush_save_now();
        }
    }

    /// Immediately write `window-<ns>.json` if configured.
    pub fn flush_save_now(&mut self) {
        self.dirty_save_since = None;
        let Some(path) = &self.store_path else { return };
        if let Err(e) = save_window_atomic(path, &self.saved) {
            log::warn!("could not save window state {}: {e}", path.display());
        }
    }

    /// Handle native OS window fullscreen key (`⌃⌘F` on macOS, `F11` elsewhere).
    /// Returns `true` when consumed.
    pub fn handle_os_fullscreen_key(
        &mut self,
        event: &WinitKeyEvent,
        modifiers: ModifiersState,
        window: Option<&Window>,
    ) -> bool {
        let PhysicalKey::Code(code) = event.physical_key else {
            return false;
        };
        if !is_os_fullscreen_shortcut(Platform::host(), modifiers, code, event.state, event.repeat)
        {
            return false;
        }
        if let Some(win) = window {
            // Snapshot normal windowed bounds right before entering fullscreen.
            self.record_window_state(win);
            let next = if win.fullscreen().is_some() {
                None
            } else {
                Some(Fullscreen::Borderless(None))
            };
            win.set_fullscreen(next);
            self.saved.fullscreen = win.fullscreen().is_some();
            self.dirty_save_since = Some(Instant::now());
        }
        true
    }

    /// Handle `WindowEvent::Focused(focused)`: tracks OS key-window state and,
    /// on blur, clears stuck modifiers/buttons and cancels any active drag or
    /// held close-chord (`⌘X` / `Ctrl+Alt+X`).
    pub fn on_focused(
        &mut self,
        focused: bool,
        wall: Option<&mut Wall>,
        cursor: Point,
        time_ms: f64,
        modifiers: &mut ModifiersState,
        buttons: &mut u8,
    ) {
        self.window_focused = focused;
        if !focused {
            *modifiers = ModifiersState::empty();
            *buttons = 0;
            if let Some(w) = wall {
                let cancel_ev = PointerEvent {
                    pointer_id: 1,
                    x: cursor.x,
                    y: cursor.y,
                    button: None,
                    buttons: Buttons(0),
                    mods: Mods::default(),
                    time_ms,
                };
                w.pointer_cancel(&cancel_ev);
                // Releasing `KeyX` with empty modifiers triggers `release_close_hold`
                // without sending a key release into any terminal's PTY.
                let empty_lookup = screen_lookup(|_| None);
                let _ = w.key(
                    &KeyEvent {
                        code: "KeyX".to_string(),
                        key: "x".to_string(),
                        text: None,
                        pressed: false,
                        repeat: false,
                        mods: Mods::default(),
                    },
                    &empty_lookup,
                );
            }
        }
    }

    /// Resolve `(TerminalDraw.focused, TerminalDraw.border_color)` for a
    /// terminal given whether it is focused/hovered on the wall and whether the
    /// OS window itself is key:
    ///
    /// - When the OS window IS key (`window_focused == true`), the wall's
    ///   focused terminal gets `focused = true` (solid cursor + `#6ee7a0`
    ///   border + cursor blink).
    /// - When the OS window is NOT key (`window_focused == false`), `focused`
    ///   drops to `false` so `wall_cells.wgsl` draws its cursor **hollow** and
    ///   `next_cursor_blink` schedules no background timers, while keeping a
    ///   quiet green `#2f7a52` border on the wall's active terminal.
    pub fn terminal_draw_focus(
        &self,
        term_focused: bool,
        term_hovered: bool,
    ) -> (bool, Option<u32>) {
        if self.window_focused {
            let border = term_hovered
                .then(|| {
                    let (r, g, b) = HOVER_BORDER_RGB;
                    term_cells::rgb(r, g, b)
                })
                .filter(|_| !term_focused);
            (term_focused, border)
        } else {
            let border = if term_focused {
                let (r, g, b) = UNFOCUSED_WINDOW_ACTIVE_BORDER_RGB;
                Some(term_cells::rgb(r, g, b))
            } else if term_hovered {
                let (r, g, b) = HOVER_BORDER_RGB;
                Some(term_cells::rgb(r, g, b))
            } else {
                None
            };
            (false, border)
        }
    }

    /// Apply `WallEffect::SetCursor` and remember it so `egui` passes cannot
    /// reset the canvas cursor back to `Default`.
    pub fn set_cursor(&mut self, window: Option<&Window>, cursor: CursorIcon) {
        self.wall_cursor = cursor;
        if let Some(w) = window {
            w.set_cursor(cursor_of(cursor));
        }
    }

    /// Re-apply the wall's cursor after an `egui` pass that did not claim the pointer.
    pub fn restore_cursor(&self, window: &Window) {
        window.set_cursor(cursor_of(self.wall_cursor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Vec2;
    use glyph_font::{FamilyId, FontAtlas};
    use wall_core::layout::Size;
    use wall_core::model::{CellGeometry, WallEffect};
    use wall_core::wall::{TerminalAppeared, WallOptions as RulesOptions};

    use wall_render::camera::WallCamera;
    use wall_render::chrome::ChromeFonts;
    use wall_render::describe::describe_frame_chrome;
    use wall_render::labels::{Label, LabelHeight};
    use wall_render::metrics::CellMetrics;
    use wall_render::shapes::Shape;

    fn load_test_fonts() -> (CellMetrics, FontAtlas, FamilyId) {
        let specs = glyph_font::default_font_chain(&wall_render::glyph_assets::default_fonts_dir());
        let atlas = FontAtlas::load(&specs).expect("load default font chain");
        let family = atlas
            .family_id(glyph_font::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| atlas.default_family());
        let fm = atlas.family_metrics(family);
        let raw_w = (f64::from(fm.advance_fu) * f64::from(glyph_text::text::CELL_HEIGHT_WORLD)
            / fm.extents.em_height()) as f32;
        let metrics = CellMetrics::snapped(raw_w, glyph_text::text::CELL_HEIGHT_WORLD);
        (metrics, atlas, family)
    }

    fn test_wall() -> Wall {
        let rules = RulesOptions {
            geometry: CellGeometry::with_padding(1.2, 2.4, 0.3, 0.3),
            platform: Platform::Mac,
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 1.0,
            namespace: "test".to_string(),
            ..RulesOptions::default()
        };
        let mut wall = Wall::in_memory(rules);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("zsh"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("cargo test"));
        let _ = wall.drain_effects();
        wall
    }

    #[test]
    fn scale_factor_1x_to_2x_updates_every_cache() {
        let mut wall = test_wall();
        // Zoom out enough that map labels appear alongside title bars, selection
        // outlines, and a notice so every chrome pixel path is exercised.
        wall.run("wall.select t1");
        wall.run("wall.fit");
        let _ = wall.tick(1.0, 1000.0);
        wall.pinch(800.0, 500.0, 0.08);
        let _ = wall.run("wall.attach");
        let _ = wall.tick(1.0, 2000.0);
        let _ = wall.drain_effects();

        let base_style = WallStyle::default();
        let mut renderer_style = WallStyle {
            panel_padding: 0.3 / 3.2,
            line_thickness_scale: 1.4,
            ..WallStyle::default()
        };

        let (metrics, mut atlas, family) = load_test_fonts();
        assert!(
            (metrics.cell_height - glyph_text::text::CELL_HEIGHT_WORLD).abs() < 1e-6,
            "CellMetrics is normalized in world units, independent of DPI"
        );

        // ── Pass 1: non-Retina 1.0 (1600×1000 physical = 1600×1000 logical) ──
        let sync_1x = sync_viewport_and_style(
            1600,
            1000,
            1.0,
            &base_style,
            &mut renderer_style,
            Some(&mut wall),
        )
        .expect("non-zero 1x viewport");
        let _ = wall.drain_effects();
        let described_1x = wall.frame();
        let cam_1x = WallCamera::new(
            Vec2::new(described_1x.camera.x as f32, described_1x.camera.y as f32),
            described_1x.camera.zoom as f32 * sync_1x.scale_factor as f32,
        );
        let mut shapes_1x: Vec<Shape> = Vec::new();
        let mut labels_1x: Vec<Label<'static>> = Vec::new();
        let paper_1x = {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(
                &described_1x,
                &cam_1x,
                (sync_1x.physical_width, sync_1x.physical_height),
                sync_1x.scale_factor as f32,
                &mut fonts,
                &mut shapes_1x,
                &mut labels_1x,
            )
        };
        let fm_after_1x = atlas.family_metrics(family).extents.em_height();
        let style_1x = renderer_style.clone();

        // ── Pass 2: Retina 2.0 (3200×2000 physical = same 1600×1000 logical) ──
        let sync_2x = sync_viewport_and_style(
            3200,
            2000,
            2.0,
            &base_style,
            &mut renderer_style,
            Some(&mut wall),
        )
        .expect("non-zero 2x viewport");
        let _ = wall.drain_effects();
        let described_2x = wall.frame();
        let cam_2x = WallCamera::new(
            Vec2::new(described_2x.camera.x as f32, described_2x.camera.y as f32),
            described_2x.camera.zoom as f32 * sync_2x.scale_factor as f32,
        );
        let mut shapes_2x: Vec<Shape> = Vec::new();
        let mut labels_2x: Vec<Label<'static>> = Vec::new();
        let paper_2x = {
            let mut fonts = ChromeFonts::new(metrics, &mut atlas, family);
            describe_frame_chrome(
                &described_2x,
                &cam_2x,
                (sync_2x.physical_width, sync_2x.physical_height),
                sync_2x.scale_factor as f32,
                &mut fonts,
                &mut shapes_2x,
                &mut labels_2x,
            )
        };
        let fm_after_2x = atlas.family_metrics(family).extents.em_height();

        // 1. Surface dimensions double; Wall logical viewport stays 1600×1000 while scale_factor becomes 2.0.
        assert_eq!(
            (sync_1x.physical_width, sync_1x.physical_height),
            (1600, 1000)
        );
        assert_eq!(
            (sync_2x.physical_width, sync_2x.physical_height),
            (3200, 2000)
        );
        assert_eq!(
            (described_1x.viewport.w, described_1x.viewport.h),
            (1600.0, 1000.0)
        );
        assert_eq!(
            (described_2x.viewport.w, described_2x.viewport.h),
            (1600.0, 1000.0)
        );
        assert_eq!(described_1x.scale_factor, 1.0);
        assert_eq!(described_2x.scale_factor, 2.0);

        // 2. Renderer camera physical zoom doubles for the same logical camera zoom.
        assert!((cam_2x.zoom - cam_1x.zoom * 2.0).abs() < 1e-4);

        // 3. WallRenderer style physical-px fields double; live-tuned world-space padding/knobs and Slug font metrics stay untouched.
        assert!((renderer_style.border_width_px - style_1x.border_width_px * 2.0).abs() < 1e-6);
        assert!((renderer_style.cursor_border_px - style_1x.cursor_border_px * 2.0).abs() < 1e-6);
        assert!((renderer_style.greek_px - style_1x.greek_px * 2.0).abs() < 1e-6);
        assert!((renderer_style.panel_padding - 0.3 / 3.2).abs() < 1e-6);
        assert!((renderer_style.line_thickness_scale - 1.4).abs() < 1e-6);
        assert!((fm_after_2x - fm_after_1x).abs() < 1e-9);

        // 4. Chrome physical pixels (paper grid, shape strokes/radii, screen-px labels) double.
        assert!((paper_2x.line_px - paper_1x.line_px * 2.0).abs() < 1e-5);
        assert!((paper_2x.min_px - paper_1x.min_px * 2.0).abs() < 1e-5);
        assert_eq!(shapes_1x.len(), shapes_2x.len());
        assert!(!shapes_1x.is_empty());
        for (s1, s2) in shapes_1x.iter().zip(&shapes_2x) {
            if let (Shape::Rect(r1), Shape::Rect(r2)) = (s1, s2) {
                assert!((r2.stroke_px - r1.stroke_px * 2.0).abs() < 1e-4);
                assert!((r2.corner_radius_px - r1.corner_radius_px * 2.0).abs() < 1e-4);
            }
        }
        assert_eq!(labels_1x.len(), labels_2x.len());
        let mut saw_screen_px = false;
        for (l1, l2) in labels_1x.iter().zip(&labels_2x) {
            if let (LabelHeight::ScreenPx(h1), LabelHeight::ScreenPx(h2)) = (l1.height, l2.height) {
                saw_screen_px = true;
                assert!((h2 - h1 * 2.0).abs() < 1e-4);
            }
        }
        assert!(saw_screen_px, "expected screen-px map labels at zoom 0.2");

        // 5. egui Context pixels_per_point follows native_pixels_per_point 1.0 -> 2.0.
        #[cfg(feature = "egui-ui")]
        {
            let ctx = egui::Context::default();
            wall_ui::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
            for expected_ppp in [1.0_f32, 2.0_f32] {
                let mut raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1600.0, 1000.0),
                    )),
                    ..Default::default()
                };
                raw.viewports
                    .entry(egui::ViewportId::ROOT)
                    .or_default()
                    .native_pixels_per_point = Some(expected_ppp);
                let out = wall_ui::ui::headless_pass(&ctx, raw, |_ui| {});
                assert!((out.pixels_per_point - expected_ppp).abs() < 1e-6);
                assert!((ctx.pixels_per_point() - expected_ppp).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn zero_size_resize_skips_reconfigure_without_corrupting_viewport() {
        let mut wall = test_wall();
        let base = WallStyle::default();
        let mut style = base.clone();
        assert!(
            sync_viewport_and_style(1600, 1000, 2.0, &base, &mut style, Some(&mut wall)).is_some()
        );
        assert_eq!(wall.frame().viewport, Size::new(800.0, 500.0));

        assert!(
            sync_viewport_and_style(0, 1000, 2.0, &base, &mut style, Some(&mut wall)).is_none()
        );
        assert!(
            sync_viewport_and_style(1600, 0, 2.0, &base, &mut style, Some(&mut wall)).is_none()
        );
        assert!(sync_viewport_and_style(0, 0, 2.0, &base, &mut style, Some(&mut wall)).is_none());
        // Wall viewport stays valid and unchanged across collapsed/minimised 0×0 events.
        assert_eq!(wall.frame().viewport, Size::new(800.0, 500.0));
    }

    #[test]
    fn os_fullscreen_shortcut_is_separate_from_wall_fullscreen_chords() {
        let mut ctrl_cmd = ModifiersState::empty();
        ctrl_cmd.set(ModifiersState::SUPER, true);
        ctrl_cmd.set(ModifiersState::CONTROL, true);
        assert!(is_os_fullscreen_shortcut(
            Platform::Mac,
            ctrl_cmd,
            KeyCode::KeyF,
            ElementState::Pressed,
            false,
        ));
        // Plain ⌘F, ⌘↵ (wall.fullscreen), and key repeats do NOT trigger OS fullscreen.
        let mut cmd_only = ModifiersState::empty();
        cmd_only.set(ModifiersState::SUPER, true);
        assert!(!is_os_fullscreen_shortcut(
            Platform::Mac,
            cmd_only,
            KeyCode::KeyF,
            ElementState::Pressed,
            false,
        ));
        assert!(!is_os_fullscreen_shortcut(
            Platform::Mac,
            cmd_only,
            KeyCode::Enter,
            ElementState::Pressed,
            false,
        ));
        assert!(!is_os_fullscreen_shortcut(
            Platform::Mac,
            ctrl_cmd,
            KeyCode::KeyF,
            ElementState::Pressed,
            true,
        ));

        // Linux/Windows: plain F11 toggles OS fullscreen; Ctrl+Alt+Enter (wall.fullscreen) does not.
        assert!(is_os_fullscreen_shortcut(
            Platform::Other,
            ModifiersState::empty(),
            KeyCode::F11,
            ElementState::Pressed,
            false,
        ));
        let mut ctrl_alt = ModifiersState::empty();
        ctrl_alt.set(ModifiersState::CONTROL, true);
        ctrl_alt.set(ModifiersState::ALT, true);
        assert!(!is_os_fullscreen_shortcut(
            Platform::Other,
            ctrl_alt,
            KeyCode::Enter,
            ElementState::Pressed,
            false,
        ));
    }

    #[test]
    fn window_blur_makes_cursor_hollow_and_cancels_close_hold_until_refocused() {
        let mut wall = test_wall();
        let active_id = wall.focused_id().expect("focused terminal").to_string();
        let _ = wall.drain_effects();

        // Start a held close chord (`⌘X`) on the focused terminal before blur.
        let empty_lookup = screen_lookup(|_| None);
        let _ = wall.key(
            &KeyEvent {
                code: "KeyX".to_string(),
                key: "x".to_string(),
                text: None,
                pressed: true,
                repeat: false,
                mods: Mods {
                    meta: true,
                    ..Mods::default()
                },
            },
            &empty_lookup,
        );
        let _ = wall.tick(0.05, 50.0);
        assert!(
            wall.frame()
                .terminals
                .iter()
                .find(|t| t.id == active_id)
                .and_then(|t| t.close_hold_progress)
                .is_some(),
            "close hold ring should be active before blur"
        );

        let mut win = WindowLifecycle::new();
        assert_eq!(win.terminal_draw_focus(true, false), (true, None));

        let mut mods = ModifiersState::SUPER;
        let mut buttons = 1_u8;
        win.on_focused(
            false,
            Some(&mut wall),
            Point::new(200.0, 200.0),
            100.0,
            &mut mods,
            &mut buttons,
        );
        assert!(!win.is_window_focused());
        assert_eq!(mods, ModifiersState::empty());
        assert_eq!(buttons, 0);

        // Focused terminal's draw flag drops to false (hollow cursor + no blink timer),
        // while the wall keeps `active_id` remembered as focused with a quiet green border.
        let (draw_focused, border) = win.terminal_draw_focus(true, false);
        assert!(!draw_focused);
        assert!(border.is_some());
        assert_eq!(wall.focused_id(), Some(active_id.as_str()));

        // Ticking well past close_hold_ms must NOT kill t1 after blur cancelled the hold.
        let _ = wall.tick(1.0, 1200.0);
        let effects = wall.drain_effects();
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, WallEffect::KillTerminal { .. })),
            "blur must cancel held close chord before it kills t1"
        );

        // Refocusing the window restores solid cursor (`draw_focused == true`).
        win.on_focused(
            true,
            Some(&mut wall),
            Point::new(200.0, 200.0),
            1300.0,
            &mut mods,
            &mut buttons,
        );
        assert_eq!(win.terminal_draw_focus(true, false), (true, None));
    }

    #[test]
    fn every_wall_cursor_maps_to_distinct_winit_cursor_icon() {
        assert_eq!(CURSOR_TABLE.len(), 13);
        for (i, entry) in CURSOR_TABLE.iter().enumerate() {
            assert_eq!(entry.wall.as_css(), entry.css);
            assert_eq!(cursor_of(entry.wall), entry.winit);
            for other in &CURSOR_TABLE[..i] {
                assert_ne!(
                    entry.winit, other.winit,
                    "duplicate winit cursor mapping for {} and {}",
                    other.css, entry.css
                );
            }
        }
    }

    #[test]
    fn apply_style_config_updates_colours_and_preserves_hidpi_scaling_and_padding() {
        let mut win = WindowLifecycle::new();
        win.scale_factor = 2.0;
        let mut renderer_style = WallStyle {
            panel_padding: 0.42,
            ..WallStyle::default()
        };

        let next = wall_core::live_config::WallStyleConfig {
            clear_color: [0.1, 0.2, 0.3, 1.0],
            border_focused_color: [0.9, 0.3, 0.1, 1.0],
            border_width_px: 2.5,
            cursor_border_px: 2.0,
            show_glyphs_px: 1.5,
            ..wall_core::live_config::WallStyleConfig::default()
        };

        win.apply_style_config(&next, &mut renderer_style);
        assert_eq!(renderer_style.clear_color, [0.1, 0.2, 0.3, 1.0]);
        assert_eq!(renderer_style.border_focused_color, [0.9, 0.3, 0.1, 1.0]);
        assert!((renderer_style.border_width_px - 5.0).abs() < 1e-6);
        assert!((renderer_style.cursor_border_px - 4.0).abs() < 1e-6);
        assert!((renderer_style.show_glyphs_px - 3.0).abs() < 1e-6);
        assert!((renderer_style.panel_padding - 0.42).abs() < 1e-6);
        assert!((win.base_style.border_width_px - 2.5).abs() < 1e-6);
    }
}
