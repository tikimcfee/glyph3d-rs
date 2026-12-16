//! Desktop link opening, file-viewer loading guards, and extensible remote link/OAuth traits.
//!
//! All URL/file parsing lives in `glyph_ui::links` (shared across Stage and TinyTab). This module
//! adds only OS-host actions and security boundaries for `glyph-host`:
//! - Strict allowlisted local URL opening (`http://`, `https://`, `mailto:` only; rejects control
//!   bytes, NUL, whitespace, and leading `-`).
//! - Bounded local text/Markdown file loading for the floating File Viewer (`2 MiB` cap,
//!   non-blocking regular-file check, NUL/binary guard).
//! - Clean `RemoteFileFetcher` and `RemoteLoopbackBridge` traits for future `rmuxai` integration,
//!   plus an opt-in (`links.remote_oauth_ssh_forward`, default `false`) loopback-only SSH helper
//!   tracked by child PID and cleaned up on drop.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

use glyph_ui::links::{classify_uri, LinkKind, ResolvedFilePath};
use glyph_ui::DocumentMode;
use serde::{Deserialize, Serialize};
use term_cells::LogicalCellSpan;

use crate::palette::expand_tilde_path;

/// Maximum local file size loaded into the floating File/Markdown Viewer modal (`2 MiB`).
pub const MAX_VIEWER_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Live-patchable clickable-link and remote OAuth settings (`stage.json` `"links"` section).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinksConfig {
    /// Opt-in local SSH loopback forwarding (`127.0.0.1:<port>:127.0.0.1:<port>`) when clicking an
    /// OAuth loopback callback URL inside a remote terminal (`false` by default).
    pub remote_oauth_ssh_forward: bool,
}

/// Whether a resolved link came from a local terminal/document or a remote terminal host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkOrigin {
    Local,
    Remote { host: String },
}

/// One clickable link resolved under a terminal cell, ready for hover underline, preview, and
/// `Ctrl`/`Cmd+Click` activation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTerminalLink {
    pub kind: LinkKind,
    /// Original URI or matched text span.
    pub raw: String,
    /// Lexically resolved file path when `kind` is `LinkKind::FileRef`.
    pub resolved_file: Option<ResolvedFilePath>,
    pub origin: LinkOrigin,
    /// Merged per-row screen cell spans covered by this link (for live hover underline).
    pub cell_spans: Vec<LogicalCellSpan>,
    /// `true` when sourced from an `OSC 8` hyperlink, `false` when scanned from plain text.
    pub from_osc8: bool,
}

impl ResolvedTerminalLink {
    /// Compact single-line target preview for the dock footer/notice bar while hovering.
    #[must_use]
    pub fn preview_label(&self) -> String {
        let (prefix, body) = match &self.kind {
            LinkKind::WebUrl(url) => match &self.origin {
                LinkOrigin::Local => ("LINK", url.as_str()),
                LinkOrigin::Remote { .. } => ("RLINK", url.as_str()),
            },
            LinkKind::Mailto(addr) => ("MAIL", addr.as_str()),
            LinkKind::FileRef(file) => {
                let target = self
                    .resolved_file
                    .as_ref()
                    .map_or(file.path.as_str(), |r| r.path.as_str());
                match &self.origin {
                    LinkOrigin::Local => ("FILE", target),
                    LinkOrigin::Remote { .. } => ("RFILE", target),
                }
            }
        };
        let suffix = match (&self.kind, &self.resolved_file) {
            (LinkKind::FileRef(f), Some(r)) => {
                format_line_suffix(r.line.or(f.line), r.col.or(f.col))
            }
            (LinkKind::FileRef(f), None) => format_line_suffix(f.line, f.col),
            _ => String::new(),
        };
        let full = format!("{prefix}: {body}{suffix}");
        truncate_preview(&full, 56)
    }
}

fn format_line_suffix(line: Option<u32>, col: Option<u32>) -> String {
    match (line, col) {
        (Some(l), Some(c)) => format!(":{l}:{c}"),
        (Some(l), None) => format!(":{l}"),
        _ => String::new(),
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars < 4 {
        return text.to_owned();
    }
    let keep = max_chars - 1;
    let mut out = String::with_capacity(text.len());
    for ch in text.chars().take(keep) {
        out.push(ch);
    }
    out.push('…');
    out
}

/// Strictly validate a URL before handing it to the OS desktop opener (`open` / `xdg-open`).
///
/// Only `http://`, `https://`, and `mailto:` are allowed; control bytes, NUL, whitespace, and
/// leading `-` are rejected unconditionally.
pub fn validate_local_open_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("refusing to open empty URL".to_owned());
    }
    if trimmed.starts_with('-') {
        return Err("refusing to open URL starting with '-'".to_owned());
    }
    if trimmed
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err("refusing to open URL containing control characters or whitespace".to_owned());
    }
    match classify_uri(trimmed) {
        Some(LinkKind::WebUrl(clean) | LinkKind::Mailto(clean)) => Ok(clean),
        Some(LinkKind::FileRef(_)) => {
            Err("file references open in Stage's file viewer, not the URL opener".to_owned())
        }
        None => Err(format!(
            "refusing to open unsupported or unsafe URL scheme: {}",
            truncate_preview(trimmed, 48)
        )),
    }
}

