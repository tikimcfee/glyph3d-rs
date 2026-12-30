//! Core OpenType shaping engine ([`TextShaper`]), recursive multi-font fallback, integer
//! font-unit pen accumulation, logical-order BiDi emission, and em-space LRU shaping cache.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use harfrust::{
    BufferClusterLevel, BufferFlags, Direction, Feature, GlyphBuffer, ShapeOptions, ShaperData,
    ShaperInstance, Tag, UnicodeBuffer,
};
use skrifa::instance::{Location, LocationRef};
use skrifa::{FontRef, MetadataProvider};

use crate::bidi::compute_visual_runs;
use crate::font_source::{DynamicFontSource, ShaperFontSource, VariationCoordinates};
use crate::layout::{truncate_with_ellipsis_em, wrap_lines_em};
use crate::marks::{apply_cluster_mark_stacking, is_combining_mark_scalar, DraftClusterGlyph};
use crate::script_runs::{itemize_visual_run, prefers_color_emoji_presentation, RunItem};
use crate::space_safety::{font_has_gpos_mark_positioning, font_space_is_shaping_neutral};
use crate::{
    BaseDirection, OpenTypeFeature, ShapedGlyph, ShapedGlyphKind, ShapedLine, ShapingFamilyKey,
    ShapingOptions, WrappedTextLineEm,
};

/// Default capacity of the whole-line em-space LRU cache.
const DEFAULT_LINE_CACHE_CAPACITY: usize = 2048;

/// Default capacity of the word-chunk em-space LRU cache (used for long splittable LTR lines).
const DEFAULT_CHUNK_CACHE_CAPACITY: usize = 4096;

/// Lines at or below this UTF-8 byte length are cached directly as whole `Arc<ShapedLine>` entries.
const SHORT_LINE_CACHE_THRESHOLD_BYTES: usize = 128;

/// Default square advance in em units when a [`ShaperFontSource`] does not specify a custom
/// color-emoji advance.
const DEFAULT_EMOJI_ADVANCE_EM: f32 = 1.0;

/// Counters reported by [`TextShaper::cache_stats`] for profiling and cache verification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShapingCacheStats {
    /// Whole-line cache hits.
    pub line_cache_hits: u64,
    /// Whole-line cache misses.
    pub line_cache_misses: u64,
    /// Word-chunk cache hits during space-neutral long-line assembly.
    pub chunk_cache_hits: u64,
    /// Word-chunk cache misses during space-neutral long-line assembly.
    pub chunk_cache_misses: u64,
    /// Current number of cached whole-line entries.
    pub cached_line_entries: usize,
    /// Current number of cached word-chunk entries.
    pub cached_chunk_entries: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LineCacheKey {
    family_key: ShapingFamilyKey,
    base_direction: BaseDirection,
    open_type_features: Vec<OpenTypeFeature>,
    text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ChunkCacheKey {
    family_key: ShapingFamilyKey,
    open_type_features: Vec<OpenTypeFeature>,
    is_line_start: bool,
    is_line_end: bool,
    chunk_text: String,
}

/// Whether a slice being shaped sits at the true start and/or end of the full logical line
/// (controls HarfBuzz `BEGINNING_OF_TEXT` / `END_OF_TEXT` flags so chunked shaping matches
/// unsplit shaping identically).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LineBoundaryContext {
    is_line_start: bool,
    is_line_end: bool,
}

impl LineBoundaryContext {
    const FULL_LINE: Self = Self {
        is_line_start: true,
        is_line_end: true,
    };
}

/// Exact integer font-unit position payload stored for one glyph inside a cached word chunk so
/// chunk splicing reproduces unsplit integer font-unit pen accumulation bit-for-bit.
#[derive(Clone, Debug)]
struct CachedChunkGlyph {
    glyph: ShapedGlyph,
    /// Integer font-unit pen position relative to the start of the chunk.
    local_pen_x_font_units: i64,
    /// Integer font-unit X offset.
    x_offset_font_units: i32,
}

#[derive(Clone, Debug)]
struct CachedChunk {
    glyphs: Vec<CachedChunkGlyph>,
    /// Exact total advance in integer font units when all glyphs share `homogeneous_units_per_em`.
    total_advance_font_units: i64,
    /// Non-zero when the entire chunk was shaped by a single `units_per_em` with exact integer pen.
    homogeneous_units_per_em: Option<u16>,
    /// True if the first glyph in this chunk carries `is_unsafe_to_break`.
    starts_unsafe_to_break: bool,
}

/// Lightweight bounded FIFO/LRU-evicting map with zero external dependencies.
struct BoundedCache<K, V> {
    capacity: usize,
    entries: HashMap<K, V>,
    insertion_order: VecDeque<K>,
}

