use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use glyph_plugin_abi::{
    AbiDigest, ByteSlicePlugin, ClaimOutcome, PluginCallError, PluginDescriptor, OP_UI_PALETTE,
    OP_UI_TITLE_BAR, PLUGIN_ABI_MAGIC, RC_PANIC, UI_CHROME_ABI_DIGEST,
};
use glyph_ui::{
    build_title_bar, MinimapInput, MinimapInputRef, PaletteInput, PaletteInputRef, PerfHudInput,
    PerfHudInputRef, ThemeTokens, TitleBarInput, TitleBarInputRef, UiDrawList,
};

use super::test_support::{
    assert_all_four_match_builtin, assert_baseline_kept, build_cdylib, enabled,
    ensure_fresh_glyph_ui_live, good_output, good_spec, host_with_baseline, minimap_model,
    palette_model, perf_model, title_model, CdylibSpec, Failure, Mock, TestDir, EXT,
};
use super::unix_loader;
use super::watcher::identity_changed;
use super::*;

#[test]
fn plugin_disabled_by_default_refuses_to_load() {
    let dir = TestDir::new("disabled");
    let lib = dir.join("libx.so");
    fs::write(&lib, b"x").unwrap();
    let mut host = UiPluginHost::new(PluginConfig::default());
    assert!(!host.is_enabled());
    let err = host.load_from_path(Some(&lib)).unwrap_err();
    assert_eq!(err, "dev plugins disabled (pass --stage-dev-plugins)");
    let st = host.status();
    assert!(!st.loaded && st.using_builtin_fallback);
    assert_eq!(st.gen, 0);
    assert_all_four_match_builtin(&mut host);
}

#[test]
fn plugin_load_requires_a_path_and_an_allowlist() {
    let mut host = UiPluginHost::new(PluginConfig {
        enabled: true,
        ..PluginConfig::default()
    });
    assert!(host
        .load_from_path(None)
        .unwrap_err()
        .contains("no plugin path"));
    let err = host.load_from_path(Some(Path::new("libx.so"))).unwrap_err();
    assert!(err.contains("no plugin allowlist directory"), "{err}");
    assert_eq!(host.last_error(), Some(err.as_str()));
}

#[test]
fn plugin_path_outside_allow_dir_is_rejected() {
    let allow = TestDir::new("allow");
    let other = TestDir::new("other");
    let lib = other.join("libx.so");
    fs::write(&lib, b"x").unwrap();
    let mut host = UiPluginHost::new(enabled(&allow));
    let err = host.load_from_path(Some(&lib)).unwrap_err();
    assert!(err.contains("outside the allowlisted dir"), "{err}");
    // `..` escapes are resolved before the containment check.
    let sneaky = allow
        .0
        .join("..")
        .join(other.0.file_name().unwrap())
        .join("libx.so");
    let err = host.load_from_path(Some(&sneaky)).unwrap_err();
    assert!(err.contains("outside the allowlisted dir"), "{err}");
}

#[test]
fn plugin_leaf_symlink_is_rejected() {
    let dir = TestDir::new("symlink");
    let real = dir.join("libreal.so");
    fs::write(&real, b"x").unwrap();
    let link = dir.join("liblink.so");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut host = UiPluginHost::new(enabled(&dir));
    let err = host.load_from_path(Some(&link)).unwrap_err();
    // O_NOFOLLOW: ELOOP (Linux, macOS).
    let eloop = std::io::Error::from_raw_os_error(libc::ELOOP).to_string();
    assert!(err.contains(&eloop), "{err}");
}

#[test]
fn plugin_world_writable_or_empty_or_non_regular_file_is_rejected() {
    let dir = TestDir::new("modes");
    let lib = dir.join("libx.so");
    fs::write(&lib, b"x").unwrap();
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o666)).unwrap();
    let mut host = UiPluginHost::new(enabled(&dir));
    let err = host.load_from_path(Some(&lib)).unwrap_err();
    assert!(err.contains("world-writable"), "{err}");

    let empty = dir.join("libempty.so");
    fs::write(&empty, b"").unwrap();
    let err = host.load_from_path(Some(&empty)).unwrap_err();
    assert!(err.contains("size 0 outside"), "{err}");

    let sub = dir.join("libdir.so");
    fs::DirBuilder::new().mode(0o700).create(&sub).unwrap();
    let err = host.load_from_path(Some(&sub)).unwrap_err();
    assert!(err.contains("not a regular file"), "{err}");
}

