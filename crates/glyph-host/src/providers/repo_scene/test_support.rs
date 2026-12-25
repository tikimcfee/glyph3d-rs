//! Test-only constructors, spy scene double, and temporary filesystem harness for
//! [`super::Scene3DProvider`] unit tests.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use glyph_engine::scene::SceneKey;
use glyph_engine::{SceneLike, SceneRenderer};
use glyph_gpu::gpu::GpuContext;
use glyph_port::{ContentKind, SurfaceMeta};
use glyph_wm::{SizeConstraints, SurfaceId};

use super::input::SceneInputState;
use super::provider::Scene3DProvider;
use super::runtime::{
    MainThreadOnly, ReadyScene, SceneGpuRuntime, DEFAULT_SCENE_DEPTH, MAX_SCENE_PX, MIN_SCENE_PX,
};
use super::surface::SceneViewportState;

impl Scene3DProvider {
    /// Build a headless/mock-friendly `Scene3DProvider` around any [`SceneLike`] (for unit tests).
    pub(crate) fn from_scene_for_test(
        surface_id: SurfaceId,
        texture_id: u64,
        title: impl Into<String>,
        scene: Box<dyn SceneLike>,
        initial_px: (u32, u32),
    ) -> Self {
        let w = initial_px.0.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
        let h = initial_px.1.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
        let title_str = title.into();
        Self {
            surface_id,
            texture_id,
            repo_dir: PathBuf::from("."),
            canon_dir: PathBuf::from("."),
            ready_title: title_str.clone(),
            meta: SurfaceMeta {
                title: title_str,
                app_id: "glyph.repo3d".to_owned(),
                kind: ContentKind::Scene3D,
                constraints: SizeConstraints::default(),
                initial_depth: DEFAULT_SCENE_DEPTH,
                takes_key_focus: true,
            },
            active_load: None,
            loader: None,
            last_load_id: 0,
            reload_pose: None,
            runtime: MainThreadOnly::new(SceneGpuRuntime {
                ready: Some(ReadyScene {
                    scene,
                    renderer: None,
                    target: None,
                }),
                shared_pipelines: None,
                shared_atlas: None,
            }),
            viewport: SceneViewportState::new((w, h)),
            focused: false,
            visible: true,
            dirty: true,
            texture_registered: true,
            registered_emitted: false,
            pending_ack: None,
            commit_serial: 0,
            content_gen: 1,
            input: SceneInputState::default(),
        }
    }

    /// Build a headless spy-backed `Scene3DProvider` returning `(provider, (ticks, animates))`
    /// counters for deterministic visibility/DPI unit tests in `glyph-host`.
    pub(crate) fn new_spy_for_test(
        surface_id: SurfaceId,
        texture_id: u64,
        title: impl Into<String>,
        initial_px: (u32, u32),
    ) -> (Self, Arc<Mutex<(usize, usize)>>) {
        let counts = Arc::new(Mutex::new((0usize, 0usize)));
        let spy = SpyScene {
            log: Arc::new(Mutex::new(RecordedEvents::default())),
            counts: Some(Arc::clone(&counts)),
        };
        let provider =
            Self::from_scene_for_test(surface_id, texture_id, title, Box::new(spy), initial_px);
        (provider, counts)
    }
}

#[derive(Default)]
pub(super) struct RecordedEvents {
    pub(super) keys: Vec<(SceneKey, bool)>,
    pub(super) looks: Vec<(f32, f32)>,
    pub(super) scrolls: Vec<f32>,
    pub(super) clicks: Vec<(f32, f32)>,
    pub(super) ticks: usize,
    pub(super) animates: usize,
}

pub(super) struct SpyScene {
    pub(super) log: Arc<Mutex<RecordedEvents>>,
    pub(super) counts: Option<Arc<Mutex<(usize, usize)>>>,
}

impl SceneLike for SpyScene {
    fn instance_count(&self) -> u32 {
        0
    }

    fn on_key(&mut self, key: SceneKey, pressed: bool) {
        self.log.lock().expect("lock").keys.push((key, pressed));
    }

    fn on_mouse_look(&mut self, dx: f32, dy: f32) {
        self.log.lock().expect("lock").looks.push((dx, dy));
    }

    fn on_scroll(&mut self, lines: f32) {
        self.log.lock().expect("lock").scrolls.push(lines);
    }

    fn on_click(&mut self, x: f32, y: f32) {
        self.log.lock().expect("lock").clicks.push((x, y));
    }

    fn tick(&mut self, _dt: f32) {
        self.log.lock().expect("lock").ticks += 1;
        if let Some(c) = &self.counts {
            c.lock().expect("lock").0 += 1;
        }
    }

    fn animate(&mut self, _dt: f32) {
        self.log.lock().expect("lock").animates += 1;
        if let Some(c) = &self.counts {
            c.lock().expect("lock").1 += 1;
        }
    }

    fn make_renderer(
        &self,
        _ctx: &GpuContext,
        _color_format: wgpu::TextureFormat,
    ) -> Box<dyn SceneRenderer> {
        unreachable!("not called in unit test")
    }
}

pub(super) struct TempTree {
    pub(super) path: PathBuf,
}

impl TempTree {
    pub(super) fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "glyph-repo-preflight-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp tree");
        Self { path }
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
