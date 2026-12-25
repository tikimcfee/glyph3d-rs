//! Platform-specific process resident memory (RSS) and cumulative CPU time readers.

/// Parse Linux `/proc/self/statm` text into resident set size in KiB.
///
/// Field layout of `statm` is `size resident shared text lib data dt` (all in pages); field 1
/// is resident pages.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub fn parse_proc_statm_rss_kib(statm: &str, page_size_bytes: u64) -> Option<u64> {
    if page_size_bytes == 0 {
        return None;
    }
    let resident_pages: u64 = statm.split_ascii_whitespace().nth(1)?.parse().ok()?;
    let bytes = u128::from(resident_pages).checked_mul(u128::from(page_size_bytes))?;
    u64::try_from(bytes / 1024).ok()
}

/// Read the current process's resident set size (RSS) in KiB.
#[cfg(target_os = "linux")]
#[must_use]
pub fn read_process_rss_kib() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    // SAFETY: `libc::sysconf(_SC_PAGESIZE)` takes no pointers, is thread-safe, and returns the
    // OS memory page size in bytes (or -1 on error).
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(page_size).ok()?;
    parse_proc_statm_rss_kib(&statm, page_size)
}

/// Read the current process's resident set size (RSS) in KiB via `proc_pidinfo`.
#[cfg(target_os = "macos")]
#[must_use]
pub fn read_process_rss_kib() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    let pid = libc::c_int::try_from(std::process::id()).ok()?;
    // SAFETY: `info` points to a valid writable `proc_taskinfo` buffer of exact size `size`;
    // `proc_pidinfo` with `PROC_PIDTASKINFO` writes at most `size` bytes and returns the exact
    // byte count written on success.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<libc::c_void>(),
            size,
        )
    };
    if written == size {
        // SAFETY: `proc_pidinfo` returned `size`, confirming the kernel initialized every field
        // of `proc_taskinfo`.
        let info = unsafe { info.assume_init() };
        return Some(info.pti_resident_size / 1024);
    }
    None
}

/// Fallback RSS reader on platforms without Linux `/proc` or macOS `proc_pidinfo`.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[must_use]
pub fn read_process_rss_kib() -> Option<u64> {
    None
}

/// Read cumulative process CPU time (user + system) in milliseconds via
/// `clock_gettime(CLOCK_PROCESS_CPUTIME_ID)`.
#[cfg(unix)]
#[must_use]
pub fn read_process_cpu_ms() -> Option<f64> {
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: `ts` points to a valid writable `libc::timespec`; `clock_gettime` initializes all
    // fields when it returns 0.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, ts.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `clock_gettime` returned 0, confirming `ts` is initialized.
    let ts = unsafe { ts.assume_init() };
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return None;
    }
    let ms = (ts.tv_sec as f64) * 1000.0 + (ts.tv_nsec as f64) / 1_000_000.0;
    ms.is_finite().then_some(ms)
}

/// Fallback process CPU time reader on non-Unix platforms.
#[cfg(not(unix))]
#[must_use]
pub fn read_process_cpu_ms() -> Option<f64> {
    None
}
