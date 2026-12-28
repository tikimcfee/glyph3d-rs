//! Stage's chrome rendered to PNG by Stage's own compositor, without a Stage: no window, no
//! `g3d-termd`, no bus. The scenes and their fixture data are `glyph_ui::gallery`'s; this draws
//! them with `glyph-compose` on a headless device and writes a manifest of what is where.
//!
//! ```sh
//! cargo run -p glyph-host --example ui_gallery -- --list
//! cargo run -p glyph-host --example ui_gallery -- --no-render --out target/ui-gallery
//! cargo glyph gpu-run cargo run -p glyph-host --example ui_gallery -- \
//!     --scene all --theme dark,tokyo_night --scale 1,2 --crop --out target/ui-gallery
//! cargo glyph gpu-run cargo run -p glyph-host --example ui_gallery -- \
//!     --scene dock-workspace,dock-workspace-hover --dock-rows two-line --label two-line
//! ```
//!
//! Each picture is `<out>/<scene>__<theme>__<scale>x[__<label>].png` (`--crop` adds
//! `…__crop.png`, the scene's subject alone); a run with another `--size`, font family, weight
//! or `--font-px` puts that in the name too (`…__2x__800x600__13px`), so it writes beside the
//! earlier pictures and not over them. `<out>/manifest.json` has one entry per picture:
//! its scene, theme, size, scale and font, both audits (`glyph_ui::audit_draw_list`'s default
//! and strict configurations, counted by kind), and every hit box and text run in viewport
//! pixels, so a reviewer or a harness names an element by its layer and hit id. A run adds its
//! entries to the manifest that is there, replacing those of the same name, and a line to its
//! `runs` (revision, adapter, the entries it wrote and, with `--report-vram`, the GPU memory
//! `nvidia-smi` attributes to the process after its first picture).
//!
//! The manifest is written whole or not at all (a temporary file renamed over it, under a lock
//! on `<out>/manifest.lock` held for the run), also when a run fails half way: the entries of
//! the pictures it finished are in it, the run's line says what failed, and a picture it had
//! begun to replace is entered as unknown rather than as what it was. A run that draws nothing
//! (`--no-render`) never replaces an entry that has a picture.
//!
//! `--no-render` writes the manifest alone and never touches a GPU. A render makes a device:
//! on a host that shares its GPU, go through `cargo glyph gpu-run`. One picture is at most
//! 128 MiB of pixels (a 3840x2160 viewport at 2x) unless `--allow-large-pictures` is given.
//! Exit status: 0 done, 1 a failure (no GPU adapter, a blank or unwritable picture), 2 usage.

#[path = "ui_gallery/manifest.rs"]
mod manifest;
#[path = "ui_gallery/process.rs"]
mod process;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use glam::Vec3;
use glyph_compose::batch::TextRenderConfig;
use glyph_compose::fonts::{
    DEFAULT_STAGE_FONT_WEIGHT, MAX_STAGE_FONT_WEIGHT, MIN_STAGE_FONT_WEIGHT,
};
use glyph_compose::{
    ComposeFrame, HudLayerDraw, StageCamera, StageCompositor, WindowContent, WindowDraw,
    OFFSCREEN_FORMAT,
};
use glyph_gpu::gpu::GpuContext;
use glyph_ui::gallery::{
    audit, build_scene, report, AuditSummary, GalleryFrame, GalleryLook, GalleryScene, LayerReport,
};
use glyph_ui::{theme_preset_by_name, AuditConfig, DockRowStyle, ThemePresetSpec, THEME_PRESETS};
use glyph_wm::{Bounds3D, ClipBox, LayerSurfaceId, OutputId, Rect2D, Transform3D, WindowId};
use serde::Serialize;
use serde_json::{json, Value};
use term_cells::{Cell, Screen};

use crate::manifest::{check_picture_size, entry_name, Manifest, Recorded, Variant};
use crate::process::output_within;

