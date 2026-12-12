//! `wp_linux_drm_syncobj_v1`: explicit synchronization with DRM timeline syncobjs, adapted from
//! Makepad's `libs/wayland_server` (MIT, see the crate's `NOTICE`). The client's acquire point
//! becomes the `sync_file` its commit waits for; the host's read fence is transferred to the
//! release point instead of sending `wl_buffer.release`.
use super::*;
use crate::linux::sys;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// A DRM device (the render node) on which syncobj handles live.
pub(crate) struct Drm {
    pub fd: OwnedFd,
}

/// Refcounted kernel DRM syncobj timeline handle; destroys itself on drop once both the protocol
/// object and every pending commit referencing it have completed.
pub(crate) struct TimelineHandle {
    drm: Arc<Drm>,
    pub handle: u32,
}

impl TimelineHandle {
    pub(crate) fn new(drm: Arc<Drm>, handle: u32) -> Self {
        Self { drm, handle }
    }
}

impl Drop for TimelineHandle {
    fn drop(&mut self) {
        self.drm.destroy(self.handle);
    }
}

impl std::fmt::Debug for TimelineHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TimelineHandle({})", self.handle)
    }
}

/// (refcounted timeline handle, point)
pub(crate) type Point = (Arc<TimelineHandle>, u64);

impl Drm {
    fn ioctl<T>(&self, request: u64, arg: &mut T) -> bool {
        // SAFETY: every caller passes the `drm_syncobj_*` struct `request` expects, live for the
        // call; the render node fd is owned by `self`.
        unsafe { sys::ioctl(self.fd.as_raw_fd(), request, arg as *mut T) == 0 }
    }
    pub(crate) fn create(&self) -> Option<u32> {
        let mut a = sys::drm_syncobj_create {
            handle: 0,
            flags: 0,
        };
        self.ioctl(sys::DRM_IOCTL_SYNCOBJ_CREATE, &mut a)
            .then_some(a.handle)
    }
    pub fn destroy(&self, handle: u32) {
        let mut a = sys::drm_syncobj_destroy { handle, pad: 0 };
        self.ioctl(sys::DRM_IOCTL_SYNCOBJ_DESTROY, &mut a);
    }
    pub fn import_timeline(&self, fd: &OwnedFd) -> Option<u32> {
        let mut a = sys::drm_syncobj_handle {
            handle: 0,
            flags: 0,
            fd: fd.as_raw_fd(),
            pad: 0,
        };
        self.ioctl(sys::DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &mut a)
            .then_some(a.handle)
    }
    fn transfer(&self, src: u32, src_point: u64, dst: u32, dst_point: u64) -> bool {
        let mut a = sys::drm_syncobj_transfer {
            src_handle: src,
            dst_handle: dst,
            src_point,
            dst_point,
            flags: 0,
            pad: 0,
        };
        self.ioctl(sys::DRM_IOCTL_SYNCOBJ_TRANSFER, &mut a)
    }
    /// A `sync_file` that signals when `point` of the timeline does; `None` while the point has no
    /// fence yet (the caller waits on [`Drm::point_eventfd`] and retries).
    pub fn acquire_fence(&self, (timeline, point): &Point) -> Option<OwnedFd> {
        let tmp = self.create()?;
        // Not WAIT_FOR_SUBMIT: that can block the server thread for as long as the client takes.
        let fd = if self.transfer(timeline.handle, *point, tmp, 0) {
            let mut a = sys::drm_syncobj_handle {
                handle: tmp,
                flags: sys::DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE,
                fd: -1,
                pad: 0,
            };
            (self.ioctl(sys::DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut a) && a.fd >= 0)
                // SAFETY: the kernel just installed `a.fd` for us; nothing else owns it.
                .then(|| unsafe { OwnedFd::from_raw_fd(a.fd) })
        } else {
            None
        };
        self.destroy(tmp);
        fd
    }
    /// An eventfd that becomes readable once `point` has a fence (Linux 6.6+), so the server loop
    /// waits on epoll instead of retrying; `None` when the kernel lacks the ioctl.
    pub fn point_eventfd(&self, (timeline, point): &Point) -> Option<OwnedFd> {
        // SAFETY: plain syscall with valid flags; the result is checked below.
        let efd = unsafe { sys::eventfd(0, sys::EFD_CLOEXEC | sys::EFD_NONBLOCK) };
        if efd < 0 {
            return None;
        }
        // SAFETY: eventfd returned a fresh fd that nothing else owns.
        let efd = unsafe { OwnedFd::from_raw_fd(efd) };
        let mut a = sys::drm_syncobj_eventfd {
            handle: timeline.handle,
            flags: sys::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE,
            point: *point,
            fd: efd.as_raw_fd(),
            pad: 0,
        };
        self.ioctl(sys::DRM_IOCTL_SYNCOBJ_EVENTFD, &mut a)
            .then_some(efd)
    }
    /// Signals `point` when `fence` does (or right away without a fence).
    pub fn signal_point(&self, (timeline, point): &Point, fence: Option<&OwnedFd>) {
        if let Some(f) = fence {
            // `IMPORT_SYNC_FILE` imports into an existing syncobj handle (handle 0 returns ENOENT).
            if let Some(tmp) = self.create() {
                let mut a = sys::drm_syncobj_handle {
                    handle: tmp,
                    flags: sys::DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE,
                    fd: f.as_raw_fd(),
                    pad: 0,
                };
                let ok = self.ioctl(sys::DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &mut a)
                    && self.transfer(tmp, 0, timeline.handle, *point);
                self.destroy(tmp);
                if ok {
                    return;
                }
            }
        }
        let (handles, points) = ([timeline.handle], [*point]);
        let mut a = sys::drm_syncobj_timeline_array {
            handles: handles.as_ptr() as u64,
            points: points.as_ptr() as u64,
            count_handles: 1,
            flags: 0,
        };
        self.ioctl(sys::DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL, &mut a);
    }
}

