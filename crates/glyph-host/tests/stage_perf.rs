//! A private Stage, driven and timed through its ControlPort. A measurement as much as a test,
//! and it opens a window, so it runs only by name:
//!
//! `cargo test -p glyph-host --test stage_perf -- --ignored --nocapture`
//!
//! Everything it uses is its own: a directory under /tmp, a terminal daemon, a terminal group.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use glyph_port::client::send_one_request;
use glyph_port::{ControlCommand, DebugOverlayFlags, ShaderSource, StageShaderKind};
use serde_json::{json, Value};
use termd_client::{ConnectOptions, Target, Termd};

/// How long an untouched Stage has to go quiet.
const SETTLES_WITHIN: Duration = Duration::from_secs(15);

/// A running Stage; dropping it stops Stage and its terminals.
struct Stage {
    dir: PathBuf,
    ns: String,
    process: Child,
}

impl Stage {
    fn start() -> Self {
        let id = std::process::id();
        let (dir, ns) = (
            PathBuf::from(format!("/tmp/stage-perf-{id}")),
            format!("rs-sperf-{id}"),
        );
        local_sock::ensure_private_dir(&dir, "scratch").unwrap();
        for name in ["shaders", "td", "cache", "state", "config"] {
            local_sock::ensure_private_dir(&dir.join(name), "scratch").unwrap();
        }
        let shaders = Path::new(env!("CARGO_MANIFEST_DIR")).join("../glyph-compose/shaders");
        let shapes = StageShaderKind::Shapes.file_name();
        fs::copy(shaders.join(shapes), dir.join("shaders").join(shapes)).unwrap();
        let config = json!({"theme_preset": "dark", "wm": {"gap": 8.0}});
        fs::write(dir.join("stage.json"), config.to_string()).unwrap();
        let log = fs::File::create(dir.join("stage.log")).unwrap();

        let process = Command::new(env!("CARGO_BIN_EXE_glyph3d-stage"))
            .args(["--stage-ns", &ns, "--stage-wayland", "none"])
            .arg("--stage-socket")
            .arg(dir.join("ctl.sock"))
            .arg("--stage-surface-socket")
            .arg(dir.join("surf.sock"))
            .arg("--stage-state")
            .arg(dir.join("state.json"))
            .arg("--stage-shader-dir")
            .arg(dir.join("shaders"))
            .arg("--stage-config")
            .arg(dir.join("stage.json"))
            .env("G3D_TERMD_DIR", dir.join("td"))
            .env("GLYPH_NO_FLEET", "1")
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env_remove("GLYPH_PROFILE")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        // Made first, so a failure from here on still stops it.
        let stage = Self { dir, ns, process };
        let up = local_sock::accepts_before_exit(&stage.socket(), &stage.process).unwrap();
        let log = || fs::read_to_string(stage.dir.join("stage.log")).unwrap_or_default();
        assert!(up, "Stage ended before it served its socket:\n{}", log());
        stage.ask(ControlCommand::Ping);
        stage
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("ctl.sock")
    }

    fn try_ask(&self, command: ControlCommand) -> Result<Value, String> {
        send_one_request(&self.socket(), command).map(|reply| reply.result.unwrap_or_default())
    }

    fn ask(&self, command: ControlCommand) -> Value {
        let asked = format!("{command:?}");
        self.try_ask(command)
            .unwrap_or_else(|e| panic!("{asked}: {e}"))
    }

