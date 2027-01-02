//! Fuzzing the codecs that read bytes from another process or host: the remote pixel stream
//! (`read_packet`, `decode_rle4`, and the `RemoteStreamClient` reader end to end over a Unix
//! socket), and the ControlPort NDJSON lines (`decode_request`, `decode_response`).
//!
//! A deterministic xorshift drives each target; the seed is printed. Inputs are pure random
//! bytes and mutations of valid encodings (flip, truncate, splice, repeat, extreme length and
//! count words). Every input runs under `catch_unwind` (a panic hook records the site), against
//! a per-input time budget and an allocation bound (a counting allocator in this binary).
//!
//! `PORT_FUZZ_ITERS` scales the counts (default: a few thousand, well under a second);
//! `PORT_FUZZ_SEED` sets the seed. Long runs:
//! `PORT_FUZZ_ITERS=2000000 cargo test --release -p glyph-port --test fuzz_codecs -- --nocapture --test-threads=1`
use glyph_port::control::{decode_request, decode_response, encode_line, ControlRequest};
use glyph_port::remote::{
    decode_deflate, decode_rle4, decode_tile_batch, encode_deflate, encode_rle4, read_packet,
    write_packet, RemoteStreamClient, RemoteStreamEvent,
};
use glyph_port::{
    ColorSpace, ControlCommand, ControlResponse, FrameEncoding, PixelFormat, RemotePacket,
    SurfaceInput, SurfaceMeta, TileBatch, TileRect, DEFAULT_INFLIGHT_WINDOW_DESKTOP,
    DEFAULT_SCALE_FP8, MAX_RING_DIM, REMOTE_PROTOCOL_VERSION,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Counting;
// Counted per thread: each test here runs on a thread of its own, and a count shared by the
// binary's threads took in what the tests beside it allocated ("an error path kept memory",
// under plain `cargo test`, for memory another test was holding).
thread_local! {
    static CUR: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static PEAK: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}
/// Adds to this thread's live bytes (below zero is possible: memory is freed on any thread).
fn note(delta: isize) {
    // Not while the thread's locals are being torn down.
    let _ = CUR.try_with(|cur| {
        let now = cur.get() + delta;
        cur.set(now);
        let _ = PEAK.try_with(|peak| {
            if now > peak.get() {
                peak.set(now);
            }
        });
    });
}
// SAFETY: forwards every call to `System` unchanged; the counters are side bookkeeping only.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            note(l.size() as isize);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            note(l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(p, l) };
        note(-(l.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            note(new as isize - l.size() as isize);
        }
        q
    }
}
#[global_allocator]
static ALLOC: Counting = Counting;

/// This thread's live bytes.
fn alloc_live() -> isize {
    CUR.with(std::cell::Cell::get)
}
/// This thread's live bytes, with its peak set back to them.
fn alloc_mark() -> isize {
    let now = alloc_live();
    PEAK.with(|peak| peak.set(now));
    now
}
/// How far above `base` this thread's live bytes have been since the last mark.
fn alloc_peak_over(base: isize) -> usize {
    (PEAK.with(std::cell::Cell::get) - base).max(0) as usize
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

thread_local! {
    static PANICS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}
static HOOK: std::sync::Once = std::sync::Once::new();
static ANY_PANIC: AtomicUsize = AtomicUsize::new(0);
static OTHER_THREAD_PANICS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
fn install_hook() {
    HOOK.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let loc = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default();
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            let rec = format!("{loc}: {}", msg.chars().take(160).collect::<String>());
            ANY_PANIC.fetch_add(1, Ordering::Relaxed);
            let name = std::thread::current().name().unwrap_or("").to_string();
            if name.contains("fuzz") || name.starts_with("main") || name.contains("::") {
                PANICS.with(|p| p.borrow_mut().push(rec));
            } else {
                OTHER_THREAD_PANICS
                    .lock()
                    .unwrap()
                    .push(format!("[{name}] {rec}"));
            }
        }));
    });
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| match v.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16).ok(),
            None => v.parse().ok(),
        })
        .unwrap_or(default)
}