/// Open a validated `http://`, `https://`, or `mailto:` URL in the host desktop's default handler,
/// detached with `Stdio::null()` and reaped on a short helper thread so no zombie process remains.
pub fn open_url_locally(url: &str) -> Result<(), String> {
    let clean = validate_local_open_url(url)?;
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![clean.as_str()])
    } else {
        ("xdg-open", vec![clean.as_str()])
    };
    let mut child = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed launching '{program}': {e}"))?;
    let _ = std::thread::Builder::new()
        .name("stage-url-reap".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Validate a remote host name before passing it to any remote fetcher or SSH helper.
pub fn validate_remote_host(host: &str) -> Result<(), String> {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.starts_with('-') {
        return Err(format!("invalid remote host {host:?}"));
    }
    termd_client::validate_name("host", trimmed).map_err(|e| format!("invalid remote host: {e}"))
}

/// Cached hostname of this local machine (used to normalize `OSC 7` / `OSC 8`
/// `file://$HOSTNAME/...` URIs as local rather than remote).
#[must_use]
pub fn local_machine_hostname() -> Option<&'static str> {
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(detect_local_hostname).as_deref()
}

fn detect_local_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid writable storage of length `buf.len()`; `gethostname` writes at
        // most `buf.len()` bytes and we NUL-terminate defensively before reading.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Extensible remote file fetcher (for future `rmuxai` bus file-read integration).
pub trait RemoteFileFetcher: Send + Sync {
    /// Fetch up to `max_bytes` of `path` from remote `host`.
    fn fetch_file(&self, host: &str, path: &str, max_bytes: u64) -> Result<Vec<u8>, String>;
}

/// Handle describing one active local loopback forward established by a [`RemoteLoopbackBridge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackForwardHandle {
    pub host: String,
    pub port: u16,
    pub pid: Option<u32>,
    pub reused: bool,
}

/// Extensible remote loopback forwarder (e.g. future `rmuxai` tunnel or opt-in SSH loopback
/// helper).
pub trait RemoteLoopbackBridge: Send {
    /// Ensure local loopback (`127.0.0.1`, `[::1]`, or dual-stack `localhost`) on `port >= 1024`
    /// forwards to `host`'s matching loopback `port`.
    fn ensure_forward(
        &mut self,
        host: &str,
        loopback_host: &str,
        port: u16,
    ) -> Result<LoopbackForwardHandle, String>;
    /// Reap exited helpers and terminate any tracked forwards during shutdown or config disable.
    fn cleanup(&mut self);
}

/// Opt-in SSH loopback forwarder (`ssh -N -T -L <loopback>:<port>:<loopback>:<port> -- <host>`).
///
/// Only invoked when `links.remote_oauth_ssh_forward` is explicitly enabled (`false` by default).
/// Tracks every spawned child process by `(host, loopback_family, port)` and terminates all
/// children on [`Self::cleanup`] and [`Drop`].
#[derive(Debug, Default)]
pub struct SshLoopbackBridge {
    active: BTreeMap<(String, String, u16), Child>,
}

impl SshLoopbackBridge {
    /// Create an empty bridge with zero active listeners or child processes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently tracked forward processes (reaping any that already exited).
    #[cfg(test)]
    pub fn active_count(&mut self) -> usize {
        self.reap_exited();
        self.active.len()
    }