#[test]
fn plugin_untrusted_allow_dirs_are_rejected() {
    let lib = Path::new("/tmp/libx.so");
    // `/tmp` itself: root-owned sticky, so not ours.
    let mut host = UiPluginHost::new(PluginConfig {
        enabled: true,
        allow_dir: Some(PathBuf::from("/tmp")),
        initial_plugin: None,
    });
    let err = host.load_from_path(Some(lib)).unwrap_err();
    assert!(
        err.contains("plugin allow dir") && err.contains("untrusted"),
        "{err}"
    );

    // Missing.
    let gone = TestDir::new("gone");
    let missing = gone.0.clone();
    drop(gone);
    let mut host = UiPluginHost::new(PluginConfig {
        enabled: true,
        allow_dir: Some(missing.clone()),
        initial_plugin: None,
    });
    let err = host
        .load_from_path(Some(&missing.join("libx.so")))
        .unwrap_err();
    assert!(err.starts_with("plugin allow dir"), "{err}");

    // World-writable, ours.
    let open = TestDir::new("open");
    fs::write(open.join("libx.so"), b"x").unwrap();
    fs::set_permissions(&open.0, fs::Permissions::from_mode(0o777)).unwrap();
    let mut host = UiPluginHost::new(enabled(&open));
    let err = host
        .load_from_path(Some(&open.join("libx.so")))
        .unwrap_err();
    assert!(err.contains("untrusted owner/mode"), "{err}");

    // Allowlist falls back to `--stage-ui-plugin`'s parent: `/tmp` again.
    let mut host = UiPluginHost::new(PluginConfig {
        enabled: true,
        allow_dir: None,
        initial_plugin: Some(lib.to_path_buf()),
    });
    let err = host.load_from_path(None).unwrap_err();
    assert!(err.contains("untrusted"), "{err}");
}

#[test]
fn plugin_wire_structs_decode_as_glyph_ui_inputs() {
    let theme = ThemeTokens::default();
    let t = serde_json::to_vec(&TitleBarInputRef {
        model: &title_model(),
        width: 11.0,
        theme: &theme,
    })
    .unwrap();
    let t: TitleBarInput = serde_json::from_slice(&t).unwrap();
    assert_eq!(
        (t.model, t.width, t.theme),
        (title_model(), 11.0, theme.clone())
    );
    let m = serde_json::to_vec(&MinimapInputRef {
        model: &minimap_model(),
        size: (1.0, 2.0),
        theme: &theme,
    })
    .unwrap();
    let m: MinimapInput = serde_json::from_slice(&m).unwrap();
    assert_eq!((m.model, m.size), (minimap_model(), (1.0, 2.0)));
    let p = serde_json::to_vec(&PaletteInputRef {
        model: &palette_model(),
        size: (3.0, 4.0),
        theme: &theme,
    })
    .unwrap();
    let p: PaletteInput = serde_json::from_slice(&p).unwrap();
    assert_eq!((p.model, p.size), (palette_model(), (3.0, 4.0)));
    let h = serde_json::to_vec(&PerfHudInputRef {
        model: &perf_model(),
        output_size: (5.0, 6.0),
        theme: &theme,
    })
    .unwrap();
    let h: PerfHudInput = serde_json::from_slice(&h).unwrap();
    assert_eq!((h.model, h.output_size), (perf_model(), (5.0, 6.0)));
}

