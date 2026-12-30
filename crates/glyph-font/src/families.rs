//! Font chain configuration and the default font families shipped in `assets/fonts/`,
//! matching `packages/glyph3d-core/src/fonts/families.js`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::atlas::{FamilyId, FontAtlas, FontError, MissingGlyphPolicy};
use crate::constants::{CURVE_INITIAL_ROWS, MAP_INITIAL_ROWS};
use crate::emoji::EmojiSource;
use crate::system::{normalize_family_key, resolve_family_spec, resolve_ui_sans_family_spec};

/// File whose presence marks a directory as holding the bundled wall/Stage fonts.
const BUNDLED_FONT_MARKER: &str = "Cousine-Regular.ttf";

/// Bundled Noto Sans Variable upright font filename in `assets/fonts/`.
const NOTO_SANS_VARIABLE_FILE: &str = "NotoSans-Variable.ttf";

/// Bundled Noto Sans Variable italic font filename in `assets/fonts/`.
const NOTO_SANS_ITALIC_VARIABLE_FILE: &str = "NotoSans-Italic-Variable.ttf";

/// System monospace families tried in order when bundled fonts are unavailable.
pub const DEFAULT_SYSTEM_MONOSPACE_FAMILIES: &[&str] = &[
    "Monaspace Neon",
    "DejaVu Sans Mono",
    "Menlo",
    "SF Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Cousine",
];

/// System proportional sans-serif families tried in order when bundled Noto Sans Variable
/// is unavailable or when resolving an unconfigured OS UI sans fallback.
pub const DEFAULT_SYSTEM_SANS_FAMILIES: &[&str] = &[
    "SF Pro Text",
    "SF Pro",
    "SF NS",
    "Noto Sans",
    "Inter",
    "DejaVu Sans",
    "Liberation Sans",
    "Helvetica Neue",
    "Arial",
];

/// Default family identifier (index 0 of [`default_font_chain`]).
pub const DEFAULT_FONT_FAMILY: &str = "cousine";

/// Monaspace Neon family identifier.
pub const MONASPACE_NEON_FAMILY: &str = "monaspace-neon";

/// Monaspace Argon family identifier.
pub const MONASPACE_ARGON_FAMILY: &str = "monaspace-argon";

/// Bundled proportional UI sans-serif family identifier (`NotoSans-Variable.ttf`).
pub const NOTO_SANS_FAMILY: &str = "noto-sans";

/// One variable-font axis coordinate (`tag` is a 4-byte OpenType axis tag like `*b"wght"`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Variation {
    pub tag: [u8; 4],
    pub value: f32,
}

impl Variation {
    /// Construct a variation setting from a 4-byte OpenType axis tag and value.
    pub const fn new(tag: [u8; 4], value: f32) -> Self {
        Self { tag, value }
    }
}

/// Where a font file's bytes come from.
#[derive(Clone, Debug)]
pub enum FontSource {
    /// Load bytes from a path on disk.
    Path(PathBuf),
    /// Use already-loaded font bytes.
    Bytes(Arc<[u8]>),
}

impl FontSource {
    /// Construct a `FontSource::Path`.
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self::Path(path.into())
    }

    /// Construct a `FontSource::Bytes`.
    pub fn bytes(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self::Bytes(bytes.into())
    }
}

/// Specification for a bold, italic, or bold-italic face of a font.
///
/// Either provides its own `source` file/bytes, or sets `source: None` with `variations`
/// to create a variable-font instance sharing its upright font's file bytes and cmap.
#[derive(Clone, Debug)]
pub struct FaceSpec {
    pub source: Option<FontSource>,
    /// Face index inside a TrueType/OpenType collection (`.ttc`/`.otc`); `0` for standalone files.
    pub face_index: u32,
    pub variations: Vec<Variation>,
}

