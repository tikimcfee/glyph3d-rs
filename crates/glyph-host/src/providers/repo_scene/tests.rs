use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use glyph_engine::scene::SceneKey;
use glyph_engine::{RepoWalkError, RepoWalkLimits, SceneChoice};
use glyph_layout::repo::{RepoParams, Strategy};
use glyph_port::{
    CompositorMessage, ContentKind, Modifiers, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceProvider,
};
use glyph_wm::{ConfigureSerial, SurfaceId, WindowConfigure, WindowStateFlags};

use super::runtime::stage_repo_scene_choice;
use super::test_support::{RecordedEvents, SpyScene, TempTree};
use super::*;

#[test]
fn scene3d_provider_routes_keys_drag_look_scroll_click_and_configure() {
    let log = Arc::new(Mutex::new(RecordedEvents::default()));
    let spy = SpyScene {
        log: Arc::clone(&log),
        counts: None,
    };
    let mut provider = Scene3DProvider::from_scene_for_test(
        SurfaceId(5),
        42,
        "Test 3D",
        Box::new(spy),
        (800, 600),
    );
    assert_eq!(provider.meta().kind, ContentKind::Scene3D);
    assert_eq!(provider.meta().initial_depth, DEFAULT_SCENE_DEPTH);

    // Configure updates expect_px and triggers ack on poll.
    provider.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(5),
        configure: WindowConfigure {
            serial: ConfigureSerial(9),
            width: 1024.0,
            height: 768.0,
            depth: DEFAULT_SCENE_DEPTH,
            flags: WindowStateFlags::default(),
        },
    });
    let desc = provider.external_texture().expect("external_texture");
    assert_eq!(desc.texture_id, 42);
    assert_eq!(desc.expect_px, (1024, 768));

    // WASD fly key press + focus loss auto-releases latched fly keys.
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(5),
        event: SurfaceInput::Key {
            key: "KeyW".to_owned(),
            code: Some("KeyW".to_owned()),
            text: Some("w".to_owned()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        },
    });
    assert!(provider.is_animating());

    // Scroll
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(5),
        event: SurfaceInput::Scroll {
            dx: 0.0,
            dy: 2.5,
            x: 100.0,
            y: 100.0,
            mods: Modifiers::default(),
        },
    });

    // Left-click without drag -> on_click
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(5),
        event: SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 120.0,
            y: 80.0,
            mods: Modifiers::default(),
        },
    });
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(5),
        event: SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 120.0,
            y: 80.0,
            mods: Modifiers::default(),
        },
    });

    // Drag -> on_mouse_look (no click on release)
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(5),
        event: SurfaceInput::PointerButton {
            button: MouseButton::Right,
            pressed: true,
            x: 200.0,
            y: 200.0,
            mods: Modifiers::default(),
        },
    });
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(5),
        event: SurfaceInput::PointerMotion {
            x: 225.0,
            y: 210.0,
            mods: Modifiers::default(),
        },
    });
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(5),
        event: SurfaceInput::PointerButton {
            button: MouseButton::Right,
            pressed: false,
            x: 225.0,
            y: 210.0,
            mods: Modifiers::default(),
        },
    });

    let msgs = provider.poll(1.0 / 60.0);
    assert!(msgs.iter().any(|m| matches!(
        m,
        SurfaceMessage::Commit {
            ack_configure: Some(ConfigureSerial(9)),
            ..
        }
    )));

    // Losing focus releases held W key.
    provider.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(5),
        focused: false,
    });

    let rec = log.lock().expect("lock");
    assert_eq!(rec.keys, vec![(SceneKey::W, true), (SceneKey::W, false)]);
    assert_eq!(rec.scrolls, vec![2.5]);
    assert_eq!(rec.clicks, vec![(120.0, 80.0)]);
    assert_eq!(rec.looks, vec![(25.0, 10.0)]);
    assert_eq!(rec.ticks, 1);
}

