//! Remote pixel, media, and Profile 3A scene streams: opening a provider window directly or via
//! the fleet bus's `<bus_dir>/data.sock` strictly off Stage's UI thread (`I5`).

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use agent_dp_wire::{DataChannelFraming, DataChannelMode, DataSockClient};
use glyph_wm::{SurfaceId, WindowId};

use super::StageApp;
use crate::media::provider::DEFAULT_MEDIA_MAX_KBPS;
use crate::media::RemoteMediaProvider;
use crate::providers::{HostProvider, RemoteStreamProvider};

/// Total wall-clock deadline for one `data.sock` open handshake (never per-byte!).
const DATA_SOCK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Baseline per-host video bitrate ceiling (`20 Mbps`, matching [`RemoteMediaProvider`]).
pub(crate) const RF_CANARY_BASELINE_KBPS: u32 = DEFAULT_MEDIA_MAX_KBPS;
/// Minimum video bitrate floor (`4 Mbps`) so RF protection never starves desktop legibility.
pub(crate) const RF_CANARY_FLOOR_KBPS: u32 = 4_000;
/// One-way audio RF queuing excess (`12.0 ms`) at or above which Wi-Fi AP bufferbloat is flagged.
pub(crate) const RF_CANARY_HIGH_QUEUE_MS: f32 = 12.0;
/// Clean one-way audio RF queuing threshold (`< 6.0 ms`) required before stepping video back up.
pub(crate) const RF_CANARY_CLEAN_QUEUE_MS: f32 = 6.0;
/// Evaluation bucket width (`250 ms`): aggregates 60 Hz frame samples so a single isolated
/// `awdl0`/Wi-Fi off-channel sweep lands in one check window (anti-flap), while sustained or
/// periodic video-burst AP queuing across consecutive windows is reliably caught.
pub(crate) const RF_CANARY_EVAL_INTERVAL: Duration = Duration::from_millis(250);
/// Consecutive high-queue evaluation windows required before backing off (`2` windows =
/// sustained RF queuing, rejecting isolated single sweeps).
pub(crate) const RF_CANARY_CONFIRM_CHECKS: u32 = 2;
/// Minimum cooldown (`1.0 s`) between consecutive `-20%` backoff steps so `g3d-desk` and the
/// Wi-Fi AP queue have time to drain before stepping lower.
pub(crate) const RF_CANARY_BACKOFF_COOLDOWN: Duration = Duration::from_secs(1);
/// Continuous clean-RF duration (`4.0 s`, with zero new audio underruns) required before recovery
/// begins stepping the video cap back toward baseline.
pub(crate) const RF_CANARY_CLEAN_HOLD: Duration = Duration::from_secs(4);
/// Cadence (`2.0 s`) between consecutive upward recovery steps once [`RF_CANARY_CLEAN_HOLD`] holds.
pub(crate) const RF_CANARY_RECOVERY_INTERVAL: Duration = Duration::from_secs(2);
/// Upward recovery step (`+2_000 kbps`) per [`RF_CANARY_RECOVERY_INTERVAL`].
pub(crate) const RF_CANARY_RECOVERY_STEP_KBPS: u32 = 2_000;
const RF_CANARY_BACKOFF_NUM: u64 = 80;
const RF_CANARY_BACKOFF_DEN: u64 = 100;

/// One lock-free RF-canary audio observation for a remote `desk://` host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RfCanarySample {
    /// Observed one-way RF queuing excess (`ms`) from `DeskAudioClient`.
    pub(crate) rf_queue_ms: f32,
    /// Cumulative audio playout underrun count (`AudioPlayoutStats::underruns`).
    pub(crate) underruns: u64,
    /// Whether the host's audio receiver is actively receiving and unmuted. When `false`
    /// (muted or closed), the controller takes no backoff action and restores baseline cap.
    pub(crate) audio_active: bool,
}