impl FaceSpec {
    /// A face backed by its own static font file.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::file_face(path, 0)
    }

    /// A face backed by face `face_index` of a font file or `.ttc`/`.otc` collection.
    pub fn file_face(path: impl Into<PathBuf>, face_index: u32) -> Self {
        Self {
            source: Some(FontSource::path(path)),
            face_index,
            variations: Vec::new(),
        }
    }

    /// A face backed by in-memory bytes.
    pub fn bytes(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self {
            source: Some(FontSource::bytes(bytes)),
            face_index: 0,
            variations: Vec::new(),
        }
    }

    /// A variable-font instance sharing its upright font's bytes.
    pub fn instance(variations: impl Into<Vec<Variation>>) -> Self {
        Self {
            source: None,
            face_index: 0,
            variations: variations.into(),
        }
    }

    /// Attach variable-font axis settings to a file/bytes-backed face (e.g. a separate italic variable file).
    pub fn with_variations(mut self, variations: impl Into<Vec<Variation>>) -> Self {
        self.variations = variations.into();
        self
    }
}

/// Specification for a listed font in the chain.
///
/// A font with `family: Some(id)` is that family's primary font (routed for that family alone,
/// ahead of the fallbacks). A font with `family: None` is a fallback font shared by every family.
#[derive(Clone, Debug)]
pub struct FontSpec {
    pub name: String,
    pub family: Option<String>,
    pub source: FontSource,
    /// Face index inside a TrueType/OpenType collection (`.ttc`/`.otc`); `0` for standalone files.
    pub face_index: u32,
    pub variations: Vec<Variation>,
    /// Whether this font's cell includes its `hhea.line_gap` (half above, half below).
    pub include_line_gap: bool,
    /// Vertical line-height multiplier (`1.0` = natural cell height; >1.0 adds symmetric leading).
    pub line_height_scale: f64,
    /// When `true`, defer reading and parsing this font (and its faces) until a glyph lookup
    /// or family metric query actually reaches it.
    pub lazy: bool,
    pub bold: Option<FaceSpec>,
    pub italic: Option<FaceSpec>,
    pub bold_italic: Option<FaceSpec>,
}

impl FontSpec {
    /// Create a plain upright font specification (either a fallback or a family primary).
    pub fn new(name: impl Into<String>, source: FontSource) -> Self {
        Self {
            name: name.into(),
            family: None,
            source,
            face_index: 0,
            variations: Vec::new(),
            include_line_gap: false,
            line_height_scale: 1.0,
            lazy: false,
            bold: None,
            italic: None,
            bold_italic: None,
        }
    }

    /// Defer reading and parsing this font until a lookup actually reaches it.
    pub fn with_lazy(mut self, lazy: bool) -> Self {
        self.lazy = lazy;
        self
    }

    /// Select face index inside a `.ttc`/`.otc` collection.
    pub fn with_face_index(mut self, face_index: u32) -> Self {
        self.face_index = face_index;
        self
    }

    /// Set the vertical line-height multiplier (`1.0` = default).
    pub fn with_line_height_scale(mut self, scale: f64) -> Self {
        self.line_height_scale = scale;
        self
    }

    /// Mark this font as the primary of `family`.
    pub fn with_family(mut self, family: impl Into<String>) -> Self {
        self.family = Some(family.into());
        self
    }

    /// Set variable-font axis values for this font's upright face.
    pub fn with_variations(mut self, variations: impl Into<Vec<Variation>>) -> Self {
        self.variations = variations.into();
        self
    }

    /// Include `hhea.line_gap` in the cell's vertical em (half above, half below).
    pub fn with_line_gap(mut self, include: bool) -> Self {
        self.include_line_gap = include;
        self
    }

    /// Attach bold, italic, and bold-italic face specs.
    pub fn with_faces(
        mut self,
        bold: Option<FaceSpec>,
        italic: Option<FaceSpec>,
        bold_italic: Option<FaceSpec>,
    ) -> Self {
        self.bold = bold;
        self.italic = italic;
        self.bold_italic = bold_italic;
        self
    }

