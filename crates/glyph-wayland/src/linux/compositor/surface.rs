//! wl_surface double-buffered state, shm pools and buffers (and dmabuf commits), subsurfaces.
use super::*;
use crate::linux::damage::{self, DamageAcc};
use crate::linux::shm::{copy_rows, ShmError};

#[derive(Default, Clone)]
pub(crate) struct Pending {
    /// `Some(None)` detaches, `Some(Some(id))` attaches the wl_buffer.
    attach: Option<Option<u32>>,
    frames: Vec<u32>,
    presentation_feedbacks: Vec<u32>,
    /// `Some(None)` resets to infinite; `Some(Some(ops))` is the region as it stood when
    /// `set_input_region` was sent (the region object may be destroyed before the commit).
    input: Option<Option<Vec<(Rect, bool)>>>,
    scale: Option<i32>,
    transform: Option<i32>,
    viewport: Option<VpState>,
    damage: DamageAcc,
    sync: super::syncobj::SurfaceSync,
}
/// wp_viewport state: crop of the buffer (buffer pixels) and the size to show it at (logical px).
#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub struct VpState {
    pub src: Option<(f64, f64, f64, f64)>,
    pub dst: Option<(i32, i32)>,
}
impl Pending {
    /// Merge `n` into `self` for a synchronized subsurface; returns any superseded
    /// `(old_buffer_to_release, old_release_point_to_signal)` overwritten before ever being applied.
    fn merge(&mut self, n: Pending) -> (Option<u32>, Option<super::syncobj::Point>) {
        let mut released_buf = None;
        let mut released_pt = None;
        if let Some(new_att) = n.attach {
            if let Some(Some(old_buf)) = self.attach {
                let same_buf = new_att == Some(old_buf);
                if same_buf {
                    // Re-attaching the exact same cached buffer before parent commit: keep the
                    // buffer live (do NOT send `wl_buffer.release`), and only signal the prior
                    // explicit release point early if the new commit replaces it with a different one.
                    if let Some(new_rel) = &n.sync.release {
                        if let Some(old_rel) = self.sync.release.take() {
                            if old_rel.0.handle != new_rel.0.handle || old_rel.1 != new_rel.1 {
                                released_pt = Some(old_rel);
                            }
                        }
                    }
                    if n.sync.acquire.is_some() || n.sync.release.is_some() {
                        if n.sync.acquire.is_some() {
                            self.sync.acquire = n.sync.acquire;
                        }
                        if n.sync.release.is_some() {
                            self.sync.release = n.sync.release;
                        }
                    }
                } else {
                    released_buf = Some(old_buf);
                    released_pt = self.sync.release.take();
                    self.sync = n.sync;
                }
            } else {
                self.sync = n.sync;
            }
            self.attach = Some(new_att);
        } else {
            if n.sync.acquire.is_some() {
                self.sync.acquire = n.sync.acquire;
            }
            if n.sync.release.is_some() {
                self.sync.release = n.sync.release;
            }
        }
        self.frames.extend(n.frames);
        self.presentation_feedbacks.extend(n.presentation_feedbacks);
        if n.input.is_some() {
            self.input = n.input;
        }
        if n.scale.is_some() {
            self.scale = n.scale;
        }
        if n.transform.is_some() {
            self.transform = n.transform;
        }
        if n.viewport.is_some() {
            self.viewport = n.viewport;
        }
        self.damage.merge(n.damage);
        (released_buf, released_pt)
    }
}

#[derive(Default)]
pub(crate) struct Sub {
    pub parent: u32,
    pub sync: bool,
    pub pos: (i32, i32),
    pub pending_pos: (i32, i32),
}

pub(crate) struct Surface {
    pending: Pending,
    cached: Option<Pending>,
    pub scale: i32,
    pub transform: i32,
    pub has_buffer: bool,
    pub frames: Vec<(u64, u32)>,
    pub presentation_feedbacks: Vec<(u64, u32)>,
    pub serial: u64,
    pub sub: Option<Sub>,
    /// Stacking of children; `0` is the surface itself.
    pub stack: Vec<u32>,
    pub pending_stack: Vec<u32>,
    pub xdg: Option<u32>,
    pub buffer_size: (i32, i32),
    pub vp: VpState,
    /// Committed input region ops (`None` = infinite, the whole surface).
    pub input: Option<Vec<(Rect, bool)>>,
    pub viewport_obj: Option<u32>,
    /// The surface's `wp_linux_drm_syncobj_surface_v1`, when it uses explicit sync.
    pub sync_obj: Option<u32>,
    pub pending_sync: super::syncobj::SurfaceSync,
}
impl Surface {
    pub fn new() -> Self {
        Self {
            pending: Pending::default(),
            cached: None,
            scale: 1,
            transform: 0,
            has_buffer: false,
            frames: Vec::new(),
            presentation_feedbacks: Vec::new(),
            serial: 0,
            sub: None,
            stack: vec![0],
            pending_stack: vec![0],
            xdg: None,
            buffer_size: (0, 0),
            vp: VpState::default(),
            input: None,
            viewport_obj: None,
            sync_obj: None,
            pending_sync: super::syncobj::SurfaceSync::default(),
        }
    }
}

