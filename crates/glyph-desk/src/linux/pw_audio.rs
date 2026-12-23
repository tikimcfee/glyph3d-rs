//! Low-latency 2.5 ms (`120`-sample) PipeWire audio sink-monitor capture for `g3d-desk`.
//!
//! Sets `stream.capture.sink = true` so WirePlumber automatically attaches to the host's live
//! default audio output sink monitor (speakers, headphones, Bluetooth) and follows sink switches
//! seamlessly. Uses `AtomicUsize` for channel count (zero RT_PROCESS data race, D4) and fixed
//! inline `[f32; AUDIO_FRAME_FLOATS]` buffers (zero heap allocation in the RT audio callback).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use glyph_media::{AUDIO_CHANNELS, AUDIO_FRAME_FLOATS, AUDIO_SAMPLE_RATE};
use pipewire as pw;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::pod::Pod;
use pw::stream::{StreamBox, StreamFlags};

/// Active PipeWire desktop audio capture thread (shuts down cleanly on `stop` / `Drop`).
pub struct PwAudioCaptureHandle {
    quit_tx: pw::channel::Sender<()>,
    join: Option<thread::JoinHandle<()>>,
}

impl PwAudioCaptureHandle {
    pub fn stop(mut self) {
        let _ = self.quit_tx.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for PwAudioCaptureHandle {
    fn drop(&mut self) {
        let _ = self.quit_tx.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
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
}

/// Start low-latency PipeWire sink-monitor capture streaming exact 2.5 ms (`240` interleaved `f32`)
/// fixed-size chunks into `tx`. Never allocates or blocks in PipeWire's RT audio callback.
///
/// # Errors
/// Returns an error if the PipeWire audio daemon cannot be connected.
pub fn spawn_pipewire_audio_capture(
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    stop: Arc<AtomicBool>,
) -> Result<PwAudioCaptureHandle, String> {
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let join = thread::Builder::new()
        .name("g3d-desk-pw-audio".to_owned())
        .spawn(move || {
            pw::init();
            if let Err(err) = run_pw_audio_capture(tx, stop, quit_rx, &ready_tx) {
                let _ = ready_tx.send(Err(err));
            }
        })
        .map_err(|e| format!("spawn PipeWire audio capture thread: {e}"))?;

    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok(PwAudioCaptureHandle {
            quit_tx,
            join: Some(join),
        }),
        Ok(Err(err)) => {
            let _ = join.join();
            Err(err)
        }
        Err(_) => {
            let _ = quit_tx.send(());
            let _ = join.join();
            Err("timed out starting PipeWire audio capture".to_owned())
        }
    }
}

fn run_pw_audio_capture(
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    stop: Arc<AtomicBool>,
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
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Game",
        *pw::keys::STREAM_CAPTURE_SINK => "true",
        *pw::keys::APP_NAME => "g3d-desk",
        *pw::keys::NODE_LATENCY => latency.as_str(),
        "node.rate" => rate.as_str(),
    };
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
                    let _ = st.tx.try_send(frame);
                }
            }
        })
        .register()
        .map_err(|e| format!("pw audio capture listener register: {e}"))?;

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(AUDIO_SAMPLE_RATE);
    audio_info.set_channels(u32::from(AUDIO_CHANNELS));
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let pod_bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| format!("serialize audio capture pod: {e:?}"))?
    .0
    .into_inner();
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

    let loop_weak = mainloop.downgrade();
    let _attached = quit_rx.attach(mainloop.loop_(), move |()| {
        if let Some(ml) = loop_weak.upgrade() {
            ml.quit();
        }
    });

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    Ok(())
}