/// Pure, deterministic per-host P2-3 Receiver-Driven Cross-Lane RF-Canary ABR controller.
///
/// Joins `DeskAudioClient`'s 400 Hz RF queuing canary late inside Stage to cap
/// `RemoteMediaProvider`'s `PairedControlMsg::Configure { max_kbps }` proactively whenever
/// sustained Wi-Fi AP RF bufferbloat threatens low-latency audio — with zero timers, zero
/// sleeps, anti-flap confirmation across consecutive check windows, rate-limited `-20%` backoff
/// down to [`RF_CANARY_FLOOR_KBPS`], and slow clean-RF recovery back to baseline.
#[derive(Clone, Debug)]
pub(crate) struct RfCanaryAbrController {
    baseline_kbps: u32,
    floor_kbps: u32,
    current_cap_kbps: u32,
    last_eval_at: Option<Instant>,
    window_max_rf_ms: f32,
    window_had_underrun: bool,
    last_underruns: Option<u64>,
    last_eval_rf_queue_ms: f32,
    consecutive_high: u32,
    last_backoff_at: Option<Instant>,
    clean_since: Option<Instant>,
    last_recovery_at: Option<Instant>,
}

impl RfCanaryAbrController {
    /// Construct a controller with explicit `(baseline_kbps, floor_kbps)` bounds.
    #[must_use]
    pub(crate) fn new(baseline_kbps: u32, floor_kbps: u32) -> Self {
        let baseline = baseline_kbps.max(1);
        let floor = floor_kbps.clamp(1, baseline);
        Self {
            baseline_kbps: baseline,
            floor_kbps: floor,
            current_cap_kbps: baseline,
            last_eval_at: None,
            window_max_rf_ms: 0.0,
            window_had_underrun: false,
            last_underruns: None,
            last_eval_rf_queue_ms: 0.0,
            consecutive_high: 0,
            last_backoff_at: None,
            clean_since: None,
            last_recovery_at: None,
        }
    }

    /// Construct a controller using Stage's standard `desk://` bounds (`20_000` -> `4_000` kbps).
    #[must_use]
    pub(crate) fn default_desk() -> Self {
        Self::new(RF_CANARY_BASELINE_KBPS, RF_CANARY_FLOOR_KBPS)
    }

    /// Current video bitrate ceiling (`kbps`) owned by this controller.
    #[must_use]
    pub(crate) const fn current_cap_kbps(&self) -> u32 {
        self.current_cap_kbps
    }

    /// Window-peak RF queuing excess (`ms`) evaluated on the most recent decision tick.
    #[must_use]
    pub(crate) const fn last_eval_rf_queue_ms(&self) -> f32 {
        self.last_eval_rf_queue_ms
    }

    fn reset_tracking(&mut self) {
        self.last_eval_at = None;
        self.window_max_rf_ms = 0.0;
        self.window_had_underrun = false;
        self.last_underruns = None;
        self.last_eval_rf_queue_ms = 0.0;
        self.consecutive_high = 0;
        self.last_backoff_at = None;
        self.clean_since = None;
        self.last_recovery_at = None;
    }

