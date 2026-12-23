//! Real-time low-latency stereo 48 kHz `f32` audio output stream pulling directly from
//! [`AudioPlayoutBuffer::read_interleaved_rt`] with zero locks and zero heap allocations in the
//! OS audio callback.
//!
//! - **macOS:** CoreAudio / `AudioToolbox.framework` `AudioUnit` (`kAudioUnitSubType_DefaultOutput`,
//!   hinting a `256`-sample `5.3 ms` IO buffer size).
//! - **Linux:** PipeWire `0.10` low-latency playback stream (`node.latency = 240/48000`, `5.0 ms`).

use std::sync::Arc;

use crate::audio::AudioPlayoutBuffer;

/// Active OS audio playback stream (stops and releases all audio hardware handles on `Drop`).
pub struct AudioOutputStream {
    #[cfg(target_os = "macos")]
    inner: macos_au::MacAudioOutput,
    #[cfg(target_os = "linux")]
    _inner: linux_pw::LinuxAudioOutput,
}

impl AudioOutputStream {
    /// Start low-latency stereo 48 kHz playback pulling from `playout`.
    ///
    /// # Errors
    /// Returns an error if the OS audio backend cannot open the default output device.
    pub fn start(playout: Arc<AudioPlayoutBuffer>, app_name: &str) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            let _ = app_name;
            Ok(Self {
                inner: macos_au::MacAudioOutput::start(playout)?,
            })
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                _inner: linux_pw::LinuxAudioOutput::start(playout, app_name)?,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (playout, app_name);
            Err("AudioOutputStream unsupported on this OS".to_owned())
        }
    }

    /// Measured OS output latency in milliseconds (IO buffer + hardware device latency + safety
    /// offset on macOS; quantum estimate on Linux).
    #[must_use]
    pub fn measured_output_latency_ms(&self) -> f64 {
        #[cfg(target_os = "macos")]
        {
            self.inner.measured_output_latency_ms()
        }
        #[cfg(target_os = "linux")]
        {
            128.0 * 1000.0 / f64::from(crate::audio::AUDIO_SAMPLE_RATE)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            0.0
        }
    }
}

/// Compute how many stereo frames a Linux PipeWire playback callback should write:
/// strictly respects `requested` (`<= max_frames`) when PipeWire supplies a non-zero quantum
/// (preventing excess queue buildup when graph quantum is 128 frames), falling back to one
/// Opus packet only when `requested == 0` (D3).
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub(crate) fn compute_pw_playback_frames(requested: u64, max_frames: usize) -> usize {
    if requested > 0 {
        (requested as usize).min(max_frames)
    } else {
        crate::audio::AUDIO_FRAME_SAMPLES.min(max_frames)
    }
}

#[cfg(target_os = "macos")]
mod macos_au {
    use std::ffi::c_void;
    use std::sync::Arc;

    use crate::audio::{AudioPlayoutBuffer, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};

    const UNIT_TYPE_OUTPUT: u32 = u32::from_be_bytes(*b"auou");
    const UNIT_SUBTYPE_DEFAULT_OUTPUT: u32 = u32::from_be_bytes(*b"def ");
    const UNIT_MANUFACTURER_APPLE: u32 = u32::from_be_bytes(*b"appl");
    const SCOPE_GLOBAL: u32 = 0;
    const SCOPE_INPUT: u32 = 1;
    const PROP_STREAM_FORMAT: u32 = 8;
    const PROP_SET_RENDER_CALLBACK: u32 = 23;
    const PROP_CURRENT_DEVICE: u32 = 2000;
    const FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
    const FLAG_IS_FLOAT: u32 = 1 << 0;
    const FLAG_IS_PACKED: u32 = 1 << 3;
    const DEV_PROP_BUFFER_FRAME_SIZE: u32 = u32::from_be_bytes(*b"fsiz");
    const DEV_PROP_LATENCY: u32 = u32::from_be_bytes(*b"ltnc");
    const DEV_PROP_SAFETY_OFFSET: u32 = u32::from_be_bytes(*b"saft");
    const OBJ_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const OBJ_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
    const OBJ_ELEMENT_MAIN: u32 = 0;

    #[repr(C)]
    struct AudioComponentDescription {
        component_type: u32,
        component_sub_type: u32,
        component_manufacturer: u32,
        component_flags: u32,
        component_flags_mask: u32,
    }

