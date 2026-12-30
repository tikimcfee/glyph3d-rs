//! Standalone offscreen GPU visual torture proof for `glyph3d-rs`'s pure-Rust font shaping
//! pipeline (`harfrust 0.12` + `skrifa 0.44` + `unicode-bidi` + `MODE_INK` + `fp14`
//! `vertical_offset_em` + `SparseEmojiSource` through the unified `glyph_field_derived.wgsl`).
//!
//! Usage:
//!   `cargo glyph gpu-run cargo run -p glyph-compose --example shaped_torture -- --out /path/to/shaped-torture.png`

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use glam::{Mat4, Vec3};
use glyph_compose::batch::{hud_view_proj_y_up, FieldCameraUniform};
use glyph_compose::{
    emit_shaped_line_slots, emit_shaped_line_slots_colored, pack_srgb_rgba8, ShapedLineItemSpec,
};
use glyph_field::{
    FieldFrameResources, FieldParams, FieldTargets, Footprint, GlyphFieldGpu, GroupRow,
    ItemParamsGpu, PipeMode, FIELD_FLAG_TARGET_SRGB, GROUP_ATLAS, GROUP_FRAME,
};
use glyph_field_derived::{DerivedField, DerivedFieldGpu, DerivedPipelines, DerivedSlot};
use glyph_font::{
    FontAtlas, FontSource, FontSpec, Variation, DEFAULT_FONT_FAMILY, MONASPACE_NEON_FAMILY,
    NOTO_SANS_FAMILY,
};
use glyph_gpu::{gpu, readback_rgba8};
use glyph_shaper::{OpenTypeFeature, ShapingFamilyKey, ShapingOptions, TextShaper};
use glyph_text::{SharedGlyphAtlas, SparseEmojiSource};
use wgpu::util::DeviceExt;

const IMAGE_WIDTH: u32 = 1680;
const IMAGE_HEIGHT: u32 = 1260;
const FIELD_BLOCK_SLOTS: usize = 65_536;
const GPU_WAIT_LIMIT: Duration = Duration::from_secs(15);

struct CliOptions {
    output_path: PathBuf,
    analytic_output_path: Option<PathBuf>,
}

fn parse_cli_options() -> CliOptions {
    let mut output_path = PathBuf::from("target/shaped-torture.png");
    let mut analytic_output_path = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" => {
                if let Some(path) = args.next() {
                    output_path = PathBuf::from(path);
                }
            }
            "--analytic-out" => {
                if let Some(path) = args.next() {
                    analytic_output_path = Some(PathBuf::from(path));
                }
            }
            _ => {}
        }
    }
    CliOptions {
        output_path,
        analytic_output_path,
    }
}

fn assets_fonts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts")
        .canonicalize()
        .expect("assets/fonts directory must exist")
}

fn find_system_font(candidates: &[&str]) -> Option<PathBuf> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