/// The family Stage's settings start with (`compose.font_family`).
const DEFAULT_FONT_FAMILY: &str = "monaspace-neon";
/// The bundled families `compose.font_family` takes.
const FONT_FAMILIES: [&str; 3] = [DEFAULT_FONT_FAMILY, "monaspace-argon", "cousine"];
/// A terminal's default cell height (`terminal.cell_height`), and its width at Monaspace's
/// aspect.
const CELL_SIZE: (f32, f32) = (9.0, 20.0);
/// The largest side of a viewport, in logical pixels.
const MAX_SIDE: u32 = 8192;

#[derive(Parser, Debug)]
#[command(
    name = "ui_gallery",
    about = "Render Stage's chrome to PNG from fixture data"
)]
struct Args {
    /// Print the scenes and the theme presets, and exit.
    #[arg(long)]
    list: bool,
    /// Scenes to build: names separated by commas, or `all`.
    #[arg(long, default_value = "all")]
    scene: String,
    /// Theme presets: names separated by commas, or `all`.
    #[arg(long, default_value = "dark")]
    theme: String,
    /// The viewport in logical pixels, `WxH`.
    #[arg(long, default_value = "1440x900")]
    size: String,
    /// Device pixels per logical pixel: `1`, `2` or `1,2`.
    #[arg(long, default_value = "1")]
    scale: String,
    /// Font family (`compose.font_family`): monaspace-neon, monaspace-argon or cousine.
    #[arg(long, default_value = DEFAULT_FONT_FAMILY)]
    font_family: String,
    /// Font weight (`compose.font_weight`), 200 to 800.
    #[arg(long, default_value_t = DEFAULT_STAGE_FONT_WEIGHT)]
    font_weight: f32,
    /// The theme's font size in logical pixels (`theme.font_px`); the preset's own when absent.
    #[arg(long)]
    font_px: Option<f32>,
    /// How the dock draws its rows: cards, two-line, adaptive, compact or classic.
    #[arg(long, default_value = "cards")]
    dock_rows: String,
    /// A name for this variant, appended to file names (letters, digits, `.`, `_`, `-`).
    #[arg(long)]
    label: Option<String>,
    /// Where the pictures and `manifest.json` go.
    #[arg(long, default_value = "target/ui-gallery")]
    out: PathBuf,
    /// Also write each scene's subject alone, as `…__crop.png`.
    #[arg(long)]
    crop: bool,
    /// Write the manifest only: no device, no pictures.
    #[arg(long)]
    no_render: bool,
    /// After the first picture, ask `nvidia-smi` what this process holds and record it.
    #[arg(long)]
    report_vram: bool,
    /// Let one picture be more than 128 MiB of pixels (up to an 8192x8192 viewport at 2x,
    /// about a gibibyte of GPU memory for the one picture).
    #[arg(long)]
    allow_large_pictures: bool,
}

/// One picture's entry in the manifest.
#[derive(Serialize)]
struct Entry<'a> {
    name: &'a str,
    file: Option<String>,
    crop_file: Option<String>,
    rendered: bool,
    scene: &'a str,
    theme: &'a str,
    /// The viewport in logical pixels; the picture is `scale` times that.
    size: [u32; 2],
    scale: u32,
    label: Option<&'a str>,
    /// The dock's row style (`--dock-rows`).
    dock_rows: &'a str,
    font: Font<'a>,
    git_rev: &'a str,
    git_dirty: Option<bool>,
    /// The subject's rect in logical pixels, what `crop_file` shows.
    crop: [f32; 4],
    audit: Audits<'a>,
    layers: &'a [LayerReport],
}

#[derive(Serialize)]
struct Font<'a> {
    family: &'a str,
    weight: f32,
    px: f32,
    /// The font's advance in em: what the scene's text was measured with.
    char_aspect: f32,
}

#[derive(Serialize)]
struct Audits<'a> {
    default: AuditCount<'a>,
    strict: &'a AuditSummary,
}

#[derive(Serialize)]
struct AuditCount<'a> {
    total: usize,
    by_kind: &'a BTreeMap<String, usize>,
}

/// What a run draws, checked.
struct Plan {
    scenes: Vec<GalleryScene>,
    themes: Vec<&'static ThemePresetSpec>,
    size: (u32, u32),
    scales: Vec<u32>,
    label: Option<String>,
    dock_rows: DockRowStyle,
}

