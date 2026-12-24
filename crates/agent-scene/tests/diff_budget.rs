//! Thread-local counting-allocator gate proving that `compute_line_diff` enforces
//! `MAX_MYERS_EDIT_DISTANCE`, falls back to a whole-middle-span replacement hunk well below
//! a strict byte ceiling, and preserves exact forward/reverse round-trip equality.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fmt::Write as _;
use std::hint::black_box;

use agent_scene::revision::patch::MAX_MYERS_EDIT_DISTANCE;
use agent_scene::revision::{
    apply_hunks, compute_line_diff, reconstruct_base_from_hunks, DiffStats,
};

struct CountingAlloc;

#[derive(Clone, Copy, Debug, Default)]
struct AllocStats {
    allocs: usize,
    total_bytes: usize,
    live_bytes: usize,
    peak_bytes: usize,
}

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_STATS: Cell<AllocStats> = const {
        Cell::new(AllocStats {
            allocs: 0,
            total_bytes: 0,
            live_bytes: 0,
            peak_bytes: 0,
        })
    };
}

fn record_alloc(bytes: usize) {
    COUNTING_ACTIVE.with(|active| {
        if active.get() {
            THREAD_STATS.with(|cell| {
                let mut s = cell.get();
                s.allocs = s.allocs.saturating_add(1);
                s.total_bytes = s.total_bytes.saturating_add(bytes);
                s.live_bytes = s.live_bytes.saturating_add(bytes);
                s.peak_bytes = s.peak_bytes.max(s.live_bytes);
                cell.set(s);
            });
        }
    });
}

fn record_dealloc(bytes: usize) {
    COUNTING_ACTIVE.with(|active| {
        if active.get() {
            THREAD_STATS.with(|cell| {
                let mut s = cell.get();
                s.live_bytes = s.live_bytes.saturating_sub(bytes);
                cell.set(s);
            });
        }
    });
}

fn record_realloc(old_bytes: usize, new_bytes: usize) {
    COUNTING_ACTIVE.with(|active| {
        if active.get() {
            THREAD_STATS.with(|cell| {
                let mut s = cell.get();
                s.allocs = s.allocs.saturating_add(1);
                s.total_bytes = s.total_bytes.saturating_add(new_bytes);
                s.live_bytes = s
                    .live_bytes
                    .saturating_sub(old_bytes)
                    .saturating_add(new_bytes);
                s.peak_bytes = s.peak_bytes.max(s.live_bytes);
                cell.set(s);
            });
        }
    });
}

// SAFETY: Delegates directly to `std::alloc::System` with identical layout/pointer contracts
// while recording per-thread allocation counts, cumulative bytes, and peak live bytes.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size());
        // SAFETY: Forwarded directly to `System::alloc` with caller-supplied `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size());
        // SAFETY: Forwarded directly to `System::dealloc` for memory allocated by `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size());
        // SAFETY: Forwarded directly to `System::alloc_zeroed` with caller-supplied `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_realloc(layout.size(), new_size);
        // SAFETY: Forwarded directly to `System::realloc` with caller-supplied arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

struct ActiveGuard;

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        COUNTING_ACTIVE.with(|a| a.set(false));
    }
}

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, AllocStats) {
    THREAD_STATS.with(|cell| cell.set(AllocStats::default()));
    COUNTING_ACTIVE.with(|a| a.set(true));
    let guard = ActiveGuard;
    let res = f();
    drop(guard);
    let stats = THREAD_STATS.with(Cell::get);
    (res, stats)
}

