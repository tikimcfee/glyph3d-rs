use super::args::RawOps;
pub use crate::scene_data::{parse_verb, VERB_HEADS};
use crate::scene_data::{PickCommand, Verb};
pub use glyph_engine::ops::{apply_op, Op};
use std::path::PathBuf;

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
