//! Thread-local counting allocator gate verifying zero heap allocations on hot `glyph-ui` and
//! `glyph-motion` steady-state paths, plus post-encode layout auditing across real Stage UI
//! surface builders.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

use glyph_motion::{ease_eval, pose, retarget_at, sample, segment, Ease, Knot, Pulse, GLIDE, POP};
use glyph_ui::{
    audit_draw_list, build_context_menu, build_dock_sidebar, build_empty_viewport_cue,
    build_minimap, build_palette, build_perf_hud, build_spawn_modal, build_title_bar,
    context_menu_size, convert_space, display_width, white_balance, AuditConfig, Color, ColorSpace,
    ContextMenuItem, ContextMenuModel, DockSidebarModel, EmptyViewportCueModel, LinearRgb,
    MinimapModel, MinimapWindow, MinimapWorkspace, PaletteEntry, PaletteModel, PerfHudModel,
    Primaries, ScrollState, ScrollbarGeom, ScrollbarMetrics, SpawnModalModel, ThemeTokens,
    TitleBarModel, Transfer, UiDrawList, THEME_PRESETS,
};

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates all allocation and deallocation directly to `std::alloc::System` with
// identical layout/pointer invariants while incrementing a thread-local counter on alloc/realloc.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to the system global allocator with caller-supplied `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded directly to `System::dealloc` for memory allocated by `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::alloc_zeroed` with caller-supplied `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::realloc` with caller-supplied `ptr`/`layout`/`new_size`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

/// Run `f` on the current thread and return `(result, heap_alloc_count)`.
fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    THREAD_ALLOCS.with(|n| n.set(0));
    COUNTING_ACTIVE.with(|a| a.set(true));
    let res = f();
    COUNTING_ACTIVE.with(|a| a.set(false));
    let count = THREAD_ALLOCS.with(Cell::get);
    (res, count)
}

/// Assert that `f` executes with **zero** heap allocations on this thread.
fn assert_zero_allocs<R>(label: &str, f: impl FnOnce() -> R) -> R {
    let (res, count) = measure_allocs(f);
    assert_eq!(
        count, 0,
        "zero-alloc gate violated in '{label}': observed {count} heap allocation(s)"
    );
    res
}

fn sample_surfaces() -> Vec<(&'static str, UiDrawList)> {
    let theme = ThemeTokens::dark();
    let title = build_title_bar(
        &TitleBarModel {
            window_id: 7,
            title: "stage-shell — zsh".to_owned(),
            app_id: "glyph.terminal".to_owned(),
            focused: true,
            urgent: false,
            tabs: vec![(7, "zsh".to_owned(), true), (8, "cargo".to_owned(), false)],
            status_badge: Some(("LIVE".to_owned(), [0.3, 0.85, 0.5, 1.0])),
            leading_inset: 0.0,
            ..TitleBarModel::default()
        },
        640.0,
        &theme,
    );
    let minimap = build_minimap(
        &MinimapModel {
            workspaces: vec![MinimapWorkspace {
                workspace_id: 1,
                name: "main".to_owned(),
                active: true,
                view_offset: 0.0,
                view_width: 1280.0,
                view_height: 720.0,
                grid_row: 0,
                grid_col: 0,
                windows: vec![
                    MinimapWindow {
                        window_id: 1,
                        rect: [0.0, 0.0, 640.0, 720.0],
                        focused: true,
                        urgent: false,
                        floating: false,
                    },
                    MinimapWindow {
                        window_id: 2,
                        rect: [648.0, 0.0, 640.0, 720.0],
                        focused: false,
                        urgent: false,
                        floating: false,
                    },
                ],
            }],
            hovered_workspace: None,
        },
        (240.0, 120.0),
        &theme,
    );
    let perf = build_perf_hud(
        &PerfHudModel {
            fps: 120.0,
            frame_p50_ms: 4.2,
            frame_p95_ms: 6.1,
            frame_max_ms: 8.3,
            jank20: 0,
            wake_hz: 120.0,
            phase_ms: vec![("layout".to_owned(), 0.4), ("compose".to_owned(), 1.1)],
            gpu_passes_ms: vec![("slug".to_owned(), 0.9)],
            rss_mib: 128.0,
            vram_used_mib: Some(512.0),
            vram_budget_mib: Some(4096.0),
            window_count: 4,
            gpu_textures: 8,
            dmabuf_frames: 1200,
            shm_frames: 40,
            config_gen: 2,
            shader_gen: 1,
            notices: vec![],
        },
        (1280.0, 800.0),
        &theme,
    );
    let palette = build_palette(
        &PaletteModel {
            query: "ter".to_owned(),
            query_cursor: Some(3),
            entries: vec![
                PaletteEntry::Header("Terminals".to_owned()),
                PaletteEntry::Item {
                    index: 0,
                    label: "New Terminal".to_owned(),
                    shortcut: "Super+T".to_owned(),
                    category: "Terminals".to_owned(),
                    glyph: String::new(),
                },
                PaletteEntry::Item {
                    index: 1,
                    label: "Focus Terminal".to_owned(),
                    shortcut: String::new(),
                    category: "Terminals".to_owned(),
                    glyph: String::new(),
                },
            ],
            selected: 0,
            scroll_px: 0.0,
            ..PaletteModel::default()
        },
        (1280.0, 800.0),
        &theme,
    );
    let ctx_model = ContextMenuModel {
        title: "Terminal".to_owned(),
        items: vec![
            ContextMenuItem {
                label: "Rename".to_owned(),
                enabled: true,
                ..ContextMenuItem::default()
            },
            ContextMenuItem {
                label: "Kill".to_owned(),
                enabled: true,
                danger: true,
                separator_before: true,
                ..ContextMenuItem::default()
            },
        ],
        selected: Some(0),
    };
    let ctx_size = context_menu_size(&ctx_model, &theme);
    let ctx_menu = build_context_menu(&ctx_model, ctx_size, &theme);
    let dock = build_dock_sidebar(&DockSidebarModel::default(), (260.0, 800.0), &theme);
    let spawn = build_spawn_modal(&SpawnModalModel::default(), (1280.0, 800.0), &theme);
    let empty_cue = build_empty_viewport_cue(
        &EmptyViewportCueModel {
            grid_row: 1,
            grid_col: 1,
            spawn_shortcut: "Super+T".to_owned(),
            nav_hint: "Super+Arrows to navigate".to_owned(),
            pad: 8.0,
            opacity: 1.0,
            fleet_enabled: true,
        },
        (1280.0, 800.0),
        &theme,
    );
    vec![
        ("title_bar", title),
        ("minimap", minimap),
        ("perf_hud", perf),
        ("palette", palette),
        ("context_menu", ctx_menu),
        ("dock_sidebar", dock),
        ("spawn_modal", spawn),
        ("empty_viewport_cue", empty_cue),
    ]
}

