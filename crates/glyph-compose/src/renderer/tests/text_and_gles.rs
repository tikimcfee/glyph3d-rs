//! Slug stem rendering, live text config and variable font weight, emoji/CJK/ZWJ shaping,
//! and GLES 3.1 zero-storage-buffer downlevel parity.

use super::*;

#[test]
fn gpu_slug_vertical_stems_have_smooth_midtones_and_live_text_config_takes_effect() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let mut screen = Screen::new(32, 3);
    screen.default_bg = term_cells::rgb(12, 16, 24);
    screen.default_fg = term_cells::rgb(228, 234, 244);
    let rows = [
        "Il1|![]{}() HHH MMM NNN ||| iii",
        "The quick brown fox jumps 012345",
        "=== --- ___ ooo eee ccc sss ggg",
    ];
    let default_fg = screen.default_fg;
    let st_default = screen.push_resolved_style(default_fg, 0, 0, 0);
    for (r, line) in rows.iter().enumerate() {
        for (c, ch) in line.chars().enumerate() {
            let cell = &mut screen.row_mut(r as u16)[c];
            cell.content = ch as u32;
            cell.style = st_default;
        }
        screen.touch_row(r as u16);
    }
    screen.cursor.visible = false;

    let cell_size = (9.0f32, 20.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render_with = |comp: &mut StageCompositor, mode: GlyphRenderMode| {
        let win = WindowDraw {
            id: WindowId(91),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.05, 0.06, 0.09, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    // 1. Default config eliminates the 0.50..0.87 midtone gap on vertical stems.
    let px_default = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    let bg_luma = (12.0 + 16.0 + 24.0) / (3.0 * 255.0);
    let fg_luma = (228.0 + 234.0 + 244.0) / (3.0 * 255.0);
    let mut ink_total = 0usize;
    let mut mid_50_87 = 0usize;
    for px in px_default.as_chunks::<4>().0 {
        let l = (f32::from(px[0]) + f32::from(px[1]) + f32::from(px[2])) / (3.0 * 255.0);
        if l > bg_luma + 0.02 {
            ink_total += 1;
            let norm = ((l - bg_luma) / (fg_luma - bg_luma)).clamp(0.0, 1.0);
            if (0.50..0.875).contains(&norm) {
                mid_50_87 += 1;
            }
        }
    }
    let mid_frac = mid_50_87 as f32 / ink_total.max(1) as f32;
    assert!(
        ink_total > 800 && mid_frac >= 0.20,
        "vertical stems must populate smooth 0.50..0.87 midtones (ink={ink_total}, mid_frac={mid_frac:.3})"
    );

    // 2. CachedAtlas matches AnalyticSlug tightly under non-unit gamma & softness.
    let px_cached = render_with(&mut comp, GlyphRenderMode::CachedAtlas);
    let max_diff = px_default
        .iter()
        .zip(px_cached.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 4,
        "CachedAtlas must match AnalyticSlug under perceptual gamma+softness (max_diff={max_diff})"
    );

    // 3. Live TextRenderConfig updates (gamma + weight) measurably change rendered ink energy.
    let ink_energy = |buf: &[u8]| -> u64 {
        buf.as_chunks::<4>()
            .0
            .iter()
            .map(|p| u64::from(p[0]) + u64::from(p[1]) + u64::from(p[2]))
            .sum()
    };
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 300.0,
        },
    );
    let px_light = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 700.0,
        },
    );
    let px_heavy = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    assert!(
        ink_energy(&px_heavy) > ink_energy(&px_light) + 100_000,
        "live font_weight 300 -> 700 must measurably thicken rendered strokes ({} vs {})",
        ink_energy(&px_heavy),
        ink_energy(&px_light)
    );
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            gamma: 2.0,
            ..crate::batch::TextRenderConfig::default()
        },
    );
    let px_soft_gamma = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    assert!(
        differing_pixels(&px_default, &px_soft_gamma) > 500,
        "live gamma default -> 2.0 must visibly change light-on-dark edge pixels"
    );
}

