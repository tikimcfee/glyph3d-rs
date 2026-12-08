use super::*;
use crate::launch_config::PresentMode;
use clap::CommandFactory;
use glyph_engine::ops::Op;
use glyph_engine::SceneChoice;
use glyph_scene_data::{parse_verb, PickCommand, Verb, VERB_HEADS};
use glyph_text::fold;
use std::path::PathBuf;

fn try_parse(args: &[&str]) -> Result<Cli, clap::Error> {
    let argv = std::iter::once("glyph3d-native").chain(args.iter().copied());
    let matches = Cli::command().try_get_matches_from(argv)?;
    Ok(parse_cli_from(matches).unwrap_or_else(|e| panic!("launch config: {e}")))
}

fn parse(args: &[&str]) -> Cli {
    try_parse(args).unwrap_or_else(|e| panic!("parse failed: {e}"))
}

#[test]
fn defaults_match_old_parser() {
    let cli = parse(&[]);
    assert!(cli.screenshot.is_none());
    assert_eq!(cli.frames, None);
    assert!(!cli.demo);
    assert!(cli.render_file.is_none());
    assert_eq!(cli.copies, 1);
    assert_eq!(cli.zoom, 1.0);
    assert!(cli.emoji_sheet.is_none());
    assert!(cli.load_repo.is_none());
    // The DEFAULT is `hyper` (pure-Rust parallel direct engine).
    assert_eq!(cli.repo_engine, glyph_layout::repo::Strategy::Hyper);
    // THE DEFAULT THE SCREENSHOT BASELINES DEPEND ON. A change here moves
    // repo-wide.png and repo-zoom.png, so it is pinned in the CLI layer too
    // and not only in RepoParams::default.
    assert_eq!(cli.wrap_mode, fold::WrapMode::Back);
    assert_eq!(parse_wrap_mode("back"), fold::WrapMode::Back);
    // ...and the non-default is still reachable and still spelled the same.
    assert_eq!(parse_wrap_mode("down"), fold::WrapMode::Down);
    // Same standing as wrap_mode: the wrap staircase's pitch moves the
    // same baselines (repo-wide renders the staircase), so the CLI layer
    // pins the default too, not only RepoParams::default (repo.rs).
    assert_eq!(cli.z_wrap_spacing, 0.15);
    // The sequence pass: cluster is the default (since 2026-09-22); leader
    // is the reachable other spelling, and the emoji view pins it by hand.
    assert_eq!(cli.cluster_mode, fold::ClusterMode::Cluster);
    assert_eq!(parse_cluster_mode("cluster"), fold::ClusterMode::Cluster);
    assert_eq!(parse_cluster_mode("leader"), fold::ClusterMode::Leader);
    // Tab stops (2026-10-11): no flag, so the config's one cell — the
    // layout every golden view is taken under.
    assert!(cli.tab_width.is_none());
    assert_eq!(cli.resolved_tab_width(), fold::TabWidth::ONE_CELL);
    assert_eq!(cli.layout_mode, glyph_layout::repo::RepoLayoutMode::Shelf);
    assert_eq!(
        parse_layout_mode("shelf"),
        glyph_layout::repo::RepoLayoutMode::Shelf
    );
    assert_eq!(
        parse_layout_mode("carrel"),
        glyph_layout::repo::RepoLayoutMode::Carrel
    );
    assert!(cli.focus_file.is_none());
    assert!(!cli.repo_scan_only);
    assert!(!cli.no_cull);
    assert_eq!(cli.field_mode, glyph_field::GlyphFieldMode::Derived);
    assert!(!cli.no_ui);
    assert!(!cli.no_greeking);
    assert!(!cli.greek_pure);
    assert!(!cli.greek_smooth);
    assert!(cli.text_detail_px.is_none());
    assert!(cli.launch_config.is_none());
    assert!(!cli.file_backgrounds);
    assert!(cli.file_bg_color.is_none());
    assert!(cli.show_glyphs_px.is_none());
    assert!(cli.screenshot_frame.is_none());
    assert!(cli.screenshot_out.is_none());
    assert!(cli.ops.is_empty());
    assert!(!cli.gpu_key);
    assert!(!cli.gpu_profile);
    // Fifo is the default because it is what every FPS figure before
    // 2026-09-07 was measured under; changing it would make old numbers
    // incomparable without saying so.
    assert_eq!(cli.present_mode, PresentMode::Fifo);
    #[cfg(feature = "wgpu")]
    assert_eq!(parse_present_mode("fifo"), wgpu::PresentMode::Fifo);
}

#[test]
fn scalar_flags_parse() {
    let cfg = std::env::temp_dir().join(format!("test_scalar_cfg_{}.toml", std::process::id()));
    std::fs::write(&cfg, "").expect("write temp config");
    let cli = parse(&[
        "--screenshot",
        "out.png",
        "--frames",
        "2",
        "--demo",
        "--copies",
        "3",
        "--zoom",
        "2.5",
        "--no-cull",
        "--no-ui",
        "--launch-config",
        cfg.to_str().unwrap(),
        "--file-backgrounds",
        "--file-bg-color",
        "0.15,0.15,0.20,0.80",
        "--show-glyphs-px",
        "2.0",
        "--text-detail-px",
        "12",
        "--load-repo",
        "fixtures/g-pick-repo",
        "--repo-engine",
        "batch",
        "--focus-file",
        "alpha",
        "--wrap-mode",
        "back",
        "--z-wrap-spacing",
        "0.6",
        "--cluster-mode",
        "cluster",
        "--layout-mode",
        "carrel",
        "--render-file",
        "src/main.rs",
        "--present-mode",
        "mailbox",
        "--gpu-key",
        "--gpu-profile",
        "--emoji-sheet",
        "sheets/other.bin",
    ]);
    assert_eq!(cli.emoji_sheet, Some(PathBuf::from("sheets/other.bin")));
    assert_eq!(cli.present_mode, PresentMode::Mailbox);
    #[cfg(feature = "wgpu")]
    assert_eq!(parse_present_mode("mailbox"), wgpu::PresentMode::Mailbox);
    assert!(cli.gpu_key);
    assert!(cli.gpu_profile);
    assert_eq!(cli.screenshot, Some(PathBuf::from("out.png")));
    assert_eq!(cli.frames, Some(2));
    assert!(cli.demo);
    assert_eq!(cli.copies, 3);
    assert_eq!(cli.zoom, 2.5);
    assert!(cli.no_cull);
    assert!(cli.no_ui);
    let _ = std::fs::remove_file(&cfg);
    assert_eq!(cli.launch_config, Some(cfg));
    assert!(cli.file_backgrounds);
    assert_eq!(cli.file_bg_color, Some([0.15, 0.15, 0.20, 0.80]));
    assert_eq!(cli.show_glyphs_px, Some(2.0));
    assert_eq!(cli.text_detail_px, Some(12.0));
    assert_eq!(cli.load_repo, Some(PathBuf::from("fixtures/g-pick-repo")));
    assert_eq!(cli.repo_engine, glyph_layout::repo::Strategy::Batched);
    assert_eq!(cli.wrap_mode, fold::WrapMode::Back);
    assert_eq!(cli.z_wrap_spacing, 0.6);
    assert_eq!(cli.cluster_mode, fold::ClusterMode::Cluster);
    assert_eq!(cli.layout_mode, glyph_layout::repo::RepoLayoutMode::Carrel);
    assert_eq!(cli.focus_file.as_deref(), Some("alpha"));
    assert_eq!(cli.render_file, Some(PathBuf::from("src/main.rs")));
}

