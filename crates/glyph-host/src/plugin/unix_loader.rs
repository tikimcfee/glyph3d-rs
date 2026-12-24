//! Path validation, staging, and `dlopen` for Tier-2 `cdylib`s.

use std::ffi::{c_void, CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use glyph_plugin_abi::{
    read_and_validate_descriptor, AbiDigest, ByteSlicePlugin, PluginCallError, PluginDescriptorFn,
    PluginInvokeFn, MAX_PLUGIN_ERROR_BYTES, MAX_PLUGIN_INPUT_BYTES, PLUGIN_KIND_UI_CHROME,
    RC_DECODE_ERR, RC_OK, RC_WRITE_ERR, SYMBOL_DESCRIPTOR, SYMBOL_INVOKE, UI_CHROME_ABI_DIGEST,
};

use super::{MAX_CHROME_OUTPUT_BYTES, MAX_PLUGIN_ARTIFACT_BYTES};

/// Serializes `dlopen`/`dlsym`/`dlerror` (`dlerror` state is not safe to interleave) and
/// the staging directory's create/stage/unlink/remove sequence, so the directory is always
/// empty whenever this lock is free.
static DL_LOCK: Mutex<()> = Mutex::new(());

/// Process-wide staged-copy counter: every copy gets a never-reused file name, so neither
/// glibc nor dyld can hand back an already-loaded image for a new generation.
static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "macos")]
const DYLIB_EXT: &str = "dylib";
#[cfg(not(target_os = "macos"))]
const DYLIB_EXT: &str = "so";

/// A loaded `cdylib` generation. Its library handle is deliberately not kept: it is never
/// passed to `dlclose` (see the module header), so the mapping lives until exit.
pub(super) struct CdylibPlugin {
    name: String,
    abi_digest: AbiDigest,
    invoke: PluginInvokeFn,
}

impl ByteSlicePlugin for CdylibPlugin {
    fn name(&self) -> &str {
        &self.name
    }

    fn abi_digest(&self) -> AbiDigest {
        self.abi_digest
    }

    fn invoke(&self, op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
        if input.len() > MAX_PLUGIN_INPUT_BYTES {
            return Err(PluginCallError::new(
                RC_DECODE_ERR,
                format!(
                    "plugin input length {} exceeds limit {MAX_PLUGIN_INPUT_BYTES}",
                    input.len()
                ),
            ));
        }
        let mut out = HostSink::new(MAX_CHROME_OUTPUT_BYTES);
        let mut err = HostSink::new(MAX_PLUGIN_ERROR_BYTES);
        // Never hand the plugin a null pointer, even for an empty input.
        let in_ptr = if input.is_empty() {
            NonNull::<u8>::dangling().as_ptr().cast_const()
        } else {
            input.as_ptr()
        };
        let rc = (self.invoke)(
            op,
            in_ptr,
            input.len(),
            (&raw mut out).cast::<c_void>(),
            host_write_sink,
            (&raw mut err).cast::<c_void>(),
            host_write_sink,
        );
        if rc != RC_OK {
            let mut message = String::from_utf8_lossy(&err.buf).into_owned();
            if message.is_empty() {
                message = format!("plugin {} returned rc={rc}", self.name);
            }
            return Err(PluginCallError::new(rc, message));
        }
        if out.overflowed {
            return Err(PluginCallError::new(
                RC_WRITE_ERR,
                format!("plugin output exceeded {MAX_CHROME_OUTPUT_BYTES} bytes"),
            ));
        }
        Ok(out.buf)
    }
}

/// Host-owned bounded buffer behind [`host_write_sink`].
struct HostSink {
    buf: Vec<u8>,
    cap: usize,
    overflowed: bool,
}

impl HostSink {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            overflowed: false,
        }
    }
}

/// [`glyph_plugin_abi::HostWriteFn`] appending into a [`HostSink`], refusing (non-zero)
/// anything past the sink's cap. Panic-free by construction: no indexing, no unchecked
/// arithmetic, and allocation goes through `try_reserve` so `extend_from_slice` never
/// reallocates.
extern "C" fn host_write_sink(ctx: *mut c_void, ptr: *const u8, len: usize) -> i32 {
    if ctx.is_null() || (ptr.is_null() && len > 0) {
        return RC_WRITE_ERR;
    }
    // SAFETY: `ctx` is the `&mut HostSink` that `CdylibPlugin::invoke` passed for this
    // call; it outlives the call and nothing else touches it while the plugin runs.
    let sink = unsafe { &mut *ctx.cast::<HostSink>() };
    if len > sink.cap.saturating_sub(sink.buf.len()) {
        sink.overflowed = true;
        return RC_WRITE_ERR;
    }
    if len == 0 {
        return RC_OK;
    }
    if sink.buf.try_reserve(len).is_err() {
        sink.overflowed = true;
        return RC_WRITE_ERR;
    }
    // SAFETY: the ABI contract makes `ptr[..len]` readable for the duration of this
    // callback; `ptr` is non-null (checked above) and `len > 0`.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    sink.buf.extend_from_slice(bytes);
    RC_OK
}

fn staging_dir() -> PathBuf {
    std::env::temp_dir().join(format!(
        "{}-plugins-{}",
        crate::APP_NAME,
        std::process::id()
    ))
}

