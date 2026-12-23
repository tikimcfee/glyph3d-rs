//! Remote pixel, media, and Profile 3A scene streams: opening a provider window directly or via
//! the fleet bus's `<bus_dir>/data.sock` strictly off Stage's UI thread (`I5`).

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use agent_dp_wire::{DataChannelFraming, DataChannelMode, DataSockClient};
use glyph_wm::{SurfaceId, WindowId};

use super::StageApp;
use crate::media::RemoteMediaProvider;
use crate::providers::{HostProvider, RemoteStreamProvider};

/// Total wall-clock deadline for one `data.sock` open handshake (never per-byte!).
const DATA_SOCK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

fn parse_data_channel_mode(mode: &str) -> Result<DataChannelMode, String> {
    match mode.trim() {
        "reliable_stream" => Ok(DataChannelMode::ReliableStream),
        "datagram" => Ok(DataChannelMode::Datagram),
        "latest_wins" => Ok(DataChannelMode::LatestWins),
        other => Err(format!("unsupported data.sock channel mode {other:?}")),
    }
}

/// Dial `<bus_dir>/data.sock`, verify parent directory & peer UID, send the 1-line JSON
/// `reliable_stream` open request, read the 1-line JSON reply without over-reading past `\n`
/// under a single total wall-clock deadline, and return the upgraded [`UnixStream`] ready to hand
/// to [`glyph_port::remote::RemoteStreamClient::from_unix_stream`].
pub fn dial_data_socket(
    socket_path: &Path,
    host: &str,
    capability: &str,
) -> Result<UnixStream, String> {
    dial_data_socket_with_timeout(socket_path, host, capability, DATA_SOCK_HANDSHAKE_TIMEOUT)
}

pub(crate) fn dial_data_socket_with_timeout(
    socket_path: &Path,
    host: &str,
    capability: &str,
    timeout: Duration,
) -> Result<UnixStream, String> {
    DataSockClient::open_reliable(
        socket_path,
        host,
        capability,
        DataChannelFraming::Raw,
        timeout,
    )
    .map_err(|e| format!("data.sock open failed: {e}"))
}

/// Dial `<bus_dir>/data.sock` in `paired_control = true` mode (`latest_wins` or `datagram`) under
/// a single total wall-clock deadline and receive a split `(ctrl_fd, data_fd)` `UnixStream` pair
/// via cross-platform `SCM_RIGHTS`, working identically on both Linux and macOS (`I12`).
pub fn dial_data_socket_split(
    socket_path: &Path,
    host: &str,
    capability: &str,
    mode: &str,
) -> Result<(UnixStream, UnixStream), String> {
    dial_data_socket_split_with_timeout(
        socket_path,
        host,
        capability,
        mode,
        DATA_SOCK_HANDSHAKE_TIMEOUT,
    )
}

pub(crate) fn dial_data_socket_split_with_timeout(
    socket_path: &Path,
    host: &str,
    capability: &str,
    mode: &str,
    timeout: Duration,
) -> Result<(UnixStream, UnixStream), String> {
    let mode = parse_data_channel_mode(mode)?;
    DataSockClient::open_split(socket_path, host, capability, mode, timeout)
        .map_err(|e| format!("data.sock split open failed: {e}"))
}

impl StageApp {
    fn active_output_scale_factor(&self) -> f32 {
        self.wm
            .seat
            .active_output
            .and_then(|o| self.wm.outputs.get(&o))
            .map_or(1.0, |o| o.scale_factor)
    }

