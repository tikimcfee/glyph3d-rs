use crate::layout::{find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, Walk};

use super::{is_exact_64, DirtyFlags, NodeId, UiSlab};

fn assert_rect_bits_eq(actual: [f32; 4], expected: [f32; 4], label: &str) {
    for (i, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            a.to_bits(),
            e.to_bits(),
            "{label} rect[{i}]: actual={actual:?} expected={expected:?}"
        );
    }
}

fn assert_parity(tree: &LayoutNode, avail: (f32, f32)) -> (UiSlab, NodeId) {
    let expected = solve_layout(tree, avail);
    let (mut slab, root) = UiSlab::from_layout_node(tree);
    let stats = slab.solve(root, avail);
    assert_eq!(stats.measured_nodes, expected.len());
    assert_eq!(stats.placed_nodes, expected.len());

    let actual = slab.solved_rects(root);
    assert_eq!(actual.len(), expected.len(), "node count mismatch");
    for (a, e) in actual.iter().zip(expected.iter()) {
        assert_eq!(a.id, e.id, "pre-order id mismatch");
        assert_rect_bits_eq(a.rect, e.rect, &e.id);
    }
    (slab, root)
}

#[test]
fn parity_across_row_column_overlay_sizing_constraints_and_degenerate_inputs() {
    let row_fill = LayoutNode::new("root")
        .with_flow(Flow::Row)
        .with_align(Align::Stretch)
        .with_padding(Edges::xy(10.0, 4.0))
        .with_gap(10.0)
        .with_walk(Walk::fixed(400.0, 40.0))
        .with_children(vec![
            LayoutNode::new("fixed").with_walk(Walk {
                width: Size::Fixed(60.0),
                height: Size::Fill { weight: 1.0 },
                ..Walk::default()
            }),
            LayoutNode::new("fill1").with_walk(Walk {
                width: Size::Fill { weight: 1.0 },
                height: Size::Fill { weight: 1.0 },
                max_width: Some(60.0),
                ..Walk::default()
            }),
            LayoutNode::new("fill3").with_walk(Walk {
                width: Size::Fill { weight: 3.0 },
                height: Size::Fill { weight: 1.0 },
                min_width: 80.0,
                ..Walk::default()
            }),
        ]);
    assert_parity(&row_fill, (400.0, 40.0));

    for align in [Align::Start, Align::Center, Align::End, Align::Stretch] {
        let col = LayoutNode::new("col")
            .with_flow(Flow::Column)
            .with_align(align)
            .with_padding(Edges {
                top: 8.0,
                right: 12.0,
                bottom: 6.0,
                left: 10.0,
            })
            .with_gap(5.0)
            .with_walk(Walk::fixed(240.0, 160.0))
            .with_children(vec![
                LayoutNode::new("fit_child")
                    .with_intrinsic(80.0, 22.0)
                    .with_walk(Walk {
                        width: Size::Fit,
                        height: Size::Fit,
                        margin: Edges::xy(4.0, 2.0),
                        ..Walk::default()
                    }),
                LayoutNode::new("rel_child").with_walk(Walk {
                    width: Size::Rel(0.5),
                    height: Size::Rel(0.25),
                    ..Walk::default()
                }),
                LayoutNode::new("fill_child").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 2.0 },
                    min_height: 30.0,
                    ..Walk::default()
                }),
            ]);
        assert_parity(&col, (240.0, 160.0));

        let overlay = LayoutNode::new("overlay")
            .with_flow(Flow::Overlay)
            .with_align(align)
            .with_padding(Edges::all(10.0))
            .with_walk(Walk::fixed(220.0, 120.0))
            .with_children(vec![
                LayoutNode::new("bg").with_walk(Walk::fill()),
                LayoutNode::new("modal")
                    .with_intrinsic(90.0, 36.0)
                    .with_walk(Walk {
                        width: Size::Fit,
                        height: Size::Fixed(40.0),
                        margin: Edges::xy(3.0, 5.0),
                        ..Walk::default()
                    }),
            ]);
        assert_parity(&overlay, (220.0, 120.0));
    }

    let fit_tree = LayoutNode::new("fit_root")
        .with_flow(Flow::Row)
        .with_padding(Edges::xy(12.0, 6.0))
        .with_gap(8.0)
        .with_walk(Walk::fit())
        .with_children(vec![
            LayoutNode::new("a")
                .with_intrinsic(40.0, 20.0)
                .with_walk(Walk {
                    width: Size::Fit,
                    height: Size::Fit,
                    margin: Edges::xy(2.0, 3.0),
                    ..Walk::default()
                }),
            LayoutNode::new("b").with_walk(Walk::fixed(50.0, 30.0)),
        ]);
    assert_parity(&fit_tree, (500.0, 500.0));

    // Degenerate inputs produce exact bit parity with `solve_layout`.
    for avail in [
        (0.0, 0.0),
        (-20.0, -10.0),
        (f32::NAN, f32::INFINITY),
        (4.0, 4.0),
    ] {
        assert_parity(&row_fill, avail);
    }

    // Sub-epsilon fill violations & f32::MAX overflow weights.
    let overflow_root = LayoutNode::new("overflow")
        .with_flow(Flow::Row)
        .with_walk(Walk::fill())
        .with_children(vec![
            LayoutNode::new("a").with_walk(Walk {
                width: Size::Fill { weight: f32::MAX },
                height: Size::Fixed(10.0),
                min_width: 5.0,
                ..Walk::default()
            }),
            LayoutNode::new("b").with_walk(Walk {
                width: Size::Fill { weight: f32::MAX },
                height: Size::Fixed(10.0),
                min_width: 5.0,
                ..Walk::default()
            }),
        ]);
    assert_parity(&overflow_root, (100.0, 10.0));
}

