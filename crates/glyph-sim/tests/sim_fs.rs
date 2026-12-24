//! Comprehensive integration tests for `glyph_sim::fs` (`SimFs`).

use glyph_sim::env::SimTape;
use glyph_sim::error::{SimIoKind, SimResult};
use glyph_sim::fs::{
    run_cut_sweep, FileKind, FlockMode, OpenHow, SimFs, SimFsFaults, SyncMode,
    SIMFS_MAX_FILE_BYTES, SIMFS_SECTOR,
};

fn put_file(fs: &mut SimFs, path: &str, how: OpenHow, bytes: &[u8], flush: bool) -> SimResult<()> {
    let fd = fs.open(path, how)?;
    let res = (|| -> SimResult<()> {
        if !bytes.is_empty() {
            fs.write_fd(fd, bytes)?;
        }
        if flush {
            fs.sync(fd)?;
        }
        Ok(())
    })();
    let close_res = fs.close(fd);
    res?;
    close_res
}

fn sync_dir(fs: &mut SimFs, dir: &str) -> SimResult<()> {
    let fd = fs.open(dir, OpenHow::dir())?;
    let res = fs.sync(fd);
    let close_res = fs.close(fd);
    res?;
    close_res
}

fn sector_uniform_byte(buf: &[u8], sector: usize) -> Option<u8> {
    let lo = sector * SIMFS_SECTOR;
    let first = buf[lo];
    if buf[lo..lo + SIMFS_SECTOR].iter().all(|&b| b == first) {
        Some(first)
    } else {
        None
    }
}

fn is_single_subsector_tear(buf: &[u8], sectors: usize, old_b: u8, new_b: u8) -> bool {
    let mut torn_sectors = 0usize;
    for s in 0..sectors {
        match sector_uniform_byte(buf, s) {
            Some(v) if v == old_b => {}
            Some(_) => return false,
            None => {
                let lo = s * SIMFS_SECTOR;
                let slice = &buf[lo..lo + SIMFS_SECTOR];
                let mut k = 0usize;
                while k < SIMFS_SECTOR && slice[k] == new_b {
                    k += 1;
                }
                if k == 0 || k == SIMFS_SECTOR {
                    return false;
                }
                if !slice[k..].iter().all(|&b| b == old_b) {
                    return false;
                }
                torn_sectors += 1;
            }
        }
    }
    torn_sectors == 1
}

fn is_sector_subset_reorder(buf: &[u8], sectors: usize, old_b: u8, new_b: u8) -> bool {
    let mut saw_old = false;
    let mut reordered = false;
    for s in 0..sectors {
        match sector_uniform_byte(buf, s) {
            Some(v) if v == old_b => saw_old = true,
            Some(v) if v == new_b => {
                if saw_old {
                    reordered = true;
                }
            }
            _ => return false,
        }
    }
    reordered
}

fn setup_dirty_file(base: &[u8], cur: &[u8], faults: SimFsFaults) -> SimFs {
    let mut fs = SimFs::new(faults);
    fs.write_atomic("/f", base).unwrap();
    let fd = fs.open("/f", OpenHow::write_create_trunc()).unwrap();
    fs.write_fd(fd, cur).unwrap();
    fs.close(fd).unwrap();
    fs
}

// =============================================================================
// 1. Unsynced data loss vs synced durability & dir-fsync durability
// =============================================================================

#[test]
fn synced_temp_rename_and_dir_fsync_survives_all_seeds_while_unsynced_loses_or_tears() {
    let old = b"OLD!";
    let new = b"NEW12345";

    // Proper durable replacement survives all 64 seeds.
    for seed in 0..64u64 {
        let mut fs = SimFs::clean();
        fs.create_dir_all("/db").unwrap();
        fs.write_atomic("/db/a", old).unwrap();
        put_file(&mut fs, "/db/.a", OpenHow::write_create_trunc(), new, true).unwrap();
        fs.rename("/db/.a", "/db/a").unwrap();
        sync_dir(&mut fs, "/db").unwrap();
        put_file(
            &mut fs,
            "/db/junk",
            OpenHow::append_create(),
            b"junk",
            false,
        )
        .unwrap();

        fs.crash(seed);
        assert_eq!(fs.read("/db/a").unwrap(), new);
        assert_eq!(fs.open_fd_count(), 0);
    }

    // Unflushed replacement exhibits kept-new, kept-old/empty, AND torn outcomes across seeds.
    let mut saw_new = 0u64;
    let mut saw_old_or_empty = 0u64;
    let mut saw_torn = 0u64;
    for seed in 0..64u64 {
        let mut fs = SimFs::clean();
        fs.create_dir_all("/db").unwrap();
        fs.write_atomic("/db/a", old).unwrap();
        put_file(&mut fs, "/db/.a", OpenHow::write_create_trunc(), new, false).unwrap();
        fs.rename("/db/.a", "/db/a").unwrap();
        fs.crash(seed);

        let got = fs.read("/db/a").unwrap();
        if got == new {
            saw_new += 1;
        } else if got.is_empty() || got == old {
            saw_old_or_empty += 1;
        } else {
            saw_torn += 1;
        }
    }
    assert!(saw_new > 0, "expected some seeds to land new bytes");
    assert!(
        saw_old_or_empty > 0,
        "expected some seeds to keep old or empty bytes"
    );
    assert!(saw_torn > 0, "expected some seeds to produce torn bytes");
}

#[test]
fn unsynced_dir_entry_can_drop_even_when_file_is_synced_until_parent_dir_syncs() {
    // File synced, parent dir NOT synced -> choice 0 drops the directory entry!
    let mut fs = SimFs::clean();
    fs.create_dir("/dir").unwrap();
    put_file(&mut fs, "/dir/new", OpenHow::create_new(), b"hello", true).unwrap();
    assert!(!fs.durable_snapshot().contains_key("/dir/new"));
    assert_eq!(fs.live_snapshot().get("/dir/new").unwrap(), b"hello");

    let mut drop_tape = SimTape::replaying(vec![0; 16]);
    fs.crash_from(&mut drop_tape);
    assert!(!fs.exists("/dir/new").unwrap());
    assert!(fs.exists("/dir").unwrap()); // directories land immediately when created

    // File synced AND parent dir synced -> survives every crash seed including all-zero tape!
    let mut fs2 = SimFs::clean();
    fs2.create_dir("/dir").unwrap();
    put_file(&mut fs2, "/dir/new", OpenHow::create_new(), b"hello", true).unwrap();
    sync_dir(&mut fs2, "/dir").unwrap();
    assert_eq!(fs2.durable_snapshot().get("/dir/new").unwrap(), b"hello");

    let mut drop_tape2 = SimTape::replaying(vec![0; 16]);
    fs2.crash_from(&mut drop_tape2);
    assert_eq!(fs2.read("/dir/new").unwrap(), b"hello");
}

#[test]
fn write_atomic_is_immediately_durable_and_preserves_old_inode_for_open_fds_and_hardlinks() {
    for seed in 0..32u64 {
        let mut fs = SimFs::clean();
        fs.create_dir_all("/w").unwrap();
        fs.write_atomic("/w/f", b"durable").unwrap();
        fs.crash(seed);
        assert_eq!(fs.read("/w/f").unwrap(), b"durable");
    }

    let mut fs = SimFs::clean();
    fs.write_atomic("/a", b"v1").unwrap();
    let ino0 = fs.stat("/a").unwrap().ino;
    fs.hard_link("/a", "/b").unwrap();
    let fd = fs.open("/a", OpenHow::read_only()).unwrap();

    fs.write_atomic("/a", b"v2-atomic").unwrap();
    let ino1 = fs.stat("/a").unwrap().ino;
    assert_ne!(ino0, ino1);
    assert_eq!(fs.read("/a").unwrap(), b"v2-atomic");
    assert_eq!(fs.read("/b").unwrap(), b"v1");
    assert_eq!(fs.stat("/b").unwrap().ino, ino0);
    assert_eq!(fs.stat_fd(fd).unwrap().ino, ino0);
    assert_eq!(fs.read_at(fd, 0, 16).unwrap(), b"v1");
    fs.close(fd).unwrap();
}

#[test]
fn checksummed_wal_recovers_all_flushed_records_across_64_seeds() {
    fn wal_scan(log: &[u8]) -> (usize, usize) {
        let mut n = 0usize;
        let mut at = 0usize;
        while at < log.len() {
            let len = log[at] as usize;
            if len == 0 || at + len + 2 > log.len() {
                break;
            }
            let sum = log[at + 1..at + 1 + len]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            if sum != log[at + 1 + len] {
                break;
            }
            n += 1;
            at += len + 2;
        }
        (n, at)
    }

    for seed in 0..64u64 {
        let acked = ((seed % 5) + 1) as usize;
        let mut fs = SimFs::clean();
        fs.create_dir_all("/w").unwrap();
        put_file(&mut fs, "/w/log", OpenHow::append_create(), &[], true).unwrap();
        sync_dir(&mut fs, "/w").unwrap();
        for i in 0..=acked {
            let b = ((seed % 200) + i as u64) as u8;
            let sum = b.wrapping_add(b).wrapping_add(b);
            let rec = [3u8, b, b, b, sum];
            put_file(&mut fs, "/w/log", OpenHow::append_create(), &rec, i < acked).unwrap();
        }
        fs.crash(seed);

        let log = fs.read("/w/log").unwrap();
        let (n, whole) = wal_scan(&log);
        assert!(
            n >= acked && n <= acked + 1,
            "seed {seed}: n={n}, acked={acked}"
        );
        let fd = fs.open("/w/log", OpenHow::read_write()).unwrap();
        fs.truncate(fd, whole as u64).unwrap();
        fs.close(fd).unwrap();
        put_file(
            &mut fs,
            "/w/log",
            OpenHow::append_create(),
            &[1, 5, 5],
            true,
        )
        .unwrap();
        let (m, _) = wal_scan(&fs.read("/w/log").unwrap());
        assert_eq!(m, n + 1);
    }
}

// =============================================================================
// 2. Cross-dir atomic rename, directory rename, and atomic exchange
// =============================================================================

#[test]
fn cross_dir_rename_lands_atomically_under_crash_and_selective_dir_sync() {
    let want = b"atomic-cross-dir";
    let mut saw_src = false;
    let mut saw_dst = false;
    for seed in 0..64u64 {
        let mut fs = SimFs::clean();
        fs.create_dir("/a").unwrap();
        fs.create_dir("/b").unwrap();
        put_file(&mut fs, "/a/x", OpenHow::create_new(), want, true).unwrap();
        sync_dir(&mut fs, "/a").unwrap();
        sync_dir(&mut fs, "/b").unwrap();

        fs.rename("/a/x", "/b/y").unwrap();
        fs.crash(seed);

        let has_a = fs.exists("/a/x").unwrap();
        let has_b = fs.exists("/b/y").unwrap();
        assert_ne!(
            has_a, has_b,
            "seed {seed}: cross-dir rename must leave exactly one name"
        );
        if has_a {
            saw_src = true;
            assert_eq!(fs.read("/a/x").unwrap(), want);
        } else {
            saw_dst = true;
            assert_eq!(fs.read("/b/y").unwrap(), want);
        }
    }
    assert!(saw_src && saw_dst);

    // Syncing one directory lands only pending renames touching it.
    let mut fs = SimFs::clean();
    for d in ["/a", "/b", "/c", "/d"] {
        fs.create_dir(d).unwrap();
    }
    fs.write_atomic("/a/x", b"1").unwrap();
    fs.write_atomic("/c/z", b"2").unwrap();
    fs.rename("/a/x", "/b/y").unwrap();
    fs.rename("/c/z", "/d/w").unwrap();
    sync_dir(&mut fs, "/b").unwrap();

    let dur = fs.durable_snapshot();
    assert!(dur.contains_key("/b/y") && !dur.contains_key("/a/x"));
    assert!(dur.contains_key("/c/z") && !dur.contains_key("/d/w"));
}

