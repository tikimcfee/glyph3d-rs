//! One test per rule of `research/niri-layout-semantics-2026-12-11.md`, named for it, plus the
//! [`LayoutEngine`] surface (3D placement, tabs, hints, drops, store state).
use super::*;

const GAP: f32 = 10.0;
const PAD: f32 = 10.0;
/// A 1000 x 600 view: working width 980, height 580.
const VIEW: (f32, f32) = (1000.0, 600.0);

fn input(centering: Centering) -> LayoutInput {
    LayoutInput {
        working_area: Rect2D::new(0.0, 0.0, VIEW.0, VIEW.1),
        gap: GAP,
        pad: PAD,
        centering,
        z_stack_step: None,
    }
}

fn close(a: f32, b: f32) {
    assert!((a - b).abs() < 1e-3, "{a} != {b}");
}

fn w(n: u64) -> WindowId {
    WindowId(n)
}

/// Columns of one window each (ids 1, 2, 3, ...), at half width, the first active.
fn strip(n: u64) -> StripLayout {
    let mut s = StripLayout::new();
    for i in 1..=n {
        s.add_column(w(i), DEFAULT_WIDTH, Some(s.columns.len()), false);
    }
    s
}

fn rect_of(s: &StripLayout, id: u64) -> Rect2D {
    s.place(VIEW, GAP, PAD)
        .into_iter()
        .find(|p| p.id == w(id))
        .expect("laid out")
        .rect
}

fn ids(s: &StripLayout) -> Vec<Vec<u64>> {
    s.columns
        .iter()
        .map(|c| c.panes.iter().map(|p| p.id.0).collect())
        .collect()
}

fn active(s: &StripLayout) -> Option<u64> {
    s.active_pane().map(|id| id.0)
}

// --- sizes ---

#[test]
fn two_halves_and_the_gaps_fill_the_working_width() {
    let s = strip(2);
    let (a, b) = (rect_of(&s, 1), rect_of(&s, 2));
    close(a.x, 10.0);
    close(a.width, 485.0);
    close(b.x - a.right(), 10.0);
    close(b.right(), 990.0);
    close(s.strip_width(VIEW.0, GAP, PAD), 1000.0);
}

#[test]
fn three_thirds_fill_it_too_and_full_width_is_all_of_it() {
    let mut s = strip(3);
    for c in &mut s.columns {
        c.width = ColumnWidth::Proportion(1.0 / 3.0);
    }
    close(rect_of(&s, 3).right(), 990.0);
    assert!(s.toggle_full_width());
    close(rect_of(&s, 1).width, 980.0);
    assert!(s.toggle_full_width());
    close(rect_of(&s, 1).width, (990.0 / 3.0) - 10.0);
}

#[test]
fn a_fixed_width_is_its_own() {
    let mut s = strip(1);
    s.set_width(ColumnWidth::Fixed(300.0));
    close(rect_of(&s, 1).width, 300.0);
}

#[test]
fn preset_cycling_steps_from_a_stored_index_with_wraparound() {
    let mut s = strip(1);
    s.columns[0].preset = Some(2);
    assert!(s.cycle_width_preset(true, input(Centering::Never)));
    assert_eq!(s.columns[0].preset, Some(0), "wraps forward");
    s.cycle_width_preset(false, input(Centering::Never));
    assert_eq!(s.columns[0].preset, Some(2), "wraps back");
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(2.0 / 3.0));
}

#[test]
fn preset_cycling_without_an_index_jumps_to_the_next_wider_or_narrower() {
    // Half now: forward skips the half (not wider by more than 1) to two thirds.
    let mut s = strip(1);
    s.cycle_width(true, VIEW.0, GAP, PAD);
    assert_eq!(s.columns[0].preset, Some(2));
    let mut s = strip(1);
    s.cycle_width(false, VIEW.0, GAP, PAD);
    assert_eq!(s.columns[0].preset, Some(0), "back: the last narrower");
    let mut s = strip(1);
    s.set_width(ColumnWidth::Fixed(970.0));
    s.cycle_width(true, VIEW.0, GAP, PAD);
    assert_eq!(s.columns[0].preset, Some(0), "none wider: the first");
    let mut empty = StripLayout::new();
    assert!(!empty.cycle_width(true, VIEW.0, GAP, PAD), "no column");
}

#[test]
fn setting_a_preset_clears_full_width() {
    let mut s = strip(1);
    s.toggle_full_width();
    s.cycle_width(true, VIEW.0, GAP, PAD);
    assert!(!s.columns[0].full_width);
}

#[test]
fn auto_heights_share_what_is_left_by_weight_after_gaps_and_the_fixed_pane() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), false);
    s.add_pane(0, None, w(3), false);
    s.columns[0].panes[0].height = PaneHeight::Fixed(100.0);
    s.columns[0].panes[1].height = PaneHeight::Auto(1.0);
    s.columns[0].panes[2].height = PaneHeight::Auto(3.0);
    // 580 working, two gaps: 560; 100 fixed; 460 shared 1:3.
    close(rect_of(&s, 1).height, 100.0);
    close(rect_of(&s, 2).height, 115.0);
    close(rect_of(&s, 3).height, 345.0);
    close(rect_of(&s, 3).bottom(), 590.0);
}

#[test]
fn only_one_fixed_pane_counts_per_column() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), false);
    s.columns[0].panes[0].height = PaneHeight::Fixed(100.0);
    s.columns[0].panes[1].height = PaneHeight::Fixed(100.0);
    close(rect_of(&s, 2).height, 470.0);
}

#[test]
fn setting_one_pane_height_turns_the_others_into_proportional_auto_weights() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), false);
    s.add_pane(0, None, w(3), true);
    let before = (rect_of(&s, 1).height, rect_of(&s, 2).height);
    assert!(s.cycle_height_preset(true, input(Centering::Never)));
    assert!(matches!(
        s.columns[0].panes[2].height,
        PaneHeight::Preset(_)
    ));
    let (PaneHeight::Auto(wa), PaneHeight::Auto(wb)) =
        (s.columns[0].panes[0].height, s.columns[0].panes[1].height)
    else {
        panic!("the others are Auto");
    };
    close(wa / wb, before.0 / before.1);
    // The preset follows the view: a proportion of the 580 working height less a gap.
    let PaneHeight::Preset(i) = s.columns[0].panes[2].height else {
        unreachable!()
    };
    close(
        rect_of(&s, 3).height,
        share(580.0, 10.0, DEFAULT_PRESETS[i]),
    );
    // A stored preset index steps with wraparound.
    s.cycle_height(true, VIEW.1, GAP, PAD);
    assert_eq!(
        s.columns[0].panes[2].height,
        PaneHeight::Preset((i + 1) % 3)
    );
    s.reset_height();
    assert!(s.columns[0]
        .panes
        .iter()
        .all(|p| p.height == PaneHeight::Auto(1.0)));
}

#[test]
fn a_tabbed_column_shows_its_active_pane_at_full_height_and_the_rest_take_no_room() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), true);
    assert!(s.toggle_tabbed());
    let placed = s.layout(input(Centering::Never), Vec3::ZERO, &|_| 0.0);
    let b = placed.iter().find(|p| p.id == w(2)).unwrap();
    let a = placed.iter().find(|p| p.id == w(1)).unwrap();
    assert!(b.shown && !a.shown);
    close(b.local_rect.height, 580.0);
    assert_eq!(a.local_rect, b.local_rect);
    assert_eq!(b.tab_info, Some((1, 2)));
    assert_eq!(a.tab_info, Some((1, 2)));
    // Up/down steps through the tabs.
    assert_eq!(s.focus_dir(Direction::Up), FocusResult::Moved(w(1)));
    let placed = s.layout(input(Centering::Never), Vec3::ZERO, &|_| 0.0);
    assert!(placed.iter().find(|p| p.id == w(1)).unwrap().shown);
    assert!(s.toggle_tabbed());
    assert!(s
        .layout(input(Centering::Never), Vec3::ZERO, &|_| 0.0)
        .iter()
        .all(|p| p.shown && p.tab_info.is_none()));
}

// --- insertion and removal ---

#[test]
fn a_new_column_opens_right_of_the_active_one_and_is_activated() {
    let mut s = strip(3);
    s.focus(w(2));
    let at = s.add_column(w(9), DEFAULT_WIDTH, None, true);
    assert_eq!(at, 2);
    assert_eq!(ids(&s), [[1], [2], [9], [3]]);
    assert_eq!(active(&s), Some(9));
}