fn build_torture_atlas() -> (FontAtlas, Option<Arc<SparseEmojiSource>>, TortureFamilies) {
    let fonts_dir = assets_fonts_dir();

    // Register multi-script system fallbacks cleanly when installed on the host.
    let mut extra_fallbacks = Vec::new();
    for (label, candidates) in [
        (
            "Noto Sans Arabic",
            &[
                "/usr/share/fonts/noto/NotoSansArabic-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
            ][..],
        ),
        (
            "Noto Sans Hebrew",
            &[
                "/usr/share/fonts/noto/NotoSansHebrew-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSansHebrew-Regular.ttf",
            ][..],
        ),
        (
            "Noto Sans Devanagari",
            &[
                "/usr/share/fonts/noto/NotoSansDevanagari-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf",
            ][..],
        ),
        (
            "Noto Sans Thai",
            &[
                "/usr/share/fonts/noto/NotoSansThai-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf",
            ][..],
        ),
        (
            "Noto Sans CJK",
            &[
                "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            ][..],
        ),
    ] {
        if let Some(path) = find_system_font(candidates) {
            extra_fallbacks.push((label, path));
        }
    }

    // Build a dedicated multi-script font atlas that shares all extra scripts as fallback routes
    // for every family!
    let mut specs = glyph_font::default_font_chain(&fonts_dir);
    specs.push(glyph_font::noto_sans_family_spec(&fonts_dir));
    for (label, path) in extra_fallbacks {
        specs.push(FontSpec::new(label, FontSource::path(path)));
    }
    let mut atlas = FontAtlas::load(&specs).expect("load multi-script torture FontAtlas");

    // Register optical weight families on NotoSans-Variable.ttf (300, 500, 600).
    let noto_var_path = fonts_dir.join("NotoSans-Variable.ttf");
    let noto_light = atlas
        .register_family(
            FontSpec::new("Noto Sans Light", FontSource::path(&noto_var_path))
                .with_family("noto-sans-300")
                .with_variations(vec![Variation::new(*b"wght", 300.0)]),
        )
        .expect("register wght=300");
    let noto_medium = atlas
        .register_family(
            FontSpec::new("Noto Sans Medium", FontSource::path(&noto_var_path))
                .with_family("noto-sans-500")
                .with_variations(vec![Variation::new(*b"wght", 500.0)]),
        )
        .expect("register wght=500");
    let noto_semibold = atlas
        .register_family(
            FontSpec::new("Noto Sans SemiBold", FontSource::path(&noto_var_path))
                .with_family("noto-sans-600")
                .with_variations(vec![Variation::new(*b"wght", 600.0)]),
        )
        .expect("register wght=600");

    // Attach real `SparseEmojiSource` from `assets/atlas/emoji-sheet.bin` if present.
    let emoji_source = SparseEmojiSource::open_default().ok().map(Arc::new);
    if let Some(ref source) = emoji_source {
        atlas.set_emoji_source(Some(Arc::clone(source) as Arc<dyn glyph_font::EmojiSource>));
    }

    let families = TortureFamilies {
        noto_sans: atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans").0 as u32,
        noto_light: noto_light.0 as u32,
        noto_medium: noto_medium.0 as u32,
        noto_semibold: noto_semibold.0 as u32,
        monaspace_neon: atlas
            .family_id(MONASPACE_NEON_FAMILY)
            .expect("monaspace-neon")
            .0 as u32,
        cousine: atlas.family_id(DEFAULT_FONT_FAMILY).expect("cousine").0 as u32,
    };

    (atlas, emoji_source, families)
}

struct TortureFamilies {
    noto_sans: u32,
    noto_light: u32,
    noto_medium: u32,
    noto_semibold: u32,
    monaspace_neon: u32,
    cousine: u32,
}

struct SceneBuilder {
    items: Vec<ItemParamsGpu>,
    slots: Vec<DerivedSlot>,
}

impl SceneBuilder {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            slots: Vec::new(),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scene helper takes atlas, shaper, typography, position, color, and text"
    )]
    fn add_line_at_baseline(
        &mut self,
        atlas: &mut FontAtlas,
        shaper: &mut TextShaper,
        family_key: ShapingFamilyKey,
        options: &ShapingOptions,
        x_px: f32,
        baseline_y_down_px: f32,
        em_size_px: f32,
        color_srgb: [f32; 4],
        text: &str,
    ) -> f32 {
        let shaped = shaper.shape_line(atlas, family_key, text, options);
        let item_index = self.items.len() as u32;
        let line_height_px = (em_size_px * 1.25).max(1.0);
        // Place `origin_y` cleanly above `baseline_y_down_px` so both `MODE_INK` (using
        // `baseline_y = origin_y - baseline_offset`) and inline `MODE_BITMAP` color emoji
        // (centered inside `[origin_y - line_height, origin_y]`) align optically!
        let baseline_offset =
            ShapedLineItemSpec::baseline_offset_for_line(&shaped, em_size_px, line_height_px);
        let origin_y_world = -(baseline_y_down_px - baseline_offset);
        self.items.push(
            ShapedLineItemSpec {
                group_index: 0,
                origin_x: x_px,
                origin_y: origin_y_world,
                origin_z: 0.0,
                em_size: em_size_px,
                line_height: line_height_px,
                baseline_offset,
            }
            .to_item_params_gpu(),
        );
        emit_shaped_line_slots(
            atlas,
            &shaped,
            em_size_px,
            0,
            0.0,
            pack_srgb_rgba8(color_srgb),
            item_index,
            &mut self.slots,
        );
        shaped.total_advance_em * em_size_px
    }
}

