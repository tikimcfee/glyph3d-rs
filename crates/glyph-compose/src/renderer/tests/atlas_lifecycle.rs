//! Shared glyph atlas constructor, full-atlas rebuilds (host-owned and compositor-owned),
//! and wall-clock `ATLAS_REBUILD_MIN_INTERVAL` / forced-rebuild guards.

use super::*;

#[test]
fn gpu_shared_atlas_constructor_shares_single_atlas_and_stays_under_10_mib() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&gpu.device)));
    let stage_font = load_stage_font(None).expect("bundled stage font loads");
    let (atlas, family, emoji) = stage_font.into_parts();
    let shared_atlas = {
        let p = pipelines.lock().expect("lock pipelines");
        Arc::new(Mutex::new(SharedGlyphAtlas::new(
            &gpu.device,
            &gpu.queue,
            p.layouts(),
            atlas,
            emoji,
        )))
    };

    let mut comp_a = StageCompositor::with_shared_atlas(
        &gpu,
        OFFSCREEN_FORMAT,
        Arc::clone(&pipelines),
        Arc::clone(&shared_atlas),
        family,
    );
    let comp_b = StageCompositor::with_shared_atlas(
        &gpu,
        OFFSCREEN_FORMAT,
        Arc::clone(&pipelines),
        Arc::clone(&shared_atlas),
        family,
    );
    // An atlas that came from outside is its owner's to rebuild when it fills, from the start.
    assert!(comp_a.atlas.handed_out.load(Ordering::Relaxed));
    assert!(comp_b.atlas.handed_out.load(Ordering::Relaxed));
    assert!(Arc::ptr_eq(comp_a.shared_atlas(), comp_b.shared_atlas()));
    assert!(Arc::ptr_eq(
        comp_a.shared_pipelines(),
        comp_b.shared_pipelines()
    ));
    assert!(!comp_a.glyph_cache_allocated());
    assert!(!comp_b.glyph_cache_allocated());

    let mut hud = UiDrawList::new(320.0, 64.0);
    hud.texts.push(UiText {
        pos: [8.0, 12.0],
        text: "Shared 🔥😀❤️⚡⌚🚀👍🏽 漢字".to_owned(),
        color: [1.0; 4],
        font_px: 24.0,
        max_width: None,
        z: 0.1,
    });
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: [0.02, 0.02, 0.03, 1.0],
        windows: &[],
        hud_layers: &[HudLayerDraw {
            layer_id: LayerSurfaceId(304),
            rect: Rect2D::new(0.0, 0.0, 320.0, 64.0),
            draw_list: &hud,
        }],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let _ = comp_a.render_to_rgba(&gpu, 320, 64, &frame);
    assert!(!comp_a.glyph_cache_allocated());
    let vram = shared_atlas.lock().expect("lock atlas").gpu_bytes();
    assert!(
        vram > 0 && vram < 10 * 1024 * 1024,
        "SharedGlyphAtlas with emojis must stay compact (< 10 MiB), got {vram} B"
    );
    eprintln!("measured SharedGlyphAtlas::gpu_bytes() with emojis = {vram} B");
}

