//! What one terminal's frame stream can make its neighbours on a `SessionHub` wait for, against
//! a scripted mock daemon (sockets in short private `/tmp/g3d-cf-*` dirs).
//!
//! This failed before the router stopped waiting on a session's inbox (2026-12-19): a terminal
//! on the same hub got no frame for the 3 s the test waited. `cells_stash.rs` holds the other
//! regression of that pass in a binary of its own.

#[path = "support/mock_hub.rs"]
mod mock_hub;

use mock_hub::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use term_session::Role;
use termd_client::cells::encode_cells;

/// One terminal whose frames cost more to apply than they take to arrive (here a 136-byte FULL
/// that resizes the grid to 2 Mi cells, ~15 ms each in release) fills its 2 MiB inbox; the router
/// then blocks in `SessionInbox::push`, so every other terminal on the hub stops updating, while
/// the reader thread keeps reading the socket into the unbounded `mpsc` channel between it and
/// the router (so the daemon never sees backpressure and the heap grows by whatever it sends).
#[test]
fn a_slow_terminal_does_not_freeze_the_others_on_its_hub() {
    let scratch = Scratch::new("hol");
    let pending = Mock::start(scratch.sock());
    let wake = Arc::new(Wake::default());
    let hub = hub(scratch.sock(), &wake, Duration::from_secs(10));
    let (mock, handles) = pending.connected();
    let mut heavy = hub
        .attach_with_role("heavy", Role::Attach, None, 0)
        .expect("attach heavy");
    let heavy_h = handles.recv_timeout(WAIT).unwrap();
    make_live(&mock, &wake, &mut heavy, heavy_h);
    let mut other = hub
        .attach_with_role("other", Role::Attach, None, 0)
        .expect("attach other");
    let other_h = handles.recv_timeout(WAIT).unwrap();
    make_live(&mock, &wake, &mut other, other_h);

    // ~2.2 MB of tiny FULL frames alternating between two 2 Mi-cell shapes.
    for i in 0..16_000u64 {
        let dims = if i % 2 == 0 { (4096, 512) } else { (512, 4096) };
        mock.send(&encode_cells(heavy_h, &frame_with(1, i + 10, dims, &[])).unwrap());
    }
    // 32 MiB more for the heavy terminal, all of it ahead of the other terminal's frame.
    let row = "y".repeat(80);
    let rows: Vec<(u16, String)> = (0..24).map(|y| (y, row.clone())).collect();
    for i in 0..2000u64 {
        mock.send(&encode_cells(heavy_h, &frame_with(1, 20_000 + i, (80, 24), &rows)).unwrap());
    }
    let t0 = Instant::now();
    mock.send(&encode_cells(other_h, &frame_with(2, 2, (80, 24), &[(0, "moved".into())])).unwrap());
    let shown = wake.wait_until(Duration::from_secs(3), || row0(&mut other) == "moved");
    eprintln!("other terminal updated: {shown} after {:?}", t0.elapsed());
    // Leave the backlog behind: joining the heavy worker would take minutes.
    std::mem::forget(heavy);
    std::mem::forget(other);
    std::mem::forget(hub);
    std::mem::forget(mock);
    assert!(
        shown,
        "another terminal on the hub stayed frozen behind the slow one"
    );
}
