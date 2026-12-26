//! Pure-Rust port of `tools/vendor-manifest.py`: verify `tools/vendor/SHA256SUMS`,
//! re-derive `tools/vendor/hb.{cjs,wasm}` in memory, pin third-party fetch hashes,
//! and regenerate `tools/vendor/{SHA256SUMS,PROVENANCE.md}` reading `build.toml`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::paths::root as workspace_root;

/// CLI flags for `vendor-manifest` (replacing `tools/vendor-manifest.py [--check]`).
#[derive(Args, Debug, Clone)]
pub(crate) struct VendorManifestArgs {
    /// Verify local hashes, re-derivations, and third-party fetch pins only.
    #[arg(long)]
    pub check: bool,
}

/// Local path in this repo -> path it came from in the web repo.
const VENDORED: &[(&str, &str)] = &[
    (
        "tools/vendor/ref/tools/headlessFontChain.mjs",
        "tools/headlessFontChain.mjs",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-r3f/src/coreRanges.js",
        "packages/glyph3d-r3f/src/coreRanges.js",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/shaping/FontChain.js",
        "packages/glyph3d-core/src/shaping/FontChain.js",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/shaping/HarfBuzzShaper.js",
        "packages/glyph3d-core/src/shaping/HarfBuzzShaper.js",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/shaping/MonospaceShapeCache.js",
        "packages/glyph3d-core/src/shaping/MonospaceShapeCache.js",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/shaping/vendor/harfbuzz.js",
        "packages/glyph3d-core/src/shaping/vendor/harfbuzz.js",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/shaping/vendor/hb.js",
        "packages/glyph3d-core/src/shaping/vendor/hb.js",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/shaping/vendor/hbjs.js",
        "packages/glyph3d-core/src/shaping/vendor/hbjs.js",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/shaping/vendor/hb.wasm",
        "packages/glyph3d-core/src/shaping/vendor/hb.wasm",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/fonts/Cousine-Regular.ttf",
        "packages/glyph3d-core/src/fonts/Cousine-Regular.ttf",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/fonts/MesloLGS-NF-Mono.ttf",
        "packages/glyph3d-core/src/fonts/MesloLGS-NF-Mono.ttf",
    ),
    (
        "tools/vendor/ref/packages/glyph3d-core/src/fonts/DejaVuSans.ttf",
        "packages/glyph3d-core/src/fonts/DejaVuSans.ttf",
    ),
    (
        "tools/vendor/ref/app/public/slug-core/slug-core.1tstke3lync.bin",
        "app/public/slug-core/slug-core.1tstke3lync.bin",
    ),
    (
        "engine/fixtures/inputs/foldGeometry.js",
        "packages/glyph3d-core/src/core/foldGeometry.js",
    ),
    (
        "engine/fixtures/inputs/glyphPipelineKernels.js",
        "packages/glyph3d-core/src/compute/glyphPipelineKernels.js",
    ),
    (
        "engine/fixtures/inputs/glyphPipelineReference.js",
        "packages/glyph3d-core/src/compute/glyphPipelineReference.js",
    ),
    (
        "engine/fixtures/inputs/GlyphTrie.js",
        "packages/glyph3d-core/src/compute/GlyphTrie.js",
    ),
    ("schema/glyph-identity.json", "schema/glyph-identity.json"),
];

#[derive(Clone, Copy)]
enum Derivation {
    StripEsmDefaultExport,
    Verbatim,
}

impl Derivation {
    fn apply(self, src: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            Derivation::Verbatim => Ok(src.to_vec()),
            Derivation::StripEsmDefaultExport => {
                let tail = b"export default createHarfBuzz;\n";
                if let Some(stripped) = src.strip_suffix(tail) {
                    Ok(stripped.to_vec())
                } else {
                    Err(
                        "ERROR  ref hb.js no longer ends with `export default createHarfBuzz;` \
                         — the documented hb.cjs derivation does not hold"
                            .to_string(),
                    )
                }
            }
        }
    }
}

struct DerivedSpec {
    local: &'static str,
    source: &'static str,
    derive: Derivation,
    how: &'static str,
}

const DERIVED: &[DerivedSpec] = &[
    DerivedSpec {
        local: "tools/vendor/hb.cjs",
        source: "tools/vendor/ref/packages/glyph3d-core/src/shaping/vendor/hb.js",
        derive: Derivation::StripEsmDefaultExport,
        how: "drop the trailing `export default createHarfBuzz;` line",
    },
    DerivedSpec {
        local: "tools/vendor/hb.wasm",
        source: "tools/vendor/ref/packages/glyph3d-core/src/shaping/vendor/hb.wasm",
        derive: Derivation::Verbatim,
        how: "verbatim copy",
    },
];

struct ThirdPartySpec {
    local: &'static str,
    project: &'static str,
    url: &'static str,
    tag: &'static str,
    commit: &'static str,
    sha256: &'static str,
    license: &'static str,
    why: &'static str,
}

