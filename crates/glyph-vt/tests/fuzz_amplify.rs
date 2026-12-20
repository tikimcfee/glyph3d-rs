//! Work and memory amplification probes for `glyph_vt` (robustness pass,
//! 2026-12-19): how long one megabyte of hostile-but-valid output keeps a
//! terminal's parser busy, and what it leaves allocated.
//!
//! The default run uses small inputs and only prints. A measurement run:
//!
//! ```text
//! VT_AMP_BYTES=1048576 cargo test --release -p glyph-vt --test fuzz_amplify -- --ignored --nocapture --test-threads 1
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Instant;

use glyph_vt::{Theme, Vt};
use term_cells::Screen;

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn note(delta: isize) {
    let v = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
    PEAK.fetch_max(v, Ordering::Relaxed);
}

// SAFETY: forwards every call to `System` unchanged; bookkeeping is atomics.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: forwarded contract.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            note(l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: forwarded contract.
        unsafe { System.dealloc(p, l) };
        note(-(l.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // SAFETY: forwarded contract.
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            note(n as isize - l.size() as isize);
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

fn budget() -> usize {
    std::env::var("VT_AMP_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64 * 1024)
}

/// Feed `unit` repeated to about `budget()` bytes in 64 KiB reads (as the
/// session worker does), filling after each read; report time and memory.
fn probe(name: &str, cols: u16, rows: u16, prefix: &[u8], unit: &dyn Fn(usize) -> Vec<u8>) {
    let total = budget();
    let mut stream = prefix.to_vec();
    let mut i = 0;
    while stream.len() < total {
        stream.extend_from_slice(&unit(i));
        i += 1;
    }
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let mut vt = Vt::new(cols, rows, &Theme::default());
    let mut screen = Screen::new(cols, rows);
    let t = Instant::now();
    let mut fill_ns = 0u128;
    for chunk in stream.chunks(64 * 1024) {
        vt.feed(chunk);
        let f = Instant::now();
        vt.fill(&mut screen);
        fill_ns += f.elapsed().as_nanos();
    }
    let el = t.elapsed();
    let retained = LIVE.load(Ordering::Relaxed) - base;
    let peak = PEAK.load(Ordering::Relaxed) - base;
    let mb = stream.len() as f64 / (1024.0 * 1024.0);
    println!(
        "{name:<34} {cols}x{rows}: {:>8.1} ms/MiB (fill {:>6.1} ms total) peak {:>7.1} MiB retained {:>7.1} MiB  ({} bytes)",
        el.as_secs_f64() * 1000.0 / mb,
        fill_ns as f64 / 1e6,
        peak as f64 / 1048576.0,
        retained as f64 / 1048576.0,
        stream.len(),
    );
    drop((vt, screen));
}

#[test]
#[ignore = "measurement; prints ms/MiB per probe (run with --ignored)"]
fn amplification_probes() {
    for (cols, rows) in [(80u16, 24u16), (240, 70)] {
        probe("plain ascii (baseline)", cols, rows, b"", &|_| {
            b"the quick brown fox jumps over the lazy dog 0123456789\r\n".to_vec()
        });
        probe("REP 65535", cols, rows, b"", &|_| b"a\x1b[65535b".to_vec());
        probe("REP 65535 wide", cols, rows, b"", &|_| {
            "漢\x1b[65535b".as_bytes().to_vec()
        });
        probe("DECALN", cols, rows, b"", &|_| b"\x1b#8".to_vec());
        probe("ED 2", cols, rows, b"", &|_| b"\x1b[2J".to_vec());
        probe(
            "IL 65535 in region",
            cols,
            rows,
            b"\x1b[2;20r\x1b[3H",
            &|_| b"\x1b[65535L".to_vec(),
        );
        probe("SU 1 full screen", cols, rows, b"", &|_| b"\x1b[S".to_vec());
        probe(
            "DECSTBM + DECSLRM scroll",
            cols,
            rows,
            b"\x1b[?69h\x1b[2;30s\x1b[2;20r",
            &|_| b"\x1b[S".to_vec(),
        );
        probe("combining flood (no 2027)", cols, rows, b"e", &|_| {
            "\u{301}".as_bytes().to_vec()
        });
        probe(
            "combining flood (2027)",
            cols,
            rows,
            b"\x1b[?2027he",
            &|_| "\u{301}".as_bytes().to_vec(),
        );
        probe("distinct clusters", cols, rows, b"", &|i| {
            let base = char::from_u32(0x4e00 + (i as u32 % 20000)).unwrap();
            let mark = char::from_u32(0x300 + (i as u32 / 20000 % 0x70)).unwrap();
            format!("{base}{mark}").into_bytes()
        });
        probe("OSC 8 distinct short URIs", cols, rows, b"", &|i| {
            format!("\x1b]8;;u{i}\x1b\\x").into_bytes()
        });
        probe("OSC 8 distinct 4 KiB URIs", cols, rows, b"", &|i| {
            let mut v = format!("\x1b]8;;u{i}/").into_bytes();
            v.resize(v.len() + 4000, b'p');
            v.extend_from_slice(b"\x1b\\x");
            v
        });
        probe("OSC 4 palette set x256", cols, rows, b"", &|i| {
            format!("\x1b]4;{};#123456\x07", i % 256).into_bytes()
        });
        probe("OSC 0 4 KiB titles", cols, rows, b"", &|i| {
            let mut v = format!("\x1b]0;{i}").into_bytes();
            v.resize(v.len() + 4000, b't');
            v.push(7);
            v
        });
        probe("tab stops HTS + CHT", cols, rows, b"", &|_| {
            b"\x1bH\x1b[65535I".to_vec()
        });
        probe("alt screen toggle", cols, rows, b"", &|_| {
            b"\x1b[?1049h\x1b[?1049l".to_vec()
        });
        probe("resize-free wrap of wide text", cols, rows, b"", &|_| {
            "漢字かな".as_bytes().to_vec()
        });
    }
}

/// Time a captured stream (`VT_AMP_FILE`) at a few sizes, 64 KiB reads with a
/// fill after each, as the session worker feeds it.
#[test]
fn amplification_file() {
    let Ok(path) = std::env::var("VT_AMP_FILE") else {
        return;
    };
    let bytes = std::fs::read(&path).expect("read VT_AMP_FILE");
    for (cols, rows) in [(80u16, 24u16), (240, 70)] {
        let mut vt = Vt::new(cols, rows, &Theme::default());
        let mut screen = Screen::new(cols, rows);
        let t = Instant::now();
        for chunk in bytes.chunks(64 * 1024) {
            vt.feed(chunk);
            vt.fill(&mut screen);
        }
        println!(
            "{path} {cols}x{rows}: {} bytes in {:?} ({} links on screen, {} clusters interned)",
            bytes.len(),
            t.elapsed(),
            screen.hyperlinks.len(),
            screen.clusters.len()
        );
    }
}

/// The interned cluster table only grows: after 65,536 distinct clusters over a
/// terminal's life (no reset clears it), every new cluster renders as its base
/// scalar alone, and every fill pays an O(table) `starts_with` comparison.
#[test]
fn cluster_table_saturation() {
    let n: usize = std::env::var("VT_AMP_CLUSTERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000);
    let theme = Theme::default();
    let (cols, rows) = (240u16, 70u16);
    let base = LIVE.load(Ordering::Relaxed);
    let mut vt = Vt::new(cols, rows, &theme);
    let mut screen = Screen::new(cols, rows);
    let mut fed = 0usize;
    let mut buf = String::new();
    for i in 0..n {
        let b = char::from_u32(0x4e00 + (i as u32 % 20_000)).unwrap();
        let m = char::from_u32(0x300 + (i as u32 / 20_000 % 0x70)).unwrap();
        buf.push(b);
        buf.push(m);
        if buf.len() > 30_000 {
            fed += buf.len();
            vt.feed(buf.as_bytes());
            vt.fill(&mut screen);
            buf.clear();
        }
    }
    fed += buf.len();
    vt.feed(buf.as_bytes());
    vt.feed(b"\x1bc"); // RIS: a full reset
    vt.fill(&mut screen);
    let retained = LIVE.load(Ordering::Relaxed) - base;
    // Time a small update + fill.
    let t = Instant::now();
    for _ in 0..1000 {
        vt.feed(b"x");
        vt.fill(&mut screen);
    }
    let per_fill = t.elapsed() / 1000;
    // A cluster never seen before.
    vt.feed("\x1b[H\x1b[2Jq\u{30a}\u{30b}".as_bytes());
    vt.fill(&mut screen);
    let shown = screen.content_str(&screen.row(0)[0]).into_owned();
    println!(
        "{n} distinct clusters ({fed} bytes) then RIS: screen.clusters {} retained {:.1} MiB, \
         feed+fill of 1 byte {per_fill:?}, new cluster renders as {shown:?}",
        screen.clusters.len(),
        retained as f64 / 1048576.0,
    );
}

/// Live `OSC 8` links at the hard limit (4,096 distinct URIs of ~4 KiB, each
/// on one visible cell): what a `Vt` + `Screen` retain, and what one
/// one-byte update + fill costs once they are on screen.
#[test]
fn live_hyperlinks_at_limit() {
    let n: usize = std::env::var("VT_AMP_LINKS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64);
    let (cols, rows) = (240u16, 70u16);
    let base = LIVE.load(Ordering::Relaxed);
    let mut vt = Vt::new(cols, rows, &Theme::default());
    let mut screen = Screen::new(cols, rows);
    let t = Instant::now();
    let mut fed = 0usize;
    for i in 0..n {
        let mut v = format!("\x1b]8;;https://h/{i}/").into_bytes();
        v.resize(v.len() + 4000, b'p');
        v.extend_from_slice(b"\x1b\\x\x1b]8;;\x1b\\");
        fed += v.len();
        vt.feed(&v);
    }
    vt.fill(&mut screen);
    let feed_time = t.elapsed();
    let retained = LIVE.load(Ordering::Relaxed) - base;
    let t = Instant::now();
    for _ in 0..20 {
        vt.feed(b"\x1b[70;240Hy");
        vt.fill(&mut screen);
    }
    let per = t.elapsed() / 20;
    println!(
        "{n} live links ({fed} bytes) fed+filled in {feed_time:?}: screen.hyperlinks {}, \
         retained {:.1} MiB, one-byte feed+fill {per:?}",
        screen.hyperlinks.len(),
        retained as f64 / 1048576.0
    );
}
