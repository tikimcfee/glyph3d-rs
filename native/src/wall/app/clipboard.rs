//! The clipboard, the Linux primary selection, and files dropped on the window.

use std::path::PathBuf;

use wall_core::store::FullscreenMode;
#[cfg(target_os = "linux")]
use winit::window::Window;

use super::{pointer::smart_zoom_target_at, pointer::SmartZoomTarget, App};

/// Linux `PRIMARY` selection bridge (middle-click paste & copy-on-select).
///
/// Speaks Wayland (`zwp_primary_selection_device_manager_v1` via `smithay-clipboard`) when the
/// window owns a Wayland display handle, and X11 (`XA_PRIMARY` via a persistent `arboard::Clipboard`
/// so selection ownership stays alive after `set_text`) otherwise.
#[cfg(target_os = "linux")]
pub(super) struct LinuxPrimaryClipboard {
    wayland: Option<smithay_clipboard::Clipboard>,
    x11: Option<arboard::Clipboard>,
}

#[cfg(target_os = "linux")]
impl LinuxPrimaryClipboard {
    pub(super) fn new(window: &Window) -> Self {
        use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
        if let Ok(handle) = window.display_handle() {
            if let RawDisplayHandle::Wayland(wl) = handle.as_raw() {
                // SAFETY: `Gfx` drops `linux_primary` before `window`, so `wl.display`
                // stays valid for the full lifetime of `smithay_clipboard::Clipboard`.
                let sc = unsafe { smithay_clipboard::Clipboard::new(wl.display.as_ptr()) };
                return Self {
                    wayland: Some(sc),
                    x11: None,
                };
            }
        }
        Self {
            wayland: None,
            x11: arboard::Clipboard::new().ok(),
        }
    }

    fn get(&mut self) -> Option<String> {
        if let Some(wl) = &self.wayland {
            return wl.load_primary().ok().filter(|s| !s.is_empty());
        }
        if let Some(x11) = &mut self.x11 {
            use arboard::{GetExtLinux, LinuxClipboardKind};
            return x11
                .get()
                .clipboard(LinuxClipboardKind::Primary)
                .text()
                .ok()
                .filter(|s| !s.is_empty());
        }
        None
    }

    fn set(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(wl) = &self.wayland {
            wl.store_primary(text);
            return;
        }
        if let Some(x11) = &mut self.x11 {
            use arboard::{LinuxClipboardKind, SetExtLinux};
            if let Err(e) = x11.set().clipboard(LinuxClipboardKind::Primary).text(text) {
                log::warn!("primary selection write failed: {e}");
            }
        }
    }
}

/// Quote `path` as a POSIX shell token suitable for pasting into an interactive shell.
///
/// Plain ASCII paths containing only `[A-Za-z0-9/._\-+@:,%=]` stay unquoted; every other path
/// (spaces, quotes, `$`, globs, parens, backslashes, newlines, non-ASCII) is wrapped in single
/// quotes with embedded `'` escaped as `'\''`.
fn shell_quote_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let safe_unquoted = !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'/' | b'.' | b'_' | b'-' | b'+' | b'@' | b':' | b',' | b'%' | b'='
                )
        });
    if safe_unquoted {
        raw.into_owned()
    } else {
        format!("'{}'", raw.replace('\'', r"'\''"))
    }
}

/// Format one or more dropped file paths as a space-separated shell-quoted string with a
/// trailing space (matching Terminal.app, Ghostty, kitty, and WezTerm).
fn format_dropped_paths(paths: &[PathBuf]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let mut out = paths
        .iter()
        .map(|p| shell_quote_path(p))
        .collect::<Vec<_>>()
        .join(" ");
    out.push(' ');
    out
}

pub(super) fn hovered_drop_notice(paths: &[PathBuf]) -> Option<String> {
    match paths {
        [] => None,
        [only] => {
            let label = only
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| only.display().to_string());
            Some(format!("drop to paste path: {label}"))
        }
        many => Some(format!("drop to paste {} paths", many.len())),
    }
}

