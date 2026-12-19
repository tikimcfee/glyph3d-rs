//! Validate every WGSL form of the unified Derived field with `naga` — the
//! exact compiler wgpu 30 bundles:
//! 1. Desktop 3-bind-group hardware-derivative shader (`glyph_field_derived.wgsl`)
//! 2. Apple TBDR analytic-footprint form (`glyph_field::analytic_source`) — 0 hardware derivatives
//! 3. GLES 3.1 zero-storage-buffer downlevel form (`glyph_field_derived::gles_source`) — 0 storage buffers

use std::path::{Path, PathBuf};

fn shaders_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders")
}

fn validate_wgsl(label: &str, src: &str, caps: naga::valid::Capabilities) -> naga::Module {
    let module = naga::front::wgsl::parse_str(src)
        .unwrap_or_else(|e| panic!("WGSL parse error in {label}:\n{e}"));
    naga::valid::Validator::new(naga::valid::ValidationFlags::all(), caps)
        .validate(&module)
        .unwrap_or_else(|e| panic!("WGSL validation error in {label}:\n{e}"));
    module
}

fn assert_struct_layout(
    module: &naga::Module,
    name: &str,
    expected_span: usize,
    expected_members: &[(&str, u32)],
) {
    let (span, members) = module
        .types
        .iter()
        .find_map(|(_, ty)| match (&ty.inner, ty.name.as_deref()) {
            (naga::TypeInner::Struct { members, span }, Some(n)) if n == name => {
                Some((*span as usize, members.as_slice()))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("WGSL struct {name} not found"));
    assert_eq!(span, expected_span, "WGSL struct {name} span mismatch");
    for (field, offset) in expected_members {
        let actual = members
            .iter()
            .find(|m| m.name.as_deref() == Some(*field))
            .unwrap_or_else(|| panic!("WGSL struct {name}.{field} not found"))
            .offset;
        assert_eq!(actual, *offset, "WGSL struct {name}.{field} offset");
    }
}

#[test]
fn desktop_wgsl_validates_and_matches_rust_struct_layouts() {
    let mut files: Vec<PathBuf> = std::fs::read_dir(shaders_dir())
        .expect("shaders/ must exist")
        .map(|e| e.expect("read_dir entry").path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "wgsl"))
        .collect();
    files.sort();
    let names: Vec<String> = files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        ["glyph_field_derived.wgsl"],
        "shader file set changed"
    );

    let module = validate_wgsl(
        "glyph_field_derived.wgsl",
        glyph_field_derived::GLYPH_FIELD_DERIVED_WGSL,
        naga::valid::Capabilities::all(),
    );

    // Verify every WGSL struct span and member offset matches Rust exactly.
    assert_struct_layout(
        &module,
        "DerivedSlot",
        std::mem::size_of::<glyph_field_derived::DerivedSlot>(),
        &[
            ("x", 0),
            ("row", 4),
            ("glyph_and_wrap", 8),
            ("color", 12),
            ("item_and_group", 16),
        ],
    );
    assert_struct_layout(
        &module,
        "ItemParamsGpu",
        std::mem::size_of::<glyph_field::ItemParamsGpu>(),
        &[
            ("line_height", 0),
            ("origin_y", 4),
            ("origin_z", 8),
            ("z_step", 12),
            ("z_step_lo", 16),
            ("band_stride_y", 20),
            ("depth_per_band", 24),
            ("depth_per_col", 28),
            ("page_rows", 32),
            ("pages_wide", 36),
            ("page_cols", 40),
            ("scroll_rows", 44),
            ("flags", 48),
            ("line_height_lo", 52),
            ("group", 56),
            ("origin_x", 60),
            ("cell_w", 64),
            ("glyph_h", 68),
            ("glyph_y_off", 72),
            ("_pad0", 76),
        ],
    );
    assert_struct_layout(
        &module,
        "FieldParams",
        std::mem::size_of::<glyph_field::FieldParams>(),
        &[
            ("max_groups", 0),
            ("greek_mode", 4),
            ("flags", 8),
            ("_pad0", 12),
            ("dilate_px", 16),
            ("soften", 20),
            ("min_lo", 24),
            ("min_hi", 28),
            ("greek_onset_px", 32),
            ("text_gamma", 36),
            ("text_softness", 40),
            ("_pad1", 44),
        ],
    );
    assert_struct_layout(
        &module,
        "EmojiAtlasParams",
        std::mem::size_of::<glyph_field::EmojiAtlasParams>(),
        &[
            ("cell_size", 0),
            ("cols", 8),
            ("rows", 12),
            ("layer_size", 16),
            ("layers", 24),
            ("mip_levels", 28),
        ],
    );
    assert_struct_layout(
        &module,
        "Camera",
        96,
        &[
            ("view_proj", 0),
            ("eye", 64),
            ("_pad0", 76),
            ("viewport", 80),
            ("px_scale", 88),
            ("time", 92),
        ],
    );

    // @group(1) (shared atlas) must have ZERO storage buffers so it binds identically on GLES 3.1.
    assert_eq!(
        naga_checks::storage_buffers_in_group(&module, 1),
        0,
        "@group(1) shared atlas must contain zero storage buffers"
    );
    // Desktop hardware shader uses 2 derivatives (dpdx + dpdy) + 1 implicit textureSample.
    assert_eq!(
        naga_checks::hardware_derivatives(&module),
        3,
        "desktop hardware form must have dpdx + dpdy + emoji textureSample"
    );
}