    /// Feed one audio RF-canary observation at deterministic timestamp `now`.
    ///
    /// Returns `Some(new_max_kbps)` **only** when the video bitrate ceiling actually transitions
    /// (zero spam on quiet links or unchanged floors/ceilings).
    pub(crate) fn observe(&mut self, sample: RfCanarySample, now: Instant) -> Option<u32> {
        if !sample.audio_active {
            self.reset_tracking();
            if self.current_cap_kbps != self.baseline_kbps {
                self.current_cap_kbps = self.baseline_kbps;
                return Some(self.current_cap_kbps);
            }
            return None;
        }

        let rf_ms = if sample.rf_queue_ms.is_finite() {
            sample.rf_queue_ms.max(0.0)
        } else {
            0.0
        };
        self.window_max_rf_ms = self.window_max_rf_ms.max(rf_ms);

        if let Some(prev_u) = self.last_underruns {
            if sample.underruns > prev_u {
                self.window_had_underrun = true;
            }
        }
        self.last_underruns = Some(sample.underruns);

        if let Some(last_eval) = self.last_eval_at {
            if now.saturating_duration_since(last_eval) < RF_CANARY_EVAL_INTERVAL {
                return None;
            }
        }

        let peak_ms = self.window_max_rf_ms;
        let had_underrun = self.window_had_underrun;
        self.window_max_rf_ms = 0.0;
        self.window_had_underrun = false;
        self.last_eval_at = Some(now);
        self.last_eval_rf_queue_ms = peak_ms;

        if peak_ms >= RF_CANARY_HIGH_QUEUE_MS {
            self.clean_since = None;
            self.last_recovery_at = None;
            self.consecutive_high = self.consecutive_high.saturating_add(1);
            if self.consecutive_high >= RF_CANARY_CONFIRM_CHECKS {
                let cooldown_ok = self.last_backoff_at.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= RF_CANARY_BACKOFF_COOLDOWN
                });
                if cooldown_ok {
                    let next = ((u64::from(self.current_cap_kbps) * RF_CANARY_BACKOFF_NUM)
                        / RF_CANARY_BACKOFF_DEN) as u32;
                    let next = next.max(self.floor_kbps).min(self.baseline_kbps);
                    if next < self.current_cap_kbps {
                        self.current_cap_kbps = next;
                        self.last_backoff_at = Some(now);
                        return Some(next);
                    }
                }
            }
            return None;
        }

        self.consecutive_high = 0;

        if peak_ms < RF_CANARY_CLEAN_QUEUE_MS && !had_underrun {
            let clean_start = *self.clean_since.get_or_insert(now);
            if self.current_cap_kbps < self.baseline_kbps
                && now.saturating_duration_since(clean_start) >= RF_CANARY_CLEAN_HOLD
            {
                let step_ok = self.last_recovery_at.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= RF_CANARY_RECOVERY_INTERVAL
                });
                if step_ok {
                    let next = self
                        .current_cap_kbps
                        .saturating_add(RF_CANARY_RECOVERY_STEP_KBPS)
                        .min(self.baseline_kbps);
                    if next > self.current_cap_kbps {
                        self.current_cap_kbps = next;
                        self.last_recovery_at = Some(now);
                        return Some(next);
                    }
                }
            }
        } else {
            // Hysteresis deadband (`6.0 <= peak_ms < 12.0`) or fresh audio underrun: hold steady
            // and restart the clean-hold timer.
            self.clean_since = None;
            self.last_recovery_at = None;
        }

        None
    }
}