const THIRD_PARTY: &[ThirdPartySpec] = &[
    ThirdPartySpec {
        local: "tools/vendor/third-party/noto-emoji/NotoColorEmoji.ttf",
        project: "googlefonts/noto-emoji",
        url: "https://raw.githubusercontent.com/googlefonts/noto-emoji/v2.051/fonts/NotoColorEmoji.ttf",
        tag: "v2.051",
        commit: "6202fe7c20dd5e1727a4c3c01604edc176c576da",
        sha256: "72a635cb3d2f3524c51620cdde406b217204e8a6a06c6a096ff8ed4b5fd6e27b",
        license: "SIL Open Font License 1.1 (LICENSE.txt beside it, from the same tag)",
        why: "the colour-emoji bitmap source for assets/atlas/emoji-sheet.bin; \
              CBDT/CBLC, one 109 ppem strike, 3,985 PNG glyphs of 136x128",
    },
    ThirdPartySpec {
        local: "tools/vendor/third-party/noto-emoji/LICENSE.txt",
        project: "googlefonts/noto-emoji",
        url: "https://raw.githubusercontent.com/googlefonts/noto-emoji/v2.051/fonts/LICENSE",
        tag: "v2.051",
        commit: "6202fe7c20dd5e1727a4c3c01604edc176c576da",
        sha256: "6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2",
        license: "the OFL text itself",
        why: "the font's licence travels with the font",
    },
    ThirdPartySpec {
        local: "tools/vendor/third-party/unicode-ucd/GraphemeBreakProperty.txt",
        project: "unicode.org UCD",
        url: "https://www.unicode.org/Public/17.0.0/ucd/auxiliary/GraphemeBreakProperty.txt",
        tag: "17.0.0",
        commit: "release-dir",
        sha256: "d6b51d1d2ae5c33b451b7ed994b48f1f4dc62b2272a5831e7fd418514a6bae89",
        license: "Unicode Terms of Use (license.txt beside it)",
        why: "Grapheme_Cluster_Break classes for the cluster-mode segmentation \
              rule — the source tools/gen_cluster_table.py reads",
    },
    ThirdPartySpec {
        local: "tools/vendor/third-party/unicode-ucd/emoji-data.txt",
        project: "unicode.org UCD",
        url: "https://www.unicode.org/Public/17.0.0/ucd/emoji/emoji-data.txt",
        tag: "17.0.0",
        commit: "release-dir",
        sha256: "2cb2bb9455cda83e8481541ecf5b6dfda66a3bb89efa3fa7c5297eccf607b72b",
        license: "Unicode Terms of Use (license.txt beside it)",
        why: "Extended_Pictographic / Emoji_Modifier / keycap classes for the \
              same generator — cluster head/trailer candidacy",
    },
    ThirdPartySpec {
        local: "tools/vendor/third-party/unicode-ucd/license.txt",
        project: "unicode.org UCD",
        url: "https://www.unicode.org/license.txt",
        tag: "17.0.0",
        commit: "release-dir",
        sha256: "e7a93b009565cfce55919a381437ac4db883e9da2126fa28b91d12732bc53d96",
        license: "the Unicode Terms of Use text itself",
        why: "the licence travels with the data",
    },
];

const RMUXAI_REPO: &str = "tikimcfee/rmuxai";
const RMUXAI_COMMIT: &str = "fbdfb2f69ec9bd41a4171083c1c77a4d96be6462";
const RMUXAI_LOCAL_DIR: &str = "tools/vendor/rmuxai/crates/agent-transcript/testdata/corpus";

const RMUXAI_RELS: &[&str] = &[
    "README.md",
    "agy/conversation.events.jsonl",
    "claude/basic-turn.events.jsonl",
    "claude/derived-turns.events.jsonl",
    "claude/held-delivery.events.jsonl",
    "claude/mid-turn-queued.events.jsonl",
    "claude/notification-and-commands.events.jsonl",
    "claude/requests.events.jsonl",
    "claude/rewind.events.jsonl",
    "claude/session-meta.events.jsonl",
    "claude/subagent.events.jsonl",
    "claude/subagent/subagents/agent-a3f9c2e17b4d5e608.events.jsonl",
    "claude/system-records.events.jsonl",
    "claude/tool-results.events.jsonl",
    "kimi/interleaved.events.jsonl",
];

const FIXTURE_ORACLE_PINS: &[(&str, &str)] = &[
    ("engine/fixtures/inputs/GlyphTrie.js", "70ce30e"),
    ("engine/fixtures/inputs/foldGeometry.js", "70ce30e"),
    ("engine/fixtures/inputs/glyphPipelineKernels.js", "59a2a44"),
    (
        "engine/fixtures/inputs/glyphPipelineReference.js",
        "70ce30e",
    ),
];

fn rmuxai_paths() -> Vec<String> {
    RMUXAI_RELS
        .iter()
        .map(|rel| format!("{RMUXAI_LOCAL_DIR}/{rel}"))
        .collect()
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(sha256_hex_bytes(&bytes))
}

fn prefix(s: &str, max_bytes: usize) -> &str {
    &s[..s.len().min(max_bytes)]
}

/// Pure safe UTC `YYYY-MM-DD` from Unix epoch seconds (Howard Hinnant's civil-from-days).
fn iso_date_from_unix_secs(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn today_iso_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso_date_from_unix_secs(secs)
}

/// Read the declared fixture count from `<repo_root>/build.toml` `[artifact.fixtures] counts.pipe`.
pub(crate) fn fixture_count(repo_root: &Path) -> Result<u64, String> {
    let build_toml = repo_root.join("build.toml");
    let text = fs::read_to_string(&build_toml).map_err(|e| {
        format!(
            "ERROR  cannot read fixture counts from build.toml \
             (expected [artifact.fixtures] counts = {{ \"pipe\" = N }}): {e}\n       \
             refusing to write PROVENANCE.md with an unverifiable corpus size"
        )
    })?;
    let parsed: toml::Value = toml::from_str(&text).map_err(|e| {
        format!(
            "ERROR  cannot read fixture counts from build.toml \
             (expected [artifact.fixtures] counts = {{ \"pipe\" = N }}): {e}\n       \
             refusing to write PROVENANCE.md with an unverifiable corpus size"
        )
    })?;
    let pipe = parsed
        .get("artifact")
        .and_then(|v| v.get("fixtures"))
        .and_then(|v| v.get("counts"))
        .and_then(|v| v.get("pipe"))
        .and_then(toml::Value::as_integer)
        .ok_or_else(|| {
            "ERROR  cannot read fixture counts from build.toml \
             (expected [artifact.fixtures] counts = { \"pipe\" = N }): missing integer pipe\n       \
             refusing to write PROVENANCE.md with an unverifiable corpus size"
                .to_string()
        })?;
    if pipe <= 0 {
        return Err(format!(
            "ERROR  cannot read fixture counts from build.toml \
             (expected [artifact.fixtures] counts = {{ \"pipe\" = N }}): non-positive count: pipe={pipe}\n       \
             refusing to write PROVENANCE.md with an unverifiable corpus size"
        ));
    }
    Ok(pipe as u64)
}

