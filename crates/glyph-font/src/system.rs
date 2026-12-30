//! System font family lookup for macOS and Linux (zero external dependencies).
//!
//! Resolves a font family name (such as `"monaspace-neon"`, `"cousine"`, `"Menlo"`,
//! `"SF Mono"`, `"Monaco"`, `"JetBrains Mono"`, or `"DejaVu Sans Mono"`) into a
//! [`FontSpec`] with Regular, Bold, Italic, and Bold Italic faces:
//!
//! 1. **Bundled wall families** in `fonts_dir` (`assets/fonts/`): `"cousine"`,
//!    `"monaspace-neon"`, `"monaspace-argon"` (matched case/space/hyphen-insensitively).
//! 2. **System font directories**, walked once and cached in-process as lightweight
//!    `(path, face_index, weight, italic, variable axes)` records (no font bytes retained):
//!    - **macOS:** `~/Library/Fonts`, `/Library/Fonts`, `/System/Library/Fonts`,
//!      `/System/Library/Fonts/Supplemental`.
//!    - **Linux:** `$XDG_DATA_HOME/fonts` (or `~/.local/share/fonts`), `~/.fonts`,
//!      `/usr/local/share/fonts`, `/usr/share/fonts`.
//!      Every `.ttf`, `.otf`, `.ttc`, and `.otc` file is inspected via `skrifa` across
//!      all collection face indices, reading both Unicode (`platform 0/3`) and Macintosh Roman
//!      (`platform 1, encoding 0`) `name` table entries (required on macOS for `Menlo.ttc`,
//!      `Monaco.ttf`, and `Courier.ttc`).
//! 3. **Linux `fc-list` fallback:** if direct directory scanning finds no match on Linux,
//!    queries `fc-list : family file index` (when `fc-list` is on `PATH`) so custom
//!    `fonts.conf` directories and fontconfig aliases work too.
//!
//! If no bundled or installed font matches, returns [`FontError::FamilyNotFound`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
#[cfg(not(any(target_os = "macos", target_os = "android")))]
use std::time::{Duration, Instant};

use skrifa::attribute::Style;
use skrifa::raw::{tables::name::NameRecord, FileRef, FontData, Offset, TableProvider};
use skrifa::string::StringId;
use skrifa::{FontRef, MetadataProvider, Tag};

use crate::atlas::{CmapCache, FontError};
use crate::families::{
    bundled_family_spec, bundled_noto_sans_spec_if_present, fallback_font_chain, FaceSpec,
    FontSource, FontSpec, Variation, DEFAULT_SYSTEM_SANS_FAMILIES, NOTO_SANS_FAMILY,
};
use crate::text_run::is_non_printing_or_zero_width;

#[derive(Clone, Debug)]
struct ScannedFace {
    path: PathBuf,
    face_index: u32,
    display_name: String,
    weight: u16,
    italic: bool,
    wght_range: Option<(f32, f32)>,
    slnt_range: Option<(f32, f32)>,
}

struct SystemFontIndex {
    by_key: HashMap<String, Vec<ScannedFace>>,
}

static SYSTEM_INDEX: OnceLock<SystemFontIndex> = OnceLock::new();

/// Normalize a font family name for case/punctuation/leading-dot-insensitive matching.
pub fn normalize_family_key(name: &str) -> String {
    let trimmed = name.trim().trim_start_matches('.');
    let mut key = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            key.push(ch.to_ascii_lowercase());
        }
    }
    // Apple's system monospace font names itself `.SF NS Mono` in its `name` table,
    // while users ask for `SF Mono` or `SFNSMono`.
    if key == "sfnsmono" {
        return "sfmono".to_string();
    }
    key
}

/// Standard OS font search roots on macOS and Linux.
pub fn system_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        if let Some(ref h) = home {
            dirs.push(h.join("Library/Fonts"));
        }
        dirs.push(PathBuf::from("/Library/Fonts"));
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/System/Library/Fonts/Supplemental"));
    } else {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(xdg).join("fonts"));
        } else if let Some(ref h) = home {
            dirs.push(h.join(".local/share/fonts"));
        }
        if let Some(ref h) = home {
            dirs.push(h.join(".fonts"));
        }
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        dirs.push(PathBuf::from("/usr/share/fonts"));
    }
    dirs
}

fn is_font_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "ttf" | "otf" | "ttc" | "otc"
    )
}

fn collect_font_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_font_files(&path, out);
        } else if is_font_extension(&path) {
            out.push(path);
        }
    }
}

/// Return the number of font faces in a `.ttf`/`.otf`/`.ttc`/`.otc` byte buffer.
fn fonts_in_collection(bytes: &[u8]) -> u32 {
    match FileRef::new(bytes) {
        Ok(FileRef::Collection(col)) => col.len(),
        Ok(FileRef::Font(_)) | Err(_) => 1,
    }
}

/// Decode a `name` record string from either Unicode (UTF-16BE / platform 0 or 3) or
/// Macintosh Roman (platform 1, encoding 0, ASCII/Latin subset).
fn decode_name_record(rec: &NameRecord, string_data: FontData<'_>) -> Option<String> {
    let platform = rec.platform_id();
    let encoding = rec.encoding_id();
    // Platform 0 = Unicode, Platform 3 = Windows (encoding 1/10 = Unicode).
    let is_unicode = platform == 0 || (platform == 3 && matches!(encoding, 0 | 1 | 10));
    if is_unicode {
        let name_str = rec.string(string_data).ok()?;
        let s: String = name_str.chars().collect();
        return Some(s);
    }
    if platform == 1 && encoding == 0 {
        let start = rec.string_offset().non_null().unwrap_or(0);
        let end = start + rec.length() as usize;
        let bytes = string_data.as_bytes().get(start..end)?;
        // ASCII bytes match MacRoman verbatim; ignore non-ASCII control/legacy bytes cleanly.
        if bytes.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
            return std::str::from_utf8(bytes).ok().map(str::to_owned);
        }
    }
    None
}

fn scan_file_into(path: &Path, by_key: &mut HashMap<String, Vec<ScannedFace>>) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let count = fonts_in_collection(&bytes);
    for face_index in 0..count {
        let Ok(face) = FontRef::from_index(&bytes, face_index) else {
            continue;
        };
        let upem = face.head().map(|h| h.units_per_em()).unwrap_or(0);
        // Skip bitmap-only / empty-outline fonts (e.g. Apple Color Emoji) that cannot draw Slug text.
        if upem == 0 {
            continue;
        }
        let mut typographic: Option<String> = None;
        let mut family: Option<String> = None;
        let mut subfamily: Option<String> = None;
        let mut keys: Vec<String> = Vec::new();

        if let Ok(name_table) = face.name() {
            let string_data = name_table.string_data();
            for rec in name_table.name_record() {
                let Some(s) = decode_name_record(rec, string_data) else {
                    continue;
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match rec.name_id() {
                    StringId::TYPOGRAPHIC_FAMILY_NAME => {
                        if typographic.is_none() {
                            typographic = Some(trimmed.to_owned());
                        }
                        let k = normalize_family_key(trimmed);
                        if !k.is_empty() && !keys.contains(&k) {
                            keys.push(k);
                        }
                    }
                    StringId::FAMILY_NAME => {
                        if family.is_none() {
                            family = Some(trimmed.to_owned());
                        }
                        let k = normalize_family_key(trimmed);
                        if !k.is_empty() && !keys.contains(&k) {
                            keys.push(k);
                        }
                    }
                    StringId::SUBFAMILY_NAME | StringId::TYPOGRAPHIC_SUBFAMILY_NAME
                        if subfamily.is_none() =>
                    {
                        subfamily = Some(trimmed.to_owned());
                    }
                    _ => {}
                }
            }
        }
        if keys.is_empty() {
            continue;
        }
        let display_name = typographic.or(family).unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("system-font")
                .to_owned()
        });

        let sub_lower = subfamily.as_deref().unwrap_or("").to_ascii_lowercase();
        let attrs = face.attributes();
        let weight = attrs.weight.value().round().clamp(1.0, 1000.0) as u16;
        let italic = matches!(attrs.style, Style::Italic | Style::Oblique(_))
            || sub_lower.contains("italic")
            || sub_lower.contains("oblique");

        let mut wght_range = None;
        let mut slnt_range = None;
        let axes = face.axes();
        if !axes.is_empty() {
            for axis in axes.iter() {
                if axis.tag() == Tag::new(b"wght") {
                    wght_range = Some((axis.min_value(), axis.max_value()));
                } else if axis.tag() == Tag::new(b"slnt") {
                    slnt_range = Some((axis.min_value(), axis.max_value()));
                }
            }
        }

        let entry = ScannedFace {
            path: path.to_path_buf(),
            face_index,
            display_name,
            weight,
            italic,
            wght_range,
            slnt_range,
        };
        for k in keys {
            by_key.entry(k).or_default().push(entry.clone());
        }
    }
}

