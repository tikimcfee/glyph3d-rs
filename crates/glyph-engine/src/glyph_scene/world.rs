//! Live-world scene construction and per-frame mutation hooks on [`GlyphScene`].
//!
//! Lets a host compositor (e.g. `glyph-host`) mount either a procedural set of 3D Slug
//! text slabs/cards or a full live repository directly into Stage's 3D world space,
//! then animate per-group 3D transforms, custom architectural 3D meshes (`cubes`/`quads`),
//! camera poses, and environment settings every frame with incremental GPU uploads.

use std::path::Path;
#[cfg(feature = "wgpu")]
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glam::{Affine3A, Quat, Vec3};
pub use glyph_config::EnvironmentMode;
pub use glyph_field::GlyphFieldMode;
use glyph_layout::layout::GlyphArena;
use glyph_layout::repo::{PrefetchedRepo, RepoLayoutMode, RepoParams, Strategy, WalkResult};
use glyph_scene_data::layout_types::RepoFile;
pub use glyph_scene_data::MeshInstance;
use glyph_scene_graph::{Appearance, Similarity};

#[cfg(feature = "wgpu")]
use crate::atlas::repo_family_id;
use crate::atlas::EngineAtlas;

/// Load a host-side Slug + lazy sparse-emoji glyph atlas for standalone live world rendering.
///
/// Hosts that already own a shared `Arc<Mutex<glyph_text::SharedGlyphAtlas>>` (such as Stage's
/// `StageCompositor`) should prefer [`build_world_blocks_scene_shared`] and
/// [`build_repo_world_scene_shared`] to avoid allocating a second atlas.
#[must_use]
pub fn load_default_world_atlas() -> EngineAtlas {
    EngineAtlas::open_default()
}

/// Construct a premultiplied-alpha [`MeshInstance`] from position, Euler YXZ rotation,
/// per-axis scale, RGBA colour, and lit/emissive flag.
#[must_use]
pub fn world_mesh_instance(
    pos: [f32; 3],
    euler_ypr: [f32; 3],
    scale: [f32; 3],
    color: [f32; 4],
    lit: bool,
) -> MeshInstance {
    let q = Quat::from_euler(
        glam::EulerRot::YXZ,
        euler_ypr[0],
        euler_ypr[1],
        euler_ypr[2],
    );
    let affine = Affine3A::from_scale_rotation_translation(Vec3::from(scale), q, Vec3::from(pos));
    let a = color[3].clamp(0.0, 1.0);
    let premul = [color[0] * a, color[1] * a, color[2] * a, a];
    let mat = [0.0, 0.0, 0.0, if lit { 1.0 } else { 0.0 }];
    MeshInstance::from_affine(affine, premul, mat)
}

use super::{CameraMode, GlyphScene};
use crate::repo::{
    load_items_with_atlas, try_load_repo_from_prefetched_with_atlas, walk_only_prefetched,
};

/// One procedural 3D Slug text block staged into a live world [`GlyphScene`].
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlockSpec {
    pub name: String,
    pub text: String,
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: [f32; 3],
    pub color: [f32; 4],
    pub blend: f32,
}

impl Default for WorldBlockSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            text: String::new(),
            pos: [0.0; 3],
            euler_ypr: [0.0; 3],
            scale: [1.0; 3],
            color: [0.91, 0.93, 0.97, 1.0],
            blend: 1.0,
        }
    }
}

fn build_world_block_files(blocks: &[WorldBlockSpec]) -> (Vec<RepoFile>, bool) {
    let empty = blocks.is_empty();
    let files: Vec<RepoFile> = if empty {
        vec![RepoFile::in_memory("empty.txt", b" ".to_vec())]
    } else {
        blocks
            .iter()
            .enumerate()
            .map(|(idx, b)| {
                let name = if b.name.is_empty() {
                    format!("block_{idx:03}.rs")
                } else {
                    b.name.clone()
                };
                let body = if b.text.is_empty() {
                    b" ".to_vec()
                } else {
                    b.text.as_bytes().to_vec()
                };
                RepoFile::in_memory(name, body)
            })
            .collect()
    };
    (files, empty)
}

