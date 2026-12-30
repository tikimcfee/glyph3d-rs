//! Decoupled font-source trait contract (`ShaperFontSource` / `FontFaceRecord`) and standalone
//! in-crate [`LoadedFontSet`] loader for tests and tooling.

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use skrifa::instance::{LocationRef, Size};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, MetadataProvider};

use crate::ShapingFamilyKey;

static NEXT_LOADED_FONT_SET_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Vertical font-face metrics in font units (`+Y` up from baseline).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FontFaceExtents {
    /// Ascender above baseline in font units (positive).
    pub ascender_font_units: f32,
    /// Descender relative to baseline in font units (typically negative).
    pub descender_font_units: f32,
    /// Recommended extra line gap in font units.
    pub line_gap_font_units: f32,
}

impl FontFaceExtents {
    /// Read vertical metrics from a parsed `skrifa::FontRef` (honoring `OS/2.USE_TYPO_METRICS`
    /// with fallback to `hhea`, matching FreeType/HarfBuzz).
    pub fn from_skrifa_face(face: &FontRef<'_>) -> Self {
        let metrics = face.metrics(Size::unscaled(), LocationRef::default());
        Self {
            ascender_font_units: metrics.ascent,
            descender_font_units: metrics.descent,
            line_gap_font_units: metrics.leading,
        }
    }

    /// Recommended total line height in font units (`ascender - descender + line_gap`).
    #[inline]
    pub fn line_height_font_units(self) -> f32 {
        (self.ascender_font_units - self.descender_font_units + self.line_gap_font_units).max(0.0)
    }
}

/// One user-space OpenType variable-font axis setting (for example `*b"wght"`, `700.0`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontVariationSetting {
    /// Four-byte OpenType axis tag (for example `*b"wght"`, `*b"wdth"`, `*b"slnt"`).
    pub axis_tag: [u8; 4],
    /// User-space axis coordinate value.
    pub axis_value: f32,
}

impl FontVariationSetting {
    /// Construct a new user-space variation setting.
    pub const fn new(axis_tag: [u8; 4], axis_value: f32) -> Self {
        Self {
            axis_tag,
            axis_value,
        }
    }
}

/// Variable-font coordinates provided by a [`ShaperFontSource`] for one font face.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum VariationCoordinates<'a> {
    /// Static font or variable font at its default axis coordinates.
    #[default]
    Default,
    /// Pre-validated normalized `F2Dot14` coordinates in `fvar` axis order
    /// (zero-copy bridge from `skrifa::instance::Location::coords()`).
    Normalized(&'a [harfrust::NormalizedCoord]),
    /// User-space variation axis settings converted through `fvar`/`avar` on shaper creation.
    UserSpace(&'a [FontVariationSetting]),
}

/// Read-only view of one loaded font face exposed to [`crate::TextShaper`].
#[derive(Clone, Copy, Debug)]
pub struct FontFaceRecord<'a> {
    /// Raw TrueType/OpenType/TTC font file bytes.
    pub font_bytes: &'a [u8],
    /// Face index inside a `.ttc`/`.otc` collection (`0` for standalone files).
    pub face_index: u32,
    /// Active variable-font coordinates for this face.
    pub variation_coordinates: VariationCoordinates<'a>,
    /// Units per em from the `head` table (for example `1000`, `2000`, `2048`).
    pub units_per_em: u16,
    /// Vertical font extents in font units (`+Y` up from baseline).
    pub extents: FontFaceExtents,
}

/// Read-only font source contract consumed by [`crate::TextShaper`].
///
/// Designed so `glyph_font::FontAtlas` implements this trait cleanly with zero copies while
/// keeping `glyph-shaper` decoupled from GPU atlases and UI crates.
pub trait ShaperFontSource {
    /// Monotonic routing token invalidating external shaping caches whenever the font chain,
    /// variation settings, or emoji source changes.
    fn routing_epoch(&self) -> u64;

    /// Borrow the face record for `font_index`, or `None` if out of range or unavailable.
    fn font_face(&self, font_index: usize) -> Option<FontFaceRecord<'_>>;

    /// Append the ordered fallback chain of font indices for `family_key` into `out_font_indices`.
    ///
    /// Index `0` is the primary face for `family_key`, followed by progressively broader fallbacks.
    fn fallback_chain(&self, family_key: ShapingFamilyKey, out_font_indices: &mut Vec<usize>);

    /// Return `true` when an attached color-emoji source has a bitmap/color glyph for
    /// `cluster_text` (a single emoji scalar or multi-scalar ZWJ/flag/skin-tone/keycap sequence).
    fn has_emoji_cluster(&self, cluster_text: &str) -> bool;

