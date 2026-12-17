//! Pure-Rust link, file-reference, and OAuth loopback callback parser shared across Stage and
//! TinyTab (zero I/O, zero GPU, zero regex crate dependencies).
//!
//! Handles `OSC 8` URI classification, plain-text URLs (`http(s)://`, `file://`, `mailto:`),
//! relative and absolute file references with optional `:line[:col]` or `#L10[-L20]` locations,
//! lexical path resolution against `OSC 7` / plain `cwd`, and OAuth loopback callback detection
//! (`localhost`, `127.0.0.1`, `[::1]` on unprivileged ports `>= 1024`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::markdown::DocumentMode;

/// Default soft file size limit loaded into a File / Markdown Viewer modal (`2 MiB`).
pub const MAX_VIEWER_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Hard confirmed file size ceiling for bounded remote file reads (`8 MiB`, matching `OP_READ_FILE`).
pub const MAX_VIEWER_FILE_CEILING_BYTES: u64 = 8 * 1024 * 1024;

/// Whether a resolved link came from the local machine or a remote host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkOrigin {
    Local,
    Remote { host: String },
}

/// Classifies a host string as [`LinkOrigin::Local`] or [`LinkOrigin::Remote`].
///
/// Treats empty hosts, `"local"`, loopback addresses (`127.0.0.1`, `::1`, `[::1]`, `localhost`),
/// and any hostname matching `local_hostname` (via [`is_same_host`]) as local.
#[must_use]
pub fn origin_for_host(host: &str, local_hostname: Option<&str>) -> LinkOrigin {
    let h = host.trim();
    if h.is_empty()
        || h.eq_ignore_ascii_case("local")
        || h.eq_ignore_ascii_case("localhost")
        || h == "127.0.0.1"
        || h == "::1"
        || h == "[::1]"
        || local_hostname.is_some_and(|local| !local.is_empty() && is_same_host(h, local))
    {
        return LinkOrigin::Local;
    }
    LinkOrigin::Remote { host: h.to_owned() }
}

/// Validated text/Markdown document ready for a File Viewer modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedViewerFile {
    pub path: PathBuf,
    pub title: String,
    pub subtitle: String,
    pub mode: DocumentMode,
    pub text: String,
}

/// Chooses [`DocumentMode::Markdown`] for `.md`/`.markdown`/`.mdx` paths and
/// [`DocumentMode::PlainText`] for all other source/text files.
#[must_use]
pub fn detect_document_mode(path: &Path) -> DocumentMode {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("md" | "markdown" | "mdx") => DocumentMode::Markdown,
        _ => DocumentMode::PlainText,
    }
}

/// Extracts a human-friendly viewer title: first `# ` heading outside YAML frontmatter and fenced
/// code blocks for Markdown documents (when present), otherwise the file basename or `"File"`.
#[must_use]
pub fn document_title(path: &Path, mode: DocumentMode, text: &str) -> String {
    if mode == DocumentMode::Markdown {
        let mut lines = text.lines().take(32).peekable();
        // Skip optional leading YAML frontmatter (`--- ... ---`).
        if lines.peek().is_some_and(|l| l.trim() == "---") {
            lines.next();
            for l in lines.by_ref() {
                if matches!(l.trim(), "---" | "...") {
                    break;
                }
            }
        }
        let mut in_fence = false;
        for line in lines {
            let trimmed = line.trim();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("# ") {
                let title = crate::markdown::clean_inline_markdown(rest.trim());
                if !title.is_empty() {
                    return title;
                }
            }
        }
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("File")
        .to_owned()
}

/// Human-friendly IEC byte size formatting (`890 B`, `412 KiB`, `2.0 MiB`).
#[must_use]
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Validates bounded file bytes for text/Markdown viewing (rejecting oversized payloads, NUL bytes,
/// and invalid UTF-8).
pub fn decode_viewer_text_bounded(
    path: &Path,
    bytes: Vec<u8>,
    max_bytes: u64,
) -> Result<String, String> {
    let cap = max_bytes.min(MAX_VIEWER_FILE_CEILING_BYTES);
    if bytes.len() as u64 > cap {
        return Err(format!(
            "{} exceeds {} viewer limit",
            path.display(),
            format_byte_size(cap)
        ));
    }
    if bytes.contains(&0) {
        return Err(format!(
            "{} appears to be a binary file (contains NUL bytes)",
            path.display()
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        format!(
            "{} is not valid UTF-8 text (binary file cannot be previewed)",
            path.display()
        )
    })
}

/// Validates bounded file bytes against the default 2 MiB preview cap (`MAX_VIEWER_FILE_BYTES`).
pub fn decode_viewer_text(path: &Path, bytes: Vec<u8>) -> Result<String, String> {
    decode_viewer_text_bounded(path, bytes, MAX_VIEWER_FILE_BYTES)
}

/// Validates raw bytes and constructs a [`LoadedViewerFile`] with file-basename title, full-path
/// subtitle, and [`DocumentMode`] (callers that prefer a Markdown `# ` heading title can pass the
/// loaded fields to [`document_title`]).
pub fn loaded_viewer_file(path: PathBuf, bytes: Vec<u8>) -> Result<LoadedViewerFile, String> {
    let text = decode_viewer_text(&path, bytes)?;
    let title = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("File")
        .to_owned();
    let subtitle = path.display().to_string();
    let mode = detect_document_mode(&path);
    Ok(LoadedViewerFile {
        path,
        title,
        subtitle,
        mode,
        text,
    })
}

/// Extensible remote file fetcher for viewing files on linked remote hosts.
pub trait RemoteFileFetcher: Send + Sync {
    /// Fetch up to `max_bytes` of `path` from remote `host`.
    fn fetch_file(&self, host: &str, path: &str, max_bytes: u64) -> Result<Vec<u8>, String>;
}

/// Default offline/unconfigured remote file fetcher that surfaces an actionable host notice.
pub struct DefaultRemoteFileFetcher;

impl RemoteFileFetcher for DefaultRemoteFileFetcher {
    fn fetch_file(&self, host: &str, path: &str, _max_bytes: u64) -> Result<Vec<u8>, String> {
        Err(format!(
            "Remote file on {host}:{path} — remote preview fetch is not configured"
        ))
    }
}

/// Parsed file path reference with optional source location and remote host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRefTarget {
    /// File path without `:line[:col]` or `#L...` suffix.
    pub path: String,
    /// Optional 1-based starting line number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// Optional 1-based column number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// Optional 1-based ending line number (e.g. `#L10-L20`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// Optional host parsed from `file://<host>/...` (omitted when empty or `localhost`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Safe, classified link destination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkKind {
    /// `http://` or `https://` web URL.
    WebUrl(String),
    /// Local or remote file reference (`file://`, `/abs`, `~/`, `./`, `../`, `dir/file.ext`).
    FileRef(FileRefTarget),
    /// `mailto:user@domain` address.
    Mailto(String),
}

/// One detected link span inside a UTF-8 string.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedLink {
    pub byte_start: usize,
    pub byte_end: usize,
    pub raw: String,
    pub kind: LinkKind,
}

/// Lexically resolved file path (pure string normalization; performs no filesystem I/O).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedFilePath {
    pub path: String,
    pub is_absolute: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// How an OAuth / local-callback loopback endpoint was discovered in a URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopbackKind {
    /// The URL itself targets `http(s)://(localhost|127.0.0.1|[::1]):<port>/...`.
    DirectLoopback,
    /// A query parameter (`redirect_uri`, `callback`, etc.) targets loopback on `<port>`.
    OAuthRedirectParam,
}