#[test]
fn fly_keys_track_physical_code_across_shift_release_and_non_latin() {
    let log = Arc::new(Mutex::new(RecordedEvents::default()));
    let scene = Box::new(SpyScene {
        log: Arc::clone(&log),
        counts: None,
    });
    let mut provider =
        Scene3DProvider::from_scene_for_test(SurfaceId(6), 11, "test", scene, (320, 240));

    // Press lowercase "w" with physical code "KeyW", then release uppercase "W" (Shift held).
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(6),
        event: SurfaceInput::Key {
            key: "w".to_owned(),
            code: Some("KeyW".to_owned()),
            text: Some("w".to_owned()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        },
    });
    assert!(provider.is_animating());

    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(6),
        event: SurfaceInput::Key {
            key: "W".to_owned(),
            code: Some("KeyW".to_owned()),
            text: None,
            pressed: false,
            repeat: false,
            mods: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        },
    });
    // Clear one-shot dirty flag (no GPU render in unit test); held_fly_keys must now be empty.
    provider.dirty = false;
    assert!(
        !provider.is_animating(),
        "releasing W while Shift is held must unlatch KeyW"
    );

    // Non-Latin logical key with physical code "KeyA" still maps to SceneKey::A.
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(6),
        event: SurfaceInput::Key {
            key: "ф".to_owned(),
            code: Some("KeyA".to_owned()),
            text: Some("ф".to_owned()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        },
    });
    assert!(provider.is_animating());
    let rec = log.lock().expect("lock");
    assert_eq!(
        rec.keys,
        vec![
            (SceneKey::W, true),
            (SceneKey::W, false),
            (SceneKey::A, true)
        ]
    );
}

#[test]
fn preflight_refuses_home_root_and_oversized_trees_without_panicking() {
    let tmp = TempTree::new("limits");
    let fake_home = tmp.path.join("home");
    let repo = fake_home.join("dev").join("sample-repo");
    std::fs::create_dir_all(repo.join("src")).expect("create src");
    std::fs::create_dir_all(repo.join("target")).expect("create skipped target");
    std::fs::write(repo.join("src").join("a.rs"), "fn a() {}\n").expect("write a.rs");
    std::fs::write(repo.join("src").join("b.rs"), "fn b() {}\n").expect("write b.rs");
    std::fs::write(repo.join("src").join("ignored.bin"), [0u8; 64]).expect("write bin");
    std::fs::write(repo.join("target").join("gen.rs"), "fn skip() {}\n").expect("write target");
    let params = default_stage_repo_params();

    // Filesystem root is always refused.
    let root_err = walk_stage_repo_with_limits(
        Path::new("/"),
        Some(&fake_home),
        params,
        STAGE_REPO_WALK_LIMITS,
    )
    .err()
    .expect("filesystem root must be refused");
    assert!(
        root_err.contains("filesystem root"),
        "unexpected: {root_err}"
    );

    // $HOME is always refused even if it contains source files.
    let home_err =
        walk_stage_repo_with_limits(&fake_home, Some(&fake_home), params, STAGE_REPO_WALK_LIMITS)
            .err()
            .expect("home directory must be refused");
    assert!(
        home_err.contains("home directory"),
        "unexpected: {home_err}"
    );

    // Normal repo passes and skips `target/` and `.bin`.
    let (_, ok) = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 10,
            max_bytes: 1024,
            max_dirs: 10,
        },
    )
    .expect("normal small repo must pass preflight");
    assert_eq!(ok.walk.files.len(), 2);
    assert_eq!(ok.walk.total_bytes, 20);

    // File-count cap triggers fast Err.
    let files_err = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 1,
            max_bytes: 1024,
            max_dirs: 10,
        },
    )
    .err()
    .expect("exceeding max_files must return Err");
    assert!(
        files_err.contains("source files"),
        "unexpected: {files_err}"
    );

    // Byte-count cap triggers fast Err.
    let bytes_err = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 10,
            max_bytes: 15,
            max_dirs: 10,
        },
    )
    .err()
    .expect("exceeding max_bytes must return Err");
    assert!(
        bytes_err.contains("preflight limit"),
        "unexpected: {bytes_err}"
    );

    // Dir-count cap triggers fast Err.
    let dirs_err = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 10,
            max_bytes: 1024,
            max_dirs: 1,
        },
    )
    .err()
    .expect("exceeding max_dirs must return Err");
    assert!(dirs_err.contains("directories"), "unexpected: {dirs_err}");
}

