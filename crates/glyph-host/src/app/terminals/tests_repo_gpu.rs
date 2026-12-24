//! GPU integration tests for asynchronous 3D Repo scene loading, cancellation, error
//! propagation, and shared glyph-atlas reload resilience.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use glyph_compose::StageCompositor;
use glyph_gpu::gpu::GpuContext;
use glyph_port::{CompositorMessage, SurfaceMessage};
use glyph_wm::WmAction;

use crate::app::control::tests::private_dir;
use crate::app::StageApp;
use crate::providers::repo_scene::STAGE_REPO_WALK_LIMITS;
use crate::providers::HostProvider;
use crate::state_store::WindowBindingKind;

fn make_sample_repo(parent: &Path, name: &str) -> PathBuf {
    let repo = parent.join(name);
    std::fs::create_dir_all(repo.join("src")).expect("mkdir src");
    std::fs::write(
        repo.join("src/main.rs"),
        "fn main() {\n    println!(\"hello async repo\");\n}\n",
    )
    .expect("write main.rs");
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn sum(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .expect("write lib.rs");
    repo
}

fn test_gpu_app_with_wake(scratch: &Path, gpu: &GpuContext) -> (StageApp, mpsc::Receiver<()>) {
    let (wake_tx, wake_rx) = mpsc::channel();
    let wake_tx = Arc::new(Mutex::new(wake_tx));
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = wake_tx.lock().unwrap_or_else(|e| e.into_inner()).send(());
    });
    let mut app = crate::app::control::tests::test_app_waking(scratch, wake);
    let compositor = StageCompositor::new(gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
    app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
    app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
    app.compositor = Some(compositor);
    (app, wake_rx)
}

#[test]
fn gpu_async_repo_load_completes_smoothly_and_wakes_event_loop() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("async-repo-ok");
    let repo_dir = make_sample_repo(&dir.0, "sample-repo");
    let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

    let after_walk_barrier = Arc::new(std::sync::Barrier::new(2));
    let barrier_clone = Arc::clone(&after_walk_barrier);
    let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
        if stage == "after_walk" {
            barrier_clone.wait();
        }
    });

    let (win_id, sid) = app
        .spawn_repo_scene_with_gpu(
            &gpu,
            repo_dir.clone(),
            None,
            STAGE_REPO_WALK_LIMITS,
            Some(stage_hook),
        )
        .expect("async spawn_repo_scene returns immediately");

    // Mid-load state: loading placeholder is visible, zero GPU texture yet, zero polling spin.
    assert_eq!(
        app.wm.windows.get(&win_id).expect("window").title,
        "Loading sample-repo..."
    );
    {
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
            panic!("expected Scene3D provider");
        };
        assert!(scene3d.is_loading());
        assert_eq!(scene3d.ready_title(), "3D: sample-repo");
        assert!(!scene3d.is_animating(), "loading window must not poll-spin");
        assert!(
            glyph_port::SurfaceProvider::external_texture(scene3d.as_ref()).is_none(),
            "loading placeholder exposes no GPU texture before completion"
        );
        // Mid-load resize configure is accepted and remembered for the first 3D frame.
        glyph_port::SurfaceProvider::handle_message(
            scene3d.as_mut(),
            CompositorMessage::Configure {
                surface: sid,
                configure: glyph_wm::WindowConfigure {
                    serial: glyph_wm::ConfigureSerial(7),
                    width: 640.0,
                    height: 480.0,
                    depth: crate::providers::repo_scene::DEFAULT_SCENE_DEPTH,
                    flags: glyph_wm::WindowStateFlags::default(),
                },
            },
        );
        let msgs = glyph_port::SurfaceProvider::poll(scene3d.as_mut(), 0.016);
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(glyph_wm::ConfigureSerial(7)),
                ..
            }
        )));
    }

    // State persistence mid-load records the clean ready title, never "Loading ...".
    let saved = app.build_stage_state();
    assert!(saved.bindings.iter().any(|b| matches!(
        &b.kind,
        WindowBindingKind::Repo3D { title, .. } if title == "3D: sample-repo"
    )));

    // Release worker after walk and wait deterministically on the event-loop wake channel.
    after_walk_barrier.wait();
    wake_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("worker must fire event-loop wake on completion");

    assert!(
        app.drain_pending_repo_loads_with_gpu(&gpu),
        "draining finished async repo load must mutate state"
    );
    assert_eq!(
        app.wm.windows.get(&win_id).expect("window").title,
        "3D: sample-repo"
    );
    assert!(
        app.diagnostics
            .notice()
            .is_none_or(|(label, _)| !label.starts_with("Loading ")),
        "loading notice must clear once 3D scene attaches"
    );

    let comp = app.compositor.as_mut().expect("compositor");
    let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
        panic!("expected ready Scene3D provider");
    };
    assert!(!scene3d.is_loading());
    let desc = glyph_port::SurfaceProvider::external_texture(scene3d.as_ref())
        .expect("ready scene exposes registered offscreen GPU texture");
    assert_eq!((desc.width, desc.height), (640, 480));
    assert!(scene3d.render_if_needed(&gpu, comp, 0.0));
    assert!(Arc::ptr_eq(
        comp.shared_atlas(),
        scene3d.shared_atlas().expect("shared atlas")
    ));
    assert!(Arc::ptr_eq(
        comp.shared_pipelines(),
        scene3d.shared_pipelines().expect("shared pipelines")
    ));
}

