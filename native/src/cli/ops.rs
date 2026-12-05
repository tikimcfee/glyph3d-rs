use super::args::RawOps;
use crate::scene::SceneLike;
pub use crate::scene_data::{parse_verb, VERB_HEADS};
use crate::scene_data::{PickCommand, Verb};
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

/// --pick-row/--pick-col upgrade the most recent --pick-file pick into a
/// deterministic RowCol pick (defaults: row 0 / col 0 for the unset half).
pub(crate) fn set_pick_row_col(ops: &mut Vec<Op>, row: Option<u32>, col: Option<u32>) {
    match ops.last_mut() {
        Some(Op::Pick(PickCommand::File(f))) => {
            let f = f.clone();
            ops.pop();
            ops.push(Op::Pick(PickCommand::RowCol {
                file: f,
                row: row.unwrap_or(0),
                col: col.unwrap_or(0),
            }));
        }
        Some(Op::Pick(PickCommand::RowCol { row: r, col: c, .. })) => {
            if let Some(row) = row {
                *r = row;
            }
            if let Some(col) = col {
                *c = col;
            }
        }
        _ => panic!("--pick-row/--pick-col must follow --pick-file"),
    }
}

/// Re-interleave the op stream in true CLI order. clap stores each flag's
/// values separately; `indices_of` yields one argv index PER VALUE (verified
/// against clap_builder 4.6.6: `push_arg_values` pushes an index per value),
/// so for multi-value flags (--pick-px, --cam-pose) both values and indices
/// are chunked by the flag's arity and zipped occurrence-by-occurrence.
pub(crate) fn build_ops(matches: &clap::ArgMatches, raw: &RawOps) -> Vec<Op> {
    enum Keyed {
        PickFile(String),
        Row(u32),
        Col(u32),
        Px(f32, f32),
        CamPose([f32; 3], f32, f32),
        Verb(Verb),
        Highlight(PathBuf),
    }
    let indices = |id: &str| -> Vec<usize> {
        matches
            .indices_of(id)
            .map(Iterator::collect)
            .unwrap_or_default()
    };
    let mut keyed: Vec<(usize, Keyed)> = Vec::new();
    for (i, f) in indices("pick_file").into_iter().zip(raw.pick_file.iter()) {
        keyed.push((i, Keyed::PickFile(f.clone())));
    }
    for (i, r) in indices("pick_row").into_iter().zip(raw.pick_row.iter()) {
        keyed.push((i, Keyed::Row(*r)));
    }
    for (i, c) in indices("pick_col").into_iter().zip(raw.pick_col.iter()) {
        keyed.push((i, Keyed::Col(*c)));
    }
    for (ic, xy) in indices("pick_px")
        .chunks(2)
        .zip(raw.pick_px.as_chunks::<2>().0)
    {
        keyed.push((ic[0], Keyed::Px(xy[0], xy[1])));
    }
    for (ic, v) in indices("cam_pose")
        .chunks(5)
        .zip(raw.cam_pose.as_chunks::<5>().0)
    {
        // Degrees on the CLI, radians in the op stream (unchanged semantics).
        keyed.push((
            ic[0],
            Keyed::CamPose([v[0], v[1], v[2]], v[3].to_radians(), v[4].to_radians()),
        ));
    }
    for (i, v) in indices("verb").into_iter().zip(raw.verb.iter()) {
        keyed.push((i, Keyed::Verb(v.clone())));
    }
    for (i, p) in indices("highlight").into_iter().zip(raw.highlight.iter()) {
        keyed.push((i, Keyed::Highlight(p.clone())));
    }
    keyed.sort_by_key(|(i, _)| *i);

    let mut ops = Vec::new();
    for (_, k) in keyed {
        match k {
            Keyed::PickFile(f) => ops.push(Op::Pick(PickCommand::File(f))),
            Keyed::Row(r) => set_pick_row_col(&mut ops, Some(r), None),
            Keyed::Col(c) => set_pick_row_col(&mut ops, None, Some(c)),
            Keyed::Px(x, y) => ops.push(Op::Pick(PickCommand::Pixel { x, y })),
            Keyed::CamPose(p, yaw, pitch) => ops.push(Op::CamPose(p, yaw, pitch)),
            Keyed::Verb(v) => ops.push(Op::Verb(v)),
            Keyed::Highlight(p) => ops.push(Op::Highlight(p)),
        }
    }
    ops
}
