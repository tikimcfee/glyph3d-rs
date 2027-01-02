use std::path::{Path, PathBuf};

use glam::Vec2;
use glyph_port::{Modifiers, SurfaceInput};
use glyph_ui::{build_palette, PaletteEntry, PaletteModel, ThemeTokens};
use glyph_wm::WmAction;
use winit::window::CursorIcon;

use crate::input::HostKeyCommand;
use crate::launcher::{AppEntry, TrackedAppInfo};
use crate::StageModKey;

use super::*;

/// Platform-parameterized modifier label shown in shortcut hints
/// (`"Cmd"` on macOS, `"Super"` elsewhere, or `"Ctrl+Alt"`).
pub(crate) const fn mod_label_for(wm_mod: StageModKey, is_macos: bool) -> &'static str {
    wm_mod.display_label_for(is_macos)
}

/// Modifier label shown in shortcut hints for the current OS.
pub(crate) const fn mod_label(wm_mod: StageModKey) -> &'static str {
    wm_mod.display_label()
}

fn model_items(model: &PaletteModel) -> Vec<(String, String)> {
    model
        .entries
        .iter()
        .filter_map(|e| match e {
            PaletteEntry::Item {
                label, shortcut, ..
            } => Some((label.clone(), shortcut.clone())),
            PaletteEntry::Header(_) => None,
        })
        .collect()
}

fn model_headers(model: &PaletteModel) -> Vec<String> {
    model
        .entries
        .iter()
        .filter_map(|e| match e {
            PaletteEntry::Header(h) => Some(h.clone()),
            PaletteEntry::Item { .. } => None,
        })
        .collect()
}

impl CommandPalette {
    pub(crate) fn query(&self) -> &str {
        self.query.as_str()
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn commands(&self) -> &[PaletteCommand] {
        self.catalog.commands()
    }

    /// Replace the cached launcher application entries (e.g. `"App: Firefox"`).
    pub(crate) fn set_app_commands(&mut self, apps: Vec<PaletteCommand>) {
        let prev = self.selected_command_key();
        self.catalog.set_app_commands(apps);
        self.restore_selected(prev);
    }

    pub(crate) fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Indices into [`Self::commands`] whose label contains every whitespace-separated query
    /// word, ignoring case, in command order.
    pub(crate) fn filtered(&self) -> Vec<usize> {
        let words: Vec<String> = self
            .query
            .as_str()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.catalog
            .commands()
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                let label = c.label.to_lowercase();
                words.iter().all(|w| label.contains(w.as_str()))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Run visible row `row` directly (alias for [`Self::execute_row`]).
    pub(crate) fn click_item(&mut self, row: usize) -> PaletteOutcome {
        self.execute_row(row)
    }
}

fn press(key: &str, text: Option<&str>) -> SurfaceInput {
    SurfaceInput::Key {
        key: key.to_owned(),
        code: None,
        text: text.map(str::to_owned),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    }
}

fn press_ctrl(key: &str, code: &str) -> SurfaceInput {
    SurfaceInput::Key {
        key: key.to_owned(),
        code: Some(code.to_owned()),
        text: None,
        pressed: true,
        repeat: false,
        mods: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    }
}

fn type_str(p: &mut CommandPalette, s: &str) {
    for ch in s.chars() {
        let t = ch.to_string();
        assert_eq!(p.handle_key(&press(&t, Some(&t))), PaletteOutcome::Updated);
    }
}

#[test]
fn builtins_cover_brief_commands_with_mod_hints() {
    let cmds = builtin_commands(StageModKey::CtrlAlt);
    let labels: Vec<&str> = cmds.iter().map(|c| c.label.as_str()).collect();
    for want in [
        "Toggle 3D Perspective",
        "Toggle Overview",
        "Fit-All Overview",
        "New Terminal",
        "Split Terminal Right (Vertical)",
        "Split Terminal Down (Horizontal)",
        "Open 3D Repo",
        "Toggle Tabbed Column",
        "Toggle Fullscreen",
        "Toggle Floating",
        "Cycle Width Preset",
        "Full Width",
        "Close Window",
        "Move Window to Next Output",
        "Focus Next Output",
        "New Stage Window",
        "Launch Alacritty (Wayland)",
        "Launch Kate (Wayland)",
        "Launch mpv (Wayland)",
        "Reset Camera",
        "Toggle Navigation Mode (Camera Pan / Row Slide)",
        "Save Layout State",
        "Refresh App Cache",
    ] {
        assert!(labels.contains(&want), "missing {want}");
    }
    assert_eq!(cmds[0].shortcut, "Ctrl+Alt+3");
    let super_cmds = builtin_commands(StageModKey::Super);
    let sup = mod_label(StageModKey::Super);
    let by_label = |label: &str| {
        super_cmds
            .iter()
            .find(|c| c.label == label)
            .unwrap_or_else(|| panic!("missing builtin {label}"))
    };
    assert_eq!(by_label("Fit-All Overview").shortcut, format!("{sup}+G"));
    assert_eq!(by_label("New Terminal").shortcut, format!("{sup}+T"));
    assert_eq!(
        by_label("Split Terminal Right (Vertical)").shortcut,
        format!("{sup}+D")
    );
    assert_eq!(
        by_label("Split Terminal Down (Horizontal)").shortcut,
        format!("Shift+{sup}+D")
    );
    assert_eq!(by_label("Open 3D Repo").shortcut, format!("Shift+{sup}+B"));
    assert_eq!(
        by_label("Toggle Tabbed Column").shortcut,
        format!("{sup}+E")
    );
    assert_eq!(by_label("Toggle Dock Sidebar").shortcut, format!("{sup}+B"));
    assert_eq!(mod_label_for(StageModKey::Super, true), "Cmd");
    assert_eq!(mod_label_for(StageModKey::Super, false), "Super");
    assert_eq!(mod_label_for(StageModKey::CtrlAlt, true), "Ctrl+Alt");
    let float_cmd = cmds
        .iter()
        .find(|c| c.label == "Toggle Floating")
        .expect("Toggle Floating");
    assert_eq!(float_cmd.shortcut, "Ctrl+Alt+Shift+F");
    let save_cmd = cmds
        .iter()
        .find(|c| c.label == "Save Layout State")
        .expect("Save Layout State");
    assert_eq!(save_cmd.command, HostKeyCommand::SaveState);
    let refresh_cmd = cmds
        .iter()
        .find(|c| c.label == "Refresh App Cache")
        .expect("Refresh App Cache");
    assert_eq!(refresh_cmd.command, HostKeyCommand::RefreshAppCache);
}

#[test]
fn grouped_browsing_and_recent_promotion_order_sections_cleanly() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open();
    let m = p.model();
    assert!(!m.show_category_tags);
    assert_eq!(
        model_headers(&m),
        vec![
            "Fleet & Terminals",
            "Windows & Layout",
            "View & Workspaces",
            "Repos & Docs",
            "Apps & Stage",
        ]
    );

    // Execute "Reset Camera" then "Open Settings" -> both promote to `Recent` (newest first).
    type_str(&mut p, "Reset Camera");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::ResetCamera)
    );
    p.open();
    type_str(&mut p, "Open Settings");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::ToggleSettings)
    );

    p.open();
    let m2 = p.model();
    assert_eq!(model_headers(&m2)[0], "Recent");
    let items = model_items(&m2);
    assert_eq!(items[0].0, "Open Settings");
    assert_eq!(items[1].0, "Reset Camera");

    // Cap at PALETTE_MAX_RECENT (4) and deduplicate on repeat execution.
    p.record_recent("Toggle Overview");
    p.record_recent("New Terminal");
    p.record_recent("Save Layout State");
    assert_eq!(p.recent_labels().len(), PALETTE_MAX_RECENT);
    assert_eq!(p.recent_labels()[0], "Save Layout State");
}

