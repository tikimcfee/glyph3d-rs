//! Counting-allocator integration tests verifying zero heap allocations on:
//! - warm full `UiSlab::solve_full`
//! - warm incremental dirty-leaf memoized `UiSlab::solve` (with visit/skip counters)
//! - warm exact-1/64-px translation shift reuse and `col_rev`/`row_rev` memo hits
//! - warm reusable `UiDrawList` (`reset_for_reuse`, `reuse_writer`, clips/rects/texts/hitboxes/shadows)
//! - warm `build_perf_hud_into`, `build_minimap_into`, and `build_title_bar_into`
//! - full layout parity between `UiSlab` and `glyph_ui::layout::solve_layout`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

use glyph_ui::{
    audit_draw_list, build_minimap, build_minimap_into, build_perf_hud, build_perf_hud_into,
    build_title_bar, build_title_bar_into, solve_layout, Align, AuditConfig, Edges, Flow,
    LayoutNode, MinimapModel, MinimapWindow, MinimapWorkspace, PerfHudModel, Size, ThemeTokens,
    TitleBarModel, TitleBarZLayer, TitleBarZPopout, UiDrawList, UiRect, UiSlab, Walk,
};

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` with identical layout/pointer invariants
// while incrementing a thread-local counter on alloc/alloc_zeroed/realloc when counting is enabled.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded directly to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::alloc_zeroed`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    THREAD_ALLOCS.with(|n| n.set(0));
    COUNTING_ACTIVE.with(|a| a.set(true));
    let res = f();
    COUNTING_ACTIVE.with(|a| a.set(false));
    let count = THREAD_ALLOCS.with(Cell::get);
    (res, count)
}

fn assert_zero_allocs<R>(label: &str, f: impl FnOnce() -> R) -> R {
    let (res, count) = measure_allocs(f);
    assert_eq!(
        count, 0,
        "zero-alloc gate violated in '{label}': observed {count} heap allocation(s)"
    );
    res
}

fn build_rich_layout_tree() -> LayoutNode {
    LayoutNode::new("root")
        .with_flow(Flow::Row)
        .with_align(Align::Stretch)
        .with_padding(Edges::all(8.0))
        .with_gap(8.0)
        .with_walk(Walk::fixed(800.0, 600.0))
        .with_children(vec![
            LayoutNode::new("left")
                .with_flow(Flow::Column)
                .with_align(Align::Start)
                .with_padding(Edges::xy(6.0, 4.0))
                .with_gap(4.0)
                .with_walk(Walk::fixed(240.0, 584.0))
                .with_children(
                    (0..20)
                        .map(|i| {
                            LayoutNode::new(format!("l{i}"))
                                .with_intrinsic(120.0 + (i % 5) as f32 * 4.0, 18.0)
                                .with_walk(Walk {
                                    width: Size::Fit,
                                    height: Size::Fit,
                                    margin: Edges::xy(2.0, 1.0),
                                    ..Walk::default()
                                })
                        })
                        .collect(),
                ),
            LayoutNode::new("right")
                .with_flow(Flow::Column)
                .with_align(Align::Stretch)
                .with_padding(Edges::all(6.0))
                .with_gap(4.0)
                .with_walk(Walk::fill())
                .with_children(
                    (0..20)
                        .map(|i| {
                            LayoutNode::new(format!("r{i}"))
                                .with_intrinsic(80.0, 20.0)
                                .with_walk(Walk {
                                    width: if i % 4 == 0 {
                                        Size::Rel(0.75)
                                    } else {
                                        Size::Fill { weight: 1.0 }
                                    },
                                    height: if i == 19 {
                                        Size::Fit
                                    } else {
                                        Size::Fixed(20.0)
                                    },
                                    min_width: 40.0,
                                    max_width: Some(480.0),
                                    ..Walk::default()
                                })
                        })
                        .collect(),
                ),
        ])
}