    /// Reloads the shapes shader from `file`, and says how long it took.
    fn reload_shapes(&self, file: &Path) -> Result<Duration, String> {
        let source = ShaderSource::Path(file.display().to_string());
        let start = Instant::now();
        let shader = StageShaderKind::Shapes;
        self.try_ask(ControlCommand::ReloadShader { shader, source })?;
        Ok(start.elapsed())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // SAFETY: our own child, not yet waited for.
        unsafe { libc::kill(self.process.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(self.process.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
        let target = Target::namespace_in(self.dir.join("td"), &self.ns);
        let opts = ConnectOptions::default();
        if let Ok(termd) = Termd::connect_with(&target, "stage-perf-stop", opts, Box::new(|| {})) {
            let _ = termd.stop_and_wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
#[ignore = "opens a Stage window, and measures: run it by name"]
fn a_live_stage_is_inspected_reloaded_captured_and_then_idle() {
    let stage = Stage::start();
    let overlays = |on: bool| ControlCommand::SetDebugOverlay {
        flags: DebugOverlayFlags {
            gpu_timestamps: on,
            perf_hud: on,
            ..DebugOverlayFlags::default()
        },
    };
    stage.ask(overlays(true));

    let mut times: Vec<f64> = (0..20)
        .map(|_| {
            let start = Instant::now();
            stage.ask(ControlCommand::Inspect);
            start.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    times.sort_by(f64::total_cmp);
    println!("inspect_ms: p50={:.2} max={:.2}", times[10], times[19]);
    // The first reload fills the pipeline cache, the second finds it.
    let shapes = stage
        .dir
        .join("shaders")
        .join(StageShaderKind::Shapes.file_name());
    let (cold, warm) = (stage.reload_shapes(&shapes), stage.reload_shapes(&shapes));
    println!(
        "shader_reload: cold={:?} warm={:?}",
        cold.unwrap(),
        warm.unwrap()
    );
    let bad = stage.dir.join("bad.wgsl");
    fs::write(&bad, "fn broken( -> {}\n").unwrap();
    println!(
        "a broken shader: {}",
        stage.reload_shapes(&bad).unwrap_err()
    );
    stage.ask(ControlCommand::ReloadShader {
        shader: StageShaderKind::Shapes,
        source: ShaderSource::ResetBuiltin,
    });

    let patch = json!({"theme_preset": "warm", "wm": {"gap": 12.0}});
    let persist = false;
    stage.ask(ControlCommand::PatchConfig { patch, persist });
    let config = stage.ask(ControlCommand::GetConfig);
    assert!(config.to_string().contains("\"gap\":12.0"), "{config}");
    let tree = stage.ask(ControlCommand::SurfaceTree).to_string();
    let scene = stage
        .ask(ControlCommand::DumpScene { output_id: None })
        .to_string();
    println!(
        "surface_tree: {} bytes, scene: {} bytes",
        tree.len(),
        scene.len()
    );

    let png = stage.dir.join("capture.png");
    let path = png.display().to_string();
    stage.ask(ControlCommand::CaptureOutput {
        output_id: None,
        path,
    });
    let shot = glyph_text::png_io::open_png_rgba8(&png).expect("the capture is a PNG");
    let first = shot.get_pixel(0, 0);
    let drawn = shot.pixels().any(|p| p != first);
    println!("capture: {}x{}", shot.width(), shot.height());
    assert!(drawn, "the capture is one flat colour");

    let seen = stage.ask(ControlCommand::Inspect);
    for key in [
        "total_frames",
        "fps",
        "render_ms_p50",
        "rss_kib",
        "vram_usage_bytes",
        "gpu_passes_ms",
    ] {
        println!("{key}: {}", seen[key]);
    }
    assert!(
        seen["total_frames"].as_u64() > Some(0),
        "no frame was drawn: {seen}"
    );

    // Nothing changes from here, so Stage has to fall asleep: a whole second without a wake
    // (`wake_hz` counts the last one, and not these questions). It has a few late, single wakes
    // after a start, and the window hears the person's mouse, so it gets some time for it.
    stage.ask(overlays(false));
    let since = Instant::now();
    let idle = loop {
        std::thread::sleep(Duration::from_millis(250));
        let now = stage.ask(ControlCommand::Inspect);
        let awake = since.elapsed();
        if awake > Duration::from_secs(1) && now["wake_hz"] == json!(0.0) {
            break now;
        }
        assert!(
            awake < SETTLES_WITHIN,
            "still waking after {awake:?}: {now}"
        );
    };
    println!(
        "idle: after {:.1?}, {} frames",
        since.elapsed(),
        idle["total_frames"]
    );
    assert_eq!(
        idle["gpu_passes_ms"],
        json!({}),
        "timings outlive the overlay"
    );
}