    /// Override the `wght` axis on variable faces of this spec (clamped to the font's `wght`
    /// range, scaling bold/bold-italic proportionally by `+300` up to the axis ceiling).
    ///
    /// No-op for static fonts that do not declare a `wght` variation axis or for non-finite input.
    pub fn apply_weight_override(&mut self, regular_wght: f32) {
        if !regular_wght.is_finite() {
            return;
        }
        let has_wght = self.variations.iter().any(|v| v.tag == *b"wght");
        if !has_wght {
            return;
        }
        let (min_w, max_w) =
            probe_wght_range(&self.source, self.face_index).unwrap_or((200.0, 800.0));
        let reg = regular_wght.clamp(min_w, max_w);
        let bold = (reg + 300.0).min(max_w);
        set_wght_variation(&mut self.variations, reg);
        if let Some(italic) = self.italic.as_mut() {
            if italic.variations.iter().any(|v| v.tag == *b"wght") {
                set_wght_variation(&mut italic.variations, reg);
            }
        }
        if let Some(b) = self.bold.as_mut() {
            if b.variations.iter().any(|v| v.tag == *b"wght") {
                set_wght_variation(&mut b.variations, bold);
            }
        }
        if let Some(bi) = self.bold_italic.as_mut() {
            if bi.variations.iter().any(|v| v.tag == *b"wght") {
                set_wght_variation(&mut bi.variations, bold);
            }
        }
    }

    /// Builder-style wrapper around [`Self::apply_weight_override`].
    pub fn with_weight_override(mut self, regular_wght: f32) -> Self {
        self.apply_weight_override(regular_wght);
        self
    }
}

fn set_wght_variation(variations: &mut Vec<Variation>, wght: f32) {
    if let Some(v) = variations.iter_mut().find(|v| v.tag == *b"wght") {
        v.value = wght;
    } else {
        variations.push(Variation::new(*b"wght", wght));
    }
}

fn probe_wght_range(source: &FontSource, face_index: u32) -> Option<(f32, f32)> {
    let owned: Vec<u8>;
    let bytes: &[u8] = match source {
        FontSource::Path(p) => {
            owned = std::fs::read(p).ok()?;
            &owned
        }
        FontSource::Bytes(b) => b,
    };
    use skrifa::MetadataProvider;
    let face = skrifa::FontRef::from_index(bytes, face_index).ok()?;
    let wght_tag = skrifa::Tag::new(b"wght");
    let range = face
        .axes()
        .iter()
        .find(|a| a.tag() == wght_tag)
        .map(|a| (a.min_value(), a.max_value()));
    range
}

/// Build a Monaspace variable-font family spec (`wght` 400/700, `slnt` 0/-11, `line_gap: false`),
/// matching `monaspace(...)` in `fonts/families.js`.
pub fn monaspace_family_spec(
    family: impl Into<String>,
    name: impl Into<String>,
    path: impl Into<PathBuf>,
) -> FontSpec {
    const REGULAR_WEIGHT: f32 = 400.0;
    const BOLD_WEIGHT: f32 = 700.0;
    const ITALIC_SLANT: f32 = -11.0;

    FontSpec::new(name, FontSource::path(path))
        .with_family(family)
        .with_variations(vec![
            Variation::new(*b"wght", REGULAR_WEIGHT),
            Variation::new(*b"slnt", 0.0),
        ])
        .with_line_gap(false)
        .with_faces(
            Some(FaceSpec::instance(vec![
                Variation::new(*b"wght", BOLD_WEIGHT),
                Variation::new(*b"slnt", 0.0),
            ])),
            Some(FaceSpec::instance(vec![
                Variation::new(*b"wght", REGULAR_WEIGHT),
                Variation::new(*b"slnt", ITALIC_SLANT),
            ])),
            Some(FaceSpec::instance(vec![
                Variation::new(*b"wght", BOLD_WEIGHT),
                Variation::new(*b"slnt", ITALIC_SLANT),
            ])),
        )
}

