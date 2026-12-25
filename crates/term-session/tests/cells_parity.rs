//! Live differential parity tests comparing `SubscribeMode::Raw` (`glyph-vt`) against
//! `SubscribeMode::Cells` (protocol 1.11 `CELLS` `0x86` -> `term-session::CellsState`) on the
//! exact same live `g3d-termd` terminal simultaneously.
//!
//! Covers:
//! 1. All 10 real-world recordings in `native/fixtures/wall-replay/*.vt` (`claude-tui`, `vim-rust`,
//!    `vim-screen`, `git-diff`, `git-log-graph`, `top-live`, `man-page`, `ls-color`, `zsh-prompt`,
//!    `term-test-pattern`), plus mid-stream resizes (`80x24 -> 132x40 -> 60x20`).
//! 2. Rich VT feature parity matrix: SGR 16/256/truecolor, bold/dim/italic/blink/inverse/conceal/
//!    strike/overline, all 5 underline styles + underline color, bg-only cells, wide CJK + colored
//!    bg, ZWJ emoji + combining marks, soft-wrapped text & selection helpers (`text`, `block_text`,
//!    `row_text`), OSC 4/10/11/12 overrides & resets, OSC 8 hyperlinks (single-row, soft-wrapped,
//!    linked spaces, wide char, clearing, `link_at`), DECSCNM (`?5h/?5l`), live `Theme` +
//!    `bold_is_bright` 0-RTT switch, primary-screen `HAS_SCROLL` delta + in-place bottom edit,
//!    `DECSTBM` scroll regions, alt-screen, `DECSET 2026`, extended 1.11 `Modes` (`mouse_tracking`,
//!    `mouse_format`, `kitty_keyboard`), mid-stream resizes, and `Op::View` scrollback + live return.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use glyph_vt::Theme;
use term_cells::{rgb, Screen};
use term_session::{
    ConnectOptions, HubOptions, Role, SessionHub, SpawnOptions, SubscribeMode, Target,
    TerminalSession,
};
use termd_client::{Capture, CaptureFormat, Colors, Termd, View, WelcomeExt};

static SEQ: AtomicUsize = AtomicUsize::new(1);

struct ScratchDaemon {
    dir: PathBuf,
    ns: String,
}

impl ScratchDaemon {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/g3d-cp-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        }
        Self {
            dir,
            ns: format!("{tag}-{n}"),
        }
    }

    fn target(&self) -> Target {
        Target::namespace_in(&self.dir, &self.ns)
    }

    /// Starts the scratch daemon (`g3d-termd --daemon`, as a down namespace's spawn does) and
    /// returns once it listens.
    fn start(&self) {
        termd_client::Termd::connect_or_start_with(
            &self.target(),
            "scratch-start",
            termd_client::ConnectOptions::default(),
            Box::new(|| {}),
        )
        .expect("start scratch daemon");
    }
}

impl Drop for ScratchDaemon {
    fn drop(&mut self) {
        if let Ok(client) = Termd::connect_with(
            &self.target(),
            "cells-parity-cleanup",
            ConnectOptions {
                request_timeout: Duration::from_secs(3),
                ..ConnectOptions::default()
            },
            Box::new(|| {}),
        ) {
            let _ = client.stop();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let sock = self.dir.join(format!("termd-{}.sock", self.ns));
        while sock.exists() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct WakeGate {
    mu: Mutex<u64>,
    cv: Condvar,
}

impl WakeGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            mu: Mutex::new(0),
            cv: Condvar::new(),
        })
    }

    fn callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let g = Arc::clone(self);
        Arc::new(move || {
            let mut n = g.mu.lock().unwrap();
            *n += 1;
            g.cv.notify_all();
        })
    }

    fn wait_for(&self, timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if pred() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return pred();
            }
            let guard = self.mu.lock().unwrap();
            let seq = *guard;
            if pred() {
                return true;
            }
            let wait = (deadline - now).min(Duration::from_millis(25));
            let _ = self
                .cv
                .wait_timeout_while(guard, wait, |cur| *cur == seq)
                .unwrap();
        }
    }
}

fn clean_env() -> Option<BTreeMap<String, Option<String>>> {
    let mut env = BTreeMap::new();
    env.insert("LC_ALL".into(), Some("C.UTF-8".into()));
    env.insert("LANG".into(), Some("C.UTF-8".into()));
    env.insert("PATH".into(), Some("/usr/bin:/bin:/usr/local/bin".into()));
    env.insert("HOME".into(), Some("/tmp".into()));
    Some(env)
}

fn default_create_colors() -> Colors {
    Colors {
        fg: Some("#d8dee9".into()),
        bg: Some("#0d1017".into()),
        cursor: None,
    }
}