#[test]
fn plugin_dlopen_glyph_ui_live_end_to_end() {
    if std::env::var_os("GLYPH_SKIP_DLOPEN_E2E").is_some_and(|v| v == "1") {
        return;
    }
    let built = ensure_fresh_glyph_ui_live();
    let dir = TestDir::new("live");
    let lib = dir.join(&format!("libglyph_ui_live.{EXT}"));
    fs::copy(&built, &lib).unwrap();
    let mut host = UiPluginHost::new(PluginConfig {
        enabled: true,
        allow_dir: Some(dir.0.clone()),
        initial_plugin: Some(lib.clone()),
    });

    let first = host.load_from_path(None).unwrap();
    assert_eq!(first.name, "glyph-ui-live");
    assert_eq!((first.gen, first.generations_loaded), (1, 1));
    assert_eq!(first.path, lib.display().to_string());
    assert!(unix_loader::staged_entries().is_empty());
    let st = host.status();
    assert!(st.loaded && !st.using_builtin_fallback);
    assert_eq!(st.name.as_deref(), Some("glyph-ui-live"));
    assert_all_four_match_builtin(&mut host);
    assert!(host.take_runtime_events().is_empty());

    // Reload (bare: the last loaded path) is a fresh generation.
    let second = host.load_from_path(None).unwrap();
    assert_eq!((second.gen, second.generations_loaded), (2, 2));
    assert!(unix_loader::staged_entries().is_empty());
    assert_all_four_match_builtin(&mut host);

    let gen = host.reset_to_builtin();
    assert_eq!(gen, 3);
    let st = host.status();
    assert!(!st.loaded && st.using_builtin_fallback && st.name.is_none());
    assert_eq!(st.generations_loaded, 2);
    assert_all_four_match_builtin(&mut host);
    assert!(host.take_runtime_events().is_empty());
}

#[test]
fn plugin_bad_abi_magic_is_rejected_and_previous_kept() {
    let (dir, mut host, _) = host_with_baseline("magic");
    let output = good_output();
    let bad = build_cdylib(
        &dir,
        &CdylibSpec {
            magic: 0xDEAD_BEEF,
            ..good_spec("bad_magic", &output)
        },
    );
    let err = host.load_from_path(Some(&bad)).unwrap_err();
    assert_baseline_kept(&host, &err, "ABI magic mismatch");
    // The rejected `dlopen` still remains mapped forever, so `generations_loaded` counts it.
    assert_eq!(host.generations_loaded(), 2);
    assert!(unix_loader::staged_entries().is_empty());
}

#[test]
fn plugin_truncated_and_zero_filled_artifacts_are_rejected_without_crashing() {
    let (dir, mut host, _) = host_with_baseline("corrupt");
    let output = good_output();
    let good = build_cdylib(&dir, &good_spec("valid_src", &output));
    let bytes = fs::read(&good).unwrap();
    assert!(bytes.len() > 8192);

    // 50% truncated image
    let half = dir.join(&format!("half.{EXT}"));
    fs::write(&half, &bytes[..bytes.len() / 2]).unwrap();
    let err = host.load_from_path(Some(&half)).unwrap_err();
    assert_baseline_kept(&host, &err, "truncated");
    assert_eq!(
        host.generations_loaded(),
        1,
        "rejected before dlopen: no generation mapped"
    );

    // Truncated by 4 KiB
    let short4k = dir.join(&format!("short4k.{EXT}"));
    fs::write(&short4k, &bytes[..bytes.len() - 4096]).unwrap();
    let err = host.load_from_path(Some(&short4k)).unwrap_err();
    assert_baseline_kept(&host, &err, "truncated");
    assert_eq!(host.generations_loaded(), 1);

    // Full size with second half zero-filled (preallocating writer)
    let mut zero_tail = bytes.clone();
    let mid = zero_tail.len() / 2;
    zero_tail[mid..].fill(0);
    let zfile = dir.join(&format!("zero_tail.{EXT}"));
    fs::write(&zfile, &zero_tail).unwrap();
    let err = host.load_from_path(Some(&zfile)).unwrap_err();
    assert!(
        err.contains("zero-filled") || err.contains("incomplete") || err.contains("corrupted"),
        "unexpected error: {err}"
    );
    assert_eq!(host.active_name(), Some("good_plugin"));
    assert_eq!(host.generations_loaded(), 1);
    assert!(unix_loader::staged_entries().is_empty());
}