#[test]
fn query_filters_case_insensitively_and_ranks_fuzzy_and_category_queries() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open();
    assert_eq!(p.filtered().len(), p.commands().len());
    type_str(&mut p, "TOGGLE");
    let m = p.model();
    assert!(m.show_category_tags);
    assert!(model_headers(&m).is_empty());
    let labels: Vec<String> = model_items(&m).into_iter().map(|(l, _)| l).collect();
    assert!(labels.iter().all(|l| l.to_lowercase().contains("toggle")));
    assert!(labels.iter().any(|l| l == "Toggle Perf HUD"));
    assert!(labels.iter().any(|l| l == "Toggle Input Capture"));
    assert!(labels.iter().any(|l| l == "Toggle Relative Mouse"));
    assert!(labels.iter().any(|l| l == "Toggle Dock Sidebar"));
    assert!(labels.iter().any(|l| l == "Toggle Minimap"));
    assert!(labels
        .iter()
        .any(|l| l == "Toggle Navigation Mode (Camera Pan / Row Slide)"));
    assert_eq!(labels.len(), 11);
    type_str(&mut p, " full");
    assert_eq!(model_items(&p.model())[0].0, "Toggle Fullscreen");
    assert_eq!(model_items(&p.model()).len(), 1);

    // Backspace widens again.
    for _ in 0..5 {
        p.handle_key(&press("Backspace", None));
    }
    assert_eq!(p.query(), "TOGGLE");

    // Unmatched query yields a safe non-executing hint row.
    type_str(&mut p, "zzz");
    assert!(p.filtered().is_empty());
    assert_eq!(
        model_items(&p.model()),
        vec![(
            "No match — type '> TOGGLEzzz' to run".to_owned(),
            "hint".to_owned()
        )]
    );
    assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
    assert!(p.is_open());

    // Category search (`"fleet"`) surfaces `Fleet & Terminals` items with category tags.
    p.clear_query();
    type_str(&mut p, "fleet");
    let fleet_m = p.model();
    assert!(fleet_m.show_category_tags);
    let fleet_labels: Vec<String> = model_items(&fleet_m).into_iter().map(|(l, _)| l).collect();
    assert!(fleet_labels.iter().any(|l| l == "New Terminal"));
    assert!(fleet_labels
        .iter()
        .any(|l| l == "Split Terminal Right (Vertical)"));

    // Fuzzy subsequence (`"t3d"`) finds `"Toggle 3D Perspective"`.
    p.clear_query();
    type_str(&mut p, "t3d");
    assert_eq!(model_items(&p.model())[0].0, "Toggle 3D Perspective");
}

#[test]
fn keyboard_ergonomics_ctrl_nav_word_delete_caret_and_page_jumps_work() {
    let mut p = CommandPalette::new(StageModKey::Super);
    let theme = ThemeTokens::default();
    p.open();
    p.sync_layout((1280.0, 800.0), (480.0, 520.0), &theme);

    // Ctrl+N / Ctrl+J advance; Ctrl+P / Ctrl+K go back and wrap.
    assert_eq!(p.selected(), 0);
    assert_eq!(
        p.handle_key(&press_ctrl("n", "KeyN")),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 1);
    assert_eq!(
        p.handle_key(&press_ctrl("j", "KeyJ")),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 2);
    assert_eq!(
        p.handle_key(&press_ctrl("p", "KeyP")),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 1);
    assert_eq!(
        p.handle_key(&press_ctrl("k", "KeyK")),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 0);
    assert_eq!(
        p.handle_key(&press_ctrl("p", "KeyP")),
        PaletteOutcome::Updated
    );
    let last = model_items(&p.model()).len() - 1;
    assert_eq!(p.selected(), last);

    // PageUp / PageDown move by viewport page without panicking.
    assert_eq!(
        p.handle_key(&press("PageUp", None)),
        PaletteOutcome::Updated
    );
    assert!(p.selected() < last);
    assert_eq!(
        p.handle_key(&press("PageDown", None)),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), last);

    // Cursor editing: Left, Right, Home, End, Delete, Ctrl+W, Ctrl+U.
    type_str(&mut p, "alpha beta");
    assert_eq!(p.query(), "alpha beta");
    assert_eq!(p.query_cursor(), 10);
    p.handle_key(&press("Home", None));
    assert_eq!(p.query_cursor(), 0);
    p.handle_key(&press("Delete", None));
    assert_eq!(p.query(), "lpha beta");
    p.handle_key(&press("ArrowRight", None));
    assert_eq!(p.query_cursor(), 1);
    p.handle_key(&press("End", None));
    assert_eq!(p.query_cursor(), 9);
    assert_eq!(
        p.handle_key(&press_ctrl("w", "KeyW")),
        PaletteOutcome::Updated
    );
    assert_eq!(p.query(), "lpha ");
    assert_eq!(
        p.handle_key(&press_ctrl("u", "KeyU")),
        PaletteOutcome::Updated
    );
    assert_eq!(p.query(), "");
    assert_eq!(p.query_cursor(), 0);
}

#[test]
fn move_only_hover_wheel_isolation_and_backdrop_dismiss_work() {
    let mut p = CommandPalette::new(StageModKey::Super);
    let theme = ThemeTokens::default();
    p.open();
    p.seed_pointer(Some(Vec2::new(640.0, 260.0)));
    p.sync_layout((1280.0, 800.0), (480.0, 420.0), &theme);

    // Stationary pointer (delta <= 0.5px) must NOT steal hover.
    let (changed, _) = p.on_pointer_move(Vec2::new(640.2, 260.1), Some("palette:3"));
    assert!(!changed);
    assert_eq!(p.model().hovered, None);

    // Real pointer move (> 0.5px) highlights the hovered row and shows Pointer cursor.
    let (changed, cursor) = p.on_pointer_move(Vec2::new(644.0, 262.0), Some("palette:3"));
    assert!(changed);
    assert_eq!(cursor, CursorIcon::Pointer);
    assert_eq!(p.model().hovered, Some(3));

    // Keyboard navigation clears hover without changing `last_pointer_pt`.
    assert_eq!(
        p.handle_key(&press("ArrowDown", None)),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 1);
    assert_eq!(p.model().hovered, None);

    // Wheel scrolling scrolls pixels cleanly without changing keyboard `selected`.
    assert!(p.on_pixel_scroll(84.5));
    assert!((p.scroll_px() - 84.5).abs() < 1e-3);
    assert_eq!(p.selected(), 1);

    // Clicking interior card absorbs; clicking backdrop dismisses.
    assert_eq!(p.click_hit("palette:card"), PaletteOutcome::Ignored);
    assert!(p.is_open());
    assert_eq!(p.click_hit("palette:backdrop"), PaletteOutcome::Closed);
    assert!(!p.is_open());
}

#[test]
fn selection_wraps_and_enter_executes_and_closes() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open();
    type_str(&mut p, "launch");
    assert_eq!(p.filtered().len(), 3);
    assert_eq!(
        p.handle_key(&press("ArrowUp", None)),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 2);
    assert_eq!(
        p.handle_key(&press("ArrowDown", None)),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 0);
    p.handle_key(&press("ArrowDown", None));
    let expected_cmd = match p.execute_row(1) {
        PaletteOutcome::Execute(cmd) => cmd,
        other => panic!("expected execute, got {other:?}"),
    };
    assert!(matches!(expected_cmd, HostKeyCommand::LaunchApp(_)));
    assert!(!p.is_open());
    assert_eq!(p.query(), "");
}

#[test]
fn escape_closes_modified_and_release_keys_are_ignored() {
    let mut p = CommandPalette::new(StageModKey::Super);
    assert_eq!(
        p.handle_key(&press("a", Some("a"))),
        PaletteOutcome::Ignored
    );
    p.toggle();
    assert!(p.is_open());
    let ctrl_a = SurfaceInput::Key {
        key: "a".to_owned(),
        code: Some("KeyA".to_owned()),
        text: Some("a".to_owned()),
        pressed: true,
        repeat: false,
        mods: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    };
    assert_eq!(p.handle_key(&ctrl_a), PaletteOutcome::Ignored);
    let release = SurfaceInput::Key {
        key: "a".to_owned(),
        code: Some("KeyA".to_owned()),
        text: None,
        pressed: false,
        repeat: false,
        mods: Modifiers::default(),
    };
    assert_eq!(p.handle_key(&release), PaletteOutcome::Ignored);
    assert_eq!(p.query(), "");
    assert_eq!(p.handle_key(&press("Escape", None)), PaletteOutcome::Closed);
    assert!(!p.is_open());
}

