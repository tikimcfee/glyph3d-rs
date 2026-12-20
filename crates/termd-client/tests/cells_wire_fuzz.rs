//! Deterministic fuzz of the two decoders a `CELLS` frame crosses before it reaches a session:
//! `FrameDecoder` (the socket reader's framing, `termd_client::frame`) and `decode_cells`
//! (`termd_client::cells`, i.e. `g3d-wire` as this workspace pins it).
//!
//! Per input: no panic (`catch_unwind`, every distinct site reported once), a wall-clock budget,
//! and a counting allocator that bounds what an input may make the decoder allocate against the
//! bytes it actually received. An accepted `CELLS` payload must re-encode byte-for-byte and must
//! satisfy, by an independent check written here, every bound `term-session`'s apply indexes by.
//!
//! The default run is small; a long run:
//! `CELLS_WIRE_FUZZ_ITERS=5000000 cargo test --release -p termd-client --test cells_wire_fuzz -- --nocapture`.

#[path = "support/cells_gen.rs"]
mod cells_gen;

use cells_gen::{env_u64, gen_frame, mutate, Rng};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};
use termd_client::cells::{
    cells_flags, decode_cells, encode_cells_payload, CellsFrame, CELLS_CLUSTER_BASE,
};
use termd_client::frame::{self, FrameDecoder, FrameError, HEADER_LEN};

/// Per-thread live and peak heap bytes (tests in this binary run on several threads).
struct Counting;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn note(delta: isize) {
    let _ = LIVE.try_with(|l| {
        let v = l.get() + delta;
        l.set(v);
        let _ = PEAK.try_with(|p| {
            if v > p.get() {
                p.set(v);
            }
        });
    });
}

// SAFETY: every method forwards to `System` with the caller's arguments unchanged and only
// adds bookkeeping, so `System`'s guarantees carry over.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note(layout.size() as isize);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            note(layout.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        unsafe { System.dealloc(ptr, layout) };
        note(-(layout.size() as isize));
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            note(new_size as isize - layout.size() as isize);
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Runs `f`, returning its result and the most heap it held above what was live at the start.
fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let start = LIVE.with(Cell::get);
    PEAK.with(|p| p.set(start));
    let out = f();
    let peak = PEAK.with(Cell::get);
    (out, (peak - start).max(0) as usize)
}

