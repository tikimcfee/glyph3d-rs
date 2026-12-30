//! Font outline extraction and Slug quadratic-curve encoding.
//!
//! Converts a `skrifa::FontRef`'s glyph outline into packed quadratic Bézier curves
//! normalised to the glyph's own cell (`x` over `[0, advance]`, `y` over `[descender, ascender]`,
//! y up), matching `assets/atlas/FORMAT.md` and `slugData.js`.
//!
//! - TrueType (`glyf`) outlines are already quadratic and pass through directly.
//! - Straight lines become degenerate quadratics with `P1` at the midpoint.
//! - Open contours close explicitly if the end point differs from the start by > 0.01 fu.
//! - CFF cubic Béziers are converted to $G^1$-continuous quadratic splines via recursive
//!   de Casteljau subdivision until the exact maximum error is below tolerance. CFF outlines
//!   use counter-clockwise outer winding (opposite of TrueType's clockwise outer winding),
//!   so CFF curves are reversed to match TrueType winding — compatible with both signed
//!   (`clamp(cov, 0, 1)`) and unsigned (`abs(cov)`) Slug fragment shaders.

use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider};

/// Integer ink bounding box of an extracted glyph outline in font units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphRect {
    pub x_min: i16,
    pub y_min: i16,
    pub x_max: i16,
    pub y_max: i16,
}

fn tight_curve_rect(curves: &[Curve]) -> Option<GlyphRect> {
    if curves.is_empty() {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut include = |x: f64, y: f64| {
        if x < min_x {
            min_x = x;
        }
        if x > max_x {
            max_x = x;
        }
        if y < min_y {
            min_y = y;
        }
        if y > max_y {
            max_y = y;
        }
    };
    let quad_extrema = |p0: f64, p1: f64, p2: f64| -> Option<f64> {
        let denom = p0 - 2.0 * p1 + p2;
        if denom.abs() <= 1e-12 {
            return None;
        }
        let t = (p0 - p1) / denom;
        if (0.0..1.0).contains(&t) {
            let u = 1.0 - t;
            Some(u * u * p0 + 2.0 * u * t * p1 + t * t * p2)
        } else {
            None
        }
    };
    for c in curves {
        include(c.p0x, c.p0y);
        include(c.p2x, c.p2y);
        if let Some(ex) = quad_extrema(c.p0x, c.p1x, c.p2x) {
            include(ex, c.p0y);
        }
        if let Some(ey) = quad_extrema(c.p0y, c.p1y, c.p2y) {
            include(c.p0x, ey);
        }
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    let clamp_i16 = |v: f64| v.clamp(i16::MIN as f64, i16::MAX as f64) as i16;
    Some(GlyphRect {
        x_min: clamp_i16(min_x.floor()),
        y_min: clamp_i16(min_y.floor()),
        x_max: clamp_i16(max_x.ceil()),
        y_max: clamp_i16(max_y.ceil()),
    })
}

use crate::constants::{pack_u16, U32S_PER_CURVE};
use crate::metrics::FontExtents;

/// A quadratic Bézier curve `(P0, P1, P2)` in un-packed floating-point coordinates
/// (either font units before normalisation or `[0, 1]` cell coordinates after).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    pub p0x: f64,
    pub p0y: f64,
    pub p1x: f64,
    pub p1y: f64,
    pub p2x: f64,
    pub p2y: f64,
}

/// A quadratic Bézier curve packed in the engine's `curves` texture format:
/// two RGBA32Uint texels, each coordinate quantised to `0..=65535`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackedCurve {
    pub p0x: u32,
    pub p0y: u32,
    pub p1x: u32,
    pub p1y: u32,
    pub p2x: u32,
    pub p2y: u32,
}

impl PackedCurve {
    /// Pack a normalised `[0, 1]` curve into texel coordinates.
    #[inline]
    pub fn pack(curve: Curve) -> Self {
        Self {
            p0x: pack_u16(curve.p0x),
            p0y: pack_u16(curve.p0y),
            p1x: pack_u16(curve.p1x),
            p1y: pack_u16(curve.p1y),
            p2x: pack_u16(curve.p2x),
            p2y: pack_u16(curve.p2y),
        }
    }

    /// The two RGBA32Uint texels (`8` `u32` words) written to the curve texture.
    #[inline]
    pub const fn to_texels(self) -> [u32; U32S_PER_CURVE as usize] {
        [
            self.p0x, self.p0y, self.p1x, self.p1y, self.p2x, self.p2y, 0, 0,
        ]
    }