/// Strict cell-for-cell comparison across every observable field of `term_cells::Screen`.
fn diff_screens_strict(
    raw: &Screen,
    cells: &Screen,
    check_modes: bool,
    check_cursor: bool,
) -> Vec<String> {
    let mut diffs = Vec::new();
    if (raw.cols, raw.rows) != (cells.cols, cells.rows) {
        diffs.push(format!(
            "dims: raw={}x{} vs cells={}x{}",
            raw.cols, raw.rows, cells.cols, cells.rows
        ));
        return diffs;
    }
    let mut cell_diffs = 0usize;
    for r in 0..raw.rows {
        let er = raw.row(r);
        let ar = cells.row(r);
        for c in 0..usize::from(raw.cols) {
            let e = &er[c];
            let a = &ar[c];
            let et = raw.content_str(e);
            let at = cells.content_str(a);
            let es = raw.cell_style(e);
            let as_ = cells.cell_style(a);
            if et != at
                || (es.fg, es.bg, es.ul, es.attrs, e.width)
                    != (as_.fg, as_.bg, as_.ul, as_.attrs, a.width)
            {
                if cell_diffs < 6 {
                    diffs.push(format!(
                        "cell({c},{r}): raw=({et:?} w={} fg={:#010x} bg={:#010x} ul={:#010x} attrs={:#06x}) vs cells=({at:?} w={} fg={:#010x} bg={:#010x} ul={:#010x} attrs={:#06x})",
                        e.width, es.fg, es.bg, es.ul, es.attrs,
                        a.width, as_.fg, as_.bg, as_.ul, as_.attrs
                    ));
                }
                cell_diffs += 1;
            }
        }
    }
    if cell_diffs > 6 {
        diffs.push(format!("... ({cell_diffs} total cell diffs)"));
    }
    if raw.wrapped != cells.wrapped {
        diffs.push(format!(
            "wrapped: raw={:?} vs cells={:?}",
            raw.wrapped, cells.wrapped
        ));
    }
    if check_cursor && raw.cursor != cells.cursor {
        diffs.push(format!(
            "cursor: raw={:?} vs cells={:?}",
            raw.cursor, cells.cursor
        ));
    }
    if check_modes && raw.modes != cells.modes {
        diffs.push(format!(
            "modes: raw={:?} vs cells={:?}",
            raw.modes, cells.modes
        ));
    }
    if raw.title != cells.title {
        diffs.push(format!(
            "title: raw={:?} vs cells={:?}",
            raw.title, cells.title
        ));
    }
    if raw.default_fg != cells.default_fg {
        diffs.push(format!(
            "default_fg: raw={:#010x} vs cells={:#010x}",
            raw.default_fg, cells.default_fg
        ));
    }
    if raw.default_bg != cells.default_bg {
        diffs.push(format!(
            "default_bg: raw={:#010x} vs cells={:#010x}",
            raw.default_bg, cells.default_bg
        ));
    }
    if raw.cursor_color != cells.cursor_color {
        diffs.push(format!(
            "cursor_color: raw={:#010x} vs cells={:#010x}",
            raw.cursor_color, cells.cursor_color
        ));
    }
    // Compare resolved hyperlink spans (row, start, end, uri).
    let resolve_links = |s: &Screen| -> Vec<(u16, u16, u16, String)> {
        s.link_spans
            .iter()
            .map(|sp| {
                (
                    sp.row,
                    sp.start_col,
                    sp.end_col,
                    s.hyperlinks
                        .get(sp.link_id as usize)
                        .cloned()
                        .unwrap_or_default(),
                )
            })
            .collect()
    };
    let rl = resolve_links(raw);
    let cl = resolve_links(cells);
    if rl != cl {
        diffs.push(format!("links: raw={rl:?} vs cells={cl:?}"));
    }
    diffs
}

fn connect_pair(
    daemon: &ScratchDaemon,
    theme: Theme,
) -> Option<(SessionHub, SessionHub, Arc<WakeGate>)> {
    let gate = WakeGate::new();
    daemon.start();
    let raw_hub = SessionHub::connect_with(
        &daemon.target(),
        HubOptions {
            client_name: "parity-raw".into(),
            theme: theme.clone(),
            subscribe_mode: SubscribeMode::Raw,
            ..HubOptions::default()
        },
        gate.callback(),
    )
    .expect("open raw hub");
    if !raw_hub.welcome().paces_cells() {
        eprintln!(
            "SKIP cells_parity: g3d-termd {:?} does not support protocol 1.15 paced cells; \
             set G3D_TERMD_BIN to one that does",
            raw_hub.welcome().proto
        );
        return None;
    }
    let cells_hub = SessionHub::connect_with(
        &daemon.target(),
        HubOptions {
            client_name: "parity-cells".into(),
            theme,
            subscribe_mode: SubscribeMode::Cells,
            ..HubOptions::default()
        },
        gate.callback(),
    )
    .expect("connect cells hub");
    Some((raw_hub, cells_hub, gate))
}