/// Every bound `term-session::cells` indexes by, checked without the codec's own validator.
fn check_accepted(f: &CellsFrame) -> Result<(), String> {
    let h = &f.header;
    if h.cols == 0 || h.rows == 0 || h.cols > 4096 || h.rows > 4096 {
        return Err(format!("dims {}x{}", h.cols, h.rows));
    }
    if h.is_full() && h.frame_id != 1 {
        return Err("FULL with frame_id != 1".into());
    }
    if h.frame_id == 0 {
        return Err("frame_id 0".into());
    }
    if !h.is_view() && (h.cursor_col >= h.cols || h.cursor_row >= h.rows) {
        return Err("cursor out of bounds".into());
    }
    if h.is_full() && f.scroll.is_some() {
        return Err("FULL with a scroll shift".into());
    }
    if let Some(s) = f.scroll {
        let span = i32::from(s.bottom) - i32::from(s.top);
        if s.top >= s.bottom
            || s.bottom > h.rows
            || s.delta == 0
            || i32::from(s.delta).abs() >= span
        {
            return Err(format!("scroll {s:?} for rows {}", h.rows));
        }
    }
    if usize::from(h.dirty_row_count) != f.rows.len() {
        return Err("dirty_row_count mismatch".into());
    }
    let mut prev_y: Option<u16> = None;
    for r in &f.rows {
        if r.row_y >= h.rows || prev_y.is_some_and(|p| p >= r.row_y) {
            return Err(format!("row_y {} order/bounds", r.row_y));
        }
        prev_y = Some(r.row_y);
        if r.cells.len() > usize::from(h.cols) {
            return Err(format!("{} cells > cols {}", r.cells.len(), h.cols));
        }
        let mut want_tail = false;
        for c in &r.cells {
            if usize::from(c.style_idx) >= f.styles.len() {
                return Err("style index".into());
            }
            if c.content >= CELLS_CLUSTER_BASE
                && (c.content - CELLS_CLUSTER_BASE) as usize >= f.clusters.len()
            {
                return Err("cluster index".into());
            }
            if c.content != 0 && c.content < CELLS_CLUSTER_BASE {
                match char::from_u32(c.content) {
                    Some(ch) if !ch.is_control() => {}
                    _ => return Err(format!("scalar {:#x}", c.content)),
                }
            }
            match (want_tail, c.width) {
                (true, 0) if c.content == 0 => want_tail = false,
                (false, 1) => {}
                (false, 2) => want_tail = true,
                _ => return Err("wide pairing".into()),
            }
        }
        if want_tail {
            return Err("wide head without tail".into());
        }
    }
    for c in &f.clusters {
        if c.is_empty() || c.len() > 1024 || c.chars().any(char::is_control) {
            return Err("cluster text".into());
        }
    }
    if let Some(l) = &f.hyperlinks {
        let mut prev: Option<(u16, u16)> = None;
        for sp in &l.spans {
            if sp.row >= h.rows || sp.start_col >= sp.end_col || sp.end_col > h.cols {
                return Err("span bounds".into());
            }
            if usize::from(sp.uri_idx) >= l.uris.len() {
                return Err("uri index".into());
            }
            if prev.is_some_and(|(pr, pe)| (sp.row, sp.start_col) < (pr, pe)) {
                return Err("spans unsorted/overlapping".into());
            }
            if !f.rows.iter().any(|r| r.row_y == sp.row) {
                return Err("span on a clean row".into());
            }
            prev = Some((sp.row, sp.end_col));
        }
    }
    Ok(())
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "<non-string panic>".into())
}

const DIMS: &[(u16, u16)] = &[
    (1, 1),
    (2, 3),
    (80, 24),
    (17, 5),
    (4096, 1),
    (1, 4096),
    (300, 2),
];

/// Allowed decode heap: the decoded structure is at most a small multiple of the wire bytes
/// (a 3-byte cluster becomes a 24-byte `String` plus its heap; an 8-byte empty row a 32-byte
/// `WireRow`).
fn alloc_cap(len: usize) -> usize {
    16 * len + 4096
}