#[test]
fn plugin_oversize_host_input_uses_builtin_without_rollback() {
    let mut host = UiPluginHost::new(PluginConfig::default());
    let theme = ThemeTokens::default();
    let mock = Mock::new("steady", usize::MAX, Failure::Panic);
    host.load_backend(mock.clone(), "mock:steady").unwrap();
    let calls_after_smoke = mock.calls();

    let mut huge = title_model();
    huge.tabs.clear();
    huge.title = "x".repeat(glyph_plugin_abi::MAX_PLUGIN_INPUT_BYTES + 1024);
    let dl = host.build_title_bar(&huge, 1280.0, &theme);
    assert_eq!(dl, build_title_bar(&huge, 1280.0, &theme));
    // Plugin was never invoked and never rolled back.
    assert_eq!(mock.calls(), calls_after_smoke);
    assert_eq!(host.active_name(), Some("steady"));
    assert!(host.take_runtime_events().is_empty());
}

#[test]
fn plugin_bad_abi_digest_version_and_size_are_rejected_and_previous_kept() {
    let (dir, mut host, _) = host_with_baseline("abi_digest");
    assert_eq!(
        host.status().abi_digest.as_deref(),
        Some(UI_CHROME_ABI_DIGEST.to_hex().as_str())
    );
    let output = good_output();

    // Single-bit flip in low 64 bits of 128-bit BLAKE3 ABI digest.
    let bad_lo = build_cdylib(
        &dir,
        &CdylibSpec {
            abi_digest: AbiDigest::from_words(UI_CHROME_ABI_DIGEST.lo ^ 1, UI_CHROME_ABI_DIGEST.hi),
            ..good_spec("bad_abi_lo", &output)
        },
    );
    let err = host.load_from_path(Some(&bad_lo)).unwrap_err();
    assert_baseline_kept(&host, &err, "ABI digest mismatch");

    // Single-bit flip in high 64 bits of 128-bit BLAKE3 ABI digest.
    let bad_hi = build_cdylib(
        &dir,
        &CdylibSpec {
            abi_digest: AbiDigest::from_words(UI_CHROME_ABI_DIGEST.lo, UI_CHROME_ABI_DIGEST.hi ^ 1),
            ..good_spec("bad_abi_hi", &output)
        },
    );
    let err = host.load_from_path(Some(&bad_hi)).unwrap_err();
    assert_baseline_kept(&host, &err, "ABI digest mismatch");

    // Descriptor struct size drift rejected.
    let bad_size = build_cdylib(
        &dir,
        &CdylibSpec {
            descriptor_size: PluginDescriptor::EXPECTED_SIZE + 8,
            ..good_spec("bad_size", &output)
        },
    );
    let err = host.load_from_path(Some(&bad_size)).unwrap_err();
    assert_baseline_kept(&host, &err, "descriptor_size mismatch");

    // Stale v1 plugin returning an actual smaller 16-byte header-only struct rejected cleanly
    // without reading trailing bytes.
    let header_only_src = format!(
        r###"
use std::ffi::c_void;
#[repr(C)]
pub struct HeaderOnly {{ magic: u32, abi_version: u32, kind: u32, descriptor_size: u32 }}
static HDR: HeaderOnly = HeaderOnly {{ magic: {magic}, abi_version: 1, kind: 1, descriptor_size: 16 }};
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> *const HeaderOnly {{ &HDR as *const HeaderOnly }}
#[no_mangle]
pub extern "C" fn glyph_plugin_invoke(_: u32, _: *const u8, _: usize, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32) -> i32 {{ 0 }}
"###,
        magic = PLUGIN_ABI_MAGIC
    );
    let header_rs = dir.join("stale_v1_header.rs");
    fs::write(&header_rs, header_only_src).unwrap();
    let stale_v1 = dir.join(&format!("libstale_v1_header.{EXT}"));
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    assert!(std::process::Command::new(&rustc)
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "cdylib",
            "-A",
            "warnings",
            "--crate-name",
            "stale_v1_header",
        ])
        .arg("-o")
        .arg(&stale_v1)
        .arg(&header_rs)
        .status()
        .unwrap()
        .success());
    let err = host.load_from_path(Some(&stale_v1)).unwrap_err();
    assert_baseline_kept(&host, &err, "ABI version mismatch");

    // Null descriptor pointer rejected cleanly before any dereference.
    let null_src = r###"