impl<K, V> BoundedCache<K, V>
where
    K: Eq + std::hash::Hash + Clone,
{
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::with_capacity(capacity.min(256)),
            insertion_order: VecDeque::with_capacity(capacity.min(256)),
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    fn insert(&mut self, key: K, value: V) {
        if let Entry::Occupied(mut existing) = self.entries.entry(key.clone()) {
            existing.insert(value);
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(evicted_key) = self.insertion_order.pop_front() {
                self.entries.remove(&evicted_key);
            } else {
                break;
            }
        }
        self.insertion_order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.insertion_order.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Per-font pre-parsed HarfBuzz tables, variation instance, and safety flags cached per
/// `(routing_epoch, font_index)`.
struct CachedFontState {
    shaper_data: ShaperData,
    shaper_instance: Option<ShaperInstance>,
    skrifa_location: Location,
    space_is_shaping_neutral: bool,
    has_gpos_mark_positioning: bool,
    units_per_em: u16,
}

/// Internal accumulator tracking integer font units within uniform-`units_per_em` runs and
/// exact `f64` em coordinates across mixed-`units_per_em` font switches.
struct PenAccumulator {
    /// Em offset at the start of the current uniform-`units_per_em` span.
    span_origin_x_em: f64,
    /// Accumulated integer font units since `span_origin_x_em`.
    span_pen_x_font_units: i64,
    /// Active `units_per_em` for integer accumulation (`None` before first glyph).
    active_units_per_em: Option<u16>,
    /// True if every advance emitted so far shared the exact same `units_per_em` with zero
    /// non-integer em advances (enables exact integer chunk splicing).
    is_homogeneous_font_units: bool,
}

impl PenAccumulator {
    fn new() -> Self {
        Self {
            span_origin_x_em: 0.0,
            span_pen_x_font_units: 0,
            active_units_per_em: None,
            is_homogeneous_font_units: true,
        }
    }

    /// Flush current integer font-unit span into `span_origin_x_em` when switching to a different
    /// `units_per_em` or emitting a non-font-unit emoji advance.
    fn switch_to_units_per_em(&mut self, units_per_em: u16) {
        let safe_units_per_em = units_per_em.max(1);
        match self.active_units_per_em {
            None => {
                self.active_units_per_em = Some(safe_units_per_em);
            }
            Some(current_units_per_em) if current_units_per_em == safe_units_per_em => {}
            Some(current_units_per_em) => {
                self.span_origin_x_em +=
                    (self.span_pen_x_font_units as f64) / f64::from(current_units_per_em);
                self.span_pen_x_font_units = 0;
                self.active_units_per_em = Some(safe_units_per_em);
                self.is_homogeneous_font_units = false;
            }
        }
    }

    fn current_pen_x_em_f64(&self) -> f64 {
        match self.active_units_per_em {
            Some(active_units_per_em) => {
                self.span_origin_x_em
                    + (self.span_pen_x_font_units as f64) / f64::from(active_units_per_em)
            }
            None => self.span_origin_x_em,
        }
    }

    fn position_em_with_offset(&self, x_offset_font_units: i32, units_per_em: u16) -> (f32, f32) {
        let units_per_em_f64 = f64::from(units_per_em.max(1));
        let pen_x_em =
            (self.span_origin_x_em + (self.span_pen_x_font_units as f64) / units_per_em_f64) as f32;
        let x_position_em = (self.span_origin_x_em
            + ((self.span_pen_x_font_units + i64::from(x_offset_font_units)) as f64)
                / units_per_em_f64) as f32;
        (pen_x_em, x_position_em)
    }

    fn advance_font_units(&mut self, x_advance_font_units: i32) {
        self.span_pen_x_font_units += i64::from(x_advance_font_units);
    }

    fn advance_em_f64(&mut self, delta_em: f64) {
        if let Some(current_units_per_em) = self.active_units_per_em.take() {
            self.span_origin_x_em +=
                (self.span_pen_x_font_units as f64) / f64::from(current_units_per_em);
            self.span_pen_x_font_units = 0;
        }
        self.span_origin_x_em += delta_em;
        self.is_homogeneous_font_units = false;
    }
}

/// Internal per-glyph record captured during visual shaping so chunk caching preserves exact
/// integer font-unit offsets before logical reordering.
struct EmittedGlyphRecord {
    draft: DraftClusterGlyph,
    local_pen_x_font_units: i64,
    x_offset_font_units: i32,
    exact_font_unit_origin: bool,
}

/// Stateful pure-Rust OpenType shaping engine with per-font `ShaperData` caching and a
/// size-independent em-space shaping cache.
pub struct TextShaper {
    cached_routing_epoch: u64,
    font_states: HashMap<usize, CachedFontState>,
    line_cache: BoundedCache<LineCacheKey, Arc<ShapedLine>>,
    chunk_cache: BoundedCache<ChunkCacheKey, CachedChunk>,
    stats: ShapingCacheStats,
    reusable_buffer: Option<UnicodeBuffer>,
}

impl Default for TextShaper {
    fn default() -> Self {
        Self::new()
    }
}

impl TextShaper {
    /// Create a new [`TextShaper`] with default cache capacities.
    pub fn new() -> Self {
        Self::with_cache_capacities(DEFAULT_LINE_CACHE_CAPACITY, DEFAULT_CHUNK_CACHE_CAPACITY)
    }

    /// Create a new [`TextShaper`] with explicit whole-line and word-chunk cache capacities.
    pub fn with_cache_capacities(line_cache_capacity: usize, chunk_cache_capacity: usize) -> Self {
        Self {
            cached_routing_epoch: 0,
            font_states: HashMap::new(),
            line_cache: BoundedCache::with_capacity(line_cache_capacity),
            chunk_cache: BoundedCache::with_capacity(chunk_cache_capacity),
            stats: ShapingCacheStats::default(),
            reusable_buffer: Some(UnicodeBuffer::new()),
        }
    }

    /// Return current cache hit/miss and occupancy statistics.
    pub fn cache_stats(&self) -> ShapingCacheStats {
        ShapingCacheStats {
            cached_line_entries: self.line_cache.len(),
            cached_chunk_entries: self.chunk_cache.len(),
            ..self.stats
        }
    }

    /// Clear all cached shaped lines, word chunks, and per-font HarfBuzz tables.
    pub fn clear_cache(&mut self) {
        self.font_states.clear();
        self.line_cache.clear();
        self.chunk_cache.clear();
        self.cached_routing_epoch = 0;
    }

    /// Shape a single line of text in size-independent em units using the em-space shaping cache.
    ///
    /// Guarantees bit-for-bit equality with [`Self::shape_line_uncached`] across all scripts,
    /// fonts, OpenType features, and BiDi configurations.
    pub fn shape_line(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        options: &ShapingOptions,
    ) -> Arc<ShapedLine> {
        self.sync_routing_epoch(font_source.routing_epoch());

        let line_key = LineCacheKey {
            family_key,
            base_direction: options.base_direction,
            open_type_features: options.open_type_features.clone(),
            text: text.to_owned(),
        };
        if let Some(cached) = self.line_cache.get(&line_key) {
            self.stats.line_cache_hits += 1;
            return Arc::clone(cached);
        }
        self.stats.line_cache_misses += 1;

        // Long pure-LTR lines can reuse cached word chunks when every candidate font's space
        // glyph has zero GSUB/GPOS/kern/AAT interactions and no combining mark follows a space.
        if text.len() > SHORT_LINE_CACHE_THRESHOLD_BYTES {
            if let Some(assembled) =
                self.try_shape_long_line_via_chunks(font_source, family_key, text, options)
            {
                let arc_line = Arc::new(assembled);
                self.line_cache.insert(line_key, Arc::clone(&arc_line));
                return arc_line;
            }
        }

        let shaped = self.shape_line_uncached(font_source, family_key, text, options);
        let arc_line = Arc::new(shaped);
        self.line_cache.insert(line_key, Arc::clone(&arc_line));
        arc_line
    }

    /// Shape a single line without reading or writing the em-space line/chunk caches.
    ///
    /// Still caches immutable per-font `ShaperData` for the active `routing_epoch`.
    pub fn shape_line_uncached(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        options: &ShapingOptions,
    ) -> ShapedLine {
        self.sync_routing_epoch(font_source.routing_epoch());
        let mut fallback_chain = Vec::new();
        font_source.fallback_chain(family_key, &mut fallback_chain);
        let (shaped_line, _) = self.shape_line_internal(
            font_source,
            &mut fallback_chain,
            text,
            options,
            LineBoundaryContext::FULL_LINE,
            None,
        );
        shaped_line
    }

    /// Shape a single line against a mutable [`DynamicFontSource`], allowing on-miss OS script
    /// fallback discovery (for example `FontAtlas::try_discover_os_fallback`).
    pub fn shape_line_with_dynamic_fallback(
        &mut self,
        font_source: &mut impl DynamicFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        options: &ShapingOptions,
    ) -> Arc<ShapedLine> {
        self.sync_routing_epoch(font_source.routing_epoch());

        let line_key = LineCacheKey {
            family_key,
            base_direction: options.base_direction,
            open_type_features: options.open_type_features.clone(),
            text: text.to_owned(),
        };
        if let Some(cached) = self.line_cache.get(&line_key) {
            self.stats.line_cache_hits += 1;
            return Arc::clone(cached);
        }
        self.stats.line_cache_misses += 1;

        let mut fallback_chain = Vec::new();
        font_source.fallback_chain(family_key, &mut fallback_chain);

        // Pre-probe dynamic OS fallback for printable characters uncovered by the current chain,
        // skipping color-emoji clusters already routed to the emoji source so emoji never trigger
        // unnecessary OS font probes.
        let mut discovered_any = false;
        let mut probed_chars = Vec::new();
        for cluster in glyph_unicode::text_grapheme_clusters(text) {
            if prefers_color_emoji_presentation(cluster) && font_source.has_emoji_cluster(cluster) {
                continue;
            }
            for scalar in cluster.chars() {
                let codepoint = scalar as u32;
                if glyph_unicode::is_non_printing_or_zero_width(codepoint)
                    || probed_chars.contains(&scalar)
                {
                    continue;
                }
                if !self.any_font_covers_scalar(font_source, &fallback_chain, scalar) {
                    probed_chars.push(scalar);
                    if let Some(new_font_index) =
                        font_source.discover_fallback_for_codepoint(scalar)
                    {
                        if !fallback_chain.contains(&new_font_index) {
                            fallback_chain.push(new_font_index);
                        }
                        discovered_any = true;
                    }
                }
            }
        }
        if discovered_any {
            self.line_cache.clear();
            self.chunk_cache.clear();
            self.sync_routing_epoch(font_source.routing_epoch());
            font_source.fallback_chain(family_key, &mut fallback_chain);
        }

        let (shaped, _) = self.shape_line_internal(
            font_source,
            &mut fallback_chain,
            text,
            options,
            LineBoundaryContext::FULL_LINE,
            None,
        );
        let arc_line = Arc::new(shaped);
        self.line_cache.insert(line_key, Arc::clone(&arc_line));
        arc_line
    }

    /// Compute the visual caret X coordinate (in em units) for `byte_offset` inside `text`.
    pub fn caret_x_em(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        byte_offset: usize,
        options: &ShapingOptions,
    ) -> f32 {
        let shaped = self.shape_line(font_source, family_key, text, options);
        shaped.caret_x_em(text, byte_offset)
    }

    /// Hit-test a visual X coordinate (in em units) back to a grapheme-cluster byte offset in `text`.
    pub fn hit_byte_at_x_em(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        target_x_em: f32,
        options: &ShapingOptions,
    ) -> usize {
        let shaped = self.shape_line(font_source, family_key, text, options);
        shaped.hit_byte_at_x_em(text, target_x_em)
    }

    /// Wrap `text` into visual lines fitting within `max_width_em` using true shaped advances and
    /// `is_unsafe_to_break` re-shaping.
    pub fn wrap_lines_em(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        max_width_em: f32,
        options: &ShapingOptions,
    ) -> Vec<WrappedTextLineEm> {
        wrap_lines_em(self, font_source, family_key, text, max_width_em, options)
    }

    /// Truncate `text` to the longest grapheme-aligned prefix plus `"…"` whose shaped advance
    /// fits within `max_width_em`.
    pub fn truncate_with_ellipsis_em<'a>(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &'a str,
        max_width_em: f32,
        options: &ShapingOptions,
    ) -> Cow<'a, str> {
        truncate_with_ellipsis_em(self, font_source, family_key, text, max_width_em, options)
    }

    fn sync_routing_epoch(&mut self, routing_epoch: u64) {
        if self.cached_routing_epoch != routing_epoch {
            self.font_states.clear();
            self.line_cache.clear();
            self.chunk_cache.clear();
            self.cached_routing_epoch = routing_epoch;
        }
    }

    fn ensure_font_state(
        &mut self,
        font_source: &impl ShaperFontSource,
        font_index: usize,
    ) -> Option<&CachedFontState> {
        if let Entry::Vacant(slot) = self.font_states.entry(font_index) {
            let record = font_source.font_face(font_index)?;
            let parsed = FontRef::from_index(record.font_bytes, record.face_index).ok()?;
            let shaper_data = ShaperData::new(&parsed);
            let (shaper_instance, skrifa_location) =
                build_variation_instances(&parsed, record.variation_coordinates);
            let space_is_shaping_neutral = font_space_is_shaping_neutral(&parsed);
            let has_gpos_mark_positioning = font_has_gpos_mark_positioning(&parsed);
            slot.insert(CachedFontState {
                shaper_data,
                shaper_instance,
                skrifa_location,
                space_is_shaping_neutral,
                has_gpos_mark_positioning,
                units_per_em: record.units_per_em.max(1),
            });
        }
        self.font_states.get(&font_index)
    }

    fn any_font_covers_scalar(
        &self,
        font_source: &impl ShaperFontSource,
        fallback_chain: &[usize],
        scalar: char,
    ) -> bool {
        fallback_chain.iter().any(|&font_index| {
            font_source
                .font_face(font_index)
                .and_then(|record| FontRef::from_index(record.font_bytes, record.face_index).ok())
                .and_then(|parsed| parsed.charmap().map(scalar))
                .is_some()
        })
    }

    /// Attempt to assemble a long pure-LTR line from cached space-delimited chunks while
    /// preserving bit-for-bit equality with uncached whole-line shaping.
    fn try_shape_long_line_via_chunks(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        options: &ShapingOptions,
    ) -> Option<ShapedLine> {
        // Space splitting is only sound on pure-LTR lines (no RTL levels or BiDi controls).
        if options.base_direction == BaseDirection::RightToLeft {
            return None;
        }
        let bidi = compute_visual_runs(text, options.base_direction);
        if bidi.has_rtl || bidi.visual_runs.len() != 1 {
            return None;
        }

        let mut fallback_chain = Vec::new();
        font_source.fallback_chain(family_key, &mut fallback_chain);
        if fallback_chain.is_empty() {
            return None;
        }

        // Verify EVERY font in the fallback chain has a shaping-neutral space glyph.
        for &font_index in &fallback_chain {
            let state = self.ensure_font_state(font_source, font_index)?;
            if !state.space_is_shaping_neutral {
                return None;
            }
        }

        // Partition the line into chunks ending after each ASCII space `' '` where the next
        // scalar is not a combining mark, joiner, or variation selector.
        let chunk_ranges = split_safe_space_chunks(text);
        if chunk_ranges.len() < 2 {
            return None;
        }

        let (ascender_em, descender_em, line_height_em) =
            primary_line_metrics_em(font_source, &fallback_chain);

        let mut assembled_glyphs: Vec<ShapedGlyph> = Vec::with_capacity(text.len());
        let mut pen = PenAccumulator::new();
        let chunk_options = ShapingOptions {
            base_direction: BaseDirection::LeftToRight,
            open_type_features: options.open_type_features.clone(),
        };

        let chunk_count = chunk_ranges.len();
        for (chunk_index, range) in chunk_ranges.iter().enumerate() {
            let chunk_slice = &text[range.clone()];
            let boundary_context = LineBoundaryContext {
                is_line_start: chunk_index == 0,
                is_line_end: chunk_index + 1 == chunk_count,
            };
            let chunk_key = ChunkCacheKey {
                family_key,
                open_type_features: options.open_type_features.clone(),
                is_line_start: boundary_context.is_line_start,
                is_line_end: boundary_context.is_line_end,
                chunk_text: chunk_slice.to_owned(),
            };

            let cached_chunk = if let Some(existing) = self.chunk_cache.get(&chunk_key) {
                self.stats.chunk_cache_hits += 1;
                existing.clone()
            } else {
                self.stats.chunk_cache_misses += 1;
                let mut local_chain = fallback_chain.clone();
                let (_, chunk_data) = self.shape_line_internal(
                    font_source,
                    &mut local_chain,
                    chunk_slice,
                    &chunk_options,
                    boundary_context,
                    Some(CaptureChunkMode),
                );
                let built = chunk_data?;
                self.chunk_cache.insert(chunk_key, built.clone());
                built
            };

            // If HarfBuzz flagged the start of a non-first chunk as unsafe-to-break, abort chunk
            // splicing and fall back to whole-line shaping so bit-equality is never violated.
            if chunk_index > 0 && cached_chunk.starts_unsafe_to_break {
                return None;
            }

            // Rebase every glyph in the chunk strictly via exact integer font-unit accumulation;
            // bail to whole-line shaping for any mixed-`units_per_em` or synthetically-repositioned
            // chunk so zero ULP drift can occur.
            let chunk_byte_offset = range.start;
            let chunk_units_per_em = cached_chunk.homogeneous_units_per_em?;
            pen.switch_to_units_per_em(chunk_units_per_em);
            let base_origin_em = pen.span_origin_x_em;
            let base_pen_font_units = pen.span_pen_x_font_units;
            let units_per_em_f64 = f64::from(chunk_units_per_em);

            for entry in &cached_chunk.glyphs {
                let mut rebased = entry.glyph.clone();
                rebased.cluster_byte_start += chunk_byte_offset;
                rebased.cluster_byte_end += chunk_byte_offset;
                let glyph_pen_font_units = base_pen_font_units + entry.local_pen_x_font_units;
                let glyph_position_font_units =
                    glyph_pen_font_units + i64::from(entry.x_offset_font_units);
                rebased.pen_x_em =
                    (base_origin_em + (glyph_pen_font_units as f64) / units_per_em_f64) as f32;
                rebased.x_position_em =
                    (base_origin_em + (glyph_position_font_units as f64) / units_per_em_f64) as f32;
                assembled_glyphs.push(rebased);
            }
            pen.span_pen_x_font_units += cached_chunk.total_advance_font_units;
        }

        Some(ShapedLine {
            glyphs: assembled_glyphs,
            total_advance_em: pen.current_pen_x_em_f64() as f32,
            ascender_em,
            descender_em,
            line_height_em,
            has_rtl: false,
        })
    }

    fn shape_line_internal(
        &mut self,
        font_source: &impl ShaperFontSource,
        fallback_chain: &mut Vec<usize>,
        text: &str,
        options: &ShapingOptions,
        boundary_context: LineBoundaryContext,
        capture_chunk: Option<CaptureChunkMode>,
    ) -> (ShapedLine, Option<CachedChunk>) {
        let (ascender_em, descender_em, line_height_em) =
            primary_line_metrics_em(font_source, fallback_chain);

        if text.is_empty() {
            let empty_chunk = capture_chunk.map(|_| CachedChunk {
                glyphs: Vec::new(),
                total_advance_font_units: 0,
                homogeneous_units_per_em: fallback_chain
                    .first()
                    .and_then(|&font_index| font_source.font_face(font_index))
                    .map(|record| record.units_per_em.max(1)),
                starts_unsafe_to_break: false,
            });
            return (
                ShapedLine {
                    glyphs: Vec::new(),
                    total_advance_em: 0.0,
                    ascender_em,
                    descender_em,
                    line_height_em,
                    has_rtl: matches!(options.base_direction, BaseDirection::RightToLeft),
                },
                empty_chunk,
            );
        }

        let bidi_analysis = compute_visual_runs(text, options.base_direction);
        let harfbuzz_features: Vec<Feature> = options
            .open_type_features
            .iter()
            .map(|feature| Feature::new(Tag::new(&feature.tag), feature.value, ..))
            .collect();

        let mut pen = PenAccumulator::new();
        let mut all_emitted: Vec<EmittedGlyphRecord> = Vec::with_capacity(text.len());

        for visual_run in &bidi_analysis.visual_runs {
            let run_items = itemize_visual_run(
                text,
                visual_run.byte_range.clone(),
                visual_run.is_rtl,
                font_source,
            );

            for item in run_items {
                match item {
                    RunItem::Emoji { byte_range } => {
                        let cluster_text = &text[byte_range.clone()];
                        let advance_em = font_source
                            .emoji_advance_em(cluster_text)
                            .filter(|&value| value.is_finite() && value >= 0.0)
                            .unwrap_or(DEFAULT_EMOJI_ADVANCE_EM);
                        let pen_x_em = pen.current_pen_x_em_f64() as f32;
                        pen.advance_em_f64(f64::from(advance_em));

                        all_emitted.push(EmittedGlyphRecord {
                            draft: DraftClusterGlyph {
                                glyph: ShapedGlyph {
                                    kind: ShapedGlyphKind::Emoji {
                                        cluster_text: cluster_text.to_owned(),
                                    },
                                    cluster_byte_start: byte_range.start,
                                    cluster_byte_end: byte_range.end,
                                    pen_x_em,
                                    x_position_em: pen_x_em,
                                    x_offset_em: 0.0,
                                    vertical_offset_em: 0.0,
                                    advance_em,
                                    is_unsafe_to_break: false,
                                    is_rtl: visual_run.is_rtl,
                                },
                                source_scalar: None,
                                had_zero_harfbuzz_offset: true,
                                font_has_gpos_mark: false,
                                is_cross_font_fallback_mark: false,
                            },
                            local_pen_x_font_units: 0,
                            x_offset_font_units: 0,
                            exact_font_unit_origin: false,
                        });
                    }
                    RunItem::Text { byte_range, script } => {
                        let start_len = all_emitted.len();
                        self.shape_text_run_with_fallback(
                            font_source,
                            fallback_chain,
                            0,
                            text,
                            byte_range,
                            script,
                            visual_run.is_rtl,
                            &harfbuzz_features,
                            boundary_context,
                            &mut pen,
                            &mut all_emitted,
                        );
                        // For RTL runs, HarfBuzz emitted glyphs in visual left-to-right
                        // (descending logical cluster) order while freezing their visual
                        // `pen_x_em`/`x_position_em`. Reverse the slice so logical order is
                        // restored (base before marks, ascending clusters).
                        if visual_run.is_rtl && all_emitted.len() > start_len + 1 {
                            all_emitted[start_len..].reverse();
                        }
                    }
                }
            }
        }

        // Stable-sort all emitted glyphs by `cluster_byte_start` so mixed LTR/RTL runs are
        // emitted in strictly monotonic logical cluster order while preserving visual positions!
        if bidi_analysis.has_rtl && all_emitted.len() > 1 {
            all_emitted.sort_by_key(|record| record.draft.glyph.cluster_byte_start);
        }

        // Apply cross-font and unstacked Zalgo combining-mark vertical stacking per logical cluster.
        self.apply_mark_stacking_pass(text, font_source, &mut all_emitted);

        let total_advance_em = pen.current_pen_x_em_f64() as f32;

        let captured_chunk = capture_chunk.map(|_| {
            let starts_unsafe_to_break = all_emitted
                .first()
                .is_some_and(|first| first.draft.glyph.is_unsafe_to_break);
            let all_exact_font_unit_origins = all_emitted
                .iter()
                .all(|record| record.exact_font_unit_origin);
            let homogeneous_units_per_em =
                if pen.is_homogeneous_font_units && all_exact_font_unit_origins {
                    pen.active_units_per_em
                } else {
                    None
                };
            let chunk_glyphs = all_emitted
                .iter()
                .map(|record| CachedChunkGlyph {
                    glyph: record.draft.glyph.clone(),
                    local_pen_x_font_units: record.local_pen_x_font_units,
                    x_offset_font_units: record.x_offset_font_units,
                })
                .collect();
            CachedChunk {
                glyphs: chunk_glyphs,
                total_advance_font_units: pen.span_pen_x_font_units,
                homogeneous_units_per_em,
                starts_unsafe_to_break,
            }
        });

        let glyphs = all_emitted
            .into_iter()
            .map(|record| record.draft.glyph)
            .collect();

        (
            ShapedLine {
                glyphs,
                total_advance_em,
                ascender_em,
                descender_em,
                line_height_em,
                has_rtl: bidi_analysis.has_rtl,
            },
            captured_chunk,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recursive fallback shaping carries text slice, script, BiDi direction, features, boundaries, pen, and output"
    )]
    fn shape_text_run_with_fallback(
        &mut self,
        font_source: &impl ShaperFontSource,
        fallback_chain: &mut Vec<usize>,
        chain_offset: usize,
        full_line: &str,
        byte_range: Range<usize>,
        script: harfrust::Script,
        is_rtl: bool,
        harfbuzz_features: &[Feature],
        boundary_context: LineBoundaryContext,
        pen: &mut PenAccumulator,
        out_records: &mut Vec<EmittedGlyphRecord>,
    ) {
        if byte_range.is_empty() {
            return;
        }
        let Some(&font_index) = fallback_chain.get(chain_offset) else {
            return;
        };

        let Some((glyph_buffer, units_per_em, font_has_gpos_mark)) = self.run_harfbuzz_on_slice(
            font_source,
            font_index,
            full_line,
            byte_range.clone(),
            script,
            is_rtl,
            harfbuzz_features,
            boundary_context,
        ) else {
            // Unparseable/missing face record: advance down fallback chain.
            if chain_offset + 1 < fallback_chain.len() {
                self.shape_text_run_with_fallback(
                    font_source,
                    fallback_chain,
                    chain_offset + 1,
                    full_line,
                    byte_range,
                    script,
                    is_rtl,
                    harfbuzz_features,
                    boundary_context,
                    pen,
                    out_records,
                );
            }
            return;
        };

        let infos = glyph_buffer.glyph_infos();
        let positions = glyph_buffer.glyph_positions();
        let has_any_notdef = infos.iter().any(|info| info.glyph_id == 0);

        // Fast path: zero `.notdef` glyphs — emit every glyph cleanly in exact integer font units.
        if !has_any_notdef {
            emit_harfbuzz_glyphs(
                infos,
                positions,
                font_index,
                units_per_em,
                font_has_gpos_mark,
                byte_range,
                is_rtl,
                pen,
                out_records,
            );
            self.reusable_buffer = Some(glyph_buffer.clear());
            return;
        }

        // Group visual glyphs into contiguous HarfBuzz clusters and locate each cluster's exact
        // logical byte range inside `byte_range`.
        let visual_clusters = extract_visual_clusters(infos, byte_range.clone(), is_rtl);

        // Determine if any fallback fonts exist after `chain_offset` (or can be discovered lazily).
        let can_try_fallback = chain_offset + 1 < fallback_chain.len();

        // Walk clusters in visual left-to-right order, batching consecutive covered clusters and
        // consecutive fully-missing clusters so kerning/ligatures/cursive joins stay intact inside
        // each fallback font!
        let mut cluster_index = 0usize;
        while cluster_index < visual_clusters.len() {
            let cluster = &visual_clusters[cluster_index];
            if !cluster.has_notdef {
                // Emit covered glyph range directly from the already-shaped HarfBuzz buffer.
                let slice_start = cluster.glyph_start;
                let mut slice_end = cluster.glyph_end;
                let mut batch_byte_start = cluster.byte_range.start;
                let mut batch_byte_end = cluster.byte_range.end;
                cluster_index += 1;
                while cluster_index < visual_clusters.len()
                    && !visual_clusters[cluster_index].has_notdef
                {
                    slice_end = visual_clusters[cluster_index].glyph_end;
                    batch_byte_start =
                        batch_byte_start.min(visual_clusters[cluster_index].byte_range.start);
                    batch_byte_end =
                        batch_byte_end.max(visual_clusters[cluster_index].byte_range.end);
                    cluster_index += 1;
                }
                emit_harfbuzz_glyphs(
                    &infos[slice_start..slice_end],
                    &positions[slice_start..slice_end],
                    font_index,
                    units_per_em,
                    font_has_gpos_mark,
                    batch_byte_start..batch_byte_end,
                    is_rtl,
                    pen,
                    out_records,
                );
                continue;
            }

            // Check whether this `.notdef` cluster is a PARTIAL cluster (base covered by
            // `font_index`, only some trailing combining marks missing -> cross-font Zalgo path!)
            // versus a FULL missing cluster (base itself uncovered -> batch with adjacent missing
            // clusters and shape in next fallback font!).
            let cluster_slice = &full_line[cluster.byte_range.clone()];
            let base_is_covered_here = cluster_slice.chars().next().is_some_and(|first_scalar| {
                self.font_covers_scalar(font_source, font_index, first_scalar)
            });

            if base_is_covered_here && cluster_slice.chars().skip(1).any(is_combining_mark_scalar) {
                self.shape_partial_cluster_with_cross_font_marks(
                    font_source,
                    fallback_chain,
                    chain_offset,
                    font_index,
                    full_line,
                    cluster.byte_range.clone(),
                    script,
                    is_rtl,
                    harfbuzz_features,
                    pen,
                    out_records,
                );
                cluster_index += 1;
                continue;
            }

            // Full missing cluster: batch consecutive full-missing clusters so cursive/ligature
            // runs (like Arabic, Devanagari, Thai, CJK) shape together in the fallback font!
            let mut batch_byte_start = cluster.byte_range.start;
            let mut batch_byte_end = cluster.byte_range.end;
            let batch_glyph_start = cluster.glyph_start;
            let mut batch_glyph_end = cluster.glyph_end;
            cluster_index += 1;
            while cluster_index < visual_clusters.len() && visual_clusters[cluster_index].has_notdef
            {
                let next_cluster = &visual_clusters[cluster_index];
                let next_slice = &full_line[next_cluster.byte_range.clone()];
                let next_base_covered = next_slice
                    .chars()
                    .next()
                    .is_some_and(|scalar| self.font_covers_scalar(font_source, font_index, scalar));
                if next_base_covered && next_slice.chars().skip(1).any(is_combining_mark_scalar) {
                    break;
                }
                batch_byte_start = batch_byte_start.min(next_cluster.byte_range.start);
                batch_byte_end = batch_byte_end.max(next_cluster.byte_range.end);
                batch_glyph_end = next_cluster.glyph_end;
                cluster_index += 1;
            }

            // Try interior-mutable OS fallback discovery if we're at the end of `fallback_chain`.
            let mut next_offset = chain_offset + 1;
            if !can_try_fallback {
                if let Some(first_missing_char) = full_line[batch_byte_start..batch_byte_end]
                    .chars()
                    .find(|&scalar| !glyph_unicode::is_non_printing_or_zero_width(scalar as u32))
                {
                    if let Some(discovered_font) =
                        font_source.discover_os_fallback(first_missing_char)
                    {
                        if !fallback_chain.contains(&discovered_font) {
                            fallback_chain.push(discovered_font);
                        }
                        if let Some(chain_position) = fallback_chain
                            .iter()
                            .position(|&candidate| candidate == discovered_font)
                        {
                            if chain_position > chain_offset {
                                next_offset = chain_position;
                            }
                        }
                    }
                }
            }

            if next_offset < fallback_chain.len() {
                self.shape_text_run_with_fallback(
                    font_source,
                    fallback_chain,
                    next_offset,
                    full_line,
                    batch_byte_start..batch_byte_end,
                    script,
                    is_rtl,
                    harfbuzz_features,
                    boundary_context,
                    pen,
                    out_records,
                );
            } else {
                // No fallback font left: check if emoji source handles a fallback BMP cluster
                // (like `❤` without VS16 when no outline font covers it), else emit `.notdef`.
                let missing_slice = &full_line[batch_byte_start..batch_byte_end];
                if !missing_slice.contains('\u{FE0E}')
                    && font_source.has_emoji_cluster(missing_slice)
                {
                    let advance_em = font_source
                        .emoji_advance_em(missing_slice)
                        .filter(|&value| value.is_finite() && value >= 0.0)
                        .unwrap_or(DEFAULT_EMOJI_ADVANCE_EM);
                    let pen_x_em = pen.current_pen_x_em_f64() as f32;
                    pen.advance_em_f64(f64::from(advance_em));
                    out_records.push(EmittedGlyphRecord {
                        draft: DraftClusterGlyph {
                            glyph: ShapedGlyph {
                                kind: ShapedGlyphKind::Emoji {
                                    cluster_text: missing_slice.to_owned(),
                                },
                                cluster_byte_start: batch_byte_start,
                                cluster_byte_end: batch_byte_end,
                                pen_x_em,
                                x_position_em: pen_x_em,
                                x_offset_em: 0.0,
                                vertical_offset_em: 0.0,
                                advance_em,
                                is_unsafe_to_break: false,
                                is_rtl,
                            },
                            source_scalar: None,
                            had_zero_harfbuzz_offset: true,
                            font_has_gpos_mark: false,
                            is_cross_font_fallback_mark: false,
                        },
                        local_pen_x_font_units: 0,
                        x_offset_font_units: 0,
                        exact_font_unit_origin: false,
                    });
                } else {
                    emit_harfbuzz_glyphs(
                        &infos[batch_glyph_start..batch_glyph_end],
                        &positions[batch_glyph_start..batch_glyph_end],
                        font_index,
                        units_per_em,
                        font_has_gpos_mark,
                        batch_byte_start..batch_byte_end,
                        is_rtl,
                        pen,
                        out_records,
                    );
                }
            }
        }

        self.reusable_buffer = Some(glyph_buffer.clear());
    }

    /// Shape a cluster whose base character is covered by `base_font_index` while one or more
    /// trailing combining marks must fall back to later fonts in `fallback_chain`.
    #[expect(
        clippy::too_many_arguments,
        reason = "cross-font mark fallback needs base font, fallback chain, cluster range, pen, and output"
    )]
    fn shape_partial_cluster_with_cross_font_marks(
        &mut self,
        font_source: &impl ShaperFontSource,
        fallback_chain: &mut Vec<usize>,
        chain_offset: usize,
        base_font_index: usize,
        full_line: &str,
        cluster_range: Range<usize>,
        script: harfrust::Script,
        is_rtl: bool,
        harfbuzz_features: &[Feature],
        pen: &mut PenAccumulator,
        out_records: &mut Vec<EmittedGlyphRecord>,
    ) {
        let cluster_slice = &full_line[cluster_range.clone()];
        let mut covered_prefix = String::new();
        let mut uncovered_marks: Vec<char> = Vec::new();

        for (index, scalar) in cluster_slice.chars().enumerate() {
            if index == 0 || self.font_covers_scalar(font_source, base_font_index, scalar) {
                covered_prefix.push(scalar);
            } else {
                uncovered_marks.push(scalar);
            }
        }

        let base_pen_x_em_before = pen.current_pen_x_em_f64() as f32;

        // 1. Shape the base + any marks covered by `base_font_index` into a temporary buffer so
        //    RTL runs can emit cross-font marks in visual-reversed order BEFORE the base (ensuring
        //    the caller's RTL reversal restores `[base, mark_1, mark_2, ...]`).
        let mut base_records: Vec<EmittedGlyphRecord> = Vec::new();
        if let Some((base_buffer, base_units_per_em, base_has_gpos_mark)) = self
            .run_harfbuzz_on_owned_str(
                font_source,
                base_font_index,
                &covered_prefix,
                cluster_range.start,
                script,
                is_rtl,
                harfbuzz_features,
            )
        {
            emit_harfbuzz_glyphs(
                base_buffer.glyph_infos(),
                base_buffer.glyph_positions(),
                base_font_index,
                base_units_per_em,
                base_has_gpos_mark,
                cluster_range.clone(),
                is_rtl,
                pen,
                &mut base_records,
            );
            self.reusable_buffer = Some(base_buffer.clear());
        }

        // 2. Resolve each uncovered combining mark through the remaining fallback chain.
        let mut mark_records: Vec<EmittedGlyphRecord> = Vec::with_capacity(uncovered_marks.len());
        let mut mark_utf8 = [0u8; 4];
        for mark_scalar in uncovered_marks {
            let mark_str = mark_scalar.encode_utf8(&mut mark_utf8);
            let mut chosen_font =
                fallback_chain
                    .iter()
                    .skip(chain_offset + 1)
                    .copied()
                    .find(|&candidate_font| {
                        self.font_covers_scalar(font_source, candidate_font, mark_scalar)
                    });
            if chosen_font.is_none() {
                if let Some(discovered) = font_source.discover_os_fallback(mark_scalar) {
                    if !fallback_chain.contains(&discovered) {
                        fallback_chain.push(discovered);
                    }
                    if self.font_covers_scalar(font_source, discovered, mark_scalar) {
                        chosen_font = Some(discovered);
                    }
                }
            }
            let Some(mark_font_index) = chosen_font else {
                continue;
            };
            let Some((mark_buffer, mark_units_per_em, mark_has_gpos_mark)) = self
                .run_harfbuzz_on_owned_str(
                    font_source,
                    mark_font_index,
                    mark_str,
                    cluster_range.start,
                    script,
                    is_rtl,
                    harfbuzz_features,
                )
            else {
                continue;
            };

            let mark_infos = mark_buffer.glyph_infos();
            let mark_positions = mark_buffer.glyph_positions();
            let units_per_em_f64 = f64::from(mark_units_per_em.max(1));
            for (info, position) in mark_infos.iter().zip(mark_positions.iter()) {
                let Ok(glyph_id) = u16::try_from(info.glyph_id) else {
                    continue;
                };
                if glyph_id == 0 {
                    continue;
                }
                let x_offset_em = (f64::from(position.x_offset) / units_per_em_f64) as f32;
                let vertical_offset_em = (f64::from(position.y_offset) / units_per_em_f64) as f32;
                mark_records.push(EmittedGlyphRecord {
                    draft: DraftClusterGlyph {
                        glyph: ShapedGlyph {
                            kind: ShapedGlyphKind::Outline {
                                font_index: mark_font_index,
                                glyph_id,
                            },
                            cluster_byte_start: cluster_range.start,
                            cluster_byte_end: cluster_range.end,
                            pen_x_em: base_pen_x_em_before,
                            x_position_em: base_pen_x_em_before + x_offset_em,
                            x_offset_em,
                            vertical_offset_em,
                            advance_em: 0.0,
                            is_unsafe_to_break: info.unsafe_to_break(),
                            is_rtl,
                        },
                        source_scalar: Some(mark_scalar),
                        had_zero_harfbuzz_offset: position.x_offset == 0 && position.y_offset == 0,
                        font_has_gpos_mark: mark_has_gpos_mark,
                        is_cross_font_fallback_mark: true,
                    },
                    local_pen_x_font_units: 0,
                    x_offset_font_units: 0,
                    exact_font_unit_origin: false,
                });
            }
            self.reusable_buffer = Some(mark_buffer.clear());
        }

        if is_rtl {
            mark_records.reverse();
            out_records.extend(mark_records);
            out_records.extend(base_records);
        } else {
            out_records.extend(base_records);
            out_records.extend(mark_records);
        }
    }

    fn font_covers_scalar(
        &self,
        font_source: &impl ShaperFontSource,
        font_index: usize,
        scalar: char,
    ) -> bool {
        font_source
            .font_face(font_index)
            .and_then(|record| FontRef::from_index(record.font_bytes, record.face_index).ok())
            .and_then(|parsed| parsed.charmap().map(scalar))
            .is_some()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "HarfBuzz buffer setup requires font source, line context, range, script, direction, features, and boundaries"
    )]
    fn run_harfbuzz_on_slice(
        &mut self,
        font_source: &impl ShaperFontSource,
        font_index: usize,
        full_line: &str,
        byte_range: Range<usize>,
        script: harfrust::Script,
        is_rtl: bool,
        harfbuzz_features: &[Feature],
        boundary_context: LineBoundaryContext,
    ) -> Option<(GlyphBuffer, u16, bool)> {
        let _ = self.ensure_font_state(font_source, font_index)?;
        let record = font_source.font_face(font_index)?;
        let parsed = FontRef::from_index(record.font_bytes, record.face_index).ok()?;
        let state = self.font_states.get(&font_index)?;

        let mut buffer = self.reusable_buffer.take().unwrap_or_default();
        buffer.clear();
        buffer.set_cluster_level(BufferClusterLevel::MonotoneGraphemes);
        buffer.set_direction(if is_rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.set_script(script);

        let mut flags = BufferFlags::empty();
        if boundary_context.is_line_start && byte_range.start == 0 {
            flags |= BufferFlags::BEGINNING_OF_TEXT;
        }
        if boundary_context.is_line_end && byte_range.end == full_line.len() {
            flags |= BufferFlags::END_OF_TEXT;
        }
        buffer.set_flags(flags);

        let slice = &full_line[byte_range.clone()];
        for (relative_offset, scalar) in slice.char_indices() {
            buffer.add(scalar, (byte_range.start + relative_offset) as u32);
        }

        let shaper = state
            .shaper_data
            .shaper(&parsed)
            .instance(state.shaper_instance.as_ref())
            .build();
        let shaped_buffer = shaper.shape(buffer, ShapeOptions::new().features(harfbuzz_features));
        Some((
            shaped_buffer,
            state.units_per_em,
            state.has_gpos_mark_positioning,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "HarfBuzz buffer setup for synthesized sub-cluster text"
    )]
    fn run_harfbuzz_on_owned_str(
        &mut self,
        font_source: &impl ShaperFontSource,
        font_index: usize,
        cluster_text: &str,
        cluster_byte_start: usize,
        script: harfrust::Script,
        is_rtl: bool,
        harfbuzz_features: &[Feature],
    ) -> Option<(GlyphBuffer, u16, bool)> {
        let _ = self.ensure_font_state(font_source, font_index)?;
        let record = font_source.font_face(font_index)?;
        let parsed = FontRef::from_index(record.font_bytes, record.face_index).ok()?;
        let state = self.font_states.get(&font_index)?;

        let mut buffer = self.reusable_buffer.take().unwrap_or_default();
        buffer.clear();
        buffer.set_cluster_level(BufferClusterLevel::MonotoneGraphemes);
        buffer.set_direction(if is_rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.set_script(script);

        for scalar in cluster_text.chars() {
            buffer.add(scalar, cluster_byte_start as u32);
        }

        let shaper = state
            .shaper_data
            .shaper(&parsed)
            .instance(state.shaper_instance.as_ref())
            .build();
        let shaped_buffer = shaper.shape(buffer, ShapeOptions::new().features(harfbuzz_features));
        Some((
            shaped_buffer,
            state.units_per_em,
            state.has_gpos_mark_positioning,
        ))
    }

    /// Run `apply_cluster_mark_stacking` on each contiguous logical cluster that has multiple
    /// glyphs (for example Zalgo towers or cross-font combining marks).
    fn apply_mark_stacking_pass(
        &mut self,
        full_line: &str,
        font_source: &impl ShaperFontSource,
        records: &mut [EmittedGlyphRecord],
    ) {
        // Ensure `skrifa_location` is populated for every outline font touched in this line.
        for record in records.iter() {
            if let ShapedGlyphKind::Outline { font_index, .. } = record.draft.glyph.kind {
                let _ = self.ensure_font_state(font_source, font_index);
            }
        }

        let mut index = 0usize;
        while index < records.len() {
            let start = index;
            let cluster_start = records[start].draft.glyph.cluster_byte_start;
            let cluster_end = records[start].draft.glyph.cluster_byte_end;
            index += 1;
            while index < records.len()
                && records[index].draft.glyph.cluster_byte_start == cluster_start
            {
                index += 1;
            }
            if index - start < 2 {
                continue;
            }
            if cluster_end > full_line.len()
                || cluster_start >= cluster_end
                || !full_line.is_char_boundary(cluster_start)
                || !full_line.is_char_boundary(cluster_end)
            {
                continue;
            }
            let cluster_text = &full_line[cluster_start..cluster_end];

            // Snapshot locations for fonts referenced in this cluster without holding a borrow on
            // `self.font_states` across mutation.
            let mut drafts: Vec<DraftClusterGlyph> = records[start..index]
                .iter()
                .map(|record| record.draft.clone())
                .collect();
            let font_locations: HashMap<usize, Location> = drafts
                .iter()
                .filter_map(|draft| match draft.glyph.kind {
                    ShapedGlyphKind::Outline { font_index, .. } => self
                        .font_states
                        .get(&font_index)
                        .map(|state| (font_index, state.skrifa_location.clone())),
                    ShapedGlyphKind::Emoji { .. } => None,
                })
                .collect();

            // `apply_cluster_mark_stacking` only reads `LocationRef` inside its call; use a
            // local closure with owned `Location` cloned into a leaked-free lookup table via
            // helper wrapper.
            apply_cluster_mark_stacking_with_locations(
                cluster_text,
                &mut drafts,
                font_source,
                &font_locations,
            );

            for (record, updated_draft) in records[start..index].iter_mut().zip(drafts) {
                let position_changed = record.draft.glyph.x_position_em.to_bits()
                    != updated_draft.glyph.x_position_em.to_bits()
                    || record.draft.glyph.pen_x_em.to_bits()
                        != updated_draft.glyph.pen_x_em.to_bits();
                if position_changed {
                    record.exact_font_unit_origin = false;
                }
                record.draft = updated_draft;
            }
        }
    }
}

struct CaptureChunkMode;

fn apply_cluster_mark_stacking_with_locations(
    cluster_text: &str,
    drafts: &mut [DraftClusterGlyph],
    font_source: &impl ShaperFontSource,
    font_locations: &HashMap<usize, Location>,
) {
    apply_cluster_mark_stacking(cluster_text, drafts, font_source, |font_index| {
        font_locations
            .get(&font_index)
            .map(LocationRef::from)
            .unwrap_or_default()
    });
}

struct VisualCluster {
    glyph_start: usize,
    glyph_end: usize,
    byte_range: Range<usize>,
    has_notdef: bool,
}

fn extract_visual_clusters(
    infos: &[harfrust::GlyphInfo],
    run_byte_range: Range<usize>,
    is_rtl: bool,
) -> Vec<VisualCluster> {
    if infos.is_empty() {
        return Vec::new();
    }

    let mut groups: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut index = 0usize;
    while index < infos.len() {
        let start = index;
        let cluster_byte = infos[start].cluster as usize;
        let mut has_notdef = infos[start].glyph_id == 0;
        index += 1;
        while index < infos.len() && infos[index].cluster as usize == cluster_byte {
            has_notdef |= infos[index].glyph_id == 0;
            index += 1;
        }
        groups.push((start, index, cluster_byte, has_notdef));
    }

    // Compute each cluster's logical `byte_end` from the ascending sorted distinct cluster starts.
    let mut distinct_starts: Vec<usize> = groups.iter().map(|&(_, _, start, _)| start).collect();
    distinct_starts.sort_unstable();
    distinct_starts.dedup();

    let mut visual_clusters = Vec::with_capacity(groups.len());
    for (glyph_start, glyph_end, cluster_start, has_notdef) in groups {
        let next_cluster_index = distinct_starts.partition_point(|&value| value <= cluster_start);
        let cluster_end = distinct_starts
            .get(next_cluster_index)
            .copied()
            .unwrap_or(run_byte_range.end)
            .max(cluster_start)
            .min(run_byte_range.end);
        let clamped_start = cluster_start.clamp(run_byte_range.start, cluster_end);
        visual_clusters.push(VisualCluster {
            glyph_start,
            glyph_end,
            byte_range: clamped_start..cluster_end,
            has_notdef,
        });
    }
    let _ = is_rtl;
    visual_clusters
}

#[expect(
    clippy::too_many_arguments,
    reason = "emits HarfBuzz glyph slice into exact integer font-unit pen accumulator and output records"
)]
fn emit_harfbuzz_glyphs(
    infos: &[harfrust::GlyphInfo],
    positions: &[harfrust::GlyphPosition],
    font_index: usize,
    units_per_em: u16,
    font_has_gpos_mark: bool,
    run_byte_range: Range<usize>,
    is_rtl: bool,
    pen: &mut PenAccumulator,
    out_records: &mut Vec<EmittedGlyphRecord>,
) {
    if infos.is_empty() {
        return;
    }

    let safe_units_per_em = units_per_em.max(1);
    let units_per_em_f64 = f64::from(safe_units_per_em);
    pen.switch_to_units_per_em(safe_units_per_em);

    // Precompute ascending distinct cluster starts for exact `cluster_byte_end` assignment.
    let mut distinct_starts: Vec<usize> = infos.iter().map(|info| info.cluster as usize).collect();
    distinct_starts.sort_unstable();
    distinct_starts.dedup();

    for (info, position) in infos.iter().zip(positions.iter()) {
        let glyph_id = u16::try_from(info.glyph_id).unwrap_or(0);
        let cluster_start = (info.cluster as usize).clamp(run_byte_range.start, run_byte_range.end);
        let next_cluster_index = distinct_starts.partition_point(|&value| value <= cluster_start);
        let cluster_end = distinct_starts
            .get(next_cluster_index)
            .copied()
            .unwrap_or(run_byte_range.end)
            .clamp(cluster_start, run_byte_range.end);

        let local_pen_x_font_units = pen.span_pen_x_font_units;
        let (pen_x_em, x_position_em) =
            pen.position_em_with_offset(position.x_offset, safe_units_per_em);
        let x_offset_em = (f64::from(position.x_offset) / units_per_em_f64) as f32;
        let vertical_offset_em = (f64::from(position.y_offset) / units_per_em_f64) as f32;
        let advance_em = (f64::from(position.x_advance) / units_per_em_f64) as f32;

        pen.advance_font_units(position.x_advance);

        out_records.push(EmittedGlyphRecord {
            draft: DraftClusterGlyph {
                glyph: ShapedGlyph {
                    kind: ShapedGlyphKind::Outline {
                        font_index,
                        glyph_id,
                    },
                    cluster_byte_start: cluster_start,
                    cluster_byte_end: cluster_end,
                    pen_x_em,
                    x_position_em,
                    x_offset_em,
                    vertical_offset_em,
                    advance_em,
                    is_unsafe_to_break: info.unsafe_to_break(),
                    is_rtl,
                },
                source_scalar: None,
                had_zero_harfbuzz_offset: position.x_offset == 0 && position.y_offset == 0,
                font_has_gpos_mark,
                is_cross_font_fallback_mark: false,
            },
            local_pen_x_font_units,
            x_offset_font_units: position.x_offset,
            exact_font_unit_origin: pen.is_homogeneous_font_units,
        });
    }
}

