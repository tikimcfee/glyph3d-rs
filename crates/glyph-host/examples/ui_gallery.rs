//! Stage's chrome rendered to PNG by Stage's own compositor, without a Stage: no window, no
//! `g3d-termd`, no bus. The scenes and their fixture data are `glyph_ui::gallery`'s; this draws
//! them with `glyph-compose` on a headless device and writes a manifest of what is where.
//!
//! ```sh
//! cargo run -p glyph-host --example ui_gallery -- --list
//! cargo run -p glyph-host --example ui_gallery -- --no-render --out target/ui-gallery
//! cargo glyph gpu-run cargo run -p glyph-host --example ui_gallery -- \
//!     --scene all --theme dark,tokyo_night --scale 1,2 --crop --out target/ui-gallery
//! ```
//!
//! Each picture is `<out>/<scene>__<theme>__<scale>x[__<label>].png` (`--crop` adds
//! `…__crop.png`, the scene's subject alone). `<out>/manifest.json` has one entry per picture:
//! its scene, theme, size, scale and font, both audits (`glyph_ui::audit_draw_list`'s default
//! and strict configurations, counted by kind), and every hit box and text run in viewport
//! pixels, so a reviewer or a harness names an element by its layer and hit id. A run adds its
//! entries to the manifest that is there, replacing those of the same name, and a line to its
//! `runs` (revision, adapter, the entries it wrote and, with `--report-vram`, the GPU memory
//! `nvidia-smi` attributes to the process after its first picture).
//!
//! `--no-render` writes the manifest alone and never touches a GPU. A render makes a device:
//! on a host that shares its GPU, go through `cargo glyph gpu-run`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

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
use glyph_ui::{theme_preset_by_name, AuditConfig, ThemePresetSpec, THEME_PRESETS};
use glyph_wm::{Bounds3D, ClipBox, LayerSurfaceId, OutputId, Rect2D, Transform3D, WindowId};
use serde::Serialize;
use serde_json::{json, Value};
use term_cells::{Cell, Screen};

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
    Ok(Plan {
        scenes,
        themes,
        size: parse_size(&args.size)?,
        scales,
        label: args.label.clone(),
    })
}

/// `<scene>__<theme>__<scale>x[__<label>]`: an entry's name in the manifest and its file's stem.
fn entry_name(scene: GalleryScene, theme: &str, scale: u32, label: Option<&str>) -> String {
    let mut name = format!("{}__{theme}__{scale}x", scene.name());
    if let Some(label) = label {
        name.push_str("__");
        name.push_str(label);
    }
    name
}

/// Runs `program` and returns what it printed, or `None` when it is missing, fails or takes
/// longer than `limit` (it is then killed: it is this process's own child).
fn output_within(
    program: &str,
    args: &[&str],
    dir: Option<&Path>,
    limit: Duration,
) -> Option<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let mut child = command.spawn().ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // The few lines asked for here fit a pipe's buffer, so reading after the exit cannot block.
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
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

/// The device and the compositor, set up as Stage sets its own up.
struct Renderer {
    gpu: GpuContext,
    compositor: StageCompositor,
}