    #[repr(C)]
    struct AudioStreamBasicDescription {
        sample_rate: f64,
        format_id: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct AudioBuffer {
        number_channels: u32,
        data_byte_size: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    struct AudioBufferList {
        number_buffers: u32,
        buffers: [AudioBuffer; 1],
    }

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    type RenderCallbackFn = unsafe extern "C" fn(
        in_ref_con: *mut c_void,
        io_action_flags: *mut u32,
        in_time_stamp: *const c_void,
        in_bus_number: u32,
        in_number_frames: u32,
        io_data: *mut AudioBufferList,
    ) -> i32;

    #[repr(C)]
    struct AURenderCallbackStruct {
        input_proc: Option<RenderCallbackFn>,
        input_proc_ref_con: *mut c_void,
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    extern "C" {
        fn AudioComponentFindNext(
            in_component: *mut c_void,
            in_desc: *const AudioComponentDescription,
        ) -> *mut c_void;
        fn AudioComponentInstanceNew(
            in_component: *mut c_void,
            out_instance: *mut *mut c_void,
        ) -> i32;
        fn AudioComponentInstanceDispose(in_instance: *mut c_void) -> i32;
        fn AudioUnitSetProperty(
            in_unit: *mut c_void,
            in_id: u32,
            in_scope: u32,
            in_element: u32,
            in_data: *const c_void,
            in_data_size: u32,
        ) -> i32;
        fn AudioUnitGetProperty(
            in_unit: *mut c_void,
            in_id: u32,
            in_scope: u32,
            in_element: u32,
            out_data: *mut c_void,
            io_data_size: *mut u32,
        ) -> i32;
        fn AudioUnitInitialize(in_unit: *mut c_void) -> i32;
        fn AudioUnitUninitialize(in_unit: *mut c_void) -> i32;
        fn AudioOutputUnitStart(ci: *mut c_void) -> i32;
        fn AudioOutputUnitStop(ci: *mut c_void) -> i32;
    }

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectGetPropertyData(
            in_object_id: u32,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
        fn AudioObjectSetPropertyData(
            in_object_id: u32,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> i32;
    }

    unsafe extern "C" fn render_callback(
        in_ref_con: *mut c_void,
        _io_action_flags: *mut u32,
        _in_time_stamp: *const c_void,
        _in_bus_number: u32,
        in_number_frames: u32,
        io_data: *mut AudioBufferList,
    ) -> i32 {
        if in_ref_con.is_null() || io_data.is_null() {
            return 0;
        }
        // SAFETY: `in_ref_con` is our live boxed `Arc<AudioPlayoutBuffer>` kept alive until
        // `AudioOutputUnitStop` + `AudioComponentInstanceDispose` complete in `Drop`.
        let playout = unsafe { &*in_ref_con.cast::<AudioPlayoutBuffer>() };
        // SAFETY: CoreAudio guarantees `io_data` points to a valid `AudioBufferList` whose first
        // buffer holds `in_number_frames * 2` interleaved `f32` samples matching our ASBD.
        let abl = unsafe { &mut *io_data };
        if abl.number_buffers == 0 {
            return 0;
        }
        let buf = &mut abl.buffers[0];
        if buf.data.is_null() {
            return 0;
        }
        let expected_floats = (in_number_frames as usize).saturating_mul(2);
        let cap_floats = (buf.data_byte_size as usize) / std::mem::size_of::<f32>();
        let len = expected_floats.min(cap_floats);
        // SAFETY: `buf.data` is valid aligned `f32` buffer storage of length >= `len`.
        let out_slice = unsafe { std::slice::from_raw_parts_mut(buf.data.cast::<f32>(), len) };
        playout.read_interleaved_rt(out_slice);
        0
    }

    pub struct MacAudioOutput {
        unit: *mut c_void,
        /// Raw `Arc::into_raw` pointer passed to `AURenderCallbackStruct::input_proc_ref_con`,
        /// reclaimed strictly AFTER `AudioOutputUnitStop` + `AudioComponentInstanceDispose`.
        ctx_ptr: *const AudioPlayoutBuffer,
        measured_latency_frames: u32,
    }

    // SAFETY: `MacAudioOutput` exclusively owns the CoreAudio `AudioUnit` handle and stops/disposes
    // it synchronously on `Drop`.
    unsafe impl Send for MacAudioOutput {}

    impl MacAudioOutput {
        pub fn measured_output_latency_ms(&self) -> f64 {
            f64::from(self.measured_latency_frames) * 1000.0 / f64::from(AUDIO_SAMPLE_RATE)
        }

        pub fn start(playout: Arc<AudioPlayoutBuffer>) -> Result<Self, String> {
            let desc = AudioComponentDescription {
                component_type: UNIT_TYPE_OUTPUT,
                component_sub_type: UNIT_SUBTYPE_DEFAULT_OUTPUT,
                component_manufacturer: UNIT_MANUFACTURER_APPLE,
                component_flags: 0,
                component_flags_mask: 0,
            };
            // SAFETY: `desc` is a valid stack `AudioComponentDescription`.
            let comp = unsafe { AudioComponentFindNext(std::ptr::null_mut(), &desc) };
            if comp.is_null() {
                return Err("CoreAudio DefaultOutput AudioComponent not found".to_owned());
            }
            let mut unit = std::ptr::null_mut();
            // SAFETY: `comp` is non-null; `unit` receives the newly created AudioUnit instance.
            let st = unsafe { AudioComponentInstanceNew(comp, &mut unit) };
            if st != 0 || unit.is_null() {
                return Err(format!("AudioComponentInstanceNew failed (status={st})"));
            }

            let ch = u32::from(AUDIO_CHANNELS);
            let asbd = AudioStreamBasicDescription {
                sample_rate: f64::from(AUDIO_SAMPLE_RATE),
                format_id: FORMAT_LINEAR_PCM,
                format_flags: FLAG_IS_FLOAT | FLAG_IS_PACKED,
                bytes_per_packet: 4 * ch,
                frames_per_packet: 1,
                bytes_per_frame: 4 * ch,
                channels_per_frame: ch,
                bits_per_channel: 32,
                reserved: 0,
            };
            // SAFETY: setting stream format on input scope element 0 of newly created output unit.
            let st = unsafe {
                AudioUnitSetProperty(
                    unit,
                    PROP_STREAM_FORMAT,
                    SCOPE_INPUT,
                    0,
                    (&raw const asbd).cast(),
                    std::mem::size_of::<AudioStreamBasicDescription>() as u32,
                )
            };
            if st != 0 {
                // SAFETY: dispose on error path.
                unsafe { AudioComponentInstanceDispose(unit) };
                return Err(format!("AudioUnitSetProperty(StreamFormat) failed ({st})"));
            }

            let ctx_ptr = Arc::into_raw(playout);
            let cb = AURenderCallbackStruct {
                input_proc: Some(render_callback),
                input_proc_ref_con: ctx_ptr.cast_mut().cast(),
            };
            // SAFETY: setting render callback with owned `Arc::into_raw` context.
            let st = unsafe {
                AudioUnitSetProperty(
                    unit,
                    PROP_SET_RENDER_CALLBACK,
                    SCOPE_INPUT,
                    0,
                    (&raw const cb).cast(),
                    std::mem::size_of::<AURenderCallbackStruct>() as u32,
                )
            };
            if st != 0 {
                // SAFETY: cleanup on error path before callback can fire.
                unsafe {
                    AudioComponentInstanceDispose(unit);
                    drop(Arc::from_raw(ctx_ptr));
                }
                return Err(format!(
                    "AudioUnitSetProperty(RenderCallback) failed ({st})"
                ));
            }

            // SAFETY: initialize AudioUnit prior to requesting IO buffer size and starting.
            let st = unsafe { AudioUnitInitialize(unit) };
            if st != 0 {
                // SAFETY: cleanup on error path.
                unsafe {
                    AudioComponentInstanceDispose(unit);
                    drop(Arc::from_raw(ctx_ptr));
                }
                return Err(format!("AudioUnitInitialize failed ({st})"));
            }

            // Best-effort hint for 128-sample (2.67 ms) CoreAudio hardware IO buffer size BEFORE
            // starting playback so CoreAudio callbacks fire well under our 10 ms playout target.
            let mut dev_id: u32 = 0;
            let mut dev_sz = std::mem::size_of::<u32>() as u32;
            // SAFETY: querying current output AudioDeviceID from initialized output unit.
            let got_dev = unsafe {
                AudioUnitGetProperty(
                    unit,
                    PROP_CURRENT_DEVICE,
                    SCOPE_GLOBAL,
                    0,
                    (&raw mut dev_id).cast(),
                    &mut dev_sz,
                )
            };
            let mut measured_latency_frames: u32 = 128;
            if got_dev == 0 && dev_id != 0 {
                let query_u32 = |selector: u32, scope: u32| -> u32 {
                    let addr = AudioObjectPropertyAddress {
                        selector,
                        scope,
                        element: OBJ_ELEMENT_MAIN,
                    };
                    let mut val: u32 = 0;
                    let mut sz = std::mem::size_of::<u32>() as u32;
                    // SAFETY: querying CoreAudio u32 property on valid device ID.
                    let rc = unsafe {
                        AudioObjectGetPropertyData(
                            dev_id,
                            &addr,
                            0,
                            std::ptr::null(),
                            &mut sz,
                            (&raw mut val).cast(),
                        )
                    };
                    if rc == 0 {
                        val
                    } else {
                        0
                    }
                };

                let addr = AudioObjectPropertyAddress {
                    selector: DEV_PROP_BUFFER_FRAME_SIZE,
                    scope: OBJ_SCOPE_GLOBAL,
                    element: OBJ_ELEMENT_MAIN,
                };
                let frames: u32 = 128;
                // SAFETY: optional buffer-frame-size hint on valid CoreAudio device ID.
                unsafe {
                    let _ = AudioObjectSetPropertyData(
                        dev_id,
                        &addr,
                        0,
                        std::ptr::null(),
                        std::mem::size_of::<u32>() as u32,
                        (&raw const frames).cast(),
                    );
                }
                let actual_frames = query_u32(DEV_PROP_BUFFER_FRAME_SIZE, OBJ_SCOPE_GLOBAL);
                let dev_lat = query_u32(DEV_PROP_LATENCY, OBJ_SCOPE_OUTPUT);
                let safety_off = query_u32(DEV_PROP_SAFETY_OFFSET, OBJ_SCOPE_OUTPUT);
                let io_frames = if actual_frames > 0 {
                    actual_frames
                } else {
                    128
                };
                measured_latency_frames =
                    io_frames.saturating_add(dev_lat).saturating_add(safety_off);
                log::info!(
                    "glyph-media CoreAudio output latency: io={io_frames}f + dev={dev_lat}f + safety={safety_off}f = {measured_latency_frames}f ({:.2} ms)",
                    f64::from(measured_latency_frames) * 1000.0 / f64::from(AUDIO_SAMPLE_RATE)
                );
            }

            // SAFETY: start real-time playback on initialized AudioUnit.
            let st = unsafe { AudioOutputUnitStart(unit) };
            if st != 0 {
                // SAFETY: uninitialize/dispose before reclaiming `ctx_ptr`.
                unsafe {
                    AudioUnitUninitialize(unit);
                    AudioComponentInstanceDispose(unit);
                    drop(Arc::from_raw(ctx_ptr));
                }
                return Err(format!("AudioOutputUnitStart failed ({st})"));
            }

            Ok(Self {
                unit,
                ctx_ptr,
                measured_latency_frames,
            })
        }
    }

    impl Drop for MacAudioOutput {
        fn drop(&mut self) {
            if !self.unit.is_null() {
                // SAFETY: stop & dispose guarantees CoreAudio will never invoke `render_callback`
                // again before we reclaim `ctx_ptr`.
                unsafe {
                    let _ = AudioOutputUnitStop(self.unit);
                    let _ = AudioUnitUninitialize(self.unit);
                    let _ = AudioComponentInstanceDispose(self.unit);
                }
                self.unit = std::ptr::null_mut();
            }
            if !self.ctx_ptr.is_null() {
                // SAFETY: matches `Arc::into_raw` in `start`, reclaimed strictly after unit dispose.
                unsafe { drop(Arc::from_raw(self.ctx_ptr)) };
                self.ctx_ptr = std::ptr::null();
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_pw {
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::Duration;

    use pipewire as pw;
    use pw::spa;
    use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
    use pw::spa::pod::Pod;
    use pw::stream::{StreamBox, StreamFlags};

    use super::compute_pw_playback_frames;
    use crate::audio::{AudioPlayoutBuffer, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};

    pub struct LinuxAudioOutput {
        quit_tx: pw::channel::Sender<()>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl LinuxAudioOutput {
        pub fn start(playout: Arc<AudioPlayoutBuffer>, app_name: &str) -> Result<Self, String> {
            let (quit_tx, quit_rx) = pw::channel::channel::<()>();
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let app_owned = app_name.to_owned();

            let join = thread::Builder::new()
                .name("glyph-audio-out".to_owned())
                .spawn(move || {
                    pw::init();
                    let res = run_pw_playback(playout, &app_owned, quit_rx, &ready_tx);
                    if let Err(err) = res {
                        let _ = ready_tx.send(Err(err));
                    }
                })
                .map_err(|e| format!("spawn PipeWire playback thread: {e}"))?;

            match ready_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(())) => Ok(Self {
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
                    Err("timed out starting PipeWire audio playback".to_owned())
                }
            }
        }
    }

    impl Drop for LinuxAudioOutput {
        fn drop(&mut self) {
            let _ = self.quit_tx.send(());
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    fn run_pw_playback(
        playout: Arc<AudioPlayoutBuffer>,
        app_name: &str,
        quit_rx: pw::channel::Receiver<()>,
        ready_tx: &mpsc::SyncSender<Result<(), String>>,
    ) -> Result<(), String> {
        let mainloop =
            pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("pw MainLoop::new: {e}"))?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .map_err(|e| format!("pw Context::new: {e}"))?;
        let core = context
            .connect_rc(None)
            .map_err(|e| format!("pw connect default audio daemon: {e}"))?;

        let latency = format!("128/{AUDIO_SAMPLE_RATE}");
        let rate = format!("1/{AUDIO_SAMPLE_RATE}");
        let props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Game",
            *pw::keys::APP_NAME => app_name,
            *pw::keys::NODE_LATENCY => latency.as_str(),
            "node.rate" => rate.as_str(),
        };
        let stream = StreamBox::new(&core, "glyph-desk-audio-out", props)
            .map_err(|e| format!("pw playback Stream::new: {e}"))?;

        let _listener = stream
            .add_local_listener_with_user_data(playout)
            .process(|stream, playout| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buffer.requested();
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                let stride = std::mem::size_of::<f32>() * (AUDIO_CHANNELS as usize);
                let d0 = &mut datas[0];
                let Some(slice) = d0.data() else { return };
                let max_frames = slice.len() / stride;
                let frames = compute_pw_playback_frames(requested, max_frames);
                if frames == 0 {
                    return;
                }
                let byte_len = frames * stride;
                // SAFETY: PipeWire audio F32LE buffer is aligned to at least 4 bytes and valid
                // for `byte_len` bytes (`frames * 2` floats).
                let out_f32 = unsafe {
                    std::slice::from_raw_parts_mut(
                        slice.as_mut_ptr().cast::<f32>(),
                        frames * (AUDIO_CHANNELS as usize),
                    )
                };
                playout.read_interleaved_rt(out_f32);
                let chunk = d0.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = stride as i32;
                *chunk.size_mut() = byte_len as u32;
            })
            .register()
            .map_err(|e| format!("pw playback listener register: {e}"))?;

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
        .map_err(|e| format!("serialize audio format pod: {e:?}"))?
        .0
        .into_inner();
        let mut params = [Pod::from_bytes(&pod_bytes)
            .ok_or_else(|| "invalid PipeWire audio format pod".to_owned())?];

        stream
            .connect(
                spa::utils::Direction::Output,
                None,
                StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
                &mut params,
            )
            .map_err(|e| format!("pw playback connect: {e}"))?;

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
}

#[cfg(test)]
mod tests {
    use super::compute_pw_playback_frames;
    use crate::audio::AUDIO_FRAME_SAMPLES;

    #[test]
    fn pw_playback_respects_128_frame_quantum_and_zero_fallback() {
        assert_eq!(compute_pw_playback_frames(128, 1024), 128);
        assert_eq!(compute_pw_playback_frames(64, 1024), 64);
        assert_eq!(compute_pw_playback_frames(2048, 512), 512);
        assert_eq!(compute_pw_playback_frames(0, 1024), AUDIO_FRAME_SAMPLES);
    }
}
