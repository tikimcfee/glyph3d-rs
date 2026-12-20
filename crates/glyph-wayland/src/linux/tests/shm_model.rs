//! A model of `wl_shm` buffers across passes of the server loop, written in the review of the
//! change that reads a surface's pixels once per pass (2026-12-20).
//!
//! The model drives a real client socket with random commits (the same buffer again, a new
//! one, one destroyed mid-pass, a pool grown, a sync subsurface whose cached state a parent
//! commit applies, commits with no attach, detaches) and checks after every pass that the
//! client was sent one `wl_buffer.release` for each attach it committed, that no pending
//! buffer reaches the host, that an event whose buffer was superseded has a later frame for
//! its surface in the same batch, that the last frame holds the pixels of the last buffer
//! applied, and that nothing is left owed.
use super::fuzz::*;
use crate::linux::compositor::{BufferUpdate, UiEvent};
use crate::linux::core::ClientId;
use crate::linux::proto::*;
use crate::linux::schema::Interface;
use crate::linux::wire::*;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

struct Script {
    ifaces: HashMap<u32, &'static Interface>,
    next: u32,
    bytes: Vec<u8>,
    fds: Vec<OwnedFd>,
}
impl Script {
    fn new() -> Self {
        let mut ifaces = HashMap::new();
        ifaces.insert(1, &wl_display::INTERFACE);
        Self {
            ifaces,
            next: 2,
            bytes: Vec::new(),
            fds: Vec::new(),
        }
    }
    fn id(&mut self, i: &'static Interface) -> u32 {
        let id = self.next;
        self.next += 1;
        self.ifaces.insert(id, i);
        id
    }
    fn req(&mut self, id: u32, op: u16, args: Vec<Value>) {
        let iface = self.ifaces[&id];
        let mut fds = Vec::new();
        self.bytes
            .extend(encode(id, op, iface.requests[op as usize].args, args, &mut fds).unwrap());
        self.fds.extend(fds);
    }
    fn new_id(&mut self, parent: u32, op: u16, i: &'static Interface, rest: Vec<Value>) -> u32 {
        let id = self.id(i);
        let mut a = vec![Value::NewId(id)];
        a.extend(rest);
        self.req(parent, op, a);
        id
    }
    fn bind(&mut self, reg: u32, name: u32, version: u32) -> u32 {
        let (iname, _) = GLOBALS[name as usize - 1];
        let i = crate::linux::schema::find(iname).unwrap();
        let id = self.id(i);
        self.req(
            reg,
            wl_registry::REQ_BIND,
            vec![
                Value::Uint(name),
                Value::NewIdDyn {
                    interface: iname.into(),
                    version,
                    id,
                },
            ],
        );
        id
    }
    fn send(&mut self, s: &UnixStream) {
        let bytes = std::mem::take(&mut self.bytes);
        let fds = std::mem::take(&mut self.fds);
        let n = send_with_fds(s, &bytes, &fds);
        assert_eq!(n, bytes.len(), "one write");
    }
}

const W: i32 = 4;
const H: i32 = 4;
const BUFSZ: usize = (W * H * 4) as usize;
const SLOTS: usize = 6;

fn releases(bytes: &[u8], buffers: &HashMap<u32, usize>) -> (HashMap<u32, usize>, Vec<String>) {
    let mut out = HashMap::new();
    let mut errors = Vec::new();
    let mut at = 0;
    while let Some((id, op, size)) = peek_header(&bytes[at..]) {
        if at + size > bytes.len() {
            break;
        }
        if id == 1 && op == wl_display::EVT_ERROR {
            errors.push(format!("{:?}", &bytes[at..at + size]));
        }
        if op == wl_buffer::EVT_RELEASE && size == 8 && buffers.contains_key(&id) {
            *out.entry(id).or_default() += 1;
        }
        at += size;
    }
    (out, errors)
}

struct Model {
    rng: Rng,
}