#[test]
fn fuzz_decode_cells_bounded_and_canonical() {
    let iters = env_u64("CELLS_WIRE_FUZZ_ITERS", 20_000);
    let seed = env_u64("CELLS_WIRE_FUZZ_SEED", 0xc311_5eed);
    let budget = Duration::from_secs(env_u64("CELLS_WIRE_FUZZ_SECS", 240));
    let mut rng = Rng::new(seed);
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let start = Instant::now();
    let mut failures: Vec<String> = Vec::new();
    let (mut accepted, mut ran, mut max_ratio, mut max_alloc) = (0u64, 0u64, 0f64, 0usize);
    let mut slowest = Duration::ZERO;
    let mut donor: Vec<u8> = Vec::new();
    for i in 0..iters {
        if start.elapsed() > budget {
            break;
        }
        ran += 1;
        let (cols, rows) = *rng.pick(DIMS);
        let full = rng.chance(1, 2);
        let id = if full { 1 } else { rng.range(1, 1 << 40) };
        let seq = rng.next();
        let f = gen_frame(&mut rng, cols, rows, full, id, seq);
        let mut buf = encode_cells_payload(&f).expect("generator makes valid frames");
        match i % 8 {
            0 => {}
            1 => {
                // Pure random bytes, sometimes behind a valid 32-byte header.
                let n = rng.below(512) as usize;
                if rng.chance(1, 2) {
                    buf.truncate(32);
                    let fl = (rng.next() as u32) & cells_flags::KNOWN_MASK;
                    buf[20..24].copy_from_slice(&fl.to_le_bytes());
                } else {
                    buf.clear();
                }
                buf.extend((0..n).map(|_| rng.next() as u8));
            }
            _ => mutate(&mut rng, &mut buf, &donor),
        }
        let t0 = Instant::now();
        let res = catch_unwind(AssertUnwindSafe(|| measure(|| decode_cells(&buf))));
        let dt = t0.elapsed();
        slowest = slowest.max(dt);
        let msg = match res {
            Err(p) => Some(format!("PANIC {}", panic_text(&*p))),
            Ok((out, used)) => {
                max_alloc = max_alloc.max(used);
                if !buf.is_empty() {
                    max_ratio = max_ratio.max(used as f64 / buf.len() as f64);
                }
                if used > alloc_cap(buf.len()) {
                    Some(format!("decode of {} B held {used} B of heap", buf.len()))
                // A bound on a hang, not on speed (slowest measured: 12.8 ms in release).
                } else if dt > Duration::from_secs(10) {
                    Some(format!("decode of {} B took {dt:?}", buf.len()))
                } else {
                    match out {
                        Err(_) => None,
                        Ok(frame) => {
                            accepted += 1;
                            if i % 8 == 0 {
                                donor.clone_from(&buf);
                            }
                            match (check_accepted(&frame), encode_cells_payload(&frame)) {
                                (Err(e), _) => Some(format!("accepted an unsafe frame: {e}")),
                                (_, Err(e)) => Some(format!("accepted frame fails encode: {e}")),
                                (_, Ok(re)) if re != buf => {
                                    Some("accepted frame is not canonical".to_owned())
                                }
                                _ => None,
                            }
                        }
                    }
                }
            }
        };
        if let Some(m) = msg {
            let key: String = m.chars().filter(|c| !c.is_ascii_digit()).take(60).collect();
            if !failures.contains(&key) {
                eprintln!("decode_cells fuzz failure (seed {seed:#x}, iter {i}): {m}");
                eprintln!(
                    "  input ({} B): {:02x?}",
                    buf.len(),
                    &buf[..buf.len().min(256)]
                );
                failures.push(key);
            }
        }
    }
    std::panic::set_hook(prev_hook);
    eprintln!(
        "decode_cells fuzz: seed {seed:#x}, {ran} inputs, {accepted} accepted, max decode heap \
         {max_alloc} B, max heap/byte {max_ratio:.2}, slowest {slowest:?}, {} distinct failures",
        failures.len()
    );
    assert!(
        accepted > 0,
        "nothing was accepted: the harness compared nothing"
    );
    assert!(failures.is_empty(), "{} distinct failures", failures.len());
}

