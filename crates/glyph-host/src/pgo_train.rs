//! Deterministic, headless CPU training workload for 2-stage LLVM PGO (`cargo glyph dist --pgo`).
//!
//! Exercises Stage's real hot CPU paths without a GPU, display server, socket, or `g3d-termd`:
//! 1. `glyph-layout`: `HyperLayout` + `fold::run_pipeline` over tracked fixture corpora and
//!    `walk_repo` over workspace crates.
//! 2. `glyph-vt`: plain text, SGR-heavy, and 120x40 fullscreen TUI redraw parsing + `Screen` fills.
//! 3. `glyph-ui`: zero-alloc `UiSlab` dirty-leaf / shift / full solves, `build_*_into` chrome
//!    emitters, markdown scanning, guide wrapping, and multiline editor edits.
//! 4. `glyph-host::fuzzy`: `FuzzyScratch` two-state Gotoh DP and extended `fzf` query sweeps.
//! 5. `glyph-wm`: multi-workspace omnidirectional navigation, tabs, floating visitors, z-stacks,
//!    and snapshot serde.
//! 6. `glyph-text::png_io`, `glyph-compose::StageCamera`, and `glyph-port` JSON codec roundtrips.
//!
//! Only called from the non-shipped `glyph-pgo-train` binary; ThinLTO strips it from `glyph3d-stage`.

use std::fmt::Write as _;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glam::Vec2;
use glyph_compose::camera::StageCamera;
use glyph_layout::hyper_oracle::{diff_corpus, load_corpus_with_tabs};
use glyph_layout::repo::walk_repo;
use glyph_port::{ControlCommand, ControlRequest, ControlResponse, DebugOverlayFlags};
use glyph_text::atlas::TrieTable;
use glyph_text::fold::{ClusterMode, TabWidth};
use glyph_text::png_io::{decode_png_rgba8, encode_png_rgba8};
use glyph_ui::{
    audit_draw_list, build_minimap_into, build_perf_hud_into, build_title_bar_into,
    layout_plain_text, scan_markdown_blocks, Align, AuditConfig, Edges, Flow, MinimapModel,
    MinimapWindow, MinimapWorkspace, MultilineTextInput, PerfHudModel, ThemeTokens, TitleBarModel,
    TitleBarZLayer, TitleBarZPopout, UiDrawList, UiSlab, Walk,
};
use glyph_vt::{Theme as VtTheme, Vt};
use glyph_wm::{
    CameraProjection, Direction, Side, SurfaceId, WindowSpec, WmAction, WmSnapshot, WmState,
};
use term_cells::Screen;

use crate::fuzzy::{CaseMode, FuzzyScratch, MatchMode, QueryMode};

/// Summary counts returned by [`run`] and [`run_synthetic_cpu_stages`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PgoTrainSummary {
    pub layout_records: usize,
    pub walk_files: usize,
    pub vt_bytes: usize,
    pub ui_frames: usize,
    pub fuzzy_hits: usize,
    pub wm_actions: usize,
    pub codec_bytes: usize,
}

/// Execute the full deterministic headless PGO training workload rooted at `repo`.
///
/// # Errors
/// Returns an error if the atlas cannot be loaded or any layout/codec check fails.
pub fn run(repo: &Path) -> Result<PgoTrainSummary, String> {
    let start = Instant::now();
    let mut summary = PgoTrainSummary::default();

    // 1. HyperLayout + fold::run_pipeline over tracked corpora (matches build.toml hyper-oracle).
    let atlas_dir = repo.join("assets/atlas");
    if !atlas_dir.is_dir() {
        return Err(format!(
            "atlas directory missing at {}",
            atlas_dir.display()
        ));
    }
    let trie = Arc::new(TrieTable::load(&atlas_dir));
    summary.layout_records = train_layout_corpora(repo, &trie)?;
    summary.walk_files = train_repo_walker(repo)?;

    // 2-6. Pure-CPU VT, UI slab/chrome, fuzzy matcher, WM state machine, camera & codecs.
    run_synthetic_cpu_stages(&mut summary, 1)?;

    println!(
        "pgo-train ok in {:.2}s (layout_records={}, walk_files={}, vt_bytes={}, ui_frames={}, fuzzy_hits={}, wm_actions={}, codec_bytes={})",
        start.elapsed().as_secs_f64(),
        summary.layout_records,
        summary.walk_files,
        summary.vt_bytes,
        summary.ui_frames,
        summary.fuzzy_hits,
        summary.wm_actions,
        summary.codec_bytes,
    );
    Ok(summary)
}

