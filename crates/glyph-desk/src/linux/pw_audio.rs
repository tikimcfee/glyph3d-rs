//! Low-latency 2.5 ms (`120`-sample) PipeWire audio sink-monitor capture for `g3d-desk`.
//!
//! Sets `stream.capture.sink = true` so WirePlumber automatically attaches to the host's live
//! default audio output sink monitor (speakers, headphones, Bluetooth) and follows sink switches
//! seamlessly. Uses `AtomicUsize` for channel count (zero RT_PROCESS data race, D4) and fixed
//! inline `[f32; AUDIO_FRAME_FLOATS]` buffers (zero heap allocation in the RT audio callback).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use glyph_media::pw_audio_common::{
    attach_quit_handler, build_f32_stereo_audio_pod, PwAudioThreadHandle,
};
use glyph_media::{AUDIO_CHANNELS, AUDIO_FRAME_FLOATS, AUDIO_SAMPLE_RATE};
use pipewire as pw;
use pw::spa;
use pw::spa::param::audio::AudioInfoRaw;
use pw::spa::pod::Pod;
use pw::stream::{StreamBox, StreamFlags};

use crate::rt_session::AudioCaptureHandle;

/// Active PipeWire desktop audio capture thread (shuts down cleanly on `stop` / `Drop`).
pub struct PwAudioCaptureHandle {
    inner: PwAudioThreadHandle,
}

impl AudioCaptureHandle for PwAudioCaptureHandle {
    fn stop(self: Box<Self>) {
        self.inner.stop();
    }
}

/// Fixed-capacity inline accumulator (`8 * 240 = 1920` floats) so the `RT_PROCESS` callback
/// performs **zero heap allocations**.
const ACC_CAP: usize = AUDIO_FRAME_FLOATS * 8;

struct CaptureState {
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    acc: Box<[f32; ACC_CAP]>,
    acc_len: usize,
    stop: Arc<AtomicBool>,
    /// Shared atomically between mainloop `param_changed` and RT `process` (fixes D4 data race).
    channels: Arc<AtomicUsize>,
    /// RT-safe count of captured 2.5 ms PCM frames dropped when the encoder channel is full.
    dropped_frames: Arc<AtomicU64>,
}

impl Drop for CaptureState {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.try_send([0.0f32; AUDIO_FRAME_FLOATS]);
    }
}

/// Non-blocking RT-safe handoff from PipeWire's audio callback into the Opus encoder channel.
///
/// Increments `dropped_frames` (`Ordering::Relaxed`) on `Full` so capture backpressure is never
/// silently lost, while ignoring `Disconnected` during normal teardown.
fn try_send_pcm_frame(
    tx: &mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    frame: [f32; AUDIO_FRAME_FLOATS],
    dropped_frames: &AtomicU64,
) {
    if let Err(mpsc::TrySendError::Full(_)) = tx.try_send(frame) {
        dropped_frames.fetch_add(1, Ordering::Relaxed);
    }
}

/// Client-scoped PipeWire virtual null audio sink (`support.null-audio-sink`,
/// `object.linger = false`) that isolates a launched app's audio from the host's physical speakers
/// and disappears automatically when dropped or when the worker process exits.
pub struct IsolatedNullSink {
    sink_name: String,
    inner: PwAudioThreadHandle,
}

impl IsolatedNullSink {
    /// Create a new virtual null sink named `sink_name` on the live PipeWire daemon and wait
    /// until the server acknowledges its creation (`core.sync`).
    ///
    /// # Errors
    /// Returns an error if PipeWire is unreachable or rejects `adapter` / `support.null-audio-sink`.
    pub fn create(sink_name: String, description: String) -> Result<Self, String> {
        let name_for_thread = sink_name.clone();
        let inner = PwAudioThreadHandle::spawn(
            "g3d-app-null-sink",
            Duration::from_secs(3),
            move |quit_rx, ready_tx| {
                run_isolated_null_sink(&name_for_thread, &description, quit_rx, ready_tx)
            },
        )?;
        Ok(Self { sink_name, inner })
    }

    /// PipeWire `node.name` / PulseAudio `PULSE_SINK` identifier for this isolated sink.
    #[must_use]
    pub fn sink_name(&self) -> &str {
        &self.sink_name
    }

    /// Tear down the virtual null sink cleanly.
    pub fn stop(self) {
        self.inner.stop();
    }
}