#[test]
fn handle_text_appends_ime_commit_and_filters_commands() {
    let mut p = CommandPalette::new(StageModKey::Super);
    assert_eq!(p.handle_text("term"), PaletteOutcome::Ignored);
    p.open();
    assert_eq!(p.handle_text("term\n"), PaletteOutcome::Updated);
    assert_eq!(p.query(), "term");
    assert!(!p.filtered().is_empty());
}

#[test]
fn clicks_on_built_rows_execute_the_filtered_command() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open();
    type_str(&mut p, "camera");
    let theme = ThemeTokens::default();
    let dl = build_palette(&p.model(), (1280.0, 800.0), &theme);
    let row = dl
        .hit_boxes
        .iter()
        .find(|hb| parse_palette_hit(&hb.id) == Some(0))
        .expect("row 0 hit box");
    let hit = dl
        .hit_test(
            row.rect[0] + row.rect[2] * 0.5,
            row.rect[1] + row.rect[3] * 0.5,
        )
        .expect("hit inside row")
        .to_owned();
    assert_eq!(
        p.click_hit(&hit),
        PaletteOutcome::Execute(HostKeyCommand::ResetCamera)
    );
    assert!(!p.is_open());
    assert_eq!(parse_palette_hit("palette:3:hint"), Some(3));
    assert_eq!(parse_palette_hit("palette:query"), None);
    assert_eq!(parse_palette_hit("ws:1"), None);
}

#[test]
fn app_and_dynamic_commands_filter_navigate_clamp_and_execute() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.set_launcher_apps(&[
        AppEntry {
            id: "firefox.desktop".to_owned(),
            name: "Firefox".to_owned(),
            generic_name: Some("Web Browser".to_owned()),
            exec: vec!["firefox".to_owned()],
            keywords: vec!["internet".to_owned(), "mozilla".to_owned()],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
        AppEntry {
            id: "gimp.desktop".to_owned(),
            name: "GIMP".to_owned(),
            generic_name: Some("Image Editor".to_owned()),
            exec: vec!["gimp".to_owned()],
            keywords: vec!["graphics".to_owned()],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
    ]);
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry::plain(running_app_command(&TrackedAppInfo {
            pid: 1234,
            name: "firefox".to_owned(),
            argv: vec!["firefox".to_owned()],
            launched_at_unix_ms: 1,
            isolated_profile: None,
            log_path: None,
            terminating: false,
        })),
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Jump: agent-lead".to_owned(),
            shortcut: "fleet".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(42))),
        }),
    ]);

    // Keyword search finds Firefox via its indexed `generic_name`/`keywords`.
    p.open();
    type_str(&mut p, "browser");
    assert_eq!(
        model_items(&p.model()),
        vec![("App: Firefox".to_owned(), "app".to_owned())]
    );
    assert_eq!(
        p.click_item(0),
        PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec!["firefox".to_owned()]))
    );

    // Dynamic running app command matches and executes KillApp(1234).
    p.open();
    type_str(&mut p, "kill 1234");
    assert_eq!(
        model_items(&p.model()),
        vec![("Kill: firefox (pid 1234)".to_owned(), "kill".to_owned())]
    );
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::KillApp(1234))
    );

    // Dynamic fleet command matches and selection clamps safely when dynamic list shrinks.
    p.open();
    p.handle_key(&press("ArrowUp", None));
    assert!(p.selected() > 0);
    p.set_app_commands(Vec::new());
    p.set_dynamic_entries(Vec::new());
    assert!(p.selected() < model_items(&p.model()).len());
}

#[test]
fn explicit_run_prefixes_and_unmatched_freeform_queries_execute_or_hint() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.set_app_commands(vec![PaletteCommand {
        label: "App: Firefox".to_owned(),
        shortcut: "app".to_owned(),
        command: HostKeyCommand::LaunchApp(vec!["firefox".to_owned()]),
    }]);

    // `run <cmd>` prepends top-priority Run entry even when apps match.
    p.open();
    type_str(&mut p, "run firefox --private-window");
    let items = model_items(&p.model());
    assert_eq!(
        items[0],
        (
            "Run: firefox --private-window".to_owned(),
            "exec".to_owned()
        )
    );
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec![
            "firefox".to_owned(),
            "--private-window".to_owned(),
        ]))
    );

    // `> <cmd>` parses quoted arguments and works with click_hit too.
    p.open();
    type_str(&mut p, "> kate \"my notes.txt\"");
    assert_eq!(
        model_items(&p.model())[0],
        ("Run: kate \"my notes.txt\"".to_owned(), "exec".to_owned())
    );
    assert_eq!(
        p.click_hit("palette:0"),
        PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec![
            "kate".to_owned(),
            "my notes.txt".to_owned(),
        ]))
    );

    // Unclosed quote shows parse hint and ignores Enter without closing palette.
    p.open();
    type_str(&mut p, "run echo \"unclosed");
    let items = model_items(&p.model());
    assert_eq!(items[0].1, "hint");
    assert!(items[0].0.contains("unclosed double quote"));
    assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
    assert!(p.is_open(), "palette stays open on parse hint");

    // Bare `>` does not execute a bogus `>` binary.
    p.close();
    p.open();
    type_str(&mut p, ">");
    assert_eq!(model_items(&p.model())[0].1, "hint");
    assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
    assert!(p.is_open());

    // `> firefox` prepends `Run: firefox` at row 0 and keeps matching `App: Firefox` at row 1.
    p.open();
    type_str(&mut p, "> firefox");
    let items = model_items(&p.model());
    assert_eq!(items[0], ("Run: firefox".to_owned(), "exec".to_owned()));
    assert_eq!(items[1], ("App: Firefox".to_owned(), "app".to_owned()));
    assert_eq!(
        p.handle_key(&press("ArrowDown", None)),
        PaletteOutcome::Updated
    );
    assert_eq!(p.selected(), 1);
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec!["firefox".to_owned()]))
    );

    // Unmatched bare command `shutdown` NEVER executes without explicit `>` / `run ` prefix.
    p.close();
    p.open();
    type_str(&mut p, "shutdown");
    assert_eq!(
        model_items(&p.model()),
        vec![(
            "No match — type '> shutdown' to run".to_owned(),
            "hint".to_owned()
        )]
    );
    assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
    assert!(p.is_open());

    // `Terminal=true` launcher entries emit LaunchTerminalApp instead of LaunchApp.
    let term_app = AppEntry {
        id: "htop.desktop".to_owned(),
        name: "htop".to_owned(),
        generic_name: Some("Process Viewer".to_owned()),
        exec: vec!["htop".to_owned()],
        keywords: vec![],
        terminal: true,
        source_path: None,
        working_dir: None,
    };
    assert_eq!(
        app_entry_command(&term_app),
        PaletteCommand {
            label: "App: htop".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::LaunchTerminalApp {
                title: "htop".to_owned(),
                argv: vec!["htop".to_owned()],
            },
        }
    );

    // Multi-byte UTF-8 where byte index 4 lies inside a char never panics.
    p.close();
    p.open();
    assert_eq!(p.handle_text("a😀b"), PaletteOutcome::Updated);
    assert_eq!(
        model_items(&p.model()),
        vec![(
            "No match — type '> a😀b' to run".to_owned(),
            "hint".to_owned()
        )]
    );
}

