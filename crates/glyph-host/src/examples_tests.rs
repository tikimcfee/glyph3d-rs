//! Tests of what the examples decide without a device or a Stage, against what Stage does:
//! the dock width the gallery's scenes are laid out with against the one Stage computes.

#[test]
fn the_gallery_gives_the_dock_the_width_stage_gives_it() {
    use glyph_ui::gallery;

    use crate::dock::{
        effective_dock_width, DOCK_DEFAULT_WIDTH, DOCK_MAX_VIEWPORT_FRACTION, DOCK_MAX_WIDTH,
        DOCK_MIN_WIDTH,
    };

    // The gallery copies these, being in a crate Stage's cannot be a dependency of.
    assert_eq!(gallery::DOCK_DEFAULT_WIDTH, DOCK_DEFAULT_WIDTH);
    assert_eq!(gallery::DOCK_MIN_WIDTH, DOCK_MIN_WIDTH);
    assert_eq!(gallery::DOCK_MAX_WIDTH, DOCK_MAX_WIDTH);
    assert_eq!(
        gallery::DOCK_MAX_VIEWPORT_FRACTION,
        DOCK_MAX_VIEWPORT_FRACTION
    );
    // Every viewport width from nothing to past where the dock stops growing, by quarters of
    // a pixel, and the widths that are not widths.
    let mut checked = 0;
    let mut distinct = std::collections::BTreeSet::new();
    for quarter in 0..=(4 * 4096) {
        let viewport = quarter as f32 / 4.0;
        let stage = effective_dock_width(DOCK_DEFAULT_WIDTH, viewport);
        assert_eq!(
            gallery::dock_width_for(viewport),
            stage,
            "viewport {viewport}"
        );
        distinct.insert(stage.to_bits());
        checked += 1;
    }
    for odd in [-1.0, -1440.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let stage = effective_dock_width(DOCK_DEFAULT_WIDTH, odd);
        assert_eq!(gallery::dock_width_for(odd), stage, "viewport {odd}");
        checked += 1;
    }
    assert_eq!(checked, 4 * 4096 + 1 + 5);
    assert!(
        distinct.len() > 500,
        "the sweep crosses the narrow range where the width follows the viewport"
    );
}
