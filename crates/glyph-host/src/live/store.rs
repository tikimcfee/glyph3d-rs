//! The live directory: the guest sources Stage loads at boot.
//!
//! `live/` sits beside `stage.json`, one `<name>.rs` per kept guest, plus an optional
//! `state.json` storing only non-default process overrides (`enabled: false`, `muted_hooks`,
//! `priority`) so `<name>.rs` files remain pure Rust source.
//!
//! Plain files, no Relax: a Stage built by rustc lists the same directory.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use glyph_port::{validate_live_name, MAX_LIVE_SOURCE_BYTES};
use serde::{Deserialize, Serialize};

/// The directory name beside `stage.json`.
pub const LIVE_DIR_NAME: &str = "live";
/// Optional process-state override file beside `live/*.rs`.
pub const LIVE_STATE_FILE: &str = "state.json";
/// Upper bound on `live/state.json` size (`128 KiB`).
const MAX_LIVE_STATE_BYTES: u64 = 128 * 1024;

const fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
const fn is_true(v: &bool) -> bool {
    *v
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
const fn is_zero(v: &i32) -> bool {
    *v == 0
}

/// Persisted non-default lifecycle overrides for one kept resident program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramStateOverride {
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub muted_hooks: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub priority: i32,
}

impl Default for ProgramStateOverride {
    fn default() -> Self {
        Self {
            enabled: true,
            muted_hooks: Vec::new(),
            priority: 0,
        }
    }
}

impl ProgramStateOverride {
    /// True when all fields are at their default values (no entry needed in `state.json`).
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.enabled && self.muted_hooks.is_empty() && self.priority == 0
    }
}

/// Persisted `live/state.json` holding only non-default overrides for kept resident programs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStateFile {
    #[serde(default)]
    pub programs: BTreeMap<String, ProgramStateOverride>,
}

/// One `<name>.rs` in the live directory: its source, or why it could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptGuest {
    pub name: String,
    pub source: Result<String, String>,
}

/// The kept guests of one Stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveStore {
    dir: PathBuf,
}

impl LiveStore {
    /// The store at `dir`. Nothing is created until a guest is kept.
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The store beside the `stage.json` at `config_path`; `None` when that path has no parent.
    #[must_use]
    pub fn beside(config_path: &Path) -> Option<Self> {
        let parent = config_path.parent()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        Some(Self::new(parent.join(LIVE_DIR_NAME)))
    }

    /// The live directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where `name` is kept.
    ///
    /// # Errors
    /// `name` breaks the name rule, so it names no file here.
    pub fn path_of(&self, name: &str) -> Result<PathBuf, String> {
        validate_live_name(name)?;
        Ok(self.dir.join(format!("{name}.rs")))
    }

    /// Write `source` as `name`'s kept text, replacing an earlier one whole.
    ///
    /// # Errors
    /// The name, the size, the directory (it must be private and yours) or the write.
    pub fn keep(&self, name: &str, source: &str) -> Result<PathBuf, String> {
        let path = self.path_of(name)?;
        if source.len() > MAX_LIVE_SOURCE_BYTES {
            return Err(format!(
                "live source is {} bytes; the limit is {MAX_LIVE_SOURCE_BYTES}",
                source.len()
            ));
        }
        local_sock::ensure_private_dir(&self.dir, "live directory")?;
        local_sock::write_atomic(&path, source.as_bytes()).map_err(|e| e.to_string())?;
        Ok(path)
    }