/// Execute the fixture-independent CPU training stages (VT, UI, fuzzy, WM, camera/PNG/port).
/// `scale_div` scales iteration counts down for fast unit tests (`1` for real PGO training).
pub fn run_synthetic_cpu_stages(
    summary: &mut PgoTrainSummary,
    scale_div: usize,
) -> Result<(), String> {
    let div = scale_div.max(1);
    summary.vt_bytes = train_vt(div);
    summary.ui_frames = train_ui(div);
    summary.fuzzy_hits = train_fuzzy(div);
    summary.wm_actions = train_wm(div)?;
    summary.codec_bytes = train_camera_and_codecs(div)?;
    Ok(())
}

fn train_layout_corpora(repo: &Path, trie: &Arc<TrieTable>) -> Result<usize, String> {
    let mut total_records = 0usize;

    let mut cluster_paths: Vec<PathBuf> = Vec::new();
    let pipe_dir = repo.join("engine/fixtures");
    if let Ok(entries) = std::fs::read_dir(&pipe_dir) {
        let mut pipes: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".pipe.bin"))
            })
            .collect();
        pipes.sort();
        cluster_paths.extend(pipes);
    }
    let native_fixtures = [
        "native/fixtures/cubecl-fork",
        "native/fixtures/g-cluster-repo",
        "native/fixtures/overflow-leads.txt",
        "native/fixtures/g-pick-repo",
        "native/fixtures/chunk-cut.txt",
        "native/fixtures/chunk-cut-paint.txt",
    ];
    for rel in native_fixtures {
        let p = repo.join(rel);
        if p.exists() {
            cluster_paths.push(p);
        }
    }
    if cluster_paths.is_empty() {
        return Err(format!("no layout corpora found under {}", repo.display()));
    }

    // Strict cluster pass (same corpora as build.toml hyper-oracle).
    for path in &cluster_paths {
        let corpus = load_corpus_with_tabs(path, ClusterMode::Cluster, TabWidth::default())?;
        let diff = diff_corpus(&corpus, trie)?;
        assert_clean_diff(&corpus.name, &diff)?;
        total_records += diff.records;
    }

    // Leader mode + tab-width 4 & 8 passes.
    for rel in [
        "native/fixtures/g-cluster-repo",
        "native/fixtures/g-pick-repo",
        "native/fixtures/tab-stops",
    ] {
        let p = repo.join(rel);
        if !p.exists() {
            continue;
        }
        let c4 = load_corpus_with_tabs(&p, ClusterMode::Cluster, TabWidth::new(4)?)?;
        let d4 = diff_corpus(&c4, trie)?;
        assert_clean_diff(&c4.name, &d4)?;
        total_records += d4.records;

        let c8 = load_corpus_with_tabs(&p, ClusterMode::Leader, TabWidth::new(8)?)?;
        let d8 = diff_corpus(&c8, trie)?;
        assert_clean_diff(&c8.name, &d8)?;
        total_records += d8.records;
    }

    Ok(total_records)
}

fn assert_clean_diff(
    name: &str,
    diff: &glyph_layout::hyper_oracle::CorpusDiff,
) -> Result<(), String> {
    if diff.record_bad != 0
        || diff.instance_bad != 0
        || diff.placement_bad != 0
        || diff.device_derived_bad != 0
        || diff.device_placement_bad != 0
        || diff.seam.is_err()
    {
        return Err(format!("hyper-oracle mismatch on {name}"));
    }
    Ok(())
}

fn train_repo_walker(repo: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for rel in ["crates/glyph-ui", "crates/glyph-layout", "crates/glyph-wm"] {
        let dir = repo.join(rel);
        if dir.is_dir() {
            for _ in 0..4 {
                let walked = walk_repo(&dir);
                total += walked.files.len();
                black_box(walked.files.len());
            }
        }
    }
    Ok(total)
}