/// Promise: the thread-local `CountingAlloc` observes real heap allocation counts, cumulative
/// bytes, and peak live bytes on the current thread so the diff budget gate cannot pass
/// vacuously.
///
/// Method: allocate a 256 KiB `Vec<u32>` inside `measure_allocs` and verify both count and byte
/// counters reflect at least that payload.
#[test]
fn counting_allocator_observes_current_thread_allocations_and_bytes() {
    const LEN: usize = 65_536;
    const EXPECTED_BYTES: usize = LEN * std::mem::size_of::<u32>();

    let (len, stats) = measure_allocs(|| {
        let mut v: Vec<u32> = Vec::with_capacity(LEN);
        v.push(42);
        black_box(v.len())
    });

    assert_eq!(len, 1);
    assert!(
        stats.allocs >= 1,
        "expected >= 1 allocation, observed {:?}",
        stats
    );
    assert!(
        stats.total_bytes >= EXPECTED_BYTES,
        "expected total_bytes >= {EXPECTED_BYTES}, observed {:?}",
        stats
    );
    assert!(
        stats.peak_bytes >= EXPECTED_BYTES,
        "expected peak_bytes >= {EXPECTED_BYTES}, observed {:?}",
        stats
    );
}

/// Promise: when two large diverging documents exceed `MAX_MYERS_EDIT_DISTANCE`,
/// `compute_line_diff` falls back to a trimmed whole-middle-span replacement hunk whose total
/// and peak heap allocations stay under 2 MiB (versus >64 MiB for an uncapped diff), while
/// `apply_hunks` and `reconstruct_base_from_hunks` still reproduce both documents byte-for-byte.
///
/// Method: thread-local `CountingAlloc` measurement around `compute_line_diff` on two
/// 4,200-line documents sharing 100 leading and 100 trailing lines around 4,000 diverging
/// middle lines (`8_000 > MAX_MYERS_EDIT_DISTANCE`), followed by forward/reverse round-trip.
#[test]
fn line_diff_over_edit_distance_budget_falls_back_and_stays_under_allocation_ceiling() {
    const PREFIX_LINES: usize = 100;
    const DIVERGING_LINES: usize = 4_000;
    const SUFFIX_LINES: usize = 100;
    const BYTE_CEILING: usize = 2 * 1024 * 1024;

    const {
        assert!(
            DIVERGING_LINES * 2 > MAX_MYERS_EDIT_DISTANCE,
            "fixture diverging edit distance must exceed MAX_MYERS_EDIT_DISTANCE"
        );
    }

    let mut base = String::new();
    let mut head = String::new();
    for i in 0..PREFIX_LINES {
        let _ = writeln!(base, "prefix line {i:04}");
        let _ = writeln!(head, "prefix line {i:04}");
    }
    for i in 0..DIVERGING_LINES {
        let _ = writeln!(base, "base body {i:04}");
        let _ = writeln!(head, "head body {i:04}");
    }
    for i in 0..SUFFIX_LINES {
        let _ = writeln!(base, "suffix line {i:04}");
        let _ = writeln!(head, "suffix line {i:04}");
    }

    let ((diff_stats, hunks), alloc_stats) = measure_allocs(|| compute_line_diff(&base, &head));

    assert!(
        alloc_stats.total_bytes <= BYTE_CEILING,
        "compute_line_diff exceeded 2 MiB total allocation ceiling: {alloc_stats:?}"
    );
    assert!(
        alloc_stats.peak_bytes <= BYTE_CEILING,
        "compute_line_diff exceeded 2 MiB peak allocation ceiling: {alloc_stats:?}"
    );

    assert_eq!(diff_stats, DiffStats::new(DIVERGING_LINES, DIVERGING_LINES));
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].old_start, PREFIX_LINES + 1);
    assert_eq!(hunks[0].new_start, PREFIX_LINES + 1);
    assert_eq!(hunks[0].old_lines, DIVERGING_LINES);
    assert_eq!(hunks[0].new_lines, DIVERGING_LINES);
    assert_eq!(hunks[0].lines.len(), DIVERGING_LINES * 2);

    let applied = apply_hunks(&base, &hunks).expect("forward apply of fallback hunk");
    assert_eq!(applied, head, "forward apply must reproduce head verbatim");

    let reconstructed =
        reconstruct_base_from_hunks(&head, &hunks).expect("reverse apply of fallback hunk");
    assert_eq!(
        reconstructed, base,
        "reverse apply must reproduce base verbatim"
    );
}