    /// Reconstruct a `PackedCurve` from its two RGBA32Uint texels.
    #[inline]
    pub const fn from_texels(texels: [u32; U32S_PER_CURVE as usize]) -> Self {
        Self {
            p0x: texels[0],
            p0y: texels[1],
            p1x: texels[2],
            p1y: texels[3],
            p2x: texels[4],
            p2y: texels[5],
        }
    }
}

/// Control-point-hull bounding box in font units or normalised cell coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurveBBox {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

/// Tight control-point-hull ink bounds of a `GLYPH_MODE_INK` glyph in shared em units
/// (`font_units / units_per_em`), relative to `(pen_x, baseline)` with `+Y` up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InkBounds {
    /// Left edge of the control-point hull relative to `pen_x`, in em units.
    pub ink_origin_x_em: f32,
    /// Bottom edge of the control-point hull relative to `baseline`, in em units.
    pub ink_origin_y_em: f32,
    /// Width of the control-point hull in em units (`> 0.0`).
    pub ink_width_em: f32,
    /// Height of the control-point hull in em units (`> 0.0`).
    pub ink_height_em: f32,
}

impl InkBounds {
    /// Pack the 4 `f32` em-space bounds into one `RGBA32Uint` inline header texel
    /// stored at `curves[band_start + 0]` for `GLYPH_MODE_INK`.
    #[inline]
    #[must_use]
    pub const fn to_header_texel(self) -> [u32; 4] {
        [
            self.ink_origin_x_em.to_bits(),
            self.ink_origin_y_em.to_bits(),
            self.ink_width_em.to_bits(),
            self.ink_height_em.to_bits(),
        ]
    }

    /// Unpack one `RGBA32Uint` inline header texel back into [`InkBounds`].
    #[inline]
    #[must_use]
    pub const fn from_header_texel(texel: [u32; 4]) -> Self {
        Self {
            ink_origin_x_em: f32::from_bits(texel[0]),
            ink_origin_y_em: f32::from_bits(texel[1]),
            ink_width_em: f32::from_bits(texel[2]),
            ink_height_em: f32::from_bits(texel[3]),
        }
    }
}

/// Result of encoding a single glyph tightly to its control-point hull (`GLYPH_MODE_INK`).
#[derive(Clone, Debug)]
pub struct EncodedInkGlyph {
    /// Packed curves normalized to `[0, 1]^2` over `ink_bounds` at full `u16` precision.
    /// Empty for whitespace / zero-area glyphs.
    pub curves: Vec<PackedCurve>,
    /// Horizontal advance in shared em units (`advance_font_units / units_per_em`).
    pub advance_em: f32,
    /// Tight control-point-hull bounds in em units relative to `(pen_x, baseline)`,
    /// or `None` when `curves` is empty.
    pub ink_bounds: Option<InkBounds>,
    /// True if any cubic Bézier curves were converted (e.g. from a CFF outline).
    pub had_cubics: bool,
}

/// Result of encoding a single glyph.
#[derive(Clone, Debug)]
pub struct EncodedGlyph {
    /// Packed curves in cell-normalised u16 coordinates. Empty for whitespace / blank glyphs.
    pub curves: Vec<PackedCurve>,
    /// This glyph's horizontal advance in its own font's units (the X normalisation denominator).
    pub advance_fu: i32,
    /// Conservative control-point-hull bounding box in font units (`None` when `curves` is empty).
    pub raw_bbox: Option<CurveBBox>,
    /// Maximum fraction of `advance_fu` by which the hull overhangs `[0, advance_fu]`, if > 1%.
    pub overhang_fraction: Option<f64>,
    /// True if any cubic Bézier curves were converted (e.g. from a CFF outline).
    pub had_cubics: bool,
}

/// Maximum subdivision depth when converting a CFF cubic Bézier into quadratics.
/// Each split divides the approximation error by 8, so depth 6 gives a 262,144x reduction.
const MAX_CUBIC_SPLIT_DEPTH: u32 = 6;

/// Tolerance for cubic-to-quadratic conversion, as a fraction of the font's vertical em.
/// `1 / 4096` of an em (~0.25 fu on a 1000-upem CFF font) is ~16 u16 texel steps worst-case
/// while keeping curve counts compact (typically 2 or 4 quadratics per cubic).
const CUBIC_TOLERANCE_EM: f64 = 1.0 / 4096.0;

