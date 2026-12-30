//! Core OpenType shaping engine ([`TextShaper`]), recursive multi-font fallback, integer
//! font-unit pen accumulation, logical-order BiDi emission, and em-space LRU shaping cache.

use std::borrow::{Borrow, Cow};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use glyph_unicode::text_grapheme_clusters;
use harfrust::{
    BufferClusterLevel, BufferFlags, Direction, Feature, GlyphBuffer, ShapeOptions, ShaperData,
    ShaperInstance, Tag, UnicodeBuffer,
};
use icu_properties::props::GeneralCategory;
use icu_properties::CodePointMapData;
use skrifa::instance::{Location, LocationRef};
use skrifa::{FontRef, MetadataProvider};

use crate::bidi::compute_visual_runs;
use crate::font_source::{DynamicFontSource, ShaperFontSource, VariationCoordinates};
use crate::layout::{truncate_with_ellipsis_em, wrap_lines_em, CaretAffinity, CaretHit};
use crate::marks::{
    apply_cluster_mark_stacking, canonical_combining_class_value, is_combining_mark_scalar,
    DraftClusterGlyph,
};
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

/// Default heap byte budget for the whole-line em-space LRU cache (8 MiB).
const DEFAULT_LINE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Default heap byte budget for the word-chunk em-space LRU cache (8 MiB).
const DEFAULT_CHUNK_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Lines at or below this UTF-8 byte length are cached directly as whole `Arc<ShapedLine>` entries.
const SHORT_LINE_CACHE_THRESHOLD_BYTES: usize = 128;

/// Giant lines exceeding this UTF-8 byte length bypass whole-line cache insertion so a pasted log
/// or document paragraph never retains multi-megabyte shaped buffers in the line cache (while
/// still benefiting from the bounded word-chunk cache on space-neutral LTR runs).
const MAX_CACHED_LINE_TEXT_BYTES: usize = 4096;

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
    /// Estimated retained heap bytes inside the whole-line cache.
    pub cached_line_bytes: usize,
    /// Estimated retained heap bytes inside the word-chunk cache.
    pub cached_chunk_bytes: usize,
}

trait LineKeyLookup {
    fn family_key(&self) -> ShapingFamilyKey;
    fn base_direction(&self) -> BaseDirection;
    fn open_type_features(&self) -> &[OpenTypeFeature];
    fn text(&self) -> &str;
}

impl PartialEq for dyn LineKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.family_key() == other.family_key()
            && self.base_direction() == other.base_direction()
            && self.open_type_features() == other.open_type_features()
            && self.text() == other.text()
    }
}

impl Eq for dyn LineKeyLookup + '_ {}

impl Hash for dyn LineKeyLookup + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.family_key().hash(state);
        self.base_direction().hash(state);
        self.open_type_features().hash(state);
        self.text().hash(state);
    }
}

#[derive(Clone, Debug)]
struct LineCacheKey {
    family_key: ShapingFamilyKey,
    base_direction: BaseDirection,
    open_type_features: Vec<OpenTypeFeature>,
    text: String,
}

impl LineKeyLookup for LineCacheKey {
    #[inline]
    fn family_key(&self) -> ShapingFamilyKey {
        self.family_key
    }
    #[inline]
    fn base_direction(&self) -> BaseDirection {
        self.base_direction
    }
    #[inline]
    fn open_type_features(&self) -> &[OpenTypeFeature] {
        &self.open_type_features
    }
    #[inline]
    fn text(&self) -> &str {
        &self.text
    }
}

impl PartialEq for LineCacheKey {
    fn eq(&self, other: &Self) -> bool {
        (self as &dyn LineKeyLookup) == (other as &dyn LineKeyLookup)
    }
}

impl Eq for LineCacheKey {}

impl Hash for LineCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self as &dyn LineKeyLookup).hash(state);
    }
}

impl<'a> Borrow<dyn LineKeyLookup + 'a> for LineCacheKey {
    fn borrow(&self) -> &(dyn LineKeyLookup + 'a) {
        self
    }
}