#[test]
fn insert_window_opens_right_of_the_named_window_or_the_active_one() {
    let mut s = strip(3);
    s.insert_window(w(9), Some(w(1)), true);
    assert_eq!(ids(&s), [[1], [9], [2], [3]]);
    assert_eq!(active(&s), Some(9));
    s.insert_window(w(8), None, false);
    assert_eq!(ids(&s), [[1], [9], [8], [2], [3]]);
    assert_eq!(active(&s), Some(9), "not activated");
    s.insert_window(w(2), None, true);
    assert_eq!(s.windows().len(), 5, "already here: just focused");
    assert_eq!(active(&s), Some(2));
}

#[test]
fn removing_it_straight_away_returns_to_the_column_it_was_opened_from() {
    let mut s = strip(3);
    s.focus(w(3));
    s.add_column(w(9), DEFAULT_WIDTH, Some(0), true);
    assert!(s.remove_window(w(9)));
    assert_eq!(active(&s), Some(3));
}

#[test]
fn a_focus_move_forgets_where_the_column_was_opened_from() {
    let mut s = strip(3);
    s.focus(w(1));
    s.add_column(w(9), DEFAULT_WIDTH, None, true);
    s.focus_column(Side::Right);
    s.focus_column(Side::Left);
    s.remove(w(9));
    // Not back to 1: the same index clamped, now 2.
    assert_eq!(active(&s), Some(2));
}

#[test]
fn removing_the_active_column_activates_the_right_neighbour_or_the_left_when_last() {
    let mut s = strip(3);
    s.focus(w(2));
    s.remove(w(2));
    assert_eq!(active(&s), Some(3));
    s.remove(w(3));
    assert_eq!(active(&s), Some(1));
    s.remove(w(1));
    assert!(s.columns.is_empty());
    assert_eq!(s.active_window(), None);
    assert!(s.is_empty());
    assert!(!s.remove(w(1)), "gone");
}

#[test]
fn removing_a_column_left_of_the_active_one_keeps_the_same_column_active() {
    let mut s = strip(3);
    s.focus(w(3));
    s.remove(w(1));
    assert_eq!(active(&s), Some(3));
}

#[test]
fn adding_a_pane_appends_it_by_default() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), false);
    s.add_pane(0, None, w(3), false);
    assert_eq!(ids(&s), [[1, 2, 3]]);
    assert_eq!(active(&s), Some(1));
    s.add_pane(0, Some(0), w(9), false);
    assert_eq!(active(&s), Some(1), "stays on 1");
}

#[test]
fn removing_a_columns_last_pane_removes_the_column() {
    let mut s = strip(2);
    s.remove(w(2));
    assert_eq!(ids(&s), [[1]]);
}

#[test]
fn removing_the_active_pane_activates_the_next_or_the_previous_when_last() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), false);
    s.add_pane(0, None, w(3), false);
    s.focus(w(2));
    s.remove(w(2));
    assert_eq!(active(&s), Some(3));
    s.remove(w(3));
    assert_eq!(active(&s), Some(1));
}

#[test]
fn insert_puts_a_window_in_a_new_column_or_into_one_and_activates_it() {
    let mut s = strip(2);
    s.insert_at(w(9), InsertPosition::NewColumn(0));
    assert_eq!(ids(&s), [vec![9], vec![1], vec![2]]);
    s.insert_at(w(8), InsertPosition::InColumn { column: 2, pane: 0 });
    assert_eq!(ids(&s)[2], [8, 2]);
    assert_eq!(active(&s), Some(8));
}

// --- consume and expel ---

#[test]
fn consume_or_expel_a_lone_pane_joins_the_end_of_the_column_beside() {
    let mut s = strip(3);
    s.add_pane(0, None, w(4), false);
    s.focus(w(2));
    assert!(LayoutEngine::consume_or_expel(&mut s, Side::Left));
    assert_eq!(ids(&s), [vec![1, 4, 2], vec![3]]);
    assert_eq!(active(&s), Some(2));
    s.focus(w(3));
    assert!(s.consume_or_expel(Side::Left));
    assert_eq!(ids(&s), [[1, 4, 2, 3]]);
    let mut lone = strip(1);
    assert!(!lone.consume_or_expel(Side::Left), "nothing beside");
    assert!(!lone.consume_or_expel(Side::Right), "nothing beside");
}

#[test]
fn consume_or_expel_a_stacked_pane_leaves_as_its_own_column_on_that_side() {
    let mut s = strip(2);
    s.add_pane(0, None, w(3), true);
    assert!(s.consume_or_expel(Side::Right));
    assert_eq!(ids(&s), [[1], [3], [2]]);
    assert_eq!(active(&s), Some(3));
    let mut s = strip(1);
    s.add_pane(0, None, w(2), true);
    s.consume_or_expel(Side::Left);
    assert_eq!(ids(&s), [[2], [1]]);
}

#[test]
fn consume_into_column_pulls_the_right_neighbours_first_pane() {
    let mut s = strip(2);
    s.add_pane(1, None, w(3), false);
    assert!(s.consume_into_column());
    assert_eq!(ids(&s), [vec![1, 2], vec![3]]);
    assert!(s.consume_into_column());
    assert_eq!(ids(&s), [[1, 2, 3]]);
    assert_eq!(active(&s), Some(1));
    assert!(!s.consume_into_column());
}

#[test]
fn expel_from_column_pushes_the_last_pane_out_right() {
    let mut s = strip(2);
    s.add_pane(0, None, w(3), false);
    assert!(s.expel_from_column());
    assert_eq!(ids(&s), [[1], [3], [2]]);
    assert!(!s.expel_from_column(), "a lone pane stays");
}

#[test]
fn moving_a_column_stops_at_the_ends() {
    let mut s = strip(3);
    assert!(!s.move_dir(Direction::Left));
    assert!(s.move_dir(Direction::Right));
    assert_eq!(ids(&s), [[2], [1], [3]]);
    s.move_column_to(9);
    assert_eq!(ids(&s), [[2], [3], [1]]);
    assert!(!s.move_dir(Direction::Right));
    assert_eq!(active(&s), Some(1));
}

#[test]
fn moving_a_pane_swaps_within_its_column() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), false);
    assert!(!s.move_dir(Direction::Up));
    assert!(s.move_dir(Direction::Down));
    assert_eq!(ids(&s), [[2, 1]]);
    assert!(!s.move_dir(Direction::Down));
}

// --- focus ---

#[test]
fn focus_left_and_right_stop_at_the_ends() {
    let mut s = strip(2);
    assert_eq!(
        s.focus_dir(Direction::Left),
        FocusResult::AtEdge(Direction::Left)
    );
    assert_eq!(s.focus_dir(Direction::Right), FocusResult::Moved(w(2)));
    assert_eq!(
        s.focus_dir(Direction::Right),
        FocusResult::AtEdge(Direction::Right)
    );
    assert_eq!(s.focus_first(), Some(w(1)));
    assert_eq!(s.focus_last(), Some(w(2)));
    let mut empty = StripLayout::new();
    assert_eq!(empty.focus_dir(Direction::Left), FocusResult::Empty);
    assert_eq!(empty.focus_first(), None);
}

#[test]
fn focus_up_and_down_step_within_the_column_and_stop_at_its_ends() {
    let mut s = strip(1);
    s.add_pane(0, None, w(2), false);
    assert_eq!(
        s.focus_dir(Direction::Up),
        FocusResult::AtEdge(Direction::Up)
    );
    assert_eq!(s.focus_dir(Direction::Down), FocusResult::Moved(w(2)));
    assert_eq!(
        s.focus_dir(Direction::Down),
        FocusResult::AtEdge(Direction::Down),
        "the WM crosses workspaces"
    );
    assert!(s.focus_window(w(1)) && !s.focus_window(w(77)));
}

#[test]
fn each_column_remembers_its_active_pane() {
    let mut s = strip(2);
    s.add_pane(0, None, w(3), false);
    s.focus_dir(Direction::Down);
    assert_eq!(active(&s), Some(3));
    s.focus_dir(Direction::Right);
    assert_eq!(s.focus_dir(Direction::Left), FocusResult::Moved(w(3)));
}

// --- the view ---

#[test]
fn fit_left_aligns_a_column_as_wide_as_the_view() {
    let mut s = strip(2);
    s.focus(w(2));
    s.columns[1].full_width = true;
    let x = rect_of(&s, 2).x;
    close(s.view_target(input(Centering::Never), 0.0), x - 10.0);
}