fn train_vt(div: usize) -> usize {
    let cols = 120u16;
    let rows = 40u16;
    let mut plain = String::with_capacity(128 * 1024);
    for line_no in 0..1_200u32 {
        let _ = writeln!(
            plain,
            "{line_no:06}  crates/glyph-vt/src/lib.rs: resolved terminal row cells without allocation\r"
        );
    }
    let mut sgr = String::with_capacity(128 * 1024);
    for line_no in 0..600u32 {
        let r = ((line_no * 37) & 0xff) as u8;
        let g = ((line_no * 73) & 0xff) as u8;
        let b = ((line_no * 19) & 0xff) as u8;
        let pal = (16 + (line_no % 216)) as u8;
        let _ = write!(
            sgr,
            "\x1b[38;5;244m{line_no:05}\x1b[0m \x1b[1;34mfn\x1b[0m \
             \x1b[38;2;{r};{g};{b}mrender_row\x1b[0m(\x1b[3;33mscreen\x1b[0m: \
             \x1b[32m&mut Screen\x1b[0m) -> \x1b[4:3;58;5;{pal};38;5;{pal}mbool\x1b[0m \
             \x1b[7;36m OK \x1b[0m\r\n"
        );
    }
    let mut tui = String::with_capacity(128 * 1024);
    for frame in 0..12u32 {
        tui.push_str("\x1b[?2026h\x1b[H");
        for row in 1..=rows {
            let _ = write!(
                tui,
                "\x1b[{row};1H\x1b[38;5;244m{row:4} |\x1b[0m \
                 \x1b[1;35mpub fn\x1b[0m frame_{frame:02}_{row:02}(ctx: &Ctx) {{ ctx.draw(); }}\x1b[K"
            );
        }
        tui.push_str("\x1b[?2026l");
    }

    let theme = VtTheme::default();
    let mut vt = Vt::new(cols, rows, &theme);
    let mut screen = Screen::new(cols, rows);
    let rounds = (12 / div).max(1);
    let mut total = 0usize;
    for _ in 0..rounds {
        for payload in [plain.as_bytes(), sgr.as_bytes(), tui.as_bytes()] {
            for chunk in payload.chunks(4096) {
                vt.feed(black_box(chunk));
                total += chunk.len();
            }
            vt.fill(&mut screen);
            black_box(screen.row(0).len());
        }
    }
    total
}