fn parse_data_channel_mode(mode: &str) -> Result<DataChannelMode, String> {
    DataChannelMode::parse(mode.trim())
        .ok_or_else(|| format!("unsupported data.sock channel mode {mode:?}"))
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
        self.desk_rf_abr
            .retain(|host, _| active_hosts.contains(host));
    }

    /// Piggybacked P2-3 receiver-driven cross-lane RF-canary ABR: reads each active host's
    /// `DeskAudioClient` 400 Hz RF queuing excess and updates all open `desk://`
    /// [`RemoteMediaProvider`]s for that host **only** when the computed `max_kbps` cap changes.
    ///
    /// Strictly piggybacked on existing Stage frame wakeups: zero new timers, zero allocations
    /// when no remote desktop session is open, and zero effect while audio is muted or closed.
    pub(super) fn poll_desk_rf_canary_abr(&mut self, now: Instant) {
        if self.desk_audio.is_empty() && self.desk_rf_abr.is_empty() {
            return;
        }

        let mut target_caps: Vec<(String, u32)> = Vec::new();
        for (host, client) in &self.desk_audio {
            let audio_active = !self.desk_audio_muted && !client.is_muted() && !client.is_closed();
            if !audio_active && !self.desk_rf_abr.contains_key(host) {
                let _ = client.take_rf_queue_delay_ms();
                continue;
            }
            let rf_queue_ms = client.take_rf_queue_delay_ms();
            let underruns = client.stats().underruns;
            let sample = RfCanarySample {
                rf_queue_ms,
                underruns,
                audio_active,
            };
            let ctrl = self
                .desk_rf_abr
                .entry(host.clone())
                .or_insert_with(RfCanaryAbrController::default_desk);
            let prev_cap = ctrl.current_cap_kbps();
            if let Some(next_cap) = ctrl.observe(sample, now) {
                let eval_rf_ms = ctrl.last_eval_rf_queue_ms();
                log::info!(
                    "glyph-host: desk RF-canary ABR '{host}' max_kbps {prev_cap} -> {next_cap} \
                     (rf_queue_ms={eval_rf_ms:.1}, underruns={underruns}, audio_active={audio_active})"
                );
            }
            target_caps.push((host.clone(), ctrl.current_cap_kbps()));
        }
        self.desk_rf_abr
            .retain(|host, _| self.desk_audio.contains_key(host));

        if target_caps.is_empty() {
            return;
        }

        for provider in self.providers.values_mut() {
            let HostProvider::RemoteMedia(media) = provider else {
                continue;
            };
            if !media.is_open() {
                continue;
            }
            let is_desk = media.app_id() == "glyph.desk" || media.label().contains("/stage.desk.");
            if !is_desk {
                continue;
            }
            let Some(host) = media.remote_host() else {
                continue;
            };
            if let Some((_, cap_kbps)) = target_caps.iter().find(|(h, _)| h == host) {
                let _ = media.set_max_kbps(*cap_kbps);
            }
        }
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

#[cfg(test)]
mod rf_canary_abr_tests {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use glyph_port::{CompositorMessage, SurfaceProvider as _};
    use glyph_wm::{ConfigureSerial, SurfaceId, WindowConfigure, WindowStateFlags};

    use super::*;
    use crate::media::{read_ctrl_msg, PairedControlMsg, RawBgraCodec, RemoteMediaProvider};

    fn active_sample(rf_queue_ms: f32, underruns: u64) -> RfCanarySample {
        RfCanarySample {
            rf_queue_ms,
            underruns,
            audio_active: true,
        }
    }

    fn inactive_sample(rf_queue_ms: f32, underruns: u64) -> RfCanarySample {
        RfCanarySample {
            rf_queue_ms,
            underruns,
            audio_active: false,
        }
    }

    /// Counterfactual test #1 (anti-flap): a single brief RF spike (such as an isolated 70 ms
    /// `awdl0` off-channel sweep) must NOT prematurely slash video bitrate, even when fed at 60 Hz.
    #[test]
    fn single_brief_rf_spike_does_not_slash_bitrate() {
        let mut ctrl = RfCanaryAbrController::default_desk();
        let t0 = Instant::now();

        // 1.0 s of clean 60 Hz video frames (~16.67 ms cadence).
        for frame in 0..60u64 {
            let now = t0 + Duration::from_millis(frame * 17);
            assert_eq!(ctrl.observe(active_sample(2.0, 0), now), None);
        }

        // Inject one isolated 70 ms `awdl0` spike on a single frame, then return immediately to
        // clean 2.0 ms RF for another 2.0 s.
        let spike_at = t0 + Duration::from_millis(60 * 17);
        assert_eq!(ctrl.observe(active_sample(70.0, 0), spike_at), None);
        for frame in 61..180u64 {
            let now = t0 + Duration::from_millis(frame * 17);
            assert_eq!(
                ctrl.observe(active_sample(2.0, 0), now),
                None,
                "single isolated spike must never reduce bitrate (frame={frame})"
            );
        }
        assert_eq!(ctrl.current_cap_kbps(), RF_CANARY_BASELINE_KBPS);
    }

    /// Counterfactual test #2: sustained `>= 12 ms` RF queuing (including realistic 30 Hz periodic
    /// AP burst spikes alternating with clean frames!) confirms across consecutive check windows,
    /// steps cap smoothly down `-20%` per `1.0 s` cooldown to the `4_000` kbps floor, emits wire
    /// `PairedControlMsg::Configure { max_kbps }` updates ONLY on cap changes, and stops spamming
    /// once floored.
    #[test]
    fn sustained_rf_queue_steps_down_to_floor_and_emits_rate_limited_configure() {
        let (peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let mut peer_ctrl_r = peer_ctrl.try_clone().expect("clone");
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(41),
            410,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            None,
            Arc::new(|| {}),
        )
        .expect("provider");
        provider.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(41),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 1920.0,
                height: 1080.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        assert_eq!(
            read_ctrl_msg(&mut peer_ctrl_r).expect("initial Configure"),
            PairedControlMsg::Configure {
                serial: 1,
                width: 1920,
                height: 1080,
                target_hz: 60,
                max_kbps: RF_CANARY_BASELINE_KBPS,
                scale_pct: 100,
            }
        );

        let mut ctrl = RfCanaryAbrController::default_desk();
        let t0 = Instant::now();
        let mut emitted = Vec::new();

        // Drive 10 seconds at 60 Hz where every other frame sees a 16 ms Wi-Fi AP burst spike
        // (proving the 250 ms check bucket catches periodic AP bufferbloat without being reset by
        // clean intermediate frames, while respecting the 1.0 s backoff cooldown).
        for frame in 0..600u64 {
            let now = t0 + Duration::from_millis(frame * 17);
            let rf_ms = if frame % 2 == 0 { 16.0 } else { 2.0 };
            if let Some(next_cap) = ctrl.observe(active_sample(rf_ms, 0), now) {
                assert!(provider.set_max_kbps(next_cap));
                emitted.push(next_cap);
            }
        }

        let expected = vec![
            16_000,
            12_800,
            10_240,
            8_192,
            6_553,
            5_242,
            4_193,
            RF_CANARY_FLOOR_KBPS,
        ];
        assert_eq!(emitted, expected);
        assert_eq!(ctrl.current_cap_kbps(), RF_CANARY_FLOOR_KBPS);
        assert_eq!(provider.max_kbps(), RF_CANARY_FLOOR_KBPS);

        // Verify the remote host received the exact Configure transition sequence and ZERO extra
        // Configure frames after reaching floor.
        for &kbps in &expected {
            assert_eq!(
                read_ctrl_msg(&mut peer_ctrl_r).expect("Configure step"),
                PairedControlMsg::Configure {
                    serial: 1,
                    width: 1920,
                    height: 1080,
                    target_hz: 60,
                    max_kbps: kbps,
                    scale_pct: 100,
                }
            );
        }
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(
            read_ctrl_msg(&mut peer_ctrl_r).is_err(),
            "controller must emit zero extra Configure messages after hitting floor"
        );
    }

    /// Counterfactual test #3: clean RF (`< 6 ms` continuously for `>= 4.0 s` with zero new audio
    /// underruns) recovers smoothly (`+2_000 kbps` every `2.0 s`) back to baseline `20_000` kbps,
    /// while the `6..12 ms` deadband and new audio underruns hold recovery cleanly.
    #[test]
    fn clean_rf_recovers_slowly_to_baseline_and_deadband_or_underrun_pauses_recovery() {
        let mut ctrl = RfCanaryAbrController::default_desk();
        let t0 = Instant::now();

        // Step down twice (`20_000 -> 16_000 -> 12_800`).
        assert_eq!(ctrl.observe(active_sample(15.0, 0), t0), None);
        assert_eq!(
            ctrl.observe(active_sample(15.0, 0), t0 + Duration::from_millis(250)),
            Some(16_000)
        );
        assert_eq!(
            ctrl.observe(active_sample(15.0, 0), t0 + Duration::from_millis(1_250)),
            Some(12_800)
        );

        // Moderate deadband (`8.0 ms`, between 6 ms and 12 ms) for 6 s: neither backs off nor recovers.
        let mut t = t0 + Duration::from_millis(1_500);
        for _ in 0..24 {
            assert_eq!(ctrl.observe(active_sample(8.0, 0), t), None);
            t += Duration::from_millis(250);
        }
        assert_eq!(ctrl.current_cap_kbps(), 12_800);

        // 3.5 s of clean RF (`3.0 ms`), then 1 new audio underrun: must reset the 4.0 s clean hold!
        let clean_start_1 = t;
        while t < clean_start_1 + Duration::from_millis(3_500) {
            assert_eq!(ctrl.observe(active_sample(3.0, 0), t), None);
            t += Duration::from_millis(250);
        }
        assert_eq!(ctrl.observe(active_sample(3.0, 1), t), None);
        t += Duration::from_millis(250);

        // Next 3.75 s clean (total > 7 s since clean_start_1, but < 4.0 s since underrun!):
        // MUST NOT recover early!
        let clean_start_2 = t;
        while t < clean_start_2 + Duration::from_millis(4_000) {
            assert_eq!(
                ctrl.observe(active_sample(3.0, 1), t),
                None,
                "recovery started before 4.0 s clean hold elapsed after underrun"
            );
            t += Duration::from_millis(250);
        }

        // At exact 4.0 s clean hold, recovery steps smoothly every 2.0 s (`+2_000 kbps`) to baseline.
        let mut recovered = Vec::new();
        for _ in 0..48 {
            if let Some(cap) = ctrl.observe(active_sample(3.0, 1), t) {
                recovered.push(cap);
            }
            t += Duration::from_millis(250);
        }
        assert_eq!(recovered, vec![14_800, 16_800, 18_800, 20_000]);
        assert_eq!(ctrl.current_cap_kbps(), RF_CANARY_BASELINE_KBPS);
    }

    /// Counterfactual test #4: muted or closed audio client leaves video cap untouched at baseline
    /// (zero `Configure` emissions), and muting/closing mid-backoff cleanly restores baseline cap.
    #[test]
    fn muted_or_closed_audio_leaves_cap_at_baseline_and_restores_if_muted_mid_backoff() {
        let mut ctrl = RfCanaryAbrController::default_desk();
        let t0 = Instant::now();

        // Inactive (muted/closed) audio even with high rf_queue_ms leaves baseline untouched.
        for step in 0..20u64 {
            assert_eq!(
                ctrl.observe(
                    inactive_sample(45.0, step),
                    t0 + Duration::from_millis(step * 500)
                ),
                None
            );
        }
        assert_eq!(ctrl.current_cap_kbps(), RF_CANARY_BASELINE_KBPS);

        // Activate audio, drive one backoff step (`20_000 -> 16_000`), then mute/close audio:
        // cap must restore cleanly to `20_000` once and emit zero duplicates afterwards.
        let t1 = t0 + Duration::from_secs(12);
        assert_eq!(ctrl.observe(active_sample(18.0, 0), t1), None);
        assert_eq!(
            ctrl.observe(active_sample(18.0, 0), t1 + Duration::from_millis(250)),
            Some(16_000)
        );
        assert_eq!(
            ctrl.observe(inactive_sample(0.0, 0), t1 + Duration::from_millis(300)),
            Some(RF_CANARY_BASELINE_KBPS)
        );
        assert_eq!(
            ctrl.observe(inactive_sample(30.0, 0), t1 + Duration::from_millis(600)),
            None
        );
        assert_eq!(ctrl.current_cap_kbps(), RF_CANARY_BASELINE_KBPS);
    }

    /// Counterfactual test #5 (StageApp `tick_frame` wiring): verifies the real
    /// `StageApp::tick_frame -> drain_remote_stream_events_with_event_loop -> poll_desk_rf_canary_abr`
    /// path leaves video cap untouched at baseline when the host's `DeskAudioClient` is closed
    /// (tombstone), restores baseline via wire `Configure { max_kbps: 20_000 }` when muted
    /// mid-backoff, and prunes `desk_rf_abr` when the last desktop pane closes.
    #[test]
    fn stage_app_rf_canary_wiring_ignores_closed_or_muted_audio_and_prunes_on_close() {
        let dir = crate::app::control::tests::private_dir("rf-canary-abr");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let (peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let mut peer_ctrl_r = peer_ctrl.try_clone().expect("clone");
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let sid = app.alloc_surface_id();
        let tex_id = app.alloc_texture_id();
        let mut provider = RemoteMediaProvider::from_split_streams(
            sid,
            tex_id,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            Some("workstation desktop".to_owned()),
            app.make_wake_fn(),
        )
        .expect("provider");
        provider.set_remote_host("workstation".to_owned());
        provider.handle_message(CompositorMessage::Configure {
            surface: sid,
            configure: WindowConfigure {
                serial: ConfigureSerial(3),
                width: 1280.0,
                height: 720.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        assert!(matches!(
            read_ctrl_msg(&mut peer_ctrl_r).expect("initial Configure"),
            PairedControlMsg::Configure {
                max_kbps: RF_CANARY_BASELINE_KBPS,
                ..
            }
        ));
        let (_win_id, _) = app
            .register_provider_window(HostProvider::RemoteMedia(Box::new(provider)), None)
            .expect("register desk window");

        // Install a failed/closed `DeskAudioClient` tombstone for `workstation`.
        let closed_client = crate::media::DeskAudioClient::connect_background(
            "workstation".to_owned(),
            false,
            || Err("audio unavailable".to_owned()),
        )
        .expect("spawn tombstone");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !closed_client.is_closed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(closed_client.is_closed());
        app.desk_audio
            .insert("workstation".to_owned(), closed_client);

        // Driving real `StageApp::tick_frame` with a closed audio client must neither allocate an
        // ABR controller nor alter `max_kbps`.
        let t0 = Instant::now();
        let _ = app.tick_frame(t0);
        let _ = app.tick_frame(t0 + Duration::from_secs(1));
        assert!(app.desk_rf_abr.is_empty());
        let HostProvider::RemoteMedia(media) = app.providers.get(&sid).expect("provider") else {
            panic!("expected RemoteMedia");
        };
        assert_eq!(media.max_kbps(), RF_CANARY_BASELINE_KBPS);

        // Drain any layout/visibility control messages produced by `register_provider_window` +
        // initial `tick_frame` before checking the mute-restore Configure wire message.
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        while read_ctrl_msg(&mut peer_ctrl_r).is_ok() {}
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // If an ABR controller was previously active and backed off to 16_000, the next real
        // `StageApp::tick_frame` while muted/closed restores baseline 20_000 AND emits Configure
        // on `ctrl_fd` (fails if `providers.rs` drops the `poll_desk_rf_canary_abr` hook!).
        let mut lowered = RfCanaryAbrController::default_desk();
        assert_eq!(lowered.observe(active_sample(16.0, 0), t0), None);
        assert_eq!(
            lowered.observe(active_sample(16.0, 0), t0 + Duration::from_millis(250)),
            Some(16_000)
        );
        app.desk_rf_abr.insert("workstation".to_owned(), lowered);
        if let Some(HostProvider::RemoteMedia(media)) = app.providers.get_mut(&sid) {
            assert!(media.set_max_kbps(16_000));
        }
        assert!(matches!(
            read_ctrl_msg(&mut peer_ctrl_r).expect("lowered Configure"),
            PairedControlMsg::Configure {
                max_kbps: 16_000,
                ..
            }
        ));

        app.desk_audio_muted = true;
        let _ = app.tick_frame(t0 + Duration::from_millis(1_500));
        assert_eq!(
            app.desk_rf_abr["workstation"].current_cap_kbps(),
            RF_CANARY_BASELINE_KBPS
        );
        let HostProvider::RemoteMedia(media) = app.providers.get(&sid).expect("provider") else {
            panic!("expected RemoteMedia");
        };
        assert_eq!(media.max_kbps(), RF_CANARY_BASELINE_KBPS);
        let mut saw_restore_configure = false;
        for _ in 0..8 {
            match read_ctrl_msg(&mut peer_ctrl_r) {
                Ok(PairedControlMsg::Configure { max_kbps, .. })
                    if max_kbps == RF_CANARY_BASELINE_KBPS =>
                {
                    saw_restore_configure = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(
            saw_restore_configure,
            "StageApp::tick_frame must emit Configure restoring baseline max_kbps=20_000 when muted"
        );

        // Removing the last desk pane for `workstation` prunes both `desk_audio` and `desk_rf_abr`.
        app.providers.remove(&sid);
        app.sync_desk_audio_sessions();
        assert!(app.desk_audio.is_empty());
        assert!(app.desk_rf_abr.is_empty());
    }
}