/// Summary returned by [`check_vendor_manifest`] on success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VendorCheckSummary {
    pub(crate) file_count: usize,
    pub(crate) derived_count: usize,
    pub(crate) third_party_count: usize,
}

/// Port of `tools/vendor-manifest.py --check`: verify local SHA256SUMS, in-memory
/// `hb.cjs`/`hb.wasm` re-derivations, and `THIRD_PARTY` fetch hashes.
pub(crate) fn check_vendor_manifest(repo_root: &Path) -> Result<VendorCheckSummary, Vec<String>> {
    let sums_path = repo_root.join("tools/vendor/SHA256SUMS");
    if !sums_path.exists() {
        return Err(vec!["tools/vendor/SHA256SUMS is missing".to_string()]);
    }
    let sums_text = fs::read_to_string(&sums_path)
        .map_err(|e| vec![format!("tools/vendor/SHA256SUMS: {e}")])?;

    let mut want: BTreeMap<String, String> = BTreeMap::new();
    let mut bad: Vec<String> = Vec::new();
    for (idx, line) in sums_text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match line.split_once("  ") {
            Some((h, path)) => {
                want.insert(path.to_string(), h.to_string());
            }
            None => {
                bad.push(format!(
                    "tools/vendor/SHA256SUMS:{}: malformed line (missing two-space separator)",
                    idx + 1
                ));
            }
        }
    }

    let mut tracked: BTreeSet<String> = BTreeSet::new();
    for (local, _) in VENDORED {
        tracked.insert((*local).to_string());
    }
    for spec in DERIVED {
        tracked.insert(spec.local.to_string());
    }
    for spec in THIRD_PARTY {
        tracked.insert(spec.local.to_string());
    }
    for local in rmuxai_paths() {
        tracked.insert(local);
    }

    for (path, expected_hash) in &want {
        let full = repo_root.join(path);
        if !full.exists() {
            bad.push(format!("{path}: MISSING"));
        } else {
            match sha256_file(&full) {
                Ok(actual) if &actual == expected_hash => {}
                Ok(_) => bad.push(format!(
                    "{path}: hash differs — a tracked file was edited in place"
                )),
                Err(e) => bad.push(e),
            }
        }
    }

    for m in tracked.difference(&want.keys().cloned().collect()) {
        bad.push(format!(
            "{m}: tracked but absent from SHA256SUMS (regenerate the manifest)"
        ));
    }
    for e in want
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>()
        .difference(&tracked)
    {
        bad.push(format!(
            "{e}: in SHA256SUMS but no longer tracked (regenerate the manifest)"
        ));
    }

    // Semantic pin: re-derive each DERIVED file from its ref source in memory.
    for spec in DERIVED {
        let dp = repo_root.join(spec.local);
        let sp = repo_root.join(spec.source);
        if !dp.exists() || !sp.exists() {
            continue;
        }
        match (fs::read(&sp), fs::read(&dp)) {
            (Ok(src_bytes), Ok(dst_bytes)) => match spec.derive.apply(&src_bytes) {
                Ok(derived) => {
                    if derived != dst_bytes {
                        bad.push(format!(
                            "{}: no longer matches re-derivation from {}",
                            spec.local, spec.source
                        ));
                    }
                }
                Err(e) => bad.push(e),
            },
            (Err(e), _) => bad.push(format!("{}: {e}", spec.source)),
            (_, Err(e)) => bad.push(format!("{}: {e}", spec.local)),
        }
    }

    // Third-party pin: SHA256SUMS must agree with the recorded fetch hash.
    for spec in THIRD_PARTY {
        if let Some(recorded) = want.get(spec.local) {
            if recorded != spec.sha256 {
                bad.push(format!(
                    "{}: SHA256SUMS disagrees with the recorded fetch hash ({}) — \
                     update THIRD_PARTY or re-fetch",
                    spec.local, spec.url
                ));
            }
        }
    }

    if bad.is_empty() {
        Ok(VendorCheckSummary {
            file_count: want.len(),
            derived_count: DERIVED.len(),
            third_party_count: THIRD_PARTY.len(),
        })
    } else {
        Err(bad)
    }
}

fn recorded_upstream(prov_path: &Path) -> (String, BTreeMap<String, String>) {
    let Ok(text) = fs::read_to_string(prov_path) else {
        return (
            "unknown (web repo not present)".to_string(),
            BTreeMap::new(),
        );
    };
    let commit_re = Regex::new(r"(?m)^  upstream commit  (.+)$").expect("valid regex");
    let commit = commit_re
        .captures(&text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_else(|| "unknown (web repo not present)".to_string());
    let mut verdicts = BTreeMap::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() == 7 && cells[1].starts_with('`') && cells[2].starts_with('`') {
            verdicts.insert(cells[1].trim_matches('`').to_string(), cells[5].to_string());
        }
    }
    (commit, verdicts)
}