/// Validated unprivileged (`port >= 1024`) loopback callback endpoint inside a URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopbackAuthTarget {
    pub kind: LoopbackKind,
    /// Normalized loopback host (`"localhost"`, `"127.0.0.1"`, or `"::1"`).
    pub host: String,
    /// Unprivileged TCP port (`>= 1024`).
    pub port: u16,
    /// Direct URL or percent-decoded callback URL.
    pub callback_url: String,
    /// Query parameter name when `kind == LoopbackKind::OAuthRedirectParam`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param_name: Option<String>,
}

const BLOCKED_SCHEMES: &[&str] = &[
    "javascript:",
    "data:",
    "vbscript:",
    "blob:",
    "about:",
    "chrome:",
    "view-source:",
];

const OAUTH_REDIRECT_PARAMS: &[&str] = &[
    "redirect_uri",
    "redirect_url",
    "callback",
    "callback_uri",
    "return_to",
];

const EXTENSIONLESS_FILENAMES: &[&str] = &[
    "Makefile",
    "Dockerfile",
    "Containerfile",
    "Justfile",
    "Vagrantfile",
    "Gemfile",
    "Rakefile",
    "LICENSE",
    "README",
    "CHANGELOG",
    "AGENTS",
];

fn has_control_or_nul(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn is_blocked_scheme(trimmed: &str) -> bool {
    BLOCKED_SCHEMES
        .iter()
        .any(|scheme| starts_with_ignore_ascii_case(trimmed, scheme))
}

fn has_unknown_uri_scheme(trimmed: &str) -> bool {
    let Some(colon) = trimmed.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let scheme = &trimmed[..colon];
    // Reject `file.rs:42` (contains `.` or `/`), accept RFC 3986 scheme tokens like `ftp:`, `ssh:`.
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return false;
    }
    // Single-letter Windows drive prefix or `foo.rs:10` is not a URI scheme unless followed by `//`.
    let rest = &trimmed[colon + 1..];
    if rest.starts_with("//") {
        return true;
    }
    // Plain `scheme:opaque` (not digits like `Makefile:10` and no `.` in scheme).
    !scheme.contains('.') && !rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

/// Percent-decode a UTF-8 URI component (leaving invalid `%` sequences literal).
#[must_use]
pub fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Classify a URI or file reference (such as an `OSC 8` hyperlink or Markdown `[label](target)`).
///
/// Strictly rejects control characters, NUL bytes, and unsafe schemes (`javascript:`, `data:`,
/// `vbscript:`, etc.).
#[must_use]
pub fn classify_uri(raw: &str) -> Option<LinkKind> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_control_or_nul(trimmed) || is_blocked_scheme(trimmed) {
        return None;
    }

    if starts_with_ignore_ascii_case(trimmed, "http://")
        || starts_with_ignore_ascii_case(trimmed, "https://")
    {
        if trimmed.contains(char::is_whitespace) {
            return None;
        }
        let sep = trimmed.find("://")?;
        let after = &trimmed[sep + 3..];
        let host_end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let host_port = &after[..host_end];
        if host_port.is_empty() {
            return None;
        }
        return Some(LinkKind::WebUrl(trimmed.to_owned()));
    }

    if starts_with_ignore_ascii_case(trimmed, "mailto:") {
        let addr = &trimmed["mailto:".len()..];
        let (local, domain) = addr.split_once('@')?;
        let domain_only = domain.split('?').next().unwrap_or(domain);
        if local.is_empty()
            || domain_only.is_empty()
            || !domain_only.contains('.')
            || addr.contains(char::is_whitespace)
        {
            return None;
        }
        return Some(LinkKind::Mailto(trimmed.to_owned()));
    }

    if starts_with_ignore_ascii_case(trimmed, "file://") {
        return parse_file_uri(trimmed).map(LinkKind::FileRef);
    }

    if has_unknown_uri_scheme(trimmed) {
        return None;
    }

    parse_file_ref_str(trimmed, true).map(LinkKind::FileRef)
}

