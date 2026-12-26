//! Pure-Rust ports of the five remaining Python build/gate tools (`t660`):
//!
//! - [`gen_schema`]: `tools/gen_schema.py` — validate `schema/glyph-identity.json`
//!   and emit `engine/glyph_schema.mjs`.
//! - [`cluster_table`]: `tools/gen_cluster_table.py` — bake `assets/atlas/cluster-classes.bin`
//!   (`G3CC`) from the vendored Unicode 17.0 UCD files.
//! - [`atlas_verify`]: `tools/check_atlas.py` (`atlas-tables`) and
//!   `tools/verify_atlas.py` (`atlas-verify`).
//! - [`vendor_manifest`]: `tools/vendor-manifest.py` — verify `tools/vendor/SHA256SUMS`,
//!   re-derive `hb.cjs`/`hb.wasm`, pin third-party fetch hashes, and regenerate `PROVENANCE.md`.

pub(crate) mod atlas_verify;
pub(crate) mod cluster_table;
pub(crate) mod gen_schema;
pub(crate) mod vendor_manifest;

pub(crate) use atlas_verify::{
    run_atlas_tables, run_atlas_verify, AtlasTablesArgs, AtlasVerifyArgs,
};
pub(crate) use cluster_table::{run_cluster_table, ClusterTableArgs};
pub(crate) use gen_schema::{run_gen_schema, GenSchemaArgs};
pub(crate) use vendor_manifest::{run_vendor_manifest, VendorManifestArgs};

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::{Parser, Subcommand};

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: TestCmd,
    }

    #[derive(Subcommand)]
    enum TestCmd {
        GenSchema(GenSchemaArgs),
        ClusterTable(ClusterTableArgs),
        AtlasTables(AtlasTablesArgs),
        AtlasVerify(AtlasVerifyArgs),
        VendorManifest(VendorManifestArgs),
    }

    #[test]
    fn all_ported_tool_args_parse_with_clap() {
        match TestCli::try_parse_from(["glyph", "gen-schema", "--check"])
            .expect("gen-schema --check parses")
            .cmd
        {
            TestCmd::GenSchema(args) => assert!(args.check),
            _ => panic!("expected GenSchema"),
        }

        match TestCli::try_parse_from(["glyph", "cluster-table"])
            .expect("cluster-table parses")
            .cmd
        {
            TestCmd::ClusterTable(args) => assert!(!args.check),
            _ => panic!("expected ClusterTable"),
        }

        match TestCli::try_parse_from(["glyph", "atlas-tables", "assets/atlas"])
            .expect("atlas-tables parses")
            .cmd
        {
            TestCmd::AtlasTables(args) => {
                assert_eq!(args.atlas_dir, Some(PathBuf::from("assets/atlas")));
            }
            _ => panic!("expected AtlasTables"),
        }

        match TestCli::try_parse_from(["glyph", "atlas-verify"])
            .expect("atlas-verify parses")
            .cmd
        {
            TestCmd::AtlasVerify(args) => assert_eq!(args.atlas_dir, None),
            _ => panic!("expected AtlasVerify"),
        }

        match TestCli::try_parse_from(["glyph", "vendor-manifest", "--check"])
            .expect("vendor-manifest --check parses")
            .cmd
        {
            TestCmd::VendorManifest(args) => assert!(args.check),
            _ => panic!("expected VendorManifest"),
        }
    }

    #[test]
    fn all_repo_entrypoints_succeed_in_check_mode() {
        assert_eq!(
            run_gen_schema(&GenSchemaArgs { check: true }),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run_cluster_table(&ClusterTableArgs { check: true }),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run_atlas_tables(&AtlasTablesArgs { atlas_dir: None }),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run_atlas_verify(&AtlasVerifyArgs { atlas_dir: None }),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run_vendor_manifest(&VendorManifestArgs { check: true }),
            std::process::ExitCode::SUCCESS
        );
    }

    /// Counterfactual failure-path tests driving each `run_*` entrypoint to a non-zero
    /// `ExitCode` plus V4 bounds/UTF-8/missing-name hardening.
    #[test]
    fn run_entrypoints_return_nonzero_on_failure_and_reject_v4_corruptions() {
        use std::fs;
        use std::process::ExitCode;
        use std::sync::atomic::{AtomicU64, Ordering};

        struct TempDir(PathBuf);
        impl TempDir {
            fn new(tag: &str) -> Self {
                static SEQ: AtomicU64 = AtomicU64::new(0);
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = std::env::temp_dir()
                    .join(format!("glyph-tools-fail-{tag}-{}-{n}", std::process::id()));
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let repo = crate::paths::root();

        // 1. `run_gen_schema_in`: invalid schema MUST exit non-zero even when
        //    `engine/glyph_schema.mjs` is byte-identical.
        let tmp_schema = TempDir::new("gen-schema");
        fs::create_dir_all(tmp_schema.0.join("schema")).unwrap();
        fs::create_dir_all(tmp_schema.0.join("engine")).unwrap();
        fs::copy(
            repo.join("engine/glyph_schema.mjs"),
            tmp_schema.0.join("engine/glyph_schema.mjs"),
        )
        .unwrap();
        // V4: missing `name` inside `itemParams.params` must fail validation.
        let mut bad_schema: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(repo.join("schema/glyph-identity.json")).unwrap(),
        )
        .unwrap();
        bad_schema["itemParams"]["params"][0]
            .as_object_mut()
            .unwrap()
            .remove("name");
        fs::write(
            tmp_schema.0.join("schema/glyph-identity.json"),
            serde_json::to_string_pretty(&bad_schema).unwrap(),
        )
        .unwrap();
        assert_ne!(
            gen_schema::run_gen_schema_in(&tmp_schema.0, &GenSchemaArgs { check: true }),
            ExitCode::SUCCESS
        );

        // 2. `run_cluster_table_in`: missing UCD inputs exit non-zero.
        let tmp_ucd = TempDir::new("cluster-table");
        assert_ne!(
            cluster_table::run_cluster_table_in(&tmp_ucd.0, &ClusterTableArgs { check: true }),
            ExitCode::SUCCESS
        );

        // 3. `run_atlas_tables` and `run_atlas_verify`: V4 corrupt `seq_count` high byte
        //    must return non-zero without panicking/aborting, and invalid UTF-8 font name
        //    in `glyphs.bin` must fail `atlas-verify`.
        let tmp_atlas = TempDir::new("atlas-v4");
        let atlas_src = repo.join("assets/atlas");
        for f in [
            "curves.bin",
            "glyphmap.bin",
            "glyphs.bin",
            "codepoints.bin",
            "cluster-classes.bin",
            "emoji-sheet.bin",
        ] {
            fs::copy(atlas_src.join(f), tmp_atlas.0.join(f)).unwrap();
        }
        // Corrupt `codepoints.bin` header word 13 (seqCount) to huge value.
        let mut cp = fs::read(tmp_atlas.0.join("codepoints.bin")).unwrap();
        cp[13 * 4..14 * 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        fs::write(tmp_atlas.0.join("codepoints.bin"), &cp).unwrap();
        assert_ne!(
            run_atlas_verify(&AtlasVerifyArgs {
                atlas_dir: Some(tmp_atlas.0.clone()),
            }),
            ExitCode::SUCCESS
        );
        assert_ne!(
            run_atlas_tables(&AtlasTablesArgs {
                atlas_dir: Some(tmp_atlas.0.clone()),
            }),
            ExitCode::SUCCESS
        );

        // Restore valid `codepoints.bin`, corrupt first font record name in `glyphs.bin` with invalid UTF-8.
        fs::copy(
            atlas_src.join("codepoints.bin"),
            tmp_atlas.0.join("codepoints.bin"),
        )
        .unwrap();
        let mut gl = fs::read(tmp_atlas.0.join("glyphs.bin")).unwrap();
        let header_bytes = u32::from_le_bytes(gl[8..12].try_into().unwrap()) as usize;
        // glyphs.bin layout: header_bytes + font records (16 u32s each; name starts at word +4) + slot records.
        let font0_name_off = header_bytes + 4 * 4;
        gl[font0_name_off] = 0xFF;
        gl[font0_name_off + 1] = 0xFE;
        fs::write(tmp_atlas.0.join("glyphs.bin"), &gl).unwrap();
        assert_ne!(
            run_atlas_verify(&AtlasVerifyArgs {
                atlas_dir: Some(tmp_atlas.0.clone()),
            }),
            ExitCode::SUCCESS
        );

        // 4. `run_vendor_manifest_in`: missing tracked file (`hb.wasm`) exits non-zero.
        let tmp_vendor = TempDir::new("vendor-missing");
        assert_ne!(
            vendor_manifest::run_vendor_manifest_in(
                &tmp_vendor.0,
                &VendorManifestArgs { check: true }
            ),
            ExitCode::SUCCESS
        );
    }
}