fn scan_dirs(dirs: &[PathBuf]) -> SystemFontIndex {
    let mut files = Vec::new();
    for dir in dirs {
        collect_font_files(dir, &mut files);
    }
    let mut by_key: HashMap<String, Vec<ScannedFace>> = HashMap::new();
    for path in files {
        scan_file_into(&path, &mut by_key);
    }
    SystemFontIndex { by_key }
}

fn system_index() -> &'static SystemFontIndex {
    SYSTEM_INDEX.get_or_init(|| scan_dirs(&system_font_dirs()))
}

/// Result of an on-miss OS script fallback font probe.
#[derive(Clone, Debug)]
pub struct OsFallbackFont {
    pub name: String,
    pub path: PathBuf,
    pub face_index: u32,
    pub bytes: Arc<[u8]>,
    pub(crate) cmap: Option<Arc<CmapCache>>,
}

/// Returns `true` for codepoints that OS script fallback fonts never usefully cover
/// (controls, non-printing/zero-width ignorables, surrogates, Private Use Areas,
/// Unicode non-characters, and tag/variation-selector ranges).
#[inline]
pub(crate) fn is_os_fallback_ineligible(codepoint: u32) -> bool {
    is_non_printing_or_zero_width(codepoint)
        || matches!(
            codepoint,
            0x0000..=0x0020
                | 0x007F..=0x00A0
                | 0xD800..=0xDFFF
                | 0xE000..=0xF8FF
                | 0xFDD0..=0xFDEF
                | 0xFE00..=0xFE0F
                | 0xE0000..=0xE01EF
                | 0xF0000..=0x10_FFFF
        )
        || (codepoint & 0xFFFE) == 0xFFFE
        || codepoint > 0x10_FFFF
}

/// Timeout applied to fontconfig (`fc-list`) child processes.
#[cfg(not(any(target_os = "macos", target_os = "android")))]
const FC_COMMAND_TIMEOUT: Duration = Duration::from_millis(2500);

/// Run a child command with a wall-clock timeout while draining stdout on a helper thread so
/// large outputs never deadlock on a full pipe and fast exits incur zero polling sleep.
#[cfg(not(any(target_os = "macos", target_os = "android")))]
fn run_cmd_stdout_with_timeout(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let deadline = Instant::now() + timeout;
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });

    let Ok(buf) = rx.recv_timeout(timeout) else {
        // Timed out or reader failed: kill and reap the child without joining the reader
        // thread (a grandchild process could still hold the inherited stdout pipe open).
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };

    // Wait for process exit with bounded sub-millisecond backoff so a child that closed
    // stdout early cannot hang indefinitely.
    let mut backoff = Duration::from_micros(100);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(2));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    if status.is_some_and(|s| s.success()) {
        Some(String::from_utf8_lossy(&buf).into_owned())
    } else {
        None
    }
}

fn extract_face_display_name(face: &FontRef<'_>, path: &Path) -> String {
    let mut typographic: Option<String> = None;
    let mut family: Option<String> = None;
    if let Ok(name_table) = face.name() {
        let string_data = name_table.string_data();
        for rec in name_table.name_record() {
            let Some(s) = decode_name_record(rec, string_data) else {
                continue;
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            match rec.name_id() {
                StringId::TYPOGRAPHIC_FAMILY_NAME if typographic.is_none() => {
                    typographic = Some(trimmed.to_owned());
                }
                StringId::FAMILY_NAME if family.is_none() => {
                    family = Some(trimmed.to_owned());
                }
                _ => {}
            }
        }
    }
    typographic.or(family).unwrap_or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("system-font")
            .to_owned()
    })
}

/// Cached outline face extracted once from a candidate system font file.
struct CachedFallbackFace {
    face_index: u32,
    name: String,
    cmap: Arc<CmapCache>,
}

/// Per-path cached coverage index for a candidate system font file.
///
/// Retains only lightweight `CmapCache` tables (~10–80 KiB per unique cmap) plus a
/// `Weak<[u8]>` handle to the raw font bytes: unused ~20–64 MiB system `.ttc` files are
/// dropped immediately after their single process-lifetime scan, while files actively
/// held by any `FontAtlas` upgrade with zero disk I/O.
struct CachedFallbackFile {
    bytes: Option<Weak<[u8]>>,
    /// Outline faces (`units_per_em > 0`) sorted ascending by `(rank, face_index)` with
    /// byte-identical `cmap` tables deduplicated (retaining the closest-to-Regular upright face).
    faces: Vec<CachedFallbackFace>,
}

/// Process-wide lazy file/cmap cache for OS fallback candidate fonts.
///
/// Ensures every candidate font file is read and parsed from disk at most once per process
/// across arbitrarily many uncovered codepoint misses (preventing O(N_misses × file_bytes)
/// disk I/O storms on repositories with rare or unassigned Unicode).
struct CollectionFallbackCache {
    files: HashMap<PathBuf, Option<CachedFallbackFile>>,
    disk_reads: AtomicUsize,
}

