//! Re-export shim for [`glyph_library`], plus the cross-subsystem witness test
//! holding `glyph-library` on `glyph-scene-graph` bit-exact against `SpatialScene`.

pub use glyph_library::*;

#[cfg(test)]
mod tests {
    use glyph_scene_graph::{Appearance, NodeHandle, NodeTables, Similarity};

    use crate::library::plan::{Form, LibFile};
    use crate::library::{FormCmd, Library, Page};
    use crate::scene_data::{GroupRow, MeshInstance};
    use crate::spatial_scene::SpatialScene;

    /// A mock file whose content box is `w` x `h` from its origin, as a repo
    /// file's ink runs right and down from (0, 0).
    fn file(path: &str, w: f32, h: f32) -> LibFile {
        LibFile {
            rel_path: path.to_string(),
            ink_min: [0.0, -h, 0.0],
            ink_max: [w, 0.0, 0.0],
        }
    }

    /// A library on node tables the way the scene holds it: one flat group node
    /// per file under an identity root (`GroupNodes`), then `attach` moves the
    /// files under their mounts.
    fn attached(
        files: &[LibFile],
        s: &crate::config::LibrarySettings,
    ) -> (Library, NodeTables, NodeHandle) {
        let mut lib = Library::new(files.to_vec(), s);
        let mut t = NodeTables::default();
        let root = t
            .insert(None, Similarity::IDENTITY, Appearance::IDENTITY)
            .unwrap();
        let file_nodes: Vec<NodeHandle> = (0..files.len())
            .map(|i| {
                // Whatever the load row was: attach resets it to the identity.
                let h = t
                    .insert(
                        Some(root),
                        Similarity::from_translation([i as f32 * 7.0, -3.0, 1.0]),
                        Appearance::IDENTITY,
                    )
                    .unwrap();
                t.set_group_row(h, Some(i as u32)).unwrap();
                h
            })
            .collect();
        lib.attach(&mut t, Some(root), &file_nodes);
        (lib, t, root)
    }

    /// The old binding, rebuilt in bevy for the comparison: the hierarchy as
    /// `Library::build` spawned it until 2026-10-10 (root → dir → volume →
    /// sheet → face plate / mount → file card), every node's Transform taken
    /// from the tree's LOCAL row, then bevy's propagation, `sync_all_to_group_
    /// rows` and its mesh extraction — what the renderer drew from.
    fn bevy_reference(
        lib: &Library,
        t: &NodeTables,
        tints: &[[f32; 3]],
    ) -> (Vec<GroupRow>, Vec<MeshInstance>) {
        use bevy_transform::components::Transform;
        use glam::{Quat, Vec3};
        let n = lib.nodes.as_ref().unwrap();
        let tf = |h: NodeHandle| {
            let l = t.local(h).unwrap();
            let q = l.rotation;
            Transform {
                translation: Vec3::from(l.translation),
                rotation: Quat::from_xyzw(q[0], q[1], q[2], q[3]),
                scale: Vec3::splat(l.scale),
            }
        };
        let mut scene = SpatialScene::new();
        let root = scene.spawn_root("library_root");
        let mut dir_e = Vec::new();
        let mut vol_e = Vec::new();
        for (d, dp) in lib.plan.dirs.iter().enumerate() {
            let parent = dp.parent.map_or(root, |i| dir_e[i]);
            let e = scene.spawn_child(parent, tf(n.dir[d]), "dir");
            dir_e.push(e);
            vol_e.push(n.volume[d].map(|v| scene.spawn_child(e, tf(v), "volume")));
        }
        for (i, fp) in lib.plan.files.iter().enumerate() {
            let sheet = scene.spawn_child(vol_e[fp.dir].unwrap(), tf(n.sheet[i]), "sheet");
            if let Some(face) = &lib.face {
                let (pw, ph) = (face.size[0], face.size[1]);
                scene.spawn_plate(
                    sheet,
                    "lib:face",
                    Transform::from_xyz(0.0, 0.0, -face.gap),
                    [pw, ph],
                    [-pw / 2.0, -ph / 2.0],
                    face.color,
                );
            }
            let mount = scene.spawn_child(sheet, tf(n.mount[i]), "mount");
            scene.spawn_file_card(
                mount,
                format!("f{i}"),
                "",
                i as u32,
                tf(n.file[i]),
                ([0.0; 3], [1.0; 3]),
                tints[i],
            );
        }
        scene.update_transforms();
        let mut rows: Vec<GroupRow> = tints
            .iter()
            .map(|t| GroupRow::tinted([0.0; 3], *t))
            .collect();
        scene.sync_all_to_group_rows(&mut rows);
        (rows, scene.mesh_draws().quads.clone())
    }

