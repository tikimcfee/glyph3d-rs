//! Stamps git build metadata (`G3D_DESK_BUILD_REV`, `G3D_DESK_SHORT_REV`,
//! `G3D_DESK_LOCAL_CHANGES`, `G3D_DESK_COMMIT_TIME`) and a deterministic code fingerprint
//! (`G3D_DESK_CODE_HASH`) into `g3d-desk` without embedding any local filesystem paths into the
//! binary.
//!
//! - Git metadata watches HEAD, index, loose ref or packed-refs, every tracked top-level working
//!   tree path, and any currently-present untracked root entries using `git --no-optional-locks`.
//! - `G3D_DESK_CODE_HASH` hashes ONLY deterministic code/build inputs across `glyph-desk` and its
//!   transitive local workspace `[dependencies]`/`[target.*.dependencies]`/`[build-dependencies]`
//!   closure (skipping `[dev-dependencies]`, git HEAD/rev/dirty state, and absolute paths), so
//!   Stage-only commits produce an identical `code_fingerprint` and let `cargo glyph install`
//!   skip unnecessary `g3d-desk.service` restarts.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Pure-Rust FIPS 180-4 SHA-256 hasher (zero external build-dependency crates).
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, chunk) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&k_i, &w_i) in Self::K.iter().zip(&w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self
            .total_len
            .checked_add(data.len() as u64)
            .expect("sha256 length overflow");

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }

        let (chunks, rem) = data.as_chunks::<64>();
        for block in chunks {
            Self::compress(&mut self.state, block);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self
            .total_len
            .checked_mul(8)
            .expect("sha256 bit-length overflow");
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for word in self.state {
            for b in word.to_be_bytes() {
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
        out
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

/// Self-check our pure-Rust SHA-256 implementation against FIPS 180-4 NIST known vectors on every
/// build (empty input, 1-block `"abc"`, 56-byte multi-block boundary, and 1-byte streaming).
fn verify_sha256_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let two_block = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    let expected_two_block = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";
    assert_eq!(sha256_hex(two_block), expected_two_block);

    let mut streamed = Sha256::new();
    for b in two_block {
        streamed.update(std::slice::from_ref(b));
    }
    assert_eq!(streamed.finalize_hex(), expected_two_block);
}

fn hash_kv(h: &mut Sha256, tag: &str, key: &str, val: &[u8]) {
    h.update(tag.as_bytes());
    h.update(b"\0");
    h.update(&(key.len() as u64).to_le_bytes());
    h.update(key.as_bytes());
    h.update(&(val.len() as u64).to_le_bytes());
    h.update(val);
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn rel_forward_slash(root: &Path, path: &Path) -> String {
    let root_norm = normalize_path(root);
    let path_norm = normalize_path(path);
    let root_comps: Vec<Component<'_>> = root_norm.components().collect();
    let path_comps: Vec<Component<'_>> = path_norm.components().collect();

    let common = root_comps
        .iter()
        .zip(&path_comps)
        .take_while(|(a, b)| a == b)
        .count();

    let mut parts = Vec::new();
    for comp in &root_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            parts.push("..".to_owned());
        }
    }
    for comp in &path_comps[common..] {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".to_owned()),
            _ => {}
        }
    }
    parts.join("/")
}

fn find_workspace_root(manifest_dir: &Path) -> PathBuf {
    let norm = normalize_path(manifest_dir);
    for anc in norm.ancestors() {
        let candidate = anc.join("Cargo.toml");
        if let Ok(text) = fs::read_to_string(&candidate) {
            if text.lines().any(|l| {
                let t = l.trim();
                t == "[workspace]" || t.starts_with("[workspace.")
            }) {
                return anc.to_path_buf();
            }
        }
    }
    norm
}

/// Strip `# ...` comments outside single/double quoted TOML string literals.
fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

/// Parse a dotted TOML header/key path (respecting `'...'` and `"..."` segments).
fn parse_toml_path_segments(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut had_token = false;

    for ch in raw.chars() {
        if in_double {
            if escaped {
                cur.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                cur.push(ch);
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '"' => {
                    in_double = true;
                    had_token = true;
                }
                '\'' => {
                    in_single = true;
                    had_token = true;
                }
                '.' => {
                    out.push(cur.trim().to_owned());
                    cur.clear();
                    had_token = false;
                }
                _ => {
                    if !ch.is_whitespace() || had_token {
                        cur.push(ch);
                        if !ch.is_whitespace() {
                            had_token = true;
                        }
                    }
                }
            }
        }
    }
    let last = cur.trim();
    if !last.is_empty() || had_token {
        out.push(last.to_owned());
    }
    out
}