fn wait_both_bytes(
    gate: &WakeGate,
    raw: &mut TerminalSession,
    cells: &mut TerminalSession,
    raw_target: u64,
    cells_target: u64,
) {
    let ok = gate.wait_for(Duration::from_secs(10), || {
        raw.pump();
        cells.pump();
        let rs = raw.stats();
        let cs = cells.stats();
        let done = rs.published_bytes >= raw_target
            && rs.published_bytes >= rs.bytes_parsed
            && cs.published_bytes >= cells_target
            && cs.published_bytes >= cs.bytes_parsed
            && cs.cells_frames > 0;
        if done {
            // `publish_snapshot` stores `has_news` (Release) before `published_bytes` (Release),
            // so pumping once more after observing `published_bytes >= target` guarantees
            // `front_screen` reflects that exact publish without a check-then-pump race.
            raw.pump();
            cells.pump();
        }
        done
    });
    assert!(
        ok,
        "timed out waiting for raw({}/{raw_target}) cells({}/{cells_target}, frames={})",
        raw.stats().published_bytes,
        cells.stats().published_bytes,
        cells.stats().cells_frames
    );
}

#[test]
fn cells_vs_raw_parity_rich_vt_features_theme_scroll_view_and_resize() {
    let daemon = ScratchDaemon::new("cp-rich");
    let Some((raw_hub, cells_hub, gate)) = connect_pair(&daemon, Theme::default()) else {
        return;
    };

    let fifo = daemon.dir.join("in.fifo");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let mut fifo_fd = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .unwrap();

    // Terminal reads raw bytes from FIFO directly to stdout (`stty raw -echo; exec cat < fifo`).
    let cmd = format!(
        "stty raw -echo; printf 'RDY'; exec cat '{}'",
        fifo.display()
    );
    let mut spawn_opts = SpawnOptions::shell("rich", 40, 10);
    spawn_opts.argv = Some(vec!["/bin/sh".into(), "-c".into(), cmd]);
    spawn_opts.env = clean_env();
    spawn_opts.colors = Some(default_create_colors());
    let mut raw = raw_hub.spawn(&spawn_opts).expect("spawn raw owner");

    // Wait for RDY before attaching cells watcher so both see identical baseline.
    assert!(gate.wait_for(Duration::from_secs(10), || {
        raw.pump();
        raw.row_text(0).contains("RDY")
    }));

    let mut cells = cells_hub
        .attach_with_role("rich", Role::Watch, None, 0)
        .expect("attach cells watcher");

    assert!(gate.wait_for(Duration::from_secs(10), || {
        cells.pump();
        cells.stats().cells_frames > 0 && cells.row_text(0).contains("RDY")
    }));

    let write_and_sync = |fifo_fd: &mut fs::File,
                          raw: &mut TerminalSession,
                          cells: &mut TerminalSession,
                          payload: &[u8]| {
        let r0 = raw.stats().published_bytes;
        let c0 = cells.stats().published_bytes;
        fifo_fd.write_all(payload).unwrap();
        fifo_fd.flush().unwrap();
        wait_both_bytes(
            &gate,
            raw,
            cells,
            r0 + payload.len() as u64,
            c0 + payload.len() as u64,
        );
    };

    // Phase 1: Clear + SGR 16/256/truecolor + attrs + underline styles/color + bg-only + CJK + ZWJ + combining + soft-wrap.
    let p1 = concat!(
        "\x1b[H\x1b[2J\x1b]2;parity-title\x07",
        "\x1b[1;2;3;5;7;9;53;4:3;58:5:9;38;2;12;34;56;48;5;4mA\x1b[0m",
        "\x1b[4:1mS\x1b[4:2mD\x1b[4:4mT\x1b[4:5mH\x1b[0m",
        "\x1b[8mX\x1b[0m",     // CONCEAL
        "\x1b[44m   \x1b[0m",  // bg-only spaces
        "\x1b[41m你好\x1b[0m", // wide CJK with colored bg
        "👨‍👩‍👧‍👦e\u{0301}\r\n",     // ZWJ emoji + combining acute
        // Soft-wrapped line (> 40 cols):
        "0123456789abcdefghijklmnopqrstuvwxyzABCDwrapped_tail\r\n",
    );
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, p1.as_bytes());
    let d1 = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(d1.is_empty(), "Phase 1 (SGR/CJK/ZWJ/wrap) diffs: {d1:?}");
    assert_eq!(raw.text(0, 0, 39, 9), cells.text(0, 0, 39, 9));
    assert_eq!(raw.block_text(0, 0, 20, 3), cells.block_text(0, 0, 20, 3));
    for r in 0..10 {
        assert_eq!(raw.row_text(r), cells.row_text(r), "row_text({r}) mismatch");
    }

    // Phase 2: OSC 4/10/11/12 + DECSCNM (?5h) + OSC 8 hyperlinks (single-row + soft-wrapped + linked space + wide char).
    let p2 = concat!(
        "\x1b]4;1;rgb:ff/22/33\x07",
        "\x1b]10;#ddeeff\x07\x1b]11;#111213\x07\x1b]12;#00ff88\x07",
        "\x1b[?5h",
        "\x1b[4;1H\x1b]8;;https://example.org/one\x1b\\link 你 \x1b]8;;\x1b\\plain\r\n",
        // Soft-wrapped hyperlink starting near col 36 and wrapping onto next row:
        "\x1b[5;35H\x1b]8;;https://example.org/wrap\x1b\\ABCDEFGHIJ\x1b]8;;\x1b\\",
    );
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, p2.as_bytes());
    let d2 = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(
        d2.is_empty(),
        "Phase 2 (OSC 4/8/10/11/12 + DECSCNM) diffs: {d2:?}"
    );
    assert_eq!(raw.link_at(0, 3), Some("https://example.org/one".into()));
    assert_eq!(raw.link_at(0, 3), cells.link_at(0, 3));
    assert_eq!(raw.link_at(6, 3), cells.link_at(6, 3)); // wide tail of '你'
    assert_eq!(raw.link_at(7, 3), cells.link_at(7, 3)); // linked space
    assert_eq!(
        raw.screen().hyperlink_range_at(36, 4),
        cells.screen().hyperlink_range_at(36, 4)
    );

    // Phase 3: Live Theme switch with bold_is_bright=true (0-RTT re-resolve in CELLS).
    let mut custom_theme = Theme {
        bold_is_bright: true,
        fg: rgb(0xfa, 0xfb, 0xfc),
        bg: rgb(0x12, 0x13, 0x14),
        cursor: rgb(0xaa, 0xbb, 0xcc),
        ..Theme::default()
    };
    custom_theme.palette[9] = rgb(0xff, 0x55, 0x66);
    let r_gen = raw.screen().generation;
    let c_gen = cells.screen().generation;
    raw.set_theme(custom_theme.clone());
    cells.set_theme(custom_theme);
    assert!(gate.wait_for(Duration::from_secs(5), || {
        raw.pump();
        cells.pump();
        raw.screen().generation > r_gen && cells.screen().generation > c_gen
    }));
    let d3 = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(
        d3.is_empty(),
        "Phase 3 (live Theme + bold_is_bright) diffs: {d3:?}"
    );

    // Phase 4: Reset OSC 104/110/111/112 + DECSCNM off + overwrite linked row 3 to clear link
    //          + hidden cursor position parity (`?25l` + CUP preserves real viewport (col, row)).
    let p4 = "\x1b]104\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07\x1b[?5l\x1b[4;1H\x1b[2Kcleared-link\x1b[?25l\x1b[4;9H";
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, p4.as_bytes());
    let d4 = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(
        d4.is_empty(),
        "Phase 4 (color resets + link clear + hidden cursor pos) diffs: {d4:?}"
    );
    assert!(!cells.screen().cursor.visible);
    assert_eq!(
        (cells.screen().cursor.col, cells.screen().cursor.row),
        (8, 3)
    );
    assert_eq!(cells.link_at(0, 3), None);
    // Re-show cursor for subsequent phases.
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, b"\x1b[?25h");

    // Phase 5: Primary scroll (HAS_SCROLL delta) + in-place edit before scroll + DECSTBM scroll region.
    let mut p5 = String::from("\x1b[10;1H");
    for i in 0..15 {
        p5.push_str(&format!("SCR_{i:02}\r\n"));
    }
    p5.push_str("BOT");
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, p5.as_bytes());
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, b"_EDIT\r\nNEXT");
    let d5a = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(
        d5a.is_empty(),
        "Phase 5a (primary scroll + in-place edit) diffs: {d5a:?}"
    );

    // DECSTBM scroll region [2..6] (1-based: rows 2..=6).
    let p5b = "\x1b[2;6r\x1b[6;1HM1\r\nM2\r\nM3\x1b[r";
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, p5b.as_bytes());
    let d5b = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(
        d5b.is_empty(),
        "Phase 5b (DECSTBM scroll region) diffs: {d5b:?}"
    );

    // Phase 6: Alt-screen + extended 1.11 Modes (Button/Any mouse, Sgr/SgrPixels, Kitty kbd) + DECSET 2026.
    let p6a = "\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[>5u\x1b[?2026h\x1b[HALT_SYNC_BODY\x1b[?2026l";
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, p6a.as_bytes());
    let d6a = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(
        d6a.is_empty(),
        "Phase 6a (alt + modes + sync) diffs: {d6a:?}"
    );

    let p6b =
        "\x1b[?1002l\x1b[?1006l\x1b[?1003h\x1b[?1016h\x1b[<u\x1b[?1049l\x1b[?1003l\x1b[?1016l";
    write_and_sync(&mut fifo_fd, &mut raw, &mut cells, p6b.as_bytes());
    let d6b = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(
        d6b.is_empty(),
        "Phase 6b (leave alt + modes off) diffs: {d6b:?}"
    );

    // Phase 7: Multi-step mid-stream resizes (40x10 -> 60x16 -> 30x8).
    for (nc, nr) in [(60u16, 16u16), (30u16, 8u16)] {
        raw.resize(nc, nr).expect("resize");
        assert!(gate.wait_for(Duration::from_secs(10), || {
            raw.pump();
            cells.pump();
            (raw.screen().cols, raw.screen().rows) == (nc, nr)
                && (cells.screen().cols, cells.screen().rows) == (nc, nr)
        }));
        let marker = format!("RESIZED_{nc}x{nr}");
        write_and_sync(
            &mut fifo_fd,
            &mut raw,
            &mut cells,
            format!("\r\n{marker}").as_bytes(),
        );
        // On a primary grow (`40x10 -> 60x16`), `g3d-termd` emits an async scrollback-pull
        // `REPAINT` to `raw` whose byte count can satisfy `wait_both_bytes` while `raw` is
        // still holding `marker` in its post-resize redraw window; wait until both screens
        // actually show `marker` before comparing cell-for-cell.
        assert!(
            gate.wait_for(Duration::from_secs(10), || {
                raw.pump();
                cells.pump();
                raw.text(0, 0, nc - 1, nr - 1).contains(&marker)
                    && cells.text(0, 0, nc - 1, nr - 1).contains(&marker)
            }),
            "Phase 7 (resize {nc}x{nr}): timed out waiting for {marker:?} on both screens"
        );
        // Compare cells, wrapped, cursor, modes, title, colors, links!
        let dr = diff_screens_strict(raw.screen(), cells.screen(), true, true);
        assert!(dr.is_empty(), "Phase 7 (resize {nc}x{nr}) diffs: {dr:?}");
    }

    // Phase 8: Scrollback Op::View + return to live on BOTH Raw and Cells!
    let vr_raw = raw.view(View::Delta(4)).expect("raw view");
    let vr_cells = cells.view(View::Delta(4)).expect("cells view");
    assert_eq!(vr_raw.offset, vr_cells.offset);
    assert!(vr_raw.offset > 0, "expected non-empty scrollback");
    assert!(gate.wait_for(Duration::from_secs(10), || {
        raw.pump();
        cells.pump();
        raw.scrollback().viewing && cells.scrollback().viewing
    }));
    // Both scrollback slices have cursor hidden (raw's `REPAINT (VIEW)` uses repaint::view which
    // resets styles/cursor/modes; compare cells + wrapped + cursor.visible).
    let d8v = diff_screens_strict(raw.screen(), cells.screen(), false, false);
    assert!(
        d8v.is_empty(),
        "Phase 8a (Op::View scrollback) diffs: {d8v:?}"
    );
    assert!(!raw.screen().cursor.visible && !cells.screen().cursor.visible);

    // Return to live: wait until BOTH sessions actually publish the return-to-live FULL/REPAINT
    // (view(View::Live) clears scrollback().viewing immediately on REPLY before the frame arrives).
    let r_gen_before = raw.screen().generation;
    let c_frames_before = cells.stats().cells_frames;
    let c_gen_before = cells.screen().generation;
    raw.view(View::Live).expect("raw view live");
    cells.view(View::Live).expect("cells view live");
    assert!(gate.wait_for(Duration::from_secs(10), || {
        raw.pump();
        cells.pump();
        !raw.scrollback().viewing
            && !cells.scrollback().viewing
            && raw.screen().generation > r_gen_before
            && cells.stats().cells_frames > c_frames_before
            && cells.screen().generation > c_gen_before
    }));
    let d8l = diff_screens_strict(raw.screen(), cells.screen(), true, true);
    assert!(d8l.is_empty(), "Phase 8b (return to live) diffs: {d8l:?}");
    assert!(cells.stats().cells_frames >= 10);
    assert_eq!(raw.stats().cells_frames, 0);
}

