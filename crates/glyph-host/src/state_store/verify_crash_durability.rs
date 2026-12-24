//! Formal verification, real-filesystem persistence guards, and 512 B `SimFs` durability
//! protocol suite for `state_store` (`StageStateFile`, `save_stage_state`,
//! `load_stage_state_detailed`, `quarantine_corrupt_state`, `StateAutosave`,
//! `match_restored_windows`).
//!
//! Each test doc comment explicitly labels whether it drives **real `state_store` production
//! code** directly or verifies a **`SimFs` / abstract-model protocol specification**.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use glyph_sim::{
    run_cut_sweep, ChoiceSource, CutSweepResult, FileKind, OpenHow, SimFs, SimFsFaults, SimIoError,
    SimIoKind, SimResult, SyncMode, SIMFS_SECTOR,
};
use glyph_verify::break_gate::{assert_all_break, breaks, BreakOptions};
use glyph_verify::conform::{ConformOptions, RefineOptions, Refused, Snapshot, Sut};
use glyph_verify::liveness::{Fairness, LivenessOptions, Property, Temporal};
use glyph_verify::model::{spec, FailureId, FailureKind, Model, Named, Proof, Witness};
use glyph_verify::pbt::{check, TrialOptions};
use glyph_verify::reach::{ReachKind, ReachTracker};
use glyph_verify::space::ExploreOptions;
use glyph_verify::Tape;
use glyph_wm::{SplitPlacement, SurfaceId, WindowId, WindowSpec, WmState};

use super::*;

// =============================================================================
// Shared helpers: RAII temp dir, Tape <-> ChoiceSource seam, SimFs atomic models
// =============================================================================

/// Unique scratch directory under `std::env::temp_dir()`, removed unconditionally on `Drop`.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "glyph-host-verify-durability-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp scratch dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .expect("chmod 0o700 temp scratch dir");
        }
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TapeChoice<'a>(&'a mut Tape);

