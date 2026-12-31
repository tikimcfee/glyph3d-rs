//! Shared test fixtures, mock backends, and adversarial `rustc` cdylib builders for
//! `plugin::tests`.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use glyph_plugin_abi::{
    AbiDigest, ByteSlicePlugin, PluginCallError, PluginDescriptor, UiPluginOp, PLUGIN_ABI_MAGIC,
    PLUGIN_ABI_VERSION, RC_PANIC, UI_CHROME_ABI_DIGEST,
};
use glyph_ui::{
    build_minimap, build_palette, build_perf_hud, build_title_bar, MinimapInput, MinimapModel,
    MinimapWindow, MinimapWorkspace, PaletteInput, PaletteModel, PerfHudInput, PerfHudModel,
    ThemeTokens, TitleBarInput, TitleBarModel, UiDrawList,
};

use super::{PluginConfig, UiPluginHost};

#[cfg(target_os = "macos")]
pub(super) const EXT: &str = "dylib";
#[cfg(not(target_os = "macos"))]
pub(super) const EXT: &str = "so";

/// A private `0700` scratch directory under the temp dir, removed on drop.
pub(super) struct TestDir(pub(super) PathBuf);

impl TestDir {
    pub(super) fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "glyph-plugin-test-{}-{}-{tag}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    pub(super) fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn enabled(dir: &TestDir) -> PluginConfig {
    PluginConfig {
        enabled: true,
        allow_dir: Some(dir.0.clone()),
        initial_plugin: None,
    }
}

// ── Canned models ──────────────────────────────────────────────────────────

pub(super) fn title_model() -> TitleBarModel {
    TitleBarModel {
        window_id: 7,
        title: "build".into(),
        app_id: "term".into(),
        focused: true,
        tabs: vec![(7, "build".into(), true), (8, "test".into(), false)],
        status_badge: Some(("2".into(), [0.9, 0.4, 0.1, 1.0])),
        ..TitleBarModel::default()
    }
}

pub(super) fn minimap_model() -> MinimapModel {
    MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 1,
            name: "main".into(),
            active: true,
            view_offset: 0.0,
            view_width: 1600.0,
            view_height: 900.0,
            grid_row: 0,
            grid_col: 0,
            windows: vec![MinimapWindow {
                window_id: 7,
                rect: [0.0, 0.0, 800.0, 600.0],
                focused: true,
                urgent: false,
                floating: false,
            }],
        }],
        hovered_workspace: None,
    }
}

pub(super) fn palette_model() -> PaletteModel {
    PaletteModel {
        query: "re".into(),
        entries: vec![
            glyph_ui::PaletteEntry::Item {
                index: 0,
                label: "reload".into(),
                category: "Apps & Stage".into(),
                shortcut: "Reload".into(),
                glyph: String::new(),
            },
            glyph_ui::PaletteEntry::Item {
                index: 1,
                label: "reset".into(),
                category: "View & Workspaces".into(),
                shortcut: "Reset".into(),
                glyph: String::new(),
            },
        ],
        selected: 1,
        filtered_count: 2,
        total_count: 2,
        show_category_tags: true,
        ..PaletteModel::default()
    }
}

pub(super) fn perf_model() -> PerfHudModel {
    PerfHudModel {
        fps: 120.0,
        frame_max_ms: 9.5,
        wake_hz: 60.0,
        phase_ms: vec![("layout".into(), 0.4)],
        gpu_passes_ms: vec![("cells".into(), 0.7)],
        rss_mib: 210.0,
        window_count: 3,
        ..PerfHudModel::default()
    }
}

