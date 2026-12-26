//! Pure-Rust port of `tools/gen_schema.py`: validate `schema/glyph-identity.json`
//! and generate `engine/glyph_schema.mjs`.
//!
//! Validation runs FIRST and refuses any schema violating the carrier, index,
//! truncation, semantic-realization, or stale-exemption invariants. `--check`
//! regenerates in memory and verifies byte-for-byte equality with the committed
//! `engine/glyph_schema.mjs`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use clap::Args;
use serde_json::Value;

use crate::paths::root as workspace_root;

/// CLI flags for `gen-schema` (replacing `tools/gen_schema.py [--check]`).
#[derive(Args, Debug, Clone)]
pub(crate) struct GenSchemaArgs {
    /// Regenerate in memory and diff against the committed file without writing.
    #[arg(long)]
    pub check: bool,
}

const KNOWN_CARRIERS: [&str; 3] = ["f32", "u32", "f64"];
const FLOAT_CARRIERS: [&str; 2] = ["f32", "f64"];
const KINDS: [&str; 4] = ["bitfield", "count", "identity", "measure"];

/// The fixture format — frozen on disk (format v2), independent of the engine's
/// working container layout.
pub(crate) const FIXTURE_MEASURES: [&str; 8] = [
    "X", "Y", "Z", "ADVANCE", "HEIGHT", "GLYPH_ID", "BASE_X", "LINE_ADV",
];
pub(crate) const FIXTURE_COUNTS: [&str; 4] = ["ROW", "COL", "FLAGS", "ORD"];

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn value_display(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn kind_is_exact(kind: &str) -> Option<bool> {
    match kind {
        "count" | "identity" | "bitfield" => Some(true),
        "measure" => Some(false),
        _ => None,
    }
}

fn carrier_bytes(carrier: &str) -> Option<u32> {
    match carrier {
        "f32" | "u32" => Some(4),
        _ => None,
    }
}

/// Validate all `schema/glyph-identity.json` invariants ported whole from `tools/gen_schema.py`.
pub(crate) fn validate_schema(s: &Value) -> Result<(), Vec<String>> {
    let mut errs: Vec<String> = Vec::new();

    let Some(buffers_obj) = s.get("buffers").and_then(Value::as_object) else {
        return Err(vec!["schema missing top-level 'buffers' object".to_string()]);
    };

    // `buffers` carries a `$comment` array; iterate only entries that are buffer objects.
    let mut slot_bufs: Vec<(String, &Value)> = Vec::new();
    for (k, v) in buffers_obj {
        if v.is_object() && v.get("lanes").is_some() {
            slot_bufs.push((k.clone(), v));
        }
    }

    let mut all_bufs: Vec<(String, &Value)> = slot_bufs.clone();
    let extra_sections: [(&str, Option<&Value>); 5] = [
        (
            "partialCounts",
            s.get("scanPartial").and_then(|v| v.get("counts")),
        ),
        (
            "partialMeasures",
            s.get("scanPartial").and_then(|v| v.get("measures")),
        ),
        (
            "itemMeasures",
            s.get("itemTable").and_then(|v| v.get("measures")),
        ),
        ("itemExact", s.get("itemTable").and_then(|v| v.get("exact"))),
        ("itemBounds", s.get("itemBounds")),
    ];
    for (name, maybe_buf) in extra_sections {
        match maybe_buf {
            Some(buf) if buf.is_object() => all_bufs.push((name.to_string(), buf)),
            _ => errs.push(format!("{name}: missing required buffer section")),
        }
    }

    // 1. Every buffer must declare a known carrier.
    for (name, buf) in &all_bufs {
        let carrier = buf.get("carrier").and_then(Value::as_str);
        if carrier.is_none_or(|c| !KNOWN_CARRIERS.contains(&c)) {
            errs.push(format!(
                "{name}: no declared carrier (or unknown '{}') — \
                 an undeclared carrier makes every carrier rule skip this section silently",
                value_display(buf.get("carrier"))
            ));
        }
    }

    // 2. Indices and strides.
    for (name, buf) in &all_bufs {
        let Some(stride) = buf.get("stride").and_then(Value::as_u64) else {
            errs.push(format!("{name}: missing or non-integer stride"));
            continue;
        };
        let Some(lanes) = buf.get("lanes").and_then(Value::as_array) else {
            errs.push(format!("{name}: missing lanes array"));
            continue;
        };
        let mut seen: HashSet<i64> = HashSet::new();
        for lane in lanes {
            let Some(lane_name) = lane.get("name").and_then(Value::as_str) else {
                errs.push(format!("{name}: lane is missing a string 'name'"));
                continue;
            };
            let idx = lane.get("index").and_then(Value::as_i64);
            match idx {
                None => errs.push(format!("{name}.{lane_name}: no index")),
                Some(i) => {
                    if !seen.insert(i) {
                        errs.push(format!("{name}: duplicate index {i}"));
                    }
                    if i < 0 || (i as u64) >= stride {
                        errs.push(format!("{name}.{lane_name}: index {i} >= stride {stride}"));
                    }
                }
            }
        }
        if lanes.len() as u64 != stride {
            errs.push(format!("{name}: {} lanes but stride {stride}", lanes.len()));
        }
        for i in 0..stride {
            if !seen.contains(&(i as i64)) {
                errs.push(format!("{name}: index {i} unassigned"));
            }
        }
    }

    // 3. Every lane declares a valid kind.
    for (name, buf) in &all_bufs {
        let Some(lanes) = buf.get("lanes").and_then(Value::as_array) else {
            continue;
        };
        for lane in lanes {
            let Some(lane_name) = lane.get("name").and_then(Value::as_str) else {
                errs.push(format!("{name}: lane is missing a string 'name'"));
                continue;
            };
            let kind = lane.get("kind").and_then(Value::as_str);
            if kind.is_none_or(|k| !KINDS.contains(&k)) {
                errs.push(format!(
                    "{name}.{lane_name}: kind '{}' is not one of {:?}",
                    value_display(lane.get("kind")),
                    KINDS
                ));
            }
        }
    }
    if let Some(lanes) = s
        .get("itemBounds")
        .and_then(|v| v.get("lanes"))
        .and_then(Value::as_array)
    {
        for lane in lanes {
            let Some(lane_name) = lane.get("name").and_then(Value::as_str) else {
                errs.push("itemBounds: lane is missing a string 'name'".into());
                continue;
            };
            let kind = lane.get("kind").and_then(Value::as_str);
            if kind.is_none_or(|k| !KINDS.contains(&k)) {
                errs.push(format!("itemBounds.{lane_name}: missing or invalid kind"));
            }
        }
    }

    // 4. Container derived from kind across every carrier-bearing buffer.
    for (name, buf) in &all_bufs {
        let carrier = buf.get("carrier").and_then(Value::as_str);
        let Some(lanes) = buf.get("lanes").and_then(Value::as_array) else {
            continue;
        };
        for lane in lanes {
            let Some(lane_name) = lane.get("name").and_then(Value::as_str) else {
                errs.push(format!("{name}: lane is missing a string 'name'"));
                continue;
            };
            let kind = lane.get("kind").and_then(Value::as_str);
            let misplaced = is_truthy(lane.get("misplaced"));
            if carrier.is_some_and(|c| FLOAT_CARRIERS.contains(&c))
                && kind != Some("measure")
                && !misplaced
            {
                errs.push(format!(
                    "{name}.{lane_name}: kind '{}' is exact but sits in a {} buffer with no 'misplaced' justification",
                    value_display(lane.get("kind")),
                    carrier.unwrap_or("None")
                ));
            }
            if carrier == Some("u32") && kind == Some("measure") {
                errs.push(format!("{name}.{lane_name}: a measure in a u32 buffer"));
            }
        }
    }

    // 5. No bitfield on a float carrier without 'misplaced'.
    for (name, buf) in &all_bufs {
        let carrier = buf.get("carrier").and_then(Value::as_str);
        if !carrier.is_some_and(|c| FLOAT_CARRIERS.contains(&c)) {
            continue;
        }
        let Some(lanes) = buf.get("lanes").and_then(Value::as_array) else {
            continue;
        };
        for lane in lanes {
            let Some(lane_name) = lane.get("name").and_then(Value::as_str) else {
                errs.push(format!("{name}: lane is missing a string 'name'"));
                continue;
            };
            if is_truthy(lane.get("bitfield")) && !is_truthy(lane.get("misplaced")) {
                errs.push(format!(
                    "{name}.{lane_name}: a bitfield in a {} buffer with no 'misplaced' justification",
                    carrier.unwrap_or("None")
                ));
            }
        }
    }

    // 6. Identities must carry u32.
    match s.get("identities").and_then(Value::as_array) {
        None => errs.push("schema missing 'identities' array".to_string()),
        Some(idents) => {
            for ident in idents {
                let ident_name = ident
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("<unnamed>");
                if ident.get("carrier").and_then(Value::as_str) != Some("u32") {
                    errs.push(format!(
                        "identity {ident_name}: carrier is '{}', identities must be u32",
                        value_display(ident.get("carrier"))
                    ));
                }
            }
        }
    }

    // 7. Truncation invariant on slot buffers.
    for (name, buf) in &slot_bufs {
        let Some(lanes) = buf.get("lanes").and_then(Value::as_array) else {
            continue;
        };
        let mut sorted: Vec<&Value> = lanes.iter().collect();
        sorted.sort_by_key(|l| l.get("index").and_then(Value::as_i64).unwrap_or(i64::MAX));
        let mut seen_unread: Option<&str> = None;
        for lane in sorted {
            let Some(lane_name) = lane.get("name").and_then(Value::as_str) else {
                errs.push(format!("{name}: lane is missing a string 'name'"));
                continue;
            };
            if !is_truthy(lane.get("read_by_vertex")) {
                if seen_unread.is_none() {
                    seen_unread = Some(lane_name);
                }
            } else if let Some(unread) = seen_unread {
                errs.push(format!(
                    "{name}.{lane_name} is read by the vertex path but sits after {unread}, \
                     which is not — the record format would stop being a truncation"
                ));
            }
        }
    }

    // 8. Binary and total measure/exact partition.
    for (name, buf) in &all_bufs {
        let Some(lanes) = buf.get("lanes").and_then(Value::as_array) else {
            continue;
        };
        for lane in lanes {
            let Some(lane_name) = lane.get("name").and_then(Value::as_str) else {
                errs.push(format!("{name}: lane is missing a string 'name'"));
                continue;
            };
            let kind = lane.get("kind").and_then(Value::as_str);
            if kind.and_then(kind_is_exact).is_none() {
                errs.push(format!(
                    "{name}.{lane_name}: kind '{}' has no side in the measure/exact partition — \
                     a consumer classifying in two buckets would have nowhere to put it",
                    value_display(lane.get("kind"))
                ));
            }
        }
    }

    // 9. Slot buffer wire carriers must be known 4-byte carriers.
    for (name, buf) in &slot_bufs {
        let carrier = buf.get("carrier").and_then(Value::as_str);
        if carrier.and_then(carrier_bytes) != Some(4) {
            errs.push(format!(
                "{name}: carrier '{}' is not a known 4-byte carrier — \
                 RECORD_BYTES is derived assuming 4 bytes per field and would be wrong",
                value_display(buf.get("carrier"))
            ));
        }
    }

    // 10. Bidirectional accounting between semantic itemParams and itemTable.
    let mut semantic: BTreeMap<String, Option<String>> = BTreeMap::new();
    match s
        .get("itemParams")
        .and_then(|v| v.get("params"))
        .and_then(Value::as_array)
    {
        None => errs.push("schema missing 'itemParams.params' array".to_string()),
        Some(params) => {
            for (idx, p) in params.iter().enumerate() {
                match p.get("name").and_then(Value::as_str) {
                    Some(name) => {
                        let kind = p.get("kind").and_then(Value::as_str).map(str::to_string);
                        semantic.insert(name.to_string(), kind);
                    }
                    None => errs.push(format!(
                        "itemParams.params[{idx}] is missing a string 'name'"
                    )),
                }
            }
        }
    }

    let mut item_lanes: Vec<&Value> = Vec::new();
    for section in ["measures", "exact"] {
        if let Some(lanes) = s
            .get("itemTable")
            .and_then(|v| v.get(section))
            .and_then(|v| v.get("lanes"))
            .and_then(Value::as_array)
        {
            item_lanes.extend(lanes.iter());
        }
    }

    let mut realized: HashSet<String> = HashSet::new();
    for lane in &item_lanes {
        let lane_name = lane
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        let decl_count = ["realizes", "realization_only", "orphan"]
            .into_iter()
            .filter(|k| lane.get(*k).is_some())
            .count();
        if decl_count != 1 {
            errs.push(format!(
                "itemTable.{lane_name}: must declare exactly one of realizes / \
                 realization_only / orphan — has {decl_count}. A lane whose \
                 relationship to the semantic set is unstated is how a field ends up \
                 in one layer and not the other with nothing to notice."
            ));
            continue;
        }
        if let Some(realizes_val) = lane.get("realizes") {
            let target = realizes_val.as_str().unwrap_or("");
            if target.is_empty() {
                errs.push(format!(
                    "itemTable.{lane_name}: 'realizes' must be a non-empty semantic parameter name"
                ));
                continue;
            }
            match semantic.get(target) {
                None => {
                    errs.push(format!(
                        "itemTable.{lane_name}: realizes '{target}', which is not a semantic parameter"
                    ));
                }
                Some(sem_kind) => {
                    let lane_kind = lane.get("kind").and_then(Value::as_str);
                    if sem_kind.as_deref() != lane_kind {
                        errs.push(format!(
                            "itemTable.{lane_name}: kind '{}' but realizes '{target}' whose semantic kind is '{}' — the tiers disagree",
                            value_display(lane.get("kind")),
                            sem_kind.as_deref().unwrap_or("None")
                        ));
                    }
                }
            }
            if !realized.insert(target.to_string()) {
                errs.push(format!(
                    "itemTable: '{target}' realized by more than one lane"
                ));
            }
        }
    }
    for name in semantic.keys() {
        if !realized.contains(name) {
            errs.push(format!(
                "itemParams.{name}: no lane of this layer's item table realizes it — \
                 a layout parameter this backend cannot express"
            ));
        }
    }

    // 11. No declaration may outlive its justification.
    for (name, buf) in &all_bufs {
        let carrier = buf.get("carrier").and_then(Value::as_str);
        let Some(lanes) = buf.get("lanes").and_then(Value::as_array) else {
            continue;
        };
        for lane in lanes {
            if !is_truthy(lane.get("misplaced")) {
                continue;
            }
            let lane_name = lane
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unnamed>");
            let kind = lane.get("kind").and_then(Value::as_str);
            let deviating =
                carrier.is_some_and(|c| FLOAT_CARRIERS.contains(&c)) && kind != Some("measure");
            if !deviating {
                errs.push(format!(
                    "{name}.{lane_name}: declares 'misplaced' but is not deviating — \
                     kind '{}' on a '{}' carrier is correct. A settled debt must be REMOVED, \
                     not left as an exemption covering whatever lands in this slot next.",
                    value_display(lane.get("kind")),
                    value_display(buf.get("carrier"))
                ));
            }
        }
    }
    for lane in &item_lanes {
        let lane_name = lane
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        if (is_truthy(lane.get("realization_only")) || is_truthy(lane.get("orphan")))
            && semantic.contains_key(lane_name)
        {
            let kind = if is_truthy(lane.get("orphan")) {
                "orphan"
            } else {
                "realization_only"
            };
            errs.push(format!(
                "itemTable.{lane_name}: declared {kind} but IS in the semantic set — \
                 the declaration has outlived its reason"
            ));
        }
    }

    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs)
    }
}