fn build_variation_instances(
    parsed: &FontRef<'_>,
    variation_coordinates: VariationCoordinates<'_>,
) -> (Option<ShaperInstance>, Location) {
    match variation_coordinates {
        VariationCoordinates::Default => (None, Location::default()),
        VariationCoordinates::Normalized(normalized_coords) => {
            if normalized_coords.is_empty()
                || normalized_coords
                    .iter()
                    .all(|coord| *coord == harfrust::NormalizedCoord::ZERO)
            {
                (None, Location::default())
            } else {
                let instance =
                    ShaperInstance::from_coords(parsed, normalized_coords.iter().copied());
                let mut location = Location::new(normalized_coords.len());
                location.coords_mut().copy_from_slice(normalized_coords);
                (Some(instance), location)
            }
        }
        VariationCoordinates::UserSpace(settings) => {
            if settings.is_empty() {
                (None, Location::default())
            } else {
                let pairs: Vec<(Tag, f32)> = settings
                    .iter()
                    .map(|setting| (Tag::new(&setting.axis_tag), setting.axis_value))
                    .collect();
                let instance = ShaperInstance::from_variations(parsed, pairs.iter().copied());
                let location = parsed.axes().location(pairs.iter().copied());
                (Some(instance), location)
            }
        }
    }
}