#[test]
fn resolve_default_repo_dir_stops_strictly_below_home_and_root() {
    let tmp = TempTree::new("gitroot");
    let fake_home = tmp.path.join("home");
    // Even if $HOME itself has a dotfiles `.git`, it must NEVER be auto-selected.
    std::fs::create_dir_all(fake_home.join(".git")).expect("create home .git");
    let downloads = fake_home.join("Downloads");
    std::fs::create_dir_all(&downloads).expect("create downloads");

    let repo_root = fake_home.join("dev").join("my-repo");
    let repo_sub = repo_root.join("crates").join("core");
    std::fs::create_dir_all(repo_root.join(".git")).expect("create repo .git");
    std::fs::create_dir_all(&repo_sub).expect("create repo subdir");

    let worktree = fake_home.join("dev").join("wt-repo");
    let worktree_sub = worktree.join("src");
    std::fs::create_dir_all(&worktree_sub).expect("create worktree subdir");
    std::fs::write(
        worktree.join(".git"),
        "gitdir: ../my-repo/.git/worktrees/wt\n",
    )
    .expect("write .git file");

    // Explicit --stage-repo always wins.
    let explicit = PathBuf::from("/explicit/repo");
    assert_eq!(
        resolve_default_repo_dir(Some(&explicit), Some(&downloads), Some(&fake_home)),
        Some(explicit)
    );

    // Inside a real git repo walks up to repo root.
    assert_eq!(
        resolve_default_repo_dir(None, Some(&repo_sub), Some(&fake_home)),
        Some(std::fs::canonicalize(&repo_root).unwrap())
    );

    // Worktree `.git` file is also recognized.
    assert_eq!(
        resolve_default_repo_dir(None, Some(&worktree_sub), Some(&fake_home)),
        Some(std::fs::canonicalize(&worktree).unwrap())
    );

    // Non-repo subdir under $HOME stops strictly below $HOME (ignores $HOME/.git).
    assert_eq!(
        resolve_default_repo_dir(None, Some(&downloads), Some(&fake_home)),
        None
    );

    // CWD == $HOME returns None even when $HOME/.git exists.
    assert_eq!(
        resolve_default_repo_dir(None, Some(&fake_home), Some(&fake_home)),
        None
    );

    // CWD == / returns None.
    assert_eq!(
        resolve_default_repo_dir(None, Some(Path::new("/")), Some(&fake_home)),
        None
    );
}

#[test]
fn single_pass_bounded_walk_enforces_path_guard_and_all_limits() {
    let tmp = TempTree::new("single-pass");
    let fake_home = tmp.path.join("home");
    let repo = fake_home.join("dev").join("sample-repo");
    std::fs::create_dir_all(repo.join("src").join("sub")).expect("create src/sub");
    std::fs::create_dir_all(repo.join("target")).expect("create skipped target");
    std::fs::write(repo.join("src").join("a.rs"), "fn a() {}\n").expect("write a.rs");
    std::fs::write(repo.join("src").join("b.rs"), "fn b() {}\n").expect("write b.rs");
    std::fs::write(repo.join("src").join("sub").join("c.rs"), "fn c() {}\n").expect("write c.rs");
    std::fs::write(repo.join("src").join("ignored.bin"), [0u8; 64]).expect("write bin");
    std::fs::write(repo.join("target").join("gen.rs"), "fn skip() {}\n").expect("write target");

    let params = default_stage_repo_params();

    // Non-directory fails immediately in the cheap path guard.
    let not_dir_err =
        validate_stage_repo_path_with_home(&repo.join("src").join("a.rs"), Some(&fake_home))
            .expect_err("file path must be refused");
    assert!(not_dir_err.contains("not a directory"), "{not_dir_err}");

    // Filesystem root is refused with zero traversal.
    let root_err = walk_stage_repo_with_limits(
        Path::new("/"),
        Some(&fake_home),
        params,
        STAGE_REPO_WALK_LIMITS,
    )
    .err()
    .expect("filesystem root must be refused");
    assert!(root_err.contains("filesystem root"), "{root_err}");

    // $HOME is refused with zero traversal.
    let home_err =
        walk_stage_repo_with_limits(&fake_home, Some(&fake_home), params, STAGE_REPO_WALK_LIMITS)
            .err()
            .expect("home directory must be refused");
    assert!(home_err.contains("home directory"), "{home_err}");

    // Single-pass bounded walk succeeds and skips `target/` and `.bin`.
    let (canon, prefetched) = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 10,
            max_bytes: 1024,
            max_dirs: 10,
        },
    )
    .expect("valid small repo must succeed in single pass");
    assert_eq!(canon, std::fs::canonicalize(&repo).expect("canon repo"));
    assert_eq!(prefetched.walk.files.len(), 3);
    assert_eq!(prefetched.file_params.len(), 3);
    assert_eq!(prefetched.walk.total_bytes, 30);
    assert_eq!(prefetched.walk.dirs_visited, 3);

    // Exceeding max_files returns Stage preflight limit wording.
    let files_err = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 2,
            max_bytes: 1024,
            max_dirs: 10,
        },
    )
    .err()
    .expect("max_files=2 on 3 files must fail");
    assert!(files_err.contains("Stage preflight limit"), "{files_err}");
    assert!(files_err.contains("source files"), "{files_err}");

    // Exceeding max_bytes returns Stage preflight limit wording.
    let bytes_err = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 10,
            max_bytes: 20,
            max_dirs: 10,
        },
    )
    .err()
    .expect("max_bytes=20 on 30 B must fail");
    assert!(bytes_err.contains("Stage preflight limit"), "{bytes_err}");
    assert!(bytes_err.contains("source text"), "{bytes_err}");

    // Exceeding max_dirs returns Stage preflight limit wording.
    let dirs_err = walk_stage_repo_with_limits(
        &repo,
        Some(&fake_home),
        params,
        RepoWalkLimits {
            max_files: 10,
            max_bytes: 1024,
            max_dirs: 2,
        },
    )
    .err()
    .expect("max_dirs=2 on 3 dirs must fail");
    assert!(dirs_err.contains("Stage preflight limit"), "{dirs_err}");
    assert!(dirs_err.contains("directories"), "{dirs_err}");

    // MiB formatting threshold check.
    let mib_msg = format_stage_walk_error(RepoWalkError::TooManyBytes {
        path: repo,
        source_bytes: 600 * 1024 * 1024,
        max_bytes: 512 * 1024 * 1024,
    });
    assert!(mib_msg.contains(">512 MiB of source text"), "{mib_msg}");
}