/// Build the bundled Noto Sans Variable proportional sans-serif family spec (`wght` 400/700,
/// `wdth` 100, `line_gap: false`) from `NotoSans-Variable.ttf` and
/// `NotoSans-Italic-Variable.ttf` in `fonts_dir`.
///
/// Both variable files expose the full OpenType `wght` axis (`100..=900`), allowing
/// [`FontSpec::apply_weight_override`] and optical weight selection (Regular 400, Medium 500,
/// SemiBold 600, Bold 700) on upright and italic faces.
pub fn noto_sans_family_spec(fonts_dir: &Path) -> FontSpec {
    const REGULAR_WEIGHT: f32 = 400.0;
    const BOLD_WEIGHT: f32 = 700.0;
    const NORMAL_WIDTH: f32 = 100.0;

    let italic_path = fonts_dir.join(NOTO_SANS_ITALIC_VARIABLE_FILE);
    FontSpec::new(
        "Noto Sans",
        FontSource::path(fonts_dir.join(NOTO_SANS_VARIABLE_FILE)),
    )
    .with_family(NOTO_SANS_FAMILY)
    .with_variations(vec![
        Variation::new(*b"wght", REGULAR_WEIGHT),
        Variation::new(*b"wdth", NORMAL_WIDTH),
    ])
    .with_line_gap(false)
    .with_faces(
        Some(FaceSpec::instance(vec![
            Variation::new(*b"wght", BOLD_WEIGHT),
            Variation::new(*b"wdth", NORMAL_WIDTH),
        ])),
        Some(FaceSpec::file(&italic_path).with_variations(vec![
            Variation::new(*b"wght", REGULAR_WEIGHT),
            Variation::new(*b"wdth", NORMAL_WIDTH),
        ])),
        Some(FaceSpec::file(&italic_path).with_variations(vec![
            Variation::new(*b"wght", BOLD_WEIGHT),
            Variation::new(*b"wdth", NORMAL_WIDTH),
        ])),
    )
}

/// Return [`noto_sans_family_spec`] when `NotoSans-Variable.ttf` exists inside `fonts_dir`,
/// clearing italic faces cleanly if `NotoSans-Italic-Variable.ttf` is absent.
pub(crate) fn bundled_noto_sans_spec_if_present(fonts_dir: &Path) -> Option<FontSpec> {
    if !fonts_dir.join(NOTO_SANS_VARIABLE_FILE).is_file() {
        return None;
    }
    let mut spec = noto_sans_family_spec(fonts_dir);
    if !fonts_dir.join(NOTO_SANS_ITALIC_VARIABLE_FILE).is_file() {
        spec.italic = None;
        spec.bold_italic = None;
    }
    Some(spec)
}

/// Build the Cousine family spec (four static TrueType files in `fonts_dir`).
pub fn cousine_family_spec(fonts_dir: &Path) -> FontSpec {
    FontSpec::new(
        "Cousine",
        FontSource::path(fonts_dir.join("Cousine-Regular.ttf")),
    )
    .with_family(DEFAULT_FONT_FAMILY)
    .with_faces(
        Some(FaceSpec::file(fonts_dir.join("Cousine-Bold.ttf"))),
        Some(FaceSpec::file(fonts_dir.join("Cousine-Italic.ttf"))),
        Some(FaceSpec::file(fonts_dir.join("Cousine-BoldItalic.ttf"))),
    )
}

/// Shared fallback fonts routed after every primary family (`MesloLGS NF Mono`, `DejaVu Sans`).
pub fn fallback_font_chain(fonts_dir: &Path) -> Vec<FontSpec> {
    vec![
        FontSpec::new(
            "MesloLGS NF Mono",
            FontSource::path(fonts_dir.join("MesloLGS-NF-Mono.ttf")),
        ),
        FontSpec::new(
            "DejaVu Sans",
            FontSource::path(fonts_dir.join("DejaVuSans.ttf")),
        ),
    ]
}

/// Match one of the bundled font families (`"cousine"`, `"monaspace-neon"`, `"monaspace-argon"`,
/// or `"noto-sans"` when `NotoSans-Variable.ttf` is present, or their spaced/title-cased names)
/// from `fonts_dir`.
pub fn bundled_family_spec(fonts_dir: &Path, name: &str) -> Option<FontSpec> {
    let key: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match key.as_str() {
        "cousine" => Some(cousine_family_spec(fonts_dir)),
        "monaspaceneon" => Some(monaspace_family_spec(
            MONASPACE_NEON_FAMILY,
            "Monaspace Neon",
            fonts_dir.join("MonaspaceNeonVar.ttf"),
        )),
        "monaspaceargon" => Some(monaspace_family_spec(
            MONASPACE_ARGON_FAMILY,
            "Monaspace Argon",
            fonts_dir.join("MonaspaceArgonVar.ttf"),
        )),
        "notosans" => bundled_noto_sans_spec_if_present(fonts_dir),
        _ => None,
    }
}