#[test]
fn cells_vs_raw_parity_all_10_wall_replay_recordings() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/fixtures/wall-replay");
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read wall-replay fixture dir")
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("vt")).then_some(p)
        })
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 10, "expected 10 wall-replay .vt recordings");

    let daemon = ScratchDaemon::new("cp-rep");
    let Some((raw_hub, cells_hub, gate)) = connect_pair(&daemon, Theme::default()) else {
        return;
    };

    for (idx, path) in paths.iter().enumerate() {
        let name = path.file_stem().unwrap().to_string_lossy();
        let bytes = fs::read(path).expect("read recording");
        let done_file = daemon.dir.join(format!("rep-{idx}.done"));
        let ready_file = daemon.dir.join(format!("rep-{idx}.ready"));
        let go_fifo = daemon.dir.join(format!("rep-{idx}.fifo"));
        assert!(std::process::Command::new("mkfifo")
            .arg(&go_fifo)
            .status()
            .expect("mkfifo")
            .success());
        let mut go_fd = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&go_fifo)
            .expect("open replay fifo");
        let id = format!("rep-{idx}");
        let script = format!(
            "stty raw -echo; touch '{}'; read -r _ < '{}'; cat '{}'; touch '{}'; exec sleep 60",
            ready_file.display(),
            go_fifo.display(),
            path.display(),
            done_file.display(),
        );
        // Native recorded sizes per native/fixtures/wall-replay/README.md.
        let (init_cols, init_rows) = match name.as_ref() {
            "zsh-prompt" | "vim-rust" | "top-live" | "git-diff" | "man-page" => (100u16, 30u16),
            _ => (80u16, 24u16),
        };
        let mut spawn_opts = SpawnOptions::shell(&id, init_cols, init_rows);
        spawn_opts.argv = Some(vec!["/bin/sh".into(), "-c".into(), script]);
        spawn_opts.env = clean_env();
        spawn_opts.colors = Some(default_create_colors());
        let mut raw = raw_hub.spawn(&spawn_opts).expect("spawn raw");

        assert!(gate.wait_for(Duration::from_secs(10), || {
            raw.pump();
            ready_file.exists() && raw.stats().published_bytes > 0
        }));

        let mut cells = cells_hub
            .attach_with_role(&id, Role::Watch, None, 0)
            .expect("attach cells");
        assert!(gate.wait_for(Duration::from_secs(10), || {
            cells.pump();
            cells.stats().cells_frames > 0 && cells.stats().published_bytes > 0
        }));

        let r0 = raw.stats().published_bytes;
        let c0 = cells.stats().published_bytes;
        go_fd.write_all(b"go\n").unwrap();
        wait_both_bytes(
            &gate,
            &mut raw,
            &mut cells,
            r0 + bytes.len() as u64,
            c0 + bytes.len() as u64,
        );
        // The bytes are all published before `cat` has returned and the script has gone on
        // to `touch` (no interval delays a publication any more): wait for it.
        assert!(gate.wait_for(Duration::from_secs(10), || done_file.exists()));

        let diffs = diff_screens_strict(raw.screen(), cells.screen(), true, true);
        assert!(
            diffs.is_empty(),
            "wall-replay recording {name} ({init_cols}x{init_rows}) diffs: {diffs:?}"
        );

        // Resize init -> 132x40 -> 60x20 and confirm cells vs raw match after resize!
        // Note: on a shrink without scrollback pull, g3d-termd does not send a REPAINT to raw
        // (glyph-vt resizes locally, which can differ from libghostty-vt on alt-screen shrinks);
        // requesting raw.repaint() syncs raw to g3d-termd's canonical screen so both modes compare
        // cell-for-cell against the same daemon grid.
        for (nc, nr) in [(132u16, 40u16), (60u16, 20u16)] {
            raw.resize(nc, nr).expect("resize");
            assert!(gate.wait_for(Duration::from_secs(10), || {
                raw.pump();
                cells.pump();
                (raw.screen().cols, raw.screen().rows) == (nc, nr)
                    && (cells.screen().cols, cells.screen().rows) == (nc, nr)
            }));
            let r_bytes_before = raw.stats().published_bytes;
            raw.repaint().expect("raw repaint after resize");
            assert!(gate.wait_for(Duration::from_secs(10), || {
                raw.pump();
                cells.pump();
                raw.stats().published_bytes > r_bytes_before
            }));
            let rdiffs = diff_screens_strict(raw.screen(), cells.screen(), true, true);
            // If raw's synthetic ANSI REPAINT dropped a soft-wrap flag on a trailing-blank row,
            // verify that CELLS matches g3d-termd's authoritative `capture(grid)` wrapped flags.
            let non_wrap_diffs: Vec<&String> = rdiffs
                .iter()
                .filter(|d| !d.starts_with("wrapped:"))
                .collect();
            assert!(
                non_wrap_diffs.is_empty(),
                "wall-replay recording {name} after resize {nc}x{nr} diffs: {non_wrap_diffs:?}"
            );
            if !rdiffs.is_empty() {
                let cap_cli = Termd::connect_with(
                    &daemon.target(),
                    "parity-cap",
                    ConnectOptions::default(),
                    Box::new(|| {}),
                )
                .expect("connect cap client");
                let cap_unwrap = cap_cli
                    .capture(&Capture {
                        id: id.clone(),
                        format: Some(CaptureFormat::Plain),
                        history_rows: Some(0),
                        unwrap: Some(true),
                    })
                    .expect("capture plain unwrap");
                let norm = |s: &str| {
                    s.lines()
                        .map(str::trim_end)
                        .collect::<Vec<_>>()
                        .join("\n")
                        .trim_end_matches('\n')
                        .to_owned()
                };
                assert_eq!(
                    norm(&cells.text(0, 0, nc - 1, nr - 1)),
                    norm(&cap_unwrap.text),
                    "wall-replay {name} after resize {nc}x{nr}: cells unwrapped text != g3d-termd capture(plain, unwrap=true)"
                );
            }
        }

        let _ = raw_hub.kill(&id);
        drop(cells);
        drop(raw);
    }
}

