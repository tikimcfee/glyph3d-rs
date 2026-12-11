//! Deterministic offscreen golden scenes for the terminal wall (`--wall-golden <SCENE>`).
//!
//! Unlike `--wall-test-pattern` and `--wall-chrome-pattern` (which construct standalone
//! `TerminalDraw` structs), these scenes drive a real [`wall_core::wall::Wall`] through
//! real `wall.*` / `terminal.*` verbs, settle `ResizeTerminal` effects against fixed
//! `native/fixtures/wall-replay/*.vt` streams fed through [`glyph_vt::Vt`], build chrome
//! through [`super::describe::describe_frame_chrome_with_options`], and render offscreen
//! via [`super::renderer::render_wall_to_png`]. No daemon, window, or wall-clock timer is
//! involved, so repeated renders on the same GPU are byte-identical.

#[cfg(feature = "wgpu")]
use std::collections::{HashMap, HashSet};
#[cfg(any(feature = "wgpu", test))]
use std::path::{Path, PathBuf};

#[cfg(feature = "wgpu")]
use glam::Vec2;
#[cfg(feature = "wgpu")]
use term_cells::Screen;
#[cfg(any(feature = "wgpu", test))]
use wall_core::input::Platform;
#[cfg(any(feature = "wgpu", test))]
use wall_core::layout::Size;
#[cfg(any(feature = "wgpu", test))]
use wall_core::model::{CellGeometry, WallEffect};
#[cfg(any(feature = "wgpu", test))]
use wall_core::wall::{CharWidths, TerminalAppeared, Wall, WallOptions};

#[cfg(feature = "wgpu")]
use glyph_gpu::gpu::GpuContext;

#[cfg(feature = "wgpu")]
use super::camera::WallCamera;
#[cfg(feature = "wgpu")]
use super::cell::{CellLinkHover, CellSelection};
#[cfg(feature = "wgpu")]
#[cfg(feature = "wgpu")]
use super::describe::{describe_frame_chrome_with_options, TerminalScrollback};
#[cfg(feature = "wgpu")]
use super::labels::Label;
#[cfg(feature = "wgpu")]
use super::renderer::{render_wall_to_png, TerminalDraw, WallFrame, WallRenderer};
#[cfg(any(feature = "wgpu", test))]
use super::replay::replay_screen;
#[cfg(feature = "wgpu")]
use super::shapes::Shape;
#[cfg(feature = "wgpu")]
use super::style::WallStyle;

/// Cell height in world units, matching `crates/wall-app/src/app/mod.rs` (`WORLD_CELL_HEIGHT`).
#[cfg(feature = "wgpu")]
const WORLD_CELL_HEIGHT: f32 = 2.4;

/// Named deterministic wall golden scenes accepted by `--wall-golden <SCENE>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WallGoldenScene {
    /// A 3-terminal stacked column with named terminals and SGR/syntax
    /// content (the scene's name is from before columns, 2026-12-11).
    Split,
    /// A 4-terminal tabs column: one terminal shown, a tab per member in its
    /// header (named `tile` from before columns, 2026-12-11).
    Tile,
    /// Single terminal elevated into fullscreen over a canvas backdrop.
    Fullscreen,
    /// Mixed canvas: two stacked columns and one standalone terminal.
    Mixed,
    /// Medium/overview-zoom mixed canvas where map-label pills activate alongside group headers.
    Labels,
    /// Graph edges (edges v2): links between two groups bundled into one trunk,
    /// a loose terminal's link into a group, a link inside a group, a faint
    /// message history line and a message caught half way in flight.
    Edges,
    /// Clips (`wall.clip.*`): three crossing wires gathered by two clips into
    /// a ribbon with tie marks along it, and a pinned clip holding nothing.
    Clips,
    /// Team chips (hub-t9): an agent team's header showing its members'
    /// open tasks, a chip per state, one blocked on a decision, one hovered.
    Chips,
}

impl WallGoldenScene {
    /// Parse a CLI scene name (`split`, `tile`, `fullscreen`, `mixed`, `labels`, `edges`, `clips`, `chips`).
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "split" => Ok(Self::Split),
            "tile" => Ok(Self::Tile),
            "fullscreen" => Ok(Self::Fullscreen),
            "mixed" => Ok(Self::Mixed),
            "labels" => Ok(Self::Labels),
            "edges" => Ok(Self::Edges),
            "clips" => Ok(Self::Clips),
            "chips" => Ok(Self::Chips),
            other => Err(format!(
                "unknown --wall-golden scene '{other}' (expected one of: split, tile, fullscreen, mixed, labels, edges, clips, chips)"
            )),
        }
    }

    /// Canonical CLI name of this scene.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Split => "split",
            Self::Tile => "tile",
            Self::Fullscreen => "fullscreen",
            Self::Mixed => "mixed",
            Self::Labels => "labels",
            Self::Edges => "edges",
            Self::Clips => "clips",
            Self::Chips => "chips",
        }
    }
}

