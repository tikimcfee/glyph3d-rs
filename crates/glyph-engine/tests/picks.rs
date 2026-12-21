//! A pick names the character it landed on: by row and column over whole files, in both wrap
//! modes, and through a pixel's ray.
//!
//! What a cell holds is worked out here from `str`'s own lines and characters, sharing no code
//! with the decoder and the fold under test. The scenes are built as a host that draws its own
//! frames builds them, so no GPU is needed.

use glyph_engine::{
    build_scene_with_options, build_text_scene, CameraMode, EngineAtlas, PlacedText, SceneChoice,
    SceneCullOptions, SceneLike, SceneLoad,
};
use glyph_layout::repo::{RepoLayoutMode, RepoParams, Strategy};
use glyph_scene_data::PickCommand;
use glyph_text::fold::{ClusterMode, TabWidth, WrapMode};
use std::path::{Path, PathBuf};

/// The repo loader's wrap, in columns.
const WRAP: usize = 100;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/fixtures")
}

fn read(rel: &str) -> String {
    let path = fixtures().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    row: usize,
    col: usize,
    byte: usize,
    ch: char,
}

/// Every character of `text` and the cell it sits in. A column counts characters from the start
/// of the source line. Wrapping back costs depth, so a line is one row; wrapping down starts a
/// row every [`WRAP`] columns, and a newline stays on the row it ends.
fn cells(text: &str, mode: WrapMode) -> Vec<Cell> {
    let (mut out, mut row, mut start) = (Vec::new(), 0, 0);
    for line in text.split_inclusive('\n') {
        let len = line.trim_end_matches('\n').chars().count();
        let rows = match mode {
            WrapMode::Back => 1,
            WrapMode::Down => len.div_ceil(WRAP).max(1),
        };
        out.extend(line.char_indices().enumerate().map(|(col, (at, ch))| Cell {
            row: row + (col / WRAP).min(rows - 1),
            col,
            byte: start + at,
            ch,
        }));
        row += rows;
        start += line.len();
    }
    out
}

/// One field of a pick's reply line, `name=value`.
fn field<'a>(line: &'a str, name: &str) -> &'a str {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("no {name}= in {line:?}"))
}

/// Picks `cell` of `file` by row and column, and holds the reply to it.
fn pick_cell(scene: &mut dyn SceneLike, file: &str, cell: Cell) -> String {
    let line = scene
        .apply_pick(&PickCommand::RowCol {
            file: file.to_owned(),
            row: cell.row as u32,
            col: cell.col as u32,
        })
        .expect("a scene that picks");
    // A pick with no such record snaps to the nearest column, which the reply then names.
    assert_eq!(field(&line, "row"), cell.row.to_string(), "{line}");
    assert_eq!(field(&line, "col"), cell.col.to_string(), "{line}");
    assert_eq!(field(&line, "byte"), cell.byte.to_string(), "{line}");
    assert!(line.contains(&format!(" char={:?} ", cell.ch)), "{line}");
    line
}

fn repo_scene(dir: &str, wrap_mode: WrapMode) -> Box<dyn SceneLike> {
    build_scene_with_options(
        &SceneLoad::host(),
        &SceneChoice::Repo {
            dir: fixtures().join(dir),
            strategy: Strategy::Hyper,
            focus: None,
            wrap_mode,
            z_wrap_spacing: RepoParams::default().z_wrap_spacing,
            cluster_mode: ClusterMode::Leader,
            tab_width: TabWidth::ONE_CELL,
            layout_mode: RepoLayoutMode::Shelf,
            emoji_sheet: glyph_text::default_emoji_sheet(),
        },
        CameraMode::Fly,
        SceneCullOptions::default(),
    )
}

/// The whole of the small files, and `wide.txt` (lines of 80 to 250,000 columns) at its line
/// ends, at wrap boundaries and at a stride that is not a multiple of the wrap.
#[test]
fn every_row_and_column_names_its_character_in_both_wrap_modes() {
    for mode in [WrapMode::Back, WrapMode::Down] {
        let mut scene = repo_scene("g-pick-repo", mode);
        let mut picked = 0;
        for file in ["alpha.rs", "sub/deep.py"] {
            for cell in cells(&read(&format!("g-pick-repo/{file}")), mode) {
                pick_cell(scene.as_mut(), file, cell);
                picked += 1;
            }
        }
        for (file, stride) in [("long.md", 97), ("wide.txt", 9973)] {
            let all = cells(&read(&format!("g-pick-repo/{file}")), mode);
            let last = all.len() - 1;
            for (i, &cell) in all.iter().enumerate() {
                let line_end = file == "wide.txt" && (cell.ch == '\n' || cell.col == WRAP);
                if i % stride == 0 || i == last || line_end {
                    pick_cell(scene.as_mut(), file, cell);
                    picked += 1;
                }
            }
        }
        assert!(picked > 250, "only {picked} cells were compared");
    }
}

/// The wrap-down rows of two cells deep in `wide.txt`, by number: 596 and 1995 were 600 and
/// 2000 while a line whose length is an exact multiple of the wrap claimed a blank row.
#[test]
fn a_line_that_ends_on_a_wrap_boundary_claims_no_extra_row() {
    let mut scene = repo_scene("g-pick-repo", WrapMode::Down);
    for (row, col, byte) in [(596, 32_900, 59_686), (1995, 52_800, 201_012)] {
        let line = scene
            .apply_pick(&PickCommand::RowCol {
                file: "wide.txt".into(),
                row,
                col,
            })
            .unwrap();
        assert_eq!(field(&line, "col"), col.to_string(), "{line}");
        assert_eq!(field(&line, "byte"), byte.to_string(), "{line}");
    }
}