#[test]
fn counterfactual_counting_allocator_observes_real_allocations() {
    let (v, allocs) = measure_allocs(|| {
        let mut buf: Vec<u8> = Vec::with_capacity(64);
        buf.push(7);
        black_box(buf)
    });
    assert_eq!(v[0], 7);
    assert!(allocs >= 1, "counting allocator must observe allocations");
}

#[test]
fn warm_slab_full_and_memoized_dirty_leaf_solve_are_strictly_zero_alloc() {
    let mut tree = build_rich_layout_tree();
    let (mut slab, root) = UiSlab::from_layout_node(&tree);
    let left_id = slab.find_by_name("left").expect("left");
    let leaf_id = slab.find_by_name("r19").expect("r19");
    let total_nodes = slab.len();
    assert_eq!(total_nodes, 43);

    // Cold warm-up solve (populates slab scratch buffers & caches).
    let cold_stats = slab.solve(root, (800.0, 600.0));
    assert_eq!(cold_stats.measured_nodes, total_nodes);
    assert_eq!(cold_stats.placed_nodes, total_nodes);
    assert_eq!(
        slab.solved_rects(root),
        solve_layout(&tree, (800.0, 600.0)),
        "cold solve parity"
    );

    // Confirm legacy `solve_layout` allocates heavily every frame.
    let (_, legacy_allocs) = measure_allocs(|| black_box(solve_layout(&tree, (800.0, 600.0))));
    assert!(
        legacy_allocs >= 20,
        "expected legacy solve_layout to allocate per frame, got {legacy_allocs}"
    );

    // 1. Warm full re-solve: 0 heap allocations while visiting all 43 nodes.
    let full_stats = assert_zero_allocs("UiSlab::solve_full(warm)", || {
        black_box(slab.solve_full(root, (800.0, 600.0)))
    });
    assert_eq!(full_stats.measured_nodes, total_nodes);
    assert_eq!(full_stats.placed_nodes, total_nodes);
    assert_eq!(
        slab.solved_rects(root),
        solve_layout(&tree, (800.0, 600.0)),
        "warm full parity"
    );

    // 2. Warm dirty-leaf incremental memoized solve: 0 heap allocations and untouched `left`
    //    subtree + clean siblings in `right` are NOT re-walked.
    let mut rects_scratch = Vec::with_capacity(total_nodes);
    let dirty_stats = assert_zero_allocs("UiSlab::solve(dirty_leaf)", || {
        assert!(slab.set_intrinsic(leaf_id, 140.0, 32.0));
        let stats = slab.solve(root, (800.0, 600.0));
        slab.write_rects_into(root, &mut rects_scratch);
        black_box(stats)
    });
    assert_eq!(
        dirty_stats.measured_nodes, 3,
        "only root -> right -> r19 should re-measure (got {dirty_stats:?})"
    );
    assert_eq!(
        dirty_stats.placed_nodes, 3,
        "only root -> right -> r19 should re-place (got {dirty_stats:?})"
    );
    assert!(
        dirty_stats.measure_memo_hits >= 20,
        "untouched left subtree + 19 clean right siblings must be skipped in Pass 1"
    );
    assert!(
        dirty_stats.place_memo_hits >= 20,
        "untouched left subtree + 19 clean right siblings must be skipped in Pass 2"
    );
    assert_eq!(rects_scratch.len(), total_nodes);

    // Verify exact parity with a fresh `solve_layout` after applying the same leaf mutation.
    tree.children[1].children[19].intrinsic = (140.0, 32.0);
    assert_eq!(
        slab.solved_rects(root),
        solve_layout(&tree, (800.0, 600.0)),
        "dirty-leaf incremental parity"
    );

    // 3. Warm no-op solve: 0 allocs, 0 visits.
    let noop_stats = assert_zero_allocs("UiSlab::solve(noop)", || {
        black_box(slab.solve(root, (800.0, 600.0)))
    });
    assert_eq!(noop_stats.measured_nodes, 0);
    assert_eq!(noop_stats.placed_nodes, 0);
    assert_eq!(noop_stats.measure_memo_hits, 1);
    assert_eq!(noop_stats.place_memo_hits, 1);

    // 4. Exact 1/64-px translation shift when `left` grows horizontally by +16 px:
    //    Wait — make `right` fixed-width so shifting `left` translates `right` cleanly in place!
    let mut shift_slab = UiSlab::with_capacity(32);
    let s_root = shift_slab.spawn_node(
        "s_root",
        Walk::fixed(600.0, 300.0),
        Flow::Column,
        Align::Start,
        Edges::all(8.0),
        4.0,
        (0.0, 0.0),
    );
    let s_head = shift_slab.spawn_node(
        "s_head",
        Walk::fit(),
        Flow::Row,
        Align::Start,
        Edges::default(),
        0.0,
        (200.0, 24.0),
    );
    let s_body = shift_slab.spawn_node(
        "s_body",
        Walk::fixed(400.0, 120.0),
        Flow::Column,
        Align::Start,
        Edges::all(4.0),
        2.0,
        (0.0, 0.0),
    );
    shift_slab.add_child(s_root, s_head);
    shift_slab.add_child(s_root, s_body);
    for _ in 0..10 {
        let row = shift_slab.spawn("", Walk::fixed(200.0, 8.0));
        shift_slab.add_child(s_body, row);
    }
    shift_slab.solve(s_root, (600.0, 300.0));

    let shift_stats = assert_zero_allocs("UiSlab::solve(exact_shift)", || {
        shift_slab.set_intrinsic(s_head, 200.0, 40.0);
        black_box(shift_slab.solve(s_root, (600.0, 300.0)))
    });
    assert_eq!(shift_stats.place_memo_shifts, 1);
    assert_eq!(shift_stats.placed_nodes, 2);
    let shifted = shift_slab.solved_rects(s_root);
    shift_slab.solve_full(s_root, (600.0, 300.0));
    assert_eq!(shifted, shift_slab.solved_rects(s_root));

    // 5. Warm `col_rev` / `row_rev` memo hits: 0 heap allocations and 0 visits.
    let mut rev_slab = UiSlab::with_capacity(16);
    let r_root = rev_slab.spawn_node(
        "r_root",
        Walk::fixed(400.0, 200.0),
        Flow::Row,
        Align::Stretch,
        Edges::all(4.0),
        4.0,
        (0.0, 0.0),
    );
    let col_node = rev_slab.spawn("col", Walk::fixed(160.0, 192.0));
    let row_node = rev_slab.spawn("row", Walk::fill());
    rev_slab.add_child(r_root, col_node);
    rev_slab.add_child(r_root, row_node);
    rev_slab.sync_col_rev(
        col_node,
        1,
        Walk::fixed(160.0, 192.0),
        Align::Start,
        Edges::all(4.0),
        4.0,
        |s, p| {
            let a = s.spawn("", Walk::fixed(80.0, 20.0));
            s.add_child(p, a);
        },
    );
    rev_slab.sync_row_rev(
        row_node,
        1,
        Walk::fill(),
        Align::Center,
        Edges::all(4.0),
        4.0,
        |s, p| {
            let b = s.spawn("", Walk::fixed(60.0, 20.0));
            s.add_child(p, b);
        },
    );
    rev_slab.solve(r_root, (400.0, 200.0));

    assert_zero_allocs("UiSlab::sync_col_rev+row_rev(warm_hit)", || {
        assert!(!rev_slab.sync_col_rev(
            col_node,
            1,
            Walk::fixed(160.0, 192.0),
            Align::Start,
            Edges::all(4.0),
            4.0,
            |_, _| panic!("col_rev hit must not run builder"),
        ));
        assert!(!rev_slab.sync_row_rev(
            row_node,
            1,
            Walk::fill(),
            Align::Center,
            Edges::all(4.0),
            4.0,
            |_, _| panic!("row_rev hit must not run builder"),
        ));
        let st = rev_slab.solve(r_root, (400.0, 200.0));
        assert_eq!((st.measured_nodes, st.placed_nodes), (0, 0));
    });

    // Keep `left_id` exercised to verify untouched sibling still holds exact cached rect.
    assert!(slab.rect(left_id).is_some());

    // 6. Warm `clear()` + re-populate stays strictly zero-alloc and invalidates recycled handles.
    let mut clear_slab = UiSlab::with_capacity(8);
    let a = clear_slab.spawn("node_a", Walk::fixed(40.0, 20.0));
    assert!(clear_slab.remove(a));
    let b = clear_slab.spawn("node_b", Walk::fixed(40.0, 20.0));
    let d = clear_slab.spawn("node_d", Walk::fixed(60.0, 20.0));
    assert!(clear_slab.add_child(b, d));
    clear_slab.solve(b, (200.0, 100.0));

    let (c, e) = assert_zero_allocs("UiSlab::clear+repopulate(warm)", || {
        clear_slab.clear();
        let c = clear_slab.spawn("node_c", Walk::fixed(40.0, 20.0));
        let e = clear_slab.spawn("node_e", Walk::fixed(60.0, 20.0));
        clear_slab.add_child(c, e);
        black_box(clear_slab.solve(c, (200.0, 100.0)));
        (c, e)
    });
    assert_ne!(b, c);
    assert_ne!(d, e);
    assert!(!clear_slab.is_alive(b));
    assert_eq!(clear_slab.name(b), None);
    assert_eq!(clear_slab.name(c), Some("node_c"));
    assert_eq!(clear_slab.name(e), Some("node_e"));
}