/// Collects `skrifa::outline::OutlinePen` callbacks directly into raw font-unit quadratic curves.
pub struct OutlineCollector {
    curves: Vec<Curve>,
    current_x: f64,
    current_y: f64,
    start_x: f64,
    start_y: f64,
    cubic_tolerance: f64,
    had_cubics: bool,
}

impl OutlineCollector {
    /// Create a collector with the given cubic-to-quadratic error tolerance in font units.
    pub fn new(cubic_tolerance: f64) -> Self {
        Self {
            curves: Vec::new(),
            current_x: 0.0,
            current_y: 0.0,
            start_x: 0.0,
            start_y: 0.0,
            cubic_tolerance: cubic_tolerance.max(1e-4),
            had_cubics: false,
        }
    }

    /// Consume the collector and return its raw font-unit curves and whether any cubics occurred.
    pub fn into_curves(self) -> (Vec<Curve>, bool) {
        (self.curves, self.had_cubics)
    }

    fn push_cubic(
        &mut self,
        p0: (f64, f64),
        c1: (f64, f64),
        c2: (f64, f64),
        p3: (f64, f64),
        depth: u32,
    ) {
        // Exact error vector D = P3 - 3*C2 + 3*C1 - P0.
        // For the G1-continuous 2-quadratic midpoint split, max ||C(t) - Q(t)|| = ||D|| / 54.
        let dx = p3.0 - 3.0 * c2.0 + 3.0 * c1.0 - p0.0;
        let dy = p3.1 - 3.0 * c2.1 + 3.0 * c1.1 - p0.1;
        let dist = dx.hypot(dy);

        // Near-quadratic or near-linear cubic: one midpoint quadratic has exact max error ||D|| / (12 * sqrt(3)).
        if dist / (12.0 * 3.0_f64.sqrt()) <= self.cubic_tolerance {
            let q1x = 0.75 * (c1.0 + c2.0) - 0.25 * (p0.0 + p3.0);
            let q1y = 0.75 * (c1.1 + c2.1) - 0.25 * (p0.1 + p3.1);
            self.curves.push(Curve {
                p0x: p0.0,
                p0y: p0.1,
                p1x: q1x,
                p1y: q1y,
                p2x: p3.0,
                p2y: p3.1,
            });
            return;
        }

        let err_two_quad = dist / 54.0;
        if err_two_quad <= self.cubic_tolerance || depth >= MAX_CUBIC_SPLIT_DEPTH {
            // Two G1-continuous quadratics meeting at the exact cubic midpoint M = C(0.5):
            //   Qa = (P0 + 3*C1) / 4,  Qb = (3*C2 + P3) / 4,  M = (Qa + Qb) / 2.
            let qax = 0.25 * p0.0 + 0.75 * c1.0;
            let qay = 0.25 * p0.1 + 0.75 * c1.1;
            let qbx = 0.75 * c2.0 + 0.25 * p3.0;
            let qby = 0.75 * c2.1 + 0.25 * p3.1;
            let mx = 0.5 * (qax + qbx);
            let my = 0.5 * (qay + qby);
            self.curves.push(Curve {
                p0x: p0.0,
                p0y: p0.1,
                p1x: qax,
                p1y: qay,
                p2x: mx,
                p2y: my,
            });
            self.curves.push(Curve {
                p0x: mx,
                p0y: my,
                p1x: qbx,
                p1y: qby,
                p2x: p3.0,
                p2y: p3.1,
            });
            return;
        }

        // De Casteljau split at t = 0.5; each half's D shrinks by 8x.
        let m01 = (0.5 * (p0.0 + c1.0), 0.5 * (p0.1 + c1.1));
        let m12 = (0.5 * (c1.0 + c2.0), 0.5 * (c1.1 + c2.1));
        let m23 = (0.5 * (c2.0 + p3.0), 0.5 * (c2.1 + p3.1));
        let m012 = (0.5 * (m01.0 + m12.0), 0.5 * (m01.1 + m12.1));
        let m123 = (0.5 * (m12.0 + m23.0), 0.5 * (m12.1 + m23.1));
        let mid = (0.5 * (m012.0 + m123.0), 0.5 * (m012.1 + m123.1));
        self.push_cubic(p0, m01, m012, mid, depth + 1);
        self.push_cubic(mid, m123, m23, p3, depth + 1);
    }
}