fn finish_world_blocks_scene(
    mut scene: GlyphScene,
    blocks: &[WorldBlockSpec],
    group_ids: &[u32],
    empty: bool,
) -> GlyphScene {
    // Give procedural worlds a generous camera range so far horizon/monuments never clip,
    // and disable greeking so 3D code gallery walls stay razor-sharp at any viewing distance.
    scene.fit = scene.fit.max(300.0);
    scene.set_greek_mode(0);

    if empty {
        if let Some(&gid) = group_ids.first() {
            scene.set_group_transform(gid, [0.0; 3], [0.0; 3], [1.0; 3], [1.0, 1.0, 1.0, 0.0], 1.0);
        }
    } else {
        for (idx, b) in blocks.iter().enumerate() {
            if let Some(&gid) = group_ids.get(idx) {
                scene.set_group_transform(gid, b.pos, b.euler_ypr, b.scale, b.color, b.blend);
            }
        }
    }
    scene
}

/// Build a live 3D [`GlyphScene`] directly from caller-owned procedural text blocks
/// using a standalone host [`EngineAtlas`].
///
/// Each block becomes a first-class group node (`gid = 0..blocks.len()`) sharing one
/// `DerivedField` GPU glyph arena. Static frustum culling is disabled for procedural worlds
/// so dynamically rotating or flying text blocks never clip against stale initial bounds.
pub fn build_world_blocks_scene(
    mut atlas: EngineAtlas,
    blocks: &[WorldBlockSpec],
    field_mode: GlyphFieldMode,
) -> GlyphScene {
    let params = RepoParams {
        field_mode,
        layout_mode: RepoLayoutMode::Shelf,
        ..Default::default()
    };

    let (files, empty) = build_world_block_files(blocks);
    let walk = WalkResult::from_files(files);
    let emoji = atlas.emoji_source.clone();
    let load = load_items_with_atlas(
        walk,
        Duration::ZERO,
        Path::new("."),
        &params,
        Strategy::Hyper,
        None,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    );
    let group_ids: Vec<u32> = load.files.iter().map(|f| f.group_id).collect();
    let slot_ink = load.needs_slot_ink().then(|| atlas.slot_ink_table());
    let staged = load.into_staged(None, slot_ink.as_deref().unwrap_or(&[]));

    let scene = GlyphScene::new(atlas, staged, CameraMode::Fly, false, field_mode);
    finish_world_blocks_scene(scene, blocks, &group_ids, empty)
}

/// Build a live 3D [`GlyphScene`] from procedural text blocks directly into a shared
/// `Arc<Mutex<glyph_text::SharedGlyphAtlas>>` + `Arc<Mutex<glyph_field_derived::DerivedPipelines>>`
/// (Stage's `WorldFieldHost` zero-duplicate-atlas path).
#[cfg(feature = "wgpu")]
pub fn build_world_blocks_scene_shared(
    pipelines: Arc<Mutex<glyph_field_derived::DerivedPipelines>>,
    shared_atlas: Arc<Mutex<glyph_text::SharedGlyphAtlas>>,
    blocks: &[WorldBlockSpec],
    field_mode: GlyphFieldMode,
) -> GlyphScene {
    let params = RepoParams {
        field_mode,
        layout_mode: RepoLayoutMode::Shelf,
        ..Default::default()
    };

    let (files, empty) = build_world_block_files(blocks);
    let walk = WalkResult::from_files(files);
    let (staged, group_ids, trie) = {
        let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
        let family = repo_family_id(atlas.font_atlas());
        let emoji = atlas.emoji_source().cloned();
        let load = load_items_with_atlas(
            walk,
            Duration::ZERO,
            Path::new("."),
            &params,
            Strategy::Hyper,
            None,
            atlas.font_atlas_mut(),
            family,
            emoji.as_deref().map(|s| s.index()),
        );
        let group_ids: Vec<u32> = load.files.iter().map(|f| f.group_id).collect();
        let trie = Arc::clone(&load.trie);
        let slot_ink = load.needs_slot_ink().then(|| atlas.slot_ink_table());
        let staged = load.into_staged(None, slot_ink.as_deref().unwrap_or(&[]));
        (staged, group_ids, trie)
    };

    let scene = GlyphScene::new_shared(
        pipelines,
        shared_atlas,
        trie,
        staged,
        CameraMode::Fly,
        false,
        field_mode,
    );
    finish_world_blocks_scene(scene, blocks, &group_ids, empty)
}

