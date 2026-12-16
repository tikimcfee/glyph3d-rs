//! SIGTERM, SIGINT and SIGHUP end Stage through its normal exit path, so its layout is saved:
//! the handler writes the signal to a self-pipe, and a thread blocked on the pipe calls
//! `on_exit` (which wakes the event loop). A second signal exits at once.

/// Installs the handlers once; `on_exit` runs on the watcher thread at the first signal.
#[cfg(unix)]
pub(crate) fn exit_on_signals(on_exit: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    use std::io::Read as _;
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

    static PIPE_WR: AtomicI32 = AtomicI32::new(-1);
    static SEEN: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn handler(sig: libc::c_int) {
        // Only async-signal-safe calls here: an atomic, write(2) and _exit(2).
        if SEEN.fetch_add(1, Ordering::SeqCst) > 0 {
            // SAFETY: _exit(2) is async-signal-safe.
            unsafe { libc::_exit(128 + sig) };
        }
        let byte = sig as u8;
        // SAFETY: write(2) of one byte from the stack to the pipe's write end.
        unsafe { libc::write(PIPE_WR.load(Ordering::SeqCst), (&raw const byte).cast(), 1) };
    }

    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2(2) fills two descriptors on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and are owned here.
    let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // The write end lives as long as the process: the handler may run at any time.
    PIPE_WR.store(std::os::fd::IntoRawFd::into_raw_fd(wr), Ordering::SeqCst);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction with a plain handler and an empty mask is valid.
        let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
        act.sa_sigaction = handler as extern "C" fn(libc::c_int) as usize;
        act.sa_flags = libc::SA_RESTART;
        // SAFETY: installs `handler` for `sig`; the old action is not needed.
        if unsafe { libc::sigaction(sig, &act, std::ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    std::thread::Builder::new()
        .name("stage-signals".into())
        .spawn(move || {
            let mut pipe = std::fs::File::from(rd);
            let mut byte = [0u8; 1];
            if pipe.read_exact(&mut byte).is_ok() {
                log::info!("glyph-host: signal {}: saving and exiting", byte[0]);
                on_exit();
            }
        })?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn exit_on_signals(_on_exit: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    Ok(())
}