/// Parse a single quoted TOML string literal (`"..."` or `'...'`) from `raw`.
fn parse_toml_string_literal(raw: &str) -> Option<String> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                match ch {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return Some(out);
            } else {
                out.push(ch);
            }
        }
        None
    } else if let Some(rest) = s.strip_prefix('\'') {
        let end = rest.find('\'')?;
        Some(rest[..end].to_owned())
    } else {
        None
    }
}

/// Split `s` on top-level occurrences of `sep` (outside quotes, `{...}`, and `[...]`).
fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;

    for (idx, ch) in s.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '{' => brace_depth += 1,
                '}' => brace_depth = brace_depth.saturating_sub(1),
                '[' => bracket_depth += 1,
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                c if c == sep && brace_depth == 0 && bracket_depth == 0 => {
                    parts.push(&s[start..idx]);
                    start = idx + c.len_utf8();
                }
                _ => {}
            }
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Split the first top-level `key = value` assignment on `=` outside quotes.
fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '=' => return Some((line[..idx].trim(), line[idx + 1..].trim())),
                _ => {}
            }
        }
    }
    None
}

fn brace_delta(s: &str) -> i32 {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut delta = 0i32;
    for ch in s.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '{' => delta += 1,
                '}' => delta -= 1,
                _ => {}
            }
        }
    }
    delta
}

/// Inspect a TOML inline table `{ ... }` for local `path = "..."` or `workspace = true`.
fn parse_inline_dep_table(raw: &str) -> (Option<String>, bool) {
    let s = raw.trim();
    let Some(inner) = s.strip_prefix('{').and_then(|r| r.strip_suffix('}')) else {
        return (None, false);
    };
    let mut path = None;
    let mut workspace = false;
    for entry in split_top_level(inner, ',') {
        let Some((k, v)) = split_key_value(entry) else {
            continue;
        };
        let segs = parse_toml_path_segments(k);
        if segs.len() == 1 && segs[0] == "path" {
            if let Some(p) = parse_toml_string_literal(v) {
                path = Some(p);
            }
        } else if segs.len() == 1 && segs[0] == "workspace" && v.trim() == "true" {
            workspace = true;
        }
    }
    (path, workspace)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManifestSection {
    CodeDepsTable,
    CodeDepSubtable(String),
    WorkspaceDepsTable,
    WorkspaceDepSubtable(String),
    PatchTable,
    PatchDepSubtable,
    Other,
}

fn classify_section(header_inner: &str) -> ManifestSection {
    let segs = parse_toml_path_segments(header_inner);
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["dependencies"]
        | ["build-dependencies"]
        | ["target", _, "dependencies"]
        | ["target", _, "build-dependencies"] => ManifestSection::CodeDepsTable,
        ["dependencies", dep]
        | ["build-dependencies", dep]
        | ["target", _, "dependencies", dep]
        | ["target", _, "build-dependencies", dep] => {
            ManifestSection::CodeDepSubtable((*dep).to_owned())
        }
        ["workspace", "dependencies"] => ManifestSection::WorkspaceDepsTable,
        ["workspace", "dependencies", dep] => {
            ManifestSection::WorkspaceDepSubtable((*dep).to_owned())
        }
        ["patch", _] => ManifestSection::PatchTable,
        ["patch", _, _] => ManifestSection::PatchDepSubtable,
        _ => ManifestSection::Other,
    }
}