/// Build a live 3D [`GlyphScene`] from an already-walked [`PrefetchedRepo`]
/// using a standalone host [`EngineAtlas`].
pub fn build_repo_world_scene_from_prefetched(
    mut atlas: EngineAtlas,
    dir: &Path,
    prefetched: PrefetchedRepo,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
) -> Result<GlyphScene, String> {
    let emoji = atlas.emoji_source.clone();
    let load = try_load_repo_from_prefetched_with_atlas(
        dir,
        prefetched,
        params,
        Strategy::Hyper,
        home,
        GlyphArena::new(),
        None,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )?;
    let slot_ink = load.needs_slot_ink().then(|| atlas.slot_ink_table());
    let staged = load.into_staged(None, slot_ink.as_deref().unwrap_or(&[]));
    let mut scene = GlyphScene::new(atlas, staged, CameraMode::Fly, true, params.field_mode);
    scene.set_environment(EnvironmentMode::Ground, None);
    Ok(scene)
}

/// Build a live 3D [`GlyphScene`] directly from a real repository directory on disk
/// using a standalone host [`EngineAtlas`].
pub fn build_repo_world_scene(
    atlas: EngineAtlas,
    dir: &Path,
    layout_mode: RepoLayoutMode,
    field_mode: GlyphFieldMode,
    home: Option<&glyph_gpu::budget::SlotHome>,
) -> Result<GlyphScene, String> {
    let params = RepoParams {
        field_mode,
        layout_mode,
        ..Default::default()
    };
    let prefetched = walk_only_prefetched(dir, params);
    build_repo_world_scene_from_prefetched(atlas, dir, prefetched, &params, home)
}

/// Build a live 3D repository [`GlyphScene`] from an already-walked [`PrefetchedRepo`]
/// directly into a shared `Arc<Mutex<glyph_text::SharedGlyphAtlas>>` +
/// `Arc<Mutex<glyph_field_derived::DerivedPipelines>>`
/// (Stage's `WorldFieldHost` zero-duplicate-atlas path).
#[cfg(feature = "wgpu")]
pub fn build_repo_world_scene_from_prefetched_shared(
    pipelines: Arc<Mutex<glyph_field_derived::DerivedPipelines>>,
    shared_atlas: Arc<Mutex<glyph_text::SharedGlyphAtlas>>,
    dir: &Path,
    prefetched: PrefetchedRepo,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
) -> Result<GlyphScene, String> {
    let (staged, trie) = {
        let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
        let family = repo_family_id(atlas.font_atlas());
        let emoji = atlas.emoji_source().cloned();
        let load = try_load_repo_from_prefetched_with_atlas(
            dir,
            prefetched,
            params,
            Strategy::Hyper,
            home,
            GlyphArena::new(),
            None,
            atlas.font_atlas_mut(),
            family,
            emoji.as_deref().map(|s| s.index()),
        )?;
        let trie = Arc::clone(&load.trie);
        let slot_ink = load.needs_slot_ink().then(|| atlas.slot_ink_table());
        let staged = load.into_staged(None, slot_ink.as_deref().unwrap_or(&[]));
        (staged, trie)
    };
    let mut scene = GlyphScene::new_shared(
        pipelines,
        shared_atlas,
        trie,
        staged,
        CameraMode::Fly,
        true,
        params.field_mode,
    );
    scene.set_environment(EnvironmentMode::Ground, None);
    Ok(scene)
}

/// Build a live 3D repository [`GlyphScene`] directly into a shared
/// `Arc<Mutex<glyph_text::SharedGlyphAtlas>>` + `Arc<Mutex<glyph_field_derived::DerivedPipelines>>`
/// (Stage's `WorldFieldHost` zero-duplicate-atlas path).
#[cfg(feature = "wgpu")]
pub fn build_repo_world_scene_shared(
    pipelines: Arc<Mutex<glyph_field_derived::DerivedPipelines>>,
    shared_atlas: Arc<Mutex<glyph_text::SharedGlyphAtlas>>,
    dir: &Path,
    layout_mode: RepoLayoutMode,
    field_mode: GlyphFieldMode,
    home: Option<&glyph_gpu::budget::SlotHome>,
) -> Result<GlyphScene, String> {
    let params = RepoParams {
        field_mode,
        layout_mode,
        ..Default::default()
    };
    let prefetched = walk_only_prefetched(dir, params);
    build_repo_world_scene_from_prefetched_shared(
        pipelines,
        shared_atlas,
        dir,
        prefetched,
        &params,
        home,
    )
}