    /// Optional horizontal advance in em units for a routed color-emoji cluster.
    ///
    /// Returns `None` to use the shaper's default square em advance (`1.0`).
    fn emoji_advance_em(&self, _cluster_text: &str) -> Option<f32> {
        None
    }

    /// Optional interior-mutable hook for lazy OS script fallback discovery when all fonts in
    /// [`Self::fallback_chain`] miss `codepoint`.
    ///
    /// Implementations that require `&mut self` (such as `FontAtlas::try_discover_os_fallback`)
    /// can leave this returning `None` and implement [`DynamicFontSource`] instead.
    fn discover_os_fallback(&self, _codepoint: char) -> Option<usize> {
        None
    }
}

/// Extension of [`ShaperFontSource`] for mutable font stores that can lazily discover and load
/// new OS script fallback fonts on `.notdef` misses.
pub trait DynamicFontSource: ShaperFontSource {
    /// Probe the host OS for a font covering `codepoint`, load it, append it to fallback routes,
    /// and return its new `font_index` if found.
    fn discover_fallback_for_codepoint(&mut self, codepoint: char) -> Option<usize>;
}

/// Error returned when adding a font file or byte buffer to [`LoadedFontSet`].
#[derive(Debug)]
pub enum FontLoadError {
    /// Failed to read a font file from disk.
    Io {
        path: String,
        source: std::io::Error,
    },
    /// Failed to parse the font header with `skrifa`.
    Parse {
        label: String,
        error: skrifa::raw::ReadError,
    },
}

impl fmt::Display for FontLoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "failed to read font '{path}': {source}")
            }
            Self::Parse { label, error } => {
                write!(formatter, "failed to parse font '{label}': {error}")
            }
        }
    }
}

impl std::error::Error for FontLoadError {}

struct StoredFontFace {
    bytes: Arc<[u8]>,
    face_index: u32,
    variations: Vec<FontVariationSetting>,
    units_per_em: u16,
    extents: FontFaceExtents,
}

type EmojiMatcher = Arc<dyn Fn(&str) -> bool + Send + Sync>;
type DynamicFallbackHook = Box<dyn FnMut(char, &mut LoadedFontSet) -> Option<usize> + Send>;

/// Standalone in-crate [`ShaperFontSource`] implementation for tests, benchmarks, and tools.
///
/// Loads TrueType/OpenType/TTC font files or byte buffers directly with optional variable-font
/// settings, family chains, emoji-cluster routing predicates, and lazy fallback hooks.
pub struct LoadedFontSet {
    faces: Vec<StoredFontFace>,
    families: Vec<Vec<usize>>,
    emoji_matcher: Option<EmojiMatcher>,
    emoji_advance_em: Option<f32>,
    routing_epoch: u64,
    fallback_hook: Option<DynamicFallbackHook>,
}

impl fmt::Debug for LoadedFontSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoadedFontSet")
            .field("face_count", &self.faces.len())
            .field("family_count", &self.families.len())
            .field("has_emoji_matcher", &self.emoji_matcher.is_some())
            .field("routing_epoch", &self.routing_epoch)
            .finish()
    }
}

impl Default for LoadedFontSet {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadedFontSet {
    /// Create an empty font set with a fresh routing epoch.
    pub fn new() -> Self {
        Self {
            faces: Vec::new(),
            families: Vec::new(),
            emoji_matcher: None,
            emoji_advance_em: None,
            routing_epoch: NEXT_LOADED_FONT_SET_EPOCH.fetch_add(1, Ordering::Relaxed),
            fallback_hook: None,
        }
    }

    /// Add a font from raw bytes and return its `font_index`.
    ///
    /// If no explicit families have been registered via [`Self::register_family`], family `0`
    /// automatically uses all added faces in insertion order.
    pub fn add_font_bytes(
        &mut self,
        label: &str,
        bytes: impl Into<Arc<[u8]>>,
        face_index: u32,
        variations: Vec<FontVariationSetting>,
    ) -> Result<usize, FontLoadError> {
        let bytes: Arc<[u8]> = bytes.into();
        let parsed =
            FontRef::from_index(&bytes, face_index).map_err(|error| FontLoadError::Parse {
                label: label.to_owned(),
                error,
            })?;
        let units_per_em = parsed
            .head()
            .map(|head| head.units_per_em())
            .unwrap_or(1000)
            .max(1);
        let extents = FontFaceExtents::from_skrifa_face(&parsed);
        let font_index = self.faces.len();
        self.faces.push(StoredFontFace {
            bytes,
            face_index,
            variations,
            units_per_em,
            extents,
        });
        self.bump_routing_epoch();
        Ok(font_index)
    }