impl ChoiceSource for TapeChoice<'_> {
    fn pick(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            0
        } else {
            self.0.uint_span(0, bound - 1)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimWriteMode {
    /// Strict atomic durability protocol: `check_replaceable` -> `create_new` tmp -> `write_all` ->
    /// `sync(Stable)` tmp -> close -> `rename` -> `open(dir)` -> `sync(Stable)` dir -> close,
    /// propagating `open(dir)` / `sync(dir)` errors.
    AtomicStrictDirSync,
    /// Mirror of production `local_sock::write_atomic` (`rmux-ipc/src/dir.rs:671-707`):
    /// `check_replaceable` -> `create_new` tmp -> `write_all` -> `sync(Stable)` tmp -> close ->
    /// `rename` -> best-effort `open(dir)` + `sync(Stable)` dir (ignoring OS/I/O errors and
    /// returning `Ok(())`; upstream note filed as `t615`).
    AtomicBestEffortDirSync,
    /// Mutant 1: direct truncate + in-place write over the live target path.
    InPlaceOverwrite,
    /// Mutant 2: atomic temp + rename + dir sync, omitting `fsync(tmp)` before `rename`.
    MissingTmpFsync,
    /// Mutant 3: atomic temp + `fsync(tmp)` + rename, omitting `fsync(parent_dir)`.
    MissingDirFsync,
    /// Mutant 4: `SyncMode::Ordered` barriers on tmp and parent dir with no final `Stable` sync.
    OrderedOnly,
}

fn simfs_check_replaceable(fs: &mut SimFs, path: &str) -> SimResult<()> {
    match fs.symlink_stat(path) {
        Ok(st) if st.kind == FileKind::File => Ok(()),
        Ok(_) => Err(SimIoError::new(SimIoKind::InvalidInput, path)),
        Err(e) if e.kind == SimIoKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn simfs_parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(pos) => &path[..pos],
    }
}

/// Write loop mirroring `std::io::Write::write_all` on `SimFs`: advances through partial `Ok(n)`
/// writes and retries `Interrupted`. Note that `SimFs`'s `short_write_at` fault applies a leading
/// `len / 2` prefix and returns `Err(SimIoKind::Io)`, which aborts the write before `rename` so
/// the prior durable file remains intact.
fn simfs_write_all(fs: &mut SimFs, fd: i32, mut remaining: &[u8]) -> SimResult<()> {
    while !remaining.is_empty() {
        match fs.write_fd(fd, remaining) {
            Ok(0) => {
                return Err(SimIoError::new(
                    SimIoKind::Io,
                    "write_all made zero progress",
                ));
            }
            Ok(n) => remaining = &remaining[n..],
            Err(err) if err.kind == SimIoKind::Interrupted && !fs.cut_state().1 => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Execute an atomic-write protocol model (strict, best-effort, or controlled mutant) on `SimFs`.
fn simfs_write_with_mode(
    fs: &mut SimFs,
    path: &str,
    tmp_path: &str,
    bytes: &[u8],
    mode: SimWriteMode,
) -> SimResult<()> {
    simfs_check_replaceable(fs, path)?;
    let parent = simfs_parent_dir(path);

    match mode {
        SimWriteMode::InPlaceOverwrite => {
            let fd = fs.open(path, OpenHow::write_create_trunc())?;
            let res = (|| -> SimResult<()> {
                simfs_write_all(fs, fd, bytes)?;
                fs.sync_as(fd, SyncMode::Stable)?;
                Ok(())
            })();
            let close_res = fs.close(fd);
            res?;
            close_res
        }
        SimWriteMode::AtomicStrictDirSync
        | SimWriteMode::AtomicBestEffortDirSync
        | SimWriteMode::MissingTmpFsync
        | SimWriteMode::MissingDirFsync
        | SimWriteMode::OrderedOnly => {
            let tmp_fd = fs.open(tmp_path, OpenHow::create_new())?;
            let write_and_sync = (|| -> SimResult<()> {
                simfs_write_all(fs, tmp_fd, bytes)?;
                match mode {
                    SimWriteMode::AtomicStrictDirSync
                    | SimWriteMode::AtomicBestEffortDirSync
                    | SimWriteMode::MissingDirFsync => {
                        fs.sync_as(tmp_fd, SyncMode::Stable)?;
                    }
                    SimWriteMode::OrderedOnly => {
                        fs.sync_as(tmp_fd, SyncMode::Ordered)?;
                    }
                    SimWriteMode::MissingTmpFsync | SimWriteMode::InPlaceOverwrite => {}
                }
                Ok(())
            })();
            let close_tmp = fs.close(tmp_fd);
            if let Err(err) = write_and_sync.and(close_tmp) {
                let _ = fs.remove_file(tmp_path);
                return Err(err);
            }
            if let Err(err) = fs.rename(tmp_path, path) {
                let _ = fs.remove_file(tmp_path);
                return Err(err);
            }
            match mode {
                SimWriteMode::AtomicStrictDirSync | SimWriteMode::MissingTmpFsync => {
                    let dir_fd = fs.open(parent, OpenHow::dir())?;
                    let sync_res = fs.sync_as(dir_fd, SyncMode::Stable);
                    let close_dir = fs.close(dir_fd);
                    sync_res?;
                    close_dir?;
                }
                SimWriteMode::AtomicBestEffortDirSync => {
                    // Matches `rmux-ipc/src/dir.rs:700-705`: best-effort `open(parent)` +
                    // `dir.sync_all()`, ignoring OS/I/O errors and returning `Ok(())`.
                    // A simulated `SimFs` power cut still terminates the process rather than
                    // returning `Ok(())` after power loss.
                    match fs.open(parent, OpenHow::dir()) {
                        Ok(dir_fd) => {
                            let sync_res = fs.sync_as(dir_fd, SyncMode::Stable);
                            let close_dir = fs.close(dir_fd);
                            if fs.cut_state().1 {
                                sync_res?;
                                close_dir?;
                            }
                        }
                        Err(err) if fs.cut_state().1 => return Err(err),
                        Err(_) => {}
                    }
                }
                SimWriteMode::OrderedOnly => {
                    let dir_fd = fs.open(parent, OpenHow::dir())?;
                    let sync_res = fs.sync_as(dir_fd, SyncMode::Ordered);
                    let close_dir = fs.close(dir_fd);
                    sync_res?;
                    close_dir?;
                }
                SimWriteMode::MissingDirFsync | SimWriteMode::InPlaceOverwrite => {}
            }
            Ok(())
        }
    }
}

/// Strict `SimFs` atomic-write protocol (`tmp -> write_all -> fsync(tmp) -> rename -> fsync(dir)`)
/// that propagates parent-directory `fsync` errors.
fn sim_write_atomic_strict(
    fs: &mut SimFs,
    path: &str,
    tmp_path: &str,
    bytes: &[u8],
) -> SimResult<()> {
    simfs_write_with_mode(fs, path, tmp_path, bytes, SimWriteMode::AtomicStrictDirSync)
}

/// Best-effort dir-fsync `SimFs` mirror of real `local_sock::write_atomic`
/// (`rmux-ipc/src/dir.rs:671-707`), where parent-directory `fsync` errors are ignored and `Ok(())`
/// is still returned (upstream note filed as `t615`).
fn sim_write_atomic_best_effort(
    fs: &mut SimFs,
    path: &str,
    tmp_path: &str,
    bytes: &[u8],
) -> SimResult<()> {
    simfs_write_with_mode(
        fs,
        path,
        tmp_path,
        bytes,
        SimWriteMode::AtomicBestEffortDirSync,
    )
}

/// Build a realistic multi-kilobyte `StageStateFile` (> 4 KiB, spanning >= 8 512 B sectors)
/// driven by a real `glyph_wm::WmState` snapshot and all optional persisted fields populated.
fn realistic_stage_state(variant: u32) -> (StageStateFile, Vec<u8>) {
    let mut wm = WmState::new();
    let (_out_a, ws_a) = wm.add_output(
        format!("display-main-v{variant}"),
        (1920.0 + variant as f32 * 64.0, 1080.0),
        1.0,
    );
    let (_out_b, ws_b) = wm.add_output(
        format!("display-side-v{variant}"),
        (1440.0, 900.0 + variant as f32 * 32.0),
        2.0,
    );

    let mut bindings = Vec::new();
    let mut known_terminals = BTreeSet::new();
    let mut pane_font_sizes = BTreeMap::new();

    for idx in 0..10u64 {
        let mut spec = WindowSpec::new(
            SurfaceId(100 * u64::from(variant) + idx + 1),
            format!("terminal-{variant}-{idx:02}-workspace-session"),
            "glyph.terminal",
        );
        spec.workspace = Some(if idx < 6 { ws_a } else { ws_b });
        let split = match idx % 3 {
            0 => SplitPlacement::Default,
            1 => SplitPlacement::Vertical,
            _ => SplitPlacement::Horizontal,
        };
        let wid = wm
            .open_window_split(spec, split)
            .expect("open terminal window");
        let termd_id = format!("term-v{variant}-slot-{idx:02}");
        let is_remote = idx % 3 == 2;
        let ns = if idx % 2 == 0 {
            "default".to_owned()
        } else {
            format!("work-v{variant}")
        };
        let host = is_remote.then(|| format!("node-peer-{}", (idx + u64::from(variant)) % 2));
        if host.is_none() {
            known_terminals.insert(termd_id.clone());
        }
        let font_key = match &host {
            Some(h) => format!("term:{ns}@{h}/{termd_id}"),
            None => format!("term:{ns}/{termd_id}"),
        };
        pane_font_sizes.insert(font_key, 13.0 + (idx % 4) as f32 * 0.5 + variant as f32);
        bindings.push(WindowBinding {
            window_id: wid,
            kind: WindowBindingKind::Terminal {
                termd_id,
                title: format!("shell-v{variant}-{idx:02}"),
                ns: Some(ns),
                host,
            },
        });
    }

    for idx in 0..3u64 {
        let mut spec = WindowSpec::new(
            SurfaceId(500 * u64::from(variant) + idx + 1),
            format!("repo-3d-v{variant}-{idx}"),
            "glyph.repo",
        );
        spec.workspace = Some(ws_a);
        let wid = wm.open_window(spec).expect("open repo window");
        bindings.push(WindowBinding {
            window_id: wid,
            kind: WindowBindingKind::Repo3D {
                path: PathBuf::from(format!("/workspace/project-v{variant}-{idx}")),
                title: format!("project-v{variant}-{idx}"),
            },
        });
    }

    let mut eph_spec = WindowSpec::new(
        SurfaceId(900 + u64::from(variant)),
        format!("viewer-v{variant}"),
        "glyph.viewer",
    );
    eph_spec.workspace = Some(ws_b);
    let eph_wid = wm.open_window(eph_spec).expect("open ephemeral window");
    bindings.push(WindowBinding {
        window_id: eph_wid,
        kind: WindowBindingKind::Ephemeral {
            app_id: "glyph.viewer".to_owned(),
            title: format!("viewer-v{variant}"),
        },
    });

    let mut state = StageStateFile::new("default", wm.snapshot(), bindings);
    for g in 0..6u32 {
        state.dock_folds.insert(
            format!("group-v{variant}-{g}"),
            (g + variant).is_multiple_of(2),
        );
    }
    state.dock_machine_folds.insert(format!("node-a-{variant}"));
    state.dock_machine_folds.insert(format!("node-b-{variant}"));
    state.recent_palette_commands = vec![
        format!("layout:split-vertical-v{variant}"),
        format!("camera:frame-workspace-v{variant}"),
        format!("dock:toggle-minimap-v{variant}"),
        format!("fleet:spawn-helper-v{variant}"),
    ];
    state.known_terminals = Some(known_terminals);
    pane_font_sizes.insert("viewer".to_owned(), 14.0 + variant as f32);
    pane_font_sizes.insert("guide".to_owned(), 15.0 + variant as f32);
    state.pane_font_sizes = pane_font_sizes;
    for idx in 0..4u32 {
        record_recent_spawn_model(
            &mut state.recent_spawn_models,
            "agy",
            &format!("model-a-v{variant}-{idx}"),
        );
        record_recent_spawn_model(
            &mut state.recent_spawn_models,
            "codex",
            &format!("model-c-v{variant}-{idx}"),
        );
    }
    state.last_spawn_choice = Some(SavedSpawnChoice {
        harness: if variant == 1 { "agy" } else { "codex" }.to_owned(),
        model: format!("primary-model-v{variant}"),
        effort: Some(if variant == 1 { "medium" } else { "high" }.to_owned()),
    });

    let mut payload = serde_json::to_vec_pretty(&state).expect("serialize StageStateFile");
    payload.push(b'\n');
    (state, payload)
}

fn count_differing_sectors(a: &[u8], b: &[u8]) -> usize {
    let max_len = a.len().max(b.len());
    let sectors = max_len.div_ceil(SIMFS_SECTOR);
    (0..sectors)
        .filter(|&s| {
            let lo = s * SIMFS_SECTOR;
            let hi = (lo + SIMFS_SECTOR).min(max_len);
            (lo..hi).any(|i| a.get(i).copied() != b.get(i).copied())
        })
        .count()
}

fn verify_stage_state_cut_sweep(
    faults: SimFsFaults,
    seeds: &[u64],
    mode: SimWriteMode,
    old_state: &StageStateFile,
    old_bytes: &[u8],
    new_state: &StageStateFile,
    new_bytes: &[u8],
) -> CutSweepResult {
    const STATE_PATH: &str = "/state/state-default.json";
    const TMP_PATH: &str = "/state/state-default.json.tmp.1.0";
    const SEEDED_PATH: &str = "/state/.seeded";

    let completed = Cell::new(false);
    run_cut_sweep(
        faults,
        seeds,
        |fs| {
            completed.set(false);
            fs.create_dir_all("/state")?;
            fs.write_atomic(STATE_PATH, old_bytes)?;
            fs.write_atomic(SEEDED_PATH, b"1")?;
            simfs_write_with_mode(fs, STATE_PATH, TMP_PATH, new_bytes, mode)?;
            completed.set(true);
            Ok(())
        },
        |fs| {
            let seeded = fs.exists(SEEDED_PATH).map_err(|e| format!("io:{e}"))?;
            if !seeded {
                if fs.exists(STATE_PATH).map_err(|e| format!("io:{e}"))? {
                    let bytes = fs.read(STATE_PATH).map_err(|e| format!("io:{e}"))?;
                    let parsed: StageStateFile = serde_json::from_slice(&bytes)
                        .map_err(|e| format!("corrupt_or_torn_json: pre-seed parse: {e}"))?;
                    if &parsed != old_state {
                        return Err("corrupt_or_torn_json: pre-seed mismatch".to_owned());
                    }
                }
                return Ok(());
            }

            if !fs.exists(STATE_PATH).map_err(|e| format!("io:{e}"))? {
                return Err("corrupt_or_torn_json: state file missing after crash".to_owned());
            }
            let bytes = fs.read(STATE_PATH).map_err(|e| format!("io:{e}"))?;
            if bytes.is_empty() {
                return Err("corrupt_or_torn_json: state file empty after crash".to_owned());
            }
            let parsed: StageStateFile = serde_json::from_slice(&bytes)
                .map_err(|e| format!("corrupt_or_torn_json: torn JSON ({} B): {e}", bytes.len()))?;

            if completed.get() {
                if &parsed == new_state {
                    Ok(())
                } else if &parsed == old_state {
                    Err(
                        "stale_after_ok: post-completion crash reverted to stale old StageStateFile"
                            .to_owned(),
                    )
                } else {
                    Err("corrupt_or_torn_json: decoded unknown StageStateFile".to_owned())
                }
            } else if &parsed == old_state || &parsed == new_state {
                Ok(())
            } else {
                Err("corrupt_or_torn_json: decoded neither old nor new StageStateFile".to_owned())
            }
        },
    )
}

// =============================================================================
// 1. Real production `state_store` filesystem save / load / quarantine / guards
// =============================================================================

/// **Drives real `state_store` production code** (`save_stage_state`, `load_stage_state_detailed`,
/// `quarantine_corrupt_state`, `local_sock::write_atomic`, `local_sock::ensure_private_dir`,
/// `local_sock::read_bounded`) directly against real filesystem storage in an RAII-cleaned scratch
/// directory under `std::env::temp_dir()`.
#[test]
fn stage_state_real_save_load_quarantine_and_guards() {
    let guard = TempDirGuard::new("real-fs");
    let state_dir = guard.path().join("state");
    let state_path = state_dir.join("state-default.json");

    let (state_v1, bytes_v1) = realistic_stage_state(1);
    let (state_v2, bytes_v2) = realistic_stage_state(2);
    assert!(bytes_v1.len() > 4096 && bytes_v2.len() > 4096);

    // Missing file returns `Ok(None)`.
    assert_eq!(
        load_stage_state_detailed(&state_path).expect("load missing"),
        None
    );

    // Round-trip first multi-KiB `StageStateFile` via real `save_stage_state` +
    // `load_stage_state_detailed`.
    save_stage_state(&state_path, &state_v1).expect("save v1");
    assert_eq!(
        load_stage_state_detailed(&state_path).expect("load v1"),
        Some(state_v1.clone())
    );

    let list_tmp_siblings = |dir: &Path| -> Vec<String> {
        fs::read_dir(dir)
            .expect("read state dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect()
    };
    assert!(
        list_tmp_siblings(&state_dir).is_empty(),
        "no leftover .tmp.* siblings after save v1"
    );

    #[cfg(unix)]
    let ino_v1 = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::metadata(&state_path).expect("stat v1");
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o600,
            "state file must be created owner-only 0o600"
        );
        let dir_meta = fs::metadata(&state_dir).expect("stat state dir");
        assert_eq!(
            dir_meta.permissions().mode() & 0o777,
            0o700,
            "created state dir must be owner-only 0o700"
        );
        meta.ino()
    };

    // Round-trip second multi-KiB snapshot over the existing file.
    save_stage_state(&state_path, &state_v2).expect("save v2");
    assert_eq!(
        load_stage_state_detailed(&state_path).expect("load v2"),
        Some(state_v2.clone())
    );
    assert!(
        list_tmp_siblings(&state_dir).is_empty(),
        "no leftover .tmp.* siblings after save v2"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let meta_v2 = fs::metadata(&state_path).expect("stat v2");
        assert_eq!(
            meta_v2.permissions().mode() & 0o777,
            0o600,
            "overwritten state file must stay owner-only 0o600"
        );
        assert_ne!(
            meta_v2.ino(),
            ino_v1,
            "atomic temp+rename must replace inode rather than truncating in place"
        );

        // Symlink at the target path must be refused without modifying the symlink target.
        let victim = state_dir.join("victim.json");
        let sentinel = b"untouched-symlink-target\n";
        fs::write(&victim, sentinel).expect("write sentinel");
        let link_path = state_dir.join("symlink-state.json");
        symlink(&victim, &link_path).expect("create symlink");

        assert!(
            save_stage_state(&link_path, &state_v1).is_err(),
            "save_stage_state must refuse to replace a symlink target"
        );
        assert_eq!(
            fs::read(&victim).expect("read sentinel"),
            sentinel,
            "symlink target bytes must remain untouched"
        );
        assert!(
            fs::symlink_metadata(&link_path)
                .expect("lstat symlink")
                .file_type()
                .is_symlink(),
            "symlink itself must remain intact"
        );
        assert!(
            list_tmp_siblings(&state_dir).is_empty(),
            "failed symlink save must not leave .tmp.* siblings"
        );
    }

    // Truncated / corrupt JSON returns `LoadStateError::Corrupt`, and `quarantine_corrupt_state`
    // moves it aside so a subsequent load cleanly returns `Ok(None)`.
    let truncated = &bytes_v2[..bytes_v2.len() / 2];
    fs::write(&state_path, truncated).expect("write truncated json");
    assert!(matches!(
        load_stage_state_detailed(&state_path),
        Err(LoadStateError::Corrupt { ref path, .. }) if path == &state_path
    ));
    let quarantined = quarantine_corrupt_state(&state_path).expect("quarantine corrupt state");
    assert!(quarantined.exists(), "quarantine backup must exist");
    assert!(
        !state_path.exists(),
        "corrupt live path must be moved aside"
    );
    assert_eq!(
        fs::read(&quarantined).expect("read quarantine backup"),
        truncated,
        "quarantined file must preserve corrupt bytes verbatim"
    );
    assert_eq!(
        load_stage_state_detailed(&state_path).expect("load after quarantine"),
        None
    );

    // Unsupported schema version (`version: 99`) returns `LoadStateError::UnsupportedVersion` and
    // leaves the file completely untouched on disk.
    let mut future_val = serde_json::to_value(&state_v2).expect("to_value");
    future_val["version"] = serde_json::json!(99);
    let future_bytes = serde_json::to_vec_pretty(&future_val).expect("serialize future version");
    fs::write(&state_path, &future_bytes).expect("write future schema");
    assert!(matches!(
        load_stage_state_detailed(&state_path),
        Err(LoadStateError::UnsupportedVersion { found: 99, ref path }) if path == &state_path
    ));
    assert!(
        state_path.exists(),
        "unsupported schema file must remain in place"
    );
    assert_eq!(
        fs::read(&state_path).expect("read preserved future schema"),
        future_bytes,
        "unsupported schema file bytes must stay untouched"
    );
}

// =============================================================================
// 2. `SimFs` durability protocol cut sweep + PBT + fault injection
// =============================================================================

/// **Verifies the `SimFs` durability protocol model** (`tmp -> write_all -> fsync(tmp) ->
/// rename -> fsync(dir)`) over real serialized `StageStateFile` + `glyph_wm::WmState` JSON bytes
/// under 512 B subsector tear and fault injection (`eio_at`, `short_write_at`, `space`).
///
/// Explicitly distinguishes strict dir-fsync (`sim_write_atomic_strict`) from real
/// `local_sock::write_atomic`'s best-effort dir-fsync (`sim_write_atomic_best_effort`, matching
/// `rmux-ipc/src/dir.rs:671-707`, upstream note `t615`). Real filesystem `save_stage_state` /
/// `load_stage_state_detailed` / `quarantine_corrupt_state` behavior is exercised directly by
/// [`stage_state_real_save_load_quarantine_and_guards`].
#[test]
fn stage_state_file_atomic_512b_subsector_tear_cut_sweep() {
    let (old_state, old_bytes) = realistic_stage_state(1);
    let (new_state, new_bytes) = realistic_stage_state(2);

    assert!(
        old_bytes.len() > 4096 && new_bytes.len() > 4096,
        "expected multi-kilobyte payloads (>4 KiB), got {} and {}",
        old_bytes.len(),
        new_bytes.len()
    );
    assert!(
        old_bytes.len() >= 8 * SIMFS_SECTOR && new_bytes.len() >= 8 * SIMFS_SECTOR,
        "expected payloads spanning >= 8 512 B sectors"
    );
    assert!(
        count_differing_sectors(&old_bytes, &new_bytes) >= 8,
        "expected >= 8 differing 512 B sectors between old and new StageStateFile"
    );

    let faults = SimFsFaults {
        subsector_tear: true,
        ordered_volatile: true,
        ..SimFsFaults::clean()
    };
    let seeds: Vec<u64> = (0..32).collect();

    // Exhaustive per-edge (before/after) + post-completion cut sweep across 32 seeds on the
    // strict protocol, plus 16-seed verification on the best-effort production mirror (identical
    // on clean disks when `eio_at == 0`).
    let strict_sweep = verify_stage_state_cut_sweep(
        faults,
        &seeds,
        SimWriteMode::AtomicStrictDirSync,
        &old_state,
        &old_bytes,
        &new_state,
        &new_bytes,
    );
    assert!(strict_sweep.baseline_ok);
    assert!(
        strict_sweep.passed,
        "strict StageStateFile cut sweep failed: {:?}",
        strict_sweep.first_failure
    );
    assert!(
        strict_sweep.edges >= 8,
        "expected >= 8 edges, got {}",
        strict_sweep.edges
    );

    let best_effort_sweep = verify_stage_state_cut_sweep(
        faults,
        &seeds[..16],
        SimWriteMode::AtomicBestEffortDirSync,
        &old_state,
        &old_bytes,
        &new_state,
        &new_bytes,
    );
    assert!(best_effort_sweep.baseline_ok);
    assert!(
        best_effort_sweep.passed,
        "best-effort StageStateFile cut sweep failed: {:?}",
        best_effort_sweep.first_failure
    );

    // Measure setup vs save mutating edges once for tape-driven `crash_from` PBT sweep.
    const STATE_PATH: &str = "/state/state-default.json";
    const TMP_PATH: &str = "/state/state-default.json.tmp.1.0";
    let setup_edges = {
        let mut fs = SimFs::new(faults);
        fs.arm_cut(0, false);
        fs.create_dir_all("/state").unwrap();
        fs.write_atomic(STATE_PATH, &old_bytes).unwrap();
        fs.cut_state().0
    };
    let total_edges = {
        let mut fs = SimFs::new(faults);
        fs.arm_cut(0, false);
        fs.create_dir_all("/state").unwrap();
        fs.write_atomic(STATE_PATH, &old_bytes).unwrap();
        sim_write_atomic_strict(&mut fs, STATE_PATH, TMP_PATH, &new_bytes).unwrap();
        fs.cut_state().0
    };
    let save_edges = total_edges - setup_edges;
    assert!(
        save_edges >= 5,
        "expected >= 5 save edges, got {save_edges}"
    );

    // Tape-driven `glyph_verify::pbt::check` + `fs.crash_from(&mut TapeChoice(tape))` + `ReachTracker`.
    let mut reach = ReachTracker::new();
    reach.expect(ReachKind::Always, "atomic_recovered_valid_state");
    reach.expect(ReachKind::Always, "post_complete_recovers_new");
    reach.expect(ReachKind::Sometimes, "cut_recovered_old");
    reach.expect(ReachKind::Sometimes, "cut_recovered_new");
    reach.expect(ReachKind::Sometimes, "mid_flight_cut_hit");
    reach.expect(ReachKind::Reachable, "post_completion_crash");

    let pbt_proof = check(
        &TrialOptions {
            name: "stage_state_atomic_crash_from".to_owned(),
            seed: 0x51A6_E001,
            trials: 96,
            ..TrialOptions::default()
        },
        |tape| {
            let cut_slot = tape.uint_span(0, save_edges);
            let before = tape.bool();
            let mut fs = SimFs::new(faults);
            if cut_slot == 0 {
                fs.arm_cut(0, false);
            } else {
                fs.arm_cut(setup_edges + cut_slot, before);
            }
            let finished = (|| -> SimResult<()> {
                fs.create_dir_all("/state")?;
                fs.write_atomic(STATE_PATH, &old_bytes)?;
                sim_write_atomic_strict(&mut fs, STATE_PATH, TMP_PATH, &new_bytes)?;
                Ok(())
            })()
            .is_ok();

            if cut_slot == 0 {
                reach.reachable("post_completion_crash");
            } else {
                reach.sometimes("mid_flight_cut_hit", fs.cut_state().1);
            }

            fs.crash_from(&mut TapeChoice(tape));

            let Ok(bytes) = fs.read(STATE_PATH) else {
                reach.unreachable("torn_or_missing_state");
                return false;
            };
            let Ok(parsed) = serde_json::from_slice::<StageStateFile>(&bytes) else {
                reach.unreachable("torn_or_missing_state");
                return false;
            };

            let valid = parsed == old_state || parsed == new_state;
            reach.always("atomic_recovered_valid_state", valid);
            if finished {
                let is_new = parsed == new_state;
                reach.always("post_complete_recovers_new", is_new);
                is_new
            } else {
                reach.sometimes("cut_recovered_old", parsed == old_state);
                reach.sometimes("cut_recovered_new", parsed == new_state);
                valid
            }
        },
    );
    pbt_proof.assert_ok();
    reach.assert_all();

    // Symlink target refusal in the `SimFs` mirror matches `local_sock::write_atomic`
    // (`check_replaceable`); real OS symlink refusal is verified in
    // `stage_state_real_save_load_quarantine_and_guards`.
    {
        let mut fs = SimFs::new(faults);
        fs.create_dir_all("/state").unwrap();
        fs.write_atomic("/state/real.json", &old_bytes).unwrap();
        fs.symlink("/state/real.json", STATE_PATH).unwrap();
        let err =
            sim_write_atomic_best_effort(&mut fs, STATE_PATH, TMP_PATH, &new_bytes).unwrap_err();
        assert_eq!(err.kind, SimIoKind::InvalidInput);
    }

    // Fault resilience: `eio_at` during tmp write / tmp fsync (before rename) keeps old state
    // 100% intact under both strict and best-effort dir-fsync modes.
    // Note: setup `write_atomic` is op #1; save `write_fd` is op #2, `sync(tmp)` is op #3,
    // `sync(dir)` is op #4.
    for eio_op in [2u64, 3u64] {
        for seed in 0..16u64 {
            for mode in [
                SimWriteMode::AtomicStrictDirSync,
                SimWriteMode::AtomicBestEffortDirSync,
            ] {
                let mut fs = SimFs::new(SimFsFaults {
                    eio_at: eio_op,
                    subsector_tear: true,
                    ordered_volatile: true,
                    ..SimFsFaults::clean()
                });
                fs.create_dir_all("/state").unwrap();
                fs.write_atomic(STATE_PATH, &old_bytes).unwrap();
                let err = simfs_write_with_mode(&mut fs, STATE_PATH, TMP_PATH, &new_bytes, mode)
                    .unwrap_err();
                assert_eq!(err.kind, SimIoKind::Io, "eio_at={eio_op} must fail with Io");
                fs.crash(seed);
                let recovered: StageStateFile =
                    serde_json::from_slice(&fs.read(STATE_PATH).unwrap()).expect("valid old state");
                assert_eq!(
                    recovered, old_state,
                    "pre-rename EIO (mode={mode:?}, op={eio_op}, seed={seed}) must preserve prior StageStateFile"
                );
            }
        }
    }

    // Post-rename `eio_at = 4` (on `sync(dir)`):
    // 1) Under strict dir-fsync (`sim_write_atomic_strict`), `eio_at = 4` propagates `Err(Io)`,
    //    the durable on-disk image still holds `old_bytes`, and crash recovery never tears JSON
    //    (reverting to intact `old_state` whenever the unsynced dir entry is dropped).
    let mut strict_reverted_to_old = 0usize;
    for seed in 0..16u64 {
        let mut fs = SimFs::new(SimFsFaults {
            eio_at: 4,
            subsector_tear: true,
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.create_dir_all("/state").unwrap();
        fs.write_atomic(STATE_PATH, &old_bytes).unwrap();
        let err = sim_write_atomic_strict(&mut fs, STATE_PATH, TMP_PATH, &new_bytes).unwrap_err();
        assert_eq!(err.kind, SimIoKind::Io);
        assert_eq!(
            fs.durable_snapshot().get(STATE_PATH).map(Vec::as_slice),
            Some(old_bytes.as_slice()),
            "strict dir-fsync EIO leaves prior durable state intact on disk"
        );
        fs.crash(seed);
        let recovered: StageStateFile =
            serde_json::from_slice(&fs.read(STATE_PATH).unwrap()).expect("non-torn state");
        assert!(recovered == old_state || recovered == new_state);
        if recovered == old_state {
            strict_reverted_to_old += 1;
        }
    }
    assert!(
        strict_reverted_to_old > 0,
        "expected unsynced dir-fsync EIO seeds to keep old_state intact"
    );

    // 2) Under best-effort dir-fsync (`sim_write_atomic_best_effort`, matching production
    //    `rmux-ipc/src/dir.rs:700-705`, upstream note `t615`), `eio_at = 4` on `sync(dir)` STILL
    //    returns `Ok(())`: JSON is still never torn/corrupt across crash (tmp inode was synced
    //    before rename), but crash CAN revert to the prior durable `old_state` after `Ok(())`.
    let mut best_effort_reverted_to_old = 0usize;
    for seed in 0..16u64 {
        let mut fs = SimFs::new(SimFsFaults {
            eio_at: 4,
            subsector_tear: true,
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.create_dir_all("/state").unwrap();
        fs.write_atomic(STATE_PATH, &old_bytes).unwrap();
        sim_write_atomic_best_effort(&mut fs, STATE_PATH, TMP_PATH, &new_bytes)
            .expect("best-effort dir-fsync returns Ok(()) even when sync(dir) fails with EIO");
        assert_eq!(
            fs.durable_snapshot().get(STATE_PATH).map(Vec::as_slice),
            Some(old_bytes.as_slice()),
            "durable disk still holds old_bytes when dir sync failed"
        );
        fs.crash(seed);
        let recovered: StageStateFile =
            serde_json::from_slice(&fs.read(STATE_PATH).unwrap()).expect("never corrupt/torn JSON");
        assert!(
            recovered == old_state || recovered == new_state,
            "crash after best-effort dir-fsync EIO must yield clean old or new snapshot"
        );
        if recovered == old_state {
            best_effort_reverted_to_old += 1;
        }
    }
    assert!(
        best_effort_reverted_to_old > 0,
        "best-effort dir-fsync EIO must exhibit revert-to-prior-durable-snapshot after Ok(())"
    );

    // Fault resilience: `short_write_at = 1` applies a leading `len / 2` prefix to tmp and returns
    // `Err(Io)` inside `simfs_write_all`, aborting before rename -> old state 100% intact.
    for seed in 0..16u64 {
        let mut fs = SimFs::new(SimFsFaults {
            short_write_at: 1,
            subsector_tear: true,
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.create_dir_all("/state").unwrap();
        fs.write_atomic(STATE_PATH, &old_bytes).unwrap();
        let err =
            sim_write_atomic_best_effort(&mut fs, STATE_PATH, TMP_PATH, &new_bytes).unwrap_err();
        assert_eq!(err.kind, SimIoKind::Io);
        fs.crash(seed);
        let recovered: StageStateFile =
            serde_json::from_slice(&fs.read(STATE_PATH).unwrap()).expect("valid old state");
        assert_eq!(recovered, old_state);
    }

    // Fault resilience: `space` (`NoSpace`) cannot hold old + full new tmp -> old state 100% intact.
    let tight_space = old_bytes.len() as u64 + (new_bytes.len() as u64 / 2);
    for seed in 0..16u64 {
        let mut fs = SimFs::new(SimFsFaults {
            space: tight_space,
            subsector_tear: true,
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.create_dir_all("/state").unwrap();
        fs.write_atomic(STATE_PATH, &old_bytes).unwrap();
        let err =
            sim_write_atomic_best_effort(&mut fs, STATE_PATH, TMP_PATH, &new_bytes).unwrap_err();
        assert_eq!(err.kind, SimIoKind::NoSpace);
        fs.crash(seed);
        let recovered: StageStateFile =
            serde_json::from_slice(&fs.read(STATE_PATH).unwrap()).expect("valid old state");
        assert_eq!(recovered, old_state);
    }
}

// =============================================================================
// 3. StateAutosave exact BFS + Tarjan SCC liveness + real SUT conform/refine
// =============================================================================

const AUTOSAVE_TICK_MS: u64 = 500;
const DEBOUNCE_TICKS: u8 = 2; // 2 * 500 ms = 1_000 ms == DEFAULT_AUTOSAVE_DEBOUNCE
const MAX_WAIT_TICKS: u8 = 20; // 20 * 500 ms = 10_000 ms == DEFAULT_AUTOSAVE_MAX_WAIT

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SavePhase {
    Idle,
    DueInFlight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AutosaveState {
    /// Production `StateAutosave::is_dirty()` flag.
    dirty: bool,
    /// Ground-truth whether edits remain unpersisted (must match `dirty` on healthy `StateAutosave`).
    unsaved: bool,
    /// Pending schedule `(first_age, last_age)` in `AUTOSAVE_TICK_MS` ticks, clamped at
    /// `(MAX_WAIT_TICKS, DEBOUNCE_TICKS)` (an exact bisimulation quotient of `StateAutosave`).
    schedule: Option<(u8, u8)>,
    phase: SavePhase,
}

impl AutosaveState {
    const fn is_due(self) -> bool {
        match self.schedule {
            Some((first_age, last_age)) => {
                last_age >= DEBOUNCE_TICKS || first_age >= MAX_WAIT_TICKS
            }
            None => false,
        }
    }

    const fn deadline_rem(self) -> Option<u8> {
        match self.schedule {
            Some((first_age, last_age)) => {
                let d_rem = DEBOUNCE_TICKS.saturating_sub(last_age);
                let m_rem = MAX_WAIT_TICKS.saturating_sub(first_age);
                Some(if d_rem < m_rem { d_rem } else { m_rem })
            }
            None => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum AutosaveAct {
    MarkDirty,
    Tick,
    TakeIfDue,
    SaveSucceeded,
    SaveFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutosavePred {
    ScheduledDirty,
    DueInFlight,
    Unsaved,
    Persisted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutosaveLaw {
    ClockTick,
    PollDue,
    SaveSucceeds,
}

#[derive(Clone, Copy, Debug, Default)]
struct AutosaveModel {
    bug_clear_dirty_on_take: bool,
    skip_safety_checks: bool,
}

impl Model<AutosaveState, AutosaveAct> for AutosaveModel {
    fn init(&self, out: &mut Vec<AutosaveState>) {
        out.push(AutosaveState {
            dirty: false,
            unsaved: false,
            schedule: None,
            phase: SavePhase::Idle,
        });
    }

    fn actions(&self, _state: &AutosaveState, out: &mut Vec<AutosaveAct>) {
        out.push(AutosaveAct::MarkDirty);
        out.push(AutosaveAct::Tick);
        out.push(AutosaveAct::TakeIfDue);
        out.push(AutosaveAct::SaveSucceeded);
        out.push(AutosaveAct::SaveFailed);
    }

    fn step(&self, s: &AutosaveState, a: &AutosaveAct) -> Option<AutosaveState> {
        match (s.phase, a) {
            (SavePhase::Idle, AutosaveAct::MarkDirty) => {
                let next_sched = match s.schedule {
                    Some((first_age, _)) => Some((first_age, 0)),
                    None => Some((0, 0)),
                };
                Some(AutosaveState {
                    dirty: true,
                    unsaved: true,
                    schedule: next_sched,
                    phase: SavePhase::Idle,
                })
            }
            (SavePhase::Idle, AutosaveAct::Tick) => {
                let next_sched = s.schedule.map(|(f, l)| {
                    (
                        f.saturating_add(1).min(MAX_WAIT_TICKS),
                        l.saturating_add(1).min(DEBOUNCE_TICKS),
                    )
                });
                Some(AutosaveState {
                    schedule: next_sched,
                    ..*s
                })
            }
            (SavePhase::Idle, AutosaveAct::TakeIfDue) if s.is_due() => Some(AutosaveState {
                dirty: !self.bug_clear_dirty_on_take && s.dirty,
                unsaved: s.unsaved,
                schedule: None,
                phase: SavePhase::DueInFlight,
            }),
            // Exit flush on an unscheduled dirty state (failed save waiting for exit flush).
            (SavePhase::Idle, AutosaveAct::SaveSucceeded) if s.dirty && s.schedule.is_none() => {
                Some(AutosaveState {
                    dirty: false,
                    unsaved: false,
                    schedule: None,
                    phase: SavePhase::Idle,
                })
            }
            (SavePhase::DueInFlight, AutosaveAct::SaveSucceeded) => Some(AutosaveState {
                dirty: false,
                unsaved: false,
                schedule: None,
                phase: SavePhase::Idle,
            }),
            (SavePhase::DueInFlight, AutosaveAct::SaveFailed) => Some(AutosaveState {
                dirty: s.dirty,
                unsaved: s.unsaved,
                schedule: None,
                phase: SavePhase::Idle,
            }),
            _ => None,
        }
    }

    fn check(&self, s: &AutosaveState, out: &mut Vec<FailureId>) {
        if self.skip_safety_checks {
            return;
        }
        if s.phase == SavePhase::DueInFlight && !s.dirty {
            out.push(FailureId::custom("autosave", "in_flight_cleared_dirty"));
        }
        if s.unsaved && !s.dirty {
            out.push(FailureId::custom("autosave", "failed_save_cleared_dirty"));
        }
        if s.schedule.is_some() && !s.dirty {
            out.push(FailureId::custom("autosave", "scheduled_while_clean"));
        }
        if let Some((f, l)) = s.schedule {
            if l > f || f > MAX_WAIT_TICKS || l > DEBOUNCE_TICKS {
                out.push(FailureId::custom("autosave", "age_out_of_bounds"));
            }
            let rem = s.deadline_rem().expect("scheduled deadline");
            if rem > MAX_WAIT_TICKS - f || rem > DEBOUNCE_TICKS - l {
                out.push(FailureId::custom("autosave", "deadline_exceeded_bound"));
            }
            if s.is_due() != (rem == 0) {
                out.push(FailureId::custom("autosave", "due_deadline_mismatch"));
            }
        } else if s.is_due() {
            out.push(FailureId::custom("autosave", "unscheduled_marked_due"));
        }
    }
}

impl Named<AutosaveAct> for AutosaveModel {
    fn action_name(&self, a: &AutosaveAct) -> String {
        match a {
            AutosaveAct::MarkDirty => "mark_dirty".to_owned(),
            AutosaveAct::Tick => "tick".to_owned(),
            AutosaveAct::TakeIfDue => "take_if_due".to_owned(),
            AutosaveAct::SaveSucceeded => "save_succeeded".to_owned(),
            AutosaveAct::SaveFailed => "save_failed".to_owned(),
        }
    }
}

impl Temporal<AutosaveState, AutosaveAct, AutosavePred, AutosaveLaw> for AutosaveModel {
    fn holds(&self, p: &AutosavePred, s: &AutosaveState) -> bool {
        match p {
            AutosavePred::ScheduledDirty => s.dirty && s.schedule.is_some(),
            AutosavePred::DueInFlight => s.phase == SavePhase::DueInFlight,
            AutosavePred::Unsaved => s.unsaved,
            AutosavePred::Persisted => !s.unsaved && !s.dirty,
        }
    }

    fn law(&self, a: &AutosaveAct) -> Option<AutosaveLaw> {
        match a {
            AutosaveAct::Tick => Some(AutosaveLaw::ClockTick),
            AutosaveAct::TakeIfDue => Some(AutosaveLaw::PollDue),
            AutosaveAct::SaveSucceeded => Some(AutosaveLaw::SaveSucceeds),
            AutosaveAct::MarkDirty | AutosaveAct::SaveFailed => None,
        }
    }

    fn law_bit(&self, law: &AutosaveLaw) -> u8 {
        match law {
            AutosaveLaw::ClockTick => 0,
            AutosaveLaw::PollDue => 1,
            AutosaveLaw::SaveSucceeds => 2,
        }
    }
}

/// Real `StateAutosave` driver backed by synthetic `Instant` offsets (zero real sleeps).
struct RealAutosaveSut {
    base: Instant,
    now_ticks: u64,
    first_dirty_tick: Option<u64>,
    dirty_since_tick: Option<u64>,
    auto: StateAutosave,
    unsaved: bool,
    phase: SavePhase,
    bug_clear_dirty_on_take: bool,
}

impl RealAutosaveSut {
    fn new(bug_clear_dirty_on_take: bool) -> Self {
        Self {
            base: Instant::now(),
            now_ticks: 0,
            first_dirty_tick: None,
            dirty_since_tick: None,
            auto: StateAutosave::new(),
            unsaved: false,
            phase: SavePhase::Idle,
            bug_clear_dirty_on_take,
        }
    }

    fn instant_at(&self, ticks: u64) -> Instant {
        self.base + Duration::from_millis(ticks.saturating_mul(AUTOSAVE_TICK_MS))
    }

    fn now(&self) -> Instant {
        self.instant_at(self.now_ticks)
    }

    /// Verify exact concrete `Instant` deadline & dirty invariants on the real `StateAutosave`.
    fn check_concrete_invariants(&self) -> bool {
        let obs = self.observe();
        if self.auto.is_dirty() != obs.dirty {
            return false;
        }
        match (
            self.first_dirty_tick,
            self.dirty_since_tick,
            obs.deadline_rem(),
        ) {
            (Some(ft), Some(dt), Some(rem_ticks)) => {
                let Some(dl) = self.auto.next_deadline() else {
                    return false;
                };
                let max_bound = self.instant_at(ft) + DEFAULT_AUTOSAVE_MAX_WAIT;
                let deb_bound = self.instant_at(dt) + DEFAULT_AUTOSAVE_DEBOUNCE;
                let expected_dl = max_bound.min(deb_bound);
                let now = self.now();
                let rem_dur = dl.saturating_duration_since(now);
                let expected_rem = Duration::from_millis(u64::from(rem_ticks) * AUTOSAVE_TICK_MS);
                dl == expected_dl
                    && dl <= max_bound
                    && dl <= deb_bound
                    && (dl <= now) == obs.is_due()
                    && rem_dur == expected_rem
            }
            (None, None, None) => self.auto.next_deadline().is_none(),
            _ => false,
        }
    }
}

impl Sut<AutosaveState, AutosaveAct> for RealAutosaveSut {
    fn reset(&mut self) {
        self.now_ticks = 0;
        self.first_dirty_tick = None;
        self.dirty_since_tick = None;
        self.auto = StateAutosave::new();
        self.unsaved = false;
        self.phase = SavePhase::Idle;
    }

    fn apply(&mut self, action: &AutosaveAct) -> Result<(), Refused> {
        match (self.phase, action) {
            (SavePhase::Idle, AutosaveAct::MarkDirty) => {
                let now = self.now();
                self.auto.mark_dirty(now);
                if self.first_dirty_tick.is_none() {
                    self.first_dirty_tick = Some(self.now_ticks);
                }
                self.dirty_since_tick = Some(self.now_ticks);
                self.unsaved = true;
                Ok(())
            }
            (SavePhase::Idle, AutosaveAct::Tick) => {
                self.now_ticks = self.now_ticks.saturating_add(1);
                Ok(())
            }
            (SavePhase::Idle, AutosaveAct::TakeIfDue) => {
                let now = self.now();
                if self.auto.take_if_due(now) {
                    if self.bug_clear_dirty_on_take {
                        // Mutant 5: prematurely clears `dirty = false` before save succeeds!
                        self.auto.mark_saved();
                    }
                    self.first_dirty_tick = None;
                    self.dirty_since_tick = None;
                    self.phase = SavePhase::DueInFlight;
                    Ok(())
                } else {
                    Err(Refused)
                }
            }
            (SavePhase::Idle, AutosaveAct::SaveSucceeded)
                if self.auto.is_dirty() && self.auto.next_deadline().is_none() =>
            {
                self.auto.mark_saved();
                self.first_dirty_tick = None;
                self.dirty_since_tick = None;
                self.unsaved = false;
                Ok(())
            }
            (SavePhase::DueInFlight, AutosaveAct::SaveSucceeded) => {
                self.auto.mark_saved();
                self.first_dirty_tick = None;
                self.dirty_since_tick = None;
                self.unsaved = false;
                self.phase = SavePhase::Idle;
                Ok(())
            }
            (SavePhase::DueInFlight, AutosaveAct::SaveFailed) => {
                // Intentionally do NOT call `mark_saved()`: `is_dirty()` must remain true!
                self.phase = SavePhase::Idle;
                Ok(())
            }
            _ => Err(Refused),
        }
    }

    fn observe(&self) -> AutosaveState {
        let schedule = match (self.first_dirty_tick, self.dirty_since_tick) {
            (Some(ft), Some(dt)) => {
                let f = self
                    .now_ticks
                    .saturating_sub(ft)
                    .min(u64::from(MAX_WAIT_TICKS)) as u8;
                let l = self
                    .now_ticks
                    .saturating_sub(dt)
                    .min(u64::from(DEBOUNCE_TICKS)) as u8;
                Some((f, l))
            }
            _ => None,
        };
        AutosaveState {
            dirty: self.auto.is_dirty(),
            unsaved: self.unsaved,
            schedule,
            phase: self.phase,
        }
    }
}

impl Snapshot<AutosaveState> for RealAutosaveSut {
    fn save(&self) -> AutosaveState {
        self.observe()
    }

    fn restore(&mut self, snap: AutosaveState) {
        self.reset();
        self.unsaved = snap.unsaved;
        self.phase = snap.phase;
        if let Some((f, l)) = snap.schedule {
            self.auto.mark_dirty(self.base);
            let since_tick = u64::from(f.saturating_sub(l));
            if since_tick > 0 {
                self.auto.mark_dirty(self.instant_at(since_tick));
            }
            self.first_dirty_tick = Some(0);
            self.dirty_since_tick = Some(since_tick);
            self.now_ticks = u64::from(f);
        } else if snap.dirty {
            self.auto.mark_dirty(self.base);
            let due = self.auto.take_if_due(self.base + DEFAULT_AUTOSAVE_DEBOUNCE);
            debug_assert!(due);
            self.now_ticks = u64::from(DEBOUNCE_TICKS);
        }
    }
}

/// **Combines abstract spec verification with real `StateAutosave` SUT conformance/refinement:**
/// exhaustively explores the 63-state `AutosaveModel` quotient (BFS safety + Tarjan SCC liveness
/// under Weak/Strong fairness), then drives the **real production `StateAutosave`** step-for-step
/// across every explored state and transition via `conform` and `refine_out` using synthetic
/// `Instant` offsets (zero real sleeps).
#[test]
fn stage_state_autosave_bfs_liveness_and_sut_refinement() {
    assert_eq!(
        Duration::from_millis(u64::from(DEBOUNCE_TICKS) * AUTOSAVE_TICK_MS),
        DEFAULT_AUTOSAVE_DEBOUNCE
    );
    assert_eq!(
        Duration::from_millis(u64::from(MAX_WAIT_TICKS) * AUTOSAVE_TICK_MS),
        DEFAULT_AUTOSAVE_MAX_WAIT
    );

    let sp = spec(AutosaveModel::default());
    let space = sp.explore(&ExploreOptions {
        name: "state_autosave_bfs".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });
    assert!(space.is_exhausted());
    assert_eq!(space.states_len(), 63);

    // Liveness 1 (pure Weak fairness): every scheduled dirty state eventually becomes due
    // (`take_if_due() == true`) within `max_wait`, even under continuous `MarkDirty` edits!
    sp.liveness_of(
        &space,
        &[Property::LeadsTo {
            trigger: AutosavePred::ScheduledDirty,
            response: AutosavePred::DueInFlight,
        }],
        &[
            Fairness::Weak {
                law: AutosaveLaw::ClockTick,
            },
            Fairness::Weak {
                law: AutosaveLaw::PollDue,
            },
        ],
        &LivenessOptions {
            name: "state_autosave_due_within_max_wait".to_owned(),
        },
    );

    // Liveness 2: if clock ticks & due polling are weakly fair and saves fairly succeed
    // (Strong fairness on `SaveSucceeds`, since disk saves are attempted intermittently across
    // retry cycles), EVERY dirty/unsaved state returns to clean persisted quiescence.
    sp.liveness_of(
        &space,
        &[Property::LeadsTo {
            trigger: AutosavePred::Unsaved,
            response: AutosavePred::Persisted,
        }],
        &[
            Fairness::Weak {
                law: AutosaveLaw::ClockTick,
            },
            Fairness::Weak {
                law: AutosaveLaw::PollDue,
            },
            Fairness::Strong {
                law: AutosaveLaw::SaveSucceeds,
            },
        ],
        &LivenessOptions {
            name: "state_autosave_returns_clean".to_owned(),
        },
    );

    // Counterfactual check: without Strong fairness on `SaveSucceeds`, an adversarial disk that
    // fails every single save forever yields a genuine `SaveFailed` lasso!
    let persistent_disk_fail = sp.try_liveness_of(
        &space,
        &[Property::LeadsTo {
            trigger: AutosavePred::Unsaved,
            response: AutosavePred::Persisted,
        }],
        &[
            Fairness::Weak {
                law: AutosaveLaw::ClockTick,
            },
            Fairness::Weak {
                law: AutosaveLaw::PollDue,
            },
        ],
        &LivenessOptions {
            name: "state_autosave_unfair_disk_lasso".to_owned(),
        },
    );
    assert!(
        persistent_disk_fail.is_violated(),
        "expected unfair SaveFailed cycle without SaveSucceeds fairness"
    );

    // Exact step-for-step SUT conformance (`conform`) and snapshot refinement (`refine_out`)
    // directly driving the REAL `StateAutosave` with synthetic `Instant` offsets.
    let mut sut = RealAutosaveSut::new(false);
    sp.conform(
        &space,
        &mut sut,
        &ConformOptions {
            name: "state_autosave_conform".to_owned(),
            ..ConformOptions::default()
        },
    );
    sp.refine_out(
        &space,
        &mut sut,
        &RefineOptions {
            name: "state_autosave_refine".to_owned(),
            ..RefineOptions::default()
        },
        |obs| *obs,
        |before, act, real_sut| {
            let timing_ok = match act {
                AutosaveAct::TakeIfDue => before.is_due(),
                AutosaveAct::SaveFailed => real_sut.auto.is_dirty(),
                _ => true,
            };
            timing_ok && real_sut.check_concrete_invariants()
        },
    );
}

// =============================================================================
// 4. Real `match_restored_windows` + `read_groups` PBT (completeness & isolation)
// =============================================================================

/// Independent greedy reference oracle for [`match_restored_windows`] on non-canonicalized paths:
/// iterates saved bindings in order (skipping duplicate `binding.window_id` and `Ephemeral`),
/// claiming the first unclaimed live terminal with exact `(group, termd_id)` or the first
/// unclaimed live repo with exact `path`.
fn reference_match_restored_windows(
    saved: &StageStateFile,
    live_terminals: &[(WindowId, String, String)],
    live_repos: &[(WindowId, PathBuf)],
) -> BTreeMap<WindowId, WindowId> {
    let mut expected = BTreeMap::new();
    let mut claimed = BTreeSet::new();
    for binding in &saved.bindings {
        if expected.contains_key(&binding.window_id) {
            continue;
        }
        let matched = match &binding.kind {
            WindowBindingKind::Terminal {
                termd_id, ns, host, ..
            } => ns.as_deref().and_then(|g| {
                let want_group = match host.as_deref() {
                    Some(h) => format!("{g}@{h}"),
                    None => g.to_owned(),
                };
                live_terminals
                    .iter()
                    .find(|(lid, lg, tid)| {
                        !claimed.contains(lid) && lg == &want_group && tid == termd_id
                    })
                    .map(|(lid, _, _)| *lid)
            }),
            WindowBindingKind::Repo3D { path, .. } => live_repos
                .iter()
                .find(|(lid, lp)| !claimed.contains(lid) && lp == path)
                .map(|(lid, _)| *lid),
            WindowBindingKind::Ephemeral { .. } => None,
        };
        if let Some(lid) = matched {
            claimed.insert(lid);
            expected.insert(binding.window_id, lid);
        }
    }
    expected
}

#[derive(Clone, Debug)]
struct MatchScenario {
    saved_ns: String,
    bindings: Vec<WindowBinding>,
    legacy_indices: BTreeSet<WindowId>,
    live_terminals: Vec<(WindowId, String, String)>,
    live_repos: Vec<(WindowId, PathBuf)>,
}

fn gen_match_scenario(tape: &mut Tape) -> MatchScenario {
    const NAMESPACES: [&str; 3] = ["default", "work", "ops"];
    const HOSTS: [&str; 2] = ["peer-a", "peer-b"];
    const TERM_IDS: [&str; 4] = ["term-0", "term-1", "term-2", "term-3"];
    const REPO_PATHS: [&str; 4] = [
        "/sim-nonexistent/repo-a",
        "/sim-nonexistent/repo-b",
        "/sim-nonexistent/repo-c",
        "/sim-nonexistent/repo-d",
    ];

    let saved_ns = NAMESPACES[tape.pick(NAMESPACES.len() as u64) as usize].to_owned();

    let mut next_saved_id = 1u64;
    let mut legacy_indices = BTreeSet::new();
    let bindings = tape.vec(8, |t| {
        let wid = WindowId(next_saved_id);
        next_saved_id += 1;
        let kind = match t.pick(4) {
            // Local explicit-ns terminal.
            0 => WindowBindingKind::Terminal {
                termd_id: TERM_IDS[t.pick(TERM_IDS.len() as u64) as usize].to_owned(),
                title: "local".to_owned(),
                ns: Some(NAMESPACES[t.pick(NAMESPACES.len() as u64) as usize].to_owned()),
                host: None,
            },
            // Legacy local terminal (`ns: None, host: None`) resolved by `read_groups()`.
            1 => {
                legacy_indices.insert(wid);
                WindowBindingKind::Terminal {
                    termd_id: TERM_IDS[t.pick(TERM_IDS.len() as u64) as usize].to_owned(),
                    title: "legacy".to_owned(),
                    ns: None,
                    host: None,
                }
            }
            // Remote terminal (`host: Some(...)`, with explicit or missing `ns`).
            2 => {
                let ns = if t.pick(4) == 0 {
                    None
                } else {
                    Some(NAMESPACES[t.pick(NAMESPACES.len() as u64) as usize].to_owned())
                };
                WindowBindingKind::Terminal {
                    termd_id: TERM_IDS[t.pick(TERM_IDS.len() as u64) as usize].to_owned(),
                    title: "remote".to_owned(),
                    ns,
                    host: Some(HOSTS[t.pick(HOSTS.len() as u64) as usize].to_owned()),
                }
            }
            // Repo3D or Ephemeral.
            _ => {
                if t.bool() {
                    WindowBindingKind::Repo3D {
                        path: PathBuf::from(REPO_PATHS[t.pick(REPO_PATHS.len() as u64) as usize]),
                        title: "repo".to_owned(),
                    }
                } else {
                    WindowBindingKind::Ephemeral {
                        app_id: "glyph.ephemeral".to_owned(),
                        title: "ephemeral".to_owned(),
                    }
                }
            }
        };
        WindowBinding {
            window_id: wid,
            kind,
        }
    });

    let mut next_live_term = 100u64;
    let live_terminals = tape.vec(8, |t| {
        let wid = WindowId(next_live_term);
        next_live_term += 1;
        let ns = NAMESPACES[t.pick(NAMESPACES.len() as u64) as usize];
        let group = match t.pick(3) {
            0 => ns.to_owned(),
            1 => format!("{ns}@{}", HOSTS[0]),
            _ => format!("{ns}@{}", HOSTS[1]),
        };
        let tid = TERM_IDS[t.pick(TERM_IDS.len() as u64) as usize].to_owned();
        (wid, group, tid)
    });

    let mut next_live_repo = 200u64;
    let live_repos = tape.vec(5, |t| {
        let wid = WindowId(next_live_repo);
        next_live_repo += 1;
        let path = PathBuf::from(REPO_PATHS[t.pick(REPO_PATHS.len() as u64) as usize]);
        (wid, path)
    });

    MatchScenario {
        saved_ns,
        bindings,
        legacy_indices,
        live_terminals,
        live_repos,
    }
}

/// **Drives real `state_store` production code** (`StageStateFile::read_groups` and
/// `match_restored_windows`) under ShortLex PBT, checking full soundness + completeness against
/// [`reference_match_restored_windows`], exact before/after `read_groups()` remote `ns`
/// preservation, bijection/namespace/host isolation, and ShortLex shrinking + `bt1_` token replay.
#[test]
fn match_restored_windows_pbt_bijection_and_isolation() {
    let empty_wm = WmState::new().snapshot();

    // Deterministic regression guards for remote `read_groups()` preservation (`ns: None` stays
    // `None`, `ns: Some("custom")` stays `Some("custom")`), duplicate `binding.window_id`, and
    // matching live terminals beyond index 2.
    {
        let mut det = StageStateFile::new(
            "default",
            empty_wm.clone(),
            vec![
                WindowBinding {
                    window_id: WindowId(1),
                    kind: WindowBindingKind::Terminal {
                        termd_id: "t-remote-none".to_owned(),
                        title: "remote-none".to_owned(),
                        ns: None,
                        host: Some("peer-a".to_owned()),
                    },
                },
                WindowBinding {
                    window_id: WindowId(2),
                    kind: WindowBindingKind::Terminal {
                        termd_id: "t-remote-custom".to_owned(),
                        title: "remote-custom".to_owned(),
                        ns: Some("custom".to_owned()),
                        host: Some("peer-a".to_owned()),
                    },
                },
                // Duplicate `window_id: WindowId(2)` must be ignored after WindowId(2) matches.
                WindowBinding {
                    window_id: WindowId(2),
                    kind: WindowBindingKind::Terminal {
                        termd_id: "t-dup-ignored".to_owned(),
                        title: "dup".to_owned(),
                        ns: Some("default".to_owned()),
                        host: None,
                    },
                },
                WindowBinding {
                    window_id: WindowId(3),
                    kind: WindowBindingKind::Terminal {
                        termd_id: "t-index-3".to_owned(),
                        title: "local-legacy".to_owned(),
                        ns: None,
                        host: None,
                    },
                },
            ],
        );
        let before = det.bindings.clone();
        det.read_groups();
        // Remote `ns: None` stays `None`; remote `ns: Some("custom")` stays `Some("custom")`.
        assert_eq!(det.bindings[0], before[0]);
        assert_eq!(det.bindings[1], before[1]);
        assert!(matches!(
            &det.bindings[0].kind,
            WindowBindingKind::Terminal {
                ns: None,
                host: Some(h),
                ..
            } if h == "peer-a"
        ));
        assert!(matches!(
            &det.bindings[1].kind,
            WindowBindingKind::Terminal {
                ns: Some(g),
                host: Some(h),
                ..
            } if g == "custom" && h == "peer-a"
        ));
        // Local legacy entry receives the file's namespace.
        assert!(matches!(
            &det.bindings[3].kind,
            WindowBindingKind::Terminal {
                ns: Some(g),
                host: None,
                ..
            } if g == "default"
        ));

        let live_terms = vec![
            (
                WindowId(100),
                "default@peer-a".to_owned(),
                "t-remote-none".to_owned(),
            ),
            (
                WindowId(101),
                "default".to_owned(),
                "t-dup-ignored".to_owned(),
            ),
            (
                WindowId(102),
                "custom@peer-a".to_owned(),
                "t-remote-custom".to_owned(),
            ),
            (WindowId(103), "default".to_owned(), "t-index-3".to_owned()),
        ];
        let remap = match_restored_windows(&det, &live_terms, &[]);
        let expected = reference_match_restored_windows(&det, &live_terms, &[]);
        assert_eq!(remap, expected);
        assert_eq!(remap.get(&WindowId(1)), None);
        assert_eq!(remap.get(&WindowId(2)), Some(&WindowId(102)));
        assert_eq!(remap.get(&WindowId(3)), Some(&WindowId(103)));
    }

    let mut reach = ReachTracker::new();
    reach.expect(ReachKind::Always, "bijection_unique_live_targets");
    reach.expect(ReachKind::Always, "mapped_saved_exists");
    reach.expect(ReachKind::Always, "mapped_live_exists");
    reach.expect(ReachKind::Always, "terminal_namespace_and_host_isolated");
    reach.expect(ReachKind::Always, "legacy_none_ns_bound_to_file_namespace");
    reach.expect(ReachKind::Always, "remote_ns_preserved_by_read_groups");
    reach.expect(ReachKind::Always, "matches_reference_oracle");
    reach.expect(ReachKind::Always, "ephemeral_never_remapped");
    reach.expect(ReachKind::Always, "repo_matches_exact_path");
    reach.expect(ReachKind::Sometimes, "matched_local_terminal");
    reach.expect(ReachKind::Sometimes, "matched_remote_terminal");
    reach.expect(ReachKind::Sometimes, "matched_legacy_terminal");
    reach.expect(ReachKind::Sometimes, "matched_live_terminal_beyond_index_2");
    reach.expect(ReachKind::Sometimes, "matched_repo3d");
    reach.expect(ReachKind::Sometimes, "preserved_remote_none_ns");
    reach.expect(ReachKind::Sometimes, "preserved_remote_explicit_ns");
    reach.expect(ReachKind::Sometimes, "blocked_local_vs_remote_collision");
    reach.expect(ReachKind::Sometimes, "blocked_cross_ns_collision");
    reach.expect(ReachKind::Sometimes, "blocked_duplicate_saved_claim");
    reach.expect(ReachKind::Sometimes, "ignored_ephemeral_binding");

    let proof = check(
        &TrialOptions {
            name: "match_restored_windows_pbt".to_owned(),
            seed: 0xB1EC_7001,
            trials: 256,
            ..TrialOptions::default()
        },
        |tape| {
            let sc = gen_match_scenario(tape);
            let mut state =
                StageStateFile::new(sc.saved_ns.clone(), empty_wm.clone(), sc.bindings.clone());
            let bindings_before = state.bindings.clone();
            state.read_groups();

            // Verify BEFORE and AFTER `read_groups()`:
            // - legacy local (`ns: None, host: None`) entries become `Some(state.namespace)`,
            // - explicit local (`ns: Some(x), host: None`) entries keep `Some(x)`,
            // - every remote entry (`host: Some(_)`) keeps its EXACT original `ns` (`None` stays
            //   `None`, `Some(x)` stays `Some(x)`).
            let mut legacy_ok = true;
            let mut remote_ns_ok = true;
            for (before, after) in bindings_before.iter().zip(&state.bindings) {
                match (&before.kind, &after.kind) {
                    (
                        WindowBindingKind::Terminal {
                            ns: ns_before,
                            host: Some(h_before),
                            ..
                        },
                        WindowBindingKind::Terminal {
                            ns: ns_after,
                            host: Some(h_after),
                            ..
                        },
                    ) => {
                        if ns_before != ns_after || h_before != h_after {
                            remote_ns_ok = false;
                        }
                        if ns_before.is_none() {
                            reach.sometimes("preserved_remote_none_ns", ns_after.is_none());
                        } else {
                            reach.sometimes("preserved_remote_explicit_ns", ns_after == ns_before);
                        }
                    }
                    (
                        WindowBindingKind::Terminal {
                            ns: None,
                            host: None,
                            ..
                        },
                        WindowBindingKind::Terminal {
                            ns: ns_after,
                            host: None,
                            ..
                        },
                    ) => {
                        if ns_after.as_deref() != Some(sc.saved_ns.as_str()) {
                            legacy_ok = false;
                        }
                    }
                    (
                        WindowBindingKind::Terminal {
                            ns: Some(ns_before),
                            host: None,
                            ..
                        },
                        WindowBindingKind::Terminal {
                            ns: ns_after,
                            host: None,
                            ..
                        },
                    ) => {
                        if ns_after.as_deref() != Some(ns_before.as_str()) {
                            legacy_ok = false;
                        }
                    }
                    (b, a) => {
                        if b != a {
                            legacy_ok = false;
                            remote_ns_ok = false;
                        }
                    }
                }
            }
            reach.always("legacy_none_ns_bound_to_file_namespace", legacy_ok);
            reach.always("remote_ns_preserved_by_read_groups", remote_ns_ok);

            let remap = match_restored_windows(&state, &sc.live_terminals, &sc.live_repos);
            let expected_remap =
                reference_match_restored_windows(&state, &sc.live_terminals, &sc.live_repos);
            let oracle_matches = remap == expected_remap;
            reach.always("matches_reference_oracle", oracle_matches);

            let saved_by_id: BTreeMap<WindowId, &WindowBindingKind> = state
                .bindings
                .iter()
                .map(|b| (b.window_id, &b.kind))
                .collect();
            let live_term_by_id: BTreeMap<WindowId, (usize, &str, &str)> = sc
                .live_terminals
                .iter()
                .enumerate()
                .map(|(idx, (w, g, tid))| (*w, (idx, g.as_str(), tid.as_str())))
                .collect();
            let live_repo_by_id: BTreeMap<WindowId, &PathBuf> =
                sc.live_repos.iter().map(|(w, p)| (*w, p)).collect();

            // 1. Strict 1-to-1 bijection (unique live targets).
            let mut seen_live = BTreeSet::new();
            let mut unique_live = true;
            let mut all_saved_exist = true;
            let mut all_live_exist = true;
            let mut term_isolated = true;
            let mut no_ephemeral = true;
            let mut repo_exact = true;

            for (&saved_wid, &live_wid) in &remap {
                if !seen_live.insert(live_wid) {
                    unique_live = false;
                }
                let Some(kind) = saved_by_id.get(&saved_wid) else {
                    all_saved_exist = false;
                    continue;
                };
                match kind {
                    WindowBindingKind::Terminal {
                        termd_id, ns, host, ..
                    } => {
                        let Some(&(live_idx, lgroup, ltid)) = live_term_by_id.get(&live_wid) else {
                            all_live_exist = false;
                            continue;
                        };
                        if live_idx >= 2 {
                            reach.sometimes("matched_live_terminal_beyond_index_2", true);
                        }
                        let expected_group = ns.as_deref().map(|g| match host.as_deref() {
                            Some(h) => format!("{g}@{h}"),
                            None => g.to_owned(),
                        });
                        if ltid != termd_id.as_str() || expected_group.as_deref() != Some(lgroup) {
                            term_isolated = false;
                        }
                        if host.is_none() && lgroup.contains('@') {
                            term_isolated = false;
                        }
                        if sc.legacy_indices.contains(&saved_wid) {
                            reach.sometimes("matched_legacy_terminal", true);
                            if lgroup != sc.saved_ns {
                                term_isolated = false;
                            }
                        } else if host.is_some() {
                            reach.sometimes("matched_remote_terminal", true);
                        } else {
                            reach.sometimes("matched_local_terminal", true);
                        }
                    }
                    WindowBindingKind::Repo3D { path, .. } => {
                        let Some(&lpath) = live_repo_by_id.get(&live_wid) else {
                            all_live_exist = false;
                            continue;
                        };
                        if lpath != path {
                            repo_exact = false;
                        }
                        reach.sometimes("matched_repo3d", true);
                    }
                    WindowBindingKind::Ephemeral { .. } => {
                        no_ephemeral = false;
                    }
                }
            }

            // Record negative-path coverage (collisions actually probed and isolated!).
            let mut term_key_counts: BTreeMap<(Option<String>, Option<String>, String), usize> =
                BTreeMap::new();
            for b in &state.bindings {
                match &b.kind {
                    WindowBindingKind::Ephemeral { .. } => {
                        reach.sometimes(
                            "ignored_ephemeral_binding",
                            !remap.contains_key(&b.window_id),
                        );
                    }
                    WindowBindingKind::Terminal {
                        termd_id,
                        ns: Some(g),
                        host: None,
                        ..
                    } => {
                        *term_key_counts
                            .entry((Some(g.clone()), None, termd_id.clone()))
                            .or_default() += 1;
                        let has_remote_same_id = sc.live_terminals.iter().any(|(_, lg, ltid)| {
                            ltid == termd_id && lg.starts_with(&format!("{g}@"))
                        });
                        if has_remote_same_id && !remap.contains_key(&b.window_id) {
                            reach.sometimes("blocked_local_vs_remote_collision", true);
                        }
                        let has_other_ns_same_id = sc
                            .live_terminals
                            .iter()
                            .any(|(_, lg, ltid)| ltid == termd_id && !lg.contains('@') && lg != g);
                        if has_other_ns_same_id && !remap.contains_key(&b.window_id) {
                            reach.sometimes("blocked_cross_ns_collision", true);
                        }
                    }
                    _ => {}
                }
            }
            for ((ns, _, tid), count) in term_key_counts {
                if count >= 2 {
                    let live_matching = sc
                        .live_terminals
                        .iter()
                        .filter(|(_, lg, ltid)| Some(lg.as_str()) == ns.as_deref() && ltid == &tid)
                        .count();
                    if live_matching == 1 {
                        reach.sometimes("blocked_duplicate_saved_claim", true);
                    }
                }
            }

            reach.always("bijection_unique_live_targets", unique_live);
            reach.always("mapped_saved_exists", all_saved_exist);
            reach.always("mapped_live_exists", all_live_exist);
            reach.always("terminal_namespace_and_host_isolated", term_isolated);
            reach.always("ephemeral_never_remapped", no_ephemeral);
            reach.always("repo_matches_exact_path", repo_exact);

            legacy_ok
                && remote_ns_ok
                && oracle_matches
                && unique_live
                && all_saved_exist
                && all_live_exist
                && term_isolated
                && no_ephemeral
                && repo_exact
        },
    );
    proof.assert_ok();
    reach.assert_all();

    // Verify ShortLex shrinking + strict `bt1_` token replay over the same generator using a
    // deliberate bug (forgetting to call `read_groups()` before `match_restored_windows`).
    let shrunk = check(
        &TrialOptions {
            name: "missing_read_groups_shrink".to_owned(),
            seed: 0xB1EC_7002,
            trials: 128,
            shrink_replays: 512,
            ..TrialOptions::default()
        },
        |tape| {
            let sc = gen_match_scenario(tape);
            let mut with_groups =
                StageStateFile::new(sc.saved_ns.clone(), empty_wm.clone(), sc.bindings.clone());
            with_groups.read_groups();
            let without_groups = StageStateFile::new(sc.saved_ns, empty_wm.clone(), sc.bindings);
            match_restored_windows(&with_groups, &sc.live_terminals, &sc.live_repos)
                == match_restored_windows(&without_groups, &sc.live_terminals, &sc.live_repos)
        },
    );
    let Proof::Violated {
        witness: Witness::Tape(tw),
        ..
    } = shrunk
    else {
        panic!("expected missing read_groups() counterexample, got {shrunk:?}");
    };
    assert!(tw.token.starts_with("bt1_"));
    // Minimal counterexample: 1 saved legacy terminal + 1 live terminal + 0 live repos!
    let mut replay_tape = Tape::replaying_strict(tw.draws.clone());
    let min_sc = gen_match_scenario(&mut replay_tape);
    assert_eq!(replay_tape.check_exact(), None);
    assert_eq!(
        min_sc.bindings.len(),
        1,
        "ShortLex should shrink to 1 binding"
    );
    assert_eq!(
        min_sc.live_terminals.len(),
        1,
        "ShortLex should shrink to 1 live terminal"
    );
    assert!(
        min_sc.live_repos.is_empty(),
        "ShortLex should shrink unused live_repos to 0"
    );
    // Strict `bt1_` token replay reproduces the exact violation.
    let replayed = check(
        &TrialOptions {
            name: "missing_read_groups_shrink".to_owned(),
            replay: tw.token,
            ..TrialOptions::default()
        },
        |tape| {
            let sc = gen_match_scenario(tape);
            let mut with_groups =
                StageStateFile::new(sc.saved_ns.clone(), empty_wm.clone(), sc.bindings.clone());
            with_groups.read_groups();
            let without_groups = StageStateFile::new(sc.saved_ns, empty_wm.clone(), sc.bindings);
            match_restored_windows(&with_groups, &sc.live_terminals, &sc.live_repos)
                == match_restored_windows(&without_groups, &sc.live_terminals, &sc.live_repos)
        },
    );
    assert!(replayed.is_violated());
}

// =============================================================================
// 5. Fail-first oracle break gate (`SimFs` protocol & `StateAutosave` mutants)
// =============================================================================

fn cut_sweep_to_proof(suite: &str, op: &str, res: &CutSweepResult) -> Proof<String> {
    if res.passed {
        return Proof::Sampled {
            accepted: res.checks,
            rejected: 0,
        };
    }
    let (edge, before, seed, msg) = res
        .first_failure
        .clone()
        .unwrap_or_else(|| (0, false, 0, "unknown cut sweep failure".to_owned()));
    let label = if msg.starts_with("stale_after_ok:") {
        "stale_after_ok"
    } else if msg.starts_with("corrupt_or_torn_json:") {
        "corrupt_or_torn_json"
    } else {
        "other_durability_failure"
    };
    Proof::Violated {
        id: FailureId::in_suite(suite, op, FailureKind::Custom(label.to_owned())),
        detail: format!("edge={edge} before={before} seed={seed}: {msg}"),
        witness: Witness::Trace {
            steps: vec![format!("cut(edge={edge}, before={before}, seed={seed})")],
            root: Some(0),
        },
        secondary: Vec::new(),
    }
}

/// **Oracle sensitivity break gate (protocol models + real `StateAutosave` driver):**
/// proves our `SimFs` durability oracle catches 4 protocol mutants (`InPlaceOverwrite`,
/// `MissingTmpFsync`, `MissingDirFsync`, `OrderedOnly`) and proves our BFS/liveness/conform
/// oracles catch a premature-dirty-clear bug in `AutosaveModel` (5a/5b) and in the real
/// `StateAutosave` SUT driver (5c).
#[test]
fn crash_durability_break_gate_mutations() {
    let (old_state, old_bytes) = realistic_stage_state(1);
    let (new_state, new_bytes) = realistic_stage_state(2);
    let faults = SimFsFaults {
        subsector_tear: true,
        ordered_volatile: true,
        ..SimFsFaults::clean()
    };
    let seeds: Vec<u64> = (0..16).collect();

    // Mutant 1: in-place `StageStateFile` overwrite (`write_fd` directly to `state.json`).
    let m1_sweep = verify_stage_state_cut_sweep(
        faults,
        &seeds,
        SimWriteMode::InPlaceOverwrite,
        &old_state,
        &old_bytes,
        &new_state,
        &new_bytes,
    );
    let m1_first = m1_sweep
        .first_failure
        .as_ref()
        .expect("mutant 1 must fail mid-flight");
    assert!(
        m1_first.0 > 0,
        "in-place overwrite should fail on a mid-flight cut edge, got {m1_first:?}"
    );
    let m1_proof = cut_sweep_to_proof("break_gate", "stage_state_cut_sweep", &m1_sweep);

    // Mutant 2: missing `fsync(tmp)` before `rename`.
    let m2_sweep = verify_stage_state_cut_sweep(
        faults,
        &seeds,
        SimWriteMode::MissingTmpFsync,
        &old_state,
        &old_bytes,
        &new_state,
        &new_bytes,
    );
    let m2_proof = cut_sweep_to_proof("break_gate", "stage_state_cut_sweep", &m2_sweep);

    // Mutant 3: missing `fsync(parent_dir)` after `rename` -> reverts to stale state post-Ok.
    let m3_sweep = verify_stage_state_cut_sweep(
        faults,
        &seeds,
        SimWriteMode::MissingDirFsync,
        &old_state,
        &old_bytes,
        &new_state,
        &new_bytes,
    );
    let m3_first = m3_sweep
        .first_failure
        .as_ref()
        .expect("mutant 3 must fail post-completion");
    assert_eq!(
        (m3_first.0, m3_first.1),
        (0, true),
        "missing dir fsync must fail on post-completion crash"
    );
    let m3_proof = cut_sweep_to_proof("break_gate", "stage_state_cut_sweep", &m3_sweep);

    // Mutant 4: `SyncMode::Ordered` without final `Stable` sync under `ordered_volatile: true`.
    let m4_sweep = verify_stage_state_cut_sweep(
        faults,
        &seeds,
        SimWriteMode::OrderedOnly,
        &old_state,
        &old_bytes,
        &new_state,
        &new_bytes,
    );
    let m4_first = m4_sweep
        .first_failure
        .as_ref()
        .expect("mutant 4 must fail post-completion");
    assert_eq!(
        (m4_first.0, m4_first.1),
        (0, true),
        "ordered-only sync must fail on post-completion crash"
    );
    let m4_proof = cut_sweep_to_proof("break_gate", "stage_state_cut_sweep", &m4_sweep);

    // Mutant 5a: `StateAutosave` clearing `dirty = false` inside `take_if_due` caught by BFS safety.
    let m5_bfs_spec = spec(AutosaveModel {
        bug_clear_dirty_on_take: true,
        skip_safety_checks: false,
    });
    let m5_bfs = m5_bfs_spec.try_explore(&ExploreOptions {
        name: "mutant_autosave_bfs".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });

    // Mutant 5b: same bug caught by Tarjan SCC liveness (`Unsaved ~> Persisted` fails after SaveFailed).
    let m5_live_spec = spec(AutosaveModel {
        bug_clear_dirty_on_take: true,
        skip_safety_checks: true,
    });
    let m5_live_space = m5_live_spec.explore(&ExploreOptions {
        name: "mutant_autosave_live_space".to_owned(),
        ..ExploreOptions::default()
    });
    let m5_liveness = m5_live_spec.try_liveness_of(
        &m5_live_space,
        &[Property::LeadsTo {
            trigger: AutosavePred::Unsaved,
            response: AutosavePred::Persisted,
        }],
        &[
            Fairness::Weak {
                law: AutosaveLaw::ClockTick,
            },
            Fairness::Weak {
                law: AutosaveLaw::PollDue,
            },
            Fairness::Strong {
                law: AutosaveLaw::SaveSucceeds,
            },
        ],
        &LivenessOptions {
            name: "mutant_autosave_liveness".to_owned(),
        },
    );

    // Mutant 5c: same bug on real `StateAutosave` SUT caught by `conform` / `refine` against clean spec.
    let clean_spec = spec(AutosaveModel::default());
    let clean_space = clean_spec.explore(&ExploreOptions {
        name: "clean_autosave_space".to_owned(),
        ..ExploreOptions::default()
    });
    let mut buggy_sut = RealAutosaveSut::new(true);
    let m5_conform = clean_spec.try_conform(
        &clean_space,
        &mut buggy_sut,
        &ConformOptions {
            name: "mutant_autosave_conform".to_owned(),
            ..ConformOptions::default()
        },
    );

    let verdicts = [
        breaks(
            "mutant_1_in_place_stage_state_overwrite",
            &m1_proof,
            BreakOptions::default()
                .op("stage_state_cut_sweep")
                .kind(FailureKind::Custom("corrupt_or_torn_json".to_owned())),
        ),
        breaks(
            "mutant_2_missing_tmp_fsync_before_rename",
            &m2_proof,
            BreakOptions::default()
                .op("stage_state_cut_sweep")
                .kind(FailureKind::Custom("corrupt_or_torn_json".to_owned())),
        ),
        breaks(
            "mutant_3_missing_parent_dir_fsync_after_rename",
            &m3_proof,
            BreakOptions::default()
                .op("stage_state_cut_sweep")
                .kind(FailureKind::Custom("stale_after_ok".to_owned())),
        ),
        breaks(
            "mutant_4_ordered_sync_without_stable",
            &m4_proof,
            BreakOptions::default()
                .op("stage_state_cut_sweep")
                .kind(FailureKind::Custom("stale_after_ok".to_owned())),
        ),
        breaks(
            "mutant_5a_autosave_clears_dirty_in_take_if_due_bfs",
            &m5_bfs.verdict,
            BreakOptions::default()
                .op("autosave")
                .kind(FailureKind::Custom("in_flight_cleared_dirty".to_owned())),
        ),
        breaks(
            "mutant_5b_autosave_clears_dirty_in_take_if_due_liveness",
            &m5_liveness,
            BreakOptions::default().op("~>").kind(FailureKind::Liveness),
        ),
        breaks(
            "mutant_5c_autosave_clears_dirty_in_take_if_due_conform",
            &m5_conform,
            BreakOptions::default()
                .op("take_if_due")
                .kind(FailureKind::ConformDrift),
        ),
    ];
    assert_all_break(&verdicts);
}