fn is_valid_file_uri_host(host: &str) -> bool {
    !host.is_empty()
        && host != "."
        && host != ".."
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Return `true` when `host` identifies the same machine as `local_host` (or `"localhost"`).
///
/// Matches case-insensitively on the full name or on the short host label before the first `.`
/// (e.g. `workstation.local` and `workstation`), while returning `false` for empty or foreign
/// hostnames.
#[must_use]
pub fn is_same_host(host: &str, local_host: &str) -> bool {
    let h = host.trim();
    if h.is_empty() {
        return false;
    }
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let local = local_host.trim();
    if local.is_empty() {
        return false;
    }
    if h.eq_ignore_ascii_case(local) {
        return true;
    }
    let short_h = h.split('.').next().unwrap_or("");
    let short_local = local.split('.').next().unwrap_or("");
    !short_h.is_empty() && short_h.eq_ignore_ascii_case(short_local)
}

fn parse_file_uri(uri: &str) -> Option<FileRefTarget> {
    let rest = &uri["file://".len()..];
    if rest.is_empty() {
        return None;
    }
    let (host, path_and_loc) = if rest.starts_with('/') {
        (None, rest)
    } else {
        let slash = rest.find('/')?;
        let h = &rest[..slash];
        let host = if h.is_empty() || h.eq_ignore_ascii_case("localhost") {
            None
        } else if is_valid_file_uri_host(h) {
            Some(h.to_owned())
        } else {
            return None;
        };
        (host, &rest[slash..])
    };
    let (path_raw, line, col, end_line) = split_location_suffix(path_and_loc);
    let decoded = percent_decode(path_raw);
    if decoded.is_empty() || has_control_or_nul(&decoded) {
        return None;
    }
    Some(FileRefTarget {
        path: decoded,
        line,
        col,
        end_line,
        host,
    })
}

fn parse_u32_pos(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok().filter(|&n| n >= 1)
}

/// Split optional `#L10[-L20]` or `:line[:col]` location suffix from a file reference.
fn split_location_suffix(raw: &str) -> (&str, Option<u32>, Option<u32>, Option<u32>) {
    // 1. `#L10`, `#L10-L20`, `#L10-20`
    if let Some((base, frag)) = raw.rsplit_once('#') {
        if !base.is_empty() {
            if let Some(after_l) = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')) {
                if let Some((s_str, e_str)) = after_l.split_once('-') {
                    let e_clean = e_str
                        .strip_prefix('L')
                        .or_else(|| e_str.strip_prefix('l'))
                        .unwrap_or(e_str);
                    if let (Some(start), Some(end)) = (parse_u32_pos(s_str), parse_u32_pos(e_clean))
                    {
                        return (base, Some(start), None, Some(end));
                    }
                } else if let Some(start) = parse_u32_pos(after_l) {
                    return (base, Some(start), None, None);
                }
            }
        }
    }

    // 2. `:line:col` or `:line`
    if let Some((before_last, last)) = raw.rsplit_once(':') {
        if let Some(last_num) = parse_u32_pos(last) {
            if let Some((base, mid)) = before_last.rsplit_once(':') {
                if !base.is_empty() {
                    if let Some(line_num) = parse_u32_pos(mid) {
                        return (base, Some(line_num), Some(last_num), None);
                    }
                }
            }
            if !before_last.is_empty() {
                return (before_last, Some(last_num), None, None);
            }
        }
    }

    (raw, None, None, None)
}

fn has_valid_file_extension(basename: &str) -> bool {
    if EXTENSIONLESS_FILENAMES.contains(&basename) {
        return true;
    }
    let Some((stem, ext)) = basename.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || ext.is_empty() || ext.len() > 10 {
        return false;
    }
    if !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    // Reject all-digit extensions (`HTTP/1.1`, `v1/2.3`) so version ratios never false-positive.
    ext.bytes().any(|b| b.is_ascii_alphabetic())
}

