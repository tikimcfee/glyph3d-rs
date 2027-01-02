//! `zwp_linux_dmabuf_v1` (v4, with feedback): GPU buffers from clients, adapted from Makepad's
//! `libs/wayland_server` (MIT, see the crate's `NOTICE`).
//!
//! Buffers are validated here (single plane only, an offered format/modifier pair, bounded
//! dimensions) and handed to the host as file descriptors it imports on its GPU. A committed
//! buffer is held back in the event queue until its writer's fence signalled: the implicit fence
//! (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE`) or the explicit `wp_linux_drm_syncobj_v1` acquire point.
//! The wait is on the server's epoll (the fence fd, or a syncobj eventfd while the point has no
//! fence yet), bounded by [`ACQUIRE_BOUND`]. The host answers each committed buffer exactly once
//! with [`Compositor::buffer_done`], which signals the explicit release point or sends
//! `wl_buffer.release` once no commit of the buffer is outstanding.
use super::*;
use crate::linux::sys;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

/// Longest a commit waits for its writer's fence (or an explicit acquire point to be submitted)
/// before it is handed to the host anyway.
pub(crate) const ACQUIRE_BOUND: Duration = Duration::from_secs(2);

/// Largest accepted DMA-BUF width or height.
pub(crate) const MAX_DMABUF_DIM: i32 = 8192;

/// Maximum open file descriptors (SHM pools + DMA-BUF buffers + params planes) one client may
/// hold simultaneously, guarding the host process against `EMFILE` exhaustion.
pub(crate) const MAX_CLIENT_FDS: usize = 256;

/// Soft failure marker: `create` answers with `failed`, `create_immed` raises `invalid_wl_buffer`.
const SOFT: u32 = 0xffff;

pub(crate) struct DmabufState {
    pub cfg: crate::DmabufConfig,
    table: std::fs::File,
    table_size: u32,
}

/// A validated single-plane client buffer.
#[derive(Debug)]
pub struct DmabufBuffer {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

/// One commit's buffer, waiting in the compositor's queue until its writer finished.
pub struct DmabufCommit {
    /// The client's `wl_buffer` id.
    pub buffer: u32,
    /// Unique compositor-assigned token matching this commit's [`Compositor::buffer_done`] reply.
    pub commit_id: u64,
    pub data: Arc<DmabufBuffer>,
    /// The writer's fence; the event is held back until it signalled.
    pub(crate) acquire: Option<OwnedFd>,
    /// An explicit-sync acquire point with no fence yet, and the eventfd that fires once it has
    /// one (`None` on kernels without `DRM_IOCTL_SYNCOBJ_EVENTFD`).
    pub(crate) point: Option<(syncobj::Point, Option<OwnedFd>)>,
    /// When the commit arrived (bounds the wait by [`ACQUIRE_BOUND`]).
    pub(crate) since: Instant,
    /// Buffer-pixel damage rectangles from `wl_surface.damage` / `damage_buffer`.
    pub damage: Vec<Rect>,
}
impl std::fmt::Debug for DmabufCommit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DmabufCommit(#{} buf={} {}x{} {:#x}:{:#x})",
            self.commit_id,
            self.buffer,
            self.data.width,
            self.data.height,
            self.data.fourcc,
            self.data.modifier
        )
    }
}

/// Bookkeeping kept per outstanding DMA-BUF commit until the host replies with `buffer_done`.
pub(crate) struct PendingDmabufCommit {
    pub client: ClientId,
    pub buffer_id: u32,
    pub buffer_instance: u64,
    pub data: Arc<DmabufBuffer>,
    pub release_point: Option<syncobj::Point>,
}

/// What the server loop waits on while events are held behind a fence: an fd to arm in epoll
/// (`None`: nothing to wait on but the deadline) and the deadline.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Gate {
    pub fd: Option<RawFd>,
    pub deadline: Instant,
}