#[test]
fn generational_handles_prevent_stale_access_and_recycle_slots() {
    let mut slab = UiSlab::with_capacity(8);
    let root = slab.spawn("root", Walk::fixed(200.0, 100.0));
    let a = slab.spawn("a", Walk::fixed(50.0, 20.0));
    let b = slab.spawn("b", Walk::fixed(50.0, 20.0));
    assert!(slab.add_child(root, a));
    assert!(slab.add_child(root, b));
    assert!(!slab.add_child(a, root), "cycle must be rejected");
    assert!(!slab.add_child(a, a), "self-cycle must be rejected");
    assert_eq!(slab.len(), 3);
    assert_eq!(slab.slot_count(), 3);

    // Remove `a` and verify stale handle is rejected everywhere.
    assert!(slab.remove(a));
    assert!(!slab.is_alive(a));
    assert_eq!(slab.rect(a), None);
    assert_eq!(slab.name(a), None);
    assert!(!slab.set_intrinsic(a, 10.0, 10.0));
    assert!(!slab.add_child(root, a));
    assert_eq!(slab.len(), 2);
    assert_eq!(slab.child_count(root), 1);

    // Next spawn reuses `a`'s slot index with a bumped generation.
    let c = slab.spawn("c", Walk::fixed(60.0, 20.0));
    assert_eq!(c.index(), a.index());
    assert_ne!(c.generation(), a.generation());
    assert_eq!(slab.slot_count(), 3);
    assert!(slab.is_alive(c));
    assert!(!slab.is_alive(a));

    // Clearing invalidates all handles by advancing every live slot's persistent generation.
    slab.clear();
    assert!(slab.is_empty());
    assert_eq!(slab.slot_count(), 0);
    assert!(!slab.is_alive(root));
    assert!(!slab.is_alive(b));
    assert!(!slab.is_alive(c));
    let fresh = slab.spawn("fresh", Walk::fixed(10.0, 10.0));
    assert_eq!(fresh.index(), root.index());
    assert_ne!(fresh.generation(), root.generation());
}