    /// Read a font file from disk and add face `face_index` with optional variation settings.
    pub fn add_font_file(
        &mut self,
        path: impl AsRef<Path>,
        face_index: u32,
        variations: Vec<FontVariationSetting>,
    ) -> Result<usize, FontLoadError> {
        let path_ref = path.as_ref();
        let raw_bytes = std::fs::read(path_ref).map_err(|source| FontLoadError::Io {
            path: path_ref.display().to_string(),
            source,
        })?;
        self.add_font_bytes(
            &path_ref.display().to_string(),
            raw_bytes,
            face_index,
            variations,
        )
    }

    /// Register an explicit fallback chain for a family index and return that family index.
    pub fn register_family(&mut self, fallback_chain: Vec<usize>) -> u32 {
        let family_index = self.families.len() as u32;
        self.families.push(fallback_chain);
        self.bump_routing_epoch();
        family_index
    }

    /// Append a newly loaded font index to every explicitly registered family's fallback chain.
    pub fn append_fallback_to_all_families(&mut self, font_index: usize) {
        for chain in &mut self.families {
            if !chain.contains(&font_index) {
                chain.push(font_index);
            }
        }
        self.bump_routing_epoch();
    }

    /// Configure a color-emoji cluster matcher predicate and optional custom emoji advance.
    pub fn set_emoji_matcher(
        &mut self,
        matcher: impl Fn(&str) -> bool + Send + Sync + 'static,
        emoji_advance_em: Option<f32>,
    ) {
        self.emoji_matcher = Some(Arc::new(matcher));
        self.emoji_advance_em = emoji_advance_em;
        self.bump_routing_epoch();
    }

    /// Remove any configured emoji matcher.
    pub fn clear_emoji_matcher(&mut self) {
        self.emoji_matcher = None;
        self.emoji_advance_em = None;
        self.bump_routing_epoch();
    }

    /// Install a dynamic OS-fallback discovery callback invoked via [`DynamicFontSource`].
    pub fn set_dynamic_fallback_hook(
        &mut self,
        hook: impl FnMut(char, &mut LoadedFontSet) -> Option<usize> + Send + 'static,
    ) {
        self.fallback_hook = Some(Box::new(hook));
    }

    /// Advance the routing epoch manually (useful for verifying cache invalidation in tests).
    pub fn bump_routing_epoch(&mut self) {
        self.routing_epoch = NEXT_LOADED_FONT_SET_EPOCH.fetch_add(1, Ordering::Relaxed);
    }

    /// Total number of loaded font faces.
    #[inline]
    pub fn face_count(&self) -> usize {
        self.faces.len()
    }
}

impl ShaperFontSource for LoadedFontSet {
    #[inline]
    fn routing_epoch(&self) -> u64 {
        self.routing_epoch
    }

    fn font_face(&self, font_index: usize) -> Option<FontFaceRecord<'_>> {
        let stored = self.faces.get(font_index)?;
        let variation_coordinates = if stored.variations.is_empty() {
            VariationCoordinates::Default
        } else {
            VariationCoordinates::UserSpace(&stored.variations)
        };
        Some(FontFaceRecord {
            font_bytes: &stored.bytes,
            face_index: stored.face_index,
            variation_coordinates,
            units_per_em: stored.units_per_em,
            extents: stored.extents,
        })
    }

    fn fallback_chain(&self, family_key: ShapingFamilyKey, out_font_indices: &mut Vec<usize>) {
        out_font_indices.clear();
        if let Some(chain) = self.families.get(family_key.family_index as usize) {
            out_font_indices.extend_from_slice(chain);
        } else {
            out_font_indices.extend(0..self.faces.len());
        }
    }

    fn has_emoji_cluster(&self, cluster_text: &str) -> bool {
        self.emoji_matcher
            .as_ref()
            .is_some_and(|matcher| matcher(cluster_text))
    }

    fn emoji_advance_em(&self, _cluster_text: &str) -> Option<f32> {
        self.emoji_advance_em
    }
}

impl DynamicFontSource for LoadedFontSet {
    fn discover_fallback_for_codepoint(&mut self, codepoint: char) -> Option<usize> {
        let mut hook = self.fallback_hook.take()?;
        let discovered = hook(codepoint, self);
        self.fallback_hook = Some(hook);
        if let Some(font_index) = discovered {
            self.append_fallback_to_all_families(font_index);
        }
        discovered
    }
}