/// An unknown mode is REFUSED at the boundary, not folded to the default.
/// A silent fallback would lay out mode A while the operator asked for B,
/// and nothing downstream could tell them apart from a correct mode-A run.
#[test]
fn an_unknown_wrap_mode_is_refused() {
    let text = match try_parse(&["--wrap-mode", "sideways"]) {
        Ok(_) => panic!("clap must refuse an unknown wrap mode"),
        Err(e) => e.to_string(),
    };
    assert!(
        text.contains("sideways"),
        "the error must name the bad value: {text}"
    );
}

/// Same rule as the wrap mode's: an unknown cluster mode is REFUSED at the
/// boundary, not folded to the default — a silent fallback would render
/// mode A while the operator believed they asked for B.
#[test]
fn an_unknown_cluster_mode_is_refused() {
    let text = match try_parse(&["--cluster-mode", "grapheme"]) {
        Ok(_) => panic!("clap must refuse an unknown cluster mode"),
        Err(e) => e.to_string(),
    };
    assert!(
        text.contains("grapheme"),
        "the error must name the bad value: {text}"
    );
}

/// `--tab-width N` (2026-10-11): parsed into the layout's type, carried
/// into the repo scene, the scan-only load, `--render-file`'s one-item load
/// and the oracle check, and a width
/// the layout cannot lay out is REFUSED at the boundary with the flag named.
#[test]
fn tab_width_parses_rides_along_and_refuses_what_cannot_lay_out() {
    let cli = parse(&["--load-repo", "fixtures/g-pick-repo", "--tab-width", "4"]);
    assert_eq!(cli.tab_width.map(fold::TabWidth::cells), Some(4));
    assert_eq!(cli.resolved_tab_width().cells(), 4);
    let CliCommand::Render(plan) = cli.action() else {
        panic!("a repo load renders")
    };
    let SceneChoice::Repo { tab_width, .. } = plan.choice else {
        panic!("--load-repo is a repo scene")
    };
    assert_eq!(
        tab_width.cells(),
        4,
        "the flag reaches the repo scene's recipe"
    );
    let cli = parse(&[
        "--load-repo",
        "fixtures/g-pick-repo",
        "--repo-scan-only",
        "--tab-width",
        "8",
    ]);
    let CliCommand::RepoScanOnly { params, .. } = cli.action() else {
        panic!("--repo-scan-only")
    };
    assert_eq!(params.tab_width.cells(), 8);
    // `--render-file` (a one-item repo load since 2026-10-11): its own
    // default, 4 cells (`[layout] render_file_tab_width_cells`), and the
    // flag overrides it as on a repo load.
    let cli = parse(&["--render-file", "fixtures/baseline-view.txt"]);
    let CliCommand::Render(plan) = cli.action() else {
        panic!("a file render renders")
    };
    let SceneChoice::Text { tab_width, .. } = plan.choice else {
        panic!("--render-file is a text scene")
    };
    assert_eq!(
        tab_width.cells(),
        4,
        "--render-file defaults to the stager's 4-cell stops"
    );
    let cli = parse(&[
        "--render-file",
        "fixtures/baseline-view.txt",
        "--tab-width",
        "2",
    ]);
    let CliCommand::Render(plan) = cli.action() else {
        panic!("a file render renders")
    };
    let SceneChoice::Text { tab_width, .. } = plan.choice else {
        panic!("--render-file is a text scene")
    };
    assert_eq!(tab_width.cells(), 2, "the flag reaches the file's recipe");
    let cli = parse(&["--hyper-oracle-check", "some/dir", "--tab-width", "3"]);
    let CliCommand::Fixture(FixtureTask::HyperOracle(_, _, tab_width)) = cli.action() else {
        panic!("--hyper-oracle-check")
    };
    assert_eq!(tab_width.cells(), 3);
    for bad in ["0", "65", "four"] {
        let text = match try_parse(&["--tab-width", bad]) {
            Ok(_) => panic!("clap must refuse --tab-width {bad}"),
            Err(e) => e.to_string(),
        };
        assert!(
            text.contains("tab-width") || text.contains("tab width"),
            "the error must name the flag: {text}"
        );
    }
}

/// Same rule: an unknown layout mode is REFUSED at the boundary.
#[test]
fn an_unknown_layout_mode_is_refused() {
    let text = match try_parse(&["--layout-mode", "grid"]) {
        Ok(_) => panic!("clap must refuse an unknown layout mode"),
        Err(e) => e.to_string(),
    };
    assert!(
        text.contains("grid"),
        "the error must name the bad value: {text}"
    );
}

/// `--color-mode` is RETIRED (2026-10-11, with the syntax heuristic: colour
/// arrives as byte spans), and refused like any unknown flag — `flat`, the
/// only behaviour left, included. A command line is retyped each time and
/// the refusal names the flag; a launch config, which outlives a command
/// line, still parses `color_mode = "flat"` (`launch_config.rs`).
#[test]
fn the_retired_color_mode_flag_is_refused() {
    for mode in ["flat", "syntax"] {
        let text = match try_parse(&["--color-mode", mode]) {
            Ok(_) => panic!("clap must refuse the retired --color-mode {mode}"),
            Err(e) => e.to_string(),
        };
        assert!(
            text.contains("--color-mode"),
            "the error must name the flag: {text}"
        );
    }
}