/// Entries in the staging directory, read while no load is in flight.
#[cfg(test)]
pub(super) fn staged_entries() -> Vec<PathBuf> {
    let _guard = DL_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    fs::read_dir(staging_dir())
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default()
}

/// Remove the per-PID staging directory (empty whenever [`DL_LOCK`] is free).
pub(super) fn remove_staging_dir() {
    let _guard = DL_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    match fs::remove_dir(staging_dir()) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("stage ui plugin: removing staging dir: {e}"),
    }
}

/// Validate `target` under `allow_dir`, stage a private copy, bounds-check the binary image,
/// `dlopen` it, and check its descriptor. Sets `*did_dlopen = true` as soon as `dlopen`
/// succeeds (since the mapping stays alive even if descriptor validation subsequently fails).
pub(super) fn load(
    target: &Path,
    allow_dir: &Path,
    did_dlopen: &mut bool,
) -> Result<CdylibPlugin, String> {
    let euid = local_sock::current_euid();
    let canon_allow = validate_allow_dir(allow_dir, euid)?;
    let (file, meta) = open_artifact(target, &canon_allow, euid)?;

    let staging = staging_dir();
    let (descriptor, invoke) = {
        // Hold `DL_LOCK` across the entire stage -> validate -> codesign -> dlopen -> unlink
        // lifecycle so `staging_dir()` is strictly empty whenever `DL_LOCK` is free (including
        // under multi-threaded `cargo test`).
        let _guard = DL_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        local_sock::ensure_socket_dir(&staging, euid)
            .map_err(|e| format!("plugin staging dir {}: {e}", staging.display()))?;
        let staged = stage_copy(&file, &meta, &staging)?;
        drop(file);

        // Validate binary headers/segments/tables before `dlopen` (prevents SIGBUS/SIGSEGV on
        // truncated or zero-filled images). Note: in-place writes during `stagectl plugin
        // reload` are unsupported; publish plugins atomically (rename/hardlink).
        if let Err(e) = validate_staged_binary(&staged, meta.len()) {
            let _ = fs::remove_file(&staged);
            return Err(e);
        }

        #[cfg(target_os = "macos")]
        if let Err(e) = codesign(&staged) {
            let _ = fs::remove_file(&staged);
            return Err(e);
        }

        let opened = dlopen_now_local(&staged);
        // The mapping (if any) keeps the inode alive; the name must not outlive this lock.
        if let Err(e) = fs::remove_file(&staged) {
            log::warn!("stage ui plugin: unlinking {}: {e}", staged.display());
        }
        let handle = opened?;
        *did_dlopen = true;
        let descriptor = dlsym_checked(handle, SYMBOL_DESCRIPTOR)?;
        let invoke = dlsym_checked(handle, SYMBOL_INVOKE)?;
        (descriptor, invoke)
    };

    // SAFETY: the symbol named `glyph_plugin_descriptor` is, by the ABI v2 contract, an
    // `extern "C" fn() -> *const PluginDescriptor`; function and data pointers share a
    // representation on every Unix target this builds for.
    let descriptor: PluginDescriptorFn =
        unsafe { std::mem::transmute::<*mut c_void, PluginDescriptorFn>(descriptor) };
    // SAFETY: as above, `glyph_plugin_invoke` has the `PluginInvokeFn` signature.
    let invoke: PluginInvokeFn =
        unsafe { std::mem::transmute::<*mut c_void, PluginInvokeFn>(invoke) };

    let desc_ptr = descriptor();
    // SAFETY: `read_and_validate_descriptor` rejects null/misaligned pointers and reads ONLY the
    // 16-byte `PluginDescriptorHeader` (`magic`/`abi_version`/`kind`/`descriptor_size`) before
    // reading trailing fields of `PluginDescriptor`.
    let desc = unsafe {
        read_and_validate_descriptor(desc_ptr, PLUGIN_KIND_UI_CHROME, UI_CHROME_ABI_DIGEST)
    }?;
    // SAFETY: `read_and_validate_descriptor` checked `name_ptr` is non-null and `name_len` is
    // within `1..=MAX_PLUGIN_NAME_BYTES`; the bytes live in the plugin image, which is never
    // unmapped, and are copied out immediately.
    let name_bytes = unsafe { std::slice::from_raw_parts(desc.name_ptr, desc.name_len) };
    let name = std::str::from_utf8(name_bytes)
        .map_err(|e| format!("plugin descriptor name is not UTF-8: {e}"))?
        .to_owned();
    Ok(CdylibPlugin {
        name,
        abi_digest: desc.abi_digest,
        invoke,
    })
}