/// Build the default wall font chain from `fonts_dir` (normally `assets/fonts/`):
///
/// 1. Cousine (default family `"cousine"`, four static faces)
/// 2. MesloLGS NF Mono (fallback)
/// 3. DejaVu Sans (fallback)
/// 4. Monaspace Neon (family `"monaspace-neon"`, variable font with four instances)
/// 5. Monaspace Argon (family `"monaspace-argon"`, variable font with four instances)
///
/// Matches the ordering rule of `fonts/families.js::fontChain()`: default family first,
/// fallbacks next (so their indices are stable), then every additional family.
pub fn default_font_chain(fonts_dir: &Path) -> Vec<FontSpec> {
    let mut chain = vec![cousine_family_spec(fonts_dir)];
    chain.extend(fallback_font_chain(fonts_dir));
    chain.push(monaspace_family_spec(
        MONASPACE_NEON_FAMILY,
        "Monaspace Neon",
        fonts_dir.join("MonaspaceNeonVar.ttf"),
    ));
    chain.push(monaspace_family_spec(
        MONASPACE_ARGON_FAMILY,
        "Monaspace Argon",
        fonts_dir.join("MonaspaceArgonVar.ttf"),
    ));
    chain
}

/// Like [`default_font_chain`], but marks every fallback font and every family other than
/// `eager_family` as [`FontSpec::lazy`] so startup reads and parses only the active family.
pub fn default_font_chain_lazy(fonts_dir: &Path, eager_family: &str) -> Vec<FontSpec> {
    default_font_chain(fonts_dir)
        .into_iter()
        .map(|spec| {
            let is_eager = spec.family.as_deref() == Some(eager_family);
            spec.with_lazy(!is_eager)
        })
        .collect()
}

/// Canonical unified font-chain builder shared by Stage (`glyph-compose`) and the 3D engine
/// (`glyph-engine`).
///
/// Builds a [`FontAtlas`] with:
/// - An active primary family (bundled `monaspace-neon`, `cousine`, `monaspace-argon`, or any
///   system monospace family) with optional variable-font `wght` override.
/// - Cleanly registered sibling bundled families (lazy) so runtime active-family swaps stay
///   orthogonal to shared fallbacks and [`EmojiSource`].
/// - Shared lazy bundled symbol fallbacks (`MesloLGS NF Mono`, `DejaVu Sans`).
/// - Pluggable colour [`EmojiSource`] (`Arc<dyn EmojiSource>` or concrete type).
/// - Zero-boot on-miss OS script fallback discovery (enabled by default; 0 ms / 0 subprocesses at
///   startup).
/// - [`MissingGlyphPolicy::ReplacementChar`] by default (`U+FFFD` tofu for genuinely uncovered
///   printable codepoints, never whitespace/controls/zero-width/combining marks).
pub struct FontChainBuilder {
    fonts_dir: Option<PathBuf>,
    primary_family: String,
    weight_override: Option<f32>,
    line_height_scale: f64,
    include_bundled_siblings: bool,
    include_ui_sans: bool,
    ui_sans_family: Option<String>,
    ui_sans_weight_override: Option<f32>,
    emoji_source: Option<Arc<dyn EmojiSource>>,
    os_script_fallback: bool,
    missing_glyph_policy: MissingGlyphPolicy,
    curve_rows: u32,
    map_rows: u32,
}

impl Default for FontChainBuilder {
    fn default() -> Self {
        Self::new()
    }
}

type BuiltFontChainResult = Result<(FontAtlas, FamilyId, Option<FamilyId>), FontError>;

impl FontChainBuilder {
    /// Start a builder with canonical Stage/engine defaults:
    /// `monaspace-neon` primary, lazy siblings + symbol fallbacks, on-miss OS script fallback on,
    /// and [`MissingGlyphPolicy::ReplacementChar`].
    pub fn new() -> Self {
        Self {
            fonts_dir: None,
            primary_family: MONASPACE_NEON_FAMILY.to_owned(),
            weight_override: None,
            line_height_scale: 1.0,
            include_bundled_siblings: true,
            include_ui_sans: false,
            ui_sans_family: None,
            ui_sans_weight_override: None,
            emoji_source: None,
            os_script_fallback: true,
            missing_glyph_policy: MissingGlyphPolicy::ReplacementChar,
            curve_rows: CURVE_INITIAL_ROWS,
            map_rows: MAP_INITIAL_ROWS,
        }
    }

