//! Tests of what the examples decide without a device or a Stage: how `ui_gallery` runs a
//! helper program (`examples/ui_gallery/process.rs`, included here by path), and the dock
//! width the gallery's scenes are laid out with against the one Stage computes.

#[cfg(unix)]
#[path = "../examples/ui_gallery/process.rs"]
mod gallery_process;

#[cfg(unix)]
#[test]
fn a_gallery_helper_that_prints_more_than_a_pipe_holds_is_read_and_not_waited_out() {
    use std::time::{Duration, Instant};

    use gallery_process::output_within;

    let limit = Duration::from_secs(20);
    // 300 000 bytes: several times a pipe's buffer. A reader that waits for the exit first
    // never gets it, and the helper is killed at the limit with nothing returned.
    let started = Instant::now();
    let big = output_within(
        "sh",
        &["-c", "head -c 300000 /dev/zero | tr '\\0' 'x'"],
        None,
        limit,
    )
    .expect("the whole output");
    assert_eq!(big.len(), 300_000);
    assert!(big.bytes().all(|b| b == b'x'));
    assert!(
        started.elapsed() < limit / 2,
        "it was read as it came, not after the limit: {:?}",
        started.elapsed()
    );
    // What it prints is trimmed, and it runs where it is told to.
    assert_eq!(
        output_within("sh", &["-c", "echo ' two words '"], None, limit).as_deref(),
        Some("two words")
    );
    let tmp = std::env::temp_dir();
    let here = output_within("pwd", &["-P"], Some(&tmp), limit).expect("pwd");
    assert_eq!(
        std::path::Path::new(&here),
        tmp.canonicalize().unwrap().as_path()
    );
    // A helper that fails, is missing, or outstays its limit gives nothing; the last is
    // killed, and soon.
    assert_eq!(
        output_within("sh", &["-c", "echo x; exit 3"], None, limit),
        None
    );
    assert_eq!(
        output_within("no-such-program-here", &[], None, limit),
        None
    );
    let started = Instant::now();
    let short = Duration::from_millis(300);
    assert_eq!(output_within("sleep", &["30"], None, short), None);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "killed at its limit"
    );
}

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