fn run_isolated_null_sink(
    sink_name: &str,
    description: &str,
    quit_rx: pw::channel::Receiver<()>,
    ready_tx: &mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| format!("pw MainLoop::new (null-sink): {e}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| format!("pw Context::new (null-sink): {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("pw connect (null-sink): {e}"))?;

    let props = pw::properties::properties! {
        "factory.name" => "support.null-audio-sink",
        "node.name" => sink_name,
        "node.description" => description,
        "media.class" => "Audio/Sink",
        "audio.channels" => "2",
        "audio.position" => "[ FL FR ]",
        "audio.rate" => "48000",
        "monitor.channel-volumes" => "true",
        "object.linger" => "false",
    };
    let _sink_node: pw::node::Node = core
        .create_object("adapter", &props)
        .map_err(|e| format!("pw create null-audio-sink {sink_name:?}: {e}"))?;

    // Wait for PipeWire round-trip (`core.sync`) before reporting ready so the sink is visible to
    // child apps (`PULSE_SINK` / `PIPEWIRE_NODE`) and capture streams immediately.
    let sync_seq = core
        .sync(0)
        .map_err(|e| format!("pw core.sync (null-sink): {e}"))?;
    let ready_tx_done = ready_tx.clone();
    let ready_tx_err = ready_tx.clone();
    let loop_weak_err = mainloop.downgrade();
    let sink_label = sink_name.to_owned();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == sync_seq {
                let _ = ready_tx_done.try_send(Ok(()));
            }
        })
        .error(move |id, _seq, res, msg| {
            // Report errors on ANY PipeWire object (core or adapter proxy) and quit the mainloop
            // immediately so `PwAudioThreadHandle::spawn` never hangs waiting to join (R2).
            let _ = ready_tx_err.try_send(Err(format!(
                "pw null-sink {sink_label:?} object {id} error {res}: {msg}"
            )));
            if let Some(ml) = loop_weak_err.upgrade() {
                ml.quit();
            }
        })
        .register();

    let _attached = attach_quit_handler(&mainloop, quit_rx);
    mainloop.run();
    Ok(())
}

/// Like `spawn_pipewire_audio_capture_target(None, ...)` — captures the default PipeWire sink
/// monitor or a specific sink monitor (`target.object = sink_name`, e.g. [`IsolatedNullSink`]).
///
/// # Errors
/// Returns an error if the PipeWire audio daemon cannot be connected.
pub fn spawn_pipewire_audio_capture_target(
    target_sink: Option<String>,
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    stop: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
) -> Result<PwAudioCaptureHandle, String> {
    let inner = PwAudioThreadHandle::spawn(
        "g3d-desk-pw-audio",
        Duration::from_secs(3),
        move |quit_rx, ready_tx| {
            run_pw_audio_capture(
                target_sink.as_deref(),
                tx,
                stop,
                dropped_frames,
                quit_rx,
                ready_tx,
            )
        },
    )?;
    Ok(PwAudioCaptureHandle { inner })
}