#[test]
fn gpu_async_repo_load_propagates_sync_path_and_background_limit_errors() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("async-repo-err");
    let repo_dir = make_sample_repo(&dir.0, "bounded-repo");
    let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

    // Missing directory fails synchronously before opening any window.
    let missing = dir.0.join("does-not-exist");
    let err = app
        .spawn_repo_scene_with_gpu(&gpu, missing, None, STAGE_REPO_WALK_LIMITS, None)
        .expect_err("nonexistent directory must fail synchronously");
    assert!(err.contains("not a directory"), "{err}");
    assert!(app.wm.windows.is_empty());
    assert_eq!(
        app.diagnostics.notice().map(|(l, _)| l).as_deref(),
        Some("REPO ERR: bad path")
    );

    // Over-limit repo (max_files=1 on 2-file repo) fails in the single-pass background walk,
    // wakes the event loop, closes the loading placeholder, and surfaces "REPO ERR: too large".
    let (win_id, sid) = app
        .spawn_repo_scene_with_gpu(
            &gpu,
            repo_dir,
            None,
            glyph_engine::RepoWalkLimits {
                max_files: 1,
                max_bytes: 1024 * 1024,
                max_dirs: 100,
            },
            None,
        )
        .expect("path guard passes and spawns background worker");
    assert!(app.wm.windows.contains_key(&win_id));
    assert!(app.providers.contains_key(&sid));

    wake_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("worker must wake event loop on bounded-walk error");
    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    app.drain_wm_effects();
    assert!(
        app.wm.windows.is_empty() && app.providers.is_empty(),
        "failed loading window must close cleanly"
    );
    assert_eq!(
        app.diagnostics.notice().map(|(l, _)| l).as_deref(),
        Some("REPO ERR: too large")
    );
}

#[test]
fn gpu_async_repo_load_mid_load_cancellation_drops_cleanly_with_zero_leak() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("async-repo-cancel");
    let repo_dir = make_sample_repo(&dir.0, "cancel-repo");
    let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

    // Case A: window closed BEFORE the worker exits its walk barrier.
    let entered_tx_pair = mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(entered_tx_pair.0));
    let release_pair = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_pair.1));
    let exited_pair = mpsc::channel::<()>();
    let exited_tx = Arc::new(Mutex::new(exited_pair.0));

    let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
        if stage == "before_walk" {
            let _ = entered_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(());
            let _ = release_rx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recv_timeout(Duration::from_secs(30));
            let _ = exited_tx.lock().unwrap_or_else(|e| e.into_inner()).send(());
        }
    });

    let (win_id, sid) = app
        .spawn_repo_scene_with_gpu(
            &gpu,
            repo_dir.clone(),
            None,
            STAGE_REPO_WALK_LIMITS,
            Some(stage_hook),
        )
        .expect("spawn loading window");
    // Wait until worker is confirmed inside before_walk.
    entered_tx_pair
        .1
        .recv_timeout(Duration::from_secs(30))
        .expect("worker entered before_walk");

    // Close window mid-load: sets cancel flag and removes provider immediately.
    app.wm.dispatch(WmAction::CloseWindow(win_id));
    app.drain_wm_effects();
    assert!(!app.wm.windows.contains_key(&win_id));
    assert!(!app.providers.contains_key(&sid));

    // Unblock worker and wait for it to observe cancel and exit cleanly.
    release_pair.0.send(()).expect("release worker");
    exited_pair
        .1
        .recv_timeout(Duration::from_secs(30))
        .expect("worker exited before_walk");
    assert!(
        !app.drain_pending_repo_loads_with_gpu(&gpu),
        "cancelled worker must not attach any scene"
    );
    assert!(
        wake_rx.try_recv().is_err(),
        "worker cancelled before sending must not fire a spurious wake"
    );

    // Case B: completion already arrived in the channel right before the window closed.
    let (win_id2, sid2) = app
        .spawn_repo_scene_with_gpu(&gpu, repo_dir, None, STAGE_REPO_WALK_LIMITS, None)
        .expect("spawn second loading window");
    wake_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("second worker completed and sent payload to channel");

    // Close window BEFORE draining the already-buffered completion.
    app.wm.dispatch(WmAction::CloseWindow(win_id2));
    app.drain_wm_effects();
    assert!(!app.providers.contains_key(&sid2));

    // Draining the stale completion drops the staged payload cleanly with zero panic/leak.
    assert!(!app.drain_pending_repo_loads_with_gpu(&gpu));
    assert!(app.wm.windows.is_empty());
    assert!(app.providers.is_empty());
}