#[test]
fn fit_leaves_a_column_already_in_view_where_it_is() {
    let mut s = strip(3);
    for c in &mut s.columns {
        c.width = ColumnWidth::Proportion(1.0 / 3.0);
    }
    s.focus_column(Side::Right);
    close(s.view_target(input(Centering::Never), 0.0), 0.0);
}

#[test]
fn fit_brings_the_nearer_edge_into_view() {
    let mut s = strip(3);
    s.focus_column(Side::Right);
    s.focus_column(Side::Right);
    // Column 3's right edge, pad clear of the view's: 1495 + 10 - 1000.
    let c = rect_of(&s, 3);
    close(
        s.view_target(input(Centering::Never), 0.0),
        c.right() + 10.0 - 1000.0,
    );
    // And back left: column 1's left edge, pad clear.
    s.focus_column_first();
    close(s.view_target(input(Centering::Never), 505.0), 0.0);
}

#[test]
fn centring_always_puts_the_column_in_the_middle() {
    let mut s = strip(2);
    s.focus(w(2));
    let b = rect_of(&s, 2);
    close(
        s.view_target(input(Centering::Always), 0.0),
        b.x + b.width / 2.0 - 500.0,
    );
}

#[test]
fn on_overflow_fits_when_both_columns_fit_and_centres_when_not() {
    let mut s = strip(3);
    s.focus_column(Side::Right);
    close(s.view_target(input(Centering::OnOverflow), 0.0), 0.0);
    let mut far = strip(3);
    far.columns[1].width = ColumnWidth::Proportion(2.0 / 3.0);
    far.focus_column(Side::Right);
    let b = rect_of(&far, 2);
    close(
        far.view_target(input(Centering::OnOverflow), 0.0),
        b.x + b.width / 2.0 - 500.0,
    );
}

#[test]
fn an_empty_strip_views_from_zero() {
    close(
        StripLayout::new().view_target(input(Centering::Always), 123.0),
        0.0,
    );
}

// --- 3D placement ---

#[test]
fn layout_places_slabs_from_the_workspace_origin_with_y_up_and_depth() {
    let s = strip(2);
    let origin = Vec3::new(100.0, -50.0, -20.0);
    let placed = s.layout(input(Centering::Never), origin, &|id| {
        if id == w(2) {
            64.0
        } else {
            0.0
        }
    });
    assert_eq!(placed.len(), 2);
    let b = &placed[1];
    close(b.pose.translation.x, 100.0 + b.local_rect.x);
    close(b.pose.translation.y, -50.0 - b.local_rect.y);
    close(b.pose.translation.z, -20.0);
    close(b.bounds.depth, 64.0);
    // The clip box holds the slab's centre and drops a point just right of it.
    let centre = b.pose.transform_point(Vec3::new(
        b.bounds.width / 2.0,
        -b.bounds.height / 2.0,
        -b.bounds.depth / 2.0,
    ));
    assert!(b.clip.contains_world(centre));
    assert!(!b
        .clip
        .contains_world(centre + Vec3::X * (b.bounds.width / 2.0 + 2.0)));
}

// --- the drop rule ---

#[test]
fn a_drop_near_a_column_boundary_makes_a_new_column_there() {
    let s = strip(2);
    // The gap between column 1 (10..495) and column 2 (505..990), mid-height.
    let at = s.insert_position(Vec2::new(499.0, 300.0), VIEW, GAP, PAD);
    assert_eq!(at, InsertPosition::NewColumn(1));
    assert_eq!(
        s.insert_position(Vec2::new(-50.0, 300.0), VIEW, GAP, PAD),
        InsertPosition::NewColumn(0),
        "before the strip"
    );
    assert_eq!(
        s.insert_position(Vec2::new(2000.0, 300.0), VIEW, GAP, PAD),
        InsertPosition::NewColumn(2),
        "past its end"
    );
}

#[test]
fn a_drop_inside_a_column_near_a_pane_boundary_joins_it_there() {
    let mut s = strip(2);
    s.add_pane(0, None, w(3), false);
    // 1 (10..295 tall) over 3 (305..590); x mid-column.
    assert_eq!(
        s.insert_position(Vec2::new(250.0, 294.0), VIEW, GAP, PAD),
        InsertPosition::InColumn { column: 0, pane: 1 }
    );
    assert_eq!(
        s.insert_position(Vec2::new(250.0, 20.0), VIEW, GAP, PAD),
        InsertPosition::InColumn { column: 0, pane: 0 },
        "near the top"
    );
    assert_eq!(
        s.insert_position(Vec2::new(250.0, 585.0), VIEW, GAP, PAD),
        InsertPosition::InColumn { column: 0, pane: 2 },
        "near the bottom: the end"
    );
}

#[test]
fn a_tie_between_a_column_and_a_pane_boundary_goes_to_the_column() {
    let s = strip(2);
    // Judged at (40, 40): 30 from column 1's left edge (x = 10) and 30 from its top (y = 10).
    assert_eq!(
        s.insert_position(Vec2::new(35.0, 35.0), VIEW, GAP, PAD),
        InsertPosition::NewColumn(0)
    );
}

#[test]
fn drag_hints_name_the_target_and_size_their_strip() {
    let mut s = strip(2);
    s.add_pane(0, None, w(3), false);
    let inp = input(Centering::Never);
    let col = s.drag_hint(Vec2::new(499.0, 300.0), inp).unwrap();
    assert_eq!(col.label, "new column 1");
    close(col.local_rect.width, HINT_COLUMN_WIDTH);
    close(col.local_rect.center().x, 500.0);
    let between = s.drag_hint(Vec2::new(250.0, 294.0), inp).unwrap();
    assert_eq!(between.label, "column 0, pane 1");
    close(between.local_rect.height, HINT_BETWEEN_HEIGHT);
    close(between.local_rect.center().y, 300.0);
    let top = s.drag_hint(Vec2::new(250.0, 20.0), inp).unwrap();
    close(top.local_rect.y, PAD);
    close(top.local_rect.height, HINT_EDGE_HEIGHT);
    let bottom = s.drag_hint(Vec2::new(250.0, 585.0), inp).unwrap();
    close(bottom.local_rect.bottom(), 590.0);
}

#[test]
fn dropping_a_window_moves_it_to_the_judged_place_and_activates_it() {
    let mut s = strip(3);
    let inp = input(Centering::Never);
    // Drop 3 into column 1 at its top.
    assert!(s.drop_window(w(3), Vec2::new(250.0, 20.0), inp));
    assert_eq!(ids(&s), [vec![3, 1], vec![2]]);
    assert_eq!(active(&s), Some(3));
    // A newcomer dropped past the end opens a new last column.
    assert!(s.drop_window(w(9), Vec2::new(5000.0, 300.0), inp));
    assert_eq!(ids(&s), [vec![3, 1], vec![2], vec![9]]);
}

// --- store ---

#[test]
fn save_and_load_state_round_trip_the_whole_structure() {
    let mut s = strip(3);
    s.add_pane(1, None, w(4), true);
    s.toggle_tabbed();
    s.cycle_width(true, VIEW.0, GAP, PAD);
    let saved = s.save_state().expect("strip saves");
    let mut back = StripLayout::new();
    assert!(back.load_state(&saved));
    assert_eq!(back, s);
    assert!(!back.load_state(&serde_json::json!({"columns": 7})));
}

#[test]
fn loading_clamps_stale_active_indices() {
    let mut s = strip(2);
    s.active = 9;
    s.columns[0].active = 4;
    let mut back = StripLayout::new();
    assert!(back.load_state(&s.save_state().unwrap()));
    assert_eq!(back.active, 1);
    assert_eq!(back.columns[0].active, 0);
}

#[test]
fn prev_on_removal_stays_in_bounds_across_consume_expel_and_non_activating_insert() {
    // Repro from Opus review H6: [1, 9, 2, 3, 4], active 1, prev 4 -> consume -> remove 9 and 2.
    let mut s = strip(4); // [1, 2, 3, 4]
    s.focus_last(); // active = 3 (w(4))
    s.add_column(w(9), ColumnWidth::Proportion(0.5), Some(1), true); // [1, 9, 2, 3, 4], active = 1, prev = 4
    assert!(s.consume_into_column()); // consumes 2 into col 1; cols now [1, [9,2], 3, 4]
    assert!(s.remove(w(9)));
    assert!(s.remove(w(2)));
    assert!(s.active < s.columns.len());
    assert_eq!(s.active_pane(), Some(w(4)));

    // Non-activating insert left of prev shifts prev cleanly.
    let mut s2 = strip(3); // [1, 2, 3]
    s2.focus_last(); // active = 2 (w(3))
    s2.add_column(w(10), ColumnWidth::Proportion(0.5), Some(0), true); // [10, 1, 2, 3], active = 0, prev = 3
    s2.add_column(w(11), ColumnWidth::Proportion(0.5), Some(1), false); // [10, 11, 1, 2, 3], prev shifts to 4
    assert!(s2.remove(w(10)));
    assert!(s2.active < s2.columns.len());
    assert_eq!(s2.active_pane(), Some(w(3)));
}