fn run_pw_audio_capture(
    target_sink: Option<&str>,
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    stop: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    quit_rx: pw::channel::Receiver<()>,
    ready_tx: &mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| format!("pw MainLoop::new (audio): {e}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| format!("pw Context::new (audio): {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("pw connect (audio): {e}"))?;

    // Request 128/48000 (2.67 ms) to align directly with PipeWire's power-of-two hardware quantum
    // and avoid wireplumber Communication role ducking (J3).
    let latency = format!("128/{AUDIO_SAMPLE_RATE}");
    let rate = format!("1/{AUDIO_SAMPLE_RATE}");
    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Game",
        *pw::keys::STREAM_CAPTURE_SINK => "true",
        *pw::keys::APP_NAME => "g3d-desk",
        *pw::keys::NODE_LATENCY => latency.as_str(),
        "node.rate" => rate.as_str(),
    };
    if let Some(sink) = target_sink {
        props.insert(*pw::keys::TARGET_OBJECT, sink);
        // Never silently re-route to physical desktop speakers if the isolated sink goes away.
        props.insert(*pw::keys::NODE_DONT_RECONNECT, "true");
    }
    let stream = StreamBox::new(&core, "g3d-desk-audio-cap", props)
        .map_err(|e| format!("pw audio Stream::new: {e}"))?;

    let channels_atomic = Arc::new(AtomicUsize::new(usize::from(AUDIO_CHANNELS)));
    let channels_param = Arc::clone(&channels_atomic);
    let state = CaptureState {
        tx,
        acc: Box::new([0.0f32; ACC_CAP]),
        acc_len: 0,
        stop,
        channels: channels_atomic,
        dropped_frames,
    };

    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, _, old, new| {
            log::info!("g3d-desk PipeWire audio capture: {old:?} -> {new:?}");
        })
        .param_changed(move |_, _, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut info = AudioInfoRaw::new();
            if info.parse(param).is_ok() {
                let ch = (info.channels() as usize).clamp(1, 8);
                channels_param.store(ch, Ordering::Release);
                log::info!(
                    "g3d-desk PipeWire audio format: {:?} {} Hz {} ch",
                    info.format(),
                    info.rate(),
                    ch
                );
            }
        })
        .process(|stream, st| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if st.stop.load(Ordering::Relaxed) {
                return;
            }
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let d0 = &mut datas[0];
            let chunk = d0.chunk();
            let offset = chunk.offset() as usize;
            let size = chunk.size() as usize;
            let Some(raw) = d0.data() else { return };
            if size < 4 || offset.saturating_add(size) > raw.len() {
                return;
            }
            let slice = &raw[offset..offset + size];
            let n_floats = slice.len() / 4;
            let ch = st.channels.load(Ordering::Acquire).max(1);
            let n_frames = n_floats / ch;

            for f in 0..n_frames {
                let base = f * ch * 4;
                let sample_at = |c: usize| -> f32 {
                    let off = base + c * 4;
                    f32::from_le_bytes(slice[off..off + 4].try_into().unwrap_or([0; 4]))
                };
                let (l, r) = match ch {
                    1 => {
                        let m = sample_at(0);
                        (m, m)
                    }
                    2 => (sample_at(0), sample_at(1)),
                    // 5.1 / 7.1 surround: fold center (ch 2) and rear L/R (ch 4/5) cleanly into stereo.
                    6..=8 => {
                        let fc = sample_at(2) * 0.707;
                        let rl = sample_at(4) * 0.5;
                        let rr = sample_at(5) * 0.5;
                        (
                            (sample_at(0) + fc + rl).clamp(-1.0, 1.0),
                            (sample_at(1) + fc + rr).clamp(-1.0, 1.0),
                        )
                    }
                    _ => (sample_at(0), sample_at(1)),
                };

                if st.acc_len + 2 > ACC_CAP {
                    // Drop oldest frame if somehow overflowing (never grow heap!).
                    st.acc.copy_within(AUDIO_FRAME_FLOATS..st.acc_len, 0);
                    st.acc_len -= AUDIO_FRAME_FLOATS;
                    st.dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
                st.acc[st.acc_len] = l;
                st.acc[st.acc_len + 1] = r;
                st.acc_len += 2;

                if st.acc_len >= AUDIO_FRAME_FLOATS {
                    let mut frame = [0.0f32; AUDIO_FRAME_FLOATS];
                    frame.copy_from_slice(&st.acc[..AUDIO_FRAME_FLOATS]);
                    st.acc.copy_within(AUDIO_FRAME_FLOATS..st.acc_len, 0);
                    st.acc_len -= AUDIO_FRAME_FLOATS;
                    // Non-blocking send so we NEVER stall PipeWire's RT audio thread.
                    try_send_pcm_frame(&st.tx, frame, &st.dropped_frames);
                }
            }
        })
        .register()
        .map_err(|e| format!("pw audio capture listener register: {e}"))?;

    let pod_bytes = build_f32_stereo_audio_pod()?;
    let mut params = [Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| "invalid PipeWire audio capture pod".to_owned())?];

    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(|e| format!("pw audio capture connect: {e}"))?;

    let _attached = attach_quit_handler(&mainloop, quit_rx);

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_send_pcm_frame_counts_full_channel_drops_and_ignores_disconnect() {
        let (tx, rx) = mpsc::sync_channel::<[f32; AUDIO_FRAME_FLOATS]>(2);
        let dropped = AtomicU64::new(0);
        let frame = [0.25f32; AUDIO_FRAME_FLOATS];

        // First two sends fit in the bounded channel with zero drops.
        try_send_pcm_frame(&tx, frame, &dropped);
        try_send_pcm_frame(&tx, frame, &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        // Next three sends overflow the full channel and increment the drop counter.
        try_send_pcm_frame(&tx, frame, &dropped);
        try_send_pcm_frame(&tx, frame, &dropped);
        try_send_pcm_frame(&tx, frame, &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 3);

        // Once the receiver disconnects on shutdown, sends must not be miscounted as drops.
        drop(rx);
        try_send_pcm_frame(&tx, frame, &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 3);
    }
}
