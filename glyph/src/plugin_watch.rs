//! `cargo glyph plugin-watch`: the UI plugin's edit loop. Builds `glyph-ui-live`, asks a running
//! Stage to load it (`stagectl plugin reload`), and does the same again after every change to a
//! `.rs` file under the UI's sources. Waits on the kernel's file events: no timers, no polling.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use clap::{Args, ValueEnum};
use local_sock::{PathWatcher, SocketWatcher, WatchEvent, WatchWake};

use crate::paths::root;

const SOURCES: [&str; 2] = ["crates/glyph-ui/src", "crates/glyph-ui-live/src"];

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Profile {
    Hotreload,
    Dev,
    Release,
}

impl Profile {
    /// Cargo's name for it, and its directory under target/.
    const fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Hotreload => ("hotreload", "hotreload"),
            Self::Dev => ("dev", "debug"),
            Self::Release => ("release", "release"),
        }
    }
}

#[derive(Args, Debug)]
pub(crate) struct PluginWatchArgs {
    /// Stage's control socket.
    #[arg(long, value_name = "PATH", env = "GLYPH_STAGE_SOCKET")]
    socket: PathBuf,
    /// Cargo profile to build the plugin in.
    #[arg(long, value_enum, default_value = "hotreload")]
    profile: Profile,
    /// Build and reload once, then exit.
    #[arg(long)]
    once: bool,
    /// Linux: do not link with lld.
    #[arg(long)]
    no_lld: bool,
}

/// What tells one version of a source file from another.
type Stamp = (u64, u64, i64, i64);

/// The `.rs` files under some directories, and a wait for the next change to them.
struct Sources {
    roots: Vec<PathBuf>,
    /// What the last change left, so an edit made while nobody waits is seen by the next wait.
    seen: BTreeMap<PathBuf, Stamp>,
}

impl Sources {
    fn new(roots: Vec<PathBuf>) -> Self {
        let mut sources = Self {
            roots,
            seen: BTreeMap::new(),
        };
        sources.seen = sources.scan().1;
        sources
    }

    /// Every directory, and every source file with its stamp.
    fn scan(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, Stamp>) {
        let (mut dirs, mut files) = (self.roots.clone(), BTreeMap::new());
        let mut next = 0;
        while let Some(dir) = dirs.get(next).cloned() {
            next += 1;
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let hidden = entry.file_name().as_encoded_bytes().starts_with(b".");
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    dirs.push(path);
                } else if !hidden && path.extension().is_some_and(|e| e == "rs") {
                    // Followed, so a linked file is stamped by what it links to.
                    if let Ok(m) = fs::metadata(&path) {
                        files.insert(path, (m.ino(), m.len(), m.mtime(), m.mtime_nsec()));
                    }
                }
            }
        }
        (dirs, files)
    }

    /// Returns once the files differ from what the last call (or `new`) saw.
    fn wait(&mut self) -> Result<(), String> {
        self.wait_telling(|| {})
    }

    /// [`Self::wait`], which calls `blocks` each time only an event can wake it.
    fn wait_telling(&mut self, mut blocks: impl FnMut()) -> Result<(), String> {
        loop {
            let (dirs, files) = self.scan();
            let (tell, changed) = mpsc::channel();
            let _armed = Armed::new(dirs, files.into_keys().collect(), &tell)?;
            // Looked at once armed, so a change between the two is not lost.
            let now = self.scan().1;
            if now != self.seen {
                self.seen = now;
                return Ok(());
            }
            blocks();
            changed.recv().map_err(|_| "the file watcher stopped")?;
        }
    }
}

/// Kernel watches over a set of files and directories, until dropped.
struct Armed {
    /// Edits in place.
    _files: PathWatcher,
    /// Files and directories that come and go; dropping a wake ends its thread.
    _dirs: Vec<WatchWake>,
}

impl Armed {
    fn new(
        dirs: Vec<PathBuf>,
        files: Vec<PathBuf>,
        tell: &mpsc::Sender<()>,
    ) -> Result<Self, String> {
        let failed = |e: std::io::Error| format!("cannot watch the sources: {e}");
        let on_change = tell.clone();
        let on_change = Arc::new(move || {
            let _ = on_change.send(());
        });
        let (_files, _) =
            PathWatcher::try_start_with_snapshot("ui-files", files, on_change).map_err(failed)?;
        let mut _dirs = Vec::new();
        for dir in dirs {
            let (mut watcher, wake) = SocketWatcher::any_in(&dir).map_err(failed)?;
            let tell = tell.clone();
            std::thread::spawn(move || {
                while watcher.wait() == WatchEvent::Changed && tell.send(()).is_ok() {}
            });
            _dirs.push(wake);
        }
        Ok(Self { _files, _dirs })
    }
}

/// Cargo in this checkout, building into its own target/, where the results are looked for.
fn cargo_build(args: &[&str]) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root())
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .arg("build")
        .args(args);
    cmd
}

fn succeeds(cmd: &mut Command, what: &str) -> Result<(), String> {
    match cmd.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(format!("{what} failed")),
        Err(e) => Err(format!("cannot run {what}: {e}")),
    }
}