/// Return `true` only when `gid` is a user-private group belonging exclusively to `euid`
/// (allowing `0775`/`0664` UPG Cargo targets without trusting shared groups like `users`/`staff`).
///
/// Note: on Linux this checks local `/etc/passwd` entries (thread-safe, avoiding global
/// `getpwent` state); NSS/LDAP-only primary-gid collisions are outside local-dev scope.
pub(super) fn is_private_group(gid: u32, euid: u32) -> bool {
    // SAFETY: `getegid` is thread-safe and has no preconditions.
    let egid = unsafe { libc::getegid() };
    if gid != egid {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        // macOS shared `wheel` (0) and `staff` (20) are never private groups.
        if gid < 500 {
            return false;
        }
    }
    let Some(username) = lookup_username(euid) else {
        return false;
    };
    if !group_has_only_user(gid, &username) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // Also verify no other local user in `/etc/passwd` has `gid` as primary gid.
        if let Ok(passwd) = fs::read_to_string("/etc/passwd") {
            for line in passwd.lines() {
                let mut fields = line.split(':');
                let Some(_name) = fields.next() else { continue };
                let Some(_pw) = fields.next() else { continue };
                let Some(uid_s) = fields.next() else { continue };
                let Some(gid_s) = fields.next() else { continue };
                if let (Ok(u), Ok(g)) = (uid_s.parse::<u32>(), gid_s.parse::<u32>()) {
                    if g == gid && u != euid {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn lookup_username(uid: u32) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `pwd`, `buf`, and `res` are valid writable buffers passed to reentrant `getpwuid_r`.
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut res,
        )
    };
    if rc != 0 || res.is_null() {
        return None;
    }
    // SAFETY: `rc == 0 && !res.is_null()` guarantees `pwd` is initialized and `pw_name` points
    // into `buf` as a NUL-terminated C string.
    let pwd = unsafe { pwd.assume_init() };
    if pwd.pw_name.is_null() {
        return None;
    }
    // SAFETY: `pw_name` is a non-null NUL-terminated string inside `buf`.
    let name = unsafe { CStr::from_ptr(pwd.pw_name) };
    name.to_str().ok().map(str::to_owned)
}

fn group_has_only_user(gid: u32, username: &str) -> bool {
    let mut buf = vec![0u8; 8192];
    let mut grp = std::mem::MaybeUninit::<libc::group>::uninit();
    let mut res: *mut libc::group = std::ptr::null_mut();
    // SAFETY: `grp`, `buf`, and `res` are valid writable buffers passed to reentrant `getgrgid_r`.
    let rc = unsafe {
        libc::getgrgid_r(
            gid,
            grp.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut res,
        )
    };
    if rc != 0 || res.is_null() {
        return false;
    }
    // SAFETY: `rc == 0 && !res.is_null()` guarantees `grp` is initialized.
    let grp = unsafe { grp.assume_init() };
    if grp.gr_mem.is_null() {
        return true;
    }
    let mut cur = grp.gr_mem;
    loop {
        // SAFETY: `gr_mem` is a NULL-terminated array of `char*` pointers inside `buf`.
        let member = unsafe { *cur };
        if member.is_null() {
            break;
        }
        // SAFETY: non-null entry in `gr_mem` is a valid NUL-terminated C string.
        let m = unsafe { CStr::from_ptr(member) };
        if m.to_str() != Ok(username) {
            return false;
        }
        // SAFETY: advancing within the NULL-terminated `gr_mem` array.
        cur = unsafe { cur.add(1) };
    }
    true
}

fn group_write_trusted(meta: &fs::Metadata, euid: u32) -> bool {
    meta.mode() & 0o020 == 0 || (meta.uid() == euid && is_private_group(meta.gid(), euid))
}

/// Check one directory's metadata: real directory, owner/mode per policy.
fn check_dir(
    path: &Path,
    meta: &fs::Metadata,
    euid: u32,
    leaf: bool,
    label: &str,
) -> Result<(), String> {
    if !meta.is_dir() {
        return Err(format!("{label} {} is not a directory", path.display()));
    }
    let mode = meta.mode();
    let world_writable = mode & 0o002 != 0;
    let ok = if leaf {
        meta.uid() == euid && !world_writable && group_write_trusted(meta, euid)
    } else if meta.uid() == 0 {
        let root_sticky = mode & 0o1000 != 0;
        (mode & 0o022 == 0) || root_sticky
    } else if meta.uid() == euid {
        !world_writable && group_write_trusted(meta, euid)
    } else {
        false
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{label} {} has untrusted owner/mode (uid {}, gid {}, mode {:04o}; need uid {euid}{})",
            path.display(),
            meta.uid(),
            meta.gid(),
            mode & 0o7777,
            if leaf {
                ", not group/world-writable (except private group)"
            } else {
                " or root, not group/world-writable unless private group or root sticky"
            }
        ))
    }
}

/// Pure ownership predicate for pre-canonicalization symlinks along `allow_dir`.
pub(super) const fn symlink_owner_trusted(uid: u32, euid: u32) -> bool {
    uid == 0 || uid == euid
}

/// Validate pre-canonicalization path components so a symlink planted by another user in a
/// shared ancestor cannot redirect `allow_dir` before `fs::canonicalize`. Rejects `..`
/// components so lexical traversal never diverges from kernel symlink resolution.
pub(super) fn validate_raw_path_components(dir: &Path, euid: u32) -> Result<(), String> {
    if dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "plugin allow dir {} must not contain '..' components",
            dir.display()
        ));
    }
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("plugin allow dir {}: cwd: {e}", dir.display()))?
            .join(dir)
    };
    let mut prefix = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => prefix.push(comp),
            Component::CurDir => continue,
            Component::ParentDir => {
                return Err(format!(
                    "plugin allow dir {} must not contain '..' components",
                    dir.display()
                ));
            }
            Component::Normal(seg) => {
                prefix.push(seg);
                let meta = fs::symlink_metadata(&prefix)
                    .map_err(|e| format!("plugin allow dir component {}: {e}", prefix.display()))?;
                if meta.file_type().is_symlink() {
                    if !symlink_owner_trusted(meta.uid(), euid) {
                        return Err(format!(
                            "plugin allow dir symlink {} is owned by uid {} (need root or {euid})",
                            prefix.display(),
                            meta.uid()
                        ));
                    }
                } else if meta.is_dir() {
                    check_dir(&prefix, &meta, euid, false, "plugin allow dir component")?;
                }
            }
            Component::Prefix(_) => prefix.push(comp),
        }
    }
    Ok(())
}