fn is_valid_path_chars(path: &str) -> bool {
    !path.is_empty()
        && !has_control_or_nul(path)
        && !path
            .bytes()
            .any(|b| matches!(b, b' ' | b'\t' | b'<' | b'>' | b'"' | b'`' | b'|'))
}

fn parse_file_ref_str(raw: &str, allow_bare_filename_without_loc: bool) -> Option<FileRefTarget> {
    if raw.is_empty() || has_control_or_nul(raw) {
        return None;
    }
    let (path, line, col, end_line) = split_location_suffix(raw);
    if !is_valid_path_chars(path) {
        return None;
    }

    let has_loc = line.is_some();
    let explicit_prefix = path.starts_with('/')
        || path.starts_with("~/")
        || path.starts_with("./")
        || path.starts_with("../");

    if explicit_prefix {
        // Reject bare prefixes (`/`, `~/`, `./`, `../`) and C-style comments (`//...`, `/*...`).
        if matches!(path, "/" | "~/" | "./" | "../")
            || path.starts_with("//")
            || path.starts_with("/*")
        {
            return None;
        }
        let body = path
            .strip_prefix("~/")
            .or_else(|| path.strip_prefix("../"))
            .or_else(|| path.strip_prefix("./"))
            .or_else(|| path.strip_prefix('/'))
            .unwrap_or(path);
        if body.is_empty() || body.chars().all(|c| c == '/' || c == '.') {
            return None;
        }
        return Some(FileRefTarget {
            path: path.to_owned(),
            line,
            col,
            end_line,
            host: None,
        });
    }

    // Relative path with directory separator (e.g. `crates/glyph-ui/src/guide.rs:42`).
    if let Some((dir, base)) = path.rsplit_once('/') {
        if dir.is_empty() || base.is_empty() {
            return None;
        }
        // Reject numeric ratios like `1/2` or dates like `2026/12/16` or prose like `and/or`.
        if !has_valid_file_extension(base) {
            return None;
        }
        // First path segment cannot start with `.` other than explicit `./`/`../` handled above
        // unless it's a hidden config dir like `.github/workflows/ci.yml`.
        if !dir
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b'@'))
        {
            return None;
        }
        return Some(FileRefTarget {
            path: path.to_owned(),
            line,
            col,
            end_line,
            host: None,
        });
    }

    // Single-segment filename (e.g. `README.md:12` or `Makefile:10` in scan mode, or
    // `[notes](stage-guide.md)` / `[License](LICENSE)` in explicit Markdown link targets).
    if (has_loc || allow_bare_filename_without_loc) && has_valid_file_extension(path) {
        return Some(FileRefTarget {
            path: path.to_owned(),
            line,
            col,
            end_line,
            host: None,
        });
    }

    None
}

fn is_leading_boundary(text: &str, byte_idx: usize) -> bool {
    if byte_idx == 0 {
        return true;
    }
    let Some(prev) = text[..byte_idx].chars().next_back() else {
        return true;
    };
    prev.is_whitespace()
        || matches!(
            prev,
            '(' | '['
                | '{'
                | '<'
                | '\''
                | '"'
                | '`'
                | ','
                | ';'
                | '='
                | '|'
                | '*'
                | '\u{2018}'
                | '\u{201c}'
        )
}

fn scan_url_end(text: &str, start: usize) -> usize {
    let mut end = start;
    let mut parens = 0i32;
    let mut brackets = 0i32;
    for (rel, ch) in text[start..].char_indices() {
        if ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '"' | '`') {
            break;
        }
        match ch {
            '(' => parens += 1,
            ')' => {
                if parens == 0 {
                    break;
                }
                parens -= 1;
            }
            '[' => brackets += 1,
            ']' => {
                if brackets == 0 {
                    break;
                }
                brackets -= 1;
            }
            _ => {}
        }
        end = start + rel + ch.len_utf8();
    }
    trim_trailing_punct(text, start, end)
}

fn scan_blocked_scheme_end(text: &str, start: usize) -> usize {
    let mut end = start;
    let mut parens = 0i32;
    for (rel, ch) in text[start..].char_indices() {
        if ch.is_whitespace() || ch.is_control() {
            break;
        }
        if parens == 0 && matches!(ch, '<' | '>' | '"' | '`') {
            break;
        }
        match ch {
            '(' => parens += 1,
            ')' if parens > 0 => parens -= 1,
            _ => {}
        }
        end = start + rel + ch.len_utf8();
    }
    end
}