#[derive(Default)]
pub(crate) struct Params {
    planes: [Option<(OwnedFd, u32, u32)>; 4],
    modifier: Option<u64>,
    used: bool,
}

impl Params {
    pub(crate) fn plane_count(&self) -> usize {
        self.planes.iter().filter(|p| p.is_some()).count()
    }
}

fn fd_len(fd: &OwnedFd) -> Option<u64> {
    // SAFETY: `fd` is a live descriptor owned by the caller; lseek only moves its offset.
    let n = unsafe { sys::lseek(fd.as_raw_fd(), 0, sys::SEEK_END) };
    u64::try_from(n).ok()
}

/// The fence of the buffer's pending writes (a `sync_file`), or `None` when it has none (or the
/// fd is not a DMA-BUF).
pub(crate) fn export_fence(fd: &OwnedFd) -> Option<OwnedFd> {
    let mut a = sys::dma_buf_sync_file {
        flags: sys::DMA_BUF_SYNC_READ,
        fd: -1,
    };
    // SAFETY: `a` is a live `dma_buf_export_sync_file` the ioctl fills; `fd` is owned by the caller.
    let rc = unsafe {
        sys::ioctl(
            fd.as_raw_fd(),
            sys::DMA_BUF_IOCTL_EXPORT_SYNC_FILE,
            &mut a as *mut sys::dma_buf_sync_file,
        )
    };
    if rc != 0 || a.fd < 0 {
        return None;
    }
    // SAFETY: the kernel just installed `a.fd` for us; nothing else owns it.
    Some(unsafe { OwnedFd::from_raw_fd(a.fd) })
}

/// Whether a pollable fd (a `sync_file`, an eventfd) is readable now.
pub(crate) fn fd_ready(fd: &OwnedFd) -> bool {
    let mut p = sys::pollfd {
        fd: fd.as_raw_fd(),
        events: sys::POLLIN,
        revents: 0,
    };
    // SAFETY: `p` is one live pollfd; a zero timeout never blocks.
    unsafe { sys::poll(&mut p, 1, 0) > 0 }
}

/// Makes later writers of the buffer wait for `fence` (the host's reads).
fn import_read_fence(buffer: &OwnedFd, fence: &OwnedFd) {
    let a = sys::dma_buf_sync_file {
        flags: sys::DMA_BUF_SYNC_READ,
        fd: fence.as_raw_fd(),
    };
    // SAFETY: `a` is a live `dma_buf_import_sync_file` the ioctl only reads.
    unsafe {
        sys::ioctl(
            buffer.as_raw_fd(),
            sys::DMA_BUF_IOCTL_IMPORT_SYNC_FILE,
            &a as *const sys::dma_buf_sync_file,
        )
    };
}

fn bytes_u64(v: u64) -> Value {
    Value::Array(v.to_ne_bytes().to_vec())
}