/// Canonicalize `dir` and require it, and each of its ancestors, to be trusted.
fn validate_allow_dir(dir: &Path, euid: u32) -> Result<PathBuf, String> {
    validate_raw_path_components(dir, euid)?;
    let canon =
        fs::canonicalize(dir).map_err(|e| format!("plugin allow dir {}: {e}", dir.display()))?;
    // Leaf: checked through a descriptor opened without following symlinks.
    let leaf = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&canon)
        .map_err(|e| format!("plugin allow dir {}: {e}", canon.display()))?;
    let meta = leaf
        .metadata()
        .map_err(|e| format!("plugin allow dir {}: {e}", canon.display()))?;
    check_dir(&canon, &meta, euid, true, "plugin allow dir")?;
    for ancestor in canon.ancestors().skip(1) {
        let meta = fs::symlink_metadata(ancestor)
            .map_err(|e| format!("plugin allow dir ancestor {}: {e}", ancestor.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "plugin allow dir ancestor {} became a symlink",
                ancestor.display()
            ));
        }
        check_dir(ancestor, &meta, euid, false, "plugin allow dir ancestor")?;
    }
    Ok(canon)
}

/// Open `target` (which must live under `canon_allow`) without following a leaf symlink and
/// validate the open descriptor. Returns the file and its validated metadata.
fn open_artifact(
    target: &Path,
    canon_allow: &Path,
    euid: u32,
) -> Result<(File, fs::Metadata), String> {
    let shown = target.display();
    let file_name = match target.components().next_back() {
        Some(Component::Normal(name)) => name,
        _ => return Err(format!("plugin path {shown} does not name a file")),
    };
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let canon_parent =
        fs::canonicalize(parent).map_err(|e| format!("plugin path {shown}: parent dir: {e}"))?;
    let rel = canon_parent.strip_prefix(canon_allow).map_err(|_| {
        format!(
            "plugin path {shown} is outside the allowlisted dir {}",
            canon_allow.display()
        )
    })?;
    // Subdirectories between the allowlisted dir and the artifact are held to the leaf rule.
    let mut sub = canon_allow.to_path_buf();
    for comp in rel.components() {
        sub.push(comp);
        let meta = fs::symlink_metadata(&sub)
            .map_err(|e| format!("plugin subdir {}: {e}", sub.display()))?;
        check_dir(&sub, &meta, euid, true, "plugin subdir")?;
    }
    let full = canon_parent.join(file_name);
    // `O_NOFOLLOW` refuses a leaf symlink; `O_NONBLOCK` keeps a FIFO from blocking the open
    // (the descriptor check below then refuses it).
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&full)
        .map_err(|e| format!("plugin path {}: {e}", full.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("plugin path {}: fstat: {e}", full.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "plugin path {} is not a regular file",
            full.display()
        ));
    }
    if meta.uid() != euid {
        return Err(format!(
            "plugin path {} is owned by uid {} (need {euid})",
            full.display(),
            meta.uid()
        ));
    }
    if meta.mode() & 0o002 != 0 {
        return Err(format!(
            "plugin path {} is world-writable (mode {:04o})",
            full.display(),
            meta.mode() & 0o7777
        ));
    }
    if !group_write_trusted(&meta, euid) {
        return Err(format!(
            "plugin path {} is group-writable for non-private gid {} (mode {:04o})",
            full.display(),
            meta.gid(),
            meta.mode() & 0o7777
        ));
    }
    let size = meta.len();
    if size == 0 || size > MAX_PLUGIN_ARTIFACT_BYTES {
        return Err(format!(
            "plugin path {} size {size} outside 1..={MAX_PLUGIN_ARTIFACT_BYTES}",
            full.display()
        ));
    }
    Ok((file, meta))
}