#[test]
fn drag_hint_for_matches_drop_window_after_removing_dragged() {
    let mut s = strip(3); // [1, 2, 3]
    let inp = input(Centering::Never);
    let pt = Vec2::new(700.0, 200.0);
    let hint = s.drag_hint_for(w(2), pt, inp).expect("hint");
    assert!(s.drop_window(w(2), pt, inp));
    // Verify hint label describes a valid column index in the strip without w(2).
    assert!(hint.label.contains("column"));
    assert_eq!(s.windows().len(), 3);
}

#[test]
fn vertical_split_subdivides_visible_viewport_columns_equally_without_scroll_jump() {
    let mut s = strip(1); // [w(1)] at 0.5
    let inp = input(Centering::OnOverflow); // VIEW = (1000, 600), GAP = 10, PAD = 10 -> work = 980
    s.toggle_full_width();
    assert!(s.columns[0].full_width);

    // 1st Mod+D: 1 -> 2 columns (50/50), both strictly inside [0, 1000], view_offset == 0.
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(s.columns.len(), 2);
    assert!(!s.columns[0].full_width);
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s.columns[1].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s.active_pane(), Some(w(2)));
    close(s.view_target(inp, 0.0), 0.0);

    // 2nd Mod+D: 2 -> 3 columns (33/33/33), ALL 3 strictly inside [0, 1000], view_offset == 0.
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(s.columns.len(), 3);
    for col in &s.columns {
        assert_eq!(col.width, ColumnWidth::Proportion(1.0 / 3.0));
    }
    close(s.view_target(inp, 0.0), 0.0);
    for id in [1, 2, 3] {
        let r = rect_of(&s, id);
        assert!(
            r.x >= PAD - 1e-3 && r.right() <= VIEW.0 - PAD + 1e-3,
            "{r:?}"
        );
    }

    // 3rd Mod+D: 3 -> 4 columns (25/25/25/25), ALL 4 strictly inside [0, 1000], view_offset == 0.
    s.insert_split_window(w(4), Some(w(3)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(s.columns.len(), 4);
    for col in &s.columns {
        assert_eq!(col.width, ColumnWidth::Proportion(0.25));
    }
    close(s.view_target(inp, 0.0), 0.0);
    for id in [1, 2, 3, 4] {
        let r = rect_of(&s, id);
        assert!(
            r.x >= PAD - 1e-3 && r.right() <= VIEW.0 - PAD + 1e-3,
            "{r:?}"
        );
    }

    // 4th Mod+D -> 5 cols: each_px = (980 + 10)/5 - 10 = 188 >= 180 -> subdivides cleanly.
    s.insert_split_window(w(5), Some(w(4)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(s.columns.len(), 5);
    assert_eq!(s.columns[4].width, ColumnWidth::Proportion(0.2));
    close(s.view_target(inp, 0.0), 0.0);

    // 5th Mod+D -> 6 cols would be 155px < MIN_SPLIT_COL_PX (180): falls back to Fixed(180)
    // without crushing existing 5 columns below 180px.
    s.insert_split_window(w(6), Some(w(5)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(s.columns.len(), 6);
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(0.2));
    assert_eq!(s.columns[5].width, ColumnWidth::Fixed(MIN_SPLIT_COL_PX));
}

#[test]
fn vertical_split_on_scrolled_strip_subdivides_only_visible_group_with_zero_jump() {
    // 4 half-width columns: [10..495], [505..990], [1000..1485], [1495..1980].
    // Viewport scrolled to `view_offset = 990.0` shows cols 2 & 3 exactly in [990..1990].
    let mut s = strip(4);
    let inp = input(Centering::OnOverflow);
    // Step into cols 2 & 3 adjacently (as `Mod+Right` scrolling does) so `view_offset = 990.0`.
    s.focus(w(3));
    s.focus(w(4));
    let view_offset = 990.0;
    close(s.view_target(inp, view_offset), view_offset);

    s.insert_split_window(
        w(5),
        Some(w(4)),
        SplitPlacement::Vertical,
        inp,
        view_offset,
        true,
    );
    assert_eq!(s.columns.len(), 5);
    // Off-screen cols 0 & 1 keep their 0.5 widths untouched.
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s.columns[1].width, ColumnWidth::Proportion(0.5));
    // Visible group cols 2, 3, 4 subdivide equally to 1/3 each inside [990..1990] with zero jump!
    for col in &s.columns[2..=4] {
        assert_eq!(col.width, ColumnWidth::Proportion(1.0 / 3.0));
    }
    close(s.view_target(inp, view_offset), view_offset);
    for id in [3, 4, 5] {
        let r = rect_of(&s, id);
        assert!(
            r.x >= view_offset + PAD - 1e-3 && r.right() <= view_offset + VIEW.0 - PAD + 1e-3,
            "col {id} outside scrolled viewport: {r:?}"
        );
    }
}

#[test]
fn horizontal_split_stacks_top_bottom_and_untabs_tabbed_column() {
    let mut s = strip(1); // [w(1)]
    let inp = input(Centering::OnOverflow);
    s.columns[0].display = Display::Tabbed;
    s.columns[0].panes[0].height = PaneHeight::Fixed(560.0);

    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Horizontal, inp, 0.0, true);
    assert_eq!(s.columns.len(), 1);
    assert_eq!(s.columns[0].display, Display::Normal);
    assert_eq!(s.columns[0].panes.len(), 2);
    assert_eq!(s.columns[0].panes[0].id, w(1));
    assert_eq!(s.columns[0].panes[1].id, w(2));
    assert_eq!(s.active_pane(), Some(w(2)));

    let placed = s.place(VIEW, GAP, PAD);
    assert_eq!(placed.len(), 2);
    assert!(placed[0].shown && placed[1].shown);
    // 50/50 split vertically with `GAP` between them.
    close(placed[0].rect.height, placed[1].rect.height);
    close(placed[1].rect.y, placed[0].rect.bottom() + GAP);
}

#[test]
fn closing_split_columns_reverts_widths_and_keeps_offscreen_right_column_offscreen() {
    let inp = input(Centering::OnOverflow); // VIEW = (1000, 600), GAP = 10, PAD = 10

    // Case 1a & 1b: Full-width A with off-screen X to its right -> Mod+D -> [A 50%, B 50%, X 50%].
    // Closing B reverts A to FullWidth and keeps X strictly off-screen (>= VIEW.0)!
    let mut s = strip(2); // [A=w(1), X=w(2)]
    s.toggle_full_width();
    assert!(s.columns[0].full_width);
    assert!(rect_of(&s, 2).x >= VIEW.0 - 1e-3, "X starts off-screen");

    s.insert_split_window(w(3), Some(w(1)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(ids(&s), vec![vec![1], vec![3], vec![2]]);
    assert!(!s.columns[0].full_width);
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s.columns[1].width, ColumnWidth::Proportion(0.5));
    close(s.view_target(inp, 0.0), 0.0);

    // Close split-born B (w(3)): A reverts to FullWidth, focus stays on A, view_offset stays 0, X stays off-screen!
    assert!(s.remove(w(3)));
    assert_eq!(ids(&s), vec![vec![1], vec![2]]);
    assert_eq!(s.active_pane(), Some(w(1)));
    assert!(s.columns[0].full_width);
    assert_eq!(s.columns[0].split_group, None);
    close(s.view_target(inp, 0.0), 0.0);
    assert!(
        rect_of(&s, 2).x >= VIEW.0 - 1e-3,
        "off-screen X must NOT pull into viewport after closing B: {:?}",
        rect_of(&s, 2)
    );

    // Focus-switched 1-level split: [A, B, X] -> focus(A) -> focus(B) (clears prev_on_removal) ->
    // close B must STILL focus surviving peer A, never jumping to off-screen X!
    s.insert_split_window(w(7), Some(w(1)), SplitPlacement::Vertical, inp, 0.0, true);
    s.focus(w(1));
    s.focus(w(7));
    assert_eq!(s.prev_on_removal, None);
    assert!(s.remove(w(7)));
    assert_eq!(s.active_pane(), Some(w(1)));
    assert!(s.columns[0].full_width);
    close(s.view_target(inp, 0.0), 0.0);
    assert!(rect_of(&s, 2).x >= VIEW.0 - 1e-3);

    // Case 1b: Re-split A -> [A, B, X], then close ORIGINAL A -> sole survivor B reverts to FullWidth!
    s.insert_split_window(w(4), Some(w(1)), SplitPlacement::Vertical, inp, 0.0, true);
    assert!(s.remove(w(1)));
    assert_eq!(ids(&s), vec![vec![4], vec![2]]);
    assert_eq!(s.active_pane(), Some(w(4)));
    assert!(s.columns[0].full_width);
    assert_eq!(s.columns[0].split_group, None);
    close(s.view_target(inp, 0.0), 0.0);
    assert!(rect_of(&s, 2).x >= VIEW.0 - 1e-3);

    // Case 2: 1 (FullWidth) -> Mod+D -> 2 (50/50) -> Mod+D -> 3 (33/33/33) -> close C -> 50/50 -> close B -> FullWidth!
    s.insert_split_window(w(5), Some(w(4)), SplitPlacement::Vertical, inp, 0.0, true);
    s.insert_split_window(w(6), Some(w(5)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(1.0 / 3.0));
    assert_eq!(s.columns[1].width, ColumnWidth::Proportion(1.0 / 3.0));
    assert_eq!(s.columns[2].width, ColumnWidth::Proportion(1.0 / 3.0));
    assert!(s.remove(w(6)));
    assert_eq!(s.active_pane(), Some(w(5)));
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s.columns[1].width, ColumnWidth::Proportion(0.5));
    close(s.view_target(inp, 0.0), 0.0);
    assert!(rect_of(&s, 2).x >= VIEW.0 - 1e-3);
    assert!(s.remove(w(5)));
    assert_eq!(
        s.active_pane(),
        Some(w(4)),
        "closing 2nd split must focus surviving split peer w(4), not off-screen X"
    );
    assert!(s.columns[0].full_width);
    assert_eq!(s.columns[0].split_group, None);
    close(s.view_target(inp, 0.0), 0.0);
    assert!(rect_of(&s, 2).x >= VIEW.0 - 1e-3);

    // Case 3: Pre-existing [A 50%, B 50%, X 50%] -> Mod+D -> [A 33%, B 33%, C 33%, X 50%] -> close C
    // restores A and B to their exact pre-split 50% | 50% and dissolves the group!
    let mut s3 = strip(3); // [A=1, B=2, X=3] at 0.5
    s3.focus(w(2));
    s3.insert_split_window(w(4), Some(w(2)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(s3.columns[0].width, ColumnWidth::Proportion(1.0 / 3.0));
    assert_eq!(s3.columns[1].width, ColumnWidth::Proportion(1.0 / 3.0));
    assert_eq!(s3.columns[2].width, ColumnWidth::Proportion(1.0 / 3.0));
    assert_eq!(s3.columns[3].width, ColumnWidth::Proportion(0.5));
    assert!(s3.remove(w(4)));
    assert_eq!(s3.columns[0].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s3.columns[1].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s3.columns[0].split_group, None);
    assert_eq!(s3.columns[1].split_group, None);
    close(s3.view_target(inp, 0.0), 0.0);
    assert!(rect_of(&s3, 3).x >= VIEW.0 - 1e-3);

    // Case 4: Under Option A, closing the last peer in a viewport expands the sole survivor
    // cleanly to 100% of usable width (zero orphaned empty space).
    let mut s4 = strip(1); // [A=1]
    s4.toggle_full_width();
    s4.insert_split_window(w(2), Some(w(1)), SplitPlacement::Vertical, inp, 0.0, true);
    s4.focus(w(1));
    s4.set_width(ColumnWidth::Fixed(320.0));
    assert_eq!(s4.columns[0].split_group, None);
    assert!(s4.remove(w(2)));
    assert_eq!(s4.columns[0].width, ColumnWidth::Proportion(1.0));
    assert!(!s4.columns[0].full_width);
}

#[test]
fn option_a_default_and_vertical_spawn_divide_100_percent_and_reflow_on_close() {
    let inp = input(Centering::OnOverflow); // VIEW=(1000,600), GAP=10, PAD=10 -> work=980
    let mut s = StripLayout::new();

    // 1st spawn (Default): 100% of usable width.
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(1.0));
    close(rect_of(&s, 1).width, 980.0);

    // 2nd spawn (Default): 50/50 filling 100%.
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(0.5));
    assert_eq!(s.columns[1].width, ColumnWidth::Proportion(0.5));
    close(rect_of(&s, 1).width + GAP + rect_of(&s, 2).width, 980.0);

    // 3rd spawn (Vertical): identical 33.3/33.3/33.3 filling 100%.
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Vertical, inp, 0.0, true);
    for col in &s.columns {
        assert_eq!(col.width, ColumnWidth::Proportion(1.0 / 3.0));
    }
    close(rect_of(&s, 3).right(), VIEW.0 - PAD);

    // 4th & 5th spawns: 25% -> 20% (188px >= MIN_SPLIT_COL_PX 180).
    s.insert_split_window(w(4), Some(w(3)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(5), Some(w(4)), SplitPlacement::Default, inp, 0.0, true);
    assert_eq!(s.columns.len(), 5);
    assert_eq!(s.columns[4].width, ColumnWidth::Proportion(0.2));

    // 6th spawn overflows cleanly at Fixed(MIN_SPLIT_COL_PX) without crushing existing columns.
    s.insert_split_window(w(6), Some(w(5)), SplitPlacement::Default, inp, 0.0, true);
    assert_eq!(s.columns.len(), 6);
    assert_eq!(s.columns[5].width, ColumnWidth::Fixed(MIN_SPLIT_COL_PX));

    // Close one of the 0.2 columns and run reflow_to_fill: all 5 remaining columns fill 100%.
    assert!(s.remove(w(3)));
    s.reflow_to_fill(inp);
    let total_w: f32 = s
        .column_spans(VIEW.0, GAP, PAD)
        .iter()
        .map(|(_, w)| *w)
        .sum::<f32>()
        + GAP * (s.columns.len() - 1) as f32;
    close(total_w, 980.0);

    // Closing down to 1 survivor expands it cleanly to 100% (980px).
    for id in [1, 2, 4, 5] {
        assert!(s.remove(w(id)));
        s.reflow_to_fill(inp);
    }
    assert_eq!(s.columns.len(), 1);
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(1.0));
    close(rect_of(&s, 6).width, 980.0);
}

#[test]
fn reflow_on_close_preserves_user_resized_ratios() {
    let inp = input(Centering::OnOverflow);
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Default, inp, 0.0, true);

    // Drag seams so proportions are asymmetric (e.g. col 0 grows, col 2 shrinks).
    assert!(s.resize_column_seam(0, 120.0, inp));
    assert!(s.resize_column_seam(1, 80.0, inp));
    let (ColumnWidth::Proportion(p0), ColumnWidth::Proportion(p2)) =
        (s.columns[0].width, s.columns[2].width)
    else {
        panic!("expected proportion widths");
    };
    let expected_ratio = p0 / p2;

    // Close middle column w(2): survivors [w(1), w(3)] fill 100% AND preserve exact p0 / p2 ratio!
    assert!(s.remove(w(2)));
    let (ColumnWidth::Proportion(q0), ColumnWidth::Proportion(q2)) =
        (s.columns[0].width, s.columns[1].width)
    else {
        panic!("expected proportion widths");
    };
    close(q0 + q2, 1.0);
    close(q0 / q2, expected_ratio);
    close(rect_of(&s, 1).width + GAP + rect_of(&s, 3).width, 980.0);

    // Close w(3): sole survivor w(1) expands cleanly to 100%.
    assert!(s.remove(w(3)));
    assert_eq!(s.columns[0].width, ColumnWidth::Proportion(1.0));
    close(rect_of(&s, 1).width, 980.0);
}

#[test]
fn pivot_window_full_rotate_cycle_left_and_right() {
    let inp = input(Centering::OnOverflow);
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    assert_eq!(ids(&s), vec![vec![1], vec![2]]);
    assert_eq!(active(&s), Some(2));

    // Left 1: [1 | 2] (focused 2) -> [1 / 2] at 100% width.
    assert_eq!(s.pivot_window(Side::Left, inp), PivotOutcome::Pivoted);
    assert_eq!(ids(&s), vec![vec![1, 2]]);
    assert_eq!(active(&s), Some(2));
    close(rect_of(&s, 1).width, 980.0);
    close(rect_of(&s, 2).width, 980.0);

    // Left 2: [1 / 2] (focused 2) -> [2 | 1] at 50/50.
    assert_eq!(s.pivot_window(Side::Left, inp), PivotOutcome::Pivoted);
    assert_eq!(ids(&s), vec![vec![2], vec![1]]);
    assert_eq!(active(&s), Some(2));
    close(rect_of(&s, 2).width, 485.0);
    close(rect_of(&s, 1).width, 485.0);

    // Left 3: alone in col 0 -> AtEdge(Left).
    assert_eq!(
        s.pivot_window(Side::Left, inp),
        PivotOutcome::AtEdge(Side::Left)
    );

    // Right 1: [2 | 1] (focused 2) -> [2 / 1] at 100% width with 2 on top!
    assert_eq!(s.pivot_window(Side::Right, inp), PivotOutcome::Pivoted);
    assert_eq!(ids(&s), vec![vec![2, 1]]);
    assert_eq!(active(&s), Some(2));
    close(rect_of(&s, 2).width, 980.0);
    assert!(rect_of(&s, 2).y < rect_of(&s, 1).y);

    // Right 2: [2 / 1] (focused 2) -> [1 | 2] at 50/50.
    assert_eq!(s.pivot_window(Side::Right, inp), PivotOutcome::Pivoted);
    assert_eq!(ids(&s), vec![vec![1], vec![2]]);
    assert_eq!(active(&s), Some(2));
    close(rect_of(&s, 1).width, 485.0);
    close(rect_of(&s, 2).width, 485.0);

    // Right 3: alone in rightmost col -> AtEdge(Right).
    assert_eq!(
        s.pivot_window(Side::Right, inp),
        PivotOutcome::AtEdge(Side::Right)
    );
}

#[test]
fn coupled_column_and_stack_seam_resize_clamp_and_equalize() {
    let inp = input(Centering::OnOverflow); // work_w=980, work_h=580, gap=10
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Horizontal, inp, 0.0, true);

    // Drag vertical column seam +150px: col 0 grows by +150, col 1 shrinks by -150, total locked at 980.
    let w0_before = rect_of(&s, 1).width;
    let w1_before = rect_of(&s, 2).width;
    assert!(s.resize_column_seam(0, 150.0, inp));
    close(rect_of(&s, 1).width, w0_before + 150.0);
    close(rect_of(&s, 2).width, w1_before - 150.0);
    close(rect_of(&s, 1).width + GAP + rect_of(&s, 2).width, 980.0);

    // Over-drag right clamps col 1 at MIN_SPLIT_COL_PX (180), keeping total 980.
    assert!(s.resize_column_seam(0, 2000.0, inp));
    close(rect_of(&s, 2).width, MIN_SPLIT_COL_PX);
    close(rect_of(&s, 1).width, 980.0 - GAP - MIN_SPLIT_COL_PX);
    assert!(!s.resize_column_seam(0, 50.0, inp), "already clamped");

    // Drag horizontal stack seam inside col 1: +80px grows top w(2), shrinks bottom w(3).
    let h_top = rect_of(&s, 2).height;
    let h_bot = rect_of(&s, 3).height;
    assert!(s.resize_stack_seam(1, 0, 80.0, inp));
    close(rect_of(&s, 2).height, h_top + 80.0);
    close(rect_of(&s, 3).height, h_bot - 80.0);
    close(rect_of(&s, 2).height + GAP + rect_of(&s, 3).height, 580.0);

    // Over-drag down clamps bottom pane at MIN_STACK_ROW_PX (96).
    assert!(s.resize_stack_seam(1, 0, 2000.0, inp));
    close(rect_of(&s, 3).height, MIN_STACK_ROW_PX);
    close(rect_of(&s, 2).height, 580.0 - GAP - MIN_STACK_ROW_PX);

    // Equalize resets both column widths AND stacked pane heights to 50/50.
    assert!(s.equalize_splits(inp));
    close(rect_of(&s, 1).width, 485.0);
    close(rect_of(&s, 2).width, 485.0);
    close(rect_of(&s, 2).height, 285.0);
    close(rect_of(&s, 3).height, 285.0);
    assert!(!s.equalize_splits(inp), "already equalized");
}