fn rmuxai_verdicts(
    repo_root: &Path,
    prov_path: &Path,
    rmuxai_checkout: Option<&Path>,
) -> Result<BTreeMap<String, String>, String> {
    let rmuxai_list = rmuxai_paths();
    let checkout_present = rmuxai_checkout.is_some_and(|p| p.join(".git").exists());
    if !checkout_present {
        let mut kept = BTreeMap::new();
        if let Ok(text) = fs::read_to_string(prov_path) {
            let prefix_tick = format!("`{RMUXAI_LOCAL_DIR}");
            for line in text.lines() {
                let cells: Vec<&str> = line.split('|').map(str::trim).collect();
                if cells.len() == 6 && cells[1].starts_with(&prefix_tick) {
                    kept.insert(cells[1].trim_matches('`').to_string(), cells[4].to_string());
                }
            }
        }
        return Ok(rmuxai_list
            .into_iter()
            .map(|local| {
                let v = kept
                    .get(&local)
                    .cloned()
                    .unwrap_or_else(|| "n/a".to_string());
                (local, v)
            })
            .collect());
    }

    let checkout = rmuxai_checkout.unwrap();
    let mut verdicts = BTreeMap::new();
    for local in rmuxai_list {
        let upstream = local.strip_prefix("tools/vendor/rmuxai/").unwrap_or(&local);
        let out = Command::new("git")
            .args([
                "-C",
                &checkout.to_string_lossy(),
                "show",
                &format!("{RMUXAI_COMMIT}:{upstream}"),
            ])
            .output()
            .map_err(|e| format!("failed to run git show for {upstream}: {e}"))?;
        let verdict = if !out.status.success() {
            "MISSING at pin".to_string()
        } else {
            let local_bytes =
                fs::read(repo_root.join(&local)).map_err(|e| format!("{local}: {e}"))?;
            if out.stdout == local_bytes {
                "yes".to_string()
            } else {
                "MISMATCH".to_string()
            }
        };
        verdicts.insert(local, verdict);
    }
    Ok(verdicts)
}

/// Rendered contents of `tools/vendor/SHA256SUMS` and `tools/vendor/PROVENANCE.md`.
#[derive(Debug, Clone)]
pub(crate) struct RenderedManifest {
    pub(crate) sha256sums: String,
    pub(crate) provenance: String,
    pub(crate) total_files: usize,
    pub(crate) rmuxai_bad: Vec<String>,
    pub(crate) upstream_mismatches: Vec<String>,
    pub(crate) web_present: bool,
    pub(crate) derived_broken: Vec<String>,
}

