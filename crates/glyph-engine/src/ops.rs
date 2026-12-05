//! The scripted op stream's ops and their one applier, shared by every host that runs the
//! op stream (the offscreen run, the window's startup ops). The CLI parses them
//! (`glyph3d-native`'s `cli::ops`) and re-exports these.

use crate::scene::SceneLike;
use glyph_scene_data::{PickCommand, Verb};
use std::path::PathBuf;

/// Stage G: one scripted operation (picks and verbs interleave in CLI order).
#[derive(Clone, Debug)]
pub enum Op {
    Pick(PickCommand),
    Verb(Verb),
    /// Scripted Fly-camera pose: eye + yaw/pitch (RADIANS) — repro of
    /// oblique windowed camera states for --pick-px.
    CamPose([f32; 3], f32, f32),
    /// S3 spike: apply a Zed-sidecar highlight to instance colors (offscreen,
    /// before the first frame — same op-stream slot as picks/verbs).
    Highlight(PathBuf),
}

/// Apply one op to a scene: the one applier for every host that runs the op
/// stream (2026-10-24, ported 2026-11-01): the offscreen run, the window's
/// startup ops and the makepad host's (removed 2026-12-04) were three copies of one match. The
/// reply is the scene's line; `None` is a scene that does not take the op,
/// and `--cam-pose` replies `None` too, as it always has. Each caller keeps
/// its own handling of `None`: offscreen prints its "does not support" line
/// for both, which is its stdout as it was.
pub fn apply_op(scene: &mut dyn SceneLike, op: &Op) -> Option<String> {
    match op {
        Op::Pick(p) => scene.apply_pick(p),
        Op::Verb(v) => scene.apply_verb(v),
        Op::CamPose(eye, yaw, pitch) => {
            scene.set_cam_pose(*eye, *yaw, *pitch);
            None
        }
        // S3 spike: Zed-sidecar highlight — one op, applied like a verb.
        Op::Highlight(p) => scene.apply_highlight_sidecar(p),
    }
}