#[test]
fn repo_command_prefill_and_tilde_expansion() {
    let home = Path::new("/tmp/test-home");
    assert_eq!(
        expand_tilde_path_with_home("~/dev/project", Some(home)),
        PathBuf::from("/tmp/test-home/dev/project")
    );
    assert_eq!(
        expand_tilde_path_with_home("~", Some(home)),
        PathBuf::from("/tmp/test-home")
    );
    assert_eq!(
        expand_tilde_path_with_home("\"/tmp/my repo\"", Some(home)),
        PathBuf::from("/tmp/my repo")
    );
    assert_eq!(
        expand_tilde_path_with_home("'/var/src/app'", Some(home)),
        PathBuf::from("/var/src/app")
    );

    let mut p = CommandPalette::new(StageModKey::Super);
    p.open_prefilled("repo ");
    assert!(p.is_open());
    assert_eq!(p.query(), "repo ");
    assert_eq!(model_items(&p.model()).len(), 1);
    assert_eq!(model_items(&p.model())[0].1, "hint");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Ignored,
        "empty `repo ` must show hint only and not execute on Enter"
    );

    type_str(&mut p, "/tmp/demo-repo");
    assert_eq!(
        model_items(&p.model()),
        vec![("Open 3D Repo: /tmp/demo-repo".to_owned(), "repo".to_owned())]
    );
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::SpawnRepoAt(PathBuf::from("/tmp/demo-repo")))
    );
    assert!(!p.is_open());

    // Case-insensitive `REPO ` prefix works too; bare `repo` still matches built-in command.
    p.open_prefilled("REPO ");
    type_str(&mut p, "/opt/code");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::SpawnRepoAt(PathBuf::from("/opt/code")))
    );

    p.open();
    type_str(&mut p, "repo");
    assert!(
        model_items(&p.model())
            .iter()
            .any(|(label, _)| label == "Open 3D Repo"),
        "bare `repo` query must still match built-in Open 3D Repo entry"
    );
}

#[test]
fn the_rename_prompt_starts_at_the_label_and_enter_returns_the_trimmed_text() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open_rename(RenamePrompt {
        key: "dev/t3".to_owned(),
        current: "builder".to_owned(),
    });
    assert_eq!(p.query_text(), "builder");
    let model = p.model();
    assert!(model.rename_mode);
    let items = model_items(&model);
    assert_eq!(items[0].0, "Keep dev/t3 as “builder”");
    assert!(items[1].0.starts_with("Esc cancels"));

    // Typing edits the label; the commands are not searched.
    let key = |k: &str, text: Option<&str>| SurfaceInput::Key {
        key: k.to_owned(),
        code: None,
        text: text.map(str::to_owned),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };
    for _ in 0..7 {
        let _ = p.handle_key(&key("Backspace", None));
    }
    let _ = p.handle_text(" split ");
    let items = model_items(&p.model());
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0].0, "Rename dev/t3 to “split”");
    // The hint row does nothing, and arrows never move selection off row 0.
    assert_eq!(p.execute_row(1), PaletteOutcome::Ignored);
    assert_eq!(
        p.handle_key(&key("ArrowDown", None)),
        PaletteOutcome::Ignored
    );
    assert_eq!(p.handle_key(&key("ArrowUp", None)), PaletteOutcome::Ignored);
    assert_eq!(p.model().selected, 0);
    assert_eq!(
        p.handle_key(&key("Enter", None)),
        PaletteOutcome::Rename {
            key: "dev/t3".to_owned(),
            label: "split".to_owned(),
        }
    );
    assert!(!p.is_open() && p.rename_prompt().is_none());

    // Emptied, Enter clears the label; Escape cancels without renaming.
    p.open_rename(RenamePrompt {
        key: "dev/t3".to_owned(),
        current: "x".to_owned(),
    });
    let _ = p.clear_query();
    assert_eq!(model_items(&p.model())[0].0, "Clear the label of dev/t3");
    assert_eq!(
        p.click_hit("palette:0"),
        PaletteOutcome::Rename {
            key: "dev/t3".to_owned(),
            label: String::new(),
        }
    );
    p.open_rename(RenamePrompt {
        key: "dev/t3".to_owned(),
        current: "x".to_owned(),
    });
    assert_eq!(p.handle_key(&key("Escape", None)), PaletteOutcome::Closed);
    assert!(p.rename_prompt().is_none());

    // Opening the palette normally leaves rename mode behind.
    p.open_rename(RenamePrompt {
        key: "dev/t3".to_owned(),
        current: String::new(),
    });
    p.open();
    assert!(p.rename_prompt().is_none());
    assert!(!p.model().rename_mode);
    assert!(model_items(&p.model())
        .iter()
        .any(|(l, _)| l == "Rename Terminal…"));
}

fn key_with(key: &str, code: &str, mods: Modifiers) -> SurfaceInput {
    SurfaceInput::Key {
        key: key.to_owned(),
        code: Some(code.to_owned()),
        text: None,
        pressed: true,
        repeat: false,
        mods,
    }
}

fn tab(shift: bool) -> SurfaceInput {
    key_with(
        "Tab",
        "Tab",
        Modifiers {
            shift,
            ..Modifiers::default()
        },
    )
}

fn active_scope_id(model: &PaletteModel) -> String {
    let active: Vec<&str> = model
        .scopes
        .iter()
        .filter(|c| c.active)
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(active.len(), 1, "one scope is shown: {active:?}");
    active[0].to_owned()
}

fn item_categories(model: &PaletteModel) -> Vec<String> {
    model
        .entries
        .iter()
        .filter_map(|e| match e {
            PaletteEntry::Item { category, .. } => Some(category.clone()),
            PaletteEntry::Header(_) => None,
        })
        .collect()
}

