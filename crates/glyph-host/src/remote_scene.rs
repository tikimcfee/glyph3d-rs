//! Stage `Scene3DProvider` adapter over [`glyph_media::scene`] (Profile 3A authoritative 3D
//! state streams).
//!
//! All UI-free Profile 3A wire types, confirmed-baseline ring (`StateAuthorityRing`),
//! `CadenceController`, `RemoteSceneClient`, and pure-Rust LZ4 live in [`glyph_media::scene`]
//! and are re-exported here; this module provides [`RemoteSceneBridge`], connecting a split
//! `(ctrl_fd, data_fd)` stream onto Stage's 1-slot overwrite mailbox and `Scene3DProvider`.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use agent_dp_wire::read_data_frame;
pub use glyph_media::scene::{
    lz4_compress_block, lz4_decompress_block, read_scene_ctrl, write_scene_ctrl, CadenceController,
    RemoteSceneClient, SceneControlMsg, SceneNodeTransform, SceneReceiveOutcome,
    SceneStateSnapshot, StateAuthorityRing, StatePacket, DEFAULT_BASELINE_RING_K,
    DEFAULT_MAX_DATAGRAM_PAYLOAD, MAX_BASELINE_RING_K, MAX_SCENE_CTRL_BYTES,
    MAX_STATE_PAYLOAD_BYTES, MIN_BASELINE_RING_K, STATE_DATAGRAM_HEADER_LEN, STATE_FLAG_KEYFRAME,
    STATE_FLAG_LZ4, STATE_STREAM_HEADER_LEN,
};
use glyph_media::transport::{
    spawn_ctrl_writer, CtrlQueuePolicy, CtrlWriterConfig, PriorityCtrlQueue, SplitStreamCtl,
};
use glyph_port::SurfaceInput;

use crate::providers::Scene3DProvider;

/// Bounded write timeout on paired `ctrl_fd` background writer thread.
const SCENE_SOCK_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum queued outbound control messages on `ctrl_fd`.
const SCENE_CTRL_QUEUE_CAP: usize = 256;
/// Maximum queued outbound `SurfaceInput` events on `ctrl_fd`.
const SCENE_INPUT_QUEUE_CAP: usize = 256;

struct SceneCtrlPolicy;

impl CtrlQueuePolicy<SceneControlMsg> for SceneCtrlPolicy {
    fn is_close(msg: &SceneControlMsg) -> bool {
        matches!(msg, SceneControlMsg::Close)
    }

    fn close_msg() -> SceneControlMsg {
        SceneControlMsg::Close
    }

    fn encode_json(msg: &SceneControlMsg) -> serde_json::Result<Vec<u8>> {
        msg.to_json_vec()
    }

    fn enqueue(
        control: &mut VecDeque<SceneControlMsg>,
        input: &mut VecDeque<SceneControlMsg>,
        msg: SceneControlMsg,
    ) {
        match msg {
            SceneControlMsg::Input { event } => {
                if matches!(event, SurfaceInput::PointerMotion { .. }) {
                    if let Some(SceneControlMsg::Input { event: last }) = input.back_mut() {
                        if matches!(last, SurfaceInput::PointerMotion { .. }) {
                            *last = event;
                            return;
                        }
                    }
                }
                if input.len() >= SCENE_INPUT_QUEUE_CAP {
                    if let Some(pos) = input.iter().position(|m| {
                        matches!(
                            m,
                            SceneControlMsg::Input {
                                event: SurfaceInput::PointerMotion { .. }
                            }
                        )
                    }) {
                        input.remove(pos);
                    } else {
                        input.pop_front();
                    }
                }
                input.push_back(SceneControlMsg::Input { event });
            }
            other => {
                if control.len() >= SCENE_CTRL_QUEUE_CAP {
                    let evicted = match &other {
                        SceneControlMsg::AckBaseline { .. } => control
                            .iter()
                            .position(|m| matches!(m, SceneControlMsg::AckBaseline { .. })),
                        SceneControlMsg::RequestBaseline { .. } => control
                            .iter()
                            .position(|m| matches!(m, SceneControlMsg::RequestBaseline { .. })),
                        _ => None,
                    };
                    if let Some(pos) = evicted {
                        control.remove(pos);
                    } else {
                        control.pop_front();
                    }
                }
                control.push_back(other);
            }
        }
    }
}

type SceneCtrlChannel = PriorityCtrlQueue<SceneControlMsg, SceneCtrlPolicy>;

/// Async off-UI-thread bridge connecting split `(ctrl_fd, data_fd)` sockets to Stage's
/// 1-slot overwrite mailbox and `Scene3DProvider` camera/transform updates.
pub struct RemoteSceneBridge {
    mailbox: Arc<Mutex<Option<SceneStateSnapshot>>>,
    latest_nodes: BTreeMap<u32, SceneNodeTransform>,
    ctrl_outbound: Arc<SceneCtrlChannel>,
    ctl: Arc<SplitStreamCtl>,
    _reader: Option<thread::JoinHandle<()>>,
}

