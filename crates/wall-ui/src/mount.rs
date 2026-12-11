//! Mounts all `egui` chrome strips and panels over the live [`Wall`]:
//!
//! - Topbar action strip ([`panels::topbar`], visible whenever not fullscreen)
//! - Hovered terminal title-bar buttons ([`panels::bar_buttons`]: agent / hide / hold-to-close)
//! - Command palette ([`panels::palette`], open state in `WallFrame::palette_open`)
//! - Sidebar ([`panels::sidebar`], open & dock state in `WallFrame::panels.sidebar`)
//! - Settings ([`panels::settings`], open & dock state in `WallFrame::panels.settings_panel`)
//! - `termd` status chip, window & trouble notice ([`panels::status`], open & dock state in `WallFrame::panels.status_window`)
//! - Right-click / menu-key context menu ([`panels::context_menu`], open state in `WallFrame::menu`)
//! - Help reference sheet ([`panels::help`], open & dock state in `WallFrame::panels.help_panel`)
//!
//! [`Wall`] owns the open, placement and size state of all panels; [`Panels`]
//! owns only each widget's transient UI view state (queries, active row,
//! drafts, drag offsets, hold-to-close progress, and cached help sections).
//!
//! A panel's edge can be dragged ([`panels::resize`]). The size reaches the
//! wall on release, as a verb; until then the docked panels and the topbar
//! are laid out with the dragged width (`Panels::live_dock`), so what is
//! stacked inside a panel follows its edge as it moves.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use wall_core::dock::{
    dock_layout, DockLayout, DockPanel, DockSide, DockState, PanelKind, PanelSize, UiCovers,
};
use wall_core::geom::Point;
use wall_core::input::Platform;
use wall_core::keymap::{FieldFocus, HelpGroup};
use wall_core::menu::{
    MenuConfig, MenuDimensions, MenuGroup, MenuState, MenuTerminal, TerminalAgentView,
};
use wall_core::model::WallSnapshot;
use wall_core::palette::{PaletteGroup, PaletteSnapshot, PaletteTerminal};
use wall_core::sidebar::{
    build_sidebar, SidebarGroup, SidebarInput as CoreSidebarInput, SidebarMode, SidebarTerminal,
};
use wall_core::status::{chip_look, TermdStatus};
use wall_core::wall::{help_sections, Wall, WallFrame};

use super::panels::{
    self, bar_buttons, context_menu, fleet, help, palette, selection_bar, settings, status, topbar,
};

const PALETTE_INPUT_ID: &str = "wall_palette_query_input";
const SETTINGS_SEARCH_ID: &str = "wall_settings_search_input";

/// Owns every mounted panel's transient `egui` view state across frames.
#[derive(Debug, Default)]
pub struct Panels {
    pub topbar: topbar::TopbarState,
    pub bar_buttons: bar_buttons::BarButtonsState,
    pub selection_bar: selection_bar::SelectionBarState,
    pub palette: palette::PaletteState,
    pub sidebar: panels::sidebar::SidebarState,
    pub fleet: fleet::FleetPanelState,
    pub settings: settings::SettingsState,
    pub status: status::StatusState,
    pub context_menu: context_menu::ContextMenuState,
    pub help: help::HelpPanelState,
    /// The UI kit's theme (read once from the settings) and its egui state.
    kit_theme: Option<ui_kit::Theme>,
    pub kit: crate::kit::KitState,
    /// The kit's minimap state (bottom-right corner, draws `Wall::desktops_view()`).
    pub minimap: crate::minimap::MinimapState,
    /// Whether the minimap was drawn on the last pass (drives [`Self::follows_camera`]).
    minimap_shown: bool,
    /// How far from each edge the kit's shell covered the canvas on the last pass, in
    /// points; handed to the wall after it ([`Self::sync_after_pass`]).
    kit_covers: UiCovers,
    wall_dragging: bool,
    was_palette_open: bool,
    pending_palette_open: Option<bool>,
    palette_search_had_focus: bool,
    last_sidebar_float: Option<Point>,
    fleet_was_open: bool,
    settings_was_open: bool,
    settings_search_had_focus: bool,
    status_was_active: bool,
    help_was_open: bool,
    help_wants_keys: bool,
    last_size_error: Option<String>,
    last_key_frame: Option<u64>,
    cached_help: Option<(Platform, String, Vec<HelpGroup>)>,
    cached_sidebar: Option<(
        u64,
        u64,
        SidebarMode,
        Vec<String>,
        wall_core::sidebar::SidebarModel,
    )>,
}

impl Panels {
    /// Construct a fresh [`Panels`] mount with all transient view states at default.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inform the mount whether a wall pointer drag (`buttons != 0`) is currently
    /// active so title-bar hover buttons stay hidden mid-gesture (`pointer.busy` in JS).
    pub fn set_wall_dragging(&mut self, dragging: bool) {
        self.wall_dragging = dragging;
    }

    /// Whether anything the mount draws follows the canvas, so that moving the
    /// camera moves it: a title bar's hover buttons or close-hold ring, and the
    /// selection's action bar. The rest (topbar, sidebar, docked and floating
    /// panels, palette, menus) stays put on screen.
    pub fn follows_camera(&self, described: &WallFrame) -> bool {
        self.bar_buttons.hold_target().is_some()
            || described
                .terminals
                .iter()
                .any(|t| t.close_hold_progress.is_some())
            || (!self.wall_dragging && described.title_bars.iter().any(|b| b.hovered))
            || !described.selection_outlines.is_empty()
            || (self.minimap_shown && described.fullscreen_backdrop.is_none())
    }

    /// Whether a title bar's close hold is running (its ring fills over time).
    pub fn holding(&self) -> bool {
        self.bar_buttons.is_holding() || self.bar_buttons.hold_target().is_some()
    }

    /// Whether the command palette is currently open.
    pub fn palette_open(&self) -> bool {
        self.palette.open
    }

    /// Whether any mounted chrome strip, panel, title-bar hold, or `termd` notice
    /// needs an `egui` pass on this frame.
    pub fn any_open(&self, wall: &Wall, described: &WallFrame) -> bool {
        // The topbar and `termd` chip are always visible on the canvas outside
        // fullscreen; the shell, in it too.
        if described.fullscreen_backdrop.is_none() || wall.config().ui_shell {
            return true;
        }
        self.bar_buttons.is_holding()
            || described
                .terminals
                .iter()
                .any(|t| t.close_hold_progress.is_some())
            || (!described.selection_outlines.is_empty() && described.lasso.is_none())
            || (!self.wall_dragging && described.title_bars.iter().any(|b| b.hovered))
            || described.palette_open
            || self.palette.open
            || self.was_palette_open
            || described.menu.is_some()
            || described.panels.sidebar.open
            || described.panels.fleet_panel.open
            || self.fleet_was_open
            || described.panels.settings_panel.open
            || self.settings_was_open
            || described.panels.status_window.open
            || described.status_notice.is_some()
            || self.status_was_active
            || described.panels.help_panel.open
            || self.help_was_open
    }

    /// Whether an open menu or panel text field currently claims keyboard events
    /// (routing keys to `egui` rather than to `Wall::key` / the focused terminal).
    pub fn wants_keyboard(&self, wall: &Wall) -> bool {
        wall.menu().is_some()
            || wall.palette_open()
            || self.palette.open
            || (wall.store().fleet_panel().open && self.fleet.wants_keyboard())
            || (wall.store().settings_panel().open
                && (!self.settings_was_open || self.settings.wants_keyboard()))
            || (wall.store().help_panel().open && (!self.help_was_open || self.help_wants_keys))
    }

    /// Surrender keyboard focus from docked/floating Settings and Help search boxes
    /// when the user clicks on the wall canvas or a global nav chord blurs them.
    pub fn blur_docked_inputs(&mut self) {
        self.fleet.blur();
        self.settings.blur();
        self.help.blur();
        self.help_wants_keys = false;
    }

    /// The dock layout the panels are drawn with: the wall's, with the
    /// width of any docked panel whose edge is being dragged taken from the
    /// drag. The wall's own layout (what a fullscreen terminal fits beside)
    /// moves when the drag ends and the width is stored.
    fn live_dock(&self, described: &WallFrame) -> DockLayout {
        let p = &described.panels;
        let mut widths = p.dock.widths;
        let dragged = [
            (PanelKind::Sidebar, p.sidebar.side, &self.sidebar.resize),
            (PanelKind::Fleet, p.fleet_panel.side, &self.fleet.resize),
            (PanelKind::Status, p.status_window.side, &self.status.resize),
            (
                PanelKind::Settings,
                p.settings_panel.side,
                &self.settings.resize,
            ),
            (PanelKind::Help, p.help_panel.side, &self.help.resize),
        ];
        let mut any = false;
        for (kind, side, resize) in dragged {
            if side == DockSide::Float {
                continue;
            }
            if let Some(width) = resize.live_width() {
                widths.set(kind, f64::from(width));
                any = true;
            }
        }
        if !any {
            return p.dock;
        }
        dock_layout(&DockState {
            sidebar: DockPanel::new(p.sidebar.open, p.sidebar.side),
            fleet_panel: Some(DockPanel::new(p.fleet_panel.open, p.fleet_panel.side)),
            status_window: DockPanel::new(p.status_window.open, p.status_window.side),
            settings_panel: Some(DockPanel::new(p.settings_panel.open, p.settings_panel.side)),
            help_panel: Some(DockPanel::new(p.help_panel.open, p.help_panel.side)),
            widths,
        })
    }

