//! Plain data records shared by layout, repo, library, spatial_scene,
//! agent_transcript, scene, cli and `glyph_scene`: wire structs, cull/pick
//! descriptors, tint accumulators, mesh/face instances, verbs and prepared
//! frame payloads.
//!
//! Moved out of `glyph_scene` and `cli` so every module below the scene
//! depends on plain data here instead of reaching upward into `glyph_scene`.

pub mod cull;
pub mod frame;
pub mod instance;
pub mod layout_types;
pub mod mesh;
pub mod pick;
pub mod seam;
pub mod tint;
pub mod verb;
pub mod views;

pub use cull::{
    glyph_cell_area, BackdropInst, BlockCull, SegCull, BLOCK_CULL_PAD_MAX, BLOCK_CULL_PAD_MIN,
    PICK_AABB_PAD_Z, SEG_CULL_PAD_MAX, SEG_CULL_PAD_MIN, SUBSEG_BLOCK_SIZE,
};
pub use frame::{
    ChunkRanges, EnvUniform, FrameCosts, FrameData, FrameSelection, RegionCost, RegionInstance,
    RegionParams, UploadCost,
};
pub use instance::{FieldParams, FrameUniform, GlyphInstance, GroupRow, Params};
pub use mesh::{face_instance, FaceSpec, MeshInstance, MeshVertex, UnitMesh};
pub use pick::{PickCommand, PickContext, PickFileInfo, PickGlyph, PickHit};
pub use tint::{seg_tint, srgb_to_linear_table, SegTintAccum};
pub use verb::{parse_verb, FormCmd, LibraryVerb, Page, Verb, VERB_HEADS};
