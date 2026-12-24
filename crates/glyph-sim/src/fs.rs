//! Two-tier crash-consistent in-memory filesystem (`SimFs`) with `fsync`/directory-fsync
//! durability barriers, volatile `SyncMode::Ordered` epochs, file/range locks, deterministic
//! mutating-edge cuts, and intra-512 B subsector write tears.
//!
//! Adapted from `anomalyco/blood` (`std/sim/fs.blood`, MIT).

use std::collections::{BTreeMap, BTreeSet};

use crate::env::{mix64, ChoiceSource, SPLITMIX_GAMMA};
use crate::error::{SimIoError, SimIoKind, SimResult};

/// Sector granularity (in bytes) used for sector-subset reordering and intra-sector tear cuts.
pub const SIMFS_SECTOR: usize = 512;

/// Safe virtual per-file byte cap applied when [`SimFsFaults::space`] is `0` (unlimited),
/// preventing host OOM aborts on huge sparse offsets or `truncate` lengths.
pub const SIMFS_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum symlink expansions allowed during path resolution before failing with [`SimIoKind::Loop`].
const MAX_SYMLINKS: usize = 40;

/// Maximum supported file offset/length (`i64::MAX`), preventing overflow on huge offsets.
const MAX_FILE_LEN: u64 = i64::MAX as u64;

/// SplitMix64 stream increment used in seeded crash replay.
const SIMFS_MIX: u64 = SPLITMIX_GAMMA;

/// Fault injection configuration for [`SimFs`].
///
/// Every numeric trigger uses `0` to mean "disabled" so ShortLex shrinking naturally settles on a
/// clean disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimFsFaults {
    /// The `eio_at`th write, sync, or truncate fails with [`SimIoKind::Io`] (`0` = never).
    pub eio_at: u64,
    /// Byte cap across live files and open unlinked inodes; exceeding fails [`SimIoKind::NoSpace`]
    /// (`0` = unlimited).
    pub space: u64,
    /// Bitmask over I/O and metadata calls failing with [`SimIoKind::Interrupted`].
    pub eintr_mask: u64,
    /// The `read_eio_at`th read fails with [`SimIoKind::Io`] (`0` = never).
    pub read_eio_at: u64,
    /// The `meta_eio_at`th metadata op fails with [`SimIoKind::Io`] (`0` = never).
    pub meta_eio_at: u64,
    /// The `short_write_at`th non-empty descriptor write applies a leading `len / 2` prefix and
    /// then fails with [`SimIoKind::Io`] (`0` = never).
    pub short_write_at: u64,
    /// When `sync` / `sync_as` fails with `Io`, revert the file's live bytes (and any volatile
    /// ordered barriers for that inode) back to its last durable `synced` bytes.
    pub drop_dirty_on_sync_eio: bool,
    /// Makes [`SyncMode::Ordered`] record a volatile write-order barrier instead of an immediate
    /// durable flush.
    pub ordered_volatile: bool,
    /// Enables intra-512 B subsector tear mode in [`SimFs::crash`] and [`SimFs::crash_from`].
    pub subsector_tear: bool,
}

impl SimFsFaults {
    /// Returns a clean fault policy with all fault knobs disabled.
    #[must_use]
    pub const fn clean() -> Self {
        Self {
            eio_at: 0,
            space: 0,
            eintr_mask: 0,
            read_eio_at: 0,
            meta_eio_at: 0,
            short_write_at: 0,
            drop_dirty_on_sync_eio: false,
            ordered_volatile: false,
            subsector_tear: false,
        }
    }

    /// Draws a fault policy from `choices`. Choice `0` disables each fault knob so ShortLex
    /// shrinking minimizes toward [`Self::clean`].
    pub fn from_choices(choices: &mut impl ChoiceSource, max_eio_op: u64, max_space: u64) -> Self {
        let eio_at = if max_eio_op == 0 {
            0
        } else {
            choices.uint_span(0, max_eio_op)
        };
        let space = if max_space == 0 {
            0
        } else {
            choices.uint_span(0, max_space)
        };
        Self {
            eio_at,
            space,
            ..Self::clean()
        }
    }
}

/// Flags controlling [`SimFs::open`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenHow {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub create_new: bool,
    pub truncate: bool,
    pub append: bool,
    pub directory: bool,
    pub nofollow: bool,
}

impl OpenHow {
    /// Open an existing file or directory for reading.
    #[must_use]
    pub const fn read_only() -> Self {
        Self {
            read: true,
            write: false,
            create: false,
            create_new: false,
            truncate: false,
            append: false,
            directory: false,
            nofollow: false,
        }
    }

    /// Open a file write-only, creating if absent and truncating if present.
    #[must_use]
    pub const fn write_create_trunc() -> Self {
        Self {
            read: false,
            write: true,
            create: true,
            create_new: false,
            truncate: true,
            append: false,
            directory: false,
            nofollow: false,
        }
    }

    /// Open a file read-write, creating if absent.
    #[must_use]
    pub const fn read_write_create() -> Self {
        Self {
            read: true,
            write: true,
            create: true,
            create_new: false,
            truncate: false,
            append: false,
            directory: false,
            nofollow: false,
        }
    }

    /// Open a file write-only in append mode, creating if absent.
    #[must_use]
    pub const fn append_create() -> Self {
        Self {
            read: false,
            write: true,
            create: true,
            create_new: false,
            truncate: false,
            append: true,
            directory: false,
            nofollow: false,
        }
    }

    /// Open an existing directory for reading and `fsync`.
    #[must_use]
    pub const fn dir() -> Self {
        Self {
            read: true,
            write: false,
            create: false,
            create_new: false,
            truncate: false,
            append: false,
            directory: true,
            nofollow: false,
        }
    }

    /// Open an existing file read-write without creating or truncating.
    #[must_use]
    pub const fn read_write() -> Self {
        Self {
            read: true,
            write: true,
            create: false,
            create_new: false,
            truncate: false,
            append: false,
            directory: false,
            nofollow: false,
        }
    }

    /// Open a new file read-write, failing [`SimIoKind::AlreadyExists`] if it already exists.
    #[must_use]
    pub const fn create_new() -> Self {
        Self {
            read: true,
            write: true,
            create: true,
            create_new: true,
            truncate: false,
            append: false,
            directory: false,
            nofollow: false,
        }
    }

    /// Return a copy of `self` with `nofollow = true` (`O_NOFOLLOW`).
    #[must_use]
    pub const fn with_nofollow(mut self) -> Self {
        self.nofollow = true;
        self
    }

    const fn mutates(self) -> bool {
        self.create || self.create_new || self.truncate
    }
}

/// Advisory whole-file lock mode for [`SimFs::flock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlockMode {
    Shared,
    Exclusive,
    Unlock,
}

/// Synchronization durability mode for [`SimFs::sync_as`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    /// Immediately flush to durable storage and drain any prior volatile ordered barriers.
    Stable,
    /// When [`SimFsFaults::ordered_volatile`] is enabled, record a volatile write-order barrier;
    /// otherwise behaves identically to [`SyncMode::Stable`].
    Ordered,
}

/// Entry kind reported by [`SimStat`] and [`DirEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
}

/// Metadata returned by [`SimFs::stat`], [`SimFs::symlink_stat`], and [`SimFs::stat_fd`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimStat {
    pub kind: FileKind,
    pub size: u64,
    pub ino: u64,
    pub nlink: u64,
    pub mtime_ns: i64,
}

/// One direct child returned by [`SimFs::list`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: FileKind,
}