fn train_ui(div: usize) -> usize {
    let theme = ThemeTokens::dark();
    let strict_cfg = AuditConfig::strict();
    let mut warnings = Vec::with_capacity(8);

    // 1. UiSlab incremental dirty-leaf + translation shift + full solves.
    let mut slab = UiSlab::with_capacity(64);
    let root = slab.spawn_node(
        "root",
        Walk::fixed(1280.0, 800.0),
        Flow::Row,
        Align::Stretch,
        Edges::all(8.0),
        8.0,
        (0.0, 0.0),
    );
    let left = slab.spawn_node(
        "left",
        Walk::fixed(260.0, 784.0),
        Flow::Column,
        Align::Start,
        Edges::xy(6.0, 4.0),
        4.0,
        (0.0, 0.0),
    );
    let right = slab.spawn_node(
        "right",
        Walk::fill(),
        Flow::Column,
        Align::Stretch,
        Edges::all(6.0),
        4.0,
        (0.0, 0.0),
    );
    slab.add_child(root, left);
    slab.add_child(root, right);
    let mut left_items = Vec::with_capacity(20);
    for i in 0..20usize {
        let n = slab.spawn_node(
            "row",
            Walk::fit(),
            Flow::Row,
            Align::Start,
            Edges::xy(2.0, 1.0),
            2.0,
            (120.0 + (i % 5) as f32 * 8.0, 20.0),
        );
        slab.add_child(left, n);
        left_items.push(n);
    }
    for _ in 0..16 {
        let n = slab.spawn("", Walk::fixed(400.0, 24.0));
        slab.add_child(right, n);
    }
    slab.solve_full(root, (1280.0, 800.0));

    // 2. Reusable chrome draw lists (`*_into`).
    let mut perf_model = PerfHudModel {
        fps: 120.0,
        frame_p50_ms: 4.10,
        frame_p95_ms: 6.00,
        frame_max_ms: 8.20,
        jank20: 1,
        wake_hz: 120.0,
        phase_ms: vec![
            ("layout".to_owned(), 0.35),
            ("compose".to_owned(), 1.05),
            ("present".to_owned(), 0.55),
        ],
        gpu_passes_ms: vec![("slug".to_owned(), 0.85), ("sdf".to_owned(), 0.25)],
        rss_mib: 124.0,
        vram_used_mib: Some(512.0),
        vram_budget_mib: Some(4096.0),
        window_count: 6,
        gpu_textures: 10,
        dmabuf_frames: 2400,
        shm_frames: 48,
        config_gen: 3,
        shader_gen: 2,
        notices: vec![("PGO training".to_owned(), [0.2, 0.85, 0.5, 1.0])],
    };
    let mut minimap_model = MinimapModel {
        workspaces: vec![
            MinimapWorkspace {
                workspace_id: 1,
                name: "main".to_owned(),
                active: true,
                view_offset: 0.0,
                view_width: 1280.0,
                view_height: 720.0,
                grid_row: 0,
                grid_col: 0,
                windows: vec![
                    MinimapWindow {
                        window_id: 1,
                        rect: [0.0, 0.0, 640.0, 720.0],
                        focused: true,
                        urgent: false,
                        floating: false,
                    },
                    MinimapWindow {
                        window_id: 2,
                        rect: [648.0, 0.0, 640.0, 720.0],
                        focused: false,
                        urgent: false,
                        floating: true,
                    },
                ],
            },
            MinimapWorkspace {
                workspace_id: 2,
                name: "review".to_owned(),
                active: false,
                view_offset: 120.0,
                view_width: 1280.0,
                view_height: 720.0,
                grid_row: 0,
                grid_col: 1,
                windows: vec![MinimapWindow {
                    window_id: 3,
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    focused: false,
                    urgent: true,
                    floating: false,
                }],
            },
        ],
        hovered_workspace: Some(2),
    };
    let mut title_model = TitleBarModel {
        window_id: 7,
        title: "stage-shell — cargo build --profile dist --pgo".to_owned(),
        app_id: "glyph.terminal".to_owned(),
        focused: true,
        urgent: false,
        tabs: vec![(7, "zsh".to_owned(), true), (8, "cargo".to_owned(), false)],
        status_badge: Some(("agent: RUN".to_owned(), [0.3, 0.85, 0.5, 1.0])),
        leading_inset: 0.0,
        floating: true,
        float_pinned: true,
        z_layers: vec![
            TitleBarZLayer {
                window_id: 7,
                label: "TERM".to_owned(),
                active: true,
                urgent: false,
            },
            TitleBarZLayer {
                window_id: 9,
                label: "CHAT".to_owned(),
                active: false,
                urgent: true,
            },
        ],
        z_chat_action: None,
        z_popout: TitleBarZPopout::PoppedOut {
            home_label: "main".to_owned(),
        },
    };
    let mut perf_dl = UiDrawList::new(0.0, 0.0);
    let mut mini_dl = UiDrawList::new(0.0, 0.0);
    let mut title_dl = UiDrawList::new(0.0, 0.0);

    let frames = (2_500 / div).max(4);
    for tick in 0..frames {
        let leaf = left_items[tick % left_items.len()];
        slab.set_intrinsic(leaf, 128.0 + (tick % 7) as f32 * 4.0, 20.0);
        black_box(slab.solve(root, (1280.0, 800.0)));
        if tick % 32 == 0 {
            black_box(slab.solve_full(root, (1280.0, 800.0)));
        }

        perf_model.fps = 119.0 + (tick % 5) as f64 * 0.25;
        perf_model.dmabuf_frames = 2400 + tick as u64;
        build_perf_hud_into(&perf_model, (1280.0, 800.0), &theme, &mut perf_dl);

        minimap_model.workspaces[0].view_offset = (tick % 32) as f32 * 8.0;
        build_minimap_into(&minimap_model, (320.0, 160.0), &theme, &mut mini_dl);

        title_model.focused = tick % 2 == 0;
        build_title_bar_into(&title_model, 720.0, &theme, &mut title_dl);

        if tick % 64 == 0 {
            warnings.clear();
            audit_draw_list(&perf_dl, &strict_cfg, &mut warnings);
            black_box(warnings.len());
        }
    }

    // 3. Markdown block scanning, plain-text wrapping, and multiline editor edits.
    let md_sample = "# Stage Overview\n\n- **Zero-alloc** `UiSlab` chrome\n- `cargo glyph dist --pgo` with ThinLTO\n\n```rust\nfn hot(x: u32) -> u32 { x.wrapping_mul(31) }\n```\n\n| Crate | Mode |\n|---|---|\n| glyph-ui | slab |\n| glyph-layout | hyper |\n";
    let md_iters = (400 / div).max(2);
    for _ in 0..md_iters {
        black_box(scan_markdown_blocks(md_sample).len());
        black_box(layout_plain_text(md_sample, 560.0, 14.0).len());
    }

    let mut editor = MultilineTextInput::new();
    let edit_iters = (120 / div).max(2);
    for i in 0..edit_iters {
        editor.insert_str("line alpha beta gamma delta ");
        if i % 3 == 0 {
            editor.insert_newline();
        }
        black_box(editor.wrap_lines(28).len());
        if editor.as_str().len() > 512 {
            editor.clear();
        }
    }

    frames
}