fn primary_line_metrics_em(
    font_source: &impl ShaperFontSource,
    fallback_chain: &[usize],
) -> (f32, f32, f32) {
    let Some(record) = fallback_chain
        .first()
        .and_then(|&font_index| font_source.font_face(font_index))
    else {
        return (0.8, -0.2, 1.0);
    };
    let units_per_em = f32::from(record.units_per_em.max(1));
    let ascender_em = record.extents.ascender_font_units / units_per_em;
    let descender_em = record.extents.descender_font_units / units_per_em;
    let line_height_em = record.extents.line_height_font_units() / units_per_em;
    (ascender_em, descender_em, line_height_em)
}

/// Split `text` into space-terminated chunks at ASCII `' '` boundaries only when the following
/// character is neither a combining mark nor a joiner/variation selector.
fn split_safe_space_chunks(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut chunk_start = 0usize;
    let bytes = text.as_bytes();
    let mut index = 0usize;

    while index < bytes.len() {
        if bytes[index] == b' ' {
            let split_at = index + 1;
            let has_non_space_before = bytes[chunk_start..index].iter().any(|&byte| byte != b' ');
            if has_non_space_before && split_at < bytes.len() {
                let next_char = text[split_at..].chars().next();
                let next_is_dependent = next_char.is_some_and(|scalar| {
                    let codepoint = scalar as u32;
                    is_combining_mark_scalar(scalar)
                        || matches!(
                            codepoint,
                            0x200C | 0x200D | 0xFE00..=0xFE0F | 0xE0100..=0xE01EF
                        )
                });
                if !next_is_dependent {
                    ranges.push(chunk_start..split_at);
                    chunk_start = split_at;
                }
            }
        }
        index += 1;
    }

    if chunk_start < text.len() {
        ranges.push(chunk_start..text.len());
    }
    ranges
}