struct LineCacheKeyRef<'a> {
    family_key: ShapingFamilyKey,
    base_direction: BaseDirection,
    open_type_features: &'a [OpenTypeFeature],
    text: &'a str,
}

impl LineKeyLookup for LineCacheKeyRef<'_> {
    #[inline]
    fn family_key(&self) -> ShapingFamilyKey {
        self.family_key
    }
    #[inline]
    fn base_direction(&self) -> BaseDirection {
        self.base_direction
    }
    #[inline]
    fn open_type_features(&self) -> &[OpenTypeFeature] {
        self.open_type_features
    }
    #[inline]
    fn text(&self) -> &str {
        self.text
    }
}

trait ChunkKeyLookup {
    fn family_key(&self) -> ShapingFamilyKey;
    fn open_type_features(&self) -> &[OpenTypeFeature];
    fn script(&self) -> harfrust::Script;
    fn is_line_start(&self) -> bool;
    fn is_line_end(&self) -> bool;
    fn chunk_text(&self) -> &str;
}

impl PartialEq for dyn ChunkKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.family_key() == other.family_key()
            && self.open_type_features() == other.open_type_features()
            && self.script() == other.script()
            && self.is_line_start() == other.is_line_start()
            && self.is_line_end() == other.is_line_end()
            && self.chunk_text() == other.chunk_text()
    }
}

impl Eq for dyn ChunkKeyLookup + '_ {}

impl Hash for dyn ChunkKeyLookup + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.family_key().hash(state);
        self.open_type_features().hash(state);
        self.script().hash(state);
        self.is_line_start().hash(state);
        self.is_line_end().hash(state);
        self.chunk_text().hash(state);
    }
}

#[derive(Clone, Debug)]
struct ChunkCacheKey {
    family_key: ShapingFamilyKey,
    open_type_features: Vec<OpenTypeFeature>,
    script: harfrust::Script,
    is_line_start: bool,
    is_line_end: bool,
    chunk_text: String,
}

impl ChunkKeyLookup for ChunkCacheKey {
    #[inline]
    fn family_key(&self) -> ShapingFamilyKey {
        self.family_key
    }
    #[inline]
    fn open_type_features(&self) -> &[OpenTypeFeature] {
        &self.open_type_features
    }
    #[inline]
    fn script(&self) -> harfrust::Script {
        self.script
    }
    #[inline]
    fn is_line_start(&self) -> bool {
        self.is_line_start
    }
    #[inline]
    fn is_line_end(&self) -> bool {
        self.is_line_end
    }
    #[inline]
    fn chunk_text(&self) -> &str {
        &self.chunk_text
    }
}

impl PartialEq for ChunkCacheKey {
    fn eq(&self, other: &Self) -> bool {
        (self as &dyn ChunkKeyLookup) == (other as &dyn ChunkKeyLookup)
    }
}

impl Eq for ChunkCacheKey {}

impl Hash for ChunkCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self as &dyn ChunkKeyLookup).hash(state);
    }
}

impl<'a> Borrow<dyn ChunkKeyLookup + 'a> for ChunkCacheKey {
    fn borrow(&self) -> &(dyn ChunkKeyLookup + 'a) {
        self
    }
}

struct ChunkCacheKeyRef<'a> {
    family_key: ShapingFamilyKey,
    open_type_features: &'a [OpenTypeFeature],
    script: harfrust::Script,
    is_line_start: bool,
    is_line_end: bool,
    chunk_text: &'a str,
}

impl ChunkKeyLookup for ChunkCacheKeyRef<'_> {
    #[inline]
    fn family_key(&self) -> ShapingFamilyKey {
        self.family_key
    }
    #[inline]
    fn open_type_features(&self) -> &[OpenTypeFeature] {
        self.open_type_features
    }
    #[inline]
    fn script(&self) -> harfrust::Script {
        self.script
    }
    #[inline]
    fn is_line_start(&self) -> bool {
        self.is_line_start
    }
    #[inline]
    fn is_line_end(&self) -> bool {
        self.is_line_end
    }
    #[inline]
    fn chunk_text(&self) -> &str {
        self.chunk_text
    }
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

