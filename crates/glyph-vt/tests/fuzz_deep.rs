//! Deep, structure-aware fuzz harness for `glyph_vt` (robustness pass,
//! 2026-12-19).
//!
//! Every case is a replayable list of [`Op`]s (feed bytes, resize, fill,
//! theme, drain events, text queries) run against three emulators:
//!
//! - `A` fills one long-lived [`Screen`] incrementally (the renderer's path),
//! - `B` gets the same feeds and fills a fresh [`Screen`] each time (oracle
//!   for A's dirty-row skipping),
//! - `C` gets the same bytes split differently (whole, byte at a time, or
//!   random splits) and fills fresh (oracle for chunk-boundary handling).
//!
//! At each `Fill` the harness checks the invariants a renderer indexes on
//! (sizes, row_gen, wrapped, cluster indices, wide pairing, link spans),
//! the renderer contract (a row whose cells changed got a newer `row_gen`),
//! A == B and B == C. Panics are caught per case (`catch_unwind`) and keyed by
//! source location; each distinct failure is minimised and printed as a Rust
//! literal. A watchdog aborts on a case that runs past its budget, printing
//! the in-flight case; a counting allocator bounds what one case may hold.
//!
//! Defaults keep `cargo test` quick. A real run:
//!
//! ```text
//! VT_FUZZ_ITERS=200000 VT_FUZZ_THREADS=4 timeout 300 \
//!   cargo test --release -p glyph-vt --test fuzz_deep -- --nocapture --test-threads 1
//! ```
//!
//! Env: `VT_FUZZ_ITERS` (cases per target, default 80), `VT_FUZZ_SEED`,
//! `VT_FUZZ_THREADS` (1..=4), `VT_FUZZ_BUDGET_MS` (per-case watchdog, default
//! 20000), `VT_FUZZ_SLOW_MS` (a case slower than this is reported, default
//! 2000), `VT_FUZZ_REPORT_ONLY=1` (print every finding, minimised, and pass: for a long hunt
//! that should list them all; without it any finding fails the test).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell as StdCell;
use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use glyph_vt::{Theme, Vt, VtEvent};
use term_cells::{Screen, CLUSTER_BASE};

// ---------------------------------------------------------------------------
// Counting allocator (per thread, so parallel workers don't mix).
// ---------------------------------------------------------------------------

struct Counting;

thread_local! {
    static LIVE: StdCell<isize> = const { StdCell::new(0) };
    static PEAK: StdCell<isize> = const { StdCell::new(0) };
    static QUIET: StdCell<bool> = const { StdCell::new(false) };
    static LAST_PANIC: StdCell<Option<(&'static str, u32)>> = const { StdCell::new(None) };
}

fn note_alloc(delta: isize) {
    let _ = LIVE.try_with(|live| {
        let v = live.get() + delta;
        live.set(v);
        let _ = PEAK.try_with(|peak| {
            if v > peak.get() {
                peak.set(v);
            }
        });
    });
}

// SAFETY: every method forwards to `System` with the caller's layout and
// pointer unchanged; the bookkeeping touches only const-initialised
// thread-locals (no allocation, no destructor).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded contract.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note_alloc(layout.size() as isize);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded contract.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            note_alloc(layout.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded contract.
        unsafe { System.dealloc(ptr, layout) };
        note_alloc(-(layout.size() as isize));
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded contract.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            note_alloc(new_size as isize - layout.size() as isize);
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn live_bytes() -> isize {
    LIVE.with(StdCell::get)
}

fn reset_peak() {
    let live = live_bytes();
    PEAK.with(|p| p.set(live));
}

fn peak_bytes() -> isize {
    PEAK.with(StdCell::get)
}

fn install_quiet_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let default = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if QUIET.with(StdCell::get) {
                let loc = info.location().map(|l| (l.file(), l.line()));
                // `file()` borrows from the panic; locations of compiled code
                // are 'static in practice. Leak the tiny string once per site.
                let loc = loc.map(|(f, l)| (&*Box::leak(f.to_owned().into_boxed_str()), l));
                LAST_PANIC.with(|p| p.set(loc));
                let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
                    (*s).to_owned()
                } else if let Some(s) = info.payload().downcast_ref::<String>() {
                    s.clone()
                } else {
                    String::from("<non-string panic>")
                };
                PANIC_MSG.with(|m| *m.borrow_mut() = msg);
            } else {
                default(info);
            }
        }));
    });
}

