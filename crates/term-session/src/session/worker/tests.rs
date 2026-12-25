//! Shared test harness and unit tests for [`super::SessionWorker`].

mod gap;
mod publish;
mod resize_sync;

use super::{SessionWorker, WorkerStart};
use crate::coalesce::CoalescePolicy;
use crate::conn::PanelConnState;
use crate::inbox::SessionInbox;
use crate::screen_text;
use crate::session::types::SessionShared;
use glyph_vt::{Theme, Vt};
use std::sync::{Arc, Weak};
use termd_client::{Event, Modes as WireModes, Role, StateEvent, StateYou};

/// A live 80x24 worker that nothing feeds: no hub, and an inbox of its own.
fn live_worker(shared: &Arc<SessionShared>, role: Role) -> SessionWorker {
    let theme = Theme::default();
    SessionWorker::new(WorkerStart {
        handle: 1,
        session_id: "t".to_owned(),
        cols: 80,
        rows: 24,
        role,
        transient_own: false,
        lease: None,
        was_durable_owner: false,
        created_at: None,
        conn_state: PanelConnState::Live {
            instance: "inst".into(),
            generation: 1,
        },
        panel_visible: true,
        state_events_active: true,
        cells_mode: false,
        vt: Vt::new(80, 24, &theme),
        theme,
        policy: CoalescePolicy::default(),
        inbox: Arc::new(SessionInbox::new(4096)),
        shared: Arc::clone(shared),
        hub_weak: Weak::new(),
        wake: Arc::new(|| {}),
    })
}

fn live_cells_worker(shared: &Arc<SessionShared>) -> SessionWorker {
    let mut worker = live_worker(shared, Role::Own);
    worker.cells.active = true;
    worker
}

fn row0(worker: &mut SessionWorker) -> String {
    worker.publish(false, false, true);
    screen_text::row_text(&worker.working_screen, 0)
}

fn raw_output(text: &str) -> Event {
    Event::Output {
        handle: 1,
        seq: 0,
        bytes: text.as_bytes().to_vec(),
    }
}

fn raw_repaint(text: &str) -> Event {
    Event::Repaint {
        handle: 1,
        seq: 0,
        cols: 80,
        rows: 24,
        view: false,
        bytes: text.as_bytes().to_vec(),
    }
}

/// The payload of a screen frame whose first row starts with `ch`.
fn cells_payload(frame_id: u64, flags: u32, ch: char) -> Vec<u8> {
    use termd_client::cells::{
        cells_flags, encode_cells_payload, CellsFrame, CellsHeader, WireCell, WireCursorShape,
        WireRow, WireStyle, CELLS_FORMAT_VER,
    };
    let view = flags & cells_flags::VIEW != 0;
    encode_cells_payload(&CellsFrame {
        header: CellsHeader {
            seq: frame_id,
            frame_id,
            cols: 80,
            rows: 24,
            flags,
            cursor_col: 0,
            cursor_row: 0,
            cursor_flags: CellsHeader::pack_cursor_flags(
                !view,
                false,
                false,
                WireCursorShape::Block,
                false,
            ),
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: 1,
        },
        scroll: None,
        colors: None,
        styles: vec![WireStyle::DEFAULT],
        rows: vec![WireRow {
            row_y: 0,
            flags: 0,
            cells: vec![WireCell {
                content: u32::from(ch),
                style_idx: 0,
                width: 1,
            }],
        }],
        clusters: Vec::new(),
        hyperlinks: None,
    })
    .expect("a valid frame")
}

/// Encodes a `CELLS` frame at `(cols, rows)` whose first row contains `text`.
fn cells_payload_sized(frame_id: u64, flags: u32, cols: u16, rows: u16, text: &str) -> Vec<u8> {
    use termd_client::cells::{
        cells_flags, encode_cells_payload, CellsFrame, CellsHeader, WireCell, WireCursorShape,
        WireRow, WireStyle, CELLS_FORMAT_VER,
    };
    let view = flags & cells_flags::VIEW != 0;
    let row_cells: Vec<WireCell> = text
        .chars()
        .map(|ch| WireCell {
            content: u32::from(ch),
            style_idx: 0,
            width: 1,
        })
        .collect();
    let rows_vec = if row_cells.is_empty() {
        Vec::new()
    } else {
        vec![WireRow {
            row_y: 0,
            flags: 0,
            cells: row_cells,
        }]
    };
    encode_cells_payload(&CellsFrame {
        header: CellsHeader {
            seq: frame_id * 10,
            frame_id,
            cols,
            rows,
            flags,
            cursor_col: 0,
            cursor_row: 0,
            cursor_flags: CellsHeader::pack_cursor_flags(
                !view,
                false,
                false,
                WireCursorShape::Block,
                false,
            ),
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: rows_vec.len() as u16,
        },
        scroll: None,
        colors: None,
        styles: vec![WireStyle::DEFAULT],
        rows: rows_vec,
        clusters: Vec::new(),
        hyperlinks: None,
    })
    .expect("a valid sized frame")
}

fn state_event_sized(ver: u64, cols: u16, rows: u16) -> StateEvent {
    StateEvent {
        ver,
        generation: 1,
        created_at: 0,
        cols,
        rows,
        modes: WireModes::default(),
        title: String::new(),
        pwd: String::new(),
        owner: None,
        last_writer: None,
        you: StateYou {
            conn: 1,
            role: Role::Own,
            transient: false,
            lease: None,
            viewport: None,
            suspended: false,
        },
        reason: None,
    }
}