/// Build all four surfaces through `host` and compare each with the built-in builder.
pub(super) fn assert_all_four_match_builtin(host: &mut UiPluginHost) {
    let theme = ThemeTokens::default();
    assert_eq!(
        host.build_title_bar(&title_model(), 800.0, &theme),
        build_title_bar(&title_model(), 800.0, &theme)
    );
    assert_eq!(
        host.build_minimap(&minimap_model(), (240.0, 120.0), &theme),
        build_minimap(&minimap_model(), (240.0, 120.0), &theme)
    );
    assert_eq!(
        host.build_palette(&palette_model(), (600.0, 400.0), &theme),
        build_palette(&palette_model(), (600.0, 400.0), &theme)
    );
    assert_eq!(
        host.build_perf_hud(&perf_model(), (1600.0, 1000.0), &theme),
        build_perf_hud(&perf_model(), (1600.0, 1000.0), &theme)
    );
}

// ── In-process mock backends ──────────────────────────────────────────────

/// Decode with the owned wire types and run the built-in builder (what `glyph-ui-live` does).
fn faithful(op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
    let bad = |e: serde_json::Error| PluginCallError::new(2, e.to_string());
    let dl = match UiPluginOp::from_u32(op) {
        Some(UiPluginOp::TitleBar) => {
            let r: TitleBarInput = serde_json::from_slice(input).map_err(bad)?;
            build_title_bar(&r.model, r.width, &r.theme)
        }
        Some(UiPluginOp::Minimap) => {
            let r: MinimapInput = serde_json::from_slice(input).map_err(bad)?;
            build_minimap(&r.model, r.size, &r.theme)
        }
        Some(UiPluginOp::Palette) => {
            let r: PaletteInput = serde_json::from_slice(input).map_err(bad)?;
            build_palette(&r.model, r.size, &r.theme)
        }
        Some(UiPluginOp::PerfHud) => {
            let r: PerfHudInput = serde_json::from_slice(input).map_err(bad)?;
            build_perf_hud(&r.model, r.output_size, &r.theme)
        }
        None => return Err(PluginCallError::new(1, "bad op")),
    };
    Ok(serde_json::to_vec(&dl).unwrap())
}

#[derive(Clone, Copy)]
pub(super) enum Failure {
    Panic,
    NegativeGeometry,
    NanAsNull,
}

/// Faithful for the first `ok_calls` invocations, then fails as `failure`.
pub(super) struct Mock {
    name: &'static str,
    ok_calls: usize,
    failure: Failure,
    calls: AtomicUsize,
}

impl Mock {
    pub(super) fn new(name: &'static str, ok_calls: usize, failure: Failure) -> Arc<Self> {
        Arc::new(Self {
            name,
            ok_calls,
            failure,
            calls: AtomicUsize::new(0),
        })
    }

    pub(super) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ByteSlicePlugin for Mock {
    fn name(&self) -> &str {
        self.name
    }

    fn invoke(&self, op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n < self.ok_calls {
            return faithful(op, input);
        }
        match self.failure {
            Failure::Panic => Err(PluginCallError::new(RC_PANIC, "panic caught in mock")),
            Failure::NegativeGeometry => {
                let mut v: serde_json::Value =
                    serde_json::from_slice(&faithful(op, input)?).unwrap();
                v["rects"][0]["rect"][2] = serde_json::json!(-1.0);
                Ok(serde_json::to_vec(&v).unwrap())
            }
            Failure::NanAsNull => {
                let mut dl: UiDrawList = serde_json::from_slice(&faithful(op, input)?).unwrap();
                dl.rects[0].rect[0] = f32::NAN;
                // serde_json writes NaN as `null`, which no f32 decodes from.
                Ok(serde_json::to_vec(&dl).unwrap())
            }
        }
    }
}

// ── Adversarial cdylibs built with rustc ───────────────────────────────────

pub(super) struct CdylibSpec<'a> {
    pub(super) name: &'a str,
    pub(super) magic: u32,
    pub(super) abi_version: u32,
    pub(super) descriptor_size: u32,
    pub(super) abi_digest: AbiDigest,
    /// Op whose invocation panics (caught inside the plugin); 0 for none.
    pub(super) panic_op: u32,
    /// `UiDrawList` JSON returned for every other op.
    pub(super) output: &'a str,
}