#[test]
fn clear_invalidates_recycled_slot_handles_without_aliasing() {
    let mut slab = UiSlab::with_capacity(8);

    // Exact regression probe: recycle slot 0 before `clear()`, then re-spawn at slot 0.
    let a = slab.spawn("a", Walk::fixed(10.0, 10.0));
    assert!(slab.remove(a));
    let b = slab.spawn("b", Walk::fixed(20.0, 20.0));
    assert_eq!(b.index(), a.index());
    assert_ne!(b, a);

    slab.clear();
    assert!(!slab.is_alive(a));
    assert!(!slab.is_alive(b));
    assert_eq!(slab.name(b), None);

    let c = slab.spawn("c", Walk::fixed(30.0, 30.0));
    assert_eq!(c.index(), b.index());
    assert_ne!(b, c);
    assert!(!slab.is_alive(a));
    assert!(!slab.is_alive(b));
    assert_eq!(slab.name(b), None);
    assert_eq!(slab.name(c), Some("c"));

    // Multiple recycles + repeated clears + partial re-population must never alias prior handles.
    let mut seen = vec![a, b, c];
    for i in 0..8 {
        let x = slab.spawn("x", Walk::fixed(10.0, 10.0));
        assert!(!seen.contains(&x), "iteration {i}: stale handle aliased");
        seen.push(x);
        assert!(slab.remove(x));
    }
    let survivor = slab.spawn("survivor", Walk::fixed(12.0, 12.0));
    assert!(!seen.contains(&survivor));
    seen.push(survivor);

    slab.clear();
    slab.clear(); // idempotent double-clear must keep generations non-zero and valid
    let post = slab.spawn("post", Walk::fixed(14.0, 14.0));
    let post2 = slab.spawn("post2", Walk::fixed(16.0, 16.0));
    assert!(!seen.contains(&post));
    assert!(!seen.contains(&post2));
    for old in &seen {
        assert!(!slab.is_alive(*old));
        assert_eq!(slab.name(*old), None);
    }
    assert_eq!(slab.name(post), Some("post"));
    assert_eq!(slab.name(post2), Some("post2"));
}

#[test]
fn sync_rev_does_not_alias_with_internal_structural_rev_bumps() {
    let mut slab = UiSlab::with_capacity(16);
    let root = slab.spawn_node(
        "root",
        Walk::fixed(400.0, 200.0),
        Flow::Row,
        Align::Stretch,
        Edges::all(4.0),
        4.0,
        (0.0, 0.0),
    );
    let col = slab.spawn("col", Walk::fixed(180.0, 192.0));
    let row = slab.spawn("row", Walk::fill());
    slab.add_child(root, col);
    slab.add_child(root, row);

    let mut col_builds = 0usize;
    assert!(slab.sync_col_rev(
        col,
        5,
        Walk::fixed(180.0, 192.0),
        Align::Start,
        Edges::default(),
        4.0,
        |s, p| {
            col_builds += 1;
            let c = s.spawn("v5", Walk::fixed(80.0, 20.0));
            s.add_child(p, c);
        },
    ));
    assert_eq!(col_builds, 1);

    // Internal mutator bumps `col_rev` from 5 -> 6, which must NEVER alias caller's next `rev = 6`.
    assert!(slab.set_intrinsic(col, 0.0, 9.0));
    assert!(slab.sync_col_rev(
        col,
        6,
        Walk::fixed(180.0, 192.0),
        Align::Start,
        Edges::default(),
        4.0,
        |s, p| {
            col_builds += 1;
            let c = s.spawn("v6", Walk::fixed(80.0, 24.0));
            s.add_child(p, c);
        },
    ));
    assert_eq!(col_builds, 2);
    assert!(slab.find_by_name("v6").is_some());
    assert!(slab.find_by_name("v5").is_none());

    // Same probe on `sync_row_rev` with horizontal `set_intrinsic` bump.
    let mut row_builds = 0usize;
    assert!(slab.sync_row_rev(
        row,
        5,
        Walk::fill(),
        Align::Center,
        Edges::default(),
        4.0,
        |s, p| {
            row_builds += 1;
            let c = s.spawn("r5", Walk::fixed(40.0, 20.0));
            s.add_child(p, c);
        },
    ));
    assert!(slab.set_intrinsic(row, 9.0, 0.0));
    assert!(slab.sync_row_rev(
        row,
        6,
        Walk::fill(),
        Align::Center,
        Edges::default(),
        4.0,
        |s, p| {
            row_builds += 1;
            let c = s.spawn("r6", Walk::fixed(50.0, 20.0));
            s.add_child(p, c);
        },
    ));
    assert_eq!(row_builds, 2);
    assert!(slab.find_by_name("r6").is_some());

    // External child-list mutation also invalidates a subsequent same-rev sync cleanly.
    let rogue = slab.spawn("rogue", Walk::fixed(10.0, 10.0));
    assert!(slab.add_child(col, rogue));
    assert!(slab.sync_col_rev(
        col,
        6,
        Walk::fixed(180.0, 192.0),
        Align::Start,
        Edges::default(),
        4.0,
        |s, p| {
            col_builds += 1;
            let c = s.spawn("v6_rebuilt", Walk::fixed(80.0, 24.0));
            s.add_child(p, c);
        },
    ));
    assert_eq!(col_builds, 3);
    assert!(slab.find_by_name("rogue").is_none());
    assert!(slab.find_by_name("v6_rebuilt").is_some());
}

