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

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        unused_imports,
        reason = "tools_port CLI entrypoints are wired into main.rs by coordinator"
    )
)]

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
}