/// Compile `spec` into `dir/lib<name>.<ext>` with the toolchain's `rustc`.
pub(super) fn build_cdylib(dir: &TestDir, spec: &CdylibSpec<'_>) -> PathBuf {
    assert!(
        !spec.output.contains("\"##"),
        "output would end the raw string"
    );
    let src = format!(
        r###"
use std::ffi::c_void;
#[repr(C)]
pub struct AbiDigest {{ lo: u64, hi: u64 }}
#[repr(C)]
pub struct PluginDescriptor {{
    magic: u32, abi_version: u32, kind: u32, descriptor_size: u32,
    abi_digest: AbiDigest, name_ptr: *const u8, name_len: usize,
}}
#[repr(transparent)]
struct SyncDesc(PluginDescriptor);
unsafe impl Sync for SyncDesc {{}}
type HostWriteFn = extern "C" fn(*mut c_void, *const u8, usize) -> i32;
static NAME: &[u8] = b"{name}";
static OUTPUT: &[u8] = br##"{output}"##;
static DESC: SyncDesc = SyncDesc(PluginDescriptor {{
    magic: {magic}, abi_version: {abi_version}, kind: 1, descriptor_size: {descriptor_size},
    abi_digest: AbiDigest {{ lo: {digest_lo}, hi: {digest_hi} }},
    name_ptr: NAME.as_ptr(), name_len: NAME.len(),
}});
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> *const PluginDescriptor {{
    &DESC.0 as *const PluginDescriptor
}}
#[no_mangle]
pub extern "C" fn glyph_plugin_invoke(
    op: u32, _in_ptr: *const u8, _in_len: usize,
    out_ctx: *mut c_void, out_cb: HostWriteFn, err_ctx: *mut c_void, err_cb: HostWriteFn,
) -> i32 {{
    let caught = std::panic::catch_unwind(|| {{
        if op == {panic_op} {{ panic!("adversarial plugin panic"); }}
    }});
    match caught {{
        Ok(()) => out_cb(out_ctx, OUTPUT.as_ptr(), OUTPUT.len()),
        Err(_) => {{
            let msg = b"adversarial panic caught";
            let _ = err_cb(err_ctx, msg.as_ptr(), msg.len());
            -2
        }}
    }}
}}
"###,
        name = spec.name,
        output = spec.output,
        magic = spec.magic,
        abi_version = spec.abi_version,
        descriptor_size = spec.descriptor_size,
        digest_lo = spec.abi_digest.lo,
        digest_hi = spec.abi_digest.hi,
        panic_op = spec.panic_op,
    );
    let src_path = dir.join(&format!("{}.rs", spec.name));
    fs::write(&src_path, src).unwrap();
    let out = dir.join(&format!("lib{}.{EXT}", spec.name));
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let status = std::process::Command::new(rustc)
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "cdylib",
            "-A",
            "warnings",
        ])
        .arg("--crate-name")
        .arg(spec.name)
        .arg("-o")
        .arg(&out)
        .arg(&src_path)
        .status()
        .expect("running rustc");
    assert!(status.success(), "rustc failed for {}", spec.name);
    out
}