impl OutlinePen for OutlineCollector {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = (x as f64, y as f64);
        self.start_x = x;
        self.start_y = y;
        self.current_x = x;
        self.current_y = y;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let (ex, ey) = (x as f64, y as f64);
        self.curves.push(Curve {
            p0x: self.current_x,
            p0y: self.current_y,
            p1x: (self.current_x + ex) * 0.5,
            p1y: (self.current_y + ey) * 0.5,
            p2x: ex,
            p2y: ey,
        });
        self.current_x = ex;
        self.current_y = ey;
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (cpx, cpy, ex, ey) = (x1 as f64, y1 as f64, x as f64, y as f64);
        self.curves.push(Curve {
            p0x: self.current_x,
            p0y: self.current_y,
            p1x: cpx,
            p1y: cpy,
            p2x: ex,
            p2y: ey,
        });
        self.current_x = ex;
        self.current_y = ey;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.had_cubics = true;
        let p0 = (self.current_x, self.current_y);
        let c1 = (x1 as f64, y1 as f64);
        let c2 = (x2 as f64, y2 as f64);
        let p3 = (x as f64, y as f64);
        self.push_cubic(p0, c1, c2, p3, 0);
        self.current_x = p3.0;
        self.current_y = p3.1;
    }

    fn close(&mut self) {
        if (self.current_x - self.start_x).abs() > 0.01
            || (self.current_y - self.start_y).abs() > 0.01
        {
            self.curves.push(Curve {
                p0x: self.current_x,
                p0y: self.current_y,
                p1x: (self.current_x + self.start_x) * 0.5,
                p1y: (self.current_y + self.start_y) * 0.5,
                p2x: self.start_x,
                p2y: self.start_y,
            });
        }
        self.current_x = self.start_x;
        self.current_y = self.start_y;
    }
}

/// Returns true when the face uses CFF/CFF2 outlines (which use CCW outer winding,
/// the opposite of TrueType `glyf`'s CW outer winding).
#[inline]
pub fn is_cff_face(face: &FontRef<'_>) -> bool {
    face.cff().is_ok() || face.cff2().is_ok()
}

/// Extract raw font-unit quadratic curves for `glyph_id` (reversing CFF CCW winding to match CW),
/// along with its tight ink bounding box.
pub fn extract_raw_curves(
    face: &FontRef<'_>,
    location: LocationRef<'_>,
    glyph_id: GlyphId,
    extents: FontExtents,
) -> (Vec<Curve>, Option<GlyphRect>, bool) {
    let Some(outline) = face.outline_glyphs().get(glyph_id) else {
        return (Vec::new(), None, false);
    };
    let y_range = extents.em_height();
    let cubic_tolerance = (y_range.abs().max(1.0)) * CUBIC_TOLERANCE_EM;
    let mut collector = OutlineCollector::new(cubic_tolerance);
    if outline
        .draw(
            DrawSettings::unhinted(Size::unscaled(), location),
            &mut collector,
        )
        .is_err()
    {
        return (Vec::new(), None, false);
    }
    let (mut raw_curves, had_cubics) = collector.into_curves();
    let rect = tight_curve_rect(&raw_curves);
    if rect.is_none() {
        return (Vec::new(), None, false);
    }
    if is_cff_face(face) && !raw_curves.is_empty() {
        reverse_curves(&mut raw_curves);
    }
    (raw_curves, rect, had_cubics)
}

/// Encode a single glyph from a `skrifa::FontRef` into packed Slug curves normalised to its cell.
///
/// `extents` must be the vertical extents of `face` (already including line-gap adjustment if
/// enabled on that font). X is normalised by the glyph's own horizontal advance; Y is normalised
/// by `[extents.descender, extents.ascender]` with y up.
pub fn encode_glyph(
    face: &FontRef<'_>,
    location: LocationRef<'_>,
    glyph_id: GlyphId,
    extents: FontExtents,
) -> EncodedGlyph {
    let advance_fu = face
        .glyph_metrics(Size::unscaled(), location)
        .advance_width(glyph_id)
        .unwrap_or(0.0)
        .round() as i32;
    let (raw_curves, _rect, had_cubics) = extract_raw_curves(face, location, glyph_id, extents);
    encode_raw_curves(&raw_curves, advance_fu, extents, had_cubics)
}