/// The field mode parses every spelling at the boundary and an unknown mode
/// is REFUSED with the value named.
#[test]
fn field_mode_parses_and_refuses_unknown() {
    assert_eq!(
        parse(&["--field-mode", "derived"]).field_mode,
        glyph_field::GlyphFieldMode::Derived
    );
    assert!(
        try_parse(&["--field-mode", "instanced"]).is_err(),
        "the Instanced field was retired on 2026-10-31"
    );
    assert!(
        try_parse(&["--field-mode", "visible"]).is_err(),
        "the Visible field was deleted on 2026-10-26"
    );
    assert_eq!(
        parse(&[]).field_mode,
        glyph_field::GlyphFieldMode::Derived,
        "the default is derived (2026-10-11)"
    );
    assert_eq!(
        parse(&[]).field_mode,
        glyph_field::GlyphFieldMode::default(),
        "clap's default is the enum's"
    );
    let text = match try_parse(&["--field-mode", "vertexy"]) {
        Ok(_) => panic!("clap must refuse an unknown field mode"),
        Err(e) => e.to_string(),
    };
    assert!(
        text.contains("vertexy"),
        "the error must name the bad value: {text}"
    );
    // The mode reaches the scene options as itself.
    let plan = match parse(&["--load-repo", ".", "--field-mode", "derived"]).action() {
        CliCommand::Render(plan) => plan,
        _ => panic!("a repo load renders"),
    };
    assert_eq!(
        plan.cull_opts.field_mode,
        glyph_field::GlyphFieldMode::Derived
    );
}

/// Out-of-domain spacing is REFUSED at the boundary with the flag and the
/// value named — not passed down to ItemParams::validate, whose panic
/// would say "z_step" and nothing about the command line. NaN is the
/// dangerous one (two NaN layouts compare bit-equal — see
/// ItemParams::validate); negative is a forward staircase no baseline
/// has ever rendered.
#[test]
fn an_out_of_domain_z_wrap_spacing_is_refused() {
    for bad in ["-0.1", "NaN", "inf", "abc"] {
        let text = match try_parse(&["--z-wrap-spacing", bad]) {
            Ok(_) => panic!("clap must refuse --z-wrap-spacing {bad}"),
            Err(e) => e.to_string(),
        };
        assert!(
            text.contains("--z-wrap-spacing"),
            "error must name the flag: {text}"
        );
    }
    // The boundary itself is in domain: 0 is the documented flat layout.
    let cli = parse(&["--z-wrap-spacing", "0"]);
    assert_eq!(cli.z_wrap_spacing, 0.0);
}

#[test]
fn repeated_scalar_flag_is_last_wins() {
    // The hand-rolled parser silently took the last occurrence.
    let cli = parse(&["--zoom", "2", "--zoom", "3"]);
    assert_eq!(cli.zoom, 3.0);
}

#[test]
fn op_stream_preserves_cli_order() {
    let cli = parse(&[
        "--pick-file",
        "alpha",
        "--pick-row",
        "4",
        "--pick-col",
        "4",
        "--verb",
        "recolor-line ff0000",
        "--cam-pose",
        "1",
        "2",
        "3",
        "30",
        "-10",
        "--pick-px",
        "100",
        "200",
        "--verb",
        "tint-cycle",
        "--pick-px",
        "300",
        "400",
        "--pick-file",
        "beta",
        "--verb",
        "hide-group",
    ]);
    assert_eq!(cli.ops.len(), 8);
    match &cli.ops[0] {
        Op::Pick(PickCommand::RowCol { file, row, col }) => {
            assert_eq!(file, "alpha");
            assert_eq!(*row, 4);
            assert_eq!(*col, 4);
        }
        _ => panic!("op[0] should be the upgraded RowCol pick"),
    }
    assert!(matches!(
        cli.ops[1],
        Op::Verb(Verb::RecolorLine(Some([255, 0, 0])))
    ));
    match &cli.ops[2] {
        Op::CamPose(p, yaw, pitch) => {
            assert_eq!(*p, [1.0, 2.0, 3.0]);
            assert!((yaw - 30f32.to_radians()).abs() < 1e-6);
            assert!((pitch - (-10f32).to_radians()).abs() < 1e-6);
        }
        _ => panic!("op[2] should be CamPose"),
    }
    assert!(matches!(
        cli.ops[3],
        Op::Pick(PickCommand::Pixel { x: 100.0, y: 200.0 })
    ));
    assert!(matches!(cli.ops[4], Op::Verb(Verb::TintCycle)));
    assert!(matches!(
        cli.ops[5],
        Op::Pick(PickCommand::Pixel { x: 300.0, y: 400.0 })
    ));
    assert!(matches!(&cli.ops[6], Op::Pick(PickCommand::File(f)) if f == "beta"));
    assert!(matches!(&cli.ops[7], Op::Verb(Verb::SetHidden(true))));
}

#[test]
fn pick_file_beta_is_in_stream() {
    let cli = parse(&[
        "--pick-px",
        "1",
        "2",
        "--pick-file",
        "beta",
        "--pick-row",
        "7",
    ]);
    assert_eq!(cli.ops.len(), 2);
    assert!(matches!(
        cli.ops[0],
        Op::Pick(PickCommand::Pixel { x: 1.0, y: 2.0 })
    ));
    match &cli.ops[1] {
        Op::Pick(PickCommand::RowCol { file, row, col }) => {
            assert_eq!(file, "beta");
            assert_eq!(*row, 7);
            assert_eq!(*col, 0);
        }
        _ => panic!("op[1] should be RowCol beta 7 0"),
    }
}

#[test]
fn pick_row_col_upgrade_semantics() {
    // Repeated upgrades mutate the same pick (row/col defaults 0).
    let cli = parse(&["--pick-file", "a", "--pick-row", "1", "--pick-row", "2"]);
    assert_eq!(cli.ops.len(), 1);
    match &cli.ops[0] {
        Op::Pick(PickCommand::RowCol { file, row, col }) => {
            assert_eq!(file, "a");
            assert_eq!(*row, 2);
            assert_eq!(*col, 0);
        }
        _ => panic!("expected RowCol"),
    }
    let cli = parse(&["--pick-file", "a", "--pick-col", "5", "--pick-row", "3"]);
    match &cli.ops[0] {
        Op::Pick(PickCommand::RowCol { row, col, .. }) => {
            assert_eq!(*row, 3);
            assert_eq!(*col, 5);
        }
        _ => panic!("expected RowCol"),
    }
    // No row/col: plain File pick survives.
    let cli = parse(&["--pick-file", "a"]);
    assert!(matches!(&cli.ops[0], Op::Pick(PickCommand::File(f)) if f == "a"));
}

#[test]
#[should_panic(expected = "--pick-row/--pick-col must follow --pick-file")]
fn pick_row_without_pick_file_panics() {
    parse(&["--pick-row", "1"]);
}

#[test]
#[should_panic(expected = "--pick-row/--pick-col must follow --pick-file")]
fn pick_row_after_verb_panics() {
    parse(&[
        "--pick-file",
        "a",
        "--verb",
        "tint-cycle",
        "--pick-row",
        "1",
    ]);
}