#[test]
fn the_model_carries_the_scope_row_glyphs_and_the_keycap_footer() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open();
    let m = p.model();
    let row: Vec<(&str, &str, &str)> = m
        .scopes
        .iter()
        .map(|c| (c.id.as_str(), c.prefix.as_str(), c.label.as_str()))
        .collect();
    assert_eq!(
        row,
        [
            ("all", "", "All"),
            ("recent", "", "Recent"),
            ("fleet", "@", "Fleet"),
            ("layout", "", "Layout"),
            ("view", "#", "View"),
            ("repos", "/", "Repos"),
            ("run", ">", "Run"),
        ]
    );
    assert_eq!(active_scope_id(&m), "all");
    assert_eq!(
        m.placeholder,
        "Search commands, @agents, #workspaces, /repos, > run"
    );
    assert!(m.footer_hint.is_empty(), "the keycap footer");
    // Every command has a glyph; a few the eye looks for first.
    let glyph_of = |label: &str| {
        m.entries
            .iter()
            .find_map(|e| match e {
                PaletteEntry::Item {
                    label: l, glyph, ..
                } if l == label => Some(glyph.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {label}"))
    };
    assert!(m.entries.iter().all(|e| match e {
        PaletteEntry::Item { glyph, .. } => !glyph.is_empty(),
        PaletteEntry::Header(_) => true,
    }));
    assert_eq!(glyph_of("New Terminal"), "›");
    assert_eq!(glyph_of("Rename Terminal…"), "✎");
    assert_eq!(glyph_of("Split Terminal Down (Horizontal)"), "⬓");
    assert_eq!(glyph_of("Open 3D Repo"), "⎇");
    assert_eq!(glyph_of("Open Settings"), "⚙");

    // The rename prompt has no scope row and keeps its own footer.
    p.open_rename(RenamePrompt {
        key: "dev/t3".to_owned(),
        current: "x".to_owned(),
    });
    let m = p.model();
    assert!(m.scopes.is_empty());
    assert_eq!(m.footer_hint, "↵ save  ·  Esc cancel");
    assert_eq!(p.handle_key(&tab(false)), PaletteOutcome::Ignored);
    assert_eq!(p.click_hit("palette:scope:fleet"), PaletteOutcome::Ignored);
}

#[test]
fn a_chip_click_shows_its_scope_from_the_top() {
    let mut p = CommandPalette::new(StageModKey::Super);
    let theme = ThemeTokens::default();
    p.open();
    p.sync_layout((1280.0, 800.0), (580.0, 520.0), &theme);
    assert_eq!(
        p.handle_key(&press("ArrowDown", None)),
        PaletteOutcome::Updated
    );
    assert!(p.on_pixel_scroll(60.0));

    assert_eq!(p.click_hit("palette:scope:fleet"), PaletteOutcome::Updated);
    let m = p.model();
    assert_eq!(active_scope_id(&m), "fleet");
    assert_eq!(model_headers(&m), ["Fleet & Terminals"]);
    let cats = item_categories(&m);
    assert!(!cats.is_empty());
    assert!(cats.iter().all(|c| c == "Fleet & Terminals"), "{cats:?}");
    assert_eq!((m.selected, m.scroll_px), (0, 0.0));
    assert_eq!(m.filtered_count, cats.len());
    assert_eq!(m.total_count, p.commands().len());
    // `Enter` runs the scope's first row.
    let first = model_items(&m)[0].0.clone();
    assert_eq!(first, "New Terminal");

    // A chip is a pointer target and no row; an unknown chip does nothing.
    let (_, cursor) = p.on_pointer_move(Vec2::new(10.0, 10.0), Some("palette:scope:view"));
    assert_eq!(cursor, CursorIcon::Pointer);
    assert_eq!(p.model().hovered, None);
    assert_eq!(p.click_hit("palette:scope:nope"), PaletteOutcome::Ignored);
    assert_eq!(active_scope_id(&p.model()), "fleet");

    // Closing and opening again shows every scope.
    p.close();
    p.open();
    assert_eq!(active_scope_id(&p.model()), "all");
    assert!(model_headers(&p.model()).len() > 1);
}

#[test]
fn tab_walks_the_scope_row_and_alt_or_ctrl_digits_jump_into_it() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open();
    let order = ["all", "recent", "fleet", "layout", "view", "repos", "run"];
    for want in order.iter().cycle().skip(1).take(7) {
        assert_eq!(p.handle_key(&tab(false)), PaletteOutcome::Updated);
        assert_eq!(active_scope_id(&p.model()), *want);
    }
    for want in order.iter().rev().cycle().take(7) {
        assert_eq!(p.handle_key(&tab(true)), PaletteOutcome::Updated);
        assert_eq!(active_scope_id(&p.model()), *want);
    }
    // Tab never types a tab.
    assert_eq!(p.query(), "");

    let alt = Modifiers {
        alt: true,
        ..Modifiers::default()
    };
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    for (n, want) in order.iter().enumerate() {
        let digit = (n + 1).to_string();
        let code = format!("Digit{digit}");
        assert_eq!(
            p.handle_key(&key_with(&digit, &code, alt)),
            PaletteOutcome::Updated
        );
        assert_eq!(active_scope_id(&p.model()), *want, "Alt+{digit}");
        p.set_scope(PaletteScope::All);
        assert_eq!(
            p.handle_key(&key_with(&digit, &code, ctrl)),
            PaletteOutcome::Updated
        );
        assert_eq!(active_scope_id(&p.model()), *want, "Ctrl+{digit}");
    }
    // macOS gives `Alt+3` the text `£`: the physical key decides.
    assert_eq!(
        p.handle_key(&key_with("£", "Digit3", alt)),
        PaletteOutcome::Updated
    );
    assert_eq!(active_scope_id(&p.model()), "fleet");
    // There is no eighth scope, and other chords are not scope keys.
    assert_eq!(
        p.handle_key(&key_with("8", "Digit8", alt)),
        PaletteOutcome::Ignored
    );
    let ctrl_alt = Modifiers {
        ctrl: true,
        alt: true,
        ..Modifiers::default()
    };
    assert_eq!(
        p.handle_key(&key_with("1", "Digit1", ctrl_alt)),
        PaletteOutcome::Ignored
    );
    assert_eq!(active_scope_id(&p.model()), "fleet");
}

#[test]
fn a_typed_prefix_shows_its_scope_until_it_is_gone() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.set_dynamic_entries(vec![PaletteDynamicEntry::plain(PaletteCommand {
        label: "Agent: reviewer (build)".to_owned(),
        shortcut: String::new(),
        command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(9))),
    })]);
    p.open();
    assert_eq!(p.click_hit("palette:scope:view"), PaletteOutcome::Updated);

    // `@` shows Fleet, browsing it while nothing follows.
    type_str(&mut p, "@");
    let m = p.model();
    assert_eq!(active_scope_id(&m), "fleet");
    assert_eq!(model_headers(&m), ["Fleet & Terminals"]);
    // `@rev` searches Fleet alone: the agent, not `Toggle 3D Perspective` or the like.
    type_str(&mut p, "rev");
    let m = p.model();
    let items = model_items(&m);
    assert_eq!(items[0].0, "Agent: reviewer (build)");
    assert!(item_categories(&m).iter().all(|c| c == "Fleet & Terminals"));
    assert_eq!(m.query, "@rev", "the query is what was typed");

    // Clearing it returns to the scope chosen.
    assert_eq!(p.clear_query(), PaletteOutcome::Updated);
    assert_eq!(active_scope_id(&p.model()), "view");

    // `#` is View; `/` is Repos.
    type_str(&mut p, "#");
    assert_eq!(active_scope_id(&p.model()), "view");
    p.clear_query();
    type_str(&mut p, "/");
    let m = p.model();
    assert_eq!(active_scope_id(&m), "repos");
    assert!(model_items(&m).iter().any(|(l, _)| l == "Open 3D Repo"));
    assert!(item_categories(&m).iter().all(|c| c == "Repos & Docs"));

    // Tab from a typed prefix moves on from the scope it shows, dropping the prefix.
    p.clear_query();
    type_str(&mut p, "@new");
    assert_eq!(p.handle_key(&tab(false)), PaletteOutcome::Updated);
    assert_eq!(active_scope_id(&p.model()), "layout");
    assert_eq!(p.query(), "new");
    // A chip does the same.
    p.clear_query();
    type_str(&mut p, "#zoom");
    assert_eq!(p.click_hit("palette:scope:all"), PaletteOutcome::Updated);
    assert_eq!(p.query(), "zoom");
    assert_eq!(active_scope_id(&p.model()), "all");

    // Nothing in a scope matches: a hint that runs nothing.
    p.set_scope(PaletteScope::Layout);
    p.clear_query();
    type_str(&mut p, "settings");
    let items = model_items(&p.model());
    assert_eq!(
        items,
        [(
            "No match in Layout — Tab for the next scope".to_owned(),
            "hint".to_owned()
        )]
    );
    assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);
}

#[test]
fn a_slash_path_opens_a_repo_and_gt_still_runs() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.set_app_commands(vec![PaletteCommand {
        label: "App: Firefox".to_owned(),
        shortcut: "app".to_owned(),
        command: HostKeyCommand::LaunchApp(vec!["firefox".to_owned()]),
    }]);

    p.open();
    type_str(&mut p, "/tmp/demo-repo");
    let m = p.model();
    assert_eq!(active_scope_id(&m), "repos");
    assert_eq!(
        model_items(&m)[0],
        ("Open 3D Repo: /tmp/demo-repo".to_owned(), "repo".to_owned())
    );
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::SpawnRepoAt(PathBuf::from("/tmp/demo-repo")))
    );

    // `/word` searches Repos.
    p.open();
    type_str(&mut p, "/guide");
    assert_eq!(model_items(&p.model())[0].0, "Open User Guide");

    // Single-segment `/tmp` falls back to opening `/tmp` as a 3D repo.
    p.open();
    type_str(&mut p, "/tmp");
    assert_eq!(active_scope_id(&p.model()), "repos");
    assert_eq!(
        model_items(&p.model())[0],
        ("Open 3D Repo: /tmp".to_owned(), "repo".to_owned())
    );
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::SpawnRepoAt(PathBuf::from("/tmp")))
    );

    // Tab or clicking a chip while a multi-segment path is typed preserves the leading `/`.
    p.open();
    type_str(&mut p, "/tmp/demo-repo");
    assert_eq!(p.handle_key(&tab(false)), PaletteOutcome::Updated);
    assert_eq!(p.query(), "/tmp/demo-repo");

    // `> firefox` is the Run scope, its freeform row first, then what Run matches.
    p.open();
    type_str(&mut p, "> firefox");
    let m = p.model();
    assert_eq!(active_scope_id(&m), "run");
    let items = model_items(&m);
    assert_eq!(items[0], ("Run: firefox".to_owned(), "exec".to_owned()));
    assert_eq!(items[1], ("App: Firefox".to_owned(), "app".to_owned()));

    // Choosing `> Run` by chip/Tab and typing an unprefixed command also offers to run it.
    p.open();
    assert_eq!(p.set_scope(PaletteScope::Run), PaletteOutcome::Updated);
    type_str(&mut p, "htop -d 5");
    assert_eq!(
        model_items(&p.model()),
        vec![("Run: htop -d 5".to_owned(), "exec".to_owned())]
    );
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::LaunchApp(vec![
            "htop".to_owned(),
            "-d".to_owned(),
            "5".to_owned(),
        ]))
    );

    // Query text x-position stays stable in Omnibus mode even when search has 0 matches (hint row).
    let theme = ThemeTokens::default();
    p.open();
    type_str(&mut p, "split");
    let dl_hit = build_palette(&p.model(), (1280.0, 800.0), &theme);
    let x_hit = dl_hit
        .texts
        .iter()
        .find(|t| t.text == "split")
        .expect("query split")
        .pos[0];
    p.clear_query();
    type_str(&mut p, "zzzzqq");
    let dl_miss = build_palette(&p.model(), (1280.0, 800.0), &theme);
    let x_miss = dl_miss
        .texts
        .iter()
        .find(|t| t.text == "zzzzqq")
        .expect("query zzzzqq")
        .pos[0];
    assert!(
        (x_hit - x_miss).abs() < 0.01,
        "Omnibus query text must not jump horizontally on 0-match hint ({x_hit} vs {x_miss})"
    );
}

