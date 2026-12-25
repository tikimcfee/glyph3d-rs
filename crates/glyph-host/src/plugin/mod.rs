//! Opt-in dev-only Tier-2 `cdylib` hot-reload host (`UiPluginHost`) backed by the unified
//! [`glyph_plugin_abi::ByteSlicePlugin`] contract.
//!
//! Disabled by default; enabled only when `--stage-dev-plugins`
//! is passed. Every load (Unix only):
//!
//! 1. validates the allowlisted directory (`--stage-plugin-dir`, else the parent of
//!    `--stage-ui-plugin`): canonical, owned by `geteuid()`, not world-writable, every ancestor
//!    owned by root or `geteuid()` and not world-writable unless a root-owned sticky directory;
//! 2. opens the artifact once with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` inside that
//!    directory and checks the open descriptor (`fstat`: regular file, owned by `geteuid()`, not
//!    world-writable, `1..=64 MiB`);
//! 3. streams the bytes from that same descriptor into a fresh `O_CREAT | O_EXCL | O_NOFOLLOW`
//!    `0700` file in a private per-PID staging directory and renames it to a unique
//!    `ui-gen<N>.{so,dylib}` (ad-hoc `codesign`ed on macOS), so later edits to the source path
//!    can't race the load and the dynamic loader never sees a cached path;
//! 4. validates the staged ELF64/Mach-O 64 image bounds (plus a post-copy `fstat` race check)
//!    before `dlopen`ing it with `RTLD_NOW | RTLD_LOCAL` and unlinks the staged file at once
//!    (the mapping keeps the inode alive; the staged file is gone immediately even on `SIGKILL`,
//!    while the empty `<APP_NAME>-plugins-<pid>` directory in `$TMPDIR` is removed on clean Drop);
//! 5. validates the descriptor and runs three smoke invocations whose draw lists must pass
//!    [`glyph_ui::validate_draw_list`] before the candidate replaces the active plugin.
//!
//! **`dlclose` is never called.** Rust `cdylib`s on Linux glibc routinely carry
//! `STB_GNU_UNIQUE` symbols (which make glibc refuse to unload them) and register thread-local
//! destructors through `__cxa_thread_atexit_impl`; unloading such a library while any thread
//! still holds TLS from it runs destructors from unmapped code and crashes with `SIGSEGV`.
//! Every generation stays mapped until process exit, and [`MAX_GENERATIONS_WARN`] bounds how
//! many a dev session should accumulate.
//!
//! With no plugin active, every `build_*` call goes straight to the compiled-in `glyph-ui`
//! builder with zero serialization. With one active, a failed call (error code, caught panic,
//! undecodable or invalid draw list) rolls back to the previous known-good plugin, else to the
//! built-in builders, records a [`PluginRuntimeEvent`], and retries, so a frame never fails.

mod host;
mod invoke;
mod types;
#[cfg(unix)]
mod unix_loader;
mod watcher;

#[cfg(all(test, unix))]
mod test_support;
#[cfg(all(test, unix))]
mod tests;

pub use self::host::*;
pub use self::types::*;
pub use self::watcher::*;
