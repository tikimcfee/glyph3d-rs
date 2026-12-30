//! Tests of what the examples decide without a device or a Stage: `ui_gallery`'s manifest and
//! picture names and how it runs a helper program (`examples/ui_gallery/manifest.rs` and
//! `process.rs`, included here by path), and the dock width the gallery's scenes are laid out
//! with against the one Stage computes.

use serde_json::{json, Value};

#[path = "../examples/ui_gallery/manifest.rs"]
mod gallery_manifest;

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

use gallery_manifest::{
    check_picture_size, entry_name, picture_bytes, Manifest, Recorded, Variant, DEFAULT_SIZE,
    MAX_PICTURE_BYTES,
};

fn plain() -> Variant<'static> {
    Variant {
        size: DEFAULT_SIZE,
        family: None,
        weight: None,
        font_px: None,
        label: None,
    }
}

fn pictured(name: &str, size: [u32; 2]) -> Value {
    json!({ "name": name, "file": format!("{name}.png"), "crop_file": null, "rendered": true, "size": size })
}

fn unpictured(name: &str, size: [u32; 2]) -> Value {
    json!({ "name": name, "file": null, "crop_file": null, "rendered": false, "size": size })
}

#[test]
fn a_gallery_picture_of_another_size_or_font_has_a_name_of_its_own() {
    // The defaults keep the short name the docs give.
    assert_eq!(
        entry_name("dock-workspace", "dark", 2, &plain()),
        "dock-workspace__dark__2x"
    );
    let labelled = Variant {
        label: Some("before"),
        ..plain()
    };
    assert_eq!(
        entry_name("dock-workspace", "dark", 1, &labelled),
        "dock-workspace__dark__1x__before"
    );
    // Every way a run can differ is in the name, so it cannot land on an earlier picture.
    let variants = [
        Variant {
            size: (800, 600),
            ..plain()
        },
        Variant {
            font_px: Some(13.0),
            ..plain()
        },
        Variant {
            font_px: Some(13.5),
            ..plain()
        },
        Variant {
            family: Some("cousine"),
            ..plain()
        },
        Variant {
            weight: Some(500.0),
            ..plain()
        },
        Variant {
            size: (800, 600),
            family: Some("cousine"),
            weight: Some(500.0),
            font_px: Some(13.0),
            label: Some("x"),
        },
    ];
    let names: Vec<String> = variants
        .iter()
        .map(|v| entry_name("palette-browse", "dark", 2, v))
        .collect();
    assert_eq!(
        names,
        [
            "palette-browse__dark__2x__800x600",
            "palette-browse__dark__2x__13px",
            "palette-browse__dark__2x__13.5px",
            "palette-browse__dark__2x__cousine",
            "palette-browse__dark__2x__w500",
            "palette-browse__dark__2x__800x600__cousine__w500__13px__x",
        ]
    );
    let mut all = names.clone();
    all.push(entry_name("palette-browse", "dark", 2, &plain()));
    all.sort();
    all.dedup();
    assert_eq!(all.len(), variants.len() + 1, "no two looks share a name");
}

#[test]
fn a_gallery_run_that_draws_nothing_leaves_pictured_entries_alone() {
    let mut manifest = Manifest::default();
    let name = "dock-workspace__dark__2x";
    assert_eq!(
        manifest.record(name, pictured(name, [1440, 900]), true),
        Recorded::Written
    );
    assert!(manifest.has_picture(name));

    // --no-render into the same directory: the picture is on disk, its entry stays.
    assert_eq!(
        manifest.record(name, unpictured(name, [1440, 900]), false),
        Recorded::KeptPictured
    );
    assert_eq!(
        manifest.entries[name]["file"],
        "dock-workspace__dark__2x.png"
    );
    assert_eq!(manifest.entries[name]["rendered"], true);

    // A name with no picture yet takes the unpictured entry, and a later one replaces that.
    let other = "dock-workspace__dark__1x";
    assert_eq!(
        manifest.record(other, unpictured(other, [1440, 900]), false),
        Recorded::Written
    );
    assert!(!manifest.has_picture(other));
    assert_eq!(
        manifest.record(other, unpictured(other, [1440, 900]), false),
        Recorded::Written
    );
    // A render replaces either kind: its files just replaced the old ones.
    assert_eq!(
        manifest.record(other, pictured(other, [1440, 900]), true),
        Recorded::Written
    );
    assert_eq!(
        manifest.record(name, pictured(name, [1440, 900]), true),
        Recorded::Written
    );

    // Another size or font is another name, so nothing of the first run is touched at all.
    let small = entry_name(
        "dock-workspace",
        "dark",
        2,
        &Variant {
            size: (800, 600),
            ..plain()
        },
    );
    assert_ne!(small, name);
    manifest.record(&small, unpictured(&small, [800, 600]), false);
    assert_eq!(manifest.entries[name]["size"], json!([1440, 900]));
    assert_eq!(manifest.entries.len(), 3);
}

