//! `app.where`: what the wall shows under a point, in logical screen pixels.

use wall_core::geom::Point;
use wall_core::input::Platform;
use wall_core::menu::MenuTarget;
use wall_core::wall::WallFrame;

/// Format `app.where`: each terminal's body and title-bar rects in logical screen pixels
/// from the window's top-left, plus viewport, platform chord set, camera pose, focused id,
/// wall selection, group frames/headers, and open menu state.
pub fn format_where(described: &WallFrame, cursor: Point, platform: Platform) -> String {
    let vw = described.viewport.w;
    let vh = described.viewport.h;
    let cam = described.camera;

    let focused = described
        .terminals
        .iter()
        .find(|t| t.focused)
        .map_or("none", |t| t.id.as_str());

    let selected: Vec<&str> = described
        .terminals
        .iter()
        .filter(|t| t.selected)
        .map(|t| t.id.as_str())
        .collect();
    let selection_str = if selected.is_empty() {
        "none".to_string()
    } else {
        selected.join(",")
    };

    let menu_str = match &described.menu {
        None => "none".to_string(),
        Some(m) => {
            let target = match &m.target {
                // A terminal's row in the sidebar, the one part a hidden
                // terminal has, and an agent's row there.
                MenuTarget::Terminal {
                    id,
                    part: wall_core::menu::TerminalPart::Row,
                } => format!("row:{id}"),
                MenuTarget::Terminal { id, .. } => format!("terminal:{id}"),
                MenuTarget::Group { id } => format!("group:{id}"),
                MenuTarget::Canvas { .. } => "canvas".to_string(),
                MenuTarget::Agent { target } => format!("agent:{target}"),
            };
            format!("{target} at={:.2},{:.2}", m.at.x, m.at.y)
        }
    };

    let mut lines = Vec::new();
    lines.push(format!(
        "viewport w={vw:.2} h={vh:.2} scale={:.2}",
        described.scale_factor
    ));
    // One set of keys on every platform (`wall_core::chord`); `cmd` is Super off macOS.
    let platform_name = match platform {
        Platform::Mac => "mac",
        Platform::Other => "other",
    };
    let (chord, copy_chord, paste_chord, ctrl_click_menu) = ("cmd", "cmd+c", "cmd+v", true);
    lines.push(format!(
        "platform {platform_name} chord={chord} copy={copy_chord} paste={paste_chord} ctrl_click_menu={ctrl_click_menu}"
    ));
    lines.push(format!(
        "camera x={:.4} y={:.4} zoom={:.4} animating={}",
        cam.x, cam.y, cam.zoom, described.animating
    ));
    lines.push(format!("cursor x={:.2} y={:.2}", cursor.x, cursor.y));
    lines.push(format!("focused {focused}"));
    lines.push(format!("selection {selection_str}"));
    lines.push(format!("menu {menu_str}"));
    lines.push(format!(
        "panels sidebar={} status={} settings={} help={} palette={} grid={}",
        described.panels.sidebar.open,
        described.panels.status_window.open,
        described.panels.settings_panel.open,
        described.panels.help_panel.open,
        described.palette_open,
        described.paper.grid_show,
    ));
    // The wall's own notice (amber, transient), to the end of the line.
    lines.push(format!(
        "notice {}",
        described
            .notice
            .as_deref()
            .map_or_else(|| "none".to_string(), |n| n.replace('\n', " "))
    ));
    // The termd banner (`wall_core::status::notice_for`): its kind, and its text to the
    // end of the line.
    lines.push(match &described.status_notice {
        Some(notice) => format!(
            "termd_notice kind={} dismiss={} text={}",
            notice.kind.as_str(),
            notice.dismiss,
            notice.text.replace('\n', " ")
        ),
        None => "termd_notice none".to_string(),
    });
    let fs_str = match &described.fullscreen_backdrop {
        None => "none".to_string(),
        Some(fb) => format!("{:?}:{}", fb.mode, fb.target).to_ascii_lowercase(),
    };
    lines.push(format!("fullscreen {fs_str}"));

    for t in &described.terminals {
        let sb = cam.to_screen_box(t.body_rect, vw, vh);
        let text_sel = match &t.text_selection {
            None => "none".to_string(),
            Some(sel) if sel.block => {
                format!("block:{}:{}..{}:{}", sel.r0, sel.c0, sel.r1, sel.c1)
            }
            Some(sel) => format!("{}:{}..{}:{}", sel.r0, sel.c0, sel.r1, sel.c1),
        };
        let hold_str = if t.close_hold_progress.is_some() {
            "active"
        } else {
            "none"
        };
        lines.push(format!(
            "terminal {} cols={} rows={} focused={} selected={} z={:.2} rect={:.2},{:.2},{:.2},{:.2} world={:.4},{:.4},{:.4},{:.4} text_sel={text_sel} close_hold={hold_str}",
            t.id,
            t.cols,
            t.rows,
            t.focused,
            t.selected,
            t.z,
            sb.left,
            sb.top,
            sb.right,
            sb.bottom,
            t.body_rect.min_x,
            t.body_rect.min_y,
            t.body_rect.max_x,
            t.body_rect.max_y,
        ));
    }

    for bar in &described.title_bars {
        let sb = cam.to_screen_box(bar.rect, vw, vh);
        lines.push(format!(
            "titlebar {} rect={:.2},{:.2},{:.2},{:.2} text={:?}",
            bar.terminal_id, sb.left, sb.top, sb.right, sb.bottom, bar.text
        ));
    }

    for g in &described.groups {
        let fb = cam.to_screen_box(g.frame_rect, vw, vh);
        let hb = cam.to_screen_box(g.header_rect, vw, vh);
        lines.push(format!(
            "group {} layout={} focused={} rect={:.2},{:.2},{:.2},{:.2} header={:.2},{:.2},{:.2},{:.2} name={:?}",
            g.id,
            g.layout.as_str(),
            g.focused,
            fb.left,
            fb.top,
            fb.right,
            fb.bottom,
            hb.left,
            hb.top,
            hb.right,
            hb.bottom,
            g.name,
        ));
    }

    // The relationships drawn between windows (`wall.graph`; `wall.graph` lists them all).
    for e in &described.graph_edges {
        lines.push(format!(
            "graph_edge {} {}->{} terminals={}->{} count={} points={}{} label={:?}",
            e.kind.as_str(),
            e.from,
            e.to,
            e.from_terminal,
            e.to_terminal,
            e.count,
            e.points.len(),
            if e.faint { " faint" } else { "" },
            e.label.as_deref().unwrap_or(""),
        ));
    }
    for c in &described.clips {
        lines.push(format!(
            "clip {}{}{} z={:.2}",
            c.bar.id,
            if c.bar.pinned { " pinned" } else { "" },
            if c.bar.ghosted { " ghosted" } else { "" },
            c.z,
        ));
    }
    if !described.tie_marks.is_empty() {
        lines.push(format!("tie_marks {}", described.tie_marks.len()));
    }
    for f in &described.message_flights {
        lines.push(format!(
            "message_flight {}->{} terminals={}->{} progress={:.2} alpha={:.2} preview={:?}",
            f.from, f.to, f.from_terminal, f.to_terminal, f.progress, f.alpha, f.preview,
        ));
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wall_core::layout::Size;
    use wall_core::wall::{TerminalAppeared, Wall, WallOptions};

    #[test]
    fn format_where_projects_terminal_and_titlebar_into_logical_screen_pixels() {
        let mut wall = Wall::in_memory(WallOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 2.0,
            ..WallOptions::default()
        });
        wall.terminal_appeared(TerminalAppeared::new("t1", 100, 30));
        // A terminal the wall didn't ask for arrives unfocused.
        wall.run("wall.focus t1");
        wall.run("wall.fit");
        // Settle the camera framing ease.
        for i in 1..=60 {
            wall.tick(1.0 / 60.0, f64::from(i) * 16.67);
        }
        let report = format_where(&wall.frame(), Point::new(800.0, 500.0), Platform::Mac);
        assert!(report.contains("viewport w=1600.00 h=1000.00 scale=2.00"));
        assert!(
            report.contains("platform mac chord=cmd copy=cmd+c paste=cmd+v ctrl_click_menu=true")
        );
        assert!(report.contains("focused t1"));
        assert!(report
            .contains("panels sidebar=false status=false settings=false help=false palette=false"));
        assert!(report.contains("\ntermd_notice none\n"));
        assert!(report.contains("fullscreen none"));
        assert!(report.contains("terminal t1 cols=100 rows=30 focused=true"));
        assert!(report.contains("close_hold=none"));
        assert!(report.contains("titlebar t1 rect="));

        let other_report = format_where(&wall.frame(), Point::new(800.0, 500.0), Platform::Other);
        assert!(other_report
            .contains("platform other chord=cmd copy=cmd+c paste=cmd+v ctrl_click_menu=true"));
    }
}
