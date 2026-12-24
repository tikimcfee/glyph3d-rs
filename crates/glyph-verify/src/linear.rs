//! Wing–Gong linearizability checker with Lowe's memoization, Union-Find coupled key
//! components, and Porcupine `:info` indeterminate call support.
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/linear.blood`, MIT License — see `NOTICE`).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use crate::model::{
    resolve_suite, Exact, FailureId, FailureKind, Model, Proof, ProofStats, Spec, UnknownReason,
    Witness,
};

/// One concurrent invocation/response recorded in a history.
///
/// `return_t == Some(t)` is a completed call; `return_t == None` is a Jepsen/Porcupine `:info`
/// indeterminate call (crashed or timed out) that may take effect at any time `>= invoke_t` or not
/// at all.
///
/// **Per-client program order & `:info` client retirement:** calls sharing a `client` ID are
/// ordered by `(invoke_t, history_index)` (even when timestamps tie). An indeterminate `:info`
/// call cannot linearize *after* a later call of the same `client` ID — following Jepsen's
/// convention, retire the `client` ID after an indeterminate call (assign a fresh `client` ID to
/// subsequent requests from that process) if the crashed call's effect may still land later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call<A> {
    pub client: u16,
    pub invoke_t: u64,
    pub return_t: Option<u64>,
    pub key: u64,
    pub op: A,
}

impl<A> Call<A> {
    /// Construct a completed call invoking at `invoke_t` and returning at `return_t`.
    #[must_use]
    pub const fn completed(client: u16, invoke_t: u64, return_t: u64, key: u64, op: A) -> Self {
        Self {
            client,
            invoke_t,
            return_t: Some(return_t),
            key,
            op,
        }
    }

    /// Construct a Porcupine `:info` indeterminate call invoking at `invoke_t`.
    #[must_use]
    pub const fn indeterminate(client: u16, invoke_t: u64, key: u64, op: A) -> Self {
        Self {
            client,
            invoke_t,
            return_t: None,
            key,
            op,
        }
    }
}

/// Options for [`Spec::try_linearizable`] / [`Spec::linearizable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinearOptions {
    pub max_configs: u64,
    pub name: String,
}