impl CollectionFallbackCache {
    fn new() -> Self {
        Self {
            files: HashMap::new(),
            disk_reads: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    fn disk_reads(&self) -> usize {
        self.disk_reads.load(Ordering::Relaxed)
    }

    fn read_file_bytes(disk_reads: &AtomicUsize, path: &Path) -> Option<Arc<[u8]>> {
        disk_reads.fetch_add(1, Ordering::Relaxed);
        std::fs::read(path).ok().map(Arc::from)
    }

    #[cfg(any(target_os = "macos", target_os = "android", test))]
    fn parse_collection_faces(path: &Path, bytes: &[u8]) -> Vec<CachedFallbackFace> {
        let count = fonts_in_collection(bytes);
        let cmap_tag = Tag::new(b"cmap");
        let mut candidates: Vec<(u32, u32, String)> = Vec::new();
        for face_index in 0..count {
            let Ok(face) = FontRef::from_index(bytes, face_index) else {
                continue;
            };
            let upem = face.head().map(|h| h.units_per_em()).unwrap_or(0);
            if upem == 0 {
                continue;
            }
            let attrs = face.attributes();
            let italic_penalty =
                u32::from(matches!(attrs.style, Style::Italic | Style::Oblique(_))) * 1000;
            let weight = attrs.weight.value().round() as i32;
            let weight_dist = (weight - 400).unsigned_abs();
            let rank = italic_penalty + weight_dist;
            candidates.push((rank, face_index, extract_face_display_name(&face, path)));
        }
        candidates.sort_by_key(|&(rank, face_index, _)| (rank, face_index));

        // Deduplicate faces inside a `.ttc` that share identical raw `cmap` table slices
        // (common across weights of one family): since candidates are sorted closest-to-Regular
        // first, keeping the first face per unique cmap preserves 100% of codepoint coverage
        // while avoiding redundant cmap builds on 9–18 weight system collections.
        let mut seen_cmap_slices: Vec<&[u8]> = Vec::new();
        let mut faces = Vec::new();
        for (_, face_index, name) in candidates {
            let Ok(face) = FontRef::from_index(bytes, face_index) else {
                continue;
            };
            let raw_cmap = face.table_data(cmap_tag).map(|d| d.as_bytes());
            if let Some(raw) = raw_cmap {
                if seen_cmap_slices.iter().any(|&prev| {
                    prev.as_ptr() == raw.as_ptr() && prev.len() == raw.len() || prev == raw
                }) {
                    continue;
                }
                seen_cmap_slices.push(raw);
            }
            let cmap = Arc::new(CmapCache::from_face(&face));
            faces.push(CachedFallbackFace {
                face_index,
                name,
                cmap,
            });
        }
        faces
    }

    /// Scan `paths` in priority order for the best outline face covering `codepoint` that is
    /// not in `already_loaded`, reading each uncached file at most once per process.
    #[cfg(any(target_os = "macos", target_os = "android", test))]
    fn find_in_paths(
        &mut self,
        paths: &[PathBuf],
        codepoint: u32,
        already_loaded: &HashSet<(PathBuf, u32)>,
    ) -> Option<OsFallbackFont> {
        if is_os_fallback_ineligible(codepoint) || char::from_u32(codepoint).is_none() {
            return None;
        }
        for path in paths {
            if let Some(cached_opt) = self.files.get_mut(path) {
                let Some(entry) = cached_opt.as_mut() else {
                    continue;
                };
                if let Some(matched) = entry.faces.iter().find(|f| {
                    !already_loaded.contains(&(path.clone(), f.face_index))
                        && f.cmap.get(codepoint).is_some()
                }) {
                    let bytes = match entry.bytes.as_ref().and_then(Weak::upgrade) {
                        Some(b) => b,
                        None => {
                            let Some(b) = Self::read_file_bytes(&self.disk_reads, path) else {
                                continue;
                            };
                            entry.bytes = Some(Arc::downgrade(&b));
                            b
                        }
                    };
                    return Some(OsFallbackFont {
                        name: matched.name.clone(),
                        path: path.clone(),
                        face_index: matched.face_index,
                        bytes,
                        cmap: Some(Arc::clone(&matched.cmap)),
                    });
                }
                continue;
            }

            // First time this process visits `path`.
            if !is_font_extension(path) {
                self.files.insert(path.clone(), None);
                continue;
            }
            // Skip single-face standalone files already loaded into the caller's FontAtlas
            // without reading them from disk.
            let ext_is_single = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"));
            if ext_is_single && already_loaded.contains(&(path.clone(), 0)) {
                continue;
            }
            let Some(bytes) = Self::read_file_bytes(&self.disk_reads, path) else {
                self.files.insert(path.clone(), None);
                continue;
            };
            let faces = Self::parse_collection_faces(path, &bytes);
            if faces.is_empty() {
                self.files.insert(path.clone(), None);
                continue;
            }
            let matched = faces
                .iter()
                .find(|f| {
                    !already_loaded.contains(&(path.clone(), f.face_index))
                        && f.cmap.get(codepoint).is_some()
                })
                .map(|f| (f.face_index, f.name.clone(), Arc::clone(&f.cmap)));
            let weak = matched.as_ref().map(|_| Arc::downgrade(&bytes));
            self.files.insert(
                path.clone(),
                Some(CachedFallbackFile { bytes: weak, faces }),
            );
            if let Some((face_index, name, cmap)) = matched {
                return Some(OsFallbackFont {
                    name,
                    path: path.clone(),
                    face_index,
                    bytes,
                    cmap: Some(cmap),
                });
            }
        }
        None
    }

    /// Load a specific `(path, face_index)` known to be a candidate (e.g. from Linux
    /// fontconfig's coverage index), sharing cached bytes and `CmapCache` across lookups
    /// and across distinct faces within the same `.ttc`/`.otc` collection.
    #[cfg(not(any(target_os = "macos", target_os = "android")))]
    fn load_specific_face(
        &mut self,
        path: &Path,
        face_index: u32,
        codepoint: u32,
    ) -> Option<OsFallbackFont> {
        if !is_font_extension(path) {
            return None;
        }
        if let Some(cached_opt) = self.files.get_mut(path) {
            let entry = cached_opt.as_mut()?;
            if let Some(matched) = entry.faces.iter().find(|f| f.face_index == face_index) {
                matched.cmap.get(codepoint)?;
                let bytes = match entry.bytes.as_ref().and_then(Weak::upgrade) {
                    Some(b) => b,
                    None => {
                        let b = Self::read_file_bytes(&self.disk_reads, path)?;
                        entry.bytes = Some(Arc::downgrade(&b));
                        b
                    }
                };
                return Some(OsFallbackFont {
                    name: matched.name.clone(),
                    path: path.to_path_buf(),
                    face_index,
                    bytes,
                    cmap: Some(Arc::clone(&matched.cmap)),
                });
            }
            // Another face index inside an already-cached collection: reuse live bytes if held.
            let bytes = match entry.bytes.as_ref().and_then(Weak::upgrade) {
                Some(b) => b,
                None => Self::read_file_bytes(&self.disk_reads, path)?,
            };
            let face = FontRef::from_index(&bytes, face_index).ok()?;
            if face.head().map(|h| h.units_per_em()).unwrap_or(0) == 0 {
                return None;
            }
            let cmap = Arc::new(CmapCache::from_face(&face));
            let name = extract_face_display_name(&face, path);
            let covers = cmap.get(codepoint).is_some();
            if covers {
                entry.bytes = Some(Arc::downgrade(&bytes));
            }
            entry.faces.push(CachedFallbackFace {
                face_index,
                name: name.clone(),
                cmap: Arc::clone(&cmap),
            });
            return covers.then(|| OsFallbackFont {
                name,
                path: path.to_path_buf(),
                face_index,
                bytes,
                cmap: Some(cmap),
            });
        }

        let Some(bytes) = Self::read_file_bytes(&self.disk_reads, path) else {
            self.files.insert(path.to_path_buf(), None);
            return None;
        };
        let Ok(face) = FontRef::from_index(&bytes, face_index) else {
            return None;
        };
        if face.head().map(|h| h.units_per_em()).unwrap_or(0) == 0 {
            return None;
        }
        let cmap = Arc::new(CmapCache::from_face(&face));
        let name = extract_face_display_name(&face, path);
        let covers = cmap.get(codepoint).is_some();
        let entry = CachedFallbackFile {
            bytes: covers.then(|| Arc::downgrade(&bytes)),
            faces: vec![CachedFallbackFace {
                face_index,
                name: name.clone(),
                cmap: Arc::clone(&cmap),
            }],
        };
        self.files.insert(path.to_path_buf(), Some(entry));
        covers.then(|| OsFallbackFont {
            name,
            path: path.to_path_buf(),
            face_index,
            bytes,
            cmap: Some(cmap),
        })
    }
}

#[cfg(target_os = "macos")]
static MACOS_FALLBACK_CACHE: OnceLock<Mutex<CollectionFallbackCache>> = OnceLock::new();

#[cfg(target_os = "macos")]
static MACOS_CANDIDATE_PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();

#[cfg(target_os = "macos")]
fn macos_candidate_paths() -> &'static [PathBuf] {
    MACOS_CANDIDATE_PATHS.get_or_init(|| {
        const MACOS_SCRIPT_FONTS: &[&str] = &[
            "/System/Library/Fonts/PingFangUI.ttc",
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Supplemental/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/Apple Symbols.ttf",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/System/Library/Fonts/Supplemental/Songti.ttc",
            "/System/Library/Fonts/GeezaPro.ttc",
            "/System/Library/Fonts/Kohinoor.ttc",
            "/System/Library/Fonts/ThonburiUI.ttc",
            "/System/Library/Fonts/Thonburi.ttc",
            "/System/Library/Fonts/NotoSansArmenian.ttc",
            "/System/Library/Fonts/NotoSansKannada.ttc",
        ];
        MACOS_SCRIPT_FONTS.iter().map(PathBuf::from).collect()
    })
}

#[cfg(target_os = "android")]
static ANDROID_FALLBACK_CACHE: OnceLock<Mutex<CollectionFallbackCache>> = OnceLock::new();

#[cfg(target_os = "android")]
static ANDROID_CANDIDATE_PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();

#[cfg(target_os = "android")]
fn android_candidate_paths() -> &'static [PathBuf] {
    ANDROID_CANDIDATE_PATHS.get_or_init(|| {
        const ANDROID_PRIORITY_FONTS: &[&str] = &[
            "/system/fonts/NotoSansCJK-Regular.ttc",
            "/system/fonts/NotoSerifCJK-Regular.ttc",
            "/system/fonts/NotoSansSymbols-Regular-Subsetted.ttf",
            "/system/fonts/NotoSansSymbols-Regular-Subsetted2.ttf",
            "/system/fonts/DroidSansFallback.ttf",
        ];
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for p in ANDROID_PRIORITY_FONTS {
            let pb = PathBuf::from(p);
            if seen.insert(pb.clone()) {
                out.push(pb);
            }
        }
        let mut more = Vec::new();
        collect_font_files(Path::new("/system/fonts"), &mut more);
        for pb in more {
            if seen.insert(pb.clone()) {
                out.push(pb);
            }
        }
        out
    })
}

/// Process-wide Linux fontconfig outline coverage index built lazily via ONE `fc-list` call
/// on the first eligible OS fallback miss (0 ms / 0 subprocesses at startup, 0 `fc-match`
/// spawns per uncovered codepoint).
#[cfg(not(any(target_os = "macos", target_os = "android")))]
struct LinuxFcEntry {
    path: PathBuf,
    face_index: u32,
    min_cp: u32,
    max_cp: u32,
    ranges: Vec<(u32, u32)>,
}

#[cfg(not(any(target_os = "macos", target_os = "android")))]
struct LinuxFcFallbackIndex {
    /// 1 bit per Unicode scalar (`0x11_0000 / 64 = 17,408` words = ~139 KiB) for O(1) instant
    /// rejection of uncovered codepoints with zero disk I/O and zero subprocesses.
    union_bits: Vec<u64>,
    entries: Vec<LinuxFcEntry>,
}

#[cfg(not(any(target_os = "macos", target_os = "android")))]
impl LinuxFcFallbackIndex {
    const UNION_WORDS: usize = 0x11_0000 / 64;

