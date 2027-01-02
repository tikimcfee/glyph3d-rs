//! The nested compositor's host side: WaylandManager, which routes its events to providers and sends its commands, and the DMA-BUF handles it passes on.

use super::*;

/// `mpv` argv for the nested compositor: `--vo=gpu` imports DMA-BUFs zero-copy when the server
/// advertises `zwp_linux_dmabuf_v1`, `--vo=wlshm` copies through `wl_shm` otherwise.
#[must_use]
pub fn mpv_launch_argv(dmabuf_enabled: bool) -> Vec<String> {
    let vo = if dmabuf_enabled {
        "--vo=gpu"
    } else {
        "--vo=wlshm"
    };
    ["mpv", "--player-operation-mode=pseudo-gui", vo]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// `(wl_buffer object_id, compositor commit_id)` pair identifying one DMA-BUF commit.
pub(super) type DmabufRef = (u32, u64);

/// The zero-copy handle for a committed DMA-BUF frame (the fence was waited on server-side).
#[cfg(target_os = "linux")]
pub(super) fn dmabuf_handle(frame: DmabufFrame) -> (GpuSurfaceHandle, DmabufRef) {
    let token = (frame.buffer_id, frame.commit_id);
    (
        GpuSurfaceHandle::DmaBuf {
            fd: frame.fd,
            width: frame.width,
            height: frame.height,
            stride: frame.stride,
            offset: frame.offset,
            drm_format: frame.drm_format,
            modifier: frame.modifier,
            acquire_fence: frame.acquire_fence,
            premultiplied: frame.premultiplied,
        },
        token,
    )
}

/// Where one [`WaylandEvent`] should go, resolved by [`WaylandManager::route`].
#[derive(Debug)]
pub enum WaylandRoute {
    /// A new toplevel: create a provider and open a window for it.
    New {
        key: SurfaceKey,
        title: String,
        app_id: String,
    },
    /// An event for an already-hosted toplevel, or for one of its popups or subsurfaces (the
    /// event keeps the child's own [`SurfaceKey`]; the [`SurfaceId`] is the toplevel's).
    Surface(SurfaceId, WaylandEvent),
    /// These surfaces' toplevels are gone (closed or their client disconnected).
    Closed(Vec<SurfaceId>),
    /// A guest client set the clipboard (feed it to [`crate::clipboard::HostClipboard`]).
    SelectionChanged(String),
    /// A guest client asked for a named cursor (`wp_cursor_shape_device_v1`).
    CursorShape(ClientId, u32),
    /// A guest client attached or cleared a custom cursor surface (`wl_pointer.set_cursor`).
    CursorSurface {
        client: ClientId,
        hotspot: (i32, i32),
        frame: Option<ShmFrame>,
    },
    /// A guest toplevel requested a WM action (CSD move, resize, maximize, fullscreen, minimize).
    ToplevelRequest(SurfaceId, ToplevelAction),
    /// A new Wayland client connected to the nested socket.
    ClientConnected { client: ClientId, pid: Option<u32> },
    /// The nested Wayland server disconnected a client due to a protocol error or output overflow.
    ClientError {
        client: ClientId,
        pid: Option<u32>,
        reason: String,
    },
    /// Nothing to do (unknown surface).
    Ignore,
}

/// Owns the optional nested Wayland server and maps its surfaces to host [`SurfaceId`]s.
///
/// Popups and subsurfaces are routed to their toplevel's provider through `child_to_root`, the
/// one map from a child surface to the toplevel it belongs to (filled by `PopupNew` and
/// `SubsurfaceTree`, emptied by `PopupClosed`, trees that drop a child, `ToplevelClosed` and
/// `ClientDisconnected`).
pub struct WaylandManager {
    host: Option<WaylandHost>,
    display: Option<String>,
    pub(super) surfaces: HashMap<SurfaceKey, SurfaceId>,
    child_to_root: HashMap<SurfaceKey, SurfaceKey>,
    /// Each parent's current subsurfaces (to drop children a newer tree no longer lists).
    tree_children: HashMap<SurfaceKey, Vec<SurfaceKey>>,
    /// Peer PIDs observed on `ClientConnected` (cleaned up on `ClientDisconnected`).
    client_pids: HashMap<ClientId, u32>,
    /// Recently disconnected Wayland clients (drained by `StageApp` to purge cached cursors).
    disconnected_clients: Vec<ClientId>,
    epoch: Instant,
}

impl WaylandManager {
    /// A manager with no server (`--stage-wayland none`, non-Linux, or start failure).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            host: None,
            display: None,
            surfaces: HashMap::new(),
            child_to_root: HashMap::new(),
            tree_children: HashMap::new(),
            client_pids: HashMap::new(),
            disconnected_clients: Vec::new(),
            epoch: Instant::now(),
        }
    }

    /// Starts the nested compositor (or a disabled manager), advertising `zwp_linux_dmabuf_v1` (and explicit sync) for
    /// the host GPU's capability table when `dmabuf` is `Some`.
    pub fn start_with_dmabuf(
        requested_display: Option<&str>,
        output_size: (u32, u32),
        dmabuf: Option<DmabufConfig>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let requested = requested_display.map(str::trim).filter(|s| !s.is_empty());
        if requested.is_some_and(|s| s.eq_ignore_ascii_case("none")) {
            log::info!("glyph-host: nested Wayland disabled (--stage-wayland none)");
            return Self::disabled();
        }
        let config = WaylandConfig {
            socket_name: Some(requested.map_or_else(
                || format!("{}-{}", crate::APP_NAME, std::process::id()),
                str::to_owned,
            )),
            output_size: (output_size.0.max(1), output_size.1.max(1)),
            output_scale: 1,
            advertise_dmabuf: dmabuf.is_some(),
            dmabuf,
        };
        match WaylandHost::start(config, wake) {
            Ok(host) => {
                let display = host.socket_name().to_owned();
                log::info!(
                    "glyph-host: nested Wayland compositor listening on WAYLAND_DISPLAY={display} ({}; dmabuf {}, explicit sync {})",
                    host.socket_path().display(),
                    host.dmabuf_enabled(),
                    host.syncobj_enabled(),
                );
                Self {
                    host: Some(host),
                    display: Some(display),
                    ..Self::disabled()
                }
            }
            Err(err) => {
                log::info!("glyph-host: nested Wayland unavailable ({err}); continuing without it");
                Self::disabled()
            }
        }
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.host.is_some()
    }

    /// Whether the running server advertises `zwp_linux_dmabuf_v1`.
    #[must_use]
    pub fn dmabuf_enabled(&self) -> bool {
        self.host.as_ref().is_some_and(WaylandHost::dmabuf_enabled)
    }

    /// `WAYLAND_DISPLAY` value for children, when the server runs.
    #[must_use]
    pub fn display(&self) -> Option<&str> {
        self.display.as_deref()
    }

    /// Directory containing the nested Wayland socket (`XDG_RUNTIME_DIR` for children).
    #[must_use]
    pub fn runtime_dir(&self) -> Option<PathBuf> {
        self.host
            .as_ref()
            .and_then(|h| h.socket_path().parent().map(Path::to_path_buf))
    }

    /// Release all depressed keys in the seat XKB tracker (prevents latched modifiers across
    /// host focus loss or WM chord focus switches).
    pub fn release_all_keys(&self) {
        if self.host.is_some() {
            self.send(WaylandCommand::ReleaseAllKeys {
                time_ms: self.now_ms(),
            });
        }
    }

    /// Milliseconds since the manager started (Wayland event timestamps; wraps at `u32`).
    #[must_use]
    pub fn now_ms(&self) -> u32 {
        (self.epoch.elapsed().as_millis() & u128::from(u32::MAX)) as u32
    }

    #[must_use]
    pub fn epoch(&self) -> Instant {
        self.epoch
    }

    pub fn send(&self, cmd: WaylandCommand) {
        if let Some(host) = &self.host {
            host.send(cmd);
        }
    }

    /// Advertise a fractional output scale to guests (`wp_fractional_scale_v1` preferred scale,
    /// and the rounded-up integer scale on `wl_output`); a non-finite or non-positive scale is
    /// ignored by the server.
    pub fn set_output_scale(&self, scale: f64) {
        self.send(WaylandCommand::SetOutputScale { scale });
    }

    #[must_use]
    pub fn drain_events(&self) -> Vec<WaylandEvent> {
        self.host
            .as_ref()
            .map(WaylandHost::drain_events)
            .unwrap_or_default()
    }

    /// Record that `key` is hosted as `surface`.
    pub fn bind(&mut self, key: SurfaceKey, surface: SurfaceId) {
        self.surfaces.insert(key, surface);
    }

    /// Forget a host surface (its window closed or its provider unregistered).
    pub fn forget(&mut self, surface: SurfaceId) {
        let roots: Vec<SurfaceKey> = self
            .surfaces
            .iter()
            .filter(|(_, sid)| **sid == surface)
            .map(|(k, _)| *k)
            .collect();
        self.surfaces.retain(|_, sid| *sid != surface);
        for root in roots {
            self.forget_children_of_root(root);
        }
    }

    /// Peer OS PID reported when `client` connected to the nested Wayland compositor, if known.
    #[must_use]
    pub fn client_pid(&self, client: ClientId) -> Option<u32> {
        self.client_pids.get(&client).copied()
    }

    /// Drain clients disconnected since the last call (used to clear cached per-client cursors).
    pub fn take_disconnected_clients(&mut self) -> Vec<ClientId> {
        std::mem::take(&mut self.disconnected_clients)
    }

    /// The toplevel a surface belongs to (itself for a toplevel).
    #[must_use]
    pub fn root_of(&self, key: SurfaceKey) -> SurfaceKey {
        self.child_to_root.get(&key).copied().unwrap_or(key)
    }

    fn sid_of(&self, key: SurfaceKey) -> Option<SurfaceId> {
        self.surfaces.get(&self.root_of(key)).copied()
    }

    fn forget_children_of_root(&mut self, root: SurfaceKey) {
        let gone: Vec<SurfaceKey> = self
            .child_to_root
            .iter()
            .filter(|(_, r)| **r == root)
            .map(|(k, _)| *k)
            .collect();
        self.child_to_root.retain(|_, r| *r != root);
        self.tree_children.remove(&root);
        for k in gone {
            self.tree_children.remove(&k);
        }
    }

    /// Forget `child` and every subsurface below it.
    fn forget_child(&mut self, child: SurfaceKey) {
        self.child_to_root.remove(&child);
        for kid in self.tree_children.remove(&child).unwrap_or_default() {
            self.forget_child(kid);
        }
    }

    /// Resolve where `ev` goes. A `ToplevelNew` for an already-bound key routes as a
    /// title/app-id update rather than a second window. A DMA-BUF frame no provider can take is
    /// released to its client here.
    pub fn route(&mut self, ev: WaylandEvent) -> WaylandRoute {
        match ev {
            WaylandEvent::ToplevelNew {
                surface,
                title,
                app_id,
            } => match self.surfaces.get(&surface) {
                Some(&sid) => WaylandRoute::Surface(
                    sid,
                    WaylandEvent::ToplevelNew {
                        surface,
                        title,
                        app_id,
                    },
                ),
                None => WaylandRoute::New {
                    key: surface,
                    title,
                    app_id,
                },
            },
            WaylandEvent::ToplevelClosed { surface } => {
                self.forget_children_of_root(surface);
                match self.surfaces.remove(&surface) {
                    Some(sid) => WaylandRoute::Closed(vec![sid]),
                    None => WaylandRoute::Ignore,
                }
            }
            WaylandEvent::ClientConnected { client, pid } => {
                if let Some(p) = pid {
                    self.client_pids.insert(client, p);
                }
                WaylandRoute::ClientConnected { client, pid }
            }
            WaylandEvent::ClientError {
                client,
                pid,
                reason,
            } => WaylandRoute::ClientError {
                client,
                pid,
                reason,
            },
            WaylandEvent::ClientDisconnected { client } => {
                self.client_pids.remove(&client);
                self.disconnected_clients.push(client);
                self.child_to_root.retain(|k, _| k.client != client);
                self.tree_children.retain(|k, _| k.client != client);
                let gone = self.take_client(client);
                if gone.is_empty() {
                    tracing::debug!(
                        client = client.0,
                        "glyph-host: wayland client disconnected with no open toplevels"
                    );
                    WaylandRoute::Ignore
                } else {
                    WaylandRoute::Closed(gone)
                }
            }
            WaylandEvent::SelectionChanged { text } => WaylandRoute::SelectionChanged(text),
            WaylandEvent::CursorShape { client, shape } => WaylandRoute::CursorShape(client, shape),
            WaylandEvent::CursorSurface {
                client,
                hotspot,
                frame,
            } => WaylandRoute::CursorSurface {
                client,
                hotspot,
                frame,
            },
            // Pointer constraints are handled by remote-app hosts.
            WaylandEvent::PointerConstraint { .. } => WaylandRoute::Ignore,
            WaylandEvent::ToplevelRequest { surface, action } => match self.sid_of(surface) {
                Some(sid) => WaylandRoute::ToplevelRequest(sid, action),
                None => WaylandRoute::Ignore,
            },
            WaylandEvent::PopupNew {
                surface, parent, ..
            } => {
                let root = self.root_of(parent);
                match self.surfaces.get(&root).copied() {
                    Some(sid) => {
                        self.child_to_root.insert(surface, root);
                        WaylandRoute::Surface(sid, ev)
                    }
                    None => WaylandRoute::Ignore,
                }
            }
            WaylandEvent::PopupClosed { surface } => {
                let sid = self.sid_of(surface);
                self.forget_child(surface);
                match sid {
                    Some(sid) => WaylandRoute::Surface(sid, ev),
                    None => WaylandRoute::Ignore,
                }
            }
            WaylandEvent::SubsurfaceTree {
                parent, ref stack, ..
            } => {
                let root = self.root_of(parent);
                let Some(sid) = self.surfaces.get(&root).copied() else {
                    return WaylandRoute::Ignore;
                };
                let kids: Vec<SurfaceKey> = stack.iter().flatten().map(|(k, _)| *k).collect();
                for old in self.tree_children.remove(&parent).unwrap_or_default() {
                    if !kids.contains(&old) {
                        self.forget_child(old);
                    }
                }
                for &kid in &kids {
                    self.child_to_root.insert(kid, root);
                }
                self.tree_children.insert(parent, kids);
                WaylandRoute::Surface(sid, ev)
            }
            WaylandEvent::ToplevelTitle { surface, .. }
            | WaylandEvent::ToplevelAppId { surface, .. }
            | WaylandEvent::ToplevelLimits { surface, .. }
            | WaylandEvent::CommitShm { surface, .. }
            | WaylandEvent::CommitDmabuf { surface, .. }
            | WaylandEvent::SurfaceState { surface, .. }
            | WaylandEvent::PopupMoved { surface, .. }
            | WaylandEvent::FrameRequested { surface }
            | WaylandEvent::WindowGeometry { surface, .. }
            | WaylandEvent::AckConfigure { surface, .. }
            | WaylandEvent::Mapped { surface }
            | WaylandEvent::Unmapped { surface } => match self.sid_of(surface) {
                Some(sid) => WaylandRoute::Surface(sid, ev),
                None => {
                    if let WaylandEvent::CommitDmabuf { frame, .. } = &ev {
                        self.send(WaylandCommand::BufferDone {
                            surface,
                            buffer_id: frame.buffer_id,
                            commit_id: frame.commit_id,
                        });
                    }
                    WaylandRoute::Ignore
                }
            },
        }
    }

    fn take_client(&mut self, client: ClientId) -> Vec<SurfaceId> {
        let mut gone: Vec<SurfaceId> = self
            .surfaces
            .iter()
            .filter(|(k, _)| k.client == client)
            .map(|(_, sid)| *sid)
            .collect();
        gone.sort();
        self.surfaces.retain(|k, _| k.client != client);
        gone
    }
}