    /// Directory containing bundled fonts (`assets/fonts/`).
    pub fn fonts_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.fonts_dir = Some(dir.into());
        self
    }

    /// Optional bundled font directory (passes through `None` cleanly for system-only fallback).
    pub fn optional_fonts_dir(mut self, dir: Option<&Path>) -> Self {
        self.fonts_dir = dir.map(Path::to_path_buf);
        self
    }

    /// Active primary family name (`"monaspace-neon"`, `"cousine"`, `"monaspace-argon"`,
    /// or any system monospace family such as `"Menlo"` or `"DejaVu Sans Mono"`).
    pub fn primary_family(mut self, family: impl Into<String>) -> Self {
        self.primary_family = family.into();
        self
    }

    /// Optional variable-font `wght` axis override applied to the active primary family
    /// (e.g. `Some(520.0)` for Stage). Static families ignore this cleanly.
    pub fn weight_override(mut self, wght: Option<f32>) -> Self {
        self.weight_override = wght;
        self
    }

    /// Vertical line-height multiplier applied to the chain (`1.0` = natural extents).
    pub fn line_height_scale(mut self, scale: f64) -> Self {
        self.line_height_scale = scale;
        self
    }

    /// Whether to register the other bundled families lazily alongside the active primary
    /// so runtime family swaps require no atlas rebuild (default: `true`).
    pub fn include_bundled_siblings(mut self, include: bool) -> Self {
        self.include_bundled_siblings = include;
        self
    }

    /// Whether to lazily register a proportional UI sans-serif family alongside the primary
    /// monospace chain without altering any existing monospace or fallback font indices
    /// (default: `false`).
    ///
    /// When enabled with no [`Self::ui_sans_family`] override, defaults to bundled Noto Sans
    /// Variable (`assets/fonts/NotoSans-Variable.ttf`) and falls back to
    /// [`DEFAULT_SYSTEM_SANS_FAMILIES`] when bundled assets are absent.
    pub fn include_ui_sans(mut self, include: bool) -> Self {
        self.include_ui_sans = include;
        self
    }

    /// Configure a proportional UI sans-serif family (e.g. `"noto-sans"`, `"SF Pro Text"`,
    /// `"Inter"`, `"DejaVu Sans"`) and enable lazy UI sans registration in the atlas.
    ///
    /// A blank string enables UI sans using the default bundled Noto Sans Variable / OS system
    /// sans chain.
    pub fn ui_sans_family(mut self, family: impl Into<String>) -> Self {
        let family = family.into();
        let trimmed = family.trim();
        self.include_ui_sans = true;
        self.ui_sans_family = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// Configure an optional proportional UI sans-serif family override (typically from config)
    /// and enable lazy UI sans registration in the atlas.
    pub fn optional_ui_sans_family(mut self, family: Option<&str>) -> Self {
        self.include_ui_sans = true;
        self.ui_sans_family = family
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        self
    }

    /// Optional variable-font `wght` axis override applied to the registered UI sans-serif family
    /// (e.g. `Some(500.0)` for Medium). Static system sans fonts ignore this cleanly.
    pub fn ui_sans_weight_override(mut self, weight: Option<f32>) -> Self {
        self.ui_sans_weight_override = weight;
        self
    }

    /// Attach a shared colour-emoji source (`Arc<SparseEmojiSource>` coerces directly).
    pub fn emoji_source(mut self, source: Arc<dyn EmojiSource>) -> Self {
        self.emoji_source = Some(source);
        self
    }

    /// Attach a colour-emoji source by value (wraps it in an `Arc`).
    pub fn with_emoji_source(mut self, source: impl EmojiSource + 'static) -> Self {
        self.emoji_source = Some(Arc::new(source));
        self
    }

    /// Enable or disable zero-boot on-miss OS script fallback discovery (default: `true`).
    pub fn os_script_fallback(mut self, enabled: bool) -> Self {
        self.os_script_fallback = enabled;
        self
    }

    /// Set the missing-glyph policy for genuinely uncovered printable codepoints
    /// (default: [`MissingGlyphPolicy::ReplacementChar`]).
    pub fn missing_glyph_policy(mut self, policy: MissingGlyphPolicy) -> Self {
        self.missing_glyph_policy = policy;
        self
    }

    /// Override initial Slug `curves` and `glyphmap` texture row capacities.
    pub fn initial_rows(mut self, curve_rows: u32, map_rows: u32) -> Self {
        self.curve_rows = curve_rows;
        self.map_rows = map_rows;
        self
    }

    /// Build the [`FontAtlas`] and return `(atlas, active_family_id)`.
    pub fn build(self) -> Result<(FontAtlas, FamilyId), FontError> {
        let (atlas, active_family, _) = self.build_with_ui_sans()?;
        Ok((atlas, active_family))
    }

    /// Build the [`FontAtlas`] and return `(atlas, active_family_id, ui_sans_family_id)`.
    ///
    /// `ui_sans_family_id` is `None` unless [`Self::include_ui_sans`], [`Self::ui_sans_family`],
    /// or [`Self::optional_ui_sans_family`] was enabled.
    pub fn build_with_ui_sans(self) -> Result<(FontAtlas, FamilyId, Option<FamilyId>), FontError> {
        let bundled_dir = self
            .fonts_dir
            .as_deref()
            .filter(|d| d.join(BUNDLED_FONT_MARKER).is_file());

        let loaded = if let Some(dir) = bundled_dir {
            self.try_build_with_bundled_dir(dir)
        } else {
            None
        };

        let (mut atlas, active_family, ui_sans_family) = match loaded {
            Some(Ok(triple)) => triple,
            Some(Err(first_err)) => self.build_system_fallback(Some(first_err))?,
            None => self.build_system_fallback(None)?,
        };

        if let Some(emoji) = self.emoji_source {
            atlas.set_emoji_source(Some(emoji));
        }
        atlas.set_os_script_fallback(self.os_script_fallback);
        atlas.set_missing_glyph_policy(self.missing_glyph_policy);

        Ok((atlas, active_family, ui_sans_family))
    }

    fn append_optional_ui_sans_spec(
        &self,
        probe_directory: &Path,
        font_specs: &mut Vec<FontSpec>,
    ) -> Option<String> {
        if !self.include_ui_sans {
            return None;
        }
        let mut ui_sans_spec = match resolve_ui_sans_family_spec(
            probe_directory,
            self.ui_sans_family.as_deref(),
        ) {
            Ok(spec) => spec,
            Err(requested_error) => {
                if let Some(requested_family) = self.ui_sans_family.as_deref() {
                    log::warn!(
                            "configured UI sans font family '{requested_family}' could not be resolved ({requested_error}); falling back to default UI sans chain"
                        );
                    match resolve_ui_sans_family_spec(probe_directory, None) {
                        Ok(default_spec) => default_spec,
                        Err(fallback_error) => {
                            log::warn!(
                                    "default UI sans fallback chain also failed to resolve ({fallback_error}); continuing without dedicated UI sans family"
                                );
                            return None;
                        }
                    }
                } else {
                    log::warn!(
                            "default UI sans family could not be resolved ({requested_error}); continuing without dedicated UI sans family"
                        );
                    return None;
                }
            }
        };
        ui_sans_spec.line_height_scale = self.line_height_scale;
        if let Some(weight) = self.ui_sans_weight_override {
            ui_sans_spec.apply_weight_override(weight);
        }
        ui_sans_spec = ui_sans_spec.with_lazy(true);

        let requested_family_name = ui_sans_spec
            .family
            .clone()
            .unwrap_or_else(|| NOTO_SANS_FAMILY.to_owned());
        let requested_key = normalize_family_key(&requested_family_name);
        if let Some(existing_family_name) = font_specs.iter().find_map(|spec| {
            spec.family
                .as_deref()
                .filter(|family| normalize_family_key(family) == requested_key)
                .map(str::to_owned)
        }) {
            return Some(existing_family_name);
        }

        font_specs.push(ui_sans_spec);
        Some(requested_family_name)
    }

    fn try_build_with_bundled_dir(&self, dir: &Path) -> Option<BuiltFontChainResult> {
        if let Some(matched) = bundled_family_spec(dir, &self.primary_family) {
            let active_id = matched
                .family
                .clone()
                .unwrap_or_else(|| DEFAULT_FONT_FAMILY.to_owned());
            let in_default_monospace_chain = matches!(
                active_id.as_str(),
                DEFAULT_FONT_FAMILY | MONASPACE_NEON_FAMILY | MONASPACE_ARGON_FAMILY
            );
            let mut specs = if self.include_bundled_siblings && in_default_monospace_chain {
                default_font_chain_lazy(dir, &active_id)
            } else {
                let mut chain = vec![matched];
                chain.extend(
                    fallback_font_chain(dir)
                        .into_iter()
                        .map(|s| s.with_lazy(true)),
                );
                if self.include_bundled_siblings {
                    for sibling in default_font_chain(dir) {
                        if sibling.family.is_some()
                            && sibling.family.as_deref() != Some(active_id.as_str())
                        {
                            chain.push(sibling.with_lazy(true));
                        }
                    }
                }
                chain
            };
            for spec in &mut specs {
                spec.line_height_scale = self.line_height_scale;
                if spec.family.as_deref() == Some(active_id.as_str()) {
                    if let Some(weight) = self.weight_override {
                        spec.apply_weight_override(weight);
                    }
                }
            }
            let ui_sans_name = self.append_optional_ui_sans_spec(dir, &mut specs);
            let res = FontAtlas::load_with_initial_rows(&specs, self.curve_rows, self.map_rows)
                .map(|atlas| {
                    let active_family = atlas
                        .family_id(&active_id)
                        .unwrap_or_else(|| atlas.default_family());
                    let ui_sans_family = ui_sans_name
                        .as_deref()
                        .and_then(|name| atlas.family_id(name));
                    (atlas, active_family, ui_sans_family)
                });
            return Some(res);
        }

        // System primary family requested alongside bundled fallbacks & lazy sibling families.
        if let Ok(mut primary) = resolve_family_spec(dir, &self.primary_family) {
            primary.line_height_scale = self.line_height_scale;
            if let Some(weight) = self.weight_override {
                primary.apply_weight_override(weight);
            }
            let primary_id = primary.family.clone();
            let mut specs = vec![primary];
            for fb in fallback_font_chain(dir) {
                specs.push(
                    fb.with_line_height_scale(self.line_height_scale)
                        .with_lazy(true),
                );
            }
            if self.include_bundled_siblings {
                for sib in default_font_chain(dir) {
                    if sib.family.is_some() && sib.family != primary_id {
                        specs.push(
                            sib.with_line_height_scale(self.line_height_scale)
                                .with_lazy(true),
                        );
                    }
                }
            }
            let ui_sans_name = self.append_optional_ui_sans_spec(dir, &mut specs);
            let res = FontAtlas::load_with_initial_rows(&specs, self.curve_rows, self.map_rows)
                .map(|atlas| {
                    let active_family = atlas.default_family();
                    let ui_sans_family = ui_sans_name
                        .as_deref()
                        .and_then(|name| atlas.family_id(name));
                    (atlas, active_family, ui_sans_family)
                });
            return Some(res);
        }

        None
    }

    fn build_system_fallback(
        &self,
        initial_err: Option<FontError>,
    ) -> Result<(FontAtlas, FamilyId, Option<FamilyId>), FontError> {
        let probe_dir = self.fonts_dir.as_deref().unwrap_or_else(|| Path::new("."));
        let mut last_err = initial_err;
        let candidates = std::iter::once(self.primary_family.as_str())
            .chain(DEFAULT_SYSTEM_MONOSPACE_FAMILIES.iter().copied());
        for name in candidates {
            let loaded = resolve_family_spec(probe_dir, name).and_then(|mut spec| {
                spec.line_height_scale = self.line_height_scale;
                if let Some(weight) = self.weight_override {
                    spec.apply_weight_override(weight);
                }
                let mut specs = vec![spec];
                let ui_sans_name = self.append_optional_ui_sans_spec(probe_dir, &mut specs);
                FontAtlas::load_with_initial_rows(&specs, self.curve_rows, self.map_rows).map(
                    |atlas| {
                        let active_family = atlas.default_family();
                        let ui_sans_family = ui_sans_name
                            .as_deref()
                            .and_then(|family| atlas.family_id(family));
                        (atlas, active_family, ui_sans_family)
                    },
                )
            });
            match loaded {
                Ok(triple) => return Ok(triple),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| FontError::FamilyNotFound(self.primary_family.clone())))
    }
}