fn scan_token_end(text: &str, start: usize) -> usize {
    let mut end = start;
    for (rel, ch) in text[start..].char_indices() {
        if ch.is_whitespace()
            || ch.is_control()
            || matches!(
                ch,
                '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '`' | ',' | ';' | '|'
            )
        {
            break;
        }
        end = start + rel + ch.len_utf8();
    }
    trim_trailing_punct(text, start, end)
}

fn trim_trailing_punct(text: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        let Some(last) = text[start..end].chars().next_back() else {
            break;
        };
        if matches!(
            last,
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '`' | '>' | ')' | ']' | '}'
        ) {
            // Preserve balanced closing `)` or `]` inside URLs like `Rust_(programming_language)`.
            if last == ')' {
                let slice = &text[start..end];
                let opens = slice.bytes().filter(|&b| b == b'(').count();
                let closes = slice.bytes().filter(|&b| b == b')').count();
                if opens >= closes {
                    break;
                }
            }
            if last == ']' {
                let slice = &text[start..end];
                let opens = slice.bytes().filter(|&b| b == b'[').count();
                let closes = slice.bytes().filter(|&b| b == b']').count();
                if opens >= closes {
                    break;
                }
            }
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Scan `text` for clickable URLs (`http(s)://`, `file://`, `mailto:`) and file references
/// (`/abs`, `~/`, `./`, `../`, `dir/file.ext` with optional `:line[:col]` or `#L10[-L20]`),
/// returning sorted, non-overlapping [`DetectedLink`] spans.
#[must_use]
pub fn scan_links(text: &str) -> Vec<DetectedLink> {
    let mut out = Vec::new();
    let len = text.len();
    let mut i = 0usize;

    while i < len {
        let rest = &text[i..];

        // 1. Explicit URL schemes (`https://`, `http://`, `file://`, `mailto:`).
        let is_url_scheme = starts_with_ignore_ascii_case(rest, "https://")
            || starts_with_ignore_ascii_case(rest, "http://")
            || starts_with_ignore_ascii_case(rest, "file://")
            || starts_with_ignore_ascii_case(rest, "mailto:");
        if is_url_scheme && is_leading_boundary(text, i) {
            let end = scan_url_end(text, i);
            if end > i {
                let candidate = &text[i..end];
                if let Some(kind) = classify_uri(candidate) {
                    out.push(DetectedLink {
                        byte_start: i,
                        byte_end: end,
                        raw: candidate.to_owned(),
                        kind,
                    });
                    i = end;
                    continue;
                }
            }
        }

        // 2. Skip blocked schemes completely (until whitespace/delimiter) so payloads like
        // `data:text/plain;base64,/etc/passwd` or `javascript:open('/etc/passwd')` never leak an
        // inner FileRef match.
        if is_leading_boundary(text, i) && is_blocked_scheme(rest) {
            let end = scan_blocked_scheme_end(text, i);
            i = end.max(i + 1);
            continue;
        }

        // 3. File references at token boundaries.
        if is_leading_boundary(text, i) {
            let end = scan_token_end(text, i);
            if end > i {
                let candidate = &text[i..end];
                if !has_unknown_uri_scheme(candidate) {
                    if let Some(file_ref) = parse_file_ref_str(candidate, false) {
                        out.push(DetectedLink {
                            byte_start: i,
                            byte_end: end,
                            raw: candidate.to_owned(),
                            kind: LinkKind::FileRef(file_ref),
                        });
                        i = end;
                        continue;
                    }
                }
                // Advance cleanly past this non-link token if it had no inner boundary chars.
                let next_step = candidate
                    .char_indices()
                    .skip(1)
                    .find(|&(_, ch)| {
                        matches!(
                            ch,
                            '(' | '[' | '{' | '<' | '\'' | '"' | '`' | ',' | ';' | '=' | '|' | '*'
                        )
                    })
                    .map_or(end, |(rel, _)| i + rel);
                i = next_step.max(i + rest.chars().next().map_or(1, char::len_utf8));
                continue;
            }
        }

        i += rest.chars().next().map_or(1, char::len_utf8);
    }

    out
}

/// Return the [`DetectedLink`] covering UTF-8 `byte_idx` inside `text`, if any.
#[must_use]
pub fn link_at_byte(text: &str, byte_idx: usize) -> Option<DetectedLink> {
    if byte_idx >= text.len() {
        return None;
    }
    scan_links(text)
        .into_iter()
        .find(|link| byte_idx >= link.byte_start && byte_idx < link.byte_end)
}

/// Normalize an `OSC 7` `file://host/dir` URI or plain directory path into `(path, host)`.
fn normalize_cwd(cwd: &str) -> Option<(String, Option<String>)> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || has_control_or_nul(trimmed) {
        return None;
    }
    if starts_with_ignore_ascii_case(trimmed, "file://") {
        let parsed = parse_file_uri(trimmed)?;
        return Some((parsed.path, parsed.host));
    }
    Some((trimmed.to_owned(), None))
}

/// Lexically normalize `.` and `..` components without filesystem access.
///
/// Only clamps `..` at the filesystem root `/`; under `~/`, leading `..` segments are preserved
/// so downstream `$HOME` expansion resolves parent traversal faithfully instead of silently
/// rewriting `~/../../etc/passwd` into `~/etc/passwd`.
fn lexical_normalize(raw: &str) -> (String, bool) {
    let (prefix, is_abs, clamp_at_root, body) = if let Some(rest) = raw.strip_prefix("~/") {
        ("~/", true, false, rest)
    } else if raw == "~" {
        return ("~".to_owned(), true);
    } else if let Some(rest) = raw.strip_prefix('/') {
        ("/", true, true, rest)
    } else {
        ("", false, false, raw)
    };

    let mut parts: Vec<&str> = Vec::new();
    for seg in body.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                    } else if !clamp_at_root {
                        parts.push("..");
                    }
                } else if !clamp_at_root {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }

    let joined = parts.join("/");
    let out = if prefix.is_empty() {
        if joined.is_empty() {
            ".".to_owned()
        } else {
            joined
        }
    } else if joined.is_empty() {
        if prefix == "~/" {
            "~".to_owned()
        } else {
            "/".to_owned()
        }
    } else {
        format!("{prefix}{joined}")
    };
    (out, is_abs)
}