thread_local! {
    static PANIC_MSG: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

// ---------------------------------------------------------------------------
// PRNG: xorshift64* (seeded, printed).
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        if n <= 1 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

// ---------------------------------------------------------------------------
// Cases.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Op {
    Feed(Vec<u8>),
    Resize(u16, u16),
    Fill,
    Theme(u8),
    Drain,
    Query(u16, u16, u16, u16),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Split {
    Whole,
    Bytes,
    Random(u64),
}

#[derive(Clone, Debug)]
struct Case {
    cols: u16,
    rows: u16,
    split: Split,
    ops: Vec<Op>,
}

impl Case {
    fn input_len(&self) -> usize {
        self.ops
            .iter()
            .map(|op| match op {
                Op::Feed(b) => b.len(),
                _ => 0,
            })
            .sum()
    }
    fn max_cells(&self) -> usize {
        let mut m = usize::from(self.cols.max(1)) * usize::from(self.rows.max(1));
        for op in &self.ops {
            if let Op::Resize(c, r) = op {
                m = m.max(usize::from((*c).max(1)) * usize::from((*r).max(1)));
            }
        }
        m
    }
    /// A Rust literal that replays this case (for regression tests).
    fn to_rust(&self) -> String {
        let mut s = format!(
            "Case {{ cols: {}, rows: {}, split: Split::{:?}, ops: vec![\n",
            self.cols, self.rows, self.split
        );
        for op in &self.ops {
            match op {
                Op::Feed(b) => s.push_str(&format!("    Op::Feed(b\"{}\".to_vec()),\n", escape(b))),
                other => s.push_str(&format!("    Op::{other:?},\n")),
            }
        }
        s.push_str("] }");
        s
    }
}

fn escape(bytes: &[u8]) -> String {
    let mut s = String::new();
    for &b in bytes {
        match b {
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            0x20..=0x7e => s.push(b as char),
            _ => s.push_str(&format!("\\x{b:02x}")),
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Checks.
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Failure {
    /// Stable identity used to group and to minimise: a panic site or a
    /// named check.
    key: String,
    detail: String,
}

fn fail(key: &str, detail: String) -> Failure {
    Failure {
        key: key.to_owned(),
        detail,
    }
}

fn check_screen(vt: &Vt, s: &Screen) -> Result<(), Failure> {
    let (cols, rows) = (vt.cols(), vt.rows());
    if (s.cols, s.rows) != (cols, rows) {
        return Err(fail(
            "inv:size",
            format!("screen {}x{} vt {}x{}", s.cols, s.rows, cols, rows),
        ));
    }
    let n = usize::from(cols) * usize::from(rows);
    if s.cells.len() != n {
        return Err(fail("inv:cells_len", format!("{} != {n}", s.cells.len())));
    }
    if s.row_gen.len() != usize::from(rows) || s.wrapped.len() != usize::from(rows) {
        return Err(fail(
            "inv:row_vecs",
            format!("row_gen {} wrapped {}", s.row_gen.len(), s.wrapped.len()),
        ));
    }
    if let Some(r) = s.row_gen.iter().position(|&g| g > s.generation) {
        return Err(fail("inv:row_gen_future", format!("row {r}")));
    }
    if s.cursor.col >= cols || s.cursor.row >= rows {
        return Err(fail(
            "inv:cursor",
            format!("{:?} in {cols}x{rows}", s.cursor),
        ));
    }
    let delta = vt.last_fill_delta();
    if delta.rewritten_cols().len() != usize::from(rows) {
        return Err(fail(
            "inv:delta_rows",
            format!("{} != {rows}", delta.rewritten_cols().len()),
        ));
    }
    for (r, &(lo, hi)) in delta.rewritten_cols().iter().enumerate() {
        if lo > hi || hi > cols {
            return Err(fail(
                "inv:delta_span",
                format!("row {r} ({lo},{hi}) cols {cols}"),
            ));
        }
    }
    let c = usize::from(cols);
    if s.styles.is_empty() {
        return Err(fail("inv:styles_empty", String::new()));
    }
    for r in 0..rows {
        let row = s.row(r);
        for x in 0..c {
            let cell = &row[x];
            if usize::from(cell.style) >= s.styles.len() {
                return Err(fail(
                    "inv:style_oob",
                    format!("({x},{r}) style {} len {}", cell.style, s.styles.len()),
                ));
            }
            if cell.width > 2 {
                return Err(fail("inv:width", format!("({x},{r}) width {}", cell.width)));
            }
            if cell.content >= CLUSTER_BASE {
                let idx = (cell.content - CLUSTER_BASE) as usize;
                match s.clusters.get(idx) {
                    None => {
                        return Err(fail(
                            "inv:cluster_oob",
                            format!("({x},{r}) idx {idx} len {}", s.clusters.len()),
                        ))
                    }
                    Some(t) if t.is_empty() => {
                        return Err(fail("inv:cluster_empty", format!("idx {idx}")))
                    }
                    _ => {}
                }
            } else if cell.content != 0 && char::from_u32(cell.content).is_none() {
                return Err(fail(
                    "inv:bad_scalar",
                    format!("({x},{r}) {:#x}", cell.content),
                ));
            }
            if cell.width == 2 {
                if x + 1 >= c {
                    return Err(fail("inv:wide_at_edge", format!("({x},{r}) cols {cols}")));
                }
                if row[x + 1].width != 0 {
                    return Err(fail(
                        "inv:wide_no_tail",
                        format!("({x},{r}) next width {}", row[x + 1].width),
                    ));
                }
            } else if cell.width == 0 && (x == 0 || row[x - 1].width != 2) {
                return Err(fail("inv:orphan_tail", format!("({x},{r})")));
            }
        }
    }
    let mut prev: Option<(u16, u16)> = None;
    for span in &s.link_spans {
        if span.row >= rows || span.start_col >= span.end_col || span.end_col > cols {
            return Err(fail(
                "inv:link_bounds",
                format!("{span:?} in {cols}x{rows}"),
            ));
        }
        if span.link_id as usize >= s.hyperlinks.len() {
            return Err(fail(
                "inv:link_id",
                format!("{span:?} links {}", s.hyperlinks.len()),
            ));
        }
        if let Some((pr, pe)) = prev {
            if (span.row, span.start_col) < (pr, pe) {
                return Err(fail(
                    "inv:link_order",
                    format!("{span:?} after ({pr},{pe})"),
                ));
            }
        }
        prev = Some((span.row, span.end_col));
    }
    Ok(())
}

/// Resolved, id-free view of one cell (cluster ids, style ids, and link ids
/// differ between emulators that interned in a different order).
fn cell_view(s: &Screen, x: u16, y: u16) -> (String, u32, u32, u32, u16, u8, Option<String>) {
    let cell = &s.row(y)[usize::from(x)];
    let st = s.cell_style(cell);
    (
        s.content_str(cell).into_owned(),
        st.fg,
        st.bg,
        st.ul,
        st.attrs,
        cell.width,
        s.hyperlink_at(x, y).map(str::to_owned),
    )
}

fn compare(tag: &str, a: &Screen, b: &Screen) -> Result<(), Failure> {
    let k = |what: &str| format!("{tag}:{what}");
    if (a.cols, a.rows) != (b.cols, b.rows) {
        return Err(fail(
            &k("size"),
            format!("{}x{} vs {}x{}", a.cols, a.rows, b.cols, b.rows),
        ));
    }
    if a.cursor != b.cursor {
        return Err(fail(
            &k("cursor"),
            format!("{:?} vs {:?}", a.cursor, b.cursor),
        ));
    }
    if a.modes != b.modes {
        return Err(fail(&k("modes"), format!("{:?} vs {:?}", a.modes, b.modes)));
    }
    if a.title != b.title {
        return Err(fail(&k("title"), format!("{:?} vs {:?}", a.title, b.title)));
    }
    if (a.default_fg, a.default_bg, a.cursor_color) != (b.default_fg, b.default_bg, b.cursor_color)
    {
        return Err(fail(&k("colors"), String::new()));
    }
    for y in 0..a.rows {
        if a.wrapped[usize::from(y)] != b.wrapped[usize::from(y)] {
            return Err(fail(&k("wrapped"), format!("row {y}")));
        }
        for x in 0..a.cols {
            let (va, vb) = (cell_view(a, x, y), cell_view(b, x, y));
            if va != vb {
                return Err(fail(&k("cell"), format!("({x},{y}): {va:?} vs {vb:?}")));
            }
        }
    }
    Ok(())
}

fn theme(variant: u8) -> Theme {
    let mut t = Theme::default();
    match variant % 4 {
        0 => {}
        1 => t.bold_is_bright = true,
        2 => {
            t.fg = term_cells::rgb(1, 2, 3);
            t.bg = term_cells::rgb(250, 251, 252);
        }
        _ => {
            t.cursor = 0;
            t.palette.reverse();
        }
    }
    t
}

struct Snapshot {
    cells: Vec<term_cells::Cell>,
    styles: Vec<term_cells::StyleEntry>,
    clusters: Vec<String>,
    wrapped: Vec<bool>,
    generation: u64,
    dims: (u16, u16),
    cursor: term_cells::Cursor,
    title: String,
    modes: term_cells::Modes,
}

impl Snapshot {
    fn of(s: &Screen) -> Self {
        Snapshot {
            cells: s.cells.clone(),
            styles: s.styles.clone(),
            clusters: s.clusters.clone(),
            wrapped: s.wrapped.clone(),
            generation: s.generation,
            dims: (s.cols, s.rows),
            cursor: s.cursor,
            title: s.title.clone(),
            modes: s.modes,
        }
    }
}

/// The contract a renderer relies on: a row whose cells changed carries a
/// `row_gen` newer than the generation it last drew, and `fill` returning
/// `false` means nothing changed.
fn check_contract(prev: &Snapshot, s: &Screen, changed: bool) -> Result<(), Failure> {
    if prev.dims != (s.cols, s.rows) {
        if !changed {
            return Err(fail("contract:resize_unreported", String::new()));
        }
        return Ok(());
    }
    let c = usize::from(s.cols);
    let mut any = prev.cursor != s.cursor || prev.title != s.title || prev.modes != s.modes;
    for y in 0..usize::from(s.rows) {
        let old = &prev.cells[y * c..(y + 1) * c];
        let new = &s.cells[y * c..(y + 1) * c];
        // Same cell bits but a cluster id now naming a different text, or a
        // style id now resolving to different colours/attrs, also counts as a
        // change the renderer must see.
        let differs = old != new
            || prev.wrapped[y] != s.wrapped[y]
            || old.iter().zip(new.iter()).any(|(oc, nc)| {
                let os = prev.styles.get(usize::from(oc.style));
                let ns = s.styles.get(usize::from(nc.style));
                match (os, ns) {
                    (Some(a), Some(b)) => {
                        (a.fg, a.bg, a.ul, a.attrs) != (b.fg, b.bg, b.ul, b.attrs)
                    }
                    _ => true,
                }
            })
            || new.iter().any(|cell| {
                cell.content >= CLUSTER_BASE && {
                    let i = (cell.content - CLUSTER_BASE) as usize;
                    prev.clusters.get(i) != s.clusters.get(i)
                }
            });
        if differs {
            any = true;
            if s.row_gen[y] <= prev.generation {
                return Err(fail(
                    "contract:row_gen_stale",
                    format!("row {y} gen {} prev {}", s.row_gen[y], prev.generation),
                ));
            }
        }
    }
    if any && !changed {
        return Err(fail("contract:change_unreported", String::new()));
    }
    if any && s.generation <= prev.generation {
        return Err(fail("contract:generation_stale", String::new()));
    }
    Ok(())
}

fn feed_split(vt: &mut Vt, bytes: &[u8], split: Split, rng: &mut Rng) {
    match split {
        Split::Whole => vt.feed(bytes),
        Split::Bytes => {
            for b in bytes {
                vt.feed(std::slice::from_ref(b));
            }
        }
        Split::Random(_) => {
            let mut off = 0;
            while off < bytes.len() {
                let step = match rng.below(4) {
                    0 => 1,
                    1 => 1 + rng.below(4),
                    2 => 1 + rng.below(32),
                    _ => 1 + rng.below(1024),
                }
                .min(bytes.len() - off);
                vt.feed(&bytes[off..off + step]);
                if rng.chance(64) {
                    vt.feed(&[]);
                }
                off += step;
            }
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Stats {
    elapsed: Duration,
    peak: isize,
    retained: isize,
}

/// Run one case. Panics are the caller's to catch.
fn run_case_inner(case: &Case, oracles: bool) -> Result<Stats, Failure> {
    let start = Instant::now();
    let base = live_bytes();
    reset_peak();
    let t0 = theme(0);
    let mut a = Vt::new(case.cols, case.rows, &t0);
    let mut b = oracles.then(|| Vt::new(case.cols, case.rows, &t0));
    let mut c = oracles.then(|| Vt::new(case.cols, case.rows, &t0));
    let mut sa = Screen::new(1, 1);
    let mut split_rng = Rng::new(match case.split {
        Split::Random(s) => s,
        _ => 0,
    });
    let mut ev_a: Vec<VtEvent> = Vec::new();
    let mut ev_b: Vec<VtEvent> = Vec::new();
    let mut ev_c: Vec<VtEvent> = Vec::new();

    let mut ops = case.ops.clone();
    ops.push(Op::Fill);
    ops.push(Op::Drain);
    for op in &ops {
        match op {
            Op::Feed(bytes) => {
                a.feed(bytes);
                if let Some(b) = b.as_mut() {
                    b.feed(bytes);
                }
                if let Some(c) = c.as_mut() {
                    feed_split(c, bytes, case.split, &mut split_rng);
                }
            }
            Op::Resize(cols, rows) => {
                a.resize(*cols, *rows);
                if let Some(b) = b.as_mut() {
                    b.resize(*cols, *rows);
                }
                if let Some(c) = c.as_mut() {
                    c.resize(*cols, *rows);
                }
            }
            Op::Theme(v) => {
                let t = theme(*v);
                a.set_theme(&t);
                if let Some(b) = b.as_mut() {
                    b.set_theme(&t);
                }
                if let Some(c) = c.as_mut() {
                    c.set_theme(&t);
                }
            }
            Op::Drain => {
                ev_a.extend(a.drain_events());
                if let Some(b) = b.as_mut() {
                    ev_b.extend(b.drain_events());
                }
                if let Some(c) = c.as_mut() {
                    ev_c.extend(c.drain_events());
                }
            }
            Op::Query(c0, r0, c1, r1) => {
                let (cols, rows) = (a.cols(), a.rows());
                // Raw coordinates past the grid half the time (the API clamps).
                let (c0, c1, r0, r1) = if c0 & 1 == 0 {
                    (*c0, *c1, *r0, *r1)
                } else {
                    (c0 % (cols + 1), c1 % (cols + 1), r0 % rows, r1 % rows)
                };
                let _ = a.text(c0, r0, c1, r1);
                let _ = a.block_text(c0, r0, c1, r1);
                let _ = a.row_text(r0);
                let _ = a.hyperlink(c0.min(cols - 1), r0);
                let _ = a.take_parse_errors();
            }
            Op::Fill => {
                let prev = Snapshot::of(&sa);
                let changed = a.fill(&mut sa);
                if a.last_fill_delta().changed != changed {
                    return Err(fail("contract:delta_changed", String::new()));
                }
                check_screen(&a, &sa)?;
                check_contract(&prev, &sa, changed)?;
                // A second fill with nothing fed in between changes nothing.
                let gen = sa.generation;
                if a.fill(&mut sa) {
                    return Err(fail("contract:refill_changed", String::new()));
                }
                if sa.generation != gen {
                    return Err(fail("contract:refill_bumped", String::new()));
                }
                if let Some(b) = b.as_mut() {
                    let mut sb = Screen::new(1, 1);
                    b.fill(&mut sb);
                    check_screen(b, &sb)?;
                    compare("incremental", &sa, &sb)?;
                    if let Some(c) = c.as_mut() {
                        let mut sc = Screen::new(1, 1);
                        c.fill(&mut sc);
                        check_screen(c, &sc)?;
                        compare("chunking", &sb, &sc)?;
                    }
                }
            }
        }
    }
    if oracles {
        if ev_a != ev_b {
            return Err(fail(
                "incremental:events",
                format!("{} vs {}", ev_a.len(), ev_b.len()),
            ));
        }
        if ev_b != ev_c {
            let first = ev_b.iter().zip(&ev_c).position(|(x, y)| x != y);
            return Err(fail(
                "chunking:events",
                format!("{} vs {} first diff {first:?}", ev_b.len(), ev_c.len()),
            ));
        }
        let (pb, pc) = (
            b.as_ref().map(Vt::parse_errors),
            c.as_ref().map(Vt::parse_errors),
        );
        if pb != pc {
            return Err(fail("chunking:parse_errors", format!("{pb:?} vs {pc:?}")));
        }
    }
    let peak = peak_bytes() - base;
    let retained = live_bytes() - base;
    drop((a, b, c, sa));
    Ok(Stats {
        elapsed: start.elapsed(),
        peak,
        retained,
    })
}

/// Bytes one case may hold at once: three emulators of the largest grid,
/// generous per-cell room, plus room proportional to the input.
fn memory_bound(case: &Case) -> isize {
    (8 << 20) + (case.max_cells() as isize) * 3 * 512 + case.input_len() as isize * 64
}

fn run_case(case: &Case, oracles: bool) -> Result<Stats, Failure> {
    QUIET.with(|q| q.set(true));
    LAST_PANIC.with(|p| p.set(None));
    let out = panic::catch_unwind(AssertUnwindSafe(|| run_case_inner(case, oracles)));
    QUIET.with(|q| q.set(false));
    match out {
        Ok(Ok(stats)) => {
            if stats.peak > memory_bound(case) {
                return Err(fail(
                    "mem:peak",
                    format!(
                        "peak {} bytes for {} input bytes, {} cells",
                        stats.peak,
                        case.input_len(),
                        case.max_cells()
                    ),
                ));
            }
            Ok(stats)
        }
        Ok(Err(f)) => Err(f),
        Err(_) => {
            let loc = LAST_PANIC.with(StdCell::get);
            let msg = PANIC_MSG.with(|m| m.borrow().clone());
            let key = match loc {
                Some((f, l)) => format!("panic:{f}:{l}"),
                None => "panic:?".to_owned(),
            };
            Err(fail(&key, msg))
        }
    }
}

// ---------------------------------------------------------------------------
// Minimiser: ddmin over ops, then over bytes in each feed, keeping the key.
// ---------------------------------------------------------------------------

fn same_failure(case: &Case, key: &str) -> bool {
    matches!(run_case(case, true), Err(f) if f.key == key)
}

fn minimise(mut case: Case, key: &str, deadline: Instant) -> Case {
    // Simplify the split first (whole is easiest to read).
    if !key.starts_with("chunking") {
        let mut c = case.clone();
        c.split = Split::Whole;
        if same_failure(&c, key) {
            case = c;
        }
    } else if case.split != Split::Bytes {
        let mut c = case.clone();
        c.split = Split::Bytes;
        if same_failure(&c, key) {
            case = c;
        }
    }
    // Merge adjacent feeds so byte-level reduction sees more.
    let mut changed = true;
    while changed && Instant::now() < deadline {
        changed = false;
        // Drop chunks of ops.
        let mut chunk = case.ops.len().max(1);
        while chunk >= 1 && Instant::now() < deadline {
            let mut i = 0;
            while i < case.ops.len() && Instant::now() < deadline {
                let mut c = case.clone();
                let end = (i + chunk).min(c.ops.len());
                c.ops.drain(i..end);
                if same_failure(&c, key) {
                    case = c;
                    changed = true;
                } else {
                    i += chunk;
                }
            }
            chunk /= 2;
        }
        // Shrink the grid.
        for (nc, nr) in [(case.cols / 2, case.rows), (case.cols, case.rows / 2)] {
            if nc >= 1 && nr >= 1 && (nc, nr) != (case.cols, case.rows) {
                let mut c = case.clone();
                c.cols = nc;
                c.rows = nr;
                if same_failure(&c, key) {
                    case = c;
                    changed = true;
                }
            }
        }
        // Shrink bytes in each feed.
        for idx in 0..case.ops.len() {
            let Op::Feed(bytes) = &case.ops[idx] else {
                continue;
            };
            let mut bytes = bytes.clone();
            let mut chunk = bytes.len().max(1);
            while chunk >= 1 && Instant::now() < deadline {
                let mut i = 0;
                while i < bytes.len() && Instant::now() < deadline {
                    let mut trial = bytes.clone();
                    let end = (i + chunk).min(trial.len());
                    trial.drain(i..end);
                    let mut c = case.clone();
                    c.ops[idx] = Op::Feed(trial.clone());
                    if same_failure(&c, key) {
                        bytes = trial;
                        case = c;
                        changed = true;
                    } else {
                        i += chunk;
                    }
                }
                chunk /= 2;
            }
        }
    }
    case
}

// ---------------------------------------------------------------------------
// Generators.
// ---------------------------------------------------------------------------

const BOUNDARY_NUMS: &[&str] = &[
    "0",
    "1",
    "2",
    "254",
    "255",
    "256",
    "32767",
    "32768",
    "65534",
    "65535",
    "65536",
    "65537",
    "99999",
    "2147483647",
    "4294967295",
    "4294967296",
    "18446744073709551616",
    "999999999999999999999999999999999999999999",
    "000000000000000000000000000001",
];

fn push_num(rng: &mut Rng, out: &mut Vec<u8>, cols: u16, rows: u16) {
    match rng.below(8) {
        0 => {}
        1 | 2 => out.extend_from_slice(rng.below(10).to_string().as_bytes()),
        3 => out.extend_from_slice((rng.below(usize::from(cols) + 3)).to_string().as_bytes()),
        4 => out.extend_from_slice((rng.below(usize::from(rows) + 3)).to_string().as_bytes()),
        5 => out.extend_from_slice(rng.pick(BOUNDARY_NUMS).as_bytes()),
        6 => out.extend_from_slice(rng.below(2000).to_string().as_bytes()),
        _ => out.extend_from_slice((rng.next() % 100_000_000).to_string().as_bytes()),
    }
}

const DEC_MODES: &[u16] = &[
    1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 25, 40, 41, 42, 45, 47, 66, 67, 69, 80, 95, 1000, 1001, 1002,
    1003, 1004, 1005, 1006, 1007, 1015, 1016, 1034, 1035, 1036, 1039, 1042, 1043, 1045, 1046, 1047,
    1048, 1049, 2004, 2026, 2027, 2031, 2048, 8452, 65535,
];
const ANSI_MODES: &[u16] = &[2, 4, 12, 20, 0, 65535];
const CSI_FINALS: &[u8] = b"@ABCDEFGHIJKLMPSTXZ`abcdefghilmnpqrstuvxz{|}~";

fn push_csi(rng: &mut Rng, out: &mut Vec<u8>, cols: u16, rows: u16) {
    if rng.chance(16) {
        out.push(0x9b); // 8-bit CSI (as a raw byte in a UTF-8 stream)
    } else {
        out.extend_from_slice(b"\x1b[");
    }
    match rng.below(10) {
        // Mode set/reset/save/restore/query lists.
        0 | 1 => {
            let dec = rng.below(4) != 0;
            if dec {
                out.push(b'?');
            }
            let n = 1 + if rng.chance(8) {
                rng.below(40)
            } else {
                rng.below(3)
            };
            for i in 0..n {
                if i > 0 {
                    out.push(b';');
                }
                let m = if dec {
                    *rng.pick(DEC_MODES)
                } else {
                    *rng.pick(ANSI_MODES)
                };
                out.extend_from_slice(m.to_string().as_bytes());
            }
            out.extend_from_slice(rng.pick(&[&b"h"[..], b"l", b"s", b"r", b"$p"]));
        }
        // Margins (DECSTBM / DECSLRM) with odd values.
        2 => {
            push_num(rng, out, cols, rows);
            out.push(b';');
            push_num(rng, out, cols, rows);
            out.push(*rng.pick(b"rs"));
        }
        // Kitty keyboard stack, XTMODKEYS, DECSCUSR, DECSTR, queries.
        3 => {
            let forms: &[&[u8]] = &[
                b">", b"<", b"=", b"?", b"> 4;", b" ", b"!", b"$", b"?$", b"\"", b"'",
            ];
            let f = rng.pick(forms);
            let (prefix, inter): (&[u8], &[u8]) = match *f {
                b">" => (b">", b""),
                b"<" => (b"<", b""),
                b"=" => (b"=", b""),
                b"?" => (b"?", b""),
                b" " => (b"", b" "),
                b"!" => (b"", b"!"),
                b"$" => (b"", b"$"),
                b"?$" => (b"?", b"$"),
                b"\"" => (b"", b"\""),
                b"'" => (b"", b"'"),
                _ => (b">", b""),
            };
            out.extend_from_slice(prefix);
            push_num(rng, out, cols, rows);
            if rng.chance(2) {
                out.push(b';');
                push_num(rng, out, cols, rows);
            }
            out.extend_from_slice(inter);
            out.push(*rng.pick(CSI_FINALS));
        }
        // SGR with sub-parameters and extended colours.
        4 | 5 => {
            let n = if rng.chance(6) {
                rng.below(64)
            } else {
                rng.below(6)
            };
            for i in 0..n {
                if i > 0 {
                    out.push(if rng.chance(3) { b':' } else { b';' });
                }
                match rng.below(6) {
                    0 => out.extend_from_slice(rng.pick(&[&b"38"[..], b"48", b"58"])),
                    1 => out.extend_from_slice(rng.pick(&[&b"2"[..], b"5", b"4", b"6"])),
                    2 => out.extend_from_slice(rng.below(110).to_string().as_bytes()),
                    3 => out.extend_from_slice(rng.below(300).to_string().as_bytes()),
                    4 => {}
                    _ => push_num(rng, out, cols, rows),
                }
            }
            if rng.chance(10) {
                out.push(b'>');
            }
            out.push(b'm');
        }
        // Generic: random params, intermediates and final.
        _ => {
            if rng.chance(4) {
                out.push(*rng.pick(b"?><=!"));
            }
            let n = if rng.chance(10) {
                20 + rng.below(30)
            } else {
                rng.below(4)
            };
            for i in 0..n {
                if i > 0 {
                    out.push(if rng.chance(5) { b':' } else { b';' });
                }
                push_num(rng, out, cols, rows);
            }
            for _ in 0..(if rng.chance(5) { rng.below(6) } else { 0 }) {
                out.push(0x20 + rng.below(16) as u8);
            }
            match rng.below(12) {
                0 => {} // unterminated
                1 => out.push(0x40 + rng.below(0x3f) as u8),
                2 => out.push(*rng.pick(&[0x18u8, 0x1a, 0x1b, 0x07, 0x0a, 0x0d, 0x08])),
                _ => out.push(*rng.pick(CSI_FINALS)),
            }
        }
    }
}

fn push_utf8_string(rng: &mut Rng, out: &mut Vec<u8>, len: usize) {
    let mut n = 0;
    while n < len {
        let start = out.len();
        match rng.below(6) {
            0 => push_text_unit(rng, out),
            1 => out.push(0x80 + rng.below(0x80) as u8),
            _ => out.push(0x20 + rng.below(0x5f) as u8),
        }
        n += out.len() - start;
    }
}

fn push_terminator(rng: &mut Rng, out: &mut Vec<u8>) {
    match rng.below(10) {
        0..=2 => out.push(0x07),
        3..=5 => out.extend_from_slice(b"\x1b\\"),
        6 => out.push(0x9c),
        7 => out.push(*rng.pick(&[0x18u8, 0x1a])),
        8 => out.extend_from_slice(rng.pick(&[&b"\x1b["[..], b"\x1b]", b"\x1bP", b"\x1b"])),
        _ => {} // unterminated
    }
}

fn payload_len(rng: &mut Rng) -> usize {
    let small = rng.below(100);
    *rng.pick(&[
        0usize, 1, 7, 64, 200, 2047, 2048, 2049, 4095, 4096, 4097, 8192, small, 20_000,
    ])
}

fn push_osc(rng: &mut Rng, out: &mut Vec<u8>, cols: u16, rows: u16) {
    if rng.chance(16) {
        out.push(0x9d);
    } else {
        out.extend_from_slice(b"\x1b]");
    }
    match rng.below(14) {
        0 | 1 => {
            out.extend_from_slice(rng.pick(&[&b"0"[..], b"1", b"2", b"22", b"23"]));
            out.push(b';');
            let len = payload_len(rng);
            push_utf8_string(rng, out, len);
        }
        2 => {
            out.extend_from_slice(b"4");
            for _ in 0..(1 + if rng.chance(8) {
                rng.below(300)
            } else {
                rng.below(3)
            }) {
                out.push(b';');
                push_num(rng, out, cols, rows);
                out.push(b';');
                out.extend_from_slice(rng.pick(&[
                    &b"rgb:ff/00/80"[..],
                    b"#123",
                    b"#123456",
                    b"#123456789abc",
                    b"rgb:f/ff/fff",
                    b"rgb:ffff/ffff/ffff",
                    b"rgbi:0.5/1/0",
                    b"?",
                    b"",
                    b"red",
                    b"rgb:",
                    b"#",
                    b"rgb:zz/zz/zz",
                ]));
            }
        }
        3 => {
            out.extend_from_slice(rng.pick(&[&b"10"[..], b"11", b"12", b"13", b"17", b"19"]));
            for _ in 0..(1 + rng.below(5)) {
                out.push(b';');
                out.extend_from_slice(rng.pick(&[&b"?"[..], b"#fff", b"rgb:1/2/3", b"bogus"]));
            }
        }
        4 => {
            out.extend_from_slice(rng.pick(&[&b"104"[..], b"110", b"111", b"112", b"104;"]));
            for _ in 0..rng.below(4) {
                out.push(b';');
                push_num(rng, out, cols, rows);
            }
        }
        5 => {
            out.extend_from_slice(b"7;file://");
            let len = payload_len(rng);
            push_utf8_string(rng, out, len);
        }
        6..=8 => {
            out.extend_from_slice(b"8;");
            if rng.chance(2) {
                out.extend_from_slice(b"id=");
                out.extend_from_slice(rng.below(20).to_string().as_bytes());
                if rng.chance(4) {
                    out.extend_from_slice(b":foo=bar:=:");
                }
            }
            out.push(b';');
            if !rng.chance(4) {
                out.extend_from_slice(b"https://e.x/");
                if rng.chance(3) {
                    out.extend_from_slice(rng.next().to_string().as_bytes());
                } else {
                    out.extend_from_slice(rng.below(8).to_string().as_bytes());
                }
                if rng.chance(10) {
                    let len = payload_len(rng);
                    push_utf8_string(rng, out, len);
                }
            }
        }
        9 => {
            out.extend_from_slice(b"52;");
            out.extend_from_slice(rng.pick(&[
                &b"c"[..],
                b"p",
                b"s",
                b"0",
                b"",
                b"cpqs01234567",
                b"\xff",
            ]));
            out.push(b';');
            match rng.below(4) {
                0 => out.push(b'?'),
                1 => out.extend_from_slice(b"SGVsbG8gd29ybGQ="),
                2 => {
                    const B64: &[u8] =
                        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
                    for _ in 0..payload_len(rng) {
                        out.push(*rng.pick(B64));
                    }
                }
                _ => {
                    let len = payload_len(rng);
                    push_utf8_string(rng, out, len);
                }
            }
        }
        10 => {
            out.extend_from_slice(rng.pick(&[&b"9;"[..], b"777;notify;", b"777;", b"9;4;1;50"]));
            let len = payload_len(rng);
            push_utf8_string(rng, out, len);
            if rng.chance(2) {
                out.push(b';');
                push_utf8_string(rng, out, 30);
            }
        }
        11 => {
            out.extend_from_slice(b"133;");
            out.push(*rng.pick(b"ABCDLNPI"));
            for _ in 0..rng.below(4) {
                out.push(b';');
                out.extend_from_slice(rng.pick(&[&b"k=s"[..], b"aid=1", b"0", b"cl=m", b"="]));
            }
        }
        _ => {
            push_num(rng, out, cols, rows);
            if rng.chance(2) {
                out.push(b';');
                let len = rng.below(64);
                push_utf8_string(rng, out, len);
            }
        }
    }
    push_terminator(rng, out);
}

fn push_dcs_like(rng: &mut Rng, out: &mut Vec<u8>, cols: u16, rows: u16) {
    let intro: &[u8] = rng.pick(&[
        &b"\x1bP"[..],
        b"\x1b_",
        b"\x1b^",
        b"\x1bX",
        b"\x90",
        b"\x9f",
    ]);
    out.extend_from_slice(intro);
    for i in 0..rng.below(4) {
        if i > 0 {
            out.push(b';');
        }
        push_num(rng, out, cols, rows);
    }
    out.extend_from_slice(rng.pick(&[
        &b"$q"[..],
        b"+q",
        b"q",
        b"|",
        b"tmux;",
        b"=1s",
        b"Gi=1;",
        b"",
        b"$qm",
        b"$q\"p",
        b"$qr",
    ]));
    let len = payload_len(rng);
    for _ in 0..len {
        out.push(match rng.below(8) {
            0 => rng.byte(),
            _ => 0x20 + rng.below(0x5f) as u8,
        });
    }
    push_terminator(rng, out);
}

fn push_esc(rng: &mut Rng, out: &mut Vec<u8>) {
    const KNOWN: &[&[u8]] = &[
        b"7", b"8", b"D", b"E", b"H", b"M", b"N", b"O", b"Z", b"c", b"=", b">", b"#8", b"#3",
        b"#4", b"#5", b"#6", b"%G", b"%@", b"(0", b"(B", b"(A", b")0", b"*0", b"+0", b"n", b"o",
        b"|", b"}", b"~", b" F", b" G", b"\\", b"6", b"9", b"l", b"m",
    ];
    out.push(0x1b);
    if rng.chance(4) {
        for _ in 0..rng.below(6) {
            out.push(0x20 + rng.below(16) as u8);
        }
        out.push(0x30 + rng.below(0x4f) as u8);
    } else {
        out.extend_from_slice(rng.pick(KNOWN));
    }
}

fn push_scalar(out: &mut Vec<u8>, cp: u32) {
    if let Some(c) = char::from_u32(cp) {
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
}

fn push_text_unit(rng: &mut Rng, out: &mut Vec<u8>) {
    let cp: u32 = match rng.below(22) {
        0 => 0x4e00 + rng.below(0x5000) as u32, // CJK (wide)
        1 => 0x1f300 + rng.below(0x700) as u32, // emoji
        2 => 0x0300 + rng.below(0x70) as u32,   // combining
        3 => *rng.pick(&[0x200d, 0xfe0e, 0xfe0f, 0x20e3]), // ZWJ, VS, keycap
        4 => 0x1f1e6 + rng.below(26) as u32,    // regional indicators
        5 => 0x1f3fb + rng.below(5) as u32,     // skin tones
        6 => 0x1100 + rng.below(0x100) as u32,  // Hangul jamo
        7 => 0xac00 + rng.below(0x2c00) as u32, // Hangul syllables
        8 => *rng.pick(&[
            0x00ad, 0x200b, 0x200c, 0x2060, 0xfeff, 0x0600, 0x0903, 0x0e33,
        ]),
        9 => 0xe0020 + rng.below(0x60) as u32, // tags
        10 => 0x80 + rng.below(0x20) as u32,   // C1 as scalars
        11 => *rng.pick(&[0xfffd, 0xfffe, 0xffff, 0x10ffff, 0xe000, 0x1fbf0]),
        12 => 0x20d0 + rng.below(0x30) as u32,
        13 => 0xff01 + rng.below(0x60) as u32, // fullwidth forms
        14 => 0x0900 + rng.below(0x80) as u32, // Devanagari
        15 => 0x0e00 + rng.below(0x80) as u32, // Thai
        16 => rng.below(0x11_0000) as u32,
        17 => 0x2500 + rng.below(0x100) as u32,
        _ => 0x21 + rng.below(0x5e) as u32,
    };
    push_scalar(out, cp);
}

fn push_bad_utf8(rng: &mut Rng, out: &mut Vec<u8>) {
    const BAD: &[&[u8]] = &[
        &[0x80],
        &[0xbf],
        &[0xc0, 0xaf],
        &[0xc1, 0xbf],
        &[0xc2],
        &[0xdf],
        &[0xe0, 0x80, 0xaf],
        &[0xe0, 0x9f, 0xbf],
        &[0xe2, 0x82],
        &[0xed, 0xa0, 0x80],
        &[0xed, 0xbf, 0xbf],
        &[0xef, 0xbf],
        &[0xf0, 0x80, 0x80, 0x80],
        &[0xf0, 0x9f, 0x91],
        &[0xf4, 0x90, 0x80, 0x80],
        &[0xf5, 0x80, 0x80, 0x80],
        &[0xf8, 0x88, 0x80, 0x80, 0x80],
        &[0xfc, 0x84, 0x80, 0x80, 0x80, 0x80],
        &[0xfe],
        &[0xff],
    ];
    out.extend_from_slice(rng.pick(BAD));
}

/// Cursor at the right margin (or one before it), then something wide or
/// clustered: the wrap path for wide heads and clusters.
fn push_margin_probe(rng: &mut Rng, out: &mut Vec<u8>, cols: u16, rows: u16) {
    let col = match rng.below(4) {
        0 => usize::from(cols),
        1 => usize::from(cols).saturating_sub(1),
        2 => usize::from(cols) + 1,
        _ => 1,
    };
    let row = 1 + rng.below(usize::from(rows).max(1));
    out.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
    for _ in 0..(1 + rng.below(4)) {
        match rng.below(6) {
            0 => push_scalar(out, 0x4e00 + rng.below(100) as u32),
            1 => out.extend_from_slice("👨\u{200d}👩\u{200d}👧".as_bytes()),
            2 => out.extend_from_slice("e\u{301}\u{302}".as_bytes()),
            3 => out.extend_from_slice("🇦🇧".as_bytes()),
            4 => out.extend_from_slice("\u{2764}\u{fe0f}".as_bytes()),
            _ => out.extend_from_slice("⌚\u{fe0e}".as_bytes()),
        }
    }
}

fn push_fragment(rng: &mut Rng, out: &mut Vec<u8>, cols: u16, rows: u16) {
    match rng.below(30) {
        0..=4 => push_csi(rng, out, cols, rows),
        5 | 6 => push_osc(rng, out, cols, rows),
        7 => push_dcs_like(rng, out, cols, rows),
        8 | 9 => push_esc(rng, out),
        10..=13 => {
            for _ in 0..(1 + rng.below(12)) {
                push_text_unit(rng, out);
            }
        }
        14 => push_bad_utf8(rng, out),
        15 | 16 => {
            let n = 1 + rng.below(usize::from(cols) * 2 + 2);
            for _ in 0..n {
                out.push(0x20 + rng.below(0x5f) as u8);
            }
        }
        17 => {
            const C0: &[u8] = b"\r\n\t\x08\x0b\x0c\x0e\x0f\x07\x7f\x00\x05\x18\x1a\x1b";
            for _ in 0..(1 + rng.below(6)) {
                out.push(*rng.pick(C0));
            }
        }
        18 => {
            for _ in 0..(1 + rng.below(4)) {
                out.push(0x80 + rng.below(0x20) as u8);
            }
        }
        19 => push_margin_probe(rng, out, cols, rows),
        20 => {
            // Combining flood on one base.
            push_text_unit(rng, out);
            for _ in 0..rng.below(80) {
                push_scalar(out, 0x0300 + rng.below(0x70) as u32);
            }
        }
        21 => {
            // Amplifiers: REP, DECALN, ED, scroll, IL/DL/ICH/DCH/ECH huge.
            out.extend_from_slice(rng.pick(&[
                &b"\x1b[65535b"[..],
                b"\x1b#8",
                b"\x1b[2J",
                b"\x1b[3J",
                b"\x1b[65535S",
                b"\x1b[65535T",
                b"\x1b[65535L",
                b"\x1b[65535M",
                b"\x1b[65535@",
                b"\x1b[65535P",
                b"\x1b[65535X",
                b"\x1b[65535I",
                b"\x1b[65535Z",
                b"\x1b[65535;65535H",
            ]));
        }
        22 => {
            // Tab stops.
            out.extend_from_slice(rng.pick(&[
                &b"\x1bH"[..],
                b"\x1b[g",
                b"\x1b[3g",
                b"\x1b[0g",
                b"\t\t\t",
                b"\x1b[5I",
                b"\x1b[5Z",
                b"\x1b[?5W",
                b"\x1b[W",
                b"\x1b[2W",
            ]));
        }
        23 => {
            // Alternate screen switches with content.
            out.extend_from_slice(rng.pick(&[
                &b"\x1b[?1049h"[..],
                b"\x1b[?1049l",
                b"\x1b[?47h",
                b"\x1b[?47l",
                b"\x1b[?1047h",
                b"\x1b[?1047l",
                b"\x1b[?1048h",
                b"\x1b[?1048l",
            ]));
        }
        24 => {
            // Origin mode with odd margins, then addressing.
            out.extend_from_slice(b"\x1b[?6h\x1b[?69h");
            push_num(rng, out, cols, rows);
            out.push(b';');
            push_num(rng, out, cols, rows);
            out.push(b's');
            push_num(rng, out, cols, rows);
            out.push(b';');
            push_num(rng, out, cols, rows);
            out.push(b'r');
            out.extend_from_slice(b"\x1b[");
            push_num(rng, out, cols, rows);
            out.push(b';');
            push_num(rng, out, cols, rows);
            out.push(b'H');
            if rng.chance(2) {
                out.extend_from_slice(b"\x1b[?6l");
            }
        }
        25 => {
            // Hyperlinked text, often many distinct URIs.
            for _ in 0..(1 + rng.below(8)) {
                out.extend_from_slice(b"\x1b]8;;https://h/");
                out.extend_from_slice(rng.next().to_string().as_bytes());
                out.extend_from_slice(b"\x1b\\");
                for _ in 0..(1 + rng.below(4)) {
                    push_text_unit(rng, out);
                }
                if rng.chance(2) {
                    out.extend_from_slice(b"\x1b]8;;\x1b\\");
                }
            }
        }
        26 => out.extend_from_slice(rng.pick(&[&b"\x1b[?2027h"[..], b"\x1b[?2027l"])),
        27 => {
            for _ in 0..(1 + rng.below(32)) {
                out.push(rng.byte());
            }
        }
        _ => out.extend_from_slice(b"\r\n"),
    }
}

const SIZES: &[(u16, u16)] = &[
    (1, 1),
    (1, 2),
    (2, 1),
    (2, 2),
    (3, 1),
    (1, 5),
    (3, 3),
    (4, 2),
    (5, 4),
    (7, 3),
    (10, 5),
    (13, 7),
    (40, 12),
    (80, 24),
    (132, 50),
    (250, 80),
    (500, 2),
    (2, 300),
];

fn pick_size(rng: &mut Rng) -> (u16, u16) {
    if rng.below(4) != 0 {
        *rng.pick(SIZES)
    } else {
        (1 + rng.below(160) as u16, 1 + rng.below(60) as u16)
    }
}

fn pick_split(rng: &mut Rng) -> Split {
    match rng.below(3) {
        0 => Split::Whole,
        1 => Split::Bytes,
        _ => Split::Random(rng.next()),
    }
}

fn interleave_ops(rng: &mut Rng, ops: &mut Vec<Op>) {
    match rng.below(14) {
        0 | 1 => {
            let (c, r) = pick_size(rng);
            ops.push(Op::Resize(c, r));
        }
        2..=5 => ops.push(Op::Fill),
        6 => ops.push(Op::Drain),
        7 => ops.push(Op::Theme(rng.byte())),
        8 => ops.push(Op::Query(
            if rng.chance(8) {
                u16::MAX
            } else {
                rng.below(1000) as u16
            },
            rng.below(1000) as u16,
            rng.below(1000) as u16,
            if rng.chance(8) {
                u16::MAX
            } else {
                rng.below(1000) as u16
            },
        )),
        _ => {}
    }
}

fn gen_random(rng: &mut Rng) -> Case {
    let (cols, rows) = pick_size(rng);
    let mut ops = Vec::new();
    for _ in 0..(1 + rng.below(8)) {
        let len = if rng.chance(10) {
            1 + rng.below(16384)
        } else {
            1 + rng.below(512)
        };
        let biased = rng.chance(2);
        let mut b = Vec::with_capacity(len);
        for _ in 0..len {
            if biased && rng.chance(3) {
                b.push(*rng.pick(b"\x1b[];?:0123456789\x07\x9b\x9d\x90\x9c\r\n\t\xe2\xf0\x80"));
            } else {
                b.push(rng.byte());
            }
        }
        ops.push(Op::Feed(b));
        interleave_ops(rng, &mut ops);
    }
    Case {
        cols,
        rows,
        split: pick_split(rng),
        ops,
    }
}

fn gen_grammar(rng: &mut Rng) -> Case {
    let (cols, rows) = pick_size(rng);
    let mut ops = Vec::new();
    let (mut cc, mut cr) = (cols, rows);
    for _ in 0..(1 + rng.below(10)) {
        let mut b = Vec::new();
        for _ in 0..(1 + rng.below(24)) {
            push_fragment(rng, &mut b, cc, cr);
        }
        ops.push(Op::Feed(b));
        let before = ops.len();
        interleave_ops(rng, &mut ops);
        if let Some(Op::Resize(c, r)) = ops.get(before) {
            (cc, cr) = ((*c).max(1), (*r).max(1));
        }
    }
    Case {
        cols,
        rows,
        split: pick_split(rng),
        ops,
    }
}

/// Content-heavy streams (wrapped wide text, clusters, links, alternate
/// screen, margins) with a resize after nearly every feed: the reflow path.
fn gen_resize_storm(rng: &mut Rng) -> Case {
    const STORM: &[(u16, u16)] = &[
        (1, 1),
        (1, 7),
        (7, 1),
        (2, 2),
        (3, 9),
        (5, 3),
        (9, 4),
        (17, 6),
        (80, 24),
        (300, 100),
        (1000, 3),
        (3, 600),
    ];
    let (cols, rows) = *rng.pick(STORM);
    let mut ops = Vec::new();
    let (mut cc, mut cr) = (cols, rows);
    for _ in 0..(2 + rng.below(16)) {
        let mut b = Vec::new();
        for _ in 0..(1 + rng.below(10)) {
            match rng.below(8) {
                0 => {
                    for _ in 0..(1 + rng.below(usize::from(cc) * 3 + 3)) {
                        push_text_unit(rng, &mut b);
                    }
                }
                1 => {
                    for _ in 0..(1 + rng.below(usize::from(cc) * 2 + 2)) {
                        b.push(0x21 + rng.below(0x5e) as u8);
                    }
                }
                2 => b.extend_from_slice(b"\r\n"),
                _ => push_fragment(rng, &mut b, cc, cr),
            }
        }
        ops.push(Op::Feed(b));
        if !rng.chance(5) {
            let (c, r) = if rng.chance(3) {
                (1 + rng.below(120) as u16, 1 + rng.below(50) as u16)
            } else {
                *rng.pick(STORM)
            };
            (cc, cr) = (c, r);
            ops.push(Op::Resize(c, r));
        }
        if rng.chance(2) {
            ops.push(Op::Fill);
        }
    }
    Case {
        cols,
        rows,
        split: pick_split(rng),
        ops,
    }
}

/// Valid streams to mutate: the conformance fixtures plus a few program-like
/// sessions.
fn corpus() -> Vec<Vec<u8>> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vt-conf");
    let mut out: Vec<Vec<u8>> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut paths: Vec<_> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        for p in paths {
            if p.extension().and_then(|e| e.to_str()) == Some("vt") {
                if let Ok(b) = std::fs::read(&p) {
                    out.push(b);
                }
            }
        }
    }
    out.push(
        b"\x1b]133;A\x07\x1b]7;file://h/home/user\x07$ \x1b]133;B\x07ls --color\r\n\x1b]133;C\x07\
\x1b[0m\x1b[01;34mdir\x1b[0m  file.txt  \x1b[01;32mrun.sh\x1b[0m\r\n\x1b]133;D;0\x07"
            .to_vec(),
    );
    out.push(
        b"\x1b[?1049h\x1b[22;0;0t\x1b[?1h\x1b=\x1b[H\x1b[2J\x1b[?25l\x1b[1;24r\x1b[m\x1b[38;5;12m~\
\x1b[39m\r\n\x1b[38;5;12m~\x1b[39m\x1b[24;1H\"f\" 3L, 10B\x1b[1;1H\x1b[?25h\x1b[?12l\x1b[2 q\
\x1b[3;20r\x1b[3;1H\x1b[5L\x1b[r\x1b[?1049l\x1b[23;0;0t"
            .to_vec(),
    );
    out.push(
        "\x1b]8;id=a;https://example.com\x1b\\link 漢字 e\u{301}\x1b]8;;\x1b\\ \x1b]52;c;aGk=\x07\
\x1b]0;title ✓\x07\x1b[?2027h👨\u{200d}👩\u{200d}👧🇯🇵\x1b[?2027l\x1b[5;10H\x1b[38:2::255:0:0m\
red\x1b[4:3m\x1b[58:5:9mcurl\x1b[m\x1b[?69h\x1b[5;20s\x1b[?6h\x1b[1;1Hin\x1b[?6l\x1b[s"
            .as_bytes()
            .to_vec(),
    );
    out
}

fn mutate(rng: &mut Rng, base: &[u8], corpus: &[Vec<u8>]) -> Vec<u8> {
    let mut b = base.to_vec();
    for _ in 0..(1 + rng.below(8)) {
        if b.is_empty() {
            b.push(rng.byte());
        }
        let i = rng.below(b.len());
        match rng.below(12) {
            0 => b[i] ^= 1 << rng.below(8),
            1 => b[i] = *rng.pick(b"\x1b[];:?0123456789\x07\x9c\x00\xff\x80\xc3\xf0\x18"),
            2 => {
                let end = (i + 1 + rng.below(64)).min(b.len());
                b.drain(i..end);
            }
            3 => b.truncate(i),
            4 => {
                let end = (i + 1 + rng.below(64)).min(b.len());
                let chunk = b[i..end].to_vec();
                let times = if rng.chance(8) {
                    rng.below(1000)
                } else {
                    rng.below(8)
                };
                for _ in 0..times {
                    b.splice(end..end, chunk.iter().copied());
                }
            }
            5 => {
                let other = rng.pick(corpus);
                if !other.is_empty() {
                    let s = rng.below(other.len());
                    let e = (s + 1 + rng.below(256)).min(other.len());
                    b.splice(i..i, other[s..e].iter().copied());
                }
            }
            6 => {
                let num = rng.pick(BOUNDARY_NUMS).as_bytes().to_vec();
                b.splice(i..i, num);
            }
            7 => {
                let mut frag = Vec::new();
                push_fragment(rng, &mut frag, 80, 24);
                b.splice(i..i, frag);
            }
            8 => {
                // Inflate a digit run.
                if b[i].is_ascii_digit() {
                    b.splice(i..i, b"99999999".iter().copied());
                }
            }
            9 => {
                let sep = *rng.pick(b";:");
                let n = rng.below(60);
                b.splice(i..i, std::iter::repeat_n(sep, n));
            }
            10 => {
                let j = rng.below(b.len());
                b.swap(i, j);
            }
            _ => b.insert(i, rng.byte()),
        }
    }
    b
}

fn gen_mutate(rng: &mut Rng, corpus: &[Vec<u8>]) -> Case {
    let (cols, rows) = if rng.chance(2) {
        (40, 12)
    } else {
        pick_size(rng)
    };
    let base = rng.pick(corpus).clone();
    let mutated = mutate(rng, &base, corpus);
    let mut ops = Vec::new();
    // Feed in a few pieces with ops between them.
    let pieces = 1 + rng.below(4);
    let mut off = 0;
    for p in 0..pieces {
        let end = if p + 1 == pieces {
            mutated.len()
        } else {
            (off + rng.below(mutated.len() - off + 1)).min(mutated.len())
        };
        ops.push(Op::Feed(mutated[off..end].to_vec()));
        off = end;
        interleave_ops(rng, &mut ops);
    }
    Case {
        cols,
        rows,
        split: pick_split(rng),
        ops,
    }
}

// ---------------------------------------------------------------------------
// Driver.
// ---------------------------------------------------------------------------

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[derive(Default)]
struct Report {
    cases: u64,
    bytes: u64,
    failures: BTreeMap<String, (u64, Case, String)>,
    slow: Vec<(Duration, usize, Case)>,
    max_peak: (isize, usize, usize),
    max_retained: isize,
}

/// Steer away from the failures already minimised (insert mode, `#` colour
/// specs) so a long run can surface different ones.
fn avoid_known_failures(case: &mut Case) {
    for op in &mut case.ops {
        if let Op::Feed(b) = op {
            for i in 1..b.len() {
                if b[i - 1] == b'4' && b[i] == b'h' {
                    b[i] = b'l';
                }
                if b[i - 1] == b';' && b[i] == b'#' {
                    b[i] = b'%';
                }
            }
        }
    }
}

fn drive(target: &'static str, gen: fn(&mut Rng, &[Vec<u8>]) -> Case) {
    install_quiet_hook();
    let iters = env_u64("VT_FUZZ_ITERS", 80);
    let threads = env_u64("VT_FUZZ_THREADS", 1).clamp(1, 4);
    let seed = env_u64("VT_FUZZ_SEED", 0x6c79_7068_5654_0001);
    let budget = Duration::from_millis(env_u64("VT_FUZZ_BUDGET_MS", 20_000));
    let slow_ms = Duration::from_millis(env_u64("VT_FUZZ_SLOW_MS", 2_000));
    // A finding fails the test: with the failures of the first pass fixed, a harness that only
    // printed would count as a test and never be able to fail.
    let strict = !std::env::var("VT_FUZZ_REPORT_ONLY").is_ok_and(|v| v == "1");
    let avoid_known = std::env::var("VT_FUZZ_AVOID_KNOWN").is_ok_and(|v| v == "1");
    println!("[{target}] seed {seed:#x} iters {iters} threads {threads}");

    let corpus = Arc::new(corpus());
    let report = Arc::new(Mutex::new(Report::default()));
    let in_flight: Arc<Vec<Mutex<Option<Case>>>> =
        Arc::new((0..threads).map(|_| Mutex::new(None)).collect());
    let beats = Arc::new(AtomicU64::new(0));
    let (done_tx, done_rx) = mpsc::channel::<()>();

    // Watchdog: if no case finishes within `budget`, print what is running
    // and abort (a hang cannot be caught by `catch_unwind`).
    let wd = {
        let in_flight = Arc::clone(&in_flight);
        let beats = Arc::clone(&beats);
        std::thread::spawn(move || {
            let mut last = u64::MAX;
            loop {
                match done_rx.recv_timeout(budget) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let now = beats.load(Ordering::Relaxed);
                        if now == last {
                            for (i, slot) in in_flight.iter().enumerate() {
                                if let Ok(g) = slot.try_lock() {
                                    if let Some(c) = g.as_ref() {
                                        eprintln!(
                                            "[{target}] HANG worker {i} (> {budget:?}):\n{}",
                                            c.to_rust()
                                        );
                                    }
                                }
                            }
                            std::process::abort();
                        }
                        last = now;
                    }
                }
            }
        })
    };

    let workers: Vec<_> = (0..threads)
        .map(|w| {
            let corpus = Arc::clone(&corpus);
            let report = Arc::clone(&report);
            let in_flight = Arc::clone(&in_flight);
            let beats = Arc::clone(&beats);
            std::thread::spawn(move || {
                let mut rng = Rng::new(seed ^ (w + 1).wrapping_mul(0x1234_5678_9abc_def1));
                let per = iters / threads + u64::from(w < iters % threads);
                for _ in 0..per {
                    let mut case = gen(&mut rng, &corpus);
                    if avoid_known {
                        avoid_known_failures(&mut case);
                    }
                    *in_flight[w as usize].lock().unwrap() = Some(case.clone());
                    let res = run_case(&case, true);
                    beats.fetch_add(1, Ordering::Relaxed);
                    let mut rep = report.lock().unwrap();
                    rep.cases += 1;
                    rep.bytes += case.input_len() as u64;
                    match res {
                        Ok(stats) => {
                            if stats.elapsed > slow_ms {
                                rep.slow.push((stats.elapsed, case.input_len(), case));
                            } else if stats.peak > rep.max_peak.0 {
                                rep.max_peak = (stats.peak, case.input_len(), case.max_cells());
                            }
                            rep.max_retained = rep.max_retained.max(stats.retained);
                        }
                        Err(f) => {
                            let entry = rep
                                .failures
                                .entry(f.key.clone())
                                .or_insert_with(|| (0, case.clone(), f.detail.clone()));
                            entry.0 += 1;
                            // Keep the smallest witness.
                            if case.input_len() < entry.1.input_len() {
                                entry.1 = case;
                                entry.2 = f.detail;
                            }
                        }
                    }
                }
                *in_flight[w as usize].lock().unwrap() = None;
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let _ = done_tx.send(());
    let _ = wd.join();

    let rep = std::mem::take(&mut *report.lock().unwrap());
    println!(
        "[{target}] {} cases, {} input bytes, {} distinct failures, {} slow (> {slow_ms:?}); \
         max peak {} bytes ({} input bytes, {} cells)",
        rep.cases,
        rep.bytes,
        rep.failures.len(),
        rep.slow.len(),
        rep.max_peak.0,
        rep.max_peak.1,
        rep.max_peak.2,
    );
    let deadline = Instant::now() + Duration::from_secs(env_u64("VT_FUZZ_MIN_SECS", 20));
    for (key, (count, case, detail)) in &rep.failures {
        let small = minimise(case.clone(), key, deadline);
        let detail2 = match run_case(&small, true) {
            Err(f) => f.detail,
            Ok(_) => detail.clone(),
        };
        println!(
            "[{target}] FAIL {key} x{count}: {detail2}\n  minimised:\n{}",
            small.to_rust()
        );
    }
    for (elapsed, len, case) in rep.slow.iter().take(3) {
        println!(
            "[{target}] SLOW {elapsed:?} for {len} bytes:\n{}",
            if case.input_len() < 4096 {
                case.to_rust()
            } else {
                format!("<{} ops>", case.ops.len())
            }
        );
    }
    if strict {
        assert!(rep.failures.is_empty(), "{target}: failures found");
    }
}

#[test]
fn fuzz_random_bytes() {
    drive("random", |rng, _| gen_random(rng));
}

#[test]
fn fuzz_grammar() {
    drive("grammar", |rng, _| gen_grammar(rng));
}

#[test]
fn fuzz_resize_storm() {
    drive("resize", |rng, _| gen_resize_storm(rng));
}

#[test]
fn fuzz_mutated_corpus() {
    drive("mutate", gen_mutate);
}