struct LruNode<K, V> {
    key: K,
    value: V,
    entry_bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// True O(1) doubly-linked LRU cache bounded by BOTH entry count and estimated heap byte budget,
/// supporting zero-allocation borrowed lookups on cache hits with zero external dependencies.
struct LruByteCache<K, V> {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    index_by_key: HashMap<K, usize>,
    nodes: Vec<Option<LruNode<K, V>>>,
    free_indices: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl<K, V> LruByteCache<K, V>
where
    K: Eq + Hash + Clone,
{
    fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        let clamped_entries = max_entries.max(1);
        Self {
            max_entries: clamped_entries,
            max_bytes: max_bytes.max(1024),
            total_bytes: 0,
            index_by_key: HashMap::with_capacity(clamped_entries.min(256)),
            nodes: Vec::with_capacity(clamped_entries.min(256)),
            free_indices: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn get<Q>(&mut self, lookup_key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let node_index = *self.index_by_key.get(lookup_key)?;
        self.move_to_tail(node_index);
        self.nodes[node_index].as_ref().map(|node| &node.value)
    }

    fn insert(&mut self, key: K, value: V, entry_bytes: usize) {
        if entry_bytes > self.max_bytes {
            return;
        }
        if let Some(&existing_index) = self.index_by_key.get(&key) {
            if let Some(existing_node) = self.nodes[existing_index].as_mut() {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(existing_node.entry_bytes)
                    .saturating_add(entry_bytes);
                existing_node.value = value;
                existing_node.entry_bytes = entry_bytes;
            }
            self.move_to_tail(existing_index);
            while self.total_bytes > self.max_bytes && self.index_by_key.len() > 1 {
                self.evict_head();
            }
            return;
        }

        while (self.index_by_key.len() >= self.max_entries
            || self.total_bytes.saturating_add(entry_bytes) > self.max_bytes)
            && !self.index_by_key.is_empty()
        {
            self.evict_head();
        }

        let node_index = if let Some(reused) = self.free_indices.pop() {
            reused
        } else {
            let next_index = self.nodes.len();
            self.nodes.push(None);
            next_index
        };

        let previous_tail = self.tail;
        if let Some(tail_index) = previous_tail {
            if let Some(tail_node) = self.nodes[tail_index].as_mut() {
                tail_node.next = Some(node_index);
            }
        } else {
            self.head = Some(node_index);
        }
        self.tail = Some(node_index);

        self.index_by_key.insert(key.clone(), node_index);
        self.nodes[node_index] = Some(LruNode {
            key,
            value,
            entry_bytes,
            prev: previous_tail,
            next: None,
        });
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
    }

    fn move_to_tail(&mut self, node_index: usize) {
        if self.tail == Some(node_index) {
            return;
        }
        let Some((prev_index, next_index)) = self.nodes[node_index]
            .as_ref()
            .map(|node| (node.prev, node.next))
        else {
            return;
        };

        if let Some(prev) = prev_index {
            if let Some(prev_node) = self.nodes[prev].as_mut() {
                prev_node.next = next_index;
            }
        } else {
            self.head = next_index;
        }
        if let Some(next) = next_index {
            if let Some(next_node) = self.nodes[next].as_mut() {
                next_node.prev = prev_index;
            }
        } else {
            self.tail = prev_index;
        }

        let previous_tail = self.tail;
        if let Some(tail_index) = previous_tail {
            if let Some(tail_node) = self.nodes[tail_index].as_mut() {
                tail_node.next = Some(node_index);
            }
        } else {
            self.head = Some(node_index);
        }
        if let Some(moved_node) = self.nodes[node_index].as_mut() {
            moved_node.prev = previous_tail;
            moved_node.next = None;
        }
        self.tail = Some(node_index);
    }

    fn evict_head(&mut self) {
        let Some(head_index) = self.head else {
            return;
        };
        let Some(evicted) = self.nodes[head_index].take() else {
            self.head = None;
            self.tail = None;
            return;
        };
        self.head = evicted.next;
        if let Some(new_head) = self.head {
            if let Some(new_head_node) = self.nodes[new_head].as_mut() {
                new_head_node.prev = None;
            }
        } else {
            self.tail = None;
        }
        self.index_by_key.remove(&evicted.key);
        self.total_bytes = self.total_bytes.saturating_sub(evicted.entry_bytes);
        self.free_indices.push(head_index);
    }

    fn clear(&mut self) {
        self.index_by_key.clear();
        self.nodes.clear();
        self.free_indices.clear();
        self.head = None;
        self.tail = None;
        self.total_bytes = 0;
    }

    fn len(&self) -> usize {
        self.index_by_key.len()
    }

    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

fn estimate_line_entry_bytes(key: &LineCacheKey, line: &ShapedLine) -> usize {
    std::mem::size_of::<LineCacheKey>()
        + key.text.capacity()
        + key.open_type_features.capacity() * std::mem::size_of::<OpenTypeFeature>()
        + std::mem::size_of::<ShapedLine>()
        + line.glyphs.capacity() * std::mem::size_of::<ShapedGlyph>()
}

fn estimate_chunk_entry_bytes(key: &ChunkCacheKey, chunk: &CachedChunk) -> usize {
    std::mem::size_of::<ChunkCacheKey>()
        + key.chunk_text.capacity()
        + key.open_type_features.capacity() * std::mem::size_of::<OpenTypeFeature>()
        + std::mem::size_of::<CachedChunk>()
        + chunk.glyphs.capacity() * std::mem::size_of::<CachedChunkGlyph>()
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
    line_cache: LruByteCache<LineCacheKey, Arc<ShapedLine>>,
    chunk_cache: LruByteCache<ChunkCacheKey, CachedChunk>,
    stats: ShapingCacheStats,
    reusable_buffer: Option<UnicodeBuffer>,
}

impl Default for TextShaper {
    fn default() -> Self {
        Self::new()
    }
}

impl TextShaper {
    /// Create a new [`TextShaper`] with default cache capacities and byte budgets.
    pub fn new() -> Self {
        Self::with_cache_capacities(DEFAULT_LINE_CACHE_CAPACITY, DEFAULT_CHUNK_CACHE_CAPACITY)
    }

    /// Create a new [`TextShaper`] with explicit whole-line and word-chunk entry capacities
    /// (with default 8 MiB byte budgets per cache).
    pub fn with_cache_capacities(line_cache_capacity: usize, chunk_cache_capacity: usize) -> Self {
        Self {
            cached_routing_epoch: 0,
            font_states: HashMap::new(),
            line_cache: LruByteCache::with_limits(
                line_cache_capacity,
                DEFAULT_LINE_CACHE_MAX_BYTES,
            ),
            chunk_cache: LruByteCache::with_limits(
                chunk_cache_capacity,
                DEFAULT_CHUNK_CACHE_MAX_BYTES,
            ),
            stats: ShapingCacheStats::default(),
            reusable_buffer: Some(UnicodeBuffer::new()),
        }
    }

    /// Return current cache hit/miss, entry-count, and estimated heap byte occupancy statistics.
    pub fn cache_stats(&self) -> ShapingCacheStats {
        ShapingCacheStats {
            cached_line_entries: self.line_cache.len(),
            cached_chunk_entries: self.chunk_cache.len(),
            cached_line_bytes: self.line_cache.total_bytes(),
            cached_chunk_bytes: self.chunk_cache.total_bytes(),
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

        let should_cache_whole_line = text.len() <= MAX_CACHED_LINE_TEXT_BYTES;
        if should_cache_whole_line {
            let lookup_key = LineCacheKeyRef {
                family_key,
                base_direction: options.base_direction,
                open_type_features: &options.open_type_features,
                text,
            };
            if let Some(cached) = self.line_cache.get(&lookup_key as &dyn LineKeyLookup) {
                self.stats.line_cache_hits += 1;
                return Arc::clone(cached);
            }
        }
        self.stats.line_cache_misses += 1;

        // Long pure-LTR lines (up to `MAX_CACHED_LINE_TEXT_BYTES`) reuse cached script-uniform
        // word chunks when every candidate font's space glyph has zero GSUB/GPOS/kern/AAT
        // interactions. Giant lines (> 4 KiB) shape in a single unsplit O(N) HarfBuzz pass so a
        // pasted multi-kilobyte log line never thrashes the word-chunk cache.
        let shaped = if should_cache_whole_line && text.len() > SHORT_LINE_CACHE_THRESHOLD_BYTES {
            self.try_shape_long_line_via_chunks(font_source, family_key, text, options)
                .unwrap_or_else(|| self.shape_line_uncached(font_source, family_key, text, options))
        } else {
            self.shape_line_uncached(font_source, family_key, text, options)
        };

        let arc_line = Arc::new(shaped);
        if should_cache_whole_line {
            let owned_key = LineCacheKey {
                family_key,
                base_direction: options.base_direction,
                open_type_features: options.open_type_features.clone(),
                text: text.to_owned(),
            };
            let entry_bytes = estimate_line_entry_bytes(&owned_key, &arc_line);
            self.line_cache
                .insert(owned_key, Arc::clone(&arc_line), entry_bytes);
        }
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
        self.shape_line_internal(
            font_source,
            &mut fallback_chain,
            text,
            options,
            LineBoundaryContext::FULL_LINE,
        )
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

        let should_cache_whole_line = text.len() <= MAX_CACHED_LINE_TEXT_BYTES;
        if should_cache_whole_line {
            let lookup_key = LineCacheKeyRef {
                family_key,
                base_direction: options.base_direction,
                open_type_features: &options.open_type_features,
                text,
            };
            if let Some(cached) = self.line_cache.get(&lookup_key as &dyn LineKeyLookup) {
                self.stats.line_cache_hits += 1;
                return Arc::clone(cached);
            }
        }
        self.stats.line_cache_misses += 1;

        let mut fallback_chain = Vec::new();
        font_source.fallback_chain(family_key, &mut fallback_chain);

        // Pre-probe dynamic OS fallback for printable characters uncovered by the current chain,
        // skipping color-emoji clusters already routed to the emoji source so emoji never trigger
        // unnecessary OS font probes.
        let mut discovered_any = false;
        let mut probed_chars = Vec::new();
        for cluster in text_grapheme_clusters(text) {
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

        let shaped = self.shape_line_internal(
            font_source,
            &mut fallback_chain,
            text,
            options,
            LineBoundaryContext::FULL_LINE,
        );
        let arc_line = Arc::new(shaped);
        if should_cache_whole_line {
            let owned_key = LineCacheKey {
                family_key,
                base_direction: options.base_direction,
                open_type_features: options.open_type_features.clone(),
                text: text.to_owned(),
            };
            let entry_bytes = estimate_line_entry_bytes(&owned_key, &arc_line);
            self.line_cache
                .insert(owned_key, Arc::clone(&arc_line), entry_bytes);
        }
        arc_line
    }

    /// Compute the visual caret X coordinate (in em units) for `byte_offset` inside `text`
    /// using default [`CaretAffinity::Leading`].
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

    /// Compute the visual caret X coordinate (in em units) for `byte_offset` inside `text`
    /// with explicit [`CaretAffinity`] (`Leading` or `Trailing` at BiDi run boundaries).
    pub fn caret_x_em_with_affinity(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        byte_offset: usize,
        affinity: CaretAffinity,
        options: &ShapingOptions,
    ) -> f32 {
        let shaped = self.shape_line(font_source, family_key, text, options);
        shaped.caret_x_em_with_affinity(text, byte_offset, affinity)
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

    /// Hit-test a visual X coordinate (in em units) back to a [`CaretHit`] (byte offset +
    /// [`CaretAffinity`]) so round-tripping through [`Self::caret_x_em_with_affinity`] preserves
    /// the exact visual edge at BiDi boundaries.
    pub fn hit_caret_at_x_em(
        &mut self,
        font_source: &impl ShaperFontSource,
        family_key: ShapingFamilyKey,
        text: &str,
        target_x_em: f32,
        options: &ShapingOptions,
    ) -> CaretHit {
        let shaped = self.shape_line(font_source, family_key, text, options);
        shaped.hit_caret_at_x_em(text, target_x_em)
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

    /// Attempt to assemble a long pure-LTR line from cached script-uniform, space-delimited chunks
    /// while preserving bit-for-bit equality with uncached whole-line shaping.
    ///
    /// Itemizes the full LTR line into UAX #24 script runs FIRST (so leading script-neutral
    /// punctuation never re-adopts the following script on a chunk boundary) and bails early if
    /// any color-emoji cluster is present.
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

        // Itemize the full LTR run into script-uniform spans up-front so every chunk receives the
        // exact same `harfrust::Script` as uncached whole-line shaping, and bail immediately if
        // any color-emoji cluster is present (avoiding wasted chunk work).
        let run_items = itemize_visual_run(text, 0..text.len(), false, font_source);
        struct PlannedChunk {
            byte_range: Range<usize>,
            script: harfrust::Script,
            split_within_script_run: bool,
        }
        let mut planned_chunks: Vec<PlannedChunk> = Vec::new();
        for item in run_items {
            match item {
                RunItem::Emoji { .. } => return None,
                RunItem::Text { byte_range, script } => {
                    let sub_ranges = split_safe_space_chunks(&text[byte_range.clone()]);
                    for (sub_index, relative_range) in sub_ranges.into_iter().enumerate() {
                        planned_chunks.push(PlannedChunk {
                            byte_range: (byte_range.start + relative_range.start)
                                ..(byte_range.start + relative_range.end),
                            script,
                            split_within_script_run: sub_index > 0,
                        });
                    }
                }
            }
        }

        if planned_chunks.len() < 2 {
            return None;
        }

        let (ascender_em, descender_em, line_height_em) =
            primary_line_metrics_em(font_source, &fallback_chain);
        let harfbuzz_features: Vec<Feature> = options
            .open_type_features
            .iter()
            .map(|feature| Feature::new(Tag::new(&feature.tag), feature.value, ..))
            .collect();

        let mut assembled_glyphs: Vec<ShapedGlyph> = Vec::with_capacity(text.len());
        let mut pen = PenAccumulator::new();
        let original_chain_len = fallback_chain.len();

        for planned in &planned_chunks {
            let chunk_slice = &text[planned.byte_range.clone()];
            let boundary_context = LineBoundaryContext {
                is_line_start: planned.byte_range.start == 0,
                is_line_end: planned.byte_range.end == text.len(),
            };
            let lookup_key = ChunkCacheKeyRef {
                family_key,
                open_type_features: &options.open_type_features,
                script: planned.script,
                is_line_start: boundary_context.is_line_start,
                is_line_end: boundary_context.is_line_end,
                chunk_text: chunk_slice,
            };

            let cached_chunk: &CachedChunk = if self
                .chunk_cache
                .get(&lookup_key as &dyn ChunkKeyLookup)
                .is_some()
            {
                self.stats.chunk_cache_hits += 1;
                self.chunk_cache
                    .get(&lookup_key as &dyn ChunkKeyLookup)
                    .expect("chunk cache hit must still be present")
            } else {
                self.stats.chunk_cache_misses += 1;
                fallback_chain.truncate(original_chain_len);
                let built = self.shape_single_script_chunk(
                    font_source,
                    &mut fallback_chain,
                    chunk_slice,
                    planned.script,
                    &harfbuzz_features,
                    boundary_context,
                );
                let owned_key = ChunkCacheKey {
                    family_key,
                    open_type_features: options.open_type_features.clone(),
                    script: planned.script,
                    is_line_start: boundary_context.is_line_start,
                    is_line_end: boundary_context.is_line_end,
                    chunk_text: chunk_slice.to_owned(),
                };
                let entry_bytes = estimate_chunk_entry_bytes(&owned_key, &built);
                self.chunk_cache.insert(owned_key, built, entry_bytes);
                self.chunk_cache.get(&lookup_key as &dyn ChunkKeyLookup)?
            };

            // If HarfBuzz flagged the start of a chunk split inside a script run as
            // unsafe-to-break, abort chunk splicing and fall back to whole-line shaping so
            // bit-equality is never violated.
            if planned.split_within_script_run && cached_chunk.starts_unsafe_to_break {
                return None;
            }

            // Rebase every glyph in the chunk strictly via exact integer font-unit accumulation;
            // bail to whole-line shaping for any mixed-`units_per_em` or synthetically-repositioned
            // chunk so zero ULP drift can occur.
            let chunk_byte_offset = planned.byte_range.start;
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

    /// Shape a single pure-LTR, script-uniform chunk directly with its pre-resolved `script`
    /// (bypassing re-itemization so leading script-neutral characters keep their whole-line
    /// script assignment bit-for-bit).
    fn shape_single_script_chunk(
        &mut self,
        font_source: &impl ShaperFontSource,
        fallback_chain: &mut Vec<usize>,
        chunk_text: &str,
        script: harfrust::Script,
        harfbuzz_features: &[Feature],
        boundary_context: LineBoundaryContext,
    ) -> CachedChunk {
        if chunk_text.is_empty() {
            return CachedChunk {
                glyphs: Vec::new(),
                total_advance_font_units: 0,
                homogeneous_units_per_em: fallback_chain
                    .first()
                    .and_then(|&font_index| font_source.font_face(font_index))
                    .map(|record| record.units_per_em.max(1)),
                starts_unsafe_to_break: false,
            };
        }

        let mut pen = PenAccumulator::new();
        let mut all_emitted: Vec<EmittedGlyphRecord> = Vec::with_capacity(chunk_text.len());
        self.shape_text_run_with_fallback(
            font_source,
            fallback_chain,
            0,
            chunk_text,
            0..chunk_text.len(),
            script,
            false,
            harfbuzz_features,
            boundary_context,
            &mut pen,
            &mut all_emitted,
        );

        self.apply_mark_stacking_pass(chunk_text, font_source, &mut all_emitted);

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
            .into_iter()
            .map(|record| CachedChunkGlyph {
                glyph: record.draft.glyph,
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
    }

    fn shape_line_internal(
        &mut self,
        font_source: &impl ShaperFontSource,
        fallback_chain: &mut Vec<usize>,
        text: &str,
        options: &ShapingOptions,
        boundary_context: LineBoundaryContext,
    ) -> ShapedLine {
        let (ascender_em, descender_em, line_height_em) =
            primary_line_metrics_em(font_source, fallback_chain);

        if text.is_empty() {
            return ShapedLine {
                glyphs: Vec::new(),
                total_advance_em: 0.0,
                ascender_em,
                descender_em,
                line_height_em,
                has_rtl: matches!(options.base_direction, BaseDirection::RightToLeft),
            };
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
        let glyphs = all_emitted
            .into_iter()
            .map(|record| record.draft.glyph)
            .collect();

        ShapedLine {
            glyphs,
            total_advance_em,
            ascender_em,
            descender_em,
            line_height_em,
            has_rtl: bidi_analysis.has_rtl,
        }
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
        let visual_clusters = extract_visual_clusters(infos, byte_range.clone());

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
            let batch_cluster_start = cluster_index;
            let mut batch_byte_start = cluster.byte_range.start;
            let mut batch_byte_end = cluster.byte_range.end;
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
                cluster_index += 1;
            }
            let batch_cluster_end = cluster_index;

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
                // No fallback font left: check `has_emoji_cluster` per individual grapheme cluster
                // (never on concatenated missing batches such as `"❤❤"`) so adjacent text-default
                // emoji still route cleanly to the emoji source while respecting VS15 (`U+FE0E`).
                for sub_cluster in &visual_clusters[batch_cluster_start..batch_cluster_end] {
                    let sub_slice = &full_line[sub_cluster.byte_range.clone()];
                    if !sub_slice.contains('\u{FE0E}') && font_source.has_emoji_cluster(sub_slice) {
                        let advance_em = font_source
                            .emoji_advance_em(sub_slice)
                            .filter(|&value| value.is_finite() && value >= 0.0)
                            .unwrap_or(DEFAULT_EMOJI_ADVANCE_EM);
                        let pen_x_em = pen.current_pen_x_em_f64() as f32;
                        pen.advance_em_f64(f64::from(advance_em));
                        out_records.push(EmittedGlyphRecord {
                            draft: DraftClusterGlyph {
                                glyph: ShapedGlyph {
                                    kind: ShapedGlyphKind::Emoji {
                                        cluster_text: sub_slice.to_owned(),
                                    },
                                    cluster_byte_start: sub_cluster.byte_range.start,
                                    cluster_byte_end: sub_cluster.byte_range.end,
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
                            &infos[sub_cluster.glyph_start..sub_cluster.glyph_end],
                            &positions[sub_cluster.glyph_start..sub_cluster.glyph_end],
                            font_index,
                            units_per_em,
                            font_has_gpos_mark,
                            sub_cluster.byte_range.clone(),
                            is_rtl,
                            pen,
                            out_records,
                        );
                    }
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

/// Returns `true` if `scalar` can extend, modify, or cluster-merge with a preceding ASCII space
/// in HarfBuzz `MonotoneGraphemes` shaping (blocking chunk splitting right before `scalar`).
fn is_space_split_blocking_scalar(scalar: char) -> bool {
    let codepoint = scalar as u32;
    if matches!(
        codepoint,
        0x200C
            | 0x200D
            | 0xFE00..=0xFE0F
            | 0xFF9E
            | 0xFF9F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    ) {
        return true;
    }
    if canonical_combining_class_value(scalar) > 0 {
        return true;
    }
    let category = CodePointMapData::<GeneralCategory>::new().get(scalar);
    matches!(
        category,
        GeneralCategory::NonspacingMark
            | GeneralCategory::EnclosingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::Format
    )
}

/// Split `text` into space-terminated chunks at true UAX #29 grapheme cluster boundaries ending in
/// a standalone ASCII space `" "`, refusing splits before any combining mark, spacing mark,
/// halfwidth voiced mark (`U+FF9E`/`U+FF9F`), emoji modifier (`U+1F3FB..=U+1F3FF`), tag character,
/// joiner, format control, or variation selector.
fn split_safe_space_chunks(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut chunk_start = 0usize;
    let mut cluster_start = 0usize;
    let mut has_non_space_before = false;

    for cluster in text_grapheme_clusters(text) {
        let cluster_end = cluster_start + cluster.len();
        if cluster == " " {
            if has_non_space_before && cluster_end < text.len() {
                let next_blocks_split = text[cluster_end..]
                    .chars()
                    .next()
                    .is_some_and(is_space_split_blocking_scalar);
                if !next_blocks_split {
                    ranges.push(chunk_start..cluster_end);
                    chunk_start = cluster_end;
                    has_non_space_before = false;
                }
            }
        } else {
            has_non_space_before = true;
        }
        cluster_start = cluster_end;
    }

    if chunk_start < text.len() {
        ranges.push(chunk_start..text.len());
    }
    ranges
}