    pub(super) fn connect_remote_stream(
        &mut self,
        addr: &str,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        if let Some(rest) = addr.trim().strip_prefix("scene://") {
            let (host, capability) = rest
                .split_once('/')
                .filter(|(h, c)| !h.is_empty() && !c.is_empty())
                .ok_or_else(|| {
                    format!(
                        "remote scene: invalid scene:// target {addr:?}; \
                         expected scene://<host>/<capability>"
                    )
                })?;
            return self.connect_remote_scene_via_data_socket(host, capability);
        }
        if let Some(rest) = addr.trim().strip_prefix("desk://") {
            let (host, capability, default_title) = match rest.split_once('/') {
                Some((h, "" | "screen")) => {
                    (h, crate::media::CAP_DESK_SCREEN, format!("{h} desktop"))
                }
                Some((h, "virtual")) => (h, crate::media::CAP_DESK_VIRTUAL, format!("{h} virtual")),
                Some((h, custom)) => (h, custom, format!("{h} {custom}")),
                None => (
                    rest,
                    crate::media::CAP_DESK_SCREEN,
                    format!("{rest} desktop"),
                ),
            };
            if host.trim().is_empty() || capability.trim().is_empty() {
                return Err(format!(
                    "remote desk: invalid desk:// target {addr:?}; \
                     expected desk://<host>[/screen|/virtual]"
                ));
            }
            return self.connect_remote_media_via_data_socket(
                host,
                capability,
                title.or(Some(default_title)),
            );
        }
        if let Some(rest) = addr.trim().strip_prefix("media://") {
            let (host, capability) = rest
                .split_once('/')
                .filter(|(h, c)| !h.is_empty() && !c.is_empty())
                .ok_or_else(|| {
                    format!(
                        "remote media: invalid media:// target {addr:?}; \
                         expected media://<host>/<capability>"
                    )
                })?;
            return self.connect_remote_media_via_data_socket(host, capability, title);
        }
        if let Some(rest) = addr.trim().strip_prefix("data://") {
            let (host, capability) = rest
                .split_once('/')
                .filter(|(h, c)| !h.is_empty() && !c.is_empty())
                .ok_or_else(|| {
                    format!(
                        "remote stream: invalid data:// target {addr:?}; \
                         expected data://<host>/<capability>"
                    )
                })?;
            return self.connect_remote_stream_via_data_socket(host, capability, title);
        }
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let mut provider =
            RemoteStreamProvider::connect(sid, tex_id, addr, title, self.make_wake_fn())?;
        provider.set_scale_factor(self.active_output_scale_factor());
        self.register_provider_window(HostProvider::RemoteStream(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote stream".to_owned())
    }

    /// Open a remote dirty-tile surface over the fleet bus's `<bus_dir>/data.sock` by dialing
    /// `host` / `capability` on a background thread (`I5`) so Stage's UI thread never blocks.
    pub(super) fn connect_remote_stream_via_data_socket(
        &mut self,
        host: &str,
        capability: &str,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let sock = self
            .fleet
            .data_socket()
            .ok_or_else(|| "fleet bus did not advertise data_socket".to_owned())?;
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let host_owned = host.trim().to_owned();
        let cap_owned = capability.trim().to_owned();
        let label = format!("data.sock:{host_owned}/{cap_owned}");
        let mut provider = RemoteStreamProvider::connect_via_opener(
            sid,
            tex_id,
            label,
            title,
            self.make_wake_fn(),
            move || dial_data_socket(&sock, &host_owned, &cap_owned),
        )?;
        provider.set_scale_factor(self.active_output_scale_factor());
        self.register_provider_window(HostProvider::RemoteStream(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote stream".to_owned())
    }

    /// Open a remote per-GOP video surface over `<bus_dir>/data.sock` in split `(ctrl_fd, data_fd)`
    /// `latest_wins` mode on a background thread (`I5`), selecting the decoder dynamically from
    /// `Hello.codec_id` / `GopStreamHeader.codec_id` (`I3`).
    pub(super) fn connect_remote_media_via_data_socket(
        &mut self,
        host: &str,
        capability: &str,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let sock = self
            .fleet
            .data_socket()
            .ok_or_else(|| "fleet bus did not advertise data_socket".to_owned())?;
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let host_owned = host.trim().to_owned();
        let host_for_provider = host_owned.clone();
        let host_for_retry = host_owned.clone();
        let cap_owned = capability.trim().to_owned();
        let label = format!("media:{host_owned}/{cap_owned}");
        let mut provider = RemoteMediaProvider::connect_split_background(
            sid,
            tex_id,
            label,
            title,
            self.make_wake_fn(),
            move || dial_data_socket_split(&sock, &host_owned, &cap_owned, "latest_wins"),
        )?;
        provider.set_remote_host(host_for_provider);
        provider.set_scale_factor(self.active_output_scale_factor());
        let res = self
            .register_provider_window(HostProvider::RemoteMedia(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote media stream".to_owned());
        if res.is_ok() {
            // Clear any closed audio tombstone when the user opens a fresh desktop pane so audio
            // gets one clean retry on reconnect without redialing at video frame rate (D2).
            if self
                .desk_audio
                .get(&host_for_retry)
                .is_some_and(crate::media::DeskAudioClient::is_closed)
            {
                self.desk_audio.remove(&host_for_retry);
            }
            self.sync_desk_audio_sessions();
        }
        res
    }

    /// Reconcile per-host `stage.desk.rt/v1` audio receivers with open `desk://` panes:
    /// opens ONE low-latency 2.5 ms Opus audio receiver per remote host that has at least one open
    /// desktop pane, and immediately tears it down when the last desktop pane for that host closes.
    ///
    /// Closed/failed audio clients remain as tombstones while a desktop pane stays open so video
    /// frames (`drain_remote_stream_events`) never redial `stage.desk.rt/v1` in a loop (D2).
    pub(super) fn sync_desk_audio_sessions(&mut self) {
        let mut active_hosts = std::collections::HashSet::new();
        for provider in self.providers.values() {
            if let HostProvider::RemoteMedia(m) = provider {
                if !m.is_open() {
                    continue;
                }
                let is_desk = m.app_id() == "glyph.desk" || m.label().contains("/stage.desk.");
                if is_desk {
                    if let Some(host) = m.remote_host() {
                        if !host.trim().is_empty() {
                            active_hosts.insert(host.to_owned());
                        }
                    }
                }
            }
        }

        let sock = self.fleet.data_socket();
        let muted = self.desk_audio_muted;
        reconcile_desk_audio_map(&mut self.desk_audio, &active_hosts, muted, |host| {
            let Some(sock) = sock.clone() else {
                return Err("fleet bus did not advertise data_socket".to_owned());
            };
            let host_c = host.to_owned();
            Ok(Box::new(move || {
                dial_data_socket_split(&sock, &host_c, crate::media::CAP_DESK_RT, "datagram")
            }))
        });
    }

    /// Attach a Profile 3A [`crate::remote_scene::RemoteSceneBridge`] dialed over `<bus_dir>/data.sock`
    /// (`datagram` + `paired_control`) on a background thread (`I5`) to the focused `Scene3DProvider`
    /// surface so authoritative camera poses and 3D transforms replicate locally at native refresh rate.
    pub(super) fn connect_remote_scene_via_data_socket(
        &mut self,
        host: &str,
        capability: &str,
    ) -> Result<(WindowId, SurfaceId), String> {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return Err("remote scene: no focused 3D scene window".to_owned());
        };
        let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return Err("remote scene: focused window has no surface".to_owned());
        };
        if !matches!(self.providers.get(&sid), Some(HostProvider::Scene3D(_))) {
            return Err("remote scene: focused window is not a 3D scene".to_owned());
        }
        let sock = self
            .fleet
            .data_socket()
            .ok_or_else(|| "fleet bus did not advertise data_socket".to_owned())?;
        let host_owned = host.trim().to_owned();
        let cap_owned = capability.trim().to_owned();
        let bridge = crate::remote_scene::RemoteSceneBridge::connect_split_background(
            self.make_wake_fn(),
            move || dial_data_socket_split(&sock, &host_owned, &cap_owned, "datagram"),
        )?;
        self.remote_scenes.insert(sid, bridge);
        Ok((win_id, sid))
    }
}

type DeskAudioOpener = Box<dyn FnOnce() -> Result<(UnixStream, UnixStream), String> + Send>;

fn reconcile_desk_audio_map<F>(
    desk_audio: &mut std::collections::HashMap<String, crate::media::DeskAudioClient>,
    active_hosts: &std::collections::HashSet<String>,
    muted: bool,
    mut make_opener: F,
) where
    F: FnMut(&str) -> Result<DeskAudioOpener, String>,
{
    // Retain closed tombstones while a desktop pane for that host remains open so repeated
    // video frames (`drain_remote_stream_events`) never redial `stage.desk.rt/v1` in a loop (D2).
    desk_audio.retain(|host, _| active_hosts.contains(host));

    for host in active_hosts {
        if desk_audio.contains_key(host) {
            continue;
        }
        let opener = match make_opener(host) {
            Ok(o) => o,
            Err(_) => continue,
        };
        match crate::media::DeskAudioClient::connect_background(host.clone(), muted, opener) {
            Ok(client) => {
                desk_audio.insert(host.clone(), client);
            }
            Err(err) => {
                log::warn!("glyph-host: failed starting desk audio for '{host}': {err}");
            }
        }
    }
}

#[cfg(test)]
mod desk_audio_reconcile_tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn failed_desk_audio_opener_does_not_redial_on_subsequent_frame_syncs() {
        let mut map = HashMap::new();
        let active = HashSet::from(["workstation".to_owned()]);
        let dial_count = Arc::new(AtomicUsize::new(0));

        let mut make_opener = |_host: &str| -> Result<DeskAudioOpener, String> {
            let count = Arc::clone(&dial_count);
            Ok(Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                Err("simulated audio unavailable".to_owned())
            }))
        };

        // First sync dials once and the background opener fails cleanly.
        reconcile_desk_audio_map(&mut map, &active, false, &mut make_opener);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !map
            .get("workstation")
            .is_some_and(crate::media::DeskAudioClient::is_closed)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(map["workstation"].is_closed());
        assert_eq!(dial_count.load(Ordering::SeqCst), 1);

        // 120 subsequent video-frame syncs while the desktop pane remains open must NOT redial (D2).
        for _ in 0..120 {
            reconcile_desk_audio_map(&mut map, &active, false, &mut make_opener);
        }
        assert_eq!(
            dial_count.load(Ordering::SeqCst),
            1,
            "closed audio tombstone must suppress per-frame redial storm"
        );

        // Closing the last desktop pane for that host clears the tombstone so a future session
        // gets a fresh dial attempt.
        let empty = HashSet::new();
        reconcile_desk_audio_map(&mut map, &empty, false, &mut make_opener);
        assert!(map.is_empty());
    }
}