/// One placed glyph part of a composite cluster, matching `slugData.js::encodeComposite`:
/// its curves are translated by `(offset_x_fu, offset_y_fu)` in its own font's units and
/// normalised across `units_per_cell` horizontally and `[extents.descender, extents.ascender]`
/// vertically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CompositePart {
    pub font_index: usize,
    pub glyph_id: u16,
    pub offset_x_fu: i32,
    pub offset_y_fu: i32,
    pub units_per_cell: i32,
}

/// Normalise and pack raw font-unit curves of one composite part into cell-space `PackedCurve`s.
pub fn encode_composite_part_curves(
    raw_curves: &[Curve],
    offset_x_fu: i32,
    offset_y_fu: i32,
    units_per_cell: i32,
    extents: FontExtents,
    out: &mut Vec<PackedCurve>,
) {
    let y_range = extents.em_height();
    if raw_curves.is_empty() || units_per_cell <= 0 || y_range <= 0.0 {
        return;
    }
    let xs = 1.0 / (units_per_cell as f64);
    let ys = 1.0 / y_range;
    let x0 = offset_x_fu as f64;
    let y0 = offset_y_fu as f64 - extents.descender;
    out.reserve(raw_curves.len());
    for c in raw_curves {
        out.push(PackedCurve::pack(Curve {
            p0x: (c.p0x + x0) * xs,
            p0y: (c.p0y + y0) * ys,
            p1x: (c.p1x + x0) * xs,
            p1y: (c.p1y + y0) * ys,
            p2x: (c.p2x + x0) * xs,
            p2y: (c.p2y + y0) * ys,
        }));
    }
}

/// Normalise and pack raw font-unit curves against `(advance_fu, extents)`.
///
/// Exposed for tests and synthetic outlines (e.g. verifying cubic conversion directly).
pub fn encode_raw_curves(
    raw_curves: &[Curve],
    advance_fu: i32,
    extents: FontExtents,
    had_cubics: bool,
) -> EncodedGlyph {
    if raw_curves.is_empty() {
        return EncodedGlyph {
            curves: Vec::new(),
            advance_fu,
            raw_bbox: None,
            overhang_fraction: None,
            had_cubics,
        };
    }

    let bbox = compute_bbox(raw_curves);
    let overhang_fraction = if advance_fu > 0 {
        let adv = advance_fu as f64;
        let over = (bbox.max_x - adv).max(-bbox.min_x);
        if over > adv * 0.01 {
            Some(over / adv)
        } else {
            None
        }
    } else {
        None
    };

    // Match slugData.js: multiply by 1/advance and 1/(ascender - descender) in IEEE-754 f64.
    let x_scale = if advance_fu > 0 {
        1.0 / (advance_fu as f64)
    } else {
        1.0
    };
    let y_range = extents.em_height();
    let y_scale = if y_range > 0.0 { 1.0 / y_range } else { 1.0 };
    let descender = extents.descender;

    let mut packed = Vec::with_capacity(raw_curves.len());
    for c in raw_curves {
        packed.push(PackedCurve::pack(Curve {
            p0x: c.p0x * x_scale,
            p0y: (c.p0y - descender) * y_scale,
            p1x: c.p1x * x_scale,
            p1y: (c.p1y - descender) * y_scale,
            p2x: c.p2x * x_scale,
            p2y: (c.p2y - descender) * y_scale,
        }));
    }

    EncodedGlyph {
        curves: packed,
        advance_fu,
        raw_bbox: Some(bbox),
        overhang_fraction,
        had_cubics,
    }
}

/// Encode a single glyph from a `skrifa::FontRef` into packed Slug curves normalized tightly
/// to its own control-point hull (`GLYPH_MODE_INK`) at full `u16` precision.
///
/// Unlike [`encode_glyph`] (cell-normalized `GLYPH_MODE_OUTLINE`), no coordinate is ever clamped
/// on italic overhangs, negative left sidebearings, wide multi-character ligatures, or
/// zero-advance combining marks. Returned [`InkBounds`] and `advance_em` are in shared OpenType
/// em units (`font_units / units_per_em`) relative to `(pen_x, baseline)` with `+Y` up.
pub fn encode_ink_glyph(
    face: &FontRef<'_>,
    location: LocationRef<'_>,
    glyph_id: GlyphId,
    units_per_em: u16,
    extents: FontExtents,
) -> EncodedInkGlyph {
    let advance_font_units = face
        .glyph_metrics(Size::unscaled(), location)
        .advance_width(glyph_id)
        .unwrap_or(0.0);
    let (raw_curves, _rect, had_cubics) = extract_raw_curves(face, location, glyph_id, extents);
    encode_raw_ink_curves(
        &raw_curves,
        advance_font_units,
        units_per_em,
        extents,
        had_cubics,
    )
}