/// Copy the validated descriptor's bytes into a fresh staged file, re-check `fstat` for
/// mid-copy mutations, and return the staged path.
fn stage_copy(file: &File, initial_meta: &fs::Metadata, staging: &Path) -> Result<PathBuf, String> {
    let size = initial_meta.len();
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = staging.join(format!("ui-gen{seq}.tmp.{DYLIB_EXT}"));
    let fin = staging.join(format!("ui-gen{seq}.{DYLIB_EXT}"));
    let result = (|| -> Result<(), String> {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|e| format!("staging {}: {e}", tmp.display()))?;
        let mut src = file.take(MAX_PLUGIN_ARTIFACT_BYTES + 1);
        let copied = io::copy(&mut src, &mut out)
            .map_err(|e| format!("staging {}: copy: {e}", tmp.display()))?;
        if copied != size {
            return Err(format!(
                "plugin artifact changed while staging ({copied} of {size} bytes); retry"
            ));
        }
        let after = file
            .metadata()
            .map_err(|e| format!("staging {}: post-copy fstat: {e}", tmp.display()))?;
        if (
            after.dev(),
            after.ino(),
            after.len(),
            after.mtime(),
            after.mtime_nsec(),
        ) != (
            initial_meta.dev(),
            initial_meta.ino(),
            initial_meta.len(),
            initial_meta.mtime(),
            initial_meta.mtime_nsec(),
        ) {
            return Err(
                "plugin artifact was modified while reading; retry after build finishes".to_owned(),
            );
        }
        out.sync_all()
            .map_err(|e| format!("staging {}: sync: {e}", tmp.display()))?;
        drop(out);
        fs::rename(&tmp, &fin).map_err(|e| format!("staging {}: rename: {e}", fin.display()))
    })();
    match result {
        Ok(()) => Ok(fin),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Pre-`dlopen` structural bounds validation of the staged dynamic library image.
///
/// Rejects truncated, corrupted, or zero-filled shared objects BEFORE `dlopen` can map past
/// EOF and trigger uncatchable `SIGBUS`/`SIGSEGV` in the dynamic linker.
#[cfg(not(target_os = "macos"))]
pub(super) fn validate_staged_binary(path: &Path, size: u64) -> Result<(), String> {
    let mut f = File::open(path).map_err(|e| format!("validating ELF {}: {e}", path.display()))?;
    if size < 64 {
        return Err(format!(
            "plugin ELF image too small ({size} bytes; truncated artifact?)"
        ));
    }
    let mut ehdr = [0u8; 64];
    f.read_exact(&mut ehdr)
        .map_err(|e| format!("reading ELF header: {e}"))?;
    if &ehdr[0..4] != b"\x7fELF" {
        return Err("plugin artifact is not an ELF shared object (bad magic)".to_owned());
    }
    if ehdr[4] != 2 {
        return Err(format!(
            "plugin ELF class {} unsupported (expected 64-bit ELF)",
            ehdr[4]
        ));
    }
    let expected_data = if cfg!(target_endian = "little") {
        1u8
    } else {
        2u8
    };
    if ehdr[5] != expected_data {
        return Err("plugin ELF endianness does not match host".to_owned());
    }
    let u16_at = |buf: &[u8], off: usize| -> u16 { u16::from_ne_bytes([buf[off], buf[off + 1]]) };
    let u32_at = |buf: &[u8], off: usize| -> u32 {
        u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    };
    let u64_at = |buf: &[u8], off: usize| -> u64 {
        u64::from_ne_bytes([
            buf[off],
            buf[off + 1],
            buf[off + 2],
            buf[off + 3],
            buf[off + 4],
            buf[off + 5],
            buf[off + 6],
            buf[off + 7],
        ])
    };

    let e_type = u16_at(&ehdr, 16);
    if e_type != 3 {
        return Err(format!(
            "plugin ELF type {e_type} is not ET_DYN (shared object)"
        ));
    }
    let e_phoff = u64_at(&ehdr, 32);
    let e_shoff = u64_at(&ehdr, 40);
    let e_phentsize = u64::from(u16_at(&ehdr, 54));
    let e_phnum = u64::from(u16_at(&ehdr, 56));
    let e_shentsize = u64::from(u16_at(&ehdr, 58));
    let e_shnum = u64::from(u16_at(&ehdr, 60));
    let e_shstrndx = u64::from(u16_at(&ehdr, 62));

    if e_phnum == 0 || e_phnum > 512 || !(56..=256).contains(&e_phentsize) {
        return Err(format!(
            "plugin ELF has invalid program header table (phnum={e_phnum}, phentsize={e_phentsize})"
        ));
    }
    let ph_bytes = e_phnum
        .checked_mul(e_phentsize)
        .ok_or_else(|| "plugin ELF program header table size overflow".to_owned())?;
    let ph_end = e_phoff
        .checked_add(ph_bytes)
        .ok_or_else(|| "plugin ELF program header table offset overflow".to_owned())?;
    if ph_end > size {
        return Err(format!(
            "plugin ELF truncated: program header table ends at {ph_end} > file size {size}"
        ));
    }

    let mut ph_buf = vec![0u8; ph_bytes as usize];
    f.seek(SeekFrom::Start(e_phoff))
        .and_then(|_| f.read_exact(&mut ph_buf))
        .map_err(|e| format!("reading ELF program headers: {e}"))?;

    let mut dynamic_range: Option<(u64, u64)> = None;
    let mut load_count = 0u32;
    for i in 0..e_phnum as usize {
        let entry = &ph_buf[i * e_phentsize as usize..(i + 1) * e_phentsize as usize];
        let p_type = u32_at(entry, 0);
        let p_offset = u64_at(entry, 8);
        let p_filesz = u64_at(entry, 32);
        let end = p_offset
            .checked_add(p_filesz)
            .ok_or_else(|| format!("plugin ELF program header {i} offset+filesz overflow"))?;
        if end > size {
            return Err(format!(
                "plugin ELF truncated: segment {i} (type={p_type}) ends at {end} > file size {size}"
            ));
        }
        if p_type == 1 {
            load_count += 1;
        } else if p_type == 2 {
            dynamic_range = Some((p_offset, p_filesz));
        }
    }
    if load_count == 0 {
        return Err("plugin ELF has no PT_LOAD segments".to_owned());
    }
    let (dyn_off, dyn_sz) =
        dynamic_range.ok_or_else(|| "plugin ELF is missing PT_DYNAMIC segment".to_owned())?;
    if !(16..=1024 * 1024).contains(&dyn_sz) {
        return Err(format!(
            "plugin ELF PT_DYNAMIC size {dyn_sz} out of valid bounds"
        ));
    }
    let mut dyn_buf = vec![0u8; dyn_sz as usize];
    f.seek(SeekFrom::Start(dyn_off))
        .and_then(|_| f.read_exact(&mut dyn_buf))
        .map_err(|e| format!("reading ELF PT_DYNAMIC: {e}"))?;
    let mut saw_null = false;
    let mut saw_strtab = false;
    let mut saw_symtab = false;
    for chunk in dyn_buf.as_chunks::<16>().0 {
        let tag = u64_at(chunk, 0);
        let val = u64_at(chunk, 8);
        match tag {
            0 => {
                saw_null = true;
                break;
            }
            5 if val != 0 => saw_strtab = true,
            6 if val != 0 => saw_symtab = true,
            _ => {}
        }
    }
    if !saw_null || !saw_strtab || !saw_symtab {
        return Err(
            "plugin ELF PT_DYNAMIC is incomplete or zero-filled (missing DT_STRTAB/DT_SYMTAB/DT_NULL)"
                .to_owned(),
        );
    }

    if e_shoff != 0 || e_shnum != 0 {
        if e_shnum == 0 || e_shnum > 4096 || !(64..=256).contains(&e_shentsize) {
            return Err(format!(
                "plugin ELF has invalid section header table (shnum={e_shnum}, shentsize={e_shentsize})"
            ));
        }
        let sh_bytes = e_shnum
            .checked_mul(e_shentsize)
            .ok_or_else(|| "plugin ELF section header table size overflow".to_owned())?;
        let sh_end = e_shoff
            .checked_add(sh_bytes)
            .ok_or_else(|| "plugin ELF section header table offset overflow".to_owned())?;
        if sh_end > size {
            return Err(format!(
                "plugin ELF truncated: section header table ends at {sh_end} > file size {size}"
            ));
        }
        let mut sh_buf = vec![0u8; sh_bytes as usize];
        f.seek(SeekFrom::Start(e_shoff))
            .and_then(|_| f.read_exact(&mut sh_buf))
            .map_err(|e| format!("reading ELF section headers: {e}"))?;
        let mut non_null_sections = 0u32;
        for i in 0..e_shnum as usize {
            let entry = &sh_buf[i * e_shentsize as usize..(i + 1) * e_shentsize as usize];
            let sh_type = u32_at(entry, 4);
            let sh_offset = u64_at(entry, 24);
            let sh_size = u64_at(entry, 32);
            if sh_type != 0 {
                non_null_sections += 1;
            }
            // SHT_NOBITS (8) occupies no file bytes.
            if sh_type != 8 && sh_type != 0 {
                let end = sh_offset
                    .checked_add(sh_size)
                    .ok_or_else(|| format!("plugin ELF section {i} offset+size overflow"))?;
                if end > size {
                    return Err(format!(
                        "plugin ELF truncated: section {i} ends at {end} > file size {size}"
                    ));
                }
            }
            if e_shstrndx > 0 && i == e_shstrndx as usize && (sh_type != 3 || sh_size == 0) {
                return Err(
                    "plugin ELF section string table is corrupted or zero-filled".to_owned(),
                );
            }
        }
        if non_null_sections == 0 {
            return Err("plugin ELF section header table is zero-filled".to_owned());
        }
    }
    Ok(())
}

/// Pre-`dlopen` Mach-O 64-bit structural bounds validation on macOS.
#[cfg(target_os = "macos")]
pub(super) fn validate_staged_binary(path: &Path, size: u64) -> Result<(), String> {
    let mut f =
        File::open(path).map_err(|e| format!("validating Mach-O {}: {e}", path.display()))?;
    if size < 32 {
        return Err(format!(
            "plugin Mach-O image too small ({size} bytes; truncated artifact?)"
        ));
    }
    let mut hdr = [0u8; 32];
    f.read_exact(&mut hdr)
        .map_err(|e| format!("reading Mach-O header: {e}"))?;
    let u32_at = |buf: &[u8], off: usize| -> u32 {
        u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    };
    let u64_at = |buf: &[u8], off: usize| -> u64 {
        u64::from_ne_bytes([
            buf[off],
            buf[off + 1],
            buf[off + 2],
            buf[off + 3],
            buf[off + 4],
            buf[off + 5],
            buf[off + 6],
            buf[off + 7],
        ])
    };
    let magic = u32_at(&hdr, 0);
    if magic != 0xfeed_facf {
        return Err(format!(
            "plugin artifact is not a single-arch 64-bit Mach-O dylib (magic 0x{magic:08x}; \
             universal/fat archives are unsupported)"
        ));
    }
    let filetype = u32_at(&hdr, 12);
    // MH_DYLIB (6) or MH_BUNDLE (8)
    if filetype != 6 && filetype != 8 {
        return Err(format!(
            "plugin Mach-O filetype {filetype} is not MH_DYLIB/MH_BUNDLE"
        ));
    }
    let ncmds = u32_at(&hdr, 16) as usize;
    let sizeofcmds = u64::from(u32_at(&hdr, 20));
    if ncmds == 0 || ncmds > 4096 || sizeofcmds > 16 * 1024 * 1024 {
        return Err(format!(
            "plugin Mach-O load commands out of bounds (ncmds={ncmds}, sizeofcmds={sizeofcmds})"
        ));
    }
    let cmd_end = 32u64
        .checked_add(sizeofcmds)
        .ok_or_else(|| "plugin Mach-O sizeofcmds overflow".to_owned())?;
    if cmd_end > size {
        return Err(format!(
            "plugin Mach-O truncated: load commands end at {cmd_end} > file size {size}"
        ));
    }
    let mut cmds = vec![0u8; sizeofcmds as usize];
    f.read_exact(&mut cmds)
        .map_err(|e| format!("reading Mach-O load commands: {e}"))?;
    let mut pos = 0usize;
    let mut seg_count = 0u32;
    let mut symtab: Option<(u64, u64, u64, u64)> = None;
    for i in 0..ncmds {
        if pos + 8 > cmds.len() {
            return Err(format!("plugin Mach-O truncated at load command {i}"));
        }
        let cmd = u32_at(&cmds, pos);
        let cmdsize = u32_at(&cmds, pos + 4) as usize;
        if cmdsize < 8 || pos + cmdsize > cmds.len() {
            return Err(format!(
                "plugin Mach-O load command {i} has invalid cmdsize {cmdsize}"
            ));
        }
        match cmd {
            // LC_SEGMENT_64 = 0x19
            0x19 => {
                if cmdsize < 72 {
                    return Err(format!(
                        "plugin Mach-O LC_SEGMENT_64 command {i} too small ({cmdsize})"
                    ));
                }
                let fileoff = u64_at(&cmds, pos + 40);
                let filesize = u64_at(&cmds, pos + 48);
                let end = fileoff.checked_add(filesize).ok_or_else(|| {
                    format!("plugin Mach-O segment {i} fileoff+filesize overflow")
                })?;
                if end > size {
                    return Err(format!(
                        "plugin Mach-O truncated: segment {i} ends at {end} > file size {size}"
                    ));
                }
                let nsects = u32_at(&cmds, pos + 64) as usize;
                let expected = 72usize.saturating_add(nsects.saturating_mul(80));
                if expected > cmdsize {
                    return Err(format!(
                        "plugin Mach-O segment {i} section table exceeds cmdsize"
                    ));
                }
                for s in 0..nsects {
                    let soff = pos + 72 + s * 80;
                    let sect_size = u64_at(&cmds, soff + 40);
                    let sect_off = u64::from(u32_at(&cmds, soff + 48));
                    let flags = u32_at(&cmds, soff + 64) & 0xff;
                    // S_ZEROFILL (1) / S_GB_ZEROFILL (12) / S_THREAD_LOCAL_ZEROFILL (18)
                    if !matches!(flags, 1 | 12 | 18) && sect_size > 0 {
                        let send = sect_off.checked_add(sect_size).ok_or_else(|| {
                            format!("plugin Mach-O section {s} offset+size overflow")
                        })?;
                        if send > size {
                            return Err(format!(
                                "plugin Mach-O truncated: section {s} ends at {send} > file size {size}"
                            ));
                        }
                    }
                }
                seg_count += 1;
            }
            // LC_SYMTAB = 0x2
            0x2 => {
                if cmdsize < 24 {
                    return Err(format!(
                        "plugin Mach-O LC_SYMTAB command {i} too small ({cmdsize})"
                    ));
                }
                let symoff = u64::from(u32_at(&cmds, pos + 8));
                let nsyms = u64::from(u32_at(&cmds, pos + 12));
                let stroff = u64::from(u32_at(&cmds, pos + 16));
                let strsize = u64::from(u32_at(&cmds, pos + 20));
                symtab = Some((symoff, nsyms, stroff, strsize));
            }
            // LC_DYLD_EXPORTS_TRIE = 0x8000_0033 (linkedit_data_command)
            0x8000_0033 if cmdsize >= 16 => {
                let dataoff = u64::from(u32_at(&cmds, pos + 8));
                let datasize = u64::from(u32_at(&cmds, pos + 12));
                let end = dataoff
                    .checked_add(datasize)
                    .ok_or_else(|| "plugin Mach-O exports trie overflow".to_owned())?;
                if end > size {
                    return Err(format!(
                        "plugin Mach-O truncated: exports trie ends at {end} > file size {size}"
                    ));
                }
            }
            // LC_DYLD_INFO_ONLY = 0x8000_0022
            0x8000_0022 if cmdsize >= 48 => {
                let export_off = u64::from(u32_at(&cmds, pos + 40));
                let export_size = u64::from(u32_at(&cmds, pos + 44));
                let end = export_off
                    .checked_add(export_size)
                    .ok_or_else(|| "plugin Mach-O dyld export overflow".to_owned())?;
                if end > size {
                    return Err(format!(
                        "plugin Mach-O truncated: dyld export ends at {end} > file size {size}"
                    ));
                }
            }
            _ => {}
        }
        pos += cmdsize;
    }
    if seg_count == 0 {
        return Err("plugin Mach-O has no LC_SEGMENT_64 segments".to_owned());
    }
    let (symoff, nsyms, stroff, strsize) =
        symtab.ok_or_else(|| "plugin Mach-O is missing LC_SYMTAB".to_owned())?;
    if nsyms == 0 || strsize == 0 {
        return Err("plugin Mach-O symbol/string table is incomplete or empty".to_owned());
    }
    let sym_end = symoff
        .checked_add(nsyms.saturating_mul(16))
        .ok_or_else(|| "plugin Mach-O symtab overflow".to_owned())?;
    let str_end = stroff
        .checked_add(strsize)
        .ok_or_else(|| "plugin Mach-O strtab overflow".to_owned())?;
    if sym_end > size || str_end > size {
        return Err(format!(
            "plugin Mach-O truncated: symtab/strtab ends past file size {size}"
        ));
    }
    for (label, off, len) in [
        ("symbol table", symoff, nsyms.saturating_mul(16)),
        ("string table", stroff, strsize),
    ] {
        let sample_len = (len.min(4096)) as usize;
        let mut buf = vec![0u8; sample_len];
        f.seek(SeekFrom::Start(off))
            .and_then(|_| f.read_exact(&mut buf))
            .map_err(|e| format!("reading Mach-O {label}: {e}"))?;
        if buf.iter().all(|&b| b == 0) {
            return Err(format!("plugin Mach-O {label} is zero-filled or corrupted"));
        }
    }
    Ok(())
}

/// Ad-hoc sign `path` via `/usr/bin/codesign` with a bounded 5 s `kqueue` (`EVFILT_PROC` /
/// `NOTE_EXIT`) wait on the calling thread — zero background threads, zero PID-reuse race.
#[cfg(target_os = "macos")]
fn codesign(path: &Path) -> Result<(), String> {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::time::{Duration, Instant};

    let mut child = std::process::Command::new("/usr/bin/codesign")
        .args(["-s", "-", "--force", "--"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("running /usr/bin/codesign: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
    let kq_raw = unsafe { libc::kqueue() };
    if kq_raw < 0 {
        let err = io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("kqueue for /usr/bin/codesign: {err}"));
    }
    // SAFETY: `kq_raw >= 0` is a freshly created kqueue descriptor owned solely here.
    let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
    let change = libc::kevent {
        ident: child.id() as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let mut out_ev = libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let mut registered = false;
    let exited = loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break false;
        };
        let ts = libc::timespec {
            tv_sec: rem.as_secs() as libc::time_t,
            tv_nsec: rem.subsec_nanos() as libc::c_long,
        };
        let (ch_ptr, n_ch) = if registered {
            (std::ptr::null(), 0)
        } else {
            registered = true;
            (&change as *const libc::kevent, 1)
        };
        // SAFETY: valid `kq_raw`, optional single `change` entry, writable `out_ev`, valid `ts`.
        let n = unsafe { libc::kevent(kq_raw, ch_ptr, n_ch, &mut out_ev, 1, &ts) };
        if n > 0 {
            if (out_ev.flags & libc::EV_ERROR) != 0 {
                if out_ev.data == libc::ESRCH as isize {
                    break true;
                }
                let ev_err = io::Error::from_raw_os_error(out_ev.data as i32);
                drop(kq);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "kevent EV_ERROR waiting on /usr/bin/codesign: {ev_err}"
                ));
            }
            break true;
        }
        if n == 0 {
            break false;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if err.raw_os_error() == Some(libc::ESRCH) {
            // Child already exited before registration; `child.wait()` will reap it immediately.
            break true;
        }
        drop(kq);
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("kevent waiting on /usr/bin/codesign: {err}"));
    };
    drop(kq);
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "/usr/bin/codesign -s - {} timed out after 5s",
            path.display()
        ));
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting on /usr/bin/codesign: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "/usr/bin/codesign -s - {} failed: {status}",
            path.display()
        ))
    }
}

