//! Damage and custom cursors through the public `WaylandHost`, driven by a real client
//! ([`ShmClient`]) over the Unix socket: what `ShmFrame::damage` says after precise, unbounded and
//! coalesced commits, and what `CursorSurface` carries.
use super::host::{start, wait_for, Dir};
use crate::linux::test_client::{ClientEvent, ShmClient};
use crate::{DamageRect, ShmFrame, SurfaceKey, WaylandCommand, WaylandEvent};

const W: i32 = 64;
const H: i32 = 32;

fn pixels(changed_rows: std::ops::Range<i32>, v: u8) -> Vec<u8> {
    (0..H)
        .flat_map(|y| {
            let b = if changed_rows.contains(&y) { v } else { 0x10 };
            (0..W).flat_map(move |_| [b, b, b, 0xff])
        })
        .collect()
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> DamageRect {
    DamageRect {
        x,
        y,
        width,
        height,
    }
}

/// A connected client whose toplevel is announced, configured and acked.
fn setup(
    tag: &str,
) -> (
    Dir,
    crate::WaylandHost,
    std::sync::mpsc::Receiver<()>,
    ShmClient,
) {
    let dir = Dir::new(tag);
    let (host, woke) = start(&dir, &format!("wayland-{tag}"));
    let mut c = ShmClient::connect(host.socket_path(), "damage", "org.glyph.damage");
    let evs = c.wait_for(|e| e.iter().any(|e| matches!(e, ClientEvent::Configure { .. })));
    let Some(ClientEvent::Configure { serial, .. }) = evs
        .iter()
        .find(|e| matches!(e, ClientEvent::Configure { .. }))
    else {
        unreachable!()
    };
    c.ack_configure(*serial);
    (dir, host, woke, c)
}

fn frames(evs: &[WaylandEvent]) -> Vec<(SurfaceKey, &ShmFrame)> {
    evs.iter()
        .filter_map(|e| match e {
            WaylandEvent::CommitShm { surface, frame } => Some((*surface, frame)),
            _ => None,
        })
        .collect()
}

/// Commit, round-trip, and drain until the host has `n` more frames.
fn next_frames(
    host: &crate::WaylandHost,
    woke: &std::sync::mpsc::Receiver<()>,
    n: usize,
) -> Vec<WaylandEvent> {
    wait_for(host, woke, |e| frames(e).len() >= n)
}

#[test]
fn precise_and_unbounded_damage_reach_the_host_narrowed() {
    let (_dir, host, woke, mut c) = setup("dmg-precise");
    c.commit_frame(W, H, &pixels(0..0, 0), &[(0, 0, W, H)]);
    let evs = next_frames(&host, &woke, 1);
    let first = frames(&evs);
    assert_eq!(
        first[0].1.damage,
        vec![rect(0, 0, 64, 32)],
        "first frame is full"
    );

    // Precise buffer damage passes through in buffer px.
    c.commit_frame(W, H, &pixels(4..10, 0x80), &[(8, 4, 10, 6)]);
    let evs = next_frames(&host, &woke, 1);
    assert_eq!(frames(&evs)[0].1.damage, vec![rect(8, 4, 10, 6)]);

    // INT32_MAX damage: narrowed by row hashes to the rows that changed (12..14 now differ,
    // 4..10 went back to the background).
    c.commit_frame(W, H, &pixels(12..14, 0x80), &[(0, 0, i32::MAX, i32::MAX)]);
    let evs = next_frames(&host, &woke, 1);
    assert_eq!(
        frames(&evs)[0].1.damage,
        vec![rect(0, 4, 64, 6), rect(0, 12, 64, 2)]
    );

    // No damage request on a new buffer: full (then narrowed; nothing changed here).
    c.commit_frame(W, H, &pixels(12..14, 0x80), &[]);
    let evs = next_frames(&host, &woke, 1);
    assert!(frames(&evs)[0].1.damage.is_empty(), "identical bytes");
}

/// A round trip returns once the server processed our requests, but the pass that did so pushes
/// its events to the host queue after flushing the reply: a second round trip is handled by a
/// later pass, so everything the first one queued is in the host queue by then.
fn settle(c: &mut ShmClient) {
    let _ = c.roundtrip();
    let _ = c.roundtrip();
}

#[test]
fn damage_of_frames_the_host_never_drained_is_unioned() {
    let (_dir, host, woke, mut c) = setup("dmg-union");
    c.commit_frame(W, H, &pixels(0..0, 0), &[(0, 0, W, H)]);
    let _ = next_frames(&host, &woke, 1);

    // Across server passes (round trip in between): the host's event queue coalesces them.
    c.commit_frame(W, H, &pixels(0..0, 0), &[(0, 0, 4, 4)]);
    let _ = c.roundtrip();
    c.commit_frame(W, H, &pixels(0..0, 0), &[(20, 20, 4, 4)]);
    settle(&mut c);
    let evs = host.drain_events();
    let got = frames(&evs);
    assert_eq!(got.len(), 1, "coalesced to the latest frame: {evs:?}");
    let mut d = got[0].1.damage.clone();
    d.sort_by_key(|r| (r.y, r.x));
    assert_eq!(d, vec![rect(0, 0, 4, 4), rect(20, 20, 4, 4)]);

    // Within one server pass (one write): the compositor's superseded buffer.
    c.commit_frame(W, H, &pixels(0..0, 0), &[(1, 1, 2, 2)]);
    c.commit_frame(W, H, &pixels(0..0, 0), &[(30, 10, 2, 2)]);
    settle(&mut c);
    let evs = host.drain_events();
    let got = frames(&evs);
    assert_eq!(got.len(), 1, "{evs:?}");
    let mut d = got[0].1.damage.clone();
    d.sort_by_key(|r| (r.y, r.x));
    assert_eq!(d, vec![rect(1, 1, 2, 2), rect(30, 10, 2, 2)]);

    // A resize in between collapses to a full frame of the new size.
    c.commit_frame(W, H, &pixels(0..0, 0), &[(1, 1, 2, 2)]);
    let _ = c.roundtrip();
    c.commit_frame(32, 16, &vec![0x20; 32 * 16 * 4], &[(0, 0, 1, 1)]);
    settle(&mut c);
    let evs = host.drain_events();
    assert_eq!(frames(&evs)[0].1.damage, vec![rect(0, 0, 32, 16)]);
    drop(woke);
}

#[test]
fn custom_cursor_surface_and_hidden_cursor_reach_the_host() {
    let (_dir, host, woke, mut c) = setup("cursor");
    c.commit_frame(W, H, &pixels(0..0, 0), &[(0, 0, W, H)]);
    let evs = next_frames(&host, &woke, 1);
    let (top, _) = frames(&evs)[0];
    host.send(WaylandCommand::PointerEnter {
        surface: top,
        x: 3.0,
        y: 4.0,
    });
    let evs = c.wait_for(|e| {
        e.iter()
            .any(|e| matches!(e, ClientEvent::PointerEnter { .. }))
    });
    let Some(ClientEvent::PointerEnter { serial }) = evs
        .iter()
        .find(|e| matches!(e, ClientEvent::PointerEnter { .. }))
    else {
        unreachable!()
    };
    let serial = *serial;

    let img = vec![0xAB; 8 * 6 * 4];
    c.set_cursor(serial, Some((8, 6, &img)), (2, 3));
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CursorSurface { .. }))
    });
    let cursor = evs
        .iter()
        .find_map(|e| match e {
            WaylandEvent::CursorSurface { hotspot, frame, .. } => Some((*hotspot, frame.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(cursor.0, (2, 3));
    let frame = cursor.1.expect("cursor image");
    assert_eq!((frame.width, frame.height), (8, 6));
    assert_eq!(frame.data, img);

    c.set_cursor(serial, None, (0, 0));
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CursorSurface { frame: None, .. }))
    });
    assert!(evs
        .iter()
        .all(|e| !matches!(e, WaylandEvent::CommitShm { .. })));
}