#[test]
fn dirty_leaf_update_skips_untouched_sibling_subtree_with_bit_exact_parity() {
    let mut slab = UiSlab::with_capacity(64);
    let root = slab.spawn_node(
        "root",
        Walk::fixed(600.0, 400.0),
        Flow::Row,
        Align::Stretch,
        Edges::all(8.0),
        8.0,
        (0.0, 0.0),
    );
    let left = slab.spawn_node(
        "left",
        Walk::fixed(240.0, 384.0),
        Flow::Column,
        Align::Stretch,
        Edges::all(4.0),
        4.0,
        (0.0, 0.0),
    );
    let right = slab.spawn_node(
        "right",
        Walk::fill(),
        Flow::Column,
        Align::Start,
        Edges::all(4.0),
        4.0,
        (0.0, 0.0),
    );
    slab.add_child(root, left);
    slab.add_child(root, right);

    // Populate 20 leaves under `left` and 20 leaves under `right`.
    for i in 0..20 {
        let l = slab.spawn_node(
            "l",
            Walk::fit(),
            Flow::Row,
            Align::Start,
            Edges::default(),
            0.0,
            (80.0 + i as f32, 14.0),
        );
        slab.add_child(left, l);
    }
    let mut right_leaves = Vec::new();
    for i in 0..20 {
        let r = slab.spawn_node(
            "r",
            Walk::fit(),
            Flow::Row,
            Align::Start,
            Edges::default(),
            0.0,
            (60.0 + i as f32, 14.0),
        );
        slab.add_child(right, r);
        right_leaves.push(r);
    }

    let total_nodes = slab.len();
    assert_eq!(total_nodes, 43);

    // Cold solve visits all 43 nodes.
    let s0 = slab.solve(root, (600.0, 400.0));
    assert_eq!(s0.measured_nodes, 43);
    assert_eq!(s0.placed_nodes, 43);
    assert_eq!(s0.measure_memo_hits, 0);
    assert_eq!(s0.place_memo_hits, 0);

    // Unchanged warm solve skips the entire tree in O(1).
    let s1 = slab.solve(root, (600.0, 400.0));
    assert_eq!(s1.measured_nodes, 0);
    assert_eq!(s1.placed_nodes, 0);
    assert_eq!(s1.measure_memo_hits, 1);
    assert_eq!(s1.place_memo_hits, 1);

    // Mutate only the LAST leaf in `right` (so earlier siblings in `right` don't even shift!).
    let last_leaf = *right_leaves.last().unwrap();
    assert!(slab.set_intrinsic(last_leaf, 140.0, 22.0));
    assert_eq!(slab.dirty_flags(left), Some(DirtyFlags::NONE));
    assert!(slab
        .dirty_flags(root)
        .unwrap()
        .contains(DirtyFlags::SUBTREE));

    let s2 = slab.solve(root, (600.0, 400.0));
    // Pass 1 visits ONLY `root`, `right`, and `last_leaf` (3 nodes out of 43!).
    assert_eq!(s2.measured_nodes, 3);
    // Pass 1 skipped `left` + 19 clean leaves in `right` = 20 memo hits!
    assert_eq!(s2.measure_memo_hits, 20);
    // Pass 2 visits ONLY `root`, `right`, and `last_leaf` (3 nodes out of 43!).
    assert_eq!(s2.placed_nodes, 3);
    // Pass 2 skipped `left` + 19 clean siblings in `right` = 20 memo hits!
    assert_eq!(s2.place_memo_hits, 20);

    // Verify incremental rects match a fresh full re-solve bit-for-bit.
    let inc_rects: Vec<_> = slab.solved_rects(root);
    let s_full = slab.solve_full(root, (600.0, 400.0));
    assert_eq!(s_full.measured_nodes, 43);
    assert_eq!(s_full.placed_nodes, 43);
    let full_rects = slab.solved_rects(root);
    assert_eq!(inc_rects, full_rects);

    // Changing only `align` on `right` skips Pass 1 completely (`measured_nodes == 0`).
    assert!(slab.set_align(right, Align::Center));
    let s3 = slab.solve(root, (600.0, 400.0));
    assert_eq!(s3.measured_nodes, 0);
    assert_eq!(s3.measure_memo_hits, 1);
    assert!(s3.place_memo_hits >= 1); // `left` skipped in Pass 2!
    let after_align = slab.solved_rects(root);
    slab.solve_full(root, (600.0, 400.0));
    assert_eq!(after_align, slab.solved_rects(root));
}