    fn parse_weight_dist(s: &str) -> u32 {
        let trimmed = s.trim();
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            let mut nums = inner
                .split_whitespace()
                .filter_map(|t| t.parse::<f32>().ok());
            if let (Some(lo), Some(hi)) = (nums.next(), nums.next()) {
                if (lo..=hi).contains(&80.0) {
                    return 0;
                }
                return (80.0 - lo).abs().min((80.0 - hi).abs()).round() as u32;
            }
        }
        trimmed
            .parse::<f32>()
            .map_or(80, |w| (w - 80.0).abs().round() as u32)
    }

    fn parse_slant_penalty(s: &str) -> u32 {
        let trimmed = s.trim();
        let val = if let Some(inner) = trimmed.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            inner
                .split_whitespace()
                .next()
                .and_then(|t| t.parse::<f32>().ok())
                .unwrap_or(0.0)
        } else {
            trimmed.parse::<f32>().unwrap_or(0.0)
        };
        if val > 0.5 {
            1000
        } else {
            0
        }
    }

    fn style_penalty(path: &Path) -> u32 {
        let lower = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if lower.contains("serif") || lower.contains("italic") || lower.contains("oblique") {
            50
        } else if lower.contains("sans") || lower.contains("mono") || lower.contains("cjk") {
            0
        } else {
            20
        }
    }

    fn parse_fc_list_output(stdout: &str) -> Self {
        let mut union_bits = vec![0u64; Self::UNION_WORDS];
        let mut ranked: Vec<(u32, LinuxFcEntry)> = Vec::new();
        let mut seen_keys: HashSet<(PathBuf, u32)> = HashSet::new();

        for line in stdout.lines() {
            let mut parts = line.split('\t');
            let Some(file) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let face_index = parts
                .next()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);
            let weight_str = parts.next().unwrap_or("");
            let slant_str = parts.next().unwrap_or("");
            let charset_str = parts.next().unwrap_or("");

            let path = PathBuf::from(file);
            if !is_font_extension(&path) {
                continue;
            }
            if !seen_keys.insert((path.clone(), face_index)) {
                continue;
            }

            let mut ranges: Vec<(u32, u32)> = Vec::new();
            for tok in charset_str.split_ascii_whitespace() {
                let (lo, hi) = if let Some((a, b)) = tok.split_once('-') {
                    let (Ok(lo), Ok(hi)) = (u32::from_str_radix(a, 16), u32::from_str_radix(b, 16))
                    else {
                        continue;
                    };
                    (lo, hi.min(0x10_FFFF))
                } else {
                    let Ok(cp) = u32::from_str_radix(tok, 16) else {
                        continue;
                    };
                    (cp, cp)
                };
                if lo > 0x10_FFFF || lo > hi {
                    continue;
                }
                ranges.push((lo, hi));
                for cp in lo..=hi {
                    union_bits[(cp >> 6) as usize] |= 1u64 << (cp & 63);
                }
            }
            if ranges.is_empty() {
                continue;
            }
            ranges.sort_unstable_by_key(|&(lo, _)| lo);
            let min_cp = ranges[0].0;
            let max_cp = ranges.last().map_or(0, |&(_, hi)| hi);
            let rank = Self::parse_slant_penalty(slant_str)
                + Self::parse_weight_dist(weight_str)
                + Self::style_penalty(&path);
            ranked.push((
                rank,
                LinuxFcEntry {
                    path,
                    face_index,
                    min_cp,
                    max_cp,
                    ranges,
                },
            ));
        }

        ranked.sort_by(|(ra, a), (rb, b)| {
            ra.cmp(rb)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.face_index.cmp(&b.face_index))
        });

        Self {
            union_bits,
            entries: ranked.into_iter().map(|(_, e)| e).collect(),
        }
    }

    #[inline]
    fn may_cover(&self, codepoint: u32) -> bool {
        if codepoint > 0x10_FFFF {
            return false;
        }
        (self.union_bits[(codepoint >> 6) as usize] & (1u64 << (codepoint & 63))) != 0
    }

    fn candidates_for<'a>(
        &'a self,
        codepoint: u32,
        already_loaded: &'a HashSet<(PathBuf, u32)>,
    ) -> impl Iterator<Item = (&'a Path, u32)> + 'a {
        self.entries.iter().filter_map(move |e| {
            if codepoint < e.min_cp || codepoint > e.max_cp {
                return None;
            }
            let idx = e.ranges.partition_point(|&(_, hi)| hi < codepoint);
            let &(lo, _) = e.ranges.get(idx)?;
            if codepoint < lo {
                return None;
            }
            if already_loaded.contains(&(e.path.clone(), e.face_index)) {
                return None;
            }
            Some((e.path.as_path(), e.face_index))
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "android")))]
static LINUX_FC_INDEX: OnceLock<LinuxFcFallbackIndex> = OnceLock::new();

#[cfg(not(any(target_os = "macos", target_os = "android")))]
static LINUX_FILE_CACHE: OnceLock<Mutex<CollectionFallbackCache>> = OnceLock::new();

#[cfg(not(any(target_os = "macos", target_os = "android")))]
fn linux_fc_index() -> &'static LinuxFcFallbackIndex {
    LINUX_FC_INDEX.get_or_init(|| {
        match run_cmd_stdout_with_timeout(
            "fc-list",
            &[
                ":scalable=true:outline=true",
                "-f",
                "%{file}\t%{index}\t%{weight}\t%{slant}\t%{charset}\n",
            ],
            FC_COMMAND_TIMEOUT,
        ) {
            Some(stdout) => LinuxFcFallbackIndex::parse_fc_list_output(&stdout),
            None => LinuxFcFallbackIndex {
                union_bits: vec![0u64; LinuxFcFallbackIndex::UNION_WORDS],
                entries: Vec::new(),
            },
        }
    })
}

/// Probe the host OS once for an outline font covering `codepoint`, skipping bitmap-only fonts
/// (`units_per_em() == 0`), ineligible non-script codepoints (PUA/non-characters/controls), and
/// any `(path, face_index)` already present in `already_loaded`.
///
/// Backed by a process-wide lazy cache on every platform:
/// - **0 ms, 0 disk reads, and 0 subprocesses at startup**;
/// - **macOS / Android:** each candidate system font file is read and indexed into a lightweight
///   `CmapCache` at most once per process; subsequent misses resolve in memory with 0 disk I/O;
/// - **Linux:** a single lazy `fc-list` outline coverage index with a ~139 KiB union bitset
///   answers uncovered codepoints in nanoseconds with 0 `fc-match` subprocesses.
pub fn find_os_fallback_font_for_codepoint(
    codepoint: u32,
    already_loaded: &HashSet<(PathBuf, u32)>,
) -> Option<OsFallbackFont> {
    if is_os_fallback_ineligible(codepoint) || char::from_u32(codepoint).is_none() {
        return None;
    }

    #[cfg(target_os = "macos")]
    {
        let cache = MACOS_FALLBACK_CACHE.get_or_init(|| Mutex::new(CollectionFallbackCache::new()));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.find_in_paths(macos_candidate_paths(), codepoint, already_loaded)
    }

    #[cfg(target_os = "android")]
    {
        let cache =
            ANDROID_FALLBACK_CACHE.get_or_init(|| Mutex::new(CollectionFallbackCache::new()));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.find_in_paths(android_candidate_paths(), codepoint, already_loaded)
    }

    #[cfg(not(any(target_os = "macos", target_os = "android")))]
    {
        let index = linux_fc_index();
        if !index.may_cover(codepoint) {
            return None;
        }
        // Only invoke `fc-match` when the cached `fc-list` index confirms at least one
        // not-yet-loaded outline font covers `codepoint`: uncovered codepoints return in ~2 ns
        // with zero subprocesses, while genuine new scripts preserve Fontconfig's exact native
        // font preference order.
        index.candidates_for(codepoint, already_loaded).next()?;
        let cache = LINUX_FILE_CACHE.get_or_init(|| Mutex::new(CollectionFallbackCache::new()));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());

        let pattern = format!(":charset={codepoint:x}:scalable=true:outline=true");
        if let Some(stdout) = run_cmd_stdout_with_timeout(
            "fc-match",
            &["-s", "-f", "%{file}\t%{index}\t%{outline}\n", &pattern],
            FC_COMMAND_TIMEOUT,
        ) {
            let mut seen = HashSet::new();
            let mut inspected = 0usize;
            for line in stdout.lines() {
                if inspected >= 12 {
                    break;
                }
                let mut parts = line.split('\t');
                let Some(file) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let face_index = parts
                    .next()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(0);
                let outline = parts.next().map(str::trim).unwrap_or("");
                if outline.eq_ignore_ascii_case("false") {
                    continue;
                }
                let path = PathBuf::from(file);
                if !is_font_extension(&path) {
                    continue;
                }
                let key = (path.clone(), face_index);
                if already_loaded.contains(&key) || !seen.insert(key) {
                    continue;
                }
                inspected += 1;
                if let Some(found) = guard.load_specific_face(&path, face_index, codepoint) {
                    return Some(found);
                }
            }
        }

        for (path, face_index) in index.candidates_for(codepoint, already_loaded) {
            if let Some(found) = guard.load_specific_face(path, face_index, codepoint) {
                return Some(found);
            }
        }
        None
    }
}

