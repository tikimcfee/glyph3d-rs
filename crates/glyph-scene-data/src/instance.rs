//! The GPU wire types: the per-frame uniform blocks, repr(C) mirrors of the
//! WGSL layouts with the encase-derived assertions pinned against bytemuck's
//! bytes in `layout_tests`. Extracted from `glyph_scene.rs` in the 2026-09
//! code-shape refactor — a pure move; `pub(super)` stands in for the
//! same-module privacy the uniform types had.
//!
//! Since the 2026-10 field-mode split the glyph RECORDS live in their crates
//! and are re-exported here under their old paths, so every producer keeps
//! compiling unchanged: the 48 B `GlyphInstance` and 80 B `GroupRow` in the
//! mode-neutral contract (`glyph-field`), with their layout pins. (The 32 B
//! `RenderSlot` was re-exported here from the Instanced mode until that
//! field was retired, 2026-10-31.)
//!
//! No shader binds the 48 B `GlyphInstance`: HyperLayout's host path and
//! the agent-session staging produce it, and the field transcodes it into
//! its own slot field-wise, so the vertex math reads the same values and
//! the goldens stay byte-equal by construction.

use bytemuck::{Pod, Zeroable};

pub use glyph_field::{FieldParams, GlyphInstance, GroupRow};

/// Alias to the unified 48 B [`FieldParams`] uniform (`@group(0) @binding(1)`).
pub type Params = FieldParams;

/// Frame uniform — 112 B (`7 × vec4`, strict 16-byte uniform alignment),
/// bound at `@group(0) @binding(0)`. `view_proj` sits at offset 0..64,
/// `eye` + `_pad0` at 64..80, `viewport` + `px_scale` + `time` at 80..96,
/// and `flags` + `_pad1` at 96..112.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, encase::ShaderType)]
pub struct FrameUniform {
    pub view_proj: [f32; 16],
    pub eye: [f32; 3],
    pub _pad0: f32,
    pub viewport: [f32; 2],
    pub px_scale: f32,
    pub time: f32,
    pub flags: u32,
    pub _pad1: [u32; 3],
}

const _: () = {
    assert!(std::mem::size_of::<FrameUniform>() == 112);
    assert!(std::mem::size_of::<FrameUniform>().is_multiple_of(16));
};

// vec4s) are mirrored by hand in the repr(C) structs above — the Stage G
// strided-color bug came from exactly this mirroring. encase's derive computes
// WGSL-layout size/offsets independently; these tests pin the two
// representations against each other AND against bytemuck's raw bytes, so a
// layout edit that disagrees with the shaders fails `cargo test` at compile
// time instead of corrupting a render.
#[cfg(test)]
mod layout_tests {
    use super::*;
    use encase::{ShaderSize, ShaderType};

    #[test]
    fn frame_uniform_size_and_offsets() {
        assert_eq!(
            std::mem::size_of::<FrameUniform>(),
            112,
            "FrameUniform must be 112 B (7 × vec4, strict 16 B uniform alignment)"
        );
        assert_eq!(std::mem::size_of::<FrameUniform>() % 16, 0);
        let expected = [
            ("view_proj", 0),
            ("eye", 64),
            ("_pad0", 76),
            ("viewport", 80),
            ("px_scale", 88),
            ("time", 92),
            ("flags", 96),
            ("_pad1", 100),
        ];
        for (i, (name, off)) in expected.iter().enumerate() {
            assert_eq!(
                FrameUniform::METADATA.offset(i),
                *off as u64,
                "field {name} offset"
            );
        }
        assert_eq!(<FrameUniform as ShaderSize>::SHADER_SIZE.get(), 112);

        let sample = FrameUniform {
            view_proj: [
                1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0,
                16.0,
            ],
            eye: [17.0, 18.0, 19.0],
            _pad0: 0.0,
            viewport: [1600.0, 1000.0],
            px_scale: 866.0,
            time: 1.5,
            flags: 1,
            _pad1: [0; 3],
        };
        let mut buf = Vec::<u8>::new();
        encase::StorageBuffer::new(&mut buf).write(&sample).unwrap();
        assert_eq!(buf.len(), 112);
        assert_eq!(&buf[..], bytemuck::bytes_of(&sample));
    }

    #[test]
    fn params_size_and_alignment() {
        assert_eq!(
            std::mem::size_of::<Params>(),
            48,
            "Params (FieldParams) must be 48 B (3 × vec4)"
        );
        assert_eq!(std::mem::align_of::<Params>(), 4);
    }
}