impl Compositor {
    pub(crate) fn create_pool(
        &mut self,
        c: ClientId,
        shm_id: u32,
        id: u32,
        fd: std::os::fd::OwnedFd,
        size: i32,
    ) -> Result<(), Fatal> {
        if size <= 0 {
            return Err(Fatal::new(
                shm_id,
                wl_shm::ERROR_INVALID_STRIDE,
                "invalid pool size",
            ));
        }
        if self.client_fd_count(c) >= super::dmabuf::MAX_CLIENT_FDS {
            return Err(Fatal::new(
                1,
                wl_display::ERROR_NO_MEMORY,
                "client file descriptor limit exceeded",
            ));
        }
        match Pool::new(fd, size as usize) {
            Ok(p) => {
                self.objs
                    .insert((c, id), Obj::Pool(Arc::new(Mutex::new(p))));
                Ok(())
            }
            Err(_) => Err(Fatal::new(
                shm_id,
                wl_shm::ERROR_INVALID_FD,
                "cannot map pool",
            )),
        }
    }

    pub(crate) fn pool_request(
        &mut self,
        core: &mut Core,
        c: ClientId,
        o: ObjRef,
        op: u16,
        a: &[Value],
    ) -> Result<(), Fatal> {
        let Some(Obj::Pool(pool)) = self.objs.get(&(c, o.id)) else {
            return Ok(());
        };
        let pool = pool.clone();
        match op {
            wl_shm_pool::REQ_CREATE_BUFFER => {
                let len = pool
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len();
                let spec = BufferSpec::new(
                    len,
                    a[1].as_int(),
                    a[2].as_int(),
                    a[3].as_int(),
                    a[4].as_int(),
                    a[5].as_uint(),
                );
                match spec {
                    Ok(spec) => {
                        self.objs
                            .insert((c, a[0].as_uint()), Obj::Buffer { spec, pool });
                    }
                    Err(_) => {
                        let code = if shm::format_supported(a[5].as_uint()) {
                            wl_shm::ERROR_INVALID_STRIDE
                        } else {
                            wl_shm::ERROR_INVALID_FORMAT
                        };
                        return Err(Fatal::new(o.id, code, "invalid buffer parameters"));
                    }
                }
            }
            wl_shm_pool::REQ_RESIZE => {
                let _ = core;
                if pool
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .resize(a[0].as_int().max(0) as usize)
                    .is_err()
                {
                    return Err(Fatal::new(
                        o.id,
                        wl_shm::ERROR_INVALID_FD,
                        "cannot grow pool",
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn surface_request(
        &mut self,
        core: &mut Core,
        c: ClientId,
        o: ObjRef,
        op: u16,
        a: &[Value],
    ) -> Result<(), Fatal> {
        let k = (c, o.id);
        match op {
            wl_surface::REQ_ATTACH => {
                let (x, y) = (a[1].as_int(), a[2].as_int());
                if o.version >= 5 && (x != 0 || y != 0) {
                    return Err(Fatal::new(
                        o.id,
                        wl_surface::ERROR_INVALID_OFFSET,
                        "attach offsets are replaced by wl_surface.offset",
                    ));
                }
                let b = a[0].as_uint();
                if let Some(s) = self.surface(k) {
                    s.pending.attach = Some((b != 0).then_some(b));
                }
            }
            wl_surface::REQ_DAMAGE | wl_surface::REQ_DAMAGE_BUFFER => {
                let r = Rect::new(a[0].as_int(), a[1].as_int(), a[2].as_int(), a[3].as_int());
                if let Some(s) = self.surface(k) {
                    if op == wl_surface::REQ_DAMAGE {
                        s.pending.damage.push_surface(r);
                    } else {
                        s.pending.damage.push_buffer(r);
                    }
                }
            }
            wl_surface::REQ_FRAME => {
                let cb = a[0].as_uint();
                if let Some(s) = self.surface(k) {
                    s.pending.frames.push(cb);
                }
            }
            wl_surface::REQ_SET_INPUT_REGION => {
                let r = a[0].as_uint();
                // The region is copied now: later changes to (or destruction of) the region
                // object do not affect the surface.
                let ops = match self.objs.get(&(k.0, r)) {
                    Some(Obj::Region(v)) if r != 0 => Some(v.clone()),
                    _ => None,
                };
                if let Some(s) = self.surface(k) {
                    s.pending.input = Some(ops);
                }
            }
            wl_surface::REQ_SET_BUFFER_SCALE => {
                let v = a[0].as_int();
                if v < 1 {
                    return Err(Fatal::new(
                        o.id,
                        wl_surface::ERROR_INVALID_SCALE,
                        "scale must be positive",
                    ));
                }
                if let Some(s) = self.surface(k) {
                    s.pending.scale = Some(v);
                }
            }
            wl_surface::REQ_SET_BUFFER_TRANSFORM => {
                let v = a[0].as_int();
                if !(0..=7).contains(&v) {
                    return Err(Fatal::new(
                        o.id,
                        wl_surface::ERROR_INVALID_TRANSFORM,
                        "bad transform",
                    ));
                }
                if let Some(s) = self.surface(k) {
                    s.pending.transform = Some(v);
                }
            }
            wl_surface::REQ_COMMIT => self.commit(core, k)?,
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn commit(&mut self, core: &mut Core, k: SurfKey) -> Result<(), Fatal> {
        self.xdg_before_commit(core, k)?;
        let sync = self.effectively_sync(k);
        let Some(s) = self.surface(k) else {
            return Ok(());
        };
        let mut p = std::mem::take(&mut s.pending);
        p.sync = std::mem::take(&mut s.pending_sync);
        if sync {
            let (released_buf, released_pt) = match &mut s.cached {
                Some(cached) => cached.merge(p),
                None => {
                    s.cached = Some(p);
                    (None, None)
                }
            };
            if let Some(old_buf) = released_buf {
                self.release_superseded_cached_buffer(core, k.0, old_buf, released_pt);
            } else if let Some(pt) = released_pt {
                if let Some(d) = &self.drm {
                    d.signal_point(&pt, None);
                }
            }
            return Ok(());
        }
        self.apply(core, k, p)
    }

    /// Release a cached synchronized-subsurface buffer/release-point that was overwritten or
    /// discarded before ever being applied to the compositor.
    fn release_superseded_cached_buffer(
        &mut self,
        core: &mut Core,
        c: ClientId,
        buffer_id: u32,
        release_point: Option<super::syncobj::Point>,
    ) {
        if let Some(pt) = release_point {
            if let Some(d) = &self.drm {
                d.signal_point(&pt, None);
            }
            return;
        }
        match self.objs.get(&(c, buffer_id)) {
            Some(Obj::Buffer { .. }) => {
                let _ = core.send(c, buffer_id, wl_buffer::EVT_RELEASE, vec![]);
            }
            Some(Obj::DmaBuffer { instance_id, .. })
                if self
                    .live_buffer_commits
                    .get(instance_id)
                    .copied()
                    .unwrap_or(0)
                    == 0 =>
            {
                let _ = core.send(c, buffer_id, wl_buffer::EVT_RELEASE, vec![]);
            }
            _ => {}
        }
    }

    fn discard_cached_pending(&mut self, core: &mut Core, c: ClientId, cached: Pending) {
        if let Some(Some(old_buf)) = cached.attach {
            self.release_superseded_cached_buffer(core, c, old_buf, cached.sync.release);
        }
        for fb in cached.presentation_feedbacks {
            let _ = core.send(c, fb, wp_presentation_feedback::EVT_DISCARDED, vec![]);
            core.destroy_object(self, c, fb);
        }
    }

    fn root_surface(&self, k: SurfKey) -> SurfKey {
        let mut cur = k;
        for _ in 0..64 {
            let Some(Obj::Surface(s)) = self.objs.get(&cur) else {
                return cur;
            };
            let Some(sub) = &s.sub else {
                return cur;
            };
            cur = (cur.0, sub.parent);
        }
        cur
    }

    fn effectively_sync(&mut self, k: SurfKey) -> bool {
        let mut cur = k;
        for _ in 0..64 {
            let Some(s) = self.surface(cur) else {
                return false;
            };
            let Some(sub) = &s.sub else { return false };
            if sub.sync {
                return true;
            }
            cur = (k.0, sub.parent);
        }
        false
    }

    /// Makes `p` the surface's current state.
    fn apply(&mut self, core: &mut Core, k: SurfKey, p: Pending) -> Result<(), Fatal> {
        let mut update = BufferUpdate::Keep;
        let mut released = None;
        let mut superseded_damage: Option<(Vec<Rect>, (i32, i32))> = None;
        let mut buffer_err = None;
        // Per wp_linux_drm_syncobj_surface_v1: if a syncobj surface attaches any non-null buffer,
        // both acquire and release points must be set (even if the buffer is an unsupported wl_shm
        // buffer); if no buffer is attached, setting either point is `ERROR_NO_BUFFER`.
        if let Some(sync_id) = self.surface(k).and_then(|s| s.sync_obj) {
            use wp_linux_drm_syncobj_surface_v1 as e;
            match p.attach {
                Some(Some(b)) => {
                    if p.sync.acquire.is_none() {
                        return Err(Fatal::new(
                            sync_id,
                            e::ERROR_NO_ACQUIRE_POINT,
                            "no acquire point",
                        ));
                    }
                    if p.sync.release.is_none() {
                        return Err(Fatal::new(
                            sync_id,
                            e::ERROR_NO_RELEASE_POINT,
                            "no release point",
                        ));
                    }
                    if !matches!(self.objs.get(&(k.0, b)), Some(Obj::DmaBuffer { .. })) {
                        return Err(Fatal::new(
                            sync_id,
                            e::ERROR_UNSUPPORTED_BUFFER,
                            "sync points need a dmabuf buffer",
                        ));
                    }
                }
                _ => {
                    if p.sync.acquire.is_some() || p.sync.release.is_some() {
                        return Err(Fatal::new(
                            sync_id,
                            e::ERROR_NO_BUFFER,
                            "sync points need a buffer",
                        ));
                    }
                }
            }
        }
        if let Some(att) = p.attach {
            match att {
                None => update = BufferUpdate::Detach,
                Some(b) if matches!(self.objs.get(&(k.0, b)), Some(Obj::DmaBuffer { .. })) => {
                    let Some(Obj::DmaBuffer { instance_id, data }) = self.objs.get(&(k.0, b))
                    else {
                        unreachable!("matched just above")
                    };
                    let (instance_id, data) = (*instance_id, Arc::clone(data));
                    let size = (data.width as i32, data.height as i32);
                    // The host releases the buffer (`buffer_done`) once its reads are done.
                    update = BufferUpdate::Dmabuf(self.dmabuf_commit(
                        k,
                        b,
                        instance_id,
                        data,
                        p.sync,
                    )?);
                    if let Some(s) = self.surface(k) {
                        s.buffer_size = size;
                    }
                }
                Some(b) if matches!(self.objs.get(&(k.0, b)), Some(Obj::SinglePixel { .. })) => {
                    let Some(Obj::SinglePixel { rgba }) = self.objs.get(&(k.0, b)) else {
                        unreachable!("matched just above")
                    };
                    let rgba = *rgba;
                    update = BufferUpdate::Attach(Frame {
                        width: 1,
                        height: 1,
                        format: shm::ARGB8888,
                        data: rgba.to_vec(),
                        damage: vec![Rect::new(0, 0, 1, 1)],
                    });
                    self.shm_release_owed.push((k.0, b));
                    if let Some(s) = self.surface(k) {
                        s.buffer_size = (1, 1);
                    }
                }
                Some(b) => match self.objs.get(&(k.0, b)).and_then(|o| match o {
                    Obj::Buffer { spec, pool } => Some((*spec, pool.clone())),
                    _ => None,
                }) {
                    Some((spec, pool)) => {
                        let (w, h) = (spec.width as i32, spec.height as i32);
                        // Read at the end of this pass, and released then. A buffer the surface
                        // had committed earlier in the pass and nobody read is released now.
                        let pending = ShmPending {
                            buffer: b,
                            spec,
                            pool,
                            damage: Vec::new(),
                        };
                        // A buffer committed earlier in this pass and never read: its damage
                        // joins this commit's (below, once this commit's scale and viewport apply).
                        superseded_damage = self.shm_pending.insert(k, pending).map(|old| {
                            released = Some(old.buffer);
                            let size = (old.spec.width as i32, old.spec.height as i32);
                            (old.damage, size)
                        });
                        update = BufferUpdate::AttachPending;
                        if let Some(s) = self.surface(k) {
                            s.buffer_size = (w, h);
                        }
                    }
                    None => {
                        buffer_err = Some(Fatal::new(
                            k.1,
                            wl_surface::ERROR_INVALID_SIZE,
                            "attached object is not a buffer",
                        ))
                    }
                },
            }
        }
        if let Some(b) = released {
            let _ = core.send(k.0, b, wl_buffer::EVT_RELEASE, vec![]);
        }
        if let Some(f) = buffer_err {
            return Err(f);
        }
        let Some(s) = self.surface(k) else {
            return Ok(());
        };
        if let Some(input) = p.input {
            s.input = input;
        }
        // The committed (retained) region, whether or not this commit changed it.
        let input_region = s.input.clone();
        if let Some(sc) = p.scale {
            s.scale = sc;
        }
        if let Some(t) = p.transform {
            s.transform = t;
        }
        if let Some(v) = p.viewport {
            s.vp = v;
        }
        match &update {
            BufferUpdate::Attach(_) | BufferUpdate::AttachPending | BufferUpdate::Dmabuf(_) => {
                s.has_buffer = true
            }
            BufferUpdate::Detach => s.has_buffer = false,
            BufferUpdate::Keep | BufferUpdate::Superseded => {}
        }
        if matches!(update, BufferUpdate::AttachPending) {
            let size = s.buffer_size;
            let mut d = p
                .damage
                .to_buffer(size, s.scale, s.transform, s.vp.src, s.vp.dst);
            if let Some((old, old_size)) = superseded_damage.take() {
                d = damage::union(&old, old_size, d, size);
            }
            if let Some(pending) = self.shm_pending.get_mut(&k) {
                pending.damage = d;
            }
        } else if let BufferUpdate::Dmabuf(ref mut commit) = update {
            let size = s.buffer_size;
            commit.damage = p
                .damage
                .to_buffer(size, s.scale, s.transform, s.vp.src, s.vp.dst);
        }
        let Some(s) = self.surface(k) else {
            return Ok(());
        };
        s.serial += 1;
        let serial = s.serial;
        let has_frame_callbacks = !p.frames.is_empty();
        s.frames.extend(p.frames.into_iter().map(|cb| (serial, cb)));
        s.presentation_feedbacks
            .extend(p.presentation_feedbacks.into_iter().map(|fb| (serial, fb)));
        let (scale, transform) = (s.scale, s.transform);
        // Per `wp_viewport.set_source`, `s.vp.src` is in surface-local coordinates (after
        // `buffer_scale`), while `UiEvent::Commit::src` delivers buffer-pixel coordinates.
        let sf = f64::from(scale.max(1));
        let (src, size) = (
            s.vp.src
                .map(|(x, y, w, h)| (x * sf, y * sf, w * sf, h * sf)),
            match (s.vp.dst, s.vp.src) {
                _ if !s.has_buffer => (0, 0),
                (Some(d), _) => d,
                (None, Some(r)) => (r.2.round() as i32, r.3.round() as i32),
                _ => (
                    s.buffer_size.0 / scale.max(1),
                    s.buffer_size.1 / scale.max(1),
                ),
            },
        );
        let is_parent = s.stack.len() > 1 || s.pending_stack.len() > 1;
        let root_surface = self.root_surface(k);
        // Apply pending xdg window geometry before emitting Commit so consumers receive
        // the updated CSD crop before the buffer of the same commit.
        self.xdg_apply_geometry_before_commit(k);
        self.events.push(UiEvent::Commit {
            surface: k,
            root_surface,
            serial,
            buffer: update,
            has_frame_callbacks,
            scale,
            transform,
            input_region,
            size,
            src,
        });
        self.xdg_after_apply(core, k);
        if is_parent {
            self.apply_children(core, k)?;
        }
        Ok(())
    }

    /// Reads the pixels of each surface's last `wl_shm` commit of this pass, once, and releases
    /// its buffer; the earlier commits of the pass keep everything but a buffer. A buffer that
    /// cannot be read is its client's protocol error, as it was when each commit read at once.
    pub(crate) fn settle_shm_frames(&mut self, core: &mut Core) {
        self.read_shm_frames();
        for (c, buffer) in std::mem::take(&mut self.shm_release_owed) {
            let _ = core.send(c, buffer, wl_buffer::EVT_RELEASE, vec![]);
        }
        for (c, f) in std::mem::take(&mut self.shm_errors_owed) {
            if core.has_client(c) && !core.is_dying(c) {
                core.post_error(c, f);
            }
        }
    }

    /// The reading half of [`Compositor::settle_shm_frames`], which needs no connection: what
    /// it owes the clients (a release, an error) is said by the next `settle_shm_frames`. So
    /// events can be taken before a pass's end and still carry their pixels.
    pub(crate) fn read_shm_frames(&mut self) {
        if self.shm_pending.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.shm_pending);
        for ev in self.events.iter_mut().rev() {
            let UiEvent::Commit {
                surface, buffer, ..
            } = ev
            else {
                continue;
            };
            if !matches!(buffer, BufferUpdate::AttachPending) {
                continue;
            }
            // The newest commit of a surface takes its entry; the ones before it find none.
            let Some(p) = pending.remove(surface) else {
                *buffer = BufferUpdate::Superseded;
                continue;
            };
            let mut data = Vec::new();
            let read = {
                let pool = p
                    .pool
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // The whole buffer, tightly packed: the host keeps no copy to patch damage into.
                copy_rows(&pool, &p.spec, 0, p.spec.height, &mut data)
            };
            self.shm_release_owed.push((surface.0, p.buffer));
            match read {
                Ok(()) => {
                    *buffer = BufferUpdate::Attach(Frame {
                        width: p.spec.width as u32,
                        height: p.spec.height as u32,
                        format: p.spec.format,
                        data,
                        damage: p.damage,
                    });
                }
                Err(e) => {
                    *buffer = BufferUpdate::Superseded;
                    let (code, why) = match e {
                        ShmError::Truncated => {
                            (wl_shm::ERROR_INVALID_FD, "pool memory was truncated")
                        }
                        _ => (wl_shm::ERROR_INVALID_STRIDE, "buffer out of pool"),
                    };
                    self.shm_errors_owed
                        .push((surface.0, Fatal::new(p.buffer, code, why)));
                }
            }
        }
        // A commit whose event is gone (its surface or client went) leaves only a buffer to
        // release.
        self.shm_release_owed
            .extend(pending.into_iter().map(|(k, p)| (k.0, p.buffer)));
    }

    fn apply_children(&mut self, core: &mut Core, k: SurfKey) -> Result<(), Fatal> {
        let Some(s) = self.surface(k) else {
            return Ok(());
        };
        s.stack = s.pending_stack.clone();
        let kids: Vec<u32> = s.stack.iter().copied().filter(|&i| i != 0).collect();
        let mut cached = Vec::new();
        for kid in &kids {
            let ck = (k.0, *kid);
            if let Some(cs) = self.surface(ck) {
                if let Some(sub) = &mut cs.sub {
                    sub.pos = sub.pending_pos;
                }
                if let Some(p) = cs.cached.take() {
                    cached.push((ck, p));
                }
            }
        }
        // The tree goes first, so the host knows a child before its first buffer arrives.
        self.emit_tree(k);
        for (ck, p) in cached {
            self.apply(core, ck, p)?;
        }
        Ok(())
    }

    pub(crate) fn emit_tree(&mut self, k: SurfKey) {
        let Some(s) = self.surface(k) else { return };
        let ids = s.stack.clone();
        let stack = ids
            .iter()
            .map(|&i| {
                if i == 0 {
                    None
                } else {
                    let pos = self
                        .surface((k.0, i))
                        .and_then(|s| s.sub.as_ref().map(|x| x.pos))
                        .unwrap_or((0, 0));
                    Some(((k.0, i), pos))
                }
            })
            .collect();
        self.events
            .push(UiEvent::SubsurfaceTree { parent: k, stack });
    }

    pub(crate) fn get_subsurface(
        &mut self,
        _core: &mut Core,
        c: ClientId,
        comp: u32,
        a: &[Value],
    ) -> Result<(), Fatal> {
        let (id, surf, parent) = (a[0].as_uint(), a[1].as_uint(), a[2].as_uint());
        if surf == parent {
            return Err(Fatal::new(
                comp,
                wl_subcompositor::ERROR_BAD_SURFACE,
                "a surface cannot be its own parent",
            ));
        }
        // The parent chain must not contain the child.
        let mut cur = parent;
        for _ in 0..64 {
            if cur == surf {
                return Err(Fatal::new(
                    comp,
                    wl_subcompositor::ERROR_BAD_PARENT,
                    "parent cycle",
                ));
            }
            match self
                .surface((c, cur))
                .and_then(|s| s.sub.as_ref().map(|x| x.parent))
            {
                Some(p) => cur = p,
                None => break,
            }
        }
        match self.surface((c, surf)) {
            Some(s) if s.sub.is_none() && s.xdg.is_none() => {
                s.sub = Some(Sub {
                    parent,
                    sync: true,
                    ..Default::default()
                })
            }
            _ => {
                return Err(Fatal::new(
                    comp,
                    wl_subcompositor::ERROR_BAD_SURFACE,
                    "surface already has a role",
                ))
            }
        }
        let Some(p) = self.surface((c, parent)) else {
            return Err(Fatal::new(
                comp,
                wl_subcompositor::ERROR_BAD_PARENT,
                "no such parent",
            ));
        };
        p.pending_stack.push(surf);
        self.objs.insert((c, id), Obj::Subsurface { surface: surf });
        Ok(())
    }

    pub(crate) fn subsurface_request(
        &mut self,
        _core: &mut Core,
        c: ClientId,
        o: ObjRef,
        op: u16,
        a: &[Value],
    ) -> Result<(), Fatal> {
        let Some(Obj::Subsurface { surface }) = self.objs.get(&(c, o.id)) else {
            return Ok(());
        };
        let surf = *surface;
        let Some(parent) = self
            .surface((c, surf))
            .and_then(|s| s.sub.as_ref().map(|x| x.parent))
        else {
            return Ok(());
        };
        match op {
            wl_subsurface::REQ_SET_POSITION => {
                if let Some(sub) = self.surface((c, surf)).and_then(|s| s.sub.as_mut()) {
                    sub.pending_pos = (a[0].as_int(), a[1].as_int());
                }
            }
            wl_subsurface::REQ_SET_SYNC => {
                if let Some(sub) = self.surface((c, surf)).and_then(|s| s.sub.as_mut()) {
                    sub.sync = true;
                }
            }
            wl_subsurface::REQ_SET_DESYNC => {
                if let Some(sub) = self.surface((c, surf)).and_then(|s| s.sub.as_mut()) {
                    sub.sync = false;
                }
                // Leaving sync mode applies what was cached, unless an ancestor is still sync.
                if !self.effectively_sync((c, surf)) {
                    let cached = self.surface((c, surf)).and_then(|s| s.cached.take());
                    if let Some(p) = cached {
                        return self.apply(_core, (c, surf), p);
                    }
                }
            }
            wl_subsurface::REQ_PLACE_ABOVE | wl_subsurface::REQ_PLACE_BELOW => {
                let sib = a[0].as_uint();
                let above = op == wl_subsurface::REQ_PLACE_ABOVE;
                let Some(p) = self.surface((c, parent)) else {
                    return Ok(());
                };
                let target = if sib == parent { 0 } else { sib };
                // The subsurface's own surface is in its parent's stack too, and is no sibling
                // of itself: taken for one, it left the stack and went back in past its end.
                if sib == surf || !p.pending_stack.contains(&target) {
                    return Err(Fatal::new(
                        o.id,
                        wl_subsurface::ERROR_BAD_SURFACE,
                        "sibling is not a sibling or the parent",
                    ));
                }
                p.pending_stack.retain(|&i| i != surf);
                // The target is another entry than the one just taken out, so it is still there.
                let end = p.pending_stack.len();
                let ti = p
                    .pending_stack
                    .iter()
                    .position(|&i| i == target)
                    .unwrap_or(end);
                let at = if above { ti + 1 } else { ti };
                p.pending_stack.insert(at.min(end), surf);
            }
            _ => {}
        }
        Ok(())
    }

    /// Sends wl_callback.done for the surface's waiting frame callbacks (and any subsurface tree).
    pub fn frame_done(&mut self, core: &mut Core, k: SurfKey, time_ms: u32) {
        self.frame_done_tree(core, k, u64::MAX, time_ms, 0);
    }

    fn frame_done_tree(
        &mut self,
        core: &mut Core,
        k: SurfKey,
        serial: u64,
        time_ms: u32,
        depth: u8,
    ) {
        if depth > 16 {
            return;
        }
        let kids: Vec<u32> = self
            .surface(k)
            .map(|s| s.stack.iter().copied().filter(|&id| id != 0).collect())
            .unwrap_or_default();
        self.frame_done_through(core, k, serial, time_ms);
        for kid in kids {
            self.frame_done_tree(core, (k.0, kid), u64::MAX, time_ms, depth + 1);
        }
    }

    /// Only callbacks committed no later than the content the host actually presented.
    pub fn frame_done_through(&mut self, core: &mut Core, k: SurfKey, serial: u64, time_ms: u32) {
        let Some(s) = self.surface(k) else { return };
        let (cbs, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut s.frames)
            .into_iter()
            .partition(|(at, _)| *at <= serial);
        s.frames = pending;
        let (fbs, pending_fbs): (Vec<_>, Vec<_>) = std::mem::take(&mut s.presentation_feedbacks)
            .into_iter()
            .partition(|(at, _)| *at <= serial);
        s.presentation_feedbacks = pending_fbs;
        for (_, cb) in cbs {
            let _ = core.send(k.0, cb, wl_callback::EVT_DONE, vec![Value::Uint(time_ms)]);
            // The callback is released to the client right away (delete_id).
            core.destroy_object(self, k.0, cb);
        }
        if !fbs.is_empty() {
            let mut ts = crate::linux::sys::timespec::default();
            // SAFETY: `ts` is a valid stack `timespec` for `CLOCK_MONOTONIC`.
            let _ = unsafe {
                crate::linux::sys::clock_gettime(crate::linux::sys::CLOCK_MONOTONIC, &mut ts)
            };
            let sec = u64::try_from(ts.tv_sec).unwrap_or(0);
            let nsec = u32::try_from(ts.tv_nsec).unwrap_or(0);
            let refresh_mhz = u64::try_from(self.output.refresh_mhz)
                .unwrap_or(60_000)
                .max(1);
            let refresh_ns =
                u32::try_from(1_000_000_000_000u64 / refresh_mhz).unwrap_or(16_666_667);
            self.presentation_seq = self.presentation_seq.wrapping_add(1);
            let seq = self.presentation_seq;
            let first_output = self
                .outputs
                .range((k.0, 0)..=(k.0, u32::MAX))
                .next()
                .map(|&(_, oid)| oid);
            for (_, fb) in fbs {
                if let Some(oid) = first_output {
                    let _ = core.send(
                        k.0,
                        fb,
                        wp_presentation_feedback::EVT_SYNC_OUTPUT,
                        vec![Value::Object(oid)],
                    );
                }
                let _ = core.send(
                    k.0,
                    fb,
                    wp_presentation_feedback::EVT_PRESENTED,
                    vec![
                        Value::Uint((sec >> 32) as u32),
                        Value::Uint(sec as u32),
                        Value::Uint(nsec),
                        Value::Uint(refresh_ns),
                        Value::Uint((seq >> 32) as u32),
                        Value::Uint(seq as u32),
                        Value::Uint(0),
                    ],
                );
                core.destroy_object(self, k.0, fb);
            }
        }
    }

    pub(crate) fn send_output(&mut self, core: &mut Core, c: ClientId, id: u32, version: u32) {
        let o = self.output.clone();
        let _ = core.send(
            c,
            id,
            wl_output::EVT_GEOMETRY,
            vec![
                Value::Int(o.x),
                Value::Int(o.y),
                Value::Int(o.phys_mm.0),
                Value::Int(o.phys_mm.1),
                Value::Int(0),
                Value::Str(Some("WM".into())),
                Value::Str(Some(o.name.clone())),
                Value::Int(0),
            ],
        );
        let _ = core.send(
            c,
            id,
            wl_output::EVT_MODE,
            vec![
                Value::Uint(3),
                Value::Int(o.width * o.scale),
                Value::Int(o.height * o.scale),
                Value::Int(o.refresh_mhz),
            ],
        );
        let _ = core.send(c, id, wl_output::EVT_SCALE, vec![Value::Int(o.scale)]);
        let _ = core.send(c, id, wl_output::EVT_NAME, vec![Value::Str(Some(o.name))]);
        if version >= 2 {
            let _ = core.send(c, id, wl_output::EVT_DONE, vec![]);
        }
    }

    pub(crate) fn object_destroyed(&mut self, core: &mut Core, c: ClientId, o: ObjRef) {
        let k = (c, o.id);
        match o.iface.name {
            "wl_surface" => {
                let mut cached_to_discard = None;
                let mut fbs_to_discard = Vec::new();
                if let Some(Obj::Surface(s)) = self.objs.get_mut(&k) {
                    // Pending frame callbacks are dropped with the surface (their objects go with the client's map).
                    cached_to_discard = s.cached.take();
                    fbs_to_discard.append(&mut s.pending.presentation_feedbacks);
                    fbs_to_discard.extend(s.presentation_feedbacks.drain(..).map(|(_, fb)| fb));
                    let parent = s.sub.as_ref().map(|x| x.parent);
                    if let Some(p) = parent {
                        if let Some(ps) = self.surface((c, p)) {
                            ps.stack.retain(|&i| i != o.id);
                            ps.pending_stack.retain(|&i| i != o.id);
                            self.emit_tree((c, p));
                        }
                    }
                }
                if let Some(cached) = cached_to_discard {
                    self.discard_cached_pending(core, c, cached);
                }
                for fb in fbs_to_discard {
                    let _ = core.send(c, fb, wp_presentation_feedback::EVT_DISCARDED, vec![]);
                    core.destroy_object(self, c, fb);
                }
                if self.input.surface_gone(k) {
                    self.events.push(UiEvent::PointerConstraint {
                        surface: k,
                        locked: false,
                    });
                }
                self.objs.remove(&k);
                self.surfaces.remove(&k);
                self.events.push(UiEvent::SurfaceGone { surface: k });
                self.parent_popup_bounds.remove(&k);
            }
            "wl_subsurface" => {
                if let Some(Obj::Subsurface { surface }) = self.objs.remove(&k) {
                    let mut cached_to_discard = None;
                    let parent = self.surface((c, surface)).and_then(|s| {
                        let p = s.sub.take().map(|x| x.parent);
                        cached_to_discard = s.cached.take();
                        p
                    });
                    if let Some(cached) = cached_to_discard {
                        self.discard_cached_pending(core, c, cached);
                    }
                    if let Some(p) = parent {
                        if let Some(ps) = self.surface((c, p)) {
                            ps.stack.retain(|&i| i != surface);
                            ps.pending_stack.retain(|&i| i != surface);
                            self.emit_tree((c, p));
                        }
                    }
                }
            }
            "xdg_toplevel" | "xdg_popup" | "xdg_surface" => self.xdg_destroyed(core, c, o),
            "wl_pointer" => {
                self.input.pointer_gone(c, o.id);
                self.objs.remove(&k);
            }
            "wl_keyboard" => {
                self.input.keyboard_gone(c, o.id);
                self.objs.remove(&k);
            }
            "wl_data_source"
            | "wl_data_device"
            | "wl_data_offer"
            | "zwp_primary_selection_source_v1"
            | "zwp_primary_selection_device_v1"
            | "zwp_primary_selection_offer_v1" => self.data_object_gone(core, c, o.id),
            "wp_viewport"
            | "wp_fractional_scale_v1"
            | "wp_cursor_shape_device_v1"
            | "zxdg_toplevel_decoration_v1"
            | "zwp_relative_pointer_v1"
            | "zwp_locked_pointer_v1"
            | "zwp_confined_pointer_v1" => self.ext_gone(c, o),
            "wp_linux_drm_syncobj_timeline_v1" | "wp_linux_drm_syncobj_surface_v1" => {
                self.syncobj_gone(c, o)
            }
            "wl_buffer" => {
                if let Some(Obj::DmaBuffer { instance_id, .. }) = self.objs.remove(&k) {
                    self.dmabuf_buffer_gone(instance_id);
                }
            }
            "wl_output" => {
                // Released, or its client went: nothing more is sent to it.
                self.outputs.remove(&k);
                self.objs.remove(&k);
            }
            _ => {
                self.objs.remove(&k);
            }
        }
    }
}

/// A committed `wl_shm` buffer whose pixels are still to be read. Holding the pool keeps its
/// memory mapped if the client destroys the buffer or the pool first.
pub(crate) struct ShmPending {
    pub(crate) buffer: u32,
    pub(crate) spec: BufferSpec,
    pub(crate) pool: Arc<Mutex<Pool>>,
    /// Buffer px this commit (and any it superseded this pass) damaged.
    pub(crate) damage: Vec<Rect>,
}

impl Surface {
    pub(crate) fn pending_viewport(&mut self) -> &mut VpState {
        let cur = self.vp;
        self.pending.viewport.get_or_insert(cur)
    }
    pub(crate) fn pending_attaches(&self) -> bool {
        matches!(self.pending.attach, Some(Some(_)))
    }
    pub(crate) fn queue_presentation_feedback(&mut self, cb: u32) {
        self.pending.presentation_feedbacks.push(cb);
    }
}