#[test]
fn the_recent_scope_lists_what_was_run() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.open();
    assert_eq!(p.set_scope(PaletteScope::Recent), PaletteOutcome::Updated);
    let items = model_items(&p.model());
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].0, "Nothing run yet: what you run shows here");
    assert_eq!(p.handle_key(&press("Enter", None)), PaletteOutcome::Ignored);

    p.record_recent("Reset Camera");
    p.record_recent("Open Settings");
    p.open();
    p.set_scope(PaletteScope::Recent);
    let m = p.model();
    assert_eq!(model_headers(&m), ["Recent"]);
    let labels: Vec<String> = model_items(&m).into_iter().map(|(l, _)| l).collect();
    assert_eq!(labels, ["Open Settings", "Reset Camera"]);
    type_str(&mut p, "camera");
    let labels: Vec<String> = model_items(&p.model())
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(labels, ["Reset Camera"]);
}

#[test]
fn the_scope_row_and_scope_order_agree() {
    assert_eq!(PaletteScope::ORDER.len(), 7);
    for (i, scope) in PaletteScope::ORDER.into_iter().enumerate() {
        assert_eq!(PaletteScope::nth(i + 1), Some(scope));
        assert_eq!(PaletteScope::from_id(scope.id()), Some(scope));
        assert_eq!(scope.next().prev(), scope);
        if let Some(prefix) = scope.prefix() {
            let q = format!("{prefix}x");
            assert_eq!(PaletteScope::from_query(&q), Some((scope, "x")));
        }
    }
    assert_eq!(PaletteScope::nth(0), None);
    assert_eq!(PaletteScope::nth(8), None);
    assert_eq!(PaletteScope::Run.next(), PaletteScope::All);
    assert_eq!(PaletteScope::All.prev(), PaletteScope::Run);
    assert_eq!(PaletteScope::from_query("tog"), None);
    assert_eq!(PaletteScope::from_query(""), None);
}

#[test]
fn live_pane_search_blobs_scopes_and_ranking_prefer_open_windows_over_duplicate_launches() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.set_app_commands(vec![PaletteCommand {
        label: "App: machine-fleet".to_owned(),
        shortcut: "app".to_owned(),
        command: HostKeyCommand::LaunchApp(vec!["machine-fleet".to_owned()]),
    }]);
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Terminal: zsh · ~/dev/glyph3d-rs".to_owned(),
                shortcut: "term".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(10))),
            },
            search_blob: Some(
                "zsh term-42 /home/user/dev/glyph3d-rs main terminal shell pane jump".to_owned(),
            ),
            live_kind: LiveTargetKind::OpenFront,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Window: machine-fleet".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(11))),
            },
            search_blob: Some("machine-fleet window app pane jump".to_owned()),
            live_kind: LiveTargetKind::OpenFront,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Chat: reviewer".to_owned(),
                shortcut: "chat".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(12))),
            },
            search_blob: Some("reviewer claude chat agent transcript zstack pane jump".to_owned()),
            live_kind: LiveTargetKind::OpenBack,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Repo: glyph3d-rs".to_owned(),
                shortcut: "repo".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(13))),
            },
            search_blob: Some(
                "glyph3d-rs /home/user/dev/glyph3d-rs repo scene 3d pane jump".to_owned(),
            ),
            live_kind: LiveTargetKind::OpenFront,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Terminal: build-shell (hidden)".to_owned(),
                shortcut: "attach".to_owned(),
                command: HostKeyCommand::AttachHiddenTerminal("default/7".to_owned()),
            },
            search_blob: Some("build-shell 7 default hidden detached attach terminal".to_owned()),
            live_kind: LiveTargetKind::HiddenAttach,
        },
        PaletteDynamicEntry::with_blob(
            PaletteCommand {
                label: "Workspace: ops (2 panes)".to_owned(),
                shortcut: "ws".to_owned(),
                command: HostKeyCommand::Wm(WmAction::SwitchWorkspace(glyph_wm::WorkspaceId(2))),
            },
            Some("ops workspace switch jump 2 panes".to_owned()),
        ),
    ]);

    // 1. Typing "machine-fleet" puts the already-open Window jump #1 ahead of launching App.
    p.open();
    type_str(&mut p, "machine-fleet");
    let labels: Vec<String> = model_items(&p.model())
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(labels[0], "Window: machine-fleet");
    assert_eq!(labels[1], "App: machine-fleet");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(
            glyph_wm::WindowId(11)
        )))
    );

    // 2. Secondary search blob finds an open terminal by its termd id (not present in label).
    p.open();
    type_str(&mut p, "term-42");
    assert_eq!(
        model_items(&p.model()),
        vec![(
            "Terminal: zsh · ~/dev/glyph3d-rs".to_owned(),
            "term".to_owned()
        )]
    );

    // 3. `@` Fleet scope surfaces open Terminal, Chat, and detached hidden terminal attach.
    p.open();
    type_str(&mut p, "@build-shell");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::AttachHiddenTerminal("default/7".to_owned()))
    );

    p.open();
    type_str(&mut p, "@reviewer");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(
            glyph_wm::WindowId(12)
        )))
    );

    // 4. `#` View scope finds workspaces; `/` Repos scope finds open 3D repos.
    p.open();
    type_str(&mut p, "#ops");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::SwitchWorkspace(
            glyph_wm::WorkspaceId(2)
        )))
    );

    p.open();
    type_str(&mut p, "/glyph3d-rs");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(
            glyph_wm::WindowId(13)
        )))
    );
}