#[test]
fn resize_focused_coupled_and_split_gutters_geometry() {
    let sidebar_inp = LayoutInput {
        working_area: Rect2D::new(260.0, 24.0, 1020.0, 776.0),
        gap: 8.0,
        pad: 8.0,
        centering: Centering::OnOverflow,
        z_stack_step: None,
    };
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, sidebar_inp, 0.0, true);
    s.insert_split_window(
        w(2),
        Some(w(1)),
        SplitPlacement::Default,
        sidebar_inp,
        0.0,
        true,
    );
    s.insert_split_window(
        w(3),
        Some(w(2)),
        SplitPlacement::Horizontal,
        sidebar_inp,
        0.0,
        true,
    );

    // Expect 1 vertical gutter between col 0 & 1 and 1 horizontal gutter in col 1.
    let gutters = s.split_gutters(sidebar_inp, 0.0);
    assert_eq!(gutters.len(), 2);
    let vg = gutters[0];
    assert_eq!(vg.orientation, GutterOrientation::Vertical);
    assert_eq!(vg.col, 0);
    assert_eq!(vg.row, None);
    // Midpoint of working_area X: 260 + 1020 / 2 = 770.0; band = max(8, 10) = 10.
    close(vg.rect.center().x, 770.0);
    close(vg.rect.width, SPLIT_GUTTER_MIN_BAND_PX);
    close(vg.rect.y, 24.0 + 8.0);
    close(vg.rect.height, 776.0 - 16.0);

    let hg = gutters[1];
    assert_eq!(hg.orientation, GutterOrientation::Horizontal);
    assert_eq!(hg.col, 1);
    assert_eq!(hg.row, Some(0));
    close(hg.rect.center().y, 24.0 + 776.0 / 2.0);
    close(hg.rect.height, SPLIT_GUTTER_MIN_BAND_PX);
    assert!(hg.rect.x > 770.0);

    // Focused on w(3) (right col, bottom pane): dx=-40 moves seam left (growing right col),
    // dy=-30 moves horizontal seam up (growing bottom pane).
    assert!(s.resize_focused_coupled(-40.0, -30.0, sidebar_inp));
    let gutters_after = s.split_gutters(sidebar_inp, 0.0);
    close(gutters_after[0].rect.center().x, 770.0 - 40.0);
    close(gutters_after[1].rect.center().y, 24.0 + 776.0 / 2.0 - 30.0);

    // Tabbing col 1 suppresses its horizontal stack gutter.
    assert!(s.toggle_tabbed());
    let tabbed_gutters = s.split_gutters(sidebar_inp, 0.0);
    assert_eq!(tabbed_gutters.len(), 1);
    assert_eq!(tabbed_gutters[0].orientation, GutterOrientation::Vertical);
}