impl App {
    /// The clipboard's text. On Linux it is read through the window's own
    /// clipboard, which speaks Wayland; a fresh `arboard` there speaks X11
    /// alone.
    pub(super) fn read_clipboard(&mut self) -> Option<String> {
        if self.use_memory_clipboard {
            return self.memory_clipboard.clone();
        }
        #[cfg(all(target_os = "linux", feature = "egui-ui"))]
        if let Some(ui) = self.gfx.as_mut().and_then(|g| g.ui.as_mut()) {
            return ui.clipboard_text();
        }
        match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
            Ok(text) => Some(text),
            Err(e) => {
                log::warn!("paste: the clipboard gave no text: {e}");
                None
            }
        }
    }

    pub(super) fn write_clipboard(&mut self, text: String) {
        self.last_copied = Some(text.clone());
        if self.use_memory_clipboard {
            self.memory_clipboard = Some(text);
            return;
        }
        #[cfg(all(target_os = "linux", feature = "egui-ui"))]
        if let Some(ui) = self.gfx.as_mut().and_then(|g| g.ui.as_mut()) {
            ui.set_clipboard_text(text);
            return;
        }
        if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
            log::warn!("copy: the clipboard refused the text: {e}");
        }
    }

    pub(super) fn read_primary_selection(&mut self) -> Option<String> {
        if self.use_memory_clipboard {
            return self.memory_primary.clone().filter(|s| !s.is_empty());
        }
        #[cfg(target_os = "linux")]
        if let Some(g) = &mut self.gfx {
            return g.linux_primary.get();
        }
        None
    }

    pub(super) fn write_primary_selection(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if self.use_memory_clipboard {
            self.memory_primary = Some(text);
        } else {
            #[cfg(target_os = "linux")]
            if let Some(g) = &mut self.gfx {
                g.linux_primary.set(text);
            }
            #[cfg(not(target_os = "linux"))]
            let _ = text;
        }
    }

    pub(super) fn drop_files(&mut self, paths: &[PathBuf]) {
        let payload = format_dropped_paths(paths);
        if payload.is_empty() {
            return;
        }
        if let Some(wall) = &mut self.wall {
            if wall.menu().is_some() {
                let _ = wall.run("wall.menu close");
            }
            let described = wall.frame();
            let target = if let Some(fb) = &described.fullscreen_backdrop {
                match fb.mode {
                    FullscreenMode::Single => Some(fb.target.clone()),
                    FullscreenMode::Group => match smart_zoom_target_at(&described, self.cursor) {
                        SmartZoomTarget::Terminal(id) => {
                            if wall.focused_id() != Some(id.as_str()) {
                                let _ = wall.run(format!("terminal.focus {id}"));
                            }
                            Some(id)
                        }
                        _ => wall.focused_id().map(str::to_owned),
                    },
                }
            } else {
                match smart_zoom_target_at(&described, self.cursor) {
                    SmartZoomTarget::Terminal(id) => {
                        if wall.focused_id() != Some(id.as_str()) {
                            let _ = wall.run(format!("terminal.focus {id}"));
                        }
                        Some(id)
                    }
                    _ => wall.focused_id().map(str::to_owned),
                }
            };
            if let Some(id) = target {
                wall.deliver_clipboard(&id, &payload);
            }
        }
        self.apply_effects();
        self.redraw();
    }

    pub(super) fn flush_dropped_files(&mut self) {
        if self.pending_dropped_files.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.pending_dropped_files);
        self.drop_files(&batch);
    }
}

#[cfg(test)]
mod pointer_fidelity_tests {
    use super::*;

    #[test]
    fn shell_quote_path_and_dropped_file_formatting_escape_unsafe_shell_metacharacters() {
        use std::path::Path;

        assert_eq!(
            shell_quote_path(Path::new("/tmp/plain_file-1.2+ok@host:dir/a=b,c%d")),
            "/tmp/plain_file-1.2+ok@host:dir/a=b,c%d"
        );
        assert_eq!(
            shell_quote_path(Path::new("/tmp/my file's (1) $HOME & *.txt")),
            r"'/tmp/my file'\''s (1) $HOME & *.txt'"
        );
        assert_eq!(shell_quote_path(Path::new("")), "''");
        assert_eq!(
            shell_quote_path(Path::new("/tmp/日本語.rs")),
            "'/tmp/日本語.rs'"
        );

        let batch = vec![
            PathBuf::from("/tmp/clean.rs"),
            PathBuf::from("/tmp/two words'here.txt"),
        ];
        assert_eq!(
            format_dropped_paths(&batch),
            "/tmp/clean.rs '/tmp/two words'\\''here.txt' "
        );
        assert_eq!(
            hovered_drop_notice(&batch[..1]).as_deref(),
            Some("drop to paste path: clean.rs")
        );
        assert_eq!(
            hovered_drop_notice(&batch).as_deref(),
            Some("drop to paste 2 paths")
        );
    }
}