/// A repo scene resolves every glyph it shows while it loads, and a full glyph atlas hands
/// out none that are new: a scene opened then would come up blank, and then hold back the
/// rebuild that would fix it. So opening one rebuilds a full atlas first, due or not.
#[test]
fn gpu_a_repo_scene_opened_on_a_full_glyph_atlas_gets_one_with_room() {
    use crate::app::tests::fill_glyph_atlas;

    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("repo-on-full-atlas");
    let repo_dir = make_sample_repo(&dir.0, "full-atlas-repo");
    let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);
    let shared_atlas = Arc::clone(app.shared_atlas.as_ref().expect("the shared atlas"));
    let atlas = || shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
    // A budget a few frames of new mark stacks fill, with room to spare for a small repo.
    atlas().set_max_rows(64);

    // Full, rebuilt, and full again straight away: the next rebuild is not due for a
    // while, so nothing but the scene's opening would bring it now.
    fill_glyph_atlas(&mut app, &gpu, 0);
    assert!(app.sync_text_render_config_with_gpu(&gpu));
    fill_glyph_atlas(&mut app, &gpu, 100_000);
    assert!(!app.sync_text_render_config_with_gpu(&gpu));
    assert!(atlas().is_full());
    let generation = atlas().generation();

    let (_win_id, sid) = app
        .spawn_repo_scene_with_gpu(&gpu, repo_dir, None, STAGE_REPO_WALK_LIMITS, None)
        .expect("spawn loading window");
    // Rebuilt before the load began.
    assert!(
        !atlas().is_full() && atlas().generation() > generation,
        "a repo scene was left to load against a full glyph atlas"
    );
    let slots = atlas().font_atlas().slot_count();
    wake_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the load completed and woke the event loop");
    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
        panic!("expected a ready Scene3D provider");
    };
    assert!(!scene3d.is_loading());
    // The scene's glyphs were made, not refused.
    assert!(
        atlas().font_atlas().slot_count() > slots,
        "the scene resolved no glyph of its own"
    );
    assert!(!atlas().is_full());
}