impl GlyphScene {
    /// Update group `gid`'s 3D translation, Euler YXZ rotation (radians), per-axis scale,
    /// RGBA tint, and blend factor (`0.0` = original ink, `1.0` = tint color) in place.
    /// Only changed group rows upload to the GPU on the next frame flush.
    pub fn set_group_transform(
        &mut self,
        gid: u32,
        pos: [f32; 3],
        euler_ypr: [f32; 3],
        scale: [f32; 3],
        tint: [f32; 4],
        blend: f32,
    ) -> bool {
        let q = Quat::from_euler(
            glam::EulerRot::YXZ,
            if euler_ypr[0].is_finite() {
                euler_ypr[0]
            } else {
                0.0
            },
            if euler_ypr[1].is_finite() {
                euler_ypr[1]
            } else {
                0.0
            },
            if euler_ypr[2].is_finite() {
                euler_ypr[2]
            } else {
                0.0
            },
        );
        let finite = |v: f32, fb: f32| if v.is_finite() { v } else { fb };
        let local = Similarity {
            translation: [
                finite(pos[0], 0.0).clamp(-1_000_000.0, 1_000_000.0),
                finite(pos[1], 0.0).clamp(-1_000_000.0, 1_000_000.0),
                finite(pos[2], 0.0).clamp(-1_000_000.0, 1_000_000.0),
            ],
            scale: 1.0,
            rotation: q.to_array(),
        };
        let post_scale = [
            finite(scale[0], 1.0).clamp(0.001, 500.0),
            finite(scale[1], 1.0).clamp(0.001, 500.0),
            finite(scale[2], 1.0).clamp(0.001, 500.0),
        ];
        let appearance = Appearance {
            tint: [
                finite(tint[0], 1.0).clamp(0.0, 4.0),
                finite(tint[1], 1.0).clamp(0.0, 4.0),
                finite(tint[2], 1.0).clamp(0.0, 4.0),
                finite(tint[3], 1.0).clamp(0.0, 1.0),
            ],
            blend: finite(blend, 1.0).clamp(0.0, 1.0),
            ..Appearance::IDENTITY
        };
        self.nodes.set_transform(gid, local, post_scale, appearance)
    }

    /// Replace custom 3D quad and cube meshes rendered in the glyph field pass.
    pub fn set_custom_meshes(&mut self, quads: Vec<MeshInstance>, cubes: Vec<MeshInstance>) {
        self.custom_quads = quads;
        self.custom_cubes = cubes;
        self.custom_meshes_gen = self.custom_meshes_gen.wrapping_add(1).max(1);
    }

    /// Override the world clear colour (`None` reverts to config default).
    pub fn set_clear_color(&mut self, rgba: Option<[f32; 4]>) {
        self.custom_clear_color = rgba.map(|c| {
            [
                f64::from(c[0]),
                f64::from(c[1]),
                f64::from(c[2]),
                f64::from(c[3]),
            ]
        });
    }

    /// Quietly set the live 3D Fly camera pose (no per-frame log spam).
    pub fn set_world_camera(&mut self, eye: [f32; 3], yaw: f32, pitch: f32) {
        let finite = |v: f32, fb: f32| if v.is_finite() { v } else { fb };
        self.camera_mode = CameraMode::Fly;
        self.fly.eye = Vec3::new(
            finite(eye[0], 0.0),
            finite(eye[1], 0.0),
            finite(eye[2], 0.0),
        );
        self.fly.yaw = finite(yaw, 0.0);
        self.fly.pitch = finite(pitch, 0.0).clamp(-1.52, 1.52);
        self.fly.vel = Vec3::ZERO;
    }

    /// Number of group rows (text blocks or repo files) in this scene.
    #[must_use]
    pub fn group_count(&self) -> usize {
        self.nodes.len()
    }

    /// Center of the staged glyph field in world coordinates.
    #[must_use]
    pub fn scene_center(&self) -> [f32; 3] {
        self.center.to_array()
    }

    /// Recommended camera framing distance for the staged glyph field.
    #[must_use]
    pub fn fit_distance(&self) -> f32 {
        self.fit
    }

    /// Half-extents `(half_w, half_h)` of the staged glyph field.
    #[must_use]
    pub fn bounds_half_extents(&self) -> [f32; 2] {
        [self.half_w, self.half_h]
    }
}
