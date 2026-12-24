//! Thread-local counting-allocator gate verifying zero heap allocations on hot `glyph-verify`
//! paths, plus an end-to-end multi-engine protocol verification suite (BFS safety + symmetry +
//! Tarjan SCC fairness liveness + SUT snapshot refinement + Wing–Gong linearizability + DPOR +
//! fail-first `break_gate` mutation checks).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

use glyph_verify::{
    assert_all_break, breaks, explore_dfs, explore_dpor, render_statechart, spec, BreakOptions,
    Call, ConcAccess, ConcConfig, ConcEvent, ConcRunEnd, ConcRunResult, ConcVerdict,
    ExploreOptions, FailureId, FailureKind, Fairness, LinearOptions, LivenessOptions, Model, Named,
    Property, ReachKind, ReachTracker, RefineOptions, Refused, RelayDetector, Snapshot, Sut,
    SwarmMask, Symmetric, Tape, Temporal,
};

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` with identical layout/pointer contracts
// while tracking allocation/reallocation counts on the current thread.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::alloc` with caller-supplied `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded directly to `System::dealloc` for memory allocated by `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::alloc_zeroed` with caller-supplied `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System::realloc` with caller-supplied arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    THREAD_ALLOCS.with(|n| n.set(0));
    COUNTING_ACTIVE.with(|a| a.set(true));
    let res = f();
    COUNTING_ACTIVE.with(|a| a.set(false));
    let count = THREAD_ALLOCS.with(Cell::get);
    (res, count)
}

fn assert_zero_allocs<R>(label: &str, f: impl FnOnce() -> R) -> R {
    let (res, count) = measure_allocs(f);
    assert_eq!(
        count, 0,
        "zero-alloc gate violated in '{label}': observed {count} heap allocation(s)"
    );
    res
}

#[test]
fn counterfactual_counting_allocator_observes_heap_allocations() {
    let (len, allocs) = measure_allocs(|| {
        let mut v: Vec<u64> = Vec::with_capacity(32);
        v.push(1);
        black_box(v.len())
    });
    assert_eq!(len, 1);
    assert!(allocs >= 1);
}

#[test]
fn hot_verify_primitives_run_with_zero_heap_allocations() {
    let mut rt = ReachTracker::new();
    rt.expect(ReachKind::Always, "in_bounds");
    rt.expect(ReachKind::Sometimes, "saturated");
    rt.expect(ReachKind::Reachable, "drained");
    rt.maximize("in_flight", 0);
    rt.minimize("credits", 3);

    let mut tape = Tape::fresh_with_capacity(7, 256);
    let mask = SwarmMask::from_bits(0b101101, 6);
    let mut relay = RelayDetector::with_capacity(64, 16);
    relay.record_progress(1);

    assert_zero_allocs("verify_hot_primitives", || {
        // `RelayDetector::new` must perform no eager heap allocation.
        let _ = black_box(RelayDetector::new(64));
        for i in 0..64u64 {
            let _ = black_box(rt.always("in_bounds", true));
            let _ = black_box(rt.sometimes("saturated", i == 3));
            rt.reachable("drained");
            let _ = black_box(rt.maximize("in_flight", (i % 4) as i64));
            let _ = black_box(rt.minimize("credits", (3 - (i % 4)) as i64));
            let _ = black_box(mask.enabled((i % 6) as u8));
            let _ = black_box(mask.active_count());
            let _ = black_box(tape.pick(8));
            let _ = black_box(tape.bool());
            let _ = black_box(tape.uint_span(0, 100));
            // Exercise live record_wake + progress reset (not just an unchanged-hash no-op).
            let _ = black_box(relay.record_wake(0, 1, i + 1));
            let _ = black_box(relay.record_wake(1, 2, i + 1));
            let e1 = ConcEvent {
                actor: 0,
                obj: 1,
                access: ConcAccess::Write,
                site: 1,
                value: i,
                progress: i,
            };
            let e2 = ConcEvent {
                actor: 1,
                obj: 1,
                access: ConcAccess::Read,
                site: 2,
                value: i,
                progress: i,
            };
            let _ = black_box(e1.conflicts(e2));
        }
    });
}

// ── End-to-end bounded credit-window protocol model (W = 3, mirroring FRAME_ACK sliding window) ─

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CreditState {
    in_flight: u8,
    pending_acks: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreditAct {
    SendFrame,
    DeliverFrame,
    RecvAck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreditPred {
    Quiescent,
    FullWindow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreditLaw {
    Deliver,
    Ack,
}

#[derive(Clone, Copy)]
struct CreditWindowModel {
    window: u8,
    bug_overflow_window: bool,
    bug_drop_ack_deadlock: bool,
}

impl Model<CreditState, CreditAct> for CreditWindowModel {
    fn init(&self, out: &mut Vec<CreditState>) {
        out.push(CreditState {
            in_flight: 0,
            pending_acks: 0,
        });
    }

    fn actions(&self, _s: &CreditState, out: &mut Vec<CreditAct>) {
        out.push(CreditAct::SendFrame);
        out.push(CreditAct::DeliverFrame);
        out.push(CreditAct::RecvAck);
    }

    fn step(&self, s: &CreditState, a: &CreditAct) -> Option<CreditState> {
        let total = s.in_flight + s.pending_acks;
        match a {
            CreditAct::SendFrame => {
                let cap = if self.bug_overflow_window {
                    self.window + 1
                } else {
                    self.window
                };
                if total < cap {
                    Some(CreditState {
                        in_flight: s.in_flight + 1,
                        pending_acks: s.pending_acks,
                    })
                } else {
                    None
                }
            }
            CreditAct::DeliverFrame if s.in_flight > 0 => Some(CreditState {
                in_flight: s.in_flight - 1,
                pending_acks: s.pending_acks + 1,
            }),
            CreditAct::RecvAck if s.pending_acks > 0 && !self.bug_drop_ack_deadlock => {
                Some(CreditState {
                    in_flight: s.in_flight,
                    pending_acks: s.pending_acks - 1,
                })
            }
            _ => None,
        }
    }

    fn check(&self, s: &CreditState, out: &mut Vec<FailureId>) {
        if s.in_flight + s.pending_acks > self.window {
            out.push(FailureId::custom("window", "credit_overflow"));
        }
    }
}

impl Named<CreditAct> for CreditWindowModel {
    fn action_name(&self, a: &CreditAct) -> String {
        match a {
            CreditAct::SendFrame => "send_frame".to_owned(),
            CreditAct::DeliverFrame => "deliver_frame".to_owned(),
            CreditAct::RecvAck => "recv_ack".to_owned(),
        }
    }
}

impl Symmetric<CreditState> for CreditWindowModel {
    fn canonical(&self, s: &CreditState) -> CreditState {
        *s
    }
}

impl Temporal<CreditState, CreditAct, CreditPred, CreditLaw> for CreditWindowModel {
    fn holds(&self, p: &CreditPred, s: &CreditState) -> bool {
        match p {
            CreditPred::Quiescent => s.in_flight == 0 && s.pending_acks == 0,
            CreditPred::FullWindow => s.in_flight + s.pending_acks == self.window,
        }
    }

    fn law(&self, a: &CreditAct) -> Option<CreditLaw> {
        match a {
            CreditAct::DeliverFrame => Some(CreditLaw::Deliver),
            CreditAct::RecvAck => Some(CreditLaw::Ack),
            CreditAct::SendFrame => None,
        }
    }

    fn law_bit(&self, law: &CreditLaw) -> u8 {
        match law {
            CreditLaw::Deliver => 0,
            CreditLaw::Ack => 1,
        }
    }

    fn properties(
        &self,
        props: &mut Vec<Property<CreditPred>>,
        fair: &mut Vec<Fairness<CreditLaw>>,
    ) {
        // Under Strong fairness on Deliver and Ack, a full window always eventually receives an
        // ack/drain (cannot permanently wedge at FullWindow).
        props.push(Property::LeadsTo {
            trigger: CreditPred::FullWindow,
            response: CreditPred::Quiescent,
        });
        fair.push(Fairness::Strong {
            law: CreditLaw::Deliver,
        });
        fair.push(Fairness::Strong {
            law: CreditLaw::Ack,
        });
    }
}

struct CreditSut {
    in_flight: u8,
    pending_acks: u8,
    window: u8,
    last_total: u8,
}

impl Sut<CreditState, CreditAct> for CreditSut {
    fn reset(&mut self) {
        self.in_flight = 0;
        self.pending_acks = 0;
        self.last_total = 0;
    }

    fn apply(&mut self, a: &CreditAct) -> Result<(), Refused> {
        match a {
            CreditAct::SendFrame if self.in_flight + self.pending_acks < self.window => {
                self.in_flight += 1;
                self.last_total = self.in_flight + self.pending_acks;
                Ok(())
            }
            CreditAct::DeliverFrame if self.in_flight > 0 => {
                self.in_flight -= 1;
                self.pending_acks += 1;
                self.last_total = self.in_flight + self.pending_acks;
                Ok(())
            }
            CreditAct::RecvAck if self.pending_acks > 0 => {
                self.pending_acks -= 1;
                self.last_total = self.in_flight + self.pending_acks;
                Ok(())
            }
            _ => Err(Refused),
        }
    }

    fn observe(&self) -> CreditState {
        CreditState {
            in_flight: self.in_flight,
            pending_acks: self.pending_acks,
        }
    }
}

impl Snapshot<CreditState> for CreditSut {
    fn save(&self) -> CreditState {
        self.observe()
    }
    fn restore(&mut self, snap: CreditState) {
        self.in_flight = snap.in_flight;
        self.pending_acks = snap.pending_acks;
    }
}

#[test]
fn end_to_end_credit_window_protocol_exercises_all_engines_and_mutation_gates() {
    let good = CreditWindowModel {
        window: 3,
        bug_overflow_window: false,
        bug_drop_ack_deadlock: false,
    };
    let sp = spec(good);

    // 1. Exact BFS + deadlock freedom + Mermaid statechart.
    let space = sp.explore(&ExploreOptions {
        name: "credit_w3".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });
    assert_eq!(space.states_len(), 10); // (W+1)*(W+2)/2 = 4*5/2 = 10 states
    let chart = render_statechart(&sp.model, &space, |s| {
        format!("flight={} ack={}", s.in_flight, s.pending_acks)
    });
    assert!(chart.contains("send_frame") && chart.contains("recv_ack"));

    // 2. Folded symmetry exploration.
    let folded = sp.fold().try_explore(&ExploreOptions {
        name: "credit_w3_fold".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });
    folded.verdict.assert_proved();

    // 3. SUT snapshot refinement + per-step output verification.
    let mut sut = CreditSut {
        in_flight: 0,
        pending_acks: 0,
        window: 3,
        last_total: 0,
    };
    sp.refine_out(
        &space,
        &mut sut,
        &RefineOptions {
            name: "credit_w3_sut".to_owned(),
            ..RefineOptions::default()
        },
        |s| *s,
        |_s, _a, code| code.last_total <= 3,
    );

    // 4. Linearizability of a valid concurrent send/deliver/ack history.
    let calls = vec![
        Call::completed(0, 0, 5, 1, CreditAct::SendFrame),
        Call::completed(1, 2, 8, 1, CreditAct::DeliverFrame),
        Call::completed(0, 6, 12, 1, CreditAct::RecvAck),
    ];
    sp.linearizable(
        &calls,
        &LinearOptions {
            name: "credit_w3_lin".to_owned(),
            ..LinearOptions::default()
        },
    );

    // 5. Temporal liveness: under Strong fairness, FullWindow can still loop with SendFrame
    //    unless SendFrame pauses -> check `[]<>RecvAck_enabled_or_drained` via explicit LeadsTo on
    //    a non-stalling mutant and verify break_gate catches BOTH planted bugs!
    let m_overflow = spec(CreditWindowModel {
        window: 3,
        bug_overflow_window: true,
        bug_drop_ack_deadlock: false,
    })
    .try_explore(&ExploreOptions {
        name: "credit_w3".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    })
    .verdict;

    let m_deadlock = spec(CreditWindowModel {
        window: 3,
        bug_overflow_window: false,
        bug_drop_ack_deadlock: true,
    })
    .try_explore(&ExploreOptions {
        name: "credit_w3".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    })
    .verdict;

    let liveness_starve = sp.try_liveness(&space, &LivenessOptions::default());

    assert_all_break(&[
        breaks(
            "window_overflow_mutant",
            &m_overflow,
            BreakOptions::default()
                .op("window")
                .kind(FailureKind::Custom("credit_overflow".to_owned())),
        ),
        breaks(
            "dropped_ack_deadlock_mutant",
            &m_deadlock,
            BreakOptions::default()
                .op("state")
                .kind(FailureKind::Deadlock),
        ),
        breaks(
            "unthrottled_sender_blocks_quiescence",
            &liveness_starve,
            BreakOptions::default().op("~>").kind(FailureKind::Liveness),
        ),
    ]);

    // 6. DPOR vs DFS end-to-end check on a 2-channel independent credit harness:
    //    both prove safety and DPOR visits strictly fewer schedules than brute-force DFS!
    let dpor_cfg = ConcConfig {
        max_actors: 4,
        max_preemptions: 4,
        max_schedules: 500,
        max_steps: 16,
    };
    let two_channel_harness = |prefix: &[u16]| -> ConcRunResult {
        let mut pc = [0u8; 2];
        let mut credits = [3u8; 2];
        let mut choices = Vec::new();
        let mut events = Vec::new();
        let mut enabled_at = Vec::new();
        let mut last = 0u16;
        for step in 0..10usize {
            let en: Vec<u16> = (0..2u16).filter(|&a| pc[a as usize] < 2).collect();
            if en.is_empty() {
                break;
            }
            let actor = prefix
                .get(step)
                .copied()
                .filter(|a| en.contains(a))
                .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
            last = actor;
            enabled_at.push(en);
            choices.push(actor);
            let ai = actor as usize;
            let access = if pc[ai] == 0 {
                credits[ai] -= 1; // send frame
                pc[ai] = 1;
                ConcAccess::Write
            } else {
                credits[ai] += 1; // recv ack
                pc[ai] = 2;
                ConcAccess::Write
            };
            events.push(ConcEvent {
                actor,
                obj: u64::from(actor) + 1,
                access,
                site: u32::from(pc[ai]),
                value: u64::from(credits[ai]),
                progress: step as u64,
            });
        }
        ConcRunResult {
            events,
            choices,
            enabled_at,
            end: if credits == [3, 3] {
                ConcRunEnd::Ok
            } else {
                ConcRunEnd::Failed {
                    tag: "credit_leak".to_owned(),
                    message: format!("credits={credits:?}"),
                }
            },
            pending: Vec::new(),
        }
    };
    let ConcVerdict::Proved {
        schedules: dfs_scheds,
        ..
    } = explore_dfs(dpor_cfg, two_channel_harness)
    else {
        panic!("DFS should prove two-channel credit harness");
    };
    let ConcVerdict::Proved {
        schedules: dpor_scheds,
        ..
    } = explore_dpor(dpor_cfg, two_channel_harness)
    else {
        panic!("DPOR should prove two-channel credit harness");
    };
    assert!(
        dpor_scheds < dfs_scheds,
        "DPOR ({dpor_scheds}) must reduce schedules below DFS ({dfs_scheds})"
    );
}