#[test]
fn gpu_terminal_emoji_clusters_cjk_sprites_and_tofu_render_in_both_modes() {
    use term_cells::{attrs, CLUSTER_BASE};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.font()
            .and_then(StageFontMetrics::emoji_source)
            .is_some(),
        "default StageCompositor must wire SparseEmojiSource"
    );

    let mut screen = Screen::new(30, 3);
    screen.default_bg = rgb(10, 14, 22);
    // Vivid neon-green foreground so monochrome Slug glyphs (`g > r + 60 && g > b + 60`) are
    // unmistakably distinct from untinted full-colour emojis (including blue-grey silhouettes).
    let fg = rgb(30, 255, 110);
    screen.default_fg = fg;
    screen.cursor.visible = false;

    let put_ch =
        |screen: &mut Screen, row: u16, col: usize, ch: char, width: u8, bg: u32, a: u16| {
            let style = screen.push_resolved_style(fg, bg, 0, a);
            screen.row_mut(row)[col] = Cell {
                content: ch as u32,
                style,
                width,
                ..Cell::BLANK
            };
            if width == 2 {
                screen.row_mut(row)[col + 1] = Cell {
                    content: 0,
                    style,
                    width: 0,
                    ..Cell::BLANK
                };
            }
        };
    let put_cluster = |screen: &mut Screen, row: u16, col: usize, text: &str, width: u8| {
        let style = screen.push_resolved_style(fg, 0, 0, 0);
        let idx = screen.clusters.len() as u32;
        screen.clusters.push(text.to_owned());
        screen.row_mut(row)[col] = Cell {
            content: CLUSTER_BASE + idx,
            style,
            width,
            ..Cell::BLANK
        };
        if width == 2 {
            screen.row_mut(row)[col + 1] = Cell {
                content: 0,
                style,
                width: 0,
                ..Cell::BLANK
            };
        }
    };

    // Row 0: ASCII, CJK, single emojis, VS16 heart, VS15 heart, ?2027h ZWJ family, skin-tone,
    // box-drawing sprites, BMP Emoji_Presentation=Yes (⚡, ⌚), and unassigned -> U+FFFD tofu.
    put_ch(&mut screen, 0, 0, 'A', 1, 0, 0);
    put_ch(&mut screen, 0, 2, '漢', 2, 0, 0);
    put_ch(&mut screen, 0, 5, '🔥', 2, 0, 0);
    put_ch(&mut screen, 0, 8, '😀', 2, 0, 0);
    put_cluster(&mut screen, 0, 11, "\u{2764}\u{FE0F}", 2); // ❤️ VS16 colour emoji
    put_cluster(&mut screen, 0, 14, "\u{2764}\u{FE0E}", 1); // ❤︎ VS15 monochrome text
    put_cluster(&mut screen, 0, 16, "👨\u{200D}👩\u{200D}👧", 2); // 👨‍👩‍👧 ZWJ family
    put_cluster(&mut screen, 0, 19, "👍🏽", 2); // 👍🏽 skin-tone modifier
    put_ch(&mut screen, 0, 22, '┌', 1, 0, 0);
    put_ch(&mut screen, 0, 23, '─', 1, 0, 0);
    put_ch(&mut screen, 0, 24, '┐', 1, 0, 0);
    put_ch(&mut screen, 0, 26, '\u{10FF00}', 1, 0, 0); // Unassigned -> U+FFFD tofu
    screen.touch_row(0);

    // Row 1: aspect-true centred 🚀 over #005f87 fill + DIM 🔥 vs normal 🔥 + BMP ⚡ & ⌚.
    let fill_bg = rgb(0x00, 0x5f, 0x87);
    put_ch(&mut screen, 1, 2, '🚀', 2, fill_bg, 0);
    put_ch(&mut screen, 1, 6, '🔥', 2, 0, attrs::DIM);
    put_ch(&mut screen, 1, 10, '🔥', 2, 0, 0);
    put_ch(&mut screen, 1, 14, '⚡', 2, 0, 0);
    put_ch(&mut screen, 1, 18, '⌚', 2, 0, 0);
    screen.touch_row(1);

    let cell_size = (16.0f32, 28.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render_mode = |comp: &mut StageCompositor, mode: GlyphRenderMode| {
        let win = WindowDraw {
            id: WindowId(121),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.04, 0.05, 0.08, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    let px_analytic = render_mode(&mut comp, GlyphRenderMode::AnalyticSlug);
    assert!(!comp.glyph_cache_allocated());
    let px_cached = render_mode(&mut comp, GlyphRenderMode::CachedAtlas);
    assert!(comp.glyph_cache_allocated());

    let cell_stats = |buf: &[u8], row: u32, col_start: u32, col_span: u32| {
        let x0 = col_start * cell_size.0 as u32;
        let x1 = (col_start + col_span) * cell_size.0 as u32;
        let y0 = row * cell_size.1 as u32;
        let y1 = (row + 1) * cell_size.1 as u32;
        let mut fg_green_px = 0usize;
        let mut untinted_red_px = 0usize;
        let mut warm_px = 0usize;
        let mut chroma_px = 0usize;
        let mut luma_sum = 0u64;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y * tw + x) * 4) as usize;
                let (r, g, b) = (buf[i], buf[i + 1], buf[i + 2]);
                luma_sum += u64::from(r) + u64::from(g) + u64::from(b);
                if g > r.saturating_add(50) && g > b.saturating_add(30) && g > 100 {
                    fg_green_px += 1;
                }
                // Impossible for neon-green `fg = (30, 255, 110)` over dark `bg = (10, 14, 22)` at
                // any AA coverage (`r <= 30`), so `r > 55` proves untinted bitmap artwork.
                if r > 55 {
                    untinted_red_px += 1;
                    let max_c = r.max(g).max(b);
                    let min_c = r.min(g).min(b);
                    if max_c - min_c >= 30 {
                        chroma_px += 1;
                    }
                }
                if r > b.saturating_add(50) && r > 100 {
                    warm_px += 1;
                }
            }
        }
        (fg_green_px, untinted_red_px, warm_px, chroma_px, luma_sum)
    };

    for (label, buf) in [("AnalyticSlug", &px_analytic), ("CachedAtlas", &px_cached)] {
        // Monochrome green glyphs (ASCII, wide CJK, VS15 heart, box-drawing sprites, U+FFFD tofu).
        for (name, col, span, min_px) in [
            ("ASCII 'A'", 0, 1, 15),
            ("wide CJK '漢'", 2, 2, 20),
            ("VS15 heart '❤︎'", 14, 1, 10),
            ("box sprites '┌─┐'", 22, 3, 25),
            ("U+FFFD tofu", 26, 1, 10),
        ] {
            let (fg_px, untinted_px, warm, _, _) = cell_stats(buf, 0, col, span);
            assert!(
                fg_px >= min_px && untinted_px == 0 && warm == 0,
                "{label} {name}: expected >= {min_px} fg-tinted px and 0 untinted px, got fg={fg_px} untinted={untinted_px} warm={warm}"
            );
        }

        // Warm-coloured untinted emojis (must have vivid warm RGB even with green terminal `fg`).
        for (name, col, span) in [
            ("fire '🔥'", 5, 2),
            ("grin '😀'", 8, 2),
            ("VS16 heart '❤️'", 11, 2),
            ("skin-tone '👍🏽'", 19, 2),
        ] {
            let (fg_px, untinted_px, warm, chroma, _) = cell_stats(buf, 0, col, span);
            assert!(
                warm >= 40 && untinted_px >= 40 && chroma >= 40 && fg_px == 0,
                "{label} {name}: expected vivid warm untinted emoji pixels, got fg={fg_px} untinted={untinted_px} warm={warm} chroma={chroma}"
            );
        }

        // ZWJ family '👨‍👩‍👧' (Unicode 15.1 Noto Color Emoji grey silhouettes: `r > 55` proves real
        // untinted bitmap artwork, impossible from neon-green terminal `fg`, and `fg_px == 0`).
        let (fam_fg, fam_untinted, _, _, _) = cell_stats(buf, 0, 16, 2);
        assert!(
            fam_untinted >= 100 && fam_fg == 0,
            "{label} ZWJ family '👨‍👩‍👧': expected >= 100 untinted bitmap px and 0 fg-green px, got fg={fam_fg} untinted={fam_untinted}"
        );

        // Aspect-true horizontal centring on 🚀 over #005f87 fill: for cell_size=(16,28)
        // (box_w=32, box_h=28, emoji aspect 136/128=1.0625 => quad_w=29.75, 1.125 px side margin),
        // the leftmost and rightmost 1 px columns inside cols 2..4 stay pure #005f87 while the
        // interior draws vivid rocket colour (never stretched across the full 32 px).
        let rocket_mid_y = cell_size.1 as u32 + cell_size.1 as u32 / 2;
        for (strip_name, sx) in [
            ("left", 2 * cell_size.0 as u32),
            ("right", 4 * cell_size.0 as u32 - 1),
        ] {
            let i = ((rocket_mid_y * tw + sx) * 4) as usize;
            let p = [buf[i], buf[i + 1], buf[i + 2]];
            assert!(
                p[0] <= 4 && p[1].abs_diff(0x5f) <= 4 && p[2].abs_diff(0x87) <= 4,
                "{label} 🚀 {strip_name} aspect-margin strip must stay pure #005f87, got {p:?}"
            );
        }
        let (_, _, rocket_warm, _, _) = cell_stats(buf, 1, 2, 2);
        assert!(
            rocket_warm >= 25,
            "{label} 🚀 must draw coloured ink inside centred box (got {rocket_warm})"
        );

        // BMP Emoji_Presentation=Yes (⚡, ⌚) render untinted full-colour bitmaps.
        for (name, col) in [("lightning '⚡'", 14u32), ("watch '⌚'", 18u32)] {
            let (fg_px, untinted_px, _, _, _) = cell_stats(buf, 1, col, 2);
            assert!(
                untinted_px >= 35 && fg_px == 0,
                "{label} {name}: expected >= 35 untinted colour pixels and 0 fg-green px, got fg={fg_px} untinted={untinted_px}"
            );
        }

        // `attrs::DIM` dims emoji alpha without destroying colour chroma.
        let (_, _, dim_warm, _, dim_luma) = cell_stats(buf, 1, 6, 2);
        let (_, _, norm_warm, _, norm_luma) = cell_stats(buf, 1, 10, 2);
        assert!(
            dim_warm >= 20 && dim_luma < norm_luma,
            "{label} DIM 🔥 must remain coloured ({dim_warm}/{norm_warm}) with lower luminance ({dim_luma} < {norm_luma})"
        );
    }

    // Both modes route colour emojis through `glyph_field_derived.wgsl` + `SparseEmojiTexture`, so
    // emoji cell pixels match tightly between `AnalyticSlug` and `CachedAtlas`.
    let mut emoji_max_diff = 0u8;
    for col_start in [5u32, 8, 11, 16, 19] {
        for y in 0..cell_size.1 as u32 {
            for x in (col_start * cell_size.0 as u32)..((col_start + 2) * cell_size.0 as u32) {
                let i = ((y * tw + x) * 4) as usize;
                for c in 0..4 {
                    emoji_max_diff =
                        emoji_max_diff.max(px_analytic[i + c].abs_diff(px_cached[i + c]));
                }
            }
        }
    }
    assert!(
        emoji_max_diff <= 2,
        "AnalyticSlug vs CachedAtlas emoji cells must match closely (max_diff={emoji_max_diff})"
    );

    // Non-sRGB render target (`Rgba8Unorm`) applies exact IEC `linear_to_srgb3` to `emoji_tex`
    // samples so opaque emoji interior colours match the sRGB target (not darkened linear RGB).
    let unorm_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("emoji non-srgb target"),
        size: wgpu::Extent3d {
            width: tw,
            height: th,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let unorm_view = unorm_tex.create_view(&Default::default());
    let unorm_depth = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, tw, th);
    {
        let win = WindowDraw {
            id: WindowId(121),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.04, 0.05, 0.08, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render(
            &gpu,
            StageTarget {
                color_view: &unorm_view,
                depth_view: &unorm_depth,
                color_format: wgpu::TextureFormat::Rgba8Unorm,
                width: tw,
                height: th,
                scale_factor: 1.0,
            },
            &frame,
        );
    }
    let px_unorm = read_pixels(&gpu, &unorm_tex).expect("read back Rgba8Unorm emoji target");
    // Compare mean RGB across warm interior pixels of 🔥 (cols 5..7) and 👍🏽 (cols 19..21):
    // missing `linear_to_srgb3` would darken midtones by ~60+ LSB.
    for (name, col_start) in [("🔥", 5u32), ("👍🏽", 19u32)] {
        let mut srgb_sum = [0u64; 3];
        let mut unorm_sum = [0u64; 3];
        let mut n = 0u64;
        for y in 0..cell_size.1 as u32 {
            for x in (col_start * cell_size.0 as u32)..((col_start + 2) * cell_size.0 as u32) {
                let i = ((y * tw + x) * 4) as usize;
                if px_analytic[i] > 140 {
                    for c in 0..3 {
                        srgb_sum[c] += u64::from(px_analytic[i + c]);
                        unorm_sum[c] += u64::from(px_unorm[i + c]);
                    }
                    n += 1;
                }
            }
        }
        assert!(n >= 20, "{name} expected >= 20 bright interior pixels");
        for c in 0..3 {
            let mean_srgb = srgb_sum[c] / n;
            let mean_unorm = unorm_sum[c] / n;
            assert!(
                mean_srgb.abs_diff(mean_unorm) <= 12,
                "{name} ch {c}: non-sRGB target ({mean_unorm}) diverged from sRGB target ({mean_srgb})"
            );
        }
    }

    // Live font-weight reload preserves SparseEmojiSource + SparseEmojiTexture cleanly.
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            font_weight: 640.0,
            ..crate::batch::TextRenderConfig::default()
        },
    );
    let px_reloaded = render_mode(&mut comp, GlyphRenderMode::AnalyticSlug);
    let (_, _, fire_after, _, _) = cell_stats(&px_reloaded, 0, 5, 2);
    assert!(
        fire_after >= 40,
        "colour emojis must keep rendering after live font_weight reload (got {fire_after})"
    );
}