/// Take the pending `dlerror()` message. Caller holds [`DL_LOCK`].
fn take_dlerror() -> Option<String> {
    // SAFETY: `dlerror` returns null or a NUL-terminated string valid until the next dl*
    // call on this thread; it is copied out before any other dl* call (under DL_LOCK).
    let msg = unsafe { libc::dlerror() };
    if msg.is_null() {
        None
    } else {
        // SAFETY: non-null `dlerror` results are valid C strings (see above).
        Some(
            unsafe { CStr::from_ptr(msg) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// `dlopen(path, RTLD_NOW | RTLD_LOCAL)`. Caller holds [`DL_LOCK`].
fn dlopen_now_local(path: &Path) -> Result<*mut c_void, String> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("staged path {} contains NUL", path.display()))?;
    let _ = take_dlerror();
    // SAFETY: `c_path` is a valid NUL-terminated path. `dlopen` runs the library's
    // initializers; the artifact passed every ownership check above and is a dev plugin
    // the user opted into.
    let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err(format!(
            "dlopen {}: {}",
            path.display(),
            take_dlerror().unwrap_or_else(|| "unknown error".to_owned())
        ));
    }
    Ok(handle)
}

/// `dlsym(handle, symbol)`, refusing a null result. Caller holds [`DL_LOCK`].
fn dlsym_checked(handle: *mut c_void, symbol: &[u8]) -> Result<*mut c_void, String> {
    let c_symbol = CStr::from_bytes_with_nul(symbol)
        .map_err(|_| "plugin symbol name is not NUL-terminated".to_owned())?;
    let _ = take_dlerror();
    // SAFETY: `handle` is a live `dlopen` handle (never closed) and `c_symbol` is a valid C
    // string.
    let sym = unsafe { libc::dlsym(handle, c_symbol.as_ptr()) };
    if sym.is_null() {
        return Err(format!(
            "plugin is missing symbol {}: {}",
            c_symbol.to_string_lossy(),
            take_dlerror().unwrap_or_else(|| "null address".to_owned())
        ));
    }
    Ok(sym)
}