/// A ready repo scene is not laid out again on the frame's thread when the glyph atlas is
/// replaced. It is loaded again in the background, the window shows what the scene last
/// drew until that is done, and the new scene looks from where the old one did.
#[test]
fn gpu_a_ready_repo_scene_is_loaded_again_in_the_background_when_the_atlas_is_replaced() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("repo-reload-background");
    let repo_dir = make_sample_repo(&dir.0, "background-repo");
    let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

    // The second load (the first one after the atlas is replaced) stops at its first step
    // until released, so the test can look at the window while it is under way.
    let attempt = Arc::new(AtomicUsize::new(0));
    let entered_pair = mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(entered_pair.0));
    let release_pair = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_pair.1));
    let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
        if stage == "before_walk" && attempt.fetch_add(1, Ordering::AcqRel) == 1 {
            let _ = entered_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(());
            let _ = release_rx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recv_timeout(Duration::from_secs(60));
        }
    });
    let (win_id, sid) = app
        .spawn_repo_scene_with_gpu(
            &gpu,
            repo_dir,
            None,
            STAGE_REPO_WALK_LIMITS,
            Some(stage_hook),
        )
        .expect("spawn loading window");
    wake_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the first load completed");
    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    let pose = ([12.0, 34.0, 56.0], 0.4, -0.2);
    {
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
            panic!("expected a Scene3D provider");
        };
        assert!(!scene3d.is_loading());
        scene3d.set_cam_pose(pose.0, pose.1, pose.2);
        let compositor = app.compositor.as_mut().expect("the compositor");
        assert!(scene3d.render_if_needed(&gpu, compositor, 0.0));
        assert!(!scene3d.shows_its_last_picture());
        // A key that flies the camera goes down, and stays down.
        glyph_port::SurfaceProvider::handle_message(
            scene3d.as_mut(),
            glyph_port::CompositorMessage::Input {
                surface: sid,
                event: glyph_port::SurfaceInput::Key {
                    key: "w".to_owned(),
                    code: Some("KeyW".to_owned()),
                    text: Some("w".to_owned()),
                    pressed: true,
                    repeat: false,
                    mods: glyph_port::Modifiers::default(),
                },
            },
        );
        assert!(scene3d.is_animating());
    }

    // The atlas is replaced (a weight change replaces it as a rebuild does). The call is
    // back while the scene's new load is still at its first step, on its own thread.
    app.live_config.compose.font_weight = 700.0;
    assert!(app.sync_text_render_config_with_gpu(&gpu));
    assert!(
        matches!(app.providers.get(&sid), Some(HostProvider::Scene3D(s)) if s.is_loading()),
        "the scene was laid out again on the frame's thread"
    );
    entered_pair
        .1
        .recv_timeout(Duration::from_secs(60))
        .expect("the scene's new load began on its worker");
    {
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
            panic!("expected a Scene3D provider");
        };
        assert!(
            scene3d.shows_its_last_picture(),
            "the window lost its picture while the scene loads again"
        );
        assert!(scene3d.matches_active_load(2));
    }
    // The window is given another size while its scene loads: the new scene draws at it.
    {
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
            panic!("expected a Scene3D provider");
        };
        assert_ne!(scene3d.rendered_px(), (640, 480));
        glyph_port::SurfaceProvider::handle_message(
            scene3d.as_mut(),
            glyph_port::CompositorMessage::Configure {
                surface: sid,
                configure: glyph_wm::WindowConfigure {
                    serial: glyph_wm::ConfigureSerial(77),
                    width: 640.0,
                    height: 480.0,
                    depth: 1.0,
                    flags: glyph_wm::WindowStateFlags::default(),
                },
            },
        );
    }
    assert_eq!(
        app.wm.windows.get(&win_id).expect("window").title,
        "3D: background-repo",
        "a scene loading again is titled as a new one"
    );
    assert!(
        !app.drain_pending_repo_loads_with_gpu(&gpu),
        "nothing has finished"
    );

    // Replaced once more while that load is under way: the load is dropped for a newer
    // one, and where the camera was is not forgotten.
    app.live_config.compose.font_weight = 520.0;
    assert!(app.sync_text_render_config_with_gpu(&gpu));
    {
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
            panic!("expected a Scene3D provider");
        };
        // What the dropped load may still send is not taken for the newer one's.
        assert!(scene3d.matches_active_load(3) && !scene3d.matches_active_load(2));
    }
    release_pair.0.send(()).expect("release the dropped load");
    wake_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the newest load completed");
    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
        panic!("expected a Scene3D provider");
    };
    assert!(!scene3d.is_loading() && !scene3d.shows_its_last_picture());
    let (eye, yaw, pitch) = scene3d.cam_pose().expect("the new scene's camera");
    assert_eq!(eye, pose.0);
    assert!((yaw - pose.1).abs() < 1e-5 && (pitch - pose.2).abs() < 1e-5);
    assert_eq!(scene3d.rendered_px(), (640, 480));
    assert_eq!(
        app.wm.windows.get(&win_id).expect("window").title,
        "3D: background-repo"
    );
    // The key that was down when the old scene went is not down for the new one: its
    // release, with no scene to give it to, would have been missed. One frame, and the
    // scene is still.
    let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
        panic!("expected a Scene3D provider");
    };
    let compositor = app.compositor.as_mut().expect("the compositor");
    assert!(scene3d.render_if_needed(&gpu, compositor, 0.1));
    assert!(
        !scene3d.is_animating(),
        "a key held when the scene was dropped is held for ever"
    );
    assert_eq!(scene3d.cam_pose().map(|pose| pose.0), Some(pose.0));
}