#[test]
fn exact_64_translation_shift_reuses_clean_sibling_subtree_with_bit_exact_parity() {
    assert!(is_exact_64(0.0));
    assert!(is_exact_64(12.25));
    assert!(is_exact_64(-131_072.0));
    assert!(!is_exact_64(1.0 / 3.0));
    assert!(!is_exact_64(f32::NAN));
    assert!(!is_exact_64(200_000.0));

    let mut slab = UiSlab::with_capacity(32);
    let root = slab.spawn_node(
        "root",
        Walk::fixed(400.0, 300.0),
        Flow::Column,
        Align::Stretch,
        Edges::all(8.0),
        4.0,
        (0.0, 0.0),
    );
    let header = slab.spawn_node(
        "header",
        Walk::fit(),
        Flow::Row,
        Align::Start,
        Edges::default(),
        0.0,
        (384.0, 24.0),
    );
    let body = slab.spawn_node(
        "body",
        Walk::fixed(384.0, 120.0),
        Flow::Column,
        Align::Start,
        Edges::all(6.0),
        4.0,
        (0.0, 0.0),
    );
    slab.add_child(root, header);
    slab.add_child(root, body);
    for _ in 0..8 {
        let row = slab.spawn("row", Walk::fixed(200.0, 10.0));
        slab.add_child(body, row);
    }

    slab.solve(root, (400.0, 300.0));
    let before_body = slab.rect(body).unwrap();

    // Grow `header` by exact +12.5 px -> `body` keeps size (384, 120) and translates by dy = +12.5.
    slab.set_intrinsic(header, 384.0, 36.5);
    let stats = slab.solve(root, (400.0, 300.0));
    assert_eq!(stats.place_memo_shifts, 1);
    assert_eq!(stats.placed_nodes, 2); // only `root` and `header`, NOT `body` or its 8 rows!
    let after_body = slab.rect(body).unwrap();
    assert_rect_bits_eq(
        after_body,
        [
            before_body[0],
            before_body[1] + 12.5,
            before_body[2],
            before_body[3],
        ],
        "shifted body",
    );

    let shifted_rects = slab.solved_rects(root);
    slab.solve_full(root, (400.0, 300.0));
    assert_eq!(shifted_rects, slab.solved_rects(root));

    // Non-dyadic shift (1/3 px) falls back cleanly to full placement for bit-exact parity.
    slab.set_intrinsic(header, 384.0, 36.5 + 1.0 / 3.0);
    let stats_non_exact = slab.solve(root, (400.0, 300.0));
    assert_eq!(stats_non_exact.place_memo_shifts, 0);
    let non_exact_rects = slab.solved_rects(root);
    slab.solve_full(root, (400.0, 300.0));
    assert_eq!(non_exact_rects, slab.solved_rects(root));
}