/// A screen of letters under stacks of combining marks, every stack new, fills the shared glyph
/// atlas; so does a program that prints them for long enough. Text already resolved keeps
/// drawing, new stacks come out as their letters, no texture the device would refuse is asked
/// for, and the atlas gets its room back when the compositor rebuilds it: at once the first
/// time, then not before `ATLAS_REBUILD_MIN_INTERVAL` has passed. A terminal drawn before
/// a rebuild draws the same after it.
#[test]
fn gpu_a_full_glyph_atlas_keeps_drawing_and_is_rebuilt_from_what_is_on_screen() {
    use term_cells::CLUSTER_BASE;

    const HW: u32 = 320;
    const HH: u32 = 80;
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    // A budget this test can fill in a few frames: 16 rows of curves.
    comp.shared_atlas().lock().unwrap().set_max_rows(16);

    // Lit pixels of one line of HUD text.
    let render = |comp: &mut StageCompositor, text: &str, font_px: f32, now: Instant| -> usize {
        let mut list = UiDrawList::new(HW as f32, HH as f32);
        list.texts.push(UiText {
            pos: [8.0, 8.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(440),
            rect: Rect2D::new(0.0, 0.0, HW as f32, HH as f32),
            draw_list: &list,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(HW as f32 / 2.0, -(HH as f32) / 2.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let rgba = comp.render_to_rgba_at(&gpu, HW, HH, &frame, now);
        rgba.as_chunks::<4>().0.iter().filter(|p| p[0] > 96).count()
    };
    // A terminal window, as the pixels it draws.
    let sc = scene();
    let screen = terminal_screen();
    let draw_terminal =
        |comp: &mut StageCompositor, id: u64, screen: &Screen, now: Instant| -> Vec<u8> {
            let windows = [WindowDraw {
                id: WindowId(id),
                transform: sc.term,
                bounds: TERM_BOUNDS,
                clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
                focused: true,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Terminal {
                    screen,
                    cell_size: CELL,
                    cursor_visible: false,
                    cursor_focused: true,
                    selection: None,
                },
                overlays: &[],
                glyph_mode: None,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(2),
                camera: ortho_camera(),
                clear_color: CLEAR,
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            };
            comp.render_to_rgba_at(&gpu, W, H, &frame, now)
        };
    let terminal =
        |comp: &mut StageCompositor, now: Instant| draw_terminal(comp, 441, &screen, now);
    let lit = |rgba: &[u8]| rgba.as_chunks::<4>().0.iter().filter(|p| p[0] > 96).count();
    let marks: Vec<char> = (0x0300u32..0x0370).filter_map(char::from_u32).collect();
    // `count` letters, each under a stack of twelve marks that spells its number.
    let stacks = |from: usize, count: usize| -> String {
        let m = marks.len();
        let mut s = String::new();
        for n in from..from + count {
            s.push('a');
            for digit in [n % m, (n / m) % m] {
                s.push(marks[digit]);
            }
            for k in 0..10 {
                s.push(marks[(k * 7 + 3) % m]);
            }
        }
        s
    };
    // Draws new stacks, forty to a frame, until the atlas is full: how many it drew.
    let fill = |comp: &mut StageCompositor, from: usize, now: &mut Instant| -> usize {
        let mut drawn = 0usize;
        while !comp.shared_atlas().lock().unwrap().is_full() {
            assert!(drawn < 20_000, "{drawn} stacks fit in 16 rows of curves");
            let _ = render(comp, &stacks(from + drawn, 40), 12.0, *now);
            *now += Duration::from_millis(16);
            drawn += 40;
        }
        drawn
    };
    let wait_interval = |comp: &mut StageCompositor, now: &mut Instant| {
        *now += ATLAS_REBUILD_MIN_INTERVAL;
        let _ = render(comp, "x", 12.0, *now);
    };

    let mut now = Instant::now();
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let plain = render(&mut comp, "HELLO", 40.0, now);
    assert!(plain > 400, "plain text drew {plain} lit pixels");
    // The bare letter is drawn before the atlas fills, as letters on a real screen are: a
    // glyph first asked for once it is full has no room either, and draws nothing.
    let bare = render(&mut comp, "a", 40.0, now);
    assert!(bare > 40, "a bare letter drew {bare} lit pixels");
    let terminal_before = terminal(&mut comp, now);
    assert!(!comp.atlas_rebuild_due_at(now));

    let first_stack = render(&mut comp, &stacks(0, 1), 40.0, now);
    assert!(
        first_stack > bare,
        "a stack with room drew {first_stack} lit pixels, its letter alone {bare}"
    );
    let drawn = fill(&mut comp, 1, &mut now);
    assert!(
        comp.atlas_rebuild_pending(),
        "nobody is asked to draw the frame that would rebuild it"
    );
    let generation = comp.shared_atlas().lock().unwrap().generation();
    {
        // Frozen from the first slot that did not fit: of the forty stacks that filled it,
        // some are on the GPU and the rest are not.
        let shared = comp.shared_atlas().lock().unwrap();
        let from = shared.font_atlas().frozen_from();
        assert_eq!(from, Some(shared.uploaded_slots()));
        assert!(from.is_some_and(|from| from < shared.font_atlas().slot_count()));
    }
    // Full: what was resolved before still draws, marks and all.
    assert_eq!(render(&mut comp, "HELLO", 40.0, now), plain);
    assert_eq!(terminal(&mut comp, now), terminal_before);
    assert_eq!(render(&mut comp, "a", 40.0, now), bare);
    assert_eq!(render(&mut comp, &stacks(0, 1), 40.0, now), first_stack);
    // A glyph first asked for now has no room: it draws nothing (not somebody else's curves).
    assert_eq!(render(&mut comp, "\u{0416}", 40.0, now), 0);
    // A stack first asked for now draws as its letter. So does the last of the stacks that
    // filled the atlas, which has a slot the GPU never got: nobody is handed it again.
    let frozen_stack = render(&mut comp, &stacks(1_000_000, 1), 40.0, now);
    assert_eq!(
        frozen_stack, bare,
        "a stack new to a full atlas is not its bare letter"
    );
    let filling_stack = render(&mut comp, &stacks(drawn, 1), 40.0, now);
    assert_eq!(
        filling_stack, bare,
        "a stack of the frame that filled the atlas drew {filling_stack} lit pixels, its \
         letter {bare}"
    );
    assert_eq!(comp.shared_atlas().lock().unwrap().generation(), generation);

    // Rebuilt: room again, the same stack has its marks, and the terminal draws as it did
    // (from slots resolved anew: the old numbers mean other glyphs now).
    assert!(comp.atlas_rebuild_due_at(now));
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    assert!(comp.rebuild_full_atlas_at(&gpu, now));
    {
        let shared = comp.shared_atlas().lock().unwrap();
        assert!(!shared.is_full() && shared.font_atlas().frozen_from().is_none());
        assert!(
            shared.generation() > generation,
            "nobody is told the slots are void"
        );
    }
    assert!(!comp.atlas_rebuild_pending());
    let marked = render(&mut comp, &stacks(1_000_000, 1), 40.0, now);
    assert!(
        marked > bare,
        "the rebuilt atlas drew {marked} pixels, the bare letter {bare}"
    );
    assert_eq!(render(&mut comp, "HELLO", 40.0, now), plain);
    assert_eq!(terminal(&mut comp, now), terminal_before);
    assert!(
        render(&mut comp, "\u{0416}", 40.0, now) > 40,
        "and a new glyph has room"
    );

    // With room, nothing is due however much time passes.
    wait_interval(&mut comp, &mut now);
    assert!(!comp.atlas_rebuild_due_at(now) && !comp.rebuild_full_atlas_at(&gpu, now));

    // A terminal whose new stacks fill the atlas (thirty of them, after thirty others; about
    // forty-seven fit). That frame encodes its rows with slots the GPU never gets, and a
    // terminal's rows are kept from frame to frame: these are encoded again in the next,
    // where each such stack is its letter.
    let mut stack_screen = Screen::new(20, 6);
    stack_screen.default_bg = rgb(0x10, 0x14, 0x1c);
    let white = stack_screen.push_resolved_style(rgb(255, 255, 255), 0, 0, 0);
    stack_screen.row_mut(1)[0] = Cell {
        content: 'a' as u32,
        style: white,
        ..Cell::BLANK
    };
    stack_screen.cursor.visible = false;
    let letter_alone = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(letter_alone > 10, "one letter lit {letter_alone} pixels");
    let _ = render(&mut comp, &stacks(6_000_000, 30), 12.0, now);
    assert!(!comp.shared_atlas().lock().unwrap().is_full());
    for row in [0, 2] {
        for col in 0..15 {
            let index = stack_screen.clusters.len();
            stack_screen.clusters.push(stacks(5_000_000 + index, 1));
            stack_screen.row_mut(row)[col] = Cell {
                content: CLUSTER_BASE + index as u32,
                style: white,
                ..Cell::BLANK
            };
        }
        stack_screen.touch_row(row);
    }
    let filling = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(
        comp.shared_atlas().lock().unwrap().is_full(),
        "sixty stacks fit in 16 rows of curves"
    );
    let after = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(
        after > filling,
        "the rows of the frame that filled the atlas were kept as they were encoded: \
         {filling} lit pixels then, {after} a frame later"
    );
    assert_eq!(
        lit(&draw_terminal(&mut comp, 442, &stack_screen, now)),
        after,
        "and it is steady from then on"
    );
    wait_interval(&mut comp, &mut now);
    assert!(comp.rebuild_full_atlas_at(&gpu, now));
    let rebuilt = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(
        rebuilt > after,
        "rebuilt, the stacks have their marks back: {after} lit pixels before, {rebuilt} after"
    );
    assert!(!comp.shared_atlas().lock().unwrap().is_full());

    // Full again, long after the last rebuild: rebuilt at once. Full again straight after
    // that: not rebuilt at every frame, only once `ATLAS_REBUILD_MIN_INTERVAL` has passed.
    wait_interval(&mut comp, &mut now);
    fill(&mut comp, 2_000_000, &mut now);
    let rebuilt_at = now;
    assert!(comp.rebuild_full_atlas_at(&gpu, rebuilt_at));
    fill(&mut comp, 3_000_000, &mut now);
    assert!(!comp.atlas_rebuild_due_at(now) && !comp.rebuild_full_atlas_at(&gpu, now));
    wait_interval(&mut comp, &mut now);
    assert!(comp.atlas_rebuild_due_at(now) && comp.rebuild_full_atlas_at(&gpu, now));
    assert_eq!(terminal(&mut comp, now), terminal_before);
    // A host that cannot wait (it is about to load a repo scene) has it rebuilt at once, if
    // it is full.
    assert!(
        !comp.rebuild_full_atlas_now_at(&gpu, now),
        "an atlas with room"
    );
    fill(&mut comp, 3_500_000, &mut now);
    assert!(!comp.atlas_rebuild_due_at(now));
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    assert!(!comp.shared_atlas().lock().unwrap().is_full());
    assert_eq!(terminal(&mut comp, now), terminal_before);

    // One frame that alone holds more stacks than there is room for: full again at once.
    // Drawing more frames would not help it, so none is asked for; it is still rebuilt once
    // `ATLAS_REBUILD_MIN_INTERVAL` has passed.
    let _ = render(&mut comp, &stacks(4_000_000, 2_000), 12.0, now);
    assert!(comp.shared_atlas().lock().unwrap().is_full());
    assert!(
        !comp.atlas_rebuild_pending(),
        "frames are asked for on behalf of a screen that cannot fit"
    );
    assert!(!comp.atlas_rebuild_due_at(now));
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    wait_interval(&mut comp, &mut now);
    assert!(comp.atlas_rebuild_due_at(now) && comp.rebuild_full_atlas_at(&gpu, now));
    assert_eq!(terminal(&mut comp, now), terminal_before);

    // The atlas filled by someone else's sync since this compositor last drew (a scene's own
    // renderer): asked to rebuild it now, the compositor looks at the atlas, not at what it
    // remembers of it.
    {
        let family = comp.active_family().expect("the active family");
        let pipelines = comp.shared_pipelines().lock().unwrap();
        let mut shared = comp.shared_atlas().lock().unwrap();
        let mut n = 8_000_000;
        while !shared.is_full() {
            let _ =
                shared
                    .font_atlas_mut()
                    .cluster(family, glyph_font::Face::Regular, &stacks(n, 1));
            let _ = shared.sync(&gpu.device, &gpu.queue, pipelines.layouts());
            n += 1;
        }
    }
    assert!(!comp.atlas_rebuild_due_at(now) && !comp.atlas_rebuild_pending());
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    assert!(!comp.shared_atlas().lock().unwrap().is_full());

    // Something that fills the atlas again inside every wait (output that never stops, a font
    // that no longer loads): a host is asked to keep drawing for eight rebuilds in a row and
    // then no more, though the atlas is still rebuilt. Room for a whole wait starts the count
    // again.
    wait_interval(&mut comp, &mut now);
    let refill = |comp: &mut StageCompositor, from: usize, now: &mut Instant| {
        // Not at once: a few frames first, as a screen that fits would draw.
        for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
            let _ = render(comp, "x", 12.0, *now);
            *now += Duration::from_millis(16);
        }
        fill(comp, from, now);
    };
    for round in 0..usize::from(ATLAS_REBUILDS_FORCED) {
        refill(&mut comp, 9_000_000 + 10_000 * round, &mut now);
        assert!(comp.atlas_rebuild_pending(), "rebuild {round} in a row");
        assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    }
    refill(&mut comp, 9_500_000, &mut now);
    assert!(
        !comp.atlas_rebuild_pending(),
        "frames are asked for without end"
    );
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    wait_interval(&mut comp, &mut now);
    refill(&mut comp, 9_600_000, &mut now);
    assert!(comp.atlas_rebuild_pending());

    let error = pollster::block_on(scope.pop());
    assert!(error.is_none(), "the device refused something: {error:?}");
}

/// A host that draws in batches from the coverage cache and never takes the atlas, as the
/// tablet's does. Full, the atlas is rebuilt by the compositor itself as the next frame
/// begins, and no more often than a rebuild is due; while it is full, the frame after the one
/// that filled it draws a letter where that one drew nothing.
#[test]
fn gpu_a_compositor_that_kept_its_atlas_rebuilds_it_as_a_frame_begins() {
    use term_cells::CLUSTER_BASE;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    if !comp.supports_glyph_cache() {
        eprintln!("skipping: this adapter has no format for the coverage cache");
        return;
    }
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);
    // Stage's budget is on from the start. This test swaps it for one it can fill in a few
    // frames: 16 rows of curves (about 47 stacks).
    assert_eq!(comp.lock_atlas().max_rows(), ATLAS_MAX_ROWS);
    comp.lock_atlas().set_max_rows(16);

    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("kept atlas target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OFFSCREEN_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let color_view = color.create_view(&Default::default());
    let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, W, H);
    let sc = scene();
    // One batch of one pass: a line of HUD text, over a terminal if there is one. The lit
    // pixels it drew.
    let frame = |comp: &mut StageCompositor,
                 text: &str,
                 font_px: f32,
                 screen: Option<&Screen>,
                 now: Instant| {
        let mut list = UiDrawList::new(W as f32, H as f32);
        list.texts.push(UiText {
            pos: [8.0, 300.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(450),
            rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
            draw_list: &list,
        }];
        let windows: Vec<WindowDraw<'_>> = screen
            .map(|screen| WindowDraw {
                id: WindowId(451),
                transform: sc.term,
                bounds: TERM_BOUNDS,
                clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
                focused: true,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Terminal {
                    screen,
                    cell_size: CELL,
                    cursor_visible: false,
                    cursor_focused: true,
                    selection: None,
                },
                overlays: &[],
                glyph_mode: None,
            })
            .into_iter()
            .collect();
        let compose = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &windows,
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: None,
        };
        let target = StageTarget {
            color_view: &color_view,
            depth_view: &depth_view,
            color_format: OFFSCREEN_FORMAT,
            width: W,
            height: H,
            scale_factor: 1.0,
        };
        comp.render_batch_at(&gpu, &[StageBatchPass::new(target, compose)], now);
        let rgba = read_pixels(&gpu, &color).expect("read the frame back");
        rgba.as_chunks::<4>().0.iter().filter(|p| p[0] > 96).count()
    };
    let marks: Vec<char> = (0x0300u32..0x0370).filter_map(char::from_u32).collect();
    // `count` letters, each under a stack of twelve marks that spells its number.
    let stacks = |from: usize, count: usize| -> String {
        let m = marks.len();
        let mut s = String::new();
        for n in from..from + count {
            s.push('a');
            for digit in [n % m, (n / m) % m] {
                s.push(marks[digit]);
            }
            for k in 0..10 {
                s.push(marks[(k * 7 + 3) % m]);
            }
        }
        s
    };
    let full = |comp: &StageCompositor| comp.lock_atlas().is_full();

    let mut now = Instant::now();
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let bare = frame(&mut comp, "a", 40.0, None, now);
    assert!(bare > 40, "a bare letter drew {bare} lit pixels");
    let marked = frame(&mut comp, &stacks(0, 1), 40.0, None, now);
    assert!(
        marked > bare,
        "a stack drew {marked} lit pixels, its letter {bare}"
    );

    // Full. The next frame begins by rebuilding the atlas, so a stack nobody has drawn before
    // has its marks at once, and what was drawn before draws as it did.
    let mut drawn = 1;
    while !full(&comp) {
        assert!(drawn < 20_000, "{drawn} stacks fit in 16 rows of curves");
        let _ = frame(&mut comp, &stacks(drawn, 40), 12.0, None, now);
        now += Duration::from_millis(16);
        drawn += 40;
    }
    let generation = comp.lock_atlas().generation();
    assert!(comp.atlas_rebuild_pending());
    let rebuilt_at = now;
    let fresh = frame(&mut comp, &stacks(1_000_000, 1), 40.0, None, rebuilt_at);
    assert!(
        fresh > bare,
        "a new stack drew {fresh} lit pixels in the frame after the atlas filled, its letter \
         {bare}: the atlas was not rebuilt"
    );
    assert!(!full(&comp) && comp.lock_atlas().generation() > generation);
    assert!(!comp.atlas_rebuild_pending());
    assert_eq!(frame(&mut comp, "a", 40.0, None, now), bare);
    assert_eq!(frame(&mut comp, &stacks(0, 1), 40.0, None, now), marked);

    // Full again straight away, by a terminal's rows this time (thirty stacks after thirty
    // others). No rebuild is due yet, so the atlas stays full for now: the frame that filled
    // it drew nothing for the stacks that did not fit, and the next draws their letters.
    let mut screen = Screen::new(20, 6);
    screen.default_bg = rgb(0x10, 0x14, 0x1c);
    let white = screen.push_resolved_style(rgb(255, 255, 255), 0, 0, 0);
    screen.row_mut(1)[0] = Cell {
        content: 'a' as u32,
        style: white,
        ..Cell::BLANK
    };
    screen.cursor.visible = false;
    let _ = frame(&mut comp, &stacks(6_000_000, 30), 12.0, Some(&screen), now);
    assert!(!full(&comp));
    for row in [0, 2] {
        for col in 0..15 {
            let index = screen.clusters.len();
            screen.clusters.push(stacks(5_000_000 + index, 1));
            screen.row_mut(row)[col] = Cell {
                content: CLUSTER_BASE + index as u32,
                style: white,
                ..Cell::BLANK
            };
        }
        screen.touch_row(row);
    }
    let filling = frame(&mut comp, "", 12.0, Some(&screen), now);
    assert!(full(&comp), "sixty stacks fit in 16 rows of curves");
    let after = frame(&mut comp, "", 12.0, Some(&screen), now);
    assert!(
        after > filling,
        "the rows of the frame that filled the atlas were kept as they were encoded: \
         {filling} lit pixels then, {after} a frame later"
    );
    assert!(full(&comp), "the atlas is rebuilt at every frame");
    assert_eq!(
        frame(&mut comp, &stacks(3_000_000, 1), 40.0, None, now),
        bare,
        "a stack new to a full atlas is not its bare letter"
    );

    // Once `ATLAS_REBUILD_MIN_INTERVAL` has passed it is rebuilt, unasked, and the terminal's
    // stacks have their marks.
    now = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL - Duration::from_millis(1);
    let _ = frame(&mut comp, "x", 12.0, None, now);
    assert!(
        full(&comp),
        "rebuilt before ATLAS_REBUILD_MIN_INTERVAL elapsed"
    );
    now = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL;
    let _ = frame(&mut comp, "x", 12.0, None, now);
    assert!(!full(&comp), "a full atlas was left as it was");
    let rebuilt = frame(&mut comp, "", 12.0, Some(&screen), now);
    assert!(
        rebuilt > after,
        "rebuilt, the stacks have their marks back: {after} lit pixels before, {rebuilt} after"
    );
    assert!(!full(&comp));

    let error = pollster::block_on(scope.pop());
    assert!(error.is_none(), "the device refused something: {error:?}");
}

/// At 240 Hz (1,200 frames over 5 s), `ATLAS_REBUILD_MIN_INTERVAL` still blocks a premature full
/// atlas rebuild (where a 600-frame threshold would have rebuilt twice) and allows rebuilding
/// once `>= 10 s` elapses — while `glyph_syncs`, `ATLAS_REFILLED_AT_ONCE_SYNCS`, and
/// `ATLAS_REBUILDS_FORCED` guards stay intact on both host-owned and compositor-owned paths.
#[test]
fn gpu_atlas_rebuild_min_interval_blocks_240hz_thrash_and_preserves_forced_guards() {
    const TW: u32 = 64;
    const TH: u32 = 64;
    const FRAME_240HZ: Duration = Duration::from_nanos(4_166_667);

    let gpu = glyph_gpu::gpu::test_device::context();
    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("atlas-240hz-target"),
        size: wgpu::Extent3d {
            width: TW,
            height: TH,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OFFSCREEN_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let color_view = color.create_view(&Default::default());
    let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, TW, TH);
    let make_target = || StageTarget {
        color_view: &color_view,
        depth_view: &depth_view,
        color_format: OFFSCREEN_FORMAT,
        width: TW,
        height: TH,
        scale_factor: 1.0,
    };

    let marks: Vec<char> = (0x0300u32..0x0370).filter_map(char::from_u32).collect();
    let stacks = |from: usize, count: usize| -> String {
        let m = marks.len();
        let mut s = String::new();
        for n in from..from + count {
            s.push('a');
            for digit in [n % m, (n / m) % m] {
                s.push(marks[digit]);
            }
            for k in 0..10 {
                s.push(marks[(k * 7 + 3) % m]);
            }
        }
        s
    };
    let draw_text = |comp: &mut StageCompositor, text: &str, now: Instant| {
        let mut list = UiDrawList::new(TW as f32, TH as f32);
        list.texts.push(UiText {
            pos: [4.0, 4.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px: 12.0,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(710),
            rect: Rect2D::new(0.0, 0.0, TW as f32, TH as f32),
            draw_list: &list,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(TW as f32 * 0.5, -(TH as f32) * 0.5, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        comp.render_at(&gpu, make_target(), &frame, now);
    };
    let fill = |comp: &mut StageCompositor, from: usize, now: &mut Instant| {
        let mut drawn = 0usize;
        while !comp.lock_atlas().is_full() {
            assert!(drawn < 20_000, "{drawn} stacks fit in 16 rows");
            draw_text(comp, &stacks(from + drawn, 40), *now);
            *now += FRAME_240HZ;
            drawn += 40;
        }
    };

    // ── Part 1: Host-owned atlas (`shared_atlas()` taken) ───────────────────
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.shared_atlas().lock().unwrap().set_max_rows(16);
    let mut now = Instant::now();

    // First fill is immediately due (no prior rebuild).
    fill(&mut comp, 0, &mut now);
    assert!(comp.atlas_rebuild_due_at(now));
    assert!(comp.atlas_rebuild_pending());
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    let rebuilt_at = now;
    assert!(comp.rebuild_full_atlas_at(&gpu, rebuilt_at));

    // Refill after `ATLAS_REFILLED_AT_ONCE_SYNCS` light frames so it is pending (not refilled at once).
    for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    fill(&mut comp, 100_000, &mut now);
    assert!(comp.atlas_rebuild_pending());
    assert!(!comp.atlas_rebuild_due_at(now));

    // 1,200 frames at 240 Hz (~5.0 s elapsed, 2× old 600-frame limit): MUST remain blocked!
    let syncs_before = comp.glyph_syncs();
    for _ in 0..1_200 {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    assert_eq!(
        comp.glyph_syncs() - syncs_before,
        1_200,
        "glyph_syncs must still count every frame for forced-frame stall detection"
    );
    assert!(
        now.saturating_duration_since(rebuilt_at) < ATLAS_REBUILD_MIN_INTERVAL,
        "test setup must remain under ATLAS_REBUILD_MIN_INTERVAL after 1,200 @ 240 Hz frames"
    );
    assert!(
        !comp.atlas_rebuild_due_at(now),
        "1,200 frames over ~5 s at 240 Hz must not trigger premature atlas rebuild"
    );
    assert!(!comp.rebuild_full_atlas_at(&gpu, now));
    assert!(comp.atlas_rebuild_pending());
    assert_eq!(
        comp.atlas_rebuild_deadline(now),
        Some(rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL)
    );

    // 1 ms before 10 s: still blocked.
    let almost_due = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL - Duration::from_millis(1);
    assert!(!comp.atlas_rebuild_due_at(almost_due));
    assert!(!comp.rebuild_full_atlas_at(&gpu, almost_due));
    assert_eq!(
        comp.atlas_rebuild_deadline(almost_due),
        Some(rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL)
    );

    // At exact 10 s: due and rebuild succeeds!
    now = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL;
    assert!(comp.atlas_rebuild_due_at(now));
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    assert!(comp.rebuild_full_atlas_at(&gpu, now));
    assert!(!comp.lock_atlas().is_full());
    assert!(!comp.atlas_rebuild_pending());

    // Guard 1: `ATLAS_REFILLED_AT_ONCE_SYNCS` still suppresses pending forced frames.
    draw_text(&mut comp, &stacks(200_000, 2_000), now);
    assert!(comp.lock_atlas().is_full());
    assert!(
        !comp.atlas_rebuild_pending(),
        "immediate refill (< ATLAS_REFILLED_AT_ONCE_SYNCS) must suppress pending frames"
    );
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));

    // Guard 2: `ATLAS_REBUILDS_FORCED` cap does not reset after 1,200 non-full frames in 5 s,
    // and DOES reset once >= 10 s elapses with room.
    now += ATLAS_REBUILD_MIN_INTERVAL;
    draw_text(&mut comp, "x", now);
    for round in 0..usize::from(ATLAS_REBUILDS_FORCED) {
        for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
            now += FRAME_240HZ;
            draw_text(&mut comp, "x", now);
        }
        fill(&mut comp, 300_000 + 10_000 * round, &mut now);
        assert!(comp.atlas_rebuild_pending(), "round {round} should pend");
        assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    }
    // 1,200 idle (room-available) frames over 5 s at 240 Hz must NOT reset `atlas_rebuilds_in_a_row`.
    for _ in 0..1_200 {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    assert!(!comp.lock_atlas().is_full());
    fill(&mut comp, 500_000, &mut now);
    assert!(
        !comp.atlas_rebuild_pending(),
        "5 s of 240 Hz idle frames (< 10 s) must not reset ATLAS_REBUILDS_FORCED"
    );
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    // Now wait >= 10 s with room: `atlas_rebuilds_in_a_row` resets and pending resumes.
    now += ATLAS_REBUILD_MIN_INTERVAL;
    draw_text(&mut comp, "x", now);
    for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    fill(&mut comp, 600_000, &mut now);
    assert!(
        comp.atlas_rebuild_pending(),
        "a full ATLAS_REBUILD_MIN_INTERVAL with room must reset ATLAS_REBUILDS_FORCED"
    );

    // ── Part 2: Compositor-owned atlas (`render_batch_at` self-rebuild) ─────
    let mut owned = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    owned.lock_atlas().set_max_rows(16);
    let mut bnow = Instant::now();
    let batch_draw = |comp: &mut StageCompositor, text: &str, now: Instant| {
        let mut list = UiDrawList::new(TW as f32, TH as f32);
        list.texts.push(UiText {
            pos: [4.0, 4.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px: 12.0,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(711),
            rect: Rect2D::new(0.0, 0.0, TW as f32, TH as f32),
            draw_list: &list,
        }];
        let compose = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(TW as f32 * 0.5, -(TH as f32) * 0.5, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        comp.render_batch_at(&gpu, &[StageBatchPass::new(make_target(), compose)], now);
    };
    let mut drawn = 0usize;
    while !owned.lock_atlas().is_full() {
        batch_draw(&mut owned, &stacks(700_000 + drawn, 40), bnow);
        bnow += FRAME_240HZ;
        drawn += 40;
    }
    // First self-rebuild happens immediately on next batch frame.
    let owned_rebuilt_at = bnow;
    batch_draw(&mut owned, "x", owned_rebuilt_at);
    assert!(!owned.lock_atlas().is_full());
    // Refill straight away, then run 1,200 batch frames over ~5 s at 240 Hz: must stay full.
    drawn = 0;
    while !owned.lock_atlas().is_full() {
        batch_draw(&mut owned, &stacks(800_000 + drawn, 40), bnow);
        bnow += FRAME_240HZ;
        drawn += 40;
    }
    for _ in 0..1_200 {
        bnow += FRAME_240HZ;
        batch_draw(&mut owned, "x", bnow);
    }
    assert!(
        owned.lock_atlas().is_full(),
        "compositor-owned atlas must not self-rebuild after 1,200 @ 240 Hz frames (< 10 s)"
    );
    // At exact 10 s, the next batch frame self-rebuilds.
    bnow = owned_rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL;
    batch_draw(&mut owned, "x", bnow);
    assert!(
        !owned.lock_atlas().is_full(),
        "compositor-owned atlas must self-rebuild once ATLAS_REBUILD_MIN_INTERVAL elapses"
    );
}