/// Resolve a [`FileRefTarget`] against an optional working directory (`OSC 7` `file://host/dir`
/// or plain directory path), performing pure lexical `.` / `..` normalization.
#[must_use]
pub fn resolve_file_ref(target: &FileRefTarget, cwd: Option<&str>) -> ResolvedFilePath {
    let cwd_info = cwd.and_then(normalize_cwd);
    let host = target
        .host
        .clone()
        .or_else(|| cwd_info.as_ref().and_then(|(_, h)| h.clone()));

    let combined =
        if target.path.starts_with('/') || target.path.starts_with("~/") || target.path == "~" {
            target.path.clone()
        } else if let Some((base, _)) = &cwd_info {
            format!("{}/{}", base.trim_end_matches('/'), target.path)
        } else {
            target.path.clone()
        };

    let (path, is_absolute) = lexical_normalize(&combined);
    ResolvedFilePath {
        path,
        is_absolute,
        line: target.line,
        col: target.col,
        end_line: target.end_line,
        host,
    }
}

/// Parse an `http(s)://(localhost|127.0.0.1|[::1]):<port>(/...)?` endpoint with `port >= 1024`.
fn parse_loopback_endpoint(url: &str) -> Option<(String, u16)> {
    let trimmed = url.trim();
    if has_control_or_nul(trimmed) {
        return None;
    }
    let after_scheme = if starts_with_ignore_ascii_case(trimmed, "http://") {
        &trimmed["http://".len()..]
    } else if starts_with_ignore_ascii_case(trimmed, "https://") {
        &trimmed["https://".len()..]
    } else {
        return None;
    };
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    // Reject embedded userinfo (`user@127.0.0.1:8080`) or whitespace.
    if authority.is_empty() || authority.contains('@') || authority.contains(char::is_whitespace) {
        return None;
    }

    let (host_norm, port_str) = if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let ip = &rest[..close];
        if ip != "::1" {
            return None;
        }
        let port_part = rest[close + 1..].strip_prefix(':')?;
        ("::1".to_owned(), port_part)
    } else {
        let (host, port_part) = authority.rsplit_once(':')?;
        let lower = host.to_ascii_lowercase();
        if lower != "localhost" && lower != "127.0.0.1" {
            return None;
        }
        (lower, port_part)
    };

    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port_str.parse::<u16>().ok()?;
    if port < 1024 {
        return None;
    }
    Some((host_norm, port))
}

fn decode_query_value(raw: &str) -> String {
    let plus_spaces = raw.replace('+', " ");
    let first = percent_decode(&plus_spaces);
    // Support single double-encoding used by some OAuth proxy hops.
    if starts_with_ignore_ascii_case(&first, "http%3a")
        || starts_with_ignore_ascii_case(&first, "https%3a")
    {
        percent_decode(&first)
    } else {
        first
    }
}

