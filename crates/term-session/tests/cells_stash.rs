//! What a `g3d-termd` peer can make a `SessionHub` hold for a handle no session owns, against a
//! scripted mock daemon. A counting allocator measures the heap the process holds once the hub's
//! router has provably routed everything sent (a marker frame to a live terminal arrives after
//! the flood).
//!
//! A binary of its own: the measure is the whole process's heap, and the neighbouring test
//! (`cells_flood.rs`) holds 42 MB screens on threads it leaves running, which made this one fail
//! in 4 of 10 plain `cargo test` runs when they shared a process.
//!
//! It failed before the stash for unclaimed handles was bounded (2026-12-19): 31 MB held for a
//! handle nobody subscribed to.

#[path = "support/mock_hub.rs"]
mod mock_hub;

use mock_hub::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use term_session::Role;
use termd_client::cells::encode_cells;

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every method forwards to `System` with the caller's arguments unchanged and only
// adds bookkeeping, so `System`'s guarantees carry over.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size() as isize, Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            LIVE.fetch_add(n as isize - l.size() as isize, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// A subscribe the client gave up on (request timeout) can still be granted by the daemon, which
/// then sends that terminal's frames. No session will ever be installed for the handle, so the
/// hub keeps none of them.
#[test]
fn frames_for_a_timed_out_subscribe_do_not_pile_up_in_the_hub() {
    let scratch = Scratch::new("early");
    let pending = Mock::start(scratch.sock());
    let wake = Arc::new(Wake::default());
    let hub = hub(scratch.sock(), &wake, Duration::from_millis(300));
    let (mock, handles) = pending.connected();
    let mut live = hub
        .attach_with_role("live", Role::Attach, None, 0)
        .expect("attach live");
    let live_h = handles.recv_timeout(WAIT).unwrap();
    make_live(&mock, &wake, &mut live, live_h);

    let slow = hub.attach_with_role("slow", Role::Attach, None, 0);
    assert!(slow.is_err(), "the slow subscribe should time out");
    mock.release_slow.send(()).unwrap();
    let slow_h = handles.recv_timeout(WAIT).unwrap();

    let baseline = LIVE.load(Ordering::Relaxed);
    let row = "x".repeat(80);
    let rows: Vec<(u16, String)> = (0..24).map(|y| (y, row.clone())).collect();
    let mut sent = 0usize;
    for i in 0..2000u64 {
        let bytes = encode_cells(slow_h, &frame_with(i + 1, i + 1, (80, 24), &rows)).unwrap();
        sent += bytes.len();
        mock.send(&bytes);
    }
    // Marker: once the live terminal shows it, the router has routed everything before it.
    mock.send(&encode_cells(live_h, &frame_with(2, 2, (80, 24), &[(0, "after".into())])).unwrap());
    assert!(wake.wait_until(WAIT, || row0(&mut live) == "after"));
    let growth = LIVE.load(Ordering::Relaxed) - baseline;
    eprintln!(
        "sent {sent} B of CELLS for the timed-out handle {slow_h}; the process holds {growth} B more"
    );
    assert!(
        growth < 4 << 20,
        "the hub holds {growth} B for a handle no session owns ({sent} B sent)"
    );
}