    /// Build the exact `ssh` argv for a validated `(host, loopback_host, port)` loopback forward.
    ///
    /// - `"127.0.0.1"` forwards strictly `127.0.0.1:<port>:127.0.0.1:<port>`.
    /// - `"::1"` forwards strictly `[::1]:<port>:[::1]:<port>`.
    /// - `"localhost"` forwards `127.0.0.1:<port>:127.0.0.1:<port>` plus `[::1]:<port>:[::1]:<port>`
    ///   when `dual_stack_ipv6` is true.
    pub fn build_ssh_args_for(
        host: &str,
        loopback_host: &str,
        port: u16,
        dual_stack_ipv6: bool,
    ) -> Result<Vec<String>, String> {
        validate_remote_host(host)?;
        if port < 1024 {
            return Err(format!(
                "refusing loopback forward on privileged port {port} (must be >= 1024)"
            ));
        }
        let mut args = vec![
            "-N".to_owned(),
            "-T".to_owned(),
            "-o".to_owned(),
            "ExitOnForwardFailure=yes".to_owned(),
            "-o".to_owned(),
            "BatchMode=yes".to_owned(),
            "-o".to_owned(),
            "ConnectTimeout=5".to_owned(),
        ];
        match loopback_host.trim().to_ascii_lowercase().as_str() {
            "127.0.0.1" => {
                args.push("-L".to_owned());
                args.push(format!("127.0.0.1:{port}:127.0.0.1:{port}"));
            }
            "::1" | "[::1]" => {
                args.push("-L".to_owned());
                args.push(format!("[::1]:{port}:[::1]:{port}"));
            }
            "localhost" => {
                args.push("-L".to_owned());
                args.push(format!("127.0.0.1:{port}:127.0.0.1:{port}"));
                if dual_stack_ipv6 {
                    args.push("-L".to_owned());
                    args.push(format!("[::1]:{port}:[::1]:{port}"));
                }
            }
            other => {
                return Err(format!(
                    "refusing non-loopback forward target '{other}' (expected 127.0.0.1, ::1, or localhost)"
                ));
            }
        }
        args.push("--".to_owned());
        args.push(host.trim().to_owned());
        Ok(args)
    }

    fn ipv6_loopback_available() -> bool {
        TcpListener::bind(("::1", 0)).is_ok()
    }

    fn reap_exited(&mut self) {
        self.active
            .retain(|_, child| matches!(child.try_wait(), Ok(None)));
    }
}

impl RemoteLoopbackBridge for SshLoopbackBridge {
    fn ensure_forward(
        &mut self,
        host: &str,
        loopback_host: &str,
        port: u16,
    ) -> Result<LoopbackForwardHandle, String> {
        let dual_v6 =
            loopback_host.eq_ignore_ascii_case("localhost") && Self::ipv6_loopback_available();
        let args = Self::build_ssh_args_for(host, loopback_host, port, dual_v6)?;
        let norm_lb = match loopback_host.trim().to_ascii_lowercase().as_str() {
            "::1" | "[::1]" => "::1",
            "localhost" if dual_v6 => "localhost-dual",
            _ => "127.0.0.1",
        };
        let key = (host.trim().to_owned(), norm_lb.to_owned(), port);
        self.reap_exited();
        if let Some(existing) = self.active.get(&key) {
            return Ok(LoopbackForwardHandle {
                host: key.0,
                port,
                pid: Some(existing.id()),
                reused: true,
            });
        }
        let child = Command::new("ssh")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed spawning ssh loopback forward to '{}': {e}", key.0))?;
        let pid = child.id();
        self.active.insert(key.clone(), child);
        Ok(LoopbackForwardHandle {
            host: key.0,
            port,
            pid: Some(pid),
            reused: false,
        })
    }

