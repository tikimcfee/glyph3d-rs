//! Host↔guest OS clipboard bridge (`smithay-clipboard` on Wayland, `arboard` on X11/macOS/Windows)
//! plus non-blocking on-demand reads for Stage terminals & UI inputs and Linux `PRIMARY` selection.
//!
//! [`HostClipboard`] is the one owner of the last text synced in either direction for the nested
//! Wayland bridge (`last_synced`), while explicit paste reads ([`HostClipboard::request_read`])
//! bypass deduplication so repeated pastes always deliver the current clipboard contents.
//!
//! OS clipboard IPC runs on a dedicated worker thread bound to `winit`'s [`OwnedDisplayHandle`]
//! so a stalled desktop clipboard owner never blocks the compositor UI/render thread and no output
//! `Window` is retained past its close. Callers must drop [`HostClipboard`] inside
//! `ApplicationHandler::exiting` before `EventLoop::run_app` tears down `wl_display`.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use winit::event_loop::OwnedDisplayHandle;

/// Maximum UTF-8 byte length bridged between host and guest clipboards (4 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

/// Which OS clipboard selection buffer a read or write targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClipboardTarget {
    /// Standard desktop clipboard (`Cmd+C/V`, `Ctrl+Shift+C/V`, OSC 52 `"c"`).
    Clipboard,
    /// Linux `PRIMARY` selection (copy-on-select, middle-click paste, OSC 52 `"p"`).
    /// No-op on non-Linux platforms.
    Primary,
}

/// Completed non-blocking clipboard read requested via [`HostClipboard::request_read`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardReadResult {
    pub req_id: u64,
    pub target: ClipboardTarget,
    pub text: Option<String>,
}

enum WorkerCmd {
    SyncHost,
    Read {
        req_id: u64,
        target: ClipboardTarget,
    },
    Write {
        target: ClipboardTarget,
        text: String,
    },
    Clear {
        target: ClipboardTarget,
    },
    Stop,
}

struct WorkerBackend {
    tx: Option<Sender<WorkerCmd>>,
    latest_read: Arc<Mutex<Option<Option<String>>>>,
    pending_reads: Arc<Mutex<VecDeque<ClipboardReadResult>>>,
    join: Option<JoinHandle<()>>,
}

impl Drop for WorkerBackend {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCmd::Stop);
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct MemoryBackend {
    clipboard: Option<String>,
    primary: Option<String>,
    pending_reads: VecDeque<ClipboardReadResult>,
}

enum Backend {
    Worker(WorkerBackend),
    /// Plain in-memory clipboard + primary buffers standing in for the OS in tests.
    #[cfg(test)]
    Memory(MemoryBackend),
}

/// The host OS clipboard plus the loop-breaking `last_synced` text for nested Wayland sync.
pub struct HostClipboard {
    backend: Backend,
    last_synced: Option<String>,
}

fn clamp_clipboard_text(text: String) -> Option<String> {
    if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    Some(text)
}

#[cfg(target_os = "linux")]
enum OsClipboard {
    Wayland(smithay_clipboard::Clipboard),
    Arboard(arboard::Clipboard),
    Unavailable,
}

#[cfg(not(target_os = "linux"))]
enum OsClipboard {
    Arboard(arboard::Clipboard),
    Unavailable,
}

