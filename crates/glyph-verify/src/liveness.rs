//! Iterative Tarjan SCC temporal liveness checker under Weak and Strong fairness.
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/liveness.blood`, MIT License — see `NOTICE`).
//!
//! Decides `Eventually` (`<>P`), `AlwaysEventually` (`[]<>P`), `EventuallyAlways` (`<>[]P`), and
//! `LeadsTo` (`P ~> Q`) under up to 64 fairness laws (`Weak` / `Strong`) using an explicit-stack
//! iterative Tarjan SCC algorithm (immune to call-stack overflow), Streett strong-fairness
//! iterative state pruning, shortest-leg fair cycle construction, and concrete lasso replay
//! certification.
//!
//! Deadlocked states (no legal outgoing actions) count as infinite stuttering runs, so a reachable
//! deadlock where `¬P` holds is a counterexample to `<>P` / `[]<>P` / `<>[]P` (and to `P ~> Q` if
//! `P` held along the prefix without `Q`).

use std::collections::HashSet;
use std::hash::Hash;

use crate::model::{
    resolve_suite, Exact, FailureId, FailureKind, Model, Proof, ProofStats, Spec, SymmetryMode,
    UnknownReason, Witness,
};
use crate::space::{init_index_of, Arrival, Space, StateId};

/// Temporal liveness property over the model's predicate enum `P`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Property<P> {
    /// `<>P`: every fair run eventually visits a state where `P` holds.
    Eventually { pred: P },
    /// `[]<>P`: every fair run visits `P` infinitely often (starvation freedom).
    AlwaysEventually { pred: P },
    /// `<>[]P`: every fair run eventually stays in `P` forever (convergence).
    EventuallyAlways { pred: P },
    /// `P ~> Q`: whenever `trigger` holds, `response` eventually holds.
    LeadsTo { trigger: P, response: P },
}

impl<P> Property<P> {
    const fn op_name(&self) -> &'static str {
        match self {
            Self::Eventually { .. } => "<>",
            Self::AlwaysEventually { .. } => "[]<>",
            Self::EventuallyAlways { .. } => "<>[]",
            Self::LeadsTo { .. } => "~>",
        }
    }
}

/// Fairness assumption over the model's law enum `K`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fairness<K> {
    /// Weak fairness (WF): a law continuously enabled in every state of a cycle must be taken.
    Weak { law: K },
    /// Strong fairness (SF): a law enabled in *any* state of a cycle must be taken.
    Strong { law: K },
}

/// Temporal specification pairing predicates `P` and fairness laws `K` with a [`Model`].
pub trait Temporal<S, A, P, K> {
    /// Whether predicate `p` holds in `state`.
    fn holds(&self, p: &P, state: &S) -> bool;
    /// Fairness law that `action` satisfies, if any (default: `None`).
    fn law(&self, _action: &A) -> Option<K> {
        None
    }
    /// Distinct bit index `0..=63` for `law` (default: `0`, sufficient for unfair or single-law
    /// models; distinct laws sharing a bit fail closed with [`FailureKind::DuplicateLawBit`]).
    fn law_bit(&self, _law: &K) -> u8 {
        0
    }
    /// Populate the temporal properties and fairness assumptions (used by [`Spec::try_liveness`]).
    fn properties(&self, _props: &mut Vec<Property<P>>, _fair: &mut Vec<Fairness<K>>) {}
}

/// Options for [`Spec::try_liveness`] / [`Spec::liveness`] / [`Spec::try_liveness_of`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LivenessOptions {
    pub name: String,
}

/// Compact Compressed Sparse Row graph built once from `Model` + `Space`.
pub(crate) struct Csr<A> {
    pub(crate) off: Vec<usize>,
    pub(crate) dst: Vec<StateId>,
    pub(crate) acts: Vec<A>,
}

impl<A> Csr<A> {
    #[inline]
    pub(crate) fn out_range(&self, v: StateId) -> std::ops::Range<usize> {
        let i = v.index();
        self.off[i]..self.off[i + 1]
    }
}

/// Recompute CSR transitions directly from `model` over `space`, verifying bijective root
/// agreement and closedness (every legal edge lands inside `space.seen`).
pub(crate) fn csr_of<M, S, A, C, G>(model: &M, space: &Space<S, A, G>) -> Option<Csr<A>>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone,
    C: SymmetryMode<M, S>,
{
    let n = space.states.len();
    let mut is_root = vec![false; n];
    let mut inits = Vec::new();
    model.init(&mut inits);
    for init_s in &inits {
        let key = C::canonical_key(model, init_s);
        let hit = match &key {
            Some(k) => space.seen.get(k).copied(),
            None => space.seen.get(init_s).copied(),
        }?;
        if hit.index() >= n {
            return None;
        }
        if !space.symmetry && space.states[hit.index()] != *init_s {
            return None;
        }
        is_root[hit.index()] = true;
    }
    for (i, &root_flag) in is_root.iter().enumerate() {
        let recorded = matches!(space.arrivals[i], Arrival::Root);
        if recorded != root_flag {
            return None;
        }
    }

    let mut off = vec![0usize; n + 1];
    let mut dst = Vec::new();
    let mut acts = Vec::new();
    let mut offered = Vec::new();
    for (i, off_slot) in off.iter_mut().enumerate().take(n) {
        *off_slot = acts.len();
        offered.clear();
        model.actions(&space.states[i], &mut offered);
        for a in &offered {
            if let Some(next_s) = model.step(&space.states[i], a) {
                let key = C::canonical_key(model, &next_s);
                let target = match &key {
                    Some(k) => space.seen.get(k).copied(),
                    None => space.seen.get(&next_s).copied(),
                }?;
                dst.push(target);
                acts.push(a.clone());
            }
        }
    }
    off[n] = acts.len();
    Some(Csr { off, dst, acts })
}

struct Tree {
    prev: Vec<StateId>,
    via: Vec<usize>,
}

fn tree_root(prev: &[StateId], mut id: StateId) -> StateId {
    loop {
        let up = prev[id.index()];
        if up == id {
            return id;
        }
        id = up;
    }
}

fn trace_back<A: Clone>(
    prev: &[StateId],
    via: &[usize],
    acts: &[A],
    mut cur: StateId,
    path: &mut Vec<A>,
) {
    let mut rev = Vec::new();
    loop {
        let up = prev[cur.index()];
        if up == cur {
            break;
        }
        rev.push(via[cur.index()]);
        cur = up;
    }
    for &e in rev.iter().rev() {
        path.push(acts[e].clone());
    }
}

struct Live<A> {
    csr: Csr<A>,
    law: Vec<u64>,
    en: Vec<u64>,
    weak: u64,
    strong: u64,
    sccs: u64,
    fair: u64,
    fair_seen: HashSet<Vec<u32>>,
    seen: Vec<u32>,
    epoch: u32,
    prev: Vec<StateId>,
    via: Vec<usize>,
    queue: Vec<StateId>,
    reach: Vec<bool>,
    reach_depth: Vec<u32>,
    stem_prev: Vec<StateId>,
    stem_via: Vec<usize>,
    reach_states: u64,
    reach_edges: u64,
    max_depth: u32,
}

fn law_bits<M, S, A, P, K>(model: &M, act: &A) -> u64
where
    M: Temporal<S, A, P, K>,
{
    match model.law(act) {
        Some(l) => {
            let b = u64::from(model.law_bit(&l));
            if b < 64 {
                1u64 << b
            } else {
                0
            }
        }
        None => 0,
    }
}

fn prop_holds_target<M, S, A, P, K>(model: &M, prop: &Property<P>, state: &S) -> bool
where
    M: Temporal<S, A, P, K>,
{
    match prop {
        Property::Eventually { pred }
        | Property::AlwaysEventually { pred }
        | Property::EventuallyAlways { pred } => model.holds(pred, state),
        Property::LeadsTo { response, .. } => model.holds(response, state),
    }
}

fn live_of<M, S, A, P, K, C>(
    model: &M,
    space: &Space<S, A, C>,
    csr: Csr<A>,
    weak: u64,
    strong: u64,
) -> Live<A>
where
    M: Temporal<S, A, P, K>,
{
    let n = space.states.len();
    let mask = weak | strong;
    let mut law = vec![0u64; csr.acts.len()];
    let mut en = vec![0u64; n];
    for (i, en_slot) in en.iter_mut().enumerate() {
        let lo = csr.off[i];
        let hi = csr.off[i + 1];
        for (law_slot, act) in law[lo..hi].iter_mut().zip(&csr.acts[lo..hi]) {
            let b = law_bits(model, act) & mask;
            *law_slot = b;
            *en_slot |= b;
        }
    }

    let mut reach = vec![false; n];
    let mut reach_depth = vec![0u32; n];
    let mut stem_prev = vec![StateId(0); n];
    let mut stem_via = vec![0usize; n];
    let mut bfs_q = Vec::new();
    let mut reach_states = 0u64;
    let mut reach_edges = 0u64;
    let mut max_depth = 0u32;

    for i in 0..n {
        if matches!(space.arrivals[i], Arrival::Root) {
            let sid = StateId(i as u32);
            reach[i] = true;
            stem_prev[i] = sid;
            bfs_q.push(sid);
            reach_states += 1;
        }
    }
    let mut qh = 0usize;
    while qh < bfs_q.len() {
        let u = bfs_q[qh];
        qh += 1;
        let ud = reach_depth[u.index()];
        let range = csr.out_range(u);
        reach_edges = reach_edges.saturating_add(range.len() as u64);
        for e in range {
            let w = csr.dst[e];
            let wi = w.index();
            if !reach[wi] {
                let wd = ud.saturating_add(1);
                reach[wi] = true;
                reach_depth[wi] = wd;
                max_depth = max_depth.max(wd);
                stem_prev[wi] = u;
                stem_via[wi] = e;
                bfs_q.push(w);
                reach_states += 1;
            }
        }
    }

    Live {
        csr,
        law,
        en,
        weak,
        strong,
        sccs: 0,
        fair: 0,
        fair_seen: HashSet::new(),
        seen: vec![0u32; n],
        epoch: 0,
        prev: vec![StateId(0); n],
        via: vec![0usize; n],
        queue: Vec::new(),
        reach,
        reach_depth,
        stem_prev,
        stem_via,
        reach_states,
        reach_edges,
        max_depth,
    }
}

#[derive(Clone, Copy)]
enum Goal {
    Disabled { bit: u64 },
    Takes { bit: u64 },
    Into { entry: StateId },
}

fn seek<A: Clone>(
    lv: &mut Live<A>,
    scc: &[u32],
    stamp: u32,
    from: StateId,
    goal: Goal,
    path: &mut Vec<A>,
) -> Option<StateId> {
    lv.epoch = lv.epoch.wrapping_add(1);
    if lv.epoch == 0 {
        lv.seen.fill(0);
        lv.epoch = 1;
    }
    lv.queue.clear();
    lv.queue.push(from);
    lv.seen[from.index()] = lv.epoch;
    lv.prev[from.index()] = from;

    let mut head = 0usize;
    while head < lv.queue.len() {
        let v = lv.queue[head];
        head += 1;
        if let Goal::Disabled { bit } = goal {
            if (lv.en[v.index()] & bit) == 0 {
                trace_back(&lv.prev, &lv.via, &lv.csr.acts, v, path);
                return Some(v);
            }
        }
        for e in lv.csr.out_range(v) {
            let w = lv.csr.dst[e];
            if scc[w.index()] != stamp {
                continue;
            }
            let done = match goal {
                Goal::Takes { bit } => (lv.law[e] & bit) != 0,
                Goal::Into { entry } => w == entry,
                Goal::Disabled { .. } => false,
            };
            if done {
                trace_back(&lv.prev, &lv.via, &lv.csr.acts, v, path);
                path.push(lv.csr.acts[e].clone());
                return Some(w);
            }
            if lv.seen[w.index()] != lv.epoch {
                lv.seen[w.index()] = lv.epoch;
                lv.prev[w.index()] = v;
                lv.via[w.index()] = e;
                lv.queue.push(w);
            }
        }
    }
    None
}

fn fair_cycle<A: Clone>(
    lv: &mut Live<A>,
    scc: &[u32],
    stamp: u32,
    entry: StateId,
    enabled: u64,
    taken: u64,
) -> Option<Vec<A>> {
    let mut cycle = Vec::new();
    let mut at = entry;
    for f in 0..64u64 {
        let bit = 1u64 << f;
        if (enabled & bit) != 0 {
            let goal = if (taken & bit) != 0 {
                Goal::Takes { bit }
            } else {
                Goal::Disabled { bit }
            };
            at = seek(lv, scc, stamp, at, goal, &mut cycle)?;
        }
    }
    if at != entry || cycle.is_empty() {
        let _ = seek(lv, scc, stamp, at, Goal::Into { entry }, &mut cycle)?;
    }
    Some(cycle)
}

fn is_deadlock<M: Model<S, A>, S, A>(model: &M, state: &S) -> bool {
    let mut offered = Vec::new();
    model.actions(state, &mut offered);
    offered.iter().all(|a| model.step(state, a).is_none())
}

fn replay_lasso<M: Model<S, A>, S: Clone + Eq, A>(
    model: &M,
    start: &S,
    stem: &[A],
    cycle: &[A],
) -> Option<Vec<S>> {
    let mut seen = Vec::with_capacity(1 + stem.len() + cycle.len());
    seen.push(start.clone());
    for a in stem {
        let nxt = model.step(seen.last().expect("non-empty"), a)?;
        seen.push(nxt);
    }
    if cycle.is_empty() {
        return is_deadlock(model, seen.last().expect("non-empty")).then_some(seen);
    }
    let turn = seen.len() - 1;
    let (last_act, prefix) = cycle.split_last()?;
    for a in prefix {
        let nxt = model.step(seen.last().expect("non-empty"), a)?;
        seen.push(nxt);
    }
    let closed = model.step(seen.last().expect("non-empty"), last_act)?;
    (closed == seen[turn]).then_some(seen)
}

fn cycle_is_fair<M, S, A, P, K>(
    model: &M,
    weak: u64,
    strong: u64,
    seen: &[S],
    turn: usize,
    cycle: &[A],
) -> bool
where
    M: Model<S, A> + Temporal<S, A, P, K>,
{
    let mut all = weak | strong;
    let mut any = 0u64;
    let mut taken = 0u64;
    let mut offered = Vec::new();
    for s in &seen[turn..] {
        offered.clear();
        model.actions(s, &mut offered);
        let mut en = 0u64;
        for a in &offered {
            if model.step(s, a).is_some() {
                en |= law_bits(model, a);
            }
        }
        all &= en;
        any |= en;
    }
    for a in cycle {
        taken |= law_bits(model, a);
    }
    (all & !taken & weak) == 0 && (any & !taken & strong) == 0
}

fn count_false<M, S, A, P, K>(model: &M, pred: &P, seen: &[S], from: usize) -> usize
where
    M: Temporal<S, A, P, K>,
{
    seen[from..]
        .iter()
        .filter(|s| !model.holds(pred, s))
        .count()
}

fn run_breaks<M, S, A, P, K>(model: &M, prop: &Property<P>, seen: &[S], turn: usize) -> bool
where
    M: Temporal<S, A, P, K>,
{
    let n = seen.len();
    match prop {
        Property::Eventually { pred } => count_false(model, pred, seen, 0) == n,
        Property::AlwaysEventually { pred } => count_false(model, pred, seen, turn) == n - turn,
        Property::EventuallyAlways { pred } => count_false(model, pred, seen, turn) > 0,
        Property::LeadsTo { trigger, response } => {
            let mut quiet = n;
            for k in (0..n).rev() {
                if model.holds(response, &seen[k]) {
                    break;
                }
                quiet = k;
            }
            quiet <= turn && count_false(model, trigger, seen, quiet) < n - quiet
        }
    }
}

struct PassPlan {
    allow: Vec<bool>,
    lead: Option<Tree>,
}

fn lead_in<M, S, A, P, K, C>(
    model: &M,
    space: &Space<S, A, C>,
    csr: &Csr<A>,
    start: &[bool],
    prop: &Property<P>,
    allow: &mut [bool],
) -> Tree
where
    M: Temporal<S, A, P, K>,
{
    let n = space.states.len();
    let mut prev = vec![StateId(0); n];
    let mut via = vec![0usize; n];
    let mut queue = Vec::new();
    for i in 0..n {
        if start[i] && !prop_holds_target(model, prop, &space.states[i]) {
            allow[i] = true;
            prev[i] = StateId(i as u32);
            queue.push(StateId(i as u32));
        }
    }
    let mut head = 0usize;
    while head < queue.len() {
        let v = queue[head];
        head += 1;
        for e in csr.out_range(v) {
            let w = csr.dst[e];
            let wi = w.index();
            if !allow[wi] && !prop_holds_target(model, prop, &space.states[wi]) {
                allow[wi] = true;
                prev[wi] = v;
                via[wi] = e;
                queue.push(w);
            }
        }
    }
    Tree { prev, via }
}

fn pick_entry<M, S, A, P, K, C>(
    model: &M,
    space: &Space<S, A, C>,
    depths: &[u32],
    members: &[StateId],
    must_violate: bool,
    prop: &Property<P>,
) -> StateId
where
    M: Temporal<S, A, P, K>,
{
    let mut pick = members[0];
    let mut best: Option<u32> = None;
    for &s in members {
        let ok = !must_violate || !prop_holds_target(model, prop, &space.states[s.index()]);
        let d = depths[s.index()];
        if ok && best.is_none_or(|b| d < b) {
            pick = s;
            best = Some(d);
        }
    }
    pick
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper assembling and certifying concrete counterexample lasso"
)]
fn violate_lasso<M, S, A, P, K, C>(
    suite: &str,
    model: &M,
    space: &Space<S, A, C>,
    lv: &Live<A>,
    prop: &Property<P>,
    plan: &PassPlan,
    entry: StateId,
    cycle: Vec<A>,
) -> Proof<A>
where
    M: Model<S, A> + Temporal<S, A, P, K>,
    S: Clone + Eq,
    A: Clone,
{
    let lead_root = match &plan.lead {
        Some(t) => tree_root(&t.prev, entry),
        None => entry,
    };
    let mut stem = Vec::new();
    trace_back(
        &lv.stem_prev,
        &lv.stem_via,
        &lv.csr.acts,
        lead_root,
        &mut stem,
    );
    if let Some(t) = &plan.lead {
        trace_back(&t.prev, &t.via, &lv.csr.acts, entry, &mut stem);
    }
    let op = prop.op_name();
    let root_id = tree_root(&lv.stem_prev, lead_root);
    let root_state = &space.states[root_id.index()];
    let Some(root_idx) = init_index_of(model, root_state) else {
        let (reason, detail) = if space.symmetry {
            (
                UnknownReason::FoldedLiveness,
                format!("{suite} {op} breaks only from a folded root representative absent from Model::init"),
            )
        } else {
            (
                UnknownReason::IncompleteSpace,
                format!("{suite} {op} breaks from a root state absent from Model::init"),
            )
        };
        return Proof::Unknown { reason, detail };
    };

    let Some(seen) = replay_lasso(model, root_state, &stem, &cycle) else {
        let (reason, detail) = if space.symmetry {
            (
                UnknownReason::FoldedLiveness,
                format!("{suite} {op} breaks only after folding symmetric states: quotient cycle has no concrete run"),
            )
        } else {
            (
                UnknownReason::DriftedReplay,
                format!(
                    "{suite} {op} witness lasso could not be replayed concretely against Model"
                ),
            )
        };
        return Proof::Unknown { reason, detail };
    };

    let turn = stem.len();
    if !cycle_is_fair(model, lv.weak, lv.strong, &seen, turn, &cycle)
        || !run_breaks(model, prop, &seen, turn)
    {
        let (reason, detail) = if space.symmetry {
            (
                UnknownReason::FoldedLiveness,
                format!("{suite} {op} breaks only after folding symmetric states: concrete replay is unfair or satisfies property"),
            )
        } else {
            (
                UnknownReason::DriftedReplay,
                format!(
                    "{suite} {op} witness lasso concrete replay is unfair or satisfies property"
                ),
            )
        };
        return Proof::Unknown { reason, detail };
    }

    let detail = if cycle.is_empty() {
        format!(
            "{suite} {op} breaks: a run deadlocks {} steps in and stutters forever",
            stem.len()
        )
    } else {
        format!(
            "{suite} {op} breaks: a {}-step cycle entered {} steps in runs forever",
            cycle.len(),
            stem.len()
        )
    };
    Proof::Violated {
        id: FailureId::in_suite(suite, op, FailureKind::Liveness),
        detail,
        witness: Witness::Lasso {
            stem,
            cycle,
            root: Some(root_idx),
        },
        secondary: Vec::new(),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal Streett SCC decision helper over Tarjan component state"
)]
fn decide_scc<M, S, A, P, K, C>(
    suite: &str,
    model: &M,
    space: &Space<S, A, C>,
    lv: &mut Live<A>,
    prop: &Property<P>,
    plan: &mut PassPlan,
    members: &[StateId],
    scc: &[u32],
    stamp: u32,
    fresh: &mut Vec<StateId>,
) -> Option<Proof<A>>
where
    M: Model<S, A> + Temporal<S, A, P, K>,
    S: Clone + Eq,
    A: Clone,
{
    let settles = matches!(prop, Property::EventuallyAlways { .. });
    let mut all = lv.weak | lv.strong;
    let mut any = 0u64;
    let mut taken = 0u64;
    let mut internal = false;
    let mut legal = 0usize;
    let mut unsettled = false;

    for &v in members {
        if settles && !prop_holds_target(model, prop, &space.states[v.index()]) {
            unsettled = true;
        }
        let range = lv.csr.out_range(v);
        legal += range.len();
        for e in range {
            if scc[lv.csr.dst[e].index()] == stamp {
                taken |= lv.law[e];
                internal = true;
            }
        }
        all &= lv.en[v.index()];
        any |= lv.en[v.index()];
    }

    // Transient singleton (no self-loop and has outgoing edges) cannot repeat forever.
    if !internal && legal != 0 {
        return None;
    }
    // Weakly unfair component: a weak law enabled in every state is never taken inside.
    if (all & !taken & lv.weak) != 0 {
        return None;
    }
    // Streett strong-fairness refinement: strip states enabling starved strong laws and re-search.
    let starved = any & !taken & lv.strong;
    if starved != 0 {
        for &v in members {
            if (lv.en[v.index()] & starved) != 0 {
                plan.allow[v.index()] = false;
            } else {
                fresh.push(v);
            }
        }
        return None;
    }

    let mut key: Vec<u32> = members.iter().map(|s| s.0).collect();
    key.sort_unstable();
    if lv.fair_seen.insert(key) {
        lv.fair += 1;
    }

    if settles && !unsettled {
        return None;
    }

    let entry = pick_entry(model, space, &lv.reach_depth, members, settles, prop);
    let cycle = if internal {
        match fair_cycle(lv, scc, stamp, entry, any, taken) {
            Some(c) => c,
            None => {
                return Some(Proof::Unknown {
                    reason: UnknownReason::Internal,
                    detail: format!(
                        "{suite} {}: fair component has no fair cycle through entry state",
                        prop.op_name()
                    ),
                });
            }
        }
    } else {
        Vec::new()
    };
    Some(violate_lasso(
        suite, model, space, lv, prop, plan, entry, cycle,
    ))
}

#[derive(Clone, Copy)]
struct TarjanFrame {
    at: StateId,
    cursor: usize,
}

fn run_tarjan_pass<M, S, A, P, K, C>(
    suite: &str,
    model: &M,
    space: &Space<S, A, C>,
    lv: &mut Live<A>,
    prop: &Property<P>,
    plan: &mut PassPlan,
) -> Option<Proof<A>>
where
    M: Model<S, A> + Temporal<S, A, P, K>,
    S: Clone + Eq,
    A: Clone,
{
    let n = space.states.len();
    let mut index: Vec<Option<u32>> = vec![None; n];
    let mut low = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut scc = vec![0u32; n];
    let mut frames: Vec<TarjanFrame> = Vec::new();
    let mut active: Vec<StateId> = Vec::new();
    let mut members: Vec<StateId> = Vec::new();
    let mut fresh: Vec<StateId> = Vec::new();
    let mut roots: Vec<StateId> = (0..n)
        .rev()
        .filter(|&i| plan.allow[i])
        .map(|i| StateId(i as u32))
        .collect();

    let mut clock = 0u32;
    let mut stamps = 0u32;

    loop {
        let mut visit: Option<usize> = None;
        if let Some(top) = frames.last_mut() {
            let at = top.at.index();
            let end = lv.csr.off[at + 1];
            if top.cursor < end {
                let e = top.cursor;
                top.cursor += 1;
                let w = lv.csr.dst[e].index();
                if plan.allow[w] {
                    match index[w] {
                        None => visit = Some(w),
                        Some(wi) if on_stack[w] && wi < low[at] => low[at] = wi,
                        Some(_) => {}
                    }
                }
            } else {
                let finished_at = top.at;
                if index[at] == Some(low[at]) {
                    stamps = stamps.wrapping_add(1);
                    lv.sccs += 1;
                    members.clear();
                    while let Some(s) = active.pop() {
                        on_stack[s.index()] = false;
                        scc[s.index()] = stamps;
                        members.push(s);
                        if s == finished_at {
                            break;
                        }
                    }
                    if let Some(verdict) = decide_scc(
                        suite, model, space, lv, prop, plan, &members, &scc, stamps, &mut fresh,
                    ) {
                        return Some(verdict);
                    }
                    for &s in &fresh {
                        index[s.index()] = None;
                        roots.push(s);
                    }
                    fresh.clear();
                }
                frames.pop();
                if let Some(parent) = frames.last() {
                    let p = parent.at.index();
                    if low[at] < low[p] {
                        low[p] = low[at];
                    }
                }
            }
        } else {
            let s = roots.pop()?;
            if index[s.index()].is_none() && plan.allow[s.index()] {
                visit = Some(s.index());
            }
        }

        if let Some(v) = visit {
            index[v] = Some(clock);
            low[v] = clock;
            clock += 1;
            on_stack[v] = true;
            let sid = StateId(v as u32);
            active.push(sid);
            frames.push(TarjanFrame {
                at: sid,
                cursor: lv.csr.off[v],
            });
        }
    }
}

fn decide_property<M, S, A, P, K, C>(
    suite: &str,
    model: &M,
    space: &Space<S, A, C>,
    lv: &mut Live<A>,
    prop: &Property<P>,
) -> Option<Proof<A>>
where
    M: Model<S, A> + Temporal<S, A, P, K>,
    S: Clone + Eq,
    A: Clone,
{
    let n = space.states.len();
    let mut allow = vec![false; n];
    let mut start = vec![false; n];
    for i in 0..n {
        if !lv.reach[i] {
            continue;
        }
        match prop {
            Property::Eventually { .. } => start[i] = matches!(space.arrivals[i], Arrival::Root),
            Property::LeadsTo { trigger, .. } => start[i] = model.holds(trigger, &space.states[i]),
            Property::AlwaysEventually { pred } => allow[i] = !model.holds(pred, &space.states[i]),
            Property::EventuallyAlways { .. } => allow[i] = true,
        }
    }
    let lead = if matches!(prop, Property::Eventually { .. } | Property::LeadsTo { .. }) {
        Some(lead_in(model, space, &lv.csr, &start, prop, &mut allow))
    } else {
        None
    };
    let mut plan = PassPlan { allow, lead };
    run_tarjan_pass(suite, model, space, lv, prop, &mut plan)
}

fn dup_law_bit<A>(suite: &str, bit: u8, msg: &str) -> Proof<A> {
    Proof::Violated {
        id: FailureId::in_suite(suite, "fairness", FailureKind::DuplicateLawBit),
        detail: format!(
            "{suite}: {msg} (bit {bit}); every fairness law must use a distinct bit in 0..=63"
        ),
        witness: Witness::Lasso {
            stem: Vec::new(),
            cycle: Vec::new(),
            root: None,
        },
        secondary: Vec::new(),
    }
}

fn liveness_in<M, S, A, P, K, C>(
    suite: &str,
    model: &M,
    space: &Space<S, A, C>,
    props: &[Property<P>],
    fair: &[Fairness<K>],
) -> Proof<A>
where
    M: Model<S, A> + Temporal<S, A, P, K>,
    S: Clone + Eq + Hash,
    A: Clone,
    K: Clone + Eq,
    C: SymmetryMode<M, S>,
{
    if props.is_empty() {
        return Proof::Unknown {
            reason: UnknownReason::EmptyProperties,
            detail: format!("{suite}: no temporal properties supplied, so nothing is proved"),
        };
    }
    if !space.exhausted {
        return Proof::Unknown {
            reason: UnknownReason::IncompleteSpace,
            detail: format!("{suite}: exploration stopped before exhausting state space"),
        };
    }

    let mut owners: Vec<Option<K>> = vec![None; 64];
    let mut weak = 0u64;
    let mut strong = 0u64;
    for f in fair {
        let (law, is_strong) = match f {
            Fairness::Weak { law } => (law, false),
            Fairness::Strong { law } => (law, true),
        };
        let b = model.law_bit(law);
        if b > 63 {
            return Proof::Unknown {
                reason: UnknownReason::InvalidSpec,
                detail: format!("{suite}: fairness law bit {b} exceeds max bit 63"),
            };
        }
        let bit = 1u64 << b;
        if let Some(prev) = &owners[b as usize] {
            if prev != law {
                return dup_law_bit(suite, b, "two distinct fairness laws share one bit");
            }
            return dup_law_bit(suite, b, "duplicate fairness entry for the same law");
        }
        owners[b as usize] = Some(law.clone());
        if is_strong {
            strong |= bit;
        } else {
            weak |= bit;
        }
    }

    let Some(csr) = csr_of::<M, S, A, C, C>(model, space) else {
        return Proof::Unknown {
            reason: UnknownReason::IncompleteSpace,
            detail: format!("{suite}: Space roots or transitions do not match Model"),
        };
    };

    // Check graph edge laws against bit owners so undeclared bit collisions fail closed.
    for a in &csr.acts {
        if let Some(l) = model.law(a) {
            let b = model.law_bit(&l);
            if b > 63 {
                return Proof::Unknown {
                    reason: UnknownReason::InvalidSpec,
                    detail: format!("{suite}: action law bit {b} exceeds max bit 63"),
                };
            }
            if let Some(owner) = &owners[b as usize] {
                if *owner != l {
                    return dup_law_bit(
                        suite,
                        b,
                        "action fairness law collides on an existing bit",
                    );
                }
            }
        }
    }

    let mut lv = live_of(model, space, csr, weak, strong);
    for prop in props {
        if let Some(verdict) = decide_property(suite, model, space, &mut lv, prop) {
            return verdict;
        }
    }

    if space.symmetry {
        return Proof::Unknown {
            reason: UnknownReason::FoldedLiveness,
            detail: format!(
                "{suite}: no quotient counterexample found, but folded spaces cannot prove liveness"
            ),
        };
    }

    Proof::Proved {
        stats: ProofStats::Graph {
            states: lv.reach_states,
            edges: lv.reach_edges,
            depth: lv.max_depth,
            folded: 0,
            sccs: lv.sccs,
            fair: lv.fair,
        },
    }
}

impl<M, S, A, C> Spec<M, S, A, C>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone,
    C: SymmetryMode<M, S>,
{
    /// Pure temporal liveness check over properties returned by [`Temporal::properties`].
    #[must_use]
    pub fn try_liveness<P, K>(&self, space: &Space<S, A, C>, options: &LivenessOptions) -> Proof<A>
    where
        M: Temporal<S, A, P, K>,
        K: Clone + Eq,
    {
        let suite = resolve_suite(&options.name, "liveness");
        let mut props = Vec::new();
        let mut fair = Vec::new();
        self.model.properties(&mut props, &mut fair);
        liveness_in(suite, &self.model, space, &props, &fair)
    }

    /// Pure temporal liveness check over explicit `props` and `fair` lists.
    #[must_use]
    pub fn try_liveness_of<P, K>(
        &self,
        space: &Space<S, A, C>,
        props: &[Property<P>],
        fair: &[Fairness<K>],
        options: &LivenessOptions,
    ) -> Proof<A>
    where
        M: Temporal<S, A, P, K>,
        K: Clone + Eq,
    {
        let suite = resolve_suite(&options.name, "liveness");
        liveness_in(suite, &self.model, space, props, fair)
    }
}

impl<M, S, A> Spec<M, S, A, Exact>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone + std::fmt::Debug,
{
    /// Fail-by-default liveness assertion (exact spaces only; folded spaces are rejected at
    /// compile time).
    pub fn liveness<P, K>(&self, space: &Space<S, A, Exact>, options: &LivenessOptions)
    where
        M: Temporal<S, A, P, K>,
        K: Clone + Eq,
    {
        self.try_liveness(space, options).assert_proved();
    }

    /// Fail-by-default liveness assertion over explicit properties and fairness laws (exact spaces
    /// only).
    pub fn liveness_of<P, K>(
        &self,
        space: &Space<S, A, Exact>,
        props: &[Property<P>],
        fair: &[Fairness<K>],
        options: &LivenessOptions,
    ) where
        M: Temporal<S, A, P, K>,
        K: Clone + Eq,
    {
        self.try_liveness_of(space, props, fair, options)
            .assert_proved();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::spec;
    use crate::space::ExploreOptions;

    // 3-state lock/waiter model distinguishing Unfair vs Weak vs Strong fairness:
    // State 0 (Idle) -> Acquire(A) -> 1 (Busy), -> Acquire(B) -> 2 (ServedB)
    // State 1 (Busy) -> Release -> 0 (Idle)
    // State 2 (ServedB) -> Release -> 0 (Idle)
    // Notice B is only enabled in state 0 (intermittently enabled during the 0 <-> 1 loop!),
    // so Weak fairness does NOT force B to run, while Strong fairness DOES force `[]<>ServedB`!
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum LockState {
        Idle,
        BusyA,
        ServedB,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LockAct {
        TakeA,
        TakeB,
        Release,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LockPred {
        ServedB,
        BusyA,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LockLaw {
        BProgress,
        ReleaseProgress,
    }

    struct LockModel;

    impl Model<LockState, LockAct> for LockModel {
        fn init(&self, out: &mut Vec<LockState>) {
            out.push(LockState::Idle);
        }
        fn actions(&self, s: &LockState, out: &mut Vec<LockAct>) {
            match s {
                LockState::Idle => {
                    out.push(LockAct::TakeA);
                    out.push(LockAct::TakeB);
                }
                LockState::BusyA | LockState::ServedB => out.push(LockAct::Release),
            }
        }
        fn step(&self, s: &LockState, a: &LockAct) -> Option<LockState> {
            match (s, a) {
                (LockState::Idle, LockAct::TakeA) => Some(LockState::BusyA),
                (LockState::Idle, LockAct::TakeB) => Some(LockState::ServedB),
                (LockState::BusyA | LockState::ServedB, LockAct::Release) => Some(LockState::Idle),
                _ => None,
            }
        }
    }

    impl Temporal<LockState, LockAct, LockPred, LockLaw> for LockModel {
        fn holds(&self, p: &LockPred, s: &LockState) -> bool {
            match p {
                LockPred::ServedB => *s == LockState::ServedB,
                LockPred::BusyA => *s == LockState::BusyA,
            }
        }
        fn law(&self, a: &LockAct) -> Option<LockLaw> {
            match a {
                LockAct::TakeB => Some(LockLaw::BProgress),
                LockAct::Release => Some(LockLaw::ReleaseProgress),
                LockAct::TakeA => None,
            }
        }
        fn law_bit(&self, law: &LockLaw) -> u8 {
            match law {
                LockLaw::BProgress => 0,
                LockLaw::ReleaseProgress => 1,
            }
        }
    }

    #[test]
    fn strong_fairness_proves_starvation_freedom_where_weak_fairness_yields_lasso() {
        let sp = spec(LockModel);
        let space = sp.explore(&ExploreOptions {
            deadlock: true,
            ..ExploreOptions::default()
        });
        let props = [
            Property::AlwaysEventually {
                pred: LockPred::ServedB,
            },
            Property::LeadsTo {
                trigger: LockPred::BusyA,
                response: LockPred::ServedB,
            },
        ];

        // Under Weak fairness only, the Idle <-> BusyA cycle starves TakeB (not continuously enabled).
        let weak_verdict = sp.try_liveness_of(
            &space,
            &props,
            &[
                Fairness::Weak {
                    law: LockLaw::BProgress,
                },
                Fairness::Weak {
                    law: LockLaw::ReleaseProgress,
                },
            ],
            &LivenessOptions::default(),
        );
        let Proof::Violated {
            id,
            witness: Witness::Lasso { cycle, .. },
            ..
        } = weak_verdict
        else {
            panic!("expected Weak fairness counterexample lasso, got {weak_verdict:?}");
        };
        assert_eq!(id.kind, FailureKind::Liveness);
        assert_eq!(cycle.len(), 2);

        // Under Strong fairness for TakeB, the Idle <-> BusyA loop is pruned and []<>ServedB + BusyA ~> ServedB are PROVED!
        let strong_verdict = sp.try_liveness_of(
            &space,
            &props,
            &[
                Fairness::Strong {
                    law: LockLaw::BProgress,
                },
                Fairness::Weak {
                    law: LockLaw::ReleaseProgress,
                },
            ],
            &LivenessOptions::default(),
        );
        strong_verdict.assert_proved();
    }

    #[test]
    fn streett_subcomponent_research_deadlock_stutter_and_weak_fairness_all_hold() {
        // 1. Streett sub-component re-search:
        //    SCC {0, 1, 2} has ¬P everywhere; law L is enabled ONLY in state 2 (transition 2 -> 3
        //    where P holds), never taken inside {0, 1, 2}. Strong fairness removes state 2,
        //    leaving sub-SCC {0, 1} (where L is NOT enabled) which STILL violates []<>P!
        struct SubSccModel;
        impl Model<u8, (u8, u8)> for SubSccModel {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, &s: &u8, out: &mut Vec<(u8, u8)>) {
                match s {
                    0 => out.push((0, 1)),
                    1 => {
                        out.push((1, 0));
                        out.push((1, 2));
                    }
                    2 => {
                        out.push((2, 0));
                        out.push((2, 3));
                    }
                    3 => out.push((3, 3)),
                    _ => {}
                }
            }
            fn step(&self, &s: &u8, &(from, to): &(u8, u8)) -> Option<u8> {
                (s == from).then_some(to)
            }
        }
        impl Temporal<u8, (u8, u8), (), ()> for SubSccModel {
            fn holds(&self, _: &(), &s: &u8) -> bool {
                s == 3
            }
            fn law(&self, &(from, to): &(u8, u8)) -> Option<()> {
                (from == 2 && to == 3).then_some(())
            }
        }
        let sp = spec(SubSccModel);
        let space = sp.explore(&ExploreOptions::default());
        let v = sp.try_liveness_of(
            &space,
            &[Property::AlwaysEventually { pred: () }],
            &[Fairness::Strong { law: () }],
            &LivenessOptions::default(),
        );
        let Proof::Violated {
            witness: Witness::Lasso { cycle, .. },
            ..
        } = v
        else {
            panic!("expected sub-SCC {{0,1}} fair violation, got {v:?}");
        };
        assert_eq!(cycle.len(), 2);

        // 2. Weak fairness rejects a cycle where law is continuously enabled in every state.
        struct WeakModel;
        impl Model<u8, u8> for WeakModel {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, &s: &u8, out: &mut Vec<u8>) {
                if s == 0 {
                    out.push(0); // self-loop (unfair)
                    out.push(1); // progress action -> state 1 (P holds)
                } else {
                    out.push(1);
                }
            }
            fn step(&self, &s: &u8, &a: &u8) -> Option<u8> {
                match (s, a) {
                    (0, 0) => Some(0),
                    (0, 1) | (1, 1) => Some(1),
                    _ => None,
                }
            }
        }
        impl Temporal<u8, u8, (), ()> for WeakModel {
            fn holds(&self, _: &(), &s: &u8) -> bool {
                s == 1
            }
            fn law(&self, &a: &u8) -> Option<()> {
                (a == 1).then_some(())
            }
        }
        let wsp = spec(WeakModel);
        let wspace = wsp.explore(&ExploreOptions::default());
        assert!(wsp
            .try_liveness_of(
                &wspace,
                &[Property::Eventually { pred: () }],
                &[],
                &LivenessOptions::default()
            )
            .is_violated());
        wsp.liveness_of(
            &wspace,
            &[Property::Eventually { pred: () }],
            &[Fairness::Weak { law: () }],
            &LivenessOptions::default(),
        );

        // 3. Deadlocked state with ¬P violates <>P as a stuttering lasso (empty cycle).
        struct DeadlockModel;
        impl Model<u8, ()> for DeadlockModel {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, &s: &u8, out: &mut Vec<()>) {
                if s == 0 {
                    out.push(());
                }
            }
            fn step(&self, &s: &u8, _: &()) -> Option<u8> {
                (s == 0).then_some(1)
            }
        }
        impl Temporal<u8, (), (), ()> for DeadlockModel {
            fn holds(&self, _: &(), &s: &u8) -> bool {
                s == 2
            }
        }
        let dsp = spec(DeadlockModel);
        let dspace = dsp.explore(&ExploreOptions::default());
        let dv = dsp.try_liveness_of(
            &dspace,
            &[Property::Eventually { pred: () }],
            &[],
            &LivenessOptions::default(),
        );
        let Proof::Violated {
            witness: Witness::Lasso { stem, cycle, .. },
            ..
        } = dv
        else {
            panic!("expected deadlock stuttering violation, got {dv:?}");
        };
        assert_eq!(stem.len(), 1);
        assert!(cycle.is_empty());
    }

    #[test]
    fn differential_liveness_matches_independent_subset_oracle_on_200_random_graphs() {
        use crate::tape::Rng;

        struct RandGraph {
            n: u8,
            edges: Vec<(u8, u8, Option<u8>)>,
            p_mask: u8,
            q_mask: u8,
        }
        impl Model<u8, usize> for RandGraph {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, &s: &u8, out: &mut Vec<usize>) {
                for (idx, &(u, _, _)) in self.edges.iter().enumerate() {
                    if u == s {
                        out.push(idx);
                    }
                }
            }
            fn step(&self, &s: &u8, &idx: &usize) -> Option<u8> {
                let (u, v, _) = self.edges[idx];
                (u == s).then_some(v)
            }
        }
        impl Temporal<u8, usize, bool, u8> for RandGraph {
            fn holds(&self, &is_q: &bool, &s: &u8) -> bool {
                let mask = if is_q { self.q_mask } else { self.p_mask };
                ((mask >> s) & 1) != 0
            }
            fn law(&self, &idx: &usize) -> Option<u8> {
                self.edges[idx].2
            }
            fn law_bit(&self, &l: &u8) -> u8 {
                l
            }
        }

        // Independent brute-force subset oracle: checks every non-empty state subset S <= reachable
        // for strong connectivity (or deadlock singleton) + fairness + property violation!
        fn brute_violates(g: &RandGraph, prop: Property<bool>, weak: u8, strong: u8) -> bool {
            let n = g.n as usize;
            let mut adj = vec![0u8; n];
            let mut en = vec![0u8; n];
            for &(u, v, law) in &g.edges {
                adj[u as usize] |= 1u8 << v;
                if let Some(l) = law {
                    en[u as usize] |= 1u8 << l;
                }
            }
            // BFS reachability from 0.
            let mut reach = 1u8;
            loop {
                let mut next = reach;
                for (u, &mask) in adj.iter().enumerate() {
                    if (reach & (1 << u)) != 0 {
                        next |= mask;
                    }
                }
                if next == reach {
                    break;
                }
                reach = next;
            }
            let holds_p = |u: usize| (g.p_mask & (1 << u)) != 0;

            // Reachable without P (for <>P) and reachable from P without Q (for P ~> Q).
            let mut reach_no_p = if !holds_p(0) { 1u8 } else { 0u8 };
            loop {
                let mut next = reach_no_p;
                for (u, &mask) in adj.iter().enumerate() {
                    if (reach_no_p & (1 << u)) != 0 {
                        next |= mask & !g.p_mask;
                    }
                }
                if next == reach_no_p {
                    break;
                }
                reach_no_p = next;
            }
            let mut reach_p_no_q = reach & g.p_mask & !g.q_mask;
            loop {
                let mut next = reach_p_no_q;
                for (u, &mask) in adj.iter().enumerate() {
                    if (reach_p_no_q & (1 << u)) != 0 {
                        next |= mask & !g.q_mask;
                    }
                }
                if next == reach_p_no_q {
                    break;
                }
                reach_p_no_q = next;
            }

            for subset in 1u8..(1u8 << n) {
                if (subset & !reach) != 0 {
                    continue;
                }
                // Check whether subset can run forever: either a deadlock singleton OR strongly
                // connected with at least one internal edge.
                let mut internal_edges = 0usize;
                let mut taken = 0u8;
                let mut all_en = weak | strong;
                let mut any_en = 0u8;
                for (u, &en_u) in en.iter().enumerate() {
                    if (subset & (1 << u)) != 0 {
                        all_en &= en_u;
                        any_en |= en_u;
                    }
                }
                for &(u, v, law) in &g.edges {
                    if (subset & (1 << u)) != 0 && (subset & (1 << v)) != 0 {
                        internal_edges += 1;
                        if let Some(l) = law {
                            taken |= 1u8 << l;
                        }
                    }
                }
                let is_deadlock_sing =
                    subset.count_ones() == 1 && adj[subset.trailing_zeros() as usize] == 0;
                if !is_deadlock_sing {
                    if internal_edges == 0 {
                        continue;
                    }
                    // Verify strong connectivity inside subset.
                    let mut sc = true;
                    for u in 0..n {
                        if (subset & (1 << u)) == 0 {
                            continue;
                        }
                        let mut vis = 1u8 << u;
                        loop {
                            let mut next = vis;
                            for (x, &mask) in adj.iter().enumerate() {
                                if (vis & (1 << x)) != 0 {
                                    next |= mask & subset;
                                }
                            }
                            if next == vis {
                                break;
                            }
                            vis = next;
                        }
                        if vis != subset {
                            sc = false;
                            break;
                        }
                    }
                    if !sc {
                        continue;
                    }
                }
                // Check fairness.
                if (all_en & !taken & weak) != 0 || (any_en & !taken & strong) != 0 {
                    continue;
                }
                // Check property violation on this fair repeating subset.
                let violates = match prop {
                    Property::Eventually { .. } => (subset & !reach_no_p) == 0,
                    Property::AlwaysEventually { .. } => (subset & g.p_mask) == 0,
                    Property::EventuallyAlways { .. } => (subset & !g.p_mask) != 0,
                    Property::LeadsTo { .. } => (subset & !reach_p_no_q) == 0,
                };
                if violates {
                    return true;
                }
            }
            false
        }

        let mut rng = Rng::seeded(0x5eed_cafe);
        for case in 0..200u64 {
            let n = (3 + rng.below(3)) as u8; // 3..=5 states
            let mut edges = Vec::new();
            for u in 0..n {
                for v in 0..n {
                    if rng.below(3) == 0 {
                        let law = match rng.below(4) {
                            0 => Some(0),
                            1 => Some(1),
                            _ => None,
                        };
                        edges.push((u, v, law));
                    }
                }
            }
            let p_mask = (rng.next_u64() as u8) & ((1u8 << n) - 1);
            let q_mask = (rng.next_u64() as u8) & ((1u8 << n) - 1);
            let g = RandGraph {
                n,
                edges,
                p_mask,
                q_mask,
            };
            let weak_bits = (rng.below(4)) as u8;
            let strong_bits = ((rng.below(4)) as u8) & !weak_bits;
            let mut fair = Vec::new();
            for b in 0..2u8 {
                if (weak_bits & (1 << b)) != 0 {
                    fair.push(Fairness::Weak { law: b });
                } else if (strong_bits & (1 << b)) != 0 {
                    fair.push(Fairness::Strong { law: b });
                }
            }
            let prop = match case % 4 {
                0 => Property::Eventually { pred: false },
                1 => Property::AlwaysEventually { pred: false },
                2 => Property::EventuallyAlways { pred: false },
                _ => Property::LeadsTo {
                    trigger: false,
                    response: true,
                },
            };

            let expected_viol = brute_violates(&g, prop, weak_bits, strong_bits);
            let sp = spec(g);
            let space = sp.explore(&ExploreOptions::default());
            let verdict = sp.try_liveness_of(&space, &[prop], &fair, &LivenessOptions::default());
            assert_eq!(
                verdict.is_violated(),
                expected_viol,
                "liveness mismatch on case {case} ({prop:?}, weak={weak_bits}, strong={strong_bits}): {verdict:?}"
            );
            if !expected_viol {
                assert!(verdict.is_proved());
            }
        }
    }

    #[test]
    fn liveness_rejects_incomplete_folded_and_duplicate_law_bit_spaces() {
        use crate::model::{Symmetric, UnknownReason};

        #[derive(Clone, Copy)]
        struct TinySym;
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum TwoLaws {
            A,
            B,
        }
        impl Model<u8, u8> for TinySym {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, _: &u8, out: &mut Vec<u8>) {
                out.push(0);
                out.push(1);
            }
            fn step(&self, &s: &u8, &a: &u8) -> Option<u8> {
                Some((s + a) % 2)
            }
        }
        impl Symmetric<u8> for TinySym {
            fn canonical(&self, _: &u8) -> u8 {
                0
            }
        }
        impl Temporal<u8, u8, (), TwoLaws> for TinySym {
            fn holds(&self, _: &(), _: &u8) -> bool {
                true
            }
            fn law(&self, &a: &u8) -> Option<TwoLaws> {
                Some(if a == 0 { TwoLaws::A } else { TwoLaws::B })
            }
            fn law_bit(&self, _: &TwoLaws) -> u8 {
                0 // deliberate collision between A and B!
            }
        }

        let sp = spec(TinySym);
        let prop = [Property::AlwaysEventually { pred: () }];

        // 1. Incomplete space (max_depth: Some(1) already discovers {0, 1} so `csr_of` closes,
        //    leaving `space.exhausted == false` as the sole guard!) -> IncompleteSpace.
        let incomplete = sp
            .try_explore(&ExploreOptions {
                max_depth: Some(1),
                ..ExploreOptions::default()
            })
            .space;
        assert!(!incomplete.exhausted);
        assert!(matches!(
            sp.try_liveness_of(&incomplete, &prop, &[], &LivenessOptions::default()),
            Proof::Unknown {
                reason: UnknownReason::IncompleteSpace,
                ..
            }
        ));

        // 2. Folded symmetry space -> FoldedLiveness (cannot prove liveness on a quotient).
        let folded_sp = spec(TinySym).fold();
        let folded_space = folded_sp.explore(&ExploreOptions::default());
        assert!(matches!(
            folded_sp.try_liveness_of(&folded_space, &prop, &[], &LivenessOptions::default()),
            Proof::Unknown {
                reason: UnknownReason::FoldedLiveness,
                ..
            }
        ));

        // 3. Duplicate law bit: both two distinct laws colliding AND a repeated fairness entry for
        //    the same law MUST return DuplicateLawBit (exercising both `owners` and `csr.acts`).
        let full_space = sp.explore(&ExploreOptions::default());
        let dup_fair = [
            Fairness::Weak { law: TwoLaws::A },
            Fairness::Weak { law: TwoLaws::B },
        ];
        assert!(matches!(
            sp.try_liveness_of(&full_space, &prop, &dup_fair, &LivenessOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::DuplicateLawBit,
                    ..
                },
                ..
            }
        ));
        // Also verify duplicate same-law fairness entry when `csr.acts` has NO colliding action law,
        // exercising the `owners` loop guard directly.
        struct SingleLaw;
        impl Model<u8, ()> for SingleLaw {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, _: &u8, out: &mut Vec<()>) {
                out.push(());
            }
            fn step(&self, _: &u8, _: &()) -> Option<u8> {
                Some(0)
            }
        }
        impl Temporal<u8, (), (), TwoLaws> for SingleLaw {
            fn holds(&self, _: &(), _: &u8) -> bool {
                true
            }
            fn law(&self, _: &()) -> Option<TwoLaws> {
                Some(TwoLaws::A)
            }
            fn law_bit(&self, _: &TwoLaws) -> u8 {
                0
            }
        }
        let sl_sp = spec(SingleLaw);
        let sl_space = sl_sp.explore(&ExploreOptions::default());
        let same_law_dup = [
            Fairness::Weak { law: TwoLaws::A },
            Fairness::Weak { law: TwoLaws::A },
        ];
        assert!(matches!(
            sl_sp.try_liveness_of(&sl_space, &prop, &same_law_dup, &LivenessOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::DuplicateLawBit,
                    ..
                },
                ..
            }
        ));
    }
}
