//! Per-host `stage.desk.rt/v1` ultra-low-latency 2.5 ms Opus audio client for Stage.
//!
//! Spawns ONE background audio session per active remote `desk://` host (even when multiple
//! per-monitor panes are open for that host), running dial, Opus decode + PLC, and OS audio
//! output (`CoreAudio` `AudioUnit` on macOS, `PipeWire` on Linux) strictly off Stage's UI thread.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use agent_dp_wire::{read_data_frame, DataFrame};
use glyph_media::{
    write_ctrl_msg, AudioJitterFeeder, AudioOutputStream, AudioPlayoutBuffer, AudioPlayoutStats,
    DeskRtDatagram, PairedControlMsg, AUDIO_CHANNELS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES,
    AUDIO_SAMPLE_RATE,
};

const AUDIO_CTRL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(target_os = "macos")]
fn boost_audio_thread_qos() {
    extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: Setting the current thread's QoS class to `QOS_CLASS_USER_INTERACTIVE` has no
    // memory preconditions and reduces macOS scheduler wakeup jitter on audio datagrams.
    let _ = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// Live per-host real-time audio receiver (`stage.desk.rt/v1`, RFC 9221 QUIC datagrams).
///
/// Dropping this handle immediately closes the `data.sock` sockets, stops the OS audio stream,
/// and releases all audio hardware handles without blocking Stage's UI thread.
pub struct DeskAudioClient {
    host: String,
    playout: Arc<AudioPlayoutBuffer>,
    ctrl_tx: mpsc::SyncSender<PairedControlMsg>,
    ctl: Arc<Mutex<Option<(UnixStream, UnixStream)>>>,
    shutdown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    _thread: Option<thread::JoinHandle<()>>,
}

impl DeskAudioClient {
    /// Dial `<host>/stage.desk.rt/v1` (`datagram` + `paired_control`) strictly off the UI thread
    /// and begin low-latency Opus playback immediately upon connect.
    ///
    /// # Errors
    /// Returns an error if spawning the background audio thread fails.
    pub fn connect_background<F>(host: String, muted: bool, opener: F) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        let playout = AudioPlayoutBuffer::new();
        playout.set_muted(muted);
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<PairedControlMsg>(32);
        let ctl: Arc<Mutex<Option<(UnixStream, UnixStream)>>> = Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));

        let bg_host = host.clone();
        let bg_playout = Arc::clone(&playout);
        let bg_ctl = Arc::clone(&ctl);
        let bg_shutdown = Arc::clone(&shutdown);
        let bg_closed = Arc::clone(&closed);

        let handle = thread::Builder::new()
            .name(format!("stage-desk-audio-{host}"))
            .spawn(move || {
                #[cfg(target_os = "macos")]
                boost_audio_thread_qos();

                let mut feeder = match AudioJitterFeeder::new(Arc::clone(&bg_playout)) {
                    Ok(f) => f,
                    Err(err) => {
                        log::warn!("glyph-host: desk audio Opus decoder init failed: {err}");
                        bg_closed.store(true, Ordering::Release);
                        return;
                    }
                };
                let (ctrl_fd, data_fd) = match opener() {
                    Ok(pair) => pair,
                    Err(err) => {
                        log::info!(
                            "glyph-host: desk audio {bg_host} unavailable (continuing video-only): {err}"
                        );
                        bg_closed.store(true, Ordering::Release);
                        return;
                    }
                };
                if bg_shutdown.load(Ordering::Acquire) {
                    let _ = ctrl_fd.shutdown(Shutdown::Both);
                    let _ = data_fd.shutdown(Shutdown::Both);
                    bg_closed.store(true, Ordering::Release);
                    return;
                }
                let Ok(mut ctrl_writer) = ctrl_fd.try_clone() else {
                    bg_closed.store(true, Ordering::Release);
                    return;
                };
                let Ok(mut data_reader) = data_fd.try_clone() else {
                    bg_closed.store(true, Ordering::Release);
                    return;
                };
                let _ = ctrl_writer.set_write_timeout(Some(AUDIO_CTRL_WRITE_TIMEOUT));
                let _ = data_reader.set_read_timeout(None);

                {
                    let mut guard = bg_ctl.lock().unwrap_or_else(|e| e.into_inner());
                    if bg_shutdown.load(Ordering::Acquire) {
                        let _ = ctrl_fd.shutdown(Shutdown::Both);
                        let _ = data_fd.shutdown(Shutdown::Both);
                        bg_closed.store(true, Ordering::Release);
                        return;
                    }
                    *guard = Some((ctrl_fd, data_fd));
                }

                let _audio_out =
                    match AudioOutputStream::start(Arc::clone(&bg_playout), "glyph3d-stage") {
                        Ok(out) => out,
                        Err(err) => {
                            log::warn!("glyph-host: desk audio output init failed: {err}");
                            shutdown_ctl(&bg_ctl);
                            bg_closed.store(true, Ordering::Release);
                            return;
                        }
                    };

                // Inform host of initial mute state.
                if bg_playout.is_muted() {
                    let _ = write_ctrl_msg(
                        &mut ctrl_writer,
                        &PairedControlMsg::AudioConfig {
                            enabled: false,
                            sample_rate: AUDIO_SAMPLE_RATE,
                            channels: AUDIO_CHANNELS,
                            frame_ms: AUDIO_FRAME_MS,
                            frame_samples: AUDIO_FRAME_SAMPLES as u16,
                            mute_local: false,
                        },
                    );
                }

                // Dedicated ctrl_fd writer thread (mute toggles & Close).
                let cw_shutdown = Arc::clone(&bg_shutdown);
                let ctrl_join = thread::Builder::new()
                    .name(format!("stage-desk-acw-{bg_host}"))
                    .spawn(move || {
                        while let Ok(msg) = ctrl_rx.recv() {
                            let is_close = matches!(msg, PairedControlMsg::Close);
                            if write_ctrl_msg(&mut ctrl_writer, &msg).is_err()
                                || is_close
                                || cw_shutdown.load(Ordering::Acquire)
                            {
                                break;
                            }
                        }
                    })
                    .ok();

                log::info!(
                    "glyph-host: desk audio connected for '{bg_host}' (2.5 ms stereo Opus)"
                );

                while !bg_shutdown.load(Ordering::Acquire) {
                    match read_data_frame(&mut data_reader) {
                        Ok(DataFrame::Datagram(bytes)) => {
                            if let Ok(DeskRtDatagram::AudioOpus { seq, payload, .. }) =
                                DeskRtDatagram::from_bytes(&bytes)
                            {
                                feeder.on_opus_packet(seq, &payload);
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }

                shutdown_ctl(&bg_ctl);
                bg_closed.store(true, Ordering::Release);
                if let Some(j) = ctrl_join {
                    let _ = j.join();
                }
                log::info!("glyph-host: desk audio closed for '{bg_host}'");
            })
            .map_err(|e| format!("spawn desk audio thread: {e}"))?;

        Ok(Self {
            host,
            playout,
            ctrl_tx,
            ctl,
            shutdown,
            closed,
            _thread: Some(handle),
        })
    }

    /// Host name owned by this audio session.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Toggle local mute and notify the remote host so muted sessions drop to `0 bps`.
    pub fn set_muted(&self, muted: bool) {
        self.playout.set_muted(muted);
        let _ = self.ctrl_tx.try_send(PairedControlMsg::AudioConfig {
            enabled: !muted,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            frame_ms: AUDIO_FRAME_MS,
            frame_samples: AUDIO_FRAME_SAMPLES as u16,
            mute_local: false,
        });
    }

    /// Whether the audio session has terminated.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Snapshot lock-free audio playout stats (underruns, PLC frames, buffer fill).
    #[must_use]
    pub fn stats(&self) -> AudioPlayoutStats {
        self.playout.stats()
    }
}

impl Drop for DeskAudioClient {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.ctrl_tx.try_send(PairedControlMsg::Close);
        shutdown_ctl(&self.ctl);
    }
}

fn shutdown_ctl(ctl: &Mutex<Option<(UnixStream, UnixStream)>>) {
    if let Ok(guard) = ctl.lock() {
        if let Some((ctrl, data)) = guard.as_ref() {
            let _ = ctrl.shutdown(Shutdown::Both);
            let _ = data.shutdown(Shutdown::Both);
        }
    }
}