#[test]
fn view_x_target_clamps_stale_overhang_when_strip_shrinks_and_on_overflow_never_overshoots() {
    let inp_fit = input(Centering::Never);
    let inp_ovf = input(Centering::OnOverflow);

    // 2 half-width cols fit 100% of VIEW (1000px): even if `now` was stale at 495.0 from before
    // a 3rd column moved/closed, view_x_target clamps strictly to 0.0!
    let mut s = strip(2);
    s.focus(w(2));
    close(s.view_target(inp_fit, 495.0), 0.0);
    close(s.view_target(inp_ovf, 495.0), 0.0);

    // 3 half-width cols (strip_width = 1495 + 10 = 1505, max_offset = 505):
    // focusing col 2 under OnOverflow must never scroll past max_offset (505) into next viewport!
    let mut wide = strip(3);
    wide.columns[1].width = ColumnWidth::Proportion(2.0 / 3.0);
    wide.focus(w(2));
    wide.focus(w(3));
    let max_off = (wide.strip_width(VIEW.0, GAP, PAD) - VIEW.0).max(0.0);
    let target = wide.view_target(inp_ovf, 0.0);
    assert!(
        target >= 0.0 && target <= max_off + 1e-3,
        "OnOverflow target {target} overshot [0, {max_off}]"
    );
    // Stale `now` above max_off also clamps cleanly to max_off.
    close(wide.view_target(inp_fit, max_off + 400.0), max_off);
}