#[test]
fn gpu_ui_text_emoji_zwj_cjk_renders_colored_non_overlapping_in_both_modes() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let font_px = 26.0f32;
    let adv = comp.font().expect("font loaded").advance(font_px);

    // "A"(0..1) " "(1..2) "🔥"(2..4) " "(4..5) "漢"(5..7) " "(7..8) "👨‍👩‍👧"(8..10) " "(10..11) "👍🏽"(11..13)
    let text = "A 🔥 漢 👨\u{200D}👩\u{200D}👧 👍🏽";
    let bw = 360.0f32;
    let bh = 56.0f32;
    let (tw, th) = (bw as u32, bh as u32);
    let origin_x = 12.0f32;
    let origin_y = 14.0f32;

    let mut ui = UiDrawList::new(bw, bh);
    ui.rects.push(UiRect {
        rect: [0.0, 0.0, bw, bh],
        fill: [0.04, 0.05, 0.08, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    ui.texts.push(UiText {
        pos: [origin_x, origin_y],
        text: text.to_owned(),
        color: [0.12, 1.0, 0.43, 1.0], // neon green so monochrome vs colour emoji is unmistakable
        font_px,
        max_width: None,
        z: 0.1,
    });

    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render_mode = |comp: &mut StageCompositor, mode: GlyphRenderMode| {
        let win = WindowDraw {
            id: WindowId(122),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Ui(&ui),
            overlays: &[],
            glyph_mode: Some(mode),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.04, 0.05, 0.08, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    let px_analytic = render_mode(&mut comp, GlyphRenderMode::AnalyticSlug);
    let px_cached = render_mode(&mut comp, GlyphRenderMode::CachedAtlas);

    let span_stats = |buf: &[u8], col0: f32, col1: f32| {
        let x0 = (origin_x + col0 * adv).ceil().clamp(0.0, bw) as u32;
        let x1 = (origin_x + col1 * adv).floor().clamp(0.0, bw) as u32;
        let y0 = origin_y.floor() as u32;
        let y1 = (origin_y + font_px).ceil().min(bh) as u32;
        let mut fg_green = 0usize;
        let mut untinted_red = 0usize;
        let mut chroma = 0usize;
        let mut bright = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y * tw + x) * 4) as usize;
                let (r, g, b) = (buf[i], buf[i + 1], buf[i + 2]);
                if r > 40 || g > 40 || b > 50 {
                    bright += 1;
                }
                if g > r.saturating_add(50) && g > b.saturating_add(30) && g > 100 {
                    fg_green += 1;
                }
                if r > 55 {
                    untinted_red += 1;
                    let max_c = r.max(g).max(b);
                    let min_c = r.min(g).min(b);
                    if max_c - min_c >= 30 {
                        chroma += 1;
                    }
                }
            }
        }
        (fg_green, untinted_red, chroma, bright)
    };

    for (label, buf) in [("AnalyticSlug", &px_analytic), ("CachedAtlas", &px_cached)] {
        let (a_fg, a_untinted, _, _) = span_stats(buf, 0.0, 1.0);
        assert!(
            a_fg >= 12 && a_untinted == 0,
            "{label} 'A': fg={a_fg} untinted={a_untinted}"
        );

        let (cjk_fg, cjk_untinted, _, _) = span_stats(buf, 5.0, 7.0);
        assert!(
            cjk_fg >= 20 && cjk_untinted == 0,
            "{label} '漢': fg={cjk_fg} untinted={cjk_untinted}"
        );

        for (name, c0, c1, min_chroma) in [
            ("🔥", 2.0, 4.0, 35),
            ("👨‍👩‍👧", 8.0, 10.0, 0),
            ("👍🏽", 11.0, 13.0, 35),
        ] {
            let (fg, untinted, chroma, _) = span_stats(buf, c0, c1);
            assert!(
                untinted >= 35 && chroma >= min_chroma && fg == 0,
                "{label} UiText {name}: expected >= 35 untinted px (chroma>={min_chroma}) and 0 fg-green px, got fg={fg} untinted={untinted} chroma={chroma}"
            );
        }

        // Interior of space separators stays clear background (non-overlapping cluster layout).
        for (name, c0, c1) in [
            ("sp1", 1.25, 1.75),
            ("sp2", 4.25, 4.75),
            ("sp3", 7.25, 7.75),
            ("sp4", 10.25, 10.75),
        ] {
            let (_, _, _, bright) = span_stats(buf, c0, c1);
            assert_eq!(
                bright, 0,
                "{label} space separator {name} must stay clear (got {bright} overlapping px)"
            );
        }
    }
}