#[test]
fn async_repo_load_types_are_send() {
    fn assert_send<T: Send>() {}
    assert_send::<StagedRepoPayload>();
    assert_send::<RepoLoadCompletion>();
}

#[test]
fn stage_repo_defaults_inherit_z_wrap_spacing_and_step_long_lines_in_negative_z() {
    let params = default_stage_repo_params();
    assert_eq!(params.z_wrap_spacing, RepoParams::default().z_wrap_spacing);
    assert_eq!(params.z_wrap_spacing, 0.5);

    // `build_repo_scene_and_renderer_from_prefetched`'s SceneChoice must stay in lockstep
    // with `default_stage_repo_params()`.
    let choice = stage_repo_scene_choice(Path::new("/tmp/stage-repo-choice"));
    match choice {
        SceneChoice::Repo {
            wrap_mode,
            z_wrap_spacing,
            cluster_mode,
            tab_width,
            layout_mode,
            ..
        } => {
            assert_eq!(wrap_mode, params.wrap_mode);
            assert_eq!(z_wrap_spacing, params.z_wrap_spacing);
            assert_eq!(cluster_mode, params.cluster_mode);
            assert_eq!(tab_width, params.tab_width);
            assert_eq!(layout_mode, params.layout_mode);
        }
        other => panic!("expected SceneChoice::Repo, got {other:?}"),
    }

    // Lay out a repo with a short line (<=100 cols), a 150-col line (2 wrap segments), and
    // a 250-col line (3 wrap segments) using Stage's default params and verify negative-Z
    // stepping by -0.5 per wrap segment (`CELL_HEIGHT_WORLD == 1.0`).
    let tmp = TempTree::new("z-wrap-step");
    let repo = tmp.path.join("repo");
    std::fs::create_dir_all(&repo).expect("create repo dir");
    std::fs::write(repo.join("short.rs"), format!("{}\n", "a".repeat(50))).expect("write short.rs");
    std::fs::write(repo.join("wrap1.rs"), format!("{}\n", "b".repeat(150)))
        .expect("write wrap1.rs");
    std::fs::write(repo.join("wrap2.rs"), format!("{}\n", "c".repeat(250)))
        .expect("write wrap2.rs");

    let loaded = glyph_engine::repo::try_load_repo_with_limits(
        &repo,
        &params,
        Strategy::Hyper,
        STAGE_REPO_WALK_LIMITS,
    )
    .expect("load wrapped test repo");

    let expected_step = glyph_text::text::CELL_HEIGHT_WORLD * params.z_wrap_spacing as f32;
    assert!((expected_step - 0.5).abs() < 1e-6);

    let file_named = |name: &str| {
        loaded
            .files
            .iter()
            .find(|f| f.rel_path == name)
            .unwrap_or_else(|| panic!("missing file view {name}"))
    };

    let short = file_named("short.rs");
    assert_eq!(short.item.z_step, f64::from(expected_step));
    assert_eq!(short.ink.min[2], 0.0);
    assert_eq!(short.ink.max[2], 0.0);

    let wrap1 = file_named("wrap1.rs");
    assert!(wrap1.ink.min[2] < 0.0, "150-col line must step into -Z");
    assert!(
        (wrap1.ink.min[2] - (-expected_step)).abs() < 1e-6,
        "150-col line (2 segments) expected ink.min[2] = {}, got {}",
        -expected_step,
        wrap1.ink.min[2]
    );
    assert_eq!(wrap1.ink.max[2], 0.0);

    let wrap2 = file_named("wrap2.rs");
    assert!(wrap2.ink.min[2] < 0.0, "250-col line must step into -Z");
    assert!(
        (wrap2.ink.min[2] - (-2.0 * expected_step)).abs() < 1e-6,
        "250-col line (3 segments) expected ink.min[2] = {}, got {}",
        -2.0 * expected_step,
        wrap2.ink.min[2]
    );
    assert_eq!(wrap2.ink.max[2], 0.0);
}

