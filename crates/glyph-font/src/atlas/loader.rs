//! Font loading, lazy initialization, variable-axis validation, family registration,
//! metrics computation, and on-miss OS script fallback discovery for [`FontAtlas`].

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use skrifa::instance::{Location, LocationRef};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, MetadataProvider, Tag};

use crate::buffer::SlugBuffer;
use crate::families::{FaceSpec, FontSource, FontSpec, Variation};
use crate::fast_hash::{FxHashMap, FxHashSet};
use crate::metrics::{FamilyMetrics, FontExtents};
use crate::sprites::SpriteMetrics;
use crate::text_run::is_non_printing_or_zero_width;

use super::resolve::{FontAtlas, LookupCaches};
use super::slots::SlotTable;
use super::types::{
    next_routing_epoch, CmapCache, Face, FamilyId, FontError, FontFaceData, MissingGlyphPolicy,
};

/// Starting `font_index` reserved for lazily instantiated variable-axis faces stored in
/// [`VariableFacePool`] so dynamic weight/italic instances never collide with `FontAtlas::fonts`
/// (even when `register_family` or `discover_os_fallback_font` later appends static fonts).
pub(super) const VARIABLE_FACE_INDEX_BASE: usize = 1 << 24;

const VARIABLE_FACE_CHUNK_SIZE: usize = 16;
const VARIABLE_FACE_CHUNK_COUNT: usize = 64;
const VARIABLE_FACE_POOL_CAPACITY: usize = VARIABLE_FACE_CHUNK_SIZE * VARIABLE_FACE_CHUNK_COUNT;

/// Append-only, zero-boot-allocation pool of lazily instantiated variable-axis [`LoadedFont`]
/// faces sharing `Arc<[u8]>` and `Arc<CmapCache>` with their base font.
///
/// Uses chunked `OnceLock` storage so `&FontAtlas` callers (such as `ShaperFontSource`) can
/// instantiate optical weights on demand and return bare `&self`-lifetime [`FontFaceData`]
/// references with zero `unsafe` code and zero boot-time overhead.
pub(super) struct VariableFacePool {
    index_by_key: Mutex<FxHashMap<(usize, u16), usize>>,
    chunks: [OnceLock<Box<[OnceLock<LoadedFont>; VARIABLE_FACE_CHUNK_SIZE]>>;
        VARIABLE_FACE_CHUNK_COUNT],
}

impl VariableFacePool {
    pub(super) fn new() -> Self {
        Self {
            index_by_key: Mutex::new(FxHashMap::default()),
            chunks: std::array::from_fn(|_| OnceLock::new()),
        }
    }

    pub(super) fn get(&self, pool_slot: usize) -> Option<&LoadedFont> {
        let chunk_index = pool_slot / VARIABLE_FACE_CHUNK_SIZE;
        let slot_in_chunk = pool_slot % VARIABLE_FACE_CHUNK_SIZE;
        self.chunks
            .get(chunk_index)?
            .get()?
            .get(slot_in_chunk)?
            .get()
    }

    pub(super) fn get_or_insert(
        &self,
        base_font_index: usize,
        quantized_weight: u16,
        build: impl FnOnce() -> Option<LoadedFont>,
    ) -> Option<usize> {
        let mut index_map = self
            .index_by_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&existing_slot) = index_map.get(&(base_font_index, quantized_weight)) {
            return Some(VARIABLE_FACE_INDEX_BASE + existing_slot);
        }
        let next_slot = index_map.len();
        if next_slot >= VARIABLE_FACE_POOL_CAPACITY {
            return None;
        }
        let loaded = build()?;
        let chunk_index = next_slot / VARIABLE_FACE_CHUNK_SIZE;
        let slot_in_chunk = next_slot % VARIABLE_FACE_CHUNK_SIZE;
        let chunk = self.chunks[chunk_index]
            .get_or_init(|| Box::new(std::array::from_fn(|_| OnceLock::new())));
        let _ = chunk[slot_in_chunk].set(loaded);
        index_map.insert((base_font_index, quantized_weight), next_slot);
        Some(VARIABLE_FACE_INDEX_BASE + next_slot)
    }
}

const FACE_SUFFIXES: [(Face, &str); 3] = [
    (Face::Bold, " Bold"),
    (Face::Italic, " Italic"),
    (Face::BoldItalic, " Bold Italic"),
];