    /// Draw the topbar, hovered title-bar buttons, and every open panel into
    /// `ctx`, returning every emitted `wall.*` / `terminal.*` verb line (including
    /// `wall.palette`) to run through `wall.run` after the pass.
    pub fn show(&mut self, ctx: &egui::Context, wall: &Wall, described: &WallFrame) -> Vec<String> {
        let mut out = Vec::new();
        let platform = wall.platform();
        let viewport = panels::safe_viewport_rect(ctx);
        let fullscreen = described.fullscreen_backdrop.is_some();
        let dock = self.live_dock(described);

        // Synchronize `PaletteState::open` with `Wall`'s `palette_open`.
        let just_opened_palette = described.palette_open && !self.was_palette_open;
        if just_opened_palette {
            self.palette.open_find();
        } else if !described.palette_open && self.was_palette_open {
            self.palette.close();
        }
        self.was_palette_open = described.palette_open;

        // Inspect raw key events once per `egui` frame:
        // 1. `egui`'s `Focus::begin_pass` consumes `Key::Escape` from `i.events`
        //    when surrendering focus from a `TextEdit`, before `palette::show` or
        //    `settings::show` runs; restore `Key::Escape` when their search box
        //    just surrendered focus so `Escape` clears query then closes.
        // 2. Toggle `Palette` closed on `⌘K` (`Super+K` elsewhere) while open.
        let frame_nr = ctx.cumulative_frame_nr();
        if self.last_key_frame != Some(frame_nr) {
            self.last_key_frame = Some(frame_nr);
            let palette_surrendered = self.palette_search_had_focus
                && !ctx.memory(|m| m.has_focus(egui::Id::new(PALETTE_INPUT_ID)));
            let settings_surrendered = self.settings_search_had_focus
                && !ctx.memory(|m| m.has_focus(egui::Id::new(SETTINGS_SEARCH_ID)));
            let mut close_palette_chord = false;

            ctx.input_mut(|i| {
                let mut raw_plain_escape = false;
                for ev in &i.raw.events {
                    if let egui::Event::Key {
                        key,
                        physical_key,
                        pressed: true,
                        modifiers,
                        ..
                    } = ev
                    {
                        if *key == egui::Key::Escape
                            && !modifiers.ctrl
                            && !modifiers.alt
                            && !modifiers.mac_cmd
                            && !modifiers.command
                        {
                            raw_plain_escape = true;
                        }
                        let is_k = *key == egui::Key::K || *physical_key == Some(egui::Key::K);
                        if self.palette.open
                            && !just_opened_palette
                            && is_k
                            && is_palette_chord(*modifiers)
                        {
                            close_palette_chord = true;
                        }
                    }
                }

                if close_palette_chord {
                    i.events.retain(|ev| {
                        !matches!(
                            ev,
                            egui::Event::Key {
                                key: egui::Key::K,
                                pressed: true,
                                ..
                            } | egui::Event::Text(_)
                        )
                    });
                } else if raw_plain_escape
                    && ((self.palette.open && palette_surrendered)
                        || (described.panels.settings_panel.open && settings_surrendered))
                    && !i.events.iter().any(|ev| {
                        matches!(
                            ev,
                            egui::Event::Key {
                                key: egui::Key::Escape,
                                pressed: true,
                                ..
                            }
                        )
                    })
                {
                    i.events.push(egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: Some(egui::Key::Escape),
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
            });

            if close_palette_chord {
                self.palette.close();
                self.was_palette_open = false;
                self.pending_palette_open = Some(false);
            }
        }

        // While a top-level modal (`context_menu` or `palette`) is open, withhold
        // keyboard/text events from background panels so they cannot eat keys
        // meant for the modal.
        let top_modal_open = described.menu.is_some() || self.palette.open;
        let saved_modal_events = if top_modal_open {
            ctx.input_mut(|i| {
                let mut kept = Vec::with_capacity(i.events.len());
                let mut held = Vec::new();
                for ev in i.events.drain(..) {
                    if matches!(ev, egui::Event::Key { .. } | egui::Event::Text(_)) {
                        held.push(ev);
                    } else {
                        kept.push(ev);
                    }
                }
                i.events = kept;
                held
            })
        } else {
            Vec::new()
        };

        // 0a. Hovered terminal title-bar buttons (`panels::bar_buttons`), plus
        //     keyboard close-hold progress ring (`⌘X` / `Super+X`).
        let key_hold = described.terminals.iter().find_map(|t| {
            t.close_hold_progress
                .map(|p| (t.id.as_str(), p as f32, t.body_rect))
        });
        let bar_target_id: Option<String> = self
            .bar_buttons
            .hold_target()
            .map(str::to_owned)
            .or_else(|| key_hold.map(|(id, _, _)| id.to_owned()))
            .or_else(|| {
                (!self.wall_dragging)
                    .then(|| {
                        described
                            .title_bars
                            .iter()
                            .find(|b| b.hovered)
                            .map(|b| b.terminal_id.clone())
                    })
                    .flatten()
            });
        let bar_screen_rect = bar_target_id.as_deref().and_then(|tid| {
            let bar = described.title_bars.iter().find(|b| b.terminal_id == tid)?;
            let sbox = described.camera.to_screen_box(
                bar.rect,
                described.viewport.w,
                described.viewport.h,
            );
            Some(egui::Rect::from_min_max(
                egui::pos2(sbox.left as f32, sbox.top as f32),
                egui::pos2(sbox.right as f32, sbox.bottom as f32),
            ))
        });
        let (external_hold_progress, fallback_body_rect) = match key_hold {
            Some((hid, progress, body)) if bar_target_id.as_deref() == Some(hid) => {
                let sbox = described.camera.to_screen_box(
                    body,
                    described.viewport.w,
                    described.viewport.h,
                );
                (
                    Some(progress),
                    Some(egui::Rect::from_min_max(
                        egui::pos2(sbox.left as f32, sbox.top as f32),
                        egui::pos2(sbox.right as f32, sbox.bottom as f32),
                    )),
                )
            }
            _ => (None, None),
        };
        let is_agent_open = bar_target_id
            .as_deref()
            .is_some_and(|tid| wall.store().agent_view(tid).is_some_and(|av| av.open));
        let now_secs = ctx.input(|i| i.time);
        let bar_out = bar_buttons::show(
            ctx,
            &mut self.bar_buttons,
            &bar_buttons::BarButtonsInput {
                terminal_id: bar_target_id.as_deref(),
                bar_rect: bar_screen_rect,
                is_agent_open,
                close_hold_ms: wall.config().close_hold_ms,
                min_bar_px: wall.config().bar_buttons_min_px as f32,
                now_secs,
                external_hold_progress,
                fallback_body_rect,
            },
            &mut out,
        );
        if let Some(delay) = bar_out.repaint_after {
            ctx.request_repaint_after(delay);
        }

        // 0a2. Floating selection action bar (`group (N)` + `×`, matching `SelectionOverlay.js`).
        let selection_bounds = if described.selection_outlines.is_empty() || fullscreen {
            None
        } else {
            let mut acc: Option<egui::Rect> = None;
            for sel in &described.selection_outlines {
                let sbox = described.camera.to_screen_box(
                    sel.rect,
                    described.viewport.w,
                    described.viewport.h,
                );
                let r = egui::Rect::from_min_max(
                    egui::pos2(sbox.left as f32, sbox.top as f32),
                    egui::pos2(sbox.right as f32, sbox.bottom as f32),
                );
                acc = Some(match acc {
                    Some(prev) => prev.union(r),
                    None => r,
                });
            }
            acc
        };
        selection_bar::show(
            ctx,
            &mut self.selection_bar,
            &selection_bar::SelectionBarInput {
                count: described.selection_outlines.len(),
                selection_bounds,
                lassoing: described.lasso.is_some(),
                platform,
            },
            &mut out,
        );

        // 0b. Topbar strip (`panels::topbar`), reserving space on the right for `TermdChip`.
        let ns = wall.termd().namespace();
        let wall_name = if ns.is_empty() { "wall" } else { ns };
        let mode_button = wall.run_mode().button();
        let restart_button = wall.run_mode().restart_button();
        let termd_chip_width = if fullscreen {
            0.0
        } else {
            measure_termd_chip_width(ctx, wall.termd())
        };
        let (open_decisions, decisions_stale) = match wall.fleet_work() {
            Some(work) if work.known => (Some(work.open_decisions().len()), work.stale),
            _ => (None, false),
        };
        // The shell (`uiShell`) takes the top bar's place, and the sidebar's.
        // It stays in fullscreen and maximize (2026-12-11), which keep clear
        // of its rail, side panel, and status bar (`Wall::set_ui_covers`).
        let shell_on = wall.config().ui_shell;
        let shell = if shell_on { wall.shell() } else { None };
        let topbar_out = if shell_on {
            topbar::TopbarOutput::default()
        } else {
            topbar::show(
                ctx,
                &mut self.topbar,
                &topbar::TopbarInput {
                    wall_name,
                    platform,
                    fullscreen,
                    inset: dock.inset,
                    termd_chip_width,
                    notice_width: 0.0,
                    palette_open: described.palette_open || self.palette.open,
                    sidebar_open: described.panels.sidebar.open,
                    fleet_open: described.panels.fleet_panel.open,
                    open_decisions,
                    decisions_stale,
                    status_open: described.panels.status_window.open,
                    settings_open: described.panels.settings_panel.open,
                    help_open: described.panels.help_panel.open,
                    palette_verb: topbar::DEFAULT_PALETTE_VERB,
                    mode_button: mode_button.as_ref(),
                    restart_button: restart_button.as_ref(),
                },
                &mut out,
            )
        };
        let chip_pos = topbar_out
            .termd_chip_rect
            .map(|r| egui::pos2(r.min.x, r.min.y + ((r.height() - 22.0) * 0.5).max(0.0)));

        let now_ms = epoch_now_ms();
        let status_window_or_notice =
            described.panels.status_window.open || described.status_notice.is_some();

        let sidebar_cache_hit = described.panels.sidebar.open
            && self
                .cached_sidebar
                .as_ref()
                .is_some_and(|(mg, bg, mode, col, _)| {
                    *mg == wall.model().generation()
                        && *bg == wall.bus_gen()
                        && *mode == described.panels.sidebar.mode
                        && *col == described.panels.sidebar.collapsed
                });
        let needs_snapshot = self.palette.open
            || described.menu.is_some()
            || (described.panels.sidebar.open && !sidebar_cache_hit)
            || described.panels.status_window.open;
        let snapshot = needs_snapshot.then(|| wall.snapshot());

        // 1. Sidebar (`wall.sidebar`); the shell's Agents and Terminals views replace it.
        self.sidebar.open = described.panels.sidebar.open && !shell_on;
        if self.sidebar.open {
            let sb = &described.panels.sidebar;
            self.sidebar.side = sb.side;
            self.sidebar.size = sb.size;
            if self.last_sidebar_float != Some(sb.float) {
                self.sidebar.float_pos = egui::pos2(sb.float.x as f32, sb.float.y as f32);
                self.last_sidebar_float = Some(sb.float);
            }
            if !sidebar_cache_hit {
                if let Some(snap) = &snapshot {
                    let core_input = build_core_sidebar_input(wall, snap, &sb.collapsed, sb.mode);
                    let model = build_sidebar(&core_input);
                    self.cached_sidebar = Some((
                        wall.model().generation(),
                        wall.bus_gen(),
                        sb.mode,
                        sb.collapsed.clone(),
                        model,
                    ));
                }
            }
            if let Some((_, _, _, _, model)) = &self.cached_sidebar {
                let input = panels::sidebar::SidebarInput {
                    model: model.clone(),
                    dock_rect: panels::sidebar::sidebar_dock_rect(viewport, sb.side, &dock),
                    platform,
                    close_hold_ms: wall.config().close_hold_ms.max(0.0).round() as u64,
                };
                panels::sidebar::show(ctx, &mut self.sidebar, &input, &mut out);
            }
        } else {
            self.last_sidebar_float = None;
        }

        // Spread simultaneous unplaced (`float: None`) right-anchored floating panels
        // (`status`, `settings`, `help`) side-by-side (or cascaded on narrow viewports)
        // so opening two at once never stacks one panel directly under another, while
        // keeping the exact JS `{ right: 12, top: 46 }` spot when opened alone.
        let (default_status_float, default_settings_float, default_help_float) =
            compute_default_float_spots(viewport, described, &dock, &self.status);

        // 1b. Fleet panel (`wall.fleet`, `wall.fleet.open <tab> [id]`).
        let fleet_open = described.panels.fleet_panel.open;
        if fleet_open || self.fleet_was_open {
            let fp = &described.panels.fleet_panel;
            let default_work = wall_core::fleet::FleetWork::default();
            let work = wall.fleet_work().unwrap_or(&default_work);
            let input = fleet::FleetPanelInput {
                placement: fp,
                work,
                data: wall.fleet_data(),
                work_gen: wall.work_gen(),
                data_gen: wall.fleet_data_gen(),
                now_ms: wall.now_ms(),
                selected: wall.fleet_panel().selected.as_deref(),
                dock_rect: dock_rect(viewport, fp.side, dock.fleet, dock.widths.fleet),
                platform,
            };
            fleet::show(ctx, &mut self.fleet, &input, &mut out);
        }
        self.fleet_was_open = fleet_open;

        // 2. `termd` status chip, window & trouble notice (`wall.status`).
        if chip_pos.is_some() || status_window_or_notice || self.status_was_active {
            let wall_names: BTreeMap<String, String> = if described.panels.status_window.open {
                snapshot
                    .as_ref()
                    .map(|snap| {
                        snap.terminals
                            .iter()
                            .map(|t| (t.id.clone(), t.name.clone()))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                BTreeMap::new()
            };
            let mut st = described.panels.status_window.clone();
            if st.float.is_none() {
                st.float = default_status_float;
            }
            let input = status::StatusInput {
                placement: st.clone(),
                status: wall.termd().clone(),
                rows: None,
                wall_names,
                now_ms,
                errors_shown: wall.config().errors_shown as usize,
                dock_rect: dock_rect(viewport, st.side, dock.status, dock.widths.status),
                chip_pos,
                chrome_inset: (dock.inset.left as f32, dock.inset.right as f32),
                // `egui-ui` owns the interactive dismissible outage banner (`×` -> `wall.status.dismiss`);
                // `app.rs` passes `draw_status_notice = false` to `describe.rs` so only one banner paints.
                show_notice: true,
                platform,
            };
            status::show(ctx, &mut self.status, &input, &mut out);
        }
        self.status_was_active = status_window_or_notice;

        // 3. Settings panel (`wall.settings`).
        let settings_open = described.panels.settings_panel.open;
        if settings_open || self.settings_was_open {
            let mut sp = described.panels.settings_panel.clone();
            if sp.float.is_none() {
                sp.float = default_settings_float;
            }
            let input = settings::SettingsInput {
                placement: sp.clone(),
                config: wall.config().clone(),
                dialled: wall.store().config().keys().cloned().collect(),
                dock_rect: dock_rect(viewport, sp.side, dock.settings, dock.widths.settings),
                platform,
                refused: BTreeMap::new(),
            };
            settings::show(ctx, &mut self.settings, &input, &mut out);
        }
        self.settings_was_open = settings_open;

        // 4. Help panel (`wall.help`).
        let help_open = described.panels.help_panel.open;
        if help_open || self.help_was_open {
            let hp = &described.panels.help_panel;
            let sections = if help_open {
                self.help_sections_for(platform, wall)
            } else {
                Vec::new()
            };
            let input = help::HelpPanelInput {
                open: help_open,
                side: hp.side,
                float_pos: hp.float.or(default_help_float),
                dock_rect: help::HelpPanelInput::dock_rect_for(hp.side, &dock, viewport),
                platform,
                sections,
                size: hp.size,
            };
            self.help_wants_keys = help::show(ctx, &mut self.help, &input, &mut out);
        } else {
            self.help_wants_keys = false;
        }
        self.help_was_open = help_open;

        // Restore keyboard/text events for the topmost active modal (`palette` or `context_menu`).
        if !saved_modal_events.is_empty() {
            ctx.input_mut(|i| i.events.extend(saved_modal_events));
        }

        // 5. Command palette (`WallFrame::palette_open`).
        if self.palette.open {
            // If `context_menu` is also open above `palette`, hold keys for `context_menu`.
            let menu_above_palette = described.menu.is_some();
            let held_for_menu = if menu_above_palette {
                ctx.input_mut(|i| {
                    let mut kept = Vec::with_capacity(i.events.len());
                    let mut held = Vec::new();
                    for ev in i.events.drain(..) {
                        if matches!(ev, egui::Event::Key { .. } | egui::Event::Text(_)) {
                            held.push(ev);
                        } else {
                            kept.push(ev);
                        }
                    }
                    i.events = kept;
                    held
                })
            } else {
                Vec::new()
            };

            if let Some(snap) = &snapshot {
                let input = palette::PaletteInput {
                    snapshot: build_palette_snapshot(wall, snap, described, platform),
                    size: described.panels.palette,
                };
                palette::show(ctx, &mut self.palette, &input, &mut out);
            }
            if !self.palette.open {
                self.was_palette_open = false;
                self.pending_palette_open = Some(false);
            }

            if !held_for_menu.is_empty() {
                ctx.input_mut(|i| i.events.extend(held_for_menu));
            }
        }

        // 6. Right-click / menu-key context menu (`WallFrame::menu`, topmost).
        if let (Some(open_menu), Some(snap)) = (&described.menu, &snapshot) {
            let mut menu_state = build_menu_state(wall, snap, described);
            // The menu of an agent's row, and of a terminal (which manages the
            // agent it shows), reads what the sidebar's list says of the
            // agents, so the two agree on what can be attached or managed.
            if matches!(
                open_menu.target,
                wall_core::menu::MenuTarget::Agent { .. }
                    | wall_core::menu::MenuTarget::Terminal { .. }
            ) {
                let sb = &described.panels.sidebar;
                let listed = build_sidebar(&build_core_sidebar_input(
                    wall,
                    snap,
                    &sb.collapsed,
                    sb.mode,
                ));
                menu_state.agents = wall_core::sidebar::menu_agents(&listed);
            }
            let mut open_ctx = context_menu::OpenContextMenu::from_wall(
                open_menu.target.clone(),
                open_menu.at,
                &menu_state,
                &menu_state.config,
                platform,
            );
            open_ctx.size_error.clone_from(&self.last_size_error);
            let input = context_menu::ContextMenuInput {
                open: Some(open_ctx),
                viewport: Some(MenuDimensions::new(
                    described.viewport.w,
                    described.viewport.h,
                )),
                close_hold_ms: wall.config().close_hold_ms,
                menu_hint: false,
                platform,
            };
            let _ = context_menu::show(ctx, &mut self.context_menu, &input, &mut out);
        } else {
            self.last_size_error = None;
            let _ = context_menu::show(
                ctx,
                &mut self.context_menu,
                &context_menu::ContextMenuInput::default(),
                &mut out,
            );
        }

        self.palette_search_had_focus =
            self.palette.open && ctx.memory(|m| m.has_focus(egui::Id::new(PALETTE_INPUT_ID)));
        self.settings_search_had_focus =
            settings_open && ctx.memory(|m| m.has_focus(egui::Id::new(SETTINGS_SEARCH_ID)));

        self.kit_covers = UiCovers::default();
        self.minimap_shown = false;
        if let Some(shell) = &shell {
            let theme = self
                .kit_theme
                .get_or_insert_with(crate::kit::configured_theme);
            self.kit_covers = crate::kit::show(ctx, theme, shell, &mut self.kit, &mut out);
            // The minimap shows the desktops: not over fullscreen or maximize.
            if wall.config().minimap && !fullscreen {
                let covered = UiCovers {
                    left: self.kit_covers.left.max(dock.edges.left),
                    right: self.kit_covers.right.max(dock.edges.right),
                    top: self.kit_covers.top,
                    bottom: self.kit_covers.bottom,
                };
                let desktops = wall.desktops_view_with_covers(covered);
                self.minimap_shown = crate::minimap::show(
                    ctx,
                    theme,
                    &crate::minimap::MinimapInput {
                        desktops: &desktops,
                        covered,
                        in_overview: wall.in_overview(),
                    },
                    &mut self.minimap,
                    &mut out,
                );
            } else {
                self.minimap.clear();
            }
        } else {
            self.minimap.clear();
        }

        // The UI kit's gallery (`wall.kit`): every primitive over the canvas, to look at.
        if let Some(page) = wall.kit_gallery() {
            let theme = self
                .kit_theme
                .get_or_insert_with(crate::kit::configured_theme);
            crate::kit::show(ctx, theme, &ui_kit::gallery(page), &mut self.kit, &mut out);
        }

        out
    }

    /// Synchronize [`Wall`] state after the `egui` pass (`palette_open` from
    /// widget self-close plus `field_focus`). Returns `true` if [`Wall`]
    /// mutated and effects should be applied.
    pub fn sync_after_pass(&mut self, wall: &mut Wall, egui_wants_keyboard: bool) -> bool {
        // When the shell is off (`uiShell = false`), clear stale kit covers even if
        // the host skipped `panels.show` because `any_open` returned `false`.
        if !wall.config().ui_shell {
            self.kit_covers = UiCovers::default();
            self.minimap_shown = false;
            self.minimap.clear();
        }
        // A cover that moved under fullscreen wants frames to settle in.
        let mut mutated = wall.set_ui_covers(self.kit_covers);
        if let Some(next) = self.pending_palette_open.take() {
            if wall.palette_open() != next {
                wall.set_palette_open(next);
                mutated = true;
            }
        }
        let field_focus = if wall.menu().is_some() || wall.palette_open() || self.palette.open {
            FieldFocus::Input
        } else if egui_wants_keyboard || self.wants_keyboard(wall) {
            FieldFocus::PanelControl
        } else {
            FieldFocus::None
        };
        wall.set_field_focus(field_focus);
        mutated
    }

    /// Feed router replies back to panel state (e.g. knob validation refusals in
    /// `settings` and `terminal.resize` refusals in `context_menu`).
    pub fn record_verb_reply(&mut self, verb_line: &str, reply_text: &str) {
        let mut parts = verb_line.split_whitespace();
        match parts.next() {
            Some("wall.config") => {
                if let Some(key) = parts.next() {
                    self.settings.record_reply(key, reply_text);
                }
            }
            Some("terminal.resize") => {
                if let Some(err) = reply_text.strip_prefix("ERR:") {
                    self.last_size_error = Some(err.trim().to_owned());
                } else {
                    self.last_size_error = None;
                }
            }
            _ => {}
        }
    }

    /// Close the topmost open panel when plain `Escape` reaches the window
    /// without an active `egui` text field or menu claiming keys.
    pub fn close_open_on_escape(&mut self, wall: &mut Wall) -> bool {
        if wall.menu().is_some() {
            let _ = wall.run("wall.menu close");
            return true;
        }
        if wall.palette_open() || self.palette.open {
            self.palette.close();
            self.was_palette_open = false;
            self.pending_palette_open = None;
            wall.set_palette_open(false);
            return true;
        }
        if wall.store().help_panel().open {
            if !self.help.query.is_empty() {
                self.help.query.clear();
                return true;
            }
            let _ = wall.run("wall.help close");
            return true;
        }
        if wall.store().settings_panel().open {
            if !self.settings.query.is_empty() {
                self.settings.query.clear();
                self.settings.active = 0;
                return true;
            }
            let _ = wall.run("wall.settings close");
            return true;
        }
        if wall.store().fleet_panel().open {
            if self.fleet.pending_confirm.is_some() {
                self.fleet.pending_confirm = None;
                return true;
            }
            if !self.fleet.filter.is_empty() {
                self.fleet.filter.clear();
                return true;
            }
            let _ = wall.run("wall.fleet.close");
            return true;
        }
        if wall.store().status_window().open {
            let _ = wall.run("wall.status close");
            return true;
        }
        if wall.store().sidebar().open {
            let _ = wall.run("wall.sidebar close");
            return true;
        }
        false
    }

    /// Format screen-space panel & chrome geometry lines appended to `app.where`.
    pub fn format_where(&self, wall: &Wall, described: &WallFrame) -> String {
        let mut lines = Vec::new();
        if let Some(bar_rect) = self.topbar.last_bar_rect {
            let btn = |k: &str| fmt_opt_rect(self.topbar.button_rects.get(k).copied());
            lines.push(format!(
                "topbar rect={} spawn={} fit={} find={} sidebar={} fleet={} status={} settings={} help={} chip={} mode={} mode_label={} restart={}",
                fmt_rect(bar_rect),
                btn("spawn"),
                btn("fit"),
                btn("find"),
                btn("sidebar"),
                btn("fleet"),
                btn("status"),
                btn("settings"),
                btn("help"),
                fmt_opt_rect(self.topbar.last_chip_rect),
                btn("mode"),
                // `edit_live`, `live_·_finish`, `switching…`: one token, or `none`.
                wall.run_mode().button().map_or_else(|| "none".to_string(), |b| b.label.replace(' ', "_")),
                btn("restart"),
            ));
        }

        let bar_target_id: Option<&str> = self.bar_buttons.hold_target().or_else(|| {
            (!self.wall_dragging)
                .then(|| {
                    described
                        .title_bars
                        .iter()
                        .find(|b| b.hovered)
                        .map(|b| b.terminal_id.as_str())
                })
                .flatten()
        });
        if let Some(tid) = bar_target_id {
            if let Some(bar) = described.title_bars.iter().find(|b| b.terminal_id == tid) {
                let sbox = described.camera.to_screen_box(
                    bar.rect,
                    described.viewport.w,
                    described.viewport.h,
                );
                let bar_egui = egui::Rect::from_min_max(
                    egui::pos2(sbox.left as f32, sbox.top as f32),
                    egui::pos2(sbox.right as f32, sbox.bottom as f32),
                );
                if let Some((cluster, [agent, hide, close], _)) = bar_buttons::button_cluster_rects(
                    bar_egui,
                    wall.config().bar_buttons_min_px as f32,
                ) {
                    lines.push(format!(
                        "bar_buttons terminal={tid} rect={} agent={} hide={} close={} holding={}",
                        fmt_rect(cluster),
                        fmt_rect(agent),
                        fmt_rect(hide),
                        fmt_rect(close),
                        self.bar_buttons.is_holding(),
                    ));
                }
            }
        }

        let pal_open = described.palette_open || self.palette.open;
        // `size` is what is stored for the panel (`dock=<w>`, `float=<w>x<h>`,
        // a `-` for a side at its default) and `grips` its resize strips as
        // drawn, by edge. They end every panel's line but the sidebar's,
        // whose list (`rows`) stays last.
        lines.push(format!(
            "palette open={} query={:?} active={} items={} rect={} size={} grips={}",
            pal_open,
            self.palette.palette.query,
            self.palette.palette.selected,
            self.palette.item_count,
            fmt_opt_rect(self.palette.last_rect),
            fmt_size(&described.panels.palette),
            self.palette.resize.report(),
        ));

        if self.selection_bar.count > 0 {
            lines.push(format!(
                "panel selection_bar count={} rect={} group={} clear={}",
                self.selection_bar.count,
                fmt_opt_rect(self.selection_bar.last_rect),
                fmt_opt_rect(self.selection_bar.group_rect),
                fmt_opt_rect(self.selection_bar.clear_rect),
            ));
        }

        let sb = &described.panels.sidebar;
        let sb_collapsed = if sb.collapsed.is_empty() {
            "none".to_string()
        } else {
            sb.collapsed.join(",")
        };
        let mut sb_folds: Vec<String> = self
            .sidebar
            .group_fold_rects
            .iter()
            .map(|(k, r)| format!("{k}:{}", fmt_rect(*r)))
            .collect();
        sb_folds.sort();
        let mut sb_terms: Vec<String> = self
            .sidebar
            .term_row_rects
            .iter()
            .map(|(k, r)| format!("{k}:{}", fmt_rect(*r)))
            .collect();
        sb_terms.sort();
        let mut sb_agents: Vec<String> = self
            .sidebar
            .agent_row_rects
            .iter()
            .map(|(k, r)| format!("{k}:{}", fmt_rect(*r)))
            .collect();
        sb_agents.sort();
        // `terms` are the terminals' rows and `agents` the rows of agents
        // with no terminal on the wall; `rows` is the whole list as drawn,
        // top to bottom (`panels::sidebar::SidebarState::rows_drawn`).
        lines.push(format!(
            "panel sidebar open={} side={} mode={} collapsed={} rect={} header={} dock_left={} dock_float={} dock_right={} dock_close={} mode_group={} mode_host={} size={} grips={} folds={} terms={} agents={} stale={} rows={}",
            sb.open,
            dock_side_name(sb.side),
            sb.mode.as_str(),
            sb_collapsed,
            fmt_opt_rect(self.sidebar.last_rect),
            fmt_opt_rect(self.sidebar.header_drag_rect),
            fmt_opt_rect(self.sidebar.dock_btn_rects[0]),
            fmt_opt_rect(self.sidebar.dock_btn_rects[1]),
            fmt_opt_rect(self.sidebar.dock_btn_rects[2]),
            fmt_opt_rect(self.sidebar.dock_btn_rects[3]),
            fmt_opt_rect(self.sidebar.mode_btn_rects[0]),
            fmt_opt_rect(self.sidebar.mode_btn_rects[1]),
            fmt_size(&sb.size),
            self.sidebar.resize.report(),
            if sb_folds.is_empty() { "none".to_string() } else { sb_folds.join(";") },
            if sb_terms.is_empty() { "none".to_string() } else { sb_terms.join(";") },
            if sb_agents.is_empty() { "none".to_string() } else { sb_agents.join(";") },
            // `stale=<HH:MM>/<rows dimmed>` while the fleet feed is down and the list
            // says so (`agents: last seen HH:MM`), else `none`.
            match &self.sidebar.stale_drawn {
                Some(text) => format!(
                    "{}/{}",
                    text.rsplit(' ').next().unwrap_or("?"),
                    self.sidebar.stale_rows_dimmed
                ),
                None => "none".to_string(),
            },
            if self.sidebar.rows_drawn.is_empty() {
                "none".to_string()
            } else {
                self.sidebar.rows_drawn.join(";")
            },
        ));

        let fp = &described.panels.fleet_panel;
        lines.push(format!(
            "panel fleet open={} side={} tab={} rect={} header={} size={} grips={}",
            fp.open,
            dock_side_name(fp.side),
            fp.tab.as_str(),
            fmt_opt_rect(self.fleet.last_rect),
            fmt_opt_rect(self.fleet.header_drag_rect),
            fmt_size(&fp.size),
            self.fleet.resize.report(),
        ));

        let st = &described.panels.status_window;
        let st_rows = if self.status.shown_row_ids.is_empty() {
            "none".to_string()
        } else {
            self.status.shown_row_ids.join(",")
        };
        lines.push(format!(
            "panel status open={} side={} rows={} rect={} header={} notice_dismiss={} size={} grips={}",
            st.open,
            dock_side_name(st.side),
            st_rows,
            fmt_opt_rect(self.status.last_rect),
            fmt_opt_rect(self.status.header_drag_rect),
            fmt_opt_rect(self.status.notice_dismiss_rect),
            fmt_size(&st.size),
            self.status.resize.report(),
        ));

        let sp = &described.panels.settings_panel;
        let mut sp_ctrls: Vec<String> = self
            .settings
            .control_rects
            .iter()
            .map(|(k, r)| format!("{k}:{}", fmt_rect(*r)))
            .collect();
        sp_ctrls.sort();
        // As drawn: down the list (or along the rows of chips).
        let mut sp_drawn: Vec<(&String, &egui::Rect)> =
            self.settings.section_rects.iter().collect();
        sp_drawn.sort_by(|a, b| {
            a.1.top()
                .total_cmp(&b.1.top())
                .then(a.1.left().total_cmp(&b.1.left()))
        });
        let sp_sections: Vec<String> = sp_drawn
            .into_iter()
            .map(|(k, r)| format!("{k}:{}", fmt_rect(*r)))
            .collect();
        lines.push(format!(
            "panel settings open={} side={} query={:?} items={} rect={} header={} section={} sections={} controls={} size={} grips={}",
            sp.open,
            dock_side_name(sp.side),
            self.settings.query,
            self.settings.visible_count,
            fmt_opt_rect(self.settings.last_rect),
            fmt_opt_rect(self.settings.header_drag_rect),
            // The section shown (`all`: a search over every section) and the
            // section list's lines as drawn, by id.
            self.settings.shown_section.as_deref().unwrap_or("all"),
            if sp_sections.is_empty() { "none".to_string() } else { sp_sections.join(";") },
            if sp_ctrls.is_empty() { "none".to_string() } else { sp_ctrls.join(";") },
            fmt_size(&sp.size),
            self.settings.resize.report(),
        ));

        let hp = &described.panels.help_panel;
        lines.push(format!(
            "panel help open={} side={} query={:?} rows={} rect={} header={} size={} grips={}",
            hp.open,
            dock_side_name(hp.side),
            self.help.query,
            self.help.shown_row_count,
            fmt_opt_rect(self.help.last_rect()),
            fmt_opt_rect(self.help.header_drag_rect),
            fmt_size(&hp.size),
            self.help.resize.report(),
        ));

        let mut menu_items: Vec<String> = self
            .context_menu
            .item_rects
            .iter()
            .map(|(k, r)| format!("{k}:{}", fmt_rect(*r)))
            .collect();
        menu_items.sort();
        let chips: Vec<String> = self
            .context_menu
            .chip_rects
            .iter()
            .map(|(k, r)| format!("{k}:{}", fmt_rect(*r)))
            .collect();
        lines.push(format!(
            "context_menu open={} rect={} items={} chips={}",
            described.menu.is_some(),
            fmt_opt_rect(self.context_menu.last_rect()),
            if menu_items.is_empty() {
                "none".to_string()
            } else {
                menu_items.join(";")
            },
            if chips.is_empty() {
                "none".to_string()
            } else {
                chips.join(";")
            },
        ));

        if let Some(rect) = self.minimap.last_rect {
            lines.push(format!(
                "minimap rect={} units={} viewport={} close={}",
                fmt_rect(rect),
                self.minimap.unit_rects.len(),
                fmt_opt_rect(self.minimap.viewport_rect),
                fmt_opt_rect(self.minimap.close_rect),
            ));
        }

        lines.join("\n")
    }

    fn help_sections_for(&mut self, platform: Platform, wall: &Wall) -> Vec<HelpGroup> {
        let zoom_keys = wall.config().zoom_keys.clone();
        if let Some((cached_plat, cached_zoom, sections)) = &self.cached_help {
            if *cached_plat == platform && *cached_zoom == zoom_keys {
                return sections.clone();
            }
        }
        let cmds = wall.list_commands();
        let built = help_sections(platform, &zoom_keys, &cmds)
            .or_else(|_| help_sections(platform, "ctrl alt meta", &cmds))
            .unwrap_or_default();
        self.cached_help = Some((platform, zoom_keys, built.clone()));
        built
    }
}

fn epoch_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn dock_side_name(side: DockSide) -> &'static str {
    match side {
        DockSide::Left => "left",
        DockSide::Right => "right",
        DockSide::Float => "float",
    }
}

fn fmt_rect(r: egui::Rect) -> String {
    format!(
        "{:.2},{:.2},{:.2},{:.2}",
        r.min.x, r.min.y, r.max.x, r.max.y
    )
}

fn fmt_opt_rect(r: Option<egui::Rect>) -> String {
    r.map_or_else(|| "none".to_string(), fmt_rect)
}

/// A panel's stored size as `app.where` prints it: `dock=<w>,float=<w>x<h>`,
/// with `-` for whatever is at its default.
fn fmt_size(size: &PanelSize) -> String {
    let px = |v: Option<f64>| v.map_or_else(|| "-".to_string(), |v| format!("{v}"));
    format!(
        "dock={},float={}x{}",
        px(size.dock_width),
        px(size.float_width),
        px(size.float_height)
    )
}

/// Default floating origins for simultaneously open unplaced (`float: None`) right-anchored
/// panels (`status`, `settings`, `help`). When only one is open and no panel is docked on the
/// right edge, returns `None` so it uses its exact JS `{ right: 12, top: 46 }` spot; when two
/// or more are open together (or a right dock insets the edge), places them side-by-side from
/// `viewport.right() - inset.right` (cascading diagonally only on narrow viewports).
fn compute_default_float_spots(
    viewport: egui::Rect,
    described: &WallFrame,
    dock: &DockLayout,
    status_state: &status::StatusState,
) -> (Option<Point>, Option<Point>, Option<Point>) {
    let st_unplaced = described.panels.status_window.open
        && described.panels.status_window.side == DockSide::Float
        && described.panels.status_window.float.is_none();
    let sp_unplaced = described.panels.settings_panel.open
        && described.panels.settings_panel.side == DockSide::Float
        && described.panels.settings_panel.float.is_none();
    let hp_unplaced = described.panels.help_panel.open
        && described.panels.help_panel.side == DockSide::Float
        && described.panels.help_panel.float.is_none();

    let count = usize::from(st_unplaced) + usize::from(sp_unplaced) + usize::from(hp_unplaced);
    let inset_right = (dock.inset.right as f32).max(12.0);
    if count == 0 || (count == 1 && inset_right <= 12.5) {
        return (None, None, None);
    }

    // Each at the width it will be drawn: the one set on it, else its own.
    let max_w = (viewport.width() - 32.0).max(140.0);
    let float_w = |kind: PanelKind, size: &PanelSize, own: f32| -> f32 {
        size.float_width
            .map_or(own, |w| w as f32)
            .max(kind.limits().float_min_width as f32)
            .min(max_w)
    };
    let st_w = float_w(
        PanelKind::Status,
        &described.panels.status_window.size,
        status_state.effective_float_width((viewport.width() - 32.0).max(160.0)),
    );
    let sp_w = float_w(
        PanelKind::Settings,
        &described.panels.settings_panel.size,
        PanelKind::Settings.limits().float_default_width as f32,
    );
    let hp_w = float_w(
        PanelKind::Help,
        &described.panels.help_panel.size,
        PanelKind::Help.limits().float_default_width as f32,
    );

    let mut cursor_right = viewport.right() - inset_right;
    let base_y = viewport.top() + 46.0;
    let mut slot = 0usize;
    let mut next_spot = |w: f32| -> Point {
        let candidate_x = cursor_right - w;
        let (x, y) = if slot == 0 || candidate_x >= viewport.left() + 12.0 {
            let x = candidate_x.max(viewport.left() + 8.0);
            cursor_right = x - 12.0;
            (x, base_y)
        } else {
            let stagger = slot as f32 * 36.0;
            let x = (viewport.right() - inset_right - w - stagger).max(viewport.left() + 8.0);
            (x, base_y + stagger)
        };
        slot += 1;
        Point::new(f64::from(x), f64::from(y))
    };

    let st_spot = st_unplaced.then(|| next_spot(st_w));
    let sp_spot = sp_unplaced.then(|| next_spot(sp_w));
    let hp_spot = hp_unplaced.then(|| next_spot(hp_w));
    (st_spot, sp_spot, hp_spot)
}

fn measure_termd_chip_width(ctx: &egui::Context, status: &TermdStatus) -> f32 {
    let look = chip_look(status);
    let label = format!("{} {}", look.mark, look.text);
    ctx.fonts_mut(|f| {
        f.layout_no_wrap(
            label,
            egui::FontId::proportional(12.0),
            egui::Color32::WHITE,
        )
        .size()
        .x
        .ceil()
            + 12.0
    })
}

/// `⌘`/Super alone ([`crate::ui::winit_mods_to_egui`] gives Super as `⌘` everywhere).
fn is_palette_chord(modifiers: egui::Modifiers) -> bool {
    (modifiers.mac_cmd || modifiers.command) && !modifiers.ctrl && !modifiers.alt
}

fn dock_rect(viewport: egui::Rect, side: DockSide, offset: f64, width: f64) -> Option<egui::Rect> {
    let w = (width as f32).min(viewport.width().max(1.0));
    let off = offset as f32;
    match side {
        DockSide::Left => {
            let left = viewport.left() + off;
            Some(egui::Rect::from_min_max(
                egui::pos2(left, viewport.top()),
                egui::pos2((left + w).min(viewport.right()), viewport.bottom()),
            ))
        }
        DockSide::Right => {
            let right = viewport.right() - off;
            Some(egui::Rect::from_min_max(
                egui::pos2((right - w).max(viewport.left()), viewport.top()),
                egui::pos2(right, viewport.bottom()),
            ))
        }
        DockSide::Float => None,
    }
}

fn build_palette_snapshot(
    wall: &Wall,
    snap: &WallSnapshot,
    described: &WallFrame,
    platform: Platform,
) -> PaletteSnapshot {
    PaletteSnapshot {
        terminals: snap
            .terminals
            .iter()
            .map(|t| PaletteTerminal {
                id: t.id.clone(),
                name: t.name.clone(),
                named: t.named,
                group: t.group.clone(),
                hidden: t.hidden,
                preview: t.preview.clone(),
                attached: t.attached.clone(),
            })
            .collect(),
        groups: snap
            .groups
            .iter()
            .map(|g| PaletteGroup {
                id: g.id.clone(),
                name: g.name.clone(),
                named: g.named,
                layout: g.layout,
                columns: g.columns as usize,
                members: g.members.clone(),
            })
            .collect(),
        focused_id: snap.focused_id.clone(),
        selection: snap.selection.clone(),
        sidebar_open: described.panels.sidebar.open,
        settings_open: described.panels.settings_panel.open,
        snap: snap.config.snap,
        grid_show: snap.config.grid_show,
        platform,
        relay_port: None,
        bus: wall.sidebar_bus_snapshot(),
    }
}

fn build_core_sidebar_input(
    wall: &Wall,
    snap: &WallSnapshot,
    collapsed: &[String],
    mode: SidebarMode,
) -> CoreSidebarInput {
    let store = wall.store();
    CoreSidebarInput {
        terminals: snap
            .terminals
            .iter()
            .map(|t| SidebarTerminal {
                id: t.id.clone(),
                name: t.name.clone(),
                group: t.group.clone(),
                hidden: t.hidden,
                attached: t.attached.clone(),
                agent_view_open: store.agent_view(&t.id).is_some_and(|av| av.open),
            })
            .collect(),
        groups: snap
            .groups
            .iter()
            .map(|g| SidebarGroup {
                id: g.id.clone(),
                name: g.name.clone(),
                layout: g.layout,
                columns: g.columns as usize,
                members: g.members.clone(),
            })
            .collect(),
        focused_id: snap.focused_id.clone(),
        collapsed_groups: collapsed.iter().cloned().collect(),
        bus: wall.sidebar_bus_snapshot(),
        mode,
    }
}

fn build_menu_state(wall: &Wall, snap: &WallSnapshot, described: &WallFrame) -> MenuState {
    let store = wall.store();
    let clip_here = described.menu.as_ref().and_then(|m| match m.target {
        wall_core::menu::MenuTarget::Canvas { .. } => wall.clip_menu_at(m.world),
        _ => None,
    });
    // Each unit's neighbours on its row, for "join … on the left/right".
    let rows = if snap.config.strips {
        wall.strips_view().rows
    } else {
        Vec::new()
    };
    let beside = |id: &str| -> [Option<String>; 2] {
        rows.iter()
            .find_map(|row| {
                let i = row.units.iter().position(|u| u.id == id)?;
                let at = |j: Option<usize>| j.and_then(|j| row.units.get(j)).map(|u| u.id.clone());
                Some([at(i.checked_sub(1)), at(Some(i + 1))])
            })
            .unwrap_or_default()
    };
    MenuState {
        clip_here,
        focused_id: snap.focused_id.clone(),
        selection: snap.selection.clone(),
        fullscreen: snap.fullscreen.clone(),
        sidebar_open: described.panels.sidebar.open,
        status_window_open: described.panels.status_window.open,
        settings_panel_open: described.panels.settings_panel.open,
        config: MenuConfig {
            option_as_alt: snap.config.option_as_alt,
            menu_sizes: snap.config.menu_sizes.clone(),
            snap: snap.config.snap,
            grid_show: snap.config.grid_show,
            strips: snap.config.strips,
        },
        terminals: snap
            .terminals
            .iter()
            .map(|t| MenuTerminal {
                id: t.id.clone(),
                name: t.name.clone(),
                named: t.named,
                cols: t.cols,
                rows: t.rows,
                hidden: t.hidden,
                group: t.group.clone(),
                selected: wall
                    .terminal_selection(&t.id)
                    .is_some_and(|sel| !sel.is_empty()),
                agent_view: store.agent_view(&t.id).map(|av| TerminalAgentView {
                    open: av.open,
                    side: av.side,
                }),
                beside: beside(&t.id),
            })
            .collect(),
        groups: snap
            .groups
            .iter()
            .map(|g| MenuGroup {
                id: g.id.clone(),
                name: g.name.clone(),
                named: g.named,
                layout: g.layout,
                columns: g.columns,
                bars: g.bars.unwrap_or(true),
                members: g.members.clone(),
            })
            .collect(),
        // Filled in when the menu is an agent's row's (`Panels::show`).
        agents: Vec::new(),
        starts_agents: wall.starts_agents(),
        agent_form: wall.agent_form_items(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::configure_wall_context;
    use wall_core::input::Mods;
    use wall_core::menu::Verdict;
    use wall_core::pointer::{Buttons, PointerEvent};
    use wall_core::wall::{NoScreens, TerminalAppeared, WallOptions};

    fn test_wall() -> Wall {
        let mut wall = Wall::in_memory(WallOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("t1", 100, 30).with_title("zsh"));
        let _ = wall.run("wall.focus t1");
        let _ = wall.run("wall.fit");
        let _ = wall.tick(5.0, 5000.0);
        let _ = wall.drain_effects();
        wall
    }

    /// [`test_wall`] on the old layout (top bar and sidebar), for the tests that drive them.
    fn old_layout_wall() -> Wall {
        let mut wall = test_wall();
        let _ = wall.run("wall.config uiShell false");
        let _ = wall.drain_effects();
        wall
    }

    fn run_pass_at(
        ctx: &egui::Context,
        time: f64,
        events: Vec<egui::Event>,
        panels: &mut Panels,
        wall: &mut Wall,
    ) -> (Vec<String>, usize) {
        let described = wall.frame();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut verbs = Vec::new();
        let out = crate::ui::headless_pass(ctx, raw, |ui| {
            verbs = panels.show(ui.ctx(), wall, &described);
        });
        let shapes = out.shapes.len();
        let wants_keys = !out.shapes.is_empty() && ctx.egui_wants_keyboard_input();
        panels.sync_after_pass(wall, wants_keys);
        for v in &verbs {
            let reply = wall.run(v.as_str());
            panels.record_verb_reply(v, &reply.text);
        }
        (verbs, shapes)
    }

    #[test]
    fn only_hover_buttons_and_a_selection_follow_the_camera() {
        let mut wall = test_wall();
        let panels = Panels::new();
        let mut frame = wall.frame();
        // Topbar and the screen-anchored panels: a pan can keep the last egui frame.
        assert!(!panels.follows_camera(&frame));
        // A hovered title bar puts its buttons on the bar: they move with it.
        frame.title_bars[0].hovered = true;
        assert!(panels.follows_camera(&frame));
        frame.title_bars[0].hovered = false;
        frame.terminals[0].close_hold_progress = Some(0.5);
        assert!(panels.follows_camera(&frame));
    }

    #[test]
    fn settled_canvas_with_topbar_and_hovered_terminal_requests_no_idle_repaint() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        let mut panels = Panels::new();

        // Hover t1's body so `t1.hovered == true` and `topbar` + `bar_buttons` are mounted.
        let term = wall.frame().terminals[0].clone();
        let sbox = wall
            .frame()
            .camera
            .to_screen_box(term.body_rect, 1400.0, 900.0);
        let body_pt = Point::new(
            0.5 * (sbox.left + sbox.right),
            0.5 * (sbox.top + sbox.bottom),
        );
        wall.pointer_move(
            &PointerEvent {
                pointer_id: 1,
                x: body_pt.x,
                y: body_pt.y,
                button: None,
                buttons: Buttons::NONE,
                mods: Mods::default(),
                time_ms: 100.0,
            },
            &NoScreens,
        );
        let described = wall.frame();
        assert!(described.terminals[0].hovered);
        assert!(
            !described.animating,
            "resting hover must not report wall animating"
        );

        // Run a few frames to finish initial Area sizing, then verify egui asks for no further repaint.
        let mut last_delay = std::time::Duration::ZERO;
        for step in 0..5 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                time: Some(1.0 + f64::from(step) * 0.1),
                ..Default::default()
            };
            let out = crate::ui::headless_pass(&ctx, raw, |ui| {
                let _ = panels.show(ui.ctx(), &wall, &described);
            });
            last_delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map_or(std::time::Duration::MAX, |v| v.repaint_delay);
        }
        assert!(
            last_delay >= std::time::Duration::from_secs(60 * 60 * 24),
            "settled canvas with hovered terminal and topbar must sleep idle, got repaint_delay={last_delay:?}"
        );
    }

    /// The kit's cover changing under fullscreen is a change `sync_after_pass`
    /// reports, so a wall drawing on demand redraws and the settle runs.
    #[test]
    fn a_kit_cover_change_under_fullscreen_is_reported_as_a_change() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        let mut panels = Panels::new();
        assert!(wall.run("wall.fullscreen on t1").text.starts_with("OK"));
        let pass = |ctx: &egui::Context, time: f64, panels: &mut Panels, wall: &mut Wall| {
            let described = wall.frame();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                time: Some(time),
                ..Default::default()
            };
            let _ = crate::ui::headless_pass(ctx, raw, |ui| {
                let _ = panels.show(ui.ctx(), wall, &described);
            });
            panels.sync_after_pass(wall, false)
        };
        assert!(
            pass(&ctx, 1.0, &mut panels, &mut wall),
            "the rail and status bar now cover the canvas"
        );
        assert!(panels.kit_covers.left > 0.0);
        assert!(panels.kit_covers.bottom > 0.0);
        assert!(
            wall.tick(0.016, 5_000.0),
            "the next frame starts the fullscreen's settle"
        );
        assert!(
            !pass(&ctx, 1.1, &mut panels, &mut wall),
            "no change, no report"
        );
    }