/// Batch counterpart to [`find_os_fallback_font_for_codepoint`]: resolves a deduplicated set
/// of OS fallback fonts covering as many eligible codepoints in `codepoints` as possible,
/// skipping any `(path, face_index)` already in `already_loaded` or already added earlier in
/// this batch.
pub fn find_os_fallback_fonts_for_codepoints(
    codepoints: &[u32],
    already_loaded: &HashSet<(PathBuf, u32)>,
) -> Vec<OsFallbackFont> {
    let mut loaded_keys = already_loaded.clone();
    let mut discovered: Vec<OsFallbackFont> = Vec::new();
    let mut seen_cps: HashSet<u32> = HashSet::new();

    for &cp in codepoints {
        if !seen_cps.insert(cp) || is_os_fallback_ineligible(cp) {
            continue;
        }
        if discovered
            .iter()
            .any(|f| f.cmap.as_ref().is_some_and(|c| c.get(cp).is_some()))
        {
            continue;
        }
        if let Some(font) = find_os_fallback_font_for_codepoint(cp, &loaded_keys) {
            loaded_keys.insert((font.path.clone(), font.face_index));
            discovered.push(font);
        }
    }
    discovered
}

#[cfg(not(any(target_os = "macos", target_os = "android")))]
fn fc_list_candidates(name: &str) -> Vec<ScannedFace> {
    // Use explicit format string for unambiguous parsing: `<path>\t<family>\n`
    let Some(stdout) = run_cmd_stdout_with_timeout(
        "fc-list",
        &["-f", "%{file}\t%{family}\n"],
        FC_COMMAND_TIMEOUT,
    ) else {
        return Vec::new();
    };
    let want = normalize_family_key(name);
    let mut by_key: HashMap<String, Vec<ScannedFace>> = HashMap::new();
    let mut seen_paths: Vec<PathBuf> = Vec::new();
    for line in stdout.lines() {
        let Some((file, families)) = line.split_once('\t') else {
            continue;
        };
        let matched = families.split(',').any(|f| normalize_family_key(f) == want);
        if !matched {
            continue;
        }
        let path = PathBuf::from(file.trim());
        if is_font_extension(&path) && !seen_paths.contains(&path) {
            seen_paths.push(path.clone());
            scan_file_into(&path, &mut by_key);
        }
    }
    by_key.remove(&want).unwrap_or_default()
}

fn pick_best(faces: &[ScannedFace], want_italic: bool, target_weight: u16) -> Option<&ScannedFace> {
    faces
        .iter()
        .filter(|f| f.italic == want_italic)
        .min_by_key(|f| {
            // Prefer a static or variable face whose natural weight is closest to target_weight.
            let dist = (f.weight as i32 - target_weight as i32).unsigned_abs();
            // Tie-break: prefer variable wght covering target, else lower face_index.
            let covers = f.wght_range.is_some_and(|(lo, hi)| {
                (target_weight as f32) >= lo && (target_weight as f32) <= hi
            });
            (if covers { 0u32 } else { dist }, f.face_index)
        })
}

fn clamp_var(range: (f32, f32), value: f32) -> f32 {
    value.clamp(range.0, range.1)
}

fn build_spec_from_faces(requested_id: &str, faces: &[ScannedFace]) -> Option<FontSpec> {
    let regular = pick_best(faces, false, 400).or_else(|| faces.first())?;
    let mut reg_vars = Vec::new();
    if let Some(wr) = regular.wght_range {
        reg_vars.push(Variation::new(*b"wght", clamp_var(wr, 400.0)));
    }
    if let Some(sr) = regular.slnt_range {
        reg_vars.push(Variation::new(*b"slnt", clamp_var(sr, 0.0)));
    }

    // Bold: either a distinct static face with weight >= 600, or a variable wght=700 instance.
    let bold_static = pick_best(faces, false, 700).filter(|f| {
        f.weight >= 600 && (f.path != regular.path || f.face_index != regular.face_index)
    });
    let bold = if let Some(b) = bold_static {
        Some(FaceSpec::file_face(&b.path, b.face_index))
    } else if let Some(wr) = regular.wght_range.filter(|&(_, hi)| hi >= 600.0) {
        let mut vars = vec![Variation::new(*b"wght", clamp_var(wr, 700.0))];
        if let Some(sr) = regular.slnt_range {
            vars.push(Variation::new(*b"slnt", clamp_var(sr, 0.0)));
        }
        Some(FaceSpec::instance(vars))
    } else {
        None
    };

    // Italic: either a dedicated italic face/file (with wght=400 if variable) or variable slnt=-11.
    let italic_face = pick_best(faces, true, 400);
    let italic = if let Some(it) = italic_face {
        let mut spec = FaceSpec::file_face(&it.path, it.face_index);
        if let Some(wr) = it.wght_range {
            spec = spec.with_variations(vec![Variation::new(*b"wght", clamp_var(wr, 400.0))]);
        }
        Some(spec)
    } else if let Some(sr) = regular.slnt_range.filter(|&(lo, _)| lo < -1.0) {
        let mut vars = Vec::new();
        if let Some(wr) = regular.wght_range {
            vars.push(Variation::new(*b"wght", clamp_var(wr, 400.0)));
        }
        vars.push(Variation::new(*b"slnt", clamp_var(sr, -11.0)));
        Some(FaceSpec::instance(vars))
    } else {
        None
    };

    // Bold Italic: distinct bold-italic face, or variable wght=700 on the italic file, or variable wght+slnt.
    let bold_italic_static = pick_best(faces, true, 700).filter(|f| {
        f.weight >= 600
            && italic_face.is_none_or(|it| f.path != it.path || f.face_index != it.face_index)
    });
    let bold_italic = if let Some(bi) = bold_italic_static {
        Some(FaceSpec::file_face(&bi.path, bi.face_index))
    } else if let Some(it) = italic_face {
        it.wght_range.filter(|&(_, hi)| hi >= 600.0).map(|wr| {
            FaceSpec::file_face(&it.path, it.face_index)
                .with_variations(vec![Variation::new(*b"wght", clamp_var(wr, 700.0))])
        })
    } else if let (Some(wr), Some(sr)) = (
        regular.wght_range.filter(|&(_, hi)| hi >= 600.0),
        regular.slnt_range.filter(|&(lo, _)| lo < -1.0),
    ) {
        Some(FaceSpec::instance(vec![
            Variation::new(*b"wght", clamp_var(wr, 700.0)),
            Variation::new(*b"slnt", clamp_var(sr, -11.0)),
        ]))
    } else {
        None
    };

    Some(
        FontSpec::new(
            regular.display_name.clone(),
            FontSource::path(&regular.path),
        )
        .with_family(requested_id.trim().to_owned())
        .with_face_index(regular.face_index)
        .with_variations(reg_vars)
        .with_faces(bold, italic, bold_italic),
    )
}

fn resolve_system_family_spec(family_name: &str) -> Option<FontSpec> {
    let trimmed = family_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let key = normalize_family_key(trimmed);
    let lookup_keys: &[&str] = match key.as_str() {
        // On macOS, Apple's system sans font stores `.SF NS` / `.SF NS Text` in its `name` table.
        "sfprotext" | "sfpro" => &[key.as_str(), "sfnstext", "sfns"],
        _ => &[key.as_str()],
    };
    for candidate_key in lookup_keys {
        if let Some(faces) = system_index().by_key.get(*candidate_key) {
            if let Some(spec) = build_spec_from_faces(trimmed, faces) {
                return Some(spec);
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "android")))]
    {
        let fc_faces = fc_list_candidates(trimmed);
        if !fc_faces.is_empty() {
            if let Some(spec) = build_spec_from_faces(trimmed, &fc_faces) {
                return Some(spec);
            }
        }
    }
    None
}

/// Resolve `family_name` from bundled wall fonts in `fonts_dir` first, then from installed
/// system fonts (macOS Font directories / Linux XDG + system font directories + `fc-list`).
///
/// Returns [`FontError::FamilyNotFound`] when no bundled or system font matches.
pub fn resolve_family_spec(fonts_dir: &Path, family_name: &str) -> Result<FontSpec, FontError> {
    let trimmed = family_name.trim();
    if trimmed.is_empty() {
        return Err(FontError::FamilyNotFound(family_name.to_owned()));
    }
    if let Some(bundled) = bundled_family_spec(fonts_dir, trimmed) {
        return Ok(bundled);
    }
    if let Some(spec) = resolve_system_family_spec(trimmed) {
        return Ok(spec);
    }
    Err(FontError::FamilyNotFound(trimmed.to_owned()))
}

/// Build a complete single-family font chain (`[primary, MesloLGS NF Mono, DejaVu Sans]`)
/// for `family_name` with `line_height_scale` applied to the primary and fallback fonts.
///
/// Used when switching families or line height at run time so the previous family's atlas
/// and GPU textures can be dropped cleanly without accumulating stale font data.
pub fn resolve_family_chain(
    fonts_dir: &Path,
    family_name: &str,
    line_height_scale: f64,
) -> Result<Vec<FontSpec>, FontError> {
    let primary =
        resolve_family_spec(fonts_dir, family_name)?.with_line_height_scale(line_height_scale);
    let mut chain = vec![primary];
    for fb in fallback_font_chain(fonts_dir) {
        chain.push(fb.with_line_height_scale(line_height_scale).with_lazy(true));
    }
    Ok(chain)
}