#[test]
fn counterfactual_counting_allocator_observes_real_allocations() {
    let (v, allocs) = measure_allocs(|| {
        let mut buf: Vec<u8> = Vec::with_capacity(64);
        buf.push(42);
        black_box(buf)
    });
    assert_eq!(v[0], 42);
    assert!(
        allocs >= 1,
        "counting allocator must detect heap allocations (preventing a vacuous zero-alloc gate)"
    );
}

#[test]
fn real_stage_ui_surfaces_audit_clean_with_zero_allocations() {
    let surfaces = sample_surfaces();
    let cfg = AuditConfig::strict();
    let mut warnings = Vec::with_capacity(8);

    for (name, dl) in &surfaces {
        assert!(
            !dl.rects.is_empty(),
            "surface '{name}' emitted 0 rects (vacuous audit guard)"
        );
        let total_texts = dl.texts.len() + dl.clips.iter().map(|c| c.texts.len()).sum::<usize>();
        assert!(
            total_texts > 0,
            "surface '{name}' emitted 0 text runs (vacuous audit guard)"
        );
        warnings.clear();
        assert_zero_allocs(name, || {
            audit_draw_list(dl, &cfg, &mut warnings);
            black_box(dl.hit_test(40.0, 14.0));
        });
        assert!(
            warnings.is_empty(),
            "surface '{name}' emitted strict audit warnings: {warnings:?}"
        );
    }
}

#[test]
fn color_science_motion_scroll_and_display_width_are_strictly_zero_alloc() {
    let a = THEME_PRESETS[0].terminal_fg;
    let b = THEME_PRESETS[3].terminal_cursor;
    let ca = Color(a);
    let cb = Color(b);

    assert_zero_allocs("color_science_hot_path", || {
        for i in 0..32 {
            let t = i as f32 / 31.0;
            let mixed = black_box(ca).mix_oklab(black_box(cb), t);
            let adj = mixed.adjust_oklab(0.05, 1.1, 15.0);
            let p3 = adj.to_display_p3_linear();
            let rec2020 = convert_space(p3, ColorSpace::LinearDisplayP3, ColorSpace::LinearRec2020);
            let _ = black_box(Transfer::Pq.encode_rgb(rec2020));
            let _ = black_box(
                Primaries::Rec2020
                    .conversion(Primaries::Srgb)
                    .apply(rec2020),
            );
            let _ = black_box(white_balance(5600.0, 0.1).apply(LinearRgb::new(0.4, 0.5, 0.6)));
            let _ = black_box(adj.contrast_ratio(ca));
        }
    });

    let reach = Knot::new(0.0, 0.0, 1.0)
        .start()
        .through(&[Knot::new(100.0, 50.0, 2.0), Knot::new(200.0, 0.0, 1.0)])
        .expect("reach");
    let pulse = Pulse::between(reach.first(), 0.0, reach.last(), 1.0).expect("pulse");

    assert_zero_allocs("glyph_motion_hot_path", || {
        let seg = segment(POP.enter, 0.0, 10.0, 400.0);
        for i in 0..64 {
            let t = i as f32 / 60.0;
            let _ = black_box(pose(seg, t));
            let _ = black_box(sample(GLIDE.enter, t * 100.0, 50.0, 400.0, 1.0 / 240.0));
            let _ = black_box(retarget_at(GLIDE.exit, seg, t, 0.0));
            let _ = black_box(ease_eval(Ease::snap(), t.min(1.0)));
            let _ = black_box(ease_eval(Ease::whip(), t.min(1.0)));
            let dist = pulse.at(f64::from(t));
            let _ = black_box(reach.at(dist));
        }
    });

    let mut scroll = ScrollState::default();
    scroll.set_bounds(1200.0, 300.0);
    scroll.on_line_delta(3.0, std::time::Instant::now());
    assert_zero_allocs("scroll_and_display_width_hot_path", || {
        for _ in 0..60 {
            let _ = black_box(scroll.step(1.0 / 60.0));
            let _ = black_box(ScrollbarGeom::compute(
                0.0,
                300.0,
                1200.0,
                scroll.offset_px(),
                ScrollbarMetrics {
                    pad_y: 4.0,
                    min_track_h: 8.0,
                    min_thumb_h: 20.0,
                },
            ));
        }
        let _ = black_box(display_width("hello 漢字 👨‍👩‍👧‍👦 👍🏽 stage"));
    });
}