/// Normalize and pack raw font-unit curves tightly to their control-point hull (`GLYPH_MODE_INK`)
/// in shared em units (`font_units / units_per_em`).
pub fn encode_raw_ink_curves(
    raw_curves: &[Curve],
    advance_font_units: f32,
    units_per_em: u16,
    extents: FontExtents,
    had_cubics: bool,
) -> EncodedInkGlyph {
    let em_denominator = if units_per_em > 0 {
        f64::from(units_per_em)
    } else {
        extents.em_height().abs().max(1.0)
    };
    let inverse_em = 1.0 / em_denominator;
    let advance_em = (f64::from(advance_font_units) * inverse_em) as f32;

    if raw_curves.is_empty() {
        return EncodedInkGlyph {
            curves: Vec::new(),
            advance_em,
            ink_bounds: None,
            had_cubics,
        };
    }

    let hull = compute_bbox(raw_curves);
    let hull_width_font_units = hull.max_x - hull.min_x;
    let hull_height_font_units = hull.max_y - hull.min_y;
    if !hull_width_font_units.is_finite()
        || !hull_height_font_units.is_finite()
        || hull_width_font_units <= 1e-6
        || hull_height_font_units <= 1e-6
    {
        return EncodedInkGlyph {
            curves: Vec::new(),
            advance_em,
            ink_bounds: None,
            had_cubics,
        };
    }

    let ink_bounds = InkBounds {
        ink_origin_x_em: (hull.min_x * inverse_em) as f32,
        ink_origin_y_em: (hull.min_y * inverse_em) as f32,
        ink_width_em: (hull_width_font_units * inverse_em) as f32,
        ink_height_em: (hull_height_font_units * inverse_em) as f32,
    };
    if ink_bounds.ink_width_em <= 0.0 || ink_bounds.ink_height_em <= 0.0 {
        return EncodedInkGlyph {
            curves: Vec::new(),
            advance_em,
            ink_bounds: None,
            had_cubics,
        };
    }

    let inverse_width = 1.0 / hull_width_font_units;
    let inverse_height = 1.0 / hull_height_font_units;
    let origin_x = hull.min_x;
    let origin_y = hull.min_y;

    let mut packed_curves = Vec::with_capacity(raw_curves.len());
    for curve in raw_curves {
        packed_curves.push(PackedCurve::pack(Curve {
            p0x: (curve.p0x - origin_x) * inverse_width,
            p0y: (curve.p0y - origin_y) * inverse_height,
            p1x: (curve.p1x - origin_x) * inverse_width,
            p1y: (curve.p1y - origin_y) * inverse_height,
            p2x: (curve.p2x - origin_x) * inverse_width,
            p2y: (curve.p2y - origin_y) * inverse_height,
        }));
    }

    EncodedInkGlyph {
        curves: packed_curves,
        advance_em,
        ink_bounds: Some(ink_bounds),
        had_cubics,
    }
}

/// Reverse the orientation of every curve (`P0 <-> P2`), flipping contour winding.
pub fn reverse_curves(curves: &mut [Curve]) {
    for c in curves {
        std::mem::swap(&mut c.p0x, &mut c.p2x);
        std::mem::swap(&mut c.p0y, &mut c.p2y);
    }
}