#[test]
fn directory_rename_is_atomic_preserves_inodes_and_rejects_invalid_moves() {
    for seed in 0..64u64 {
        let mut fs = SimFs::clean();
        fs.create_dir_all("/db-old/sub").unwrap();
        put_file(&mut fs, "/db-old/a", OpenHow::create_new(), b"1", true).unwrap();
        put_file(&mut fs, "/db-old/sub/b", OpenHow::create_new(), b"2", true).unwrap();
        sync_dir(&mut fs, "/db-old/sub").unwrap();
        sync_dir(&mut fs, "/db-old").unwrap();

        fs.rename("/db-old", "/db-new").unwrap();
        fs.crash(seed);

        let old = fs.exists("/db-old").unwrap();
        let new = fs.exists("/db-new").unwrap();
        assert_ne!(
            old, new,
            "seed {seed}: dir rename must land whole or drop whole"
        );
        let root = if old { "/db-old" } else { "/db-new" };
        assert_eq!(fs.read(&format!("{root}/a")).unwrap(), b"1");
        assert_eq!(fs.read(&format!("{root}/sub/b")).unwrap(), b"2");
    }

    // Subtree error checks, open dir FD rename tracking, and non-empty replacement error.
    let mut fs = SimFs::clean();
    fs.create_dir_all("/a/b").unwrap();
    fs.write_atomic("/a/f", b"x").unwrap();
    fs.create_dir("/nonempty").unwrap();
    fs.write_atomic("/nonempty/k", b"k").unwrap();
    let dfd = fs.open("/a", OpenHow::dir()).unwrap();
    let ino_before = fs.stat_fd(dfd).unwrap().ino;

    assert_eq!(
        fs.rename("/a", "/a/sub").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.rename("/a", "/nonempty").unwrap_err().kind,
        SimIoKind::DirectoryNotEmpty
    );
    assert_eq!(
        fs.rename("/a", "/nonempty/k").unwrap_err().kind,
        SimIoKind::NotADirectory
    );
    assert_eq!(
        fs.rename("/", "/x").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    fs.rename("/a", "/a").unwrap(); // self-rename no-op
    fs.rename("/a", "/a2").unwrap();
    assert_eq!(fs.stat_fd(dfd).unwrap().ino, ino_before);
    assert_eq!(fs.read("/a2/f").unwrap(), b"x");
    fs.close(dfd).unwrap();
}

#[test]
fn cross_dir_exchange_is_atomic_under_crash_and_single_parent_sync() {
    // 1. Crash atomicity across 64 seeds for cross-dir file exchange.
    let mut saw_before = false;
    let mut saw_after = false;
    for seed in 0..64u64 {
        let mut fs = SimFs::clean();
        fs.create_dir("/a").unwrap();
        fs.create_dir("/b").unwrap();
        fs.write_atomic("/a/x", b"ALPHA").unwrap();
        fs.write_atomic("/b/y", b"BETA").unwrap();

        fs.exchange("/a/x", "/b/y").unwrap();
        assert_eq!(fs.read("/a/x").unwrap(), b"BETA");
        assert_eq!(fs.read("/b/y").unwrap(), b"ALPHA");

        fs.crash(seed);
        let ax = fs.read("/a/x").unwrap();
        let by = fs.read("/b/y").unwrap();
        if ax == b"ALPHA" && by == b"BETA" {
            saw_before = true;
        } else if ax == b"BETA" && by == b"ALPHA" {
            saw_after = true;
        } else {
            panic!("seed {seed}: partial exchange! /a/x={ax:?}, /b/y={by:?}");
        }
    }
    assert!(saw_before && saw_after);

    // 2. Syncing only /a reconciles BOTH /a and /b durably, including mixed file/dir exchange.
    let mut fs = SimFs::clean();
    fs.create_dir_all("/a/tree").unwrap();
    fs.create_dir("/b").unwrap();
    fs.write_atomic("/a/tree/leaf", b"in-tree").unwrap();
    fs.write_atomic("/b/file", b"plain-file").unwrap();
    fs.exchange("/a/tree", "/b/file").unwrap();
    sync_dir(&mut fs, "/a").unwrap();

    let mut zero_tape = SimTape::replaying(vec![0; 32]);
    fs.crash_from(&mut zero_tape);
    assert_eq!(fs.read("/a/tree").unwrap(), b"plain-file");
    assert_eq!(fs.read("/b/file/leaf").unwrap(), b"in-tree");

    // 3. Invalid exchanges (missing, root, ancestor/descendant).
    assert_eq!(
        fs.exchange("/missing", "/a/tree").unwrap_err().kind,
        SimIoKind::NotFound
    );
    assert_eq!(
        fs.exchange("/", "/a/tree").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.exchange("/b/file", "/b/file/leaf").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
}

// =============================================================================
// 3. Intra-512 B subsector tear & all 6 crash-cut modes
// =============================================================================

#[test]
fn subsector_tear_produces_mid_512b_sector_tear_plus_sector_reorder_and_zero_ext() {
    let base = vec![0x11u8; 4 * SIMFS_SECTOR];
    let cur = vec![0x22u8; 4 * SIMFS_SECTOR];
    let subsector_faults = SimFsFaults {
        subsector_tear: true,
        ..SimFsFaults::clean()
    };

    let mut saw_base = false;
    let mut saw_cur = false;
    let mut saw_reorder = false;
    let mut saw_single_subsector_tear = false;

    for seed in 0..128u64 {
        let mut fs = setup_dirty_file(&base, &cur, subsector_faults);
        fs.crash(seed);
        let got = fs.read("/f").unwrap();
        assert_eq!(got.len(), 4 * SIMFS_SECTOR);
        if got == base {
            saw_base = true;
        } else if got == cur {
            saw_cur = true;
        } else if is_sector_subset_reorder(&got, 4, 0x11, 0x22) {
            saw_reorder = true;
        } else if is_single_subsector_tear(&got, 4, 0x11, 0x22) {
            saw_single_subsector_tear = true;
        }
    }
    assert!(saw_base, "expected mode 0 (base)");
    assert!(saw_cur, "expected mode 1 (cur)");
    assert!(
        saw_reorder,
        "expected mode 3 (out-of-order 512 B sector subset)"
    );
    assert!(
        saw_single_subsector_tear,
        "expected mode 4 (intra-512 B single-sector tear with cur prefix + base suffix)"
    );

    // Explicitly prove intra-512 B tear inside a SINGLE 512 B sector via ChoiceSource (mode = 4).
    let one_base = vec![0xAAu8; SIMFS_SECTOR];
    let one_cur = vec![0xBBu8; SIMFS_SECTOR];
    let mut fs = setup_dirty_file(&one_base, &one_cur, subsector_faults);
    // Draws: dir "/" -> 0 (drop), file "/f" -> mode 4 (subsector tear), diff sector idx 0, cut delta 99 => cut = 100.
    let mut tape = SimTape::replaying_strict(vec![0, 4, 0, 99]);
    fs.crash_from(&mut tape);
    assert_eq!(tape.check_exact(), None);
    let got = fs.read("/f").unwrap();
    assert_eq!(got.len(), SIMFS_SECTOR);
    assert!(got[..100].iter().all(|&b| b == 0xBB));
    assert!(got[100..].iter().all(|&b| b == 0xAA));

    // Mode 5 (last mode when cur.len() > base.len()): zero-extended base.
    let ext_base = vec![0x33u8; SIMFS_SECTOR];
    let mut ext_cur = ext_base.clone();
    ext_cur.extend(vec![0x44u8; 2 * SIMFS_SECTOR]);
    let mut ext_zero = ext_base.clone();
    ext_zero.extend(vec![0x00u8; 2 * SIMFS_SECTOR]);
    let mut saw_zero_ext = false;
    for seed in 0..128u64 {
        let mut fs = setup_dirty_file(&ext_base, &ext_cur, subsector_faults);
        fs.crash(seed);
        if fs.read("/f").unwrap() == ext_zero {
            saw_zero_ext = true;
            break;
        }
    }
    assert!(saw_zero_ext, "expected zero-extended base mode");

    // subsector_tear is opt-in: default (false) never emits a full-length mid-sector zero-padded tear.
    let small_base = vec![0x11u8; 200];
    let mut small_cur = small_base.clone();
    small_cur.extend(vec![0x22u8; 200]);
    let mut small_zero_ext = small_base.clone();
    small_zero_ext.extend(vec![0x00u8; 200]);

    for seed in 0..128u64 {
        let mut fs = setup_dirty_file(&small_base, &small_cur, SimFsFaults::clean());
        fs.crash(seed);
        let got = fs.read("/f").unwrap();
        if got.len() == small_cur.len() && got != small_zero_ext {
            assert_eq!(got, small_cur);
        }
    }

    let mut saw_mid_append_tear = false;
    for seed in 0..128u64 {
        let mut fs = setup_dirty_file(&small_base, &small_cur, subsector_faults);
        fs.crash(seed);
        let got = fs.read("/f").unwrap();
        if got.len() == small_cur.len() && got != small_cur && got != small_zero_ext {
            let mut k = 200;
            while k < 400 && got[k] == 0x22 {
                k += 1;
            }
            assert!(k > 200 && k < 400);
            assert!(got[k..400].iter().all(|&b| b == 0));
            saw_mid_append_tear = true;
        }
    }
    assert!(saw_mid_append_tear);

    // Shrinking a file never fabricates zero bytes in the retained tail.
    let big = vec![0x55u8; 2 * SIMFS_SECTOR];
    let small = vec![0x66u8; SIMFS_SECTOR];
    for seed in 0..64u64 {
        let mut fs = setup_dirty_file(&big, &small, subsector_faults);
        fs.crash(seed);
        assert!(fs.read("/f").unwrap().iter().all(|&b| b != 0));
    }
}

// =============================================================================
// 4. SyncMode::Ordered volatile barriers vs SyncMode::Stable
// =============================================================================

#[test]
fn ordered_volatile_enforces_barrier_prefix_ordering_while_stable_drains_durably() {
    let ordered_faults = SimFsFaults {
        ordered_volatile: true,
        subsector_tear: true,
        ..SimFsFaults::clean()
    };

    // Helper: write /wal (0xAA), optional Ordered barrier, then write /main (0xBB).
    let make_wal_main = |with_barrier: bool| {
        let mut fs = SimFs::new(ordered_faults);
        fs.write_atomic("/wal", &vec![0x10u8; SIMFS_SECTOR])
            .unwrap();
        fs.write_atomic("/main", &vec![0x20u8; SIMFS_SECTOR])
            .unwrap();
        let wf = fs.open("/wal", OpenHow::read_write()).unwrap();
        let mf = fs.open("/main", OpenHow::read_write()).unwrap();
        fs.write_at(wf, 0, &vec![0xAAu8; SIMFS_SECTOR]).unwrap();
        if with_barrier {
            fs.sync_as(wf, SyncMode::Ordered).unwrap();
        }
        fs.write_at(mf, 0, &vec![0xBBu8; SIMFS_SECTOR]).unwrap();
        fs.close(wf).unwrap();
        fs.close(mf).unwrap();
        fs
    };

    // Volatile Ordered barrier stays out of durable_snapshot and advances ordered_epoch.
    let probe = make_wal_main(true);
    assert_eq!(probe.ordered_epoch(), 1);
    assert_eq!(
        probe.durable_snapshot().get("/wal").unwrap().as_slice(),
        &vec![0x10u8; SIMFS_SECTOR][..]
    );

    // With barrier: /main NEVER sees any 0xBB unless /wal holds the complete 0xAA barrier.
    let mut saw_pre = false;
    let mut saw_post = false;
    for seed in 0..128u64 {
        let mut fs = make_wal_main(true);
        fs.crash(seed);
        let wal = fs.read("/wal").unwrap();
        let main = fs.read("/main").unwrap();
        if main.contains(&0xBB) {
            assert_eq!(sector_uniform_byte(&wal, 0), Some(0xAA));
            saw_post = true;
        } else if sector_uniform_byte(&wal, 0) == Some(0x10)
            && sector_uniform_byte(&main, 0) == Some(0x20)
        {
            saw_pre = true;
        }
    }
    assert!(saw_pre && saw_post);

    // Without barrier: /main CAN land ahead of /wal!
    let mut saw_cross_reorder = false;
    for seed in 0..128u64 {
        let mut fs = make_wal_main(false);
        fs.crash(seed);
        let wal = fs.read("/wal").unwrap();
        let main = fs.read("/main").unwrap();
        if main.contains(&0xBB) && sector_uniform_byte(&wal, 0) == Some(0x10) {
            saw_cross_reorder = true;
            break;
        }
    }
    assert!(
        saw_cross_reorder,
        "without barrier, cross-file reorder must occur"
    );

    // Multi-barrier prefix monotonicity: barrier 0, 1, 2 across 3 files (/a, /b, /c).
    let make_three_barriers = || {
        let mut fs = SimFs::new(ordered_faults);
        for p in ["/a", "/b", "/c"] {
            fs.write_atomic(p, b"0").unwrap();
        }
        for (p, v) in [("/a", b"1"), ("/b", b"2"), ("/c", b"3")] {
            let fd = fs.open(p, OpenHow::read_write()).unwrap();
            fs.write_at(fd, 0, v).unwrap();
            fs.sync_as(fd, SyncMode::Ordered).unwrap();
            fs.close(fd).unwrap();
        }
        fs
    };
    let mut prefix_counts = [0usize; 4];
    for keep in 0..=3u64 {
        let mut fs = make_three_barriers();
        // Choice `keep` picks prefix 0..=3 of barriers, then all-zero drops further dirty updates.
        let mut tape = SimTape::replaying(vec![keep, 0, 0, 0, 0, 0]);
        fs.crash_from(&mut tape);
        let a = fs.read("/a").unwrap() == b"1";
        let b = fs.read("/b").unwrap() == b"2";
        let c = fs.read("/c").unwrap() == b"3";
        if b {
            assert!(a, "barrier 2 cannot land without barrier 1");
        }
        if c {
            assert!(a && b, "barrier 3 cannot land without barriers 1 and 2");
        }
        let landed = usize::from(a) + usize::from(b) + usize::from(c);
        assert_eq!(landed as u64, keep);
        prefix_counts[landed] += 1;
    }
    assert!(prefix_counts.iter().all(|&c| c == 1));

    // SyncMode::Stable drains prior volatile barriers durably.
    let mut fs = make_three_barriers();
    let fd = fs.open("/c", OpenHow::read_only()).unwrap();
    fs.sync_as(fd, SyncMode::Stable).unwrap();
    fs.close(fd).unwrap();
    let snap = fs.durable_snapshot();
    assert_eq!(snap.get("/a").unwrap(), b"1");
    assert_eq!(snap.get("/b").unwrap(), b"2");
    assert_eq!(snap.get("/c").unwrap(), b"3");
    let mut zero_tape = SimTape::replaying(vec![0; 16]);
    fs.crash_from(&mut zero_tape);
    assert_eq!(fs.read("/a").unwrap(), b"1");
    assert_eq!(fs.read("/b").unwrap(), b"2");
    assert_eq!(fs.read("/c").unwrap(), b"3");

    // Default ordered_volatile = false: SyncMode::Ordered persists immediately like Stable.
    let mut fs_def = SimFs::clean();
    fs_def.write_atomic("/f", b"old").unwrap();
    let fd = fs_def.open("/f", OpenHow::read_write()).unwrap();
    fs_def.write_at(fd, 0, b"new").unwrap();
    fs_def.sync_as(fd, SyncMode::Ordered).unwrap();
    fs_def.close(fd).unwrap();
    assert_eq!(fs_def.durable_snapshot().get("/f").unwrap(), b"new");
}

// =============================================================================
// 5. Unlinked-open FDs, hard links, symlinks, ELOOP, NUL rejection, mtime
// =============================================================================

#[test]
fn unlinked_open_fd_survives_until_close_and_reuses_fd_slots() {
    let mut fs = SimFs::clean();
    fs.write_atomic("/f", b"abc").unwrap();
    let fd = fs.open("/f", OpenHow::read_write()).unwrap();
    assert_eq!(fs.open_fd_count(), 1);
    assert_eq!(fs.stat_fd(fd).unwrap().nlink, 1);

    fs.remove_file("/f").unwrap();
    assert!(!fs.exists("/f").unwrap());
    assert_eq!(fs.stat_fd(fd).unwrap().nlink, 0);

    // Open FD remains pinned to its unlinked inode even after /f is recreated and renamed.
    fs.write_fd(fd, b"XY").unwrap();
    assert_eq!(fs.read_at(fd, 0, 16).unwrap(), b"XYc");
    fs.write_atomic("/f", b"fresh").unwrap();
    fs.rename("/f", "/g").unwrap();
    assert_eq!(fs.read_at(fd, 0, 16).unwrap(), b"XYc");

    // Cursor read + positional write_at independence + sparse hole zero-fill.
    assert_eq!(fs.read_some(fd, 16).unwrap(), b"c"); // cursor was at 2
    assert_eq!(fs.read_some(fd, 16).unwrap(), b""); // EOF
    fs.truncate(fd, 1).unwrap();
    fs.write_fd(fd, b"Z").unwrap(); // cursor at 3 > len 1 => hole [1..3] zero-filled
    assert_eq!(fs.read_at(fd, 0, 16).unwrap(), &[b'X', 0, 0, b'Z']);

    fs.close(fd).unwrap();
    assert_eq!(fs.open_fd_count(), 0);
    assert_eq!(fs.close(fd).unwrap_err().kind, SimIoKind::BadFd);
    assert_eq!(fs.close(2).unwrap_err().kind, SimIoKind::BadFd);
    assert_eq!(fs.close(-1).unwrap_err().kind, SimIoKind::BadFd);

    // Slot reuse: opening and closing 100 times reuses fd 3.
    for _ in 0..100 {
        let f = fs.open("/g", OpenHow::read_only()).unwrap();
        assert_eq!(f, 3);
        fs.close(f).unwrap();
    }
}

#[test]
fn hard_links_share_inode_nlink_in_place_writes_and_space_quota() {
    let mut fs = SimFs::new(SimFsFaults {
        space: 100,
        ..SimFsFaults::clean()
    });
    fs.create_dir("/dir").unwrap();
    assert_eq!(
        fs.hard_link("/dir", "/dir2").unwrap_err().kind,
        SimIoKind::PermissionDenied
    );

    let data = vec![7u8; 80];
    fs.write_atomic("/a", &data).unwrap();
    fs.hard_link("/a", "/b").unwrap();
    fs.hard_link("/a", "/c").unwrap();

    let st_a = fs.stat("/a").unwrap();
    let st_b = fs.stat("/b").unwrap();
    assert_eq!(st_a.ino, st_b.ino);
    assert_eq!(st_a.nlink, 3);
    assert_eq!(st_b.nlink, 3);

    // Same-inode rename is a no-op (both links survive).
    fs.rename("/a", "/b").unwrap();
    assert!(fs.exists("/a").unwrap() && fs.exists("/b").unwrap());

    // In-place write through /a updates /b and /c, and charges space ONCE (not 3x80).
    let fd = fs.open("/a", OpenHow::read_write()).unwrap();
    fs.write_at(fd, 0, &[9u8; 100]).unwrap();
    assert_eq!(fs.read("/b").unwrap().len(), 100);
    assert_eq!(fs.read("/c").unwrap()[0], 9);
    assert_eq!(
        fs.write_at(fd, 0, &[9u8; 101]).unwrap_err().kind,
        SimIoKind::NoSpace
    );
    fs.truncate(fd, 50).unwrap();
    assert_eq!(fs.read("/b").unwrap().len(), 50);
    fs.close(fd).unwrap();

    fs.remove_file("/a").unwrap();
    assert_eq!(fs.stat("/b").unwrap().nlink, 2);
}

#[test]
fn symlinks_eloop_nofollow_path_normalization_and_nul_rejection() {
    let mut fs = SimFs::clean();
    fs.create_dir_all("/dir/sub").unwrap();
    fs.create_dir("/meta").unwrap();
    fs.write_atomic("/dir/target", b"hello").unwrap();

    fs.symlink("target", "/dir/rel_link").unwrap();
    fs.symlink("/dir/target", "/abs_link").unwrap();
    fs.symlink("/dir", "/dir_link").unwrap();
    fs.symlink("/nope", "/dangling").unwrap();
    fs.symlink("/loop_b", "/loop_a").unwrap();
    fs.symlink("/loop_a", "/loop_b").unwrap();
    fs.symlink("self_dot/..", "/self_dot").unwrap();

    // read_link returns raw stored target.
    assert_eq!(fs.read_link("/dir/rel_link").unwrap(), "target");
    assert_eq!(
        fs.read_link("/dir/target").unwrap_err().kind,
        SimIoKind::InvalidInput
    );

    // resolve & read follow relative, absolute, and intermediate symlinks.
    assert_eq!(fs.resolve("/dir/rel_link").unwrap(), "/dir/target");
    assert_eq!(
        fs.resolve("/dir_link/sub/../target").unwrap(),
        "/dir/target"
    );
    assert_eq!(fs.read("/abs_link").unwrap(), b"hello");
    assert_eq!(fs.read("/dir_link/target").unwrap(), b"hello");

    // stat follows vs symlink_stat does not (unless trailing slash).
    assert_eq!(fs.stat("/abs_link").unwrap().kind, FileKind::File);
    assert_eq!(fs.stat("/abs_link").unwrap().size, 5);
    assert_eq!(
        fs.symlink_stat("/abs_link").unwrap().kind,
        FileKind::Symlink
    );
    assert_eq!(fs.symlink_stat("/dir_link/").unwrap().kind, FileKind::Dir);
    assert_eq!(
        fs.symlink_stat("/abs_link/").unwrap_err().kind,
        SimIoKind::NotADirectory
    );
    assert_eq!(fs.stat("/dangling").unwrap_err().kind, SimIoKind::NotFound);
    assert_eq!(
        fs.symlink_stat("/dangling").unwrap().kind,
        FileKind::Symlink
    );

    // Cycle detection -> ELOOP (SimIoKind::Loop).
    assert_eq!(fs.resolve("/loop_a").unwrap_err().kind, SimIoKind::Loop);
    assert_eq!(fs.resolve("/self_dot").unwrap_err().kind, SimIoKind::Loop);
    assert_eq!(fs.read("/loop_a").unwrap_err().kind, SimIoKind::Loop);

    // Exact depth boundary: 40 hops succeeds, 41 hops fails Loop.
    fs.create_dir("/chain").unwrap();
    fs.write_atomic("/chain/end", b"ok").unwrap();
    fs.symlink("/chain/end", "/chain/h0").unwrap();
    for i in 1..=40 {
        fs.symlink(&format!("/chain/h{}", i - 1), &format!("/chain/h{i}"))
            .unwrap();
    }
    assert_eq!(fs.resolve("/chain/h39").unwrap(), "/chain/end"); // 40 hops
    assert_eq!(fs.resolve("/chain/h40").unwrap_err().kind, SimIoKind::Loop); // 41 hops

    // open O_NOFOLLOW -> Loop; O_CREAT|O_EXCL -> AlreadyExists on symlink.
    assert_eq!(
        fs.open("/abs_link", OpenHow::read_only().with_nofollow())
            .unwrap_err()
            .kind,
        SimIoKind::Loop
    );
    assert_eq!(
        fs.open("/dangling", OpenHow::create_new())
            .unwrap_err()
            .kind,
        SimIoKind::AlreadyExists
    );
    assert_eq!(
        fs.open("/dir/target/", OpenHow::read_only())
            .unwrap_err()
            .kind,
        SimIoKind::NotADirectory
    );
    let dfd = fs.open("/dir_link/", OpenHow::dir()).unwrap();
    assert_eq!(fs.stat_fd(dfd).unwrap().kind, FileKind::Dir);
    fs.close(dfd).unwrap();

    // Path normalization: .. across missing/file rejected; root clamping works.
    assert_eq!(fs.resolve("/dir/../meta").unwrap(), "/meta");
    assert_eq!(fs.resolve("/../../meta").unwrap(), "/meta");
    assert_eq!(
        fs.resolve("/missing/../meta").unwrap_err().kind,
        SimIoKind::NotFound
    );
    assert_eq!(
        fs.resolve("/dir/target/../meta").unwrap_err().kind,
        SimIoKind::NotADirectory
    );

    // NUL byte rejection across operations.
    assert_eq!(fs.read("/a\0b").unwrap_err().kind, SimIoKind::InvalidInput);
    assert_eq!(
        fs.write_atomic("/a\0b", b"1").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.exists("/a\0b").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.create_dir("/a\0b").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.open("/a\0b", OpenHow::read_only()).unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.symlink("/target", "/a\0b").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.symlink("/t\0g", "/ok_ln").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(
        fs.rename("/dir/target", "/b\0c").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(fs.stat("/a\0b").unwrap_err().kind, SimIoKind::InvalidInput);
    assert_eq!(
        fs.resolve("/a\0b").unwrap_err().kind,
        SimIoKind::InvalidInput
    );
}

#[test]
fn clock_and_mtime_durability_across_sync_and_crash() {
    let mut fs = SimFs::clean();
    fs.set_clock_ns(1_000);
    fs.create_dir("/d").unwrap();
    fs.write_atomic("/d/f", b"a").unwrap();
    assert_eq!(fs.stat("/d/f").unwrap().mtime_ns, 1_000);

    // Unsynced set_mtime_ns drops on crash.
    fs.set_mtime_ns("/d/f", 5_555, true).unwrap();
    assert_eq!(fs.stat("/d/f").unwrap().mtime_ns, 5_555);
    fs.crash(0);
    assert_eq!(fs.stat("/d/f").unwrap().mtime_ns, 1_000);

    // Synced set_mtime_ns survives crash.
    fs.set_mtime_ns("/d/f", 9_999, true).unwrap();
    let fd = fs.open("/d/f", OpenHow::read_only()).unwrap();
    fs.sync(fd).unwrap();
    fs.close(fd).unwrap();
    fs.crash(7);
    assert_eq!(fs.stat("/d/f").unwrap().mtime_ns, 9_999);

    // list() returns sorted deterministic entries and remove_dir/remove_tree work cleanly.
    fs.write_atomic("/d/b", b"b").unwrap();
    fs.create_dir("/d/a_sub").unwrap();
    let entries = fs.list("/d").unwrap();
    let names: Vec<(&str, FileKind)> = entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
    assert_eq!(
        names,
        vec![
            ("a_sub", FileKind::Dir),
            ("b", FileKind::File),
            ("f", FileKind::File),
        ]
    );
    assert_eq!(
        fs.remove_dir("/d").unwrap_err().kind,
        SimIoKind::DirectoryNotEmpty
    );
    fs.remove_dir("/d/a_sub").unwrap();
    fs.remove_tree("/d").unwrap();
    assert!(!fs.exists("/d").unwrap());
}

// =============================================================================
// 6. Flock & byte-range locks (conflicts, split unlock, release on close/crash)
// =============================================================================

#[test]
fn flock_and_byte_range_locks_conflict_split_and_release_on_close_and_crash() {
    let mut fs = SimFs::clean();
    fs.write_atomic("/lk", b"0123456789abcdef").unwrap();
    fs.hard_link("/lk", "/lk_alias").unwrap();

    // Whole-file flock across two FDs (including via hardlink alias to same inode).
    let a = fs.open("/lk", OpenHow::read_write()).unwrap();
    let b = fs.open("/lk_alias", OpenHow::read_write()).unwrap();
    let ro = fs.open("/lk", OpenHow::read_only()).unwrap();

    fs.flock(a, FlockMode::Shared).unwrap();
    fs.flock(b, FlockMode::Shared).unwrap(); // shared + shared allowed
    assert_eq!(
        fs.flock(b, FlockMode::Exclusive).unwrap_err().kind,
        SimIoKind::WouldBlock
    );
    fs.flock(a, FlockMode::Unlock).unwrap();
    fs.flock(b, FlockMode::Exclusive).unwrap(); // now b holds exclusive
    assert_eq!(
        fs.flock(a, FlockMode::Shared).unwrap_err().kind,
        SimIoKind::WouldBlock
    );
    assert_eq!(
        fs.flock(a, FlockMode::Exclusive).unwrap_err().kind,
        SimIoKind::WouldBlock
    );
    fs.flock(a, FlockMode::Unlock).unwrap(); // unlocking never conflicts
    fs.close(b).unwrap(); // releases b's flock
    fs.flock(a, FlockMode::Exclusive).unwrap();

    // Byte-range locks: permissions, overlap conflict, split unlock, release on close.
    let c = fs.open("/lk", OpenHow::read_write()).unwrap();
    assert_eq!(
        fs.lock_range(ro, 0, 4, true).unwrap_err().kind,
        SimIoKind::BadFd
    );
    assert_eq!(
        fs.lock_range(a, 0, 0, true).unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    fs.lock_range(a, 0, 10, true).unwrap();
    assert_eq!(
        fs.lock_range(c, 5, 4, false).unwrap_err().kind,
        SimIoKind::WouldBlock
    );
    // Disjoint range succeeds.
    fs.lock_range(c, 10, 4, true).unwrap();

    // Unlock middle [3..7) splits a's lock into [0..3) and [7..10).
    fs.unlock_range(a, 3, 4).unwrap();
    fs.lock_range(c, 3, 4, true).unwrap(); // middle now free!
    assert_eq!(
        fs.lock_range(c, 2, 1, false).unwrap_err().kind,
        SimIoKind::WouldBlock
    );
    assert_eq!(
        fs.lock_range(c, 7, 1, false).unwrap_err().kind,
        SimIoKind::WouldBlock
    );

    // Crash drops all FDs and all locks (both flock and range locks).
    fs.crash(1);
    assert_eq!(fs.open_fd_count(), 0);
    let fresh = fs.open("/lk", OpenHow::read_write()).unwrap();
    fs.flock(fresh, FlockMode::Exclusive).unwrap();
    fs.lock_range(fresh, 0, 16, true).unwrap();
    fs.close(fresh).unwrap();
}

// =============================================================================
// 7. All fault knobs
// =============================================================================

#[test]
fn all_fault_knobs_behave_independently_and_accurately() {
    let mut fs = SimFs::clean();
    fs.write_atomic("/f", &[1, 2, 3, 4]).unwrap(); // ops = 1

    // read_eio_at & meta_eio_at do NOT advance write `ops`.
    fs.set_faults(SimFsFaults {
        eio_at: 2,
        read_eio_at: 2,
        meta_eio_at: 2,
        ..SimFsFaults::clean()
    });
    let fd = fs.open("/f", OpenHow::read_write()).unwrap(); // meta_ops = 1
    assert_eq!(fs.stat("/f").unwrap_err().kind, SimIoKind::Io); // meta_ops = 2 -> EIO
    assert!(fs.stat_fd(fd).is_ok()); // meta_ops = 3
    assert!(fs.read("/f").is_ok()); // read_ops = 1
    assert_eq!(fs.read_some(fd, 4).unwrap_err().kind, SimIoKind::Io); // read_ops = 2 -> EIO
    assert_eq!(fs.read_at(fd, 1, 2).unwrap(), &[2, 3]); // read_ops = 3
    assert_eq!(fs.write_atomic("/g", &[9]).unwrap_err().kind, SimIoKind::Io); // ops = 2 -> EIO

    // eintr_mask = 0b101 fails calls 0 and 2 without mutating or advancing ops.
    fs.set_faults(SimFsFaults {
        eintr_mask: 0b101,
        ..SimFsFaults::clean()
    });
    assert_eq!(fs.read("/f").unwrap_err().kind, SimIoKind::Interrupted); // bit 0
    assert!(fs.read("/f").is_ok()); // bit 1
    assert_eq!(
        fs.write_at(fd, 0, &[7, 7]).unwrap_err().kind,
        SimIoKind::Interrupted
    ); // bit 2
    assert_eq!(fs.read("/f").unwrap(), &[1, 2, 3, 4]); // unchanged!
    fs.write_at(fd, 0, &[7, 7]).unwrap(); // bit 3 succeeds
    assert_eq!(fs.read("/f").unwrap(), &[7, 7, 3, 4]);

    // short_write_at applies len / 2 prefix then fails EIO (cursor advances by len / 2 on write_fd).
    fs.set_faults(SimFsFaults {
        short_write_at: 2,
        ..SimFsFaults::clean()
    });
    // write_ops is already 1 from the successful write_at above, so next write_fd is write_ops = 2.
    assert_eq!(
        fs.write_fd(fd, &[10, 20, 30, 40, 50, 60]).unwrap_err().kind,
        SimIoKind::Io
    );
    assert_eq!(fs.read("/f").unwrap(), &[10, 20, 30, 4]);

    fs.set_faults(SimFsFaults {
        short_write_at: 3,
        ..SimFsFaults::clean()
    });
    assert_eq!(
        fs.write_at(fd, 0, &[80, 81, 82, 83]).unwrap_err().kind,
        SimIoKind::Io
    );
    assert_eq!(fs.read("/f").unwrap(), &[80, 81, 30, 4]);

    // drop_dirty_on_sync_eio reverts live bytes back to last durable synced snapshot ([1,2,3,4]).
    // ops so far: 1 (write_atomic /f), 2 (failed write_atomic /g), 3 (write_at), 4 (write_fd), 5 (write_at) -> next is 6.
    fs.set_faults(SimFsFaults {
        eio_at: 6,
        drop_dirty_on_sync_eio: true,
        ..SimFsFaults::clean()
    });
    assert_eq!(fs.sync(fd).unwrap_err().kind, SimIoKind::Io);
    assert_eq!(fs.read("/f").unwrap(), &[1, 2, 3, 4]);
    fs.close(fd).unwrap();

    // ENOSPC: overwrite credits existing bytes, rejects u64::MAX truncate without overflow,
    // and accounts for unlinked open FDs until close.
    let mut cap_fs = SimFs::new(SimFsFaults {
        space: 100,
        ..SimFsFaults::clean()
    });
    cap_fs.write_atomic("/a", &[1u8; 80]).unwrap();
    cap_fs.write_atomic("/a", &[2u8; 100]).unwrap(); // credits old 80
    assert_eq!(
        cap_fs.write_atomic("/a", &[3u8; 101]).unwrap_err().kind,
        SimIoKind::NoSpace
    );
    let ufd = cap_fs.open("/a", OpenHow::read_write()).unwrap();
    assert_eq!(
        cap_fs.truncate(ufd, u64::MAX).unwrap_err().kind,
        SimIoKind::NoSpace
    );
    cap_fs.remove_file("/a").unwrap();
    assert_eq!(
        cap_fs.write_atomic("/b", &[1]).unwrap_err().kind,
        SimIoKind::NoSpace
    );
    cap_fs.close(ufd).unwrap();
    cap_fs.write_atomic("/b", &[4u8; 100]).unwrap();

    // SimFsFaults::from_choices: choice 0 disables each fault.
    let mut zero = SimTape::replaying(vec![0, 0]);
    assert_eq!(
        SimFsFaults::from_choices(&mut zero, 10, 1024),
        SimFsFaults::clean()
    );
}

// =============================================================================
// 8. run_cut_sweep: catches buggy writers AND passes durable temp+fsync+rename+dir-fsync
// =============================================================================

#[test]
fn cut_sweep_catches_buggy_writers_and_passes_durable_atomic_writer() {
    let seeds: Vec<u64> = (0..16).collect();
    let faults = SimFsFaults {
        subsector_tear: true,
        ..SimFsFaults::clean()
    };

    let check_state = |fs: &mut SimFs| -> Result<(), String> {
        if !fs.exists("/db/state").map_err(|e| e.to_string())? {
            return Ok(()); // before initial durable OLD write
        }
        let bytes = fs.read("/db/state").map_err(|e| e.to_string())?;
        if bytes == b"OLD-STATE-000" || bytes == b"NEW-STATE-999" {
            Ok(())
        } else {
            Err(format!("corrupt /db/state: {bytes:?}"))
        }
    };

    // 1. Buggy in-place overwrite writer (truncates /db/state and writes without atomic rename).
    let buggy_inplace = run_cut_sweep(
        faults,
        &seeds,
        |fs| {
            fs.create_dir_all("/db")?;
            fs.write_atomic("/db/state", b"OLD-STATE-000")?;
            let fd = fs.open("/db/state", OpenHow::write_create_trunc())?;
            fs.write_fd(fd, b"NEW-STATE-999")?;
            fs.sync(fd)?;
            fs.close(fd)?;
            Ok(())
        },
        check_state,
    );
    assert!(buggy_inplace.baseline_ok);
    assert!(!buggy_inplace.passed);
    assert!(buggy_inplace.first_failure.is_some());

    // 2. Buggy temp+rename writer missing fsync on temp file and parent dir.
    let buggy_nofsync = run_cut_sweep(
        faults,
        &seeds,
        |fs| {
            fs.create_dir_all("/db")?;
            fs.write_atomic("/db/state", b"OLD-STATE-000")?;
            let fd = fs.open("/db/state.tmp", OpenHow::write_create_trunc())?;
            fs.write_fd(fd, b"NEW-STATE-999")?;
            fs.close(fd)?;
            fs.rename("/db/state.tmp", "/db/state")?;
            Ok(())
        },
        check_state,
    );
    assert!(buggy_nofsync.baseline_ok);
    assert!(!buggy_nofsync.passed);
    assert!(buggy_nofsync.first_failure.is_some());

    // 3. Proper durable writer: write temp + fsync file + close + rename + fsync parent dir.
    let proper = run_cut_sweep(
        faults,
        &seeds,
        |fs| {
            fs.create_dir_all("/db")?;
            fs.write_atomic("/db/state", b"OLD-STATE-000")?;
            let fd = fs.open("/db/state.tmp", OpenHow::write_create_trunc())?;
            fs.write_fd(fd, b"NEW-STATE-999")?;
            fs.sync(fd)?;
            fs.close(fd)?;
            fs.rename("/db/state.tmp", "/db/state")?;
            let dfd = fs.open("/db", OpenHow::dir())?;
            fs.sync(dfd)?;
            fs.close(dfd)?;
            Ok(())
        },
        check_state,
    );
    assert!(proper.baseline_ok);
    assert!(proper.passed, "first_failure: {:?}", proper.first_failure);
    assert_eq!(proper.first_failure, None);
    assert!(proper.edges >= 6);
    assert_eq!(proper.checks, seeds.len() as u64 * (1 + 2 * proper.edges));

    // Verify fired cut freezes subsequent cleanup mutations (temp file survives until crash).
    let mut fs = SimFs::clean();
    fs.create_dir("/db").unwrap();
    fs.write_atomic("/db/tmp", b"keep").unwrap();
    fs.arm_cut(1, false);
    assert!(fs.write_atomic("/db/other", b"x").is_err());
    assert_eq!(fs.cut_state(), (1, true));
    assert!(fs.remove_file("/db/tmp").is_err());
    fs.crash(0);
    assert_eq!(fs.read("/db/tmp").unwrap(), b"keep");
}

// =============================================================================
// 9. Bit-exact SimTape explore + replaying_strict across crash schedules
// =============================================================================

#[test]
fn sim_tape_explore_and_strict_replay_are_bit_exact_across_crash_schedules() {
    fn run_schedule(tape: &mut SimTape) -> (SimFsFaults, Vec<(String, Vec<u8>)>) {
        let drawn = SimFsFaults::from_choices(tape, 10, 4096);
        let faults = SimFsFaults {
            ordered_volatile: true,
            subsector_tear: true,
            ..SimFsFaults::clean()
        };
        let mut fs = SimFs::new(faults);
        fs.create_dir_all("/a").unwrap();
        fs.create_dir_all("/b").unwrap();
        fs.write_atomic("/a/f1", &vec![0x11u8; 2 * SIMFS_SECTOR])
            .unwrap();
        fs.write_atomic("/b/f2", &vec![0x22u8; SIMFS_SECTOR])
            .unwrap();

        let fd1 = fs.open("/a/f1", OpenHow::read_write()).unwrap();
        fs.write_at(fd1, 0, &vec![0xAAu8; SIMFS_SECTOR]).unwrap();
        fs.sync_as(fd1, SyncMode::Ordered).unwrap();
        fs.write_at(fd1, SIMFS_SECTOR as u64, &vec![0xBBu8; SIMFS_SECTOR])
            .unwrap();
        fs.close(fd1).unwrap();

        let fd2 = fs.open("/b/f2", OpenHow::read_write()).unwrap();
        fs.write_at(fd2, 0, &vec![0xCCu8; SIMFS_SECTOR + 128])
            .unwrap();
        fs.close(fd2).unwrap();

        fs.rename("/a/f1", "/b/f1_moved").unwrap();
        put_file(&mut fs, "/a/unsynced", OpenHow::create_new(), b"tmp", false).unwrap();

        fs.crash_from(tape);
        assert_eq!(fs.live_snapshot(), fs.durable_snapshot());
        (drawn, fs.live_snapshot().into_iter().collect())
    }

    for seed in 0..64u64 {
        let mut explore = SimTape::fresh(seed.wrapping_mul(0x9E37_79B9) ^ 0xCAFE_BABE);
        let (faults_1, snap_1) = run_schedule(&mut explore);

        let recorded = explore.draws().to_vec();
        assert!(!recorded.is_empty());

        let mut strict = SimTape::replaying_strict(recorded);
        let (faults_2, snap_2) = run_schedule(&mut strict);

        assert_eq!(faults_1, faults_2, "seed {seed}: faults mismatch");
        assert_eq!(snap_1, snap_2, "seed {seed}: post-crash snapshot mismatch");
        assert_eq!(
            strict.check_exact(),
            None,
            "seed {seed}: strict replay drifted"
        );
    }

    // All-zero clamping tape picks minimal/healthy path: clean faults, drops barriers & unsynced
    // dirs, keeps durable base bytes verbatim.
    let mut zero = SimTape::replaying(vec![0; 64]);
    let (faults_0, snap_0) = run_schedule(&mut zero);
    assert_eq!(faults_0, SimFsFaults::clean());
    assert_eq!(snap_0.len(), 2);
    assert_eq!(snap_0[0].0, "/a/f1");
    assert_eq!(snap_0[0].1, vec![0x11u8; 2 * SIMFS_SECTOR]);
    assert_eq!(snap_0[1].0, "/b/f2");
    assert_eq!(snap_0[1].1, vec![0x22u8; SIMFS_SECTOR]);
}

// =============================================================================
// 10. Additional deep edge cases (recreated dirs, barrier+EIO, reset, baseline fail)
// =============================================================================

#[test]
fn recreated_dir_after_rename_and_parent_rename_after_file_move_never_lose_durable_data() {
    // Recreating /a after renaming /a -> /b and writing inside /a preserves both /a/new and /b/old.
    for seed in 0..32u64 {
        let mut fs = SimFs::clean();
        fs.create_dir("/a").unwrap();
        fs.write_atomic("/a/old", b"12").unwrap();
        fs.rename("/a", "/b").unwrap();
        fs.create_dir("/a").unwrap();
        fs.write_atomic("/a/new", b"34").unwrap();
        fs.crash(seed);

        assert_eq!(fs.read("/a/new").unwrap(), b"34");
        assert_eq!(fs.read("/b/old").unwrap(), b"12");
        assert_eq!(fs.list("/a").unwrap().len(), 1);
    }

    // Unrelated create_dir after unsynced dir rename must not leak ghost target dir.
    for seed in 0..32u64 {
        let mut fs = SimFs::clean();
        fs.create_dir("/old").unwrap();
        fs.write_atomic("/old/f", b"7").unwrap();
        fs.rename("/old", "/new").unwrap();
        fs.create_dir("/unrelated").unwrap();
        fs.crash(seed);

        assert!(fs.exists("/unrelated").unwrap());
        let ho = fs.exists("/old").unwrap();
        let hn = fs.exists("/new").unwrap();
        assert_ne!(ho, hn);
        if ho {
            assert_eq!(fs.read("/old/f").unwrap(), b"7");
        } else {
            assert_eq!(fs.read("/new/f").unwrap(), b"7");
        }
    }

    // Cross-dir move /a/x -> /b/y followed by renaming /a -> /a2 and syncing /a2 keeps /b/y.
    for seed in 0..32u64 {
        let mut fs = SimFs::clean();
        fs.create_dir("/a").unwrap();
        fs.create_dir("/b").unwrap();
        fs.write_atomic("/a/x", b"987").unwrap();
        fs.rename("/a/x", "/b/y").unwrap();
        fs.rename("/a", "/a2").unwrap();
        sync_dir(&mut fs, "/a2").unwrap();
        fs.crash(seed);

        assert_eq!(fs.read("/b/y").unwrap(), b"987");
        assert!(!fs.exists("/a/x").unwrap());
        assert!(!fs.exists("/a2/x").unwrap());
    }
}

#[test]
fn drop_dirty_on_sync_eio_drops_only_failing_inode_barriers_and_preserves_siblings() {
    let mut fs = SimFs::new(SimFsFaults {
        ordered_volatile: true,
        drop_dirty_on_sync_eio: true,
        ..SimFsFaults::clean()
    });
    fs.write_atomic("/f", &[1, 2]).unwrap(); // ops = 1
    fs.write_atomic("/w", &[3, 4]).unwrap(); // ops = 2
    let ffd = fs.open("/f", OpenHow::read_write()).unwrap();
    let wfd = fs.open("/w", OpenHow::read_write()).unwrap();
    fs.write_at(ffd, 0, &[9, 9]).unwrap(); // ops = 3
    fs.sync_as(ffd, SyncMode::Ordered).unwrap(); // ops = 4
    fs.write_at(wfd, 0, &[8, 8]).unwrap(); // ops = 5
    fs.sync_as(wfd, SyncMode::Ordered).unwrap(); // ops = 6

    // Fail sync(ffd) at ops = 7: /f reverts to [1, 2] and its barrier drops, while /w's barrier stays!
    fs.set_faults(SimFsFaults {
        eio_at: 7,
        ordered_volatile: true,
        drop_dirty_on_sync_eio: true,
        ..SimFsFaults::clean()
    });
    assert_eq!(fs.sync(ffd).unwrap_err().kind, SimIoKind::Io);
    assert_eq!(fs.read("/f").unwrap(), &[1, 2]);
    assert_eq!(fs.read("/w").unwrap(), &[8, 8]);
    fs.close(ffd).unwrap();
    fs.close(wfd).unwrap();

    // Crash choosing to keep the surviving barrier (index 1 of 1) keeps /w=[8,8] and /f=[1,2].
    let mut tape = SimTape::replaying(vec![1, 0, 0, 0]);
    fs.crash_from(&mut tape);
    assert_eq!(fs.read("/f").unwrap(), &[1, 2]);
    assert_eq!(fs.read("/w").unwrap(), &[8, 8]);
}

#[test]
fn reset_clears_state_counters_and_cuts_while_preserving_faults_and_cut_sweep_reports_baseline_fail(
) {
    let faults = SimFsFaults {
        eio_at: 2,
        subsector_tear: true,
        ..SimFsFaults::clean()
    };
    let mut fs = SimFs::new(faults);
    fs.create_dir("/x").unwrap();
    fs.write_atomic("/x/a", b"1").unwrap(); // ops = 1
    assert_eq!(
        fs.write_atomic("/x/b", b"2").unwrap_err().kind,
        SimIoKind::Io
    ); // ops = 2 -> EIO
    let fd = fs.open("/x/a", OpenHow::read_only()).unwrap();
    fs.arm_cut(1, false);
    assert!(fs.write_atomic("/x/c", b"3").is_err());
    assert_eq!(fs.cut_state(), (1, true));
    assert_eq!(fs.open_fd_count(), 1);
    let _ = fd;

    fs.reset();
    assert_eq!(fs.faults(), faults);
    assert_eq!(fs.open_fd_count(), 0);
    assert_eq!(fs.cut_state(), (0, false));
    assert!(!fs.exists("/x").unwrap());
    // ops counter restarted from 0, so ops = 1 succeeds and ops = 2 hits eio_at = 2 again.
    fs.write_atomic("/fresh", b"ok").unwrap();
    assert_eq!(
        fs.write_atomic("/fail2", b"no").unwrap_err().kind,
        SimIoKind::Io
    );

    // run_cut_sweep reports baseline failure cleanly.
    let res = run_cut_sweep(
        SimFsFaults::clean(),
        &[0, 1],
        |f| {
            f.read("/does-not-exist")?;
            Ok(())
        },
        |_f| Ok(()),
    );
    assert!(!res.baseline_ok);
    assert!(!res.passed);
    assert_eq!(res.edges, 0);
    assert_eq!(res.checks, 0);
    let (edge, before, seed, msg) = res.first_failure.expect("baseline failure details");
    assert_eq!((edge, before, seed), (0, false, 0));
    assert!(msg.contains("baseline failed"));
}

#[test]
fn write_atomic_retires_displaced_pending_cross_dir_rename_without_touching_unrelated_moves() {
    let mut fs = SimFs::clean();
    for d in ["/a", "/b", "/u", "/v"] {
        fs.create_dir(d).unwrap();
    }
    fs.write_atomic("/a/x", &[1]).unwrap();
    fs.write_atomic("/u/p", &[9]).unwrap();
    fs.rename("/a/x", "/b/y").unwrap();
    fs.rename("/u/p", "/v/q").unwrap();
    fs.write_atomic("/b/y", &[2]).unwrap();

    let dur = fs.durable_snapshot();
    assert_eq!(dur.len(), 2);
    assert_eq!(dur.get("/b/y").unwrap(), &[2]);
    assert_eq!(dur.get("/u/p").unwrap(), &[9]);
    assert!(!dur.contains_key("/a/x"));
    assert!(!dur.contains_key("/v/q"));
}

// =============================================================================
// 11. Regression tests for t608 review defects (D1, D3, D8, D9)
// =============================================================================

#[test]
fn d1_replacing_durable_file_or_symlink_with_dir_preserves_posix_disjointness() {
    // 1. Nested durable file -> unsynced unlink -> create_dir_all -> write_atomic child -> crash.
    {
        let mut fs = SimFs::clean();
        fs.write_atomic("/p", b"durable-file").unwrap();
        fs.remove_file("/p").unwrap(); // parent "/" never fsynced
        fs.create_dir_all("/p/q").unwrap();
        fs.write_atomic("/p/q/f", b"child").unwrap();

        let mut zero = SimTape::replaying(vec![]);
        fs.crash_from(&mut zero);

        let entries = fs.list("/").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "p");
        assert_eq!(entries[0].kind, FileKind::Dir);
        assert_eq!(fs.stat("/p").unwrap().kind, FileKind::Dir);
        assert_eq!(fs.read("/p").unwrap_err().kind, SimIoKind::IsADirectory);
        assert_eq!(fs.read("/p/q/f").unwrap(), b"child");
        assert!(!fs.durable_snapshot().contains_key("/p"));
    }

    // 2. Two-line form across 32 crash seeds (file replaced by dir).
    for seed in 0..32u64 {
        let mut fs = SimFs::clean();
        fs.write_atomic("/p", b"durable-file").unwrap();
        fs.remove_file("/p").unwrap();
        fs.create_dir("/p").unwrap();
        fs.crash(seed);

        let entries = fs.list("/").unwrap();
        assert_eq!(
            entries.len(),
            1,
            "seed {seed}: duplicate entries {entries:?}"
        );
        assert_eq!(entries[0].kind, FileKind::Dir);
        assert_eq!(fs.list("/p").unwrap(), vec![]);
        assert!(!fs.durable_snapshot().contains_key("/p"));
    }

    // 3. Symlink replaced by dir (zero tape + 32 seeds).
    for seed in 0..32u64 {
        let mut fs = SimFs::clean();
        fs.write_atomic("/t", b"target").unwrap();
        fs.symlink("/t", "/p").unwrap();
        sync_dir(&mut fs, "/").unwrap();
        fs.remove_file("/p").unwrap();
        fs.create_dir("/p").unwrap();
        if seed == 0 {
            let mut zero = SimTape::replaying(vec![]);
            fs.crash_from(&mut zero);
        } else {
            fs.crash(seed);
        }

        let entries = fs.list("/").unwrap();
        let names: Vec<(&str, FileKind)> =
            entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(
            names,
            vec![("p", FileKind::Dir), ("t", FileKind::File)],
            "seed {seed}"
        );
        assert_eq!(
            fs.read_link("/p").unwrap_err().kind,
            SimIoKind::InvalidInput
        );
        assert_eq!(fs.list("/p").unwrap(), vec![]);
    }

    // 4. Cross-dir file rename + create_dir at old source + durable child + sync destination dir
    //    must keep BOTH the moved file and the newly created directory subtree.
    for seed in 0..16u64 {
        let mut fs = SimFs::clean();
        fs.create_dir("/d1").unwrap();
        fs.create_dir("/d2").unwrap();
        fs.write_atomic("/d1/x", b"moved").unwrap();
        fs.rename("/d1/x", "/d2/y").unwrap();
        fs.create_dir("/d1/x").unwrap();
        fs.write_atomic("/d1/x/child", b"keep-child").unwrap();
        sync_dir(&mut fs, "/d2").unwrap();
        fs.crash(seed);

        assert_eq!(fs.read("/d2/y").unwrap(), b"moved");
        assert_eq!(fs.stat("/d1/x").unwrap().kind, FileKind::Dir);
        assert_eq!(fs.read("/d1/x/child").unwrap(), b"keep-child");
    }

    // 5. Converse: durable directory removed and replaced by a file or symlink.
    {
        let mut fs = SimFs::clean();
        fs.create_dir("/p").unwrap();
        fs.remove_dir("/p").unwrap();
        fs.write_atomic("/p", b"now-file").unwrap();
        let mut zero = SimTape::replaying(vec![]);
        fs.crash_from(&mut zero);
        assert_eq!(fs.list("/").unwrap().len(), 1);
        assert_eq!(fs.stat("/p").unwrap().kind, FileKind::File);
        assert_eq!(fs.read("/p").unwrap(), b"now-file");
    }
    {
        let mut fs = SimFs::clean();
        fs.create_dir("/p").unwrap();
        fs.write_atomic("/t", b"t").unwrap();
        fs.remove_dir("/p").unwrap();
        fs.symlink("/t", "/p").unwrap();
        sync_dir(&mut fs, "/").unwrap();
        let mut zero = SimTape::replaying(vec![]);
        fs.crash_from(&mut zero);
        let entries = fs.list("/").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(fs.symlink_stat("/p").unwrap().kind, FileKind::Symlink);
        assert_eq!(fs.read_link("/p").unwrap(), "/t");
    }
}

#[test]
fn d3_hard_link_aliases_share_exact_torn_bytes_and_second_crash_is_noop() {
    for subsector_tear in [false, true] {
        let faults = SimFsFaults {
            subsector_tear,
            ..SimFsFaults::clean()
        };
        let base = vec![1u8; 2048];
        let cur = vec![2u8; 2048];
        let mut saw_torn = false;

        for seed in 0..64u64 {
            let mut fs = SimFs::new(faults);
            fs.write_atomic("/a", &base).unwrap();
            fs.hard_link("/a", "/b").unwrap();
            sync_dir(&mut fs, "/").unwrap();
            let fd = fs.open("/a", OpenHow::read_write()).unwrap();
            fs.write_at(fd, 0, &cur).unwrap();
            fs.close(fd).unwrap();

            fs.crash(seed);

            let a = fs.read("/a").unwrap();
            let b = fs.read("/b").unwrap();
            assert_eq!(
                a, b,
                "subsector={subsector_tear} seed={seed}: hard-link aliases diverged"
            );
            let st_a = fs.stat("/a").unwrap();
            let st_b = fs.stat("/b").unwrap();
            assert_eq!(st_a.ino, st_b.ino);
            assert_eq!(st_a.nlink, 2);
            assert_eq!(st_b.nlink, 2);

            let rfd = fs.open("/a", OpenHow::read_only()).unwrap();
            let via_fd = fs.read_at(rfd, 0, 4096).unwrap();
            fs.close(rfd).unwrap();
            assert_eq!(
                via_fd, a,
                "seed={seed}: open(/a) read differed from read(/a)"
            );

            if a != base && a != cur {
                saw_torn = true;
            }

            // A second crash with any other seed must be a strict no-op.
            let snap_before = fs.durable_snapshot();
            fs.crash(seed ^ 0xA5A5_5A5A);
            assert_eq!(
                fs.durable_snapshot(),
                snap_before,
                "seed={seed}: second crash mutated disk"
            );
            assert_eq!(fs.live_snapshot(), snap_before);
            assert_eq!(fs.read("/a").unwrap(), a);
            assert_eq!(fs.read("/b").unwrap(), a);
        }
        assert!(
            saw_torn,
            "subsector={subsector_tear}: expected at least one torn outcome across 64 seeds"
        );
    }

    // Also verify crash_from + strict SimTape replay keeps hard-link aliases identical.
    for seed in 0..32u64 {
        let make = || {
            let mut fs = SimFs::new(SimFsFaults {
                subsector_tear: true,
                ..SimFsFaults::clean()
            });
            fs.write_atomic("/a", &vec![0x11u8; 2048]).unwrap();
            fs.hard_link("/a", "/b").unwrap();
            sync_dir(&mut fs, "/").unwrap();
            let fd = fs.open("/b", OpenHow::read_write()).unwrap();
            fs.write_at(fd, 0, &vec![0x22u8; 2048]).unwrap();
            fs.close(fd).unwrap();
            fs
        };
        let mut fs1 = make();
        let mut explore = SimTape::fresh(seed + 1000);
        fs1.crash_from(&mut explore);
        let a1 = fs1.read("/a").unwrap();
        assert_eq!(a1, fs1.read("/b").unwrap());

        let mut fs2 = make();
        let mut strict = SimTape::replaying_strict(explore.draws().to_vec());
        fs2.crash_from(&mut strict);
        assert_eq!(strict.check_exact(), None);
        assert_eq!(fs2.read("/a").unwrap(), a1);
        assert_eq!(fs2.read("/b").unwrap(), a1);
    }
}

#[test]
fn d8_dir_created_after_ordered_barrier_survives_barrier_replay() {
    // 1. Exact Opus repro: Ordered root barrier -> create_dir("/newdir") -> Stable sync on /x ->
    //    all-zero crash. Must match ordered_volatile = false.
    for vol in [false, true] {
        let mut fs = SimFs::new(SimFsFaults {
            ordered_volatile: vol,
            ..SimFsFaults::clean()
        });
        fs.write_atomic("/x", b"x").unwrap();
        let d = fs.open("/", OpenHow::dir()).unwrap();
        fs.sync_as(d, SyncMode::Ordered).unwrap();
        fs.close(d).unwrap();

        fs.create_dir("/newdir").unwrap();

        let x = fs.open("/x", OpenHow::read_write()).unwrap();
        fs.sync(x).unwrap();
        fs.close(x).unwrap();

        let mut zero = SimTape::replaying(vec![]);
        fs.crash_from(&mut zero);
        assert!(
            fs.exists("/newdir").unwrap(),
            "ordered_volatile={vol}: /newdir disappeared after crash"
        );
        assert_eq!(fs.stat("/newdir").unwrap().kind, FileKind::Dir);
    }

    // 2. Crash selecting the Ordered barrier directly (keep = 1) also keeps /newdir.
    {
        let mut fs = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        let d = fs.open("/", OpenHow::dir()).unwrap();
        fs.sync_as(d, SyncMode::Ordered).unwrap();
        fs.close(d).unwrap();
        fs.create_dir_all("/newdir/sub").unwrap();

        let mut tape = SimTape::replaying(vec![1]);
        fs.crash_from(&mut tape);
        assert!(fs.exists("/newdir").unwrap());
        assert!(fs.exists("/newdir/sub").unwrap());
    }

    // 3. Dir created after b0 and then removed before b1:
    //    keep=0 -> survives, keep=1 -> survives, keep=2 -> removed by b1.
    for (keep, expect_exists) in [(0u64, true), (1, true), (2, false)] {
        let mut fs = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        let root = fs.open("/", OpenHow::dir()).unwrap();
        fs.sync_as(root, SyncMode::Ordered).unwrap(); // b0
        fs.create_dir("/ephemeral").unwrap();
        fs.remove_dir("/ephemeral").unwrap();
        fs.sync_as(root, SyncMode::Ordered).unwrap(); // b1
        fs.close(root).unwrap();

        let mut tape = SimTape::replaying(vec![keep]);
        fs.crash_from(&mut tape);
        assert_eq!(
            fs.exists("/ephemeral").unwrap(),
            expect_exists,
            "keep={keep}"
        );
    }

    // 4. Pre-barrier removed dir tree recreated after b0: old contents drop, new dir survives!
    {
        let mut fs = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.create_dir("/d").unwrap();
        fs.write_atomic("/d/old", b"stale").unwrap();
        fs.remove_tree("/d").unwrap();
        let root = fs.open("/", OpenHow::dir()).unwrap();
        fs.sync_as(root, SyncMode::Ordered).unwrap();
        fs.close(root).unwrap();
        fs.create_dir("/d").unwrap();
        fs.write_atomic("/x", b"trigger-drain").unwrap();

        let mut zero = SimTape::replaying(vec![]);
        fs.crash_from(&mut zero);
        assert_eq!(fs.stat("/d").unwrap().kind, FileKind::Dir);
        assert!(!fs.exists("/d/old").unwrap());
    }

    // 5. Pre-barrier file replaced by post-barrier dir before Ordered barrier drains:
    //    remains a Dir (no D1 collision, no revert to File).
    {
        let mut fs = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.write_atomic("/p", b"old-file").unwrap();
        fs.write_atomic("/x", b"x").unwrap();
        let root = fs.open("/", OpenHow::dir()).unwrap();
        fs.sync_as(root, SyncMode::Ordered).unwrap();
        fs.close(root).unwrap();
        fs.remove_file("/p").unwrap();
        fs.create_dir("/p").unwrap();
        let x = fs.open("/x", OpenHow::read_write()).unwrap();
        fs.sync(x).unwrap();
        fs.close(x).unwrap();

        let mut zero = SimTape::replaying(vec![]);
        fs.crash_from(&mut zero);
        let entries = fs.list("/").unwrap();
        let names: Vec<(&str, FileKind)> =
            entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(names, vec![("p", FileKind::Dir), ("x", FileKind::File)]);
        assert_eq!(fs.stat("/p").unwrap().kind, FileKind::Dir);
    }

    // 6. Recreating a nested subdir under a parent whose removal is unsynced while an Ordered
    //    barrier drops the old subdir must still preserve the recreated subdir and its children.
    {
        let mut fs = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.create_dir_all("/d1/t").unwrap();
        fs.remove_tree("/d1/t").unwrap();
        let d1 = fs.open("/d1", OpenHow::dir()).unwrap();
        fs.sync_as(d1, SyncMode::Ordered).unwrap();
        fs.close(d1).unwrap();
        fs.remove_dir("/d1").unwrap();
        fs.create_dir_all("/d1/t/a").unwrap();

        let mut tape = SimTape::replaying(vec![1]);
        fs.crash_from(&mut tape);
        assert!(fs.exists("/d1/t").unwrap());
        assert!(fs.exists("/d1/t/a").unwrap());
    }

    // 7. A renamed directory created AFTER a dropped barrier must NOT leak when an unrelated
    //    directory is created afterward and only the earlier barrier is kept.
    {
        let mut fs = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        fs.create_dir_all("/d0/s").unwrap();
        let ds = fs.open("/d0/s", OpenHow::dir()).unwrap();
        fs.sync_as(ds, SyncMode::Ordered).unwrap(); // b0
        fs.close(ds).unwrap();
        fs.create_dir("/d0/b").unwrap();
        let root = fs.open("/", OpenHow::dir()).unwrap();
        fs.sync_as(root, SyncMode::Ordered).unwrap(); // b1
        fs.close(root).unwrap();
        fs.rename("/d0/b", "/d0/s/s").unwrap();
        fs.create_dir("/a").unwrap();

        let mut tape = SimTape::replaying(vec![1]);
        fs.crash_from(&mut tape);
        assert!(fs.exists("/a").unwrap());
        assert!(fs.exists("/d0/b").unwrap());
        assert!(!fs.exists("/d0/s/s").unwrap());
    }
}

#[test]
fn d9_huge_truncate_and_write_at_return_nospace_without_oom() {
    let mut fs = SimFs::clean();
    fs.write_atomic("/f", b"seed").unwrap();
    let fd = fs.open("/f", OpenHow::read_write()).unwrap();

    // i64::MAX truncate and write_at near i64::MAX must return NoSpace, not abort with OOM.
    assert_eq!(
        fs.truncate(fd, i64::MAX as u64).unwrap_err().kind,
        SimIoKind::NoSpace
    );
    assert_eq!(
        fs.write_at(fd, (i64::MAX as u64) - 1, b"x")
            .unwrap_err()
            .kind,
        SimIoKind::NoSpace
    );
    assert_eq!(
        fs.truncate(fd, SIMFS_MAX_FILE_BYTES + 1).unwrap_err().kind,
        SimIoKind::NoSpace
    );
    assert_eq!(
        fs.write_at(fd, SIMFS_MAX_FILE_BYTES, b"x")
            .unwrap_err()
            .kind,
        SimIoKind::NoSpace
    );
    assert_eq!(
        fs.write_at(fd, SIMFS_MAX_FILE_BYTES - 1, b"xy")
            .unwrap_err()
            .kind,
        SimIoKind::NoSpace
    );

    // File contents remain intact and normal writes still succeed.
    assert_eq!(fs.read("/f").unwrap(), b"seed");
    fs.write_at(fd, 4, b"!").unwrap();
    assert_eq!(fs.read("/f").unwrap(), b"seed!");
    fs.close(fd).unwrap();

    // Even if `space` is configured above SIMFS_MAX_FILE_BYTES, the virtual cap still prevents OOM.
    let mut huge_space = SimFs::new(SimFsFaults {
        space: u64::MAX,
        ..SimFsFaults::clean()
    });
    huge_space.write_atomic("/g", b"ok").unwrap();
    let gfd = huge_space.open("/g", OpenHow::read_write()).unwrap();
    assert_eq!(
        huge_space.truncate(gfd, i64::MAX as u64).unwrap_err().kind,
        SimIoKind::NoSpace
    );
    assert_eq!(
        huge_space
            .write_at(gfd, (i64::MAX as u64) - 1, b"x")
            .unwrap_err()
            .kind,
        SimIoKind::NoSpace
    );
    huge_space.close(gfd).unwrap();
}

#[test]
fn fuzzed_post_crash_invariants_and_ordered_volatile_equivalence() {
    use glyph_sim::env::{mix64, SPLITMIX_GAMMA};
    use std::collections::BTreeMap;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, bound: u64) -> u64 {
            self.0 = self.0.wrapping_add(SPLITMIX_GAMMA);
            mix64(self.0) % bound.max(1)
        }
    }

    #[derive(Clone)]
    enum Op {
        Mkdir(String),
        Put(String, Vec<u8>, bool),
        WriteAt(String, u64, Vec<u8>),
        Trunc(String, u64),
        Rename(String, String),
        Exch(String, String),
        Link(String, String),
        Sym(String, String),
        Rm(String),
        Rmdir(String),
        RmTree(String),
        SyncF(String, bool),
        SyncD(String, bool),
        Atomic(String, Vec<u8>),
    }

    const DIRS: [&str; 5] = ["/", "/d0", "/d1", "/d0/s", "/d1/t"];
    const NAMES: [&str; 4] = ["a", "b", "c", "s"];

    fn rpath(r: &mut Rng) -> String {
        let d = DIRS[r.next(5) as usize];
        let n = NAMES[r.next(4) as usize];
        if d == "/" {
            format!("/{n}")
        } else {
            format!("{d}/{n}")
        }
    }
    fn rdir(r: &mut Rng) -> String {
        DIRS[r.next(5) as usize].to_owned()
    }
    fn rbytes(r: &mut Rng) -> Vec<u8> {
        let n = r.next(1100) as usize;
        let b = 1 + r.next(250) as u8;
        vec![b; n]
    }
    fn gen(r: &mut Rng, ordered_only: bool) -> Op {
        loop {
            let op = match r.next(14) {
                0 => Op::Mkdir(if r.next(2) == 0 { rdir(r) } else { rpath(r) }),
                1 => Op::Put(rpath(r), rbytes(r), r.next(2) == 0),
                2 => Op::WriteAt(rpath(r), r.next(800), rbytes(r)),
                3 => Op::Trunc(rpath(r), r.next(1100)),
                4 => Op::Rename(
                    if r.next(4) == 0 { rdir(r) } else { rpath(r) },
                    if r.next(4) == 0 { rdir(r) } else { rpath(r) },
                ),
                5 => Op::Exch(
                    if r.next(4) == 0 { rdir(r) } else { rpath(r) },
                    if r.next(4) == 0 { rdir(r) } else { rpath(r) },
                ),
                6 => Op::Link(rpath(r), rpath(r)),
                7 => Op::Sym(if r.next(2) == 0 { rdir(r) } else { rpath(r) }, rpath(r)),
                8 => Op::Rm(rpath(r)),
                9 => Op::Rmdir(rdir(r)),
                10 => Op::RmTree(if r.next(2) == 0 { rdir(r) } else { rpath(r) }),
                11 => Op::SyncF(rpath(r), ordered_only || r.next(2) == 0),
                12 => Op::SyncD(rdir(r), ordered_only || r.next(2) == 0),
                _ => Op::Atomic(rpath(r), rbytes(r)),
            };
            if ordered_only && matches!(op, Op::Atomic(..) | Op::Put(_, _, true)) {
                continue;
            }
            return op;
        }
    }
    fn apply(fs: &mut SimFs, op: &Op, skip_sync: bool) -> bool {
        match op {
            Op::Mkdir(p) => {
                let _ = fs.create_dir_all(p);
            }
            Op::Put(p, b, sync) => {
                if let Ok(fd) = fs.open(p, OpenHow::write_create_trunc()) {
                    let _ = fs.write_fd(fd, b);
                    if *sync {
                        let _ = fs.sync(fd);
                    }
                    let _ = fs.close(fd);
                }
            }
            Op::WriteAt(p, o, b) => {
                if let Ok(fd) = fs.open(p, OpenHow::read_write()) {
                    let _ = fs.write_at(fd, *o, b);
                    let _ = fs.close(fd);
                }
            }
            Op::Trunc(p, l) => {
                if let Ok(fd) = fs.open(p, OpenHow::read_write()) {
                    let _ = fs.truncate(fd, *l);
                    let _ = fs.close(fd);
                }
            }
            Op::Rename(a, b) => {
                let _ = fs.rename(a, b);
            }
            Op::Exch(a, b) => {
                let _ = fs.exchange(a, b);
            }
            Op::Link(a, b) => {
                let _ = fs.hard_link(a, b);
            }
            Op::Sym(t, l) => {
                let _ = fs.symlink(t, l);
            }
            Op::Rm(p) => {
                let _ = fs.remove_file(p);
            }
            Op::Rmdir(p) => {
                let _ = fs.remove_dir(p);
            }
            Op::RmTree(p) => {
                if p != "/" {
                    let _ = fs.remove_tree(p);
                }
            }
            Op::SyncF(p, ordered) => {
                if let Ok(fd) = fs.open(p, OpenHow::read_write()) {
                    let mut ok = false;
                    if !skip_sync {
                        ok = fs
                            .sync_as(
                                fd,
                                if *ordered {
                                    SyncMode::Ordered
                                } else {
                                    SyncMode::Stable
                                },
                            )
                            .is_ok();
                    }
                    let _ = fs.close(fd);
                    return ok || skip_sync;
                }
            }
            Op::SyncD(p, ordered) => {
                if let Ok(fd) = fs.open(p, OpenHow::dir()) {
                    let mut ok = false;
                    if !skip_sync {
                        ok = fs
                            .sync_as(
                                fd,
                                if *ordered {
                                    SyncMode::Ordered
                                } else {
                                    SyncMode::Stable
                                },
                            )
                            .is_ok();
                    }
                    let _ = fs.close(fd);
                    return ok || skip_sync;
                }
            }
            Op::Atomic(p, b) => {
                let _ = fs.write_atomic(p, b);
            }
        }
        false
    }
    fn dump_and_verify(fs: &mut SimFs) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut by_ino: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut stack = vec!["/".to_owned()];
        while let Some(d) = stack.pop() {
            out.insert(d.clone(), "DIR".to_owned());
            let ents = fs.list(&d).unwrap();
            let mut seen_names = std::collections::BTreeSet::new();
            for e in ents {
                assert!(
                    seen_names.insert(e.name.clone()),
                    "duplicate entry {:?} in {d}",
                    e.name
                );
                let p = if d == "/" {
                    format!("/{}", e.name)
                } else {
                    format!("{d}/{}", e.name)
                };
                match e.kind {
                    FileKind::Dir => stack.push(p),
                    FileKind::File => {
                        let st = fs.symlink_stat(&p).unwrap();
                        let b = fs.read(&p).unwrap();
                        if let Some(prev) = by_ino.get(&st.ino) {
                            assert_eq!(prev, &b, "hard-link inode {} diverged at {p}", st.ino);
                        } else {
                            by_ino.insert(st.ino, b.clone());
                        }
                        out.insert(
                            p,
                            format!("FILE nlink={} len={} {:?}", st.nlink, b.len(), b),
                        );
                    }
                    FileKind::Symlink => {
                        let t = fs.read_link(&p).unwrap();
                        out.insert(p, format!("LINK {t}"));
                    }
                }
            }
        }
        out
    }

    // Part A: Post-crash well-formedness + hard-link consistency + second-crash idempotence (D1 & D3).
    for seed in 0..120u64 {
        let mut r = Rng(seed * 31337 + 5);
        let vol = seed % 2 == 0;
        let mut fs = SimFs::new(SimFsFaults {
            subsector_tear: true,
            ordered_volatile: vol,
            ..SimFsFaults::clean()
        });
        fs.create_dir_all("/d0/s").unwrap();
        fs.create_dir_all("/d1/t").unwrap();
        for _ in 0..6 {
            let op = Op::Put(rpath(&mut r), rbytes(&mut r), false);
            apply(&mut fs, &op, false);
        }
        for _ in 0..25 {
            let op = gen(&mut r, false);
            apply(&mut fs, &op, false);
        }

        fs.crash(seed);
        let d1 = dump_and_verify(&mut fs);
        assert_eq!(fs.live_snapshot(), fs.durable_snapshot());
        fs.crash(seed ^ 0xABCD_EF01);
        let d2 = dump_and_verify(&mut fs);
        assert_eq!(
            d1, d2,
            "seed {seed} (vol={vol}): second crash changed state"
        );
    }

    // Part B: Ordered-volatile prefix k == first k syncs Stable, WITHOUT front-loading mkdir (D8).
    for seed in 0..120u64 {
        let mut r = Rng(seed * 15485863 + 11);
        let mut ops = vec![Op::Mkdir("/d0/s".to_owned()), Op::Mkdir("/d1/t".to_owned())];
        for _ in 0..6 {
            ops.push(Op::Put(rpath(&mut r), rbytes(&mut r), false));
        }
        for _ in 0..14 {
            ops.push(gen(&mut r, true));
        }
        let mut a = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        for op in &ops {
            apply(&mut a, op, false);
        }
        let n = a.ordered_epoch();
        for keep in 0..=n {
            let mut a2 = a.clone();
            let mut t = SimTape::replaying(vec![keep]);
            a2.crash_from(&mut t);
            let got = dump_and_verify(&mut a2);

            let mut b = SimFs::clean();
            let mut seen = 0u64;
            for op in &ops {
                let is_sync = matches!(op, Op::SyncF(..) | Op::SyncD(..));
                let skip = is_sync && seen >= keep;
                if is_sync {
                    let before = b.clone();
                    let did = apply(&mut b, op, skip);
                    if did {
                        seen += 1;
                    } else {
                        b = before;
                        apply(&mut b, op, skip);
                    }
                } else {
                    apply(&mut b, op, false);
                }
            }
            let mut z = SimTape::replaying(vec![]);
            b.crash_from(&mut z);
            let want = dump_and_verify(&mut b);
            assert_eq!(
                got, want,
                "seed {seed} keep={keep}/{n}: ordered_volatile diverged from stable"
            );
        }
    }
}

#[test]
fn c1_rename_away_plus_mkdir_at_old_name_never_loses_durable_file() {
    // 1. Same-directory rename + mkdir at old name: across all-zero crash and 32 seeds, DATA
    //    must survive at either /p or /q with zero file+dir collisions.
    for seed in [None, Some(0), Some(1), Some(2), Some(3), Some(7), Some(19)] {
        let mut fs = SimFs::clean();
        fs.write_atomic("/p", b"DATA").unwrap();
        fs.rename("/p", "/q").unwrap();
        fs.create_dir("/p").unwrap();
        match seed {
            None => {
                let mut zero = SimTape::replaying(vec![]);
                fs.crash_from(&mut zero);
            }
            Some(s) => fs.crash(s),
        }
        let snap = fs.durable_snapshot();
        for k in snap.keys() {
            assert!(
                fs.list(k).is_err(),
                "seed {seed:?}: path {k} is both file and dir"
            );
        }
        let has_data = snap.values().any(|v| v.as_slice() == b"DATA");
        assert!(has_data, "seed {seed:?}: durable DATA lost: {snap:?}");
    }

    // 2. Cross-directory rename + mkdir at old name.
    for seed in [None, Some(0), Some(1), Some(2), Some(3)] {
        let mut fs = SimFs::clean();
        fs.create_dir("/d").unwrap();
        fs.write_atomic("/p", b"CROSS-DATA").unwrap();
        fs.rename("/p", "/d/q").unwrap();
        fs.create_dir("/p").unwrap();
        match seed {
            None => {
                let mut zero = SimTape::replaying(vec![]);
                fs.crash_from(&mut zero);
            }
            Some(s) => fs.crash(s),
        }
        let snap = fs.durable_snapshot();
        assert!(
            snap.values().any(|v| v.as_slice() == b"CROSS-DATA"),
            "seed {seed:?}: cross-dir DATA lost: {snap:?}"
        );
        for k in snap.keys() {
            assert!(fs.list(k).is_err());
        }
    }

    // 3. Directory form: durable /d0/s/a; rename(/d0/s, /c); create_dir_all(/d0/s/a).
    for seed in [None, Some(0), Some(1), Some(2), Some(3)] {
        let mut fs = SimFs::clean();
        fs.create_dir_all("/d0/s").unwrap();
        fs.write_atomic("/d0/s/a", b"DIR-FORM-DATA").unwrap();
        fs.rename("/d0/s", "/c").unwrap();
        fs.create_dir_all("/d0/s/a").unwrap();
        match seed {
            None => {
                let mut zero = SimTape::replaying(vec![]);
                fs.crash_from(&mut zero);
            }
            Some(s) => fs.crash(s),
        }
        let snap = fs.durable_snapshot();
        assert!(
            snap.values().any(|v| v.as_slice() == b"DIR-FORM-DATA"),
            "seed {seed:?}: dir-form DATA lost: {snap:?}"
        );
        for k in snap.keys() {
            assert!(fs.list(k).is_err());
        }
    }

    // 4. Rename away + mkdir + durable write_atomic inside the new dir: BOTH moved file AND
    //    new durable child must survive all-zero crash!
    {
        let mut fs = SimFs::clean();
        fs.write_atomic("/p", b"MOVED-DATA").unwrap();
        fs.rename("/p", "/q").unwrap();
        fs.create_dir_all("/p/sub").unwrap();
        fs.write_atomic("/p/sub/f", b"NEW-CHILD").unwrap();
        let mut zero = SimTape::replaying(vec![]);
        fs.crash_from(&mut zero);
        assert_eq!(fs.read("/q").unwrap(), b"MOVED-DATA");
        assert_eq!(fs.read("/p/sub/f").unwrap(), b"NEW-CHILD");
        assert_eq!(fs.stat("/p").unwrap().kind, FileKind::Dir);
    }

    // 5. Ordered barriers + deferred dirs (seed=601): earlier kept barrier must not prematurely
    //    land a deferred dir over a file that a later kept barrier is about to make durable.
    {
        let mut ord = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        ord.create_dir_all("/d1/t").unwrap();
        let fd = ord.open("/d1/t/a", OpenHow::write_create_trunc()).unwrap();
        ord.close(fd).unwrap();
        let root_fd = ord.open("/", OpenHow::dir()).unwrap();
        ord.sync_as(root_fd, SyncMode::Ordered).unwrap();
        ord.close(root_fd).unwrap();
        let t_fd = ord.open("/d1/t", OpenHow::dir()).unwrap();
        ord.sync_as(t_fd, SyncMode::Ordered).unwrap();
        ord.close(t_fd).unwrap();
        ord.create_dir("/d0").unwrap();
        ord.rename("/d1", "/d0/c").unwrap();
        ord.create_dir_all("/d1/t/a").unwrap();
        // keep = 2 (both barriers kept), mode = 0 for all dirty files
        let mut tape = SimTape::replaying(vec![2]);
        ord.crash_from(&mut tape);
        assert_eq!(ord.stat("/d1/t/a").unwrap().kind, FileKind::File);
    }

    // 6. Ordered barriers + deferred dirs (seed=296): a deferred dir created before a kept
    //    barrier that removed it must NOT be resurrected after that barrier completes.
    {
        let mut ord = SimFs::new(SimFsFaults {
            ordered_volatile: true,
            ..SimFsFaults::clean()
        });
        ord.create_dir_all("/d1/t").unwrap();
        let d1_fd = ord.open("/d1", OpenHow::dir()).unwrap();
        ord.sync_as(d1_fd, SyncMode::Ordered).unwrap();
        ord.remove_tree("/d1/t").unwrap();
        ord.create_dir_all("/d1/t/a").unwrap();
        ord.remove_tree("/d1/t").unwrap();
        ord.sync_as(d1_fd, SyncMode::Ordered).unwrap();
        ord.close(d1_fd).unwrap();
        let mut tape = SimTape::replaying(vec![2]);
        ord.crash_from(&mut tape);
        assert!(!ord.exists("/d1/t").unwrap());
    }
}