/// A scene being loaded again whose load fails (its directory is gone) keeps its window,
/// on the picture it last drew, and is tried again at the next replacement of the atlas.
/// The window was open, and what set the reload off may be a program's output.
#[test]
fn gpu_a_repo_scene_whose_reload_fails_keeps_its_window_and_is_tried_again() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("repo-reload-fails");
    let repo_dir = make_sample_repo(&dir.0, "vanishing-repo");
    let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);
    let (win_id, sid) = app
        .spawn_repo_scene_with_gpu(&gpu, repo_dir.clone(), None, STAGE_REPO_WALK_LIMITS, None)
        .expect("spawn loading window");
    wake_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the first load completed");
    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    let pose = ([1.0, 2.0, 3.0], 0.25, -0.1);
    {
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
            panic!("expected a Scene3D provider");
        };
        scene3d.set_cam_pose(pose.0, pose.1, pose.2);
        let compositor = app.compositor.as_mut().expect("the compositor");
        assert!(scene3d.render_if_needed(&gpu, compositor, 0.0));
    }

    // The repository goes away, and the atlas is replaced.
    std::fs::remove_dir_all(&repo_dir).expect("remove the repo");
    app.live_config.compose.font_weight = 700.0;
    assert!(app.sync_text_render_config_with_gpu(&gpu));
    wake_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the reload came back");
    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    app.drain_wm_effects();
    assert!(
        app.wm.windows.contains_key(&win_id),
        "the repo window was closed because its background reload failed"
    );
    {
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
            panic!("the scene's provider went with the failed reload");
        };
        assert!(!scene3d.is_loading() && scene3d.shows_its_last_picture());
    }
    assert!(
        app.diagnostics.notice().is_some(),
        "nothing says the scene could not be loaded again"
    );

    // It is back, and the atlas is replaced again: the scene is loaded, and looks from
    // where it did before any of this.
    let _ = make_sample_repo(&dir.0, "vanishing-repo");
    app.live_config.compose.font_weight = 520.0;
    assert!(app.sync_text_render_config_with_gpu(&gpu));
    wake_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the second reload completed");
    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
        panic!("expected a Scene3D provider");
    };
    assert!(!scene3d.is_loading() && !scene3d.shows_its_last_picture());
    let (eye, yaw, pitch) = scene3d.cam_pose().expect("the new scene's camera");
    assert_eq!(eye, pose.0);
    assert!((yaw - pose.1).abs() < 1e-5 && (pitch - pose.2).abs() < 1e-5);
    assert!(app.wm.windows.contains_key(&win_id));
}

#[test]
fn gpu_async_repo_load_restarts_cleanly_on_shared_atlas_reload() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("async-repo-reload");
    let repo_dir = make_sample_repo(&dir.0, "reload-repo");
    let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

    // Hold ONLY the first load attempt at before_walk; replacement loads proceed immediately.
    let attempt = Arc::new(AtomicUsize::new(0));
    let entered_pair = mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(entered_pair.0));
    let release_pair = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_pair.1));
    let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
        if stage == "before_walk" && attempt.fetch_add(1, Ordering::AcqRel) == 0 {
            let _ = entered_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(());
            let _ = release_rx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recv_timeout(Duration::from_secs(30));
        }
    });

    let (win_id, sid) = app
        .spawn_repo_scene_with_gpu(
            &gpu,
            repo_dir,
            None,
            STAGE_REPO_WALK_LIMITS,
            Some(stage_hook),
        )
        .expect("spawn loading window");
    entered_pair
        .1
        .recv_timeout(Duration::from_secs(30))
        .expect("first worker paused at before_walk");

    // Trigger a live font_weight reload while the window is still loading.
    app.live_config.compose.font_weight = 700.0;
    assert!(app.sync_text_render_config_with_gpu(&gpu));

    // Release the superseded first worker; the replacement load completes and wakes Stage.
    release_pair.0.send(()).expect("release stale worker");
    wake_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("replacement load must wake event loop");

    assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
    assert_eq!(
        app.wm.windows.get(&win_id).expect("window").title,
        "3D: reload-repo"
    );
    let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
        panic!("expected ready Scene3D provider");
    };
    assert!(!scene3d.is_loading());
}