/// Two cells viewers of one terminal that take screens at different paces end with the same
/// screen, and the same one a raw viewer parsed for itself.
///
/// The daemon keeps one record of what changed per terminal and sends each subscriber the
/// difference from what *that* subscriber was last sent, when that subscriber grants it a
/// frame. Here one viewer takes every screen and the other one in seven, while the program
/// replays each recording and then scrolls 300 lines past both: the slow viewer's frames
/// span many of the fast viewer's, scrolls included.
///
/// The program writes the next chunk of a file each time the test names its size through a
/// fifo, so the test decides where the output stops and who has looked by then: no clock is
/// involved. (Not `cat` fed through the terminal's input: a recording that asks the terminal
/// a question would have the answer echoed back as output.)
///
/// Shown to fail (2026-12-20) against a daemon changed so that what one subscriber was sent
/// counts as sent to all: the slow viewer never gets the lines it missed, and the two tests
/// above stay green. What it does not reach: two subscribers with different baselines served
/// by the same flush (here each is served when its own grant arrives, or both stand at the
/// same baseline); a daemon that encoded both against the first one's baseline passed it.
#[test]
fn two_cells_viewers_at_different_paces_end_with_the_same_screen() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/fixtures/wall-replay");
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read wall-replay fixture dir")
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("vt")).then_some(p)
        })
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 10, "expected 10 wall-replay .vt recordings");

    let daemon = ScratchDaemon::new("cp-two");
    let Some((raw_hub, fast_hub, gate)) = connect_pair(&daemon, Theme::default()) else {
        return;
    };
    let slow_hub = SessionHub::connect_with(
        &daemon.target(),
        HubOptions {
            client_name: "parity-cells-slow".into(),
            theme: Theme::default(),
            subscribe_mode: SubscribeMode::Cells,
            pace_hz: 5,
            ..HubOptions::default()
        },
        gate.callback(),
    )
    .expect("connect slow cells hub");

    let (mut fast_frames, mut slow_frames) = (0u64, 0u64);
    for (idx, path) in paths.iter().enumerate() {
        let name = path.file_stem().unwrap().to_string_lossy();
        let mut bytes = fs::read(path).expect("read recording");
        // Then 300 numbered lines: the screen scrolls many times past both viewers.
        for n in 0..300 {
            bytes.extend_from_slice(format!("\r\nscrolled line {n:03} of {name}").as_bytes());
        }
        let source = daemon.dir.join(format!("two-{idx}.bin"));
        fs::write(&source, &bytes).expect("write the replay source");
        let ready_file = daemon.dir.join(format!("two-{idx}.ready"));
        let go_fifo = daemon.dir.join(format!("two-{idx}.fifo"));
        assert!(std::process::Command::new("mkfifo")
            .arg(&go_fifo)
            .status()
            .expect("mkfifo")
            .success());
        let mut go_fd = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&go_fifo)
            .expect("open replay fifo");
        let id = format!("two-{idx}");
        // Each line read from the fifo is a count: write that many more bytes of the source.
        let script = format!(
            "stty raw -echo; touch '{ready}'; off=0; \
             while read -r n < '{fifo}'; do \
               tail -c +$((off + 1)) '{src}' | head -c \"$n\"; off=$((off + n)); \
             done",
            ready = ready_file.display(),
            fifo = go_fifo.display(),
            src = source.display(),
        );
        let (cols, rows) = match name.as_ref() {
            "zsh-prompt" | "vim-rust" | "top-live" | "git-diff" | "man-page" => (100u16, 30u16),
            _ => (80u16, 24u16),
        };
        let mut spawn_opts = SpawnOptions::shell(&id, cols, rows);
        spawn_opts.argv = Some(vec!["/bin/sh".into(), "-c".into(), script]);
        spawn_opts.env = clean_env();
        spawn_opts.colors = Some(default_create_colors());
        let mut raw = raw_hub.spawn(&spawn_opts).expect("spawn raw");
        assert!(gate.wait_for(Duration::from_secs(10), || {
            raw.pump();
            ready_file.exists() && raw.stats().published_bytes > 0
        }));
        let mut fast = fast_hub
            .attach_with_role_and_pace(&id, Role::Watch, None, 0, Some(1000))
            .expect("attach the fast viewer");
        let mut slow = slow_hub
            .attach_with_role(&id, Role::Watch, None, 0)
            .expect("attach the slow viewer");
        assert!(gate.wait_for(Duration::from_secs(10), || {
            fast.pump();
            slow.pump();
            fast.stats().published_bytes > 0 && slow.stats().published_bytes > 0
        }));

        let (r0, f0, s0) = (
            raw.stats().published_bytes,
            fast.stats().published_bytes,
            slow.stats().published_bytes,
        );
        let mut sent = 0u64;
        for (n, chunk) in bytes.chunks(97).enumerate() {
            writeln!(go_fd, "{}", chunk.len()).expect("ask for the next chunk");
            sent += chunk.len() as u64;
            // The next chunk is written once this one has been read (the raw viewer counts the
            // program's bytes exactly; a cells viewer is sent nothing for output that changes
            // nothing on screen, so its count can wait for the next visible change). The fast
            // viewer looks every time, the slow one during one chunk in seven.
            let slow_looks = n % 7 == 6;
            assert!(
                gate.wait_for(Duration::from_secs(10), || {
                    raw.pump();
                    fast.pump();
                    if slow_looks {
                        slow.pump();
                    }
                    raw.stats().published_bytes >= r0 + sent
                }),
                "{name}: chunk {n} never reached the raw viewer"
            );
        }
        // The last chunk ends in text, so both cells viewers are sent a frame that accounts
        // for every byte. The slow one catches up: one grant brings it everything it missed.
        assert!(
            gate.wait_for(Duration::from_secs(10), || {
                fast.pump();
                slow.pump();
                let (f, s) = (fast.stats(), slow.stats());
                f.published_bytes >= f0 + sent
                    && f.published_bytes >= f.bytes_parsed
                    && s.published_bytes >= s0 + sent
                    && s.published_bytes >= s.bytes_parsed
            }),
            "{name}: the cells viewers never caught up: sent={sent} fast={:?} (from {f0}) \
             slow={:?} (from {s0})",
            fast.stats(),
            slow.stats()
        );
        raw.pump();
        fast.pump();
        slow.pump();

        let between = diff_screens_strict(fast.screen(), slow.screen(), true, true);
        assert!(
            between.is_empty(),
            "{name}: the slow viewer's screen differs from the fast one's: {between:?}"
        );
        let from_raw = diff_screens_strict(raw.screen(), fast.screen(), true, true);
        assert!(
            from_raw.is_empty(),
            "{name}: the cells viewers differ from the raw one: {from_raw:?}"
        );
        assert!(
            fast.row_text(rows - 1).starts_with("scrolled line 299 of"),
            "{name}: the last line is on screen: {:?}",
            fast.row_text(rows - 1)
        );
        fast_frames += fast.stats().cells_frames;
        slow_frames += slow.stats().cells_frames;

        let _ = raw_hub.kill(&id);
        drop(slow);
        drop(fast);
        drop(raw);
    }
    // They were at different paces: the slow viewer was sent well under half the frames.
    assert!(
        slow_frames * 2 < fast_frames,
        "the slow viewer was sent {slow_frames} frames, the fast one {fast_frames}"
    );
    println!("[two viewers] frames sent: fast {fast_frames}, slow {slow_frames}");
}
