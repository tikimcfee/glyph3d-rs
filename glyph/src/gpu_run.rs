//! `cargo glyph gpu-run CMD...`: runs a command holding this repository's GPU lock.
//!
//! Worktrees building in parallel then run their GPU-using suites (`cargo glyph test`, nextest
//! over the workspace, the landing check) one at a time: on a GPU shared with other work,
//! several at once fail with an out-of-memory that says nothing about the change.
//!
//! The lock is an advisory `flock` on one file per repository, shared by its worktrees. The
//! command replaces this process and inherits the lock, so signals and the exit status are the
//! command's own, and the lock is free when the last process holding it is gone, however it went.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Args;

#[derive(Args, Debug)]
pub(crate) struct GpuRunArgs {
    /// The command to run, with its arguments.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

/// The lock file of `repo` (the main checkout's directory name): in the user's runtime
/// directory, else the temporary one.
fn lock_path(repo: &str, runtime_dir: Option<OsString>) -> PathBuf {
    runtime_dir
        .filter(|dir| !dir.is_empty())
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("{repo}-gpu.lock"))
}

/// Takes the lock, calling `waiting` first when someone else holds it.
fn lock(path: &Path, waiting: impl FnOnce()) -> Result<File, String> {
    let failed = |e: std::io::Error| format!("cannot lock {}: {e}", path.display());
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(failed)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            waiting();
            file.lock().map_err(failed)?;
        }
        Err(TryLockError::Error(e)) => return Err(failed(e)),
    }
    Ok(file)
}

/// Lets the programs this process becomes and starts keep `file` open, and so locked.
fn inherit(file: &File) -> Result<(), String> {
    // SAFETY: F_SETFD on a descriptor `file` owns; it changes only its close-on-exec flag.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } == -1 {
        return Err(format!(
            "cannot pass the lock on: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Holds this repository's GPU lock until the returned file, and every program started
/// meanwhile, is gone. `what` is named while waiting for it.
pub(crate) fn hold(what: &str) -> Result<File, String> {
    let repo = crate::worktree::repo_name()?;
    let path = lock_path(&repo, std::env::var_os("XDG_RUNTIME_DIR"));
    let file = lock(&path, || {
        eprintln!("gpu-run: waiting for {} ({what})", path.display());
    })?;
    inherit(&file)?;
    Ok(file)
}

/// Entry point for `cargo glyph gpu-run`. Returns only when the command could not be started.
pub(crate) fn run_gpu_run(args: &GpuRunArgs) -> ExitCode {
    let shown = args
        .command
        .iter()
        .map(|a| a.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let started = hold(&shown).and_then(|_lock| {
        let (program, rest) = args.command.split_first().ok_or("no command")?;
        let e = Command::new(program).args(rest).exec();
        Err::<(), _>(format!("cannot run {}: {e}", program.to_string_lossy()))
    });
    if let Err(e) = started {
        eprintln!("gpu-run: {e}");
    }
    ExitCode::from(127)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::Scratch;
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;

    #[test]
    fn the_lock_file_is_the_repositorys_own() {
        assert_eq!(
            lock_path("stage", Some("/run/user/1".into())),
            Path::new("/run/user/1/stage-gpu.lock")
        );
        let fallback = std::env::temp_dir().join("stage-gpu.lock");
        assert_eq!(lock_path("stage", None), fallback);
        assert_eq!(lock_path("stage", Some(OsString::new())), fallback);
    }

    /// A program started with the lock holds it after the opener's own handle is gone, and
    /// whoever asks meanwhile is told it is waiting and gets the lock when the program ends.
    #[test]
    fn the_command_holds_the_lock_until_it_ends() {
        let dir = Scratch::new("gpu-lock");
        let path = dir.0.join("gpu.lock");
        let held = lock(&path, || panic!("nobody holds it yet")).unwrap();
        inherit(&held).unwrap();
        // `cat` runs until its stdin closes.
        let mut holder = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // An echo back means it has started, with what it inherited.
        let mut stdin = holder.stdin.take().unwrap();
        stdin.write_all(b"x").unwrap();
        holder
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut [0])
            .unwrap();
        drop(held);

        let (told, hears) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn({
            let path = path.clone();
            move || lock(&path, || told.send(()).unwrap()).map(drop)
        });
        hears.recv().expect("the second taker has to wait");
        assert!(!waiter.is_finished());
        drop(stdin);
        holder.wait().unwrap();
        waiter.join().unwrap().unwrap();
    }
}