pub(super) struct LoadedFont {
    pub(super) name: String,
    pub(super) bytes: Arc<[u8]>,
    pub(super) face_index: u32,
    /// Pre-validated normalized variation location (empty for default/static fonts).
    location: Location,
    /// User-space variation settings configured for this face (empty for static/default faces).
    variations: Vec<Variation>,
    /// Cached Unicode `cmap` lookup table (shared via `Arc` across variable instances of one file).
    cmap: Arc<CmapCache>,
    pub(super) upem: u16,
    pub(super) extents: FontExtents,
    /// OpenType `wght` axis `(min, max)` range when this face is a variable font declaring `wght`.
    pub(super) wght_axis_range: Option<(f32, f32)>,
    pub(super) include_line_gap: bool,
    pub(super) line_height_scale: f64,
    /// Index of the font whose bytes this one shares (`None` if it owns its own file).
    pub(super) instance_of: Option<usize>,
    #[cfg(test)]
    pub(super) parse_calls: std::sync::atomic::AtomicUsize,
}

impl LoadedFont {
    #[inline]
    pub(super) fn glyph_id(&self, cp: u32) -> Option<u16> {
        self.cmap.get(cp)
    }

    /// Re-parse `self.bytes` as a `skrifa::FontRef` with zero heap allocations
    /// (used only when encoding a new outline glyph or reading family metrics).
    #[inline]
    pub(super) fn parse_face(&self) -> Option<FontRef<'_>> {
        #[cfg(test)]
        self.parse_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FontRef::from_index(&self.bytes, self.face_index).ok()
    }

    #[inline]
    pub(super) fn location(&self) -> LocationRef<'_> {
        LocationRef::from(&self.location)
    }

    #[inline]
    pub(super) fn normalized_coords(&self) -> &[skrifa::instance::NormalizedCoord] {
        self.location.coords()
    }

    #[inline]
    pub(super) fn variations(&self) -> &[Variation] {
        &self.variations
    }
}

pub(super) enum PendingFont {
    Upright(Box<FontSpec>),
    Face {
        face_spec: FaceSpec,
        include_line_gap: bool,
        line_height_scale: f64,
        upright_idx: usize,
    },
}

pub(super) struct FontEntry {
    pub(super) name: String,
    /// Face font indices `[regular, bold, italic, bold_italic]` (`None` when absent).
    pub(super) faces: [Option<usize>; 4],
    pending: Option<PendingFont>,
    pub(super) loaded: OnceLock<Option<LoadedFont>>,
}

impl FontEntry {
    pub(super) fn eager(loaded: LoadedFont, idx: usize) -> Self {
        let name = loaded.name.clone();
        let cell = OnceLock::new();
        let _ = cell.set(Some(loaded));
        Self {
            name,
            faces: [Some(idx), None, None, None],
            pending: None,
            loaded: cell,
        }
    }

    pub(super) fn lazy(name: String, idx: usize, pending: PendingFont) -> Self {
        Self {
            name,
            faces: [Some(idx), None, None, None],
            pending: Some(pending),
            loaded: OnceLock::new(),
        }
    }
}

pub(super) struct Family {
    pub(super) id: Option<String>,
    pub(super) primary: usize,
    pub(super) include_line_gap: bool,
    pub(super) line_height_scale: f64,
    /// Ordered indices into `FontAtlas::fonts`: primary first, then shared fallbacks.
    pub(super) route: Vec<usize>,
    pub(super) metrics: OnceLock<FamilyMetrics>,
}

/// Parameters required to parse and instantiate one [`LoadedFont`].
struct FontLoadRequest<'a> {
    name: String,
    bytes: Arc<[u8]>,
    face_index: u32,
    variations: &'a [Variation],
    include_line_gap: bool,
    line_height_scale: f64,
    instance_of: Option<usize>,
    shared_cmap: Option<Arc<CmapCache>>,
}