use std::ffi::c_void;
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> *const c_void { core::ptr::null() }
#[no_mangle]
pub extern "C" fn glyph_plugin_invoke(_: u32, _: *const u8, _: usize, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32) -> i32 { 0 }
"###;
    let null_rs = dir.join("null_desc.rs");
    fs::write(&null_rs, null_src).unwrap();
    let null_lib = dir.join(&format!("libnull_desc.{EXT}"));
    assert!(std::process::Command::new(&rustc)
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "cdylib",
            "-A",
            "warnings",
            "--crate-name",
            "null_desc",
        ])
        .arg("-o")
        .arg(&null_lib)
        .arg(&null_rs)
        .status()
        .unwrap()
        .success());
    let err = host.load_from_path(Some(&null_lib)).unwrap_err();
    assert_baseline_kept(&host, &err, "pointer is null");

    // In-process backend with wrong ABI digest is rejected at load time (not deferred to draw).
    struct WrongAbiBackend;
    impl ByteSlicePlugin for WrongAbiBackend {
        fn name(&self) -> &str {
            "wrong-abi-backend"
        }
        fn abi_digest(&self) -> AbiDigest {
            AbiDigest::from_words(UI_CHROME_ABI_DIGEST.lo ^ 1, UI_CHROME_ABI_DIGEST.hi)
        }
        fn invoke(&self, _op: u32, _input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
            Ok(Vec::new())
        }
    }
    let err = host
        .load_backend(Arc::new(WrongAbiBackend), "wrong-abi")
        .unwrap_err();
    assert_baseline_kept(&host, &err, "ABI digest mismatch");
}

#[test]
fn plugin_generational_handle_retires_across_reload_and_reset() {
    let (dir, mut host, _) = host_with_baseline("gen_handle");
    let h1 = host.active_handle().expect("active handle");
    assert_eq!(h1.slot_gen(), 1);

    let output = good_output();
    let gen2 = build_cdylib(&dir, &good_spec("gen2_plugin", &output));
    let out2 = host.load_from_path(Some(&gen2)).unwrap();
    assert_eq!(out2.abi_digest, UI_CHROME_ABI_DIGEST.to_hex());
    let h2 = host.active_handle().expect("gen2 handle");
    assert_ne!(h1, h2);

    // Third load evicts `h1` (was `previous`), retiring its slot generation.
    let gen3 = build_cdylib(&dir, &good_spec("gen3_plugin", &output));
    let _ = host.load_from_path(Some(&gen3)).unwrap();
    assert_eq!(
        host.slots
            .table
            .try_with::<Arc<dyn ByteSlicePlugin>, _>(h1, UI_CHROME_ABI_DIGEST, |b| b
                .name()
                .to_owned()),
        ClaimOutcome::Invalid
    );

    // Reset retires both active and previous handles cleanly.
    let _ = host.reset_to_builtin();
    assert!(host.active_handle().is_none());
    assert_eq!(
        host.slots
            .table
            .try_with::<Arc<dyn ByteSlicePlugin>, _>(h2, UI_CHROME_ABI_DIGEST, |b| b
                .name()
                .to_owned()),
        ClaimOutcome::Invalid
    );
}

#[test]
fn plugin_panics_are_caught_and_rolled_back() {
    let (dir, mut host, baseline) = host_with_baseline("panic");
    let output = good_output();
    // Panicking in a smoke op: refused at load.
    let at_load = build_cdylib(
        &dir,
        &CdylibSpec {
            panic_op: OP_UI_TITLE_BAR,
            ..good_spec("panic_title", &output)
        },
    );
    let err = host.load_from_path(Some(&at_load)).unwrap_err();
    assert_baseline_kept(&host, &err, &format!("rc={RC_PANIC}"));

    // Panicking only in the palette: passes smoke, then rolls back at runtime.
    let at_runtime = build_cdylib(
        &dir,
        &CdylibSpec {
            panic_op: OP_UI_PALETTE,
            ..good_spec("panic_palette", &output)
        },
    );
    let loaded = host.load_from_path(Some(&at_runtime)).unwrap();
    assert_eq!((loaded.name.as_str(), loaded.gen), ("panic_palette", 2));
    let theme = ThemeTokens::default();
    let dl = host.build_palette(&palette_model(), (600.0, 400.0), &theme);
    // The previous plugin (the baseline) answered the retry.
    assert_eq!(dl, baseline);
    assert_eq!(host.active_name(), Some("good_plugin"));
    assert_eq!(host.plugin_gen(), 3);
    let events = host.take_runtime_events();
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(
        (ev.gen, ev.ok, ev.name.as_deref()),
        (3, false, Some("panic_palette"))
    );
    let msg = ev.error.as_deref().unwrap();
    assert!(msg.contains("adversarial panic caught"), "{msg}");
    assert!(msg.contains("rolled back to good_plugin"), "{msg}");
    assert_eq!(host.last_error(), Some(msg));
}

