//! Exact SUT conformance replay (`conform`) and snapshot-based refinement checking (`refine` /
//! `refine_out`) against an explored [`Space`].
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/conform.blood`, MIT License — see `NOTICE`).

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use crate::liveness::{csr_of, Csr};
use crate::model::{
    resolve_suite, Exact, FailureId, FailureKind, Model, Named, Proof, ProofStats, Spec,
    UnknownReason, Witness,
};
use crate::space::{init_index_of, Arrival, Space, StateId};

/// Error returned by [`Sut::apply`] when the concrete implementation refuses an action.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refused;

/// Concrete system under test driven against a [`Model`].
pub trait Sut<S, A> {
    fn reset(&mut self);
    fn apply(&mut self, action: &A) -> Result<(), Refused>;
    fn observe(&self) -> S;
}

/// Snapshot/restore capability enabling single-reset BFS refinement exploration over all concrete
/// realizations of each abstract model state.
pub trait Snapshot<Snap> {
    fn save(&self) -> Snap;
    fn restore(&mut self, snap: Snap);
}

/// Whether conformance/refinement stops at the first failure or harvests every distinct failure id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SweepMode {
    #[default]
    FirstFailure,
    HarvestAll,
}

/// Options for [`Spec::try_conform`] / [`Spec::conform`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConformOptions {
    pub name: String,
    pub mode: SweepMode,
}

/// Options for [`Spec::try_refine`] / [`Spec::refine`] / [`Spec::try_refine_out`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefineOptions {
    pub name: String,
    pub max_stutter: usize,
    pub mode: SweepMode,
}

const MAX_CONCRETE_PER_STATE: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeFault {
    Refused,
    Accepted,
    Drift,
    Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConcreteCap {
    None,
    PerState,
    Global,
}

fn edge_id<M: Named<A>, A>(suite: &str, model: &M, a: &A, fault: EdgeFault) -> FailureId {
    let kind = match fault {
        EdgeFault::Refused => FailureKind::ConformRefused,
        EdgeFault::Accepted => FailureKind::ConformAccepted,
        EdgeFault::Drift => FailureKind::ConformDrift,
        EdgeFault::Output => FailureKind::ConformOutput,
    };
    FailureId::in_suite(suite, model.action_name(a), kind)
}

struct FaultLog<A> {
    ids: Vec<FailureId>,
    trace: Vec<A>,
    stutters: Vec<usize>,
}

impl<A> FaultLog<A> {
    fn new() -> Self {
        Self {
            ids: Vec::new(),
            trace: Vec::new(),
            stutters: Vec::new(),
        }
    }

    fn record<M: Named<A>>(
        &mut self,
        suite: &str,
        model: &M,
        prefix: &[A],
        prefix_stutters: &[usize],
        act: &A,
        fault: EdgeFault,
    ) where
        A: Clone,
    {
        let hit = edge_id(suite, model, act, fault);
        if self.ids.is_empty() {
            self.trace.extend_from_slice(prefix);
            self.trace.push(act.clone());
            self.stutters.extend_from_slice(prefix_stutters);
        }
        if !self.ids.contains(&hit) {
            self.ids.push(hit);
        }
    }
}

struct VerdictStats {
    root_idx: Option<usize>,
    states: u64,
    edges: u64,
    depth: u32,
    cap: ConcreteCap,
    max_concrete: usize,
}

fn home_of<S: Eq, A>(space: &Space<S, A, Exact>, here: &S) -> Option<StateId> {
    space.queue.iter().copied().find(|&id| {
        matches!(space.arrivals[id.index()], Arrival::Root) && space.states[id.index()] == *here
    })
}

fn csr_bfs_from<A>(
    csr: &Csr<A>,
    home: StateId,
    n: usize,
) -> (Vec<bool>, Vec<StateId>, Vec<usize>, Vec<u32>) {
    let mut reached = vec![false; n];
    let mut prev = vec![StateId(0); n];
    let mut via = vec![0usize; n];
    let mut depth = vec![0u32; n];
    let mut q = Vec::new();
    reached[home.index()] = true;
    prev[home.index()] = home;
    q.push(home);
    let mut head = 0usize;
    while head < q.len() {
        let u = q[head];
        head += 1;
        let ud = depth[u.index()];
        for e in csr.out_range(u) {
            let w = csr.dst[e];
            if !reached[w.index()] {
                reached[w.index()] = true;
                prev[w.index()] = u;
                via[w.index()] = e;
                depth[w.index()] = ud.saturating_add(1);
                q.push(w);
            }
        }
    }
    (reached, prev, via, depth)
}

fn csr_prefix<A: Clone>(
    home: StateId,
    prev: &[StateId],
    via: &[usize],
    csr: &Csr<A>,
    mut cur: StateId,
) -> (Vec<A>, Vec<StateId>) {
    let mut acts = Vec::new();
    let mut states = Vec::new();
    while cur != home {
        acts.push(csr.acts[via[cur.index()]].clone());
        states.push(cur);
        cur = prev[cur.index()];
    }
    acts.reverse();
    states.reverse();
    (acts, states)
}

fn finalize_verdict<S, A>(
    suite: &str,
    space: &Space<S, A, Exact>,
    log: FaultLog<A>,
    stats: VerdictStats,
) -> Proof<A> {
    let roots = space
        .queue
        .iter()
        .filter(|&&id| matches!(space.arrivals[id.index()], Arrival::Root))
        .count();
    if let Some((first, rest)) = log.ids.split_first() {
        let r_idx = if first.kind == FailureKind::ConformReset {
            None
        } else {
            stats.root_idx
        };
        return Proof::Violated {
            id: first.clone(),
            detail: format!(
                "{suite} and its code disagree on {}: {}",
                first.op,
                first.kind.text()
            ),
            witness: Witness::Edge {
                steps: log.trace,
                stutters: log.stutters,
                root: r_idx,
            },
            secondary: rest.to_vec(),
        };
    }
    if roots > 1 {
        return Proof::Unknown {
            reason: UnknownReason::IncompleteSpace,
            detail: format!(
                "{suite}: reset reaches 1 of {roots} initial states; edges from other roots were not replayed"
            ),
        };
    }
    match stats.cap {
        ConcreteCap::PerState => Proof::Unknown {
            reason: UnknownReason::BudgetExceeded,
            detail: format!(
                "{suite}: SUT exceeded per-state concrete realization cap ({MAX_CONCRETE_PER_STATE})"
            ),
        },
        ConcreteCap::Global => Proof::Unknown {
            reason: UnknownReason::BudgetExceeded,
            detail: format!(
                "{suite}: SUT exceeded total concrete realization cap ({})",
                stats.max_concrete
            ),
        },
        ConcreteCap::None => Proof::Proved {
            stats: ProofStats::Graph {
                states: stats.states,
                edges: stats.edges,
                depth: stats.depth,
                folded: 0,
                sccs: 0,
                fair: 0,
            },
        },
    }
}

impl<M, S, A> Spec<M, S, A, Exact>
where
    M: Model<S, A> + Named<A>,
    S: Clone + Eq + Hash,
    A: Clone,
{
    /// Pure conformance check replaying every reachable legal edge and offered illegal action on
    /// `sut` from fresh [`Sut::reset`] calls.
    #[must_use]
    pub fn try_conform<T: Sut<S, A>>(
        &self,
        space: &Space<S, A, Exact>,
        sut: &mut T,
        options: &ConformOptions,
    ) -> Proof<A> {
        let suite = resolve_suite(&options.name, "conform");
        if !space.exhausted {
            return Proof::Unknown {
                reason: UnknownReason::IncompleteSpace,
                detail: format!("{suite}: walk stopped before exhausting space"),
            };
        }
        let Some(csr) = csr_of::<M, S, A, Exact, Exact>(&self.model, space) else {
            return Proof::Unknown {
                reason: UnknownReason::IncompleteSpace,
                detail: format!("{suite}: Space roots or edges do not match Model"),
            };
        };

        sut.reset();
        let initial = sut.observe();
        let Some(home) = home_of(space, &initial) else {
            return Proof::Violated {
                id: FailureId::in_suite(suite, "init", FailureKind::ConformReset),
                detail: format!("{suite}: SUT reset landed outside Model::init"),
                witness: Witness::Edge {
                    steps: Vec::new(),
                    stutters: Vec::new(),
                    root: None,
                },
                secondary: Vec::new(),
            };
        };
        let root_idx = init_index_of(&self.model, &space.states[home.index()]);
        let n = space.states.len();
        let (reached, prev, via, depths) = csr_bfs_from(&csr, home, n);

        let mut log = FaultLog::new();
        let mut offered = Vec::new();
        let mut checked_states = 0u64;
        let mut checked_edges = 0u64;
        let mut max_d = 0u32;

        for i in 0..n {
            if !reached[i] {
                continue;
            }
            let sid = StateId(i as u32);
            checked_states += 1;
            max_d = max_d.max(depths[i]);
            let (prefix, prefix_states) = csr_prefix(home, &prev, &via, &csr, sid);

            offered.clear();
            self.model.actions(&space.states[i], &mut offered);
            for a in &offered {
                // Reset and replay prefix cleanly for each edge.
                sut.reset();
                if sut.observe() != space.states[home.index()] {
                    let hit = FailureId::in_suite(suite, "init", FailureKind::ConformReset);
                    if !log.ids.contains(&hit) {
                        log.ids.push(hit);
                    }
                    if options.mode == SweepMode::FirstFailure {
                        return finalize_verdict(
                            suite,
                            space,
                            log,
                            VerdictStats {
                                root_idx,
                                states: checked_states,
                                edges: checked_edges,
                                depth: max_d,
                                cap: ConcreteCap::None,
                                max_concrete: 0,
                            },
                        );
                    }
                    continue;
                }
                let mut prefix_ok = true;
                for (step_ix, (pa, &ps)) in prefix.iter().zip(prefix_states.iter()).enumerate() {
                    if sut.apply(pa).is_err() {
                        log.record(
                            suite,
                            &self.model,
                            &prefix[..step_ix],
                            &[],
                            pa,
                            EdgeFault::Refused,
                        );
                        prefix_ok = false;
                        break;
                    }
                    if sut.observe() != space.states[ps.index()] {
                        log.record(
                            suite,
                            &self.model,
                            &prefix[..step_ix],
                            &[],
                            pa,
                            EdgeFault::Drift,
                        );
                        prefix_ok = false;
                        break;
                    }
                }
                if !prefix_ok {
                    if options.mode == SweepMode::FirstFailure {
                        return finalize_verdict(
                            suite,
                            space,
                            log,
                            VerdictStats {
                                root_idx,
                                states: checked_states,
                                edges: checked_edges,
                                depth: max_d,
                                cap: ConcreteCap::None,
                                max_concrete: 0,
                            },
                        );
                    }
                    continue;
                }

                let expected = self.model.step(&space.states[i], a);
                let applied = sut.apply(a).is_ok();
                checked_edges += 1;
                match (expected, applied) {
                    (Some(exp_s), true) => {
                        if sut.observe() != exp_s {
                            log.record(suite, &self.model, &prefix, &[], a, EdgeFault::Drift);
                        }
                    }
                    (Some(_), false) => {
                        log.record(suite, &self.model, &prefix, &[], a, EdgeFault::Refused);
                    }
                    (None, true) => {
                        log.record(suite, &self.model, &prefix, &[], a, EdgeFault::Accepted);
                    }
                    (None, false) => {}
                }
                if !log.ids.is_empty() && options.mode == SweepMode::FirstFailure {
                    return finalize_verdict(
                        suite,
                        space,
                        log,
                        VerdictStats {
                            root_idx,
                            states: checked_states,
                            edges: checked_edges,
                            depth: max_d,
                            cap: ConcreteCap::None,
                            max_concrete: 0,
                        },
                    );
                }
            }
        }

        finalize_verdict(
            suite,
            space,
            log,
            VerdictStats {
                root_idx,
                states: checked_states,
                edges: checked_edges,
                depth: max_d,
                cap: ConcreteCap::None,
                max_concrete: 0,
            },
        )
    }

    /// Fail-by-default shell over [`Self::try_conform`].
    pub fn conform<T: Sut<S, A>>(
        &self,
        space: &Space<S, A, Exact>,
        sut: &mut T,
        options: &ConformOptions,
    ) where
        A: std::fmt::Debug,
    {
        self.try_conform(space, sut, options).assert_proved();
    }

    /// Snapshot-based BFS refinement check exploring all reachable concrete `(Snap, ImplState)`
    /// realizations with optional stuttering and per-step output validation.
    #[must_use]
    pub fn try_refine_out<I, Snap, T>(
        &self,
        space: &Space<S, A, Exact>,
        sut: &mut T,
        options: &RefineOptions,
        mut project: impl FnMut(&I) -> S,
        mut check_out: impl FnMut(&S, &A, &T) -> bool,
    ) -> Proof<A>
    where
        I: Clone + Eq + Hash,
        Snap: Clone + Eq + Hash,
        T: Sut<I, A> + Snapshot<Snap>,
    {
        let suite = resolve_suite(&options.name, "refine");
        if !space.exhausted {
            return Proof::Unknown {
                reason: UnknownReason::IncompleteSpace,
                detail: format!("{suite}: walk stopped before exhausting space"),
            };
        }
        let Some(_csr) = csr_of::<M, S, A, Exact, Exact>(&self.model, space) else {
            return Proof::Unknown {
                reason: UnknownReason::IncompleteSpace,
                detail: format!("{suite}: Space roots or edges do not match Model"),
            };
        };

        sut.reset();
        let init_impl = sut.observe();
        let init_abs = project(&init_impl);
        let Some(home) = home_of(space, &init_abs) else {
            return Proof::Violated {
                id: FailureId::in_suite(suite, "init", FailureKind::ConformReset),
                detail: format!("{suite}: SUT reset projection is outside Model::init"),
                witness: Witness::Edge {
                    steps: Vec::new(),
                    stutters: Vec::new(),
                    root: None,
                },
                secondary: Vec::new(),
            };
        };
        let root_idx = init_index_of(&self.model, &space.states[home.index()]);
        let init_snap = sut.save();

        let max_concrete = (16 * space.states.len()).max(4096);
        let mut seen_concrete: HashSet<(Snap, I)> = HashSet::new();
        let mut per_state_count: HashMap<StateId, usize> = HashMap::new();
        seen_concrete.insert((init_snap.clone(), init_impl.clone()));
        per_state_count.insert(home, 1);

        struct Node<Snap, I, A> {
            abs_id: StateId,
            snap: Snap,
            obs: I,
            trace: Vec<A>,
            stutters: Vec<usize>,
            depth: u32,
        }

        let mut queue = vec![Node {
            abs_id: home,
            snap: init_snap,
            obs: init_impl,
            trace: Vec::new(),
            stutters: Vec::new(),
            depth: 0,
        }];

        let mut log = FaultLog::new();
        let mut offered = Vec::new();
        let mut edges_checked = 0u64;
        let mut max_depth = 0u32;
        let mut cap = ConcreteCap::None;

        let mut head = 0usize;
        while head < queue.len() {
            let cur_abs_id = queue[head].abs_id;
            let cur_snap = queue[head].snap.clone();
            let cur_obs = queue[head].obs.clone();
            let cur_trace = queue[head].trace.clone();
            let cur_stutters = queue[head].stutters.clone();
            let cur_depth = queue[head].depth;
            head += 1;
            max_depth = max_depth.max(cur_depth);

            offered.clear();
            self.model
                .actions(&space.states[cur_abs_id.index()], &mut offered);

            for a in &offered {
                // Restore snapshot and verify Snapshot::restore soundness!
                sut.restore(cur_snap.clone());
                if sut.observe() != cur_obs || sut.save() != cur_snap {
                    let hit = FailureId::in_suite(suite, "snapshot", FailureKind::ConformRestore);
                    if log.ids.is_empty() {
                        return Proof::Violated {
                            id: hit,
                            detail: format!(
                                "{suite}: Snapshot::restore failed to recover saved SUT state"
                            ),
                            witness: Witness::Edge {
                                steps: cur_trace,
                                stutters: cur_stutters,
                                root: root_idx,
                            },
                            secondary: Vec::new(),
                        };
                    }
                    if !log.ids.contains(&hit) {
                        log.ids.push(hit);
                    }
                    return finalize_verdict(
                        suite,
                        space,
                        log,
                        VerdictStats {
                            root_idx,
                            states: seen_concrete.len() as u64,
                            edges: edges_checked,
                            depth: max_depth,
                            cap,
                            max_concrete,
                        },
                    );
                }

                let expected = self.model.step(&space.states[cur_abs_id.index()], a);
                edges_checked += 1;
                match expected {
                    None => {
                        if sut.apply(a).is_ok() {
                            log.record(
                                suite,
                                &self.model,
                                &cur_trace,
                                &cur_stutters,
                                a,
                                EdgeFault::Accepted,
                            );
                        }
                    }
                    Some(exp_s) => {
                        let mut stutter_used = 0usize;
                        let mut step_trace = cur_trace.clone();
                        let mut step_stutters = cur_stutters.clone();
                        loop {
                            if sut.apply(a).is_err() {
                                log.record(
                                    suite,
                                    &self.model,
                                    &step_trace,
                                    &step_stutters,
                                    a,
                                    EdgeFault::Refused,
                                );
                                break;
                            }
                            let next_obs = sut.observe();
                            let next_abs = project(&next_obs);
                            if next_abs == exp_s {
                                if !check_out(&space.states[cur_abs_id.index()], a, sut) {
                                    log.record(
                                        suite,
                                        &self.model,
                                        &step_trace,
                                        &step_stutters,
                                        a,
                                        EdgeFault::Output,
                                    );
                                    break;
                                }
                                let next_snap = sut.save();
                                let next_id = *space.seen.get(&exp_s).expect("closed space");
                                if seen_concrete.insert((next_snap.clone(), next_obs.clone())) {
                                    let count = per_state_count.entry(next_id).or_insert(0);
                                    if *count >= MAX_CONCRETE_PER_STATE {
                                        cap = ConcreteCap::PerState;
                                    } else if seen_concrete.len() > max_concrete {
                                        cap = ConcreteCap::Global;
                                    } else {
                                        *count += 1;
                                        step_trace.push(a.clone());
                                        queue.push(Node {
                                            abs_id: next_id,
                                            snap: next_snap,
                                            obs: next_obs,
                                            trace: step_trace,
                                            stutters: step_stutters,
                                            depth: cur_depth.saturating_add(1),
                                        });
                                    }
                                }
                                break;
                            }
                            if next_abs == space.states[cur_abs_id.index()]
                                && stutter_used < options.max_stutter
                            {
                                step_stutters.push(step_trace.len());
                                step_trace.push(a.clone());
                                stutter_used += 1;
                                continue;
                            }
                            log.record(
                                suite,
                                &self.model,
                                &step_trace,
                                &step_stutters,
                                a,
                                EdgeFault::Drift,
                            );
                            break;
                        }
                    }
                }

                if !log.ids.is_empty() && options.mode == SweepMode::FirstFailure {
                    return finalize_verdict(
                        suite,
                        space,
                        log,
                        VerdictStats {
                            root_idx,
                            states: seen_concrete.len() as u64,
                            edges: edges_checked,
                            depth: max_depth,
                            cap,
                            max_concrete,
                        },
                    );
                }
            }
        }

        finalize_verdict(
            suite,
            space,
            log,
            VerdictStats {
                root_idx,
                states: seen_concrete.len() as u64,
                edges: edges_checked,
                depth: max_depth,
                cap,
                max_concrete,
            },
        )
    }

    /// Snapshot-based refinement check without output checking.
    #[must_use]
    pub fn try_refine<I, Snap, T>(
        &self,
        space: &Space<S, A, Exact>,
        sut: &mut T,
        options: &RefineOptions,
        project: impl FnMut(&I) -> S,
    ) -> Proof<A>
    where
        I: Clone + Eq + Hash,
        Snap: Clone + Eq + Hash,
        T: Sut<I, A> + Snapshot<Snap>,
    {
        self.try_refine_out(space, sut, options, project, |_, _, _| true)
    }

    /// Fail-by-default shell over [`Self::try_refine`].
    pub fn refine<I, Snap, T>(
        &self,
        space: &Space<S, A, Exact>,
        sut: &mut T,
        options: &RefineOptions,
        project: impl FnMut(&I) -> S,
    ) where
        I: Clone + Eq + Hash,
        Snap: Clone + Eq + Hash,
        T: Sut<I, A> + Snapshot<Snap>,
        A: std::fmt::Debug,
    {
        self.try_refine(space, sut, options, project)
            .assert_proved();
    }

    /// Fail-by-default shell over [`Self::try_refine_out`].
    pub fn refine_out<I, Snap, T>(
        &self,
        space: &Space<S, A, Exact>,
        sut: &mut T,
        options: &RefineOptions,
        project: impl FnMut(&I) -> S,
        check_out: impl FnMut(&S, &A, &T) -> bool,
    ) where
        I: Clone + Eq + Hash,
        Snap: Clone + Eq + Hash,
        T: Sut<I, A> + Snapshot<Snap>,
        A: std::fmt::Debug,
    {
        self.try_refine_out(space, sut, options, project, check_out)
            .assert_proved();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::spec;
    use crate::space::ExploreOptions;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum StackAct {
        Push,
        Pop,
    }

    struct BoundedStackModel;
    impl Model<usize, StackAct> for BoundedStackModel {
        fn init(&self, out: &mut Vec<usize>) {
            out.push(0);
        }
        fn actions(&self, _s: &usize, out: &mut Vec<StackAct>) {
            out.push(StackAct::Push);
            out.push(StackAct::Pop);
        }
        fn step(&self, &s: &usize, a: &StackAct) -> Option<usize> {
            match a {
                StackAct::Push if s < 3 => Some(s + 1),
                StackAct::Pop if s > 0 => Some(s - 1),
                _ => None,
            }
        }
    }
    impl Named<StackAct> for BoundedStackModel {
        fn action_name(&self, a: &StackAct) -> String {
            match a {
                StackAct::Push => "push".to_owned(),
                StackAct::Pop => "pop".to_owned(),
            }
        }
    }

    struct RealStack {
        items: Vec<u8>,
        bug_accept_empty_pop: bool,
        last_len: usize,
    }
    impl Sut<Vec<u8>, StackAct> for RealStack {
        fn reset(&mut self) {
            self.items.clear();
            self.last_len = 0;
        }
        fn apply(&mut self, a: &StackAct) -> Result<(), Refused> {
            match a {
                StackAct::Push if self.items.len() < 3 => {
                    self.items.push(self.items.len() as u8);
                    self.last_len = self.items.len();
                    Ok(())
                }
                StackAct::Pop if !self.items.is_empty() => {
                    self.items.pop();
                    self.last_len = self.items.len();
                    Ok(())
                }
                StackAct::Pop if self.bug_accept_empty_pop => Ok(()),
                _ => Err(Refused),
            }
        }
        fn observe(&self) -> Vec<u8> {
            self.items.clone()
        }
    }
    impl Snapshot<Vec<u8>> for RealStack {
        fn save(&self) -> Vec<u8> {
            self.items.clone()
        }
        fn restore(&mut self, snap: Vec<u8>) {
            self.items = snap;
        }
    }

    #[test]
    fn refine_out_proves_sound_sut_and_catches_illegal_accept() {
        let sp = spec(BoundedStackModel);
        let space = sp.explore(&ExploreOptions::default());

        let mut good = RealStack {
            items: Vec::new(),
            bug_accept_empty_pop: false,
            last_len: 0,
        };
        sp.refine_out(
            &space,
            &mut good,
            &RefineOptions::default(),
            |v| v.len(),
            |&s, a, sut| match a {
                StackAct::Push => sut.last_len == s + 1,
                StackAct::Pop => sut.last_len == s - 1,
            },
        );

        let mut bad = RealStack {
            items: Vec::new(),
            bug_accept_empty_pop: true,
            last_len: 0,
        };
        let verdict = sp.try_refine(&space, &mut bad, &RefineOptions::default(), Vec::len);
        assert!(matches!(
            verdict,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformAccepted,
                    ..
                },
                ..
            }
        ));

        // Broken output check caught as ConformOutput.
        let bad_out = sp.try_refine_out(
            &space,
            &mut good,
            &RefineOptions::default(),
            Vec::len,
            |_, _, _| false,
        );
        assert!(matches!(
            bad_out,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformOutput,
                    ..
                },
                ..
            }
        ));

        // Broken Snapshot::restore caught as ConformRestore.
        struct BadRestoreStack(RealStack);
        impl Sut<Vec<u8>, StackAct> for BadRestoreStack {
            fn reset(&mut self) {
                self.0.reset();
            }
            fn apply(&mut self, a: &StackAct) -> Result<(), Refused> {
                self.0.apply(a)
            }
            fn observe(&self) -> Vec<u8> {
                self.0.observe()
            }
        }
        impl Snapshot<Vec<u8>> for BadRestoreStack {
            fn save(&self) -> Vec<u8> {
                self.0.save()
            }
            fn restore(&mut self, _snap: Vec<u8>) {
                // Deliberately fail to restore state!
                self.0.items = vec![99];
            }
        }
        let mut bad_snap = BadRestoreStack(RealStack {
            items: Vec::new(),
            bug_accept_empty_pop: false,
            last_len: 0,
        });
        assert!(matches!(
            sp.try_refine(&space, &mut bad_snap, &RefineOptions::default(), Vec::len),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformRestore,
                    ..
                },
                ..
            }
        ));

        // Direct `try_conform` catches Drift, Refused, and Reset faults.
        struct DirectSut {
            n: usize,
            bad_reset: bool,
            bad_drift: bool,
            bad_refuse: bool,
        }
        impl Sut<usize, StackAct> for DirectSut {
            fn reset(&mut self) {
                self.n = if self.bad_reset { 99 } else { 0 };
            }
            fn apply(&mut self, a: &StackAct) -> Result<(), Refused> {
                match a {
                    StackAct::Push if self.n < 3 && !self.bad_refuse => {
                        self.n += if self.bad_drift { 2 } else { 1 };
                        Ok(())
                    }
                    StackAct::Pop if self.n > 0 => {
                        self.n -= 1;
                        Ok(())
                    }
                    _ => Err(Refused),
                }
            }
            fn observe(&self) -> usize {
                self.n
            }
        }

        let mut ok_direct = DirectSut {
            n: 0,
            bad_reset: false,
            bad_drift: false,
            bad_refuse: false,
        };
        sp.conform(&space, &mut ok_direct, &ConformOptions::default());

        let mut drift_direct = DirectSut {
            n: 0,
            bad_reset: false,
            bad_drift: true,
            bad_refuse: false,
        };
        // Leaf-return drift: Pop from state 3 drifts to 99 (never traversed in any shortest BFS
        // prefix, so ONLY the target-edge observation check in `try_conform` catches it!).
        struct LeafPopDriftSut(usize);
        impl Sut<usize, StackAct> for LeafPopDriftSut {
            fn reset(&mut self) {
                self.0 = 0;
            }
            fn apply(&mut self, a: &StackAct) -> Result<(), Refused> {
                match a {
                    StackAct::Push if self.0 < 3 => {
                        self.0 += 1;
                        Ok(())
                    }
                    StackAct::Pop if self.0 > 0 => {
                        self.0 = if self.0 == 3 { 99 } else { self.0 - 1 };
                        Ok(())
                    }
                    _ => Err(Refused),
                }
            }
            fn observe(&self) -> usize {
                self.0
            }
        }
        assert!(matches!(
            sp.try_conform(&space, &mut drift_direct, &ConformOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformDrift,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            sp.try_conform(&space, &mut LeafPopDriftSut(0), &ConformOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformDrift,
                    ..
                },
                ..
            }
        ));

        // Stuttering SUT: fails when max_stutter == 0, proves when max_stutter == 1.
        #[derive(Clone, PartialEq, Eq, Hash)]
        struct StutterState {
            n: usize,
            pending_push: bool,
        }
        struct StutterSut(StutterState);
        impl Sut<StutterState, StackAct> for StutterSut {
            fn reset(&mut self) {
                self.0 = StutterState {
                    n: 0,
                    pending_push: false,
                };
            }
            fn apply(&mut self, a: &StackAct) -> Result<(), Refused> {
                match a {
                    StackAct::Push if self.0.n < 3 => {
                        if !self.0.pending_push {
                            self.0.pending_push = true; // 1 stutter step before advancing `n`
                        } else {
                            self.0.pending_push = false;
                            self.0.n += 1;
                        }
                        Ok(())
                    }
                    StackAct::Pop if self.0.n > 0 => {
                        self.0.pending_push = false;
                        self.0.n -= 1;
                        Ok(())
                    }
                    _ => Err(Refused),
                }
            }
            fn observe(&self) -> StutterState {
                self.0.clone()
            }
        }
        impl Snapshot<StutterState> for StutterSut {
            fn save(&self) -> StutterState {
                self.0.clone()
            }
            fn restore(&mut self, snap: StutterState) {
                self.0 = snap;
            }
        }
        let mut st_sut = StutterSut(StutterState {
            n: 0,
            pending_push: false,
        });
        assert!(matches!(
            sp.try_refine(&space, &mut st_sut, &RefineOptions::default(), |s| s.n),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformDrift,
                    ..
                },
                ..
            }
        ));
        sp.refine(
            &space,
            &mut st_sut,
            &RefineOptions {
                max_stutter: 1,
                ..RefineOptions::default()
            },
            |s| s.n,
        );

        let mut refuse_direct = DirectSut {
            n: 0,
            bad_reset: false,
            bad_drift: false,
            bad_refuse: true,
        };
        assert!(matches!(
            sp.try_conform(&space, &mut refuse_direct, &ConformOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformRefused,
                    ..
                },
                ..
            }
        ));

        let mut reset_direct = DirectSut {
            n: 0,
            bad_reset: true,
            bad_drift: false,
            bad_refuse: false,
        };
        assert!(matches!(
            sp.try_conform(&space, &mut reset_direct, &ConformOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::ConformReset,
                    ..
                },
                ..
            }
        ));

        // Multi-root model: reset only covers 1 root -> conform & refine MUST return Unknown(IncompleteSpace).
        struct MultiRoot;
        impl Model<u8, ()> for MultiRoot {
            fn init(&self, out: &mut Vec<u8>) {
                out.push(0);
                out.push(1);
            }
            fn actions(&self, _: &u8, out: &mut Vec<()>) {
                out.push(());
            }
            fn step(&self, &s: &u8, _: &()) -> Option<u8> {
                Some(s)
            }
        }
        impl Named<()> for MultiRoot {
            fn action_name(&self, _: &()) -> String {
                "noop".to_owned()
            }
        }
        struct SingleRootSut(u8);
        impl Sut<u8, ()> for SingleRootSut {
            fn reset(&mut self) {
                self.0 = 0;
            }
            fn apply(&mut self, _: &()) -> Result<(), Refused> {
                Ok(())
            }
            fn observe(&self) -> u8 {
                self.0
            }
        }
        impl Snapshot<u8> for SingleRootSut {
            fn save(&self) -> u8 {
                self.0
            }
            fn restore(&mut self, s: u8) {
                self.0 = s;
            }
        }
        let mr_sp = spec(MultiRoot);
        let mr_space = mr_sp.explore(&ExploreOptions::default());
        assert!(matches!(
            mr_sp.try_conform(&mr_space, &mut SingleRootSut(0), &ConformOptions::default()),
            Proof::Unknown {
                reason: UnknownReason::IncompleteSpace,
                ..
            }
        ));
        assert!(matches!(
            mr_sp.try_refine(
                &mr_space,
                &mut SingleRootSut(0),
                &RefineOptions::default(),
                |&s| s
            ),
            Proof::Unknown {
                reason: UnknownReason::IncompleteSpace,
                ..
            }
        ));

        // Per-state concrete cap (`MAX_CONCRETE_PER_STATE = 64`): SUT with >64 concrete states
        // mapping to one abstract state MUST return Unknown(BudgetExceeded), never Proved!
        struct OneState;
        impl Model<u8, ()> for OneState {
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
        impl Named<()> for OneState {
            fn action_name(&self, _: &()) -> String {
                "tick".to_owned()
            }
        }
        struct ManyConcreteSut(u32);
        impl Sut<u32, ()> for ManyConcreteSut {
            fn reset(&mut self) {
                self.0 = 0;
            }
            fn apply(&mut self, _: &()) -> Result<(), Refused> {
                self.0 = (self.0 + 1) % 200;
                Ok(())
            }
            fn observe(&self) -> u32 {
                self.0
            }
        }
        impl Snapshot<u32> for ManyConcreteSut {
            fn save(&self) -> u32 {
                self.0
            }
            fn restore(&mut self, s: u32) {
                self.0 = s;
            }
        }
        let os_sp = spec(OneState);
        let os_space = os_sp.explore(&ExploreOptions::default());
        assert!(matches!(
            os_sp.try_refine(
                &os_space,
                &mut ManyConcreteSut(0),
                &RefineOptions::default(),
                |_| 0u8
            ),
            Proof::Unknown {
                reason: UnknownReason::BudgetExceeded,
                ..
            }
        ));
    }
}