impl OsClipboard {
    fn open(display: &OwnedDisplayHandle) -> Self {
        #[cfg(target_os = "linux")]
        {
            use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
            if let Ok(handle) = display.display_handle() {
                if let RawDisplayHandle::Wayland(wl) = handle.as_raw() {
                    // SAFETY: `wl.display` belongs to `display` (`OwnedDisplayHandle`), and
                    // `StageApp::exiting` drops `HostClipboard` (joining this worker thread and
                    // dropping `smithay_clipboard::Clipboard`) before `EventLoop` drops `wl_display`.
                    let clipboard =
                        unsafe { smithay_clipboard::Clipboard::new(wl.display.as_ptr()) };
                    return Self::Wayland(clipboard);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = display;
        match arboard::Clipboard::new() {
            Ok(c) => Self::Arboard(c),
            Err(e) => {
                log::warn!("glyph-host: no host clipboard: {e}");
                Self::Unavailable
            }
        }
    }

    fn get_text(&mut self, target: ClipboardTarget) -> Option<String> {
        let text = match target {
            ClipboardTarget::Clipboard => match self {
                #[cfg(target_os = "linux")]
                Self::Wayland(c) => c.load().ok(),
                Self::Arboard(c) => c.get_text().ok(),
                Self::Unavailable => None,
            },
            ClipboardTarget::Primary => {
                #[cfg(target_os = "linux")]
                {
                    match self {
                        Self::Wayland(c) => c.load_primary().ok(),
                        Self::Arboard(c) => {
                            use arboard::{GetExtLinux, LinuxClipboardKind};
                            c.get().clipboard(LinuxClipboardKind::Primary).text().ok()
                        }
                        Self::Unavailable => None,
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    None
                }
            }
        };
        text.and_then(clamp_clipboard_text)
    }

    fn set_text(&mut self, target: ClipboardTarget, text: String) {
        let Some(text) = clamp_clipboard_text(text) else {
            return;
        };
        match target {
            ClipboardTarget::Clipboard => match self {
                #[cfg(target_os = "linux")]
                Self::Wayland(c) => c.store(text),
                Self::Arboard(c) => {
                    if let Err(e) = c.set_text(text) {
                        log::warn!("glyph-host: host clipboard write failed: {e}");
                    }
                }
                Self::Unavailable => {}
            },
            ClipboardTarget::Primary => {
                #[cfg(target_os = "linux")]
                {
                    match self {
                        Self::Wayland(c) => c.store_primary(text),
                        Self::Arboard(c) => {
                            use arboard::{LinuxClipboardKind, SetExtLinux};
                            if let Err(e) =
                                c.set().clipboard(LinuxClipboardKind::Primary).text(text)
                            {
                                log::warn!("glyph-host: primary selection write failed: {e}");
                            }
                        }
                        Self::Unavailable => {}
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = text;
                }
            }
        }
    }

    fn clear_text(&mut self, target: ClipboardTarget) {
        match target {
            ClipboardTarget::Clipboard => match self {
                #[cfg(target_os = "linux")]
                Self::Wayland(c) => c.store(String::new()),
                Self::Arboard(c) => {
                    if let Err(e) = c.clear() {
                        log::warn!("glyph-host: host clipboard clear failed: {e}");
                    }
                }
                Self::Unavailable => {}
            },
            ClipboardTarget::Primary => {
                #[cfg(target_os = "linux")]
                {
                    match self {
                        Self::Wayland(c) => c.store_primary(String::new()),
                        Self::Arboard(c) => {
                            use arboard::{ClearExtLinux, LinuxClipboardKind};
                            if let Err(e) = c.clear_with().clipboard(LinuxClipboardKind::Primary) {
                                log::warn!("glyph-host: primary selection clear failed: {e}");
                            }
                        }
                        Self::Unavailable => {}
                    }
                }
            }
        }
    }
}

fn run_worker(
    display: OwnedDisplayHandle,
    rx: Receiver<WorkerCmd>,
    latest_read: Arc<Mutex<Option<Option<String>>>>,
    pending_reads: Arc<Mutex<VecDeque<ClipboardReadResult>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut os = OsClipboard::open(&display);
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::SyncHost => {
                let text = os.get_text(ClipboardTarget::Clipboard);
                {
                    let mut guard = latest_read
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *guard = Some(text);
                }
                wake();
            }
            WorkerCmd::Read { req_id, target } => {
                let text = os.get_text(target);
                {
                    let mut guard = pending_reads
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.push_back(ClipboardReadResult {
                        req_id,
                        target,
                        text,
                    });
                }
                wake();
            }
            WorkerCmd::Write { target, text } => {
                os.set_text(target, text);
            }
            WorkerCmd::Clear { target } => {
                os.clear_text(target);
            }
            WorkerCmd::Stop => break,
        }
    }
    // Explicitly drop OS clipboard while `display` is still alive in this scope.
    drop(os);
    let _ = &display;
}

impl HostClipboard {
    /// Open the OS clipboard on a dedicated worker thread tied to `display` (`OwnedDisplayHandle`).
    ///
    /// `wake` is called whenever an asynchronous read completes so the event loop can drain
    /// [`Self::take_host_update`] and [`Self::drain_read_results`]. Drop this struct in
    /// `ApplicationHandler::exiting` so `smithay-clipboard` shuts down before `wl_display` closes.
    #[must_use]
    pub fn new(display: OwnedDisplayHandle, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        let latest_read = Arc::new(Mutex::new(None));
        let pending_reads = Arc::new(Mutex::new(VecDeque::new()));
        let latest_for_thread = Arc::clone(&latest_read);
        let pending_for_thread = Arc::clone(&pending_reads);
        let join = thread::Builder::new()
            .name("glyph-clipboard".to_owned())
            .spawn(move || run_worker(display, rx, latest_for_thread, pending_for_thread, wake))
            .ok();
        let tx = if join.is_some() { Some(tx) } else { None };
        Self {
            backend: Backend::Worker(WorkerBackend {
                tx,
                latest_read,
                pending_reads,
                join,
            }),
            last_synced: None,
        }
    }

    /// Write `text` to the host clipboard (empty or oversized text is ignored).
    pub fn set_text(&mut self, text: String) {
        self.set_target_text(ClipboardTarget::Clipboard, text);
    }

    /// Write `text` to the Linux `PRIMARY` selection (no-op on non-Linux platforms; empty or
    /// oversized text is ignored).
    pub fn set_primary_text(&mut self, text: String) {
        self.set_target_text(ClipboardTarget::Primary, text);
    }

    /// Write `text` to `target` (empty or oversized text is ignored).
    pub fn set_target_text(&mut self, target: ClipboardTarget, text: String) {
        let Some(text) = clamp_clipboard_text(text) else {
            return;
        };
        match &mut self.backend {
            Backend::Worker(w) => {
                if let Some(tx) = &w.tx {
                    let _ = tx.send(WorkerCmd::Write { target, text });
                }
            }
            #[cfg(test)]
            Backend::Memory(mem) => match target {
                ClipboardTarget::Clipboard => mem.clipboard = Some(text),
                ClipboardTarget::Primary => mem.primary = Some(text),
            },
        }
    }

    /// Explicitly clear `target` (used for empty `OSC 52 ; <sel> ; ST` clears).
    pub fn clear_target(&mut self, target: ClipboardTarget) {
        if target == ClipboardTarget::Clipboard {
            self.last_synced = None;
        }
        match &mut self.backend {
            Backend::Worker(w) => {
                if let Some(tx) = &w.tx {
                    let _ = tx.send(WorkerCmd::Clear { target });
                }
            }
            #[cfg(test)]
            Backend::Memory(mem) => match target {
                ClipboardTarget::Clipboard => mem.clipboard = None,
                ClipboardTarget::Primary => mem.primary = None,
            },
        }
    }

    /// Queue a non-blocking, non-deduplicated read of the standard clipboard for `req_id`
    /// (completed results arrive via [`Self::drain_read_results`]).
    pub fn request_read(&mut self, req_id: u64) {
        self.request_read_target(req_id, ClipboardTarget::Clipboard);
    }

    /// Queue a non-blocking, non-deduplicated read of `target` for `req_id`.
    pub fn request_read_target(&mut self, req_id: u64, target: ClipboardTarget) {
        match &mut self.backend {
            Backend::Worker(w) => {
                if let Some(tx) = &w.tx {
                    let _ = tx.send(WorkerCmd::Read { req_id, target });
                }
            }
            #[cfg(test)]
            Backend::Memory(mem) => {
                let text = match target {
                    ClipboardTarget::Clipboard => mem.clipboard.clone(),
                    ClipboardTarget::Primary => mem.primary.clone(),
                }
                .and_then(clamp_clipboard_text);
                mem.pending_reads.push_back(ClipboardReadResult {
                    req_id,
                    target,
                    text,
                });
            }
        }
    }

    /// Drain all completed non-deduplicated clipboard read results queued by [`Self::request_read`]
    /// or [`Self::request_read_target`].
    pub fn drain_read_results(&mut self) -> Vec<ClipboardReadResult> {
        match &mut self.backend {
            Backend::Worker(w) => {
                let mut guard = w
                    .pending_reads
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.drain(..).collect()
            }
            #[cfg(test)]
            Backend::Memory(mem) => mem.pending_reads.drain(..).collect(),
        }
    }

    /// Queue a non-blocking host clipboard sync read (called on host window focus gain for
    /// host->Wayland guest bridging).
    pub fn request_host_sync(&self) {
        match &self.backend {
            Backend::Worker(w) => {
                if let Some(tx) = &w.tx {
                    let _ = tx.send(WorkerCmd::SyncHost);
                }
            }
            #[cfg(test)]
            Backend::Memory(_) => {}
        }
    }

    /// Drain any completed async host clipboard read and return text that changed since the last
    /// sync (`None` when unchanged, empty, or oversized). Clears `last_synced` when the host
    /// clipboard becomes empty or non-text so re-copying the same text in a guest works.
    pub fn take_host_update(&mut self) -> Option<String> {
        let read_result = match &mut self.backend {
            Backend::Worker(w) => {
                let mut guard = w
                    .latest_read
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.take()?
            }
            #[cfg(test)]
            Backend::Memory(mem) => mem.clipboard.clone().and_then(clamp_clipboard_text),
        };
        self.apply_host_read(read_result)
    }

    fn apply_host_read(&mut self, text: Option<String>) -> Option<String> {
        let Some(text) = text else {
            self.last_synced = None;
            return None;
        };
        if self.last_synced.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.last_synced = Some(text.clone());
        Some(text)
    }

    /// Last clipboard text synchronized between host and guests, if known.
    #[must_use]
    pub fn last_synced(&self) -> Option<&str> {
        self.last_synced.as_deref()
    }

    /// A guest client or Stage terminal wrote the clipboard: write it to the host clipboard and
    /// update `last_synced` so focus-gain sync never echoes it back.
    pub fn on_guest_selection(&mut self, text: String) {
        let Some(text) = clamp_clipboard_text(text) else {
            return;
        };
        if self.last_synced.as_deref() == Some(text.as_str()) {
            return;
        }
        self.last_synced = Some(text.clone());
        self.set_text(text);
    }

    /// Write text copied by Stage itself (terminal/UI copy or OSC 52 `"c"`), always writing to
    /// the OS clipboard even if it matches `last_synced`, and updating `last_synced`.
    pub fn write_from_stage(&mut self, text: String) {
        let Some(text) = clamp_clipboard_text(text) else {
            return;
        };
        self.last_synced = Some(text.clone());
        self.set_text(text);
    }
}

#[cfg(test)]
impl HostClipboard {
    /// An in-process synchronous clipboard with no OS behind it (for unit tests across `glyph-host`).
    pub(crate) fn in_memory() -> Self {
        Self {
            backend: Backend::Memory(MemoryBackend::default()),
            last_synced: None,
        }
    }

    /// Read the in-memory clipboard synchronously (`None` for the async worker backend).
    pub(crate) fn get_text_in_memory(&self) -> Option<String> {
        match &self.backend {
            Backend::Memory(mem) => mem.clipboard.clone().and_then(clamp_clipboard_text),
            Backend::Worker(_) => None,
        }
    }

    /// Read the in-memory Linux `PRIMARY` selection synchronously.
    pub(crate) fn get_primary_in_memory(&self) -> Option<String> {
        match &self.backend {
            Backend::Memory(mem) => mem.primary.clone().and_then(clamp_clipboard_text),
            Backend::Worker(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_selection_reaches_the_host_once_and_never_echoes_back() {
        let mut cb = HostClipboard::in_memory();
        assert_eq!(cb.get_text_in_memory(), None);
        assert_eq!(cb.take_host_update(), None);

        cb.on_guest_selection("from guest".to_owned());
        assert_eq!(cb.get_text_in_memory().as_deref(), Some("from guest"));
        assert_eq!(cb.take_host_update(), None);

        cb.on_guest_selection(String::new());
        assert_eq!(cb.get_text_in_memory().as_deref(), Some("from guest"));
    }

    #[test]
    fn host_change_goes_to_the_guest_once_and_its_echo_is_ignored() {
        let mut cb = HostClipboard::in_memory();
        cb.set_text("from host".to_owned());
        assert_eq!(cb.take_host_update().as_deref(), Some("from host"));
        assert_eq!(
            cb.take_host_update(),
            None,
            "unchanged host text is sent once"
        );

        cb.set_text("sentinel".to_owned());
        let _ = cb.take_host_update();
        cb.set_text("from host".to_owned());
        assert_eq!(cb.take_host_update().as_deref(), Some("from host"));
        cb.set_text("tampered".to_owned());
        cb.on_guest_selection("from host".to_owned());
        assert_eq!(
            cb.get_text_in_memory().as_deref(),
            Some("tampered"),
            "the guest's echo of synced text is not written to the host"
        );

        cb.on_guest_selection("new guest text".to_owned());
        assert_eq!(cb.get_text_in_memory().as_deref(), Some("new guest text"));
        assert_eq!(cb.take_host_update(), None);
    }

    #[test]
    fn empty_host_clipboard_clears_last_synced_and_oversized_text_is_dropped() {
        let mut cb = HostClipboard::in_memory();
        cb.on_guest_selection("hello".to_owned());
        assert_eq!(cb.get_text_in_memory().as_deref(), Some("hello"));

        // Simulate host clipboard clearing (e.g. user copied an image -> non-text).
        if let Backend::Memory(mem) = &mut cb.backend {
            mem.clipboard = None;
        }
        assert_eq!(cb.take_host_update(), None);

        // Copying the same text again in a guest must propagate now that host cleared.
        cb.on_guest_selection("hello".to_owned());
        assert_eq!(cb.get_text_in_memory().as_deref(), Some("hello"));

        // Oversized payloads (> 4 MiB) are rejected.
        let huge = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        cb.on_guest_selection(huge);
        assert_eq!(cb.get_text_in_memory().as_deref(), Some("hello"));
    }

    #[test]
    fn empty_writes_are_ignored() {
        let mut cb = HostClipboard::in_memory();
        cb.set_text(String::new());
        assert_eq!(cb.get_text_in_memory(), None);
    }

    #[test]
    fn request_read_is_non_deduplicated_and_supports_primary_buffer() {
        let mut cb = HostClipboard::in_memory();
        cb.write_from_stage("paste me".to_owned());
        cb.set_primary_text("middle click".to_owned());

        // Repeated explicit reads return the same text every time without dedup.
        cb.request_read(1);
        cb.request_read(2);
        cb.request_read_target(3, ClipboardTarget::Primary);
        let results = cb.drain_read_results();
        assert_eq!(
            results,
            vec![
                ClipboardReadResult {
                    req_id: 1,
                    target: ClipboardTarget::Clipboard,
                    text: Some("paste me".to_owned()),
                },
                ClipboardReadResult {
                    req_id: 2,
                    target: ClipboardTarget::Clipboard,
                    text: Some("paste me".to_owned()),
                },
                ClipboardReadResult {
                    req_id: 3,
                    target: ClipboardTarget::Primary,
                    text: Some("middle click".to_owned()),
                },
            ]
        );
        assert!(cb.drain_read_results().is_empty());

        cb.clear_target(ClipboardTarget::Primary);
        assert_eq!(cb.get_primary_in_memory(), None);
    }
}