/// Resolve a configurable proportional UI sans-serif font family specification.
///
/// - When `requested_family` is `Some(name)` and non-empty after trimming: resolves `name`
///   from bundled Noto Sans Variable (when matching `"noto-sans"` / `"Noto Sans"` and present in
///   `fonts_dir`) or from installed OS system fonts (`system_font_dirs` and Linux `fc-list`).
///   Returns [`FontError::FamilyNotFound`] when an explicitly requested family is unavailable.
/// - When `requested_family` is `None` or blank: prefers bundled Noto Sans Variable in
///   `fonts_dir` when present, otherwise walks [`DEFAULT_SYSTEM_SANS_FAMILIES`] against installed
///   OS system fonts so unbundled setups work without hardcoded paths or families.
pub fn resolve_ui_sans_family_spec(
    fonts_dir: &Path,
    requested_family: Option<&str>,
) -> Result<FontSpec, FontError> {
    if let Some(name) = requested_family.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_family_spec(fonts_dir, name);
    }
    if let Some(bundled) = bundled_noto_sans_spec_if_present(fonts_dir) {
        return Ok(bundled);
    }
    for candidate_family in DEFAULT_SYSTEM_SANS_FAMILIES {
        if let Some(spec) = resolve_system_family_spec(candidate_family) {
            return Ok(spec);
        }
    }
    Err(FontError::FamilyNotFound(NOTO_SANS_FAMILY.to_owned()))
}