    fn cleanup(&mut self) {
        for (_, mut child) in std::mem::take(&mut self.active) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SshLoopbackBridge {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Validated text/Markdown document loaded from disk for the floating File Viewer modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedViewerFile {
    pub path: PathBuf,
    pub title: String,
    pub subtitle: String,
    pub mode: DocumentMode,
    pub text: String,
}

/// Choose [`DocumentMode::Markdown`] for `.md`/`.markdown`/`.mdx` paths and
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

/// Validate and read a local text or Markdown file for the floating viewer modal.
///
/// Enforces:
/// - `O_NONBLOCK` open on Unix followed by `fstat` regular-file verification (never blocks on
///   FIFOs/devices or opens directories),
/// - strict [`MAX_VIEWER_FILE_BYTES`] (`2 MiB`) size limit,
/// - NUL-byte and UTF-8 binary guard.
pub fn load_local_viewer_file(raw_path: &Path) -> Result<LoadedViewerFile, String> {
    if raw_path.as_os_str().is_empty() {
        return Err("file path must not be empty".to_owned());
    }
    let expanded = expand_tilde_path(&raw_path.to_string_lossy());
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts
        .open(&expanded)
        .map_err(|e| format!("cannot open {}: {e}", expanded.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat {}: {e}", expanded.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", expanded.display()));
    }
    if meta.len() > MAX_VIEWER_FILE_BYTES {
        return Err(format!(
            "{} exceeds 2 MiB viewer limit ({} bytes)",
            expanded.display(),
            meta.len()
        ));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(256 * 1024));
    file.take(MAX_VIEWER_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading {}: {e}", expanded.display()))?;
    if bytes.len() as u64 > MAX_VIEWER_FILE_BYTES {
        return Err(format!("{} exceeds 2 MiB viewer limit", expanded.display()));
    }
    if bytes.contains(&0) {
        return Err(format!(
            "{} appears to be a binary file (contains NUL bytes)",
            expanded.display()
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "{} is not valid UTF-8 text (binary file cannot be previewed)",
            expanded.display()
        )
    })?;
    let canonical = std::fs::canonicalize(&expanded).unwrap_or(expanded);
    let title = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("File")
        .to_owned();
    let subtitle = canonical.display().to_string();
    let mode = detect_document_mode(&canonical);
    Ok(LoadedViewerFile {
        path: canonical,
        title,
        subtitle,
        mode,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "glyph-host-links-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn validate_local_open_url_enforces_strict_allowlist() {
        assert_eq!(
            validate_local_open_url("https://example.org/docs?a=1").expect("https"),
            "https://example.org/docs?a=1"
        );
        assert_eq!(
            validate_local_open_url("http://127.0.0.1:41923/callback").expect("http"),
            "http://127.0.0.1:41923/callback"
        );
        let sample_mailto = ["mailto:user", "example.test"].join("@");
        assert_eq!(
            validate_local_open_url(&sample_mailto).expect("mailto"),
            sample_mailto
        );

        for bad in [
            "",
            "   ",
            "-https://example.org",
            "--help",
            "javascript:alert(1)",
            "data:text/html,hi",
            "vbscript:x",
            "file:///etc/passwd",
            "ssh://host/path",
            "https://example.org/a b",
            "https://example.org/\0evil",
            "https://example.org/\nfoo",
        ] {
            assert!(validate_local_open_url(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn ssh_loopback_bridge_validates_host_and_port_and_forbids_privileged_ports() {
        let mut bridge = SshLoopbackBridge::new();
        assert_eq!(bridge.active_count(), 0);
        let args = SshLoopbackBridge::build_ssh_args_for("workstation", "127.0.0.1", 41923, false)
            .expect("valid v4 args");
        assert!(args.contains(&"127.0.0.1:41923:127.0.0.1:41923".to_owned()));
        assert_eq!(args.last().map(String::as_str), Some("workstation"));
        assert!(args.windows(2).any(|w| w == ["--", "workstation"]));

        let args_v6 = SshLoopbackBridge::build_ssh_args_for("workstation", "::1", 8080, false)
            .expect("valid v6 args");
        assert!(args_v6.contains(&"[::1]:8080:[::1]:8080".to_owned()));

        let args_dual =
            SshLoopbackBridge::build_ssh_args_for("workstation", "localhost", 3000, true)
                .expect("valid dual-stack localhost args");
        assert!(args_dual.contains(&"127.0.0.1:3000:127.0.0.1:3000".to_owned()));
        assert!(args_dual.contains(&"[::1]:3000:[::1]:3000".to_owned()));

        assert!(
            SshLoopbackBridge::build_ssh_args_for("workstation", "0.0.0.0", 8080, false).is_err()
        );
        for bad_port in [0u16, 22, 80, 443, 1023] {
            assert!(SshLoopbackBridge::build_ssh_args_for(
                "workstation",
                "127.0.0.1",
                bad_port,
                false
            )
            .is_err());
        }
        for bad_host in ["", "-oProxyCommand=evil", "..", "host with space", "a/b"] {
            assert!(
                SshLoopbackBridge::build_ssh_args_for(bad_host, "127.0.0.1", 8080, false).is_err(),
                "must reject host {bad_host:?}"
            );
        }
    }

    #[test]
    fn load_local_viewer_file_enforces_mode_size_regular_file_and_binary_guards() {
        let dir = unique_temp_dir("loader");

        let md_path = dir.join("README.md");
        fs::write(&md_path, "# Hello\n\nBody.\n").expect("write md");
        let loaded_md = load_local_viewer_file(&md_path).expect("load md");
        assert_eq!(loaded_md.mode, DocumentMode::Markdown);
        assert_eq!(loaded_md.title, "README.md");
        assert!(loaded_md.text.contains("# Hello"));

        let rs_path = dir.join("main.rs");
        fs::write(&rs_path, "fn main() {}\n").expect("write rs");
        let loaded_rs = load_local_viewer_file(&rs_path).expect("load rs");
        assert_eq!(loaded_rs.mode, DocumentMode::PlainText);

        // Directory rejected.
        assert!(load_local_viewer_file(&dir).is_err());

        // Binary (NUL byte) rejected.
        let bin_path = dir.join("blob.bin");
        fs::write(&bin_path, b"abc\0def").expect("write bin");
        assert!(load_local_viewer_file(&bin_path)
            .unwrap_err()
            .contains("binary"));

        // > 2 MiB rejected.
        let big_path = dir.join("big.txt");
        fs::write(&big_path, vec![b'a'; (MAX_VIEWER_FILE_BYTES as usize) + 1]).expect("write big");
        assert!(load_local_viewer_file(&big_path)
            .unwrap_err()
            .contains("2 MiB"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn links_config_defaults_ssh_forward_to_false() {
        let cfg = LinksConfig::default();
        assert!(!cfg.remote_oauth_ssh_forward);
    }
}