impl RemoteSceneBridge {
    /// Spawn background reader & `ctrl_fd` writer threads on `(ctrl_fd, data_fd)` feeding a
    /// 1-slot overwrite mailbox and waking Stage via `wake` whenever a newer authoritative
    /// snapshot arrives.
    ///
    /// # Errors
    /// Returns an error if spawning the session thread fails.
    pub fn from_split_streams(
        ctrl_fd: UnixStream,
        data_fd: UnixStream,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::connect_split_background(wake, move || Ok((ctrl_fd, data_fd)))
    }

    /// Dial a split `(ctrl_fd, data_fd)` pair via `opener` off Stage's UI thread (`I5`) and run
    /// the Profile 3A reader & dedicated `ctrl_fd` writer loops in the background.
    ///
    /// # Errors
    /// Returns an error if spawning the background thread fails.
    pub fn connect_split_background<F>(
        wake: Arc<dyn Fn() + Send + Sync>,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        let mailbox = Arc::new(Mutex::new(None));
        let ctrl_outbound = Arc::new(SceneCtrlChannel::new());
        let ctl = SplitStreamCtl::new();

        let reader_mailbox = Arc::clone(&mailbox);
        let reader_ctrl_out = Arc::clone(&ctrl_outbound);
        let reader_ctl = Arc::clone(&ctl);
        let handle = thread::Builder::new()
            .name("stage-scene-3a".to_owned())
            .spawn(move || {
                let (ctrl_fd, data_fd) = match opener() {
                    Ok(pair) => pair,
                    Err(err) => {
                        log::warn!("glyph-host: Profile 3A scene dial failed: {err}");
                        reader_ctl.mark_closed();
                        reader_ctrl_out.close();
                        wake();
                        return;
                    }
                };
                if reader_ctl.is_shutdown() {
                    let _ = ctrl_fd.shutdown(std::net::Shutdown::Both);
                    let _ = data_fd.shutdown(std::net::Shutdown::Both);
                    return;
                }
                let Ok(ctrl_writer) = ctrl_fd.try_clone() else {
                    log::warn!("glyph-host: clone scene ctrl_fd failed");
                    reader_ctl.mark_closed();
                    reader_ctrl_out.close();
                    wake();
                    return;
                };
                let Ok(mut data_reader) = data_fd.try_clone() else {
                    log::warn!("glyph-host: clone scene data_fd failed");
                    reader_ctl.mark_closed();
                    reader_ctrl_out.close();
                    wake();
                    return;
                };
                let _ = ctrl_writer.set_write_timeout(Some(SCENE_SOCK_WRITE_TIMEOUT));
                let _ = data_reader.set_read_timeout(None);

                if !reader_ctl.install_pair(ctrl_fd, data_fd) {
                    return;
                }

                let ctrl_w_join = spawn_ctrl_writer(
                    CtrlWriterConfig {
                        thread_name: "stage-scene-3a-cw".to_owned(),
                        log_tag: "glyph-host: scene",
                        max_msg_bytes: MAX_SCENE_CTRL_BYTES,
                    },
                    ctrl_writer,
                    Arc::clone(&reader_ctrl_out),
                    Arc::clone(&reader_ctl),
                    || {},
                    Arc::clone(&wake),
                );

                let mut client = RemoteSceneClient::with_mailbox(reader_mailbox);
                loop {
                    let frame = match read_data_frame(&mut data_reader) {
                        Ok(f) => f,
                        Err(_) => {
                            reader_ctl.mark_closed();
                            wake();
                            break;
                        }
                    };
                    match client.on_data_frame(&frame) {
                        Ok(outcome) => {
                            if let Some(ctrl) = outcome.control_msg {
                                let _ = reader_ctrl_out.push(ctrl);
                            }
                            if outcome.snapshot.is_some() {
                                wake();
                            }
                        }
                        Err(err) => {
                            log::warn!("glyph-host: Profile 3A state decode error: {err}");
                        }
                    }
                }

                reader_ctrl_out.close();
                reader_ctl.shutdown_both();
                if let Some(j) = ctrl_w_join {
                    let _ = j.join();
                }
            })
            .map_err(|e| format!("spawn scene state thread: {e}"))?;

        Ok(Self {
            mailbox,
            latest_nodes: BTreeMap::new(),
            ctrl_outbound,
            ctl,
            _reader: Some(handle),
        })
    }