fn run_seed(seed: u64, passes: usize, take_mid_pass: bool) {
    let mut m = Model {
        rng: Rng::new(seed),
    };
    let mut w = World::new();
    let (c, s): (ClientId, UnixStream) = w.connect();
    let mut sc = Script::new();
    let reg = sc.new_id(
        1,
        wl_display::REQ_GET_REGISTRY,
        &wl_registry::INTERFACE,
        vec![],
    );
    let comp = sc.bind(reg, 1, 6);
    let subc = sc.bind(reg, 2, 1);
    let shm = sc.bind(reg, 3, 1);
    let mut fill = vec![0u8; SLOTS * BUFSZ * 2];
    for i in 0..SLOTS {
        fill[i * BUFSZ..(i + 1) * BUFSZ].fill(i as u8 + 1);
    }
    let pool = sc.new_id(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![
            Value::Fd(memfd(fill.len() as u64, Some(&fill))),
            Value::Int((SLOTS * BUFSZ) as i32),
        ],
    );
    let mut pool_len = SLOTS * BUFSZ;
    let mk_surf = |sc: &mut Script| {
        sc.new_id(
            comp,
            wl_compositor::REQ_CREATE_SURFACE,
            &wl_surface::INTERFACE,
            vec![],
        )
    };
    let s0 = mk_surf(&mut sc);
    let s1 = mk_surf(&mut sc);
    let parent = mk_surf(&mut sc);
    let child = mk_surf(&mut sc);
    let _sub = sc.new_id(
        subc,
        wl_subcompositor::REQ_GET_SUBSURFACE,
        &wl_subsurface::INTERFACE,
        vec![Value::Object(child), Value::Object(parent)],
    );
    // live buffer id -> slot
    let mut live: HashMap<u32, usize> = HashMap::new();
    let mut ever: HashMap<u32, usize> = HashMap::new();
    let new_buf = |sc: &mut Script, slot: usize| {
        sc.new_id(
            pool,
            wl_shm_pool::REQ_CREATE_BUFFER,
            &wl_buffer::INTERFACE,
            vec![
                Value::Int((slot * BUFSZ) as i32),
                Value::Int(W),
                Value::Int(H),
                Value::Int(W * 4),
                Value::Uint(0),
            ],
        )
    };
    for slot in 0..SLOTS {
        let b = new_buf(&mut sc, slot);
        live.insert(b, slot);
        ever.insert(b, slot);
    }
    sc.send(&s);
    w.srv.run_once(&mut w.comp, 0).unwrap();
    let _ = w.comp.take_events();
    drain_client(&s);

    let mut child_cached: Option<u32> = None;
    for pass in 0..passes {
        let mut expect: HashMap<u32, usize> = HashMap::new();
        // surface id -> last applied buffer this pass (Some(Some(b)) attach, Some(None) detach)
        let mut last_applied: HashMap<u32, Option<u32>> = HashMap::new();
        let mut destroyed_now: Vec<u32> = Vec::new();
        let n = 1 + m.rng.below(16);
        for _ in 0..n {
            let ids: Vec<u32> = {
                let mut v: Vec<u32> = live.keys().copied().collect();
                v.sort();
                v
            };
            match m.rng.below(10) {
                0..=3 => {
                    let surf = [s0, s1, parent][m.rng.below(3)];
                    let b = if m.rng.chance(1, 10) || ids.is_empty() {
                        0
                    } else {
                        ids[m.rng.below(ids.len())]
                    };
                    sc.req(
                        surf,
                        wl_surface::REQ_ATTACH,
                        vec![Value::Object(b), Value::Int(0), Value::Int(0)],
                    );
                    sc.req(surf, wl_surface::REQ_COMMIT, vec![]);
                    if b != 0 {
                        *expect.entry(b).or_default() += 1;
                    }
                    last_applied.insert(surf, (b != 0).then_some(b));
                    if surf == parent {
                        if let Some(cb) = child_cached.take() {
                            *expect.entry(cb).or_default() += 1;
                            last_applied.insert(child, Some(cb));
                        }
                    }
                }
                4 => {
                    // commit without attach
                    let surf = [s0, s1, parent][m.rng.below(3)];
                    sc.req(surf, wl_surface::REQ_COMMIT, vec![]);
                    if surf == parent {
                        if let Some(cb) = child_cached.take() {
                            *expect.entry(cb).or_default() += 1;
                            last_applied.insert(child, Some(cb));
                        }
                    }
                }
                5 | 6 => {
                    if ids.is_empty() {
                        continue;
                    }
                    let b = ids[m.rng.below(ids.len())];
                    sc.req(
                        child,
                        wl_surface::REQ_ATTACH,
                        vec![Value::Object(b), Value::Int(0), Value::Int(0)],
                    );
                    sc.req(child, wl_surface::REQ_COMMIT, vec![]);
                    if let Some(old) = child_cached {
                        if old != b {
                            *expect.entry(old).or_default() += 1;
                        }
                    }
                    child_cached = Some(b);
                }
                7 => {
                    // destroy a buffer not held by the child's cached state
                    let cand: Vec<u32> = ids
                        .iter()
                        .copied()
                        .filter(|&b| Some(b) != child_cached)
                        .collect();
                    if cand.is_empty() {
                        continue;
                    }
                    let b = cand[m.rng.below(cand.len())];
                    sc.req(b, wl_buffer::REQ_DESTROY, vec![]);
                    live.remove(&b);
                    destroyed_now.push(b);
                }
                8 => {
                    let slot = m.rng.below(SLOTS);
                    let b = new_buf(&mut sc, slot);
                    live.insert(b, slot);
                    ever.insert(b, slot);
                }
                _ => {
                    if pool_len + BUFSZ <= fill.len() {
                        pool_len += BUFSZ;
                        sc.req(
                            pool,
                            wl_shm_pool::REQ_RESIZE,
                            vec![Value::Int(pool_len as i32)],
                        );
                    }
                }
            }
        }
        // the slot of each new buffer: read back from the script is awkward; recompute from args
        sc.send(&s);
        let evs = if take_mid_pass {
            w.srv.core.readable(&mut w.comp, c);
            let e = w.comp.take_events();
            w.srv.settle(&mut w.comp);
            e
        } else {
            w.srv.run_once(&mut w.comp, 0).unwrap();
            w.comp.take_events()
        };
        assert!(
            w.comp.shm_pending.is_empty(),
            "seed {seed} pass {pass}: shm_pending left"
        );
        assert!(
            w.comp.shm_release_owed.is_empty(),
            "seed {seed} pass {pass}: releases owed left"
        );
        // host side: every Superseded has a later frame for the surface; no AttachPending
        let commits: Vec<(u32, &BufferUpdate)> = evs
            .iter()
            .filter_map(|e| match e {
                UiEvent::Commit {
                    surface, buffer, ..
                } => Some((surface.1, buffer)),
                _ => None,
            })
            .collect();
        for (i, (surf, b)) in commits.iter().enumerate() {
            assert!(
                !matches!(b, BufferUpdate::AttachPending),
                "seed {seed} pass {pass}: AttachPending reached the host"
            );
            if matches!(b, BufferUpdate::Superseded) {
                assert!(
                    commits[i + 1..]
                        .iter()
                        .any(|(s2, b2)| s2 == surf && matches!(b2, BufferUpdate::Attach(_))),
                    "seed {seed} pass {pass}: Superseded on {surf} with no later frame"
                );
            }
        }
        // the last frame of each surface is its last applied buffer's pixels
        for (&surf, &lastb) in &last_applied {
            let last_frame = commits.iter().rev().find_map(|(s2, b2)| match b2 {
                BufferUpdate::Attach(f) if *s2 == surf => Some(f),
                _ => None,
            });
            if let Some(b) = lastb {
                // which slot? created buffers: offset known only from creation; use `ever`
                if let Some(&slot) = ever.get(&b) {
                    let f = last_frame
                        .unwrap_or_else(|| panic!("seed {seed} pass {pass}: no frame for {surf}"));
                    assert!(
                        f.data.iter().all(|&x| x == slot as u8 + 1),
                        "seed {seed} pass {pass}: surface {surf} shows the wrong buffer"
                    );
                }
            }
        }
        let mut got = Vec::new();
        drain_client_into(&s, &mut got);
        let (rel, errors) = releases(&got, &ever);
        assert!(
            errors.is_empty(),
            "seed {seed} pass {pass}: protocol error {errors:?}"
        );
        assert!(w.srv.core.has_client(c));
        for (&b, &n) in &expect {
            if destroyed_now.contains(&b) {
                assert!(rel.get(&b).copied().unwrap_or(0) <= n);
                continue;
            }
            assert_eq!(
                rel.get(&b).copied().unwrap_or(0),
                n,
                "seed {seed} pass {pass}: buffer {b} releases"
            );
        }
        for (&b, &n) in &rel {
            assert!(
                expect.get(&b).copied().unwrap_or(0) >= n,
                "seed {seed} pass {pass}: {n} unexpected releases of {b}"
            );
        }
    }
}

#[test]
fn every_committed_buffer_is_released_once_and_the_last_frame_has_the_last_pixels() {
    for seed in 1..=200u64 {
        run_seed(seed, 30, false);
    }
}

#[test]
fn the_same_holds_when_events_are_taken_before_a_pass_ends() {
    for seed in 1..=200u64 {
        run_seed(seed, 30, true);
    }
}