fn parse_list<T>(
    raw: &str,
    all: impl Fn() -> Vec<T>,
    one: impl Fn(&str) -> Option<T>,
    what: &str,
) -> Result<Vec<T>, String> {
    if raw.trim() == "all" {
        return Ok(all());
    }
    let mut out = Vec::new();
    for name in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        out.push(one(name).ok_or_else(|| format!("no {what} {name:?} (see --list)"))?);
    }
    if out.is_empty() {
        return Err(format!("no {what} named"));
    }
    Ok(out)
}

fn parse_size(raw: &str) -> Result<(u32, u32), String> {
    let bad = || format!("--size takes WxH in 1..={MAX_SIDE}, as 1440x900 (got {raw:?})");
    let (w, h) = raw.trim().split_once(['x', 'X']).ok_or_else(bad)?;
    let side = |s: &str| {
        s.parse::<u32>()
            .ok()
            .filter(|v| (1..=MAX_SIDE).contains(v))
            .ok_or_else(bad)
    };
    Ok((side(w)?, side(h)?))
}

fn plan(args: &Args) -> Result<Plan, String> {
    let scenes = parse_list(
        &args.scene,
        || GalleryScene::ALL.to_vec(),
        GalleryScene::parse,
        "scene",
    )?;
    let themes = parse_list(
        &args.theme,
        || THEME_PRESETS.iter().collect(),
        theme_preset_by_name,
        "theme preset",
    )?;
    let scales = parse_list(
        &args.scale,
        || vec![1, 2],
        |s| s.parse::<u32>().ok().filter(|v| (1..=2).contains(v)),
        "scale (1 or 2)",
    )?;
    if !FONT_FAMILIES.contains(&args.font_family.as_str()) {
        return Err(format!(
            "no font family {:?} (one of {})",
            args.font_family,
            FONT_FAMILIES.join(", ")
        ));
    }
    if !(MIN_STAGE_FONT_WEIGHT..=MAX_STAGE_FONT_WEIGHT).contains(&args.font_weight) {
        return Err(format!(
            "--font-weight is {MIN_STAGE_FONT_WEIGHT} to {MAX_STAGE_FONT_WEIGHT} (got {})",
            args.font_weight
        ));
    }
    if let Some(px) = args.font_px {
        if !(6.0..=48.0).contains(&px) {
            return Err(format!("--font-px is 6 to 48 (got {px})"));
        }
    }
    if let Some(label) = &args.label {
        let ok = !label.is_empty()
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !ok || label.contains("__") {
            return Err(format!(
                "--label takes letters, digits, '.', '_' and '-', without \"__\" (got {label:?})"
            ));
        }
    }
    let size = parse_size(&args.size)?;
    if !args.no_render {
        for &scale in &scales {
            check_picture_size(size, scale, args.allow_large_pictures)?;
        }
    }
    let dock_rows = DockRowStyle::parse(&args.dock_rows).ok_or_else(|| {
        let names: Vec<_> = DockRowStyle::ALL.iter().map(|s| s.as_str()).collect();
        format!(
            "no dock row style {:?} (one of {})",
            args.dock_rows,
            names.join(", ")
        )
    })?;
    Ok(Plan {
        dock_rows,
        scenes,
        themes,
        size,
        scales,
        label: args.label.clone(),
    })
}

/// The checkout's short revision and whether its tree differs from it.
fn git_rev() -> (String, Option<bool>) {
    let root = glyph_text::checkout_root();
    let limit = Duration::from_secs(10);
    let git = |args: &[&str]| output_within("git", args, root.as_deref(), limit);
    let rev = git(&["rev-parse", "--short", "HEAD"]).filter(|s| !s.is_empty());
    let dirty = git(&["status", "--porcelain"]).map(|s| !s.is_empty());
    (rev.unwrap_or_else(|| "unknown".to_owned()), dirty)
}

/// MiB of GPU memory `nvidia-smi` attributes to this process, when it lists it.
fn own_vram_mib() -> Option<u64> {
    let listed = output_within(
        "nvidia-smi",
        &[
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ],
        None,
        Duration::from_secs(10),
    )?;
    let pid = std::process::id().to_string();
    listed.lines().find_map(|line| {
        let (line_pid, mib) = line.split_once(',')?;
        (line_pid.trim() == pid).then(|| mib.trim().parse().ok())?
    })
}