#[test]
fn a_gallery_manifest_stays_true_through_a_failed_picture_and_a_round_trip() {
    let mut manifest = Manifest::default();
    for name in ["a__dark__1x", "b__dark__1x", "c__dark__1x"] {
        manifest.record(name, pictured(name, [1440, 900]), true);
    }
    manifest
        .runs
        .push(json!({ "pictures": 3, "entries": ["a__dark__1x", "b__dark__1x", "c__dark__1x"] }));

    // A later run redraws a, then fails while writing b: b's files are not known any more.
    manifest.record("a__dark__1x", pictured("a__dark__1x", [1440, 900]), true);
    manifest.forget_picture("b__dark__1x", "cannot write b__dark__1x.png: disk full");
    manifest.runs.push(json!({
        "pictures": 1,
        "entries": ["a__dark__1x"],
        "error": "b__dark__1x: cannot write b__dark__1x.png: disk full",
    }));
    assert!(manifest.has_picture("a__dark__1x"));
    assert!(!manifest.has_picture("b__dark__1x"));
    assert!(manifest.has_picture("c__dark__1x"), "c was not touched");
    let b = &manifest.entries["b__dark__1x"];
    assert_eq!(b["rendered"], false);
    assert!(b["file"].is_null() && b["crop_file"].is_null());
    assert!(b["error"].as_str().unwrap().contains("disk full"));

    // What is written reads back as the same manifest, with the head's fields on top.
    let head = json!({ "git_rev": "abc1234", "git_dirty": false, "adapter": null });
    let written = manifest.to_value(&head);
    assert_eq!(written["tool"], "ui_gallery");
    assert_eq!(written["version"], 1);
    assert_eq!(written["git_rev"], "abc1234");
    assert_eq!(written["runs"].as_array().unwrap().len(), 2);
    let names: Vec<&str> = written["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a__dark__1x", "b__dark__1x", "c__dark__1x"]);
    let text = serde_json::to_string_pretty(&written).unwrap();
    assert_eq!(Manifest::parse(&text), Some(manifest));
    // Something else in the file is not taken for a manifest.
    assert_eq!(Manifest::parse("[1, 2]"), None);
    assert_eq!(Manifest::parse("not json"), None);
    assert_eq!(Manifest::parse("{}"), Some(Manifest::default()));
}

#[test]
fn a_gallery_manifest_is_replaced_whole_on_disk() {
    let dir = std::env::temp_dir().join(format!("ui-gallery-manifest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("manifest.json");
    assert_eq!(Manifest::read(&path), Manifest::default(), "none yet");

    let mut manifest = Manifest::default();
    manifest.record("a__dark__1x", pictured("a__dark__1x", [1440, 900]), true);
    let head = json!({ "git_rev": "abc1234" });
    let write = |m: &Manifest| {
        let text = serde_json::to_string_pretty(&m.to_value(&head)).unwrap() + "\n";
        // As the example writes it: a temporary file renamed over the manifest.
        local_sock::write_atomic(&path, text.as_bytes()).unwrap();
    };
    write(&manifest);
    assert_eq!(Manifest::read(&path), manifest);
    manifest.record("b__dark__1x", pictured("b__dark__1x", [1440, 900]), true);
    write(&manifest);
    assert_eq!(Manifest::read(&path), manifest);
    let left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        left,
        ["manifest.json"],
        "no temporary file is left beside it"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_gallery_picture_over_the_cap_needs_to_be_asked_for() {
    // What a run draws by default, and a 4K viewport at 2x, pass unasked.
    assert_eq!(picture_bytes((1440, 900), 2), 2880 * 1800 * 4);
    for (size, scale) in [((1440, 900), 1), ((1440, 900), 2), ((3840, 2160), 2)] {
        assert!(picture_bytes(size, scale) <= MAX_PICTURE_BYTES);
        assert_eq!(check_picture_size(size, scale, false), Ok(()));
    }
    // The largest viewport at 2x is a gibibyte of pixels: refused, with the way to ask.
    assert_eq!(picture_bytes((8192, 8192), 2), 1 << 30);
    let err = check_picture_size((8192, 8192), 2, false).unwrap_err();
    assert!(
        err.contains("1024 MiB") && err.contains("--allow-large-pictures"),
        "{err}"
    );
    assert!(check_picture_size((8192, 8192), 1, false).is_err());
    assert!(check_picture_size((4096, 4096), 2, false).is_err());
    assert_eq!(check_picture_size((8192, 8192), 2, true), Ok(()));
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
