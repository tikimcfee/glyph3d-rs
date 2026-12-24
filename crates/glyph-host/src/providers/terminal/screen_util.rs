//! Pure cell-screen utilities: title resolution, screen-cell link lookup, status-line overlays,
//! waiting-reason phrasing, and grapheme-aware word wrapping.

use glyph_ui::links::{classify_uri, is_same_host, link_at_byte, resolve_file_ref, LinkKind};
use term_cells::{rgb, Cell, Screen};
use term_session::{find_screen_link_with, PlainLinkMatch};

use crate::links::{LinkOrigin, ResolvedTerminalLink};

/// What a terminal's title bar shows: its shared label, else the program's title.
pub(super) fn shown_title<'a>(label: &'a str, program_title: &'a str) -> &'a str {
    if label.is_empty() {
        program_title
    } else {
        label
    }
}

/// Pure screen-cell link lookup shared by [`super::TerminalProvider::link_at_px`] and unit tests.
///
/// Checks `OSC 8` hyperlinks (`Screen::hyperlink_range_at`) first, then falls back to scanning the
/// soft-wrapped [`term_cells::LogicalLine`] with [`glyph_ui::links::link_at_byte`].
/// When `origin` is [`LinkOrigin::Local`] and `resolved.host` matches `local_host` (e.g. from
/// standard shell `OSC 7;file://$HOSTNAME$PWD` or GNU `ls --hyperlink`), `resolved.host` is
/// normalized to `None` while genuinely foreign hosts stay preserved.
#[must_use]
pub fn resolve_screen_link_at_cell(
    screen: &Screen,
    col: u16,
    row: u16,
    cwd: Option<&str>,
    origin: LinkOrigin,
    local_host: Option<&str>,
) -> Option<ResolvedTerminalLink> {
    let matched = find_screen_link_with(screen, col, row, classify_uri, |text, byte_idx| {
        let detected = link_at_byte(text, byte_idx)?;
        Some(PlainLinkMatch {
            kind: detected.kind,
            raw: detected.raw,
            byte_start: detected.byte_start,
            byte_end: detected.byte_end,
        })
    })?;
    let resolved_file = match &matched.kind {
        LinkKind::FileRef(target) => {
            let mut resolved = resolve_file_ref(target, cwd);
            match &origin {
                LinkOrigin::Local => {
                    if let (Some(h), Some(local)) = (resolved.host.as_deref(), local_host) {
                        if is_same_host(h, local) {
                            resolved.host = None;
                        }
                    }
                }
                LinkOrigin::Remote { host } => {
                    if resolved.host.is_none() {
                        resolved.host = Some(host.clone());
                    }
                }
            }
            Some(resolved)
        }
        _ => None,
    };
    Some(ResolvedTerminalLink {
        kind: matched.kind,
        raw: matched.raw,
        resolved_file,
        origin,
        cell_spans: matched.cell_spans,
        from_osc8: matched.from_osc8,
    })
}

pub(super) fn write_screen_line(screen: &mut Screen, row: u16, text: &str, fg: u32) {
    if row >= screen.rows {
        return;
    }
    let cols = screen.cols as usize;
    let row_start = usize::from(row) * cols;
    for cell in &mut screen.cells[row_start..row_start + cols] {
        *cell = Cell::BLANK;
    }
    let mut col = 0usize;
    for (cluster, width) in glyph_ui::grapheme_clusters(text) {
        if width == 0 {
            continue;
        }
        if col + width > cols {
            break;
        }
        let mut chars = cluster.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        let content = if chars.next().is_none() {
            first as u32
        } else {
            let idx = u32::try_from(screen.clusters.len()).unwrap_or(u32::MAX);
            screen.clusters.push(cluster.to_owned());
            term_cells::CLUSTER_BASE.saturating_add(idx)
        };
        screen.cells[row_start + col] = Cell {
            content,
            fg,
            bg: 0,
            ul: 0,
            attrs: 0,
            width: width as u8,
            _pad: 0,
        };
        if width == 2 {
            screen.cells[row_start + col + 1] = Cell {
                content: 0,
                fg: 0,
                bg: 0,
                ul: 0,
                attrs: 0,
                width: 0,
                _pad: 0,
            };
        }
        col += width;
    }
    screen.touch_row(row);
}

/// `screen` with [`plain_why`] wrapped onto its bottom rows, dimmed, and the cursor hidden.
pub(super) fn with_status_line(screen: &Screen, why: &str) -> Screen {
    let mut out = screen.clone();
    out.reset_id();
    let lines = wrap_words(plain_why(why), usize::from(out.cols));
    let first = out.rows.saturating_sub(lines.len() as u16);
    for (row, line) in (first..out.rows).zip(&lines) {
        write_screen_line(&mut out, row, line, rgb(0x88, 0x94, 0xa8));
    }
    out.cursor.visible = false;
    out
}

/// What a waiting window says about `why`: one plain sentence for the reasons people meet, else
/// `why` itself. The full reason goes to the log and to Inspect (`waiting`).
pub(super) fn plain_why(why: &str) -> &str {
    let w = why.to_ascii_lowercase();
    if w.starts_with("termd restarting") {
        "Reconnecting to the terminal service."
    } else if w.starts_with("termd disconnected") || w.contains("namespace") && w.contains("gone") {
        "Disconnected: the terminal service stopped. Waiting for it to come back."
    } else if ["host_offline", "bus_down", "not_ready", "bus stream"]
        .iter()
        .any(|k| w.contains(k))
    {
        "The host is not reachable. Waiting for it to come back."
    } else if [
        "not running",
        "no such file",
        "connection refused",
        "not found",
    ]
    .iter()
    .any(|k| w.contains(k))
    {
        "The terminal service is not running. Waiting for it to start."
    } else {
        why
    }
}

/// `text` broken at spaces into lines of at most `cols` display columns (a longer word is cut
/// on extended grapheme cluster boundaries).
pub(super) fn wrap_words(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_cols = 0usize;
    for word in text.split_whitespace() {
        let word_cols = glyph_ui::display_width(word);
        if line_cols > 0 && line_cols + 1 + word_cols <= cols {
            line.push(' ');
            line.push_str(word);
            line_cols += 1 + word_cols;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            line_cols = 0;
        }
        if word_cols <= cols {
            line.push_str(word);
            line_cols = word_cols;
            continue;
        }
        for (cluster, w) in glyph_ui::grapheme_clusters(word) {
            if !line.is_empty() && line_cols + w > cols {
                lines.push(std::mem::take(&mut line));
                line_cols = 0;
            }
            line.push_str(cluster);
            line_cols += w;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}