#[test]
fn col_rev_and_row_rev_memoize_containers_and_skip_unchanged_rebuilds() {
    let mut slab = UiSlab::with_capacity(32);
    let root = slab.spawn_node(
        "root",
        Walk::fixed(500.0, 200.0),
        Flow::Row,
        Align::Stretch,
        Edges::all(8.0),
        8.0,
        (0.0, 0.0),
    );
    let left_col = slab.spawn("left_col", Walk::fixed(200.0, 184.0));
    let right_row = slab.spawn("right_row", Walk::fill());
    slab.add_child(root, left_col);
    slab.add_child(root, right_row);

    let mut left_builds = 0usize;
    let mut right_builds = 0usize;

    // Frame 0: both miss and populate children.
    let rebuilt_l = slab.sync_col_rev(
        left_col,
        1,
        Walk::fixed(200.0, 184.0),
        Align::Stretch,
        Edges::all(4.0),
        4.0,
        |s, parent| {
            left_builds += 1;
            for _ in 0..3 {
                let c = s.spawn("item", Walk::fixed(100.0, 20.0));
                s.add_child(parent, c);
            }
        },
    );
    let rebuilt_r = slab.sync_row_rev(
        right_row,
        10,
        Walk::fill(),
        Align::Center,
        Edges::all(4.0),
        6.0,
        |s, parent| {
            right_builds += 1;
            for _ in 0..2 {
                let c = s.spawn("chip", Walk::fixed(60.0, 24.0));
                s.add_child(parent, c);
            }
        },
    );
    assert!(rebuilt_l);
    assert!(rebuilt_r);
    assert_eq!((left_builds, right_builds), (1, 1));
    slab.solve(root, (500.0, 200.0));
    let slots_after_frame0 = slab.slot_count();

    // Frame 1: same revs -> both hit! Neither closure runs, solve visits 0 nodes.
    assert!(!slab.sync_col_rev(
        left_col,
        1,
        Walk::fixed(200.0, 184.0),
        Align::Stretch,
        Edges::all(4.0),
        4.0,
        |_, _| {
            left_builds += 1;
        },
    ));
    assert!(!slab.sync_row_rev(
        right_row,
        10,
        Walk::fill(),
        Align::Center,
        Edges::all(4.0),
        6.0,
        |_, _| {
            right_builds += 1;
        },
    ));
    assert_eq!((left_builds, right_builds), (1, 1));
    let s1 = slab.solve(root, (500.0, 200.0));
    assert_eq!((s1.measured_nodes, s1.placed_nodes), (0, 0));

    // Frame 2: bump only `left_col` rev 1 -> 2; `right_row` still hits and is skipped in solve!
    assert!(slab.sync_col_rev(
        left_col,
        2,
        Walk::fixed(200.0, 184.0),
        Align::Stretch,
        Edges::all(4.0),
        4.0,
        |s, parent| {
            left_builds += 1;
            for _ in 0..3 {
                let c = s.spawn("item2", Walk::fixed(120.0, 24.0));
                s.add_child(parent, c);
            }
        },
    ));
    assert!(!slab.sync_row_rev(
        right_row,
        10,
        Walk::fill(),
        Align::Center,
        Edges::all(4.0),
        6.0,
        |_, _| {
            right_builds += 1;
        },
    ));
    assert_eq!((left_builds, right_builds), (2, 1));
    assert_eq!(
        slab.slot_count(),
        slots_after_frame0,
        "rebuilding equal child count must recycle slots densely"
    );

    let s2 = slab.solve(root, (500.0, 200.0));
    assert_eq!(s2.measure_memo_hits, 1); // `right_row` skipped!
    assert_eq!(s2.place_memo_hits, 1); // `right_row` skipped!
    assert_eq!(s2.measured_nodes, 5); // `root` + `left_col` + 3 children
    assert_eq!(s2.placed_nodes, 5);
}