fn train_fuzzy(div: usize) -> usize {
    const PREFIXES: &[&str] = &[
        "Toggle", "Open", "Reset", "Split", "Focus", "Cycle", "Launch", "Save", "Inspect",
    ];
    const NOUNS: &[&str] = &[
        "Perf HUD",
        "Dock Sidebar",
        "Minimap Overlay",
        "3D Perspective",
        "Terminal Column",
        "Camera Framing",
        "Theme Accent",
        "Workspace Grid",
        "Café Palette",
        "NavigationMode",
    ];
    const CATS: &[&str] = &[
        "Fleet & Terminals",
        "Layout & 3D",
        "Colors & Theme",
        "Keybindings",
    ];

    let mut corpus = Vec::with_capacity(360);
    for i in 0..360usize {
        let p = PREFIXES[i % PREFIXES.len()];
        let n = NOUNS[(i / PREFIXES.len()) % NOUNS.len()];
        let c = CATS[(i / 7) % CATS.len()];
        corpus.push((
            format!("{p} {n} #{i:03}"),
            format!("stage.{}.{i:03}", n.to_ascii_lowercase().replace(' ', "_")),
            c,
            format!("Interactive action {i} exercising Gotoh DP and fzf scoring across fields"),
        ));
    }

    let queries = [
        ("toggle dock", QueryMode::Fuzzy, CaseMode::Insensitive),
        ("^open !hud", QueryMode::Fuzzy, CaseMode::Insensitive),
        (
            "'minimap | 'perspective !005$",
            QueryMode::Fuzzy,
            CaseMode::Insensitive,
        ),
        (
            "^open 'café' | ^reset !camera",
            QueryMode::Fuzzy,
            CaseMode::Insensitive,
        ),
        ("stage.camera", QueryMode::Fuzzy, CaseMode::Smart),
        ("navmode", QueryMode::Fuzzy, CaseMode::Insensitive),
        ("layout !colors", QueryMode::Fuzzy, CaseMode::Insensitive),
        ("perf hud", QueryMode::Exact, CaseMode::Smart),
    ];

    let mut scratch = FuzzyScratch::new();
    let mut positions = Vec::with_capacity(32);
    let rounds = (12 / div).max(1);
    let mut hits = 0usize;
    for _ in 0..rounds {
        for &(q, qm, cm) in &queries {
            scratch.prepare_query(q, qm, cm);
            for (label, key, cat, desc) in &corpus {
                let fields = [
                    (label.as_str(), 120, MatchMode::Fuzzy),
                    (key.as_str(), 80, MatchMode::Fuzzy),
                    (*cat, 40, MatchMode::CategoryPrefix),
                    (desc.as_str(), 10, MatchMode::Substring),
                ];
                if let Some(score) = scratch.score_prepared_fields(&fields) {
                    black_box(score);
                    hits += 1;
                }
                if let Some(score) =
                    scratch.match_indices_into("gotoh", desc, CaseMode::Insensitive, &mut positions)
                {
                    black_box((score, positions.len()));
                }
            }
        }
    }
    hits
}