/// The explicit-sync state of one surface (pending until commit).
#[derive(Default, Clone, Debug)]
pub(crate) struct SurfaceSync {
    pub acquire: Option<Point>,
    pub release: Option<Point>,
}

impl Compositor {
    pub(crate) fn syncobj_request(
        &mut self,
        c: ClientId,
        o: ObjRef,
        op: u16,
        a: &mut Vec<Value>,
    ) -> Result<(), Fatal> {
        match o.iface.name {
            "wp_linux_drm_syncobj_manager_v1" => match op {
                wp_linux_drm_syncobj_manager_v1::REQ_GET_SURFACE => {
                    let (id, surf) = (a[0].as_uint(), a[1].as_uint());
                    let Some(s) = self.surface((c, surf)) else {
                        return Ok(());
                    };
                    if s.sync_obj.is_some() {
                        return Err(Fatal::new(
                            o.id,
                            wp_linux_drm_syncobj_manager_v1::ERROR_SURFACE_EXISTS,
                            "surface already has a syncobj",
                        ));
                    }
                    s.sync_obj = Some(id);
                    self.objs
                        .insert((c, id), Obj::SyncSurface { surface: surf });
                }
                wp_linux_drm_syncobj_manager_v1::REQ_IMPORT_TIMELINE => {
                    let id = a[0].as_uint();
                    let Some(Value::Fd(fd)) = a.pop() else {
                        return Ok(());
                    };
                    let Some(drm) = self.drm.as_ref().map(Arc::clone) else {
                        return Err(Fatal::new(
                            o.id,
                            wp_linux_drm_syncobj_manager_v1::ERROR_INVALID_TIMELINE,
                            "cannot import the timeline",
                        ));
                    };
                    let Some(handle) = drm.import_timeline(&fd) else {
                        return Err(Fatal::new(
                            o.id,
                            wp_linux_drm_syncobj_manager_v1::ERROR_INVALID_TIMELINE,
                            "cannot import the timeline",
                        ));
                    };
                    self.objs.insert(
                        (c, id),
                        Obj::Timeline(Arc::new(TimelineHandle::new(drm, handle))),
                    );
                }
                _ => {}
            },
            "wp_linux_drm_syncobj_surface_v1" => {
                use wp_linux_drm_syncobj_surface_v1 as e;
                let Some(Obj::SyncSurface { surface }) = self.objs.get(&(c, o.id)) else {
                    return Ok(());
                };
                let surf = *surface;
                if self.surface((c, surf)).is_none() {
                    if op == e::REQ_DESTROY {
                        return Ok(());
                    }
                    return Err(Fatal::new(o.id, e::ERROR_NO_SURFACE, "the surface is gone"));
                }
                if matches!(op, e::REQ_SET_ACQUIRE_POINT | e::REQ_SET_RELEASE_POINT) {
                    let t = a[0].as_uint();
                    let point = (u64::from(a[1].as_uint()) << 32) | u64::from(a[2].as_uint());
                    let Some(Obj::Timeline(handle)) = self.objs.get(&(c, t)) else {
                        return Ok(());
                    };
                    let p = (Arc::clone(handle), point);
                    let Some(s) = self.surface((c, surf)) else {
                        return Ok(());
                    };
                    if op == e::REQ_SET_ACQUIRE_POINT {
                        s.pending_sync.acquire = Some(p);
                    } else {
                        s.pending_sync.release = Some(p);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn syncobj_gone(&mut self, c: ClientId, o: ObjRef) {
        match self.objs.remove(&(c, o.id)) {
            // `Arc<TimelineHandle>` destroys the kernel syncobj as soon as the last reference
            // (protocol object + any pending commits) drops.
            Some(Obj::Timeline(_)) => {}
            Some(Obj::SyncSurface { surface }) => {
                if let Some(s) = self.surface((c, surface)) {
                    s.sync_obj = None;
                    s.pending_sync = SurfaceSync::default();
                }
            }
            _ => {}
        }
    }
}
