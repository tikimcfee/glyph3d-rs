//! Compositor state machine: surfaces, subsurfaces, shm buffers, xdg_shell windows and popups,
//! seat input. It implements `Handler` and talks to the host through `UiEvent`s (out) and
//! methods taking `&mut Core` (in). No rendering and no threads here.
//!
//! Buffers are `wl_shm` (copied whole at commit) or, once [`Compositor::enable_dmabuf`] ran,
//! single-plane `zwp_linux_dmabuf_v1` buffers handed over as fds, with implicit or
//! `wp_linux_drm_syncobj_v1` explicit synchronization (`dmabuf`, `syncobj`).
pub(crate) mod data;
pub(crate) mod dmabuf;
pub mod geom;
pub use data::Board;
mod ext;
mod input;
mod surface;
pub(crate) mod syncobj;
pub mod xdg;

use crate::linux::core::{ClientId, Core, Fatal, Handler, ObjRef};
use crate::linux::proto::*;
use crate::linux::schema::Interface;
use crate::linux::shm::{self, BufferSpec, Pool};
use crate::linux::wire::Value;
pub use geom::{Positioner, Rect};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

pub type SurfKey = (ClientId, u32);

/// Pixels handed to the host for one commit: the whole buffer, rows tightly packed (`width * 4`).
#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub data: Vec<u8>,
    /// Buffer px changed since the surface's previous `wl_shm` buffer, including the damage of
    /// any commit of this pass that this one superseded (`crate::linux::damage`).
    pub damage: Vec<Rect>,
}

