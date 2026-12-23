//! UI-free per-host `stage.desk.rt/v1` ultra-low-latency 2.5 ms Opus audio client.
//!
//! Reusable by desktop Stage (`glyph-host`), `tinytab/stage`, and standalone diagnostics. Spawns
//! ONE background audio session per active remote `desk://` host, running dial, Opus decode +
//! immediate PLC, and OS audio output (`CoreAudio` `AudioUnit` on macOS, `PipeWire` on Linux)
//! strictly off any UI thread.

use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use agent_dp_wire::{read_data_frame, DataFrame};

use crate::audio::{
    boost_audio_thread_qos, AudioJitterFeeder, AudioPlayoutBuffer, AudioPlayoutStats,
    AUDIO_CHANNELS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE,
};
use crate::audio_out::AudioOutputStream;
use crate::transport::SplitStreamCtl;
use crate::wire::{write_ctrl_msg, DeskRtDatagram, PairedControlMsg};

const AUDIO_CTRL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Live per-host real-time audio receiver (`stage.desk.rt/v1`, RFC 9221 QUIC datagrams).
///
/// Dropping this handle immediately closes the `data.sock` sockets, stops the OS audio stream,
/// and releases all audio hardware handles without blocking the caller's thread.
pub struct DeskAudioClient {
    host: String,
    playout: Arc<AudioPlayoutBuffer>,
    ctrl_tx: mpsc::SyncSender<PairedControlMsg>,
    ctl: Arc<SplitStreamCtl>,
    _thread: Option<thread::JoinHandle<()>>,
}

impl DeskAudioClient {
    /// Dial `<host>/stage.desk.rt/v1` (`datagram` + `paired_control`) strictly off the UI thread
    /// and begin low-latency Opus playback immediately upon connect using `"glyph3d-stage"` as
    /// the OS audio client name.
    ///
    /// # Errors
    /// Returns an error if spawning the background audio thread fails.
    pub fn connect_background<F>(host: String, muted: bool, opener: F) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        Self::connect_background_with_app(host, "glyph3d-stage", muted, opener)
    }

    /// Like [`Self::connect_background`], specifying a custom OS audio application name.
    ///
    /// # Errors
    /// Returns an error if spawning the background audio thread fails.
    pub fn connect_background_with_app<F>(
        host: String,
        app_name: &str,
        muted: bool,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        let playout = AudioPlayoutBuffer::new();
        playout.set_muted(muted);
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<PairedControlMsg>(32);
        let ctl = SplitStreamCtl::new();

        let bg_host = host.clone();
        let bg_app = app_name.to_owned();
        let bg_playout = Arc::clone(&playout);
        let bg_ctl = Arc::clone(&ctl);

        let handle = thread::Builder::new()
            .name(format!("stage-desk-audio-{host}"))
            .spawn(move || {
                boost_audio_thread_qos();

                let mut feeder = match AudioJitterFeeder::new(Arc::clone(&bg_playout)) {
                    Ok(f) => f,
                    Err(err) => {
                        log::warn!("glyph-media: desk audio Opus decoder init failed: {err}");
                        bg_ctl.mark_closed();
                        return;
                    }
                };
                let (ctrl_fd, data_fd) = match opener() {
                    Ok(pair) => pair,
                    Err(err) => {
                        log::info!(
                            "glyph-media: desk audio {bg_host} unavailable (continuing video-only): {err}"
                        );
                        bg_ctl.mark_closed();
                        return;
                    }
                };
                if bg_ctl.is_shutdown() {
                    let _ = ctrl_fd.shutdown(std::net::Shutdown::Both);
                    let _ = data_fd.shutdown(std::net::Shutdown::Both);
                    bg_ctl.mark_closed();
                    return;
                }
                let Ok(mut ctrl_writer) = ctrl_fd.try_clone() else {
                    bg_ctl.mark_closed();
                    return;
                };
                let Ok(mut data_reader) = data_fd.try_clone() else {
                    bg_ctl.mark_closed();
                    return;
                };
                let _ = ctrl_writer.set_write_timeout(Some(AUDIO_CTRL_WRITE_TIMEOUT));
                let _ = data_reader.set_read_timeout(None);

                if !bg_ctl.install_pair(ctrl_fd, data_fd) {
                    bg_ctl.mark_closed();
                    return;
                }

                let _audio_out =
                    match AudioOutputStream::start(Arc::clone(&bg_playout), &bg_app) {
                        Ok(out) => out,
                        Err(err) => {
                            log::warn!("glyph-media: desk audio output init failed: {err}");
                            bg_ctl.mark_closed_and_shutdown();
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
                let cw_ctl = Arc::clone(&bg_ctl);
                let ctrl_join = thread::Builder::new()
                    .name(format!("stage-desk-acw-{bg_host}"))
                    .spawn(move || {
                        while let Ok(msg) = ctrl_rx.recv() {
                            let is_close = matches!(msg, PairedControlMsg::Close);
                            if write_ctrl_msg(&mut ctrl_writer, &msg).is_err()
                                || is_close
                                || cw_ctl.is_shutdown()
                            {
                                break;
                            }
                        }
                    })
                    .ok();

                log::info!(
                    "glyph-media: desk audio connected for '{bg_host}' (2.5 ms stereo Opus)"
                );

                while !bg_ctl.is_shutdown() {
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

                bg_ctl.mark_closed_and_shutdown();
                if let Some(j) = ctrl_join {
                    let _ = j.join();
                }
                log::info!("glyph-media: desk audio closed for '{bg_host}'");
            })
            .map_err(|e| format!("spawn desk audio thread: {e}"))?;

        Ok(Self {
            host,
            playout,
            ctrl_tx,
            ctl,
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
        self.ctl.is_closed()
    }

    /// Snapshot lock-free audio playout stats (underruns, PLC frames, buffer fill).
    #[must_use]
    pub fn stats(&self) -> AudioPlayoutStats {
        self.playout.stats()
    }
}

impl Drop for DeskAudioClient {
    fn drop(&mut self) {
        self.ctl.request_shutdown();
        let _ = self.ctrl_tx.try_send(PairedControlMsg::Close);
    }
}
