//! Exhaustive breadth-first state-space exploration with shortest-path counterexample traces and
//! certified symmetry folding.
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/space.blood`, MIT License — see `NOTICE`).

use std::collections::HashMap;
use std::hash::Hash;
use std::marker::PhantomData;

use crate::model::{
    resolve_suite, FailureId, FailureKind, Model, Proof, ProofStats, Spec, StopReason,
    SymmetryMode, UnknownReason, Witness,
};

/// Max reachable concrete states checked when certifying [`crate::model::Symmetric::canonical`]
/// soundness in folded exploration.
pub const SYM_CONCRETE_LIMIT: u64 = 32_768;

/// Bounds and checks for [`Spec::try_explore`] / [`Spec::explore`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExploreOptions {
    pub name: String,
    pub max_states: Option<u64>,
    pub max_depth: Option<u64>,
    pub deadlock: bool,
}

#[inline]
fn past(bound: Option<u64>, n: u64) -> bool {
    bound.is_some_and(|b| n >= b)
}

/// Dense typed state index inside a [`Space`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateId(pub u32);

impl StateId {
    #[inline]
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// How a state was first reached during BFS (yields shortest counterexample prefix).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Arrival<A> {
    Root,
    Edge { from: StateId, act: A },
}

/// One explored transition recorded during BFS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceEdge<A> {
    pub from: StateId,
    pub to: StateId,
    pub act: A,
}

/// Explored state graph paired with its arrival tree, depths, and symmetry mode marker `C`.
#[derive(Clone, Debug)]
pub struct Space<S, A, C> {
    pub(crate) states: Vec<S>,
    pub(crate) arrivals: Vec<Arrival<A>>,
    pub(crate) depths: Vec<u32>,
    pub(crate) seen: HashMap<S, StateId>,
    pub(crate) queue: Vec<StateId>,
    pub(crate) generated: u64,
    pub(crate) deepest: u32,
    pub(crate) folded: u64,
    pub(crate) symmetry: bool,
    pub(crate) exhausted: bool,
    pub(crate) edges: Vec<SpaceEdge<A>>,
    _mode: PhantomData<C>,
}

impl<S, A, C> Space<S, A, C> {
    fn with_capacity(slots: usize) -> Self {
        Self {
            states: Vec::with_capacity(slots),
            arrivals: Vec::with_capacity(slots),
            depths: Vec::with_capacity(slots),
            seen: HashMap::with_capacity(slots),
            queue: Vec::with_capacity(slots),
            generated: 0,
            deepest: 0,
            folded: 0,
            symmetry: false,
            exhausted: false,
            edges: Vec::with_capacity(slots),
            _mode: PhantomData,
        }
    }

    /// Number of distinct states (or canonical representatives in folded mode) in `self`.
    #[inline]
    #[must_use]
    pub fn states_len(&self) -> usize {
        self.states.len()
    }

    /// Borrow the `idx`-th explored state in BFS admission order.
    #[inline]
    #[must_use]
    pub fn get(&self, idx: usize) -> Option<&S> {
        self.queue.get(idx).map(|id| &self.states[id.index()])
    }

    /// Borrow a state by [`StateId`].
    #[inline]
    #[must_use]
    pub fn state(&self, id: StateId) -> &S {
        &self.states[id.index()]
    }

    /// Explored edges recorded in BFS order.
    #[inline]
    #[must_use]
    pub fn edges(&self) -> &[SpaceEdge<A>] {
        &self.edges
    }

    /// Total explored transitions recorded.
    #[inline]
    #[must_use]
    pub const fn generated_edges(&self) -> u64 {
        self.generated
    }

    /// Deepest BFS distance explored.
    #[inline]
    #[must_use]
    pub const fn deepest(&self) -> u32 {
        self.deepest
    }

    /// Number of concrete states collapsed into existing canonical classes (folded mode only).
    #[inline]
    #[must_use]
    pub const fn folded_count(&self) -> u64 {
        self.folded
    }

    /// Whether this space was built in symmetry-folded mode.
    #[inline]
    #[must_use]
    pub const fn is_folded(&self) -> bool {
        self.symmetry
    }

    /// Whether the walk finished without hitting any bound or violation.
    #[inline]
    #[must_use]
    pub const fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    /// Shortest action trace from an initial state to `id`.
    #[must_use]
    pub fn trace(&self, id: StateId) -> Vec<A>
    where
        A: Clone,
    {
        let mut back = Vec::new();
        let mut cur = id;
        loop {
            match &self.arrivals[cur.index()] {
                Arrival::Root => break,
                Arrival::Edge { from, act } => {
                    back.push(act.clone());
                    cur = *from;
                }
            }
        }
        back.reverse();
        back
    }

    /// Root state id of `id`'s BFS arrival chain.
    pub(crate) fn arrival_root(&self, id: StateId) -> StateId {
        let mut cur = id;
        loop {
            match &self.arrivals[cur.index()] {
                Arrival::Root => return cur,
                Arrival::Edge { from, .. } => cur = *from,
            }
        }
    }

    fn intern(
        &mut self,
        key_opt: Option<S>,
        raw: S,
        arrival: Arrival<A>,
        depth: u32,
    ) -> (StateId, bool)
    where
        S: Clone + Eq + Hash,
    {
        let key = key_opt.unwrap_or_else(|| raw.clone());
        if let Some(&id) = self.seen.get(&key) {
            return (id, false);
        }
        let id = StateId(self.states.len() as u32);
        self.states.push(raw);
        self.arrivals.push(arrival);
        self.depths.push(depth);
        self.queue.push(id);
        self.seen.insert(key, id);
        (id, true)
    }
}

/// Result of [`Spec::try_explore`]: both the explored [`Space`] and the pure [`Proof`] verdict.
#[derive(Clone, Debug)]
pub struct Explored<S, A, C> {
    pub space: Space<S, A, C>,
    pub verdict: Proof<A>,
}

impl<M, S, A, C> Spec<M, S, A, C>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone,
    C: SymmetryMode<M, S>,
{
    /// Exhaustively explore every reachable state breadth-first under `C`, returning the built
    /// [`Space`] and pure [`Proof`].
    #[must_use]
    pub fn try_explore(&self, options: &ExploreOptions) -> Explored<S, A, C> {
        let suite = resolve_suite(&options.name, "explore");
        if C::FOLDS {
            explore_folded(suite, &self.model, options)
        } else {
            explore_exact(suite, &self.model, options)
        }
    }

    /// Fail-by-default shell over [`Self::try_explore`]: asserts [`Proof::assert_proved`] and
    /// returns the explored [`Space`].
    #[must_use]
    pub fn explore(&self, options: &ExploreOptions) -> Space<S, A, C>
    where
        A: std::fmt::Debug,
    {
        let res = self.try_explore(options);
        res.verdict.assert_proved();
        res.space
    }
}

pub(crate) fn init_index_of<M: Model<S, A>, S: Eq, A>(model: &M, state: &S) -> Option<usize> {
    let mut inits = Vec::new();
    model.init(&mut inits);
    inits.iter().position(|s| s == state)
}

fn safety_violated<A>(
    suite: &str,
    raw_bug: FailureId,
    depth: u32,
    steps: Vec<A>,
    root: Option<usize>,
) -> Proof<A> {
    let bug = raw_bug.stamped(suite);
    let detail = format!(
        "{suite} breaks {} {} after {depth} steps",
        bug.op,
        bug.kind.text()
    );
    Proof::Violated {
        id: bug,
        detail,
        witness: Witness::Trace { steps, root },
        secondary: Vec::new(),
    }
}

fn deadlock_violated<A>(suite: &str, depth: u32, steps: Vec<A>, root: Option<usize>) -> Proof<A> {
    Proof::Violated {
        id: FailureId::in_suite(suite, "state", FailureKind::Deadlock),
        detail: format!("{suite} has no legal action after {depth} steps"),
        witness: Witness::Trace { steps, root },
        secondary: Vec::new(),
    }
}

fn init_none_violated<A>(suite: &str) -> Proof<A> {
    Proof::Violated {
        id: FailureId::in_suite(suite, "model", FailureKind::InitNone),
        detail: format!("{suite}: Model::init produced no initial state"),
        witness: Witness::Trace {
            steps: Vec::new(),
            root: None,
        },
        secondary: Vec::new(),
    }
}

fn symmetry_violated<A>(
    suite: &str,
    kind: FailureKind,
    detail: String,
    steps: Vec<A>,
    root: Option<usize>,
) -> Proof<A> {
    Proof::Violated {
        id: FailureId::in_suite(suite, "symmetry", kind),
        detail,
        witness: Witness::Trace { steps, root },
        secondary: Vec::new(),
    }
}

fn explore_exact<M, S, A, C>(suite: &str, model: &M, cfg: &ExploreOptions) -> Explored<S, A, C>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone,
    C: SymmetryMode<M, S>,
{
    let mut g = Space::<S, A, C>::with_capacity(256);
    let mut init = Vec::new();
    model.init(&mut init);
    if init.is_empty() {
        return Explored {
            space: g,
            verdict: init_none_violated(suite),
        };
    }

    let mut hit_states = false;
    let mut hit_depth = false;
    for raw in init {
        if g.seen.contains_key(&raw) {
            continue;
        }
        if past(cfg.max_states, g.states.len() as u64) {
            hit_states = true;
            break;
        }
        let _ = g.intern(None, raw, Arrival::Root, 0);
    }

    let mut acts = Vec::with_capacity(16);
    let mut broken = Vec::with_capacity(4);
    let mut head = 0usize;
    while head < g.queue.len() {
        let cur_id = g.queue[head];
        head += 1;
        let cur_depth = g.depths[cur_id.index()];
        g.deepest = g.deepest.max(cur_depth);

        broken.clear();
        model.check(&g.states[cur_id.index()], &mut broken);
        if let Some(first_bug) = broken.first().cloned() {
            let root = init_index_of(model, &g.states[g.arrival_root(cur_id).index()]);
            let steps = g.trace(cur_id);
            return Explored {
                space: g,
                verdict: safety_violated(suite, first_bug, cur_depth, steps, root),
            };
        }

        acts.clear();
        model.actions(&g.states[cur_id.index()], &mut acts);
        let mut legal_count = 0usize;
        let at_depth_cap = past(cfg.max_depth, u64::from(cur_depth));

        for a in &acts {
            let Some(next_s) = model.step(&g.states[cur_id.index()], a) else {
                continue;
            };
            legal_count += 1;
            if at_depth_cap {
                hit_depth = true;
                continue;
            }
            if !g.seen.contains_key(&next_s) && past(cfg.max_states, g.states.len() as u64) {
                hit_states = true;
                continue;
            }
            let (to_id, _) = g.intern(
                None,
                next_s,
                Arrival::Edge {
                    from: cur_id,
                    act: a.clone(),
                },
                cur_depth.saturating_add(1),
            );
            g.edges.push(SpaceEdge {
                from: cur_id,
                to: to_id,
                act: a.clone(),
            });
            g.generated += 1;
        }

        if cfg.deadlock && legal_count == 0 {
            let root = init_index_of(model, &g.states[g.arrival_root(cur_id).index()]);
            let steps = g.trace(cur_id);
            return Explored {
                space: g,
                verdict: deadlock_violated(suite, cur_depth, steps, root),
            };
        }
    }

    if hit_states {
        let verdict = Proof::Bounded {
            states: g.states.len() as u64,
            edges: g.generated,
            depth: g.deepest,
            reason: StopReason::MaxStates,
        };
        Explored { space: g, verdict }
    } else if hit_depth {
        let verdict = Proof::Bounded {
            states: g.states.len() as u64,
            edges: g.generated,
            depth: g.deepest,
            reason: StopReason::MaxDepth,
        };
        Explored { space: g, verdict }
    } else {
        g.exhausted = true;
        let verdict = Proof::Proved {
            stats: ProofStats::Graph {
                states: g.states.len() as u64,
                edges: g.generated,
                depth: g.deepest,
                folded: 0,
                sccs: 0,
                fair: 0,
            },
        };
        Explored { space: g, verdict }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SigEntry {
    id: u64,
    count: u64,
}

fn sig_key_id<S: Clone + Eq + Hash>(ix: &mut HashMap<S, u64>, k: &S) -> u64 {
    if let Some(&id) = ix.get(k) {
        id
    } else {
        let id = ix.len() as u64;
        ix.insert(k.clone(), id);
        id
    }
}

fn finish_sig(raw_ids: &mut [u64]) -> Vec<SigEntry> {
    raw_ids.sort_unstable();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw_ids.len() {
        let id = raw_ids[i];
        let mut j = i + 1;
        while j < raw_ids.len() && raw_ids[j] == id {
            j += 1;
        }
        out.push(SigEntry {
            id,
            count: (j - i) as u64,
        });
        i = j;
    }
    out
}

fn sig_matches_sorted(raw_ids: &[u64], rep: &[SigEntry]) -> bool {
    let mut i = 0usize;
    let mut r = 0usize;
    while i < raw_ids.len() {
        if r >= rep.len() {
            return false;
        }
        let id = raw_ids[i];
        let mut j = i + 1;
        while j < raw_ids.len() && raw_ids[j] == id {
            j += 1;
        }
        if rep[r].id != id || rep[r].count != (j - i) as u64 {
            return false;
        }
        i = j;
        r += 1;
    }
    r == rep.len()
}

fn bfs_concrete_trace<A: Clone>(
    parents: &[usize],
    via: &[Option<A>],
    mut node: usize,
) -> (Vec<A>, usize) {
    let mut steps = Vec::new();
    while let Some(act) = &via[node] {
        steps.push(act.clone());
        node = parents[node];
    }
    steps.reverse();
    (steps, node)
}

/// Certified symmetry-folded BFS: populates the quotient graph in `Space` (one concrete
/// representative per canonical class) while verifying concrete safety, deadlocks, `canonical`
/// idempotence, and 1-step canonical-successor multiset equivalence up to `max_states` /
/// `SYM_CONCRETE_LIMIT`.
fn explore_folded<M, S, A, C>(suite: &str, model: &M, cfg: &ExploreOptions) -> Explored<S, A, C>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone,
    C: SymmetryMode<M, S>,
{
    let mut g = Space::<S, A, C>::with_capacity(256);
    g.symmetry = true;
    let mut init = Vec::new();
    model.init(&mut init);
    if init.is_empty() {
        return Explored {
            space: g,
            verdict: init_none_violated(suite),
        };
    }

    let mut concrete_seen: HashMap<S, usize> = HashMap::new();
    let mut nodes: Vec<S> = Vec::new();
    let mut parents: Vec<usize> = Vec::new();
    let mut via: Vec<Option<A>> = Vec::new();
    let mut depths: Vec<u32> = Vec::new();
    let mut rep_eids: Vec<Option<StateId>> = Vec::new();
    let mut rep_sigs: Vec<Option<Vec<SigEntry>>> = Vec::new();
    let mut rep_deadlocks: Vec<Option<bool>> = Vec::new();
    let mut sig_ix: HashMap<S, u64> = HashMap::new();

    let mut hit_states = false;
    let mut hit_limit = false;
    let mut hit_depth = false;

    for raw in init {
        if concrete_seen.contains_key(&raw) {
            continue;
        }
        if past(cfg.max_states, nodes.len() as u64) {
            hit_states = true;
            break;
        }
        if nodes.len() as u64 >= SYM_CONCRETE_LIMIT {
            hit_limit = true;
            break;
        }
        let qidx = nodes.len();
        concrete_seen.insert(raw.clone(), qidx);
        let key = C::canonical_key(model, &raw).unwrap_or_else(|| raw.clone());
        let (eid, is_new) = g.intern(Some(key), raw.clone(), Arrival::Root, 0);
        if is_new {
            while rep_sigs.len() <= eid.index() {
                rep_sigs.push(None);
                rep_deadlocks.push(None);
            }
            rep_eids.push(Some(eid));
        } else {
            g.folded += 1;
            rep_eids.push(None);
        }
        nodes.push(raw);
        parents.push(qidx);
        via.push(None);
        depths.push(0);
    }

    let mut acts = Vec::with_capacity(16);
    let mut broken = Vec::with_capacity(4);
    let mut raw_ids = Vec::with_capacity(16);
    let mut head = 0usize;

    while head < nodes.len() {
        let cur_depth = depths[head];
        g.deepest = g.deepest.max(cur_depth);
        let cur = nodes[head].clone();

        // 1. Concrete safety invariant check.
        broken.clear();
        model.check(&cur, &mut broken);
        if let Some(first_bug) = broken.first().cloned() {
            let (steps, root_node) = bfs_concrete_trace(&parents, &via, head);
            let root = init_index_of(model, &nodes[root_node]);
            return Explored {
                space: g,
                verdict: safety_violated(suite, first_bug, cur_depth, steps, root),
            };
        }

        // 2. Canonical idempotence & canonical-image safety agreement.
        let key = C::canonical_key(model, &cur).unwrap_or_else(|| cur.clone());
        if let Some(key2) = C::canonical_key(model, &key) {
            if key2 != key {
                let (steps, root_node) = bfs_concrete_trace(&parents, &via, head);
                let root = init_index_of(model, &nodes[root_node]);
                return Explored {
                    space: g,
                    verdict: symmetry_violated(
                        suite,
                        FailureKind::SymmetryNonIdempotent,
                        format!("{suite}: Symmetric::canonical is not idempotent after {cur_depth} steps"),
                        steps,
                        root,
                    ),
                };
            }
        }
        if key != cur {
            broken.clear();
            model.check(&key, &mut broken);
            if !broken.is_empty() {
                let (steps, root_node) = bfs_concrete_trace(&parents, &via, head);
                let root = init_index_of(model, &nodes[root_node]);
                return Explored {
                    space: g,
                    verdict: symmetry_violated(
                        suite,
                        FailureKind::SymmetrySafetyDrift,
                        format!("{suite}: canonical image breaks safety while concrete state passes after {cur_depth} steps"),
                        steps,
                        root,
                    ),
                };
            }
        }

        // 3. Expand outgoing concrete transitions & compute canonical-successor multiset.
        acts.clear();
        raw_ids.clear();
        model.actions(&cur, &mut acts);
        let at_depth_cap = past(cfg.max_depth, u64::from(cur_depth));
        let mut legal_count = 0usize;
        let rep_eid = rep_eids[head];
        let class_eid = *g.seen.get(&key).expect("class key already interned");

        for a in &acts {
            let Some(next_s) = model.step(&cur, a) else {
                continue;
            };
            legal_count += 1;
            let nk = C::canonical_key(model, &next_s).unwrap_or_else(|| next_s.clone());
            let kid = sig_key_id(&mut sig_ix, &nk);
            raw_ids.push(kid);

            if at_depth_cap {
                hit_depth = true;
                continue;
            }
            let next_concrete_new = !concrete_seen.contains_key(&next_s);
            if next_concrete_new {
                if past(cfg.max_states, nodes.len() as u64) {
                    hit_states = true;
                    continue;
                }
                if nodes.len() as u64 >= SYM_CONCRETE_LIMIT {
                    hit_limit = true;
                    continue;
                }
                let qidx = nodes.len();
                concrete_seen.insert(next_s.clone(), qidx);
                let (to_eid, cls_new) = g.intern(
                    Some(nk),
                    next_s.clone(),
                    Arrival::Edge {
                        from: class_eid,
                        act: a.clone(),
                    },
                    cur_depth.saturating_add(1),
                );
                if cls_new {
                    while rep_sigs.len() <= to_eid.index() {
                        rep_sigs.push(None);
                        rep_deadlocks.push(None);
                    }
                    rep_eids.push(Some(to_eid));
                } else {
                    g.folded += 1;
                    rep_eids.push(None);
                }
                nodes.push(next_s);
                parents.push(head);
                via.push(Some(a.clone()));
                depths.push(cur_depth.saturating_add(1));

                if let Some(from_rep) = rep_eid {
                    g.edges.push(SpaceEdge {
                        from: from_rep,
                        to: to_eid,
                        act: a.clone(),
                    });
                    g.generated += 1;
                }
            } else if let Some(from_rep) = rep_eid {
                if let Some(&to_eid) = g.seen.get(&nk) {
                    g.edges.push(SpaceEdge {
                        from: from_rep,
                        to: to_eid,
                        act: a.clone(),
                    });
                    g.generated += 1;
                }
            }
        }

        let is_deadlock = legal_count == 0;
        if cfg.deadlock && is_deadlock {
            let (steps, root_node) = bfs_concrete_trace(&parents, &via, head);
            let root = init_index_of(model, &nodes[root_node]);
            return Explored {
                space: g,
                verdict: deadlock_violated(suite, cur_depth, steps, root),
            };
        }

        // 4. Certify deadlock & 1-step canonical-successor multiset equivalence against class rep.
        let ci = class_eid.index();
        if let Some(rep_dl) = rep_deadlocks[ci] {
            if rep_dl != is_deadlock {
                let (steps, root_node) = bfs_concrete_trace(&parents, &via, head);
                let root = init_index_of(model, &nodes[root_node]);
                return Explored {
                    space: g,
                    verdict: symmetry_violated(
                        suite,
                        FailureKind::SymmetryDeadlockDrift,
                        format!(
                            "{suite}: symmetric peers disagree on deadlock after {cur_depth} steps"
                        ),
                        steps,
                        root,
                    ),
                };
            }
        } else {
            rep_deadlocks[ci] = Some(is_deadlock);
        }

        if let Some(rep_sig) = &rep_sigs[ci] {
            raw_ids.sort_unstable();
            if !sig_matches_sorted(&raw_ids, rep_sig) {
                let (steps, root_node) = bfs_concrete_trace(&parents, &via, head);
                let root = init_index_of(model, &nodes[root_node]);
                return Explored {
                    space: g,
                    verdict: symmetry_violated(
                        suite,
                        FailureKind::SymmetryTransitionDrift,
                        format!("{suite}: symmetric peers have different canonical successor multisets after {cur_depth} steps"),
                        steps,
                        root,
                    ),
                };
            }
        } else {
            rep_sigs[ci] = Some(finish_sig(&mut raw_ids));
        }

        head += 1;
    }

    if hit_limit {
        Explored {
            space: g,
            verdict: Proof::Unknown {
                reason: UnknownReason::BudgetExceeded,
                detail: format!(
                    "{suite}: folded symmetry certification reached SYM_CONCRETE_LIMIT ({SYM_CONCRETE_LIMIT})"
                ),
            },
        }
    } else if hit_states {
        let verdict = Proof::Bounded {
            states: g.states.len() as u64,
            edges: g.generated,
            depth: g.deepest,
            reason: StopReason::MaxStates,
        };
        Explored { space: g, verdict }
    } else if hit_depth {
        let verdict = Proof::Bounded {
            states: g.states.len() as u64,
            edges: g.generated,
            depth: g.deepest,
            reason: StopReason::MaxDepth,
        };
        Explored { space: g, verdict }
    } else {
        g.exhausted = true;
        let verdict = Proof::Proved {
            stats: ProofStats::Graph {
                states: g.states.len() as u64,
                edges: g.generated,
                depth: g.deepest,
                folded: g.folded,
                sccs: 0,
                fair: 0,
            },
        };
        Explored { space: g, verdict }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{spec, Symmetric};

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct TwoCounters(u8, u8);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CounterAct {
        Inc0,
        Inc1,
        Reset,
    }

    struct SymCounters {
        broken_sym: bool,
        bug_sum: bool,
    }

    impl Model<TwoCounters, CounterAct> for SymCounters {
        fn init(&self, out: &mut Vec<TwoCounters>) {
            out.push(TwoCounters(0, 0));
        }
        fn actions(&self, _s: &TwoCounters, out: &mut Vec<CounterAct>) {
            out.push(CounterAct::Inc0);
            out.push(CounterAct::Inc1);
            out.push(CounterAct::Reset);
        }
        fn step(&self, s: &TwoCounters, a: &CounterAct) -> Option<TwoCounters> {
            match a {
                CounterAct::Inc0 if s.0 < 3 => Some(TwoCounters(s.0 + 1, s.1)),
                CounterAct::Inc1 if s.1 < 3 => Some(TwoCounters(s.0, s.1 + 1)),
                CounterAct::Reset if s.0 > 0 || s.1 > 0 => Some(TwoCounters(0, 0)),
                _ => None,
            }
        }
        fn check(&self, s: &TwoCounters, out: &mut Vec<FailureId>) {
            if self.bug_sum && s.0 + s.1 >= 5 {
                out.push(FailureId::custom("sum", "overflow"));
            }
        }
    }

    impl Symmetric<TwoCounters> for SymCounters {
        fn canonical(&self, s: &TwoCounters) -> TwoCounters {
            if self.broken_sym {
                // Non-sound canonicalizer collapsing distinct behavioral states!
                TwoCounters(s.0.min(1), s.1.min(1))
            } else if s.0 <= s.1 {
                s.clone()
            } else {
                TwoCounters(s.1, s.0)
            }
        }
    }

    #[test]
    fn exact_and_folded_bfs_certify_symmetry_and_catch_broken_canonicalizer() {
        let exact = spec(SymCounters {
            broken_sym: false,
            bug_sum: false,
        })
        .try_explore(&ExploreOptions {
            deadlock: true,
            ..ExploreOptions::default()
        });
        assert!(exact.verdict.is_proved());
        assert_eq!(exact.space.states_len(), 16);

        let folded = spec(SymCounters {
            broken_sym: false,
            bug_sum: false,
        })
        .fold()
        .try_explore(&ExploreOptions {
            deadlock: true,
            ..ExploreOptions::default()
        });
        assert!(folded.verdict.is_proved());
        assert_eq!(folded.space.states_len(), 10);
        assert_eq!(folded.space.folded_count(), 6);

        // Unsound canonicalizer is caught immediately.
        let bad_sym = spec(SymCounters {
            broken_sym: true,
            bug_sum: false,
        })
        .fold()
        .try_explore(&ExploreOptions::default());
        assert!(matches!(
            bad_sym.verdict,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::SymmetryTransitionDrift,
                    ..
                },
                ..
            }
        ));

        // Safety bug returns exact shortest 5-step counterexample trace.
        let bug = spec(SymCounters {
            broken_sym: false,
            bug_sum: true,
        })
        .try_explore(&ExploreOptions::default());
        let Proof::Violated {
            witness: Witness::Trace { steps, .. },
            ..
        } = bug.verdict
        else {
            panic!("expected Violated");
        };
        assert_eq!(steps.len(), 5);
    }

    #[test]
    fn explore_reports_max_states_and_max_depth_bounds_and_catches_all_symmetry_defects() {
        // 1. max_states and max_depth return Bounded (never Proved).
        let cap_states = spec(SymCounters {
            broken_sym: false,
            bug_sum: false,
        })
        .try_explore(&ExploreOptions {
            max_states: Some(5),
            ..ExploreOptions::default()
        });
        assert!(matches!(
            cap_states.verdict,
            Proof::Bounded {
                reason: StopReason::MaxStates,
                ..
            }
        ));
        assert!(!cap_states.space.is_exhausted());

        let cap_depth = spec(SymCounters {
            broken_sym: false,
            bug_sum: false,
        })
        .try_explore(&ExploreOptions {
            max_depth: Some(2),
            ..ExploreOptions::default()
        });
        assert!(matches!(
            cap_depth.verdict,
            Proof::Bounded {
                reason: StopReason::MaxDepth,
                ..
            }
        ));
        assert!(!cap_depth.space.is_exhausted());

        // 2. SymmetryNonIdempotent: canonical(0) = 1, canonical(1) = 2.
        struct NonIdem;
        impl Model<u8, ()> for NonIdem {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, _: &u8, out: &mut Vec<()>) {
                out.push(());
            }
            fn step(&self, &s: &u8, _: &()) -> Option<u8> {
                Some(s)
            }
        }
        impl Symmetric<u8> for NonIdem {
            fn canonical(&self, &s: &u8) -> u8 {
                (s + 1) % 3
            }
        }
        assert!(matches!(
            spec(NonIdem)
                .fold()
                .try_explore(&ExploreOptions::default())
                .verdict,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::SymmetryNonIdempotent,
                    ..
                },
                ..
            }
        ));

        // 3. SymmetrySafetyDrift: concrete state 1 is safe, canonical image 0 fails check().
        struct SafetyDrift;
        impl Model<u8, ()> for SafetyDrift {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(1);
            }
            fn actions(&self, _: &u8, out: &mut Vec<()>) {
                out.push(());
            }
            fn step(&self, &s: &u8, _: &()) -> Option<u8> {
                Some(s)
            }
            fn check(&self, &s: &u8, out: &mut Vec<FailureId>) {
                if s == 0 {
                    out.push(FailureId::custom("s", "zero_bad"));
                }
            }
        }
        impl Symmetric<u8> for SafetyDrift {
            fn canonical(&self, _: &u8) -> u8 {
                0
            }
        }
        assert!(matches!(
            spec(SafetyDrift)
                .fold()
                .try_explore(&ExploreOptions::default())
                .verdict,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::SymmetrySafetyDrift,
                    ..
                },
                ..
            }
        ));

        // 4. SymmetryDeadlockDrift: state 0 has self-loop, symmetric peer state 1 deadlocks.
        struct DeadlockDrift;
        impl Model<u8, ()> for DeadlockDrift {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
                out.push(1);
            }
            fn actions(&self, _: &u8, out: &mut Vec<()>) {
                out.push(());
            }
            fn step(&self, &s: &u8, _: &()) -> Option<u8> {
                (s == 0).then_some(0)
            }
        }
        impl Symmetric<u8> for DeadlockDrift {
            fn canonical(&self, _: &u8) -> u8 {
                0
            }
        }
        assert!(matches!(
            spec(DeadlockDrift)
                .fold()
                .try_explore(&ExploreOptions::default())
                .verdict,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::SymmetryDeadlockDrift,
                    ..
                },
                ..
            }
        ));

        // 5. Folded BFS checks concrete safety on every reachable state (both canonical & peer).
        struct FoldedUnsafe;
        impl Model<u8, ()> for FoldedUnsafe {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
            }
            fn actions(&self, _: &u8, out: &mut Vec<()>) {
                out.push(());
            }
            fn step(&self, &s: &u8, _: &()) -> Option<u8> {
                Some((s + 1) % 2)
            }
            fn check(&self, _: &u8, out: &mut Vec<FailureId>) {
                out.push(FailureId::custom("folded", "always_broken"));
            }
        }
        impl Symmetric<u8> for FoldedUnsafe {
            fn canonical(&self, _: &u8) -> u8 {
                0
            }
        }
        assert!(matches!(
            spec(FoldedUnsafe)
                .fold()
                .try_explore(&ExploreOptions::default())
                .verdict,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::Custom(_),
                    ..
                },
                ..
            }
        ));

        // 6. Exceeding `SYM_CONCRETE_LIMIT` in folded BFS MUST return Unknown(BudgetExceeded), never Proved.
        struct ManyConcrete;
        impl Model<u32, ()> for ManyConcrete {
            fn init(&self, out: &mut Vec<u32>) {
                out.push(0);
            }
            fn actions(&self, _: &u32, out: &mut Vec<()>) {
                out.push(());
            }
            fn step(&self, &s: &u32, _: &()) -> Option<u32> {
                let cap = (SYM_CONCRETE_LIMIT as u32) + 8;
                Some((s + 1) % cap)
            }
        }
        impl Symmetric<u32> for ManyConcrete {
            fn canonical(&self, _: &u32) -> u32 {
                0
            }
        }
        assert!(matches!(
            spec(ManyConcrete)
                .fold()
                .try_explore(&ExploreOptions {
                    max_states: None,
                    max_depth: None,
                    ..ExploreOptions::default()
                })
                .verdict,
            Proof::Unknown {
                reason: UnknownReason::BudgetExceeded,
                ..
            }
        ));
    }
}