/// The advance in em of `family` at `weight`, read off the bundled fonts without a device:
/// what Stage's compositor reports as its font's aspect, and what the scenes measure text with.
fn font_aspect(family: &str, weight: f32) -> Result<f32, String> {
    let mut font = glyph_compose::fonts::load_stage_font_with_weight(None, weight)
        .map_err(|e| format!("the bundled fonts did not load: {e}"))?;
    if !font.set_family_by_name(family) {
        return Err(format!("the font chain has no family {family:?}"));
    }
    Ok(font.aspect)
}

/// The device and the compositor, set up as Stage sets its own up.
struct Renderer {
    gpu: GpuContext,
    compositor: StageCompositor,
}

impl Renderer {
    fn new(family: &str, weight: f32) -> Result<Self, String> {
        // `init` panics when there is no adapter or no device (it has nothing to fall back
        // to). Here that is a run that cannot draw, which ends with a message and a status.
        let gpu = std::panic::catch_unwind(|| pollster::block_on(glyph_gpu::gpu::init(None)))
            .map_err(|_| {
                "no GPU adapter or device to draw with (see the message above); \
                 --no-render writes the manifest alone"
                    .to_owned()
            })?;
        let mut compositor = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        if !compositor.has_font() {
            return Err("the bundled fonts did not load: there would be no text".to_owned());
        }
        // A new compositor has Monaspace Neon active; the others are switched to.
        if family != DEFAULT_FONT_FAMILY && !compositor.set_font_family(family) {
            return Err(format!("the font chain has no family {family:?}"));
        }
        compositor.set_text_render_config(
            &gpu,
            TextRenderConfig {
                font_weight: weight,
                ..TextRenderConfig::default()
            },
        );
        Ok(Self { gpu, compositor })
    }

    fn adapter(&self) -> Value {
        let p = &self.gpu.profile;
        json!({
            "name": p.device_name,
            "backend": format!("{:?}", p.backend),
            "device_type": format!("{:?}", p.device_type),
            "driver": p.driver,
            "driver_info": p.driver_info,
        })
    }

    /// `frame` at `scale` device pixels per logical pixel: tightly packed sRGB RGBA8.
    fn render(
        &mut self,
        frame: &GalleryFrame,
        look: &GalleryLook,
        scale: u32,
    ) -> Result<image::RgbaImage, String> {
        self.compositor.set_theme(look.theme.clone());
        let (w, h) = frame.viewport;
        let (px_w, px_h) = ((w as u32) * scale, (h as u32) * scale);

        // A window's terminal, filled before the draws that borrow it.
        let screens: Vec<Option<Screen>> = frame
            .layers
            .iter()
            .map(|layer| {
                let window = layer.window.as_ref()?;
                let body_h = (window.rect[3] - layer.rect[3]).max(0.0);
                let size = (window.rect[2], body_h);
                let colors = (frame.terminal_fg, frame.terminal_bg);
                Some(terminal_screen(&window.body, size, colors))
            })
            .collect();

        let mut windows = Vec::new();
        let mut hud_layers = Vec::new();
        for (i, (layer, screen)) in frame.layers.iter().zip(&screens).enumerate() {
            match (&layer.window, screen) {
                (Some(window), Some(screen)) => {
                    let [x, y, width, height] = window.rect;
                    let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
                    let bounds = Bounds3D::flat(width, height);
                    windows.push(WindowDraw {
                        id: WindowId(window.id),
                        transform,
                        bounds,
                        clip: Some(ClipBox::from_slab(transform, bounds)),
                        focused: window.focused,
                        urgent: window.urgent,
                        floating: false,
                        kill_arm_progress: 0.0,
                        opacity: 1.0,
                        title_bar: Some(&layer.draw_list),
                        content: WindowContent::Terminal {
                            screen,
                            cell_size: CELL_SIZE,
                            cursor_visible: window.focused,
                            cursor_focused: window.focused,
                            selection: None,
                        },
                        overlays: &[],
                        glyph_mode: None,
                    });
                }
                _ => hud_layers.push(HudLayerDraw {
                    layer_id: LayerSurfaceId(900 + i as u64),
                    rect: Rect2D::new(layer.rect[0], layer.rect[1], layer.rect[2], layer.rect[3]),
                    draw_list: &layer.draw_list,
                }),
            }
        }
        let compose = ComposeFrame {
            output_id: OutputId(1),
            // Pixel-exact ortho: the viewport's centre, +Y up.
            camera: StageCamera {
                target: Vec3::new(w * 0.5, -h * 0.5, 0.0),
                ..StageCamera::default()
            },
            clear_color: frame.clear_color,
            windows: &windows,
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: None,
        };
        let rgba = self.compositor.try_render_to_rgba_scaled(
            &self.gpu,
            px_w,
            px_h,
            scale as f32,
            &compose,
        )?;
        image::RgbaImage::from_raw(px_w, px_h, rgba)
            .ok_or_else(|| format!("the readback is not {px_w}x{px_h} RGBA8"))
    }
}