/// Results of one target's run.
#[derive(Default)]
struct Report {
    panics: BTreeMap<String, (usize, u64)>,
    slow: Vec<(u64, Duration)>,
    big: Vec<(u64, usize)>,
    oks: usize,
    errs: usize,
}
impl Report {
    fn print_and_check(&self, name: &str, n: u64, t: Duration) {
        println!(
            "{name}: {n} inputs in {t:?} ({} ok, {} err)",
            self.oks, self.errs
        );
        for (p, (k, s)) in &self.panics {
            println!("  PANIC x{k} (first input seed {s:#x}): {p}");
        }
        for (s, d) in self.slow.iter().take(5) {
            println!("  SLOW input {s:#x}: {d:?}");
        }
        for (s, b) in self.big.iter().take(5) {
            println!("  BIG input {s:#x}: peak {} MiB", b >> 20);
        }
        assert!(self.panics.is_empty(), "{name}: panics");
        assert!(self.slow.is_empty(), "{name}: inputs over the time budget");
        assert!(
            self.big.is_empty(),
            "{name}: inputs over the allocation bound"
        );
    }
}

/// Runs `f` on `iters` inputs, each with its own seed derived from `seed`.
fn drive(
    name: &str,
    iters: u64,
    seed: u64,
    alloc_bound: usize,
    mut f: impl FnMut(&mut Rng) -> bool,
) {
    install_hook();
    let mut rep = Report::default();
    let t0 = Instant::now();
    for i in 0..iters {
        let s = seed ^ i.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 1;
        let mut rng = Rng(s);
        let base = alloc_mark();
        let t = Instant::now();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut rng)));
        let el = t.elapsed();
        let peak = alloc_peak_over(base);
        match r {
            Ok(true) => rep.oks += 1,
            Ok(false) => rep.errs += 1,
            Err(_) => {
                let p = PANICS.with(|p| p.borrow_mut().pop()).unwrap_or_default();
                rep.panics.entry(p).or_insert((0, s)).0 += 1;
            }
        }
        if el > Duration::from_millis(250) {
            rep.slow.push((s, el));
        }
        if peak > alloc_bound {
            rep.big.push((s, peak));
        }
    }
    rep.print_and_check(name, iters, t0.elapsed());
}

fn mutate(rng: &mut Rng, b: &mut Vec<u8>) {
    if b.is_empty() {
        b.extend(rng.bytes(5));
    }
    for _ in 0..1 + rng.below(4) {
        let len = b.len().max(1);
        match rng.below(7) {
            0 => {
                let i = rng.below(len);
                if i < b.len() {
                    b[i] ^= 1 << rng.below(8);
                }
            }
            1 => b.truncate(rng.below(len)),
            2 => {
                let (s, e) = (rng.below(len), rng.below(len));
                let (s, e) = (s.min(e).min(b.len()), s.max(e).min(b.len()));
                let piece = b[s..e].to_vec();
                let at = rng.below(b.len() + 1);
                b.splice(at..at, piece);
            }
            3 => {
                let s = rng.below(len);
                let e = (s + 1 + rng.below(16)).min(b.len());
                if s < e {
                    let piece = b[s..e].to_vec();
                    for _ in 0..1 + rng.below(16) {
                        b.extend_from_slice(&piece);
                    }
                }
            }
            4 => {
                // an extreme 32-bit word (length, count or dimension) anywhere
                let i = rng.below(len);
                let v: u32 = [
                    0,
                    1,
                    4,
                    255,
                    4096,
                    4097,
                    0xffff,
                    0x7fff_ffff,
                    u32::MAX,
                    64 << 20,
                ][rng.below(10)];
                let be = rng.chance(1, 2);
                for (k, byte) in (if be { v.to_be_bytes() } else { v.to_le_bytes() })
                    .iter()
                    .enumerate()
                {
                    if i + k < b.len() {
                        b[i + k] = *byte;
                    }
                }
            }
            5 => {
                let i = rng.below(len);
                if i < b.len() {
                    b[i] = [0, 1, 2, 3, 0x7f, 0x80, 0xff, b'{', b'"', b'\n', b'['][rng.below(11)];
                }
            }
            _ => {
                let at = rng.below(b.len() + 1);
                let n = rng.below(24);
                let junk = rng.bytes(n);
                b.splice(at..at, junk);
            }
        }
    }
}

fn pixels(rng: &mut Rng, w: u32, h: u32) -> Vec<u8> {
    let n = (w * h) as usize;
    let mut out = Vec::with_capacity(n * 4);
    let palette: Vec<[u8; 4]> = (0..1 + rng.below(4))
        .map(|_| [rng.next() as u8, rng.next() as u8, rng.next() as u8, 255])
        .collect();
    while out.len() < n * 4 {
        let px = palette[rng.below(palette.len())];
        for _ in 0..1 + rng.below(300) {
            if out.len() < n * 4 {
                out.extend_from_slice(&px);
            }
        }
    }
    out
}