#[test]
fn gpu_gles_downlevel_zero_storage_buffers_matches_desktop_in_both_modes() {
    use term_cells::CLUSTER_BASE;

    // 1. Verify lowered GLES 3.1 WGSL has ZERO storage buffers and validates under Capabilities::empty().
    let gles_wgsl = glyph_field_derived::gles_source(GLYPH_FIELD_DERIVED_WGSL);
    let module = naga::front::wgsl::parse_str(&gles_wgsl)
        .unwrap_or_else(|e| panic!("gles parse: {}", e.emit_to_string(&gles_wgsl)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("gles validate: {}", e.emit_to_string(&gles_wgsl)));
    for (_, var) in module.global_variables.iter() {
        assert!(
            !matches!(var.space, naga::AddressSpace::Storage { .. }),
            "GLES 3.1 shader must declare 0 storage buffers, found {:?}",
            var.name
        );
    }

    // 2. Render identical rich scene (terminal + wide CJK + emojis + ZWJ + box sprites + clip box
    //    + HUD text) on desktop 3-bind-group AND GLES 3.1 downlevel (AnalyticSlug + CachedAtlas).
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let mut screen = Screen::new(22, 3);
    screen.default_bg = rgb(12, 16, 24);
    let fg = rgb(220, 240, 255);
    screen.default_fg = fg;
    screen.cursor.visible = false;
    let st_fg = screen.push_resolved_style(fg, 0, 0, 0);
    for (col, ch) in "GLES3.1".chars().enumerate() {
        screen.row_mut(0)[col] = Cell {
            content: ch as u32,
            style: st_fg,
            ..Cell::BLANK
        };
    }
    screen.row_mut(0)[8] = Cell {
        content: '漢' as u32,
        style: st_fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[9] = Cell {
        content: 0,
        style: st_fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.row_mut(0)[11] = Cell {
        content: '🔥' as u32,
        style: st_fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[12] = Cell {
        content: 0,
        style: st_fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.clusters.push("👨\u{200D}👩\u{200D}👧".to_owned());
    screen.row_mut(0)[14] = Cell {
        content: CLUSTER_BASE,
        style: st_fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[15] = Cell {
        content: 0,
        style: st_fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.row_mut(0)[17] = Cell {
        content: '⚡' as u32,
        style: st_fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[18] = Cell {
        content: 0,
        style: st_fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.row_mut(1)[0] = Cell {
        content: '┌' as u32,
        style: st_fg,
        ..Cell::BLANK
    };
    screen.row_mut(1)[1] = Cell {
        content: '─' as u32,
        style: st_fg,
        ..Cell::BLANK
    };
    screen.row_mut(1)[2] = Cell {
        content: '┐' as u32,
        style: st_fg,
        ..Cell::BLANK
    };
    screen.touch_row(0);
    screen.touch_row(1);

    let cell_size = (14.0f32, 26.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32 + 20, bh as u32 + 48);
    let slab = Transform3D::from_translation(Vec3::new(10.0, -10.0, 0.0));
    let bounds = Bounds3D::flat(bw, bh);
    let clip = ClipBox::from_slab(slab, bounds);

    let mut hud = UiDrawList::new(tw as f32, th as f32);
    hud.texts.push(UiText {
        pos: [10.0, bh + 16.0],
        text: "HUD 🚀 OK".to_owned(),
        color: [0.3, 1.0, 0.5, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 0.2,
    });
    let cam = StageCamera {
        target: Vec3::new(tw as f32 * 0.5, -(th as f32) * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render_cfg = |comp: &mut StageCompositor, gles: bool, mode: GlyphRenderMode| {
        comp.set_gles_downlevel(gles);
        assert_eq!(comp.is_gles_downlevel(), gles);
        let win = WindowDraw {
            id: WindowId(303),
            transform: slab,
            bounds,
            clip: Some(clip),
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
        };
        let hud_layer = HudLayerDraw {
            layer_id: LayerSurfaceId(303),
            rect: Rect2D::new(0.0, 0.0, tw as f32, th as f32),
            draw_list: &hud,
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.03, 0.04, 0.06, 1.0],
            windows: &[win],
            hud_layers: &[hud_layer],
            drag_hint: None,
            glyph_mode: Some(mode),
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    let desk_analytic = render_cfg(&mut comp, false, GlyphRenderMode::AnalyticSlug);
    let gles_analytic = render_cfg(&mut comp, true, GlyphRenderMode::AnalyticSlug);
    let max_diff_analytic = desk_analytic
        .iter()
        .zip(gles_analytic.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff_analytic <= 2,
        "GLES 3.1 AnalyticSlug must match desktop tightly (max_diff={max_diff_analytic})"
    );

    // GLES 3.1 CachedAtlas: bake pass + MODE_BITMAP emoji overflow via GLES dynamic uniforms.
    let gles_cached_1 = render_cfg(&mut comp, true, GlyphRenderMode::CachedAtlas);
    assert!(comp.glyph_cache_allocated());
    assert!(comp.stats().glyph_cache_bakes > 5);
    let gles_cached_2 = render_cfg(&mut comp, true, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.stats().glyph_cache_bakes, 0);
    assert_eq!(gles_cached_1, gles_cached_2);
    let desk_cached = render_cfg(&mut comp, false, GlyphRenderMode::CachedAtlas);
    let max_diff_cached = desk_cached
        .iter()
        .zip(gles_cached_2.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff_cached <= 2,
        "GLES 3.1 CachedAtlas + emoji overflow must match desktop tightly (max_diff={max_diff_cached})"
    );

    // GLES 3.1 Overdraw debug mode renders cleanly without validation errors.
    comp.set_debug_overlay(DebugOverlayFlags {
        overdraw: true,
        ..DebugOverlayFlags::default()
    });
    let gles_overdraw = render_cfg(&mut comp, true, GlyphRenderMode::AnalyticSlug);
    assert!(gles_overdraw.iter().any(|&v| v > 10));
    comp.set_debug_overlay(DebugOverlayFlags::default());
    comp.set_gles_downlevel(false);
}

#[test]
fn gpu_live_font_weight_applies_to_active_non_default_variable_family_and_keeps_emojis() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.set_font_family("monaspace-argon"),
        "bundled monaspace-argon must be swappable"
    );

    let mut screen = Screen::new(20, 2);
    screen.default_bg = rgb(10, 14, 22);
    screen.default_fg = rgb(235, 240, 248);
    let st_default = screen.push_resolved_style(screen.default_fg, 0, 0, 0);
    let st_green = screen.push_resolved_style(rgb(30, 255, 110), 0, 0, 0);
    for (c, ch) in "HHH MMM NNN".chars().enumerate() {
        screen.row_mut(0)[c].content = ch as u32;
        screen.row_mut(0)[c].style = st_default;
    }
    screen.row_mut(0)[13] = Cell {
        content: '🔥' as u32,
        style: st_green,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[14] = Cell {
        content: 0,
        style: st_green,
        width: 0,
        ..Cell::BLANK
    };
    screen.touch_row(0);
    screen.cursor.visible = false;

    let cell_size = (12.0f32, 24.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render = |comp: &mut StageCompositor| {
        let win = WindowDraw {
            id: WindowId(305),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.02, 0.02, 0.03, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    comp.set_text_render_config(
        &gpu,
        TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 300.0,
        },
    );
    let px_light = render(&mut comp);
    comp.set_text_render_config(
        &gpu,
        TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 700.0,
        },
    );
    let px_heavy = render(&mut comp);

    // Active family stayed monaspace-argon after weight reload.
    {
        let shared = comp.shared_atlas().lock().expect("lock atlas");
        assert_eq!(
            shared.font_atlas().family_id("monaspace-argon"),
            comp.active_family()
        );
    }

    // Strokes in cols 0..11 measurably thickened from wght 300 -> 700.
    let col_energy = |buf: &[u8]| -> u64 {
        let mut sum = 0u64;
        for y in 0..24u32 {
            for x in 0..(11 * 12) {
                let i = ((y * tw + x) * 4) as usize;
                sum += u64::from(buf[i]) + u64::from(buf[i + 1]) + u64::from(buf[i + 2]);
            }
        }
        sum
    };
    assert!(
        col_energy(&px_heavy) > col_energy(&px_light) + 40_000,
        "monaspace-argon wght 300 -> 700 must visibly thicken strokes ({} vs {})",
        col_energy(&px_heavy),
        col_energy(&px_light)
    );

    // 🔥 emoji in cols 13..15 kept rendering in warm untinted colour after weight reload.
    let mut fire_warm = 0usize;
    for y in 0..24u32 {
        for x in (13 * 12)..(15 * 12) {
            let i = ((y * tw + x) * 4) as usize;
            if px_heavy[i] > px_heavy[i + 2].saturating_add(50) && px_heavy[i] > 100 {
                fire_warm += 1;
            }
        }
    }
    assert!(
        fire_warm >= 25,
        "🔥 emoji must survive active-family weight reload (got {fire_warm} warm px)"
    );
}