/// Compute the conservative control-point-hull bounding box of a non-empty curve slice.
pub fn compute_bbox(curves: &[Curve]) -> CurveBBox {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for c in curves {
        min_x = min_x.min(c.p0x).min(c.p1x).min(c.p2x);
        min_y = min_y.min(c.p0y).min(c.p1y).min(c.p2y);
        max_x = max_x.max(c.p0x).max(c.p1x).max(c.p2x);
        max_y = max_y.max(c.p0y).max(c.p1y).max(c.p2y);
    }
    CurveBBox {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

#[cfg(test)]
mod ink_tests {
    use super::*;
    use crate::constants::unpack_u16;

    const TEST_EXTENTS: FontExtents = FontExtents {
        ascender: 1600.0,
        descender: -448.0,
        line_gap: 0.0,
    };

    #[test]
    fn ink_encoding_never_clamps_overhangs_negative_lsb_ligatures_or_zero_advance_marks() {
        // Synthetic italic overhang + negative left sidebearing + tall ascender + deep descender
        // on a 2048-upem font with advance_font_units = 0 (combining mark / extreme overhang).
        let raw_curves = vec![
            Curve {
                p0x: -420.0,
                p0y: -700.0,
                p1x: 1200.0,
                p1y: 2500.0,
                p2x: 3680.0,
                p2y: 1800.0,
            },
            Curve {
                p0x: 3680.0,
                p0y: 1800.0,
                p1x: 1630.0,
                p1y: 550.0,
                p2x: -420.0,
                p2y: -700.0,
            },
        ];

        let encoded = encode_raw_ink_curves(&raw_curves, 0.0, 2048, TEST_EXTENTS, false);
        assert_eq!(encoded.advance_em, 0.0);
        assert_eq!(encoded.curves.len(), 2);

        let bounds = encoded.ink_bounds.expect("non-empty hull must have bounds");
        assert!((bounds.ink_origin_x_em - (-420.0 / 2048.0)).abs() < 1e-6);
        assert!((bounds.ink_origin_y_em - (-700.0 / 2048.0)).abs() < 1e-6);
        assert!((bounds.ink_width_em - (4100.0 / 2048.0)).abs() < 1e-6);
        assert!((bounds.ink_height_em - (3200.0 / 2048.0)).abs() < 1e-6);

        // Full u16 dynamic range: min reaches 0, max reaches 65535 on both axes.
        let mut min_u = u32::MAX;
        let mut max_u = 0u32;
        let mut min_v = u32::MAX;
        let mut max_v = 0u32;
        for curve in &encoded.curves {
            for x in [curve.p0x, curve.p1x, curve.p2x] {
                min_u = min_u.min(x);
                max_u = max_u.max(x);
            }
            for y in [curve.p0y, curve.p1y, curve.p2y] {
                min_v = min_v.min(y);
                max_v = max_v.max(y);
            }
        }
        assert_eq!(min_u, 0);
        assert_eq!(max_u, 65535);
        assert_eq!(min_v, 0);
        assert_eq!(max_v, 65535);

        // Reconstructing every control point from (ink_origin + u * ink_width) recovers the
        // original em-space coordinates to within 1 u16 step (~1/65535 of hull span).
        for (raw, packed) in raw_curves.iter().zip(&encoded.curves) {
            let check = |raw_x: f64, raw_y: f64, packed_x: u32, packed_y: u32| {
                let reconstructed_x_em =
                    bounds.ink_origin_x_em + unpack_u16(packed_x) * bounds.ink_width_em;
                let reconstructed_y_em =
                    bounds.ink_origin_y_em + unpack_u16(packed_y) * bounds.ink_height_em;
                assert!(
                    (reconstructed_x_em - (raw_x / 2048.0) as f32).abs()
                        <= bounds.ink_width_em / 65535.0 + 1e-5
                );
                assert!(
                    (reconstructed_y_em - (raw_y / 2048.0) as f32).abs()
                        <= bounds.ink_height_em / 65535.0 + 1e-5
                );
            };
            check(raw.p0x, raw.p0y, packed.p0x, packed.p0y);
            check(raw.p1x, raw.p1y, packed.p1x, packed.p1y);
            check(raw.p2x, raw.p2y, packed.p2x, packed.p2y);
        }

        // Inline header texel round-trips bit-exact.
        let header = bounds.to_header_texel();
        assert_eq!(InkBounds::from_header_texel(header), bounds);
    }

    #[test]
    fn ink_encoding_empty_and_zero_area_outlines_return_none_bounds() {
        let empty = encode_raw_ink_curves(&[], 512.0, 2048, TEST_EXTENTS, false);
        assert!(empty.curves.is_empty());
        assert!(empty.ink_bounds.is_none());
        assert_eq!(empty.advance_em, 0.25);

        let flat_line = vec![Curve {
            p0x: 0.0,
            p0y: 100.0,
            p1x: 200.0,
            p1y: 100.0,
            p2x: 400.0,
            p2y: 100.0,
        }];
        let degenerate = encode_raw_ink_curves(&flat_line, 400.0, 1000, TEST_EXTENTS, false);
        assert!(degenerate.curves.is_empty());
        assert!(degenerate.ink_bounds.is_none());
    }
}
