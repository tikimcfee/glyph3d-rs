//! Host↔guest OS clipboard bridge (`smithay-clipboard` on Wayland, `arboard` on X11/macOS/Windows)
//! used to synchronize `glyph-wayland`'s `SelectionChanged` / `SetSelection` with the host desktop.
//!
//! [`HostClipboard`] is the one owner of the last text synced in either direction, which keeps
//! the bridge loop-free: a guest selection written to the host is not read back as a host change,
//! and a host change handed to the guest is not written back when the guest echoes it.
//!
//! OS clipboard IPC runs on a dedicated worker thread bound to `winit`'s [`OwnedDisplayHandle`]
//! so a stalled desktop clipboard owner never blocks the compositor UI/render thread and no output
//! `Window` is retained past its close. Callers must drop [`HostClipboard`] inside
//! `ApplicationHandler::exiting` before `EventLoop::run_app` tears down `wl_display`.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use winit::event_loop::OwnedDisplayHandle;

/// Maximum UTF-8 byte length bridged between host and guest clipboards (4 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

enum WorkerCmd {
    Read,
    Write(String),
    Stop,
}

struct WorkerBackend {
    tx: Option<Sender<WorkerCmd>>,
    latest_read: Arc<Mutex<Option<Option<String>>>>,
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

enum Backend {
    Worker(WorkerBackend),
    /// A plain in-memory string, standing in for the OS in tests.
    #[cfg(test)]
    Memory(Option<String>),
}

/// The host OS clipboard plus the loop-breaking `last_synced` text.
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

    fn get_text(&mut self) -> Option<String> {
        let text = match self {
            #[cfg(target_os = "linux")]
            Self::Wayland(c) => c.load().ok(),
            Self::Arboard(c) => c.get_text().ok(),
            Self::Unavailable => None,
        };
        text.and_then(clamp_clipboard_text)
    }

    fn set_text(&mut self, text: String) {
        let Some(text) = clamp_clipboard_text(text) else {
            return;
        };
        match self {
            #[cfg(target_os = "linux")]
            Self::Wayland(c) => c.store(text),
            Self::Arboard(c) => {
                if let Err(e) = c.set_text(text) {
                    log::warn!("glyph-host: host clipboard write failed: {e}");
                }
            }
            Self::Unavailable => {}
        }
    }
}

fn run_worker(
    display: OwnedDisplayHandle,
    rx: Receiver<WorkerCmd>,
    latest_read: Arc<Mutex<Option<Option<String>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut os = OsClipboard::open(&display);
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Read => {
                let text = os.get_text();
                {
                    let mut guard = latest_read
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *guard = Some(text);
                }
                wake();
            }
            WorkerCmd::Write(text) => {
                os.set_text(text);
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
    /// `wake` is called whenever an asynchronous [`Self::request_host_sync`] completes so the
    /// event loop can drain [`Self::take_host_update`]. Drop this struct in
    /// `ApplicationHandler::exiting` so `smithay-clipboard` shuts down before `wl_display` closes.
    #[must_use]
    pub fn new(display: OwnedDisplayHandle, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        let latest_read = Arc::new(Mutex::new(None));
        let latest_for_thread = Arc::clone(&latest_read);
        let join = thread::Builder::new()
            .name("glyph-clipboard".to_owned())
            .spawn(move || run_worker(display, rx, latest_for_thread, wake))
            .ok();
        let tx = if join.is_some() { Some(tx) } else { None };
        Self {
            backend: Backend::Worker(WorkerBackend {
                tx,
                latest_read,
                join,
            }),
            last_synced: None,
        }
    }

    /// Write `text` to the host clipboard (empty or oversized text is ignored).
    pub fn set_text(&mut self, text: String) {
        let Some(text) = clamp_clipboard_text(text) else {
            return;
        };
        match &mut self.backend {
            Backend::Worker(w) => {
                if let Some(tx) = &w.tx {
                    let _ = tx.send(WorkerCmd::Write(text));
                }
            }
            #[cfg(test)]
            Backend::Memory(t) => *t = Some(text),
        }
    }

    /// Queue a non-blocking host clipboard read (called on host window focus gain).
    pub fn request_host_sync(&self) {
        match &self.backend {
            Backend::Worker(w) => {
                if let Some(tx) = &w.tx {
                    let _ = tx.send(WorkerCmd::Read);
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
            Backend::Memory(t) => t.clone().and_then(clamp_clipboard_text),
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

    /// A guest client set its selection (`WaylandRoute::SelectionChanged`): write it to the host
    /// unless it is empty, exceeds [`MAX_CLIPBOARD_BYTES`], or equals the last synced text.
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
}

#[cfg(test)]
mod tests {
    use super::*;

    impl HostClipboard {
        /// An in-process synchronous clipboard with no OS behind it.
        fn in_memory() -> Self {
            Self {
                backend: Backend::Memory(None),
                last_synced: None,
            }
        }

        /// Read the in-memory clipboard synchronously (returns `None` for the async worker backend).
        fn get_text(&mut self) -> Option<String> {
            match &mut self.backend {
                Backend::Memory(t) => t.clone().and_then(clamp_clipboard_text),
                Backend::Worker(_) => None,
            }
        }
    }

    #[test]
    fn guest_selection_reaches_the_host_once_and_never_echoes_back() {
        let mut cb = HostClipboard::in_memory();
        assert_eq!(cb.get_text(), None);
        assert_eq!(cb.take_host_update(), None);

        cb.on_guest_selection("from guest".to_owned());
        assert_eq!(cb.get_text().as_deref(), Some("from guest"));
        assert_eq!(cb.take_host_update(), None);

        cb.on_guest_selection(String::new());
        assert_eq!(cb.get_text().as_deref(), Some("from guest"));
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
            cb.get_text().as_deref(),
            Some("tampered"),
            "the guest's echo of synced text is not written to the host"
        );

        cb.on_guest_selection("new guest text".to_owned());
        assert_eq!(cb.get_text().as_deref(), Some("new guest text"));
        assert_eq!(cb.take_host_update(), None);
    }

    #[test]
    fn empty_host_clipboard_clears_last_synced_and_oversized_text_is_dropped() {
        let mut cb = HostClipboard::in_memory();
        cb.on_guest_selection("hello".to_owned());
        assert_eq!(cb.get_text().as_deref(), Some("hello"));

        // Simulate host clipboard clearing (e.g. user copied an image -> non-text).
        if let Backend::Memory(slot) = &mut cb.backend {
            *slot = None;
        }
        assert_eq!(cb.take_host_update(), None);

        // Copying the same text again in a guest must propagate now that host cleared.
        cb.on_guest_selection("hello".to_owned());
        assert_eq!(cb.get_text().as_deref(), Some("hello"));

        // Oversized payloads (> 4 MiB) are rejected.
        let huge = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        cb.on_guest_selection(huge);
        assert_eq!(cb.get_text().as_deref(), Some("hello"));
    }

    #[test]
    fn empty_writes_are_ignored() {
        let mut cb = HostClipboard::in_memory();
        cb.set_text(String::new());
        assert_eq!(cb.get_text(), None);
    }
}