impl Compositor {
    /// Starts offering `zwp_linux_dmabuf_v1` v4 (and `wp_linux_drm_syncobj_manager_v1` v1 when
    /// the render node opens). Call once, before clients connect.
    pub fn enable_dmabuf(
        &mut self,
        core: &mut Core,
        cfg: crate::DmabufConfig,
    ) -> std::io::Result<()> {
        if cfg.formats.is_empty() || cfg.main_device == 0 || self.dmabuf.is_some() {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(cfg.formats.len() * 16);
        for (f, m) in &cfg.formats {
            bytes.extend_from_slice(&f.to_ne_bytes());
            bytes.extend_from_slice(&0u32.to_ne_bytes());
            bytes.extend_from_slice(&m.to_ne_bytes());
        }
        let table_size = u32::try_from(bytes.len())
            .map_err(|_| std::io::Error::other("dmabuf format table too large"))?;
        // SAFETY: a NUL-terminated name literal and valid flags; the result is checked below.
        let fd = unsafe {
            sys::memfd_create(
                c"dmabuf-format-table".as_ptr(),
                sys::MFD_CLOEXEC | sys::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: memfd_create returned a fresh fd that nothing else owns.
        let mut table = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        table.write_all(&bytes)?;
        // Seal the shared format table immutable so no client can truncate or mutate it for others.
        let seals = sys::F_SEAL_SHRINK | sys::F_SEAL_GROW | sys::F_SEAL_WRITE | sys::F_SEAL_SEAL;
        // SAFETY: `table` is an owned memfd created with `MFD_ALLOW_SEALING` just above.
        if unsafe { sys::fcntl(table.as_raw_fd(), sys::F_ADD_SEALS, seals) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        core.add_global(&zwp_linux_dmabuf_v1::INTERFACE, 4);
        if let Some(path) = &cfg.render_node {
            // Without the render node, clients fall back to implicit sync.
            if let Ok(f) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
            {
                self.drm = Some(Arc::new(syncobj::Drm { fd: f.into() }));
                core.add_global(&wp_linux_drm_syncobj_manager_v1::INTERFACE, 1);
            }
        }
        self.dmabuf = Some(DmabufState {
            table_size,
            table,
            cfg,
        });
        Ok(())
    }

    /// Whether `zwp_linux_dmabuf_v1` is advertised.
    pub fn dmabuf_enabled(&self) -> bool {
        self.dmabuf.is_some()
    }

    /// Whether `wp_linux_drm_syncobj_manager_v1` is advertised.
    pub fn syncobj_enabled(&self) -> bool {
        self.drm.is_some()
    }

    fn send_feedback(&mut self, core: &mut Core, c: ClientId, id: u32) {
        let Some(d) = &self.dmabuf else { return };
        let Ok(fd) = d.table.try_clone() else { return };
        let count = u16::try_from(d.cfg.formats.len()).unwrap_or(u16::MAX);
        let indices: Vec<u8> = (0..count).flat_map(u16::to_ne_bytes).collect();
        let (dev, size) = (d.cfg.main_device, d.table_size);
        use zwp_linux_dmabuf_feedback_v1 as fb;
        let events = [
            (
                fb::EVT_FORMAT_TABLE,
                vec![Value::Fd(fd.into()), Value::Uint(size)],
            ),
            (fb::EVT_MAIN_DEVICE, vec![bytes_u64(dev)]),
            (fb::EVT_TRANCHE_TARGET_DEVICE, vec![bytes_u64(dev)]),
            (fb::EVT_TRANCHE_FLAGS, vec![Value::Uint(0)]),
            (fb::EVT_TRANCHE_FORMATS, vec![Value::Array(indices)]),
            (fb::EVT_TRANCHE_DONE, vec![]),
            (fb::EVT_DONE, vec![]),
        ];
        for (op, args) in events {
            let _ = core.send(c, id, op, args);
        }
    }

    /// Versions before 4 learn the formats by events at bind time.
    pub(crate) fn dmabuf_bind(&mut self, core: &mut Core, c: ClientId, id: u32, version: u32) {
        if version >= 4 {
            return;
        }
        let Some(d) = &self.dmabuf else { return };
        let mut seen: Vec<u32> = Vec::new();
        for &(f, m) in &d.cfg.formats {
            if version < 3 {
                if !seen.contains(&f) {
                    seen.push(f);
                    let _ = core.send(c, id, zwp_linux_dmabuf_v1::EVT_FORMAT, vec![Value::Uint(f)]);
                }
            } else {
                let _ = core.send(
                    c,
                    id,
                    zwp_linux_dmabuf_v1::EVT_MODIFIER,
                    vec![
                        Value::Uint(f),
                        Value::Uint((m >> 32) as u32),
                        Value::Uint(m as u32),
                    ],
                );
            }
        }
    }

    pub(crate) fn dmabuf_request(
        &mut self,
        core: &mut Core,
        c: ClientId,
        o: ObjRef,
        op: u16,
        a: &mut Vec<Value>,
    ) -> Result<(), Fatal> {
        use zwp_linux_buffer_params_v1 as e;
        match o.iface.name {
            "zwp_linux_dmabuf_v1" => match op {
                zwp_linux_dmabuf_v1::REQ_CREATE_PARAMS => {
                    self.objs
                        .insert((c, a[0].as_uint()), Obj::DmaParams(Box::default()));
                }
                zwp_linux_dmabuf_v1::REQ_GET_DEFAULT_FEEDBACK
                | zwp_linux_dmabuf_v1::REQ_GET_SURFACE_FEEDBACK => {
                    let id = a[0].as_uint();
                    self.objs.insert((c, id), Obj::Plain);
                    self.send_feedback(core, c, id);
                }
                _ => {}
            },
            "zwp_linux_buffer_params_v1" => match op {
                e::REQ_ADD => {
                    let (idx, off, stride) = (a[1].as_uint(), a[2].as_uint(), a[3].as_uint());
                    let modifier = (u64::from(a[4].as_uint()) << 32) | u64::from(a[5].as_uint());
                    let Value::Fd(fd) = a.swap_remove(0) else {
                        return Ok(());
                    };
                    if self.client_fd_count(c) >= MAX_CLIENT_FDS {
                        return Err(Fatal::new(
                            1,
                            wl_display::ERROR_NO_MEMORY,
                            "client file descriptor limit exceeded",
                        ));
                    }
                    let Some(Obj::DmaParams(p)) = self.objs.get_mut(&(c, o.id)) else {
                        return Ok(());
                    };
                    if p.used {
                        return Err(Fatal::new(
                            o.id,
                            e::ERROR_ALREADY_USED,
                            "params already used",
                        ));
                    }
                    let Some(slot) = p.planes.get_mut(idx as usize) else {
                        return Err(Fatal::new(
                            o.id,
                            e::ERROR_PLANE_IDX,
                            "plane index out of bounds",
                        ));
                    };
                    if slot.is_some() {
                        return Err(Fatal::new(o.id, e::ERROR_PLANE_SET, "plane already set"));
                    }
                    if p.modifier.is_some_and(|m| m != modifier) {
                        return Err(Fatal::new(
                            o.id,
                            e::ERROR_INVALID_FORMAT,
                            "planes disagree on the modifier",
                        ));
                    }
                    p.modifier = Some(modifier);
                    *slot = Some((fd, off, stride));
                }
                e::REQ_CREATE | e::REQ_CREATE_IMMED => {
                    let immed = op == e::REQ_CREATE_IMMED;
                    let base = usize::from(immed);
                    let (w, h, fmt, flags) = (
                        a[base].as_int(),
                        a[base + 1].as_int(),
                        a[base + 2].as_uint(),
                        a[base + 3].as_uint(),
                    );
                    match self.build_dmabuf(c, o.id, w, h, fmt, flags) {
                        Ok(buf) => {
                            let id = if immed {
                                a[0].as_uint()
                            } else {
                                match core.new_object(c, &wl_buffer::INTERFACE, 1) {
                                    Some(i) => i,
                                    None => {
                                        let _ = core.send(c, o.id, e::EVT_FAILED, vec![]);
                                        return Ok(());
                                    }
                                }
                            };
                            let instance_id = self.alloc_buffer_instance();
                            self.live_buffer_commits.insert(instance_id, 0);
                            self.objs.insert(
                                (c, id),
                                Obj::DmaBuffer {
                                    instance_id,
                                    data: Arc::new(buf),
                                },
                            );
                            if !immed {
                                let _ = core.send(c, o.id, e::EVT_CREATED, vec![Value::NewId(id)]);
                            }
                        }
                        Err(f) if f.code == SOFT => {
                            if immed {
                                return Err(Fatal::new(
                                    o.id,
                                    e::ERROR_INVALID_WL_BUFFER,
                                    f.message,
                                ));
                            }
                            let _ = core.send(c, o.id, e::EVT_FAILED, vec![]);
                        }
                        Err(f) => return Err(f),
                    }
                }
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }

    /// Takes the planes out of the params object and checks them. Structural errors are protocol
    /// errors; what the host cannot import (several planes, a format or size it does not offer)
    /// is a soft failure ([`SOFT`]).
    fn build_dmabuf(
        &mut self,
        c: ClientId,
        params: u32,
        w: i32,
        h: i32,
        fmt: u32,
        flags: u32,
    ) -> Result<DmabufBuffer, Fatal> {
        use zwp_linux_buffer_params_v1 as e;
        let offered = self.dmabuf.as_ref().map(|d| d.cfg.formats.clone());
        let Some(Obj::DmaParams(p)) = self.objs.get_mut(&(c, params)) else {
            return Err(Fatal::new(params, SOFT, "params gone"));
        };
        if p.used {
            return Err(Fatal::new(
                params,
                e::ERROR_ALREADY_USED,
                "params already used",
            ));
        }
        p.used = true;
        let modifier = p.modifier.unwrap_or(0);
        if p.planes[0].is_none() {
            return Err(Fatal::new(params, e::ERROR_INCOMPLETE, "no plane 0"));
        }
        let n = p.planes.iter().take_while(|x| x.is_some()).count();
        if p.planes[n..].iter().any(Option::is_some) {
            return Err(Fatal::new(
                params,
                e::ERROR_INCOMPLETE,
                "gap in the plane list",
            ));
        }
        if w <= 0 || h <= 0 {
            return Err(Fatal::new(params, e::ERROR_INVALID_DIMENSIONS, "bad size"));
        }
        if n != 1 {
            return Err(Fatal::new(
                params,
                SOFT,
                "only single-plane buffers are imported",
            ));
        }
        if w > MAX_DMABUF_DIM || h > MAX_DMABUF_DIM {
            return Err(Fatal::new(
                params,
                SOFT,
                "buffer larger than the host imports",
            ));
        }
        if flags != 0 {
            return Err(Fatal::new(
                params,
                SOFT,
                "y-invert and interlaced buffers are not imported",
            ));
        }
        let Some(offered) = offered else {
            return Err(Fatal::new(
                params,
                e::ERROR_INVALID_FORMAT,
                "dmabuf is not offered",
            ));
        };
        if !offered.contains(&(fmt, modifier)) {
            return Err(Fatal::new(
                params,
                e::ERROR_INVALID_FORMAT,
                "format/modifier not offered",
            ));
        }
        let Some((fd, offset, stride)) = p.planes[0].take() else {
            return Err(Fatal::new(params, e::ERROR_INCOMPLETE, "no plane 0"));
        };
        if stride == 0 {
            return Err(Fatal::new(
                params,
                e::ERROR_INVALID_DIMENSIONS,
                "zero stride",
            ));
        }
        // Bounds, as far as the kernel tells us (linear layouts only; tiled sizes are the driver's).
        if modifier == 0 {
            let (w, h) = (w.unsigned_abs(), h.unsigned_abs());
            if stride < w.saturating_mul(4) {
                return Err(Fatal::new(
                    params,
                    e::ERROR_OUT_OF_BOUNDS,
                    "stride below width",
                ));
            }
            let need = u64::from(offset) + u64::from(stride) * u64::from(h - 1) + u64::from(w) * 4;
            if fd_len(&fd).is_some_and(|len| need > len) {
                return Err(Fatal::new(
                    params,
                    e::ERROR_OUT_OF_BOUNDS,
                    "plane exceeds its dmabuf",
                ));
            }
        }
        Ok(DmabufBuffer {
            width: w.unsigned_abs(),
            height: h.unsigned_abs(),
            fourcc: fmt,
            modifier,
            fd,
            offset,
            stride,
        })
    }

    /// The pending commit for `b` (instance `buffer_instance`) attached to `k`, with its acquire
    /// fence or point. Errors are the explicit-sync protocol errors.
    pub(crate) fn dmabuf_commit(
        &mut self,
        k: SurfKey,
        b: u32,
        buffer_instance: u64,
        data: Arc<DmabufBuffer>,
        sync: syncobj::SurfaceSync,
    ) -> Result<DmabufCommit, Fatal> {
        let commit_id = self.alloc_commit_id();
        let mut commit = DmabufCommit {
            buffer: b,
            commit_id,
            acquire: None,
            point: None,
            since: Instant::now(),
            data: Arc::clone(&data),
            damage: Vec::new(),
        };
        let mut release_point = None;
        if let Some(sync_id) = self.surface(k).and_then(|s| s.sync_obj) {
            use wp_linux_drm_syncobj_surface_v1 as e;
            let (a, r) = match (sync.acquire, sync.release) {
                (None, _) => {
                    return Err(Fatal::new(
                        sync_id,
                        e::ERROR_NO_ACQUIRE_POINT,
                        "no acquire point",
                    ))
                }
                (_, None) => {
                    return Err(Fatal::new(
                        sync_id,
                        e::ERROR_NO_RELEASE_POINT,
                        "no release point",
                    ))
                }
                (Some(a), Some(r)) => (a, r),
            };
            if a.0.handle == r.0.handle && a.1 >= r.1 {
                return Err(Fatal::new(
                    sync_id,
                    e::ERROR_CONFLICTING_POINTS,
                    "acquire point must precede the release point",
                ));
            }
            match self.drm.as_ref().map(|d| (d.acquire_fence(&a), d)) {
                Some((Some(fence), _)) => commit.acquire = Some(fence),
                Some((None, d)) => {
                    let efd = d.point_eventfd(&a);
                    commit.point = Some((a, efd));
                }
                None => {}
            }
            release_point = Some(r);
        } else if let (Some(a), Some(r)) = (sync.acquire, sync.release) {
            // Cached synchronized-subsurface commit whose syncobj surface object was destroyed
            // before the parent committed: still honor its explicit acquire/release points so the
            // client never stalls waiting on the release point.
            match self.drm.as_ref().map(|d| (d.acquire_fence(&a), d)) {
                Some((Some(fence), _)) => commit.acquire = Some(fence),
                Some((None, d)) => {
                    let efd = d.point_eventfd(&a);
                    commit.point = Some((a, efd));
                }
                None => {}
            }
            release_point = Some(r);
        } else {
            commit.acquire = export_fence(&commit.data.fd);
        }
        self.pending_commits.insert(
            commit_id,
            PendingDmabufCommit {
                client: k.0,
                buffer_id: b,
                buffer_instance,
                data,
                release_point,
            },
        );
        if let Some(n) = self.live_buffer_commits.get_mut(&buffer_instance) {
            *n += 1;
        }
        Ok(commit)
    }

    /// Host side: the host is done reading one commit (`commit_id`) of `buffer`. A fence (if any)
    /// goes on the dma-buf so a writer waits for it. The commit's exact explicit release point is
    /// signalled; without one, `wl_buffer.release` goes out once no commit of that live buffer
    /// instance is outstanding (destroyed or reused `wl_buffer` IDs are never aliased).
    pub fn buffer_done(
        &mut self,
        core: &mut Core,
        client: ClientId,
        _buffer: u32,
        commit_id: u64,
        fence: Option<OwnedFd>,
    ) {
        let Some(pending) = self.pending_commits.remove(&commit_id) else {
            return;
        };
        if pending.client != client {
            self.pending_commits.insert(commit_id, pending);
            return;
        }
        if let Some(f) = fence.as_ref() {
            import_read_fence(&pending.data.fd, f);
        }
        let send_wl_release =
            if let Some(n) = self.live_buffer_commits.get_mut(&pending.buffer_instance) {
                *n = n.saturating_sub(1);
                *n == 0
            } else {
                false
            };
        if let Some(point) = pending.release_point {
            if let Some(d) = &self.drm {
                d.signal_point(&point, fence.as_ref());
            }
            return;
        }
        if send_wl_release {
            let _ = core.send(client, pending.buffer_id, wl_buffer::EVT_RELEASE, vec![]);
        }
    }

    /// A dmabuf `wl_buffer` object was destroyed: stop sending `wl_buffer.release` to its ID (it
    /// may be reused by another buffer), while keeping any pending commits alive so their explicit
    /// release points are signalled only once the host GPU finishes reading them.
    pub(crate) fn dmabuf_buffer_gone(&mut self, buffer_instance: u64) {
        self.live_buffer_commits.remove(&buffer_instance);
    }

    /// The events that are ready, in order. A dmabuf commit waits for its writer's fence, and so
    /// does every later event of the same client; other clients' events pass. What is still held
    /// is described by [`Compositor::gates`] and [`Compositor::blocked_clients`].
    pub fn take_events(&mut self) -> Vec<UiEvent> {
        // The end of a pass has read them already; a caller that takes events sooner still
        // gets frames with their pixels.
        self.read_shm_frames();
        let now = Instant::now();
        let mut blocked: Vec<ClientId> = Vec::new();
        let mut held = Vec::new();
        let mut ready = Vec::new();
        self.gates.clear();
        for mut ev in std::mem::take(&mut self.events) {
            let client = ev.client();
            if client.is_some_and(|c| blocked.contains(&c)) {
                held.push(ev);
                continue;
            }
            if let UiEvent::Commit {
                buffer: BufferUpdate::Dmabuf(f),
                ..
            } = &mut ev
            {
                if let Some(gate) = self.gate(f, now) {
                    self.gates.push(gate);
                    if let Some(c) = client {
                        blocked.push(c);
                    }
                    held.push(ev);
                    continue;
                }
            }
            ready.push(ev);
        }
        self.events = held;
        self.blocked_clients = blocked;
        ready
    }

    /// `None` once `f` may go to the host; otherwise what to wait on.
    fn gate(&self, f: &mut DmabufCommit, now: Instant) -> Option<Gate> {
        let deadline = f.since + ACQUIRE_BOUND;
        let expired = now >= deadline;
        if let Some((p, eventfd)) = &mut f.point {
            let mut drained_efd = false;
            if let Some(efd) = eventfd.as_ref() {
                if fd_ready(efd) {
                    let mut buf = 0u64;
                    // SAFETY: `efd` is an owned non-blocking eventfd and `buf` is a live 8-byte u64.
                    unsafe {
                        sys::read(efd.as_raw_fd(), &mut buf as *mut u64 as *mut _, 8);
                    }
                    drained_efd = true;
                }
            }
            match self.drm.as_ref().and_then(|d| d.acquire_fence(p)) {
                Some(fence) => {
                    f.acquire = Some(fence);
                    f.point = None;
                }
                // Never submitted within the bound: hand the frame over rather than stall.
                None if expired => f.point = None,
                None => {
                    // If the eventfd already fired yet no fence is available, drop it and fall
                    // back to bounded retry instead of spinning epoll at 100% CPU.
                    if drained_efd {
                        *eventfd = None;
                    }
                    return Some(Gate {
                        fd: eventfd.as_ref().map(AsRawFd::as_raw_fd),
                        deadline,
                    });
                }
            }
        }
        if let Some(fence) = &f.acquire {
            if fd_ready(fence) {
                f.acquire = None;
            } else if expired {
                // A stalled writer: hand the frame over rather than stall every later event.
                f.acquire = None;
            } else {
                return Some(Gate {
                    fd: Some(fence.as_raw_fd()),
                    deadline,
                });
            }
        }
        None
    }

    /// What held events wait on, as of the last [`Compositor::take_events`].
    pub(crate) fn gates(&self) -> &[Gate] {
        &self.gates
    }

    /// Clients currently gated behind an unsignalled acquire fence, as of the last
    /// [`Compositor::take_events`]. The server pauses `EPOLLIN` on these sockets for backpressure.
    pub(crate) fn blocked_clients(&self) -> &[ClientId] {
        &self.blocked_clients
    }
}