impl Renderer {
    fn new(family: &str, weight: f32) -> Result<Self, String> {
        let gpu = pollster::block_on(glyph_gpu::gpu::init(None));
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
                        kill_arm_progress: 0.0,
                        opacity: 1.0,
                        title_bar: Some(&layer.draw_list),
                        content: WindowContent::Terminal {
                            screen,
                            cell_size: CELL_SIZE,
                            cursor_visible: window.focused,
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

/// The manifest at `path`, when there is one this tool wrote: its entries by name, and its runs.
fn read_manifest(path: &Path) -> (BTreeMap<String, Value>, Vec<Value>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (BTreeMap::new(), Vec::new());
    };
    let Ok(Value::Object(mut manifest)) = serde_json::from_str::<Value>(&text) else {
        eprintln!(
            "ui_gallery: {} is not a manifest; starting a new one",
            path.display()
        );
        return (BTreeMap::new(), Vec::new());
    };
    let list = |key: &str, manifest: &mut serde_json::Map<String, Value>| match manifest.remove(key)
    {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let entries = list("entries", &mut manifest)
        .into_iter()
        .filter_map(|e| Some((e.get("name")?.as_str()?.to_owned(), e)))
        .collect();
    (entries, list("runs", &mut manifest))
}

fn run(args: &Args) -> Result<(), String> {
    let plan = plan(args)?;
    let out = &args.out;
    std::fs::create_dir_all(out).map_err(|e| format!("cannot make {}: {e}", out.display()))?;
    let manifest_path = out.join("manifest.json");
    let (mut entries, mut runs) = read_manifest(&manifest_path);
    let mut run_entries = Vec::new();
    let (rev, dirty) = git_rev();

    let mut renderer = if args.no_render {
        None
    } else {
        Some(Renderer::new(&args.font_family, args.font_weight)?)
    };
    let adapter = renderer.as_ref().map(Renderer::adapter);
    if let Some(adapter) = &adapter {
        println!("ui_gallery: adapter {adapter}");
    }

    let viewport = (plan.size.0 as f32, plan.size.1 as f32);
    let mut vram_mib: Option<u64> = None;
    let mut vram_asked = false;
    let mut written = 0usize;
    for preset in &plan.themes {
        let mut look = GalleryLook::from_preset(preset);
        if let Some(px) = args.font_px {
            look.theme.font_px = px;
        }
        for &scale in &plan.scales {
            for &scene in &plan.scenes {
                let name = entry_name(scene, preset.name, scale, plan.label.as_deref());
                let frame = build_scene(scene, viewport, &look);
                let strict = report(&frame, &AuditConfig::strict());
                let default = audit(&frame, &AuditConfig::default());

                let mut file = None;
                let mut crop_file = None;
                if let Some(renderer) = renderer.as_mut() {
                    let image = renderer.render(&frame, &look, scale)?;
                    if args.report_vram && !vram_asked {
                        vram_asked = true;
                        vram_mib = own_vram_mib();
                    }
                    // A picture of one colour is a render that drew nothing.
                    if inked(&image) == 0 {
                        return Err(format!("{name}: the picture is blank"));
                    }
                    let png = format!("{name}.png");
                    let save = |image: &image::RgbaImage, file: &str| {
                        let path = out.join(file);
                        image
                            .save(&path)
                            .map_err(|e| format!("cannot write {}: {e}", path.display()))
                    };
                    save(&image, &png)?;
                    file = Some(png);
                    if args.crop {
                        let png = format!("{name}__crop.png");
                        save(&cropped(&image, frame.crop, scale), &png)?;
                        crop_file = Some(png);
                    }
                    written += 1;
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
                    font: Font {
                        family: &args.font_family,
                        weight: args.font_weight,
                        px: look.theme.font_px,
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
                let entry = serde_json::to_string(&entry)
                    .and_then(|text| serde_json::from_str::<Value>(&text))
                    .map_err(|e| e.to_string())?;
                run_entries.push(name.clone());
                entries.insert(name, entry);
            }
        }
    }

    let total = entries.len();
    runs.push(json!({
        "git_rev": rev,
        "git_dirty": dirty,
        "adapter": adapter,
        "vram_mib": vram_mib,
        "pictures": written,
        "entries": run_entries,
    }));
    // The revision and the adapter at the top are the last run's; `runs` has every run's.
    let manifest = json!({
        "tool": "ui_gallery",
        "version": 1,
        "git_rev": rev,
        "git_dirty": dirty,
        "adapter": adapter,
        "runs": runs,
        "entries": entries.into_values().collect::<Vec<_>>(),
    });
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    std::fs::write(&manifest_path, text + "\n")
        .map_err(|e| format!("cannot write {}: {e}", manifest_path.display()))?;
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
    Ok(())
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
        println!("font families:");
        for family in FONT_FAMILIES {
            println!("  {family}");
        }
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ui_gallery: {e}");
            ExitCode::from(2)
        }
    }
}