/// Join multi-line inline-table statements into logical TOML lines (with comments stripped).
fn logical_toml_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    for raw_line in text.lines() {
        let stripped = strip_toml_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if depth > 0 {
            cur.push(' ');
            cur.push_str(stripped);
            depth += brace_delta(stripped);
            if depth <= 0 {
                depth = 0;
                out.push(std::mem::take(&mut cur));
            }
        } else {
            let d = brace_delta(stripped);
            if d > 0 {
                cur.push_str(stripped);
                depth = d;
            } else {
                out.push(stripped.to_owned());
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Extract `[workspace.dependencies]` entries that specify a local `path = "..."`.
fn extract_workspace_local_deps(workspace_root: &Path) -> BTreeMap<String, PathBuf> {
    let mut map = BTreeMap::new();
    let Ok(text) = fs::read_to_string(workspace_root.join("Cargo.toml")) else {
        return map;
    };
    let mut section = ManifestSection::Other;
    for line in logical_toml_lines(&text) {
        if line.starts_with("[[") && line.ends_with("]]") {
            section = ManifestSection::Other;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = classify_section(&line[1..line.len() - 1]);
            continue;
        }
        let Some((k, v)) = split_key_value(&line) else {
            continue;
        };
        match &section {
            ManifestSection::WorkspaceDepsTable => {
                let segs = parse_toml_path_segments(k);
                if segs.len() == 1 {
                    let (path_opt, _) = parse_inline_dep_table(v);
                    if let Some(rel) = path_opt {
                        map.insert(segs[0].clone(), normalize_path(&workspace_root.join(rel)));
                    }
                } else if segs.len() == 2 && segs[1] == "path" {
                    if let Some(rel) = parse_toml_string_literal(v) {
                        map.insert(segs[0].clone(), normalize_path(&workspace_root.join(rel)));
                    }
                }
            }
            ManifestSection::WorkspaceDepSubtable(dep) => {
                let segs = parse_toml_path_segments(k);
                if segs.len() == 1 && segs[0] == "path" {
                    if let Some(rel) = parse_toml_string_literal(v) {
                        map.insert(dep.clone(), normalize_path(&workspace_root.join(rel)));
                    }
                }
            }
            _ => {}
        }
    }
    map
}

fn extract_patch_local_dirs_str(text: &str, resolve_base: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut section = ManifestSection::Other;
    for line in logical_toml_lines(text) {
        if line.starts_with("[[") && line.ends_with("]]") {
            section = ManifestSection::Other;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = classify_section(&line[1..line.len() - 1]);
            continue;
        }
        let Some((k, v)) = split_key_value(&line) else {
            continue;
        };
        match section {
            ManifestSection::PatchTable => {
                let segs = parse_toml_path_segments(k);
                if segs.len() == 1 {
                    let (path_opt, _) = parse_inline_dep_table(v);
                    if let Some(rel) = path_opt {
                        dirs.push(normalize_path(&resolve_base.join(rel)));
                    }
                } else if segs.len() == 2 && segs[1] == "path" {
                    if let Some(rel) = parse_toml_string_literal(v) {
                        dirs.push(normalize_path(&resolve_base.join(rel)));
                    }
                }
            }
            ManifestSection::PatchDepSubtable => {
                let segs = parse_toml_path_segments(k);
                if segs.len() == 1 && segs[0] == "path" {
                    if let Some(rel) = parse_toml_string_literal(v) {
                        dirs.push(normalize_path(&resolve_base.join(rel)));
                    }
                }
            }
            _ => {}
        }
    }
    dirs
}

/// Extract local `path = "..."` crate directories declared under `[patch.*]` sections in a
/// Cargo manifest or `.cargo/{config,host}.toml` file, resolving relative paths against
/// `resolve_base` (the workspace root).
fn extract_patch_local_dirs(toml_path: &Path, resolve_base: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(toml_path) else {
        return Vec::new();
    };
    extract_patch_local_dirs_str(&text, resolve_base)
}

fn verify_patch_and_path_helpers() {
    let root = Path::new("/ws/repo");
    assert_eq!(
        rel_forward_slash(root, Path::new("/ws/repo/crates/glyph-desk")),
        "crates/glyph-desk"
    );
    assert_eq!(
        rel_forward_slash(root, Path::new("/ws/rmuxai/crates/agent-dp-wire")),
        "../rmuxai/crates/agent-dp-wire"
    );
    let sample = r#"
[patch."https://github.com/example/upstream"]
alpha = { path = "../upstream/crates/alpha" }
beta.path = '../upstream/crates/beta'

[patch."https://github.com/example/upstream".gamma]
path = "../upstream/crates/gamma"

[dev-dependencies]
ignored = { path = "../ignored" }
"#;
    let parsed = extract_patch_local_dirs_str(sample, root);
    assert_eq!(
        parsed,
        vec![
            PathBuf::from("/ws/upstream/crates/alpha"),
            PathBuf::from("/ws/upstream/crates/beta"),
            PathBuf::from("/ws/upstream/crates/gamma"),
        ]
    );
}

/// Extract all local path dependencies from `[dependencies]`, `[build-dependencies]`,
/// `[target.*.dependencies]`, and `[target.*.build-dependencies]` of `crate_dir/Cargo.toml`
/// (explicitly skipping `[dev-dependencies]` and `[target.*.dev-dependencies]`).
fn extract_code_dep_dirs(
    crate_dir: &Path,
    workspace_local_deps: &BTreeMap<String, PathBuf>,
) -> Vec<PathBuf> {
    let mut deps = Vec::new();
    let Ok(text) = fs::read_to_string(crate_dir.join("Cargo.toml")) else {
        return deps;
    };
    let mut section = ManifestSection::Other;
    for line in logical_toml_lines(&text) {
        if line.starts_with("[[") && line.ends_with("]]") {
            section = ManifestSection::Other;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = classify_section(&line[1..line.len() - 1]);
            continue;
        }
        let Some((k, v)) = split_key_value(&line) else {
            continue;
        };
        match &section {
            ManifestSection::CodeDepsTable => {
                let segs = parse_toml_path_segments(k);
                if segs.len() == 1 {
                    let (path_opt, is_ws) = parse_inline_dep_table(v);
                    if let Some(rel) = path_opt {
                        deps.push(normalize_path(&crate_dir.join(rel)));
                    } else if is_ws {
                        if let Some(ws_dir) = workspace_local_deps.get(&segs[0]) {
                            deps.push(ws_dir.clone());
                        }
                    }
                } else if segs.len() == 2 && segs[1] == "path" {
                    if let Some(rel) = parse_toml_string_literal(v) {
                        deps.push(normalize_path(&crate_dir.join(rel)));
                    }
                } else if segs.len() == 2 && segs[1] == "workspace" && v.trim() == "true" {
                    if let Some(ws_dir) = workspace_local_deps.get(&segs[0]) {
                        deps.push(ws_dir.clone());
                    }
                }
            }
            ManifestSection::CodeDepSubtable(dep) => {
                let segs = parse_toml_path_segments(k);
                if segs.len() == 1 && segs[0] == "path" {
                    if let Some(rel) = parse_toml_string_literal(v) {
                        deps.push(normalize_path(&crate_dir.join(rel)));
                    }
                } else if segs.len() == 1 && segs[0] == "workspace" && v.trim() == "true" {
                    if let Some(ws_dir) = workspace_local_deps.get(dep) {
                        deps.push(ws_dir.clone());
                    }
                }
            }
            _ => {}
        }
    }
    deps
}

fn collect_src_files(dir: &Path, out_files: &mut Vec<PathBuf>, watch_dirs: &mut BTreeSet<PathBuf>) {
    watch_dirs.insert(dir.to_path_buf());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    children.sort();
    for path in children {
        if path.file_name().is_some_and(|n| n == "target") {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_src_files(&path, out_files, watch_dirs);
        } else if meta.is_file() {
            out_files.push(path);
        }
    }
}

fn rustc_version_string() -> String {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// Compute the deterministic 64-hex SHA-256 `G3D_DESK_CODE_HASH` and return all existing files
/// and directories that must be watched via `cargo:rerun-if-changed`.
fn compute_desk_code_hash(manifest_dir: &Path) -> (String, BTreeSet<PathBuf>) {
    verify_sha256_vectors();
    verify_patch_and_path_helpers();

    let manifest_norm = normalize_path(manifest_dir);
    let workspace_root = find_workspace_root(&manifest_norm);
    let workspace_local_deps = extract_workspace_local_deps(&workspace_root);

    let mut closure: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(manifest_norm.clone());
    // Follow any local `path = "..."` overrides in `[patch.*]` sections of root `Cargo.toml`,
    // `.cargo/config.toml`, or `.cargo/host.toml` so path-patched upstream crates (e.g.
    // `agent-dp-wire`, `rmux-ipc`) and their transitive local deps trigger service restart.
    for patch_file in [
        workspace_root.join("Cargo.toml"),
        workspace_root.join(".cargo/config.toml"),
        workspace_root.join(".cargo/host.toml"),
    ] {
        for patched_dir in extract_patch_local_dirs(&patch_file, &workspace_root) {
            queue.push_back(patched_dir);
        }
    }

    while let Some(crate_dir) = queue.pop_front() {
        if !crate_dir.join("Cargo.toml").is_file() {
            continue;
        }
        let rel_key = rel_forward_slash(&workspace_root, &crate_dir);
        if closure.contains_key(&rel_key) {
            continue;
        }
        for dep_dir in extract_code_dep_dirs(&crate_dir, &workspace_local_deps) {
            queue.push_back(dep_dir);
        }
        closure.insert(rel_key, crate_dir);
    }

    let mut watch = BTreeSet::new();
    let dot_cargo_dir = workspace_root.join(".cargo");
    if dot_cargo_dir.is_dir() {
        watch.insert(dot_cargo_dir);
    }
    let mut h = Sha256::new();
    h.update(b"g3d-desk-code-hash-v1\0");

    // Compiler and Cargo build configuration (hashed only, never embedded as paths; excludes git
    // HEAD/rev/dirty state). Including `RUSTFLAGS` and `CARGO_ENCODED_RUSTFLAGS` ensures flag
    // changes such as `--pgo` trigger a service restart cleanly.
    for var in [
        "PROFILE",
        "OPT_LEVEL",
        "TARGET",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
    ] {
        let val = std::env::var(var).unwrap_or_default();
        hash_kv(&mut h, "env", var, val.as_bytes());
    }
    let rustc_ver = rustc_version_string();
    hash_kv(&mut h, "rustc", "version", rustc_ver.as_bytes());

    let mut features: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k.starts_with("CARGO_FEATURE_"))
        .collect();
    features.sort();
    for (k, v) in features {
        hash_kv(&mut h, "feature", &k, v.as_bytes());
    }

    // Workspace root manifests and toolchain/Cargo config (including optional `.cargo/host.toml`).
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".cargo/host.toml",
    ] {
        let abs = workspace_root.join(rel);
        if abs.is_file() {
            watch.insert(abs.clone());
            let bytes = fs::read(&abs).unwrap_or_default();
            hash_kv(&mut h, "file", rel, &bytes);
        } else {
            hash_kv(&mut h, "absent", rel, b"");
        }
    }

    // Sorted transitive crate closure: `Cargo.toml`, optional `build.rs`, and all files in `src/`.
    for crate_dir in closure.values() {
        let cargo_toml = crate_dir.join("Cargo.toml");
        if cargo_toml.is_file() {
            watch.insert(cargo_toml.clone());
            let rel = rel_forward_slash(&workspace_root, &cargo_toml);
            let bytes = fs::read(&cargo_toml).unwrap_or_default();
            hash_kv(&mut h, "file", &rel, &bytes);
        }

        let build_rs = crate_dir.join("build.rs");
        if build_rs.is_file() {
            watch.insert(build_rs.clone());
            let rel = rel_forward_slash(&workspace_root, &build_rs);
            let bytes = fs::read(&build_rs).unwrap_or_default();
            hash_kv(&mut h, "file", &rel, &bytes);
        }

        let src_dir = crate_dir.join("src");
        if src_dir.is_dir() {
            let mut src_files = Vec::new();
            collect_src_files(&src_dir, &mut src_files, &mut watch);
            let mut rel_files: Vec<(String, PathBuf)> = src_files
                .into_iter()
                .map(|p| (rel_forward_slash(&workspace_root, &p), p))
                .collect();
            rel_files.sort_by(|a, b| a.0.cmp(&b.0));
            for (rel, abs) in rel_files {
                watch.insert(abs.clone());
                let bytes = fs::read(&abs).unwrap_or_default();
                hash_kv(&mut h, "file", &rel, &bytes);
            }
        }
    }

    (h.finalize_hex(), watch)
}

fn git_bytes(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // `--no-optional-locks` keeps git queries from rewriting the index and retriggering builds.
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(out.stdout)
}

fn git_str(dir: &Path, args: &[&str]) -> Option<String> {
    git_bytes(dir, args)
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn top_level_component(rel: &str) -> Option<&str> {
    let trimmed = rel.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.split('/').next().unwrap_or(trimmed))
}

fn watch_paths(dir: &Path, toplevel: Option<&Path>, status_z: &[u8]) -> BTreeSet<PathBuf> {
    let abs = |p: String| {
        let p = PathBuf::from(p);
        if p.is_absolute() {
            p
        } else {
            dir.join(p)
        }
    };
    let Some(git_dir) = git_str(dir, &["rev-parse", "--git-dir"]).map(abs) else {
        return BTreeSet::new();
    };
    let common = git_str(dir, &["rev-parse", "--git-common-dir"])
        .map(abs)
        .unwrap_or_else(|| git_dir.clone());
    let mut watch = BTreeSet::new();
    watch.insert(git_dir.join("HEAD"));
    watch.insert(git_dir.join("index"));
    if let Some(head_ref) = git_str(dir, &["symbolic-ref", "-q", "HEAD"]) {
        let loose = common.join(head_ref);
        if loose.exists() {
            watch.insert(loose);
        } else {
            watch.insert(common.join("packed-refs"));
            let refs_heads = common.join("refs/heads");
            let mut anc = loose.parent();
            while let Some(parent) = anc {
                if !parent.starts_with(&refs_heads) {
                    break;
                }
                if parent.exists() {
                    watch.insert(parent.to_path_buf());
                    break;
                }
                anc = parent.parent();
            }
        }
    }

    if let Some(root) = toplevel {
        if let Some(tracked) = git_bytes(root, &["ls-files", "-z"]) {
            for entry in tracked.split(|&b| b == 0) {
                if let Ok(rel) = std::str::from_utf8(entry) {
                    if let Some(top) = top_level_component(rel) {
                        watch.insert(root.join(top));
                    }
                }
            }
        }
        let mut fields = status_z.split(|&b| b == 0);
        while let Some(entry) = fields.next() {
            if entry.len() < 4 {
                continue;
            }
            let xy = &entry[..2];
            if xy.contains(&b'R') || xy.contains(&b'C') {
                let _ = fields.next();
            }
            if xy == b"??" {
                if let Ok(rel) = std::str::from_utf8(&entry[3..]) {
                    if let Some(top) = top_level_component(rel) {
                        watch.insert(root.join(top));
                    }
                }
            }
        }
    }

    watch.into_iter().filter(|p| p.exists()).collect()
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let (code_hash, mut all_watch) = compute_desk_code_hash(&manifest_dir);
    all_watch.insert(manifest_dir.join("build.rs"));

    for var in [
        "PROFILE",
        "OPT_LEVEL",
        "TARGET",
        "RUSTC",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    let full_rev = git_str(&manifest_dir, &["rev-parse", "HEAD"]).unwrap_or_default();
    let short_rev = git_str(&manifest_dir, &["rev-parse", "--short=8", "HEAD"]).unwrap_or_default();
    let commit_time = Command::new("git")
        .arg("-C")
        .arg(&manifest_dir)
        .arg("--no-optional-locks")
        .env("TZ", "UTC")
        .args([
            "show",
            "-s",
            "--format=%cd",
            "--date=format-local:%Y-%m-%dT%H:%M:%SZ",
            "HEAD",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();

    let dirty = if !full_rev.is_empty() {
        let toplevel = git_str(&manifest_dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        let status_dir = toplevel.as_deref().unwrap_or(&manifest_dir);
        let status_z = git_bytes(status_dir, &["status", "--porcelain", "-z"]);
        if let Some(ref bytes) = status_z {
            all_watch.extend(watch_paths(&manifest_dir, toplevel.as_deref(), bytes));
        }
        status_z.map(|b| !b.is_empty())
    } else {
        None
    };

    for p in all_watch.into_iter().filter(|p| p.exists()) {
        println!("cargo:rerun-if-changed={}", p.display());
    }

    println!("cargo:rustc-env=G3D_DESK_CODE_HASH={code_hash}");
    println!("cargo:rustc-env=G3D_DESK_BUILD_REV={full_rev}");
    println!("cargo:rustc-env=G3D_DESK_SHORT_REV={short_rev}");
    println!("cargo:rustc-env=G3D_DESK_COMMIT_TIME={commit_time}");
    let dirty_flag = match dirty {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    println!("cargo:rustc-env=G3D_DESK_LOCAL_CHANGES={dirty_flag}");
}
