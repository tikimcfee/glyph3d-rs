//! Unit tests for waiting status overlays, cell/wire helpers, spawn env/cwd, boot adoption,
//! and screen-cell link resolution.

use std::collections::HashSet;

use glyph_port::{CompositorMessage, Modifiers, SurfaceInput, SurfaceMessage, SurfaceProvider};
use glyph_ui::links::LinkKind;
use glyph_wm::{ConfigureSerial, SurfaceId, WindowConfigure, WindowStateFlags};
use term_cells::{rgb, Cell, LogicalCellSpan, Screen};
use term_session::Target;

use super::screen_util::{plain_why, with_status_line, wrap_words, write_screen_line};
use super::sizing::{MIN_COLS, MIN_ROWS};
use super::*;
use crate::links::LinkOrigin;

#[test]
fn a_waiting_window_says_why_plainly_and_wraps_it_to_its_width() {
    let lost = "termd disconnected (holder_lost): nothing listens any more: the namespace and \
                its terminals are gone";
    assert_eq!(
        plain_why(lost),
        "Disconnected: the terminal service stopped. Waiting for it to come back."
    );
    assert_eq!(
        plain_why("termd restarting: brain exited"),
        "Reconnecting to the terminal service."
    );
    assert_eq!(
        plain_why("host_offline: peera is away"),
        "The host is not reachable. Waiting for it to come back."
    );
    assert_eq!(
        plain_why("connect /tmp/x/termd-ns.sock: Connection refused (os error 111)"),
        "The terminal service is not running. Waiting for it to start."
    );
    assert_eq!(plain_why("attaching"), "attaching");

    assert_eq!(
        wrap_words("Disconnected: the terminal service stopped.", 20),
        vec!["Disconnected: the", "terminal service", "stopped."]
    );
    assert_eq!(wrap_words("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    assert_eq!(wrap_words("", 10), vec![""]);

    // On a narrow window every word is on screen, on the bottom rows.
    let screen = with_status_line(&Screen::new(24, 10), lost);
    let text: Vec<String> = (0..10)
        .map(|r| {
            screen
                .row(r)
                .iter()
                .map(|c| {
                    char::from_u32(c.content)
                        .filter(|&ch| ch != '\0')
                        .unwrap_or(' ')
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    assert_eq!(
        text[6..].join(" "),
        "Disconnected: the terminal service stopped. Waiting for it to come back."
    );
    assert!(text[..6].iter().all(String::is_empty));
}

#[test]
fn with_status_line_assigns_fresh_distinct_screen_id_each_call() {
    let base = Screen::new(24, 10);
    let w1 = with_status_line(&base, "why 1");
    let w2 = with_status_line(&base, "why 2");
    assert_ne!(w1.screen_id, 0);
    assert_ne!(w2.screen_id, 0);
    assert_ne!(
        w1.screen_id, base.screen_id,
        "Waiting overlay must not share screen_id with kept_base"
    );
    assert_ne!(
        w2.screen_id, base.screen_id,
        "Waiting overlay must not share screen_id with kept_base"
    );
    assert_ne!(
        w1.screen_id, w2.screen_id,
        "repeated Waiting transitions must get distinct screen_ids"
    );
}

#[test]
fn write_screen_line_and_wrap_words_handle_wide_cjk_emoji_and_combining_clusters() {
    let fg = rgb(0xee, 0xf2, 0xf7);

    // Wide CJK glyphs occupy 2 cells (width=2 lead + width=0 continuation).
    let mut screen = Screen::new(8, 2);
    write_screen_line(&mut screen, 0, "A日本B", fg);
    let row0 = screen.row(0);
    assert_eq!((row0[0].content, row0[0].width), ('A' as u32, 1));
    assert_eq!((row0[1].content, row0[1].width), ('日' as u32, 2));
    assert_eq!((row0[2].content, row0[2].width), (0, 0));
    assert_eq!((row0[3].content, row0[3].width), ('本' as u32, 2));
    assert_eq!((row0[4].content, row0[4].width), (0, 0));
    assert_eq!((row0[5].content, row0[5].width), ('B' as u32, 1));
    assert_eq!(row0[6], Cell::BLANK);

    // A wide character that would straddle the right edge stops cleanly rather than overflowing.
    let mut narrow = Screen::new(4, 1);
    write_screen_line(&mut narrow, 0, "ABC日", fg);
    assert_eq!(narrow.row(0)[2].content, 'C' as u32);
    assert_eq!(narrow.row(0)[3], Cell::BLANK);

    // Multi-scalar clusters (combining mark, skin-tone, ZWJ family, VS16) intern intact into
    // `screen.clusters` with accurate display column widths.
    let mut rich = Screen::new(10, 1);
    write_screen_line(&mut rich, 0, "e\u{0301}👍🏽👨‍👩‍👧❤️", fg);
    let r = rich.row(0);
    assert_eq!(r[0].width, 1);
    assert_eq!(rich.content_str(&r[0]), "e\u{0301}");
    assert_eq!(r[1].width, 2);
    assert_eq!(r[2].width, 0);
    assert_eq!(rich.content_str(&r[1]), "👍🏽");
    assert_eq!(r[3].width, 2);
    assert_eq!(r[4].width, 0);
    assert_eq!(rich.content_str(&r[3]), "👨‍👩‍👧");
    assert_eq!(r[5].width, 2);
    assert_eq!(r[6].width, 0);
    assert_eq!(rich.content_str(&r[5]), "❤️");
    assert_eq!(r[7], Cell::BLANK);

    // `wrap_words` wraps by display columns and never splits grapheme clusters.
    assert_eq!(wrap_words("日本語テスト", 4), vec!["日本", "語テ", "スト"]);
    assert_eq!(wrap_words("👨‍👩‍👧👍🏽❤️", 4), vec!["👨‍👩‍👧👍🏽", "❤️"]);
    assert_eq!(wrap_words("café\u{0301} ok", 7), vec!["café\u{0301} ok"]);
    // Narrow 1-col wrap with wide clusters still terminates cleanly.
    assert_eq!(wrap_words("日本", 1), vec!["日", "本"]);
}

#[test]
fn configure_to_cells_snaps_and_clamps() {
    assert_eq!(configure_to_cells(900.0, 540.0, (9.0, 18.0)), (100, 30));
    assert_eq!(configure_to_cells(905.0, 550.0, (9.0, 18.0)), (100, 30));
    assert_eq!(
        configure_to_cells(50.0, 20.0, (9.0, 18.0)),
        (MIN_COLS, MIN_ROWS)
    );
}

#[test]
fn wire_key_code_prefers_physical_code() {
    assert_eq!(wire_key_code(Some("BracketLeft"), "["), "BracketLeft");
    assert_eq!(wire_key_code(None, "Enter"), "Enter");
    assert_eq!(wire_key_code(Some(""), "Tab"), "Tab");
}

#[test]
fn nested_wayland_terminal_env_sets_wayland_toolkits_and_unsets_outer_displays() {
    let env_no_rt = nested_wayland_terminal_env("glyph-stage-7", None);
    assert_eq!(
        env_no_rt.get("WAYLAND_DISPLAY"),
        Some(&Some("glyph-stage-7".to_owned()))
    );
    assert!(!env_no_rt.contains_key("XDG_RUNTIME_DIR"));
    assert_eq!(
        env_no_rt.get("QT_QPA_PLATFORM"),
        Some(&Some("wayland".to_owned()))
    );
    assert_eq!(
        env_no_rt.get("GDK_BACKEND"),
        Some(&Some("wayland".to_owned()))
    );
    assert_eq!(
        env_no_rt.get("MOZ_ENABLE_WAYLAND"),
        Some(&Some("1".to_owned()))
    );
    assert_eq!(
        env_no_rt.get("SDL_VIDEODRIVER"),
        Some(&Some("wayland".to_owned()))
    );
    assert_eq!(
        env_no_rt.get("WINIT_UNIX_BACKEND"),
        Some(&Some("wayland".to_owned()))
    );
    assert_eq!(
        env_no_rt.get("ELECTRON_OZONE_PLATFORM_HINT"),
        Some(&Some("wayland".to_owned()))
    );
    assert_eq!(
        env_no_rt.get("XDG_SESSION_TYPE"),
        Some(&Some("wayland".to_owned()))
    );
    assert_eq!(env_no_rt.get("NIXOS_OZONE_WL"), Some(&Some("1".to_owned())));
    assert_eq!(env_no_rt.get("DISPLAY"), Some(&None));
    assert_eq!(env_no_rt.get("WAYLAND_SOCKET"), Some(&None));
    assert_eq!(env_no_rt.get("XDG_ACTIVATION_TOKEN"), Some(&None));
    assert_eq!(env_no_rt.get("DESKTOP_STARTUP_ID"), Some(&None));

    let env_with_rt = nested_wayland_terminal_env(
        "glyph-stage-7",
        Some(std::path::Path::new("/run/user/1000")),
    );
    assert_eq!(
        env_with_rt.get("XDG_RUNTIME_DIR"),
        Some(&Some("/run/user/1000".to_owned()))
    );
    assert_eq!(env_with_rt.get("DISPLAY"), Some(&None));
    assert_eq!(env_with_rt.get("WAYLAND_SOCKET"), Some(&None));
}

#[test]
fn wire_mod_names_uses_w3c_casing() {
    let names = wire_mod_names(Modifiers {
        shift: true,
        ctrl: true,
        alt: true,
        super_key: true,
    });
    assert_eq!(names, vec!["Shift", "Control", "Alt", "Meta"]);
}

#[test]
fn select_boot_terminals_respects_saved_state_and_hidden_ptys() {
    let live: Vec<String> = ["t-c", "t-a", "t-b", "t-d"]
        .into_iter()
        .map(str::to_owned)
        .collect();

    // 1. No saved state file -> adopt all live terminals in sorted order, no spawn.
    let plan = select_boot_terminals(&live, None);
    assert_eq!(plan.adopt_ids, vec!["t-a", "t-b", "t-c", "t-d"]);
    assert_eq!(plan.hidden_count, 0);
    assert!(!plan.spawn_initial);

    // 2. No saved state file + empty namespace -> spawn 1 fresh shell.
    let plan = select_boot_terminals(&[], None);
    assert!(plan.adopt_ids.is_empty());
    assert_eq!(plan.hidden_count, 0);
    assert!(plan.spawn_initial);

    // 3. Valid saved state with subset -> adopt ONLY saved IDs, leave others hidden.
    let saved: HashSet<String> = ["t-d", "t-b", "t-dead"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let plan = select_boot_terminals(&live, Some(&saved));
    assert_eq!(plan.adopt_ids, vec!["t-b", "t-d"]);
    assert_eq!(plan.hidden_count, 2);
    assert!(!plan.spawn_initial);

    // 4. Valid saved state had >=1 terminal, but all saved ones died while hidden ones live
    //    -> never resurrect hidden ones; spawn 1 fresh shell.
    let all_dead: HashSet<String> = ["t-gone-1", "t-gone-2"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let plan = select_boot_terminals(&live, Some(&all_dead));
    assert!(plan.adopt_ids.is_empty());
    assert_eq!(plan.hidden_count, 4);
    assert!(plan.spawn_initial);

    // 5. Valid saved state had 0 terminals and live hidden PTYs exist -> open cleanly without
    //    resurrecting hidden PTYs or spawning a duplicate.
    let empty_saved = HashSet::new();
    let plan = select_boot_terminals(&live, Some(&empty_saved));
    assert!(plan.adopt_ids.is_empty());
    assert_eq!(plan.hidden_count, 4);
    assert!(!plan.spawn_initial);

    // 6. Valid saved state had 0 terminals and namespace is empty -> spawn 1 fresh shell.
    let plan = select_boot_terminals(&[], Some(&empty_saved));
    assert!(plan.adopt_ids.is_empty());
    assert_eq!(plan.hidden_count, 0);
    assert!(plan.spawn_initial);
}

#[test]
fn spawner_ids_are_unique_and_local_options_carry_the_env() {
    let mut spawner = TerminalSpawner::default();
    let (a, b) = (spawner.next_id(), spawner.next_id());
    assert_ne!(a, b);
    assert!(a.starts_with(&format!("stage-{}-", std::process::id())));
    let bare = spawner.local(a.clone(), Some(vec![]), Some("  ".into()));
    assert!(bare.argv.is_none() && bare.cwd.is_none() && bare.env.is_none());
    spawner.set_env(nested_wayland_terminal_env("glyph-stage-2", None));
    let opts = spawner.local(b, Some(vec!["htop".into()]), Some(" /tmp ".into()));
    assert_eq!(opts.argv, Some(vec!["htop".to_owned()]));
    assert_eq!(opts.cwd.as_deref(), Some("/tmp"));
    let env = opts.env.expect("local env");
    assert_eq!(
        env.get("WAYLAND_DISPLAY"),
        Some(&Some("glyph-stage-2".to_owned()))
    );
    assert_eq!(env.get("DISPLAY"), Some(&None));
    assert!(TerminalSpawner::remote(a, None).env.is_none());
}

#[test]
fn remote_with_cwd_omits_blank_and_tilde_and_keeps_absolute_path() {
    assert_eq!(
        TerminalSpawner::remote_with_cwd("r1".into(), None, None).cwd,
        None
    );
    assert_eq!(
        TerminalSpawner::remote_with_cwd("r2".into(), None, Some(String::new())).cwd,
        None
    );
    assert_eq!(
        TerminalSpawner::remote_with_cwd("r3".into(), None, Some("   ".into())).cwd,
        None
    );
    assert_eq!(
        TerminalSpawner::remote_with_cwd("r4".into(), None, Some("~".into())).cwd,
        None
    );
    assert_eq!(
        TerminalSpawner::remote_with_cwd("r5".into(), None, Some(" ~ ".into())).cwd,
        None
    );
    assert_eq!(
        TerminalSpawner::remote_with_cwd("r6".into(), None, Some(" /srv/work ".into()))
            .cwd
            .as_deref(),
        Some("/srv/work")
    );
}

#[test]
fn local_spawner_expands_tilde_to_absolute_path_never_literal_tilde() {
    let spawner = TerminalSpawner::default();
    let home_opts = spawner.local("l1".into(), None, Some("~".into()));
    assert_ne!(home_opts.cwd.as_deref(), Some("~"));
    if let Some(ref p) = home_opts.cwd {
        assert!(
            std::path::Path::new(p).is_absolute(),
            "expected absolute expanded path, got {p:?}"
        );
    }
    let sub_opts = spawner.foreign_local("l2".into(), None, Some("~/work".into()));
    assert_ne!(sub_opts.cwd.as_deref(), Some("~/work"));
    if let Some(ref p) = sub_opts.cwd {
        assert!(
            std::path::Path::new(p).is_absolute() && p.ends_with("/work"),
            "expected absolute expanded ~/work path, got {p:?}"
        );
    }
}

/// A shorter reason replaces a longer one whole: no rows of the old one stay behind.
#[test]
fn a_new_reason_replaces_the_old_status_lines() {
    let long = "word ".repeat(usize::from(DEFAULT_COLS) / 2);
    let mut term = TerminalProvider::waiting(
        SurfaceId(9),
        Target::namespace("ns"),
        "t1".into(),
        None,
        &long,
        DEFAULT_CELL_SIZE,
    );
    let text = |term: &TerminalProvider| -> Vec<String> {
        let screen = term.cell_screen().unwrap();
        (0..screen.rows)
            .map(|r| {
                screen
                    .row(r)
                    .iter()
                    .filter_map(|c| char::from_u32(c.content).filter(|&ch| ch != '\0'))
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    };
    let rows = text(&term);
    assert!(
        rows.iter().filter(|r| !r.is_empty()).count() > 1,
        "{rows:?}"
    );
    term.wait("attaching");
    let rows = text(&term);
    assert_eq!(rows.last().map(String::as_str), Some("attaching"));
    assert!(
        rows[..rows.len() - 1].iter().all(String::is_empty),
        "the old reason's rows are gone: {rows:?}"
    );
}

#[test]
fn a_waiting_terminal_says_why_acks_configures_and_ignores_input() {
    let mut term = TerminalProvider::waiting(
        SurfaceId(7),
        Target::namespace("ns"),
        "t1".into(),
        None,
        "g3d-termd is not running",
        DEFAULT_CELL_SIZE,
    );
    assert_eq!(term.meta().title, "t1");
    assert_eq!(term.termd_id(), Some("t1"));
    assert_eq!(term.waiting_why(), Some("g3d-termd is not running"));
    let msgs = term.poll(0.0);
    assert!(matches!(msgs[0], SurfaceMessage::Register { .. }));
    assert!(matches!(msgs[1], SurfaceMessage::Commit { .. }));
    let screen = term.cell_screen().unwrap();
    let last: String = screen
        .row(screen.rows - 1)
        .iter()
        .filter_map(|c| char::from_u32(c.content))
        .collect();
    assert!(
        last.starts_with("The terminal service is not running."),
        "{last:?}"
    );
    assert!(term.poll(0.0).is_empty(), "nothing new, nothing committed");

    term.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(7),
        configure: WindowConfigure {
            serial: ConfigureSerial(3),
            width: 900.0,
            height: 540.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    match &term.poll(0.0)[..] {
        [SurfaceMessage::Commit { ack_configure, .. }] => {
            assert_eq!(*ack_configure, Some(ConfigureSerial(3)));
        }
        other => panic!("a waiting window still acks its configure: {other:?}"),
    }
    term.handle_message(CompositorMessage::Input {
        surface: SurfaceId(7),
        event: SurfaceInput::Paste("ignored".into()),
    });
    term.wait("namespace left");
    assert!(matches!(
        term.poll(0.0)[..],
        [SurfaceMessage::Commit { .. }]
    ));

    let remote = TerminalProvider::waiting(
        SurfaceId(8),
        Target::bus_stream("/run/bus/stream.sock", "box", "agents"),
        "lead".into(),
        Some("box/agents/lead".into()),
        "dialing",
        DEFAULT_CELL_SIZE,
    );
    assert!(remote.is_remote());
    assert_eq!(remote.termd_id(), None);
    assert_eq!(
        remote.link_origin(),
        LinkOrigin::Remote {
            host: "box".to_owned()
        }
    );
}

#[test]
fn resolve_screen_link_prefers_osc8_and_handles_soft_wrapped_file_refs() {
    let mut screen = Screen::new(24, 4);
    write_screen_line(&mut screen, 0, "Click docs here", rgb(0xff, 0xff, 0xff));
    screen
        .hyperlinks
        .push("https://example.org/osc8".to_owned());
    screen.link_spans.push(term_cells::LinkSpan {
        row: 0,
        start_col: 6,
        end_col: 10,
        link_id: 0,
    });
    let osc8 =
        resolve_screen_link_at_cell(&screen, 7, 0, None, LinkOrigin::Local, Some("workstation"))
            .expect("osc8 hit");
    assert!(osc8.from_osc8);
    assert_eq!(
        osc8.kind,
        LinkKind::WebUrl("https://example.org/osc8".to_owned())
    );
    assert_eq!(
        osc8.cell_spans,
        vec![LogicalCellSpan {
            row: 0,
            col_start: 6,
            col_end: 10
        }]
    );

    // Local terminal with standard shell OSC 7 (`file://$HOSTNAME$PWD`) normalizes host to None.
    write_screen_line(&mut screen, 3, "src/lib.rs:9", rgb(0xff, 0xff, 0xff));
    let local_osc7 = resolve_screen_link_at_cell(
        &screen,
        2,
        3,
        Some("file://workstation.local/home/user/repo"),
        LinkOrigin::Local,
        Some("workstation"),
    )
    .expect("local osc7 hit");
    let lrf = local_osc7.resolved_file.expect("local resolved");
    assert_eq!(lrf.path, "/home/user/repo/src/lib.rs");
    assert_eq!(lrf.host, None);

    // Foreign host in OSC 7 (e.g. local terminal SSH'd elsewhere) stays tagged remote.
    let foreign_osc7 = resolve_screen_link_at_cell(
        &screen,
        2,
        3,
        Some("file://otherbox/srv/app"),
        LinkOrigin::Local,
        Some("workstation"),
    )
    .expect("foreign osc7 hit");
    assert_eq!(
        foreign_osc7.resolved_file.expect("foreign").host.as_deref(),
        Some("otherbox")
    );

    // Soft-wrapped plain-text relative file ref across rows 1..=2.
    write_screen_line(
        &mut screen,
        1,
        "see ../docs/stage-guide.",
        rgb(0xff, 0xff, 0xff),
    );
    screen.wrapped[1] = true;
    write_screen_line(&mut screen, 2, "md:42:3 ok", rgb(0xff, 0xff, 0xff));
    let wrapped = resolve_screen_link_at_cell(
        &screen,
        2,
        2,
        Some("/workspace/repo/src"),
        LinkOrigin::Remote {
            host: "buildbox".to_owned(),
        },
        Some("workstation"),
    )
    .expect("wrapped file hit");
    assert!(!wrapped.from_osc8);
    assert_eq!(
        wrapped.origin,
        LinkOrigin::Remote {
            host: "buildbox".to_owned()
        }
    );
    let rf = wrapped.resolved_file.expect("resolved file");
    assert_eq!(rf.path, "/workspace/repo/docs/stage-guide.md");
    assert_eq!(rf.line, Some(42));
    assert_eq!(rf.col, Some(3));
    assert_eq!(rf.host.as_deref(), Some("buildbox"));
    assert_eq!(
        wrapped.cell_spans,
        vec![
            LogicalCellSpan {
                row: 1,
                col_start: 4,
                col_end: 24
            },
            LogicalCellSpan {
                row: 2,
                col_start: 0,
                col_end: 7
            },
        ]
    );
}