    /// The rows and faces the tree resolves, against bevy's, bit for bit.
    fn assert_tree_matches_bevy(lib: &Library, t: &NodeTables, tints: &[[f32; 3]], what: &str) {
        let n = lib.nodes.as_ref().unwrap();
        let (want_rows, want_faces) = bevy_reference(lib, t, tints);
        let got_rows = crate::library::seated_rows(t, n, tints);
        for (i, (g, w)) in got_rows.iter().zip(&want_rows).enumerate() {
            let (gb, wb): (&[u32; 24], &[u32; 24]) =
                (bytemuck::cast_ref(&g.cols), bytemuck::cast_ref(&w.cols));
            assert_eq!(
                gb[..16],
                wb[..16],
                "{what}: file {i}'s group row (cols 0-3): tree {:?} bevy {:?}",
                &g.cols[..4],
                &w.cols[..4]
            );
        }
        let spec = lib.face.as_ref().expect("the default settings draw faces");
        let got_faces: Vec<MeshInstance> = n
            .sheet
            .iter()
            .map(|&s| crate::scene_data::face_instance(&t.world(s).unwrap().0, spec))
            .collect();
        assert_eq!(
            got_faces.len(),
            want_faces.len(),
            "{what}: one face per sheet, in file order"
        );
        for (i, (g, w)) in got_faces.iter().zip(&want_faces).enumerate() {
            assert_eq!(
                bytemuck::bytes_of(g),
                bytemuck::bytes_of(w),
                "{what}: face {i}: tree {g:?} bevy {w:?}"
            );
        }
    }

    /// The library on the transform tree (2026-10-10) draws what the bevy
    /// hierarchy drew: every file's group row and every page face, bit for
    /// bit, seated, mid-ease, settled after a page turn and a form change, and
    /// after a directory drag and a file drag. Both sum each translation root
    /// first; every other step is a product with 1 or a sum with 0 — so this
    /// holds exactly, and the frame resolve (the same bits as the chain walk,
    /// glyph-scene-graph's `tests/resolve.rs`) uploads the same rows and faces
    /// (`glyph_scene::faces::tests`, read back from the device).
    #[test]
    fn the_tree_resolves_the_rows_bevy_composed() {
        let s = &crate::config::settings().library;
        let files = vec![
            file("a.rs", 41.3, 17.9),
            file("src/b.rs", 512.7, 1033.1),
            file("src/c.rs", 3.1, 1.25),
            file("src/deep/x/y.py", 97.0, 211.6),
            file("src/deep/z.md", 13.37, 900.0),
            file("docs/readme.md", 77.7, 66.6),
            file("docs/n.txt", 0.0, 0.0),
        ];
        let tints: Vec<[f32; 3]> = (0..files.len())
            .map(|i| [0.1 * i as f32, 0.5, 0.9])
            .collect();
        let (mut lib, mut t, _root) = attached(&files, s);
        assert_tree_matches_bevy(&lib, &t, &tints, "seated");
        // A whole-library form change: every dir and sheet eases.
        lib.form(&t, None, FormCmd::Set(Form::Splay));
        for frame in 0..9 {
            let tick = lib.tick(&mut t, 1.0 / 60.0).expect("animating");
            assert!(tick.nodes_moved > 0);
            if frame % 4 == 0 {
                assert_tree_matches_bevy(&lib, &t, &tints, &format!("splay frame {frame}"));
            }
        }
        while lib
            .tick(&mut t, 1.0 / 60.0)
            .is_some_and(|k| k.still_animating)
        {}
        assert_tree_matches_bevy(&lib, &t, &tints, "splay settled");
        // A directory drag: one local row, the world delta in its parent's frame.
        let zone = lib.zone_node("dir:src/deep").expect("a zone per directory");
        let d = t
            .parent_world(zone)
            .unwrap()
            .world_delta_to_local([13.25, -7.5, 0.125]);
        let l = t.local(zone).unwrap();
        t.set_local(
            zone,
            Similarity {
                translation: [
                    l.translation[0] + d[0],
                    l.translation[1] + d[1],
                    l.translation[2] + d[2],
                ],
                ..l
            },
        )
        .unwrap();
        // A file drag under its scaled mount (E10, through the tree).
        let f = lib.nodes.as_ref().unwrap().file[1];
        let d = t
            .parent_world(f)
            .unwrap()
            .world_delta_to_local([2.5, 1.0, 0.0]);
        t.set_local(f, Similarity::from_translation(d)).unwrap();
        assert_tree_matches_bevy(&lib, &t, &tints, "after the drags");
        lib.page(&t, None, Page::Next);
        for _ in 0..5 {
            lib.tick(&mut t, 1.0 / 60.0);
        }
        assert_tree_matches_bevy(&lib, &t, &tints, "mid page turn, dragged");
    }
}