#[test]
fn warm_reusable_draw_list_geometry_and_clips_are_strictly_zero_alloc() {
    let mut dl = UiDrawList::new(400.0, 300.0);

    let emit = |out: &mut UiDrawList, frame: u64| {
        let mut w = out.reuse_writer(400.0, 300.0);
        w.reserve(4, 4, 2);
        w.push_shadow(
            [10.0, 14.0, 380.0, 260.0],
            [0.0, 0.0, 0.0, 0.4],
            8.0,
            16.0,
            0.0,
        );
        w.push_rect(UiRect {
            rect: [10.0, 10.0, 380.0, 260.0],
            fill: [0.1, 0.1, 0.14, 1.0],
            border: [0.3, 0.3, 0.4, 1.0],
            border_width: 1.0,
            radius: 6.0,
            corners: 0,
            z: 0.1,
        });
        w.push_text_fmt(
            [20.0, 20.0],
            [1.0; 4],
            13.0,
            Some(360.0),
            0.2,
            format_args!("Frame #{frame}"),
        );
        w.push_hit_prefix_u64("item:", frame, [10.0, 10.0, 380.0, 28.0]);
        w.push_clip_with([16.0, 48.0, 368.0, 210.0], |cw| {
            cw.reserve(2, 2);
            cw.push_rect(UiRect {
                rect: [20.0, 52.0, 360.0, 24.0],
                fill: [0.16, 0.16, 0.22, 1.0],
                border: [0.0; 4],
                border_width: 0.0,
                radius: 4.0,
                corners: 0,
                z: 0.15,
            });
            cw.push_text_fmt(
                [28.0, 56.0],
                [0.9, 0.9, 0.95, 1.0],
                12.0,
                Some(340.0),
                0.25,
                format_args!("Clipped row {frame}"),
            );
        });
        w.finish();
    };

    // Frame 0: cold warm-up.
    emit(&mut dl, 1);
    assert_eq!(dl.rects.len(), 1);
    assert_eq!(dl.shadows.len(), 1);
    assert_eq!(dl.texts.len(), 1);
    assert_eq!(dl.hit_boxes.len(), 1);
    assert_eq!(dl.clips.len(), 1);
    assert_eq!(dl.clips[0].rects.len(), 1);
    assert_eq!(dl.clips[0].texts.len(), 1);

    // Frames 2..10: strictly 0 heap allocations even as formatted numbers change!
    for frame in 2..=10 {
        assert_zero_allocs("UiDrawList::reuse_writer(warm)", || {
            emit(&mut dl, frame);
        });
    }
    assert_eq!(dl.texts[0].text, "Frame #10");
    assert_eq!(dl.hit_boxes[0].id, "item:10");
    assert_eq!(dl.clips[0].texts[0].text, "Clipped row 10");

    // `reset_for_reuse` clears all vectors while retaining outer capacities with 0 allocations.
    let rect_cap = dl.rects.capacity();
    let shadow_cap = dl.shadows.capacity();
    assert_zero_allocs("UiDrawList::reset_for_reuse", || {
        dl.reset_for_reuse(640.0, 480.0);
        dl.rects.push(UiRect {
            rect: [0.0, 0.0, 100.0, 40.0],
            fill: [1.0; 4],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 2.0,
            corners: 0,
            z: 0.0,
        });
        dl.push_shadow([0.0, 2.0, 100.0, 40.0], [0.0, 0.0, 0.0, 0.5], 2.0, 8.0, 0.0);
    });
    assert!(dl.rects.capacity() >= rect_cap);
    assert!(dl.shadows.capacity() >= shadow_cap);
    assert_eq!(dl.size, (640.0, 480.0));
}