#[derive(Debug)]
pub enum BufferUpdate {
    Keep,
    Detach,
    Attach(Frame),
    /// A DMA-BUF, held in the queue until its writer's fence signalled.
    Dmabuf(dmabuf::DmabufCommit),
    /// A `wl_shm` buffer whose pixels are still to be read, at the end of the pass of the
    /// server loop that committed it (`Compositor::settle_shm_frames`). No taken event has it.
    AttachPending,
    /// A `wl_shm` buffer the same surface replaced with another before its pixels were read:
    /// the commit stands in everything but its buffer, which nobody will see.
    Superseded,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "the full compositor event set; the public contract forwards a subset of each"
)]
pub enum UiEvent {
    /// `size` is the surface's logical size (0x0 without a buffer); `src` the viewport crop in buffer pixels.
    Commit {
        surface: SurfKey,
        /// Root ancestor surface (same as `surface` for toplevels, root toplevel for subsurfaces).
        root_surface: SurfKey,
        serial: u64,
        buffer: BufferUpdate,
        has_frame_callbacks: bool,
        scale: i32,
        transform: i32,
        input_region: Option<Vec<(Rect, bool)>>,
        size: (i32, i32),
        src: Option<(f64, f64, f64, f64)>,
    },
    /// Child surfaces of `parent` bottom to top (`None` marks the parent's own layer) with offsets.
    SubsurfaceTree {
        parent: SurfKey,
        stack: Vec<Option<(SurfKey, (i32, i32))>>,
    },
    ToplevelNew {
        surface: SurfKey,
    },
    /// The surface's xdg_toplevel role object was destroyed (the window is gone even if its
    /// wl_surface lives on).
    ToplevelGone {
        surface: SurfKey,
    },
    ToplevelTitle {
        surface: SurfKey,
        title: String,
    },
    ToplevelAppId {
        surface: SurfKey,
        app_id: String,
    },
    ToplevelLimits {
        surface: SurfKey,
        min: (i32, i32),
        max: (i32, i32),
    },
    ToplevelRequest {
        surface: SurfKey,
        what: ToplevelRequest,
    },
    WindowGeometry {
        surface: SurfKey,
        rect: Rect,
    },
    AckConfigure {
        surface: SurfKey,
        serial: u32,
    },
    Mapped {
        surface: SurfKey,
    },
    Unmapped {
        surface: SurfKey,
    },
    PopupNew {
        surface: SurfKey,
        parent: SurfKey,
        rect: Rect,
        grab: bool,
    },
    PopupMoved {
        surface: SurfKey,
        rect: Rect,
    },
    /// The host dismissed the popup (`xdg_popup.popup_done` sent); the client destroys it next.
    PopupDismissed {
        surface: SurfKey,
    },
    /// The surface's role object or the surface is gone.
    SurfaceGone {
        surface: SurfKey,
    },
    SetCursor {
        client: ClientId,
        surface: Option<SurfKey>,
        hotspot: (i32, i32),
    },
    /// A named cursor (wp_cursor_shape_v1 shape number).
    SetCursorShape {
        client: ClientId,
        shape: u32,
    },
    ClientAdded {
        client: ClientId,
        pid: Option<u32>,
    },
    ClientGone(ClientId),
    /// A client's selection text, read once when it set the selection (only with a selection
    /// reader installed; the host hands the read back through `Compositor::selection_read`).
    Selection {
        board: data::Board,
        text: String,
    },
    /// A pointer constraint (`zwp_pointer_constraints_v1`) became active (`locked = true`) or
    /// inactive (`locked = false`) on `surface`.
    PointerConstraint {
        surface: SurfKey,
        locked: bool,
    },
}
impl UiEvent {
    /// The client an event belongs to (`None` for the clipboard, which is the seat's).
    pub(crate) fn client(&self) -> Option<ClientId> {
        match self {
            Self::Commit { surface, .. }
            | Self::ToplevelNew { surface }
            | Self::ToplevelGone { surface }
            | Self::ToplevelTitle { surface, .. }
            | Self::ToplevelAppId { surface, .. }
            | Self::ToplevelLimits { surface, .. }
            | Self::ToplevelRequest { surface, .. }
            | Self::WindowGeometry { surface, .. }
            | Self::AckConfigure { surface, .. }
            | Self::Mapped { surface }
            | Self::Unmapped { surface }
            | Self::PopupNew { surface, .. }
            | Self::PopupMoved { surface, .. }
            | Self::PopupDismissed { surface }
            | Self::SurfaceGone { surface }
            | Self::PointerConstraint { surface, .. } => Some(surface.0),
            Self::SubsurfaceTree { parent, .. } => Some(parent.0),
            Self::SetCursor { client, .. }
            | Self::SetCursorShape { client, .. }
            | Self::ClientAdded { client, .. } => Some(*client),
            Self::ClientGone(c) => Some(*c),
            Self::Selection { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToplevelRequest {
    Move,
    Resize(u32),
    Maximize(bool),
    Fullscreen(bool),
    Minimize,
    WindowMenu(i32, i32),
}

#[derive(Clone, Debug)]
pub struct OutputInfo {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: i32,
    pub scale: i32,
    pub name: String,
    pub phys_mm: (i32, i32),
}
impl Default for OutputInfo {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale: 1,
            name: "WM-1".into(),
            phys_mm: (0, 0),
        }
    }
}

pub(crate) enum Obj {
    Plain,
    Surface(Box<surface::Surface>),
    Region(Vec<(Rect, bool)>),
    Pool(Arc<Mutex<Pool>>),
    Buffer {
        spec: BufferSpec,
        pool: Arc<Mutex<Pool>>,
    },
    Positioner(Positioner),
    XdgSurface(xdg::XdgSurface),
    Toplevel {
        xdg: u32,
    },
    Popup {
        xdg: u32,
        parent: SurfKey,
        positioner: Positioner,
        grab: bool,
    },
    Subsurface {
        surface: u32,
    },
    Pointer,
    Keyboard,
    Viewport {
        surface: u32,
    },
    FractionalScale,
    CursorDevice,
    Decoration {
        xdg: u32,
    },
    DataSource {
        board: data::Board,
        mimes: Vec<String>,
    },
    DataDevice {
        board: data::Board,
    },
    DataOffer {
        generation: u64,
    },
    SyncSurface {
        surface: u32,
    },
    Timeline(Arc<syncobj::TimelineHandle>),
    DmaParams(Box<dmabuf::Params>),
    DmaBuffer {
        instance_id: u64,
        data: Arc<dmabuf::DmabufBuffer>,
    },
    /// 1×1 premultiplied little-endian `ARGB8888` pixel created by
    /// `wp_single_pixel_buffer_manager_v1`.
    SinglePixel {
        rgba: [u8; 4],
    },
    RelativePointer,
    LockedPointer,
    ConfinedPointer,
    PresentationFeedback,
}

pub struct Compositor {
    pub(crate) objs: HashMap<SurfKey, Obj>,
    pub(crate) events: Vec<UiEvent>,
    pub output: OutputInfo,
    pub popup_bounds: Rect,
    pub(crate) parent_popup_bounds: HashMap<SurfKey, Rect>,
    pub(crate) input: input::InputState,
    /// The clipboard and the primary selection (`data::Board` order).
    pub(crate) boards: [data::BoardState; 2],
    pub(crate) selection_reader: Option<data::SelectionReader>,
    /// Held once by the compositor and once by each thread writing a host selection to a
    /// receiver: its count is how many are writing.
    pub(crate) host_writers: Arc<()>,
    /// Output scale as clients are told it (fractional).
    pub(crate) scale: f64,
    pub(crate) fractional: Vec<(ClientId, u32)>,
    /// Every bound `wl_output`, and every `wl_surface`, by client: a bind tells its client's
    /// surfaces, a new surface is told its client's outputs, and each goes when its object
    /// does. Ordered sets, so that neither a client's bind nor its leaving walks what the
    /// other clients hold (or what it holds itself, once for each object).
    pub(crate) outputs: BTreeSet<(ClientId, u32)>,
    pub(crate) surfaces: BTreeSet<(ClientId, u32)>,
    pub(crate) dmabuf: Option<dmabuf::DmabufState>,
    pub(crate) drm: Option<Arc<syncobj::Drm>>,
    /// Monotonic per-commit counter for DMA-BUF release matching.
    pub(crate) next_commit_id: u64,
    /// Monotonic per-`wl_buffer` object instance counter (prevents ID-reuse aliasing).
    pub(crate) next_buffer_instance: u64,
    /// Outstanding DMA-BUF commits awaiting `buffer_done`, keyed by unique `commit_id`.
    pub(crate) pending_commits: HashMap<u64, dmabuf::PendingDmabufCommit>,
    /// The `wl_shm` buffer each surface committed last in this pass of the server loop, read
    /// once at its end (`settle_shm_frames`): a client can commit as fast as it can write, and
    /// each read copies a whole frame.
    pub(crate) shm_pending: HashMap<SurfKey, surface::ShmPending>,
    /// Buffers read and not yet released to their clients, and buffers that could not be read
    /// (their clients' protocol errors): said by the next `settle_shm_frames`.
    pub(crate) shm_release_owed: Vec<(ClientId, u32)>,
    pub(crate) shm_errors_owed: Vec<(ClientId, Fatal)>,
    /// Live (non-destroyed) DMA-BUF `wl_buffer` instances -> outstanding commit count.
    pub(crate) live_buffer_commits: HashMap<u64, usize>,
    /// Clients currently blocked behind an unsignalled acquire fence (for socket backpressure).
    pub(crate) blocked_clients: Vec<ClientId>,
    /// What the events held behind a fence wait on (see [`Compositor::take_events`]).
    pub(crate) gates: Vec<dmabuf::Gate>,
    /// Monotonic refresh counter reported in `wp_presentation_feedback.presented`.
    pub(crate) presentation_seq: u64,
}

impl Compositor {
    /// Registers the globals. Call once after creating the server.
    pub fn new(
        core: &mut Core,
        output: OutputInfo,
        keymap: &'static crate::xkb::Layout,
    ) -> std::io::Result<Self> {
        core.add_global(&wl_compositor::INTERFACE, 6);
        core.add_global(&wl_subcompositor::INTERFACE, 1);
        core.add_global(&wl_shm::INTERFACE, 1);
        core.add_global(&xdg_wm_base::INTERFACE, 6);
        core.add_global(&wl_seat::INTERFACE, 8);
        core.add_global(&wl_output::INTERFACE, 4);
        core.add_global(&wl_data_device_manager::INTERFACE, 3);
        core.add_global(&zwp_primary_selection_device_manager_v1::INTERFACE, 1);
        core.add_global(&wp_viewporter::INTERFACE, 1);
        core.add_global(&wp_fractional_scale_manager_v1::INTERFACE, 1);
        core.add_global(&wp_cursor_shape_manager_v1::INTERFACE, 1);
        core.add_global(&zxdg_decoration_manager_v1::INTERFACE, 1);
        core.add_global(&zwp_relative_pointer_manager_v1::INTERFACE, 1);
        core.add_global(&zwp_pointer_constraints_v1::INTERFACE, 1);
        core.add_global(&wp_single_pixel_buffer_manager_v1::INTERFACE, 1);
        core.add_global(&wp_presentation::INTERFACE, 1);
        Ok(Self {
            objs: HashMap::new(),
            events: Vec::new(),
            output,
            popup_bounds: Rect::new(-100_000, -100_000, 200_000, 200_000),
            parent_popup_bounds: HashMap::new(),
            input: input::InputState::new(keymap)?,
            boards: Default::default(),
            selection_reader: None,
            host_writers: Arc::new(()),
            scale: 1.0,
            fractional: Vec::new(),
            outputs: BTreeSet::new(),
            surfaces: BTreeSet::new(),
            dmabuf: None,
            drm: None,
            next_commit_id: 1,
            next_buffer_instance: 1,
            pending_commits: HashMap::new(),
            shm_pending: HashMap::new(),
            shm_release_owed: Vec::new(),
            shm_errors_owed: Vec::new(),
            live_buffer_commits: HashMap::new(),
            blocked_clients: Vec::new(),
            gates: Vec::new(),
            presentation_seq: 0,
        })
    }
    pub(crate) fn alloc_commit_id(&mut self) -> u64 {
        let id = self.next_commit_id;
        self.next_commit_id = self.next_commit_id.wrapping_add(1).max(1);
        id
    }
    pub(crate) fn alloc_buffer_instance(&mut self) -> u64 {
        let id = self.next_buffer_instance;
        self.next_buffer_instance = self.next_buffer_instance.wrapping_add(1).max(1);
        id
    }
    /// Count file descriptors currently held by `c`'s live compositor objects.
    pub(crate) fn client_fd_count(&self, c: ClientId) -> usize {
        self.objs
            .iter()
            .filter(|((client, _), _)| *client == c)
            .map(|(_, obj)| match obj {
                Obj::Pool(_) | Obj::DmaBuffer { .. } => 1,
                Obj::DmaParams(p) => p.plane_count(),
                _ => 0,
            })
            .sum()
    }
    pub(crate) fn surface(&mut self, k: SurfKey) -> Option<&mut surface::Surface> {
        match self.objs.get_mut(&k) {
            Some(Obj::Surface(s)) => Some(&mut **s),
            _ => None,
        }
    }
}

fn uint(v: &Value) -> u32 {
    v.as_uint()
}

impl Handler for Compositor {
    fn bind(
        &mut self,
        core: &mut Core,
        c: ClientId,
        _g: u32,
        iface: &'static Interface,
        version: u32,
        id: u32,
    ) -> Result<(), Fatal> {
        self.objs.insert((c, id), Obj::Plain);
        match iface.name {
            "wl_shm" => {
                for f in [shm::ARGB8888, shm::XRGB8888] {
                    let _ = core.send(c, id, wl_shm::EVT_FORMAT, vec![Value::Uint(f)]);
                }
            }
            "wl_seat" => {
                let _ = core.send(c, id, wl_seat::EVT_CAPABILITIES, vec![Value::Uint(3)]);
                let _ = core.send(
                    c,
                    id,
                    wl_seat::EVT_NAME,
                    vec![Value::Str(Some("seat0".into()))],
                );
            }
            "wl_output" => {
                self.outputs.insert((c, id));
                self.send_output(core, c, id, version);
                let client_surfs: Vec<u32> = self
                    .surfaces
                    .range((c, 0)..=(c, u32::MAX))
                    .map(|&(_, sid)| sid)
                    .collect();
                for sid in client_surfs {
                    let _ = core.send(c, sid, wl_surface::EVT_ENTER, vec![Value::Object(id)]);
                }
            }
            "zwp_linux_dmabuf_v1" => self.dmabuf_bind(core, c, id, version),
            "wp_presentation" => {
                let _ = core.send(
                    c,
                    id,
                    wp_presentation::EVT_CLOCK_ID,
                    vec![Value::Uint(crate::linux::sys::CLOCK_MONOTONIC as u32)],
                );
            }
            _ => {}
        }
        Ok(())
    }

    fn request(
        &mut self,
        core: &mut Core,
        c: ClientId,
        o: ObjRef,
        op: u16,
        mut args: Vec<Value>,
    ) -> Result<(), Fatal> {
        match o.iface.name {
            "wp_viewporter"
            | "wp_viewport"
            | "wp_fractional_scale_manager_v1"
            | "wp_cursor_shape_manager_v1"
            | "wp_cursor_shape_device_v1"
            | "zxdg_decoration_manager_v1"
            | "zxdg_toplevel_decoration_v1"
            | "wp_single_pixel_buffer_manager_v1"
            | "wp_presentation"
            | "zwp_relative_pointer_manager_v1"
            | "zwp_relative_pointer_v1"
            | "zwp_pointer_constraints_v1"
            | "zwp_locked_pointer_v1"
            | "zwp_confined_pointer_v1" => self.ext_request(core, c, o, op, &args)?,
            "wl_data_device_manager"
            | "wl_data_source"
            | "wl_data_device"
            | "wl_data_offer"
            | "zwp_primary_selection_device_manager_v1"
            | "zwp_primary_selection_source_v1"
            | "zwp_primary_selection_device_v1"
            | "zwp_primary_selection_offer_v1" => self.data_request(core, c, o, op, &mut args)?,
            "wl_compositor" => match op {
                wl_compositor::REQ_CREATE_SURFACE => {
                    let sid = uint(&args[0]);
                    self.objs
                        .insert((c, sid), Obj::Surface(Box::new(surface::Surface::new())));
                    self.surfaces.insert((c, sid));
                    if o.version >= 6 {
                        let _ = core.send(
                            c,
                            sid,
                            wl_surface::EVT_PREFERRED_BUFFER_SCALE,
                            vec![Value::Int(self.output.scale)],
                        );
                    }
                    for &(_, oid) in self.outputs.range((c, 0)..=(c, u32::MAX)) {
                        let _ = core.send(c, sid, wl_surface::EVT_ENTER, vec![Value::Object(oid)]);
                    }
                }
                wl_compositor::REQ_CREATE_REGION => {
                    self.objs
                        .insert((c, uint(&args[0])), Obj::Region(Vec::new()));
                }
                _ => {}
            },
            "wl_region" => {
                if let (true, Some(Obj::Region(r))) =
                    (op != wl_region::REQ_DESTROY, self.objs.get_mut(&(c, o.id)))
                {
                    if r.len() < 1024 {
                        let rect = Rect::new(
                            args[0].as_int(),
                            args[1].as_int(),
                            args[2].as_int(),
                            args[3].as_int(),
                        );
                        match op {
                            wl_region::REQ_ADD => r.push((rect, true)),
                            wl_region::REQ_SUBTRACT => r.push((rect, false)),
                            _ => {}
                        }
                    }
                }
            }
            "wl_shm" => {
                if op == wl_shm::REQ_CREATE_POOL {
                    let mut it = args.into_iter();
                    let id = it.next().map_or(0, |v| v.as_uint());
                    let Some(Value::Fd(fd)) = it.next() else {
                        return Ok(());
                    };
                    let size = it.next().map_or(0, |v| v.as_int());
                    self.create_pool(c, o.id, id, fd, size)?;
                }
            }
            "wl_shm_pool" => self.pool_request(core, c, o, op, &args)?,
            "zwp_linux_dmabuf_v1" | "zwp_linux_buffer_params_v1" => {
                self.dmabuf_request(core, c, o, op, &mut args)?
            }
            "wp_linux_drm_syncobj_manager_v1"
            | "wp_linux_drm_syncobj_surface_v1"
            | "wp_linux_drm_syncobj_timeline_v1" => self.syncobj_request(c, o, op, &mut args)?,
            "wl_buffer" => {}
            "wl_surface" => self.surface_request(core, c, o, op, &args)?,
            "wl_subcompositor" => {
                if op == wl_subcompositor::REQ_GET_SUBSURFACE {
                    self.get_subsurface(core, c, o.id, &args)?;
                }
            }
            "wl_subsurface" => self.subsurface_request(core, c, o, op, &args)?,
            "xdg_wm_base" | "xdg_positioner" | "xdg_surface" | "xdg_toplevel" | "xdg_popup" => {
                self.xdg_request(core, c, o, op, &args)?
            }
            "wl_seat" => self.seat_request(core, c, o, op, &args),
            "wl_pointer" if op == wl_pointer::REQ_SET_CURSOR => {
                let surf = args[1].as_uint();
                self.events.push(UiEvent::SetCursor {
                    client: c,
                    surface: (surf != 0).then_some((c, surf)),
                    hotspot: (args[2].as_int(), args[3].as_int()),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn destroyed(&mut self, core: &mut Core, c: ClientId, o: ObjRef) {
        self.object_destroyed(core, c, o);
    }
    fn client_added(&mut self, core: &mut Core, c: ClientId) {
        self.events.push(UiEvent::ClientAdded {
            client: c,
            pid: core.peer_pid(c),
        });
    }
    fn client_gone(&mut self, _core: &mut Core, c: ClientId) {
        self.parent_popup_bounds.retain(|(k, _), _| *k != c);
        self.input.client_gone(c);
        self.data_client_gone(c);
        // Purge all queued/gated events and pending commits for `c` before emitting `ClientGone`,
        // dropping all `Arc<TimelineHandle>`s immediately so disconnect never stalls behind a
        // 2s acquire fence or polls a freed handle. Keep any undrained `ClientAdded` so fast
        // connect+disconnect clients still emit their connect event before disconnect.
        self.events
            .retain(|e| e.client() != Some(c) || matches!(e, UiEvent::ClientAdded { .. }));
        self.pending_commits.retain(|_, p| p.client != c);
        self.shm_pending.retain(|k, _| k.0 != c);
        self.shm_release_owed.retain(|&(oc, _)| oc != c);
        self.shm_errors_owed.retain(|(oc, _)| *oc != c);
        self.blocked_clients.retain(|&k| k != c);
        self.events.push(UiEvent::ClientGone(c));
    }
    fn batch_done(&mut self, core: &mut Core) {
        self.settle_shm_frames(core);
        self.start_wanted_reads(core);
    }
}