fn valid_packet(rng: &mut Rng) -> RemotePacket {
    match rng.below(10) {
        0 | 1 => {
            let (w, h) = (1 + rng.below(64) as u16, 1 + rng.below(64) as u16);
            let px = pixels(rng, u32::from(w), u32::from(h));
            let mode = rng.below(4);
            let (codec, solid_fill, payload) = match mode {
                0 => (FrameEncoding::Raw, false, px),
                1 => (FrameEncoding::Rle4, false, encode_rle4(&px)),
                2 => (
                    FrameEncoding::Deflate,
                    false,
                    encode_deflate(&px).expect("encode deflate"),
                ),
                _ => (FrameEncoding::Raw, true, px[..4].to_vec()),
            };
            RemotePacket::TileBatch(TileBatch {
                batch_seq: (rng.next() as u32).max(1),
                surface_gen: (rng.next() as u32).max(1),
                layer: if rng.chance(1, 3) {
                    (rng.next() as u32) % 8
                } else {
                    0
                },
                ack_configure: rng.next(),
                surface_w: w,
                surface_h: h,
                scale_fp8: [DEFAULT_SCALE_FP8, 512][rng.below(2)],
                format: [PixelFormat::Rgba8, PixelFormat::Bgra8, PixelFormat::Xrgb8][rng.below(3)],
                color_space: ColorSpace::Srgb,
                full_frame: rng.chance(1, 2),
                premultiplied: rng.chance(1, 2),
                rects: vec![TileRect {
                    x: 0,
                    y: 0,
                    w,
                    h,
                    codec,
                    solid_fill,
                    payload,
                }],
            })
        }
        2 => RemotePacket::Hello {
            version: REMOTE_PROTOCOL_VERSION,
            meta: SurfaceMeta {
                title: "t".repeat(rng.below(64)),
                ..SurfaceMeta::default()
            },
            inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
            max_dim: MAX_RING_DIM,
        },
        3 => RemotePacket::BatchAck {
            last_batch_seq: rng.next() as u32,
            window: rng.chance(1, 2).then(|| 1 + rng.below(4) as u16),
        },
        4 => RemotePacket::Configure {
            serial: rng.next(),
            width: rng.next() as u32,
            height: rng.next() as u32,
            scale_fp8: DEFAULT_SCALE_FP8,
        },
        5 => RemotePacket::Input {
            event: SurfaceInput::PointerMotion {
                x: rng.next() as f32,
                y: 1.5,
                mods: Default::default(),
            },
        },
        6 => RemotePacket::Ping { nonce: rng.next() },
        7 => RemotePacket::Visibility {
            visible: rng.chance(1, 2),
        },
        8 => RemotePacket::SetPace {
            hz: 1 + rng.below(120) as u16,
        },
        _ => RemotePacket::Close,
    }
}

fn packet_stream(rng: &mut Rng) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..1 + rng.below(4) {
        write_packet(&mut out, &valid_packet(rng)).unwrap();
    }
    if rng.chance(9, 10) {
        mutate(rng, &mut out);
    } else {
        let n = rng.below(256);
        out = rng.bytes(n);
    }
    out
}

fn iters(default: u64) -> u64 {
    env_u64("PORT_FUZZ_ITERS", default)
}
fn seed() -> u64 {
    env_u64("PORT_FUZZ_SEED", 0x9047_f022)
}

/// `read_packet` must return an error for any byte string, never panic, and never allocate more
/// than the largest frame it accepts (plus slack) whatever the length words claim.
#[test]
fn fuzz_remote_read_packet() {
    let bound = glyph_port::MAX_REMOTE_PACKET_BYTES + (1 << 20);
    println!("seed {:#x}", seed());
    drive("read_packet", iters(4000), seed(), bound, |rng| {
        let bytes = packet_stream(rng);
        let mut c = Cursor::new(bytes);
        let mut ok = false;
        for _ in 0..8 {
            match read_packet(&mut c) {
                Ok(RemotePacket::TileBatch(batch)) => {
                    ok = true;
                    if let Ok(decoded) = decode_tile_batch(batch, MAX_RING_DIM) {
                        for rect in &decoded.rects {
                            assert_eq!(rect.data.len(), (rect.width * rect.height * 4) as usize);
                        }
                    }
                }
                Ok(_) => ok = true,
                Err(_) => break,
            }
        }
        ok
    });
}