#[test]
fn plugin_invalid_geometry_fails_the_smoke_check() {
    let (dir, mut host, _) = host_with_baseline("geometry");
    let mut v: serde_json::Value = serde_json::from_str(&good_output()).unwrap();
    v["rects"][0]["rect"][2] = serde_json::json!(-5.0);
    let negative = v.to_string();
    let neg = build_cdylib(&dir, &good_spec("negative_geometry", &negative));
    let err = host.load_from_path(Some(&neg)).unwrap_err();
    assert_baseline_kept(&host, &err, "rect[0] has invalid geometry");

    // NaN cannot be written as a JSON number; serde_json writes `null`, which fails decoding.
    v["rects"][0]["rect"][2] = serde_json::Value::Null;
    let nan = v.to_string();
    let nan = build_cdylib(&dir, &good_spec("nan_geometry", &nan));
    let err = host.load_from_path(Some(&nan)).unwrap_err();
    assert_baseline_kept(&host, &err, "is not a UiDrawList");

    // A non-empty canvas with no rects is refused too.
    let blank = serde_json::to_string(&UiDrawList::new(320.0, 24.0)).unwrap();
    let blank = build_cdylib(&dir, &good_spec("blank", &blank));
    let err = host.load_from_path(Some(&blank)).unwrap_err();
    assert_baseline_kept(&host, &err, "drew no rects");
}

#[test]
fn plugin_runtime_failure_rolls_back_to_previous_then_builtin() {
    let mut host = UiPluginHost::new(PluginConfig::default());
    let theme = ThemeTokens::default();

    // Fast path: nothing active, nothing invoked.
    let a = Mock::new("a", usize::MAX, Failure::Panic);
    assert_all_four_match_builtin(&mut host);

    host.load_backend(a.clone(), "mock:a").unwrap();
    assert_eq!(a.calls(), 3, "three smoke calls");
    let b = Mock::new("b", 3, Failure::Panic);
    let out = host.load_backend(b.clone(), "mock:b").unwrap();
    assert_eq!(
        (out.gen, out.generations_loaded, out.path.as_str()),
        (2, 2, "mock:b")
    );

    // 4th call on b fails -> rolled back to a, which answers the retry.
    let dl = host.build_title_bar(&title_model(), 1600.0, &theme);
    assert_eq!(dl, build_title_bar(&title_model(), 1600.0, &theme));
    assert_eq!((b.calls(), a.calls()), (4, 4));
    assert_eq!(host.active_name(), Some("a"));
    let ev = host.take_runtime_events();
    assert_eq!(ev.len(), 1);
    assert_eq!(
        (ev[0].gen, ev[0].ok, ev[0].name.as_deref()),
        (3, false, Some("b"))
    );
    assert!(ev[0].error.as_deref().unwrap().contains("rolled back to a"));

    // a keeps serving; b is gone for good.
    assert_all_four_match_builtin(&mut host);
    assert_eq!(b.calls(), 4);

    // Previous fails too: active (c) and previous (d) both fail -> built-in, two events.
    let d = Mock::new("d", 3, Failure::NegativeGeometry);
    let c = Mock::new("c", 3, Failure::NanAsNull);
    host.reset_to_builtin();
    host.load_backend(d.clone(), "mock:d").unwrap();
    host.load_backend(c.clone(), "mock:c").unwrap();
    let gen_before = host.plugin_gen();
    let dl = host.build_title_bar(&title_model(), 800.0, &theme);
    assert_eq!(dl, build_title_bar(&title_model(), 800.0, &theme));
    assert_eq!(host.active_name(), None);
    assert_eq!(host.plugin_gen(), gen_before + 2);
    let ev = host.take_runtime_events();
    assert_eq!(ev.len(), 2);
    assert_eq!(ev[0].name.as_deref(), Some("c"));
    assert!(ev[0]
        .error
        .as_deref()
        .unwrap()
        .contains("is not a UiDrawList"));
    assert_eq!(ev[1].name.as_deref(), Some("d"));
    let last = ev[1].error.as_deref().unwrap();
    assert!(
        last.contains("invalid geometry") && last.contains("built-in glyph-ui"),
        "{last}"
    );
    assert!(host.status().using_builtin_fallback);

    // A failing candidate never replaces the active plugin.
    let e = Mock::new("e", 1, Failure::Panic);
    let err = host.load_backend(e, "mock:e").unwrap_err();
    assert!(err.contains("failed smoke test"), "{err}");
    assert_eq!(host.active_name(), None);
}