#[test]
fn carrel_window_flags_reach_the_session_choice() {
    // Every slider of the Carrel window has a flag (2026-10-24: the workdesk's
    // file-stack cap was the one without, hardcoded 20 at launch), so any
    // value a slider sets can be launched with.
    let options = |args: &[&str]| {
        let CliCommand::Render(plan) = parse(args).action() else {
            panic!("an --agent-session run renders")
        };
        let SceneChoice::AgentSession { layout_options, .. } = plan.choice else {
            panic!("an agent-session scene")
        };
        layout_options
    };
    let defaults = options(&["--agent-session", "/s.jsonl"]);
    assert_eq!(
        defaults,
        agent_scene::spatial_scene::CarrelLayoutOptions::default()
    );
    let set = options(&[
        "--agent-session",
        "/s.jsonl",
        "--deck-window-limit",
        "7",
        "--deck-scroll-offset",
        "2",
        "--desk-revision-limit",
        "9",
        "--max-file-stacks",
        "11",
    ]);
    assert_eq!(
        (
            set.deck_window_limit,
            set.deck_scroll_offset,
            set.desk_revision_limit,
            set.max_file_stacks
        ),
        (7, 2, 9, 11)
    );
}

#[test]
fn every_verb_head_is_one_parse_verb_knows() {
    // VERB_HEADS builds parse_verb's usage line and is what a host lists;
    // a head parse_verb does not match would answer with that usage line.
    for head in VERB_HEADS {
        if let Err(e) = parse_verb(head) {
            assert!(!e.contains("unknown/malformed"), "{head}: {e}");
        }
    }
    let usage = parse_verb("frobnicate").expect_err("an unknown head is refused");
    assert!(usage.ends_with(&VERB_HEADS.join("|")), "{usage}");
}

#[test]
fn unknown_flag_errors() {
    let err = try_parse(&["--bogus"]).err().expect("--bogus must fail");
    assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
}

#[test]
fn help_is_display_help() {
    // -h/--help surface as DisplayHelp via try_get_matches_from; the real
    // binary exits 0 through clap's default error exit path.
    let err = Cli::command()
        .try_get_matches_from(["glyph3d-native", "--help"])
        .unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
}

#[test]
fn repo_engine_rejects_bad_value() {
    assert!(try_parse(&["--repo-engine", "turbo"]).is_err());
}

#[test]
fn verb_error_messages_survive() {
    let err = parse_verb("frobnicate 1 2").expect_err("bad verb must fail");
    assert!(err.contains("unknown/malformed --verb"), "{err}");
    let err = parse_verb("nudge-glyph 1").expect_err("bad verb must fail");
    assert!(err.contains("bad/missing float at position 2"), "{err}");
    let err = parse_verb("tint-group zzzz").expect_err("bad verb must fail");
    assert!(err.contains("bad hex color"), "{err}");
    let err = try_parse(&["--verb", "frobnicate"])
        .err()
        .expect("bad verb must fail");
    assert!(
        err.to_string().contains("unknown/malformed --verb"),
        "{err}"
    );
}

#[test]
fn verb_defaults_and_forms() {
    assert!(matches!(
        parse_verb("recolor-glyph").unwrap(),
        Verb::RecolorGlyph(None)
    ));
    assert!(matches!(
        parse_verb("recolor-line").unwrap(),
        Verb::RecolorLine(None)
    ));
    assert!(matches!(
        parse_verb("nudge-glyph 1 2").unwrap(),
        Verb::NudgeGlyph(v) if v == [1.0, 2.0, 0.0]
    ));
    assert!(matches!(
        parse_verb("move-group 1 2 3").unwrap(),
        Verb::MoveGroup(v) if v == [1.0, 2.0, 3.0]
    ));
    // Every channel is asserted, and the literal is chosen so that no
    // channel can be right by accident. `ff0080` could not do this job:
    // 0xFF survives `& -> |`, 0x00 survives `>> -> <<`, and blue was never
    // checked at all — seven distinct mutations of the hex decoder hid
    // behind one badly-chosen colour, all of them invisible to the full
    // twelve-gate battery. 0x12/0x34/0x56 are distinct, and none is 0 or
    // 255, so a wrong mask, a wrong shift or a wrong divisor all move a
    // value this test reads.
    let Verb::TintGroup(v) = parse_verb("tint-group 123456").unwrap() else {
        panic!("tint-group did not parse to TintGroup");
    };
    assert!((v[0] - 18.0 / 255.0).abs() < 1e-6, "red channel: {v:?}");
    assert!((v[1] - 52.0 / 255.0).abs() < 1e-6, "green channel: {v:?}");
    assert!((v[2] - 86.0 / 255.0).abs() < 1e-6, "blue channel: {v:?}");

    // The explicit-colour form, which is what makes the `t.len() > 1`
    // arity checks falsifiable: with only the bare verb tested, `>` and `<`
    // both fall through to the default and the check is unobservable.
    assert!(matches!(
        parse_verb("recolor-glyph aabbcc").unwrap(),
        Verb::RecolorGlyph(Some([0xAA, 0xBB, 0xCC]))
    ));
    assert!(matches!(
        parse_verb("recolor-line 0a141e").unwrap(),
        Verb::RecolorLine(Some([0x0A, 0x14, 0x1E]))
    ));
    assert!(matches!(
        parse_verb("show-group").unwrap(),
        Verb::SetHidden(false)
    ));
    assert!(matches!(
        parse_verb("toggle-hidden").unwrap(),
        Verb::ToggleHidden
    ));
    assert!(matches!(
        parse_verb("scale-glyph 2.5").unwrap(),
        Verb::ScaleGlyph(s) if s == 2.5
    ));
    assert!(matches!(
        parse_verb("scale-group 0.5").unwrap(),
        Verb::ScaleGroup(s) if s == 0.5
    ));
}