/// A small valid draw list with one rect.
pub(super) fn good_output() -> String {
    let mut dl = UiDrawList::new(320.0, 24.0);
    dl.rects.push(glyph_ui::UiRect {
        rect: [0.0, 0.0, 320.0, 24.0],
        fill: [0.1, 0.1, 0.1, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    serde_json::to_string(&dl).unwrap()
}

pub(super) fn good_spec<'a>(name: &'a str, output: &'a str) -> CdylibSpec<'a> {
    CdylibSpec {
        name,
        magic: PLUGIN_ABI_MAGIC,
        abi_version: PLUGIN_ABI_VERSION,
        descriptor_size: PluginDescriptor::EXPECTED_SIZE,
        abi_digest: UI_CHROME_ABI_DIGEST,
        panic_op: 0,
        output,
    }
}

/// `dir` holding a loaded known-good adversarial baseline plugin, plus the host.
pub(super) fn host_with_baseline(tag: &str) -> (TestDir, UiPluginHost, UiDrawList) {
    let dir = TestDir::new(tag);
    let output = good_output();
    let good = build_cdylib(&dir, &good_spec("good_plugin", &output));
    let mut host = UiPluginHost::new(enabled(&dir));
    let outcome = host.load_from_path(Some(&good)).unwrap();
    assert_eq!(outcome.name, "good_plugin");
    assert_eq!(host.plugin_gen(), 1);
    (dir, host, serde_json::from_str(&output).unwrap())
}

pub(super) fn assert_baseline_kept(host: &UiPluginHost, err: &str, needle: &str) {
    assert!(err.contains(needle), "{err}");
    let st = host.status();
    assert!(st.loaded);
    assert_eq!(st.name.as_deref(), Some("good_plugin"));
    assert_eq!(st.gen, 1);
    assert_eq!(st.last_error.as_deref(), Some(err));
}

/// Resolve `<target>/<profile>` from a Cargo test executable path across both Cargo
/// Build Dir Layout v1 (`<target>/<profile>/deps/<bin>`) and Layout v2 (Cargo 1.100+,
/// `<target>/<profile>/build/<pkg>/<hash>/out/<bin>`).
fn cargo_profile_dir(exe: &Path) -> Option<PathBuf> {
    let parent = exe.parent()?;
    if parent.file_name().and_then(|s| s.to_str()) == Some("deps") {
        return parent.parent().map(Path::to_path_buf);
    }
    if parent.file_name().and_then(|s| s.to_str()) == Some("out") {
        let build_dir = parent.parent()?.parent()?.parent()?;
        if build_dir.file_name().and_then(|s| s.to_str()) == Some("build") {
            return build_dir.parent().map(Path::to_path_buf);
        }
    }
    Some(parent.to_path_buf())
}

/// Locate `libglyph_ui_live.{so,dylib}` next to the test binary, building it fresh when
/// missing or older than the plugin/UI/ABI sources so this e2e test never silently skips
/// or validates a stale artifact.
pub(super) fn ensure_fresh_glyph_ui_live() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let profile_dir = cargo_profile_dir(&exe).expect("target/<profile> dir");
    let built = profile_dir.join(format!("libglyph_ui_live.{EXT}"));
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let crate_roots = [
        workspace_root.join("crates/glyph-ui-live"),
        workspace_root.join("crates/glyph-ui"),
        workspace_root.join("crates/glyph-plugin-abi"),
    ];
    fn newest_source_mtime(dir: &Path) -> Option<std::time::SystemTime> {
        let mut newest: Option<std::time::SystemTime> = None;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(cur) = stack.pop() {
            let Ok(rd) = fs::read_dir(&cur) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    if path.file_name().and_then(|s| s.to_str()) != Some("target") {
                        stack.push(path);
                    }
                } else if path.extension().and_then(|s| s.to_str()) == Some("rs")
                    || path.file_name().and_then(|s| s.to_str()) == Some("Cargo.toml")
                {
                    if let Ok(m) = meta.modified() {
                        newest = Some(newest.map_or(m, |prev| prev.max(m)));
                    }
                }
            }
        }
        newest
    }
    let fresh = fs::metadata(&built)
        .and_then(|m| m.modified())
        .ok()
        .is_some_and(|so_mtime| {
            crate_roots
                .iter()
                .all(|root| newest_source_mtime(root).is_some_and(|src_m| so_mtime >= src_m))
        });
    if !fresh {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
        let mut cmd = std::process::Command::new(&cargo);
        cmd.current_dir(workspace_root)
            .args(["build", "-p", "glyph-ui-live"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd
            .output()
            .expect("failed running cargo build -p glyph-ui-live");
        assert!(
            out.status.success(),
            "cargo build -p glyph-ui-live failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        built.is_file(),
        "expected freshly built {} to exist",
        built.display()
    );
    built
}