#[test]
fn hidden_scene3d_stops_ticking_and_committing_and_redraws_on_reveal() {
    let log = Arc::new(Mutex::new(RecordedEvents::default()));
    let spy = SpyScene {
        log: Arc::clone(&log),
        counts: None,
    };
    let mut provider = Scene3DProvider::from_scene_for_test(
        SurfaceId(9),
        99,
        "Hidden 3D",
        Box::new(spy),
        (640, 480),
    );

    // Initial visible poll ticks, animates, and emits Register + Commit.
    let init = provider.poll(0.016);
    assert!(init
        .iter()
        .any(|m| matches!(m, SurfaceMessage::Register { .. })));
    assert!(init
        .iter()
        .any(|m| matches!(m, SurfaceMessage::Commit { .. })));
    assert_eq!(log.lock().unwrap().ticks, 1);
    assert_eq!(log.lock().unwrap().animates, 1);

    // Press a fly key so the scene would keep dirtied while animating, then hide it.
    provider.handle_message(CompositorMessage::Input {
        surface: SurfaceId(9),
        event: SurfaceInput::Key {
            key: "w".to_owned(),
            code: Some("KeyW".to_owned()),
            text: None,
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        },
    });
    assert!(provider.is_animating());

    provider.handle_message(CompositorMessage::Visibility {
        surface: SurfaceId(9),
        visible: false,
    });
    assert!(!provider.is_visible());
    assert!(!provider.is_animating());

    // Clear dirty to simulate an already-rendered hidden surface, then poll repeatedly:
    // zero ticks, zero animates, zero commits.
    provider.dirty = false;
    for _ in 0..5 {
        let msgs = provider.poll(0.016);
        assert!(
            msgs.is_empty(),
            "hidden Scene3D must emit no Commit while hidden: {msgs:?}"
        );
    }
    assert_eq!(log.lock().unwrap().ticks, 1);
    assert_eq!(log.lock().unwrap().animates, 1);

    // Reveal marks dirty and resumes ticking + emitting Commit.
    provider.handle_message(CompositorMessage::Visibility {
        surface: SurfaceId(9),
        visible: true,
    });
    assert!(provider.is_visible());
    assert!(provider.dirty);
    let revealed = provider.poll(0.016);
    assert!(revealed
        .iter()
        .any(|m| matches!(m, SurfaceMessage::Commit { .. })));
    assert_eq!(log.lock().unwrap().ticks, 2);
    assert_eq!(log.lock().unwrap().animates, 2);

    // Idempotent Visibility(true) when already visible and clean must NOT re-dirty.
    provider.dirty = false;
    provider.handle_message(CompositorMessage::Visibility {
        surface: SurfaceId(9),
        visible: true,
    });
    assert!(!provider.dirty);
}