/// The group-per-glyph verbs' CLI forms (2026-10-10): every channel of the
/// background colour is asserted with distinct non-0/255 bytes (the
/// `tint-group` lesson above), alpha defaults to 1 and parses when given, the
/// transform's scale defaults to 1, and malformed colours are refused.
#[test]
fn glyph_group_verb_forms() {
    let Verb::SetGlyphBackground(c) = parse_verb("set-glyph-background 123456").unwrap() else {
        panic!("set-glyph-background did not parse to SetGlyphBackground");
    };
    assert!((c[0] - 18.0 / 255.0).abs() < 1e-6, "red: {c:?}");
    assert!((c[1] - 52.0 / 255.0).abs() < 1e-6, "green: {c:?}");
    assert!((c[2] - 86.0 / 255.0).abs() < 1e-6, "blue: {c:?}");
    assert!((c[3] - 1.0).abs() < 1e-6, "alpha defaults to 1: {c:?}");
    let Verb::SetGlyphBackground(c) = parse_verb("set-glyph-background #12345678").unwrap() else {
        panic!("rrggbbaa form did not parse");
    };
    assert!((c[3] - 120.0 / 255.0).abs() < 1e-6, "alpha: {c:?}");
    assert!(
        parse_verb("set-glyph-background 1234").is_err(),
        "4 hex digits is neither form"
    );
    assert!(
        parse_verb("set-glyph-background").is_err(),
        "the colour is required"
    );

    let Verb::SetGlyphTransform(t, q, s) = parse_verb("set-glyph-transform 1 2 3").unwrap() else {
        panic!("set-glyph-transform did not parse");
    };
    assert_eq!(t, [1.0, 2.0, 3.0]);
    assert_eq!(q, [0.0, 0.0, 0.0, 1.0], "identity rotation");
    assert_eq!(s, [1.0, 1.0, 1.0], "scale defaults to 1");
    let Verb::SetGlyphTransform(_, _, s) = parse_verb("set-glyph-transform 1 2 3 2.5").unwrap()
    else {
        panic!("set-glyph-transform with scale did not parse");
    };
    assert_eq!(s, [2.5, 2.5, 2.5]);
    assert!(
        parse_verb("set-glyph-transform 1 2").is_err(),
        "three translation floats are required"
    );
    assert!(matches!(
        parse_verb("reset-glyph-group").unwrap(),
        Verb::ResetGlyphGroup
    ));
}

#[test]
fn screenshot_frame_flags_parse() {
    // Stage K (K6): the windowed capture pair parses together.
    let cli = parse(&[
        "--screenshot-frame",
        "90",
        "--screenshot-out",
        "/tmp/shot.png",
    ]);
    assert_eq!(cli.screenshot_frame, Some(90));
    assert_eq!(cli.screenshot_out, Some(PathBuf::from("/tmp/shot.png")));
    // They require each other.
    assert!(try_parse(&["--screenshot-frame", "90"]).is_err());
    assert!(try_parse(&["--screenshot-out", "/tmp/shot.png"]).is_err());
    // Windowed-only: clap rejects combining them with offscreen --screenshot.
    assert!(try_parse(&[
        "--screenshot",
        "out.png",
        "--screenshot-frame",
        "90",
        "--screenshot-out",
        "/tmp/s.png",
    ])
    .is_err());
}

#[test]
fn generate_flag_parses() {
    let cli = parse(&["--generate", "bash"]);
    assert_eq!(cli.generate, Some(clap_complete::Shell::Bash));
    assert!(try_parse(&["--generate", "tcsh"]).is_err());
}

#[test]
fn negative_numbers_in_cam_pose_and_pick_px() {
    // The old parser took the next raw tokens unconditionally; clap needs
    // allow_negative_numbers to match that for oblique camera repros.
    let cli = parse(&["--cam-pose", "-1", "-2", "-3", "-180", "-45"]);
    match &cli.ops[0] {
        Op::CamPose(p, yaw, pitch) => {
            assert_eq!(*p, [-1.0, -2.0, -3.0]);
            assert!((yaw - (-180f32).to_radians()).abs() < 1e-6);
            assert!((pitch - (-45f32).to_radians()).abs() < 1e-6);
        }
        _ => panic!("expected CamPose"),
    }
}

#[test]
fn missing_explicit_launch_config_is_an_error() {
    let argv = [
        "glyph3d-native",
        "--launch-config",
        "/nonexistent/launch_config.toml",
    ];
    let matches = Cli::command()
        .try_get_matches_from(argv)
        .expect("clap parse");
    let Err(err) = parse_cli_from(matches) else {
        panic!("a missing --launch-config must not load");
    };
    assert!(
        err.contains("/nonexistent/launch_config.toml"),
        "error should name the path: {err}"
    );
}

#[test]
fn launch_config_file_merging() {
    let tmp = std::env::temp_dir().join(format!("test_launch_cfg_{}.toml", std::process::id()));
    std::fs::write(
        &tmp,
        r#"
        file_backgrounds = true
        file_bg_color = [0.2, 0.3, 0.4, 0.9]
        show_glyphs_px = 3.5
        wrap_mode = "down"
        greeking = false
        "#,
    )
    .expect("write temp config");

    let cli = parse(&[
        "--launch-config",
        tmp.to_str().unwrap(),
        "--wrap-mode",
        "back",
    ]);
    let _ = std::fs::remove_file(&tmp);

    assert!(cli.file_backgrounds);
    assert_eq!(cli.file_bg_color, Some([0.2, 0.3, 0.4, 0.9]));
    assert_eq!(cli.show_glyphs_px, Some(3.5));
    assert!(cli.no_greeking);
    assert_eq!(cli.wrap_mode, fold::WrapMode::Back); // CLI flag overrode TOML config
}

#[test]
fn launch_config_greek_pure_merging() {
    let tmp =
        std::env::temp_dir().join(format!("test_launch_cfg_pure_{}.toml", std::process::id()));
    std::fs::write(
        &tmp,
        r#"
        greeking = true
        greek_pure = true
        text_detail_px = 15.0
        "#,
    )
    .expect("write temp config");

    let cli = parse(&["--launch-config", tmp.to_str().unwrap()]);
    let _ = std::fs::remove_file(&tmp);

    assert!(!cli.no_greeking);
    assert!(cli.greek_pure);
    assert_eq!(cli.text_detail_px, Some(15.0));
}

/// C26 (2026-10-10): `--lod-min-px` became `--show-glyphs-px` and
/// `--greek-onset-px` became `--text-detail-px`; the old flags and the old
/// launch_config keys still land in the new fields, and a flag still beats
/// the file.
#[test]
fn old_lod_flags_and_keys_are_aliases() {
    let cli = parse(&["--lod-min-px", "2", "--greek-onset-px", "12"]);
    assert_eq!(cli.show_glyphs_px, Some(2.0));
    assert_eq!(cli.text_detail_px, Some(12.0));

    let tmp = std::env::temp_dir().join(format!(
        "test_launch_cfg_lod_alias_{}.toml",
        std::process::id()
    ));
    std::fs::write(&tmp, "lod_min_px = 3.5\ngreek_onset_px = 15.0\n").expect("write temp config");
    let cli = parse(&["--launch-config", tmp.to_str().unwrap()]);
    assert_eq!(
        (cli.show_glyphs_px, cli.text_detail_px),
        (Some(3.5), Some(15.0))
    );
    let cli = parse(&[
        "--launch-config",
        tmp.to_str().unwrap(),
        "--show-glyphs-px",
        "0.5",
    ]);
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(
        (cli.show_glyphs_px, cli.text_detail_px),
        (Some(0.5), Some(15.0))
    );
}