/// Emit `engine/glyph_schema.mjs` byte-identically to `tools/gen_schema.py`.
pub(crate) fn emit_js() -> String {
    let mut lines: Vec<String> = vec![
        "// GENERATED by tools/gen_schema.py from schema/glyph-identity.json.".to_string(),
        "// DO NOT EDIT — edit the schema and regenerate.".to_string(),
        "//".to_string(),
        "// For engine/fixtures/gen.mjs; the lanes come from the lists in the".to_string(),
        "// generator, so the corpus and the schema cannot disagree.".to_string(),
        String::new(),
        "// ── THE FIXTURE FORMAT — frozen on disk (format v2), independent of the".to_string(),
        "// container layout above it. gen.mjs writes these lanes in THIS order.".to_string(),
        format!(
            "export const FIXTURE_MEASURE_STRIDE = {};",
            FIXTURE_MEASURES.len()
        ),
    ];
    for (i, n) in FIXTURE_MEASURES.iter().enumerate() {
        lines.push(format!("export const FIX_M_{n} = {i};"));
    }
    lines.push(String::new());
    lines.push(format!(
        "export const FIXTURE_COUNT_STRIDE = {};",
        FIXTURE_COUNTS.len()
    ));
    for (i, n) in FIXTURE_COUNTS.iter().enumerate() {
        lines.push(format!("export const FIX_C_{n} = {i};"));
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Validate `schema/glyph-identity.json` under `repo_root` and either `--check` or write
/// `engine/glyph_schema.mjs`.
pub(crate) fn run_gen_schema_in(repo_root: &Path, args: &GenSchemaArgs) -> ExitCode {
    let schema_path = repo_root.join("schema").join("glyph-identity.json");
    let js_out = repo_root.join("engine").join("glyph_schema.mjs");

    let raw = match fs::read_to_string(&schema_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!(
                "schema invalid: could not read {}: {e}",
                schema_path.display()
            );
            return ExitCode::from(1);
        }
    };
    let schema: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!(
                "schema invalid: JSON parse error in {}: {e}",
                schema_path.display()
            );
            return ExitCode::from(1);
        }
    };
    if let Err(errs) = validate_schema(&schema) {
        eprintln!("schema invalid:\n  {}", errs.join("\n  "));
        return ExitCode::from(1);
    }

    let generated = emit_js();
    if args.check {
        let committed = fs::read_to_string(&js_out).unwrap_or_default();
        if committed == generated {
            println!(
                "[check] glyph_schema.mjs: BYTE-IDENTICAL to the committed file ({} bytes)",
                generated.len()
            );
            return ExitCode::SUCCESS;
        }
        println!(
            "[check] glyph_schema.mjs: DRIFT (generated {} B, committed {} B)",
            generated.len(),
            committed.len()
        );
        let c_lines: Vec<&str> = committed.lines().collect();
        let g_lines: Vec<&str> = generated.lines().collect();
        let max_lines = c_lines.len().max(g_lines.len());
        let mut shown = 0usize;
        for i in 0..max_lines {
            let cl = c_lines.get(i).copied();
            let gl = g_lines.get(i).copied();
            if cl != gl {
                if let Some(line) = cl {
                    println!("   -{line}");
                    shown += 1;
                }
                if let Some(line) = gl {
                    println!("   +{line}");
                    shown += 1;
                }
                if shown >= 40 {
                    break;
                }
            }
        }
        println!("[check] FAIL: 1 generated file(s) DRIFT from the committed copy");
        return ExitCode::from(1);
    }

    if let Some(parent) = js_out.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!("FAIL  could not create {}: {e}", parent.display());
            return ExitCode::from(1);
        }
    }
    if let Err(e) = fs::write(&js_out, &generated) {
        eprintln!("FAIL  could not write {}: {e}", js_out.display());
        return ExitCode::from(1);
    }
    println!(
        "[done] wrote {} ({} bytes)",
        js_out.display(),
        generated.len()
    );
    ExitCode::SUCCESS
}