/// A stream of frames, fed in random chunks: every complete frame comes out intact, and the
/// decoder never holds much more heap than the bytes it was fed.
#[test]
fn fuzz_frame_decoder_chunking_and_declared_lengths() {
    let iters = env_u64("FRAME_FUZZ_ITERS", 3_000);
    let seed = env_u64("FRAME_FUZZ_SEED", 0xf7a3_e5ed);
    let budget = Duration::from_secs(env_u64("FRAME_FUZZ_SECS", 240));
    let mut rng = Rng::new(seed);
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let start = Instant::now();
    let mut failures: Vec<String> = Vec::new();
    let (mut ran, mut frames_out, mut worst_ratio) = (0u64, 0u64, 0f64);
    for i in 0..iters {
        if start.elapsed() > budget {
            break;
        }
        ran += 1;
        let max_frame = match rng.below(4) {
            0 => frame::DEFAULT_MAX_FRAME,
            1 => 64,
            2 => usize::MAX,
            _ => rng.range(8, 1 << 20) as usize,
        };
        // Valid frames, then maybe a corrupt tail.
        let mut stream = Vec::new();
        let mut sent = Vec::new();
        for _ in 0..rng.below(8) {
            let n = if rng.chance(1, 20) {
                rng.below(200_000) as usize
            } else {
                rng.below(300) as usize
            };
            if n > max_frame {
                break;
            }
            let ty = (rng.next() as u8) | if rng.chance(1, 2) { 0x80 } else { 0 };
            let payload: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            let stream_id = rng.next() as u32;
            stream.extend_from_slice(&frame::encode(ty, stream_id, &payload));
            sent.push((ty, stream_id, payload));
        }
        let tail = rng.below(6);
        match tail {
            0 => {
                // A header that declares a huge payload, then nothing.
                let len: u32 = *rng.pick(&[u32::MAX, u32::MAX - 1, 0x7fff_ffff, (16 << 20) + 8]);
                stream.extend_from_slice(&len.to_le_bytes());
                stream.extend_from_slice(&[0x86, 0, 0, 0, 1, 0, 0, 0]);
            }
            1 => stream.extend_from_slice(&(rng.below(8) as u32).to_le_bytes()),
            2 => stream.extend((0..rng.below(64)).map(|_| rng.next() as u8)),
            _ => {}
        }
        let res = catch_unwind(AssertUnwindSafe(|| {
            measure(|| {
                let mut dec = FrameDecoder::new(max_frame);
                let mut got = Vec::new();
                let mut pos = 0;
                let mut err: Option<FrameError> = None;
                while pos < stream.len() && err.is_none() {
                    let n = (rng.range(1, 70_000) as usize).min(stream.len() - pos);
                    dec.feed(&stream[pos..pos + n]);
                    pos += n;
                    loop {
                        match dec.next_frame() {
                            Ok(Some(f)) => got.push((f.ty, f.stream, f.payload)),
                            Ok(None) => break,
                            Err(e) => {
                                err = Some(e);
                                break;
                            }
                        }
                    }
                }
                (got, err, dec.pending())
            })
        }));
        let msg = match res {
            Err(p) => Some(format!("PANIC {}", panic_text(&*p))),
            Ok(((got, err, _pending), used)) => {
                frames_out += got.len() as u64;
                let ratio = used as f64 / (stream.len().max(1)) as f64;
                worst_ratio = worst_ratio.max(ratio);
                let held_cap = 3 * stream.len() + (1 << 17);
                if got.len() > sent.len() || got[..] != sent[..got.len()] {
                    Some("decoded frames differ from the frames sent".to_owned())
                } else if err.is_none() && tail == 3 && got.len() != sent.len() {
                    Some("a clean stream lost frames".to_owned())
                } else if used > held_cap {
                    Some(format!(
                        "fed {} B (tail {tail}), decoder held {used} B",
                        stream.len()
                    ))
                } else {
                    None
                }
            }
        };
        if let Some(m) = msg {
            let key: String = m.chars().filter(|c| !c.is_ascii_digit()).take(60).collect();
            if !failures.contains(&key) {
                eprintln!("frame decoder fuzz failure (seed {seed:#x}, iter {i}): {m}");
                failures.push(key);
            }
        }
    }
    std::panic::set_hook(prev_hook);
    eprintln!(
        "frame decoder fuzz: seed {seed:#x}, {ran} streams, {frames_out} frames out, worst \
         heap/byte {worst_ratio:.2}, {} distinct failures",
        failures.len()
    );
    assert!(
        frames_out > 0,
        "no frame decoded: the harness compared nothing"
    );
    assert!(failures.is_empty(), "{} distinct failures", failures.len());
}

/// A peer that declares a 4 GiB frame and sends only its header: the decoder waits without
/// reserving anything, and refuses outright when the declared size passes `max_frame`.
#[test]
fn declared_frame_length_reserves_nothing_before_the_bytes_arrive() {
    let mut header = Vec::new();
    header.extend_from_slice(&u32::MAX.to_le_bytes());
    header.extend_from_slice(&[0x86, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(header.len(), HEADER_LEN);
    // `max_frame` as a daemon's WELCOME may set it (`usize::MAX` stands for any huge value).
    let ((res, pending), used) = measure(|| {
        let mut dec = FrameDecoder::new(usize::MAX);
        dec.feed(&header);
        (dec.next_frame(), dec.pending())
    });
    assert_eq!(res, Ok(None));
    assert_eq!(pending, HEADER_LEN);
    assert!(
        used < 4096,
        "a 12-byte header made the decoder hold {used} B"
    );
    let mut dec = FrameDecoder::default();
    dec.feed(&header);
    assert!(matches!(dec.next_frame(), Err(FrameError::TooLarge { .. })));
}