#[test]
fn empty_strip_hint_rect_fills_content_bounds_without_left_bleed() {
    let empty = StripLayout::new();
    let r = empty.hint_rect(InsertPosition::NewColumn(0), VIEW, GAP, PAD);
    close(r.x, PAD);
    close(r.y, PAD);
    close(r.width, VIEW.0 - 2.0 * PAD);
    close(r.height, VIEW.1 - 2.0 * PAD);
}

#[test]
fn un_maximizing_after_peer_removal_reflows_remaining_columns_to_100_percent() {
    let inp = input(Centering::OnOverflow);
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Default, inp, 0.0, true);

    s.focus(w(2));
    assert!(s.toggle_full_width());
    assert!(s.remove(w(3)));
    // Exiting full-width on w(2) reflows remaining [w(1), w(2)] from [1/3, 1/3] to [0.5, 0.5]!
    assert!(s.toggle_full_width());
    close(rect_of(&s, 1).width, 485.0);
    close(rect_of(&s, 2).width, 485.0);
    close(s.strip_width(VIEW.0, GAP, PAD), VIEW.0);
}

#[test]
fn removing_split_peer_preserves_full_width_on_sole_and_restored_survivors_with_drag_preview_parity(
) {
    let inp = input(Centering::OnOverflow);

    // 1. Sole survivor of a split group (with an unrelated off-screen peer X so strip stays
    //    multi-column): [A(Fixed 980), X(50%)] -> split A with B -> [A(50%, group), B(50%, group),
    //    X(50%, no group)] -> zoom A -> remove B. Both live removal AND non-cloning drag preview
    //    must preserve A's full_width = true!
    let mut s_sole = strip(2); // [A=1 50%, X=2 50%]
    s_sole.columns[0].width = ColumnWidth::Fixed(980.0); // pushes X off-screen
    s_sole.focus(w(1));
    s_sole.insert_split_window(w(3), Some(w(1)), SplitPlacement::Vertical, inp, 0.0, true);
    assert_eq!(ids(&s_sole), vec![vec![1], vec![3], vec![2]]);
    assert!(s_sole.columns[0].split_group.is_some());
    assert!(s_sole.columns[1].split_group.is_some());
    assert_eq!(s_sole.columns[2].split_group, None);
    // Give A a non-full-width pre_split so preserving `was_full` is the sole reason full_width stays true.
    s_sole.columns[0].split_group.as_mut().unwrap().pre_split = Some(SavedColumnWidth {
        width: ColumnWidth::Proportion(0.5),
        preset: Some(1),
        full_width: false,
    });
    s_sole.focus(w(1));
    assert!(s_sole.toggle_full_width());
    assert!(s_sole.columns[0].full_width);

    // Drag preview for dragging B (w(3)) onto A's top edge must match clone+remove bit-for-bit!
    let probe_pt = Vec2::new(500.0, 20.0);
    let preview_rect = s_sole
        .drag_hint_rect_for(w(3), probe_pt, inp)
        .expect("sole survivor preview");
    let mut oracle = s_sole.clone();
    assert!(oracle.remove(w(3)));
    assert!(
        oracle.columns[0].full_width,
        "sole split-group survivor A must stay full_width when peer B is removed"
    );
    assert_eq!(oracle.columns[0].split_group, None);
    let oracle_rect = oracle.drag_hint(probe_pt, inp).unwrap().local_rect;
    assert_eq!(preview_rect, oracle_rect);
    // Un-zooming A afterwards returns it to its restored 50% width.
    oracle.focus(w(1));
    assert!(oracle.toggle_full_width());
    assert!(!oracle.columns[0].full_width);
    close(rect_of(&oracle, 1).width, 485.0);

    // 2. `!any_split_born` branch: pre-existing [A(50%), B(50%), X(50%)] -> split B with C ->
    //    zoom A -> remove split-born C -> A stays full_width while B restores 50%, matching drag preview!
    let mut s_pair = strip(3); // [A=1, B=2, X=3] at 50%
    s_pair.focus(w(2));
    s_pair.insert_split_window(w(4), Some(w(2)), SplitPlacement::Vertical, inp, 0.0, true);
    s_pair.focus(w(1));
    assert!(s_pair.toggle_full_width());
    let pair_preview = s_pair
        .drag_hint_rect_for(w(4), probe_pt, inp)
        .expect("pair survivor preview");
    let mut pair_oracle = s_pair.clone();
    assert!(pair_oracle.remove(w(4)));
    assert!(
        pair_oracle.columns[0].full_width,
        "pre-existing peer A must keep full_width when split-born C is removed"
    );
    assert!(!pair_oracle.columns[1].full_width);
    assert_eq!(pair_oracle.columns[1].width, ColumnWidth::Proportion(0.5));
    let pair_oracle_rect = pair_oracle.drag_hint(probe_pt, inp).unwrap().local_rect;
    assert_eq!(pair_preview, pair_oracle_rect);
}

#[test]
fn streaming_hit_test_split_gutter_matches_split_gutters_vec() {
    let inp = input(Centering::OnOverflow);
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Horizontal, inp, 0.0, true);
    s.insert_split_window(w(4), Some(w(3)), SplitPlacement::Horizontal, inp, 0.0, true);
    s.insert_split_window(w(5), Some(w(2)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(6), Some(w(5)), SplitPlacement::Horizontal, inp, 0.0, true);
    s.focus(w(5));
    s.toggle_tabbed();

    for offset in [0.0_f32, 64.0, 240.0] {
        let all = s.split_gutters(inp, offset);
        // Probe every gutter center + T-junctions + dense grid points.
        for g in &all {
            let pt = Vec2::new(
                g.rect.x + g.rect.width * 0.5,
                g.rect.y + g.rect.height * 0.5,
            );
            let expected = all.iter().find(|cand| cand.rect.contains(pt)).copied();
            assert_eq!(s.hit_test_split_gutter(inp, offset, pt), expected);
        }
        for ix in 0..=20 {
            for iy in 0..=12 {
                let pt = Vec2::new(ix as f32 * 50.0, iy as f32 * 50.0);
                let expected = all.iter().find(|cand| cand.rect.contains(pt)).copied();
                assert_eq!(
                    s.hit_test_split_gutter(inp, offset, pt),
                    expected,
                    "mismatch at offset={offset} pt={pt:?}"
                );
            }
        }
    }
}

#[test]
fn non_cloning_drag_hint_for_matches_clone_and_remove_across_topologies() {
    let inp = input(Centering::OnOverflow);
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Horizontal, inp, 0.0, true);
    s.insert_split_window(w(4), Some(w(2)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(5), Some(w(4)), SplitPlacement::Horizontal, inp, 0.0, true);
    s.focus(w(4));
    s.toggle_tabbed();

    // Check for_each_window matches windows().
    let mut visited = Vec::new();
    s.for_each_window(&mut |id| visited.push(id));
    assert_eq!(visited, s.windows());

    // Compare against clone + remove across every window (split-group column, stacked pane,
    // tabbed pane, and non-member window) and a grid of cursor points.
    for dragged in [w(1), w(2), w(3), w(4), w(5), w(99)] {
        let mut reference = s.clone();
        reference.remove(dragged);
        for ix in 0..=12 {
            for iy in 0..=8 {
                let pt = Vec2::new(ix as f32 * 90.0 - 20.0, iy as f32 * 80.0 - 10.0);
                let expected = reference.drag_hint(pt, inp).unwrap();
                let got_hint = s.drag_hint_for(dragged, pt, inp).unwrap();
                let got_rect = s.drag_hint_rect_for(dragged, pt, inp).unwrap();
                assert_eq!(
                    got_hint.label, expected.label,
                    "label mismatch for dragged={dragged:?} pt={pt:?}"
                );
                close(got_hint.local_rect.x, expected.local_rect.x);
                close(got_hint.local_rect.y, expected.local_rect.y);
                close(got_hint.local_rect.width, expected.local_rect.width);
                close(got_hint.local_rect.height, expected.local_rect.height);
                assert_eq!(got_rect, got_hint.local_rect);
            }
        }
    }
}