/// Text inset in world units matching `wall::app::panel_pad`.
#[cfg(feature = "wgpu")]
fn panel_pad(inset_px: f64) -> f32 {
    (inset_px.max(0.0) * f64::from(WORLD_CELL_HEIGHT) / wall_core::config::FONT_SIZE_DEFAULT) as f32
}

/// Resolve a fixture under `native/fixtures/wall-replay/` whether invoked from `native/`
/// (as `glyph`'s `pixel-ab` gate does) or from the repository root.
#[cfg(any(feature = "wgpu", test))]
fn resolve_replay_fixture(filename: &str) -> PathBuf {
    let rel_native = Path::new("fixtures/wall-replay").join(filename);
    if rel_native.is_file() {
        return rel_native;
    }
    let rel_root = Path::new("native/fixtures/wall-replay").join(filename);
    if rel_root.is_file() {
        return rel_root;
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../native/fixtures/wall-replay")
        .join(filename)
}

#[cfg(any(feature = "wgpu", test))]
struct TermFixture {
    id: &'static str,
    name: &'static str,
    bytes: Vec<u8>,
    cols: u16,
    rows: u16,
    #[cfg(feature = "wgpu")]
    screen: Screen,
}

#[cfg(any(feature = "wgpu", test))]
impl TermFixture {
    fn load(
        id: &'static str,
        name: &'static str,
        fixture_file: &str,
        cols: u16,
        rows: u16,
    ) -> Self {
        let path = resolve_replay_fixture(fixture_file);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| {
            panic!("--wall-golden fixture '{}' unreadable: {e}", path.display());
        });
        let screen = replay_screen(&bytes, cols, rows);
        #[cfg(not(feature = "wgpu"))]
        let _ = screen;
        Self {
            id,
            name,
            bytes,
            cols,
            rows,
            #[cfg(feature = "wgpu")]
            screen,
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let screen = replay_screen(&self.bytes, cols, rows);
        #[cfg(feature = "wgpu")]
        {
            self.screen = screen;
        }
        #[cfg(not(feature = "wgpu"))]
        let _ = screen;
    }
}

/// Drain every `ResizeTerminal` effect queued on `wall`, re-render each resized fixture
/// through `Vt` at the requested `(cols, rows)`, and feed `wall.terminal_resized` back
/// synchronously until the layout settles.
#[cfg(any(feature = "wgpu", test))]
fn settle_resizes(wall: &mut Wall, fixtures: &mut [TermFixture]) {
    for _ in 0..8 {
        let resizes: Vec<(String, u32, u32)> = wall
            .drain_effects()
            .into_iter()
            .filter_map(|e| match e {
                WallEffect::ResizeTerminal { id, cols, rows, .. } => Some((id, cols, rows)),
                _ => None,
            })
            .collect();
        if resizes.is_empty() {
            break;
        }
        for (id, cols, rows) in resizes {
            let c = u16::try_from(cols.clamp(2, u32::from(u16::MAX))).unwrap_or(80);
            let r = u16::try_from(rows.clamp(2, u32::from(u16::MAX))).unwrap_or(24);
            if let Some(f) = fixtures.iter_mut().find(|f| f.id == id) {
                f.resize(c, r);
            }
            wall.terminal_resized(&id, u32::from(c), u32::from(r));
        }
    }
    let _ = wall.drain_effects();
}

/// Advance camera easing deterministically until settled (no mid-ease capture drift).
#[cfg(any(feature = "wgpu", test))]
fn settle_camera(wall: &mut Wall) {
    let mut now_ms = 0.0;
    for _ in 0..64 {
        now_ms += 250.0;
        if !wall.tick(0.25, now_ms) {
            break;
        }
    }
}

#[cfg(any(feature = "wgpu", test))]
fn run_ok(wall: &mut Wall, cmd: &str) {
    let reply = wall.run(cmd);
    assert!(
        !reply.is_err(),
        "--wall-golden verb '{cmd}' failed: {}",
        reply.text
    );
}

/// Bounding box of all terminals currently in `gid`, in world coordinates.
#[cfg(any(feature = "wgpu", test))]
fn group_union_rect(wall: &Wall, gid: &str) -> Option<wall_core::geom::Rect> {
    let g = wall.groups().group(gid)?;
    let rects: Vec<wall_core::geom::Rect> = g
        .members
        .iter()
        .filter_map(|id| wall.model().terminal_rect(id))
        .collect();
    wall_core::layout::union_rect(&rects)
}

/// Build the `Wall` and deterministic terminal screens for `scene`.
#[cfg(any(feature = "wgpu", test))]
fn build_scene(
    scene: WallGoldenScene,
    geometry: CellGeometry,
    char_widths: CharWidths,
    viewport: (u32, u32),
) -> (Wall, Vec<TermFixture>) {
    let opts = WallOptions {
        geometry,
        char_widths,
        // Pin platform so golden state is identical across macOS and Linux.
        platform: Platform::Mac,
        viewport: Size::new(f64::from(viewport.0), f64::from(viewport.1)),
        scale_factor: 1.0,
        namespace: format!("golden-{}", scene.as_str()),
        ..WallOptions::default()
    };
    let mut wall = Wall::in_memory(opts);
    wall.set_connected(true);
    // These scenes hold the canvas's drawing (columns, labels, edges, clips,
    // chips) at the spots each scene gives; none is about rows, so the rows
    // (`strips`, on by default) do not lay them out.
    run_ok(&mut wall, "wall.config strips false");

    let mut fixtures: Vec<TermFixture> = match scene {
        WallGoldenScene::Split => vec![
            TermFixture::load("t1", "diff", "git-diff.vt", 80, 24),
            TermFixture::load("t2", "rust", "vim-rust.vt", 80, 24),
            TermFixture::load("t3", "shell", "zsh-prompt.vt", 80, 24),
        ],
        WallGoldenScene::Tile => vec![
            TermFixture::load("t1", "files", "ls-color.vt", 80, 24),
            TermFixture::load("t2", "graph", "git-log-graph.vt", 80, 24),
            TermFixture::load("t3", "editor", "vim-screen.vt", 80, 24),
            TermFixture::load("t4", "prompt", "zsh-prompt.vt", 80, 24),
        ],
        WallGoldenScene::Fullscreen => vec![
            TermFixture::load("t1", "agent", "claude-tui.vt", 80, 24),
            TermFixture::load("t2", "shell", "zsh-prompt.vt", 80, 24),
        ],
        WallGoldenScene::Mixed => vec![
            TermFixture::load("t1", "files", "ls-color.vt", 52, 16),
            TermFixture::load("t2", "graph", "git-log-graph.vt", 52, 16),
            TermFixture::load("t3", "diff", "git-diff.vt", 52, 16),
            TermFixture::load("t4", "rust", "vim-rust.vt", 52, 16),
            TermFixture::load("t5", "prompt", "zsh-prompt.vt", 56, 22),
        ],
        WallGoldenScene::Edges => vec![
            TermFixture::load("t1", "files", "ls-color.vt", 44, 12),
            TermFixture::load("t2", "graph", "git-log-graph.vt", 44, 12),
            TermFixture::load("t3", "diff", "git-diff.vt", 44, 12),
            TermFixture::load("t4", "rust", "vim-rust.vt", 44, 12),
            TermFixture::load("t5", "prompt", "zsh-prompt.vt", 44, 12),
            TermFixture::load("t6", "shell", "zsh-prompt.vt", 44, 12),
        ],
        WallGoldenScene::Chips => vec![
            TermFixture::load("gx-lead", "lead", "zsh-prompt.vt", 60, 14),
            TermFixture::load("gx-ui", "ui", "vim-rust.vt", 60, 14),
            TermFixture::load("gx-db", "db", "git-diff.vt", 60, 14),
        ],
        WallGoldenScene::Clips => vec![
            TermFixture::load("t1", "files", "ls-color.vt", 40, 10),
            TermFixture::load("t2", "graph", "git-log-graph.vt", 40, 10),
            TermFixture::load("t3", "diff", "git-diff.vt", 40, 10),
            TermFixture::load("t4", "rust", "vim-rust.vt", 40, 10),
            TermFixture::load("t5", "prompt", "zsh-prompt.vt", 40, 10),
            TermFixture::load("t6", "shell", "zsh-prompt.vt", 40, 10),
        ],
        WallGoldenScene::Labels => vec![
            TermFixture::load("t1", "files", "ls-color.vt", 50, 16),
            TermFixture::load("t2", "graph", "git-log-graph.vt", 50, 16),
            TermFixture::load("t3", "diff", "git-diff.vt", 50, 16),
            TermFixture::load("t4", "rust", "vim-rust.vt", 50, 16),
            TermFixture::load("t5", "prompt", "zsh-prompt.vt", 50, 16),
        ],
    };

    for f in &fixtures {
        let info = TerminalAppeared::adopted(f.id, u32::from(f.cols), u32::from(f.rows))
            .with_title(f.name);
        wall.terminal_appeared(info);
        run_ok(&mut wall, &format!("wall.rename {} {}", f.id, f.name));
    }
    settle_resizes(&mut wall, &mut fixtures);

    match scene {
        WallGoldenScene::Split => {
            run_ok(&mut wall, "wall.group t1 t2 t3");
            run_ok(&mut wall, "wall.group.rename g-1 workspace");
            settle_resizes(&mut wall, &mut fixtures);
            run_ok(&mut wall, "wall.focus t2");
            run_ok(&mut wall, "wall.fit");
        }
        WallGoldenScene::Tile => {
            run_ok(&mut wall, "wall.group t1 t2 t3 t4");
            run_ok(&mut wall, "wall.group.rename g-1 build-grid");
            // A tabs column (2026-12-11): t2 shown, a tab for each member.
            run_ok(&mut wall, "wall.group.layout g-1 tabs");
            settle_resizes(&mut wall, &mut fixtures);
            run_ok(&mut wall, "wall.focus t2");
            run_ok(&mut wall, "wall.fit");
        }
        WallGoldenScene::Fullscreen => {
            run_ok(&mut wall, "terminal.move t2 140 0");
            run_ok(&mut wall, "wall.fullscreen on t1");
            // Step fullscreen text size down three times so the 1600x1000 viewport fits >= 80 cols
            // cleanly without wrapping claude-tui.vt's 80-col horizontal rules.
            run_ok(&mut wall, "wall.fullscreen.text smaller");
            run_ok(&mut wall, "wall.fullscreen.text smaller");
            run_ok(&mut wall, "wall.fullscreen.text smaller");
            settle_resizes(&mut wall, &mut fixtures);
        }
        WallGoldenScene::Mixed => {
            // Top-left: a 2-terminal column.
            run_ok(&mut wall, "wall.group t1 t2");
            run_ok(&mut wall, "wall.group.rename g-1 logs");
            // Bottom-left: a second column directly below g-1.
            run_ok(&mut wall, "wall.group t3 t4");
            run_ok(&mut wall, "wall.group.rename g-2 code");
            settle_resizes(&mut wall, &mut fixtures);

            let g1_bounds = group_union_rect(&wall, "g-1");
            let g2_bounds = group_union_rect(&wall, "g-2");
            if let (Some(b1), Some(b2)) = (g1_bounds, g2_bounds) {
                let dx = b1.min_x - b2.min_x;
                let dy = (b1.min_y - 14.0) - b2.max_y;
                run_ok(&mut wall, &format!("wall.group.move g-2 {dx:.3} {dy:.3}"));
            }
            // Right column: standalone focused terminal centered beside the two groups.
            if let (Some(b1), Some(b2)) = (
                group_union_rect(&wall, "g-1"),
                group_union_rect(&wall, "g-2"),
            ) {
                let tx = b1.max_x.max(b2.max_x) + 12.0;
                let ty = b1.max_y - 10.0;
                run_ok(&mut wall, &format!("terminal.move t5 {tx:.3} {ty:.3}"));
            }
            settle_resizes(&mut wall, &mut fixtures);
            run_ok(&mut wall, "wall.focus t5");
            run_ok(&mut wall, "wall.fit");
        }
        WallGoldenScene::Edges => {
            // Two one-column groups side by side, a loose terminal below between them.
            run_ok(&mut wall, "wall.group t1 t2 t3");
            run_ok(&mut wall, "wall.group.rename g-1 left");
            run_ok(&mut wall, "wall.group t4 t5");
            run_ok(&mut wall, "wall.group.rename g-2 right");
            settle_resizes(&mut wall, &mut fixtures);
            if let (Some(b1), Some(b2)) = (
                group_union_rect(&wall, "g-1"),
                group_union_rect(&wall, "g-2"),
            ) {
                let dx = (b1.max_x + 70.0) - b2.min_x;
                let dy = b1.max_y - b2.max_y;
                run_ok(&mut wall, &format!("wall.group.move g-2 {dx:.3} {dy:.3}"));
            }
            if let (Some(b1), Some(b2)) = (
                group_union_rect(&wall, "g-1"),
                group_union_rect(&wall, "g-2"),
            ) {
                let tx = (b1.max_x + b2.min_x) * 0.5 - 13.0;
                let ty = b1.min_y - 12.0;
                run_ok(&mut wall, &format!("terminal.move t6 {tx:.3} {ty:.3}"));
            }
            settle_resizes(&mut wall, &mut fixtures);
            for link in ["t1 t4", "t2 t5", "t3 t4", "t6 t2", "t4 t5"] {
                run_ok(&mut wall, &format!("wall.graph.link {link}"));
            }
            run_ok(&mut wall, "wall.config messageHistory true");
            run_ok(&mut wall, "wall.focus t6");
            run_ok(&mut wall, "wall.fit");
        }
        WallGoldenScene::Chips => {
            use wall_core::bus::{AgentRecord, AgentsSnapshot};
            use wall_core::fleet::{FleetTask, FleetWork};
            let agent = |name: &str, parent: &str| AgentRecord {
                name: name.to_owned(),
                host: Some("golden".to_owned()),
                parent: parent.to_owned(),
                live: true,
                status: Some("idle".to_owned()),
                ..AgentRecord::default()
            };
            let task = |id: &str, title: &str, state: &str, owner: &str, blocked: bool| FleetTask {
                id: id.to_owned(),
                title: title.to_owned(),
                state: state.to_owned(),
                owner: format!("{owner}@golden"),
                blocked_by_decision: blocked,
                ..FleetTask::default()
            };
            wall.set_bus_snapshot(
                Some(AgentsSnapshot {
                    gen: 1,
                    host: Some("golden".to_owned()),
                    agents: vec![agent("lead", ""), agent("ui", "lead"), agent("db", "lead")],
                    work: FleetWork {
                        tasks_host: "golden".to_owned(),
                        tasks: vec![
                            task("t-1", "plan the release", "in_progress", "lead", false),
                            task("t-2", "pick a theme", "blocked", "lead", true),
                            task("t-3", "menu fix", "review", "ui", false),
                            task("t-4", "panel tests", "open", "ui", false),
                            task("t-5", "migrate the schema", "green", "db", false),
                        ],
                        known: true,
                        ..FleetWork::default()
                    },
                    ..AgentsSnapshot::default()
                }),
                "",
            );
            run_ok(&mut wall, "wall.agents.teams on");
            settle_resizes(&mut wall, &mut fixtures);
            run_ok(&mut wall, "wall.focus gx-lead");
            run_ok(&mut wall, "wall.fit");
        }
        WallGoldenScene::Clips => {
            // Three on the left, three on the right, each wire crossing the others.
            let first = wall.model().terminal_rect("t1").expect("placed");
            let (w, h) = (first.width(), first.height() + 4.0);
            for (i, id) in ["t1", "t2", "t3"].into_iter().enumerate() {
                run_ok(
                    &mut wall,
                    &format!("terminal.move {id} 0 {}", -h * i as f64),
                );
            }
            for (i, id) in ["t4", "t5", "t6"].into_iter().enumerate() {
                run_ok(
                    &mut wall,
                    &format!("terminal.move {id} {} {}", w * 1.6, -h * i as f64),
                );
            }
            settle_resizes(&mut wall, &mut fixtures);
            for link in ["t1 t6", "t2 t5", "t3 t4"] {
                run_ok(&mut wall, &format!("wall.graph.link {link}"));
            }
            let rect = |wall: &Wall, id: &str| wall.model().terminal_rect(id).expect("placed");
            let (l, r) = (rect(&wall, "t2"), rect(&wall, "t5"));
            let low = rect(&wall, "t3").centre().y;
            let mid_x = (l.max_x + r.min_x) * 0.5;
            let gap = r.min_x - l.max_x;
            let y = l.centre().y;
            let wires = "t1 t6 t2 t5 t3 t4";
            run_ok(
                &mut wall,
                &format!("wall.clip.add {} {y} 0 {wires}", mid_x - gap * 0.3),
            );
            run_ok(
                &mut wall,
                &format!("wall.clip.add {} {y} 0 {wires}", mid_x + gap * 0.3),
            );
            // A pinned clip holding nothing, between the lower windows: ghosted.
            run_ok(&mut wall, &format!("wall.clip.add {mid_x} {low} 90"));
            run_ok(&mut wall, "wall.clip.pin c-3 on");
            run_ok(&mut wall, "wall.config clipTieEvery 50");
            run_ok(&mut wall, "wall.focus t2");
            run_ok(&mut wall, "wall.fit");
        }
        WallGoldenScene::Labels => {
            // Exact zoomed-out mixed composition that previously caused map-label
            // pills (`files`, `diff`, `rust`) to overlap the `logs` / `code` group
            // headers: column `logs` on the left, column
            // `code` on the right, standalone `prompt` below `code`, zoomed to
            // medium overview so every terminal activates its map label.
            run_ok(&mut wall, "wall.group t1 t2");
            run_ok(&mut wall, "wall.group.rename g-1 logs");

            run_ok(&mut wall, "wall.group t3 t4");
            run_ok(&mut wall, "wall.group.rename g-2 code");
            settle_resizes(&mut wall, &mut fixtures);

            if let (Some(b1), Some(b2)) = (
                group_union_rect(&wall, "g-1"),
                group_union_rect(&wall, "g-2"),
            ) {
                let dx = (b1.max_x + 12.0) - b2.min_x;
                let dy = b1.max_y - b2.max_y;
                run_ok(&mut wall, &format!("wall.group.move g-2 {dx:.3} {dy:.3}"));
            }
            if let Some(b2) = group_union_rect(&wall, "g-2") {
                // Place standalone `prompt` cleanly below `code` (no overlap with `code`'s
                // backdrop frame, close enough that `diff` exercises lifted `Above2` with a
                // leader line cleanly above `code`'s header bar).
                let tx = b2.min_x;
                let ty = b2.min_y - 10.0;
                run_ok(&mut wall, &format!("terminal.move t5 {tx:.3} {ty:.3}"));
            }
            settle_resizes(&mut wall, &mut fixtures);
            run_ok(&mut wall, "wall.focus t3");
            run_ok(&mut wall, "wall.fit");
        }
    }

    settle_camera(&mut wall);
    // Refit once more after any resize/move settlement (except fullscreen, whose camera
    // is owned by WallFullscreen::refit).
    if scene != WallGoldenScene::Fullscreen {
        run_ok(&mut wall, "wall.fit");
        settle_camera(&mut wall);
    }
    if scene == WallGoldenScene::Edges {
        // A message long arrived (its faint history line stays), then one caught
        // half way: the clock is the wall's own, so the frame is the same each run.
        let t0 = 100_000.0;
        wall.set_now_ms(t0);
        run_ok(&mut wall, "wall.graph.message t3 t5 build is green");
        wall.set_now_ms(t0 + 10_000.0);
        run_ok(&mut wall, "wall.graph.message t1 t5 review the menu fix");
        wall.set_now_ms(t0 + 10_000.0 + wall_core::graph::TRAVEL_MS * 0.5);
    }
    if scene == WallGoldenScene::Chips {
        // A team's column is a stack as tall as the view once fitted, so the header sits
        // at the frame's top edge: lower the view 40 px (the zoom kept, so every chip
        // stays readable) and the hovered chip's title shows above the header.
        let seen = wall.camera().visible_rect();
        let lift = 40.0 / wall.camera().zoom();
        let (cx, cy) = (
            (seen.min_x + seen.max_x) * 0.5,
            (seen.min_y + seen.max_y) * 0.5 + lift,
        );
        run_ok(&mut wall, &format!("wall.pan {cx:.3} {cy:.3}"));
        settle_camera(&mut wall);
        // The pointer over the review chip: its full title shows above it.
        let frame = wall.frame();
        let chip = frame
            .groups
            .iter()
            .flat_map(|g| g.chips.iter())
            .find(|c| c.task_id.as_deref() == Some("t-3"))
            .map(|c| c.rect);
        if let Some(r) = chip {
            let at = wall.camera().to_screen(r.centre());
            wall.pointer_move(
                &wall_core::pointer::PointerEvent {
                    x: at.x,
                    y: at.y,
                    button: None,
                    buttons: wall_core::pointer::Buttons::NONE,
                    mods: wall_core::input::Mods::default(),
                    pointer_id: 1,
                    time_ms: 0.0,
                },
                &wall_core::wall::NoScreens,
            );
        }
    }
    if scene == WallGoldenScene::Labels {
        // Zoom to medium overview where every 50-col terminal is ~130 px wide
        // (< MAP_LABEL_ON_PX = 140 px) so all 5 map labels activate while group
        // header titles (`logs`, `code`) remain legible and `group_pad*zoom + header_h`
        // exceeds standard Above2 (exercising lifted Above2 clearance).
        let (vw, vh) = wall.camera().view();
        let cur = wall.camera().zoom();
        let target_zoom = cur.min(2.15);
        if target_zoom < cur {
            wall.pinch(vw * 0.5, vh * 0.5, target_zoom / cur);
        }
    }

    (wall, fixtures)
}

#[cfg(feature = "wgpu")]
fn css_rgb_u32(s: &str) -> u32 {
    let rgba = super::describe::css_color(s, 1.0);
    let r = (rgba[0].clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (rgba[1].clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (rgba[2].clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

/// CLI driver for `--wall-golden <SCENE> --screenshot OUT.png`.
#[cfg(feature = "wgpu")]
pub fn render_wall_golden_offscreen(
    ctx: &GpuContext,
    scene: WallGoldenScene,
    emoji_sheet: &Path,
    path: &Path,
    frames: u32,
) {
    let vp = (glyph_gpu::OFFSCREEN_WIDTH, glyph_gpu::OFFSCREEN_HEIGHT);
    let style = WallStyle {
        cursor_blink_ms: 0,
        ..WallStyle::default()
    };
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        emoji_sheet,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        style,
    );
    let metrics = renderer.metrics();
    let cell_scale = WORLD_CELL_HEIGHT / metrics.cell_height;
    let pad = panel_pad(wall_core::config::TERMINAL_INSET_DEFAULT);
    renderer.style_mut().panel_padding = pad / cell_scale;

    let geometry = CellGeometry::with_padding(
        f64::from(metrics.cell_width * cell_scale),
        f64::from(metrics.cell_height * cell_scale),
        f64::from(pad),
        f64::from(pad),
    );
    let char_widths =
        CharWidths::from_unit_width(f64::from(metrics.cell_width / metrics.cell_height));

    let (mut wall, fixtures) = build_scene(scene, geometry, char_widths, vp);
    let described = wall.frame();

    let screens: HashMap<&str, (u64, &Screen)> = fixtures
        .iter()
        .enumerate()
        .map(|(i, f)| (f.id, (i as u64 + 1, &f.screen)))
        .collect();

    let camera = WallCamera::new(
        Vec2::new(described.camera.x as f32, described.camera.y as f32),
        described.camera.zoom as f32,
    );

    let barred: HashSet<&str> = described
        .title_bars
        .iter()
        .filter(|b| b.rect.height() > 0.0)
        .map(|b| b.terminal_id.as_str())
        .collect();
    renderer.style_mut().panel_corner_radius_px = described.corner_radius as f32;

    let mut draws: Vec<TerminalDraw<'_>> = Vec::with_capacity(described.terminals.len());
    for t in &described.terminals {
        let Some(&(render_id, screen)) = screens.get(t.id.as_str()) else {
            continue;
        };
        draws.push(TerminalDraw {
            id: render_id,
            screen,
            position: Vec2::new(t.cell_origin.x as f32, t.cell_origin.y as f32),
            z: t.z as f32,
            scale: cell_scale * t.render_scale() as f32,
            focused: t.focused,
            panel_opacity: None,
            border_color: None,
            selection: t.text_selection.as_ref().map(|sel| {
                let fg = (!sel.foreground.trim().eq_ignore_ascii_case("keep"))
                    .then(|| css_rgb_u32(&sel.foreground));
                CellSelection {
                    start_row: sel.r0.min(usize::from(u16::MAX)) as u16,
                    start_col: sel.c0.min(usize::from(u16::MAX)) as u16,
                    end_row: sel.r1.min(usize::from(u16::MAX)) as u16,
                    end_col: sel.c1.min(usize::from(u16::MAX)) as u16,
                    block: sel.block,
                    background: css_rgb_u32(&sel.background),
                    foreground: fg,
                }
            }),
            hover_link: t.hovered_link.as_ref().map(|link| {
                CellLinkHover::new(
                    link.start_row.min(usize::from(u16::MAX)) as u16,
                    link.start_col.min(usize::from(u16::MAX)) as u16,
                    link.end_row.min(usize::from(u16::MAX)) as u16,
                    link.end_col.min(usize::from(u16::MAX)) as u16,
                )
            }),
            square_top: barred.contains(t.id.as_str()),
            frame_size: Some(Vec2::new(
                t.body_rect.width() as f32,
                t.body_rect.height() as f32,
            )),
            frame_pad_scale: t.is_letterboxed().then_some(cell_scale * t.scale as f32),
        });
    }

    let mut shapes: Vec<Shape> = Vec::new();
    let mut labels: Vec<Label<'static>> = Vec::new();
    let mut pill_hits = Vec::new();
    let paper = {
        let mut fonts = renderer.chrome_fonts();
        describe_frame_chrome_with_options(
            &described,
            &camera,
            vp,
            1.0,
            &mut fonts,
            &mut shapes,
            &mut labels,
            |_| Some(TerminalScrollback::default()),
            None,
            &mut pill_hits,
            false,
        )
    };

    let frame = WallFrame {
        paper: Some(&paper),
        terminals: &draws,
        shapes: &shapes,
        labels: &labels,
    };
    render_wall_to_png(ctx, &mut renderer, &camera, &frame, vp, frames, path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_golden_scene_names_parse_and_round_trip() {
        for (name, want) in [
            ("split", WallGoldenScene::Split),
            ("tile", WallGoldenScene::Tile),
            ("fullscreen", WallGoldenScene::Fullscreen),
            ("mixed", WallGoldenScene::Mixed),
            ("labels", WallGoldenScene::Labels),
            ("edges", WallGoldenScene::Edges),
            ("clips", WallGoldenScene::Clips),
            ("chips", WallGoldenScene::Chips),
        ] {
            assert_eq!(WallGoldenScene::parse(name), Ok(want));
            assert_eq!(want.as_str(), name);
        }
        assert!(WallGoldenScene::parse("bogus").is_err());
    }

    #[test]
    fn every_wall_golden_scene_builds_and_settles_cleanly() {
        let geom = CellGeometry::with_padding(1.2, 2.4, 0.3, 0.3);
        let widths = CharWidths::from_unit_width(0.5);
        for scene in [
            WallGoldenScene::Split,
            WallGoldenScene::Tile,
            WallGoldenScene::Fullscreen,
            WallGoldenScene::Mixed,
            WallGoldenScene::Labels,
            WallGoldenScene::Edges,
            WallGoldenScene::Clips,
            WallGoldenScene::Chips,
        ] {
            let (mut wall, fixtures) = build_scene(scene, geom, widths, (1280, 720));
            let frame = wall.frame();
            // The tabs column draws its shown tab alone, a tab each in its header.
            let drawn = if scene == WallGoldenScene::Tile {
                let tabs: usize = frame.groups.iter().map(|g| g.tabs.len()).sum();
                assert_eq!(tabs, fixtures.len(), "scene tile shows a tab per terminal");
                1
            } else {
                fixtures.len()
            };
            assert_eq!(
                frame.terminals.len(),
                drawn,
                "scene {} dropped terminals",
                scene.as_str()
            );
            assert!(
                frame.camera.zoom > 0.0 && frame.camera.zoom.is_finite(),
                "scene {} invalid camera zoom {}",
                scene.as_str(),
                frame.camera.zoom
            );
            if scene == WallGoldenScene::Fullscreen {
                assert!(
                    frame.fullscreen_backdrop.is_some(),
                    "fullscreen scene must have backdrop"
                );
            }
            if scene == WallGoldenScene::Edges {
                use wall_core::graph::EdgeKind;
                let links = frame
                    .graph_edges
                    .iter()
                    .filter(|e| e.kind == EdgeKind::Link)
                    .count();
                let faint: Vec<_> = frame.graph_edges.iter().filter(|e| e.faint).collect();
                assert_eq!(links, 5, "{:?}", frame.graph_edges);
                assert_eq!(faint.len(), 2, "two message pairs as history: {faint:?}");
                assert_eq!(frame.message_flights.len(), 1);
                let f = &frame.message_flights[0];
                assert!((f.progress - 0.5).abs() < 1e-9, "{}", f.progress);
                // Bundled: t1 (top of `left`) and t3 (its bottom) leave far apart,
                // but their links to t4 run as one trunk half way between the groups.
                let edge = |from: &str, to: &str| {
                    frame
                        .graph_edges
                        .iter()
                        .find(|e| e.from_terminal == from && e.to_terminal == to)
                        .unwrap_or_else(|| panic!("no edge {from} -> {to}"))
                };
                let group = |name: &str| {
                    frame
                        .groups
                        .iter()
                        .find(|g| g.name == name)
                        .unwrap_or_else(|| panic!("no group {name}"))
                        .frame_rect
                };
                let (left, right) = (group("left"), group("right"));
                let mid_x = (left.max_x + right.min_x) * 0.5;
                // The curve's height where it crosses `mid_x`.
                let y_at = |pts: &[wall_core::geom::Point]| {
                    pts.windows(2)
                        .find(|w| (w[0].x - mid_x) * (w[1].x - mid_x) <= 0.0)
                        .map(|w| {
                            let t = (mid_x - w[0].x) / (w[1].x - w[0].x);
                            w[0].y + (w[1].y - w[0].y) * t
                        })
                        .expect("crosses the gap")
                };
                let (top, bottom) = (edge("t1", "t4"), edge("t3", "t4"));
                let apart = (top.points[0].y - bottom.points[0].y).abs();
                let trunk = (y_at(&top.points) - y_at(&bottom.points)).abs();
                assert!(
                    apart > 0.4 * left.height() && trunk < 0.1 * apart,
                    "apart {apart} at the windows, {trunk} in the trunk"
                );
                // Unbundled, the same two would cross the gap far apart.
                let loose = wall_core::bundle::Routing {
                    strength: 0.0,
                    ..Default::default()
                };
                let straight = |e: &wall_core::wall::GraphEdgeFrame| {
                    loose.curve(
                        &wall_core::bundle::EdgeEnds {
                            from: &e.from_terminal,
                            to: &e.to_terminal,
                            from_rect: e.from_rect,
                            to_rect: e.to_rect,
                        },
                        e.kind.bow(),
                        wall_core::bundle::SAMPLES,
                    )
                };
                let unbundled = (y_at(&straight(top)) - y_at(&straight(bottom))).abs();
                assert!(trunk < 0.25 * unbundled, "{trunk} bundled vs {unbundled}");
            }
            if scene == WallGoldenScene::Chips {
                let chips: Vec<_> = frame.groups.iter().flat_map(|g| g.chips.iter()).collect();
                let ids: Vec<_> = chips.iter().filter_map(|c| c.task_id.as_deref()).collect();
                // The lead's first, then each member's in its team's cell order.
                assert_eq!(&ids[..2], ["t-1", "t-2"], "{chips:?}");
                let mut all = ids.clone();
                all.sort_unstable();
                assert_eq!(all, ["t-1", "t-2", "t-3", "t-4", "t-5"]);
                assert!(
                    chips.iter().all(|c| !c.label.is_empty()),
                    "readable at this zoom"
                );
                assert!(chips.iter().any(|c| c.hovered), "one hovered");
                assert!(chips[1].blocked_by_decision);
            }
            if scene == WallGoldenScene::Clips {
                let live: Vec<_> = frame.clips.iter().filter(|c| !c.bar.ghosted).collect();
                let ghost: Vec<_> = frame.clips.iter().filter(|c| c.bar.ghosted).collect();
                assert_eq!((live.len(), ghost.len()), (2, 1), "{:?}", frame.clips);
                assert!(ghost[0].bar.pinned);
                assert!(
                    !frame.tie_marks.is_empty(),
                    "the run between the clips is tied"
                );
                // Between the clips the three wires run parallel: a slot apart.
                let spacing = wall.config().clip_spacing / frame.camera.zoom;
                let (c1, c2) = (&wall.store().clips()["c-1"], &wall.store().clips()["c-2"]);
                let x = (c1.x + c2.x) * 0.5;
                let mut ys: Vec<f64> = frame
                    .graph_edges
                    .iter()
                    .filter_map(|e| {
                        e.points
                            .windows(2)
                            .find(|w| (w[0].x - x) * (w[1].x - x) <= 0.0)
                            .map(|w| {
                                let t = (x - w[0].x) / (w[1].x - w[0].x);
                                w[0].y + (w[1].y - w[0].y) * t
                            })
                    })
                    .collect();
                ys.sort_by(f64::total_cmp);
                assert_eq!(ys.len(), 3, "{ys:?}");
                for g in ys.windows(2) {
                    assert!(
                        ((g[1] - g[0]) - spacing).abs() < spacing * 0.05,
                        "{ys:?} vs {spacing}"
                    );
                }
            }
            if scene == WallGoldenScene::Labels {
                assert_eq!(
                    frame.groups.len(),
                    2,
                    "labels scene must have logs and code groups"
                );
                assert_eq!(
                    frame.map_labels.len(),
                    5,
                    "labels scene must activate map labels on all 5 terminals"
                );
                let (vw, vh) = wall.camera().view();
                let pose = wall.camera().pose();
                for ml in &frame.map_labels {
                    for g in &frame.groups {
                        let hb = pose.to_screen_box(g.header_rect, vw, vh);
                        assert!(
                            !wall_core::labels::boxes_overlap(ml.label_box, hb),
                            "labels scene: '{}' ({:?}) overlaps '{}' header ({:?})",
                            ml.text,
                            ml.label_box,
                            g.name,
                            hb
                        );
                    }
                }
            }
        }
    }
}
