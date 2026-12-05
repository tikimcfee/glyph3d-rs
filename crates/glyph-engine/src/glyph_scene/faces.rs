//! The library's page faces, drawn from the transform tree (2026-10-10).
//!
//! One quad behind every sheet (`[library] page_faces`), drawn by the scene
//! mesh pipeline (`mesh.wgsl`, unchanged) from an instance buffer the host
//! keeps current by sheet: after the frame's resolve, each face whose sheet
//! the resolve reached is rebuilt from the sheet's world (`face_instance`)
//! in the host's image of the buffer, and only the faces whose bytes
//! changed go up, coalesced into runs (`nodes::upload_runs`). A page turn
//! costs the faces of the turned volume, a directory drag the faces under
//! it, and a settled frame nothing; before the library moved onto the tree,
//! every face was a bevy scene mesh and any moved sheet re-extracted and
//! re-uploaded all of them (2.35 MB at 29k files; findings E5, E16). From
//! 2026-10-10 to 2026-10-26 a compute pass (`library_faces.wgsl`, retired)
//! wrote every face on the GPU after any resolve; `face_instance` was its
//! twin and is now the path, held to bevy's extraction in `library::tests`.

use std::cell::{Cell, Ref, RefCell};
use std::ops::Range;

use bytemuck::Zeroable;
use glyph_scene_graph::{FramePlan, NodeTables, NONE};

use super::mesh::MeshInstance;
use super::nodes::{run_rows, upload_runs, UploadCost};
pub(crate) use glyph_scene_data::face_instance;
use glyph_scene_data::FaceSpec;

pub(crate) struct LibraryFaces {
    spec: FaceSpec,
    /// Face → its sheet's pool slot (draw order), and slot → face.
    sheets: Vec<u32>,
    face_of_slot: Vec<u32>,
    /// The instances mesh.wgsl draws, as the host last built them (the GPU
    /// buffer, [`LibraryFaces::buffer`], starts zeroed as wgpu creates it,
    /// and so does this).
    image: RefCell<Vec<MeshInstance>>,
    last: Cell<UploadCost>,
    /// Bumped by every `prepare` that changed a face (`FrameData::faces_generation`).
    generation: Cell<u64>,
}

impl LibraryFaces {
    /// One face per entry of `sheet_slots` (each a sheet node's pool slot),
    /// in draw order. The first frame's resolve reaches every sheet, so it
    /// writes every face.
    pub(crate) fn new(spec: &FaceSpec, sheet_slots: &[u32]) -> Self {
        let count = sheet_slots.len();
        let slots = sheet_slots
            .iter()
            .map(|&s| s as usize + 1)
            .max()
            .unwrap_or(0);
        let mut face_of_slot = vec![NONE; slots];
        for (k, &s) in sheet_slots.iter().enumerate() {
            face_of_slot[s as usize] = k as u32;
        }
        Self {
            spec: *spec,
            sheets: sheet_slots.to_vec(),
            face_of_slot,
            image: RefCell::new(vec![MeshInstance::zeroed(); count]),
            last: Cell::new(UploadCost::default()),
            generation: Cell::new(0),
        }
    }

    #[cfg(feature = "wgpu")]
    /// The GPU instance buffer the faces are drawn from, zeroed, sized for
    /// every face (the renderer's; `upload` writes it).
    pub(crate) fn buffer(&self, device: &wgpu::Device) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("library face instances"),
            size: (self.sheets.len().max(1) * std::mem::size_of::<MeshInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        })
    }

    /// The CPU half, after the frame's resolve: rebuild the face of every
    /// sheet the resolve reached and plan the runs the changed faces go up
    /// in (bumping the generation when there are any). Nothing resolved,
    /// nothing done.
    pub(crate) fn prepare(&self, t: &NodeTables, plan: &FramePlan) -> Vec<Range<u32>> {
        if plan.is_empty() || self.sheets.is_empty() {
            return Vec::new();
        }
        let t0 = std::time::Instant::now();
        let mut image = self.image.borrow_mut();
        let mut changed = Vec::new();
        for slot in plan.slots(t) {
            let Some(&k) = self.face_of_slot.get(slot as usize) else {
                continue;
            };
            if k == NONE {
                continue;
            }
            let face = face_instance(&t.resolved_world(slot).0, &self.spec);
            if bytemuck::bytes_of(&face) != bytemuck::bytes_of(&image[k as usize]) {
                image[k as usize] = face;
                changed.push(k);
            }
        }
        changed.sort_unstable();
        let runs = upload_runs(&changed, image.len() as u32);
        if !runs.is_empty() {
            self.generation.set(self.generation.get() + 1);
        }
        let bytes = run_rows(&runs) * std::mem::size_of::<MeshInstance>();
        self.last.set(UploadCost {
            rows: changed.len(),
            bytes,
            ms: t0.elapsed().as_secs_f64() * 1e3,
        });
        runs
    }

    /// Every face as the host last built it (what the GPU holds once the
    /// frame's runs are written).
    pub(crate) fn image(&self) -> Ref<'_, Vec<MeshInstance>> {
        self.image.borrow()
    }

    /// The face generation: bumped whenever a `prepare` planned any run.
    pub(crate) fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// The last frame's face upload that did anything (the instruments).
    pub(crate) fn last_update(&self) -> UploadCost {
        self.last.get()
    }
}

#[cfg(all(test, feature = "wgpu"))]
mod tests {
    use glyph_scene_graph::{NodeHandle, Similarity};

    use super::{face_instance, LibraryFaces, MeshInstance};
    use crate::glyph_scene::nodes::{read_buffer, write_runs, GroupNodes};
    use crate::glyph_scene::GroupRow;
    use glyph_config::Form;
    use glyph_library::plan::LibFile;
    use glyph_library::Library;
    use glyph_scene_data::{FormCmd, Page};