/// Build a single-family proportional UI sans-serif font chain (`[ui_sans, lazy bundled symbol
/// fallbacks...]`), applying optional variable-font `weight_override` and `line_height_scale`.
///
/// Bundled fallback fonts are appended only when their files exist in `fonts_dir`, so system-only
/// invocations work without bundled assets.
pub fn resolve_ui_sans_family_chain(
    fonts_dir: &Path,
    requested_family: Option<&str>,
    weight_override: Option<f32>,
    line_height_scale: f64,
) -> Result<Vec<FontSpec>, FontError> {
    let mut primary = resolve_ui_sans_family_spec(fonts_dir, requested_family)?
        .with_line_height_scale(line_height_scale);
    if let Some(weight) = weight_override {
        primary.apply_weight_override(weight);
    }
    let mut chain = vec![primary];
    for fallback_spec in fallback_font_chain(fonts_dir) {
        let present = match &fallback_spec.source {
            FontSource::Path(path) => path.is_file(),
            FontSource::Bytes(_) => true,
        };
        if present {
            chain.push(
                fallback_spec
                    .with_line_height_scale(line_height_scale)
                    .with_lazy(true),
            );
        }
    }
    Ok(chain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Face, FontAtlas};

    fn assets_fonts_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts")
    }

    #[test]
    fn bundled_names_resolve_with_aliases_and_missing_errors() {
        let dir = assets_fonts_dir();
        let neon = resolve_family_spec(&dir, "monaspace-neon").expect("monaspace-neon");
        assert_eq!(neon.family.as_deref(), Some("monaspace-neon"));
        let neon_alias = resolve_family_spec(&dir, "Monaspace Neon").expect("Monaspace Neon");
        assert_eq!(neon_alias.family.as_deref(), Some("monaspace-neon"));
        let cousine = resolve_family_spec(&dir, "cousine").expect("cousine");
        assert_eq!(cousine.family.as_deref(), Some("cousine"));

        let err = resolve_family_spec(&dir, "NoSuchMonospaceFamilyXYZ999").unwrap_err();
        assert!(
            matches!(err, FontError::FamilyNotFound(_)),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn line_height_scale_expands_extents_without_distorting_glyphs() {
        let dir = assets_fonts_dir();
        let c1 = resolve_family_chain(&dir, "monaspace-neon", 1.0).unwrap();
        let c2 = resolve_family_chain(&dir, "monaspace-neon", 1.5).unwrap();
        let mut a1 = FontAtlas::load(&c1).unwrap();
        let mut a2 = FontAtlas::load(&c2).unwrap();
        let m1 = a1.family_metrics(a1.default_family());
        let m2 = a2.family_metrics(a2.default_family());
        assert!(
            ((m2.extents.em_height() / m1.extents.em_height()) - 1.5).abs() < 1e-6,
            "em_height should scale by 1.5x: {} vs {}",
            m1.extents.em_height(),
            m2.extents.em_height()
        );
        // Same advance_fu; aspect drops by 1/1.5 because the cell is 1.5x taller.
        assert_eq!(m1.advance_fu, m2.advance_fu);
        assert!(((m1.aspect / m2.aspect) - 1.5).abs() < 1e-4);
        assert_ne!(a1.glyph(a1.default_family(), Face::Regular, 'A'), 0);
        assert_ne!(a2.glyph(a2.default_family(), Face::Regular, 'A'), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_monospace_fonts_resolve_and_encode_faces() {
        let dir = assets_fonts_dir();
        // Menlo.ttc is a TrueType Collection with Regular/Bold/Italic/BoldItalic face indices.
        let menlo_chain =
            resolve_family_chain(&dir, "Menlo", 1.0).expect("Menlo installed on macOS");
        assert!(
            menlo_chain[0].bold.is_some(),
            "Menlo should resolve Bold from Menlo.ttc"
        );
        assert!(
            menlo_chain[0].italic.is_some(),
            "Menlo should resolve Italic from Menlo.ttc"
        );
        let mut atlas = FontAtlas::load(&menlo_chain).expect("load Menlo FontAtlas");
        let fam = atlas.default_family();
        let reg_a = atlas.glyph(fam, Face::Regular, 'A');
        let bold_a = atlas.glyph(fam, Face::Bold, 'A');
        let ital_a = atlas.glyph(fam, Face::Italic, 'A');
        assert_ne!(reg_a, 0);
        assert_ne!(bold_a, 0);
        assert_ne!(ital_a, 0);
        assert_ne!(
            reg_a, bold_a,
            "Menlo Regular and Bold must allocate distinct slots"
        );
        assert_ne!(
            reg_a, ital_a,
            "Menlo Regular and Italic must allocate distinct slots"
        );

        // SF Mono (.SF NS Mono variable TTF + separate italic file) and Monaco also resolve.
        let sf = resolve_family_chain(&dir, "SF Mono", 1.0).expect("SF Mono installed on macOS");
        let mut sf_atlas = FontAtlas::load(&sf).expect("load SF Mono FontAtlas");
        assert_ne!(
            sf_atlas.glyph(sf_atlas.default_family(), Face::Regular, 'M'),
            0
        );
        assert_ne!(
            sf_atlas.glyph(sf_atlas.default_family(), Face::Bold, 'M'),
            0
        );

        let monaco = resolve_family_chain(&dir, "Monaco", 1.0).expect("Monaco installed on macOS");
        let mut monaco_atlas = FontAtlas::load(&monaco).expect("load Monaco FontAtlas");
        assert_ne!(
            monaco_atlas.glyph(monaco_atlas.default_family(), Face::Regular, 'M'),
            0
        );
    }

    #[test]
    fn lazy_default_chain_defers_fallbacks_and_sibling_families_matching_eager_curves() {
        let dir = assets_fonts_dir();
        let eager_specs = crate::default_font_chain(&dir);
        let lazy_specs = crate::default_font_chain_lazy(&dir, crate::MONASPACE_NEON_FAMILY);

        let mut eager = FontAtlas::load(&eager_specs).expect("eager load");
        let mut lazy = FontAtlas::load(&lazy_specs).expect("lazy load");

        // All 14 font entries are registered, but only Monaspace Neon's 4 faces are loaded at startup.
        assert_eq!(lazy.font_count(), eager.font_count());
        assert_eq!(lazy.loaded_font_count(), 4);
        assert!(eager.loaded_font_count() > lazy.loaded_font_count());

        let neon_e = eager.family_id(crate::MONASPACE_NEON_FAMILY).unwrap();
        let neon_l = lazy.family_id(crate::MONASPACE_NEON_FAMILY).unwrap();

        // ASCII + box sprites stay in Monaspace Neon and load zero fallback/sibling fonts.
        for ch in ['A', 'z', '0', '╭', '█'] {
            let se = eager.glyph(neon_e, Face::Regular, ch);
            let sl = lazy.glyph(neon_l, Face::Regular, ch);
            assert_eq!(eager.slot_curves(se), lazy.slot_curves(sl));
        }
        assert_eq!(lazy.loaded_font_count(), 4);

        // A Nerd Font PUA glyph misses Monaspace Neon and lazily loads MesloLGS NF Mono.
        let nerd_e = eager.glyph(neon_e, Face::Regular, '\u{F021}');
        let nerd_l = lazy.glyph(neon_l, Face::Regular, '\u{F021}');
        assert_ne!(nerd_l, 0);
        assert_eq!(eager.slot_curves(nerd_e), lazy.slot_curves(nerd_l));
        assert_eq!(lazy.loaded_font_count(), 5);

        // Switching to Cousine lazily loads Cousine on demand and matches eager curves bit-for-bit.
        let cous_e = eager.family_id(crate::DEFAULT_FONT_FAMILY).unwrap();
        let cous_l = lazy.family_id(crate::DEFAULT_FONT_FAMILY).unwrap();
        let ce = eager.glyph(cous_e, Face::Bold, 'g');
        let cl = lazy.glyph(cous_l, Face::Bold, 'g');
        assert_eq!(eager.slot_curves(ce), lazy.slot_curves(cl));
        assert!(lazy.loaded_font_count() >= 7);
    }

    #[test]
    fn collection_fallback_cache_reads_each_candidate_at_most_once_across_500_uncovered_codepoints()
    {
        let dir = assets_fonts_dir();
        let cousine = dir.join("Cousine-Regular.ttf");
        let dejavu = dir.join("DejaVuSans.ttf");
        let meslo = dir.join("MesloLGS-NF-Mono.ttf");
        let missing = dir.join("NonexistentFallback.ttc");
        let paths = vec![cousine.clone(), dejavu.clone(), meslo.clone(), missing];

        // Mark Cousine already loaded: standalone single-face `.ttf` must be skipped without disk I/O.
        let mut already_loaded = HashSet::new();
        already_loaded.insert((cousine, 0));

        let mut cache = CollectionFallbackCache::new();

        // Probe 600+ uncovered codepoints across rare astral blocks, PUA, and non-characters.
        let mut probed = 0usize;
        for cp in (0x1FA80u32..0x1FC00u32)
            .chain(0x10340..0x10390)
            .chain(0xE000..0xE050)
            .chain(0x10_FF00..0x10_FF80)
        {
            assert!(
                cache.find_in_paths(&paths, cp, &already_loaded).is_none(),
                "expected miss for U+{cp:04X}"
            );
            probed += 1;
        }
        assert!(probed > 500);

        // Only DejaVuSans, MesloLGS, and the single ENOENT attempt may touch disk: at most 3
        // reads total across 600+ probes, and ZERO reads of already-loaded Cousine-Regular.ttf.
        assert_eq!(
            cache.disk_reads(),
            3,
            "each uncached candidate file must be read at most once across 600+ misses"
        );

        // Now probe a covered codepoint from DejaVuSans (e.g. 'Ж' U+0416 or '∑' U+2211):
        // triggers 1 read to hand live bytes (since unused miss bytes were dropped via Weak).
        let hit1 = cache
            .find_in_paths(&paths, '∑' as u32, &already_loaded)
            .expect("DejaVuSans covers U+2211");
        assert_eq!(hit1.path, dejavu);
        assert!(hit1.cmap.is_some());
        assert_eq!(cache.disk_reads(), 4);

        // While `hit1.bytes` stays alive (as in a live FontAtlas), a second lookup against the
        // same file upgrades the `Weak<[u8]>` with ZERO additional disk reads.
        let hit2 = cache
            .find_in_paths(&paths, '∫' as u32, &already_loaded)
            .expect("DejaVuSans covers U+222B");
        assert!(Arc::ptr_eq(&hit1.bytes, &hit2.bytes));
        assert_eq!(cache.disk_reads(), 4);
    }

    #[test]
    fn os_fallback_ineligible_skips_pua_nonchars_and_controls_while_allowing_scripts() {
        for cp in [
            0x0000, 0x001F, 0x0020, 0x007F, 0x00A0, 0x200D, 0xD800, 0xE000, 0xF8FF, 0xFDD0, 0xFDEF,
            0xFE0F, 0xFFFE, 0xFFFF, 0x1FFFE, 0xE0020, 0xE0100, 0xF0000, 0x10_FFFD, 0x10_FFFF,
        ] {
            assert!(
                is_os_fallback_ineligible(cp),
                "U+{cp:04X} should be ineligible for OS fallback probing"
            );
        }
        for cp in [
            'A' as u32,
            '漢' as u32,
            '한' as u32,
            'क' as u32,
            'ع' as u32,
            '∑' as u32,
            0x1D400, // Mathematical Bold Capital A
            0x1FA8B, // Eligible astral symbol (handled by fast cache/bitset)
        ] {
            assert!(
                !is_os_fallback_ineligible(cp),
                "U+{cp:04X} must remain eligible for OS fallback probing"
            );
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "android")))]
    #[test]
    fn linux_fc_index_parses_variable_weights_ranges_and_rejects_uncovered_in_bitset() {
        let sample = "\
/usr/share/fonts/test/TestSerif-Regular.ttf\t0\t80\t0\t4e00-4e50 6f22\n\
/usr/share/fonts/test/TestSans-Bold.ttf\t0\t200\t0\t4e00-9fff\n\
/usr/share/fonts/test/TestSans-Italic.ttf\t0\t[0 210]\t100\t4e00-9fff\n\
/usr/share/fonts/test/TestSans-VF.ttf\t1\t[0 210]\t0\t4e00-9fff 20000-20010\n\
/usr/share/fonts/test/NotAFont.pfb\t0\t80\t0\t4e00-9fff\n";
        let idx = LinuxFcFallbackIndex::parse_fc_list_output(sample);
        assert!(idx.may_cover(0x4E2D));
        assert!(idx.may_cover(0x20005));
        assert!(!idx.may_cover(0x1FA8B));
        assert!(!idx.may_cover(0x3000));

        let empty = HashSet::new();
        let cands: Vec<_> = idx.candidates_for(0x4E2D, &empty).collect();
        // Variable upright sans covering Regular (80 in [0 210]) ranks ahead of Serif, Bold, Italic.
        assert_eq!(
            cands[0],
            (Path::new("/usr/share/fonts/test/TestSans-VF.ttf"), 1)
        );
        assert_eq!(
            cands[1],
            (Path::new("/usr/share/fonts/test/TestSerif-Regular.ttf"), 0)
        );
        assert_eq!(
            cands[2],
            (Path::new("/usr/share/fonts/test/TestSans-Bold.ttf"), 0)
        );
        assert_eq!(
            cands[3],
            (Path::new("/usr/share/fonts/test/TestSans-Italic.ttf"), 0)
        );
        assert_eq!(cands.len(), 4, "non-TTF/OTF .pfb entry must be ignored");

        // Skipping already_loaded excludes the top face cleanly.
        let mut loaded = HashSet::new();
        loaded.insert((PathBuf::from("/usr/share/fonts/test/TestSans-VF.ttf"), 1));
        let next: Vec<_> = idx.candidates_for(0x4E2D, &loaded).collect();
        assert_eq!(
            next[0],
            (Path::new("/usr/share/fonts/test/TestSerif-Regular.ttf"), 0)
        );
    }

    #[test]
    fn bundled_noto_sans_variable_parses_with_skrifa_and_supports_weight_instances() {
        let fonts_dir = assets_fonts_dir();
        for filename in ["NotoSans-Variable.ttf", "NotoSans-Italic-Variable.ttf"] {
            let path = fonts_dir.join(filename);
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
            let face = FontRef::from_index(&bytes, 0)
                .unwrap_or_else(|err| panic!("skrifa failed to parse {filename}: {err}"));

            let weight_axis = face
                .axes()
                .iter()
                .find(|axis| axis.tag() == Tag::new(b"wght"))
                .unwrap_or_else(|| panic!("{filename} must expose a wght variation axis"));
            assert!(
                weight_axis.min_value() <= 100.0 && weight_axis.max_value() >= 900.0,
                "{filename} wght range should cover 100..=900, got {}..={}",
                weight_axis.min_value(),
                weight_axis.max_value()
            );
            assert!(
                face.table_data(Tag::new(b"GSUB")).is_some(),
                "{filename} must carry GSUB table"
            );
            assert!(
                face.table_data(Tag::new(b"GPOS")).is_some(),
                "{filename} must carry GPOS table"
            );
        }

        // Load Regular (400), Medium (500), SemiBold (600), and Bold (700) instances through
        // FontAtlas and verify distinct Slug curve geometry across weights and upright vs italic.
        let mut curves_by_weight = Vec::new();
        for optical_weight in [400.0f32, 500.0, 600.0, 700.0] {
            let spec =
                crate::noto_sans_family_spec(&fonts_dir).with_weight_override(optical_weight);
            let mut atlas =
                FontAtlas::load(std::slice::from_ref(&spec)).expect("load Noto Sans Variable");
            let family = atlas
                .family_id(NOTO_SANS_FAMILY)
                .expect("noto-sans family registered");
            let regular_slot = atlas.glyph(family, Face::Regular, 'A');
            let italic_slot = atlas.glyph(family, Face::Italic, 'A');
            let bold_slot = atlas.glyph(family, Face::Bold, 'A');
            let bold_italic_slot = atlas.glyph(family, Face::BoldItalic, 'A');
            assert_ne!(regular_slot, 0);
            assert_ne!(italic_slot, 0);
            assert_ne!(bold_slot, 0);
            assert_ne!(bold_italic_slot, 0);

            let regular_curves = atlas.slot_curves(regular_slot).to_vec();
            let italic_curves = atlas.slot_curves(italic_slot).to_vec();
            assert!(!regular_curves.is_empty());
            assert_ne!(
                regular_curves, italic_curves,
                "upright and italic Noto Sans Variable must differ at wght={optical_weight}"
            );
            curves_by_weight.push((optical_weight, regular_curves));
        }

        for pair in curves_by_weight.windows(2) {
            let (weight_a, curves_a) = &pair[0];
            let (weight_b, curves_b) = &pair[1];
            assert_ne!(
                curves_a, curves_b,
                "Noto Sans Variable outlines must vary between wght={weight_a} and wght={weight_b}"
            );
        }
    }

    #[test]
    fn resolve_ui_sans_supports_bundled_default_system_fallback_and_custom_override() {
        let fonts_dir = assets_fonts_dir();

        // Default (`None` or blank) resolves bundled Noto Sans Variable with all four faces.
        for default_request in [
            None,
            Some(""),
            Some("   "),
            Some("noto-sans"),
            Some("Noto Sans"),
        ] {
            let spec = resolve_ui_sans_family_spec(&fonts_dir, default_request)
                .unwrap_or_else(|err| panic!("request {default_request:?} failed: {err}"));
            assert_eq!(spec.family.as_deref(), Some(NOTO_SANS_FAMILY));
            assert!(spec.bold.is_some());
            assert!(spec.italic.is_some());
            assert!(spec.bold_italic.is_some());
        }

        // Explicit missing family returns FamilyNotFound.
        let err =
            resolve_ui_sans_family_spec(&fonts_dir, Some("NoSuchUiSansFamilyXYZ999")).unwrap_err();
        assert!(matches!(err, FontError::FamilyNotFound(_)), "got {err}");

        // Explicit bundled override resolves deterministically on every host.
        let explicit_noto = resolve_ui_sans_family_spec(&fonts_dir, Some("noto-sans"))
            .expect("explicit bundled noto-sans override must resolve");
        assert_eq!(explicit_noto.family.as_deref(), Some(NOTO_SANS_FAMILY));

        // Without bundled fonts in the target directory, resolution falls back cleanly to
        // installed OS system sans fonts from DEFAULT_SYSTEM_SANS_FAMILIES (must succeed whenever
        // at least one default OS sans family is installed on this host).
        let empty_directory = std::env::temp_dir().join(format!(
            "glyph_font_empty_ui_sans_probe_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&empty_directory);
        let host_has_default_system_sans = crate::DEFAULT_SYSTEM_SANS_FAMILIES
            .iter()
            .any(|family| resolve_system_family_spec(family).is_some());
        if host_has_default_system_sans {
            let system_sans = resolve_ui_sans_family_spec(&empty_directory, None)
                .expect("installed OS system sans must resolve when bundled dir is empty");
            let mut atlas = FontAtlas::load(std::slice::from_ref(&system_sans))
                .expect("load OS system sans fallback");
            let family = atlas.default_family();
            assert_ne!(atlas.glyph(family, Face::Regular, 'A'), 0);

            // Also verify resolve_ui_sans_family_chain works against an unbundled directory
            // (omitting missing bundled fallback files rather than failing to load).
            let system_chain =
                resolve_ui_sans_family_chain(&empty_directory, None, Some(500.0), 1.0)
                    .expect("resolve_ui_sans_family_chain without bundled assets");
            assert_eq!(system_chain.len(), 1);
            let mut chain_atlas = FontAtlas::load(&system_chain).expect("load system sans chain");
            assert_ne!(
                chain_atlas.glyph(chain_atlas.default_family(), Face::Regular, 'A'),
                0
            );
        } else {
            let missing_error = resolve_ui_sans_family_spec(&empty_directory, None).unwrap_err();
            assert!(matches!(missing_error, FontError::FamilyNotFound(_)));
        }
        let _ = std::fs::remove_dir(&empty_directory);

        // Requesting an installed non-Noto OS sans family explicitly against `assets/fonts`
        // MUST override the bundled Noto Sans Variable default with the OS font.
        let installed_non_noto = [
            "DejaVu Sans",
            "Liberation Sans",
            "Inter",
            "SF Pro Text",
            "Arial",
        ]
        .into_iter()
        .find(|candidate| resolve_system_family_spec(candidate).is_some());
        if let Some(candidate) = installed_non_noto {
            let override_spec = resolve_ui_sans_family_spec(&fonts_dir, Some(candidate))
                .unwrap_or_else(|error| {
                    panic!(
                        "installed OS sans '{candidate}' must override bundled Noto Sans: {error}"
                    )
                });
            assert_eq!(
                normalize_family_key(override_spec.family.as_deref().unwrap_or("")),
                normalize_family_key(candidate)
            );
            let mut atlas = FontAtlas::load(std::slice::from_ref(&override_spec))
                .expect("load explicit OS sans override");
            assert_ne!(atlas.glyph(atlas.default_family(), Face::Regular, 'A'), 0);
        }

        // Bundled chain includes bundled fallbacks lazily alongside Noto Sans Variable.
        let bundled_chain = resolve_ui_sans_family_chain(&fonts_dir, None, Some(500.0), 1.1)
            .expect("resolve bundled UI sans chain");
        assert_eq!(bundled_chain.len(), 3);
        assert_eq!(bundled_chain[0].family.as_deref(), Some(NOTO_SANS_FAMILY));
        assert!(bundled_chain[1].lazy);
        assert!(bundled_chain[2].lazy);
        let mut bundled_atlas = FontAtlas::load(&bundled_chain).expect("load bundled UI sans");
        let noto_family = bundled_atlas
            .family_id(NOTO_SANS_FAMILY)
            .expect("noto-sans family");
        assert_ne!(bundled_atlas.glyph(noto_family, Face::Regular, 'g'), 0);
    }

    #[test]
    fn font_chain_builder_preserves_default_monospace_chain_and_adds_optional_lazy_ui_sans() {
        let fonts_dir = assets_fonts_dir();

        // Default builder (UI sans not enabled) keeps the exact default monospace chain untouched.
        let (baseline_atlas, baseline_family, baseline_ui_sans) = crate::FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .build_with_ui_sans()
            .expect("baseline FontChainBuilder");
        assert_eq!(baseline_atlas.font_count(), 14);
        assert_eq!(baseline_atlas.loaded_font_count(), 4);
        assert_eq!(
            baseline_family,
            baseline_atlas
                .family_id(crate::MONASPACE_NEON_FAMILY)
                .expect("monaspace-neon")
        );
        assert_eq!(baseline_ui_sans, None);

        // Enabling UI sans appends Noto Sans Variable lazily without loading extra fonts at boot
        // or shifting any existing monospace/fallback indices.
        let (mut regular_atlas, regular_monospace_family, regular_ui_sans_family) =
            crate::FontChainBuilder::new()
                .fonts_dir(&fonts_dir)
                .include_ui_sans(true)
                .build_with_ui_sans()
                .expect("FontChainBuilder with default UI sans");
        assert_eq!(regular_monospace_family, baseline_family);
        assert_eq!(
            regular_atlas.loaded_font_count(),
            4,
            "UI sans must stay lazy at startup"
        );
        let regular_ui_sans_family = regular_ui_sans_family.expect("UI sans family registered");
        assert_ne!(regular_ui_sans_family, regular_monospace_family);
        let regular_slot = regular_atlas.glyph(regular_ui_sans_family, Face::Regular, 'A');
        assert_ne!(regular_slot, 0);
        assert_ne!(
            regular_atlas.glyph(regular_ui_sans_family, Face::Italic, 'A'),
            0
        );
        assert_ne!(
            regular_atlas.glyph(regular_ui_sans_family, Face::Bold, 'A'),
            0
        );

        // Optical weight override actually alters the resolved Noto Sans Variable curves.
        let (mut medium_atlas, medium_monospace_family, medium_ui_sans_family) =
            crate::FontChainBuilder::new()
                .fonts_dir(&fonts_dir)
                .optional_ui_sans_family(None)
                .ui_sans_weight_override(Some(500.0))
                .build_with_ui_sans()
                .expect("FontChainBuilder with medium UI sans");
        assert_eq!(medium_monospace_family, baseline_family);
        let medium_ui_sans_family = medium_ui_sans_family.expect("UI sans family registered");
        let medium_slot = medium_atlas.glyph(medium_ui_sans_family, Face::Regular, 'A');
        assert_ne!(medium_slot, 0);
        assert_ne!(
            regular_atlas.slot_curves(regular_slot),
            medium_atlas.slot_curves(medium_slot),
            "ui_sans_weight_override(500.0) must produce distinct curves from default weight 400.0"
        );

        // Unknown custom UI sans family degrades gracefully to bundled Noto Sans Variable.
        let (fallback_atlas, _, fallback_ui_sans) = crate::FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .ui_sans_family("NoSuchUiSansFamilyXYZ999")
            .build_with_ui_sans()
            .expect("unknown custom UI sans should degrade gracefully");
        assert_eq!(fallback_ui_sans, fallback_atlas.family_id(NOTO_SANS_FAMILY));
    }
}