fn train_wm(div: usize) -> Result<usize, String> {
    let mut wm = WmState::new();
    let (out_id, ws_id) = wm.add_output("pgo-1", (1600.0, 1000.0), 1.0);
    let mut first_win = None;
    for i in 0..8u64 {
        let mut spec = WindowSpec::new(SurfaceId(i + 1), format!("term-{i}"), "glyph.terminal");
        spec.workspace = Some(ws_id);
        let id = wm.open_window(spec);
        if first_win.is_none() {
            first_win = id;
        }
    }
    let pin_target = first_win.ok_or_else(|| "failed to open WM training window".to_owned())?;

    let script = [
        WmAction::FocusDir(Direction::Right),
        WmAction::FocusDir(Direction::Left),
        WmAction::ConsumeOrExpel(Side::Right),
        WmAction::ToggleTabbed,
        WmAction::FocusDir(Direction::Down),
        WmAction::FocusDir(Direction::Up),
        WmAction::ToggleFloating,
        WmAction::ToggleFloatPin(pin_target),
        WmAction::MoveDir(Direction::Right),
        WmAction::MoveDir(Direction::Down),
        WmAction::FocusDir(Direction::Up),
        WmAction::ToggleFloating,
        WmAction::ToggleOverview,
        WmAction::ToggleOverview,
        WmAction::ToggleProjection,
        WmAction::ToggleProjection,
    ];

    let rounds = (40 / div).max(2);
    let mut actions = 0usize;
    for _ in 0..rounds {
        for action in &script {
            wm.dispatch(action.clone());
            black_box(wm.tick_output(out_id, 1.0 / 60.0));
            let _ = wm.drain_effects();
            black_box(wm.windows.len());
            actions += 1;
        }
    }

    let snap = wm.snapshot();
    let json = serde_json::to_string(&snap).map_err(|e| format!("wm snapshot encode: {e}"))?;
    let back: WmSnapshot =
        serde_json::from_str(&json).map_err(|e| format!("wm snapshot decode: {e}"))?;
    black_box(back.workspaces.len());
    Ok(actions)
}

fn train_camera_and_codecs(div: usize) -> Result<usize, String> {
    let mut total_bytes = 0usize;

    // StageCamera ortho + perspective matrices and screen-to-ray projection.
    let mut cam = StageCamera::default();
    let cam_iters = (4_000 / div).max(8);
    for i in 0..cam_iters {
        cam.projection = if i % 2 == 0 {
            CameraProjection::Ortho
        } else {
            CameraProjection::Perspective
        };
        cam.yaw = (i % 64) as f32 * 0.01;
        cam.target.x = 640.0 + (i % 32) as f32 * 4.0;
        let vp = cam.view_proj((1600.0, 1000.0));
        let ray = cam.screen_ray(Vec2::new(800.0, 500.0), (1600.0, 1000.0));
        black_box((vp, ray));
    }

    // PNG encode/decode roundtrip (128x128 synthetic gradient RGBA8).
    let (w, h) = (128u32, 128u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            rgba[off] = (x.wrapping_mul(2)) as u8;
            rgba[off + 1] = (y.wrapping_mul(2)) as u8;
            rgba[off + 2] = ((x ^ y) & 0xff) as u8;
            rgba[off + 3] = 255;
        }
    }
    let png_iters = (24 / div).max(1);
    for _ in 0..png_iters {
        let encoded = encode_png_rgba8(w, h, &rgba)?;
        let decoded = decode_png_rgba8(&encoded)?;
        total_bytes += encoded.len() + decoded.as_raw().len();
    }

    // ControlPort JSON request/reply codecs.
    let reqs = [
        ControlRequest {
            id: 1,
            command: ControlCommand::Ping,
        },
        ControlRequest {
            id: 2,
            command: ControlCommand::Inspect,
        },
        ControlRequest {
            id: 3,
            command: ControlCommand::SetDebugOverlay {
                flags: DebugOverlayFlags {
                    gpu_timestamps: true,
                    perf_hud: true,
                    ..DebugOverlayFlags::default()
                },
            },
        },
        ControlRequest {
            id: 4,
            command: ControlCommand::DumpScene { output_id: None },
        },
    ];
    let reply = ControlResponse::ok(1, serde_json::json!({"ok": true, "frames": 120}));
    let codec_iters = (600 / div).max(4);
    for _ in 0..codec_iters {
        for req in &reqs {
            let line = serde_json::to_string(req).map_err(|e| format!("req encode: {e}"))?;
            let back: ControlRequest =
                serde_json::from_str(&line).map_err(|e| format!("req decode: {e}"))?;
            black_box(back.id);
            total_bytes += line.len();
        }
        let rline = serde_json::to_string(&reply).map_err(|e| format!("reply encode: {e}"))?;
        let rback: ControlResponse =
            serde_json::from_str(&rline).map_err(|e| format!("reply decode: {e}"))?;
        black_box(rback.id);
        total_bytes += rline.len();
    }

    Ok(total_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgo_train_synthetic_cpu_stages_succeed() {
        let mut summary = PgoTrainSummary::default();
        run_synthetic_cpu_stages(&mut summary, 64).expect("synthetic CPU stages succeed");
        assert!(summary.vt_bytes > 0);
        assert!(summary.ui_frames > 0);
        assert!(summary.fuzzy_hits > 0);
        assert!(summary.wm_actions > 0);
        assert!(summary.codec_bytes > 0);
    }
}