/// Apple TBDR analytic-footprint form (C35): validates cleanly, reads
/// `Camera.viewport` at offset 80, and takes ZERO hardware derivatives.
#[test]
fn analytic_footprint_form_validates_and_takes_no_hardware_derivative() {
    let src = glyph_field::analytic_source(glyph_field_derived::GLYPH_FIELD_DERIVED_WGSL);
    let module = validate_wgsl("analytic", &src, naga::valid::Capabilities::all());
    assert_eq!(
        naga_checks::hardware_derivatives(&module),
        0,
        "the analytic form must take zero hardware derivatives"
    );
    assert_struct_layout(&module, "Camera", 96, &[("viewport", 80)]);
    assert_eq!(naga_checks::storage_buffers_in_group(&module, 1), 0);
}

/// GLES 3.1 downlevel form (e.g. mobile Adreno 509 / freedreno FD509): validates under
/// strict baseline `Capabilities::empty()`, contains ZERO storage buffers in
/// ANY stage or bind group, and matches 256 B `GlesDrawUniform` layout.
#[test]
fn gles_downlevel_form_validates_with_zero_storage_buffers() {
    let src = glyph_field_derived::gles_source(glyph_field_derived::GLYPH_FIELD_DERIVED_WGSL);
    let module = validate_wgsl("gles", &src, naga::valid::Capabilities::empty());
    assert_eq!(
        naga_checks::total_storage_buffers(&module),
        0,
        "GLES 3.1 downlevel shader must declare zero storage buffers"
    );
    assert_struct_layout(
        &module,
        "GlesDrawUniform",
        std::mem::size_of::<glyph_field::GlesDrawUniform>(),
        &[
            ("group_cols", 0),
            ("item", 96),
            ("clip_box", 176),
            ("draw_meta", 240),
        ],
    );
    // Verify @group(1) bindings stayed intact (0..=4).
    let g1_bindings = naga_checks::bindings_in_group(&module, 1);
    assert_eq!(g1_bindings, [0, 1, 2, 3, 4]);
    // Verify @group(0) bindings are 0..=2 (camera, params, dynamic GlesDrawUniform).
    let g0_bindings = naga_checks::bindings_in_group(&module, 0);
    assert_eq!(g0_bindings, [0, 1, 2]);
    // Verify @group(2) is completely gone.
    assert!(naga_checks::bindings_in_group(&module, 2).is_empty());
}

mod naga_checks {
    pub fn hardware_derivatives(module: &naga::Module) -> usize {
        let count = |f: &naga::Function| {
            f.expressions
                .iter()
                .filter(|(_, e)| match e {
                    naga::Expression::Derivative { .. } => true,
                    naga::Expression::ImageSample { level, .. } => {
                        matches!(level, naga::SampleLevel::Auto)
                    }
                    _ => false,
                })
                .count()
        };
        module
            .functions
            .iter()
            .map(|(_, f)| count(f))
            .sum::<usize>()
            + module
                .entry_points
                .iter()
                .map(|ep| count(&ep.function))
                .sum::<usize>()
    }

    pub fn total_storage_buffers(module: &naga::Module) -> usize {
        module
            .global_variables
            .iter()
            .filter(|(_, gv)| matches!(gv.space, naga::AddressSpace::Storage { .. }))
            .count()
    }

    pub fn storage_buffers_in_group(module: &naga::Module, group: u32) -> usize {
        module
            .global_variables
            .iter()
            .filter(|(_, gv)| {
                matches!(gv.space, naga::AddressSpace::Storage { .. })
                    && gv.binding.is_some_and(|b| b.group == group)
            })
            .count()
    }

    pub fn bindings_in_group(module: &naga::Module, group: u32) -> Vec<u32> {
        let mut out: Vec<u32> = module
            .global_variables
            .iter()
            .filter_map(|(_, gv)| {
                gv.binding
                    .and_then(|b| (b.group == group).then_some(b.binding))
            })
            .collect();
        out.sort_unstable();
        out
    }
}