#[test]
fn cli_action_dispatch_variants() {
    // 1. Completion
    let cli = parse(&["--generate", "bash"]);
    assert!(matches!(
        cli.action(),
        CliCommand::GenerateCompletion {
            shell: clap_complete::Shell::Bash
        }
    ));

    // 2. GpuInfo
    let cli = parse(&["--gpu-key"]);
    assert!(matches!(
        cli.action(),
        CliCommand::GpuInfo(GpuInfoMode::Key)
    ));
    let cli = parse(&["--gpu-profile"]);
    assert!(matches!(
        cli.action(),
        CliCommand::GpuInfo(GpuInfoMode::Profile)
    ));

    // 3. Fixture
    let cli = parse(&["--fixture-fold", "a.bin"]);
    assert!(matches!(
        cli.action(),
        CliCommand::Fixture(FixtureTask::Fold(_))
    ));
    let cli = parse(&["--hyper-oracle-check", "a.pipe.bin", "some/dir"]);
    match cli.action() {
        CliCommand::Fixture(FixtureTask::HyperOracle(paths, mode, tab_width)) => {
            assert_eq!(paths.len(), 2);
            assert_eq!(
                mode,
                glyph_text::fold::ClusterMode::Cluster,
                "the CLI default mode rides along"
            );
            assert_eq!(
                tab_width,
                glyph_text::fold::TabWidth::ONE_CELL,
                "the default tab width rides along"
            );
        }
        other => panic!("--hyper-oracle-check dispatched to {other:?}"),
    }

    // 4. RepoScanOnly
    let cli = parse(&["--load-repo", "some/dir", "--repo-scan-only"]);
    assert!(matches!(cli.action(), CliCommand::RepoScanOnly { .. }));

    // 5. Render: Demo
    let cli = parse(&["--demo"]);
    match cli.action() {
        CliCommand::Render(plan) => {
            assert!(matches!(plan.choice, SceneChoice::Demo));
            assert!(matches!(plan.target, RenderTarget::Windowed { .. }));
        }
        other => panic!("expected Render, got {other:?}"),
    }

    // 6. Render: Offscreen
    let cli = parse(&["--screenshot", "out.png", "--frames", "3"]);
    match cli.action() {
        CliCommand::Render(plan) => {
            assert!(matches!(plan.choice, SceneChoice::Text { .. }));
            match plan.target {
                RenderTarget::Offscreen { path, frames, .. } => {
                    assert_eq!(path, PathBuf::from("out.png"));
                    assert_eq!(frames, 3);
                }
                _ => panic!("expected Offscreen"),
            }
        }
        other => panic!("expected Render, got {other:?}"),
    }

    // 7. Render: Offscreen default frames (1)
    let cli = parse(&["--screenshot", "out.png"]);
    match cli.action() {
        CliCommand::Render(plan) => match plan.target {
            RenderTarget::Offscreen { frames, .. } => {
                assert_eq!(frames, 1);
            }
            _ => panic!("expected Offscreen"),
        },
        other => panic!("expected Render, got {other:?}"),
    }

    // 8. Default (no scene flag) with --frames: opens the wall in `rs-wall` and exits after N frames
    let cli = parse(&["--frames", "60"]);
    match cli.action() {
        CliCommand::Wall {
            pattern,
            namespace,
            frames,
            ..
        } => {
            assert!(!pattern);
            assert_eq!(namespace, "rs-wall");
            assert_eq!(frames, Some(60));
        }
        other => panic!("expected Wall on bare --frames, got {other:?}"),
    }

    // 9. Bare run (no arguments): opens the wall in `rs-wall`, identical to `--wall`
    let bare = parse(&[]);
    let explicit = parse(&["--wall"]);
    match (bare.action(), explicit.action()) {
        (
            CliCommand::Wall {
                emoji_sheet: sheet_a,
                pattern: pat_a,
                namespace: ns_a,
                extra_namespaces: extra_a,
                frames: frames_a,
            },
            CliCommand::Wall {
                emoji_sheet: sheet_b,
                pattern: pat_b,
                namespace: ns_b,
                extra_namespaces: extra_b,
                frames: frames_b,
            },
        ) => {
            assert_eq!(sheet_a, sheet_b);
            assert!(!pat_a);
            assert_eq!(pat_a, pat_b);
            assert_eq!(ns_a, "rs-wall");
            assert_eq!(ns_a, ns_b);
            assert_eq!(extra_a, vec!["agents"]);
            assert_eq!(extra_a, extra_b);
            assert_eq!(frames_a, None);
            assert_eq!(frames_a, frames_b);
        }
        other => panic!("expected Wall for both bare and --wall, got {other:?}"),
    }

    // 9b. --wall-extra-ns accepts comma-separated and repeated names, defaults to `agents`
    // (unless `--wall-ns agents`), and `--wall-extra-ns none` disables extra namespaces.
    let with_extra = parse(&[
        "--wall",
        "--wall-ns",
        "probe",
        "--wall-extra-ns",
        "probe2,probe3",
        "--wall-extra-ns",
        "agents",
    ]);
    match with_extra.action() {
        CliCommand::Wall {
            namespace,
            extra_namespaces,
            ..
        } => {
            assert_eq!(namespace, "probe");
            assert_eq!(extra_namespaces, vec!["probe2", "probe3", "agents"]);
        }
        other => panic!("expected Wall with extra_namespaces, got {other:?}"),
    }
    let with_none = parse(&["--wall", "--wall-extra-ns", "none"]);
    match with_none.action() {
        CliCommand::Wall {
            extra_namespaces, ..
        } => {
            assert!(
                extra_namespaces.is_empty(),
                "`--wall-extra-ns none` must disable default extra namespaces"
            );
        }
        other => panic!("expected Wall with no extra_namespaces, got {other:?}"),
    }
    let primary_agents = parse(&["--wall", "--wall-ns", "agents"]);
    match primary_agents.action() {
        CliCommand::Wall {
            extra_namespaces, ..
        } => {
            assert!(
                extra_namespaces.is_empty(),
                "`--wall-ns agents` must not duplicate `agents` as an extra namespace"
            );
        }
        other => panic!("expected Wall on agents ns, got {other:?}"),
    }

    // 10. Windowed glyph scene when a scene flag IS given (`--render-file` with `--frames`)
    let cli = parse(&["--render-file", "src/main.rs", "--frames", "1"]);
    match cli.action() {
        CliCommand::Render(plan) => {
            assert!(matches!(plan.choice, SceneChoice::Text { .. }));
            match plan.target {
                RenderTarget::Windowed { frames, .. } => assert_eq!(frames, Some(1)),
                _ => panic!("expected Windowed"),
            }
        }
        other => panic!("expected Render, got {other:?}"),
    }
}