#[test]
fn live_bonus_beats_long_window_titles_and_hidden_attaches_without_boosting_blob_only_hits() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.set_launcher_apps(&[
        AppEntry {
            name: "Firefox".to_owned(),
            generic_name: None,
            id: "firefox.desktop".to_owned(),
            exec: vec!["firefox".to_owned()],
            keywords: vec![],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
        AppEntry {
            name: "Neovim".to_owned(),
            generic_name: None,
            id: "nvim.desktop".to_owned(),
            exec: vec!["nvim".to_owned()],
            keywords: vec![],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
        AppEntry {
            name: "Foo".to_owned(),
            generic_name: None,
            id: "foo.desktop".to_owned(),
            exec: vec!["foo".to_owned()],
            keywords: vec!["xyzzy".to_owned()],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
    ]);
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Window: Rust Programming Language — Mozilla Firefox".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(101))),
            },
            search_blob: Some("firefox browser window".to_owned()),
            live_kind: LiveTargetKind::OpenBack,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Terminal: neovim · ~/dev/workspace (hidden)".to_owned(),
                shortcut: "attach".to_owned(),
                command: HostKeyCommand::AttachHiddenTerminal("default/nv1".to_owned()),
            },
            search_blob: Some("neovim nv1 default hidden detached attach terminal".to_owned()),
            live_kind: LiveTargetKind::HiddenAttach,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Window: a much longer unrelated pane title".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(102))),
            },
            search_blob: Some("a much longer unrelated pane title xyzzy".to_owned()),
            live_kind: LiveTargetKind::OpenFront,
        },
    ]);

    // 1. Long open window title still beats short `App: Firefox` launch entry (D3).
    p.open();
    type_str(&mut p, "firefox");
    let labels: Vec<String> = model_items(&p.model())
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(
        labels[0],
        "Window: Rust Programming Language — Mozilla Firefox"
    );
    assert_eq!(labels[1], "App: Firefox");

    // 2. Live hidden terminal attach beats duplicate `App: Neovim` launch entry, while open
    //    panes (even `OpenBack`) still outrank detached hidden terminals (`+200 > +170 > 0`).
    p.open();
    type_str(&mut p, "neovim");
    let labels: Vec<String> = model_items(&p.model())
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(labels[0], "Terminal: neovim · ~/dev/workspace (hidden)");
    assert_eq!(labels[1], "App: Neovim");

    p.set_dynamic_entries(vec![
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Terminal: neovim · ~/dev/workspace (hidden)".to_owned(),
                shortcut: "attach".to_owned(),
                command: HostKeyCommand::AttachHiddenTerminal("default/nv1".to_owned()),
            },
            search_blob: Some("neovim nv1 default hidden".to_owned()),
            live_kind: LiveTargetKind::HiddenAttach,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Terminal: neovim · ~/dev/workspace/longer-open-path".to_owned(),
                shortcut: "term".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(103))),
            },
            search_blob: Some("neovim open tab inactive".to_owned()),
            live_kind: LiveTargetKind::OpenBack,
        },
    ]);
    p.open();
    type_str(&mut p, "neovim");
    let labels: Vec<String> = model_items(&p.model())
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(
        labels[0], "Terminal: neovim · ~/dev/workspace/longer-open-path",
        "even a longer-labeled OpenBack pane must outrank a detached hidden terminal: {labels:?}"
    );
    assert_eq!(labels[1], "Terminal: neovim · ~/dev/workspace (hidden)");
    assert_eq!(labels[2], "App: Neovim");

    // Restore original dynamic list for step 3 below.
    p.set_dynamic_entries(vec![PaletteDynamicEntry {
        command: PaletteCommand {
            label: "Window: a much longer unrelated pane title".to_owned(),
            shortcut: "jump".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(102))),
        },
        search_blob: Some("a much longer unrelated pane title xyzzy".to_owned()),
        live_kind: LiveTargetKind::OpenFront,
    }]);

    // 3. Blob-only match on a live window does NOT receive the live bonus: a tighter/shorter
    //    `App: Foo` blob match stays #1 on BOTH plain (`xyzzy`, score < 1850) and extended fzf
    //    syntax (`'xyzzy`, J6). Mutating the threshold to `>= 0` or skipping the label-hit check
    //    would wrongly boost `Window: a much longer unrelated pane title` above `App: Foo`.
    for query in ["xyzzy", "'xyzzy"] {
        p.open();
        type_str(&mut p, query);
        let labels: Vec<String> = model_items(&p.model())
            .into_iter()
            .map(|(l, _)| l)
            .collect();
        assert_eq!(
            labels[0], "App: Foo",
            "shorter App blob match must stay ahead of non-label live window for {query:?}: {labels:?}"
        );
    }
}

#[test]
fn live_dynamic_refresh_preserves_selected_command_not_row_index() {
    let mut p = CommandPalette::new(StageModKey::Super);
    let w1 = glyph_wm::WindowId(1);
    let w2 = glyph_wm::WindowId(2);
    let w3 = glyph_wm::WindowId(3);
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: aa1".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w1)),
        }),
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: bb2".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w2)),
        }),
    ]);

    p.open();
    type_str(&mut p, "terminal: ");
    p.handle_key(&press("ArrowDown", None));
    assert_eq!(p.selected(), 1);

    // Live refresh inserts a row that sorts above `bb2` AND retitles `bb2`.
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: 000".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w3)),
        }),
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: aa1".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w1)),
        }),
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: bb2 · updated".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w2)),
        }),
    ]);

    assert_eq!(p.selected(), 2, "selection must track WindowId(2) to row 2");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(w2))),
        "Enter after live refresh must execute the row the user selected, not the shifted index"
    );

    // Browse view with `Terminal: bb2 · updated` promoted into Recent (row 0) AND still listed
    // in its category further down: navigating to the category copy and receiving a live refresh
    // must keep selection at the category copy instead of yanking it back up to row 0 (C1).
    p.open();
    let items = model_items(&p.model());
    let recent_idx = items
        .iter()
        .position(|(l, _)| l == "Terminal: bb2 · updated")
        .expect("Recent copy");
    let category_idx = items
        .iter()
        .rposition(|(l, _)| l == "Terminal: bb2 · updated")
        .expect("category copy");
    assert!(
        category_idx > recent_idx,
        "expected both Recent and category rows in browse view: {items:?}"
    );
    for _ in 0..category_idx {
        p.handle_key(&press("ArrowDown", None));
    }
    assert_eq!(p.selected(), category_idx);

    // Refresh with an identical dynamic list (plus a new terminal after bb2).
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: 000".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w3)),
        }),
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: aa1".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w1)),
        }),
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: bb2 · updated".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w2)),
        }),
        PaletteDynamicEntry::plain(PaletteCommand {
            label: "Terminal: zz9".to_owned(),
            shortcut: "term".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(glyph_wm::WindowId(4))),
        }),
    ]);
    assert_eq!(
        p.selected(),
        category_idx,
        "refresh must not yank selection from category copy up to Recent row 0"
    );
}

#[test]
fn front_of_stack_and_active_tab_outrank_back_layers_unless_back_matches_more_directly() {
    let mut p = CommandPalette::new(StageModKey::Super);
    let w_agent = glyph_wm::WindowId(201);
    let w_chat = glyph_wm::WindowId(202);
    let w_tab1 = glyph_wm::WindowId(203);
    let w_tab2 = glyph_wm::WindowId(204);
    let w_tab3 = glyph_wm::WindowId(205);

    // 1. Z-stack where Agent is in front (OpenFront) and shorter-labeled Chat is behind (OpenBack):
    //    both direct word-boundary ("shenanigans") AND Gotoh fuzzy ("shenplan") must pick the
    //    front Agent without flipping the stack, while "chat shenplan" flips straight to Chat.
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Agent: windowing-shenanigans-plan [RUN]".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(w_agent)),
            },
            search_blob: Some("windowing-shenanigans-plan agent terminal pane jump".to_owned()),
            live_kind: LiveTargetKind::OpenFront,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Chat: windowing-shenanigans-plan".to_owned(),
                shortcut: "chat".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(w_chat)),
            },
            search_blob: Some(
                "windowing-shenanigans-plan chat agent transcript zstack stacked back".to_owned(),
            ),
            live_kind: LiveTargetKind::OpenBack,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Agent: worker-agy1 [RUN]".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(w_tab1)),
            },
            search_blob: Some("worker-agy1 tab inactive".to_owned()),
            live_kind: LiveTargetKind::OpenBack,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Agent: worker-agy2 [RUN]".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(w_tab2)),
            },
            search_blob: Some("worker-agy2".to_owned()),
            live_kind: LiveTargetKind::OpenFront,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Agent: worker-agy3 [RUN]".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(w_tab3)),
            },
            search_blob: Some("worker-agy3 tab inactive".to_owned()),
            live_kind: LiveTargetKind::OpenBack,
        },
    ]);

    for query in ["shenanigans", "shenplan"] {
        p.open();
        type_str(&mut p, query);
        let labels: Vec<String> = model_items(&p.model())
            .into_iter()
            .map(|(l, _)| l)
            .collect();
        assert_eq!(
            labels[0], "Agent: windowing-shenanigans-plan [RUN]",
            "front-of-stack Agent must beat shorter back-layer Chat for {query:?}: {labels:?}"
        );
        assert_eq!(labels[1], "Chat: windowing-shenanigans-plan");
    }

    p.open();
    type_str(&mut p, "chat shenplan");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(w_chat))),
        "explicit chat query must jump directly to back-layer Chat"
    );

    // 2. Tabbed column `[worker-agy1 (inactive), worker-agy2 (active), worker-agy3 (inactive)]`:
    //    shared prefix `"worker-agy"` picks active tab `worker-agy2`; fuzzy `"wka1"` jumps to `worker-agy1`.
    p.open();
    type_str(&mut p, "worker-agy");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(w_tab2))),
        "shared prefix must prefer the active tab over inactive siblings"
    );
    p.open();
    type_str(&mut p, "wka1");
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(w_tab1))),
        "specific fuzzy query must switch straight to inactive tab worker-agy1"
    );

    // 3. Flip Z-stack so Chat is now in front (`OpenFront`) and Agent is behind (`OpenBack`):
    //    searching `"shenplan"` or `"shenanigans"` must now keep Chat in front without flipping!
    p.set_dynamic_entries(vec![
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Agent: windowing-shenanigans-plan [RUN]".to_owned(),
                shortcut: "jump".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(w_agent)),
            },
            search_blob: Some("windowing-shenanigans-plan zstack stacked back".to_owned()),
            live_kind: LiveTargetKind::OpenBack,
        },
        PaletteDynamicEntry {
            command: PaletteCommand {
                label: "Chat: windowing-shenanigans-plan".to_owned(),
                shortcut: "chat".to_owned(),
                command: HostKeyCommand::Wm(WmAction::FocusWindow(w_chat)),
            },
            search_blob: Some("windowing-shenanigans-plan chat agent".to_owned()),
            live_kind: LiveTargetKind::OpenFront,
        },
    ]);
    for query in ["shenanigans", "shenplan"] {
        p.open();
        type_str(&mut p, query);
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::Wm(WmAction::FocusWindow(w_chat))),
            "when Chat is already in front, {query:?} must keep Chat in front"
        );
    }
}