fn build_torture_scene(
    atlas: &mut FontAtlas,
    families: &TortureFamilies,
) -> (Vec<ItemParamsGpu>, Vec<DerivedSlot>, usize) {
    let mut shaper = TextShaper::new();
    let mut scene = SceneBuilder::new();
    let default_options = ShapingOptions::new();

    let white = [0.95, 0.97, 1.0, 1.0];
    let muted = [0.58, 0.65, 0.75, 1.0];
    let cyan = [0.22, 0.74, 0.97, 1.0];
    let gold = [0.99, 0.90, 0.54, 1.0];
    let mint = [0.65, 0.95, 0.82, 1.0];
    let violet = [0.77, 0.71, 0.99, 1.0];
    let aqua = [0.40, 0.91, 0.98, 1.0];
    let peach = [0.99, 0.73, 0.45, 1.0];
    let coral = [0.98, 0.50, 0.48, 1.0];

    let noto_regular = ShapingFamilyKey::new(families.noto_sans, 400, false);
    let noto_bold = ShapingFamilyKey::new(families.noto_sans, 700, false);
    let noto_italic = ShapingFamilyKey::new(families.noto_sans, 400, true);
    let noto_light = ShapingFamilyKey::new(families.noto_light, 400, false);
    let noto_medium = ShapingFamilyKey::new(families.noto_medium, 400, false);
    let noto_semibold = ShapingFamilyKey::new(families.noto_semibold, 400, false);
    let mono_neon = ShapingFamilyKey::new(families.monaspace_neon, 400, false);
    let cousine_key = ShapingFamilyKey::new(families.cousine, 400, false);

    // ── Header ───────────────────────────────────────────────────────────────
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_bold,
        &default_options,
        36.0,
        46.0,
        26.0,
        white,
        "glyph3d-rs Pure-Rust Font Shaping & MODE_INK Unified GPU Torture Proof",
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        36.0,
        70.0,
        14.0,
        muted,
        "harfrust 0.12 + skrifa 0.44 + unicode-bidi + MODE_INK (mode=4) + fp14 vertical_offset_em + SparseEmojiSource",
    );

    // ── Section 1: Proportional kerning, weights, italic overhangs, ligatures & baseline ──
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_bold,
        &default_options,
        36.0,
        106.0,
        14.0,
        cyan,
        "1. PROPORTIONAL KERNING, OPTICAL WEIGHTS, ITALIC OVERHANGS, LIGATURES & BASELINE ALIGNMENT",
    );

    // Row 1A: Kerned vs unkerned comparison.
    let no_kern = ShapingOptions::new().with_features([OpenTypeFeature::disabled(*b"kern")]);
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        36.0,
        142.0,
        25.0,
        white,
        "AVATAR   To   Wa   T.   Typography   W.i.W",
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &no_kern,
        660.0,
        142.0,
        25.0,
        muted,
        "AVATAR   To   Wa   T.   (kern=0 reference)",
    );

    // Row 1B: Optical weight ramp across bundled NotoSans-Variable.ttf.
    let mut weight_cursor_x = 36.0;
    for (family_key, label, color) in [
        (noto_light, "Light 300   ", [0.80, 0.85, 0.92, 1.0]),
        (noto_regular, "Regular 400   ", white),
        (noto_medium, "Medium 500   ", [0.95, 0.97, 1.0, 1.0]),
        (noto_semibold, "SemiBold 600   ", peach),
        (noto_bold, "Bold 700", gold),
    ] {
        weight_cursor_x += scene.add_line_at_baseline(
            atlas,
            &mut shaper,
            family_key,
            &default_options,
            weight_cursor_x,
            182.0,
            23.0,
            color,
            label,
        );
    }

    // Row 1C: Italic overhangs (`f`, `j`, `g`, `y`, wide kerning & descenders).
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_italic,
        &default_options,
        36.0,
        222.0,
        24.0,
        gold,
        "Italic Overhangs:  f j g y  affluent  flywheel  fabulous  (unclipped MODE_INK hull + AA dilation)",
    );

    // Row 1D: Standard Latin & Monaspace programming ligatures.
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        36.0,
        262.0,
        23.0,
        mint,
        "Ligatures:  fi   fl   ffi   office   waffle",
    );
    let prog_options = ShapingOptions::new().with_programming_ligatures();
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        mono_neon,
        &prog_options,
        520.0,
        262.0,
        20.0,
        violet,
        "Code: fn shape() -> Result<()> { a => b === c !== d <= e >= f }",
    );

    // Row 1E: Shared optical baseline alignment (Sans + Mono + Sans Bold on identical baseline Y).
    let shared_baseline_y = 308.0;
    let mut baseline_x = 36.0;
    baseline_x += scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        baseline_x,
        shared_baseline_y,
        24.0,
        white,
        "Shared Optical Baseline: ",
    );
    baseline_x += scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        mono_neon,
        &default_options,
        baseline_x,
        shared_baseline_y,
        24.0,
        aqua,
        "MonaspaceNeonVar 0123456789 ",
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_bold,
        &default_options,
        baseline_x,
        shared_baseline_y,
        24.0,
        peach,
        "and NotoSans-Variable Bold",
    );

    // ── Section 2: Full BiDi, Complex Scripts & Color Emoji ──────────────────
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_bold,
        &default_options,
        36.0,
        362.0,
        14.0,
        cyan,
        "2. FULL UNICODE BIDI (UAX #9), COMPLEX SCRIPTS (ARABIC, HEBREW, DEVANAGARI, THAI, CJK) & COLOR EMOJI",
    );

    for (y_down, label, sample, size_px) in [
        (
            404.0,
            "Arabic (RTL + harakat):",
            "مَرْحَبًا بِالْعَالَمِ — لا إله إلا الله — ببب",
            28.0,
        ),
        (
            454.0,
            "Hebrew + LTR (BiDi):",
            "שָׁלוֹם 12345 Rust עוֹלָם (v2.0)!",
            26.0,
        ),
        (
            548.0,
            "Devanagari conjuncts:",
            "नमस्ते क्षत्रिय हिन्दी प्रणाम",
            26.0,
        ),
        (598.0, "Thai stacked tones:", "น้ำจิ้ม ปีใหม่ กี๊ สวัสดีครับ", 26.0),
        (
            648.0,
            "CJK + Color Emoji:",
            "日本語 世界 한국어   🔥 👨‍👩‍👧‍👦 👍🏽 🇺🇸 1️⃣ ❤️   vs text ❤\u{FE0E}",
            25.0,
        ),
    ] {
        scene.add_line_at_baseline(
            atlas,
            &mut shaper,
            noto_regular,
            &default_options,
            36.0,
            y_down,
            15.0,
            muted,
            label,
        );
        scene.add_line_at_baseline(
            atlas,
            &mut shaper,
            noto_regular,
            &default_options,
            260.0,
            y_down,
            size_px,
            white,
            sample,
        );
    }

    // Mixed BiDi line with syntax-colored logical spans proving monotonic logical cluster order!
    let mixed_bidi_y = 500.0;
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        36.0,
        mixed_bidi_y,
        15.0,
        muted,
        "Mixed BiDi spans:",
    );
    let mixed_text = "Hello مرحبا 2026 שלום World!";
    let shaped_mixed = shaper.shape_line(atlas, noto_regular, mixed_text, &default_options);
    let mixed_em_size = 25.0;
    let mixed_line_height = mixed_em_size * 1.25;
    let mixed_baseline_offset = ShapedLineItemSpec::baseline_offset_for_line(
        &shaped_mixed,
        mixed_em_size,
        mixed_line_height,
    );
    let mixed_item_index = scene.items.len() as u32;
    scene.items.push(
        ShapedLineItemSpec {
            group_index: 0,
            origin_x: 260.0,
            origin_y: -(mixed_bidi_y - mixed_baseline_offset),
            origin_z: 0.0,
            em_size: mixed_em_size,
            line_height: mixed_line_height,
            baseline_offset: mixed_baseline_offset,
        }
        .to_item_params_gpu(),
    );
    let arabic_start = mixed_text.find('م').expect("arabic");
    let digits_start = mixed_text.find('2').expect("digits");
    let hebrew_start = mixed_text.find('ש').expect("hebrew");
    let trailing_start = mixed_text.find("World").expect("world");
    emit_shaped_line_slots_colored(
        atlas,
        &shaped_mixed,
        mixed_em_size,
        0,
        0.0,
        mixed_item_index,
        &mut scene.slots,
        |glyph| {
            let offset = glyph.cluster_byte_start;
            if offset >= trailing_start || offset < arabic_start {
                pack_srgb_rgba8(white)
            } else if offset < digits_start {
                pack_srgb_rgba8(mint)
            } else if offset < hebrew_start {
                pack_srgb_rgba8(gold)
            } else {
                pack_srgb_rgba8(aqua)
            }
        },
    );

    // ── Section 3: Towering 25-Mark Zalgo Stacks (Unclamped fp14 vertical_offset_em) ──
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_bold,
        &default_options,
        36.0,
        704.0,
        14.0,
        cyan,
        "3. ZALGO COMBINING-MARK TOWERS (SINGLE-FONT MKMK + CROSS-FONT UCD CCC + NO-MKMK SYNTHETIC — UNCLAMPED FP14)",
    );

    let zalgo_baseline_y = 928.0;
    let zalgo_em_size = 20.0;

    // 3A: Single-font NotoSans native `mkmk` 24-mark above + 10-mark below.
    let single_zalgo = format!(
        "Z{}A{}L{}G{}O",
        "\u{0301}".repeat(24),
        "\u{0323}".repeat(10),
        "\u{0302}".repeat(20),
        "\u{0323}".repeat(12),
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        72.0,
        zalgo_baseline_y,
        zalgo_em_size,
        coral,
        &single_zalgo,
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        72.0,
        1044.0,
        13.0,
        muted,
        "Single-font NotoSans mkmk (24 above / 12 below)",
    );

    // 3B: Cross-font MonaspaceNeonVar base + DejaVuSans/NotoSans fallback marks (`U+1DC4` above, `U+0353` below).
    let cross_zalgo = format!(
        "C{}R{}O{}S{}S",
        "\u{1DC4}".repeat(22),
        "\u{0353}".repeat(10),
        "\u{1DC4}".repeat(18),
        "\u{0353}".repeat(10),
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        mono_neon,
        &default_options,
        620.0,
        zalgo_baseline_y,
        zalgo_em_size,
        violet,
        &cross_zalgo,
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        620.0,
        1044.0,
        13.0,
        muted,
        "Cross-font Monaspace + UCD CCC fallback (22 above / 10 below)",
    );

    // 3C: No-`mkmk` Cousine-Regular synthetic CCC vertical stacking (24 above / 10 below).
    let synthetic_zalgo = format!(
        "S{}Y{}N{}T{}H",
        "\u{0301}".repeat(24),
        "\u{0323}".repeat(10),
        "\u{0308}".repeat(18),
        "\u{0323}".repeat(10),
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        cousine_key,
        &default_options,
        1180.0,
        zalgo_baseline_y,
        zalgo_em_size,
        mint,
        &synthetic_zalgo,
    );
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_regular,
        &default_options,
        1180.0,
        1044.0,
        13.0,
        muted,
        "No-mkmk Cousine synthetic CCC stack (24 above / 10 below)",
    );

    // ── Section 4: Small-Size AA & Uniform Em-Space Greeking (`.`/`i` vs `W`/`M`) ──
    scene.add_line_at_baseline(
        atlas,
        &mut shaper,
        noto_bold,
        &default_options,
        36.0,
        1096.0,
        14.0,
        cyan,
        "4. SMALL-SIZE AA & UNIFORM EM-SPACE GREEKING (NARROW ./i VS WIDE W/M ACROSS 18px -> 5px)",
    );

    let greek_start_slot = scene.slots.len();
    let greek_sample = "W.i.M.W.i.M   ... iii lll MMM WWW   AVATAR office waffle 0123456789";
    for (y_down, size_px, label) in [
        (1128.0, 18.0_f32, "18px:"),
        (1152.0, 13.0_f32, "13px:"),
        (1173.0, 10.0_f32, "10px:"),
        (1191.0, 8.0_f32, " 8px:"),
        (1207.0, 6.0_f32, " 6px:"),
        (1221.0, 5.0_f32, " 5px:"),
    ] {
        scene.add_line_at_baseline(
            atlas,
            &mut shaper,
            noto_regular,
            &default_options,
            36.0,
            y_down,
            13.0,
            muted,
            label,
        );
        scene.add_line_at_baseline(
            atlas,
            &mut shaper,
            noto_regular,
            &default_options,
            100.0,
            y_down,
            size_px,
            white,
            greek_sample,
        );
    }

    (scene.items, scene.slots, greek_start_slot)
}

