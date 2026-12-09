//! Event-driven wall configuration file watcher backed by [`term_session::fs_watch::PathWatcher`],
//! with zero timers and zero polling (`t120`).
//!
//! Watches one or more config paths (e.g. `~/.config/glyph3d/config.toml` and `launch_config.toml`),
//! handling in-place saves, atomic-rename saves (`vim` / editors), late creation of missing files
//! or parent directories, symlink atomic replacement, and file removal. Compares file contents
//! against the last observed snapshot so unrelated sibling-file churn never wakes the wall, and
//! shuts down cleanly on [`Drop`].

use std::path::PathBuf;
use std::sync::Arc;

use term_session::fs_watch::PathWatcher;

/// Background event-driven watcher over one or more configuration file paths.
/// Dropping this handle wakes the kernel wait via a self-pipe and joins the watcher thread.
pub struct ConfigWatcher {
    _inner: PathWatcher,
}

impl ConfigWatcher {
    /// Start watching `paths` and invoke `on_change` whenever any watched config file is created,
    /// modified, replaced, or removed. Returns `None` if `paths` is empty or the OS watcher could
    /// not be initialized (logging a single warning).
    pub fn start(paths: Vec<PathBuf>, on_change: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
        PathWatcher::start("wall-config-watch", paths, on_change)
            .map(|inner| Self { _inner: inner })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("g3d-cfgwatch-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn config_watcher_fires_on_inplace_atomic_rename_delete_and_ignores_siblings() {
        let dir = Scratch::new("edits");
        let cfg = dir.0.join("config.toml");
        let sibling = dir.0.join("unrelated.tmp");
        fs::write(&cfg, "[wall]\nagent_teams = true\n").unwrap();

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = ConfigWatcher::start(
            vec![cfg.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("config watcher should start");

        // 1. Sibling file churn must NOT trigger a reload.
        fs::write(&sibling, "noise\n").unwrap();
        fs::remove_file(&sibling).unwrap();

        // 2. In-place save triggers immediately.
        fs::write(&cfg, "[wall]\nagent_teams = false\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("in-place save should wake watcher");
        assert!(
            rx.try_recv().is_err(),
            "sibling churn + single edit must emit only one event"
        );

        // 3. Atomic rename save (vim/editor style) triggers immediately.
        let staged = dir.0.join(".config.toml.swp");
        fs::write(&staged, "[wall]\ngroup_nest_depth = 5\n").unwrap();
        fs::rename(&staged, &cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename should wake watcher");

        // 4. Deleting the config file triggers immediately (so defaults restore).
        fs::remove_file(&cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("delete should wake watcher");

        drop(watcher);
    }

    #[test]
    fn config_watcher_detects_late_directory_and_file_creation() {
        let dir = Scratch::new("late");
        let nested_cfg = dir.0.join("glyph3d/config.toml");

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = ConfigWatcher::start(
            vec![nested_cfg.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("watcher should start even when parent dir does not exist");

        // Create parent dir and write config file while watcher is already running.
        fs::create_dir_all(nested_cfg.parent().unwrap()).unwrap();
        fs::write(&nested_cfg, "[wall]\nagent_teams = false\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("late dir + file creation should wake watcher");

        // Subsequent in-place edit on the newly created file must also fire.
        fs::write(&nested_cfg, "[wall]\nagent_teams = true\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("edit after late creation should wake watcher");

        drop(watcher);
    }

    #[test]
    fn config_watcher_rearms_on_symlink_atomic_replace_while_old_inode_is_held_open() {
        let dir = Scratch::new("symlink");
        let dotfiles = dir.0.join("dotfiles");
        let cfg_dir = dir.0.join("cfg");
        fs::create_dir_all(&dotfiles).unwrap();
        fs::create_dir_all(&cfg_dir).unwrap();

        let real_cfg = dotfiles.join("config.toml");
        let link_cfg = cfg_dir.join("config.toml");
        fs::write(&real_cfg, "[wall]\nagent_teams = true\n").unwrap();
        std::os::unix::fs::symlink(&real_cfg, &link_cfg).unwrap();

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = ConfigWatcher::start(
            vec![link_cfg.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("config watcher should start on symlinked config");

        // Hold an open file descriptor on the original target inode so Linux keeps the old inode
        // alive across atomic rename (`IN_ATTRIB` rather than `IN_DELETE_SELF`/`IN_IGNORED`).
        let _held_old_inode = fs::File::open(&real_cfg).unwrap();

        // 1. Atomic replace of symlink target triggers reload AND re-arms onto the new inode.
        let staged1 = dotfiles.join(".config.toml.tmp1");
        fs::write(&staged1, "[wall]\nagent_teams = false\n").unwrap();
        fs::rename(&staged1, &real_cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("first atomic replace of symlink target must wake watcher");

        // 2. Subsequent in-place edit on the NEW inode MUST still wake the watcher while the first
        //    old inode is still held open!
        fs::write(&real_cfg, "[wall]\ngroup_nest_depth = 6\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("subsequent edit on replaced symlink target must still wake watcher");

        drop(_held_old_inode);
        drop(watcher);
    }
}