/// CLI entrypoint against the workspace root.
pub(crate) fn run_gen_schema(args: &GenSchemaArgs) -> ExitCode {
    run_gen_schema_in(&workspace_root(), args)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("glyph-gen-schema-{tag}-{}-{n}", std::process::id()));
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

    fn load_real_schema() -> Value {
        let text = fs::read_to_string(workspace_root().join("schema/glyph-identity.json"))
            .expect("real schema reads");
        serde_json::from_str(&text).expect("real schema parses")
    }

    #[test]
    fn real_schema_is_valid_and_emitted_js_is_byte_identical_to_committed() {
        let schema = load_real_schema();
        validate_schema(&schema).expect("committed schema must satisfy all invariants");

        let generated = emit_js();
        let committed = fs::read(workspace_root().join("engine/glyph_schema.mjs"))
            .expect("committed engine/glyph_schema.mjs reads");
        assert_eq!(
            generated.as_bytes(),
            committed.as_slice(),
            "generated engine/glyph_schema.mjs must be 100% byte-identical to committed file"
        );
    }

    #[test]
    fn check_mode_detects_drift_and_write_mode_restores_exact_bytes() {
        let tmp = TempDir::new("drift");
        fs::create_dir_all(tmp.0.join("schema")).unwrap();
        fs::create_dir_all(tmp.0.join("engine")).unwrap();
        fs::copy(
            workspace_root().join("schema/glyph-identity.json"),
            tmp.0.join("schema/glyph-identity.json"),
        )
        .unwrap();

        // Missing file -> check fails.
        assert_eq!(
            run_gen_schema_in(&tmp.0, &GenSchemaArgs { check: true }),
            ExitCode::from(1)
        );
        // Write mode generates it.
        assert_eq!(
            run_gen_schema_in(&tmp.0, &GenSchemaArgs { check: false }),
            ExitCode::SUCCESS
        );
        // Check mode now passes.
        assert_eq!(
            run_gen_schema_in(&tmp.0, &GenSchemaArgs { check: true }),
            ExitCode::SUCCESS
        );
        // Corrupt a single byte -> check fails loud.
        fs::write(tmp.0.join("engine/glyph_schema.mjs"), "// drifted\n").unwrap();
        assert_eq!(
            run_gen_schema_in(&tmp.0, &GenSchemaArgs { check: true }),
            ExitCode::from(1)
        );
    }

    #[test]
    fn counterfactual_undeclared_carrier_and_bad_indices_fail() {
        let mut s = load_real_schema();
        s["itemBounds"]["carrier"] = json!("f16");
        let errs = validate_schema(&s).expect_err("unknown carrier must fail");
        assert!(
            errs.iter().any(|e| e.contains("no declared carrier")),
            "{errs:?}"
        );

        let mut s = load_real_schema();
        s["buffers"]["staticMeasures"]["lanes"][1]["index"] = json!(0);
        let errs = validate_schema(&s).expect_err("duplicate/unassigned index must fail");
        assert!(
            errs.iter().any(|e| e.contains("duplicate index 0")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("index 1 unassigned")),
            "{errs:?}"
        );
    }

    #[test]
    fn counterfactual_exact_on_float_and_measure_on_u32_and_bitfield_on_float_fail() {
        let mut s = load_real_schema();
        s["buffers"]["staticMeasures"]["lanes"][0]["kind"] = json!("count");
        let errs = validate_schema(&s).expect_err("exact kind on f32 without misplaced must fail");
        assert!(
            errs.iter()
                .any(|e| e.contains("no 'misplaced' justification")),
            "{errs:?}"
        );

        let mut s = load_real_schema();
        s["buffers"]["posCounts"]["lanes"][0]["kind"] = json!("measure");
        let errs = validate_schema(&s).expect_err("measure on u32 must fail");
        assert!(
            errs.iter().any(|e| e.contains("a measure in a u32 buffer")),
            "{errs:?}"
        );

        let mut s = load_real_schema();
        s["buffers"]["staticMeasures"]["lanes"][0]["bitfield"] = json!(true);
        let errs = validate_schema(&s).expect_err("bitfield on f32 must fail");
        assert!(
            errs.iter()
                .any(|e| e.contains("a bitfield in a f32 buffer")),
            "{errs:?}"
        );
    }

    #[test]
    fn counterfactual_identity_truncation_wire_and_semantic_invariants_fail() {
        // Non-u32 identity.
        let mut s = load_real_schema();
        s["identities"][0]["carrier"] = json!("f32");
        let errs = validate_schema(&s).expect_err("f32 identity must fail");
        assert!(
            errs.iter().any(|e| e.contains("identities must be u32")),
            "{errs:?}"
        );

        // Truncation invariant: unread lane before vertex-read lane.
        let mut s = load_real_schema();
        s["buffers"]["posMeasures"]["lanes"][0]["read_by_vertex"] = json!(false);
        let errs = validate_schema(&s).expect_err("broken truncation invariant must fail");
        assert!(
            errs.iter().any(|e| e.contains("stop being a truncation")),
            "{errs:?}"
        );

        // Wire carrier not 4 bytes in slot buffer.
        let mut s = load_real_schema();
        s["buffers"]["staticMeasures"]["carrier"] = json!("f64");
        let errs = validate_schema(&s).expect_err("f64 slot buffer must fail wire check");
        assert!(
            errs.iter()
                .any(|e| e.contains("not a known 4-byte carrier")),
            "{errs:?}"
        );

        // Unaccounted itemTable lane + missing realization + kind disagreement.
        let mut s = load_real_schema();
        s["itemTable"]["measures"]["lanes"][0]
            .as_object_mut()
            .unwrap()
            .remove("realizes");
        let errs = validate_schema(&s).expect_err("missing realizes declaration must fail");
        assert!(
            errs.iter().any(|e| e.contains("must declare exactly one")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("itemParams.ORIGIN_Y")),
            "{errs:?}"
        );

        let mut s = load_real_schema();
        s["itemParams"]["params"][0]["kind"] = json!("count");
        let errs = validate_schema(&s).expect_err("semantic vs lane kind mismatch must fail");
        assert!(
            errs.iter().any(|e| e.contains("the tiers disagree")),
            "{errs:?}"
        );
    }

    #[test]
    fn counterfactual_stale_misplaced_and_stale_realization_only_fail() {
        let mut s = load_real_schema();
        s["buffers"]["staticMeasures"]["lanes"][0]["misplaced"] = json!("settled");
        let errs = validate_schema(&s).expect_err("stale misplaced must fail");
        assert!(errs.iter().any(|e| e.contains("not deviating")), "{errs:?}");

        let mut s = load_real_schema();
        s["itemTable"]["exact"]["lanes"][5]["name"] = json!("ORIGIN_X");
        let errs = validate_schema(&s).expect_err("realization_only in semantic set must fail");
        assert!(
            errs.iter().any(|e| e.contains("outlived its reason")),
            "{errs:?}"
        );
    }
}