/// `term_cells`' packing of an sRGB colour.
fn packed(color: [f32; 4]) -> u32 {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    term_cells::rgba(
        byte(color[0]),
        byte(color[1]),
        byte(color[2]),
        byte(color[3]),
    )
}

/// A terminal of the cells that fit `size`, showing `lines` in `(foreground, background)`.
fn terminal_screen(lines: &[String], size: (f32, f32), colors: ([f32; 4], [f32; 4])) -> Screen {
    let cols = ((size.0 / CELL_SIZE.0).floor() as u16).max(1);
    let rows = ((size.1 / CELL_SIZE.1).floor() as u16).max(1);
    let mut screen = Screen::new(cols, rows);
    screen.default_fg = packed(colors.0);
    screen.default_bg = packed(colors.1);
    screen.reset_styles(screen.default_fg);
    let mut last = (0u16, 0u16);
    for (r, line) in lines.iter().enumerate().take(usize::from(rows)) {
        let r = r as u16;
        let mut c = 0u16;
        for (cell, ch) in screen.row_mut(r).iter_mut().zip(line.chars()) {
            *cell = Cell {
                content: u32::from(ch),
                ..Cell::BLANK
            };
            c += 1;
        }
        screen.touch_row(r);
        last = (r, c);
    }
    screen.cursor.row = last.0;
    screen.cursor.col = last.1.min(cols - 1);
    screen.cursor.visible = true;
    screen
}

/// `rect` of logical pixels as a sub-image of `image` at `scale`.
fn cropped(image: &image::RgbaImage, rect: [f32; 4], scale: u32) -> image::RgbaImage {
    let s = scale as f32;
    let x = ((rect[0] * s).floor().max(0.0) as u32).min(image.width().saturating_sub(1));
    let y = ((rect[1] * s).floor().max(0.0) as u32).min(image.height().saturating_sub(1));
    let w = ((rect[2] * s).ceil() as u32).clamp(1, image.width() - x);
    let h = ((rect[3] * s).ceil() as u32).clamp(1, image.height() - y);
    image::imageops::crop_imm(image, x, y, w, h).to_image()
}

/// How many pixels of `image` differ from its top-left one.
fn inked(image: &image::RgbaImage) -> usize {
    let first = *image.get_pixel(0, 0);
    image.pixels().filter(|p| **p != first).count()
}

/// Why a run ended early: a mistake in what was asked (exit 2), or something that failed
/// (exit 1).
enum Stopped {
    Usage(String),
    Failed(String),
}

/// `image` as a PNG in memory, so its file can be written whole or not at all.
fn png_bytes(image: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut encoded = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    Ok(encoded.into_inner())
}

/// Why a picture was not written, and whether a file of its name may have been replaced by
/// then (so that what the manifest said of it is no longer known to be true).
struct PictureFailed {
    began: bool,
    error: String,
}