impl FontLoadRequest<'_> {
    fn build(self) -> Result<LoadedFont, FontError> {
        let (face, location) =
            parse_and_vary(&self.name, &self.bytes, self.face_index, self.variations)?;
        let upem = face.head().map(|h| h.units_per_em()).unwrap_or(0);
        let extents = FontExtents::from_face(&face, self.include_line_gap)
            .with_line_height(self.line_height_scale);
        let wght_axis_range = face
            .axes()
            .iter()
            .find(|axis| axis.tag() == Tag::new(b"wght"))
            .map(|axis| (axis.min_value(), axis.max_value()));
        let cmap = self
            .shared_cmap
            .unwrap_or_else(|| Arc::new(CmapCache::from_face(&face)));
        Ok(LoadedFont {
            name: self.name,
            bytes: self.bytes,
            face_index: self.face_index,
            location,
            variations: self.variations.to_vec(),
            cmap,
            upem,
            extents,
            wght_axis_range,
            include_line_gap: self.include_line_gap,
            line_height_scale: self.line_height_scale,
            instance_of: self.instance_of,
            #[cfg(test)]
            parse_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

impl FontAtlas {
    /// Load a font chain with default texture capacities (`CURVE_INITIAL_ROWS`, `MAP_INITIAL_ROWS`).
    pub fn load(specs: &[FontSpec]) -> Result<Self, FontError> {
        Self::load_with_initial_rows(
            specs,
            crate::constants::CURVE_INITIAL_ROWS,
            crate::constants::MAP_INITIAL_ROWS,
        )
    }

    /// Load a font chain with explicit initial curve/glyphmap row capacities.
    pub fn load_with_initial_rows(
        specs: &[FontSpec],
        curve_rows: u32,
        map_rows: u32,
    ) -> Result<Self, FontError> {
        if specs.is_empty() {
            return Err(FontError::EmptyChain);
        }

        let mut fonts: Vec<FontEntry> = Vec::with_capacity(specs.len() * 2);

        // Pass 1: register every listed font so its index equals its position in `specs`.
        // Eager specs load and validate immediately; lazy specs defer I/O + parsing until first use.
        for spec in specs {
            let idx = fonts.len();
            fonts.push(build_upright_entry(spec, idx)?);
        }

        // Pass 2: register each listed font's bold / italic / bold-italic faces after all listed fonts.
        for (upright_idx, spec) in specs.iter().enumerate() {
            let face_specs = [&spec.bold, &spec.italic, &spec.bold_italic];
            for ((face_kind, suffix), maybe_face) in FACE_SUFFIXES.iter().zip(face_specs) {
                let Some(face_spec) = maybe_face else {
                    continue;
                };
                let face_name = format!("{}{}", spec.name, suffix);
                let idx = fonts.len();
                let entry = build_face_entry(
                    face_name,
                    face_spec,
                    spec,
                    upright_idx,
                    idx,
                    &fonts[upright_idx],
                )?;
                fonts.push(entry);
                fonts[upright_idx].faces[face_kind.as_index()] = Some(idx);
            }
        }

        // Build families: default (listed font 0), then every other listed font that names a family.
        let fallbacks: Vec<usize> = specs
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.family.is_none().then_some(i))
            .collect();

        let mut families = Vec::new();
        families.push(make_family(
            0,
            specs[0].family.clone(),
            &specs[0],
            &fallbacks,
            &fonts,
        ));
        for (i, spec) in specs.iter().enumerate().skip(1) {
            let Some(ref id) = spec.family else {
                continue;
            };
            if families
                .iter()
                .any(|f| f.id.as_deref() == Some(id.as_str()))
            {
                return Err(FontError::DuplicateFamily(id.clone()));
            }
            families.push(make_family(i, Some(id.clone()), spec, &fallbacks, &fonts));
        }

        let mut os_fallback_loaded_keys = HashSet::new();
        for spec in specs {
            if let FontSource::Path(ref p) = spec.source {
                os_fallback_loaded_keys.insert((p.clone(), spec.face_index));
            }
        }

        let caches = LookupCaches::new(families.len());
        Ok(Self {
            fonts,
            variable_faces: VariableFacePool::new(),
            families,
            shared_fallbacks: fallbacks,
            buffer: SlugBuffer::with_initial_rows(curve_rows, map_rows),
            emoji_source: None,
            os_script_fallback: false,
            os_fallback_probed: FxHashSet::default(),
            os_fallback_loaded_keys,
            missing_glyph_policy: MissingGlyphPolicy::Blank,
            caches,
            slots: SlotTable::new(),
            frozen_from: None,
            routing_epoch: next_routing_epoch(),
        })
    }

    /// Dynamically register an additional primary font family (e.g. for a runtime font swap or
    /// optical weight variant) while preserving all existing slots, attached
    /// [`crate::emoji::EmojiSource`], bundled fallbacks, and already-discovered OS script
    /// fallbacks.
    pub fn register_family(&mut self, spec: FontSpec) -> Result<FamilyId, FontError> {
        if let Some(ref id) = spec.family {
            if self
                .families
                .iter()
                .any(|f| f.id.as_deref() == Some(id.as_str()))
            {
                return Err(FontError::DuplicateFamily(id.clone()));
            }
        }

        let upright_idx = self.fonts.len();
        let upright_entry = build_upright_entry(&spec, upright_idx)?;

        let mut face_entries: Vec<(Face, FontEntry)> = Vec::new();
        let face_specs = [&spec.bold, &spec.italic, &spec.bold_italic];
        for ((face_kind, suffix), maybe_face) in FACE_SUFFIXES.iter().zip(face_specs) {
            let Some(face_spec) = maybe_face else {
                continue;
            };
            let face_name = format!("{}{}", spec.name, suffix);
            let idx = upright_idx + 1 + face_entries.len();
            let entry = build_face_entry(
                face_name,
                face_spec,
                &spec,
                upright_idx,
                idx,
                &upright_entry,
            )?;
            face_entries.push((*face_kind, entry));
        }

        let metrics_cell = eager_family_metrics(
            &upright_entry,
            spec.include_line_gap,
            spec.line_height_scale,
        );

        if let FontSource::Path(ref p) = spec.source {
            self.os_fallback_loaded_keys
                .insert((p.clone(), spec.face_index));
        }

        self.fonts.push(upright_entry);
        for (face_kind, entry) in face_entries {
            let idx = self.fonts.len();
            self.fonts.push(entry);
            self.fonts[upright_idx].faces[face_kind.as_index()] = Some(idx);
        }

        let route = build_family_route(upright_idx, &self.shared_fallbacks);
        let family_id = FamilyId(self.families.len());
        self.families.push(Family {
            id: spec.family,
            primary: upright_idx,
            include_line_gap: spec.include_line_gap,
            line_height_scale: spec.line_height_scale,
            route,
            metrics: metrics_cell,
        });
        self.caches.push_family();
        Ok(family_id)
    }

    /// Ensure font entry `idx` is loaded from disk/bytes (no-op once initialized).
    pub(super) fn ensure_font(&self, idx: usize) -> Option<&LoadedFont> {
        if idx >= VARIABLE_FACE_INDEX_BASE {
            return self.variable_faces.get(idx - VARIABLE_FACE_INDEX_BASE);
        }
        let entry = self.fonts.get(idx)?;
        if let Some(opt) = entry.loaded.get() {
            return opt.as_ref();
        }
        entry
            .loaded
            .get_or_init(|| match entry.pending.as_ref()? {
                PendingFont::Upright(spec) => {
                    let bytes = load_source(&spec.name, &spec.source).ok()?;
                    FontLoadRequest {
                        name: spec.name.clone(),
                        bytes,
                        face_index: spec.face_index,
                        variations: &spec.variations,
                        include_line_gap: spec.include_line_gap,
                        line_height_scale: spec.line_height_scale,
                        instance_of: None,
                        shared_cmap: None,
                    }
                    .build()
                    .ok()
                }
                PendingFont::Face {
                    face_spec,
                    include_line_gap,
                    line_height_scale,
                    upright_idx,
                } => {
                    let upright = self.ensure_font(*upright_idx)?;
                    load_face_spec(
                        &entry.name,
                        face_spec,
                        *include_line_gap,
                        *line_height_scale,
                        *upright_idx,
                        upright,
                    )
                    .ok()
                }
            })
            .as_ref()
    }

    /// Cell, line, and sprite metrics for `family`. Panics if `family` is out of range.
    pub fn family_metrics(&self, family: FamilyId) -> FamilyMetrics {
        let fam = &self.families[family.0];
        *fam.metrics.get_or_init(|| {
            let font = self
                .ensure_font(fam.primary)
                .expect("family primary font must load when queried for metrics");
            let face = font
                .parse_face()
                .expect("already-validated font bytes must re-parse");
            FamilyMetrics::from_face_scaled(
                &face,
                font.location(),
                fam.include_line_gap,
                fam.line_height_scale,
            )
        })
    }

    /// Sprite geometry (cell aspect and light/heavy box-drawing weights) for `family`.
    pub fn sprite_metrics(&self, family: FamilyId) -> SpriteMetrics {
        self.family_metrics(family).sprites
    }

    /// Borrow read-only font bytes, face index, variation coordinates, and extents for
    /// `font_index` (initializing lazy fonts on demand via `OnceLock`).
    ///
    /// Designed for zero-copy external shaping (`ShaperFontSource::font_face`).
    pub fn font_face_data(&self, font_index: usize) -> Option<FontFaceData<'_>> {
        let font = self.ensure_font(font_index)?;
        Some(FontFaceData {
            font_index,
            name: font.name.as_str(),
            font_bytes: &font.bytes,
            face_index: font.face_index,
            normalized_coords: font.normalized_coords(),
            variations: font.variations(),
            units_per_em: font.upem,
            extents: font.extents,
        })
    }

    /// Ordered upright font indices for `family` (primary first, followed by shared fallbacks).
    pub fn family_route(&self, family: FamilyId) -> Option<&[usize]> {
        self.families
            .get(family.0)
            .map(|entry| entry.route.as_slice())
    }

    /// Populate `out_font_indices` with the ordered font fallback chain for `(family, face)`.
    ///
    /// For each upright font in `family`'s route, prefers its matching `face` font (e.g. Bold,
    /// Italic, BoldItalic) ahead of the upright font itself, deduplicating indices in order.
    pub fn family_fallback_route(
        &self,
        family: FamilyId,
        face: Face,
        out_font_indices: &mut Vec<usize>,
    ) {
        out_font_indices.clear();
        let Some(entry) = self.families.get(family.0) else {
            return;
        };
        for &upright_font_index in &entry.route {
            if face != Face::Regular {
                if let Some(styled_font_index) = self.face_font(upright_font_index, face) {
                    if !out_font_indices.contains(&styled_font_index) {
                        out_font_indices.push(styled_font_index);
                    }
                }
            }
            if !out_font_indices.contains(&upright_font_index) {
                out_font_indices.push(upright_font_index);
            }
        }
    }

    /// Populate `out_font_indices` with the ordered font fallback chain for
    /// `(family, font_weight, is_italic)`, lazily instantiating variable-font `wght` faces
    /// sharing `Arc<[u8]>` and `Arc<CmapCache>` whenever a font declares an OpenType `wght` axis.
    ///
    /// - Weights `400` (`Regular`/`Italic`) and `700` (`Bold`/`BoldItalic`) reuse registered faces
    ///   directly with zero pool allocations.
    /// - Optical weights such as `Light (300)`, `Medium (500)`, `SemiBold (600)`, `ExtraBold
    ///   (800)`, and `Black (900)` instantiate exact clamped `wght` faces on variable fonts (both
    ///   upright and italic, preserving other axes like `slnt`), while static fonts fall back
    ///   cleanly to the closest 4-way [`Face`].
    /// - Preserves lazy loading of unloaded secondary fallback fonts in `family`'s route.
    pub fn family_fallback_route_for_weight(
        &self,
        family: FamilyId,
        font_weight: u16,
        is_italic: bool,
        out_font_indices: &mut Vec<usize>,
    ) {
        out_font_indices.clear();
        let Some(entry) = self.families.get(family.0) else {
            return;
        };
        for (route_position, &upright_font_index) in entry.route.iter().enumerate() {
            let allow_lazy_load = route_position == 0
                || self
                    .fonts
                    .get(upright_font_index)
                    .is_some_and(|font_entry| font_entry.loaded.get().is_some());
            if let Some(styled_font_index) = self.resolve_weight_and_italic_font(
                upright_font_index,
                font_weight,
                is_italic,
                allow_lazy_load,
            ) {
                if !out_font_indices.contains(&styled_font_index) {
                    out_font_indices.push(styled_font_index);
                }
            }
            if !out_font_indices.contains(&upright_font_index) {
                out_font_indices.push(upright_font_index);
            }
        }
    }

    fn resolve_weight_and_italic_font(
        &self,
        upright_font_index: usize,
        font_weight: u16,
        is_italic: bool,
        allow_lazy_load: bool,
    ) -> Option<usize> {
        let entry = self.fonts.get(upright_font_index)?;

        // Standard regular weight (400) preserves any family's registered upright/italic face
        // (including custom weight-override families registered via `register_family`).
        if font_weight == 400 {
            return if is_italic {
                self.face_font(upright_font_index, Face::Italic)
            } else {
                None
            };
        }

        // Standard bold weight (700) reuses any explicitly registered Bold / BoldItalic face first.
        if font_weight == 700 {
            let target_face = if is_italic {
                Face::BoldItalic
            } else {
                Face::Bold
            };
            if let Some(explicit_bold_index) = entry.faces[target_face.as_index()] {
                return Some(explicit_bold_index);
            }
        }

        // Choose the matching style base (Italic face if requested and present, else upright) and
        // check whether it exposes a variable `wght` axis.
        let style_base_index = if is_italic {
            self.face_font(upright_font_index, Face::Italic)
                .unwrap_or(upright_font_index)
        } else {
            upright_font_index
        };

        if allow_lazy_load {
            if let Some(style_base) = self.ensure_font(style_base_index) {
                if let Some((min_weight, max_weight)) = style_base.wght_axis_range {
                    let clamped_weight = f32::from(font_weight).clamp(min_weight, max_weight);
                    let quantized_weight = clamped_weight.round() as u16;

                    let base_weight = style_base
                        .variations
                        .iter()
                        .find(|variation| variation.tag == *b"wght")
                        .map_or(400.0, |variation| variation.value);
                    if (base_weight - clamped_weight).abs() < 0.5 {
                        return Some(style_base_index);
                    }

                    // Reuse an already-registered Bold / BoldItalic face if its configured `wght`
                    // already matches `clamped_weight` (for example clamped `900 -> 800` on
                    // MonaspaceNeonVar where Bold is `700`, or `700` on NotoSans Variable).
                    let bold_face = if is_italic {
                        Face::BoldItalic
                    } else {
                        Face::Bold
                    };
                    if let Some(bold_index) = entry.faces[bold_face.as_index()] {
                        if let Some(bold_font) = self.ensure_font(bold_index) {
                            let bold_weight = bold_font
                                .variations
                                .iter()
                                .find(|variation| variation.tag == *b"wght")
                                .map_or(700.0, |variation| variation.value);
                            if (bold_weight - clamped_weight).abs() < 0.5 {
                                return Some(bold_index);
                            }
                        }
                    }

                    let mut varied_settings = style_base.variations.clone();
                    if let Some(existing) = varied_settings
                        .iter_mut()
                        .find(|variation| variation.tag == *b"wght")
                    {
                        existing.value = clamped_weight;
                    } else {
                        varied_settings.push(Variation::new(*b"wght", clamped_weight));
                    }
                    let base_owner = style_base.instance_of.unwrap_or(style_base_index);
                    let varied_name = format!("{} (wght={quantized_weight})", style_base.name);

                    if let Some(variable_index) = self.variable_faces.get_or_insert(
                        style_base_index,
                        quantized_weight,
                        || {
                            FontLoadRequest {
                                name: varied_name,
                                bytes: Arc::clone(&style_base.bytes),
                                face_index: style_base.face_index,
                                variations: &varied_settings,
                                include_line_gap: style_base.include_line_gap,
                                line_height_scale: style_base.line_height_scale,
                                instance_of: Some(base_owner),
                                shared_cmap: Some(Arc::clone(&style_base.cmap)),
                            }
                            .build()
                            .ok()
                        },
                    ) {
                        return Some(variable_index);
                    }
                }
            }
        }

        // Static font fallback (or pool capacity fallback): map to closest registered 4-way face.
        let fallback_face = match (font_weight >= 600, is_italic) {
            (false, false) => Face::Regular,
            (true, false) => Face::Bold,
            (false, true) => Face::Italic,
            (true, true) => Face::BoldItalic,
        };
        if fallback_face == Face::Regular {
            None
        } else {
            self.face_font(upright_font_index, fallback_face)
        }
    }

    /// Probe the host OS once for a fallback font covering `codepoint` (when
    /// [`Self::os_script_fallback`] is enabled), appending any newly discovered font to every
    /// family's fallback route, advancing [`Self::routing_epoch`], and returning its font index.
    pub fn discover_os_fallback_font(&mut self, codepoint: char) -> Option<usize> {
        self.try_discover_os_fallback(codepoint as u32)
    }

    pub(super) fn try_discover_os_fallback(&mut self, codepoint: u32) -> Option<usize> {
        if !self.os_script_fallback || is_non_printing_or_zero_width(codepoint) {
            return None;
        }
        if !self.os_fallback_probed.insert(codepoint) {
            return None;
        }
        let os_font = crate::system::find_os_fallback_font_for_codepoint(
            codepoint,
            &self.os_fallback_loaded_keys,
        )?;
        let line_height_scale = self.families.first().map_or(1.0, |f| f.line_height_scale);
        let loaded = FontLoadRequest {
            name: os_font.name,
            bytes: os_font.bytes,
            face_index: os_font.face_index,
            variations: &[],
            include_line_gap: false,
            line_height_scale,
            instance_of: None,
            shared_cmap: os_font.cmap,
        }
        .build()
        .ok()?;
        self.os_fallback_loaded_keys
            .insert((os_font.path, os_font.face_index));
        let new_cmap = Arc::clone(&loaded.cmap);
        let new_idx = self.fonts.len();
        self.fonts.push(FontEntry::eager(loaded, new_idx));
        self.shared_fallbacks.push(new_idx);
        for fam in &mut self.families {
            fam.route.push(new_idx);
        }
        // Advance `routing_epoch` so all external shapers invalidate cached `.notdef`s, while
        // evicting only cached unresolved misses now covered by the newly appended font so
        // previously resolved glyphs remain warm in `LookupCaches` (e.g. for `TrieSnapshot`).
        let mut replacement_slots: Vec<super::types::Slot> = Vec::new();
        if self.missing_glyph_policy == MissingGlyphPolicy::ReplacementChar {
            for family_index in 0..self.families.len() {
                for face_bits in 0..4u8 {
                    if let Some(slot) = self.caches.get_scalar(family_index, face_bits, 0xFFFD) {
                        if slot != crate::constants::BLANK_SLOT {
                            replacement_slots.push(slot);
                        }
                    }
                }
            }
        }
        self.caches.invalidate_newly_covered_misses(
            |candidate_codepoint| new_cmap.get(candidate_codepoint).is_some(),
            |candidate_codepoint, slot| {
                slot == crate::constants::BLANK_SLOT
                    || (candidate_codepoint != 0xFFFD && replacement_slots.contains(&slot))
            },
        );
        self.routing_epoch = next_routing_epoch();
        Some(new_idx)
    }
}

fn build_upright_entry(spec: &FontSpec, idx: usize) -> Result<FontEntry, FontError> {
    if spec.lazy {
        Ok(FontEntry::lazy(
            spec.name.clone(),
            idx,
            PendingFont::Upright(Box::new(spec.clone())),
        ))
    } else {
        let bytes = load_source(&spec.name, &spec.source)?;
        let loaded = FontLoadRequest {
            name: spec.name.clone(),
            bytes,
            face_index: spec.face_index,
            variations: &spec.variations,
            include_line_gap: spec.include_line_gap,
            line_height_scale: spec.line_height_scale,
            instance_of: None,
            shared_cmap: None,
        }
        .build()?;
        Ok(FontEntry::eager(loaded, idx))
    }
}

fn build_face_entry(
    face_name: String,
    face_spec: &FaceSpec,
    spec: &FontSpec,
    upright_idx: usize,
    idx: usize,
    upright_entry: &FontEntry,
) -> Result<FontEntry, FontError> {
    if spec.lazy {
        Ok(FontEntry::lazy(
            face_name,
            idx,
            PendingFont::Face {
                face_spec: face_spec.clone(),
                include_line_gap: spec.include_line_gap,
                line_height_scale: spec.line_height_scale,
                upright_idx,
            },
        ))
    } else {
        let upright = upright_entry
            .loaded
            .get()
            .and_then(|o| o.as_ref())
            .expect("eager upright font must be loaded");
        let loaded = load_face_spec(
            &face_name,
            face_spec,
            spec.include_line_gap,
            spec.line_height_scale,
            upright_idx,
            upright,
        )?;
        Ok(FontEntry::eager(loaded, idx))
    }
}

fn build_family_route(primary: usize, fallbacks: &[usize]) -> Vec<usize> {
    let mut route = Vec::with_capacity(1 + fallbacks.len());
    route.push(primary);
    for &fb in fallbacks {
        if fb != primary {
            route.push(fb);
        }
    }
    route
}

fn eager_family_metrics(
    entry: &FontEntry,
    include_line_gap: bool,
    line_height_scale: f64,
) -> OnceLock<FamilyMetrics> {
    let metrics_cell = OnceLock::new();
    if let Some(Some(font)) = entry.loaded.get() {
        let face = font
            .parse_face()
            .expect("already-validated font bytes must re-parse");
        let m = FamilyMetrics::from_face_scaled(
            &face,
            font.location(),
            include_line_gap,
            line_height_scale,
        );
        let _ = metrics_cell.set(m);
    }
    metrics_cell
}

fn make_family(
    primary: usize,
    id: Option<String>,
    spec: &FontSpec,
    fallbacks: &[usize],
    fonts: &[FontEntry],
) -> Family {
    let route = build_family_route(primary, fallbacks);
    let metrics = eager_family_metrics(
        &fonts[primary],
        spec.include_line_gap,
        spec.line_height_scale,
    );
    Family {
        id,
        primary,
        include_line_gap: spec.include_line_gap,
        line_height_scale: spec.line_height_scale,
        route,
        metrics,
    }
}

fn load_source(name: &str, source: &FontSource) -> Result<Arc<[u8]>, FontError> {
    match source {
        FontSource::Path(path) => {
            let bytes = std::fs::read(path).map_err(|source| FontError::Io {
                name: format!("{name} ({})", path.display()),
                source,
            })?;
            Ok(Arc::from(bytes))
        }
        FontSource::Bytes(bytes) => Ok(Arc::clone(bytes)),
    }
}

fn load_face_spec(
    name: &str,
    face_spec: &FaceSpec,
    include_line_gap: bool,
    line_height_scale: f64,
    upright_idx: usize,
    upright: &LoadedFont,
) -> Result<LoadedFont, FontError> {
    if let Some(ref source) = face_spec.source {
        let bytes = load_source(name, source)?;
        FontLoadRequest {
            name: name.to_owned(),
            bytes,
            face_index: face_spec.face_index,
            variations: &face_spec.variations,
            include_line_gap,
            line_height_scale,
            instance_of: None,
            shared_cmap: None,
        }
        .build()
    } else if !face_spec.variations.is_empty() {
        let base_idx = upright.instance_of.unwrap_or(upright_idx);
        FontLoadRequest {
            name: name.to_owned(),
            bytes: Arc::clone(&upright.bytes),
            face_index: upright.face_index,
            variations: &face_spec.variations,
            include_line_gap,
            line_height_scale,
            instance_of: Some(base_idx),
            shared_cmap: Some(Arc::clone(&upright.cmap)),
        }
        .build()
    } else {
        Err(FontError::EmptyFaceSpec {
            name: name.to_owned(),
        })
    }
}

fn parse_and_vary<'a>(
    name: &str,
    bytes: &'a [u8],
    face_index: u32,
    variations: &[Variation],
) -> Result<(FontRef<'a>, Location), FontError> {
    let face = FontRef::from_index(bytes, face_index).map_err(|error| FontError::Parse {
        name: name.to_owned(),
        error,
    })?;
    let mut validated: Vec<(Tag, f32)> = Vec::with_capacity(variations.len());
    let location = if !variations.is_empty() {
        let axes = face.axes();
        for var in variations {
            let tag = Tag::new(&var.tag);
            let tag_str = String::from_utf8_lossy(&var.tag).into_owned();
            let axis =
                axes.iter()
                    .find(|a| a.tag() == tag)
                    .ok_or_else(|| FontError::UnknownAxis {
                        name: name.to_owned(),
                        tag: tag_str.clone(),
                        available: axes
                            .iter()
                            .map(|a| String::from_utf8_lossy(&a.tag().to_be_bytes()).into_owned())
                            .collect(),
                    })?;
            let min = axis.min_value();
            let max = axis.max_value();
            if !var.value.is_finite() || var.value < min || var.value > max {
                return Err(FontError::AxisOutOfRange {
                    name: name.to_owned(),
                    tag: tag_str,
                    value: var.value,
                    min,
                    max,
                });
            }
            validated.push((tag, var.value));
        }
        axes.location(validated.iter().copied())
    } else {
        Location::default()
    };
    Ok((face, location))
}