#[test]
fn warm_reusable_draw_list_truncates_shrinking_clips_and_clipped_texts_zero_alloc() {
    let mut dl = UiDrawList::new(640.0, 480.0);

    // Frame 0 (cold warm-up): 3 clip regions, each with 2 clipped rects and 3 clipped texts.
    {
        let mut w = dl.reuse_writer(640.0, 480.0);
        for clip_idx in 0..3usize {
            let y0 = 16.0 + clip_idx as f32 * 140.0;
            w.push_clip_with([16.0, y0, 608.0, 124.0], |cw| {
                cw.reserve(2, 3);
                for r in 0..2usize {
                    cw.push_rect(UiRect {
                        rect: [24.0, y0 + 8.0 + r as f32 * 40.0, 592.0, 32.0],
                        fill: [0.14, 0.14, 0.2, 1.0],
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: 4.0,
                        corners: 0,
                        z: 0.1,
                    });
                }
                for row in 0..3usize {
                    cw.push_text_fmt(
                        [32.0, y0 + 12.0 + row as f32 * 24.0],
                        [0.95, 0.95, 1.0, 1.0],
                        12.0,
                        Some(560.0),
                        0.2,
                        format_args!("Clip #{clip_idx} row #{row} (warm full frame)"),
                    );
                }
            });
        }
        w.finish();
    }
    assert_eq!(dl.clips.len(), 3);
    for clip in &dl.clips {
        assert_eq!(clip.rects.len(), 2);
        assert_eq!(clip.texts.len(), 3);
    }

    // Frame 1 (warm shrink): 1 clip region with 1 clipped rect and 1 clipped text -> 0 allocs.
    // Verifies both `UiDrawListWriter` clip-tail truncation and `UiClipWriter` text-tail truncation.
    assert_zero_allocs("UiDrawList::reuse_writer(shrink_3_clips_to_1)", || {
        let mut w = dl.reuse_writer(640.0, 480.0);
        w.push_clip_with([16.0, 16.0, 608.0, 80.0], |cw| {
            cw.push_rect(UiRect {
                rect: [24.0, 24.0, 592.0, 32.0],
                fill: [0.2, 0.2, 0.28, 1.0],
                border: [0.0; 4],
                border_width: 0.0,
                radius: 4.0,
                corners: 0,
                z: 0.1,
            });
            cw.push_text_fmt(
                [32.0, 28.0],
                [1.0; 4],
                12.0,
                Some(560.0),
                0.2,
                format_args!("Clip #0 row #0 (shrunk)"),
            );
        });
        w.finish();
    });
    assert_eq!(dl.clips.len(), 1, "surplus clip regions must be truncated");
    assert_eq!(dl.clips[0].rects.len(), 1);
    assert_eq!(
        dl.clips[0].texts.len(),
        1,
        "surplus clipped texts inside reused clip region must be truncated"
    );
    assert_eq!(dl.clips[0].texts[0].text, "Clip #0 row #0 (shrunk)");

    // Frame 2 (warm shrink to 0 clips): 0 allocs and empty clip list.
    assert_zero_allocs("UiDrawList::reuse_writer(shrink_1_clip_to_0)", || {
        let w = dl.reuse_writer(640.0, 480.0);
        w.finish();
    });
    assert!(dl.clips.is_empty(), "shrinking to 0 clips must clear clips");
}