fn render_offscreen_rgba8(
    gpu_ctx: &gpu::GpuContext,
    pipelines: &mut DerivedPipelines,
    shared_atlas: &SharedGlyphAtlas,
    field_gpu: &DerivedFieldGpu,
    total_slot_count: usize,
    greek_start_slot: usize,
    footprint: Footprint,
) -> Vec<u8> {
    let device = &gpu_ctx.device;
    let queue = &gpu_ctx.queue;
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;

    let color_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("shaped_torture color target"),
        size: wgpu::Extent3d {
            width: IMAGE_WIDTH,
            height: IMAGE_HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());

    let view_proj = hud_view_proj_y_up((IMAGE_WIDTH as f32, IMAGE_HEIGHT as f32));
    let camera_uniform = FieldCameraUniform::new(
        view_proj,
        Vec3::new(0.0, 0.0, 1000.0),
        (IMAGE_WIDTH as f32, IMAGE_HEIGHT as f32),
        1.0,
    );
    let camera_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("shaped_torture camera"),
        contents: bytemuck::bytes_of(&camera_uniform),
        usage: wgpu::BufferUsages::UNIFORM,
    });

    // Pass 1 (Sections 1..3): Stage UI preset (`greek_mode = 0`, crisp AA, zero Greeking).
    let stage_params = FieldParams::stage(1, true, 1.0, 1.0);
    let stage_params_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("shaped_torture stage params"),
        contents: bytemuck::bytes_of(&stage_params),
        usage: wgpu::BufferUsages::UNIFORM,
    });

    // Pass 2 (Section 4): Smooth Greeking enabled (`greek_mode = 1`, `greek_onset_px = 10.0`).
    let greek_params = FieldParams {
        max_groups: 1,
        greek_mode: 1,
        flags: FIELD_FLAG_TARGET_SRGB,
        greek_onset_px: 10.0,
        ..FieldParams::default()
    };
    let greek_params_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("shaped_torture greek params"),
        contents: bytemuck::bytes_of(&greek_params),
        usage: wgpu::BufferUsages::UNIFORM,
    });

    let group_row = GroupRow::identity([0.0, 0.0, 0.0]);
    let groups_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("shaped_torture groups"),
        contents: bytemuck::bytes_of(&group_row),
        usage: wgpu::BufferUsages::STORAGE,
    });

    let identity_clip = Mat4::IDENTITY.to_cols_array();
    let clip_boxes_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("shaped_torture clip boxes"),
        contents: bytemuck::cast_slice(&identity_clip),
        usage: wgpu::BufferUsages::STORAGE,
    });

    let stage_frame_bg = pipelines.layouts().create_frame_bind_group(
        device,
        "shaped_torture stage frame bg",
        &FieldFrameResources {
            camera: &camera_buffer,
            params: &stage_params_buffer,
            groups: &groups_buffer,
            clip_boxes: &clip_boxes_buffer,
        },
    );
    let greek_frame_bg = pipelines.layouts().create_frame_bind_group(
        device,
        "shaped_torture greek frame bg",
        &FieldFrameResources {
            camera: &camera_buffer,
            params: &greek_params_buffer,
            groups: &groups_buffer,
            clip_boxes: &clip_boxes_buffer,
        },
    );

    let targets = FieldTargets::flat(format, 1, footprint, PipeMode::Normal);
    let pipeline = pipelines.pipeline(device, targets, None);

    let total_slots = total_slot_count as u32;
    let greek_split = (greek_start_slot as u32).min(total_slots);

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("shaped_torture encoder"),
    });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shaped_torture pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &color_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.008,
                        g: 0.010,
                        b: 0.016,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        pass.set_pipeline(pipeline);
        pass.set_bind_group(GROUP_ATLAS, shared_atlas.bind_group(), &[]);

        if greek_split > 0 {
            pass.set_bind_group(GROUP_FRAME, &stage_frame_bg, &[]);
            field_gpu.record_draws(&mut pass, &[(0, 0..greek_split)]);
        }
        if total_slots > greek_split {
            pass.set_bind_group(GROUP_FRAME, &greek_frame_bg, &[]);
            field_gpu.record_draws(&mut pass, &[(0, greek_split..total_slots)]);
        }
    }
    queue.submit(Some(encoder.finish()));

    readback_rgba8(gpu_ctx, &color_texture, false, GPU_WAIT_LIMIT)
        .expect("GPU RGBA8 readback must succeed")
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).expect("create PNG output parent dir");
    }
    let file = File::create(path).expect("create PNG file");
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header().expect("write PNG header");
    png_writer
        .write_image_data(rgba)
        .expect("write PNG image data");
}