    /// What reaches the GPU (2026-10-26, the twins as the path): after
    /// each frame's flush and face update, the group table and the face
    /// instances read back from the device are the CPU rows bit for bit —
    /// `seated_rows` (held to bevy's composition by
    /// `library::tests::the_tree_resolves_the_rows_bevy_composed`) and
    /// `face_instance` of every sheet's chain-walked world — seated, mid
    /// form change, after a drag and mid page turn; and a settled frame
    /// uploads nothing. A row or face the dirty tracking missed reads back
    /// stale.
    #[test]
    fn the_gpu_tables_hold_the_rows_and_faces_the_tree_composes() {
        let ctx = glyph_gpu::gpu::test_device::context();
        let s = &glyph_config::settings().library;
        let file = |p: &str, w: f32, h: f32| LibFile {
            rel_path: p.to_string(),
            ink_min: [0.0, -h, -3.0],
            ink_max: [w, 0.0, 0.0],
        };
        let files = vec![
            file("a.rs", 41.3, 17.9),
            file("src/b.rs", 512.7, 1033.1),
            file("src/c.rs", 3.1, 1.25),
            file("src/deep/x/y.py", 97.0, 211.6),
            file("src/deep/z.md", 13.37, 900.0),
            file("docs/readme.md", 77.7, 66.6),
        ];
        let tints: Vec<[f32; 3]> = (0..files.len())
            .map(|i| [0.15 * i as f32, 0.5, 0.9])
            .collect();
        let mut lib = Library::new(files.clone(), s);
        let n = files.len();
        let table = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test group table"),
            size: (n * std::mem::size_of::<GroupRow>()) as u64,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let start: Vec<GroupRow> = tints
            .iter()
            .map(|t| GroupRow::tinted([0.0; 3], *t))
            .collect();
        ctx.queue
            .write_buffer(&table, 0, bytemuck::cast_slice(&start));
        let mut g = GroupNodes::new(&start);
        let file_nodes: Vec<NodeHandle> = (0..n as u32).map(|i| g.node(i).unwrap()).collect();
        let root = g.root();
        lib.attach(g.tables_mut(), Some(root), &file_nodes);
        let spec = lib.face.expect("the default settings draw faces");
        let nodes = lib.nodes.clone().unwrap();
        let slots: Vec<u32> = nodes.sheet.iter().map(|h| h.index()).collect();
        let faces = LibraryFaces::new(&spec, &slots);
        let face_buf = faces.buffer(&ctx.device);

        let frame = |g: &GroupNodes| {
            let (plan, rows) = g.prepare();
            write_runs(
                &ctx.queue,
                &table,
                bytemuck::cast_slice(&g.rows()),
                std::mem::size_of::<GroupRow>(),
                &rows,
            );
            let runs = faces.prepare(&g.tables(), &plan);
            write_runs(
                &ctx.queue,
                &face_buf,
                bytemuck::cast_slice(&faces.image()),
                std::mem::size_of::<MeshInstance>(),
                &runs,
            );
            (
                g.last_flush().0.bytes,
                faces.last_update().bytes * usize::from(!runs.is_empty()),
            )
        };
        let check = |g: &GroupNodes, what: &str| {
            let (rows_up, faces_up) = frame(g);
            assert!(
                rows_up > 0 && faces_up > 0,
                "{what}: something moved ({rows_up} B of rows, {faces_up} B of faces)"
            );
            let rows: Vec<GroupRow> =
                bytemuck::cast_slice(&read_buffer(&ctx, &table, (n * 96) as u64)).to_vec();
            let want = glyph_library::seated_rows(&g.tables(), &nodes, &tints);
            for (i, (a, b)) in rows.iter().zip(&want).enumerate() {
                let (a, b): (&[u32; 24], &[u32; 24]) =
                    (bytemuck::cast_ref(&a.cols), bytemuck::cast_ref(&b.cols));
                assert_eq!(a[..16], b[..16], "{what}: file {i}'s group row on the GPU");
            }
            let got: Vec<MeshInstance> =
                bytemuck::cast_slice(&read_buffer(&ctx, &face_buf, (n * 80) as u64)).to_vec();
            for (i, (a, &sheet)) in got.iter().zip(&nodes.sheet).enumerate() {
                let b = face_instance(&g.tables().world(sheet).unwrap().0, &spec);
                assert_eq!(
                    bytemuck::bytes_of(a),
                    bytemuck::bytes_of(&b),
                    "{what}: face {i} on the GPU {a:?}, composed {b:?}"
                );
            }
        };
        check(&g, "seated");
        assert_eq!(frame(&g), (0, 0), "a settled frame uploads nothing");
        lib.form(&g.tables(), None, FormCmd::Set(Form::Splay));
        for _ in 0..7 {
            lib.tick(g.tables_mut(), 1.0 / 60.0).expect("animating");
        }
        check(&g, "mid splay");
        let zone = lib.zone_node("dir:src/deep").unwrap();
        let l = g.tables().local(zone).unwrap();
        g.tables_mut()
            .set_local(
                zone,
                Similarity {
                    translation: [
                        l.translation[0] + 13.25,
                        l.translation[1] - 7.5,
                        l.translation[2],
                    ],
                    ..l
                },
            )
            .unwrap();
        check(&g, "dragged");
        lib.page(&g.tables(), None, Page::Next);
        for _ in 0..5 {
            lib.tick(g.tables_mut(), 1.0 / 60.0);
        }
        check(&g, "mid page turn");
    }
}