#[test]
fn warm_chrome_builders_into_are_strictly_zero_alloc_and_match_build_outputs() {
    let theme = ThemeTokens::dark();
    let strict_cfg = AuditConfig::strict();
    let mut warnings = Vec::with_capacity(8);

    // 1. Perf HUD (`build_perf_hud_into`)
    let mut perf_model = PerfHudModel {
        fps: 120.0,
        frame_p50_ms: 4.20,
        frame_p95_ms: 6.10,
        frame_max_ms: 8.30,
        jank20: 1,
        wake_hz: 120.0,
        phase_ms: vec![
            ("layout".to_owned(), 0.40),
            ("compose".to_owned(), 1.10),
            ("present".to_owned(), 0.60),
        ],
        gpu_passes_ms: vec![("slug".to_owned(), 0.90), ("sdf".to_owned(), 0.30)],
        rss_mib: 128.0,
        vram_used_mib: Some(512.0),
        vram_budget_mib: Some(4096.0),
        window_count: 4,
        gpu_textures: 8,
        dmabuf_frames: 1200,
        shm_frames: 40,
        config_gen: 2,
        shader_gen: 1,
        notices: vec![("Shader reloaded".to_owned(), [0.2, 0.85, 0.5, 1.0])],
    };
    let mut perf_dl = UiDrawList::new(0.0, 0.0);
    build_perf_hud_into(&perf_model, (1280.0, 800.0), &theme, &mut perf_dl);
    assert_eq!(
        perf_dl,
        build_perf_hud(&perf_model, (1280.0, 800.0), &theme)
    );

    // Mutate telemetry counters across warm frames and verify literally 0 heap allocations.
    for tick in 1..=8 {
        perf_model.fps = 119.5 - tick as f64 * 0.25;
        perf_model.frame_p50_ms = 4.10 + tick as f64 * 0.05;
        perf_model.jank20 = tick;
        perf_model.dmabuf_frames = 1200 + tick * 17;
        perf_model.phase_ms[0].1 = 0.35 + tick as f64 * 0.03;
        assert_zero_allocs("build_perf_hud_into(warm)", || {
            build_perf_hud_into(&perf_model, (1280.0, 800.0), &theme, &mut perf_dl);
        });
    }
    assert_eq!(
        perf_dl,
        build_perf_hud(&perf_model, (1280.0, 800.0), &theme)
    );
    warnings.clear();
    audit_draw_list(&perf_dl, &strict_cfg, &mut warnings);
    assert!(warnings.is_empty(), "perf_hud warnings: {warnings:?}");

    // 2. Minimap (`build_minimap_into`)
    let mut minimap_model = MinimapModel {
        workspaces: vec![
            MinimapWorkspace {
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
                        floating: true,
                    },
                ],
            },
            MinimapWorkspace {
                workspace_id: 2,
                name: "code-review-workspace".to_owned(),
                active: false,
                view_offset: 100.0,
                view_width: 1280.0,
                view_height: 720.0,
                grid_row: 0,
                grid_col: 1,
                windows: vec![MinimapWindow {
                    window_id: 3,
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    focused: false,
                    urgent: true,
                    floating: false,
                }],
            },
        ],
        hovered_workspace: Some(2),
    };
    let mut mini_dl = UiDrawList::new(0.0, 0.0);
    build_minimap_into(&minimap_model, (320.0, 160.0), &theme, &mut mini_dl);
    assert_eq!(
        mini_dl,
        build_minimap(&minimap_model, (320.0, 160.0), &theme)
    );

    for tick in 1..=8 {
        minimap_model.workspaces[0].view_offset = tick as f32 * 16.0;
        minimap_model.hovered_workspace = if tick % 2 == 0 { Some(1) } else { Some(2) };
        minimap_model.workspaces[0].windows[0].window_id = 100 + tick;
        assert_zero_allocs("build_minimap_into(warm)", || {
            build_minimap_into(&minimap_model, (320.0, 160.0), &theme, &mut mini_dl);
        });
    }
    assert_eq!(
        mini_dl,
        build_minimap(&minimap_model, (320.0, 160.0), &theme)
    );
    warnings.clear();
    audit_draw_list(&mini_dl, &strict_cfg, &mut warnings);
    assert!(warnings.is_empty(), "minimap warnings: {warnings:?}");

    // 3. Title Bar (`build_title_bar_into`) — exercising app badge, tabs, Z-stack layers,
    //    popped-out home label, status badge, floating pin chip, and close button!
    let mut title_model = TitleBarModel {
        window_id: 7,
        title: "stage-shell — zsh — very long workspace title that truncates".to_owned(),
        app_id: "glyph.terminal".to_owned(),
        focused: true,
        urgent: false,
        tabs: vec![(7, "zsh".to_owned(), true), (8, "cargo".to_owned(), false)],
        status_badge: Some(("agent: RUN".to_owned(), [0.3, 0.85, 0.5, 1.0])),
        leading_inset: 0.0,
        floating: true,
        float_pinned: true,
        z_layers: vec![
            TitleBarZLayer {
                window_id: 7,
                label: "TERM".to_owned(),
                active: true,
                urgent: false,
            },
            TitleBarZLayer {
                window_id: 9,
                label: "CHAT".to_owned(),
                active: false,
                urgent: true,
            },
        ],
        z_chat_action: None,
        z_popout: TitleBarZPopout::PoppedOut {
            home_label: "main-stack".to_owned(),
        },
    };
    let mut title_dl = UiDrawList::new(0.0, 0.0);
    build_title_bar_into(&title_model, 720.0, &theme, &mut title_dl);
    assert_eq!(title_dl, build_title_bar(&title_model, 720.0, &theme));

    for tick in 1..=8 {
        title_model.window_id = 1000 + tick;
        title_model.focused = tick % 2 == 0;
        title_model.float_pinned = tick % 3 == 0;
        title_model.z_layers[0].active = tick % 2 == 0;
        title_model.z_layers[1].active = tick % 2 != 0;
        assert_zero_allocs("build_title_bar_into(warm)", || {
            build_title_bar_into(&title_model, 720.0, &theme, &mut title_dl);
        });
    }
    assert_eq!(title_dl, build_title_bar(&title_model, 720.0, &theme));
    warnings.clear();
    audit_draw_list(&title_dl, &strict_cfg, &mut warnings);
    assert!(warnings.is_empty(), "title_bar warnings: {warnings:?}");

    // 4. Verify `*_into` truncates surplus tail slots cleanly when shrinking (big -> tiny -> big)
    //    and matches `build_*` across `CanPopOut`, `z_chat_action`, and >16 Z-layer spill.
    build_perf_hud_into(&perf_model, (1280.0, 110.0), &theme, &mut perf_dl);
    assert_eq!(
        perf_dl,
        build_perf_hud(&perf_model, (1280.0, 110.0), &theme)
    );
    build_perf_hud_into(&perf_model, (20.0, 10.0), &theme, &mut perf_dl);
    assert_eq!(perf_dl, build_perf_hud(&perf_model, (20.0, 10.0), &theme));

    let empty_minimap = MinimapModel::default();
    build_minimap_into(&empty_minimap, (320.0, 160.0), &theme, &mut mini_dl);
    assert_eq!(
        mini_dl,
        build_minimap(&empty_minimap, (320.0, 160.0), &theme)
    );
    build_minimap_into(&minimap_model, (0.0, 0.0), &theme, &mut mini_dl);
    assert_eq!(mini_dl, build_minimap(&minimap_model, (0.0, 0.0), &theme));

    let chat_canpop_title = TitleBarModel {
        window_id: 55,
        title: "term-only".to_owned(),
        app_id: "term".to_owned(),
        focused: true,
        z_chat_action: Some("CHAT".to_owned()),
        z_popout: TitleBarZPopout::CanPopOut,
        ..TitleBarModel::default()
    };
    build_title_bar_into(&chat_canpop_title, 480.0, &theme, &mut title_dl);
    assert_eq!(title_dl, build_title_bar(&chat_canpop_title, 480.0, &theme));

    let many_z_title = TitleBarModel {
        window_id: 99,
        title: "overflow-z".to_owned(),
        z_layers: (0..20)
            .map(|i| TitleBarZLayer {
                window_id: 100 + i,
                label: format!("L{i}"),
                active: i == 0,
                urgent: false,
            })
            .collect(),
        ..TitleBarModel::default()
    };
    build_title_bar_into(&many_z_title, 2400.0, &theme, &mut title_dl);
    assert_eq!(title_dl, build_title_bar(&many_z_title, 2400.0, &theme));
}