#[cfg(all(feature = "windowed", target_os = "macos"))]
#[test]
fn macos_process_name_sets_nsprocessinfo_for_winit_menu() {
    crate::set_macos_process_name(crate::WALL_MACOS_APP_NAME);
    let got = objc2_foundation::NSProcessInfo::processInfo()
        .processName()
        .to_string();
    assert_eq!(got, crate::WALL_MACOS_APP_NAME);
}

#[test]
fn launch_config_frames_merging() {
    let tmp = std::env::temp_dir().join(format!(
        "test_launch_cfg_frames_{}.toml",
        std::process::id()
    ));
    std::fs::write(
        &tmp,
        r#"
        frames = 1
        "#,
    )
    .expect("write temp config");

    let cli = parse(&["--launch-config", tmp.to_str().unwrap()]);
    assert_eq!(cli.frames, Some(1));

    let cli_override = parse(&["--launch-config", tmp.to_str().unwrap(), "--frames", "5"]);
    assert_eq!(cli_override.frames, Some(5));

    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn screenshot_runs_never_discover_launch_config() {
    assert!(!discovers_launch_config(&parse(&[
        "--screenshot",
        "out.png",
        "--demo"
    ])));
    assert!(discovers_launch_config(&parse(&["--demo"])));
}

/// Every way a gate launches the binary without `--screenshot` is a check or
/// a measurement, and none reads a personal launch config (2026-10-10: a
/// saved field mode reddened a gate).
#[test]
fn check_runs_never_discover_launch_config() {
    for args in [
        &[
            "--load-repo",
            "r",
            "--repo-engine",
            "direct",
            "--repo-scan-only",
        ][..],
        &["--load-repo", "r", "--repo-scan-only"],
        &["--fixture-trie", "f"],
        &["--fixture-fold", "f"],
        &["--fixture-reference", "f"],
        &["--hyper-oracle-check", "f"],
        &["--gpu-key"],
        &["--gpu-profile"],
    ] {
        assert!(
            !discovers_launch_config(&parse(args)),
            "{args:?} must not read a personal launch config"
        );
    }
    assert!(
        discovers_launch_config(&parse(&["--load-repo", "r"])),
        "an interactive repo load does"
    );
}

/// C27 (2026-10-10): a scene typed on the command line is the scene. The
/// file's scene keys used to merge one by one, so its `load_repo` outranked
/// a typed `--render-file` (repo beats file in `Cli::action`).
#[test]
fn launch_config_scene_yields_to_a_typed_scene() {
    let tmp =
        std::env::temp_dir().join(format!("test_launch_cfg_scene_{}.toml", std::process::id()));
    std::fs::write(
        &tmp,
        "load_repo = \"/cfg/repo\"\nfocus_file = \"alpha\"\npresent_mode = \"mailbox\"\n",
    )
    .expect("write temp config");
    let cfg = tmp.to_str().unwrap();

    let from_file = parse(&["--launch-config", cfg]);
    assert_eq!(from_file.load_repo, Some(PathBuf::from("/cfg/repo")));
    assert_eq!(from_file.focus_file.as_deref(), Some("alpha"));

    let typed = parse(&["--launch-config", cfg, "--render-file", "x.rs"]);
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(
        typed.load_repo, None,
        "the file's repo must not outrank a typed --render-file"
    );
    assert_eq!(typed.render_file, Some(PathBuf::from("x.rs")));
    // Non-scene keys still apply.
    assert_eq!(typed.present_mode, PresentMode::Mailbox);
}

#[test]
fn wall_test_pattern_and_replay_flags_parse_and_validate() {
    let cli = parse(&[
        "--wall-test-pattern",
        "--screenshot",
        "wall.png",
        "--zoom",
        "2",
    ]);
    match cli.action() {
        CliCommand::WallTestPattern {
            screenshot,
            frames,
            zoom,
            ..
        } => {
            assert_eq!(screenshot, Some(PathBuf::from("wall.png")));
            assert_eq!(frames, 1);
            assert_eq!(zoom, 2.0);
        }
        other => panic!("expected WallTestPattern, got {other:?}"),
    }

    let cli = parse(&[
        "--wall-chrome-pattern",
        "--screenshot",
        "chrome.png",
        "--zoom",
        "0.14",
    ]);
    match cli.action() {
        CliCommand::WallChromePattern {
            screenshot,
            frames,
            zoom,
            ..
        } => {
            assert_eq!(screenshot, Some(PathBuf::from("chrome.png")));
            assert_eq!(frames, 1);
            assert!((zoom - 0.14).abs() < 1e-5);
        }
        other => panic!("expected WallChromePattern, got {other:?}"),
    }

    let cli = parse(&["--wall-golden", "split", "--screenshot", "split.png"]);
    match cli.action() {
        CliCommand::WallGolden {
            scene,
            screenshot,
            frames,
            ..
        } => {
            assert_eq!(scene, "split");
            assert_eq!(screenshot, Some(PathBuf::from("split.png")));
            assert_eq!(frames, 2);
        }
        other => panic!("expected WallGolden, got {other:?}"),
    }

    let cli = parse(&["--wall-replay", "session.vt"]);
    match cli.action() {
        CliCommand::WallReplay {
            file, cols, rows, ..
        } => {
            assert_eq!(file, PathBuf::from("session.vt"));
            assert_eq!((cols, rows), (80, 24));
        }
        other => panic!("expected WallReplay, got {other:?}"),
    }

    let cli = parse(&[
        "--wall-replay",
        "session.vt",
        "--wall-size",
        "132x43",
        "--screenshot",
        "out.png",
    ]);
    match cli.action() {
        CliCommand::WallReplay {
            file,
            cols,
            rows,
            screenshot,
            ..
        } => {
            assert_eq!(file, PathBuf::from("session.vt"));
            assert_eq!((cols, rows), (132, 43));
            assert_eq!(screenshot, Some(PathBuf::from("out.png")));
        }
        other => panic!("expected WallReplay, got {other:?}"),
    }

    for bad in ["0x24", "80x0", "80", "abcx24", "80x99999"] {
        let text = match try_parse(&["--wall-replay", "a.vt", "--wall-size", bad]) {
            Ok(_) => panic!("clap must refuse --wall-size {bad}"),
            Err(e) => e.to_string(),
        };
        assert!(
            text.contains("--wall-size"),
            "error must name the flag: {text}"
        );
    }
}

#[test]
fn runtime_asset_lookup_orders_explicit_then_bundle_then_repo() {
    let root = std::env::temp_dir().join(format!("glyph3d-asset-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);

    let missing_repo = root.join("missing-repo-assets");
    let app_macos = root.join("Glyph3D Wall.app/Contents/MacOS/glyph3d-native");
    let app_resources = root.join("Glyph3D Wall.app/Contents/Resources");
    std::fs::create_dir_all(app_macos.parent().unwrap()).unwrap();
    std::fs::create_dir_all(app_resources.join("atlas")).unwrap();
    std::fs::create_dir_all(app_resources.join("fonts")).unwrap();

    let bundled_sheet = app_resources.join("atlas/emoji-sheet.bin");
    let bundled_font = app_resources.join("fonts/Cousine-Regular.ttf");
    std::fs::write(&bundled_sheet, b"bundle-sheet").unwrap();
    std::fs::write(&bundled_font, b"bundle-font").unwrap();

    // 1. Explicit flag beats bundle Resources and repo checkout.
    let explicit = PathBuf::from("/custom/override-sheet.bin");
    assert_eq!(
        glyph_text::resolve_runtime_asset_with(
            Some(&explicit),
            Some(&app_macos),
            &missing_repo,
            "atlas/emoji-sheet.bin",
        ),
        explicit
    );
    let cli = parse(&["--emoji-sheet", "/custom/override-sheet.bin"]);
    match cli.action() {
        CliCommand::Wall { emoji_sheet, .. } => assert_eq!(emoji_sheet, explicit),
        other => panic!("expected Wall, got {other:?}"),
    }

    // 2. Inside a macOS .app bundle with no repo checkout, Contents/Resources wins.
    assert_eq!(
        glyph_text::resolve_runtime_asset_with(
            None,
            Some(&app_macos),
            &missing_repo,
            "atlas/emoji-sheet.bin",
        ),
        bundled_sheet
    );
    assert_eq!(
        glyph_text::resolve_runtime_asset_with(
            None,
            Some(&app_macos),
            &missing_repo,
            "fonts/Cousine-Regular.ttf",
        ),
        bundled_font
    );
    // Code-scene atlas files not placed in Contents/Resources/atlas still fall back to repo_assets.
    assert_eq!(
        glyph_text::resolve_runtime_asset_with(
            None,
            Some(&app_macos),
            &missing_repo,
            "atlas/codepoints.bin",
        ),
        missing_repo.join("atlas/codepoints.bin")
    );

    // 3. On Linux/XDG prefix installs (<prefix>/bin/glyph3d-native), <prefix>/share/glyph3d-wall wins.
    let xdg_exe = root.join("local/bin/glyph3d-native");
    let xdg_sheet = root.join("local/share/glyph3d-wall/atlas/emoji-sheet.bin");
    std::fs::create_dir_all(xdg_exe.parent().unwrap()).unwrap();
    std::fs::create_dir_all(xdg_sheet.parent().unwrap()).unwrap();
    std::fs::write(&xdg_sheet, b"xdg-sheet").unwrap();
    assert_eq!(
        glyph_text::resolve_runtime_asset_with(
            None,
            Some(&xdg_exe),
            &missing_repo,
            "atlas/emoji-sheet.bin",
        ),
        xdg_sheet
    );

    // 4. Unbundled dev binary (target/release/glyph3d-native) falls back to repo assets.
    let dev_exe = root.join("target/release/glyph3d-native");
    assert_eq!(
        glyph_text::resolve_runtime_asset_with(
            None,
            Some(&dev_exe),
            &missing_repo,
            "atlas/emoji-sheet.bin",
        ),
        missing_repo.join("atlas/emoji-sheet.bin")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wall_user_settings_come_from_config_and_cli_flags_override_one_run() {
    use super::args::parse_cli_from_with_user_config;
    use wall_core::live_config::WallCliOverrides;

    let dir = std::env::temp_dir().join(format!("g3d-cli-user-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let user_cfg = dir.join("config.toml");
    std::fs::write(
        &user_cfg,
        r#"
[wall]
namespace = "my-wall"
extra_namespaces = []
emoji_sheet = "/cfg/emoji.bin"
agent_teams = false
group_nest_depth = 5

[agent_cards]
deck_window_limit = 33
desk_revision_limit = 11
max_file_stacks = 17
"#,
    )
    .unwrap();

    // 1. Bare run inherits user config defaults cleanly (including explicit empty extra_namespaces).
    let m = Cli::command()
        .try_get_matches_from(["glyph3d-native"])
        .unwrap();
    let cli = parse_cli_from_with_user_config(m, Some(&user_cfg)).unwrap();
    assert_eq!(cli.wall_cli_overrides, WallCliOverrides::default());
    assert_eq!(cli.deck_window_limit, 33);
    assert_eq!(cli.desk_revision_limit, 11);
    assert_eq!(cli.max_file_stacks, 17);
    match cli.action() {
        CliCommand::Wall {
            namespace,
            extra_namespaces,
            emoji_sheet,
            ..
        } => {
            assert_eq!(namespace, "my-wall");
            assert!(
                extra_namespaces.is_empty(),
                "explicit `extra_namespaces = []` in config must disable default agents"
            );
            assert_eq!(emoji_sheet, PathBuf::from("/cfg/emoji.bin"));
        }
        other => panic!("expected Wall, got {other:?}"),
    }

    // 2. CLI flags override one run and record `wall_cli_overrides` so live reloads won't clobber them.
    let m2 = Cli::command()
        .try_get_matches_from([
            "glyph3d-native",
            "--wall-ns",
            "scratch",
            "--wall-extra-ns",
            "ops,agents",
            "--emoji-sheet",
            "/cli/emoji.bin",
            "--show-glyphs-px",
            "3.25",
            "--deck-window-limit",
            "7",
        ])
        .unwrap();
    let cli2 = parse_cli_from_with_user_config(m2, Some(&user_cfg)).unwrap();
    assert_eq!(
        cli2.wall_cli_overrides,
        WallCliOverrides {
            namespace: true,
            extra_namespaces: true,
            emoji_sheet: true,
            show_glyphs_px: true,
        }
    );
    assert_eq!(cli2.wall_runtime.style.show_glyphs_px, 3.25);
    assert_eq!(cli2.deck_window_limit, 7);
    assert_eq!(cli2.desk_revision_limit, 11);
    match cli2.action() {
        CliCommand::Wall {
            namespace,
            extra_namespaces,
            emoji_sheet,
            ..
        } => {
            assert_eq!(namespace, "scratch");
            assert_eq!(extra_namespaces, vec!["ops", "agents"]);
            assert_eq!(emoji_sheet, PathBuf::from("/cli/emoji.bin"));
        }
        other => panic!("expected Wall, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
