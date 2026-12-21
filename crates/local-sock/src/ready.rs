//! Waiting for a process: to serve its socket, or to exit.

use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::fs_watch::SocketWatcher;

/// Blocks until something accepts connections on `socket` (true), or `child` ends first (false).
///
/// Both are events: the socket's directory is watched, and a thread waits on the child without
/// reaping it, which stays its owner's. `socket`'s directory must exist.
pub fn accepts_before_exit(socket: &Path, child: &Child) -> io::Result<bool> {
    let (mut watcher, wake) = SocketWatcher::new(socket.to_path_buf(), None)?;
    let ended = Arc::new(AtomicBool::new(false));
    let exit = ProcessExit::of(child.id())?;
    thread::Builder::new()
        .name("child-exit".to_owned())
        .spawn({
            let ended = Arc::clone(&ended);
            move || {
                exit.wait();
                ended.store(true, Ordering::Release);
                wake.trigger();
            }
        })?;
    loop {
        // Read before connecting: a child that served and then ended still counts as ended.
        let over = ended.load(Ordering::Acquire);
        match UnixStream::connect(socket) {
            Ok(_) => return Ok(true),
            Err(_) if over => return Ok(false),
            // Bound and not listening yet: the server is between two system calls.
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => thread::yield_now(),
            Err(_) => {
                watcher.wait();
            }
        }
    }
}

/// A process of this user, to be waited for whether or not it is a child of this one.
///
/// Opened while the process runs, it stays that process's: a later one with the same id is not
/// taken for it.
#[derive(Debug)]
pub struct ProcessExit(Option<OwnedFd>);

impl ProcessExit {
    /// Watches process `pid`. One that is already gone counts as exited.
    pub fn of(pid: u32) -> io::Result<Self> {
        match open_exit(pid as libc::pid_t) {
            Ok(fd) => Ok(Self(Some(fd))),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(Self(None)),
            Err(e) => Err(e),
        }
    }

    /// Blocks until the process has exited. It is not reaped.
    pub fn wait(self) {
        let Some(fd) = self.0 else { return };
        // Both kinds of descriptor turn readable then, and stay so.
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll(2) on one valid pollfd that outlives the call.
        while unsafe { libc::poll(&mut pfd, 1, -1) } < 0
            && io::Error::last_os_error().kind() == ErrorKind::Interrupted
        {}
    }
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn open_exit(pid: libc::pid_t) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open(2) takes a pid and flags, and opens close-on-exec.
    owned(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as libc::c_int)
}

#[cfg(not(target_os = "linux"))]
fn open_exit(pid: libc::pid_t) -> io::Result<OwnedFd> {
    // SAFETY: kqueue(2) takes nothing; its descriptor is not inherited by a fork.
    let queue = owned(unsafe { libc::kqueue() })?;
    // SAFETY: a zeroed kevent is valid, and its fields are set below.
    let mut change: libc::kevent = unsafe { std::mem::zeroed() };
    change.ident = pid as libc::uintptr_t;
    change.filter = libc::EVFILT_PROC;
    change.flags = libc::EV_ADD;
    change.fflags = libc::NOTE_EXIT;
    // SAFETY: one valid change, no event buffer, no timeout.
    let done = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if done < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(queue)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    fn dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/ls-ready-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `cat` runs until its stdin closes.
    fn cat() -> Child {
        let mut cat = Command::new("cat");
        cat.stdin(Stdio::piped()).spawn().unwrap()
    }

    #[test]
    fn a_socket_that_appears_later_is_found() {
        let dir = dir("late");
        let socket = dir.join("s");
        let mut child = cat();
        thread::scope(|s| {
            let waiting = s.spawn(|| accepts_before_exit(&socket, &child).unwrap());
            let _server = UnixListener::bind(&socket).unwrap();
            assert!(waiting.join().unwrap());
        });
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_child_that_ends_first_ends_the_wait_and_keeps_its_status() {
        let dir = dir("gone");
        let mut child = cat();
        let stdin = child.stdin.take();
        thread::scope(|s| {
            let waiting = s.spawn(|| accepts_before_exit(&dir.join("s"), &child).unwrap());
            drop(stdin);
            assert!(!waiting.join().unwrap());
        });
        // Ended and not reaped, then reaped: over either way.
        ProcessExit::of(child.id()).unwrap().wait();
        assert!(child.wait().unwrap().success(), "the status is still there");
        ProcessExit::of(child.id()).unwrap().wait();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