#[test]
fn nested_fit_rel_inside_clamped_fill_invalidates_cleanly_on_avail_change() {
    let tree = LayoutNode::new("root")
        .with_flow(Flow::Row)
        .with_walk(Walk::fill())
        .with_children(vec![LayoutNode::new("clamped_fill")
            .with_flow(Flow::Row)
            .with_walk(Walk {
                width: Size::Fill { weight: 1.0 },
                height: Size::Fixed(100.0),
                max_width: Some(300.0),
                ..Walk::default()
            })
            .with_children(vec![LayoutNode::new("fit_wrap")
                .with_flow(Flow::Row)
                .with_walk(Walk::fit())
                .with_children(vec![LayoutNode::new("rel_leaf").with_walk(
                    Walk {
                        width: Size::Rel(0.5),
                        height: Size::Fixed(20.0),
                        ..Walk::default()
                    },
                )])])]);

    let (mut slab, root) = UiSlab::from_layout_node(&tree);
    slab.solve(root, (400.0, 200.0));
    assert_eq!(slab.solved_rects(root), solve_layout(&tree, (400.0, 200.0)));

    // Change available width 400 -> 500: `clamped_fill` keeps final rect width 300,
    // while `fit_wrap`'s Pass-1 Fit width changes from 200 to 250!
    slab.solve(root, (500.0, 200.0));
    let expected = solve_layout(&tree, (500.0, 200.0));
    let actual = slab.solved_rects(root);
    assert_eq!(
        find_rect(&actual, "fit_wrap"),
        find_rect(&expected, "fit_wrap")
    );
    assert_eq!(actual, expected);
}

#[test]
fn fit_text_into_and_in_place_match_fit_text_across_unicode_and_ellipsis_cases() {
    use crate::draw::{fit_text, fit_text_in_place, fit_text_into};

    let px = 10.0;
    let aspect = 0.5;
    let samples = [
        "",
        "a",
        "abcdef",
        "ab cdef",
        "ab  cdef",
        "   spaces   ",
        "ab…",
        "ab… ",
        "ab …",
        "漢字漢字",
        "a👨‍👩‍👧b👨‍👩‍👧",
        "e\u{0301}e\u{0301}e\u{0301}",
        "↩ main-workspace",
    ];
    let mut scratch = String::with_capacity(64);
    for text in samples {
        for cols in [0.0_f32, 0.5, 1.0, 2.0, 3.0, 4.0, 5.0, 5.9, 6.0, 12.0, 40.0] {
            let max_w = cols * 5.0;
            let expected = fit_text(text, max_w, px, aspect);
            fit_text_into(text, max_w, px, aspect, &mut scratch);
            assert_eq!(
                scratch,
                expected.as_ref(),
                "fit_text_into mismatch for text={text:?} cols={cols}"
            );

            scratch.clear();
            scratch.push_str(text);
            fit_text_in_place(&mut scratch, max_w, px, aspect);
            assert_eq!(
                scratch,
                expected.as_ref(),
                "fit_text_in_place mismatch for text={text:?} cols={cols}"
            );
        }
    }
}