/// `decode_rle4` on arbitrary streams and lengths: an `Ok` is exactly `expected_len` long and
/// the decoder never allocates more than `expected_len` (bounded by the frame cap).
#[test]
fn fuzz_rle4_decode() {
    drive(
        "decode_rle4",
        iters(20000),
        seed() ^ 0x55,
        64 << 20,
        |rng| {
            let (w, h) = (1 + rng.below(32) as u32, 1 + rng.below(32) as u32);
            let px = pixels(rng, w, h);
            let mut enc = encode_rle4(&px);
            let mut expected = px.len();
            match rng.below(4) {
                0 => {}
                1 => mutate(rng, &mut enc),
                2 => {
                    expected = [
                        0,
                        4,
                        expected + 4,
                        expected.saturating_sub(4),
                        usize::MAX & !3,
                        (64 << 20) + 4,
                        1 << 40,
                    ][rng.below(7)]
                }
                _ => {
                    let n = 5 * rng.below(64);
                    enc = rng.bytes(n);
                    expected = 4 * rng.below(4096);
                }
            }
            let base = alloc_live();
            match decode_rle4(&enc, expected) {
                Ok(v) => {
                    assert_eq!(v.len(), expected);
                    if expected == px.len() && enc == encode_rle4(&px) {
                        assert_eq!(v, px);
                    }
                    true
                }
                Err(_) => {
                    assert!(alloc_live() <= base + 4096, "an error path kept memory");
                    false
                }
            }
        },
    );
}

/// `decode_deflate` on mutated and random raw Deflate streams: an `Ok` is exactly `expected_len`
/// bytes and zip-bombs / corrupt streams never exceed the per-input allocation bound.
#[test]
fn fuzz_deflate_decode() {
    drive(
        "decode_deflate",
        iters(4000),
        seed() ^ 0x77,
        64 << 20,
        |rng| {
            let (w, h) = (1 + rng.below(32) as u32, 1 + rng.below(32) as u32);
            let px = pixels(rng, w, h);
            let mut enc = encode_deflate(&px).expect("encode deflate");
            let mut expected = px.len();
            match rng.below(4) {
                0 => {}
                1 => mutate(rng, &mut enc),
                2 => {
                    expected = [
                        0,
                        4,
                        expected + 4,
                        expected.saturating_sub(4),
                        usize::MAX & !3,
                        (64 << 20) + 4,
                    ][rng.below(6)]
                }
                _ => {
                    let n = rng.below(256);
                    enc = rng.bytes(n);
                    expected = 4 * rng.below(4096);
                }
            }
            match decode_deflate(&enc, expected) {
                Ok(v) => {
                    assert_eq!(v.len(), expected);
                    true
                }
                Err(_) => false,
            }
        },
    );
}

fn valid_request(rng: &mut Rng) -> String {
    let cmd = match rng.below(10) {
        0 => ControlCommand::Ping,
        1 => ControlCommand::Snapshot,
        2 => ControlCommand::SpawnTerminal {
            title: Some("x".into()),
            command: Some(vec!["sh".into(), "-c".into(), "true".into()]),
            split: None,
            cwd: None,
        },
        3 => ControlCommand::KillApp {
            pid: rng.next() as u32,
        },
        4 => ControlCommand::PatchConfig {
            patch: serde_json::json!({"theme": {"font_px": 13.5, "colors": [1, 2, 3]}}),
            persist: false,
        },
        5 => ControlCommand::ZoomContent {
            op: glyph_port::ContentZoomOp::Set { px: 20.0 },
            target: glyph_port::ContentZoomTarget::Terminal {
                target: "a/b".into(),
            },
        },
        6 => ControlCommand::SampleFrames {
            reset: true,
            include_raw: false,
        },
        7 => ControlCommand::RenameTerminal {
            label: "é".into(),
            window: None,
            target: Some("g/1".into()),
        },
        8 => ControlCommand::UpsertTemplate {
            template: serde_json::json!({"id": "t", "rows": [{"text": "x"}]}),
        },
        _ => ControlCommand::SetFileViewer {
            open: true,
            path: Some("/x".into()),
            line: Some(3),
        },
    };
    encode_line(&ControlRequest {
        id: rng.next(),
        command: cmd,
    })
    .unwrap()
}