    /// Forward an interactive input event non-blockingly over the reliable paired `ctrl_fd`.
    ///
    /// # Errors
    /// Returns `BrokenPipe` if the control channel has closed.
    pub fn send_input(&self, event: SurfaceInput) -> io::Result<()> {
        if self.ctrl_outbound.push(SceneControlMsg::Input { event }) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "scene ctrl_fd closed",
            ))
        }
    }

    /// Whether the underlying `data_fd` has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.ctl.is_closed()
    }

    /// Drain the 1-slot overwrite mailbox and update local replicated transforms.
    pub fn drain_latest(&mut self) -> Option<SceneStateSnapshot> {
        let snap = self
            .mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        self.latest_nodes = snap.nodes.clone();
        Some(snap)
    }

    /// Drain the 1-slot overwrite mailbox and apply the latest authoritative camera pose directly
    /// onto Stage's `Scene3DProvider`, returning the applied snapshot.
    pub(crate) fn apply_latest_to_scene(
        &mut self,
        scene: &mut Scene3DProvider,
    ) -> Option<SceneStateSnapshot> {
        let snap = self.drain_latest()?;
        scene.set_cam_pose(snap.camera_eye, snap.camera_yaw, snap.camera_pitch);
        Some(snap)
    }

    /// Latest replicated 3D node transforms applied from the authority.
    #[must_use]
    pub fn latest_nodes(&self) -> &BTreeMap<u32, SceneNodeTransform> {
        &self.latest_nodes
    }
}

impl Drop for RemoteSceneBridge {
    fn drop(&mut self) {
        self.ctrl_outbound.close();
        // `SplitStreamCtl` mutex is NEVER held across blocking I/O, so Drop returns immediately.
        self.ctl.request_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::time::{Duration, Instant};

    use agent_dp_wire::write_data_frame;

    use super::*;

    fn sample_snapshot(tick: u32, node_count: u32) -> SceneStateSnapshot {
        let mut nodes = BTreeMap::new();
        for id in 1..=node_count {
            let phase = (tick as f32) * 0.1 + (id as f32);
            nodes.insert(
                id,
                SceneNodeTransform {
                    translation: [phase, id as f32 * 2.0, -5.0],
                    rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                    scale: [1.0, 1.0, 1.0],
                    visible: true,
                    flags: id,
                },
            );
        }
        SceneStateSnapshot {
            tick,
            camera_eye: [tick as f32 * 0.25, 1.5, 12.0],
            camera_yaw: (tick as f32) * 0.02,
            camera_pitch: -0.1,
            nodes,
        }
    }

    #[test]
    fn remote_scene_bridge_1_slot_mailbox_overwrites_stale_ticks_over_split_fds() {
        let (mut ctrl_srv, ctrl_cli) = UnixStream::pair().expect("ctrl pair");
        let (mut data_srv, data_cli) = UnixStream::pair().expect("data pair");
        ctrl_srv
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");

        let woken = Arc::new((StdMutex::new(0usize), Condvar::new()));
        let w_cb = Arc::clone(&woken);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let (m, cv) = &*w_cb;
            *m.lock().expect("wake lock") += 1;
            cv.notify_all();
        });

        let mut bridge = RemoteSceneBridge::from_split_streams(ctrl_cli, data_cli, wake)
            .expect("from_split_streams");
        let mut authority = StateAuthorityRing::new(16);

        let f1 = authority.publish_tick(sample_snapshot(1, 4)).expect("t1");
        write_data_frame(&mut data_srv, &f1).expect("write f1");
        let ack1 = read_scene_ctrl(&mut ctrl_srv).expect("ack1");
        authority.on_control(&ack1);

        let s2 = sample_snapshot(2, 4);
        let f2 = authority.publish_tick(s2).expect("t2");
        write_data_frame(&mut data_srv, &f2).expect("write f2");
        let ack2 = read_scene_ctrl(&mut ctrl_srv).expect("ack2");
        authority.on_control(&ack2);

        let s3 = sample_snapshot(3, 4);
        let f3 = authority.publish_tick(s3.clone()).expect("t3");
        write_data_frame(&mut data_srv, &f3).expect("write f3");
        let ack3 = read_scene_ctrl(&mut ctrl_srv).expect("ack3");
        assert_eq!(
            ack3,
            SceneControlMsg::AckBaseline {
                generation: 1,
                tick: 3
            }
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let (m, cv) = &*woken;
            let mut n = m.lock().expect("lock");
            while *n < 3 {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for scene wake");
                n = cv.wait_timeout(n, rem).expect("cv").0;
            }
        }
        let latest = bridge.drain_latest().expect("latest snapshot");
        assert_eq!(latest, s3);
        assert!(bridge.drain_latest().is_none(), "1-slot mailbox emptied");
        assert_eq!(bridge.latest_nodes().len(), 4);
    }

    #[test]
    fn remote_scene_background_dial_and_drop_never_block_ui_thread() {
        let t0 = Instant::now();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let bridge = RemoteSceneBridge::connect_split_background(Arc::new(|| {}), move || {
            let _ = gate_rx.recv_timeout(Duration::from_secs(2));
            Err("simulated refusal".to_owned())
        })
        .expect("spawn bg scene");
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "connect_split_background must return immediately"
        );
        let _ = gate_tx.send(());
        let drop_t0 = Instant::now();
        drop(bridge);
        assert!(drop_t0.elapsed() < Duration::from_millis(500));
    }
}
