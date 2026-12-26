//! Pure-Rust emoji tooling (replaces `tools/emoji_font.py`, `tools/gen_emoji_sheet.py`,
//! `tools/emoji_inventory.py`, and `tools/gen_emoji_corpus.py`).
//!
//! Exposes `pub(crate)` CLI `Args` structs and `run_*` entrypoints wired into `glyph/src/main.rs`.

pub(crate) mod corpus;
pub(crate) mod font;
pub(crate) mod inventory;
pub(crate) mod sheet;

pub(crate) use corpus::{run_emoji_corpus, EmojiCorpusArgs};
pub(crate) use inventory::{run_emoji_inventory, EmojiInventoryArgs};
pub(crate) use sheet::{run_emoji_sheet, EmojiSheetArgs};

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::fs;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("glyph-emoji-test-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        font::hex_lower(&Sha256::digest(bytes))
    }

    /// Mandatory byte-identity test: generated `emoji-sheet.bin` MUST be 100% byte-identical
    /// (matching SHA-256) to committed `assets/atlas/emoji-sheet.bin`, and `parse_and_assert`
    /// must accept it.
    #[test]
    fn generated_emoji_sheet_is_byte_identical_to_committed_asset() {
        let font_path = font::default_font_path();
        let sheet_path = sheet::default_sheet_path();

        let ef = font::load(&font_path).expect("load vendored NotoColorEmoji.ttf");
        assert_eq!(ef.num_glyphs, 4027);
        assert_eq!(ef.cells.len(), 3985);
        assert_eq!(ef.cmap.len(), 1501);
        assert_eq!(ef.ligatures.len(), 4166);
        assert_eq!(ef.ppem, 109);
        assert_eq!((ef.strike_ascender, ef.strike_descender), (101, -27));
        assert_eq!((ef.upem, ef.ascender, ef.descender), (2048, 1900, -500));
        assert_eq!(ef.glyph_order[0], ".notdef");
        assert_eq!(ef.glyph_order[1], "uni0000");
        assert_eq!(ef.glyph_order[3], "space");
        assert_eq!(ef.glyph_order[4], "numbersign");
        assert_eq!(ef.glyph_order[51], "H18543");
        assert_eq!(ef.glyph_order[79], "smileface");
        assert_eq!(ef.glyph_order[4026], "glyph04026");

        let rebuilt = sheet::build(&ef).expect("build emoji-sheet.bin");
        let info = sheet::parse_and_assert(&rebuilt).expect("parse_and_assert rebuilt sheet");
        assert_eq!(info.cells, 3985);
        assert_eq!(info.cell, (136, 128));
        assert_eq!(info.layers, 2);
        assert_eq!(info.layer, (8192, 4352));
        assert_eq!(info.single, 1460);
        assert_eq!(info.sequences, 4166);

        let committed = fs::read(&sheet_path).expect("read committed assets/atlas/emoji-sheet.bin");
        assert_eq!(
            sha256_hex(&rebuilt),
            sha256_hex(&committed),
            "rebuilt emoji-sheet.bin SHA-256 must match committed assets/atlas/emoji-sheet.bin"
        );
        assert_eq!(
            rebuilt.len(),
            committed.len(),
            "rebuilt emoji-sheet.bin length mismatch"
        );
        assert_eq!(
            rebuilt, committed,
            "rebuilt emoji-sheet.bin must be 100% byte-identical to committed file"
        );

        // Also exercise the --check CLI path against the committed file.
        let rc = run_emoji_sheet(&EmojiSheetArgs {
            check: true,
            font: None,
            output: None,
        });
        assert_eq!(rc, ExitCode::SUCCESS);
    }

    /// Mandatory byte-identity test: generated `emoji-corpus-{small,large}.txt` MUST be
    /// 100% byte-identical to committed fixtures in `native/fixtures/`.
    #[test]
    fn generated_emoji_corpora_are_byte_identical_to_committed_fixtures() {
        let codepoints_path = corpus::default_codepoints_path();
        let small_path = corpus::default_small_path();
        let large_path = corpus::default_large_path();

        let (small, large) =
            corpus::build_from_path(&codepoints_path).expect("build emoji corpora");
        let committed_small = fs::read(&small_path).expect("read committed emoji-corpus-small.txt");
        let committed_large = fs::read(&large_path).expect("read committed emoji-corpus-large.txt");

        assert_eq!(
            sha256_hex(small.as_bytes()),
            sha256_hex(&committed_small),
            "rebuilt emoji-corpus-small.txt SHA-256 mismatch"
        );
        assert_eq!(
            small.as_bytes(),
            committed_small.as_slice(),
            "rebuilt emoji-corpus-small.txt must be byte-identical"
        );

        assert_eq!(
            sha256_hex(large.as_bytes()),
            sha256_hex(&committed_large),
            "rebuilt emoji-corpus-large.txt SHA-256 mismatch"
        );
        assert_eq!(
            large.as_bytes(),
            committed_large.as_slice(),
            "rebuilt emoji-corpus-large.txt must be byte-identical"
        );

        // Also exercise the --check CLI path against committed fixtures.
        let rc = run_emoji_corpus(&EmojiCorpusArgs {
            check: true,
            check_render: false,
            codepoints: None,
            small: None,
            large: None,
        });
        assert_eq!(rc, ExitCode::SUCCESS);
    }

    /// Verify the corpus simulator reproduces the pinned calibration fixture answers
    /// and parses the renderer's `loaded` summary line.
    #[test]
    fn corpus_simulator_matches_pinned_calibration_counts() {
        let data = fs::read(corpus::default_codepoints_path()).expect("read codepoints.bin");
        let trie = corpus::Trie::from_bytes(&data).expect("parse G3CP trie");
        let seqs = trie.sequences().expect("read v2 sequences");
        let mut entries: HashMap<Vec<u32>, u32> = HashMap::with_capacity(seqs.len());
        let mut seq_first: HashSet<u32> = HashSet::new();
        for (slot, cps) in &seqs {
            seq_first.insert(cps[0]);
            entries.insert(cps.clone(), *slot);
        }

        let cal = fs::read_to_string(corpus::default_calibration_path())
            .expect("read emoji-cluster-view.txt");
        assert_eq!(
            corpus::simulate(
                &cal,
                corpus::ClusterMode::Leader,
                &trie,
                &entries,
                &seq_first
            ),
            corpus::CALIBRATION_LEADER
        );
        assert_eq!(
            corpus::simulate(
                &cal,
                corpus::ClusterMode::Cluster,
                &trie,
                &entries,
                &seq_first
            ),
            corpus::CALIBRATION_CLUSTER
        );
        assert_eq!(
            corpus::parse_loaded_line(
                "info: loaded emoji-cluster-view.txt: 1 views over one buffer, 406 records → 375 glyph instances"
            ),
            Some((406, 375))
        );
        assert_eq!(corpus::parse_loaded_line("no match here"), None);
    }

    /// Mandatory inventory test: passes on vendored `NotoColorEmoji.ttf`, and fails loud
    /// on non-uniform cells, metrics/PNG size mismatch, or unreachable bitmaps.
    #[test]
    fn emoji_inventory_passes_on_vendored_font_and_fails_on_broken_invariants() {
        let ef = font::load(&font::default_font_path()).expect("load vendored font");
        let mut buf = Vec::new();
        inventory::run_inventory_to(&ef, &crate::paths::root(), &mut buf)
            .expect("inventory must pass on vendored NotoColorEmoji.ttf");
        let report = String::from_utf8(buf).expect("UTF-8 report");
        assert!(
            report.contains("bitmaps   3985 glyphs, CBDT format 17"),
            "{report}"
        );
        assert!(
            report.contains("sequences 4166 GSUB ligature rules"),
            "{report}"
        );
        assert!(report.contains("emoji-inventory: ok"), "{report}");

        // CLI wrapper succeeds too.
        let rc = run_emoji_inventory(&EmojiInventoryArgs { font: None });
        assert_eq!(rc, ExitCode::SUCCESS);

        // Counterfactual 1: metrics disagree with PNG IHDR dimensions.
        let mut bad_metrics = ef.clone();
        bad_metrics.cells.values_mut().next().unwrap().width = 100;
        let mut out1 = Vec::new();
        let err1 = inventory::run_inventory_to(&bad_metrics, &crate::paths::root(), &mut out1)
            .expect_err("PNG vs metrics mismatch must fail loud");
        assert!(err1.contains("!= metrics"), "{err1}");

        // Counterfactual 2: non-uniform bitmap cell dimensions (mutate PNG IHDR + metrics of one cell).
        let mut non_uniform = ef.clone();
        let first_cell = non_uniform.cells.values_mut().next().unwrap();
        first_cell.width = 64;
        first_cell.png[16..20].copy_from_slice(&64u32.to_be_bytes());
        let mut out2 = Vec::new();
        let err2 = inventory::run_inventory_to(&non_uniform, &crate::paths::root(), &mut out2)
            .expect_err("non-uniform cell sizes must fail loud");
        assert!(err2.contains("more than one bitmap size"), "{err2}");

        // Counterfactual 3: bitmap glyph unreachable by both cmap and GSUB ligatures.
        let mut unreachable = ef.clone();
        let mut orphan = unreachable.cells.values().next().unwrap().clone();
        orphan.glyph_id = 9999;
        orphan.name = "glyph09999".to_string();
        unreachable.cells.insert(9999, orphan);
        let mut out3 = Vec::new();
        let err3 = inventory::run_inventory_to(&unreachable, &crate::paths::root(), &mut out3)
            .expect_err("unreachable bitmap must fail loud");
        assert!(
            err3.contains("reachable by neither cmap nor ligature"),
            "{err3}"
        );
    }

    /// Counterfactual / negative tests for corrupt `G3ES` blobs: every corruption
    /// must fail loud with a clear diagnostic and zero panics.
    #[test]
    fn corrupt_g3es_sheets_fail_loud() {
        let valid = fs::read(sheet::default_sheet_path()).expect("read committed emoji-sheet.bin");
        assert!(sheet::parse_and_assert(&valid).is_ok());

        // 1. Truncated header.
        let err = sheet::parse_and_assert(&valid[..64]).expect_err("truncated header must fail");
        assert!(err.contains("truncated header"), "{err}");

        // 2. Bad magic.
        let mut bad_magic = valid.clone();
        bad_magic[0] ^= 0xFF;
        let err = sheet::parse_and_assert(&bad_magic).expect_err("bad magic must fail");
        assert!(err.contains("bad magic"), "{err}");

        // 3. Bad version.
        let mut bad_ver = valid.clone();
        bad_ver[4..8].copy_from_slice(&2u32.to_le_bytes());
        let err = sheet::parse_and_assert(&bad_ver).expect_err("bad version must fail");
        assert!(err.contains("bad version"), "{err}");

        // 4. Unaligned layer width (not a multiple of 64 px).
        let mut bad_lw = valid.clone();
        bad_lw[9 * 4..10 * 4].copy_from_slice(&8160u32.to_le_bytes());
        let err = sheet::parse_and_assert(&bad_lw).expect_err("unaligned layer_w must fail");
        assert!(err.contains("not a multiple of 64"), "{err}");

        // 5. Trailing garbage byte (`png_start + png_len != len`).
        let mut trailing = valid.clone();
        trailing.push(0xAA);
        let err = sheet::parse_and_assert(&trailing).expect_err("trailing byte must fail");
        assert!(err.contains("PNG blob does not end the file"), "{err}");

        // 6. Corrupt PNG magic on cell 0.
        let png_start = u32::from_le_bytes([
            valid[24 * 4],
            valid[24 * 4 + 1],
            valid[24 * 4 + 2],
            valid[24 * 4 + 3],
        ]) as usize;
        let mut bad_png = valid.clone();
        bad_png[png_start] ^= 0x01;
        let err = sheet::parse_and_assert(&bad_png).expect_err("corrupt PNG magic must fail");
        assert!(err.contains("not a PNG"), "{err}");

        // 7. Corrupt PNG IHDR width on cell 0.
        let mut bad_ihdr = valid.clone();
        bad_ihdr[png_start + 16..png_start + 20].copy_from_slice(&99u32.to_be_bytes());
        let err = sheet::parse_and_assert(&bad_ihdr).expect_err("corrupt PNG IHDR must fail");
        assert!(err.contains("PNG is not 136x128"), "{err}");

        // 8. Out-of-order glyph IDs in cell table (swap cell 0 and cell 1 glyph IDs).
        let mut swapped_gid = valid.clone();
        let c0_off = sheet::HEADER_WORDS * 4;
        let c1_off = c0_off + sheet::CELL_STRIDE * 4;
        let g0 = u32::from_le_bytes(swapped_gid[c0_off..c0_off + 4].try_into().unwrap());
        let g1 = u32::from_le_bytes(swapped_gid[c1_off..c1_off + 4].try_into().unwrap());
        swapped_gid[c0_off..c0_off + 4].copy_from_slice(&g1.to_le_bytes());
        swapped_gid[c1_off..c1_off + 4].copy_from_slice(&g0.to_le_bytes());
        let err = sheet::parse_and_assert(&swapped_gid).expect_err("non-ascending gids must fail");
        assert!(err.contains("not strictly ascending"), "{err}");

        // 9. Colliding cell placement (set cell 1 x = 0 to collide with cell 0).
        let mut collide = valid.clone();
        collide[c1_off + 8..c1_off + 12].copy_from_slice(&0u32.to_le_bytes());
        let err = sheet::parse_and_assert(&collide).expect_err("colliding placement must fail");
        assert!(err.contains("placement collides"), "{err}");

        // 10. Non-zero padding in sequence record 0.
        let n_cells = u32::from_le_bytes(valid[5 * 4..6 * 4].try_into().unwrap()) as usize;
        let n_cp = u32::from_le_bytes(valid[21 * 4..22 * 4].try_into().unwrap()) as usize;
        let seq_table_off =
            sheet::HEADER_WORDS * 4 + (n_cells * sheet::CELL_STRIDE + n_cp * sheet::CP_STRIDE) * 4;
        let mut bad_pad = valid.clone();
        let pad_word_off = seq_table_off + (sheet::SEQ_STRIDE - 1) * 4;
        bad_pad[pad_word_off..pad_word_off + 4].copy_from_slice(&1u32.to_le_bytes());
        let err = sheet::parse_and_assert(&bad_pad).expect_err("non-zero seq padding must fail");
        assert!(err.contains("padding not zero"), "{err}");
    }

    /// Counterfactual `--check` drift tests for both sheet and corpus commands (atomic write
    /// -> `--check` passes -> mutate 1 byte -> `--check` fails loud -> delete -> fails loud).
    #[test]
    fn check_mode_detects_missing_and_drifted_outputs() {
        let tmp = TempDir::new("drift");

        // 1. Sheet generate (atomic) -> --check pass -> 1-byte drift fail -> missing fail.
        let out_sheet = tmp.0.join("emoji-sheet.bin");
        let missing_err = sheet::run_sheet_with_paths(&font::default_font_path(), &out_sheet, true)
            .expect_err("missing sheet must fail --check");
        assert!(missing_err.contains("is missing"), "{missing_err}");

        let write_msg = sheet::run_sheet_with_paths(&font::default_font_path(), &out_sheet, false)
            .expect("atomic sheet generation must succeed");
        assert!(write_msg.starts_with("[write] "), "{write_msg}");

        let ok_msg = sheet::run_sheet_with_paths(&font::default_font_path(), &out_sheet, true)
            .expect("--check must succeed on freshly generated sheet");
        assert!(ok_msg.contains("BYTE-IDENTICAL"), "{ok_msg}");

        let mut bytes = fs::read(&out_sheet).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&out_sheet, &bytes).unwrap();
        let drift_err = sheet::run_sheet_with_paths(&font::default_font_path(), &out_sheet, true)
            .expect_err("1-byte sheet drift must fail --check");
        assert!(
            drift_err.contains("differs from a fresh bake"),
            "{drift_err}"
        );

        // CLI runner returns non-zero on drifted sheet.
        let rc = run_emoji_sheet(&EmojiSheetArgs {
            check: true,
            font: None,
            output: Some(out_sheet),
        });
        assert_ne!(rc, ExitCode::SUCCESS);

        // 2. Corpus generate (atomic) -> --check pass -> 1-byte drift fail -> missing fail.
        let out_small = tmp.0.join("emoji-corpus-small.txt");
        let out_large = tmp.0.join("emoji-corpus-large.txt");
        let cp_path = corpus::default_codepoints_path();

        let missing_corpus = corpus::run_corpus_with_paths(&cp_path, &out_small, &out_large, true)
            .expect_err("missing corpus must fail --check");
        assert!(
            missing_corpus.contains("differs from a fresh bake"),
            "{missing_corpus}"
        );

        let written = corpus::run_corpus_with_paths(&cp_path, &out_small, &out_large, false)
            .expect("atomic corpus generation must succeed");
        assert_eq!(written.len(), 2);

        let ok_corpus = corpus::run_corpus_with_paths(&cp_path, &out_small, &out_large, true)
            .expect("--check must succeed on freshly generated corpora");
        assert!(ok_corpus[0].contains("byte-identical"), "{ok_corpus:?}");

        let mut small_text = fs::read_to_string(&out_small).unwrap();
        small_text.push('X');
        fs::write(&out_small, small_text).unwrap();
        let drift_corpus = corpus::run_corpus_with_paths(&cp_path, &out_small, &out_large, true)
            .expect_err("drifted small corpus must fail --check");
        assert!(
            drift_corpus.contains("emoji-corpus-small.txt differs"),
            "{drift_corpus}"
        );

        let rc = run_emoji_corpus(&EmojiCorpusArgs {
            check: true,
            check_render: false,
            codepoints: Some(cp_path.clone()),
            small: Some(out_small.clone()),
            large: Some(out_large.clone()),
        });
        assert_ne!(rc, ExitCode::SUCCESS);

        // Also check --check-render fails cleanly when renderer binary is missing.
        let missing_bin_err = corpus::check_render_with_paths(
            &tmp.0.join("no-such-renderer"),
            &crate::paths::native(),
            &cp_path,
            &corpus::default_calibration_path(),
            &out_small,
            &out_large,
        )
        .expect_err("missing renderer binary must fail --check-render");
        assert!(missing_bin_err.contains("is missing"), "{missing_bin_err}");
    }

    /// Unit tests for `post` v3.0 glyph-name synthesis and negative font/trie loaders.
    #[test]
    fn post_v3_name_synthesis_and_negative_loaders() {
        let mut rev = BTreeMap::new();
        rev.insert(1, 0x0023); // AGL -> numbersign
        rev.insert(2, 0x200D); // BMP non-AGL -> uni200D
        rev.insert(3, 0x1F600); // SMP -> u1F600
        rev.insert(4, 0x0023); // duplicate AGL -> numbersign.alt1
        let order = font::synthesize_glyph_order_from_reverse_cmap(6, &rev);
        assert_eq!(
            order,
            vec![
                ".notdef",
                "numbersign",
                "uni200D",
                "u1F600",
                "numbersign.alt1",
                "glyph00005",
            ]
        );

        // Invalid font bytes fail cleanly.
        assert!(font::load_from_bytes(PathBuf::from("bad.ttf"), b"not a font").is_err());

        // Invalid G3CP trie bytes fail cleanly.
        assert!(corpus::Trie::from_bytes(&[1, 2, 3]).is_err());
        let mut bad_trie = vec![0u8; 68];
        bad_trie[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        assert!(corpus::Trie::from_bytes(&bad_trie).is_err());
        bad_trie[0..4].copy_from_slice(&corpus::MAGIC_G3CP.to_le_bytes());
        bad_trie[4..8].copy_from_slice(&1u32.to_le_bytes()); // v1 instead of v2
        assert!(corpus::Trie::from_bytes(&bad_trie).is_err());

        // Missing font path fails CLI inventory and sheet cleanly.
        let rc = run_emoji_inventory(&EmojiInventoryArgs {
            font: Some(PathBuf::from("/nonexistent/NotoColorEmoji.ttf")),
        });
        assert_ne!(rc, ExitCode::SUCCESS);
        let rc = run_emoji_sheet(&EmojiSheetArgs {
            check: true,
            font: Some(PathBuf::from("/nonexistent/NotoColorEmoji.ttf")),
            output: None,
        });
        assert_ne!(rc, ExitCode::SUCCESS);
    }

    /// V3: shrinking `maxp.numGlyphs` below real cmap/CBLC glyph ids must fail loud
    /// instead of silently dropping cmap entries or synthesizing glyph names.
    #[test]
    fn font_loader_rejects_out_of_range_glyph_ids_when_num_glyphs_is_shrunk() {
        let mut bytes = fs::read(font::default_font_path()).expect("read vendored font");
        // Locate `maxp` table record in the SFNT table directory (header 12 B, 16 B per record).
        let num_tables = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
        let mut maxp_off = None;
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            if &bytes[rec..rec + 4] == b"maxp" {
                let off = u32::from_be_bytes(bytes[rec + 8..rec + 12].try_into().unwrap()) as usize;
                maxp_off = Some(off);
                break;
            }
        }
        let maxp_off = maxp_off.expect("NotoColorEmoji.ttf has a maxp table");
        // `maxp.numGlyphs` sits at offset +4 (u16 BE): shrink 4027 -> 4000.
        bytes[maxp_off + 4..maxp_off + 6].copy_from_slice(&4000u16.to_be_bytes());
        let err = font::load_from_bytes(PathBuf::from("shrunk.ttf"), &bytes)
            .expect_err("shrunk maxp.numGlyphs must fail loud");
        assert!(
            err.contains("out-of-range glyph id"),
            "expected out-of-range glyph id error, got: {err}"
        );
    }

    /// Stub-renderer test for `--check-render` compare logic: mismatching renderer counts
    /// must return `Err` (never print MISMATCH and exit 0).
    #[cfg(unix)]
    #[test]
    fn check_render_fails_loud_when_stub_renderer_disagrees_with_simulator() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = TempDir::new("check-render-stub");
        let stub = tmp.0.join("stub-renderer.sh");
        fs::write(
            &stub,
            "#!/bin/sh\necho 'info: loaded stub: 1 views over one buffer, 1 records → 1 glyph instances'\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let err = corpus::check_render_with_paths(
            &stub,
            &crate::paths::native(),
            &corpus::default_codepoints_path(),
            &corpus::default_calibration_path(),
            &corpus::default_small_path(),
            &corpus::default_large_path(),
        )
        .expect_err("mismatching stub renderer must fail --check-render");
        assert!(err.contains("check-render failed"), "{err}");
    }
}