fn main() {
    let options = parse_cli_options();
    let gpu_ctx = pollster::block_on(gpu::init(None));
    let mut pipelines = DerivedPipelines::new(&gpu_ctx.device);

    let (mut atlas, emoji_source, families) = build_torture_atlas();
    let (items, slots, greek_start_slot) = build_torture_scene(&mut atlas, &families);
    let slot_count = slots.len();

    let mut field =
        DerivedField::new_empty_with_capacity(slot_count.max(1), FIELD_BLOCK_SLOTS, &items);
    field.resize(slot_count);
    field.write_slots_slice(0, &slots);

    let shared_atlas = SharedGlyphAtlas::new(
        &gpu_ctx.device,
        &gpu_ctx.queue,
        pipelines.layouts(),
        atlas,
        emoji_source,
    );
    let field_gpu = DerivedFieldGpu::new_with_layouts(
        &gpu_ctx.device,
        &gpu_ctx.queue,
        &field,
        pipelines.layouts(),
        GPU_WAIT_LIMIT,
    );

    let hardware_rgba = render_offscreen_rgba8(
        &gpu_ctx,
        &mut pipelines,
        &shared_atlas,
        &field_gpu,
        slot_count,
        greek_start_slot,
        Footprint::Hardware,
    );
    let analytic_rgba = render_offscreen_rgba8(
        &gpu_ctx,
        &mut pipelines,
        &shared_atlas,
        &field_gpu,
        slot_count,
        greek_start_slot,
        Footprint::Analytic,
    );

    write_png(
        &options.output_path,
        IMAGE_WIDTH,
        IMAGE_HEIGHT,
        &hardware_rgba,
    );
    if let Some(ref analytic_path) = options.analytic_output_path {
        write_png(analytic_path, IMAGE_WIDTH, IMAGE_HEIGHT, &analytic_rgba);
    }

    // Compute per-section lit-pixel counts and Hardware vs Analytic parity diagnostics.
    let mut max_channel_diff = 0u8;
    let mut differing_pixels = 0usize;
    let mut differing_pixels_gt_4 = 0usize;
    let mut total_channel_abs_diff = 0u64;
    for (hardware_pixel, analytic_pixel) in hardware_rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(analytic_rgba.as_chunks::<4>().0.iter())
    {
        let diff_r = hardware_pixel[0].abs_diff(analytic_pixel[0]);
        let diff_g = hardware_pixel[1].abs_diff(analytic_pixel[1]);
        let diff_b = hardware_pixel[2].abs_diff(analytic_pixel[2]);
        let diff_a = hardware_pixel[3].abs_diff(analytic_pixel[3]);
        total_channel_abs_diff +=
            u64::from(diff_r) + u64::from(diff_g) + u64::from(diff_b) + u64::from(diff_a);
        let diff = diff_r.max(diff_g).max(diff_b).max(diff_a);
        if diff > 0 {
            differing_pixels += 1;
            max_channel_diff = max_channel_diff.max(diff);
        }
        if diff > 4 {
            differing_pixels_gt_4 += 1;
        }
    }
    let total_pixels = (IMAGE_WIDTH as usize) * (IMAGE_HEIGHT as usize);
    let mean_channel_diff = (total_channel_abs_diff as f64) / ((total_pixels * 4) as f64);

    let lit_pixels_in_band = |y_start: u32, y_end: u32| -> usize {
        let mut lit = 0usize;
        for y in y_start..y_end.min(IMAGE_HEIGHT) {
            let row_offset = (y * IMAGE_WIDTH * 4) as usize;
            for x in 0..IMAGE_WIDTH {
                let offset = row_offset + (x * 4) as usize;
                if hardware_rgba[offset] > 40
                    || hardware_rgba[offset + 1] > 40
                    || hardware_rgba[offset + 2] > 40
                {
                    lit += 1;
                }
            }
        }
        lit
    };

    let s1_lit = lit_pixels_in_band(90, 340);
    let s2_lit = lit_pixels_in_band(350, 680);
    let s3_lit = lit_pixels_in_band(700, 1060);
    let s4_lit = lit_pixels_in_band(1070, 1245);

    println!(
        "shaped_torture: wrote {} ({IMAGE_WIDTH}x{IMAGE_HEIGHT}, {} slots, {} items); lit pixels [S1={s1_lit}, S2={s2_lit}, S3={s3_lit}, S4={s4_lit}]; Hardware vs Analytic: differing_pixels={differing_pixels}/{total_pixels}, differing_gt_4={differing_pixels_gt_4}, max_channel_diff={max_channel_diff}, mean_channel_diff={mean_channel_diff:.5}",
        options.output_path.display(),
        slot_count,
        items.len(),
    );

    assert!(
        s1_lit > 5_000,
        "Section 1 rendered too few lit pixels ({s1_lit})"
    );
    assert!(
        s2_lit > 5_000,
        "Section 2 rendered too few lit pixels ({s2_lit})"
    );
    assert!(
        s3_lit > 3_000,
        "Section 3 (Zalgo) rendered too few lit pixels ({s3_lit})"
    );
    assert!(
        s4_lit > 1_500,
        "Section 4 (Greeking) rendered too few lit pixels ({s4_lit})"
    );
    assert!(
        differing_pixels_gt_4 <= 16 && mean_channel_diff < 0.05,
        "Hardware vs Analytic footprint diverged too much (differing_gt_4={differing_pixels_gt_4}, max_channel_diff={max_channel_diff}, mean_channel_diff={mean_channel_diff:.5})"
    );
}