/// Draws one scene and writes its picture (and its crop): their file names.
fn write_pictures(
    renderer: &mut Renderer,
    frame: &GalleryFrame,
    look: &GalleryLook,
    scale: u32,
    out: &Path,
    name: &str,
    crop: bool,
) -> Result<(String, Option<String>), PictureFailed> {
    let before = |error: String| PictureFailed {
        began: false,
        error,
    };
    let image = renderer.render(frame, look, scale).map_err(before)?;
    // A picture of one colour is a render that drew nothing.
    if inked(&image) == 0 {
        return Err(before("the picture is blank".to_owned()));
    }
    // Both are encoded before either file is touched.
    let png = (format!("{name}.png"), png_bytes(&image).map_err(before)?);
    let crop = if crop {
        let cut = cropped(&image, frame.crop, scale);
        Some((
            format!("{name}__crop.png"),
            png_bytes(&cut).map_err(before)?,
        ))
    } else {
        None
    };
    let save = |file: &str, bytes: &[u8]| {
        let path = out.join(file);
        local_sock::write_atomic(&path, bytes).map_err(|e| PictureFailed {
            began: true,
            error: format!("cannot write {}: {e}", path.display()),
        })
    };
    if let Some((file, bytes)) = &crop {
        save(file, bytes)?;
    }
    save(&png.0, &png.1)?;
    Ok((png.0, crop.map(|c| c.0)))
}