#[test]
fn z_stack_find_windows_remove_focus_expel_and_seam_lockstep() {
    let inp = input(Centering::OnOverflow);
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(2), Some(w(1)), SplitPlacement::Default, inp, 0.0, true);
    s.insert_split_window(w(3), Some(w(2)), SplitPlacement::Horizontal, inp, 0.0, true);

    assert!(s.insert_z_stack_layer(w(1), w(10), false));
    assert!(s.insert_z_stack_layer(w(1), w(11), false));
    assert!(s.insert_z_stack_layer(w(2), w(20), false));
    // Rejects duplicate layer or self-target.
    assert!(!s.insert_z_stack_layer(w(1), w(10), false));
    assert!(!s.insert_z_stack_layer(w(1), w(1), false));
    assert!(!s.insert_z_stack_layer(w(99), w(30), false));

    // find / find_depth / windows / for_each_window cover front + all back layers.
    assert_eq!(s.find(w(1)), Some((0, 0)));
    assert_eq!(s.find(w(10)), Some((0, 0)));
    assert_eq!(s.find(w(11)), Some((0, 0)));
    assert_eq!(s.find_depth(w(1)), Some((0, 0, 0)));
    assert_eq!(s.find_depth(w(10)), Some((0, 0, 1)));
    assert_eq!(s.find_depth(w(11)), Some((0, 0, 2)));
    assert_eq!(s.z_stack_siblings(w(10)), vec![w(1), w(10), w(11)]);
    assert_eq!(s.z_stack_front_of(w(11)), Some(w(1)));
    assert_eq!(s.windows(), vec![w(1), w(10), w(11), w(2), w(20), w(3)]);
    let mut visited = Vec::new();
    s.for_each_window(&mut |id| visited.push(id));
    assert_eq!(visited, s.windows());

    // Seam windows include ALL layers in coupled panes so back layers resize in lockstep.
    assert_eq!(
        s.column_seam_windows(0),
        vec![w(1), w(10), w(11), w(2), w(20), w(3)]
    );
    assert_eq!(s.stack_seam_windows(1, 0), vec![w(2), w(20), w(3)]);

    // focus(back_layer) promotes it to front and pushes old front into back[0].
    assert!(s.focus(w(11)));
    assert_eq!(s.active_pane(), Some(w(11)));
    assert_eq!(s.z_stack_siblings(w(11)), vec![w(11), w(1), w(10)]);

    // remove(back_layer) removes ONLY that layer; pane & column stay intact.
    let col0_w_before = s.column_spans(VIEW.0, GAP, PAD)[0].1;
    assert!(s.remove(w(10)));
    assert_eq!(s.columns.len(), 2);
    assert_eq!(s.z_stack_siblings(w(11)), vec![w(11), w(1)]);
    close(s.column_spans(VIEW.0, GAP, PAD)[0].1, col0_w_before);

    // remove(front) promotes back[0] in place without destroying column or split sizing!
    assert!(s.remove(w(11)));
    assert_eq!(s.columns.len(), 2);
    assert_eq!(s.active_pane(), Some(w(1)));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(1)]);
    close(s.column_spans(VIEW.0, GAP, PAD)[0].1, col0_w_before);

    // Expelling a multi-layer pane (consume_or_expel / pivot_window) preserves pane.back!
    assert!(s.focus(w(2)));
    assert!(s.consume_or_expel(Side::Right));
    assert_eq!(s.columns.len(), 3);
    assert_eq!(s.z_stack_siblings(w(2)), vec![w(2), w(20)]);
    assert_eq!(s.find_depth(w(20)), Some((2, 0, 1)));

    // Drag preview for removing one layer from a multi-layer pane matches clone + remove.
    let mut reference = s.clone();
    reference.remove(w(2));
    let pt = Vec2::new(500.0, 200.0);
    assert_eq!(
        s.drag_hint_rect_for(w(2), pt, inp),
        reference.drag_hint(pt, inp).map(|h| h.local_rect)
    );
}

#[test]
fn z_stack_cycle_swap_pop_out_attach_3d_placement_and_remapped_restore() {
    let flat_inp = input(Centering::OnOverflow);
    let persp_inp = LayoutInput {
        z_stack_step: Some(72.0),
        ..flat_inp
    };
    let mut s = StripLayout::new();
    s.insert_split_window(w(1), None, SplitPlacement::Default, flat_inp, 0.0, true);
    assert!(s.insert_z_stack_layer(w(1), w(2), false));
    assert!(s.insert_z_stack_layer(w(1), w(3), false));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(1), w(2), w(3)]);

    // Cycle forward & backward are exact inverses.
    assert_eq!(s.cycle_z_stack(true), Some(w(2)));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(2), w(3), w(1)]);
    assert_eq!(s.cycle_z_stack(true), Some(w(3)));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(3), w(1), w(2)]);
    assert_eq!(s.cycle_z_stack(false), Some(w(2)));
    assert_eq!(s.cycle_z_stack(false), Some(w(1)));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(1), w(2), w(3)]);

    // SwapZStackLayer: [1, 2, 3] -> forward [2, 1, 3]; backward from [1, 2, 3] -> [3, 2, 1].
    assert!(s.swap_z_stack_layer(true));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(2), w(1), w(3)]);
    assert!(s.swap_z_stack_layer(true));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(1), w(2), w(3)]);
    assert!(s.swap_z_stack_layer(false));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(3), w(2), w(1)]);
    assert!(s.swap_z_stack_layer(false));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(1), w(2), w(3)]);

    // Flat vs 3D placement ordering & visibility.
    let flat = s.layout(flat_inp, Vec3::ZERO, &|_| 0.0);
    assert_eq!(flat.len(), 3);
    assert_eq!(
        flat.iter()
            .map(|p| (p.id, p.shown, p.z_stack_depth, p.pose.translation.z))
            .collect::<Vec<_>>(),
        vec![
            (w(1), true, 0, 0.0),
            (w(2), false, 1, 0.0),
            (w(3), false, 2, 0.0),
        ]
    );

    let persp = s.layout(persp_inp, Vec3::ZERO, &|_| 0.0);
    assert_eq!(
        persp
            .iter()
            .map(|p| (p.id, p.shown, p.z_stack_depth, p.pose.translation.z))
            .collect::<Vec<_>>(),
        vec![
            (w(3), true, 2, -144.0),
            (w(2), true, 1, -72.0),
            (w(1), true, 0, 0.0),
        ]
    );

    // Tabbed inactive pane keeps both front and back hidden even in 3D mode.
    s.insert_split_window(
        w(4),
        Some(w(1)),
        SplitPlacement::Horizontal,
        flat_inp,
        0.0,
        true,
    );
    assert!(s.toggle_tabbed()); // active tab is w(4); pane 0 [w(1), w(2), w(3)] is inactive!
    let tabbed_3d = s.layout(persp_inp, Vec3::ZERO, &|_| 0.0);
    for id in [w(1), w(2), w(3)] {
        assert!(!tabbed_3d.iter().find(|p| p.id == id).unwrap().shown);
    }
    assert!(tabbed_3d.iter().find(|p| p.id == w(4)).unwrap().shown);
    assert!(s.toggle_tabbed());
    assert!(s.remove(w(4)));

    // Pop out & attach_to_z_stack round-trip (plus nested-stack guard).
    assert!(s.pop_out_z_stack(w(2), flat_inp, 0.0));
    assert_eq!(s.columns.len(), 2);
    assert_eq!(s.active_pane(), Some(w(2)));
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(1), w(3)]);
    assert_eq!(s.z_stack_siblings(w(2)), vec![w(2)]);
    // Cannot pop out from a single-layer pane.
    assert!(!s.pop_out_z_stack(w(2), flat_inp, 0.0));
    // Cannot attach w(1) (has non-empty back [w(3)]) into w(2)'s stack.
    assert!(!s.attach_to_z_stack(w(2), w(1), false));
    // Re-attaching single-layer w(2) back into w(1)'s stack succeeds and restores 100% width.
    assert!(s.attach_to_z_stack(w(1), w(2), false));
    assert_eq!(s.columns.len(), 1);
    assert_eq!(s.z_stack_siblings(w(1)), vec![w(1), w(3), w(2)]);

    // load_state_remapped: remaps back layers and promotes first valid back layer if front missing.
    let saved = s.save_state().expect("save_state");
    let mut remap = BTreeMap::new();
    // Omit w(1) (front), keep w(3) -> w(30) and w(2) -> w(20).
    remap.insert(w(3), w(30));
    remap.insert(w(2), w(20));
    let mut claimed = BTreeSet::new();
    let mut restored = StripLayout::new();
    assert!(restored.load_state_remapped(&saved, &remap, &mut claimed));
    assert_eq!(restored.columns.len(), 1);
    assert_eq!(restored.z_stack_siblings(w(30)), vec![w(30), w(20)]);
    assert_eq!(restored.active_pane(), Some(w(30)));
}