impl Default for LinearOptions {
    fn default() -> Self {
        Self {
            max_configs: 1_000_000,
            name: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decide {
    Yes,
    No,
    Over,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EventTime {
    At(u64),
    Open,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct EventKey {
    t: EventTime,
    ret: u8,
    node: usize,
}

struct ClientOrder {
    prev_req: Vec<Option<usize>>,
    cli_id: Vec<usize>,
    cli_ord: Vec<usize>,
    n_clients: usize,
}

/// Flat open-addressed `(state_id, linearized_bitset)` memoization table (Lowe's memo).
struct Memo {
    words: usize,
    keys: Vec<u64>,
    slots: Vec<u64>,
    mask: usize,
    len: usize,
}

#[inline]
fn wymix(a: u64, b: u64) -> u64 {
    let prod = u128::from(a).wrapping_mul(u128::from(b));
    (prod as u64) ^ ((prod >> 64) as u64)
}

#[inline]
fn memo_mix(h: u64, w: u64) -> u64 {
    wymix(h ^ 0xa076_1d64_78bd_642f, w ^ 0xe703_7ed1_a0b4_28db)
}

impl Memo {
    fn new(words: usize) -> Self {
        Self {
            words,
            keys: Vec::with_capacity(64 * (words + 1)),
            slots: vec![0u64; 64],
            mask: 63,
            len: 0,
        }
    }

    fn hash_slice(&self, slice: &[u64]) -> u64 {
        let mut h = 0x8ebc_6af0_9c88_c6e3u64;
        for &w in slice {
            h = memo_mix(h, w);
        }
        wymix(h, slice.len() as u64)
    }

    fn hash_live(&self, sid: u64, bits: &[u64]) -> u64 {
        let mut h = memo_mix(0x8ebc_6af0_9c88_c6e3, sid);
        for &b in bits {
            h = memo_mix(h, b);
        }
        wymix(h, (self.words + 1) as u64)
    }

    fn add(&mut self, sid: u64, bits: &[u64]) -> bool {
        let stride = self.words + 1;
        let h = self.hash_live(sid, bits);
        let mut at = (h as usize) & self.mask;
        let slot = loop {
            let e = self.slots[at];
            if e == 0 {
                break at;
            }
            let base = ((e - 1) as usize) * stride;
            if self.keys[base] == sid && self.keys[base + 1..base + stride] == *bits {
                return false;
            }
            at = (at + 1) & self.mask;
        };

        self.keys.push(sid);
        self.keys.extend_from_slice(bits);
        self.len += 1;
        let entry = self.len as u64;

        if self.len * 8 > (self.mask + 1) * 7 {
            let cap = (self.mask + 1) * 2;
            let mask = cap - 1;
            let mut fresh = vec![0u64; cap];
            for e in 0..self.len {
                let base = e * stride;
                let eh = self.hash_slice(&self.keys[base..base + stride]);
                let mut pos = (eh as usize) & mask;
                while fresh[pos] != 0 {
                    pos = (pos + 1) & mask;
                }
                fresh[pos] = (e + 1) as u64;
            }
            self.slots = fresh;
            self.mask = mask;
        } else {
            self.slots[slot] = entry;
        }
        true
    }
}

/// Circular doubly-linked Wing–Gong event timeline (`2n` is the sentinel head).
struct Timeline {
    next: Vec<usize>,
    prev: Vec<usize>,
}

impl Timeline {
    fn unlink(&mut self, x: usize) {
        let p = self.prev[x];
        let n = self.next[x];
        self.next[p] = n;
        self.prev[n] = p;
    }

    fn relink(&mut self, x: usize) {
        let p = self.prev[x];
        let n = self.next[x];
        self.next[p] = x;
        self.prev[n] = x;
    }
}

#[derive(Clone, Copy)]
struct SearchFrame {
    j: usize,
    from: usize,
    prev_hi: usize,
    prev_t: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct TupleKey(Vec<usize>);

impl Hash for TupleKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

fn intern<T: Clone + Eq + Hash>(states: &mut Vec<T>, ix: &mut HashMap<T, usize>, val: T) -> usize {
    if let Some(&id) = ix.get(&val) {
        return id;
    }
    let id = states.len();
    ix.insert(val.clone(), id);
    states.push(val);
    id
}

fn build_client_order<A>(calls: &[Call<A>], sub: &[usize], req: &[bool]) -> ClientOrder {
    let n = sub.len();
    let mut by_cli: Vec<(u16, u64, usize)> = Vec::with_capacity(n);
    for (j, &idx) in sub.iter().enumerate() {
        let c = &calls[idx];
        by_cli.push((c.client, c.invoke_t, j));
    }
    by_cli.sort_unstable();

    let mut prev_req = vec![None; n];
    let mut cli_id = vec![0usize; n];
    let mut cli_ord = vec![0usize; n];
    let mut c_count = 0usize;
    let mut ord = 0usize;
    let mut last_req = None;
    for (i, &(client, _, j)) in by_cli.iter().enumerate() {
        if i > 0 && client != by_cli[i - 1].0 {
            c_count += 1;
            ord = 0;
            last_req = None;
        }
        cli_id[j] = c_count;
        cli_ord[j] = ord;
        prev_req[j] = last_req;
        ord += 1;
        if req[j] {
            last_req = Some(j);
        }
    }
    ClientOrder {
        prev_req,
        cli_id,
        cli_ord,
        n_clients: if n == 0 { 0 } else { c_count + 1 },
    }
}

fn advance_odometer(odom: &mut [usize], base: usize) -> bool {
    for slot in odom.iter_mut().rev() {
        *slot += 1;
        if *slot < base {
            return true;
        }
        *slot = 0;
    }
    false
}

fn decide_component<M, S, A>(
    model: &M,
    calls: &[Call<A>],
    sub: &[usize],
    comp_keys: &[u64],
    need: &[bool],
    max_configs: u64,
    spent: &mut u64,
) -> Decide
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
{
    let coupled = comp_keys.len() > 1;
    let k_keys = comp_keys.len();
    let n = sub.len();
    for &idx in sub {
        let c = &calls[idx];
        if let Some(rt) = c.return_t {
            if rt < c.invoke_t {
                return Decide::No;
            }
        }
    }

    let head = 2 * n;
    let mut evs = Vec::with_capacity(head);
    let mut req = vec![false; n];
    let mut must = 0usize;
    for j in 0..n {
        let c = &calls[sub[j]];
        let (is_req, ret_ev) = match c.return_t {
            Some(rt) if need[j] => (true, EventTime::At(rt)),
            _ => (false, EventTime::Open),
        };
        req[j] = is_req;
        evs.push(EventKey {
            t: EventTime::At(c.invoke_t),
            ret: 0,
            node: 2 * j,
        });
        evs.push(EventKey {
            t: ret_ev,
            ret: 1,
            node: 2 * j + 1,
        });
        if is_req {
            must += 1;
        }
    }
    evs.sort_unstable();

    let order = build_client_order(calls, sub, &req);
    let mut cli_hi = vec![0usize; order.n_clients];
    let mut tl = Timeline {
        next: vec![head; head + 1],
        prev: vec![head; head + 1],
    };
    for i in 0..head {
        let x = evs[i].node;
        let before = if i == 0 { head } else { evs[i - 1].node };
        tl.next[before] = x;
        tl.prev[x] = before;
        tl.next[x] = head;
        tl.prev[head] = x;
    }

    let call_slot: Vec<usize> = if coupled {
        sub.iter()
            .map(|&idx| {
                comp_keys
                    .binary_search(&calls[idx].key)
                    .expect("key in component")
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut inits = Vec::new();
    model.init(&mut inits);
    let mut states = Vec::with_capacity(64);
    let mut state_ix = HashMap::with_capacity(64);
    let mut base_ids = Vec::new();
    for init_s in inits {
        let prev_len = states.len();
        let sid = intern(&mut states, &mut state_ix, init_s);
        if sid == prev_len {
            base_ids.push(sid);
        }
    }
    let r = base_ids.len();
    if r == 0 {
        return Decide::No;
    }
    if must == 0 {
        return Decide::Yes;
    }

    let mut tuples: Vec<TupleKey> = Vec::new();
    let mut tuple_ix: HashMap<TupleKey, usize> = HashMap::new();
    let opt_idx: Vec<usize> = (0..n).filter(|&j| !req[j]).collect();
    let words = n.div_ceil(64).max(1);
    let mut memo = Memo::new(words);
    let mut bits = vec![0u64; words];
    let mut mkey = vec![0u64; words];
    let mut stack: Vec<SearchFrame> = Vec::with_capacity(n);
    let mut odom = if coupled {
        vec![0usize; k_keys]
    } else {
        Vec::new()
    };
    let mut has_coupled = coupled;
    let mut roots_tried = 0u64;
    let mut base_pos = 0usize;
    let mut over = false;

    let res = loop {
        let root = if coupled {
            if !has_coupled {
                break Decide::No;
            }
            if roots_tried >= max_configs {
                over = true;
                break Decide::Over;
            }
            let ids: Vec<usize> = odom.iter().map(|&s| base_ids[s]).collect();
            roots_tried += 1;
            has_coupled = advance_odometer(&mut odom, r);
            intern(&mut tuples, &mut tuple_ix, TupleKey(ids))
        } else {
            if base_pos >= r {
                break Decide::No;
            }
            let id = base_ids[base_pos];
            base_pos += 1;
            id
        };

        let mut e = tl.next[head];
        let mut cur = root;
        let mut left = must;
        let mut cur_t = 0u64;

        let one = loop {
            if left == 0 {
                break Decide::Yes;
            }
            if e != head && e.is_multiple_of(2) {
                let j = e / 2;
                let cj = &calls[sub[j]];
                let cid = order.cli_id[j];
                let cord = order.cli_ord[j];
                let time_ok = cj.return_t.is_none_or(|rt| rt >= cur_t);
                let prev_ok =
                    order.prev_req[j].is_none_or(|pr| (bits[pr / 64] & (1u64 << (pr % 64))) != 0);
                if !(time_ok && prev_ok && cli_hi[cid] <= cord) {
                    e = tl.next[e];
                    continue;
                }
                let word = 1u64 << (j % 64);
                let slot_idx = if coupled { call_slot[j] } else { 0 };
                let cur_s_id = if coupled {
                    tuples[cur].0[slot_idx]
                } else {
                    cur
                };

                let next_id_opt = if let Some(next_s) = model.step(&states[cur_s_id], &cj.op) {
                    let sid = intern(&mut states, &mut state_ix, next_s);
                    let id = if coupled {
                        if sid == cur_s_id {
                            cur
                        } else {
                            let mut nt = tuples[cur].0.clone();
                            nt[slot_idx] = sid;
                            intern(&mut tuples, &mut tuple_ix, TupleKey(nt))
                        }
                    } else {
                        sid
                    };
                    if !req[j] && id == cur {
                        None
                    } else {
                        bits[j / 64] |= word;
                        if *spent >= max_configs {
                            over = true;
                        }
                        let entered = if over {
                            false
                        } else if opt_idx.is_empty() {
                            memo.add(id as u64, &bits)
                        } else {
                            let next_t = cj.invoke_t.max(cur_t);
                            let next_hi = cord + 1;
                            mkey.copy_from_slice(&bits);
                            for &q in &opt_idx {
                                let cq = &calls[sub[q]];
                                let qcid = order.cli_id[q];
                                let qhi = if qcid == cid { next_hi } else { cli_hi[qcid] };
                                if cq.return_t.is_some_and(|rt| rt < next_t)
                                    || qhi > order.cli_ord[q]
                                {
                                    mkey[q / 64] |= 1u64 << (q % 64);
                                }
                            }
                            memo.add(id as u64, &mkey)
                        };
                        if entered {
                            *spent += 1;
                            Some(id)
                        } else {
                            bits[j / 64] &= !word;
                            None
                        }
                    }
                } else {
                    None
                };

                if over {
                    break Decide::Over;
                }
                if let Some(next_id) = next_id_opt {
                    let old_hi = cli_hi[cid];
                    let next_t = cj.invoke_t.max(cur_t);
                    cli_hi[cid] = cord + 1;
                    stack.push(SearchFrame {
                        j,
                        from: cur,
                        prev_hi: old_hi,
                        prev_t: cur_t,
                    });
                    tl.unlink(e);
                    tl.unlink(e + 1);
                    e = tl.next[head];
                    cur = next_id;
                    if req[j] {
                        left -= 1;
                    }
                    cur_t = next_t;
                } else {
                    e = tl.next[e];
                }
            } else {
                let Some(frame) = stack.pop() else {
                    break Decide::No;
                };
                cli_hi[order.cli_id[frame.j]] = frame.prev_hi;
                tl.relink(2 * frame.j + 1);
                tl.relink(2 * frame.j);
                bits[frame.j / 64] &= !(1u64 << (frame.j % 64));
                e = tl.next[2 * frame.j];
                cur = frame.from;
                if req[frame.j] {
                    left += 1;
                }
                cur_t = frame.prev_t;
            }
        };

        // Reset timeline/stack if leaving a failed root (stack is already empty on `No`).
        if one != Decide::No {
            break one;
        }
    };

    if res == Decide::No && over {
        Decide::Over
    } else {
        res
    }
}

struct KeyComp {
    keys: Vec<u64>,
    calls: Vec<usize>,
}

fn uf_find(par: &mut [usize], x: usize) -> usize {
    let mut r = x;
    while par[r] != r {
        r = par[r];
    }
    let mut c = x;
    while par[c] != r {
        let nx = par[c];
        par[c] = r;
        c = nx;
    }
    r
}

fn uf_union(par: &mut [usize], a: usize, b: usize) {
    let ra = uf_find(par, a);
    let rb = uf_find(par, b);
    if ra < rb {
        par[rb] = ra;
    } else if rb < ra {
        par[ra] = rb;
    }
}

fn partitions<A>(calls: &[Call<A>]) -> Vec<(u64, Vec<usize>)> {
    let mut order: Vec<(u64, usize)> = calls.iter().enumerate().map(|(i, c)| (c.key, i)).collect();
    order.sort_unstable();
    let mut parts: Vec<(u64, Vec<usize>)> = Vec::new();
    for (k, idx) in order {
        if let Some(last) = parts.last_mut().filter(|(lk, _)| *lk == k) {
            last.1.push(idx);
        } else {
            parts.push((k, vec![idx]));
        }
    }
    parts
}

/// Group keys linked by per-client program-order edges not already implied by strict real-time
/// ordering (`a.return_t < b.invoke_t`). Independent keys remain singletons.
fn coupled_components<A>(calls: &[Call<A>]) -> (Vec<KeyComp>, usize) {
    let parts = partitions(calls);
    let np = parts.len();
    let keys: Vec<u64> = parts.iter().map(|(k, _)| *k).collect();
    if np <= 1 {
        let out = parts
            .into_iter()
            .map(|(k, cs)| KeyComp {
                keys: vec![k],
                calls: cs,
            })
            .collect();
        return (out, np);
    }

    let mut par: Vec<usize> = (0..np).collect();
    let mut by_cli: Vec<(u16, u64, usize)> = calls
        .iter()
        .enumerate()
        .map(|(i, c)| (c.client, c.invoke_t, i))
        .collect();
    by_cli.sort_unstable();

    let mut active_part: Option<usize> = None;
    let mut active_ret: Option<u64> = None;
    for (i, &(cli, _, idx)) in by_cli.iter().enumerate() {
        if i > 0 && cli != by_cli[i - 1].0 {
            active_part = None;
            active_ret = None;
        }
        let c = &calls[idx];
        let p = keys.binary_search(&c.key).expect("key present");
        let covers = active_ret.is_none_or(|rt| rt >= c.invoke_t);
        if let Some(ap) = active_part.filter(|_| covers) {
            if ap != p {
                uf_union(&mut par, p, ap);
            }
            active_ret = match (active_ret, c.return_t) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            };
        } else {
            active_part = Some(p);
            active_ret = c.return_t;
        }
    }

    let mut root_to_comp: Vec<Option<usize>> = vec![None; np];
    let mut comps: Vec<KeyComp> = Vec::new();
    for (p, (k, cs)) in parts.into_iter().enumerate() {
        let r = uf_find(&mut par, p);
        if let Some(ci) = root_to_comp[r] {
            comps[ci].keys.push(k);
            comps[ci].calls.extend(cs);
        } else {
            root_to_comp[r] = Some(comps.len());
            comps.push(KeyComp {
                keys: vec![k],
                calls: cs,
            });
        }
    }
    for comp in &mut comps {
        if comp.keys.len() > 1 {
            comp.keys.sort_unstable();
            comp.calls.sort_unstable();
        }
    }
    (comps, np)
}

/// Binary-search the earliest return timestamp at which completed calls cease to linearize.
fn failing_frontier<M, S, A>(
    model: &M,
    calls: &[Call<A>],
    sub: &[usize],
    comp_keys: &[u64],
    max_configs: u64,
) -> Vec<A>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone,
{
    let mut ts: Vec<u64> = sub.iter().filter_map(|&idx| calls[idx].return_t).collect();
    if ts.is_empty() {
        return sub.iter().map(|&idx| calls[idx].op.clone()).collect();
    }
    ts.sort_unstable();
    ts.dedup();

    let mut need = vec![false; sub.len()];
    let mut lo = 0usize;
    let mut hi = ts.len() - 1;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        for (j, &idx) in sub.iter().enumerate() {
            need[j] = calls[idx].return_t.is_some_and(|rt| rt <= ts[mid]);
        }
        let mut spent = 0u64;
        if decide_component(model, calls, sub, comp_keys, &need, max_configs, &mut spent)
            == Decide::No
        {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let cutoff = ts[hi];
    sub.iter()
        .filter(|&&idx| calls[idx].invoke_t <= cutoff)
        .map(|&idx| calls[idx].op.clone())
        .collect()
}

impl<M, S, A> Spec<M, S, A, Exact>
where
    M: Model<S, A>,
    S: Clone + Eq + Hash,
    A: Clone,
{
    /// Pure Wing–Gong + Lowe's-memo linearizability check over concurrent `calls`.
    #[must_use]
    pub fn try_linearizable(&self, calls: &[Call<A>], options: &LinearOptions) -> Proof<A> {
        let suite = resolve_suite(&options.name, "linearizable");

        // Reject malformed calls (`return_t < invoke_t`) up front.
        for (idx, c) in calls.iter().enumerate() {
            if let Some(rt) = c.return_t {
                if rt < c.invoke_t {
                    return Proof::Violated {
                        id: FailureId::in_suite(suite, "history", FailureKind::HistoryMalformed),
                        detail: format!(
                            "{suite}: call #{idx} (client {}, key {}) returned at {rt} before invoke_t {}",
                            c.client, c.key, c.invoke_t
                        ),
                        witness: Witness::Trace {
                            steps: vec![c.op.clone()],
                            root: None,
                        },
                        secondary: Vec::new(),
                    };
                }
            }
        }

        let (comps, total_keys) = coupled_components(calls);
        let mut total_spent = 0u64;

        for comp in &comps {
            let need = vec![true; comp.calls.len()];
            let mut spent = 0u64;
            let remaining = options.max_configs.saturating_sub(total_spent);
            match decide_component(
                &self.model,
                calls,
                &comp.calls,
                &comp.keys,
                &need,
                remaining,
                &mut spent,
            ) {
                Decide::Yes => {
                    total_spent = total_spent.saturating_add(spent);
                }
                Decide::Over => {
                    return Proof::Unknown {
                        reason: UnknownReason::BudgetExceeded,
                        detail: format!(
                            "{suite}: linearizability search exceeded max_configs ({})",
                            options.max_configs
                        ),
                    };
                }
                Decide::No => {
                    let steps = failing_frontier(
                        &self.model,
                        calls,
                        &comp.calls,
                        &comp.keys,
                        options.max_configs,
                    );
                    let key_desc: Vec<String> = comp.keys.iter().map(u64::to_string).collect();
                    return Proof::Violated {
                        id: FailureId::in_suite(
                            suite,
                            format!("key:{}", key_desc.join(",")),
                            FailureKind::Linearizability,
                        ),
                        detail: format!(
                            "{suite}: no valid linearization exists for key(s) [{}] ({} frontier call(s))",
                            key_desc.join(","),
                            steps.len()
                        ),
                        witness: Witness::Trace { steps, root: None },
                        secondary: Vec::new(),
                    };
                }
            }
        }

        Proof::Proved {
            stats: ProofStats::Linear {
                calls: calls.len() as u64,
                configs: total_spent,
                keys: total_keys as u64,
            },
        }
    }

    /// Fail-by-default shell over [`Self::try_linearizable`].
    pub fn linearizable(&self, calls: &[Call<A>], options: &LinearOptions)
    where
        A: std::fmt::Debug,
    {
        self.try_linearizable(calls, options).assert_proved();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::spec;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RegOp {
        Write(u32),
        Read(u32),
    }

    struct RegModel;
    impl Model<u32, RegOp> for RegModel {
        fn init(&self, out: &mut Vec<u32>) {
            out.push(0);
        }
        fn actions(&self, _s: &u32, _out: &mut Vec<RegOp>) {}
        fn step(&self, &s: &u32, a: &RegOp) -> Option<u32> {
            match *a {
                RegOp::Write(v) => Some(v),
                RegOp::Read(v) => (v == s).then_some(s),
            }
        }
    }

    #[test]
    fn linearizability_proves_valid_overlapping_and_info_histories_and_catches_stale_reads() {
        let sp = spec(RegModel);

        // 1. Overlapping write(1) [0..10] and read(1) [5..15] -> linearizable!
        let valid = vec![
            Call::completed(0, 0, 10, 1, RegOp::Write(1)),
            Call::completed(1, 5, 15, 1, RegOp::Read(1)),
        ];
        sp.linearizable(&valid, &LinearOptions::default());

        // 2. Stale read(0) AFTER write(1) completed -> NOT linearizable!
        let stale = vec![
            Call::completed(0, 0, 10, 1, RegOp::Write(1)),
            Call::completed(1, 12, 20, 1, RegOp::Read(0)),
        ];
        let v = sp.try_linearizable(&stale, &LinearOptions::default());
        assert!(matches!(
            v,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::Linearizability,
                    ..
                },
                ..
            }
        ));

        // 3. Porcupine :info indeterminate write(7) may either take effect (read 7) OR not (read 0).
        let info_took_effect = vec![
            Call::indeterminate(0, 0, 1, RegOp::Write(7)),
            Call::completed(1, 5, 10, 1, RegOp::Read(7)),
        ];
        sp.linearizable(&info_took_effect, &LinearOptions::default());

        let info_no_effect = vec![
            Call::indeterminate(0, 0, 1, RegOp::Write(7)),
            Call::completed(1, 5, 10, 1, RegOp::Read(0)),
        ];
        sp.linearizable(&info_no_effect, &LinearOptions::default());

        // 4. Malformed return_t < invoke_t caught cleanly.
        let malformed = vec![Call::completed(0, 10, 5, 1, RegOp::Write(1))];
        assert!(matches!(
            sp.try_linearizable(&malformed, &LinearOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::HistoryMalformed,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn coupled_multi_key_client_program_order_catches_cross_key_cycle() {
        let sp = spec(RegModel);
        // Client 0 does Write(key=1, 1) [0..20] then Read(key=2, 0) [5..25] (overlapping!).
        // Client 1 does Write(key=2, 1) [0..20] then Read(key=1, 0) [5..25] (overlapping!).
        // Each key individually is linearizable, AND timestamps overlap, but Client 0's program
        // order forces Write(k1,1) < Read(k2,0) < Write(k2,1) < Read(k1,0) < Write(k1,1) — a cycle!
        let cross_key = vec![
            Call::completed(0, 0, 20, 1, RegOp::Write(1)),
            Call::completed(0, 5, 25, 2, RegOp::Read(0)),
            Call::completed(1, 0, 20, 2, RegOp::Write(1)),
            Call::completed(1, 5, 25, 1, RegOp::Read(0)),
        ];
        let v = sp.try_linearizable(&cross_key, &LinearOptions::default());
        assert!(matches!(
            v,
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::Linearizability,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn memo_tracks_state_id_and_enforces_tied_timestamp_client_order_and_budget() {
        // 1. State-dependent memo test (kills "memo keyed on bitset alone, dropping state_id"):
        //    Non-commutative register: Write(1) then Write(2) leaves 2, while Write(2) then
        //    Write(1) leaves 1. Both cover the exact same bitset {0, 1}, but only state=1 allows
        //    a subsequent Read(1) to linearize!
        let sp = spec(RegModel);
        let non_comm = vec![
            Call::completed(0, 0, 10, 1, RegOp::Write(1)),
            Call::completed(1, 0, 10, 1, RegOp::Write(2)),
            Call::completed(2, 12, 15, 1, RegOp::Read(1)),
        ];
        sp.linearizable(&non_comm, &LinearOptions::default());

        // 2. Tied-timestamp per-client program order (kills "client order dropped"):
        //    Client 0 has Write(1) [0..10] then Read(0) [0..10]. Real-time alone allows Read(0)
        //    before Write(1), but Client 0's program order forbids it!
        let tied_po = vec![
            Call::completed(0, 0, 10, 1, RegOp::Write(1)),
            Call::completed(0, 0, 10, 1, RegOp::Read(0)),
        ];
        assert!(matches!(
            sp.try_linearizable(&tied_po, &LinearOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::Linearizability,
                    ..
                },
                ..
            }
        ));

        // 2b. Per-client program order (`cli_hi`) forbids an earlier :info call from linearizing
        //     after a later completed call of the same client (Jepsen client-id retirement rule).
        let info_after_same_client = vec![
            Call::indeterminate(0, 0, 1, RegOp::Write(7)),
            Call::completed(0, 5, 10, 1, RegOp::Read(0)),
            Call::completed(1, 20, 30, 1, RegOp::Read(7)),
        ];
        assert!(matches!(
            sp.try_linearizable(&info_after_same_client, &LinearOptions::default()),
            Proof::Violated {
                id: FailureId {
                    kind: FailureKind::Linearizability,
                    ..
                },
                ..
            }
        ));

        // 2c. Frontier binary search + real-time ordering of optional earlier calls:
        //     A=[0..2] Write(1), B=[1..20] Write(2), C=[5..10] Read(0) (fails at t=10!).
        //     When frontier checks cutoff=2, A is required (passes); at cutoff=10, C requires
        //     state 0 while A must precede C in real time -> fails at frontier t=10!
        let frontier_hist = vec![
            Call::completed(0, 0, 2, 1, RegOp::Write(1)),
            Call::completed(1, 1, 20, 1, RegOp::Write(2)),
            Call::completed(2, 5, 10, 1, RegOp::Read(0)),
        ];
        let Proof::Violated {
            id:
                FailureId {
                    kind: FailureKind::Linearizability,
                    ..
                },
            witness: Witness::Trace { steps, .. },
            ..
        } = sp.try_linearizable(&frontier_hist, &LinearOptions::default())
        else {
            panic!("expected frontier violation");
        };
        assert_eq!(steps.len(), 3);

        // 3. Budget exhaustion returns Unknown(BudgetExceeded).
        let over = sp.try_linearizable(
            &non_comm,
            &LinearOptions {
                max_configs: 1,
                name: "tight".to_owned(),
            },
        );
        assert!(matches!(
            over,
            Proof::Unknown {
                reason: UnknownReason::BudgetExceeded,
                ..
            }
        ));
    }

    #[test]
    fn differential_linearizability_matches_brute_force_oracle_over_200_histories() {
        use crate::tape::Rng;

        // Independent brute-force recursive oracle over a single-key or 2-key register history
        // checking exact real-time + per-client program order (with Jepsen client retirement on :info).
        fn brute_lin(calls: &[Call<RegOp>]) -> bool {
            let n = calls.len();
            let mut order: Vec<(u16, u64, usize)> = calls
                .iter()
                .enumerate()
                .map(|(i, c)| (c.client, c.invoke_t, i))
                .collect();
            order.sort_unstable();
            let mut cli_ord = vec![0usize; n];
            let mut prev_req = vec![None; n];
            let mut cur_cli = None;
            let mut ord = 0usize;
            let mut last_req = None;
            for (cli, _, idx) in order {
                if cur_cli != Some(cli) {
                    cur_cli = Some(cli);
                    ord = 0;
                    last_req = None;
                }
                cli_ord[idx] = ord;
                prev_req[idx] = last_req;
                ord += 1;
                if calls[idx].return_t.is_some() {
                    last_req = Some(idx);
                }
            }

            #[expect(
                clippy::too_many_arguments,
                reason = "small independent brute-force test oracle"
            )]
            fn dfs(
                calls: &[Call<RegOp>],
                cli_ord: &[usize],
                prev_req: &[Option<usize>],
                used: u32,
                req_mask: u32,
                cur_t: u64,
                cli_hi: &mut [usize; 8],
                regs: [u32; 2],
            ) -> bool {
                if (used & req_mask) == req_mask {
                    return true;
                }
                for i in 0..calls.len() {
                    if (used & (1 << i)) != 0 {
                        continue;
                    }
                    let c = &calls[i];
                    if c.return_t.is_some_and(|rt| rt < cur_t) {
                        continue;
                    }
                    if prev_req[i].is_some_and(|pr| (used & (1 << pr)) == 0) {
                        continue;
                    }
                    let cid = c.client as usize;
                    if cli_hi[cid] > cli_ord[i] {
                        continue;
                    }
                    let k = c.key as usize;
                    let mut next_regs = regs;
                    match c.op {
                        RegOp::Write(v) => next_regs[k] = v,
                        RegOp::Read(v) if regs[k] == v => {}
                        RegOp::Read(_) => continue,
                    }
                    let old_hi = cli_hi[cid];
                    cli_hi[cid] = cli_ord[i] + 1;
                    let ok = dfs(
                        calls,
                        cli_ord,
                        prev_req,
                        used | (1 << i),
                        req_mask,
                        cur_t.max(c.invoke_t),
                        cli_hi,
                        next_regs,
                    );
                    cli_hi[cid] = old_hi;
                    if ok {
                        return true;
                    }
                }
                false
            }

            let mut req_mask = 0u32;
            for (i, c) in calls.iter().enumerate() {
                if c.return_t.is_some() {
                    req_mask |= 1 << i;
                }
            }
            let mut cli_hi = [0usize; 8];
            dfs(
                calls,
                &cli_ord,
                &prev_req,
                0,
                req_mask,
                0,
                &mut cli_hi,
                [0, 0],
            )
        }

        let sp = spec(RegModel);
        let mut rng = Rng::seeded(0x11ea_beef);
        for case in 0..200u64 {
            let n = (2 + rng.below(4)) as usize; // 2..=5 calls
            let mut calls = Vec::with_capacity(n);
            let mut retired = [false; 4];
            for _ in 0..n {
                // Pick an unretired client id (Jepsen convention after :info).
                let mut client = rng.below(4) as u16;
                for off in 0..4u16 {
                    let cand = (client + off) % 4;
                    if !retired[cand as usize] {
                        client = cand;
                        break;
                    }
                }
                if retired[client as usize] {
                    break;
                }
                let inv = rng.below(10);
                let is_info = rng.below(6) == 0;
                let ret = if is_info {
                    retired[client as usize] = true;
                    None
                } else {
                    Some(inv + rng.below(8))
                };
                let key = rng.below(2);
                let op = if rng.below(2) == 0 {
                    RegOp::Write(1 + rng.below(2) as u32)
                } else {
                    RegOp::Read(rng.below(3) as u32)
                };
                calls.push(Call {
                    client,
                    invoke_t: inv,
                    return_t: ret,
                    key,
                    op,
                });
            }
            let expected = brute_lin(&calls);
            let verdict = sp.try_linearizable(&calls, &LinearOptions::default());
            assert_eq!(
                verdict.is_proved(),
                expected,
                "linearizability mismatch on case {case}: calls={calls:?}, verdict={verdict:?}"
            );
        }
    }
}