fn run(args: &Args) -> Result<(), Stopped> {
    let plan = plan(args).map_err(Stopped::Usage)?;
    let failed = |e: String| Stopped::Failed(e);
    let out = &args.out;
    std::fs::create_dir_all(out)
        .map_err(|e| failed(format!("cannot make {}: {e}", out.display())))?;
    // One run at a time reads, changes and writes a directory's manifest.
    let lock_path = out.join("manifest.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| failed(format!("cannot open {}: {e}", lock_path.display())))?;
    if lock.try_lock().is_err() {
        eprintln!("ui_gallery: waiting for another run in {}", out.display());
        lock.lock()
            .map_err(|e| failed(format!("cannot lock {}: {e}", lock_path.display())))?;
    }
    let manifest_path = out.join("manifest.json");
    let mut manifest = Manifest::read(&manifest_path);
    let mut run_entries = Vec::new();
    let mut kept_pictured = Vec::new();
    let (rev, dirty) = git_rev();

    let mut renderer = if args.no_render {
        None
    } else {
        Some(Renderer::new(&args.font_family, args.font_weight).map_err(failed)?)
    };
    let adapter = renderer.as_ref().map(Renderer::adapter);
    if let Some(adapter) = &adapter {
        println!("ui_gallery: adapter {adapter}");
    }

    let char_aspect = font_aspect(&args.font_family, args.font_weight).map_err(failed)?;
    if let Some(drawn) = renderer.as_ref().and_then(|r| r.compositor.font()) {
        if (drawn.aspect - char_aspect).abs() > 1e-4 {
            return Err(failed(format!(
                "the compositor's font advances {} em, the scenes measure with {char_aspect}",
                drawn.aspect
            )));
        }
    }
    let viewport = (plan.size.0 as f32, plan.size.1 as f32);
    let variant = Variant {
        size: plan.size,
        family: (args.font_family != DEFAULT_FONT_FAMILY).then_some(args.font_family.as_str()),
        weight: (args.font_weight != DEFAULT_STAGE_FONT_WEIGHT).then_some(args.font_weight),
        font_px: args.font_px,
        label: plan.label.as_deref(),
    };
    let mut vram_mib: Option<u64> = None;
    let mut vram_asked = false;
    let mut written = 0usize;
    // The first picture that fails ends the drawing; the manifest is written all the same.
    let mut failure: Option<String> = None;
    'all: for preset in &plan.themes {
        let mut look = GalleryLook::from_preset(preset)
            .with_char_aspect(char_aspect)
            .with_dock_rows(plan.dock_rows);
        if let Some(px) = args.font_px {
            look.theme.font_px = px;
        }
        for &scale in &plan.scales {
            for &scene in &plan.scenes {
                let name = entry_name(scene.name(), preset.name, scale, &variant);
                let frame = build_scene(scene, viewport, &look);
                let strict = report(&frame, &AuditConfig::strict());
                let default = audit(&frame, &AuditConfig::default());

                let mut file = None;
                let mut crop_file = None;
                if let Some(renderer) = renderer.as_mut() {
                    let pictures =
                        write_pictures(renderer, &frame, &look, scale, out, &name, args.crop);
                    if args.report_vram && !vram_asked {
                        vram_asked = true;
                        vram_mib = own_vram_mib();
                    }
                    match pictures {
                        Ok((png, crop)) => {
                            file = Some(png);
                            crop_file = crop;
                            written += 1;
                        }
                        Err(PictureFailed { began, error }) => {
                            if began {
                                manifest.forget_picture(&name, &error);
                            }
                            failure = Some(format!("{name}: {error}"));
                            break 'all;
                        }
                    }
                }
                println!(
                    "ui_gallery: {name}  audit default {} strict {}",
                    default.total, strict.audit.total
                );

                let entry = Entry {
                    name: &name,
                    file,
                    crop_file,
                    rendered: renderer.is_some(),
                    scene: scene.name(),
                    theme: preset.name,
                    size: [plan.size.0, plan.size.1],
                    scale,
                    label: plan.label.as_deref(),
                    dock_rows: plan.dock_rows.as_str(),
                    font: Font {
                        family: &args.font_family,
                        weight: args.font_weight,
                        px: look.theme.font_px,
                        char_aspect,
                    },
                    git_rev: &rev,
                    git_dirty: dirty,
                    crop: strict.crop,
                    audit: Audits {
                        default: AuditCount {
                            total: default.total,
                            by_kind: &default.by_kind,
                        },
                        strict: &strict.audit,
                    },
                    layers: &strict.layers,
                };
                // By way of text, so an `f32` is written as itself (134.2) and not as the
                // `f64` nearest to it (134.20001220703125).
                let entry = match serde_json::to_string(&entry)
                    .and_then(|text| serde_json::from_str::<Value>(&text))
                {
                    Ok(entry) => entry,
                    Err(e) => {
                        failure = Some(format!("{name}: {e}"));
                        break 'all;
                    }
                };
                match manifest.record(&name, entry, renderer.is_some()) {
                    Recorded::Written => run_entries.push(name),
                    Recorded::KeptPictured => {
                        println!("ui_gallery: {name}  has a picture: its entry stays as it is");
                        kept_pictured.push(name);
                    }
                }
            }
        }
    }

    let total = manifest.entries.len();
    manifest.runs.push(json!({
        "git_rev": rev,
        "git_dirty": dirty,
        "adapter": adapter,
        "vram_mib": vram_mib,
        "pictures": written,
        "entries": run_entries,
        "kept_pictured": kept_pictured,
        "error": failure,
    }));
    // The revision and the adapter at the top are the last run's; `runs` has every run's.
    let head = json!({ "git_rev": rev, "git_dirty": dirty, "adapter": adapter });
    let text = serde_json::to_string_pretty(&manifest.to_value(&head))
        .map_err(|e| failed(e.to_string()))?;
    local_sock::write_atomic(&manifest_path, (text + "\n").as_bytes())
        .map_err(|e| failed(format!("cannot write {}: {e}", manifest_path.display())))?;
    if args.report_vram {
        match vram_mib {
            Some(mib) => println!("ui_gallery: this process holds {mib} MiB of GPU memory"),
            None => println!("ui_gallery: nvidia-smi does not list this process"),
        }
    }
    println!(
        "ui_gallery: {written} picture(s) written, {total} entries in {}",
        manifest_path.display()
    );
    match failure {
        Some(e) => Err(failed(format!(
            "{e} (the manifest has the {written} picture(s) written before it)"
        ))),
        None => Ok(()),
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    if args.list {
        println!("scenes:");
        for scene in GalleryScene::ALL {
            println!("  {:<16} {}", scene.name(), scene.description());
        }
        println!("theme presets:");
        for preset in &THEME_PRESETS {
            println!("  {}", preset.name);
        }
        println!("dock row styles (--dock-rows):");
        for style in DockRowStyle::ALL {
            println!("  {}", style.as_str());
        }
        println!("font families:");
        for family in FONT_FAMILIES {
            println!("  {family}");
        }
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Stopped::Usage(e)) => {
            eprintln!("ui_gallery: {e}");
            ExitCode::from(2)
        }
        Err(Stopped::Failed(e)) => {
            eprintln!("ui_gallery: {e}");
            ExitCode::FAILURE
        }
    }
}