#[test]
fn plugin_long_host_title_falls_back_without_rolling_back_faithful_plugin() {
    if std::env::var_os("GLYPH_SKIP_DLOPEN_E2E").is_some_and(|v| v == "1") {
        return;
    }
    let built = ensure_fresh_glyph_ui_live();
    let dir = TestDir::new("longtitle");
    let lib = dir.join(&format!("libglyph_ui_live.{EXT}"));
    fs::copy(&built, &lib).unwrap();
    let mut host = UiPluginHost::new(PluginConfig {
        enabled: true,
        allow_dir: Some(dir.0.clone()),
        initial_plugin: Some(lib),
    });
    host.load_from_path(None).unwrap();
    let theme = ThemeTokens::default();
    // A 5 KiB window title exceeds MAX_PLUGIN_TEXT_RUN_BYTES (4 KiB) in both the plugin and
    // the built-in builder: host must fall back cleanly WITHOUT rolling back `glyph-ui-live`.
    let mut long_model = title_model();
    long_model.tabs.clear();
    long_model.title = "T".repeat(glyph_ui::plugin_wire::MAX_PLUGIN_TEXT_RUN_BYTES + 1024);
    let dl = host.build_title_bar(&long_model, 1280.0, &theme);
    assert_eq!(dl, build_title_bar(&long_model, 1280.0, &theme));
    assert_eq!(host.active_name(), Some("glyph-ui-live"));
    assert!(host.take_runtime_events().is_empty());
    assert_eq!(host.last_error(), None);
}