/// Summary produced by [`run_cut_sweep`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutSweepResult {
    pub passed: bool,
    pub baseline_ok: bool,
    pub edges: u64,
    pub checks: u64,
    /// First failing `(edge, before, seed, message)`.
    /// `edge == 0` with `before == true` indicates a post-completion crash failure;
    /// `edge == 0` with `before == false` indicates the uncut baseline itself failed.
    pub first_failure: Option<(u64, bool, u64, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimLock {
    Free,
    Shared,
    Exclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SimRangeLock {
    slot: usize,
    id: u64,
    start: u64,
    len: u64,
    exclusive: bool,
}

#[derive(Clone, Debug)]
struct SimFd {
    path: String,
    id: u64,
    dir: bool,
    pos: u64,
    how: OpenHow,
    lock: SimLock,
}

#[derive(Clone, Debug)]
struct SimRename {
    from: String,
    id: u64,
    seq: u64,
    from_origin: bool,
    is_link: bool,
}

#[derive(Clone, Debug)]
struct SimExchange {
    id_a: u64,
    id_b: u64,
    dir_a: String,
    dir_b: String,
    seq: u64,
}

#[derive(Clone, Debug)]
struct SimOrigin {
    from: String,
    cur: String,
    id: u64,
    seq: u64,
}

#[derive(Clone, Debug)]
struct MemTree {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
    links: BTreeMap<String, String>,
}

impl MemTree {
    fn new() -> Self {
        let mut dirs = BTreeSet::new();
        dirs.insert("/".to_owned());
        Self {
            files: BTreeMap::new(),
            dirs,
            links: BTreeMap::new(),
        }
    }

    fn has_entry(&self, p: &str) -> bool {
        self.files.contains_key(p) || self.dirs.contains(p) || self.links.contains_key(p)
    }

    fn dir_empty(&self, dir: &str) -> bool {
        !self.dirs.iter().any(|k| !is_root(k) && parent_of(k) == dir)
            && !self.files.keys().any(|k| parent_of(k) == dir)
            && !self.links.keys().any(|k| parent_of(k) == dir)
    }
}

#[derive(Clone, Debug)]
struct DeferredDir {
    path: String,
    id: u64,
    required_targets: Vec<(String, u64)>,
}

#[derive(Clone, Debug)]
struct SimBarrier {
    live: MemTree,
    ino: BTreeMap<String, u64>,
    pending: Vec<SimRename>,
    pending_exchanges: Vec<SimExchange>,
    same_parent_origins: Vec<SimOrigin>,
    next_seq: u64,
    next_id: u64,
    dir: String,
    id: u64,
    bytes: Vec<u8>,
    mtime_by_id: BTreeMap<u64, i64>,
    dir_mtime: Option<i64>,
    mtime: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimMtimeMode {
    Sync,
    Skip,
}

/// Two-tier crash-consistent in-memory virtual filesystem.
///
/// Every file has a `live` state (what reads see) and a `disk` state (what survives power loss):
/// - File writes stay dirty in `live` until `sync` / `sync_as(SyncMode::Stable)`.
/// - Directory mutations (`open(create)`, `remove_*`, `rename`, `exchange`, `hard_link`,
///   `symlink`) stay in `live` until the parent directory is synced (or a crash lands it).
/// - Directories created by `create_dir` / `create_dir_all` land immediately (journaling order).
/// - Cross-directory `rename` and `exchange` land both halves atomically on sync or crash.
/// - `write_atomic` lands bytes and directory entry durably immediately under a fresh inode.
#[derive(Clone, Debug)]
pub struct SimFs {
    live: MemTree,
    disk: MemTree,
    ino: BTreeMap<String, u64>,
    disk_ino: BTreeMap<String, u64>,
    disk_link_ino: BTreeMap<String, u64>,
    disk_dir_ino: BTreeMap<String, u64>,
    synced: BTreeMap<u64, Vec<u8>>,
    files_by_id: BTreeMap<u64, Vec<u8>>,
    mtime_by_id: BTreeMap<u64, i64>,
    disk_mtime: BTreeMap<u64, i64>,
    clock_ns: i64,
    pending: Vec<SimRename>,
    pending_exchanges: Vec<SimExchange>,
    same_parent_origins: Vec<SimOrigin>,
    next_seq: u64,
    fds: Vec<Option<SimFd>>,
    free_fds: Vec<usize>,
    diverged_inodes: BTreeSet<u64>,
    has_unlinked_open: bool,
    ranges: Vec<SimRangeLock>,
    next_id: u64,
    ops: u64,
    faults: SimFsFaults,
    read_ops: u64,
    meta_ops: u64,
    eintr_ops: u64,
    write_ops: u64,
    ordered_epoch: u64,
    barriers: Vec<SimBarrier>,
    deferred_dirs: Vec<DeferredDir>,
    edges: u64,
    cut_at: u64,
    cut_before: bool,
    cut_hit: bool,
}

impl Default for SimFs {
    fn default() -> Self {
        Self::clean()
    }
}

impl SimFs {
    /// Create an empty virtual filesystem (`"/"` present in both tiers) with `faults`.
    #[must_use]
    pub fn new(faults: SimFsFaults) -> Self {
        let mut ino = BTreeMap::new();
        ino.insert("/".to_owned(), 1);
        let mut disk_dir_ino = BTreeMap::new();
        disk_dir_ino.insert("/".to_owned(), 1);
        Self {
            live: MemTree::new(),
            disk: MemTree::new(),
            ino,
            disk_ino: BTreeMap::new(),
            disk_link_ino: BTreeMap::new(),
            disk_dir_ino,
            synced: BTreeMap::new(),
            files_by_id: BTreeMap::new(),
            mtime_by_id: BTreeMap::new(),
            disk_mtime: BTreeMap::new(),
            clock_ns: 0,
            pending: Vec::new(),
            pending_exchanges: Vec::new(),
            same_parent_origins: Vec::new(),
            next_seq: 1,
            fds: Vec::new(),
            free_fds: Vec::new(),
            diverged_inodes: BTreeSet::new(),
            has_unlinked_open: false,
            ranges: Vec::new(),
            next_id: 1,
            ops: 0,
            faults,
            read_ops: 0,
            meta_ops: 0,
            eintr_ops: 0,
            write_ops: 0,
            ordered_epoch: 0,
            barriers: Vec::new(),
            deferred_dirs: Vec::new(),
            edges: 0,
            cut_at: 0,
            cut_before: false,
            cut_hit: false,
        }
    }

    /// Create an empty virtual filesystem with all fault knobs disabled.
    #[must_use]
    pub fn clean() -> Self {
        Self::new(SimFsFaults::clean())
    }

    /// Active fault injection policy.
    #[must_use]
    pub const fn faults(&self) -> SimFsFaults {
        self.faults
    }

    /// Monotonic count of volatile [`SyncMode::Ordered`] barriers recorded so far.
    #[must_use]
    pub const fn ordered_epoch(&self) -> u64 {
        self.ordered_epoch
    }

    /// Replace the fault policy. Changing `eintr_mask` resets the `eintr_ops` counter; other
    /// operation counters continue monotonically.
    pub fn set_faults(&mut self, faults: SimFsFaults) {
        if faults.eintr_mask != self.faults.eintr_mask {
            self.eintr_ops = 0;
        }
        self.faults = faults;
    }

    /// Set the virtual filesystem timestamp clock in nanoseconds. When non-zero, newly created or
    /// modified entries record this timestamp as their `mtime_ns`.
    pub fn set_clock_ns(&mut self, ns: i64) {
        self.clock_ns = ns;
    }

    /// Reset all filesystem state, open descriptors, locks, counters, barriers, and cut state
    /// while preserving the configured [`SimFsFaults`] policy.
    pub fn reset(&mut self) {
        let faults = self.faults;
        *self = Self::new(faults);
    }

    /// Read all bytes of the regular file reached by `path` (following symlinks).
    pub fn read(&mut self, path: &str) -> SimResult<Vec<u8>> {
        check_path_non_empty(path)?;
        self.check_eintr(path)?;
        self.check_read_fault(path)?;
        let resolved = mem_tree_resolve(&self.live, path)?;
        if self.live.dirs.contains(&resolved) {
            return Err(SimIoError::new(SimIoKind::IsADirectory, path));
        }
        self.live
            .files
            .get(&resolved)
            .cloned()
            .ok_or_else(|| SimIoError::new(SimIoKind::NotFound, path))
    }

    /// Atomically replace `path` with `bytes`, durable immediately (fresh inode; existing open FDs
    /// and hard links stay on the replaced inode).
    pub fn write_atomic(&mut self, path: &str, bytes: &[u8]) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            let wp = mem_tree_walk_nofollow(&fs.live, path, true)?;
            if fs.live.dirs.contains(&wp) {
                return Err(SimIoError::new(SimIoKind::IsADirectory, path));
            }
            if has_trailing_slash(path) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, path));
            }
            require_parent(&fs.live, path, &wp)?;
            fs.check_eintr(path)?;
            fs.edge()?;
            let held = fs.kept_bytes(&wp);
            fs.check_write_fault(path, held, bytes.len() as u64)?;
            fs.drain_barriers();
            fs.live.links.remove(&wp);
            fs.live.files.insert(wp.clone(), bytes.to_vec());
            let old_id = fs.ino.remove(&wp);
            let id = fs.bind(&wp);
            fs.drop_origin_at(&wp);
            fs.synced.insert(id, bytes.to_vec());
            fs.files_by_id.insert(id, bytes.to_vec());
            if fs.clock_ns != 0 {
                store_mtime(&mut fs.mtime_by_id, id, fs.clock_ns);
                store_mtime(&mut fs.disk_mtime, id, fs.clock_ns);
            }
            let parent = parent_of(&wp).to_owned();
            fs.sync_dir_with(&parent, old_id, SimMtimeMode::Sync);
            fs.prune();
            fs.edge_done()?;
            Ok(())
        })
    }

    /// List direct children of directory `path` (following symlinks), sorted deterministically by
    /// entry name.
    pub fn list(&mut self, path: &str) -> SimResult<Vec<DirEntry>> {
        check_path_non_empty(path)?;
        self.check_eintr(path)?;
        self.check_meta_fault(path)?;
        let resolved = mem_tree_resolve(&self.live, path)?;
        if self.live.files.contains_key(&resolved) {
            return Err(SimIoError::new(SimIoKind::NotADirectory, path));
        }
        if !self.live.dirs.contains(&resolved) {
            return Err(SimIoError::new(SimIoKind::NotFound, path));
        }
        let mut out = Vec::new();
        for k in &self.live.dirs {
            if !is_root(k) && parent_of(k) == resolved {
                if let Some(name) = file_name_of(k) {
                    out.push(DirEntry {
                        name: name.to_owned(),
                        kind: FileKind::Dir,
                    });
                }
            }
        }
        for k in self.live.files.keys() {
            if parent_of(k) == resolved {
                if let Some(name) = file_name_of(k) {
                    out.push(DirEntry {
                        name: name.to_owned(),
                        kind: FileKind::File,
                    });
                }
            }
        }
        for k in self.live.links.keys() {
            if parent_of(k) == resolved {
                if let Some(name) = file_name_of(k) {
                    out.push(DirEntry {
                        name: name.to_owned(),
                        kind: FileKind::Symlink,
                    });
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Metadata of `path`, following symlinks (like POSIX `stat(2)`).
    pub fn stat(&mut self, path: &str) -> SimResult<SimStat> {
        check_path_non_empty(path)?;
        self.check_eintr(path)?;
        self.check_meta_fault(path)?;
        let resolved = mem_tree_resolve(&self.live, path)?;
        self.stat_key(&resolved, path)
    }

    /// Metadata of `path` without following the final symlink (like POSIX `lstat(2)`).
    /// A trailing slash forces symlink resolution and requires a directory target.
    pub fn symlink_stat(&mut self, path: &str) -> SimResult<SimStat> {
        check_path_non_empty(path)?;
        self.check_eintr(path)?;
        self.check_meta_fault(path)?;
        if has_trailing_slash(path) {
            let resolved = mem_tree_resolve(&self.live, path)?;
            if self.live.files.contains_key(&resolved) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, path));
            }
            if self.live.dirs.contains(&resolved) {
                return self.stat_key(&resolved, path);
            }
            return Err(SimIoError::new(SimIoKind::NotFound, path));
        }
        let key = mem_tree_walk_nofollow(&self.live, path, true)?;
        self.stat_key(&key, path)
    }

    /// Whether an entry exists at `path` (lstat semantics for bare symlinks; trailing slash
    /// follows symlinks and requires a directory). Empty path returns `Ok(false)`.
    pub fn exists(&self, path: &str) -> SimResult<bool> {
        if path.is_empty() {
            return Ok(false);
        }
        check_no_nul(path)?;
        if has_trailing_slash(path) {
            match mem_tree_resolve(&self.live, path) {
                Ok(r) => Ok(self.live.dirs.contains(&r)),
                Err(e) if matches!(e.kind, SimIoKind::NotFound | SimIoKind::NotADirectory) => {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        } else {
            match mem_tree_walk_nofollow(&self.live, path, false) {
                Ok(p) => Ok(self.live.has_entry(&p)),
                Err(e) if matches!(e.kind, SimIoKind::NotFound | SimIoKind::NotADirectory) => {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        }
    }

    /// Create a single directory at `path`; directories land durably when created.
    pub fn create_dir(&mut self, path: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            check_path_non_empty(path)?;
            fs.check_eintr(path)?;
            fs.edge()?;
            fs.check_meta_fault(path)?;
            let p = mem_tree_walk_nofollow(&fs.live, path, false)?;
            if fs.live.has_entry(&p) {
                return Err(SimIoError::new(SimIoKind::AlreadyExists, path));
            }
            require_parent(&fs.live, path, &p)?;
            fs.live.dirs.insert(p.clone());
            let id = fs.bind(&p);
            if fs.clock_ns != 0 {
                store_mtime(&mut fs.mtime_by_id, id, fs.clock_ns);
            }
            fs.dirs_land();
            fs.record_deferred_dir(&p, id);
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Create directory `path` and any missing parents; directories land durably when created.
    pub fn create_dir_all(&mut self, path: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            check_path_non_empty(path)?;
            fs.check_eintr(path)?;
            fs.edge()?;
            fs.check_meta_fault(path)?;
            let created = mem_tree_make_dir_all(&mut fs.live, path)?;
            let mut created_ids = Vec::with_capacity(created.len());
            for dir in created {
                let id = fs.bind(&dir);
                if fs.clock_ns != 0 {
                    store_mtime(&mut fs.mtime_by_id, id, fs.clock_ns);
                }
                created_ids.push((dir, id));
            }
            fs.dirs_land();
            for (dir, id) in created_ids {
                fs.record_deferred_dir(&dir, id);
            }
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Unlink a regular file or symlink at `path` (does not remove directories).
    pub fn remove_file(&mut self, path: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            check_path_non_empty(path)?;
            fs.check_eintr(path)?;
            fs.edge()?;
            fs.check_meta_fault(path)?;
            let p = mem_tree_walk_nofollow(&fs.live, path, true)?;
            if fs.live.dirs.contains(&p) {
                return Err(SimIoError::new(SimIoKind::IsADirectory, path));
            }
            if has_trailing_slash(path) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, path));
            }
            if fs.live.files.remove(&p).is_none() && fs.live.links.remove(&p).is_none() {
                return Err(SimIoError::new(SimIoKind::NotFound, path));
            }
            fs.prune();
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Remove an empty directory at `path`.
    pub fn remove_dir(&mut self, path: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            check_path_non_empty(path)?;
            fs.check_eintr(path)?;
            fs.edge()?;
            fs.check_meta_fault(path)?;
            let p = mem_tree_walk_nofollow(&fs.live, path, true)?;
            if is_root(&p) {
                return Err(SimIoError::new(SimIoKind::InvalidInput, path));
            }
            if fs.live.files.contains_key(&p) || fs.live.links.contains_key(&p) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, path));
            }
            if !fs.live.dirs.contains(&p) {
                return Err(SimIoError::new(SimIoKind::NotFound, path));
            }
            if !fs.live.dir_empty(&p) {
                return Err(SimIoError::new(SimIoKind::DirectoryNotEmpty, path));
            }
            fs.live.dirs.remove(&p);
            fs.prune();
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Recursively remove a file, symlink, or directory tree at `path`. Removing a missing path
    /// succeeds as a no-op (matching `fs.blood`).
    pub fn remove_tree(&mut self, path: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            check_path_non_empty(path)?;
            fs.check_eintr(path)?;
            fs.edge()?;
            fs.check_meta_fault(path)?;
            let p = match mem_tree_walk_nofollow(&fs.live, path, true) {
                Ok(p) => p,
                Err(e) if e.kind == SimIoKind::NotFound => {
                    fs.edge_done()?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            if is_root(&p) {
                return Err(SimIoError::new(SimIoKind::IsADirectory, path));
            }
            if fs.live.files.remove(&p).is_some() || fs.live.links.remove(&p).is_some() {
                // Removed leaf entry.
            } else if fs.live.dirs.contains(&p) {
                fs.live.files.retain(|k, _| !mem_tree_under(k, &p));
                fs.live.links.retain(|k, _| !mem_tree_under(k, &p));
                fs.live.dirs.retain(|k| k != &p && !mem_tree_under(k, &p));
            }
            fs.prune();
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Atomically rename `from` to `to` (file, symlink, or directory tree).
    pub fn rename(&mut self, from: &str, to: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            let f = mem_tree_walk_nofollow(&fs.live, from, true)?;
            let t = mem_tree_walk_nofollow(&fs.live, to, true)?;
            fs.check_eintr(from)?;
            fs.edge()?;
            fs.check_meta_fault(from)?;
            if fs.live.dirs.contains(&f) {
                fs.rename_dir(&f, &t, from, to)?;
                if f != t {
                    fs.prune();
                }
            } else {
                let was_file = fs.live.files.contains_key(&f);
                let was_link = fs.live.links.contains_key(&f);
                let fid = fs.ino.get(&f).copied().unwrap_or(0);
                let tid = fs.ino.get(&t).copied().unwrap_or(0);
                let same_ino = f != t
                    && fid != 0
                    && tid == fid
                    && ((was_file && fs.live.files.contains_key(&t))
                        || (was_link && fs.live.links.contains_key(&t)));
                if !same_ino {
                    let src_id = if f != t && (was_file || was_link) {
                        fs.bind(&f)
                    } else {
                        0
                    };
                    mem_tree_rename_leaf(&mut fs.live, &f, &t, from, to)?;
                    if f != t {
                        if was_file {
                            fs.live.links.remove(&t);
                        } else if was_link {
                            fs.live.files.remove(&t);
                        }
                        fs.ino.remove(&f);
                        if src_id != 0 {
                            fs.ino.insert(t.clone(), src_id);
                            if parent_of(&f) != parent_of(&t) {
                                fs.drop_origin_at(&t);
                                fs.flush_same_parent_origin(&f, src_id, was_link);
                                let seq = fs.next_seq();
                                fs.pending.push(SimRename {
                                    from: f.clone(),
                                    id: src_id,
                                    seq,
                                    from_origin: false,
                                    is_link: false,
                                });
                            } else {
                                if !fs.same_parent_origins.is_empty() {
                                    let origins = std::mem::take(&mut fs.same_parent_origins);
                                    for mut o in origins {
                                        if o.cur == t {
                                            continue;
                                        }
                                        if o.cur == f && o.id == src_id {
                                            if t != o.from {
                                                o.cur = t.clone();
                                                fs.same_parent_origins.push(o);
                                            }
                                        } else {
                                            fs.same_parent_origins.push(o);
                                        }
                                    }
                                }
                                if fs.path_may_be_durable_id(&f, src_id, was_link) {
                                    let seq = fs.next_seq();
                                    fs.same_parent_origins.push(SimOrigin {
                                        from: f.clone(),
                                        cur: t.clone(),
                                        id: src_id,
                                        seq,
                                    });
                                }
                            }
                        }
                        fs.prune();
                    }
                }
            }
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Atomically exchange two existing entries `a` and `b` (`RENAME_EXCHANGE`), supporting files,
    /// symlinks, and directory trees (including mixed kinds) without following trailing symlinks.
    pub fn exchange(&mut self, a: &str, b: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            let (f, t) = mem_tree_exchange_paths(&fs.live, a, b)?;
            fs.check_eintr(a)?;
            fs.edge()?;
            fs.check_meta_fault(a)?;
            if f != t {
                let f_is_dir = fs.live.dirs.contains(&f);
                let t_is_dir = fs.live.dirs.contains(&t);
                let f_is_file = fs.live.files.contains_key(&f);
                let t_is_file = fs.live.files.contains_key(&t);
                let f_is_link = fs.live.links.contains_key(&f);
                let t_is_link = fs.live.links.contains_key(&t);
                let fid0 = fs.ino.get(&f).copied().unwrap_or(0);
                let tid0 = fs.ino.get(&t).copied().unwrap_or(0);
                let same_ino = fid0 != 0
                    && tid0 == fid0
                    && ((f_is_file && t_is_file) || (f_is_link && t_is_link));
                if !same_ino {
                    let id_f = fs.bind(&f);
                    let id_t = fs.bind(&t);
                    mem_tree_swap_checked(&mut fs.live, &f, &t, f_is_dir, t_is_dir);
                    mem_tree_exchange_ino(&mut fs.ino, &f, &t, f_is_dir, t_is_dir);
                    fs.flush_same_parent_origin(&f, id_f, f_is_link);
                    fs.flush_same_parent_origin(&t, id_t, t_is_link);
                    if f_is_dir || t_is_dir {
                        for o in &mut fs.same_parent_origins {
                            if f_is_dir && simfs_under(&o.cur, &f) {
                                o.cur = mem_tree_moved(&o.cur, &f, &t);
                            } else if t_is_dir && simfs_under(&o.cur, &t) {
                                o.cur = mem_tree_moved(&o.cur, &t, &f);
                            }
                        }
                    }
                    let seq_f = fs.next_seq();
                    let seq_t = fs.next_seq();
                    let seq_ex = fs.next_seq();
                    fs.pending.push(SimRename {
                        from: f.clone(),
                        id: id_f,
                        seq: seq_f,
                        from_origin: false,
                        is_link: false,
                    });
                    fs.pending.push(SimRename {
                        from: t.clone(),
                        id: id_t,
                        seq: seq_t,
                        from_origin: false,
                        is_link: false,
                    });
                    fs.pending_exchanges.push(SimExchange {
                        id_a: id_f,
                        id_b: id_t,
                        dir_a: parent_of(&f).to_owned(),
                        dir_b: parent_of(&t).to_owned(),
                        seq: seq_ex,
                    });
                }
            }
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Create a hard link `to` sharing the same inode as `from` (regular files and symlinks;
    /// directories fail with [`SimIoKind::PermissionDenied`]).
    pub fn hard_link(&mut self, from: &str, to: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            check_path_non_empty(from)?;
            check_path_non_empty(to)?;
            let f = mem_tree_walk_nofollow(&fs.live, from, true)?;
            if fs.live.dirs.contains(&f) {
                return Err(SimIoError::new(SimIoKind::PermissionDenied, from));
            }
            let was_file = fs.live.files.contains_key(&f);
            let was_link = fs.live.links.contains_key(&f);
            if !was_file && !was_link {
                return Err(SimIoError::new(SimIoKind::NotFound, from));
            }
            if has_trailing_slash(to) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, to));
            }
            let t = mem_tree_walk_nofollow(&fs.live, to, true)?;
            if fs.live.has_entry(&t) {
                return Err(SimIoError::new(SimIoKind::AlreadyExists, to));
            }
            require_parent(&fs.live, to, &t)?;
            fs.check_eintr(from)?;
            fs.edge()?;
            fs.check_meta_fault(from)?;
            let src_id = fs.bind(&f);
            if was_file {
                let bytes = fs.live.files.get(&f).cloned().unwrap_or_default();
                fs.live.files.insert(t.clone(), bytes.clone());
                fs.files_by_id.entry(src_id).or_insert(bytes);
            } else {
                let target = fs.live.links.get(&f).cloned().unwrap_or_default();
                fs.live.links.insert(t.clone(), target);
            }
            fs.ino.insert(t, src_id);
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Create a symbolic link at `link` pointing to `target`.
    pub fn symlink(&mut self, target: &str, link: &str) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            let p = mem_tree_symlink_path(&fs.live, link, target)?;
            fs.check_eintr(link)?;
            fs.edge()?;
            fs.check_meta_fault(link)?;
            fs.live.links.insert(p.clone(), target.to_owned());
            let id = fs.bind(&p);
            if fs.clock_ns != 0 {
                store_mtime(&mut fs.mtime_by_id, id, fs.clock_ns);
            }
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Read the raw target stored in symbolic link `path`.
    pub fn read_link(&self, path: &str) -> SimResult<String> {
        check_path_non_empty(path)?;
        let p = mem_tree_walk_nofollow(&self.live, path, true)?;
        if let Some(target) = self.live.links.get(&p) {
            Ok(target.clone())
        } else if self.live.dirs.contains(&p) || self.live.files.contains_key(&p) {
            Err(SimIoError::new(SimIoKind::InvalidInput, path))
        } else {
            Err(SimIoError::new(SimIoKind::NotFound, path))
        }
    }

    /// Resolve `.`, `..`, and symbolic links along `path`, rejecting cycles with
    /// [`SimIoKind::Loop`] after 40 symlink hops.
    pub fn resolve(&self, path: &str) -> SimResult<String> {
        mem_tree_resolve(&self.live, path)
    }

    /// Update the modification timestamp (`mtime_ns`) of `path` (following final symlink when
    /// `follow == true` or when `path` ends with `/`). Unsynced until the file, directory, or
    /// symlink's parent directory is synced.
    pub fn set_mtime_ns(&mut self, path: &str, mtime_ns: i64, follow: bool) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            let key = if follow || has_trailing_slash(path) {
                let resolved = mem_tree_resolve(&fs.live, path)?;
                if fs.live.dirs.contains(&resolved) || fs.live.files.contains_key(&resolved) {
                    resolved
                } else {
                    return Err(SimIoError::new(SimIoKind::NotFound, path));
                }
            } else {
                let p = mem_tree_walk_nofollow(&fs.live, path, true)?;
                if !fs.live.has_entry(&p) {
                    return Err(SimIoError::new(SimIoKind::NotFound, path));
                }
                p
            };
            fs.check_eintr(path)?;
            fs.edge()?;
            fs.check_meta_fault(path)?;
            let id = fs.bind(&key);
            store_mtime(&mut fs.mtime_by_id, id, mtime_ns);
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Open `path` according to `how`, returning a raw virtual descriptor (`>= 3`).
    pub fn open(&mut self, path: &str, how: OpenHow) -> SimResult<i32> {
        self.with_edge_guard(|fs, _mutated| {
            check_path_non_empty(path)?;
            if !how.read && !how.write && !how.directory {
                return Err(SimIoError::new(SimIoKind::InvalidInput, path));
            }
            if how.truncate && !how.write {
                return Err(SimIoError::new(SimIoKind::InvalidInput, path));
            }
            fs.check_eintr(path)?;
            let mutates = how.mutates();
            if mutates {
                fs.edge()?;
            }
            fs.check_meta_fault(path)?;

            let raw_p = mem_tree_walk_nofollow(&fs.live, path, false)?;
            let trailing = has_trailing_slash(path);
            let p = if fs.live.links.contains_key(&raw_p) {
                if how.create_new {
                    return Err(SimIoError::new(SimIoKind::AlreadyExists, path));
                }
                if how.nofollow {
                    return Err(SimIoError::new(SimIoKind::Loop, path));
                }
                let resolved = mem_tree_resolve(&fs.live, path)?;
                check_no_nul(&resolved)?;
                mem_tree_walk_nofollow(&fs.live, &resolved, true)?
            } else {
                if fs.live.files.contains_key(&raw_p) && trailing {
                    return Err(SimIoError::new(SimIoKind::NotADirectory, path));
                }
                raw_p
            };

            let existed = fs.live.files.contains_key(&p);
            let is_dir = fs.live.dirs.contains(&p);
            let wants_create = how.create || how.create_new;

            if (existed || is_dir) && how.create_new {
                return Err(SimIoError::new(SimIoKind::AlreadyExists, path));
            }
            if is_dir {
                if how.write || how.truncate || how.append || how.create_new {
                    return Err(SimIoError::new(SimIoKind::IsADirectory, path));
                }
            } else {
                if how.directory {
                    return Err(SimIoError::new(
                        if existed {
                            SimIoKind::NotADirectory
                        } else {
                            SimIoKind::NotFound
                        },
                        path,
                    ));
                }
                if !existed && !wants_create {
                    return Err(SimIoError::new(SimIoKind::NotFound, path));
                }
                if trailing {
                    return Err(SimIoError::new(SimIoKind::NotADirectory, path));
                }
                if !existed {
                    require_parent(&fs.live, path, &p)?;
                    fs.live.files.insert(p.clone(), Vec::new());
                }
            }

            let id = fs.bind(&p);
            if !is_dir {
                if !existed || how.truncate {
                    fs.store_inode(id, Vec::new());
                    if fs.clock_ns != 0 {
                        store_mtime(&mut fs.mtime_by_id, id, fs.clock_ns);
                    }
                } else if !fs.files_by_id.contains_key(&id) {
                    let bytes = fs.live.files.get(&p).cloned().unwrap_or_default();
                    fs.files_by_id.insert(id, bytes);
                }
            }

            let fd_entry = SimFd {
                path: p,
                id,
                dir: is_dir,
                pos: 0,
                how,
                lock: SimLock::Free,
            };
            let raw = fs.alloc_fd(fd_entry);
            if mutates {
                fs.edge_done()?;
            }
            Ok(raw)
        })
    }

    /// Read up to `max_bytes` from `fd` at its current cursor, advancing the cursor.
    pub fn read_some(&mut self, fd: i32, max_bytes: usize) -> SimResult<Vec<u8>> {
        let (slot, d) = self.get_reader(fd)?;
        self.check_eintr(&d.path)?;
        self.check_read_fault(&d.path)?;
        if max_bytes == 0 {
            return Ok(Vec::new());
        }
        let got = self.slice_inode(d.id, d.pos, max_bytes)?;
        if let Some(entry) = self.fds.get_mut(slot).and_then(Option::as_mut) {
            entry.pos = entry.pos.saturating_add(got.len() as u64);
        }
        Ok(got)
    }

    /// Read up to `max_bytes` from `fd` starting at `offset` without moving the cursor.
    pub fn read_at(&mut self, fd: i32, offset: u64, max_bytes: usize) -> SimResult<Vec<u8>> {
        let (_slot, d) = self.get_reader(fd)?;
        if offset > MAX_FILE_LEN {
            return Err(SimIoError::new(SimIoKind::InvalidInput, &d.path));
        }
        self.check_eintr(&d.path)?;
        self.check_read_fault(&d.path)?;
        self.slice_inode(d.id, offset, max_bytes)
    }

    /// Write `bytes` to `fd` at its current cursor (or EOF when opened with `append`), advancing
    /// the cursor and returning bytes written.
    pub fn write_fd(&mut self, fd: i32, bytes: &[u8]) -> SimResult<usize> {
        self.with_edge_guard(|fs, mutated| {
            let (slot, d) = fs.get_writer(fd)?;
            let cur_len = fs.inode_len(d.id)?;
            let at = if d.how.append { cur_len } else { d.pos };
            let len = bytes.len() as u64;
            if at > MAX_FILE_LEN || len > MAX_FILE_LEN - at || usize::try_from(at).is_err() {
                return Err(SimIoError::new(SimIoKind::InvalidInput, &d.path));
            }
            fs.check_eintr(&d.path)?;
            fs.edge()?;
            if bytes.is_empty() {
                fs.check_write_fault(&d.path, cur_len, cur_len)?;
                fs.edge_done()?;
                return Ok(0);
            }
            let new_len = (at + len).max(cur_len);
            fs.check_write_fault(&d.path, cur_len, new_len)?;
            let short = fs.apply_write(d.id, at, bytes, cur_len, mutated);
            let written = if short { bytes.len() / 2 } else { bytes.len() };
            if let Some(entry) = fs.fds.get_mut(slot).and_then(Option::as_mut) {
                entry.pos = at + written as u64;
            }
            if *mutated && fs.clock_ns != 0 {
                store_mtime(&mut fs.mtime_by_id, d.id, fs.clock_ns);
            }
            if short {
                if *mutated {
                    fs.edge_done()?;
                }
                return Err(SimIoError::new(SimIoKind::Io, &d.path));
            }
            fs.edge_done()?;
            Ok(bytes.len())
        })
    }

    /// Write `bytes` to `fd` at `offset` without moving the cursor, zero-filling any sparse gap.
    pub fn write_at(&mut self, fd: i32, offset: u64, bytes: &[u8]) -> SimResult<usize> {
        self.with_edge_guard(|fs, mutated| {
            let (_slot, d) = fs.get_fd(fd)?;
            if d.dir {
                return Err(SimIoError::new(SimIoKind::IsADirectory, &d.path));
            }
            if !d.how.write {
                return Err(SimIoError::new(SimIoKind::BadFd, &d.path));
            }
            if d.how.append {
                return Err(SimIoError::new(SimIoKind::InvalidInput, &d.path));
            }
            let len = bytes.len() as u64;
            if offset > MAX_FILE_LEN
                || len > MAX_FILE_LEN - offset
                || usize::try_from(offset).is_err()
            {
                return Err(SimIoError::new(SimIoKind::InvalidInput, &d.path));
            }
            let cur_len = fs.inode_len(d.id)?;
            fs.check_eintr(&d.path)?;
            fs.edge()?;
            if bytes.is_empty() {
                fs.check_write_fault(&d.path, cur_len, cur_len)?;
                fs.edge_done()?;
                return Ok(0);
            }
            let new_len = (offset + len).max(cur_len);
            fs.check_write_fault(&d.path, cur_len, new_len)?;
            let short = fs.apply_write(d.id, offset, bytes, cur_len, mutated);
            if *mutated && fs.clock_ns != 0 {
                store_mtime(&mut fs.mtime_by_id, d.id, fs.clock_ns);
            }
            if short {
                if *mutated {
                    fs.edge_done()?;
                }
                return Err(SimIoError::new(SimIoKind::Io, &d.path));
            }
            fs.edge_done()?;
            Ok(bytes.len())
        })
    }

    /// Resize the file backing `fd` to `len` bytes (zero-extending when growing).
    pub fn truncate(&mut self, fd: i32, len: u64) -> SimResult<()> {
        self.with_edge_guard(|fs, _mutated| {
            let (_slot, d) = fs.get_writer(fd)?;
            let cur_len = fs.inode_len(d.id)?;
            fs.check_eintr(&d.path)?;
            fs.edge()?;
            fs.check_write_fault(&d.path, cur_len, len)?;
            if len > MAX_FILE_LEN {
                return Err(SimIoError::new(SimIoKind::InvalidInput, &d.path));
            }
            let new_len = usize::try_from(len)
                .map_err(|_| SimIoError::new(SimIoKind::InvalidInput, &d.path))?;
            fs.truncate_inode(d.id, new_len);
            if fs.clock_ns != 0 {
                store_mtime(&mut fs.mtime_by_id, d.id, fs.clock_ns);
            }
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Flush `fd` durably ([`SyncMode::Stable`]).
    pub fn sync(&mut self, fd: i32) -> SimResult<()> {
        self.sync_as(fd, SyncMode::Stable)
    }

    /// Flush `fd` according to `mode`.
    ///
    /// - [`SyncMode::Stable`]: drains any prior volatile ordered barriers and flushes the file's
    ///   bytes (or directory's names) to the durable `disk` tier.
    /// - [`SyncMode::Ordered`]: when [`SimFsFaults::ordered_volatile`] is enabled, records a
    ///   monotonic write-order barrier without updating durable storage; otherwise flushes like
    ///   [`SyncMode::Stable`].
    pub fn sync_as(&mut self, fd: i32, mode: SyncMode) -> SimResult<()> {
        self.with_edge_guard(|fs, mutated| {
            let (_slot, d) = fs.get_fd(fd)?;
            let held = if !d.dir && fs.key_of_ino(d.id).is_some() {
                fs.inode_len(d.id)?
            } else {
                0
            };
            fs.check_eintr(&d.path)?;
            fs.edge()?;
            if fs.faults.drop_dirty_on_sync_eio && !d.dir {
                if let Err(err) = fs.check_write_fault(&d.path, held, 0) {
                    let kept = fs.synced.get(&d.id).cloned().unwrap_or_default();
                    let files_changed = fs
                        .files_by_id
                        .get(&d.id)
                        .is_none_or(|cur| cur.as_slice() != kept.as_slice());
                    let live_changed = files_changed
                        || (fs.diverged_inodes.contains(&d.id)
                            && aliases_differ(&fs.live.files, &fs.ino, d.id, &kept));
                    fs.store_inode(d.id, kept.clone());
                    let barriers_changed = fs.drop_ordered_for(d.id, &kept);
                    if live_changed || barriers_changed {
                        *mutated = true;
                        fs.edge_done()?;
                    }
                    return Err(err);
                }
            } else {
                fs.check_write_fault(&d.path, held, 0)?;
            }

            if fs.faults.ordered_volatile && mode == SyncMode::Ordered {
                fs.ordered_epoch += 1;
                let dir_live = if d.dir { fs.key_of_ino(d.id) } else { None };
                let dir = match &dir_live {
                    Some(cur) => cur.clone(),
                    None if d.dir => d.path.clone(),
                    None => String::new(),
                };
                let bytes = if d.dir {
                    Vec::new()
                } else {
                    fs.inode_bytes(d.id)?
                };
                if !d.dir && fs.diverged_inodes.contains(&d.id) {
                    store_aliases(&mut fs.live.files, &fs.ino, d.id, &bytes);
                    fs.diverged_inodes.remove(&d.id);
                }
                let unbound_links: Vec<String> = fs
                    .live
                    .links
                    .keys()
                    .filter(|k| !fs.ino.contains_key(*k))
                    .cloned()
                    .collect();
                for k in unbound_links {
                    let _ = fs.bind(&k);
                }
                let unbound_dirs: Vec<String> = fs
                    .live
                    .dirs
                    .iter()
                    .filter(|k| !fs.ino.contains_key(*k))
                    .cloned()
                    .collect();
                for k in unbound_dirs {
                    let _ = fs.bind(&k);
                }
                let b_mtime_by_id = if d.dir && !fs.mtime_by_id.is_empty() {
                    fs.mtime_by_id.clone()
                } else {
                    BTreeMap::new()
                };
                let b_dir_mtime = if dir_live.is_some() {
                    Some(fs.mtime_by_id.get(&d.id).copied().unwrap_or(0))
                } else {
                    None
                };
                let b_mtime = if !d.dir {
                    fs.mtime_by_id.get(&d.id).copied()
                } else {
                    None
                };
                fs.barriers.push(SimBarrier {
                    live: fs.live.clone(),
                    ino: fs.ino.clone(),
                    pending: fs.pending.clone(),
                    pending_exchanges: fs.pending_exchanges.clone(),
                    same_parent_origins: fs.same_parent_origins.clone(),
                    next_seq: fs.next_seq,
                    next_id: fs.next_id,
                    dir,
                    id: if d.dir { 0 } else { d.id },
                    bytes,
                    mtime_by_id: b_mtime_by_id,
                    dir_mtime: b_dir_mtime,
                    mtime: b_mtime,
                });
            } else {
                fs.drain_barriers();
                if d.dir {
                    match fs.key_of_ino(d.id) {
                        Some(cur) => {
                            fs.sync_dir(&cur);
                            if fs.disk.dirs.contains(&cur) {
                                fs.land_dir_id(&cur, d.id);
                                fs.sync_mtime(d.id);
                            }
                        }
                        None => fs.sync_dir(&d.path),
                    }
                    fs.prune();
                } else {
                    let now = fs.inode_bytes(d.id)?;
                    if fs.diverged_inodes.contains(&d.id) {
                        store_aliases(&mut fs.live.files, &fs.ino, d.id, &now);
                        fs.diverged_inodes.remove(&d.id);
                    }
                    store_aliases(&mut fs.disk.files, &fs.disk_ino, d.id, &now);
                    fs.synced.insert(d.id, now);
                    fs.sync_mtime(d.id);
                }
            }
            fs.edge_done()?;
            Ok(())
        })
    }

    /// Apply a non-blocking whole-file advisory lock (`Shared`, `Exclusive`, or `Unlock`) on `fd`.
    /// Conflicts with another open FD on the same inode fail with [`SimIoKind::WouldBlock`].
    pub fn flock(&mut self, fd: i32, mode: FlockMode) -> SimResult<()> {
        let (slot, d) = self.get_fd(fd)?;
        let want = match mode {
            FlockMode::Shared => SimLock::Shared,
            FlockMode::Exclusive => SimLock::Exclusive,
            FlockMode::Unlock => SimLock::Free,
        };
        if want != SimLock::Free {
            for (i, other) in self.fds.iter().enumerate() {
                if let Some(o) = other {
                    let clash = o.lock == SimLock::Exclusive
                        || (o.lock == SimLock::Shared && want == SimLock::Exclusive);
                    if i != slot && o.id == d.id && clash {
                        return Err(SimIoError::new(SimIoKind::WouldBlock, &d.path));
                    }
                }
            }
        }
        if let Some(entry) = self.fds.get_mut(slot).and_then(Option::as_mut) {
            entry.lock = want;
        }
        Ok(())
    }

    /// Acquire a non-blocking Open File Description byte-range lock on `[start, start + len)`.
    /// Shared locks require a readable FD; exclusive locks require a writable FD; conflicts across
    /// distinct FDs on the same inode fail with [`SimIoKind::WouldBlock`].
    pub fn lock_range(&mut self, fd: i32, start: u64, len: u64, exclusive: bool) -> SimResult<()> {
        let (slot, d) = self.get_fd(fd)?;
        if d.dir {
            return Err(SimIoError::new(SimIoKind::IsADirectory, &d.path));
        }
        if start > MAX_FILE_LEN || len == 0 || len > MAX_FILE_LEN - start {
            return Err(SimIoError::new(SimIoKind::InvalidInput, &d.path));
        }
        if !exclusive && !d.how.read {
            return Err(SimIoError::new(SimIoKind::BadFd, &d.path));
        }
        if exclusive && !d.how.write {
            return Err(SimIoError::new(SimIoKind::BadFd, &d.path));
        }
        for r in &self.ranges {
            if r.slot != slot
                && r.id == d.id
                && ranges_overlap(r.start, r.len, start, len)
                && (r.exclusive || exclusive)
            {
                return Err(SimIoError::new(SimIoKind::WouldBlock, &d.path));
            }
        }
        let mut kept = subtract_range(std::mem::take(&mut self.ranges), slot, d.id, start, len);
        kept.push(SimRangeLock {
            slot,
            id: d.id,
            start,
            len,
            exclusive,
        });
        self.ranges = kept;
        Ok(())
    }

    /// Release any byte-range locks held by `fd` overlapping `[start, start + len)`.
    pub fn unlock_range(&mut self, fd: i32, start: u64, len: u64) -> SimResult<()> {
        let (slot, d) = self.get_fd(fd)?;
        if d.dir {
            return Err(SimIoError::new(SimIoKind::IsADirectory, &d.path));
        }
        if start > MAX_FILE_LEN || len == 0 || len > MAX_FILE_LEN - start {
            return Err(SimIoError::new(SimIoKind::InvalidInput, &d.path));
        }
        self.ranges = subtract_range(std::mem::take(&mut self.ranges), slot, d.id, start, len);
        Ok(())
    }

    /// Metadata of the open descriptor `fd` (tracks renames and survives unlink).
    pub fn stat_fd(&mut self, fd: i32) -> SimResult<SimStat> {
        let (_slot, d) = self.get_fd(fd)?;
        self.check_eintr(&d.path)?;
        self.check_meta_fault(&d.path)?;
        let mtime_ns = self.mtime_by_id.get(&d.id).copied().unwrap_or(0);
        if d.dir {
            if let Some(cur_path) = self.key_of_ino(d.id) {
                let nlink = self.dir_nlink(&cur_path);
                Ok(SimStat {
                    kind: FileKind::Dir,
                    size: 0,
                    ino: d.id,
                    nlink,
                    mtime_ns,
                })
            } else {
                Ok(SimStat {
                    kind: FileKind::Dir,
                    size: 0,
                    ino: d.id,
                    nlink: 0,
                    mtime_ns,
                })
            }
        } else {
            let size = self.inode_len(d.id)?;
            let nlink = self.file_nlink(d.id);
            Ok(SimStat {
                kind: FileKind::File,
                size,
                ino: d.id,
                nlink,
                mtime_ns,
            })
        }
    }

    /// Close descriptor `fd`, releasing its whole-file and byte-range locks and pruning unlinked
    /// inodes no longer held by any descriptor.
    pub fn close(&mut self, fd: i32) -> SimResult<()> {
        let slot = fd_slot(fd).ok_or_else(|| SimIoError::new(SimIoKind::BadFd, ""))?;
        if slot >= self.fds.len() {
            return Err(SimIoError::new(SimIoKind::BadFd, ""));
        }
        let closed_id = match self.fds[slot].take() {
            Some(d) => d.id,
            None => return Err(SimIoError::new(SimIoKind::BadFd, "")),
        };
        self.ranges.retain(|r| r.slot != slot);
        self.free_fds.push(slot);
        if self.has_unlinked_open || !has_ino(&self.ino, closed_id) {
            self.prune();
        }
        Ok(())
    }

    /// Arm a deterministic power-loss cut at mutating edge `at`, or reset the edge counter
    /// (`at == 0`) for a baseline pass. When `before == true`, cuts immediately before edge `at`
    /// applies; otherwise cuts immediately after edge `at` lands in the live tier.
    pub fn arm_cut(&mut self, at: u64, before: bool) {
        self.edges = 0;
        self.cut_at = at;
        self.cut_before = before;
        self.cut_hit = false;
    }

    /// Returns `(edges_seen, cut_hit)`.
    #[must_use]
    pub const fn cut_state(&self) -> (u64, bool) {
        (self.edges, self.cut_hit)
    }

    /// Simulate a deterministic power loss driven by `seed`.
    ///
    /// Unsynced directory mutations land or drop wholesale, volatile ordered barriers keep a
    /// seed-selected prefix, and dirty durable files keep `base`, land `cur`, or tear via
    /// `simfs_cut_with`. All open descriptors and locks are dropped and `live` resets to `disk`.
    pub fn crash(&mut self, seed: u64) {
        let mut r = seed;
        let n_bar = self.barriers.len() as u64;
        if n_bar > 0 {
            r = mix64(r.wrapping_add(SIMFS_MIX));
            self.select_barrier((r % (n_bar + 1)) as usize);
        }
        let subsector = self.faults.subsector_tear;
        let dirs: Vec<String> = self.live.dirs.iter().cloned().collect();
        for d in dirs {
            r = mix64(r.wrapping_add(SIMFS_MIX));
            if r % 2 == 1 {
                self.sync_dir_with(&d, None, SimMtimeMode::Skip);
            }
        }
        for (id, aliases) in self.dirty_disk_inodes() {
            if let Some(cur) = self.live_bytes_of(&aliases[0], id) {
                if let Some(base) = self.dirty_base(&aliases[0], &cur) {
                    r = mix64(r.wrapping_add(SIMFS_MIX));
                    let torn = simfs_cut(base, cur, r, subsector);
                    for k in aliases {
                        self.disk.files.insert(k, torn.clone());
                    }
                }
            }
        }
        self.finish_crash();
    }

    /// Simulate a choice-tape-driven power loss via `choices`.
    ///
    /// Choice `0` always selects the minimal/durable path (drops barriers, drops unsynced dirs,
    /// keeps durable `base` bytes). Replayable bit-for-bit with [`crate::env::SimTape`].
    pub fn crash_from(&mut self, choices: &mut impl ChoiceSource) {
        let n_bar = self.barriers.len() as u64;
        if n_bar > 0 {
            let keep = choices.pick(n_bar + 1) as usize;
            self.select_barrier(keep);
        }
        let subsector = self.faults.subsector_tear;
        let dirs: Vec<String> = self.live.dirs.iter().cloned().collect();
        for d in dirs {
            if choices.pick(2) == 1 {
                self.sync_dir_with(&d, None, SimMtimeMode::Skip);
            }
        }
        for (id, aliases) in self.dirty_disk_inodes() {
            if let Some(cur) = self.live_bytes_of(&aliases[0], id) {
                if let Some(base) = self.dirty_base(&aliases[0], &cur) {
                    let torn = simfs_cut_with(base, cur, subsector, |n| choices.pick(n));
                    for k in aliases {
                        self.disk.files.insert(k, torn.clone());
                    }
                }
            }
        }
        self.finish_crash();
    }

    /// Sorted snapshot of durable (`disk` tier) regular files without advancing fault counters.
    #[must_use]
    pub fn durable_snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        self.disk.files.clone()
    }

    /// Sorted snapshot of live (`live` tier) regular files without advancing fault counters.
    #[must_use]
    pub fn live_snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        self.live.files.clone()
    }

    /// Number of currently open file descriptors.
    #[must_use]
    pub fn open_fd_count(&self) -> usize {
        self.fds.iter().filter(|slot| slot.is_some()).count()
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn with_edge_guard<T>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut bool) -> SimResult<T>,
    ) -> SimResult<T> {
        let edges_before = self.edges;
        let mut mutated = false;
        let res = f(self, &mut mutated);
        if res.is_err() && !self.cut_hit && !mutated {
            self.edges = edges_before;
        }
        res
    }

    fn edge(&mut self) -> SimResult<()> {
        if self.cut_hit {
            return Err(cut_error());
        }
        self.edges += 1;
        if self.cut_at != 0 && self.edges == self.cut_at && self.cut_before {
            self.cut_hit = true;
            return Err(cut_error());
        }
        Ok(())
    }

    fn edge_done(&mut self) -> SimResult<()> {
        if self.cut_at != 0 && self.edges == self.cut_at && !self.cut_before {
            self.cut_hit = true;
            return Err(cut_error());
        }
        Ok(())
    }

    fn check_eintr(&mut self, path: &str) -> SimResult<()> {
        if self.faults.eintr_mask == 0 {
            return Ok(());
        }
        let bit = self.eintr_ops;
        self.eintr_ops += 1;
        if bit < 64 && ((self.faults.eintr_mask >> bit) & 1) != 0 {
            return Err(SimIoError::new(SimIoKind::Interrupted, path));
        }
        Ok(())
    }

    fn check_read_fault(&mut self, path: &str) -> SimResult<()> {
        self.read_ops += 1;
        if self.faults.read_eio_at != 0 && self.read_ops == self.faults.read_eio_at {
            return Err(SimIoError::new(SimIoKind::Io, path));
        }
        Ok(())
    }

    fn check_meta_fault(&mut self, path: &str) -> SimResult<()> {
        self.meta_ops += 1;
        if self.faults.meta_eio_at != 0 && self.meta_ops == self.faults.meta_eio_at {
            return Err(SimIoError::new(SimIoKind::Io, path));
        }
        Ok(())
    }

    fn check_write_fault(&mut self, path: &str, held: u64, new_size: u64) -> SimResult<()> {
        self.ops += 1;
        if self.faults.eio_at != 0 && self.ops == self.faults.eio_at {
            return Err(SimIoError::new(SimIoKind::Io, path));
        }
        let max_allowed = if self.faults.space > 0 {
            self.faults.space.min(SIMFS_MAX_FILE_BYTES)
        } else {
            SIMFS_MAX_FILE_BYTES
        };
        if new_size > max_allowed {
            return Err(SimIoError::new(SimIoKind::NoSpace, path));
        }
        if self.faults.space > 0 {
            let mut used: u64 = 0;
            let mut live_ids = BTreeSet::new();
            for (k, v) in &self.live.files {
                let add = match self.ino.get(k) {
                    Some(&id) => {
                        if live_ids.insert(id) {
                            self.canonical_ino_len(id, v.len() as u64)
                        } else {
                            0
                        }
                    }
                    None => v.len() as u64,
                };
                used = used.saturating_add(add);
            }
            for (&id, v) in &self.files_by_id {
                if !live_ids.contains(&id) {
                    used = used.saturating_add(v.len() as u64);
                }
            }
            let base = used.saturating_sub(held);
            if new_size > self.faults.space || base > self.faults.space - new_size {
                return Err(SimIoError::new(SimIoKind::NoSpace, path));
            }
        }
        Ok(())
    }

    fn canonical_ino_len(&self, id: u64, fallback: u64) -> u64 {
        self.files_by_id
            .get(&id)
            .map_or(fallback, |b| b.len() as u64)
    }

    fn inode_pinned(&self, id: u64, skip: &str) -> bool {
        if self.ino.iter().any(|(k, &v)| v == id && k != skip) {
            return true;
        }
        self.fds
            .iter()
            .any(|slot| slot.as_ref().is_some_and(|d| d.id == id))
    }

    fn kept_bytes(&self, p: &str) -> u64 {
        let Some(v) = self.live.files.get(p) else {
            return 0;
        };
        let fallback = v.len() as u64;
        match self.ino.get(p) {
            Some(&id) => {
                if self.inode_pinned(id, p) {
                    0
                } else {
                    self.canonical_ino_len(id, fallback)
                }
            }
            None => fallback,
        }
    }

    fn alloc_fd(&mut self, entry: SimFd) -> i32 {
        while let Some(reuse) = self.free_fds.pop() {
            if reuse < self.fds.len() && self.fds[reuse].is_none() {
                self.fds[reuse] = Some(entry);
                return (reuse + 3) as i32;
            }
        }
        let slot = self.fds.len();
        self.fds.push(Some(entry));
        (slot + 3) as i32
    }

    fn get_fd(&self, fd: i32) -> SimResult<(usize, SimFd)> {
        let slot = fd_slot(fd).ok_or_else(|| SimIoError::new(SimIoKind::BadFd, ""))?;
        let d = self
            .fds
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or_else(|| SimIoError::new(SimIoKind::BadFd, ""))?;
        Ok((slot, d.clone()))
    }

    fn get_reader(&self, fd: i32) -> SimResult<(usize, SimFd)> {
        let (slot, d) = self.get_fd(fd)?;
        if d.dir {
            return Err(SimIoError::new(SimIoKind::IsADirectory, &d.path));
        }
        if !d.how.read {
            return Err(SimIoError::new(SimIoKind::BadFd, &d.path));
        }
        Ok((slot, d))
    }

    fn get_writer(&self, fd: i32) -> SimResult<(usize, SimFd)> {
        let (slot, d) = self.get_fd(fd)?;
        if d.dir {
            return Err(SimIoError::new(SimIoKind::IsADirectory, &d.path));
        }
        if !d.how.write {
            return Err(SimIoError::new(SimIoKind::BadFd, &d.path));
        }
        Ok((slot, d))
    }

    fn bind(&mut self, p: &str) -> u64 {
        if let Some(&id) = self.ino.get(p) {
            id
        } else {
            self.next_id += 1;
            let id = self.next_id;
            self.ino.insert(p.to_owned(), id);
            id
        }
    }

    fn next_seq(&mut self) -> u64 {
        let s = if self.next_seq == 0 { 1 } else { self.next_seq };
        self.next_seq = if s == u64::MAX { 1 } else { s + 1 };
        s
    }

    fn key_of_ino(&self, id: u64) -> Option<String> {
        self.ino
            .iter()
            .find_map(|(k, &v)| if v == id { Some(k.clone()) } else { None })
    }

    fn keys_of_ino(&self, id: u64) -> Vec<String> {
        self.ino
            .iter()
            .filter_map(|(k, &v)| if v == id { Some(k.clone()) } else { None })
            .collect()
    }

    fn file_nlink(&self, id: u64) -> u64 {
        self.ino
            .iter()
            .filter(|(k, &v)| v == id && self.live.files.contains_key(*k))
            .count() as u64
    }

    fn link_nlink(&self, id: u64) -> u64 {
        self.ino
            .iter()
            .filter(|(k, &v)| v == id && self.live.links.contains_key(*k))
            .count() as u64
    }

    fn dir_nlink(&self, dir: &str) -> u64 {
        let subdirs = self
            .live
            .dirs
            .iter()
            .filter(|k| !is_root(k) && parent_of(k) == dir)
            .count() as u64;
        2 + subdirs
    }

    fn stat_key(&mut self, key: &str, raw_path: &str) -> SimResult<SimStat> {
        if self.live.dirs.contains(key) {
            let id = self.bind(key);
            let mtime_ns = self.mtime_by_id.get(&id).copied().unwrap_or(0);
            let nlink = self.dir_nlink(key);
            Ok(SimStat {
                kind: FileKind::Dir,
                size: 0,
                ino: id,
                nlink,
                mtime_ns,
            })
        } else if let Some(bytes) = self.live.files.get(key) {
            let size = bytes.len() as u64;
            let id = self.bind(key);
            let mtime_ns = self.mtime_by_id.get(&id).copied().unwrap_or(0);
            let nlink = self.file_nlink(id);
            Ok(SimStat {
                kind: FileKind::File,
                size,
                ino: id,
                nlink,
                mtime_ns,
            })
        } else if let Some(target) = self.live.links.get(key) {
            let size = target.len() as u64;
            let id = self.bind(key);
            let mtime_ns = self.mtime_by_id.get(&id).copied().unwrap_or(0);
            let nlink = self.link_nlink(id);
            Ok(SimStat {
                kind: FileKind::Symlink,
                size,
                ino: id,
                nlink,
                mtime_ns,
            })
        } else {
            Err(SimIoError::new(SimIoKind::NotFound, raw_path))
        }
    }

    fn store_inode(&mut self, id: u64, bytes: Vec<u8>) {
        store_aliases(&mut self.live.files, &self.ino, id, &bytes);
        self.files_by_id.insert(id, bytes);
        self.diverged_inodes.remove(&id);
    }

    fn inode_bytes(&self, id: u64) -> SimResult<Vec<u8>> {
        self.files_by_id
            .get(&id)
            .cloned()
            .ok_or_else(|| SimIoError::new(SimIoKind::InvalidInput, ""))
    }

    fn inode_len(&self, id: u64) -> SimResult<u64> {
        self.files_by_id
            .get(&id)
            .map(|b| b.len() as u64)
            .ok_or_else(|| SimIoError::new(SimIoKind::InvalidInput, ""))
    }

    fn slice_inode(&self, id: u64, at: u64, max_bytes: usize) -> SimResult<Vec<u8>> {
        let all = self
            .files_by_id
            .get(&id)
            .ok_or_else(|| SimIoError::new(SimIoKind::InvalidInput, ""))?;
        let len = all.len();
        let from = usize::try_from(at).unwrap_or(len).min(len);
        let avail = len - from;
        let take = max_bytes.min(avail);
        Ok(all[from..from + take].to_vec())
    }

    fn reconcile_live(&mut self, id: u64) -> bool {
        let changed = if let Some(full) = self.files_by_id.get(&id).cloned() {
            let differ = aliases_differ(&self.live.files, &self.ino, id, &full);
            if differ {
                store_aliases(&mut self.live.files, &self.ino, id, &full);
            }
            differ
        } else {
            false
        };
        self.diverged_inodes.remove(&id);
        changed
    }

    fn apply_write(
        &mut self,
        id: u64,
        at: u64,
        bytes: &[u8],
        cur_len: u64,
        mutated: &mut bool,
    ) -> bool {
        self.write_ops += 1;
        let short = !bytes.is_empty()
            && self.faults.short_write_at != 0
            && self.write_ops == self.faults.short_write_at;
        let take = if short { bytes.len() / 2 } else { bytes.len() };
        let chunk = &bytes[..take];
        let at_usize = at as usize;
        let entry = self.files_by_id.entry(id).or_default();
        patch_bytes(entry, at_usize, chunk);
        let reconciled_changed = if self.diverged_inodes.contains(&id) {
            self.reconcile_live(id)
        } else {
            let keys = self.keys_of_ino(id);
            for k in keys {
                if let Some(buf) = self.live.files.get_mut(&k) {
                    patch_bytes(buf, at_usize, chunk);
                }
            }
            false
        };
        if take > 0 || at > cur_len || reconciled_changed {
            *mutated = true;
        }
        short
    }

    fn truncate_inode(&mut self, id: u64, len: usize) {
        let entry = self.files_by_id.entry(id).or_default();
        entry.resize(len, 0);
        if self.diverged_inodes.contains(&id) {
            let _ = self.reconcile_live(id);
        } else {
            let keys = self.keys_of_ino(id);
            for k in keys {
                if let Some(buf) = self.live.files.get_mut(&k) {
                    buf.resize(len, 0);
                }
            }
        }
    }

    fn rename_dir(&mut self, f: &str, t: &str, raw_from: &str, raw_to: &str) -> SimResult<()> {
        if is_root(f) || is_root(t) {
            return Err(SimIoError::new(SimIoKind::InvalidInput, raw_from));
        }
        if !self.live.dirs.contains(f) {
            return Err(SimIoError::new(SimIoKind::NotFound, raw_from));
        }
        if f == t {
            return Ok(());
        }
        if simfs_under(t, f) {
            return Err(SimIoError::new(SimIoKind::InvalidInput, raw_to));
        }
        require_parent(&self.live, raw_to, t)?;
        if self.live.files.contains_key(t) || self.live.links.contains_key(t) {
            return Err(SimIoError::new(SimIoKind::NotADirectory, raw_to));
        }
        if self.live.dirs.contains(t) {
            if !self.live.dir_empty(t) {
                return Err(SimIoError::new(SimIoKind::DirectoryNotEmpty, raw_to));
            }
            self.live.dirs.remove(t);
            self.ino.remove(t);
        }
        let id = self.bind(f);
        let dirs: Vec<String> = self
            .live
            .dirs
            .iter()
            .filter(|k| simfs_under(k, f))
            .cloned()
            .collect();
        let files: Vec<String> = self
            .live
            .files
            .keys()
            .filter(|k| simfs_under(k, f))
            .cloned()
            .collect();
        let links: Vec<String> = self
            .live
            .links
            .keys()
            .filter(|k| simfs_under(k, f))
            .cloned()
            .collect();

        for k in dirs {
            let np = mem_tree_moved(&k, f, t);
            self.live.dirs.remove(&k);
            self.move_ino(&k, &np);
            self.live.dirs.insert(np);
        }
        for k in files {
            let np = mem_tree_moved(&k, f, t);
            let data = self.live.files.remove(&k);
            self.move_ino(&k, &np);
            if let Some(bytes) = data {
                self.live.files.insert(np, bytes);
            }
        }
        for k in links {
            let np = mem_tree_moved(&k, f, t);
            let target = self.live.links.remove(&k);
            self.move_ino(&k, &np);
            if let Some(tgt) = target {
                self.live.links.insert(np, tgt);
            }
        }
        if !self.same_parent_origins.is_empty() {
            let origins = std::mem::take(&mut self.same_parent_origins);
            for mut o in origins {
                if !simfs_under(&o.cur, t) {
                    if simfs_under(&o.cur, f) {
                        o.cur = mem_tree_moved(&o.cur, f, t);
                    }
                    self.same_parent_origins.push(o);
                }
            }
        }
        let seq = self.next_seq();
        self.pending.push(SimRename {
            from: f.to_owned(),
            id,
            seq,
            from_origin: false,
            is_link: false,
        });
        Ok(())
    }

    fn move_ino(&mut self, from: &str, to: &str) {
        if let Some(id) = self.ino.remove(from) {
            self.ino.insert(to.to_owned(), id);
        }
    }

    fn path_on_disk_id(&self, p: &str, id: u64, is_link: bool) -> bool {
        if is_link {
            self.disk.links.contains_key(p) && self.disk_link_ino.get(p) == Some(&id)
        } else {
            self.disk.files.contains_key(p) && self.disk_ino.get(p) == Some(&id)
        }
    }

    fn path_may_be_durable_id(&self, p: &str, id: u64, is_link: bool) -> bool {
        if self.path_on_disk_id(p, id, is_link) {
            return true;
        }
        for b in &self.barriers {
            let present = if is_link {
                b.live.links.contains_key(p)
            } else {
                b.live.files.contains_key(p)
            };
            if present && b.ino.get(p) == Some(&id) {
                return true;
            }
        }
        false
    }

    fn rename_active(&self, r: &SimRename) -> bool {
        !r.from_origin || self.path_on_disk_id(&r.from, r.id, r.is_link)
    }

    fn disk_matches_other_live(&self, p: &str, id: u64) -> bool {
        if self.disk.files.contains_key(p) && self.live.files.contains_key(p) {
            self.disk_ino
                .get(p)
                .is_some_and(|&d| d != id && self.ino.get(p) == Some(&d))
        } else if self.disk.links.contains_key(p) && self.live.links.contains_key(p) {
            self.disk_link_ino
                .get(p)
                .is_some_and(|&d| d != id && self.ino.get(p) == Some(&d))
        } else if self.disk.dirs.contains(p) && self.live.dirs.contains(p) {
            self.disk_dir_ino
                .get(p)
                .is_some_and(|&d| d != id && self.ino.get(p) == Some(&d))
        } else {
            false
        }
    }

    fn drop_origin_at(&mut self, p: &str) {
        self.same_parent_origins.retain(|o| o.cur != p);
    }

    fn flush_same_parent_origin(&mut self, cur_from: &str, id: u64, is_link: bool) {
        if self.same_parent_origins.is_empty() {
            return;
        }
        let origins = std::mem::take(&mut self.same_parent_origins);
        for entry in origins {
            if entry.cur == cur_from && entry.id == id {
                if entry.from != cur_from {
                    self.pending.push(SimRename {
                        from: entry.from,
                        id: entry.id,
                        seq: entry.seq,
                        from_origin: true,
                        is_link,
                    });
                }
            } else {
                self.same_parent_origins.push(entry);
            }
        }
    }

    fn touches(&self, r: &SimRename, dir: &str) -> bool {
        if parent_of(&r.from) == dir || simfs_under(dir, &r.from) {
            return true;
        }
        self.ino.iter().any(|(k, &v)| {
            v == r.id
                && (parent_of(k) == dir || (self.live.dirs.contains(k) && simfs_under(dir, k)))
        })
    }

    fn disk_leaf_id(&self, k: &str) -> Option<u64> {
        self.disk_ino
            .get(k)
            .copied()
            .or_else(|| self.disk_link_ino.get(k).copied())
    }

    fn has_live_disk_leaf_ancestor_against(
        &self,
        path: &str,
        live_ino: &BTreeMap<String, u64>,
        barriers: &[SimBarrier],
    ) -> bool {
        let mut cur = path;
        loop {
            if (self.disk.files.contains_key(cur) || self.disk.links.contains_key(cur))
                && self
                    .disk_leaf_id(cur)
                    .is_some_and(|id| has_ino(live_ino, id))
            {
                return true;
            }
            for b in barriers {
                if !b.dir.is_empty()
                    && (b.live.files.contains_key(cur) || b.live.links.contains_key(cur))
                    && b.ino.get(cur).is_some_and(|&id| has_ino(live_ino, id))
                {
                    return true;
                }
            }
            if is_root(cur) {
                return false;
            }
            let up = parent_of(cur);
            if up == cur {
                return false;
            }
            cur = up;
        }
    }

    fn has_live_disk_leaf_ancestor(&self, path: &str) -> bool {
        self.has_live_disk_leaf_ancestor_against(path, &self.ino, &self.barriers)
    }

    fn clear_disk_leaf(&mut self, k: &str) {
        self.disk.files.remove(k);
        self.disk_ino.remove(k);
        self.disk.links.remove(k);
        self.disk_link_ino.remove(k);
    }

    fn is_post_barrier_dir(&self, k: &str, cutoff_id: Option<u64>) -> bool {
        cutoff_id.is_some_and(|c| {
            self.disk.dirs.contains(k) && self.disk_dir_ino.get(k).is_some_and(|&id| id > c)
        })
    }

    fn pending_dir_targets(&self) -> Vec<String> {
        let mut targets = Vec::with_capacity(self.pending.len());
        for r in &self.pending {
            if let Some(to) = self.key_of_ino(r.id) {
                if self.live.dirs.contains(&to) {
                    targets.push(to);
                }
            }
        }
        targets
    }

    fn ensure_disk_dir_ancestors(&mut self, dir: &str) {
        let mut cur = dir.to_owned();
        loop {
            if self.live.dirs.contains(&cur) && self.disk.dirs.insert(cur.clone()) {
                self.clear_disk_leaf(&cur);
                let id = self.bind(&cur);
                self.disk_dir_ino.insert(cur.clone(), id);
            }
            if is_root(&cur) {
                break;
            }
            let up = parent_of(&cur).to_owned();
            if up == cur {
                break;
            }
            cur = up;
        }
    }

    fn land_drop(&mut self, from: &str) {
        self.disk_ino
            .retain(|k, _| !simfs_under(k, from) || !self.disk.files.contains_key(k));
        self.disk.files.retain(|k, _| !simfs_under(k, from));
        self.disk
            .dirs
            .retain(|k| is_root(k) || !simfs_under(k, from));
        self.disk_dir_ino.retain(|k, _| self.disk.dirs.contains(k));
        self.disk_link_ino
            .retain(|k, _| !simfs_under(k, from) || !self.disk.links.contains_key(k));
        self.disk.links.retain(|k, _| !simfs_under(k, from));
    }

    fn land_file(&mut self, k: &str) {
        let id = self.bind(k);
        if !is_root(k) && self.disk.dirs.contains(k) {
            self.land_drop(k);
        }
        self.disk.links.remove(k);
        self.disk_link_ino.remove(k);
        let bytes = self.synced.get(&id).cloned().unwrap_or_default();
        self.disk.files.insert(k.to_owned(), bytes);
        self.disk_ino.insert(k.to_owned(), id);
    }

    fn land_link(&mut self, k: &str, mtime_mode: SimMtimeMode) {
        let id = self.bind(k);
        if !is_root(k) && self.disk.dirs.contains(k) {
            self.land_drop(k);
        }
        self.disk.files.remove(k);
        self.disk_ino.remove(k);
        let target = self.live.links.get(k).cloned().unwrap_or_default();
        self.disk.links.insert(k.to_owned(), target);
        self.disk_link_ino.insert(k.to_owned(), id);
        if mtime_mode == SimMtimeMode::Sync {
            self.sync_mtime(id);
        }
    }

    fn apply_disk_mtime(&mut self, id: u64, val: Option<i64>) {
        match val {
            Some(ns) => store_mtime(&mut self.disk_mtime, id, ns),
            None => {
                self.disk_mtime.remove(&id);
            }
        }
    }

    fn sync_mtime(&mut self, id: u64) {
        if self.mtime_by_id.is_empty() && self.disk_mtime.is_empty() {
            return;
        }
        let val = self.mtime_by_id.get(&id).copied();
        self.apply_disk_mtime(id, val);
    }

    fn land_dir_id(&mut self, k: &str, id: u64) {
        self.clear_disk_leaf(k);
        self.disk.dirs.insert(k.to_owned());
        let replaced = self.disk_dir_ino.get(k).is_some_and(|&prev| prev != id);
        if replaced {
            self.disk_dir_ino
                .retain(|p, &mut v| !simfs_under(p, k) || (p != k && has_ino(&self.ino, v)));
        }
        self.disk_dir_ino.insert(k.to_owned(), id);
    }

    fn land_dir(&mut self, k: &str) {
        let id = self.bind(k);
        self.land_dir_id(k, id);
    }

    fn rename_place_one(&mut self, to: &str, mtime_mode: SimMtimeMode, cutoff_id: Option<u64>) {
        if !self.live.has_entry(to) || self.is_post_barrier_dir(to, cutoff_id) {
            return;
        }
        let parent = parent_of(to).to_owned();
        self.ensure_disk_dir_ancestors(&parent);
        self.land_drop(to);
        if self.live.dirs.contains(to) {
            let dirs: Vec<String> = self
                .live
                .dirs
                .iter()
                .filter(|d| simfs_under(d, to))
                .cloned()
                .collect();
            for d in dirs {
                self.land_dir(&d);
            }
            let files: Vec<String> = self
                .live
                .files
                .keys()
                .filter(|k| simfs_under(k, to))
                .cloned()
                .collect();
            for k in files {
                self.land_file(&k);
            }
            let links: Vec<String> = self
                .live
                .links
                .keys()
                .filter(|k| simfs_under(k, to))
                .cloned()
                .collect();
            for k in links {
                self.land_link(&k, mtime_mode);
            }
        } else if self.live.links.contains_key(to) {
            self.land_link(to, mtime_mode);
        } else {
            self.land_file(to);
        }
    }

    fn rename_place(&mut self, id: u64, mtime_mode: SimMtimeMode, cutoff_id: Option<u64>) {
        for to in self.keys_of_ino(id) {
            self.rename_place_one(&to, mtime_mode, cutoff_id);
        }
    }

    fn record_deferred_dir(&mut self, d: &str, id: u64) {
        if self.barriers.is_empty() || is_root(d) || self.disk_dir_ino.get(d) == Some(&id) {
            return;
        }
        let mut required_targets = Vec::new();
        for t in self.pending_dir_targets() {
            if simfs_under(d, &t) {
                if let Some(&tid) = self.ino.get(&t) {
                    required_targets.push((t, tid));
                }
            }
        }
        self.deferred_dirs.push(DeferredDir {
            path: d.to_owned(),
            id,
            required_targets,
        });
    }

    fn dirs_land(&mut self) {
        let targets = if self.pending.is_empty() {
            Vec::new()
        } else {
            self.pending_dir_targets()
        };
        let dirs: Vec<String> = self.live.dirs.iter().cloned().collect();
        for d in dirs {
            if !targets.iter().any(|t| simfs_under(&d, t))
                && !self.has_live_disk_leaf_ancestor(&d)
                && self.disk.dirs.insert(d.clone())
            {
                self.clear_disk_leaf(&d);
                let id = self.bind(&d);
                self.disk_dir_ino.insert(d, id);
            }
        }
    }

    fn sync_dir(&mut self, dir: &str) {
        self.sync_dir_with_cutoff(dir, None, SimMtimeMode::Sync, None);
    }

    fn sync_dir_with(&mut self, dir: &str, displaced_id: Option<u64>, mtime_mode: SimMtimeMode) {
        self.sync_dir_with_cutoff(dir, displaced_id, mtime_mode, None);
    }

    fn sync_dir_with_cutoff(
        &mut self,
        dir: &str,
        displaced_id: Option<u64>,
        mtime_mode: SimMtimeMode,
        cutoff_id: Option<u64>,
    ) {
        let mut rs = std::mem::take(&mut self.pending);
        let exs = std::mem::take(&mut self.pending_exchanges);
        let mut ids = BTreeSet::new();
        if let Some(did) = displaced_id {
            if rs.iter().any(|r| self.rename_active(r) && r.id == did)
                || exs.iter().any(|ex| ex.id_a == did || ex.id_b == did)
            {
                ids.insert(did);
            }
        }
        let mut sync_dirs = vec![dir.to_owned()];
        let mut sync_dir_set = BTreeSet::new();
        sync_dir_set.insert(dir.to_owned());
        let mut promoted_origins = BTreeSet::new();

        loop {
            let mut added = false;
            let mut si = 0;
            while si < sync_dirs.len() {
                let sd = sync_dirs[si].clone();
                // If `sd` (or any ancestor of `sd`) collides with a durable file/symlink on disk,
                // pull that ancestor's parent into `sync_dirs` (and any active pending dir rename
                // covering it into `ids`) so landing `sd` atomically relocates any renamed/exchanged
                // durable leaf before turning the path into a durable directory.
                {
                    let mut anc = sd.as_str();
                    loop {
                        if self.disk.files.contains_key(anc) || self.disk.links.contains_key(anc) {
                            let par = parent_of(anc).to_owned();
                            if sync_dir_set.insert(par.clone()) {
                                sync_dirs.push(par);
                                added = true;
                            }
                            if let Some(lid) = self.disk_leaf_id(anc) {
                                if (rs.iter().any(|r| self.rename_active(r) && r.id == lid)
                                    || exs.iter().any(|ex| ex.id_a == lid || ex.id_b == lid))
                                    && ids.insert(lid)
                                {
                                    added = true;
                                }
                            }
                            for r in &rs {
                                if self.rename_active(r)
                                    && !ids.contains(&r.id)
                                    && simfs_under(anc, &r.from)
                                {
                                    ids.insert(r.id);
                                    added = true;
                                }
                            }
                        }
                        if is_root(anc) {
                            break;
                        }
                        let up = parent_of(anc);
                        if up == anc {
                            break;
                        }
                        anc = up;
                    }
                }
                for r in &rs {
                    if self.rename_active(r) && !ids.contains(&r.id) && self.touches(r, &sd) {
                        ids.insert(r.id);
                        added = true;
                    }
                }
                if !is_root(&sd) && self.disk.dirs.contains(&sd) && !self.live.dirs.contains(&sd) {
                    for r in &rs {
                        if self.rename_active(r)
                            && !ids.contains(&r.id)
                            && simfs_under(&r.from, &sd)
                        {
                            ids.insert(r.id);
                            added = true;
                        }
                    }
                }
                for k in &self.disk.dirs {
                    if !is_root(k)
                        && parent_of(k) == sd
                        && !self.live.dirs.contains(k)
                        && !self.is_post_barrier_dir(k, cutoff_id)
                    {
                        for r in &rs {
                            if self.rename_active(r)
                                && !ids.contains(&r.id)
                                && simfs_under(&r.from, k)
                            {
                                ids.insert(r.id);
                                added = true;
                            }
                        }
                    }
                }
                si += 1;
            }
            for ex in &exs {
                let mut hit = sync_dir_set.contains(&ex.dir_a)
                    || sync_dir_set.contains(&ex.dir_b)
                    || ids.contains(&ex.id_a)
                    || ids.contains(&ex.id_b);
                if !hit {
                    hit = rs.iter().any(|r| {
                        self.rename_active(r)
                            && ids.contains(&r.id)
                            && (self.touches(r, &ex.dir_a) || self.touches(r, &ex.dir_b))
                    });
                }
                if hit {
                    if ids.insert(ex.id_a) {
                        added = true;
                    }
                    if ids.insert(ex.id_b) {
                        added = true;
                    }
                    if sync_dir_set.insert(ex.dir_a.clone()) {
                        sync_dirs.push(ex.dir_a.clone());
                        added = true;
                    }
                    if sync_dir_set.insert(ex.dir_b.clone()) {
                        sync_dirs.push(ex.dir_b.clone());
                        added = true;
                    }
                }
            }
            let cur_rs_len = rs.len();
            for ri in 0..cur_rs_len {
                if !self.rename_active(&rs[ri]) || !ids.contains(&rs[ri].id) {
                    continue;
                }
                let r_from = rs[ri].from.clone();
                let r_id = rs[ri].id;
                for other in &rs {
                    if self.rename_active(other) && !ids.contains(&other.id) {
                        if simfs_under(&other.from, &r_from) {
                            ids.insert(other.id);
                            added = true;
                        } else {
                            for oto in self.keys_of_ino(other.id) {
                                if simfs_under(&oto, &r_from)
                                    || (self.live.dirs.contains(&oto) && simfs_under(&r_from, &oto))
                                {
                                    ids.insert(other.id);
                                    added = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                for to in self.keys_of_ino(r_id) {
                    let parent = parent_of(&to).to_owned();
                    // If placing `to` requires creating a durable ancestor dir over a durable leaf,
                    // pull that leaf's parent into `sync_dirs` so its move lands first.
                    let mut anc = parent.as_str();
                    loop {
                        if self.disk.files.contains_key(anc) || self.disk.links.contains_key(anc) {
                            let par = parent_of(anc).to_owned();
                            if sync_dir_set.insert(par.clone()) {
                                sync_dirs.push(par);
                                added = true;
                            }
                            if let Some(lid) = self.disk_leaf_id(anc) {
                                if (rs.iter().any(|r| self.rename_active(r) && r.id == lid)
                                    || exs.iter().any(|ex| ex.id_a == lid || ex.id_b == lid))
                                    && ids.insert(lid)
                                {
                                    added = true;
                                }
                            }
                        }
                        if is_root(anc) {
                            break;
                        }
                        let up = parent_of(anc);
                        if up == anc {
                            break;
                        }
                        anc = up;
                    }
                    for anc in &rs {
                        if self.rename_active(anc) && !ids.contains(&anc.id) {
                            if simfs_under(&anc.from, &to) || simfs_under(&to, &anc.from) {
                                ids.insert(anc.id);
                                added = true;
                            } else if let Some(ato) = self.key_of_ino(anc.id) {
                                if self.live.dirs.contains(&ato) && simfs_under(&parent, &ato) {
                                    ids.insert(anc.id);
                                    added = true;
                                }
                            }
                        }
                    }
                }
            }
            for oi in 0..self.same_parent_origins.len() {
                if promoted_origins.contains(&oi) {
                    continue;
                }
                let oid = self.same_parent_origins[oi].id;
                let orig = self.same_parent_origins[oi].from.clone();
                let ocur = self.same_parent_origins[oi].cur.clone();
                if self.ino.get(&ocur) != Some(&oid) {
                    continue;
                }
                let is_link = self.live.links.contains_key(&ocur);
                if !self.path_on_disk_id(&orig, oid, is_link) {
                    continue;
                }
                let mut hit_orig = ids.contains(&oid);
                if !hit_orig {
                    for r in &rs {
                        if self.rename_active(r) && ids.contains(&r.id) {
                            if r.from == orig || simfs_under(&orig, &r.from) {
                                hit_orig = true;
                                break;
                            }
                            if self.keys_of_ino(r.id).iter().any(|to| to == &orig) {
                                hit_orig = true;
                                break;
                            }
                        }
                    }
                }
                if hit_orig {
                    promoted_origins.insert(oi);
                    ids.insert(oid);
                    rs.push(SimRename {
                        from: orig,
                        id: oid,
                        seq: 0,
                        from_origin: true,
                        is_link,
                    });
                    added = true;
                }
            }
            if !added {
                break;
            }
        }

        let rs_active: Vec<bool> = rs.iter().map(|r| self.rename_active(r)).collect();
        let mut landed_ids = Vec::with_capacity(ids.len());
        let mut landed_seen = BTreeSet::new();
        let mut unlanded_origins = Vec::new();

        for (i, r) in rs.into_iter().enumerate() {
            let rid = r.id;
            if r.from_origin {
                if rs_active[i] && ids.contains(&rid) {
                    if self.path_on_disk_id(&r.from, rid, r.is_link) {
                        self.land_drop(&r.from);
                    }
                    if landed_seen.insert(rid) {
                        landed_ids.push(rid);
                    }
                } else if r.seq != 0 {
                    unlanded_origins.push(r);
                }
            } else if ids.contains(&rid) {
                if !self.disk_matches_other_live(&r.from, rid)
                    && !self.is_post_barrier_dir(&r.from, cutoff_id)
                {
                    self.land_drop(&r.from);
                }
                if landed_seen.insert(rid) {
                    landed_ids.push(rid);
                }
            } else {
                self.pending.push(r);
            }
        }

        for ex in exs {
            let landed = ids.contains(&ex.id_a)
                || ids.contains(&ex.id_b)
                || sync_dir_set.contains(&ex.dir_a)
                || sync_dir_set.contains(&ex.dir_b);
            if !landed {
                self.pending_exchanges.push(ex);
            }
        }

        for id in landed_ids {
            self.rename_place(id, mtime_mode, cutoff_id);
        }
        self.dirs_land();

        for sd in &sync_dirs {
            if self.live.dirs.contains(sd) {
                self.ensure_disk_dir_ancestors(sd);
            }
            self.disk_ino.retain(|k, _| {
                !(parent_of(k) == sd
                    && !self.live.files.contains_key(k)
                    && self.disk.files.contains_key(k))
            });
            self.disk
                .files
                .retain(|k, _| !(parent_of(k) == sd && !self.live.files.contains_key(k)));
            let stale_dirs: Vec<String> = self
                .disk
                .dirs
                .iter()
                .filter(|k| {
                    !is_root(k)
                        && parent_of(k) == sd
                        && !self.live.dirs.contains(*k)
                        && !self.is_post_barrier_dir(k, cutoff_id)
                })
                .cloned()
                .collect();
            for k in stale_dirs {
                self.land_drop(&k);
            }
            let live_files: Vec<String> = self
                .live
                .files
                .keys()
                .filter(|k| parent_of(k) == sd)
                .cloned()
                .collect();
            for k in live_files {
                if !self.is_post_barrier_dir(&k, cutoff_id) {
                    self.land_file(&k);
                }
            }
            let live_dirs: Vec<String> = self
                .live
                .dirs
                .iter()
                .filter(|k| !is_root(k) && parent_of(k) == sd)
                .cloned()
                .collect();
            for k in live_dirs {
                if !self.is_post_barrier_dir(&k, cutoff_id) {
                    self.land_dir(&k);
                }
            }
            self.disk_link_ino.retain(|k, _| {
                !(parent_of(k) == sd
                    && !self.live.links.contains_key(k)
                    && self.disk.links.contains_key(k))
            });
            self.disk
                .links
                .retain(|k, _| !(parent_of(k) == sd && !self.live.links.contains_key(k)));
            let live_links: Vec<String> = self
                .live
                .links
                .keys()
                .filter(|k| parent_of(k) == sd)
                .cloned()
                .collect();
            for k in live_links {
                if !self.is_post_barrier_dir(&k, cutoff_id) {
                    self.land_link(&k, mtime_mode);
                }
            }
        }

        for entry in unlanded_origins {
            if !sync_dir_set.contains(parent_of(&entry.from))
                && self.path_may_be_durable_id(&entry.from, entry.id, entry.is_link)
            {
                self.pending.push(entry);
            }
        }

        if !self.same_parent_origins.is_empty() {
            let origins = std::mem::take(&mut self.same_parent_origins);
            let mut kept_origins = Vec::new();
            for (oi, entry) in origins.into_iter().enumerate() {
                let is_link = self.live.links.contains_key(&entry.cur);
                if !promoted_origins.contains(&oi)
                    && !sync_dir_set.contains(parent_of(&entry.from))
                    && self.ino.get(&entry.cur) == Some(&entry.id)
                    && self.path_may_be_durable_id(&entry.from, entry.id, is_link)
                {
                    kept_origins.push(entry);
                }
            }
            self.same_parent_origins = kept_origins;
        }

        self.disk_ino.retain(|k, _| self.disk.files.contains_key(k));
        self.disk_link_ino
            .retain(|k, _| self.disk.links.contains_key(k));
        self.disk_dir_ino.retain(|k, _| self.disk.dirs.contains(k));
    }

    fn apply_barrier(
        &mut self,
        b: SimBarrier,
        final_ino: &BTreeMap<String, u64>,
        remaining_barriers: &[SimBarrier],
    ) {
        if !b.dir.is_empty() {
            let cutoff = b.next_id;
            let post_dirs: Vec<(String, u64)> = self
                .disk_dir_ino
                .iter()
                .filter(|(d, &id)| id > cutoff && self.disk.dirs.contains(*d))
                .map(|(d, &id)| (d.clone(), id))
                .collect();
            let saved_live = self.live.clone();
            let saved_ino = self.ino.clone();
            let saved_pending = self.pending.clone();
            let saved_ex = self.pending_exchanges.clone();
            let saved_origins = self.same_parent_origins.clone();
            let saved_next_seq = self.next_seq;
            let saved_mtime = std::mem::take(&mut self.mtime_by_id);

            let active: Vec<SimRename> = b
                .pending
                .iter()
                .filter(|r| has_rename(&saved_pending, r))
                .cloned()
                .collect();
            let active_ex: Vec<SimExchange> = b
                .pending_exchanges
                .iter()
                .filter(|e| has_exchange(&saved_ex, e))
                .cloned()
                .collect();
            let active_origins: Vec<SimOrigin> = b
                .same_parent_origins
                .iter()
                .filter(|o| self.path_on_disk_id(&o.from, o.id, b.live.links.contains_key(&o.cur)))
                .cloned()
                .collect();

            self.live = b.live;
            self.ino = b.ino.clone();
            self.pending = active.clone();
            self.pending_exchanges = active_ex.clone();
            self.same_parent_origins = active_origins.clone();
            self.mtime_by_id = b.mtime_by_id;

            self.sync_dir_with_cutoff(&b.dir, None, SimMtimeMode::Sync, Some(cutoff));
            if let Some(ns) = b.dir_mtime {
                if self.disk.dirs.contains(&b.dir)
                    && !self.is_post_barrier_dir(&b.dir, Some(cutoff))
                {
                    if let Some(&id) = b.ino.get(&b.dir) {
                        self.land_dir_id(&b.dir, id);
                        self.apply_disk_mtime(id, Some(ns));
                    }
                }
            }

            let still = self.pending.clone();
            let still_ex = self.pending_exchanges.clone();
            let still_origins = self.same_parent_origins.clone();

            self.live = saved_live;
            self.ino = saved_ino;
            self.next_seq = saved_next_seq;
            self.mtime_by_id = saved_mtime;
            self.pending = saved_pending
                .into_iter()
                .filter(|r| {
                    (!has_rename(&active, r) || has_rename(&still, r))
                        && (!origin_in_renames(&active_origins, r)
                            || origin_in_renames(&still_origins, r))
                })
                .collect();
            self.pending_exchanges = saved_ex
                .into_iter()
                .filter(|e| !has_exchange(&active_ex, e) || has_exchange(&still_ex, e))
                .collect();
            self.same_parent_origins = saved_origins
                .into_iter()
                .filter(|o| !has_origin(&active_origins, o) || has_origin(&still_origins, o))
                .collect();

            // Re-land post-barrier directories created over (or under) a pre-barrier directory
            // that this barrier just removed or renamed away, skipping any path blocked by a
            // still-live durable leaf in `final_ino` (either already on disk or about to be
            // landed by a remaining kept barrier).
            let deferred_snapshot = self.deferred_dirs.clone();
            for entry in &deferred_snapshot {
                if entry.id > cutoff
                    && !self.disk.dirs.contains(&entry.path)
                    && self.disk.dirs.contains(parent_of(&entry.path))
                    && !self.has_live_disk_leaf_ancestor_against(
                        &entry.path,
                        final_ino,
                        remaining_barriers,
                    )
                    && entry
                        .required_targets
                        .iter()
                        .all(|(t, tid)| self.disk_dir_ino.get(t) == Some(tid))
                {
                    self.clear_disk_leaf(&entry.path);
                    self.disk.dirs.insert(entry.path.clone());
                    self.disk_dir_ino.insert(entry.path.clone(), entry.id);
                }
            }
            for (d, id) in post_dirs {
                if !self.disk.dirs.contains(&d)
                    && self.disk.dirs.contains(parent_of(&d))
                    && !self.has_live_disk_leaf_ancestor_against(&d, final_ino, remaining_barriers)
                {
                    self.clear_disk_leaf(&d);
                    self.disk.dirs.insert(d.clone());
                    self.disk_dir_ino.insert(d, id);
                }
            }
        } else if b.id != 0 {
            self.synced.insert(b.id, b.bytes.clone());
            store_aliases(&mut self.disk.files, &self.disk_ino, b.id, &b.bytes);
            self.apply_disk_mtime(b.id, b.mtime);
        }
    }

    fn drain_barriers(&mut self) {
        if self.barriers.is_empty() {
            return;
        }
        let final_ino = self.ino.clone();
        let mut iter = std::mem::take(&mut self.barriers).into_iter();
        while let Some(b) = iter.next() {
            self.apply_barrier(b, &final_ino, iter.as_slice());
        }
        self.deferred_dirs.clear();
        self.prune();
    }

    fn drop_ordered_for(&mut self, id: u64, kept: &[u8]) -> bool {
        if self.barriers.is_empty() {
            return false;
        }
        let mut changed = false;
        let old = std::mem::take(&mut self.barriers);
        let mut next = Vec::with_capacity(old.len());
        for mut b in old {
            if b.dir.is_empty() && b.id == id {
                changed = true;
                continue;
            }
            if !changed && aliases_differ(&b.live.files, &b.ino, id, kept) {
                changed = true;
            }
            store_aliases(&mut b.live.files, &b.ino, id, kept);
            next.push(b);
        }
        self.barriers = next;
        changed
    }

    fn select_barrier(&mut self, keep: usize) {
        let final_ino = self.ino.clone();
        let mut bars = std::mem::take(&mut self.barriers);
        let keep = keep.min(bars.len());
        let last_kept_dir_cutoff = bars[..keep]
            .iter()
            .rev()
            .find(|b| !b.dir.is_empty())
            .map_or(0, |b| b.next_id);
        if keep < bars.len() {
            self.live = std::mem::replace(&mut bars[keep].live, MemTree::new());
            self.ino = std::mem::take(&mut bars[keep].ino);
            self.pending = std::mem::take(&mut bars[keep].pending);
            self.pending_exchanges = std::mem::take(&mut bars[keep].pending_exchanges);
            self.same_parent_origins = std::mem::take(&mut bars[keep].same_parent_origins);
            let mut floor_seq = bars[keep].next_seq.max(self.next_seq);
            for r in &self.pending {
                if r.seq >= floor_seq && r.seq < u64::MAX {
                    floor_seq = r.seq + 1;
                }
            }
            for e in &self.pending_exchanges {
                if e.seq >= floor_seq && e.seq < u64::MAX {
                    floor_seq = e.seq + 1;
                }
            }
            for o in &self.same_parent_origins {
                if o.seq >= floor_seq && o.seq < u64::MAX {
                    floor_seq = o.seq + 1;
                }
            }
            self.next_seq = if floor_seq == 0 { 1 } else { floor_seq };
        }
        bars.truncate(keep);
        let mut iter = bars.into_iter();
        while let Some(b) = iter.next() {
            self.apply_barrier(b, &final_ino, iter.as_slice());
        }
        // Any post-barrier deferred directory that was held back solely because of a dropped
        // barrier (not blocked by a live durable leaf in `self.disk`) can now land cleanly.
        let remaining = std::mem::take(&mut self.deferred_dirs);
        for entry in remaining {
            if entry.id > last_kept_dir_cutoff
                && !self.disk.dirs.contains(&entry.path)
                && self.disk.dirs.contains(parent_of(&entry.path))
                && !self.has_live_disk_leaf_ancestor_against(&entry.path, &final_ino, &[])
                && entry
                    .required_targets
                    .iter()
                    .all(|(t, tid)| self.disk_dir_ino.get(t) == Some(tid))
            {
                self.clear_disk_leaf(&entry.path);
                self.disk.dirs.insert(entry.path.clone());
                self.disk_dir_ino.insert(entry.path, entry.id);
            }
        }
    }

    fn prune(&mut self) {
        self.ino.retain(|k, _| self.live.has_entry(k));
        let mut held = BTreeSet::new();
        for &id in self.ino.values() {
            held.insert(id);
        }
        if !self.same_parent_origins.is_empty() {
            self.same_parent_origins
                .retain(|o| self.ino.get(&o.cur) == Some(&o.id));
        }
        let ino_held = held.len();
        for d in self.fds.iter().flatten() {
            held.insert(d.id);
        }
        self.has_unlinked_open = held.len() > ino_held;
        if !self.barriers.is_empty() {
            for &id in self.disk_ino.values() {
                held.insert(id);
            }
            for b in &self.barriers {
                for &id in b.ino.values() {
                    held.insert(id);
                }
                if b.id != 0 {
                    held.insert(b.id);
                }
            }
        }
        self.files_by_id.retain(|id, _| held.contains(id));
        self.synced.retain(|id, _| held.contains(id));
        self.diverged_inodes.retain(|id| held.contains(id));
        self.mtime_by_id.retain(|id, _| held.contains(id));
        self.disk_dir_ino.retain(|k, _| self.disk.dirs.contains(k));
        if !self.disk_mtime.is_empty() {
            let mut disk_held = BTreeSet::new();
            for &id in self.disk_ino.values() {
                disk_held.insert(id);
            }
            for &id in self.disk_link_ino.values() {
                disk_held.insert(id);
            }
            for &id in self.disk_dir_ino.values() {
                disk_held.insert(id);
            }
            self.disk_mtime
                .retain(|id, _| held.contains(id) || disk_held.contains(id));
        }
    }

    fn dirty_disk_inodes(&self) -> BTreeMap<u64, Vec<String>> {
        let mut by_ino: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for k in self.disk.files.keys() {
            let id = self.disk_ino.get(k).copied().unwrap_or(0);
            if id != 0 {
                by_ino.entry(id).or_default().push(k.clone());
            }
        }
        by_ino
    }

    fn live_bytes_of(&self, k: &str, id: u64) -> Option<Vec<u8>> {
        if id != 0 && self.ino.get(k) == Some(&id) {
            return Some(self.live.files.get(k).cloned().unwrap_or_default());
        }
        self.key_of_ino(id)
            .map(|n| self.live.files.get(&n).cloned().unwrap_or_default())
    }

    fn dirty_base(&self, k: &str, cur: &[u8]) -> Option<Vec<u8>> {
        match self.disk.files.get(k) {
            Some(base) => {
                if cur == base.as_slice() {
                    None
                } else {
                    Some(base.clone())
                }
            }
            None => {
                if !cur.is_empty() {
                    Some(Vec::new())
                } else {
                    None
                }
            }
        }
    }

    fn finish_crash(&mut self) {
        self.live = self.disk.clone();
        self.ino = self.disk_ino.clone();
        self.synced.clear();
        for (k, &id) in &self.disk_ino {
            let bytes = self.disk.files.get(k).cloned().unwrap_or_default();
            self.synced.insert(id, bytes);
        }
        self.files_by_id.clear();
        self.diverged_inodes.clear();
        for (k, &id) in &self.ino {
            let bytes = self.disk.files.get(k).cloned().unwrap_or_default();
            if let Some(prev) = self.files_by_id.get(&id) {
                if prev != &bytes {
                    self.diverged_inodes.insert(id);
                }
            } else {
                self.files_by_id.insert(id, bytes);
            }
        }
        self.disk_dir_ino.retain(|k, _| self.disk.dirs.contains(k));
        let dirs: Vec<String> = self.live.dirs.iter().cloned().collect();
        for d in dirs {
            if let Some(&did) = self.disk_dir_ino.get(&d) {
                self.ino.insert(d, did);
            } else {
                let did = self.bind(&d);
                self.disk_dir_ino.insert(d, did);
            }
        }
        self.disk_link_ino
            .retain(|k, _| self.disk.links.contains_key(k));
        let links: Vec<String> = self.live.links.keys().cloned().collect();
        for k in links {
            if let Some(&lid) = self.disk_link_ino.get(&k) {
                self.ino.insert(k, lid);
            } else {
                let lid = self.bind(&k);
                self.disk_link_ino.insert(k, lid);
            }
        }
        if !self.disk_mtime.is_empty() {
            let kept_mtime: BTreeSet<u64> = self.ino.values().copied().collect();
            self.disk_mtime.retain(|id, _| kept_mtime.contains(id));
        }
        self.mtime_by_id = self.disk_mtime.clone();
        self.barriers.clear();
        self.deferred_dirs.clear();
        self.pending.clear();
        self.pending_exchanges.clear();
        self.same_parent_origins.clear();
        self.fds.clear();
        self.free_fds.clear();
        self.has_unlinked_open = false;
        self.ranges.clear();
        self.cut_at = 0;
        self.cut_hit = false;
        self.edges = 0;
    }
}

/// Deterministic crash-consistency cut sweep over every mutating edge of `workload`.
///
/// 1. Runs `workload` uncut on a fresh `SimFs::new(faults)` to count mutating edges `N`.
/// 2. Replays a post-completion crash for every seed in `crash_seeds` (catching unsynced writes
///    or directory entries even after `workload` returned `Ok(())`).
/// 3. For every `(edge in 1..=N, before in [true, false], seed in crash_seeds)`, replays `workload`
///    with `arm_cut(edge, before)`, crashes with `seed`, and verifies `check_recovered(&mut fs)`.
pub fn run_cut_sweep<W, C>(
    faults: SimFsFaults,
    crash_seeds: &[u64],
    mut workload: W,
    mut check_recovered: C,
) -> CutSweepResult
where
    W: FnMut(&mut SimFs) -> SimResult<()>,
    C: FnMut(&mut SimFs) -> Result<(), String>,
{
    let mut base_fs = SimFs::new(faults);
    base_fs.arm_cut(0, false);
    if let Err(err) = workload(&mut base_fs) {
        return CutSweepResult {
            passed: false,
            baseline_ok: false,
            edges: 0,
            checks: 0,
            first_failure: Some((0, false, 0, format!("baseline failed: {err}"))),
        };
    }

    let (edges, _) = base_fs.cut_state();
    let mut checks: u64 = 0;
    let mut passed = true;
    let mut first_failure: Option<(u64, bool, u64, String)> = None;

    // Post-completion crashes: even a successful run must survive power loss.
    for &seed in crash_seeds {
        checks += 1;
        let mut fs = SimFs::new(faults);
        fs.arm_cut(0, false);
        match workload(&mut fs) {
            Err(err) => {
                passed = false;
                if first_failure.is_none() {
                    first_failure = Some((
                        0,
                        true,
                        seed,
                        format!("post-completion replay failed: {err}"),
                    ));
                }
            }
            Ok(()) => {
                fs.crash(seed);
                if let Err(msg) = check_recovered(&mut fs) {
                    passed = false;
                    if first_failure.is_none() {
                        first_failure = Some((0, true, seed, msg));
                    }
                }
            }
        }
    }

    // Per-edge before/after cuts across every crash seed.
    for edge in 1..=edges {
        for before in [true, false] {
            for &seed in crash_seeds {
                checks += 1;
                let mut fs = SimFs::new(faults);
                fs.arm_cut(edge, before);
                let _ = workload(&mut fs);
                let (_, hit) = fs.cut_state();
                if !hit {
                    passed = false;
                    if first_failure.is_none() {
                        first_failure = Some((
                            edge,
                            before,
                            seed,
                            format!("armed cut at edge {edge} (before={before}) did not fire"),
                        ));
                    }
                } else {
                    fs.crash(seed);
                    if let Err(msg) = check_recovered(&mut fs) {
                        passed = false;
                        if first_failure.is_none() {
                            first_failure = Some((edge, before, seed, msg));
                        }
                    }
                }
            }
        }
    }

    CutSweepResult {
        passed,
        baseline_ok: true,
        edges,
        checks,
        first_failure,
    }
}

// =============================================================================
// Crash cut engine (exact 6 modes from std/sim/fs.blood)
// =============================================================================

fn simfs_append_span(out: &mut Vec<u8>, src: &[u8], lo: usize, hi: usize) {
    let have = src.len().min(hi);
    if lo < have {
        out.extend_from_slice(&src[lo..have]);
    }
    let start = have.max(lo);
    if hi > start {
        out.resize(out.len() + (hi - start), 0);
    }
}

fn simfs_first_diff(base: &[u8], cur: &[u8], lo: usize, hi: usize) -> usize {
    let mut i = lo;
    while i < hi {
        let b = base.get(i).copied().unwrap_or(0);
        let c = cur.get(i).copied().unwrap_or(0);
        if b != c {
            return i;
        }
        i += 1;
    }
    hi
}

/// Exact 6-mode crash-cut model shared by [`SimFs::crash`] and [`SimFs::crash_from`]:
/// - `0`: keep durable `base` (choice `0` = healthy/minimal)
/// - `1`: land whole `cur`
/// - `2`: prefix tear at `[first_diff..=cur.len()]` over `base` tail
/// - `3`: random 512 B sector subset of differing sectors
/// - `4` (when `subsector_tear == true`): pick one differing 512 B sector and tear mid-sector at
///   `first + 1..hi` when `span > 1` (or `hi` when `span == 1`)
/// - last mode (when `cur.len() > base.len()`): zero-extend `base` to `cur.len()`
fn simfs_cut_with<F: FnMut(u64) -> u64>(
    base: Vec<u8>,
    cur: Vec<u8>,
    subsector_tear: bool,
    mut pick: F,
) -> Vec<u8> {
    let n_modes = 4u64 + u64::from(subsector_tear) + u64::from(cur.len() > base.len());
    let mode = pick(n_modes);
    if mode == 0 {
        return base;
    }
    if mode == 1 {
        return cur;
    }
    if mode == 2 {
        let p = simfs_first_diff(&base, &cur, 0, base.len().min(cur.len()));
        let k = p + (pick((cur.len() - p) as u64 + 1) as usize);
        let mut out = cur[..k].to_vec();
        if k < base.len() {
            out.extend_from_slice(&base[k..]);
        }
        return out;
    }
    if mode == 3 {
        let out_len = if base.len() == cur.len() || base.is_empty() || pick(2) == 1 {
            cur.len()
        } else {
            base.len()
        };
        let scan = out_len.min(cur.len());
        let mut out = Vec::with_capacity(out_len);
        let mut lo = 0usize;
        while lo < out_len {
            let hi = (lo + SIMFS_SECTOR).min(out_len);
            let cmp_hi = hi.min(scan);
            let take =
                lo < cmp_hi && simfs_first_diff(&base, &cur, lo, cmp_hi) < cmp_hi && pick(2) == 1;
            if !take {
                simfs_append_span(&mut out, &base, lo, hi);
            } else if cur.len() < hi && cur.len() < base.len() {
                let mid = cur.len().max(lo);
                simfs_append_span(&mut out, &cur, lo, mid);
                simfs_append_span(&mut out, &base, mid, hi);
            } else {
                simfs_append_span(&mut out, &cur, lo, hi);
            }
            lo += SIMFS_SECTOR;
        }
        return out;
    }
    if subsector_tear && mode == 4 {
        let mut diff = Vec::new();
        let mut off = 0usize;
        while off < cur.len() {
            let hi = (off + SIMFS_SECTOR).min(cur.len());
            if simfs_first_diff(&base, &cur, off, hi) < hi {
                diff.push(off);
            }
            off += SIMFS_SECTOR;
        }
        if diff.is_empty() {
            return base;
        }
        let lo = diff[pick(diff.len() as u64) as usize];
        let hi = (lo + SIMFS_SECTOR).min(cur.len());
        let first = simfs_first_diff(&base, &cur, lo, hi);
        let span = hi - first;
        let cut = if span > 1 {
            first + 1 + (pick((span - 1) as u64) as usize)
        } else {
            hi
        };
        let out_len = base.len().max(cur.len());
        let mut out = Vec::with_capacity(out_len);
        simfs_append_span(&mut out, &base, 0, lo);
        simfs_append_span(&mut out, &cur, lo, cut);
        simfs_append_span(&mut out, &base, cut, out_len);
        return out;
    }
    let mut out = base;
    if cur.len() > out.len() {
        out.resize(cur.len(), 0);
    }
    out
}

fn simfs_cut(base: Vec<u8>, cur: Vec<u8>, mut st: u64, subsector_tear: bool) -> Vec<u8> {
    simfs_cut_with(base, cur, subsector_tear, |n| {
        let v = st;
        st = mix64(st.wrapping_add(SIMFS_MIX));
        v % n
    })
}

// =============================================================================
// Path resolution, MemTree helpers, range locks, and misc utilities
// =============================================================================

fn cut_error() -> SimIoError {
    SimIoError::new(SimIoKind::Other, "power-loss cut")
}

fn check_no_nul(path: &str) -> SimResult<()> {
    if path.as_bytes().contains(&0) {
        Err(SimIoError::new(SimIoKind::InvalidInput, path))
    } else {
        Ok(())
    }
}

fn check_path_non_empty(path: &str) -> SimResult<()> {
    if path.is_empty() {
        return Err(SimIoError::new(SimIoKind::NotFound, path));
    }
    check_no_nul(path)
}

fn has_trailing_slash(path: &str) -> bool {
    let b = path.as_bytes();
    if b.is_empty() || b[b.len() - 1] != b'/' {
        return false;
    }
    let mut end = b.len();
    while end > 0 && b[end - 1] == b'/' {
        end -= 1;
    }
    end > 0
}

fn path_needs_dir(path: &str) -> bool {
    let b = path.as_bytes();
    if b.is_empty() {
        return false;
    }
    b[b.len() - 1] == b'/' || (b.len() > 1 && b[b.len() - 1] == b'.' && b[b.len() - 2] == b'/')
}

fn is_root(p: &str) -> bool {
    p == "/"
}

fn parent_of(p: &str) -> &str {
    if p == "/" {
        return "/";
    }
    match p.rfind('/') {
        Some(0) | None => "/",
        Some(pos) => &p[..pos],
    }
}

fn file_name_of(p: &str) -> Option<&str> {
    if p == "/" || p.is_empty() {
        return None;
    }
    match p.rfind('/') {
        Some(pos) if pos + 1 < p.len() => Some(&p[pos + 1..]),
        None => Some(p),
        _ => None,
    }
}

fn mem_tree_under(key: &str, dir: &str) -> bool {
    if dir == "/" {
        key.len() > 1 && key.starts_with('/')
    } else {
        key.len() > dir.len() && key.starts_with(dir) && key.as_bytes()[dir.len()] == b'/'
    }
}

fn simfs_under(k: &str, dir: &str) -> bool {
    k == dir || mem_tree_under(k, dir)
}

fn mem_tree_moved(k: &str, from: &str, to: &str) -> String {
    format!("{to}{}", &k[from.len()..])
}

fn join_abs(parts: &[String]) -> String {
    if parts.is_empty() {
        return "/".to_owned();
    }
    let total_len: usize = parts.iter().map(|s| s.len() + 1).sum();
    let mut out = String::with_capacity(total_len);
    for p in parts {
        out.push('/');
        out.push_str(p);
    }
    out
}

fn push_segments_rev(queue: &mut Vec<String>, path: &str) {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for seg in segs.into_iter().rev() {
        queue.push(seg.to_owned());
    }
}

fn next_non_dot_is_parent(queue: &[String]) -> bool {
    for seg in queue.iter().rev() {
        if seg.is_empty() || seg == "." {
            continue;
        }
        return seg == "..";
    }
    false
}

/// Symlink-aware POSIX path resolution anchored at `"/"`.
///
/// Rejects `..` across missing or non-directory components and fails with [`SimIoKind::Loop`]
/// after [`MAX_SYMLINKS`] expansions.
fn mem_tree_resolve(tree: &MemTree, raw_path: &str) -> SimResult<String> {
    check_path_non_empty(raw_path)?;
    let mut queue = Vec::new();
    push_segments_rev(&mut queue, raw_path);
    let mut resolved: Vec<String> = Vec::new();
    let mut hops: usize = 0;
    let mut need_dir = path_needs_dir(raw_path);
    let mut missing = false;

    while let Some(seg) = queue.pop() {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(seg);
        let cand = join_abs(&resolved);
        if missing {
            if next_non_dot_is_parent(&queue) {
                return Err(SimIoError::new(SimIoKind::NotFound, raw_path));
            }
            continue;
        }
        if tree.files.contains_key(parent_of(&cand)) {
            return Err(SimIoError::new(SimIoKind::NotADirectory, raw_path));
        }
        if let Some(target) = tree.links.get(&cand) {
            if target.as_bytes().contains(&0) {
                return Err(SimIoError::new(SimIoKind::InvalidInput, raw_path));
            }
            if hops >= MAX_SYMLINKS {
                return Err(SimIoError::new(SimIoKind::Loop, raw_path));
            }
            hops += 1;
            if queue.is_empty() && path_needs_dir(target) {
                need_dir = true;
            }
            if target.starts_with('/') {
                resolved.clear();
            } else {
                resolved.pop();
            }
            push_segments_rev(&mut queue, target);
        } else if !queue.is_empty() {
            if tree.files.contains_key(&cand) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, raw_path));
            }
            if !tree.dirs.contains(&cand) {
                if next_non_dot_is_parent(&queue) {
                    return Err(SimIoError::new(SimIoKind::NotFound, raw_path));
                }
                missing = true;
            }
        }
    }

    let fin = join_abs(&resolved);
    if need_dir && !missing && tree.files.contains_key(&fin) {
        return Err(SimIoError::new(SimIoKind::NotADirectory, raw_path));
    }
    Ok(fin)
}

/// Walk `raw_path` resolving every intermediate component (following intermediate symlinks and
/// enforcing directory traversal), without expanding a symlink at the final component.
fn mem_tree_walk_nofollow(
    tree: &MemTree,
    raw_path: &str,
    require_dir_if_slash: bool,
) -> SimResult<String> {
    check_path_non_empty(raw_path)?;
    let mut queue = Vec::new();
    push_segments_rev(&mut queue, raw_path);
    let mut resolved: Vec<String> = Vec::new();
    let mut hops: usize = 0;
    let mut ended_in_dot = false;

    while let Some(seg) = queue.pop() {
        if seg.is_empty() {
            continue;
        }
        if seg == "." {
            let cur = join_abs(&resolved);
            require_dir_step(tree, raw_path, &cur)?;
            ended_in_dot = true;
            continue;
        }
        if seg == ".." {
            let cur = join_abs(&resolved);
            require_dir_step(tree, raw_path, &cur)?;
            resolved.pop();
            ended_in_dot = true;
            continue;
        }
        // Verify current directory before stepping into `seg`.
        if !resolved.is_empty() {
            let cur = join_abs(&resolved);
            require_dir_step(tree, raw_path, &cur)?;
        }
        resolved.push(seg);
        ended_in_dot = false;

        if !queue.is_empty() {
            let cand = join_abs(&resolved);
            if let Some(target) = tree.links.get(&cand) {
                if target.as_bytes().contains(&0) {
                    return Err(SimIoError::new(SimIoKind::InvalidInput, raw_path));
                }
                if hops >= MAX_SYMLINKS {
                    return Err(SimIoError::new(SimIoKind::Loop, raw_path));
                }
                hops += 1;
                if target.starts_with('/') {
                    resolved.clear();
                } else {
                    resolved.pop();
                }
                push_segments_rev(&mut queue, target);
            } else {
                require_dir_step(tree, raw_path, &cand)?;
            }
        }
    }

    let fin = join_abs(&resolved);
    if ((require_dir_if_slash && has_trailing_slash(raw_path)) || ended_in_dot)
        && (tree.files.contains_key(&fin) || (ended_in_dot && tree.links.contains_key(&fin)))
    {
        return Err(SimIoError::new(SimIoKind::NotADirectory, raw_path));
    }
    Ok(fin)
}

fn require_dir_step(tree: &MemTree, raw_path: &str, cur: &str) -> SimResult<()> {
    if tree.dirs.contains(cur) {
        Ok(())
    } else if tree.files.contains_key(cur) || tree.links.contains_key(cur) {
        Err(SimIoError::new(SimIoKind::NotADirectory, raw_path))
    } else {
        Err(SimIoError::new(SimIoKind::NotFound, raw_path))
    }
}

fn require_parent(tree: &MemTree, raw_path: &str, norm: &str) -> SimResult<()> {
    let parent = parent_of(norm);
    if tree.files.contains_key(parent) || tree.links.contains_key(parent) {
        Err(SimIoError::new(SimIoKind::NotADirectory, raw_path))
    } else if !tree.dirs.contains(parent) {
        Err(SimIoError::new(SimIoKind::NotFound, raw_path))
    } else {
        Ok(())
    }
}

fn mem_tree_symlink_path(tree: &MemTree, link_path: &str, target: &str) -> SimResult<String> {
    if target.is_empty() || link_path.is_empty() {
        return Err(SimIoError::new(SimIoKind::NotFound, link_path));
    }
    if target.as_bytes().contains(&0) {
        return Err(SimIoError::new(SimIoKind::InvalidInput, link_path));
    }
    let p = mem_tree_walk_nofollow(tree, link_path, true)?;
    if has_trailing_slash(link_path) {
        if tree.dirs.contains(&p) {
            return Err(SimIoError::new(SimIoKind::AlreadyExists, link_path));
        }
        return Err(SimIoError::new(SimIoKind::NotADirectory, link_path));
    }
    if tree.has_entry(&p) {
        return Err(SimIoError::new(SimIoKind::AlreadyExists, link_path));
    }
    require_parent(tree, link_path, &p)?;
    Ok(p)
}

fn mem_tree_make_dir_all(tree: &mut MemTree, raw_path: &str) -> SimResult<Vec<String>> {
    check_path_non_empty(raw_path)?;
    // Validate lexical `.` / `..` segments against existing non-dir entries.
    let mut segs: Vec<String> = Vec::new();
    for seg in raw_path.split('/').filter(|s| !s.is_empty()) {
        if seg == "." {
            let cur = join_abs(&segs);
            if tree.files.contains_key(&cur) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, raw_path));
            }
        } else if seg == ".." {
            let cur = join_abs(&segs);
            if tree.files.contains_key(&cur) || tree.links.contains_key(&cur) {
                return Err(SimIoError::new(SimIoKind::NotADirectory, raw_path));
            }
            segs.pop();
        } else {
            segs.push(seg.to_owned());
        }
    }

    let mut created = Vec::new();
    let mut prefix: Vec<String> = Vec::new();
    let last_idx = segs.len().saturating_sub(1);
    for (idx, seg) in segs.into_iter().enumerate() {
        prefix.push(seg);
        let cur = join_abs(&prefix);
        if tree.dirs.contains(&cur) {
            continue;
        }
        if tree.links.contains_key(&cur) {
            // Follow symlink to verify it points to a directory.
            let target = mem_tree_resolve(tree, &cur)?;
            if tree.dirs.contains(&target) {
                prefix = target
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                continue;
            }
            return Err(SimIoError::new(
                if idx == last_idx {
                    SimIoKind::AlreadyExists
                } else {
                    SimIoKind::NotADirectory
                },
                raw_path,
            ));
        }
        if tree.files.contains_key(&cur) {
            return Err(SimIoError::new(
                if idx == last_idx {
                    SimIoKind::AlreadyExists
                } else {
                    SimIoKind::NotADirectory
                },
                raw_path,
            ));
        }
        tree.dirs.insert(cur.clone());
        created.push(cur);
    }
    Ok(created)
}

fn mem_tree_rename_leaf(
    tree: &mut MemTree,
    f: &str,
    t: &str,
    raw_from: &str,
    raw_to: &str,
) -> SimResult<()> {
    require_parent(tree, raw_to, t)?;
    let dst_dir = tree.dirs.contains(t);
    if dst_dir || f == t {
        if !tree.files.contains_key(f) && !tree.links.contains_key(f) {
            return Err(SimIoError::new(SimIoKind::NotFound, raw_from));
        }
        if dst_dir {
            return Err(SimIoError::new(SimIoKind::IsADirectory, raw_to));
        }
        return Ok(());
    }
    if has_trailing_slash(raw_to) {
        return Err(SimIoError::new(SimIoKind::NotADirectory, raw_to));
    }
    if let Some(data) = tree.files.remove(f) {
        tree.links.remove(t);
        tree.files.insert(t.to_owned(), data);
        Ok(())
    } else if let Some(target) = tree.links.remove(f) {
        tree.files.remove(t);
        tree.links.insert(t.to_owned(), target);
        Ok(())
    } else {
        Err(SimIoError::new(SimIoKind::NotFound, raw_from))
    }
}

struct MemTreeSnap {
    dirs: Vec<String>,
    files: Vec<(String, Vec<u8>)>,
    links: Vec<(String, String)>,
}

fn mem_tree_exchange_paths(tree: &MemTree, a: &str, b: &str) -> SimResult<(String, String)> {
    check_no_nul(a)?;
    check_no_nul(b)?;
    let f = mem_tree_walk_nofollow(tree, a, true)?;
    let t = mem_tree_walk_nofollow(tree, b, true)?;
    if !tree.has_entry(&f) {
        return Err(SimIoError::new(SimIoKind::NotFound, a));
    }
    if !tree.has_entry(&t) {
        return Err(SimIoError::new(SimIoKind::NotFound, b));
    }
    if is_root(&f) {
        return Err(SimIoError::new(SimIoKind::InvalidInput, a));
    }
    if is_root(&t) {
        return Err(SimIoError::new(SimIoKind::InvalidInput, b));
    }
    if f != t {
        if mem_tree_under(&t, &f) {
            return Err(SimIoError::new(SimIoKind::InvalidInput, b));
        }
        if mem_tree_under(&f, &t) {
            return Err(SimIoError::new(SimIoKind::InvalidInput, a));
        }
    }
    Ok((f, t))
}

fn mem_tree_take_snap(tree: &mut MemTree, root: &str, is_dir: bool) -> MemTreeSnap {
    if !is_dir {
        let mut files = Vec::new();
        let mut links = Vec::new();
        if let Some(data) = tree.files.remove(root) {
            files.push((root.to_owned(), data));
        } else if let Some(target) = tree.links.remove(root) {
            links.push((root.to_owned(), target));
        }
        return MemTreeSnap {
            dirs: Vec::new(),
            files,
            links,
        };
    }
    let dirs: Vec<String> = tree
        .dirs
        .iter()
        .filter(|k| simfs_under(k, root))
        .cloned()
        .collect();
    for k in &dirs {
        tree.dirs.remove(k);
    }
    let fks: Vec<String> = tree
        .files
        .keys()
        .filter(|k| simfs_under(k, root))
        .cloned()
        .collect();
    let mut files = Vec::with_capacity(fks.len());
    for k in fks {
        if let Some(data) = tree.files.remove(&k) {
            files.push((k, data));
        }
    }
    let lks: Vec<String> = tree
        .links
        .keys()
        .filter(|k| simfs_under(k, root))
        .cloned()
        .collect();
    let mut links = Vec::with_capacity(lks.len());
    for k in lks {
        if let Some(target) = tree.links.remove(&k) {
            links.push((k, target));
        }
    }
    MemTreeSnap { dirs, files, links }
}

fn mem_tree_put_snap(tree: &mut MemTree, snap: MemTreeSnap, src: &str, dst: &str) {
    for k in snap.dirs {
        tree.dirs.insert(mem_tree_moved(&k, src, dst));
    }
    for (k, data) in snap.files {
        tree.files.insert(mem_tree_moved(&k, src, dst), data);
    }
    for (k, target) in snap.links {
        tree.links.insert(mem_tree_moved(&k, src, dst), target);
    }
}

fn mem_tree_swap_checked(tree: &mut MemTree, f: &str, t: &str, f_is_dir: bool, t_is_dir: bool) {
    let sf = mem_tree_take_snap(tree, f, f_is_dir);
    let st = mem_tree_take_snap(tree, t, t_is_dir);
    mem_tree_put_snap(tree, sf, f, t);
    mem_tree_put_snap(tree, st, t, f);
}

fn mem_tree_take_ino(
    ino: &mut BTreeMap<String, u64>,
    root: &str,
    is_dir: bool,
) -> Vec<(String, u64)> {
    if !is_dir {
        return ino
            .remove(root)
            .map(|id| vec![(root.to_owned(), id)])
            .unwrap_or_default();
    }
    let matched: Vec<String> = ino
        .keys()
        .filter(|k| simfs_under(k, root))
        .cloned()
        .collect();
    let mut out = Vec::with_capacity(matched.len());
    for k in matched {
        if let Some(id) = ino.remove(&k) {
            out.push((k, id));
        }
    }
    out
}

fn mem_tree_exchange_ino(
    ino: &mut BTreeMap<String, u64>,
    f: &str,
    t: &str,
    f_is_dir: bool,
    t_is_dir: bool,
) {
    let fi = mem_tree_take_ino(ino, f, f_is_dir);
    let ti = mem_tree_take_ino(ino, t, t_is_dir);
    for (k, id) in fi {
        ino.insert(mem_tree_moved(&k, f, t), id);
    }
    for (k, id) in ti {
        ino.insert(mem_tree_moved(&k, t, f), id);
    }
}

fn fd_slot(fd: i32) -> Option<usize> {
    if fd < 3 {
        None
    } else {
        Some((fd - 3) as usize)
    }
}

fn has_ino(m: &BTreeMap<String, u64>, id: u64) -> bool {
    m.values().any(|&v| v == id)
}

fn store_mtime(mtimes: &mut BTreeMap<u64, i64>, id: u64, ns: i64) {
    if ns == 0 {
        mtimes.remove(&id);
    } else {
        mtimes.insert(id, ns);
    }
}

fn store_aliases(
    files: &mut BTreeMap<String, Vec<u8>>,
    ino: &BTreeMap<String, u64>,
    id: u64,
    bytes: &[u8],
) {
    for (k, &v) in ino {
        if v == id {
            if let Some(buf) = files.get_mut(k) {
                buf.clear();
                buf.extend_from_slice(bytes);
            }
        }
    }
}

fn aliases_differ(
    files: &BTreeMap<String, Vec<u8>>,
    ino: &BTreeMap<String, u64>,
    id: u64,
    bytes: &[u8],
) -> bool {
    for (k, &v) in ino {
        if v == id {
            if let Some(cur) = files.get(k) {
                if cur.as_slice() != bytes {
                    return true;
                }
            }
        }
    }
    false
}

fn patch_bytes(cur: &mut Vec<u8>, at: usize, chunk: &[u8]) {
    let old_len = cur.len();
    if at > old_len {
        cur.reserve((at - old_len) + chunk.len());
        cur.resize(at, 0);
        cur.extend_from_slice(chunk);
        return;
    }
    let overlap = (old_len - at).min(chunk.len());
    if overlap > 0 {
        cur[at..at + overlap].copy_from_slice(&chunk[..overlap]);
    }
    if overlap < chunk.len() {
        cur.extend_from_slice(&chunk[overlap..]);
    }
}

fn ranges_overlap(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> bool {
    a_start < b_start + b_len && b_start < a_start + a_len
}

fn subtract_range(
    ranges: Vec<SimRangeLock>,
    slot: usize,
    id: u64,
    start: u64,
    len: u64,
) -> Vec<SimRangeLock> {
    let end = start + len;
    let mut kept = Vec::with_capacity(ranges.len());
    for r in ranges {
        if r.slot != slot || r.id != id || !ranges_overlap(r.start, r.len, start, len) {
            kept.push(r);
        } else {
            let r_end = r.start + r.len;
            if r.start < start {
                kept.push(SimRangeLock {
                    slot,
                    id,
                    start: r.start,
                    len: start - r.start,
                    exclusive: r.exclusive,
                });
            }
            if r_end > end {
                kept.push(SimRangeLock {
                    slot,
                    id,
                    start: end,
                    len: r_end - end,
                    exclusive: r.exclusive,
                });
            }
        }
    }
    kept
}

fn has_rename(rs: &[SimRename], target: &SimRename) -> bool {
    rs.iter().any(|r| {
        if target.seq != 0 || r.seq != 0 {
            r.seq == target.seq
        } else {
            r.id == target.id && r.from == target.from
        }
    })
}

fn has_exchange(exs: &[SimExchange], target: &SimExchange) -> bool {
    exs.iter().any(|e| {
        if target.seq != 0 || e.seq != 0 {
            e.seq == target.seq
        } else {
            e.id_a == target.id_a
                && e.id_b == target.id_b
                && e.dir_a == target.dir_a
                && e.dir_b == target.dir_b
        }
    })
}

fn has_origin(xs: &[SimOrigin], target: &SimOrigin) -> bool {
    xs.iter().any(|o| {
        if target.seq != 0 || o.seq != 0 {
            o.seq == target.seq
        } else {
            o.id == target.id && o.from == target.from
        }
    })
}

fn origin_in_renames(xs: &[SimOrigin], target: &SimRename) -> bool {
    xs.iter().any(|o| {
        if target.seq != 0 || o.seq != 0 {
            o.seq == target.seq
        } else {
            o.id == target.id && o.from == target.from
        }
    })
}