/// ControlPort lines: valid requests mutated, deep nesting, long strings, random bytes. Decoding
/// must not panic, stay fast, and allocate within a small multiple of the line (lines are capped
/// at 1 MiB by the server's reader).
#[test]
fn fuzz_control_lines() {
    drive(
        "control lines",
        iters(1500),
        seed() ^ 0xc0,
        64 << 20,
        |rng| {
            let mut line = valid_request(rng);
            match rng.below(6) {
                0 => {}
                1 | 2 => {
                    let mut b = line.into_bytes();
                    mutate(rng, &mut b);
                    line = String::from_utf8_lossy(&b).into_owned();
                }
                3 => {
                    // deep nesting inside a serde_json::Value field
                    let d = [64, 127, 128, 129, 4000, 100_000][rng.below(6)];
                    line = format!(
                        "{{\"id\":1,\"command\":{{\"type\":\"patch_config\",\"patch\":{}{}}}}}",
                        "[".repeat(d),
                        "]".repeat(d)
                    );
                }
                4 => {
                    let n = rng.below(1 << 20);
                    line = format!("{{\"id\":1,\"command\":{{\"type\":\"rename_terminal\",\"label\":\"{}\"}}}}", "a".repeat(n));
                }
                _ => {
                    let n = rng.below(512);
                    line = String::from_utf8_lossy(&rng.bytes(n)).into_owned()
                }
            }
            let r = decode_request(&line).is_ok();
            let _ = decode_response(&line);
            let resp = encode_line(&ControlResponse::ok(
                1,
                serde_json::Value::String(line.chars().take(64).collect()),
            ))
            .unwrap();
            decode_response(&resp).unwrap();
            r
        },
    );
}

/// The `RemoteStreamClient` reader thread end to end: a hostile peer on a Unix socket writes a
/// mutated packet stream and hangs up. The client must report `Closed` (never panic its reader
/// thread, never hang), and its frames must have exactly `width*height*4` bytes.
#[test]
fn fuzz_remote_stream_client() {
    install_hook();
    let n = iters(300).min(20_000);
    let dir = std::env::temp_dir().join(format!("g3d-pfz-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s");
    let mut panics_before = OTHER_THREAD_PANICS.lock().unwrap().len();
    let (mut closed, mut frames) = (0usize, 0usize);
    let t0 = Instant::now();
    for i in 0..n {
        let mut rng = Rng(seed() ^ i.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 7);
        let _ = std::fs::remove_file(&path);
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let bytes = packet_stream(&mut rng);
        let addr = format!("unix:{}", path.display());
        let client = RemoteStreamClient::connect_background(&addr, Arc::new(|| {})).unwrap();
        let (mut s, _) = l.accept().unwrap();
        // Write on a separate thread so a large packet stream cannot deadlock against macOS's
        // 8 KiB Unix socket buffer while the client reads and writes Acks concurrently.
        let writer = std::thread::spawn(move || {
            let _ = s.write_all(&bytes);
            drop(s);
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut done = false;
        while Instant::now() < deadline && !done {
            match client.recv_event_timeout(Duration::from_millis(200)) {
                Some(RemoteStreamEvent::Closed { .. }) => {
                    closed += 1;
                    done = true;
                }
                Some(RemoteStreamEvent::Batch(batch)) => {
                    frames += 1;
                    for rect in &batch.rects {
                        assert_eq!(rect.data.len(), (rect.width * rect.height * 4) as usize);
                    }
                }
                _ => {}
            }
            if client.is_closed() && !done {
                // drain what is left
                for ev in client.drain_events() {
                    if matches!(ev, RemoteStreamEvent::Closed { .. }) {
                        closed += 1;
                        done = true;
                    }
                }
                if !done {
                    // closed without a Closed event: only allowed after our own shutdown
                    let p = OTHER_THREAD_PANICS.lock().unwrap();
                    assert!(
                        p.len() == panics_before,
                        "reader thread panicked: {:?}",
                        &p[panics_before..]
                    );
                    done = true;
                }
            }
        }
        assert!(
            done,
            "input {i}: client neither closed nor reported Closed within 5 s"
        );
        drop(client);
        let _ = writer.join();
        let p = OTHER_THREAD_PANICS.lock().unwrap();
        assert!(
            p.len() == panics_before,
            "input {i}: thread panicked: {:?}",
            &p[panics_before..]
        );
        panics_before = p.len();
    }
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "remote stream client: {n} peers in {:?}, {closed} closed, {frames} frames",
        t0.elapsed()
    );
}