#[test]
fn slab_parity_with_solve_layout_across_all_flows_sizes_and_resizes() {
    let tree = LayoutNode::new("page")
        .with_flow(Flow::Column)
        .with_align(Align::Stretch)
        .with_padding(Edges {
            top: 8.0,
            right: 12.0,
            bottom: 10.0,
            left: 6.0,
        })
        .with_gap(8.0)
        .with_walk(Walk::fill())
        .with_children(vec![
            LayoutNode::new("header")
                .with_flow(Flow::Row)
                .with_align(Align::Center)
                .with_padding(Edges::xy(6.0, 2.0))
                .with_gap(6.0)
                .with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fixed(32.0),
                    margin: Edges::xy(2.0, 1.0),
                    ..Walk::default()
                })
                .with_children(vec![
                    LayoutNode::new("logo").with_walk(Walk::fixed(24.0, 20.0)),
                    LayoutNode::new("title")
                        .with_intrinsic(120.0, 16.0)
                        .with_walk(Walk {
                            width: Size::Fill { weight: 2.0 },
                            height: Size::Fit,
                            min_width: 60.0,
                            max_width: Some(260.0),
                            ..Walk::default()
                        }),
                    LayoutNode::new("spacer").with_walk(Walk {
                        width: Size::Fill { weight: 1.0 },
                        height: Size::Fixed(10.0),
                        ..Walk::default()
                    }),
                    LayoutNode::new("badge")
                        .with_intrinsic(44.0, 18.0)
                        .with_walk(Walk {
                            width: Size::Fit,
                            height: Size::Fit,
                            margin: Edges::xy(3.0, 0.0),
                            ..Walk::default()
                        }),
                ]),
            LayoutNode::new("body")
                .with_flow(Flow::Overlay)
                .with_align(Align::Center)
                .with_padding(Edges::all(4.0))
                .with_walk(Walk::fill())
                .with_children(vec![
                    LayoutNode::new("canvas").with_walk(Walk::fill()),
                    LayoutNode::new("modal")
                        .with_flow(Flow::Column)
                        .with_align(Align::End)
                        .with_padding(Edges::all(8.0))
                        .with_gap(4.0)
                        .with_walk(Walk {
                            width: Size::Rel(0.5),
                            height: Size::Fit,
                            min_width: 140.0,
                            max_width: Some(360.0),
                            margin: Edges::all(6.0),
                            ..Walk::default()
                        })
                        .with_children(vec![
                            LayoutNode::new("modal_msg")
                                .with_intrinsic(180.0, 24.0)
                                .with_walk(Walk::fit()),
                            LayoutNode::new("modal_btn").with_walk(Walk::fixed(72.0, 28.0)),
                        ]),
                ]),
        ]);

    let (mut slab, root) = UiSlab::from_layout_node(&tree);
    for avail in [
        (320.0, 240.0),
        (640.0, 480.0),
        (1280.0, 720.0),
        (200.0, 160.0),
        (0.0, 0.0),
        (800.0, 600.0),
    ] {
        slab.solve(root, avail);
        let expected = solve_layout(&tree, avail);
        let actual = slab.solved_rects(root);
        assert_eq!(actual, expected, "parity mismatch at avail={avail:?}");
    }
}