/// Detect whether `url` directly targets an unprivileged loopback port (`>= 1024`) or carries an
/// OAuth redirect/callback query parameter (`redirect_uri`, `redirect_url`, `callback`,
/// `callback_uri`, `return_to`) targeting `localhost`, `127.0.0.1`, or `[::1]` on `port >= 1024`.
#[must_use]
pub fn detect_oauth_loopback(url: &str) -> Option<LoopbackAuthTarget> {
    let trimmed = url.trim();
    if has_control_or_nul(trimmed) {
        return None;
    }
    if !(starts_with_ignore_ascii_case(trimmed, "http://")
        || starts_with_ignore_ascii_case(trimmed, "https://"))
    {
        return None;
    }

    if let Some((host, port)) = parse_loopback_endpoint(trimmed) {
        return Some(LoopbackAuthTarget {
            kind: LoopbackKind::DirectLoopback,
            host,
            port,
            callback_url: trimmed.to_owned(),
            param_name: None,
        });
    }

    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (_, query) = without_frag.split_once('?')?;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let key_lower = k.to_ascii_lowercase();
        if !OAUTH_REDIRECT_PARAMS.contains(&key_lower.as_str()) {
            continue;
        }
        let decoded = decode_query_value(v);
        if let Some((host, port)) = parse_loopback_endpoint(&decoded) {
            return Some(LoopbackAuthTarget {
                kind: LoopbackKind::OAuthRedirectParam,
                host,
                port,
                callback_url: decoded,
                param_name: Some(key_lower),
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_uri_accepts_safe_schemes_and_rejects_dangerous_ones() {
        assert_eq!(
            classify_uri("https://example.org/docs"),
            Some(LinkKind::WebUrl("https://example.org/docs".to_owned()))
        );
        let sample_mailto = ["mailto:user", "example.test"].join("@");
        assert_eq!(
            classify_uri(&sample_mailto),
            Some(LinkKind::Mailto(sample_mailto))
        );
        assert_eq!(
            classify_uri("file://buildhost/home/user/app/src/main.rs#L10-L20"),
            Some(LinkKind::FileRef(FileRefTarget {
                path: "/home/user/app/src/main.rs".to_owned(),
                line: Some(10),
                col: None,
                end_line: Some(20),
                host: Some("buildhost".to_owned()),
            }))
        );
        // Blocked / dangerous schemes and NUL/control bytes must be rejected.
        for bad in [
            "",
            "javascript:alert(1)",
            "JavaScript:void(0)",
            "data:text/html,<script>x</script>",
            "vbscript:msgbox(1)",
            "https://example.org/\0evil",
            "https://example.org/\nnewline",
            "https://example.org/path with spaces",
            "file://-oProxyCommand=evil/etc/passwd",
            "file://user@host/etc/passwd",
            "file://bad host/etc/passwd",
            "file://../etc/passwd",
            "ssh://host/path",
            "ftp://example.org/file",
        ] {
            assert_eq!(classify_uri(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn blocked_scheme_payloads_do_not_leak_inner_file_refs_and_tilde_parent_preserved() {
        for blocked in [
            "data:text/plain;base64,/etc/passwd",
            "javascript:open('/etc/passwd')",
            "vbscript:load(\"./secret.txt\")",
        ] {
            assert!(
                scan_links(blocked).is_empty(),
                "blocked payload leaked links: {:?} -> {:?}",
                blocked,
                scan_links(blocked)
            );
        }

        let tilde_escape = FileRefTarget {
            path: "~/../../etc/passwd".to_owned(),
            line: None,
            col: None,
            end_line: None,
            host: None,
        };
        let resolved = resolve_file_ref(&tilde_escape, Some("/tmp"));
        assert_eq!(resolved.path, "~/../../etc/passwd");
        assert!(resolved.is_absolute);
    }

    #[test]
    fn is_same_host_matches_localhost_exact_and_short_fqdn_and_rejects_foreign() {
        assert!(is_same_host("localhost", "workstation"));
        assert!(is_same_host("LOCALHOST", ""));
        assert!(is_same_host("workstation", "workstation"));
        assert!(is_same_host("Workstation.local", "workstation"));
        assert!(is_same_host("workstation", "workstation.lan"));
        assert!(!is_same_host("buildbox", "workstation"));
        assert!(!is_same_host("workstation2", "workstation"));
        assert!(!is_same_host("", "workstation"));
        assert!(!is_same_host("buildbox", ""));
    }

    #[test]
    fn scan_links_handles_balanced_parens_file_refs_and_avoids_false_positives() {
        let line = "See (https://en.wikipedia.org/wiki/Rust_(programming_language)), \
                    crates/glyph-ui/src/guide.rs:42:10, docs/stage-guide.md#L10-L20, \
                    ~/notes.md, ./run.sh, ../Cargo.toml, /etc/hosts, Makefile:12, and README.md:5.";
        let links = scan_links(line);
        let raws: Vec<&str> = links.iter().map(|l| l.raw.as_str()).collect();
        assert_eq!(
            raws,
            vec![
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "crates/glyph-ui/src/guide.rs:42:10",
                "docs/stage-guide.md#L10-L20",
                "~/notes.md",
                "./run.sh",
                "../Cargo.toml",
                "/etc/hosts",
                "Makefile:12",
                "README.md:5",
            ]
        );
        assert_eq!(
            links[1].kind,
            LinkKind::FileRef(FileRefTarget {
                path: "crates/glyph-ui/src/guide.rs".to_owned(),
                line: Some(42),
                col: Some(10),
                end_line: None,
                host: None,
            })
        );
        assert_eq!(
            links[2].kind,
            LinkKind::FileRef(FileRefTarget {
                path: "docs/stage-guide.md".to_owned(),
                line: Some(10),
                col: None,
                end_line: Some(20),
                host: None,
            })
        );

        // `link_at_byte` hits the exact span covering a byte inside `guide.rs:42:10`.
        let byte_pos = line.find("guide.rs").unwrap();
        let hit = link_at_byte(line, byte_pos).expect("hit guide.rs");
        assert_eq!(hit.raw, "crates/glyph-ui/src/guide.rs:42:10");

        // Zero false positives on prose ratios, dates, HTTP versions, timestamps, or comments.
        let noise = "Use and/or, yes/no, on/off, 1/2, 2026/12/16, HTTP/1.1, v1/2.3, \
                     Read the README and Makefile, 12:30, localhost:8080, // comment, /* block */, / alone, ./ alone";
        assert!(
            scan_links(noise).is_empty(),
            "unexpected false positives: {:?}",
            scan_links(noise)
        );
    }

    #[test]
    fn percent_encoded_file_uri_and_utf8_around_links_work() {
        let parsed = classify_uri("file:///tmp/my%20project/file%201.rs:14:2").expect("file uri");
        assert_eq!(
            parsed,
            LinkKind::FileRef(FileRefTarget {
                path: "/tmp/my project/file 1.rs".to_owned(),
                line: Some(14),
                col: Some(2),
                end_line: None,
                host: None,
            })
        );

        let line = "→ 日本語 https://example.org/αβγ — siehe ./src/lib.rs:9!";
        let links = scan_links(line);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].raw, "https://example.org/αβγ");
        assert_eq!(&line[links[0].byte_start..links[0].byte_end], links[0].raw);
        assert_eq!(links[1].raw, "./src/lib.rs:9");
        assert_eq!(&line[links[1].byte_start..links[1].byte_end], links[1].raw);
    }

    #[test]
    fn resolve_file_ref_handles_osc7_cwd_and_lexical_normalization() {
        let rel = FileRefTarget {
            path: "../docs/./stage-guide.md".to_owned(),
            line: Some(15),
            col: Some(3),
            end_line: None,
            host: None,
        };
        let resolved = resolve_file_ref(&rel, Some("file://workstation/home/user/proj/src"));
        assert_eq!(
            resolved,
            ResolvedFilePath {
                path: "/home/user/proj/docs/stage-guide.md".to_owned(),
                is_absolute: true,
                line: Some(15),
                col: Some(3),
                end_line: None,
                host: Some("workstation".to_owned()),
            }
        );

        let home_rel = FileRefTarget {
            path: "~/docs/../notes.md".to_owned(),
            line: None,
            col: None,
            end_line: None,
            host: None,
        };
        let resolved_home = resolve_file_ref(&home_rel, Some("/tmp"));
        assert_eq!(resolved_home.path, "~/notes.md");
        assert!(resolved_home.is_absolute);

        let no_cwd = resolve_file_ref(&rel, None);
        assert_eq!(no_cwd.path, "../docs/stage-guide.md");
        assert!(!no_cwd.is_absolute);
    }

    #[test]
    fn detect_oauth_loopback_handles_direct_and_encoded_redirects_and_rejects_privileged() {
        let oauth = "https://auth.example.com/authorize?client_id=abc&\
                     redirect_uri=http%3A%2F%2F127.0.0.1%3A41923%2Fcallback&state=xyz";
        assert_eq!(
            detect_oauth_loopback(oauth),
            Some(LoopbackAuthTarget {
                kind: LoopbackKind::OAuthRedirectParam,
                host: "127.0.0.1".to_owned(),
                port: 41923,
                callback_url: "http://127.0.0.1:41923/callback".to_owned(),
                param_name: Some("redirect_uri".to_owned()),
            })
        );

        let ipv6 = "https://login.example.com/?return_to=http%3A%2F%2F%5B%3A%3A1%5D%3A8080%2Fok";
        let hit_v6 = detect_oauth_loopback(ipv6).expect("ipv6 loopback");
        assert_eq!(hit_v6.host, "::1");
        assert_eq!(hit_v6.port, 8080);
        assert_eq!(hit_v6.param_name.as_deref(), Some("return_to"));

        let direct = detect_oauth_loopback("http://localhost:3000/oauth/done").expect("direct");
        assert_eq!(direct.kind, LoopbackKind::DirectLoopback);
        assert_eq!(direct.host, "localhost");
        assert_eq!(direct.port, 3000);

        // Must reject privileged ports (<1024), missing port, and non-loopback lookalikes.
        for bad in [
            "http://127.0.0.1:80/cb",
            "http://localhost:443/cb",
            "http://localhost/cb",
            "http://localhost.evil.com:8080/cb",
            "http://127.0.0.2:8080/cb",
            "https://auth.example.com/?redirect_uri=http%3A%2F%2F127.0.0.1%3A22%2F",
            "https://auth.example.com/?redirect_uri=https%3A%2F%2Fexample.org%3A8443%2Fcb",
        ] {
            assert_eq!(detect_oauth_loopback(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn origin_for_host_and_viewer_decode_enforce_local_and_binary_rules() {
        assert_eq!(origin_for_host("", Some("workstation")), LinkOrigin::Local);
        assert_eq!(
            origin_for_host("local", Some("workstation")),
            LinkOrigin::Local
        );
        assert_eq!(
            origin_for_host("workstation.local", Some("workstation")),
            LinkOrigin::Local
        );
        assert_eq!(
            origin_for_host("[::1]", Some("workstation")),
            LinkOrigin::Local
        );
        assert_eq!(
            origin_for_host("peer-box", Some("workstation")),
            LinkOrigin::Remote {
                host: "peer-box".to_owned()
            }
        );

        let md = loaded_viewer_file(
            PathBuf::from("/tmp/README.md"),
            b"---\ntitle: front\n---\n```sh\n# not a heading\n```\n# **Welcome**\n\nBody.\n"
                .to_vec(),
        )
        .expect("md loads");
        assert_eq!(md.mode, DocumentMode::Markdown);
        assert_eq!(md.title, "README.md");
        assert_eq!(document_title(&md.path, md.mode, &md.text), "Welcome");

        let err = decode_viewer_text(Path::new("/tmp/a.bin"), b"abc\0def".to_vec()).unwrap_err();
        assert!(err.contains("binary"));
    }
}