    /// Remove `name`'s kept text (and any stale override in `state.json`). `Ok(false)` when it
    /// was not kept.
    ///
    /// # Errors
    /// The name, or a removal the filesystem refused.
    pub fn drop_kept(&self, name: &str) -> Result<bool, String> {
        let path = self.path_of(name)?;
        let removed = match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(format!("removing {}: {e}", path.display())),
        };
        if let Ok(mut state) = self.load_state() {
            if state.programs.remove(name).is_some() {
                let _ = self.save_state(&state);
            }
        }
        Ok(removed)
    }

    /// Path to `live/state.json`.
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        self.dir.join(LIVE_STATE_FILE)
    }

    /// Read persisted process overrides from `live/state.json`. Missing file returns empty state.
    ///
    /// # Errors
    /// A file that exists but is too large, unreadable, or invalid JSON.
    pub fn load_state(&self) -> Result<LiveStateFile, String> {
        let path = self.state_path();
        if !path.exists() {
            return Ok(LiveStateFile::default());
        }
        let bytes = local_sock::read_bounded(&path, MAX_LIVE_STATE_BYTES)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("parsing {}: {e}", path.display()))
    }

    /// Persist non-default process overrides to `live/state.json`. Default-valued entries are
    /// pruned, and an empty table removes `state.json` without creating `live/`.
    ///
    /// # Errors
    /// Serialization failure, untrusted directory, or atomic write error.
    pub fn save_state(&self, state: &LiveStateFile) -> Result<(), String> {
        let mut pruned = LiveStateFile::default();
        for (name, entry) in &state.programs {
            if validate_live_name(name).is_ok() && !entry.is_default() {
                let mut clean = entry.clone();
                clean.muted_hooks.sort();
                clean.muted_hooks.dedup();
                pruned.programs.insert(name.clone(), clean);
            }
        }
        let path = self.state_path();
        if pruned.programs.is_empty() {
            match std::fs::remove_file(&path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(format!("removing {}: {e}", path.display())),
            }
        }
        local_sock::ensure_private_dir(&self.dir, "live directory")?;
        let mut bytes = serde_json::to_vec_pretty(&pruned)
            .map_err(|e| format!("serializing {}: {e}", path.display()))?;
        bytes.push(b'\n');
        local_sock::write_atomic(&path, &bytes).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Update or clear the persisted override for kept program `name` in `live/state.json`.
    ///
    /// # Errors
    /// Invalid `name`, or state read/write failure.
    pub fn set_program_state(
        &self,
        name: &str,
        override_state: ProgramStateOverride,
    ) -> Result<(), String> {
        validate_live_name(name)?;
        let mut state = self.load_state()?;
        if override_state.is_default() {
            state.programs.remove(name);
        } else {
            state.programs.insert(name.to_owned(), override_state);
        }
        self.save_state(&state)
    }

    /// Whether `name` has a kept text.
    #[must_use]
    pub fn is_kept(&self, name: &str) -> bool {
        self.path_of(name)
            .is_ok_and(|path| path.symlink_metadata().is_ok_and(|m| m.is_file()))
    }

    /// The names kept, sorted. A directory that does not exist keeps nothing.
    ///
    /// # Errors
    /// A directory that exists and cannot be listed.
    pub fn names(&self) -> Result<Vec<String>, String> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("listing {}: {e}", self.dir.display())),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("listing {}: {e}", self.dir.display()))?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str().and_then(|f| f.strip_suffix(".rs")) else {
                continue;
            };
            // A file whose stem is no live name is not ours (an editor's backup, a note).
            if validate_live_name(name).is_ok() && self.is_kept(name) {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    /// Every kept guest with its source, sorted by name: what a boot loads. A file that cannot
    /// be read (too large, not UTF-8) comes back with the reason, so it is named, not skipped
    /// in silence.
    ///
    /// # Errors
    /// A directory that exists and cannot be listed.
    pub fn kept(&self) -> Result<Vec<KeptGuest>, String> {
        let guests = self
            .names()?
            .into_iter()
            .map(|name| {
                let source = self.read(&name);
                KeptGuest { name, source }
            })
            .collect();
        Ok(guests)
    }

    /// `name`'s kept text.
    ///
    /// # Errors
    /// The name, or a file that is missing, too large or not UTF-8.
    pub fn read(&self, name: &str) -> Result<String, String> {
        let path = self.path_of(name)?;
        let bytes = local_sock::read_bounded(&path, MAX_LIVE_SOURCE_BYTES as u64)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        String::from_utf8(bytes).map_err(|e| format!("{} is not valid UTF-8: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private scratch directory, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "glyph-live-store-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            local_sock::ensure_private_dir(&dir, "test scratch").expect("scratch dir");
            Self(dir)
        }

        fn store(&self) -> LiveStore {
            LiveStore::new(self.0.join(LIVE_DIR_NAME))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn beside_puts_the_directory_next_to_stage_json() {
        let store = LiveStore::beside(Path::new("/cfg/glyph3d/stage.json")).expect("store");
        assert_eq!(store.dir(), Path::new("/cfg/glyph3d/live"));
        assert_eq!(
            store.path_of("clock"),
            Ok(PathBuf::from("/cfg/glyph3d/live/clock.rs"))
        );
        assert_eq!(LiveStore::beside(Path::new("stage.json")), None);
    }

    #[test]
    fn a_store_that_was_never_written_keeps_nothing() {
        let scratch = Scratch::new("empty");
        let store = scratch.store();
        assert_eq!(store.names(), Ok(Vec::new()));
        assert_eq!(store.kept(), Ok(Vec::new()));
        assert!(!store.is_kept("clock"));
        assert_eq!(store.drop_kept("clock"), Ok(false));
        assert!(
            !store.dir().exists(),
            "listing must not create the directory"
        );
    }

    #[test]
    fn keep_then_list_then_drop() {
        let scratch = Scratch::new("cycle");
        let store = scratch.store();
        let path = store.keep("clock", "pub fn hud() {}\n").expect("keep");
        assert_eq!(path, store.dir().join("clock.rs"));
        store
            .keep("arc", "pub fn arrange() {}\n")
            .expect("keep arc");
        assert!(store.is_kept("clock"));
        assert_eq!(
            store.names(),
            Ok(vec!["arc".to_owned(), "clock".to_owned()])
        );
        assert_eq!(
            store.kept(),
            Ok(vec![
                KeptGuest {
                    name: "arc".to_owned(),
                    source: Ok("pub fn arrange() {}\n".to_owned()),
                },
                KeptGuest {
                    name: "clock".to_owned(),
                    source: Ok("pub fn hud() {}\n".to_owned()),
                },
            ])
        );
        assert_eq!(store.drop_kept("clock"), Ok(true));
        assert_eq!(store.drop_kept("clock"), Ok(false));
        assert_eq!(store.names(), Ok(vec!["arc".to_owned()]));
    }

    #[test]
    fn keeping_again_replaces_the_text_whole() {
        let scratch = Scratch::new("replace");
        let store = scratch.store();
        store
            .keep("clock", "a much longer first version\n")
            .expect("v1");
        store.keep("clock", "v2\n").expect("v2");
        let kept = store.kept().expect("kept");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].source, Ok("v2\n".to_owned()));
        let leftovers: Vec<_> = std::fs::read_dir(store.dir())
            .expect("dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("clock.rs")]);
    }

    #[test]
    fn names_that_are_no_live_names_reach_no_file() {
        let scratch = Scratch::new("names");
        let store = scratch.store();
        for bad in ["", "../escape", "a/b", "Clock", "a.rs", "a b"] {
            assert!(store.keep(bad, "x").is_err(), "{bad:?} was kept");
            assert!(store.drop_kept(bad).is_err(), "{bad:?} was dropped");
            assert!(!store.is_kept(bad));
        }
        assert!(
            !scratch.0.join("escape.rs").exists(),
            "a name must not climb out of the live directory"
        );
    }

    #[test]
    fn the_listing_takes_only_regular_rs_files_with_live_names() {
        let scratch = Scratch::new("listing");
        let store = scratch.store();
        store.keep("good", "pub fn hud() {}\n").expect("keep");
        let dir = store.dir();
        std::fs::write(dir.join("notes.txt"), "not a guest").expect("txt");
        std::fs::write(dir.join("Backup.rs"), "not a live name").expect("Backup");
        std::fs::write(dir.join("good.rs.tmp.1.2"), "a temp file").expect("tmp");
        std::fs::create_dir(dir.join("folder.rs")).expect("dir named like a guest");
        assert_eq!(store.names(), Ok(vec!["good".to_owned()]));
        assert!(!store.is_kept("folder"));
    }

    #[test]
    fn an_unreadable_guest_is_named_with_its_reason() {
        let scratch = Scratch::new("unreadable");
        let store = scratch.store();
        store.keep("fine", "pub fn hud() {}\n").expect("keep");
        std::fs::write(store.dir().join("binary.rs"), [0xFF, 0xFE, 0x00]).expect("binary");
        let kept = store.kept().expect("kept");
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].name, "binary");
        let why = kept[0].source.clone().expect_err("binary must not read");
        assert!(why.contains("not valid UTF-8"), "{why}");
        assert_eq!(kept[1].source, Ok("pub fn hud() {}\n".to_owned()));
    }

    #[test]
    fn a_source_over_the_bound_is_not_kept() {
        let scratch = Scratch::new("bound");
        let store = scratch.store();
        let big = "x".repeat(MAX_LIVE_SOURCE_BYTES + 1);
        let err = store.keep("big", &big).expect_err("over the bound");
        assert!(err.contains("the limit is"), "{err}");
        assert!(!store.is_kept("big"));
    }

    #[test]
    fn state_json_persists_overrides_without_polluting_rs_listing() {
        let scratch = Scratch::new("state-json");
        let store = scratch.store();
        assert_eq!(store.load_state(), Ok(LiveStateFile::default()));
        assert!(!store.dir().exists());

        store
            .keep("arc_stage", "pub fn arrange() {}\n")
            .expect("keep");
        store
            .set_program_state(
                "arc_stage",
                ProgramStateOverride {
                    enabled: false,
                    muted_hooks: vec!["hud".to_owned(), "arrange".to_owned()],
                    priority: 5,
                },
            )
            .expect("save state");
        assert!(store.state_path().is_file());
        // Listing `.rs` guests never sees `state.json`.
        assert_eq!(store.names(), Ok(vec!["arc_stage".to_owned()]));

        let loaded = store.load_state().expect("load state");
        let entry = loaded.programs.get("arc_stage").expect("arc_stage entry");
        assert!(!entry.enabled);
        assert_eq!(entry.muted_hooks, vec!["arrange", "hud"]);
        assert_eq!(entry.priority, 5);

        // Resetting back to defaults removes `state.json`.
        store
            .set_program_state("arc_stage", ProgramStateOverride::default())
            .expect("reset state");
        assert!(!store.state_path().exists());

        // Re-adding an override then dropping the kept guest cleans up `state.json`.
        store
            .set_program_state(
                "arc_stage",
                ProgramStateOverride {
                    enabled: false,
                    ..ProgramStateOverride::default()
                },
            )
            .expect("disable state");
        assert!(store.state_path().is_file());
        assert_eq!(store.drop_kept("arc_stage"), Ok(true));
        assert!(!store.state_path().exists());
    }
}