#[test]
fn omnibar_opens_urls_and_domains_without_hijacking_filenames_or_unsafe_schemes() {
    let mut p = CommandPalette::new(StageModKey::Super);
    p.set_launcher_apps(&[]);

    // 1. Bare web domain (`github.com`) -> row 0 OpenUrl("https://github.com").
    p.open();
    type_str(&mut p, "github.com");
    let m = p.model();
    assert_eq!(
        model_items(&m).first(),
        Some(&("Open Web: https://github.com".to_owned(), "web".to_owned()))
    );
    assert_eq!(
        p.handle_key(&press("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::OpenUrl("https://github.com".to_owned()))
    );

    // 2. Explicit https/http URLs, subdomains + paths, loopback ports, and docs.rs.
    for (query, expected) in [
        (
            "https://github.com/tikimcfee/glyph3d-rs",
            "https://github.com/tikimcfee/glyph3d-rs",
        ),
        ("HTTP://Example.COM/Path", "http://Example.COM/Path"),
        ("app.slack.com/client", "https://app.slack.com/client"),
        ("localhost:3000", "http://localhost:3000"),
        ("127.0.0.1:8200/docs", "http://127.0.0.1:8200/docs"),
        ("172.16.0.5:8080", "http://172.16.0.5:8080"),
        ("web 172.16.0.5:8080/ui", "http://172.16.0.5:8080/ui"),
        ("docs.rs", "https://docs.rs"),
        ("docs.rs/serde", "https://docs.rs/serde"),
        ("glyph3d.dev", "https://glyph3d.dev"),
        ("GITHUB.COM", "https://GITHUB.COM"),
        (
            "api.glyph3d.dev:8443/v1?x=1",
            "https://api.glyph3d.dev:8443/v1?x=1",
        ),
        ("web app.slack.com", "https://app.slack.com"),
        ("web foo.app", "https://foo.app"),
        ("web localhost:8080", "http://localhost:8080"),
        ("web https://example.com/a", "https://example.com/a"),
    ] {
        p.open();
        type_str(&mut p, query);
        assert_eq!(
            p.handle_key(&press("Enter", None)),
            PaletteOutcome::Execute(HostKeyCommand::OpenUrl(expected.to_owned())),
            "query {query:?} must resolve to OpenUrl({expected:?})"
        );
    }

    // 3. Source/config filenames, version strings, macOS .app names, non-ASCII `://` strings,
    //    malformed hosts, scoped queries, and non-http schemes must NEVER panic or resolve to OpenUrl.
    for non_url in [
        "main.rs",
        "resolve.rs",
        "main.rs/foo",
        "foo.rs?x",
        "config.toml",
        "README.md",
        "package.json",
        "Safari.app",
        "0.36.dev",
        "1.2.3.dev",
        "v2.1.co",
        "localhost",
        "-bad.com",
        "bad-.com",
        "example.com:0",
        "example.com:99999",
        "@github.com",
        "#github.com",
        "/docs.rs",
        "日本語://x",
        "abcdefé://x",
        "web 日本語://x",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "web javascript:alert(1)",
        "web file:///etc/passwd",
        "web ",
    ] {
        p.open();
        type_str(&mut p, non_url);
        let outcome = p.handle_key(&press("Enter", None));
        assert!(
            !matches!(outcome, PaletteOutcome::Execute(HostKeyCommand::OpenUrl(_))),
            "{non_url:?} must never execute OpenUrl, got {outcome:?}"
        );
    }

    // 4. `web <words>` still finds matching catalog apps/panes (never hides `Web Browser`),
    //    and a direct non-live app (`draw.io`) keeps row 0 over bare `draw.io`, while a weak
    //    fuzzy-only match (`Git Hub Console`) does NOT block bare `github.com` from row 0.
    p.set_launcher_apps(&[
        AppEntry {
            id: "web-browser.desktop".to_owned(),
            name: "Web Browser".to_owned(),
            generic_name: None,
            exec: vec!["epiphany".to_owned()],
            keywords: vec![],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
        AppEntry {
            id: "drawio.desktop".to_owned(),
            name: "draw.io".to_owned(),
            generic_name: None,
            exec: vec!["drawio".to_owned()],
            keywords: vec![],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
        AppEntry {
            id: "gh-console.desktop".to_owned(),
            name: "Git Hub . Console Manager".to_owned(),
            generic_name: None,
            exec: vec!["gh-console".to_owned()],
            keywords: vec![],
            terminal: false,
            source_path: None,
            working_dir: None,
        },
    ]);
    for query in ["web", "web ", "web b", "web browser", "Web Browser"] {
        p.open();
        type_str(&mut p, query);
        let items = model_items(&p.model());
        assert_eq!(
            items.first().map(|(l, _)| l.as_str()),
            Some("App: Web Browser"),
            "query {query:?} must keep App: Web Browser reachable"
        );
    }

    // Direct app match `draw.io` stays at row 0 ahead of bare `Open Web: https://draw.io`.
    p.open();
    type_str(&mut p, "draw.io");
    let items = model_items(&p.model());
    assert_eq!(items[0].0, "App: draw.io");
    assert_eq!(items[1].0, "Open Web: https://draw.io");

    // Weak fuzzy-only match (`Git Hub . Console Manager` matches g-i-t-h-u-b-.-c-o-m via
    // LabelFuzzy only) must NOT push bare `github.com` out of row 0.
    p.open();
    type_str(&mut p, "github.com");
    let items = model_items(&p.model());
    assert_eq!(
        items[0].0, "Open Web: https://github.com",
        "fuzzy-only catalog hit must not outrank bare domain github.com"
    );
    assert!(
        items
            .iter()
            .skip(1)
            .any(|(l, _)| l == "App: Git Hub . Console Manager"),
        "expected fuzzy-only catalog hit below Open Web so the non-fuzzy gate is exercised"
    );

    // 5. When an open pane literally matches `github.com`, bare `github.com` keeps the live jump
    //    at row 0 and places `Open Web: https://github.com` right below at row 1, while explicit
    //    `web github.com` and `https://github.com` always place `Open Web` at row 0.
    let w_gh = glyph_wm::WindowId(77);
    p.set_dynamic_entries(vec![PaletteDynamicEntry {
        command: PaletteCommand {
            label: "Pane: github.com".to_owned(),
            shortcut: "jump".to_owned(),
            command: HostKeyCommand::Wm(WmAction::FocusWindow(w_gh)),
        },
        search_blob: Some("github.com web".to_owned()),
        live_kind: LiveTargetKind::OpenFront,
    }]);

    p.open();
    type_str(&mut p, "github.com");
    let items = model_items(&p.model());
    assert_eq!(items[0].0, "Pane: github.com");
    assert_eq!(items[1].0, "Open Web: https://github.com");

    for explicit_q in ["web github.com", "https://github.com"] {
        p.open();
        type_str(&mut p, explicit_q);
        let items = model_items(&p.model());
        assert_eq!(
            items[0].0, "Open Web: https://github.com",
            "explicit {explicit_q:?} must always open a fresh web pane at row 0"
        );
    }
}