pub(crate) fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Builds the plugin and has the Stage at `socket` load it.
fn build_and_reload(args: &PluginWatchArgs, socket: &Path) -> Result<(), String> {
    let (profile, dir) = args.profile.names();
    let start = Instant::now();
    let mut build = cargo_build(&["--profile", profile, "-p", "glyph-ui-live"]);
    if cfg!(target_os = "linux") && !args.no_lld && on_path("ld.lld") {
        // This build's alone, so stagectl's is not invalidated by it.
        let mut flags = std::env::var("RUSTFLAGS").unwrap_or_default();
        flags.push_str(" -C link-arg=-fuse-ld=lld");
        build.env("RUSTFLAGS", flags.trim_start());
    }
    succeeds(&mut build, "the plugin's build")?;
    let built = start.elapsed().as_millis();

    let library = format!(
        "{}glyph_ui_live{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let reply = Command::new(root().join("target/debug/stagectl"))
        .arg("--socket")
        .arg(socket)
        .args(["--json", "plugin", "reload"])
        .arg(root().join("target").join(dir).join(library))
        .output()
        .map_err(|e| format!("cannot run stagectl: {e}"))?;
    let text = String::from_utf8_lossy(&reply.stdout);
    if !reply.status.success() {
        let why = [text, String::from_utf8_lossy(&reply.stderr)].concat();
        return Err(format!(
            "reload failed after build={built}ms: {}",
            why.trim()
        ));
    }
    let gen = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|reply| reply["result"]["gen"].as_u64())
        .map_or_else(|| "?".to_owned(), |gen| gen.to_string());
    let reload = start.elapsed().as_millis() - built;
    println!("build={built}ms reload={reload}ms gen={gen}");
    Ok(())
}

fn watch(args: &PluginWatchArgs) -> Result<(), String> {
    let socket = std::path::absolute(&args.socket).map_err(|e| format!("the socket: {e}"))?;
    // Seen before the first build, so an edit made during it is not lost.
    let mut sources = Sources::new(SOURCES.map(|dir| root().join(dir)).to_vec());
    let mut stagectl = cargo_build(&["-p", "glyph-port", "--bin", "stagectl"]);
    succeeds(&mut stagectl, "stagectl's build")?;
    let first = build_and_reload(args, &socket);
    if args.once {
        return first;
    }
    let report = |done: Result<(), String>| {
        if let Err(e) = done {
            eprintln!("plugin-watch: {e}");
        }
    };
    report(first);
    eprintln!("plugin-watch: watching {}", SOURCES.join(" and "));
    loop {
        sources.wait()?;
        report(build_and_reload(args, &socket));
    }
}

/// Entry point for `cargo glyph plugin-watch`.
pub(crate) fn run_plugin_watch(args: &PluginWatchArgs) -> ExitCode {
    match watch(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("plugin-watch: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::Scratch;

    /// Runs `change` once a wait can only be woken, and returns the sources if that ended it. An
    /// event that comes takes as long as it needs on a busy machine.
    fn ended_by(sources: Sources, change: impl FnOnce()) -> Option<Sources> {
        ended_within(std::time::Duration::from_secs(20), sources, change)
    }

    fn ended_within(
        limit: std::time::Duration,
        mut sources: Sources,
        change: impl FnOnce(),
    ) -> Option<Sources> {
        let (told, hears) = mpsc::channel();
        let (blocks, blocked) = mpsc::channel();
        std::thread::spawn(move || {
            sources
                .wait_telling(|| {
                    let _ = blocks.send(());
                })
                .unwrap();
            let _ = told.send(sources);
        });
        blocked.recv().unwrap();
        change();
        hears.recv_timeout(limit).ok()
    }

    #[test]
    fn edits_new_files_and_new_directories_end_a_wait_and_other_files_do_not() {
        let dir = Scratch::new("ui-watch");
        let at = |name: &str| dir.0.join(name);
        fs::create_dir_all(at("sub")).unwrap();
        fs::write(at("lib.rs"), "one").unwrap();
        let sources = || Sources::new(vec![dir.0.clone()]);

        let write = |name: &str, text: &str| fs::write(at(name), text).unwrap();
        let after = ended_by(sources(), || write("lib.rs", "two!")).expect("an edit");
        let after = ended_by(after, || write("sub/new.rs", "x")).expect("a new file");
        let moved_in = || {
            fs::create_dir(at(".staged")).unwrap();
            fs::write(at(".staged/deep.rs"), "x").unwrap();
            fs::rename(at(".staged"), at("late")).unwrap();
        };
        let after = ended_by(after, moved_in).expect("a new directory");
        let gone = || fs::remove_file(at("sub/new.rs")).unwrap();
        let mut after = ended_by(after, gone).expect("a file removed");

        // Made while nobody waits: the next wait returns at once.
        write("lib.rs", "between");
        after.wait().unwrap();

        let unrelated = || {
            write("notes.txt", "x");
            write(".lib.rs.swp.rs", "x");
        };
        let short = std::time::Duration::from_secs(1);
        assert!(ended_within(short, sources(), unrelated).is_none());
    }
}