/// Render `SHA256SUMS` and `PROVENANCE.md` in memory without modifying disk.
pub(crate) fn render_manifest(
    repo_root: &Path,
    web: Option<&Path>,
    rmuxai_checkout: Option<&Path>,
    today: &str,
) -> Result<RenderedManifest, String> {
    let pipe = fixture_count(repo_root)?;
    let prov_path = repo_root.join("tools/vendor/PROVENANCE.md");

    let web_present = web.is_some_and(|w| w.join(".git").exists());
    let (upstream, kept) = if web_present {
        let web_dir = web.unwrap();
        let out = Command::new("git")
            .args(["-C", &web_dir.to_string_lossy(), "rev-parse", "HEAD"])
            .output()
            .map_err(|e| format!("failed to run git rev-parse HEAD in web repo: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git rev-parse HEAD in {} failed: {}",
                web_dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        (
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
            BTreeMap::new(),
        )
    } else {
        let (mut up, kept) = recorded_upstream(&prov_path);
        let strip_re = Regex::new(r"\s*\(recorded.*\)$").expect("valid regex");
        up = strip_re.replace(&up, "").into_owned();
        up.push_str(&format!(
            "  (recorded; web repo not present at regeneration on {today})"
        ));
        (up, kept)
    };

    let mut sum_pairs: Vec<(String, String)> = Vec::new();

    // 1. Vendored web-repo files (sorted by local path).
    let mut vendored_sorted: Vec<(&str, &str)> = VENDORED.to_vec();
    vendored_sorted.sort_by_key(|(local, _)| *local);
    let mut rows: Vec<(&str, &str, String, String, u64)> =
        Vec::with_capacity(vendored_sorted.len());
    for (local, up) in vendored_sorted {
        let lp = repo_root.join(local);
        let ls = sha256_file(&lp)?;
        let sz = fs::metadata(&lp)
            .map_err(|e| format!("{local}: {e}"))?
            .len();
        let verdict = if web_present {
            let upp = web.unwrap().join(up);
            if upp.exists() {
                if sha256_file(&upp)? == ls {
                    "yes".to_string()
                } else {
                    "MISMATCH".to_string()
                }
            } else {
                "n/a".to_string()
            }
        } else {
            kept.get(local)
                .cloned()
                .unwrap_or_else(|| "n/a".to_string())
        };
        rows.push((local, up, ls.clone(), verdict, sz));
        sum_pairs.push((local.to_string(), ls));
    }

    // 2. Third-party files (sorted by local path).
    let mut third_sorted: Vec<&ThirdPartySpec> = THIRD_PARTY.iter().collect();
    third_sorted.sort_by_key(|s| s.local);
    let mut trows: Vec<(&ThirdPartySpec, u64)> = Vec::with_capacity(third_sorted.len());
    for spec in third_sorted {
        let lp = repo_root.join(spec.local);
        let ls = sha256_file(&lp)?;
        if ls != spec.sha256 {
            return Err(format!(
                "ERROR  {}: on-disk sha256 {}… is not the recorded fetch hash {}… — \
                 re-fetch from {} or update THIRD_PARTY; \
                 refusing to write a manifest that contradicts itself",
                spec.local,
                prefix(&ls, 16),
                prefix(spec.sha256, 16),
                spec.url
            ));
        }
        let sz = fs::metadata(&lp)
            .map_err(|e| format!("{}: {e}", spec.local))?
            .len();
        trows.push((spec, sz));
        sum_pairs.push((spec.local.to_string(), ls));
    }

    // 3. Derived files (sorted by local path).
    let mut derived_sorted: Vec<&DerivedSpec> = DERIVED.iter().collect();
    derived_sorted.sort_by_key(|s| s.local);
    let mut drows: Vec<(&DerivedSpec, String, u64, bool)> =
        Vec::with_capacity(derived_sorted.len());
    for spec in derived_sorted {
        let lp = repo_root.join(spec.local);
        let sp = repo_root.join(spec.source);
        let lp_bytes = fs::read(&lp).map_err(|e| format!("{}: {e}", spec.local))?;
        let sp_bytes = fs::read(&sp).map_err(|e| format!("{}: {e}", spec.source))?;
        let ls = sha256_hex_bytes(&lp_bytes);
        let holds = spec.derive.apply(&sp_bytes)? == lp_bytes;
        drows.push((spec, ls.clone(), lp_bytes.len() as u64, holds));
        sum_pairs.push((spec.local.to_string(), ls));
    }

    // 4. rmuxai conformance corpus files (in declared order).
    let rverdicts = rmuxai_verdicts(repo_root, &prov_path, rmuxai_checkout)?;
    let mut rrows: Vec<(String, u64, String, String)> = Vec::with_capacity(RMUXAI_RELS.len());
    for local in rmuxai_paths() {
        let lp = repo_root.join(&local);
        let ls = sha256_file(&lp)?;
        let sz = fs::metadata(&lp)
            .map_err(|e| format!("{local}: {e}"))?
            .len();
        let verdict = rverdicts
            .get(&local)
            .cloned()
            .unwrap_or_else(|| "n/a".to_string());
        rrows.push((local.clone(), sz, ls.clone(), verdict));
        sum_pairs.push((local, ls));
    }

    sum_pairs.sort();
    let mut sha256sums = String::new();
    for (p, h) in &sum_pairs {
        let _ = writeln!(sha256sums, "{h}  {p}");
    }

    let mut pins_sorted: Vec<(&str, &str)> = FIXTURE_ORACLE_PINS.to_vec();
    pins_sorted.sort_by_key(|(local, _)| *local);
    let mut pins = String::new();
    for (local, rev) in pins_sorted {
        let _ = writeln!(pins, "  {local:<52} {rev}");
    }

    let mut body = String::new();
    for (l, u, ls, verdict, sz) in &rows {
        let _ = writeln!(
            body,
            "| `{l}` | `{u}` | {sz} | `{}…` | {verdict} |",
            prefix(ls, 16)
        );
    }

    let mut tbody = String::new();
    let mut twhy = String::new();
    for (spec, sz) in &trows {
        let _ = writeln!(
            tbody,
            "| `{}` | {} | `{}` | `{}` | {sz} | `{}…` | {} |",
            spec.local,
            spec.project,
            spec.tag,
            prefix(spec.commit, 12),
            prefix(spec.sha256, 16),
            spec.license
        );
        let _ = writeln!(twhy, "- `{}` — {}", spec.local, spec.why);
    }

    let mut rbody = String::new();
    for (l, sz, ls, v) in &rrows {
        let _ = writeln!(rbody, "| `{l}` | {sz} | `{}…` | {v} |", prefix(ls, 16));
    }

    let mut dbody = String::new();
    for (spec, ls, sz, ok) in &drows {
        let holds_str = if *ok { "yes" } else { "NO — re-derive" };
        let _ = writeln!(
            dbody,
            "| `{}` | `{}` | {} | {sz} | `{}…` | {holds_str} |",
            spec.local,
            spec.source,
            spec.how,
            prefix(ls, 16)
        );
    }

    let provenance = format!(
        "# Vendored files — provenance

Everything in this tree that was copied from somewhere else, with where it
came from and its hash. Most of it is from `viz-web/glyph3d-js`; the
colour-emoji font is from its own upstream (see \"Third-party\" below).
Recorded because a vendored file with no recorded origin is indistinguishable
from a local invention six months later.

  upstream repo    viz-web/glyph3d-js
  upstream commit  {upstream}
  regenerated      {today}  (tools/vendor-manifest.py)

## The fixture oracle is pinned PER FILE

`engine/fixtures/gen.mjs` reproduces all {pipe} committed `.pipe.bin`
fixtures (the count read from `build.toml [artifact.fixtures]`) byte-for-byte, in this tree, with no web
repo present — but only from these
revisions. Today's upstream cannot: `glyphPipelineReference.js` stopped
exporting `FLOAT_LANES` at 3da6542 and the generators do not even load.

{pins}
A single \"upstream commit\" is the wrong model for these files and hid a real
defect: the `glyphPipelineKernels.js` vendored here until 2026-09-04 was
78,567 bytes, but `real-kernels.pipe.bin` embeds 90,515 — the file at 59a2a44.
The old copy matched its own recorded hash on every `--check` run. The gate
asked whether the file had been edited locally; it could not ask whether it
was the file the corpus came from. Byte-identical regeneration of the whole
corpus from these inputs — run by the battery's fixture gate on every pass —
is that check.

## Verifying

  LOCAL drift (did someone edit a vendored copy?) — no web repo needed:
      python3 tools/vendor-manifest.py --check
  This is the battery's `vendor-hashes` gate (build.toml).

  UPSTREAM drift (did the web repo move on?) — needs the web repo present:
      python3 tools/vendor-manifest.py     and read the last column.
  A difference is INFORMATION, not a failure: the native tree is trunk and is
  not obliged to track the web repo. Refreshing is a decision, never a reflex.

## What is here

| local path | upstream path | bytes | sha256 (local) | upstream matches |
|---|---|---:|---|:--:|
{body}
## Derived, not copied: `tools/vendor/hb.*`

These two are not upstream mirror entries — each is DERIVED from a vendored
ref file by the stated transformation, and `--check` re-runs that derivation
in memory on every pass. The bare hash catches a local edit; the
re-derivation catches the ref copy and the derived file drifting apart (e.g.
a refreshed ref with a stale derived twin). They exist because
`tools/export-atlas.mjs` (:87-91) must `require()` HarfBuzz from Node >= 22,
which refuses the ref `hb.js` — UMD with a trailing ESM `export default`
(ERR_AMBIGUOUS_MODULE_SYNTAX; Bun, the web repo's bake runtime, accepts it).

| local path | derived from | transformation | bytes | sha256 (local) | derivation holds |
|---|---|---|---:|---|:--:|
{dbody}
## Third-party: not from the web repo

Copied from another project at a RELEASE TAG and pinned to the commit that tag
resolved to on the day. There is no \"upstream matches\" column: a tag does not
move, and `--check` additionally requires SHA256SUMS to agree with the fetch
hash recorded in `THIRD_PARTY`, so a re-vendor that forgot the record is caught.

| local path | project | tag | commit | bytes | sha256 | licence |
|---|---|---|---|---:|---|---|
{tbody}
{twhy}
## rmuxai's event-stream corpus

The streams rmuxai's `agent transcript` must print for each conformance case
(and the corpus README that explains them), copied verbatim from
`{RMUXAI_REPO}` at commit `{RMUXAI_COMMIT}`, under
`{RMUXAI_LOCAL_DIR}` (rmuxai's own layout). The renderer reads agent sessions
only through rmuxai's `agent` CLI; `native/src/agent_transcript/tests.rs`
holds its reader to these. The last column says whether the file is rmuxai's
at that commit (checked against an rmuxai checkout named by `GLYPH_RMUXAI`;
kept as recorded when there is none). A newer corpus is a refresh: re-copy at
the new commit, update `RMUXAI_COMMIT`, regenerate.

| local path | bytes | sha256 | matches the pinned commit |
|---|---:|---|:--:|
{rbody}
## Notes

- `tools/vendor/ref/**` mirrors the web repo's LAYOUT exactly so every file stays
  byte-verbatim and `export-atlas.mjs` needs only one path constant. Do not edit
  these; a vendored file you edited is a fork you did not declare, which is what
  the `--check` gate exists to catch.
- `engine/fixtures/inputs/foldGeometry.js` and `glyphPipelineKernels.js` are
  FIXTURE CORPUS inputs, and they ARE read: `engine/fixtures/gen.mjs` loads
  `inputs/foldGeometry.js` at :93 (the `repo-file` fixture's source bytes) and
  `inputs/glyphPipelineKernels.js` at :175 (the `real-kernels` fixture). The
  generators DO run in this tree — `engine/glyph_schema.mjs` is emitted here by
  `tools/gen_schema.py` — and the battery's fixture gate regenerates the whole
  corpus from these inputs BYTE-IDENTICALLY on every pass. They are vendored so
  the corpus input is frozen at the pinned revisions above rather than drifting
  with upstream: today's upstream `glyphPipelineKernels.js` differs from the
  59a2a44 pin (`3da6542` landed after it), so an unpinned input would regenerate
  a DIFFERENT corpus and redden that gate.
- `schema/glyph-identity.json` is the source of truth for `tools/gen_schema.py`.
"
    );

    let rmuxai_bad = rrows
        .iter()
        .filter(|(_, _, _, v)| v != "yes" && v != "n/a")
        .map(|(l, _, _, _)| l.clone())
        .collect();
    let upstream_mismatches = rows
        .iter()
        .filter(|(_, _, _, v, _)| v == "MISMATCH")
        .map(|(l, _, _, _, _)| (*l).to_string())
        .collect();
    let derived_broken = drows
        .iter()
        .filter(|(_, _, _, ok)| !*ok)
        .map(|(s, _, _, _)| s.local.to_string())
        .collect();

    Ok(RenderedManifest {
        sha256sums,
        provenance,
        total_files: rows.len() + drows.len() + trows.len() + rrows.len(),
        rmuxai_bad,
        upstream_mismatches,
        web_present,
        derived_broken,
    })
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Run `vendor-manifest` (`--check` or regenerate) under `repo_root`.
pub(crate) fn run_vendor_manifest_in(repo_root: &Path, args: &VendorManifestArgs) -> ExitCode {
    if args.check {
        return match check_vendor_manifest(repo_root) {
            Ok(summary) => {
                println!(
                    "[check] {} files match tools/vendor/SHA256SUMS ({} also re-derived from their ref sources, {} third-party pinned to their fetch hash)",
                    summary.file_count, summary.derived_count, summary.third_party_count
                );
                ExitCode::SUCCESS
            }
            Err(bad) => {
                if bad.len() == 1 && bad[0] == "tools/vendor/SHA256SUMS is missing" {
                    println!("FAIL  tools/vendor/SHA256SUMS is missing");
                } else {
                    println!("FAIL  vendored-file drift:");
                    for b in &bad {
                        println!("        {b}");
                    }
                }
                ExitCode::from(1)
            }
        };
    }

    let web = non_empty_env_path("GLYPH_WEB");
    let rmuxai = non_empty_env_path("GLYPH_RMUXAI");
    let today = today_iso_utc();
    let rendered = match render_manifest(repo_root, web.as_deref(), rmuxai.as_deref(), &today) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };

    let sums_path = repo_root.join("tools/vendor/SHA256SUMS");
    let prov_path = repo_root.join("tools/vendor/PROVENANCE.md");
    if let Err(e) = fs::write(&sums_path, &rendered.sha256sums) {
        eprintln!("FAIL  could not write {}: {e}", sums_path.display());
        return ExitCode::from(1);
    }
    if let Err(e) = fs::write(&prov_path, &rendered.provenance) {
        eprintln!("FAIL  could not write {}: {e}", prov_path.display());
        return ExitCode::from(1);
    }
    println!(
        "[done] {} files -> SHA256SUMS + PROVENANCE.md",
        rendered.total_files
    );
    if !rendered.rmuxai_bad.is_empty() {
        println!(
            "WARNING  rmuxai corpus differs from the pinned commit: {}",
            rendered.rmuxai_bad.join(", ")
        );
    }
    let mism = if rendered.upstream_mismatches.is_empty() {
        "none".to_string()
    } else {
        rendered.upstream_mismatches.join(", ")
    };
    let suffix = if rendered.web_present {
        ""
    } else {
        " (as recorded; web repo not present)"
    };
    println!("upstream mismatches: {mism}{suffix}");
    if !rendered.derived_broken.is_empty() {
        println!(
            "WARNING  DERIVED re-derivation mismatch: {}",
            rendered.derived_broken.join(", ")
        );
        println!("         the recorded hash now pins bytes the documented derivation");
        println!("         does not produce — re-derive the file or fix DERIVED");
    }
    ExitCode::SUCCESS
}

/// CLI entrypoint against the workspace root.
pub(crate) fn run_vendor_manifest(args: &VendorManifestArgs) -> ExitCode {
    run_vendor_manifest_in(&workspace_root(), args)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "glyph-vendor-manifest-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stage_vendor_tree(dst: &Path) {
        let src = workspace_root();
        let mut files: Vec<String> = vec![
            "build.toml".to_string(),
            "tools/vendor/SHA256SUMS".to_string(),
            "tools/vendor/PROVENANCE.md".to_string(),
        ];
        for (l, _) in VENDORED {
            files.push((*l).to_string());
        }
        for s in DERIVED {
            files.push(s.local.to_string());
        }
        for s in THIRD_PARTY {
            files.push(s.local.to_string());
        }
        files.extend(rmuxai_paths());
        for rel in files {
            let to = dst.join(&rel);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::copy(src.join(&rel), to).unwrap();
        }
    }

    #[test]
    fn real_repo_passes_vendor_check_and_renders_byte_identical_sums_and_provenance() {
        let root = workspace_root();
        let summary = check_vendor_manifest(&root).expect("vendor-hashes passes on real repo");
        assert_eq!(summary.file_count, 40);
        assert_eq!(summary.derived_count, 2);
        assert_eq!(summary.third_party_count, 5);

        let committed_sums =
            fs::read_to_string(root.join("tools/vendor/SHA256SUMS")).expect("SHA256SUMS reads");
        let committed_prov = fs::read_to_string(root.join("tools/vendor/PROVENANCE.md"))
            .expect("PROVENANCE.md reads");

        // Extract the recorded regeneration date from the committed PROVENANCE.md so the
        // byte-for-byte check proves exact formatting regardless of the current wall-clock day.
        let date_re = Regex::new(r"(?m)^  regenerated      (\d{4}-\d{2}-\d{2})  ").unwrap();
        let recorded_date = date_re
            .captures(&committed_prov)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .expect("committed PROVENANCE.md has a YYYY-MM-DD regenerated date");

        let rendered = render_manifest(&root, None, None, recorded_date)
            .expect("render_manifest succeeds on real repo");
        assert_eq!(
            rendered.sha256sums, committed_sums,
            "generated SHA256SUMS must be 100% byte-identical to committed tools/vendor/SHA256SUMS"
        );
        // If PROVENANCE.md was regenerated with GLYPH_WEB present, its upstream commit line
        // omits the `(recorded; web repo not present at regeneration on ...)` suffix; strip
        // only that optional suffix when comparing so a live GLYPH_WEB regen does not redden
        // the offline test while still asserting byte-identity on every other character (V2).
        let suffix_re = Regex::new(
            r"  \(recorded; web repo not present at regeneration on \d{4}-\d{2}-\d{2}\)",
        )
        .unwrap();
        let norm_rendered = suffix_re.replace(&rendered.provenance, "");
        let norm_committed = suffix_re.replace(&committed_prov, "");
        assert_eq!(
            norm_rendered, norm_committed,
            "generated PROVENANCE.md must match committed tools/vendor/PROVENANCE.md"
        );
    }

    #[test]
    fn counterfactual_vendor_check_catches_hash_drift_missing_extra_derivation_and_third_party_pin()
    {
        // 1. Local edit to a tracked file.
        let tmp = TempDir::new("edit");
        stage_vendor_tree(&tmp.0);
        let schema = tmp.0.join("schema/glyph-identity.json");
        let mut bytes = fs::read(&schema).unwrap();
        bytes.push(b'\n');
        fs::write(&schema, bytes).unwrap();
        let errs = check_vendor_manifest(&tmp.0).expect_err("edited tracked file must fail");
        assert!(
            errs.iter()
                .any(|e| e.contains("schema/glyph-identity.json") && e.contains("hash differs")),
            "{errs:?}"
        );

        // 2. Missing entry + extra entry in SHA256SUMS.
        let tmp = TempDir::new("sums-drift");
        stage_vendor_tree(&tmp.0);
        let sums_path = tmp.0.join("tools/vendor/SHA256SUMS");
        let mut lines: Vec<String> = fs::read_to_string(&sums_path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        lines.pop();
        lines.push("0000000000000000000000000000000000000000000000000000000000000000  tools/vendor/ghost.txt".to_string());
        fs::write(&sums_path, format!("{}\n", lines.join("\n"))).unwrap();
        let errs =
            check_vendor_manifest(&tmp.0).expect_err("missing/extra SHA256SUMS entry must fail");
        assert!(
            errs.iter().any(|e| e.contains("tracked but absent")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("no longer tracked")),
            "{errs:?}"
        );

        // 3. Re-derivation drift on hb.cjs even when SHA256SUMS matches the mutated hb.cjs!
        let tmp = TempDir::new("hb-derive");
        stage_vendor_tree(&tmp.0);
        let hb_cjs = tmp.0.join("tools/vendor/hb.cjs");
        let mut cjs = fs::read(&hb_cjs).unwrap();
        cjs.extend_from_slice(b"\n// local patch\n");
        let new_hash = sha256_hex_bytes(&cjs);
        fs::write(&hb_cjs, cjs).unwrap();
        let sums_path = tmp.0.join("tools/vendor/SHA256SUMS");
        let updated_sums = fs::read_to_string(&sums_path)
            .unwrap()
            .lines()
            .map(|l| {
                if l.ends_with("  tools/vendor/hb.cjs") {
                    format!("{new_hash}  tools/vendor/hb.cjs")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&sums_path, updated_sums).unwrap();
        let errs = check_vendor_manifest(&tmp.0)
            .expect_err("broken hb.cjs derivation must fail even if SHA256SUMS matches");
        assert!(
            errs.iter()
                .any(|e| e.contains("no longer matches re-derivation")),
            "{errs:?}"
        );

        // 3b. Ref hb.js losing its trailing `export default createHarfBuzz;\n` fails loud.
        let tmp = TempDir::new("hb-ref-tail");
        stage_vendor_tree(&tmp.0);
        let hb_js = tmp
            .0
            .join("tools/vendor/ref/packages/glyph3d-core/src/shaping/vendor/hb.js");
        fs::write(&hb_js, b"module.exports = {};\n").unwrap();
        let errs = check_vendor_manifest(&tmp.0)
            .expect_err("ref hb.js missing expected ESM tail must fail");
        assert!(
            errs.iter()
                .any(|e| e.contains("no longer ends with `export default createHarfBuzz;`")),
            "{errs:?}"
        );

        // 4. Third-party fetch-hash mismatch even when SHA256SUMS matches the mutated file!
        let tmp = TempDir::new("third-party-pin");
        stage_vendor_tree(&tmp.0);
        let lic_rel = "tools/vendor/third-party/unicode-ucd/license.txt";
        let lic = tmp.0.join(lic_rel);
        let mutated = b"re-vendored license\n";
        let mutated_hash = sha256_hex_bytes(mutated);
        fs::write(&lic, mutated).unwrap();
        let sums_path = tmp.0.join("tools/vendor/SHA256SUMS");
        let updated_sums = fs::read_to_string(&sums_path)
            .unwrap()
            .lines()
            .map(|l| {
                if l.ends_with(&format!("  {lic_rel}")) {
                    format!("{mutated_hash}  {lic_rel}")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&sums_path, updated_sums).unwrap();
        let errs = check_vendor_manifest(&tmp.0)
            .expect_err("third-party fetch hash disagreement must fail");
        assert!(
            errs.iter().any(|e| e.contains("recorded fetch hash")),
            "{errs:?}"
        );
        // And render_manifest refuses to write a contradictory manifest.
        let render_err = render_manifest(&tmp.0, None, None, "2026-12-02")
            .expect_err("render_manifest must refuse contradictory third-party hash");
        assert!(render_err.contains("contradicts itself"), "{render_err}");
    }

    #[test]
    fn counterfactual_fixture_count_and_regenerate_roundtrip() {
        let tmp = TempDir::new("regen");
        stage_vendor_tree(&tmp.0);

        // Corrupted build.toml fails fixture_count loudly.
        fs::write(
            tmp.0.join("build.toml"),
            "[artifact.fixtures]\ncounts = { pipe = 0 }\n",
        )
        .unwrap();
        assert!(fixture_count(&tmp.0)
            .unwrap_err()
            .contains("non-positive count"));

        // Restore real build.toml and regenerate via CLI entrypoint (without GLYPH_WEB).
        fs::copy(
            workspace_root().join("build.toml"),
            tmp.0.join("build.toml"),
        )
        .unwrap();
        assert_eq!(
            run_vendor_manifest_in(&tmp.0, &VendorManifestArgs { check: false }),
            ExitCode::SUCCESS
        );
        // Check mode passes on freshly regenerated files.
        assert_eq!(
            run_vendor_manifest_in(&tmp.0, &VendorManifestArgs { check: true }),
            ExitCode::SUCCESS
        );
        // Verdicts were preserved even without GLYPH_WEB.
        let prov = fs::read_to_string(tmp.0.join("tools/vendor/PROVENANCE.md")).unwrap();
        assert!(prov.contains("| `engine/fixtures/inputs/GlyphTrie.js` |"));
        assert!(prov.contains("| MISMATCH |"));
        assert!(prov.contains("| yes |"));
    }

    #[test]
    fn today_iso_utc_and_civil_dates_match_calendar() {
        assert_eq!(iso_date_from_unix_secs(0), "1970-01-01");
        assert_eq!(iso_date_from_unix_secs(951_782_400), "2000-02-29");
        assert_eq!(iso_date_from_unix_secs(1_709_164_800), "2024-02-29");
        assert_eq!(iso_date_from_unix_secs(1_798_243_200), "2026-12-26");
        let d = today_iso_utc();
        let re = Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap();
        assert!(re.is_match(&d), "unexpected ISO date: {d}");
    }
}