    /// End-to-end mount test: the kit's bottom status bar height flows through
    /// `kit::show` → `Panels::sync_after_pass` → `Wall::set_ui_covers`, so a
    /// settled fullscreen terminal stays clear of the status bar (not cut off at
    /// the bottom) and does not re-refit on idle frames.
    #[test]
    fn kit_status_bar_cover_flows_from_mount_to_fullscreen_refit() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = crate::kit::configured_theme();
        let status_h = f64::from(theme.size.status_bar);
        let mut wall = test_wall();
        wall.set_viewport(1400.0, 900.0, 1.0);
        let mut panels = Panels::new();
        assert!(wall.run("wall.fullscreen on t1").text.starts_with("OK"));

        let run_ui = |ctx: &egui::Context, time: f64, panels: &mut Panels, wall: &mut Wall| {
            let described = wall.frame();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                time: Some(time),
                ..Default::default()
            };
            let _ = crate::ui::headless_pass(ctx, raw, |ui| {
                let _ = panels.show(ui.ctx(), wall, &described);
            });
            panels.sync_after_pass(wall, false)
        };

        assert!(run_ui(&ctx, 1.0, &mut panels, &mut wall));
        assert!((wall.ui_covers().bottom - status_h).abs() < 1e-6);

        // Settle ticks past REFIT_SETTLE_MS and apply ResizeTerminal effects back to the wall.
        let mut now_ms = 5_000.0;
        let mut resize_count = 0usize;
        for _ in 0..40 {
            now_ms += 16.0;
            wall.tick(0.016, now_ms);
            for eff in wall.drain_effects() {
                if let wall_core::model::WallEffect::ResizeTerminal { id, cols, rows, .. } = eff {
                    resize_count += 1;
                    wall.terminal_resized(&id, cols, rows);
                }
            }
        }
        assert!(resize_count >= 1, "fullscreen refitted for status bar");
        let described = wall.frame();
        let fb = described
            .fullscreen_backdrop
            .as_ref()
            .expect("fullscreen backdrop");
        assert!(
            (fb.area.height - (900.0 - status_h)).abs() < 1e-6,
            "fullscreen area height {} != {}",
            fb.area.height,
            900.0 - status_h
        );
        let t1_rect = wall.model().terminal_rect("t1").expect("t1 rect");
        let sbox = wall.camera().to_screen_box(t1_rect);
        assert!(
            sbox.bottom <= 900.0 - status_h,
            "fullscreen terminal bottom {:.1} must stay clear of status bar (<= {:.1})",
            sbox.bottom,
            900.0 - status_h
        );

        // Subsequent unchanged passes do not trigger another refit.
        assert!(!run_ui(&ctx, 2.0, &mut panels, &mut wall));
        now_ms += 500.0;
        wall.tick(0.016, now_ms);
        let extra_resizes = wall
            .drain_effects()
            .into_iter()
            .filter(|e| matches!(e, wall_core::model::WallEffect::ResizeTerminal { .. }))
            .count();
        assert_eq!(extra_resizes, 0, "no per-frame refit once settled");
    }

    /// Review #4: turning `uiShell` off while fullscreen clears `kit_covers` and
    /// `wall.ui_covers()` inside `sync_after_pass` even if the host skips
    /// `panels.show` because `panels.any_open` is already `false`.
    #[test]
    fn hiding_ui_shell_in_fullscreen_clears_kit_covers_even_when_show_is_skipped() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        wall.set_viewport(1400.0, 900.0, 1.0);
        let mut panels = Panels::new();
        assert!(wall.run("wall.fullscreen on t1").text.starts_with("OK"));

        let described = wall.frame();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = crate::ui::headless_pass(&ctx, raw, |ui| {
            let _ = panels.show(ui.ctx(), &wall, &described);
        });
        assert!(panels.sync_after_pass(&mut wall, false));
        assert!(wall.ui_covers().left > 0.0 && wall.ui_covers().bottom > 0.0);

        let mut now_ms = 5_000.0;
        for _ in 0..40 {
            now_ms += 16.0;
            wall.tick(0.016, now_ms);
            for eff in wall.drain_effects() {
                if let wall_core::model::WallEffect::ResizeTerminal { id, cols, rows, .. } = eff {
                    wall.terminal_resized(&id, cols, rows);
                }
            }
        }

        // Flip `uiShell = false` while fullscreen stays active: `any_open` becomes false,
        // so a host gating `panels.show` on `any_open` skips `panels.show`.
        assert!(wall.run("wall.config uiShell false").text.starts_with("OK"));
        let described_off = wall.frame();
        assert!(!panels.any_open(&wall, &described_off));
        assert!(
            panels.sync_after_pass(&mut wall, false),
            "clearing kit_covers in fullscreen must report a change so fullscreen refits"
        );
        assert_eq!(panels.kit_covers, UiCovers::default());
        assert_eq!(wall.ui_covers(), UiCovers::default());

        for _ in 0..40 {
            now_ms += 16.0;
            wall.tick(0.016, now_ms);
            for eff in wall.drain_effects() {
                if let wall_core::model::WallEffect::ResizeTerminal { id, cols, rows, .. } = eff {
                    wall.terminal_resized(&id, cols, rows);
                }
            }
        }
        let fb = wall
            .frame()
            .fullscreen_backdrop
            .expect("fullscreen backdrop");
        assert!((fb.area.left - 0.0).abs() < 1e-6, "left={}", fb.area.left);
        assert!((fb.area.top - 0.0).abs() < 1e-6, "top={}", fb.area.top);
        assert!(
            (fb.area.width - 1400.0).abs() < 1e-6,
            "width={}",
            fb.area.width
        );
        assert!(
            (fb.area.height - 900.0).abs() < 1e-6,
            "height={}",
            fb.area.height
        );
    }

    /// Review #7: the minimap's viewport outline uses the live covers measured on the
    /// current pass (not the previous pass's `wall.ui_covers()`), so startup Frame 1
    /// and opening/closing the side panel outside fullscreen show zero frame lag.
    #[test]
    fn minimap_viewport_outline_tracks_kit_cover_changes_on_the_same_frame() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        wall.set_viewport(1400.0, 900.0, 1.0);
        // Add extra terminals spread out so the viewport is strictly smaller than bounds.
        for id in ["t2", "t3", "t4"] {
            wall.terminal_appeared(wall_core::wall::TerminalAppeared::new(id, 80, 24));
        }
        let _ = wall.run("wall.go t1");
        let _ = wall.tick(5.0, 5_000.0);
        assert_eq!(wall.ui_covers(), UiCovers::default());

        let mut panels = Panels::new();
        let show_only = |ctx: &egui::Context, time: f64, panels: &mut Panels, wall: &mut Wall| {
            let described = wall.frame();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                time: Some(time),
                ..Default::default()
            };
            let _ = crate::ui::headless_pass(ctx, raw, |ui| {
                let _ = panels.show(ui.ctx(), wall, &described);
            });
            panels.minimap.viewport_rect.expect("minimap viewport rect")
        };

        // Pass 1 (before sync_after_pass has ever run): wall.ui_covers() is still zero,
        // yet the minimap must already draw the viewport shrunk for rail + status bar.
        let vp_startup = show_only(&ctx, 1.0, &mut panels, &mut wall);
        let _ = panels.sync_after_pass(&mut wall, false);
        assert!(wall.ui_covers().left > 0.0 && wall.ui_covers().bottom > 0.0);
        let vp_after_sync = show_only(&ctx, 1.05, &mut panels, &mut wall);
        assert!(
            (vp_startup.min - vp_after_sync.min).length() < 1e-2
                && (vp_startup.max - vp_after_sync.max).length() < 1e-2,
            "startup minimap viewport {vp_startup:?} lagged behind post-sync {vp_after_sync:?}"
        );

        // Open the kit's Wall side panel (300 px wider) outside fullscreen: on the very
        // first pass with the panel open (before sync_after_pass), the viewport outline
        // must already shrink to match the post-sync pass with zero frame lag.
        assert!(wall.run("wall.view open wall").text.starts_with("OK"));
        let vp_on_open = show_only(&ctx, 1.10, &mut panels, &mut wall);
        let _ = panels.sync_after_pass(&mut wall, false);
        assert!(
            wall.ui_covers().left > 200.0,
            "panel cover recorded: {:?}",
            wall.ui_covers()
        );
        let vp_after_open_sync = show_only(&ctx, 1.15, &mut panels, &mut wall);
        assert!(
            vp_on_open.width() < vp_after_sync.width() - 1.0,
            "opening side panel must shrink minimap viewport width immediately: {vp_on_open:?} vs {vp_after_sync:?}"
        );
        assert!(
            (vp_on_open.min - vp_after_open_sync.min).length() < 1e-2
                && (vp_on_open.max - vp_after_open_sync.max).length() < 1e-2,
            "side-panel open minimap viewport {vp_on_open:?} lagged behind post-sync {vp_after_open_sync:?}"
        );
    }

    #[test]
    fn mounts_topbar_bar_buttons_and_all_six_panels_and_closes_on_escape() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        let mut panels = Panels::new();

        // Outside fullscreen, topbar + termd chip are active without claiming keyboard.
        let described0 = wall.frame();
        assert!(panels.any_open(&wall, &described0));
        assert!(!panels.wants_keyboard(&wall));
        let (_, shapes0) = run_pass_at(&ctx, 1.0, Vec::new(), &mut panels, &mut wall);
        assert!(shapes0 > 0, "topbar and termd chip should render on canvas");

        // In fullscreen the shell (the kit's rail) stays, fullscreen beside it.
        assert!(wall.run("wall.fullscreen on t1").text.starts_with("OK"));
        let described_fs = wall.frame();
        assert!(panels.any_open(&wall, &described_fs));
        let (_, shapes_fs) = run_pass_at(&ctx, 1.1, Vec::new(), &mut panels, &mut wall);
        assert!(shapes_fs > 0, "the shell stays in fullscreen");
        assert!(panels.kit_covers.left > 0.0, "its rail covers the left");
        assert!(
            panels.kit_covers.bottom > 0.0,
            "its status bar covers the bottom"
        );
        assert!(wall.run("wall.fullscreen off").text.starts_with("OK"));

        // On the old layout, with no panel open, the topbar hides in fullscreen
        // and zero shapes are emitted.
        let _ = wall.run("wall.config uiShell false");
        assert!(wall.run("wall.fullscreen on t1").text.starts_with("OK"));
        let described_fs = wall.frame();
        assert!(!panels.any_open(&wall, &described_fs));
        let (_, shapes_fs) = run_pass_at(&ctx, 1.15, Vec::new(), &mut panels, &mut wall);
        assert_eq!(shapes_fs, 0, "topbar should hide completely in fullscreen");
        assert!(wall.run("wall.fullscreen off").text.starts_with("OK"));
        let _ = wall.run("wall.config uiShell true");
        let _ = wall.tick(5.0, 10_000.0);

        // Hovering t1's title bar exposes `bar_buttons` and holding `×` closes t1 after `close_hold_ms`.
        let bar = wall.frame().title_bars[0].clone();
        let sbox = wall.frame().camera.to_screen_box(bar.rect, 1400.0, 900.0);
        wall.pointer_move(
            &PointerEvent {
                pointer_id: 1,
                x: (sbox.left + sbox.right) * 0.5,
                y: (sbox.top + sbox.bottom) * 0.5,
                button: None,
                buttons: Buttons::NONE,
                mods: Mods::default(),
                time_ms: 10_100.0,
            },
            &NoScreens,
        );
        assert_eq!(wall.hovered_id(), Some("t1"));
        let bar_egui = egui::Rect::from_min_max(
            egui::pos2(sbox.left as f32, sbox.top as f32),
            egui::pos2(sbox.right as f32, sbox.bottom as f32),
        );
        let (_, [_, hide_rect, _], _) =
            bar_buttons::button_cluster_rects(bar_egui, 14.0).expect("bar tall enough for buttons");
        let hide_center = hide_rect.center();
        let (_, shapes_bar) = run_pass_at(
            &ctx,
            1.15,
            vec![egui::Event::PointerMoved(hide_center)],
            &mut panels,
            &mut wall,
        );
        assert!(
            shapes_bar > shapes0,
            "hovered title bar should add bar_buttons shapes"
        );
        let _ = run_pass_at(
            &ctx,
            1.2,
            vec![egui::Event::PointerButton {
                pos: hide_center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        let (verbs_hide, _) = run_pass_at(
            &ctx,
            1.25,
            vec![egui::Event::PointerButton {
                pos: hide_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        assert_eq!(verbs_hide, vec!["wall.hide t1".to_string()]);
        assert!(wall.run("wall.reveal t1").text.starts_with("OK"));
        let _ = wall.tick(5.0, 15_000.0);

        // 1. Command palette (`Wall::set_palette_open`).
        wall.set_palette_open(true);
        assert!(panels.wants_keyboard(&wall));
        let (_, shapes_pal) = run_pass_at(&ctx, 2.0, Vec::new(), &mut panels, &mut wall);
        assert!(shapes_pal > 0);
        let esc = vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let _ = run_pass_at(&ctx, 2.1, esc.clone(), &mut panels, &mut wall);
        assert!(!wall.palette_open(), "Escape should close palette on Wall");

        // 2. Sidebar (`wall.sidebar open`).
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(!panels.wants_keyboard(&wall));
        let (_, shapes_sb) = run_pass_at(&ctx, 2.2, Vec::new(), &mut panels, &mut wall);
        assert!(shapes_sb > 0);
        assert!(panels.close_open_on_escape(&mut wall));
        assert!(!wall.store().sidebar().open);

        // 3. Settings (`wall.settings open`).
        assert!(wall.run("wall.settings open").text.starts_with("OK"));
        assert!(panels.wants_keyboard(&wall));
        let _ = run_pass_at(&ctx, 2.3, Vec::new(), &mut panels, &mut wall);
        let (verbs_set, _) = run_pass_at(&ctx, 2.4, esc.clone(), &mut panels, &mut wall);
        assert_eq!(verbs_set, vec!["wall.settings close".to_string()]);
        assert!(!wall.store().settings_panel().open);

        // 4. Status (`wall.status open`).
        assert!(wall.run("wall.status open").text.starts_with("OK"));
        assert!(!panels.wants_keyboard(&wall));
        let (_, shapes_st) = run_pass_at(&ctx, 2.5, Vec::new(), &mut panels, &mut wall);
        assert!(shapes_st > 0);
        assert!(panels.close_open_on_escape(&mut wall));
        assert!(!wall.store().status_window().open);

        // 5. Right-click context menu (`Wall::context_menu` -> `Verdict::Ours`).
        let dec = wall.context_menu(500.0, 400.0, Mods::default());
        assert_eq!(dec.verdict, Verdict::Ours);
        assert!(panels.wants_keyboard(&wall));
        let _ = run_pass_at(&ctx, 2.6, Vec::new(), &mut panels, &mut wall);
        let (verbs_menu, _) = run_pass_at(&ctx, 2.7, esc.clone(), &mut panels, &mut wall);
        assert_eq!(verbs_menu, vec!["wall.menu close".to_string()]);
        assert!(wall.menu().is_none());

        // 6. Help (`wall.help open`).
        assert!(wall.run("wall.help open").text.starts_with("OK"));
        assert!(panels.wants_keyboard(&wall));
        let _ = run_pass_at(&ctx, 2.8, Vec::new(), &mut panels, &mut wall);
        let (verbs_help, _) = run_pass_at(&ctx, 2.9, esc, &mut panels, &mut wall);
        assert_eq!(verbs_help, vec!["wall.help close".to_string()]);
        assert!(!wall.store().help_panel().open);

        // 7. `wall.palette` passes through `wall.run`, and `sidebar_bus_snapshot` + `platform`
        //    feed the sidebar and palette directly from `Wall`.
        use wall_core::bus::{AgentRecord, AgentsSnapshot};
        wall.set_bus_snapshot(
            Some(AgentsSnapshot {
                gen: 1,
                host: Some("workstation".to_owned()),
                agents: vec![AgentRecord {
                    name: "coder".to_owned(),
                    host: Some("workstation".to_owned()),
                    live: true,
                    status: Some("idle".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            "",
        );
        assert!(wall.run("wall.palette open").text.starts_with("OK"));
        assert!(wall.palette_open());
        let snap = wall.snapshot();
        let described = wall.frame();
        let pal_snap = build_palette_snapshot(&wall, &snap, &described, wall.platform());
        assert_eq!(pal_snap.bus.agents.len(), 1);
        assert_eq!(pal_snap.bus.agents[0].name, "coder");
        let sb_in = build_core_sidebar_input(&wall, &snap, &[], SidebarMode::Host);
        assert_eq!(sb_in.mode, SidebarMode::Host);
        assert_eq!(sb_in.bus.agents.len(), 1);
        assert_eq!(sb_in.bus.agents[0].name, "coder");
        assert!(wall.run("wall.palette close").text.starts_with("OK"));
        assert!(!wall.palette_open());
    }

    #[test]
    fn sidebar_is_one_list_and_its_mode_switch_runs_the_verb_through_the_mount() {
        use wall_core::bus::{AgentRecord, AgentsSnapshot};

        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = old_layout_wall();
        wall.terminal_appeared(TerminalAppeared::new("t2", 100, 30).with_title("zsh"));
        wall.terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("coder"));
        let mut panels = Panels::new();
        let live = |name: &str, host: &str, status: &str| AgentRecord {
            name: name.to_owned(),
            host: Some(host.to_owned()),
            live: true,
            status: Some(status.to_owned()),
            ..Default::default()
        };
        wall.set_bus_snapshot(
            Some(AgentsSnapshot {
                gen: 1,
                host: Some("workstation".to_owned()),
                agents: vec![
                    live("coder", "workstation", "processing"),
                    live("gate", "far-host", "idle"),
                    live("probe", "far-host", "waiting"),
                ],
                ..Default::default()
            }),
            "",
        );
        // `gate` is attached from another host: simulate an unlinked-host SSH fallback
        // rekeying the pending attach onto a local shell `t9`.
        assert!(wall.run("wall.attach gate@far-host").text.starts_with("OK"));
        wall.rekey_pending_spawn("far-host/agents/agent-gate", "t9");
        wall.terminal_appeared(TerminalAppeared::new("t9", 100, 30));
        let _ = wall.drain_effects();
        assert_eq!(wall.store().attached("t9"), Some("gate@far-host"));
        assert!(wall.run("wall.group t9 t1 gx-coder").text.starts_with("OK"));
        assert!(wall.run("wall.sidebar left").text.starts_with("OK"));
        assert_eq!(wall.store().sidebar().mode, SidebarMode::Group);
        let _ = run_pass_at(&ctx, 1.0, Vec::new(), &mut panels, &mut wall);
        let _ = run_pass_at(&ctx, 1.1, Vec::new(), &mut panels, &mut wall);

        // By group: `coder` and `gate` are in their terminals' rows, this
        // machine's members before far-host's though `t9` was grouped first;
        // `probe` has no terminal.
        assert_eq!(
            panels.sidebar.rows_drawn,
            vec![
                "g:g-1[workstation=2,far-host=1]",
                "t:t1",
                "t:gx-coder+coder@workstation=processing",
                "t:t9+gate@far-host=idle",
                "s:none[workstation=1,far-host=1]",
                "t:t2",
                "a:probe@far-host=waiting",
            ]
        );

        // The header's `host` half runs the verb, and the store keeps it.
        let host_btn = panels.sidebar.mode_btn_rects[1]
            .expect("the header draws the mode switch")
            .center();
        let _ = run_pass_at(
            &ctx,
            1.2,
            vec![
                egui::Event::PointerMoved(host_btn),
                egui::Event::PointerButton {
                    pos: host_btn,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut panels,
            &mut wall,
        );
        let (verbs, _) = run_pass_at(
            &ctx,
            1.25,
            vec![egui::Event::PointerButton {
                pos: host_btn,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        assert_eq!(verbs, vec!["wall.sidebar mode host".to_string()]);
        assert_eq!(wall.store().sidebar().mode, SidebarMode::Host);
        assert!(wall.store().sidebar().open);

        let _ = run_pass_at(&ctx, 1.3, Vec::new(), &mut panels, &mut wall);
        assert_eq!(
            panels.sidebar.rows_drawn,
            vec![
                "h:workstation[3]",
                "t:t1",
                "t:gx-coder+coder@workstation=processing",
                "t:t2",
                "h:far-host[2]",
                "t:t9+gate@far-host=idle",
                "a:probe@far-host=waiting",
            ]
        );

        // `app.where` prints the mode, the switch and the list as drawn.
        let described = wall.frame();
        let report = panels.format_where(&wall, &described);
        let line = report
            .lines()
            .find(|l| l.starts_with("panel sidebar "))
            .expect("app.where has a sidebar line");
        assert!(line.contains(" mode=host "), "{line}");
        assert!(!line.contains("mode_host=none"), "{line}");
        assert!(line.contains(" agents=probe@far-host:"), "{line}");
        assert!(
            line.ends_with(
                " rows=h:workstation[3];t:t1;t:gx-coder+coder@workstation=processing;t:t2;h:far-host[2];t:t9+gate@far-host=idle;a:probe@far-host=waiting"
            ),
            "{line}"
        );

        assert!(wall.run("wall.sidebar mode group").text.starts_with("OK"));
        let _ = run_pass_at(&ctx, 1.4, Vec::new(), &mut panels, &mut wall);
        assert_eq!(
            panels.sidebar.rows_drawn[0],
            "g:g-1[workstation=2,far-host=1]"
        );
    }

    #[test]
    fn keyboard_close_hold_progress_drives_ring_through_mount() {
        use wall_core::chord::chord_mods;
        use wall_core::input::KeyEvent;

        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        let mut panels = Panels::new();
        wall.set_now_ms(5_000.0);

        let chord = chord_mods();
        let _ = wall.key(
            &KeyEvent {
                code: "KeyX".to_owned(),
                key: "x".to_owned(),
                text: Some("x".to_owned()),
                mods: chord,
                repeat: false,
                pressed: true,
            },
            &NoScreens,
        );
        // Advance halfway through the 650 ms hold; terminal stays alive with ~0.5 progress.
        let _ = wall.tick(0.016, 5_350.0);
        let described = wall.frame();
        let hold_p = described
            .terminals
            .iter()
            .find(|t| t.id == "t1")
            .and_then(|t| t.close_hold_progress)
            .expect("keyboard Chord+X hold should set close_hold_progress");
        assert!(
            hold_p > 0.4 && hold_p < 0.7,
            "expected mid-hold progress, got {hold_p}"
        );

        let want = egui::epaint::ColorMode::Solid(egui::Color32::from_rgb(0xe5, 0x53, 0x4b));
        let full = crate::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1400.0, 900.0),
                )),
                time: Some(5.35),
                ..Default::default()
            },
            |ui| {
                let verbs = panels.show(ui.ctx(), &wall, &described);
                assert!(verbs.is_empty(), "mount must not emit duplicate wall.close");
            },
        );
        let has_ring = full.shapes.iter().any(|cs| {
            match &cs.shape {
            egui::Shape::Path(p) => p.stroke.color == want && p.points.len() >= 3,
            egui::Shape::Vec(v) => v.iter().any(|s| {
                matches!(s, egui::Shape::Path(p) if p.stroke.color == want && p.points.len() >= 3)
            }),
            _ => false,
        }
        });
        assert!(
            has_ring,
            "expected #e5534b close-hold ring painted during keyboard Chord+X hold"
        );
    }

    #[test]
    fn termd_outage_notice_dismiss_button_clears_red_banner() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        let mut panels = Panels::new();

        // Simulate daemon with a live terminal disappearing -> red dismissible `Lost` banner.
        let _ = wall.on_termd_status(
            serde_json::json!({
                "daemon": { "version": "1.0", "ns": "rs-wall" },
                "terminals": [{ "id": "t1", "cols": 100, "rows": 30 }],
            }),
            1_000,
        );
        wall.on_termd_disconnected(false, 2_000);
        wall.on_termd_socket_absent(3_000);
        assert!(
            wall.frame()
                .status_notice
                .as_ref()
                .is_some_and(|n| n.dismiss),
            "expected dismissible Lost outage notice"
        );

        // Two warm-up passes so egui lays out the banner and records `notice_dismiss_rect`.
        let _ = run_pass_at(&ctx, 1.0, Vec::new(), &mut panels, &mut wall);
        let _ = run_pass_at(&ctx, 1.1, Vec::new(), &mut panels, &mut wall);
        let dismiss_pt = panels
            .status
            .notice_dismiss_rect
            .expect("dismiss × rect must be exposed on red outage notice")
            .center();

        // Clicking × emits `wall.status.dismiss` and clears the banner.
        let _ = run_pass_at(
            &ctx,
            1.2,
            vec![
                egui::Event::PointerMoved(dismiss_pt),
                egui::Event::PointerButton {
                    pos: dismiss_pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut panels,
            &mut wall,
        );
        let (verbs, _) = run_pass_at(
            &ctx,
            1.3,
            vec![egui::Event::PointerButton {
                pos: dismiss_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        assert_eq!(verbs, vec!["wall.status.dismiss".to_string()]);
        assert!(
            wall.frame().status_notice.is_none(),
            "clicking × must clear the red outage notice"
        );
    }

    #[test]
    fn panels_are_drawn_at_their_stored_size_and_an_edge_drag_resizes_them() {
        use crate::panels::resize::Grip;
        use wall_core::dock::DOCK_WIDTHS;

        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = old_layout_wall();
        let mut panels = Panels::new();
        let mut now = 1.0;
        let mut pass = |events: Vec<egui::Event>, panels: &mut Panels, wall: &mut Wall| {
            now += 0.05;
            run_pass_at(&ctx, now, events, panels, wall).0
        };
        let button = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let (view_w, sidebar_w, settings_w) = (
            1400.0_f32,
            DOCK_WIDTHS.sidebar as f32,
            DOCK_WIDTHS.settings as f32,
        );

        // The sidebar and settings docked right: settings sits inside the sidebar.
        assert!(wall.run("wall.sidebar right").text.starts_with("OK"));
        assert!(wall.run("wall.settings right").text.starts_with("OK"));
        pass(Vec::new(), &mut panels, &mut wall);
        pass(Vec::new(), &mut panels, &mut wall);
        let sb = panels.sidebar.last_rect.unwrap();
        assert_eq!((sb.right(), sb.width()), (view_w, sidebar_w));
        let sp = panels.settings.last_rect.unwrap();
        assert_eq!((sp.right(), sp.width()), (view_w - sidebar_w, settings_w));

        // Drag the sidebar's canvas-facing edge 100 px left.
        let grip = panels
            .sidebar
            .resize
            .grip_rect(Grip::Left)
            .unwrap()
            .center();
        let to = grip - egui::vec2(100.0, 0.0);
        pass(
            vec![egui::Event::PointerMoved(grip)],
            &mut panels,
            &mut wall,
        );
        pass(vec![button(grip, true)], &mut panels, &mut wall);
        pass(
            vec![egui::Event::PointerMoved(grip - egui::vec2(40.0, 0.0))],
            &mut panels,
            &mut wall,
        );
        let during = pass(vec![egui::Event::PointerMoved(to)], &mut panels, &mut wall);
        assert!(
            during.is_empty(),
            "nothing is sent while the drag lasts: {during:?}"
        );
        // The next pass draws with the dragged width: the sidebar is wider,
        // settings has moved over with its edge, and the topbar clears both;
        // the wall's own layout waits for the release.
        pass(Vec::new(), &mut panels, &mut wall);
        let sb = panels.sidebar.last_rect.unwrap();
        assert_eq!((sb.right(), sb.width()), (view_w, sidebar_w + 100.0));
        let sp = panels.settings.last_rect.unwrap();
        assert_eq!(
            (sp.right(), sp.width()),
            (view_w - sidebar_w - 100.0, settings_w)
        );
        let bar = panels.topbar.last_bar_rect.unwrap();
        assert!(
            bar.right() <= sp.left(),
            "topbar {bar:?} under settings {sp:?}"
        );
        assert_eq!(wall.frame().panels.dock.widths.sidebar, DOCK_WIDTHS.sidebar);

        // Release: the width goes to the wall as a verb, and is stored.
        let sent = pass(vec![button(to, false)], &mut panels, &mut wall);
        assert_eq!(sent, vec!["wall.sidebar width 348".to_string()]);
        assert_eq!(wall.store().sidebar().size.dock_width, Some(348.0));
        pass(Vec::new(), &mut panels, &mut wall);
        assert_eq!(panels.sidebar.last_rect.unwrap().width(), 348.0);
        assert_eq!(
            wall.frame()
                .panels
                .dock
                .offset(wall_core::dock::PanelKind::Settings),
            348.0
        );
        let described = wall.frame();
        let line = panels.format_where(&wall, &described);
        let sidebar_line = line
            .lines()
            .find(|l| l.starts_with("panel sidebar "))
            .unwrap();
        assert!(
            sidebar_line.contains(" size=dock=348,float=-x- grips=left:"),
            "{sidebar_line}"
        );

        // A double click on the edge puts the default back.
        let grip = panels
            .sidebar
            .resize
            .grip_rect(Grip::Left)
            .unwrap()
            .center();
        let mut sent = Vec::new();
        for pressed in [true, false, true, false] {
            sent.extend(pass(vec![button(grip, pressed)], &mut panels, &mut wall));
        }
        assert_eq!(sent, vec!["wall.sidebar width default".to_string()]);
        assert_eq!(wall.store().sidebar().size.dock_width, None);
        pass(Vec::new(), &mut panels, &mut wall);
        assert_eq!(panels.sidebar.last_rect.unwrap().width(), sidebar_w);
        assert!(wall.run("wall.sidebar close").text.starts_with("OK"));

        // Floating, each panel is the size set on it, where it was put.
        for (verb, at, size) in [
            ("wall.settings", (100.0, 110.0), (600.0, 420.0)),
            ("wall.help", (60.0, 70.0), (520.0, 300.0)),
            ("wall.status", (20.0, 400.0), (560.0, 260.0)),
            ("wall.sidebar", (700.0, 80.0), (330.0, 350.0)),
        ] {
            for other in ["wall.settings", "wall.help", "wall.status", "wall.sidebar"] {
                let _ = wall.run(format!("{other} close"));
            }
            assert!(wall
                .run(format!("{verb} float {} {}", at.0, at.1))
                .text
                .starts_with("OK"));
            assert!(wall
                .run(format!("{verb} size {} {}", size.0, size.1))
                .text
                .starts_with("OK"));
            for _ in 0..3 {
                pass(Vec::new(), &mut panels, &mut wall);
            }
            let rect = match verb {
                "wall.settings" => panels.settings.last_rect,
                "wall.help" => panels.help.last_rect(),
                "wall.status" => panels.status.last_rect,
                _ => panels.sidebar.last_rect,
            }
            .unwrap();
            assert_eq!(
                (rect.left(), rect.top(), rect.width(), rect.height()),
                (at.0, at.1, size.0, size.1),
                "{verb}"
            );
        }

        // A floating panel's right edge, dragged: its place is pinned and
        // its width set; the height it had is kept.
        let grip = panels
            .sidebar
            .resize
            .grip_rect(Grip::Right)
            .unwrap()
            .center();
        let to = grip + egui::vec2(70.0, 0.0);
        pass(
            vec![egui::Event::PointerMoved(grip)],
            &mut panels,
            &mut wall,
        );
        pass(vec![button(grip, true)], &mut panels, &mut wall);
        pass(
            vec![egui::Event::PointerMoved(grip + egui::vec2(30.0, 0.0))],
            &mut panels,
            &mut wall,
        );
        pass(vec![egui::Event::PointerMoved(to)], &mut panels, &mut wall);
        let sent = pass(vec![button(to, false)], &mut panels, &mut wall);
        assert_eq!(
            sent,
            vec![
                "wall.sidebar float 700 80".to_string(),
                "wall.sidebar size 400".to_string()
            ]
        );
        let stored = wall.store().sidebar().size;
        assert_eq!(
            (stored.float_width, stored.float_height),
            (Some(400.0), Some(350.0))
        );

        // The palette is as wide as it was sized, and stays centred.
        let _ = wall.run("wall.sidebar close");
        assert!(wall.run("wall.palette size 700 380").text.starts_with("OK"));
        wall.set_palette_open(true);
        for _ in 0..3 {
            pass(Vec::new(), &mut panels, &mut wall);
        }
        let pal = panels.palette.last_rect.unwrap();
        assert_eq!((pal.width(), pal.height()), (700.0, 380.0));
        assert_eq!(pal.center().x, view_w * 0.5);
        let described = wall.frame();
        let line = panels.format_where(&wall, &described);
        let palette_line = line.lines().find(|l| l.starts_with("palette ")).unwrap();
        assert!(
            palette_line.contains(" size=dock=-,float=700x380 grips=left:"),
            "{palette_line}"
        );
    }

    #[test]
    fn the_settings_window_shows_the_section_the_wall_holds_and_a_click_changes_it() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        let mut panels = Panels::new();
        let mut now = 1.0;
        let mut pass = |events: Vec<egui::Event>, panels: &mut Panels, wall: &mut Wall| {
            now += 0.05;
            run_pass_at(&ctx, now, events, panels, wall).0
        };
        let button = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };

        // Opened, it shows its first section; told another, that one.
        assert!(wall.run("wall.settings open").text.starts_with("OK"));
        pass(Vec::new(), &mut panels, &mut wall);
        pass(Vec::new(), &mut panels, &mut wall);
        assert_eq!(panels.settings.shown_section.as_deref(), Some("terminals"));
        assert_eq!(
            wall.run("wall.settings section groups").text,
            "OK: settings shows groups"
        );
        pass(Vec::new(), &mut panels, &mut wall);
        assert_eq!(panels.settings.shown_section.as_deref(), Some("groups"));

        // A click on a line of its list goes to the wall as the verb, and
        // the wall's store holds the choice.
        let line = panels.settings.section_rects["selection"].center();
        pass(
            vec![egui::Event::PointerMoved(line)],
            &mut panels,
            &mut wall,
        );
        pass(vec![button(line, true)], &mut panels, &mut wall);
        let sent = pass(vec![button(line, false)], &mut panels, &mut wall);
        assert_eq!(sent, vec!["wall.settings section selection".to_string()]);
        assert_eq!(
            wall.store().settings_panel().section.as_deref(),
            Some("selection")
        );
        pass(Vec::new(), &mut panels, &mut wall);
        assert_eq!(panels.settings.shown_section.as_deref(), Some("selection"));

        // `app.where` says the section shown and lists the sections as drawn.
        let described = wall.frame();
        let report = panels.format_where(&wall, &described);
        let line = report
            .lines()
            .find(|l| l.starts_with("panel settings "))
            .unwrap();
        assert!(
            line.contains(" section=selection sections=terminals:"),
            "{line}"
        );
        assert!(line.contains(" items=6 "), "{line}");

        // Closed and opened again, it is where it was left.
        assert!(wall.run("wall.settings close").text.starts_with("OK"));
        pass(Vec::new(), &mut panels, &mut wall);
        assert!(wall.run("wall.settings open").text.starts_with("OK"));
        pass(Vec::new(), &mut panels, &mut wall);
        pass(Vec::new(), &mut panels, &mut wall);
        assert_eq!(panels.settings.shown_section.as_deref(), Some("selection"));
    }

    #[test]
    fn a_click_on_a_group_menus_layout_chip_runs_that_chip() {
        // Until 2026-11-28 a choice row took its chips' clicks and ran the option
        // highlighted already (the first, `tile`), whichever chip was clicked.
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        wall.terminal_appeared(TerminalAppeared::new("t2", 100, 30).with_title("logs"));
        let grouped = wall.run("wall.group t1 t2").text;
        let gid = grouped
            .strip_prefix("OK: ")
            .and_then(|t| t.split_whitespace().next())
            .unwrap_or_else(|| panic!("{grouped}"))
            .to_owned();
        let _ = wall.tick(5.0, 6000.0);
        let _ = wall.drain_effects();
        let mut panels = Panels::new();
        let mut now = 1.0;
        let mut pass = |events: Vec<egui::Event>, panels: &mut Panels, wall: &mut Wall| {
            now += 0.05;
            run_pass_at(&ctx, now, events, panels, wall).0
        };
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for (chip, layout) in [("layout.tabs", "tabs"), ("layout.stack", "stack")] {
            assert!(wall
                .run(format!("wall.menu group {gid} 300 200"))
                .text
                .starts_with("OK"));
            pass(Vec::new(), &mut panels, &mut wall);
            pass(Vec::new(), &mut panels, &mut wall);
            let at = panels
                .context_menu
                .chip_rects
                .get(chip)
                .unwrap_or_else(|| panic!("no {chip}: {:?}", panels.context_menu.chip_rects.keys()))
                .center();
            let mut sent = pass(vec![egui::Event::PointerMoved(at)], &mut panels, &mut wall);
            sent.extend(pass(vec![press(at, true)], &mut panels, &mut wall));
            sent.extend(pass(vec![press(at, false)], &mut panels, &mut wall));
            assert!(
                sent.contains(&format!("wall.group.layout {gid} {layout}")),
                "{chip}: {sent:?}"
            );
            pass(Vec::new(), &mut panels, &mut wall);
        }
    }

    #[test]
    fn a_right_click_on_a_sidebar_row_opens_the_terminals_own_menu_and_an_agents_its_own() {
        use wall_core::bus::{AgentRecord, AgentsSnapshot};
        use wall_core::menu::{MenuTarget, TerminalPart};

        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = old_layout_wall();
        wall.terminal_appeared(TerminalAppeared::new("t2", 100, 30).with_title("logs"));
        wall.set_bus_snapshot(
            Some(AgentsSnapshot {
                gen: 1,
                host: Some("workstation".to_owned()),
                dirs: Vec::new(),
                agents: vec![AgentRecord {
                    name: "probe".to_owned(),
                    host: Some("workstation".to_owned()),
                    live: true,
                    status: Some("idle".to_owned()),
                    attached: Some(true),
                    ..AgentRecord::default()
                }],
                ..AgentsSnapshot::default()
            }),
            "",
        );
        assert!(wall.run("wall.sidebar left").text.starts_with("OK"));
        let _ = wall.tick(5.0, 6000.0);
        let _ = wall.drain_effects();

        let mut panels = Panels::new();
        let mut now = 1.0;
        let mut pass = |events: Vec<egui::Event>, panels: &mut Panels, wall: &mut Wall| {
            now += 0.05;
            run_pass_at(&ctx, now, events, panels, wall).0
        };
        let press = |pos: egui::Pos2, button: egui::PointerButton, pressed: bool| {
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }
        };
        let right = egui::PointerButton::Secondary;
        let left = egui::PointerButton::Primary;
        type Pass<'a> = &'a mut dyn FnMut(Vec<egui::Event>, &mut Panels, &mut Wall) -> Vec<String>;
        let click = |pos: egui::Pos2,
                     button: egui::PointerButton,
                     panels: &mut Panels,
                     wall: &mut Wall,
                     pass: Pass<'_>| {
            let mut sent = pass(vec![egui::Event::PointerMoved(pos)], panels, wall);
            sent.extend(pass(vec![press(pos, button, true)], panels, wall));
            sent.extend(pass(vec![press(pos, button, false)], panels, wall));
            sent
        };
        pass(Vec::new(), &mut panels, &mut wall);
        pass(Vec::new(), &mut panels, &mut wall);

        // A right-click on t2's row: the wall opens the menu on the row,
        // and it is the terminal's own menu, as on the canvas.
        let row = panels.sidebar.term_row_rects["t2"].center();
        let sent = click(row, right, &mut panels, &mut wall, &mut pass);
        assert_eq!(
            sent,
            vec![format!(
                "wall.menu row t2 {} {}",
                row.x.round(),
                row.y.round()
            )]
        );
        assert_eq!(
            wall.menu().map(|m| m.target.clone()),
            Some(MenuTarget::Terminal {
                id: "t2".to_owned(),
                part: TerminalPart::Row,
            })
        );
        pass(Vec::new(), &mut panels, &mut wall);
        pass(Vec::new(), &mut panels, &mut wall);
        // (`item_rects` holds the rows a click runs: not the rename field
        // or the rows of choices.)
        for id in [
            "paste",
            "frame",
            "select",
            "split-right",
            "redraw",
            "hide",
            "close",
        ] {
            assert!(
                panels.context_menu.item_rects.contains_key(id),
                "no '{id}' in the row's menu: {:?}",
                panels.context_menu.item_rects.keys().collect::<Vec<_>>()
            );
        }

        // `hide`, from the menu: the terminal is hidden and the menu closes.
        let hide = panels.context_menu.item_rects["hide"].center();
        let sent = click(hide, left, &mut panels, &mut wall, &mut pass);
        assert_eq!(
            sent,
            vec!["wall.hide t2".to_string(), "wall.menu close".to_string()]
        );
        assert!(wall.store().hidden("t2"));
        assert!(wall.menu().is_none());
        pass(Vec::new(), &mut panels, &mut wall);

        // Hidden, it has no window to right-click; its row still has a
        // menu, of what applies to it now.
        let row = panels.sidebar.term_row_rects["t2"].center();
        click(row, right, &mut panels, &mut wall, &mut pass);
        pass(Vec::new(), &mut panels, &mut wall);
        pass(Vec::new(), &mut panels, &mut wall);
        let mut ids: Vec<&str> = panels
            .context_menu
            .item_rects
            .keys()
            .map(String::as_str)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["close", "show"]);
        let show = panels.context_menu.item_rects["show"].center();
        let sent = click(show, left, &mut panels, &mut wall, &mut pass);
        assert_eq!(
            sent,
            vec!["wall.show t2".to_string(), "wall.menu close".to_string()]
        );
        assert!(!wall.store().hidden("t2"));
        pass(Vec::new(), &mut panels, &mut wall);

        // An agent no terminal shows: its row's menu attaches it, alone or
        // with its Agent View.
        let (target, rect) = panels
            .sidebar
            .agent_row_rects
            .iter()
            .map(|(k, r)| (k.clone(), *r))
            .next()
            .expect("probe has a row of its own");
        let sent = click(rect.center(), right, &mut panels, &mut wall, &mut pass);
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].starts_with(&format!("wall.menu agent {target} ")),
            "{sent:?}"
        );
        assert!(matches!(
            wall.menu().map(|m| &m.target),
            Some(MenuTarget::Agent { .. })
        ));
        pass(Vec::new(), &mut panels, &mut wall);
        pass(Vec::new(), &mut panels, &mut wall);
        let mut ids: Vec<&str> = panels
            .context_menu
            .item_rects
            .keys()
            .map(String::as_str)
            .collect();
        ids.sort_unstable();
        // ...and manages it: cleaned up, held (an idle one has nothing to answer or revive).
        assert_eq!(ids, ["agent-cleanup", "attach", "attach-view"]);
        // `app.where` names the menu's target as a row or an agent.
        let described = wall.frame();
        let report =
            wall_render::locate::format_where(&described, Point::new(0.0, 0.0), wall.platform());
        assert!(
            report.contains(&format!("menu agent:{target} at=")),
            "{report}"
        );

        let attach = panels.context_menu.item_rects["attach-view"].center();
        let sent = click(attach, left, &mut panels, &mut wall, &mut pass);
        assert_eq!(
            sent,
            vec![
                format!("wall.attach {target} view"),
                "wall.menu close".to_string()
            ]
        );
        assert!(wall.menu().is_none());
    }

    /// [`run_pass_at`], its verbs run as the person at the wall (as the app runs panel verbs).
    fn run_pass_as_person(
        ctx: &egui::Context,
        time: f64,
        events: Vec<egui::Event>,
        panels: &mut Panels,
        wall: &mut Wall,
    ) -> (Vec<String>, usize) {
        let described = wall.frame();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut verbs = Vec::new();
        let out = crate::ui::headless_pass(ctx, raw, |ui| {
            verbs = panels.show(ui.ctx(), wall, &described);
        });
        for v in &verbs {
            let reply = wall.as_person().run(v.as_str());
            panels.record_verb_reply(v, &reply.text);
        }
        (verbs, out.shapes.len())
    }

    #[test]
    fn the_new_agent_form_opens_from_the_canvas_menu_takes_typing_and_starts_on_enter() {
        use std::collections::BTreeMap;
        use wall_core::bus::AgentsSnapshot;
        use wall_core::model::WallEffect;
        use wall_core::new_agent::{RosterHost, RosterPick};

        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        let mut panels = Panels::new();
        wall.set_bus_snapshot(
            Some(AgentsSnapshot {
                host: Some("hub".to_owned()),
                ..AgentsSnapshot::default()
            }),
            "",
        );
        wall.set_fleet_data(wall_core::fleet::FleetPanelData {
            roster: Some(vec![RosterHost {
                host: "hub".to_owned(),
                reachable: true,
                harnesses: vec!["claude".to_owned(), "agy".to_owned()],
                suggested_names: BTreeMap::from([("claude".to_owned(), "claude-1".to_owned())]),
                recommended: Some(RosterPick {
                    harness: "claude".to_owned(),
                    model: String::new(),
                }),
                ..RosterHost::default()
            }]),
            ..Default::default()
        });
        let _ = wall.drain_effects();

        // Right-click the canvas: it offers a new agent.
        let _ = wall.context_menu(20.0, 20.0, Mods::default());
        let _ = run_pass_as_person(&ctx, 1.0, Vec::new(), &mut panels, &mut wall);
        let _ = run_pass_as_person(&ctx, 1.05, Vec::new(), &mut panels, &mut wall);
        let row = *panels
            .context_menu
            .item_rects
            .get("new-agent")
            .expect("the canvas menu offers a new agent");
        let press = |pressed: bool| {
            vec![egui::Event::PointerButton {
                pos: row.center(),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        let _ = run_pass_as_person(
            &ctx,
            1.1,
            vec![egui::Event::PointerMoved(row.center())],
            &mut panels,
            &mut wall,
        );
        let _ = run_pass_as_person(&ctx, 1.15, press(true), &mut panels, &mut wall);
        let (verbs, _) = run_pass_as_person(&ctx, 1.2, press(false), &mut panels, &mut wall);
        assert!(
            verbs.iter().any(|v| v.starts_with("wall.agent.form open")),
            "{verbs:?}"
        );
        assert!(
            !verbs.iter().any(|v| v == "wall.menu close"),
            "the form opens in the menu"
        );
        assert!(wall.agent_form_items().is_some());

        // The name field takes focus as the form opens, and typing reaches the form.
        let _ = run_pass_as_person(&ctx, 1.25, Vec::new(), &mut panels, &mut wall);
        let (typed, _) = run_pass_as_person(
            &ctx,
            1.3,
            vec![egui::Event::Text("x".to_owned())],
            &mut panels,
            &mut wall,
        );
        // The suggestion is the field's placeholder: what's typed is the name.
        assert_eq!(typed, vec!["wall.agent.form set name x".to_owned()]);
        let form = wall
            .menu()
            .and_then(|m| m.agent_form.clone())
            .expect("form");
        assert_eq!(
            (form.name.as_str(), form.suggested.as_str()),
            ("x", "claude-1")
        );

        // The last keystroke and Enter in one frame: the keystroke reaches the form first,
        // then Enter starts it (as the person at the wall, as the app runs panel verbs).
        let key = |key: egui::Key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let raw = |time: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut person_pass = |time: f64, events: Vec<egui::Event>, wall: &mut Wall| {
            let described = wall.frame();
            let mut verbs = Vec::new();
            let _ = crate::ui::headless_pass(&ctx, raw(time, events), |ui| {
                verbs = panels.show(ui.ctx(), wall, &described);
            });
            for v in &verbs {
                let _ = wall.as_person().run(v.as_str());
            }
            verbs
        };
        let started = person_pass(
            1.35,
            vec![egui::Event::Text("y".to_owned()), key(egui::Key::Enter)],
            &mut wall,
        );
        assert_eq!(
            started,
            vec![
                "wall.agent.form set name xy".to_owned(),
                "wall.agent.form start".to_owned()
            ],
            "the keystroke, then the start"
        );
        assert!(wall.menu().is_none());
        let asked: Vec<_> = wall
            .drain_effects()
            .into_iter()
            .filter_map(|e| match e {
                WallEffect::SpawnAgent { request } => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(asked.len(), 1);
        assert_eq!(
            (asked[0].name.as_str(), asked[0].harness.as_str()),
            ("xy", "claude")
        );

        // Escape in a focused field closes the menu (egui's focus pass takes it first).
        assert!(!wall.run("wall.menu canvas 300 300").is_err());
        let opened = wall.as_person().run("wall.agent.form open 0 0");
        assert!(
            !opened.is_err(),
            "{} (menu {:?})",
            opened.text,
            wall.menu().map(|m| &m.target)
        );
        let _ = person_pass(2.0, Vec::new(), &mut wall);
        let _ = person_pass(2.05, Vec::new(), &mut wall);
        let closed = person_pass(2.1, vec![key(egui::Key::Escape)], &mut wall);
        assert_eq!(closed, vec!["wall.menu close".to_owned()]);
        assert!(wall.menu().is_none());
    }

    #[test]
    fn kit_minimap_mounts_follows_camera_clicks_unit_and_hides_via_knob_or_fullscreen() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut wall = test_wall();
        wall.terminal_appeared(TerminalAppeared::new("t2", 100, 30).with_title("shell2"));
        let _ = wall.run("wall.arrange");
        let _ = wall.tick(5.0, 10_000.0);
        let mut panels = Panels::new();
        let _ = wall.run("wall.config uiShell true");
        let _ = wall.run("wall.config minimap true");

        // Warm up two passes: minimap mounts and `follows_camera` tracks it.
        for t in [0.0, 0.05] {
            let _ = run_pass_at(&ctx, t, Vec::new(), &mut panels, &mut wall);
        }
        assert!(panels.minimap.last_rect.is_some(), "minimap mounted");
        let frame = wall.frame();
        assert!(
            panels.follows_camera(&frame),
            "mounted minimap must follow the camera so viewport outline updates"
        );
        let where_text = panels.format_where(&wall, &frame);
        assert!(where_text.contains("minimap rect="), "{where_text}");

        // Click `t2` in the minimap: emits `wall.go t2` and focuses `t2`.
        let _ = wall.run("wall.focus t1");
        assert_eq!(wall.focused_id(), Some("t1"));
        let t2_pt = panels
            .minimap
            .unit_rects
            .iter()
            .find(|(id, _)| id == "t2")
            .expect("t2 in minimap")
            .1
            .center();
        let _ = run_pass_at(
            &ctx,
            0.1,
            vec![egui::Event::PointerMoved(t2_pt)],
            &mut panels,
            &mut wall,
        );
        let _ = run_pass_at(
            &ctx,
            0.15,
            vec![egui::Event::PointerButton {
                pos: t2_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        let (verbs, _) = run_pass_at(
            &ctx,
            0.2,
            vec![egui::Event::PointerButton {
                pos: t2_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        assert_eq!(verbs, vec!["wall.go t2"]);
        assert_eq!(wall.focused_id(), Some("t2"));

        // Entering fullscreen hides the minimap and clears `follows_camera`.
        let _ = wall.run("wall.fullscreen on t2");
        let _ = run_pass_at(&ctx, 0.3, Vec::new(), &mut panels, &mut wall);
        assert!(panels.minimap.last_rect.is_none());
        assert!(!panels.follows_camera(&wall.frame()));
        let _ = wall.run("wall.fullscreen off");
        let _ = run_pass_at(&ctx, 0.35, Vec::new(), &mut panels, &mut wall);
        assert!(panels.minimap.last_rect.is_some());

        // Clicking the hide button sets `minimap` false and unmounts the minimap.
        let close_pt = panels.minimap.close_rect.expect("close button").center();
        let _ = run_pass_at(
            &ctx,
            0.4,
            vec![egui::Event::PointerMoved(close_pt)],
            &mut panels,
            &mut wall,
        );
        let _ = run_pass_at(
            &ctx,
            0.45,
            vec![egui::Event::PointerButton {
                pos: close_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        let (hide_verbs, _) = run_pass_at(
            &ctx,
            0.5,
            vec![egui::Event::PointerButton {
                pos: close_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut panels,
            &mut wall,
        );
        assert_eq!(hide_verbs, vec!["wall.config minimap false"]);
        assert!(!wall.config().minimap);
        let _ = run_pass_at(&ctx, 0.55, Vec::new(), &mut panels, &mut wall);
        assert!(panels.minimap.last_rect.is_none());
        assert!(!panels.follows_camera(&wall.frame()));
    }
}