/// A camera, and where it puts a point of the world on its screen: a pinhole of the
/// configured field of view, written from its definition.
struct Pinhole {
    eye: [f64; 3],
    yaw: f64,
    pitch: f64,
}

const SCREEN: (u32, u32) = (1600, 1000);

impl Pinhole {
    fn pixel(&self, p: [f64; 3]) -> (f32, f32) {
        let ((sy, cy), (sp, cp)) = (self.yaw.sin_cos(), self.pitch.sin_cos());
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let d = [p[0] - self.eye[0], p[1] - self.eye[1], p[2] - self.eye[2]];
        // Yaw 0 looks down -Z; a positive yaw turns right and a positive pitch looks up.
        let depth = dot(d, [sy * cp, sp, -cy * cp]);
        let right = dot(d, [cy, 0.0, sy]);
        let up = dot(d, [-sy * sp, cp, cy * sp]);
        let fov = f64::from(glyph_config::settings().camera.fov_y_deg).to_radians();
        let (w, h) = (f64::from(SCREEN.0), f64::from(SCREEN.1));
        let scale = h * 0.5 / (fov * 0.5).tan() / depth;
        (
            (w * 0.5 + right * scale) as f32,
            (h * 0.5 - up * scale) as f32,
        )
    }
}

/// A reply's `pos=(x,y,z)`: the cell's left edge, middle height and depth in its own file.
fn position(line: &str) -> [f64; 3] {
    let pos = field(line, "pos");
    let v: Vec<f64> = pos
        .trim_matches(['(', ')'])
        .split(',')
        .map(|n| n.parse().unwrap())
        .collect();
    v.try_into().unwrap()
}

/// Looks at a cell from straight ahead and from the side, clicks the pixel it is drawn at, and
/// gets that cell. An emoji is two cells wide, so the click on its right half and the one on
/// the character after it are where a cell of the wrong width would answer for its neighbour.
#[test]
fn a_click_on_a_cell_picks_the_character_drawn_there() {
    let files = [
        "g-pick-repo/alpha.rs",
        "g-pick-repo/long.md",
        "emoji-view.txt",
    ];
    let offsets = [[0.0, 0.0, 0.0], [90.0, -7.0, -3.0], [-120.0, 40.0, 5.0]];
    let texts = files
        .iter()
        .zip(offsets)
        .map(|(file, offset)| PlacedText {
            rel_path: (*file).to_owned(),
            bytes: read(file).into_bytes(),
            offset,
        })
        .collect();
    let (mut scene, _) = build_text_scene(
        &SceneLoad::host(),
        EngineAtlas::open_default(),
        texts,
        &RepoParams::default(),
        CameraMode::Fly,
        SceneCullOptions::default(),
        false,
    )
    .unwrap();
    scene.set_viewport(SCREEN.0, SCREEN.1);

    let mut clicked = 0;
    for (file, offset) in files.iter().zip(offsets) {
        let all = cells(&read(file), WrapMode::Back);
        let first = position(&pick_cell(scene.as_mut(), file, all[0]));
        let second = position(&pick_cell(scene.as_mut(), file, all[1]));
        let advance = second[0] - first[0];
        assert!(advance > 0.1, "{file}: a cell {advance} wide");
        let stride = if all.len() > 2000 { 211 } else { 1 };
        for cell in all.iter().step_by(stride).filter(|c| !c.ch.is_whitespace()) {
            let wide = ('\u{1F300}'..='\u{1FAFF}').contains(&cell.ch);
            let at = position(&pick_cell(scene.as_mut(), file, *cell));
            for half in if wide { vec![0.5, 1.5] } else { vec![0.5] } {
                let target = [
                    at[0] + f64::from(offset[0]) + advance * half,
                    at[1] + f64::from(offset[1]),
                    at[2] + f64::from(offset[2]),
                ];
                for (yaw, pitch, shift) in [(0.0, 0.0, 3.0), (0.4, -0.2, -6.0)] {
                    let camera = Pinhole {
                        eye: [target[0] + shift, target[1] + 2.0, target[2] + 20.0],
                        yaw,
                        pitch,
                    };
                    scene.set_cam_pose(camera.eye.map(|v| v as f32), yaw as f32, pitch as f32);
                    let (x, y) = camera.pixel(target);
                    let line = scene.apply_pick(&PickCommand::Pixel { x, y }).unwrap();
                    assert_eq!(
                        scene.picked_glyph(),
                        Some(((*file).to_owned(), cell.byte)),
                        "{cell:?} (half {half}, yaw {yaw}) clicked at ({x}, {y}): {line}"
                    );
                    clicked += 1;
                }
            }
        }
    }
    assert!(clicked > 500, "only {clicked} clicks were compared");

    // Looking away from all of it, the same click finds nothing.
    scene.set_cam_pose([0.0, 0.0, 500.0], std::f32::consts::PI, 0.0);
    let line = scene.apply_pick(&PickCommand::Pixel { x: 800.0, y: 500.0 });
    assert!(line.unwrap().contains("MISS"));
    assert_eq!(scene.picked_glyph(), None);
}