#[test]
fn plugin_trust_private_group_raw_symlink_and_parent_dir_checks() {
    let euid = local_sock::current_euid();
    // SAFETY: `getegid` is always safe and thread-safe.
    let egid = unsafe { libc::getegid() };
    assert!(!unix_loader::is_private_group(egid.wrapping_add(1), euid));
    assert!(unix_loader::symlink_owner_trusted(0, euid));
    assert!(unix_loader::symlink_owner_trusted(euid, euid));
    assert!(!unix_loader::symlink_owner_trusted(
        euid.wrapping_add(1).max(1),
        euid
    ));

    // Raw `..` in allow_dir is rejected before canonicalization.
    let dir = TestDir::new("rawcheck");
    fs::create_dir(dir.0.join("sub")).unwrap();
    let with_dotdot = dir.0.join("sub").join("..");
    let err = unix_loader::validate_raw_path_components(&with_dotdot, euid).unwrap_err();
    assert!(err.contains("'..'"), "{err}");

    // Group-writable dir/file behavior matches `is_private_group(egid, euid)`.
    let gdir = dir.join("gwritable");
    fs::create_dir(&gdir).unwrap();
    fs::set_permissions(&gdir, fs::Permissions::from_mode(0o775)).unwrap();
    let output = good_output();
    let art = build_cdylib(&dir, &good_spec("grp_check", &output));
    let art_in_gdir = gdir.join(format!("grp_check.{EXT}"));
    fs::copy(&art, &art_in_gdir).unwrap();
    fs::set_permissions(&art_in_gdir, fs::Permissions::from_mode(0o664)).unwrap();

    let mut host = UiPluginHost::new(PluginConfig {
        enabled: true,
        allow_dir: Some(gdir.clone()),
        initial_plugin: Some(art_in_gdir.clone()),
    });
    if unix_loader::is_private_group(egid, euid) {
        host.load_from_path(None)
            .expect("0o775/0o664 under a private group must be accepted");
    } else {
        let err = host.load_from_path(None).unwrap_err();
        assert!(
            err.contains("untrusted") || err.contains("non-private"),
            "{err}"
        );
    }

    // If the user belongs to any supplementary group != egid, `chown` a 0o664 artifact to it
    // and verify it is rejected as a non-private group.
    let mut groups = [0 as libc::gid_t; 64];
    // SAFETY: `groups` is writable for 64 `gid_t` entries.
    let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
    if n > 0 {
        if let Some(&other_gid) = groups[..n as usize].iter().find(|&&g| g != egid) {
            let sdir = TestDir::new("suppgid");
            let sart = sdir.join(&format!("supp.{EXT}"));
            fs::copy(&art, &sart).unwrap();
            fs::set_permissions(&sart, fs::Permissions::from_mode(0o664)).unwrap();
            let c_path = std::ffi::CString::new(sart.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: valid NUL-terminated path, current user owns the file and belongs to `other_gid`.
            let rc = unsafe { libc::chown(c_path.as_ptr(), u32::MAX, other_gid) };
            if rc == 0 {
                let mut shost = UiPluginHost::new(enabled(&sdir));
                let err = shost.load_from_path(Some(&sart)).unwrap_err();
                assert!(err.contains("non-private gid"), "{err}");
            }
        }
    }
}

#[test]
fn plugin_identity_filter_transitions_deterministically() {
    let mut prev = Some((1, 100));
    // Same inode (in-place write) -> ignore.
    assert!(!identity_changed(&mut prev, Some((1, 100))));
    assert_eq!(prev, Some((1, 100)));
    // Missing (removed before hardlink uplift) -> reset to None without firing.
    assert!(!identity_changed(&mut prev, None));
    assert_eq!(prev, None);
    // Recreated (even with same or new inode) -> fire!
    assert!(identity_changed(&mut prev, Some((1, 200))));
    assert_eq!(prev, Some((1, 200)));
    // Duplicate notification on new inode -> ignore.
    assert!(!identity_changed(&mut prev, Some((1, 200))));
}

#[test]
fn plugin_file_watcher_wakes_on_rename_not_on_sibling_or_inplace_churn() {
    use std::os::unix::fs::MetadataExt as _;

    assert!(PluginFileWatcher::start(None, || {}).is_none());
    let dir = TestDir::new("watch");
    let lib = dir.join(&format!("libui.{EXT}"));
    // Over the watcher's 1 MiB content cap, like a real plugin build.
    let big = vec![0x11_u8; 2 * 1024 * 1024];
    fs::write(&lib, &big).unwrap();
    let old_ino = fs::metadata(&lib).unwrap().ino();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let lib_cb = lib.clone();
    let (tx, rx) = mpsc::channel::<u64>();
    let tx = std::sync::Mutex::new(tx);
    let watcher = PluginFileWatcher::start(Some(&lib), move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
        let ino = fs::metadata(&lib_cb).map(|m| m.ino()).unwrap_or(0);
        let _ = tx.lock().unwrap().send(ino);
    })
    .unwrap();
    assert!(!watcher.take_changed());

    // Sibling churn and same-inode in-place writes must NOT wake the plugin watcher.
    // Recording the target inode inside the wake callback guarantees that if the filter is
    // reverted, the first wake observes `old_ino != new_ino` and fails deterministically.
    let sibling = dir.join("libother.so");
    fs::write(&sibling, b"noise").unwrap();
    fs::remove_file(&sibling).unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&lib).unwrap();
        f.write_all(b"partial-write").unwrap();
    }

    let staged = dir.join(".libui.new");
    let mut next = big;
    next[0] = 0x22;
    fs::write(&staged, &next).unwrap();
    let new_ino = fs::metadata(&staged).unwrap().ino();
    assert_ne!(old_ino, new_ino);
    fs::rename(&staged, &lib).unwrap();
    let first_wake_ino = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("atomic rename must wake the plugin watcher");
    assert_eq!(
        first_wake_ino, new_ino,
        "first wake must observe renamed inode (in-place/sibling churn would report old_ino)"
    );
    assert!(watcher.take_changed());
    assert!(!watcher.take_changed());
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "sibling churn and in-place write must emit zero wakes before the atomic rename"
    );
}
