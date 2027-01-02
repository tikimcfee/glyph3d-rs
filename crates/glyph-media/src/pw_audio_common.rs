//! Shared Linux PipeWire 48 kHz stereo `F32LE` audio pod & thread-lifecycle helpers
//! (`#[cfg(target_os = "linux")]`) reused by `glyph-media::audio_out` (playback) and
//! `glyph-desk::linux::pw_audio` (sink-monitor capture).

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pipewire as pw;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};

use crate::audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};

/// Serialize the canonical 48 kHz stereo `F32LE` PipeWire `EnumFormat` SPA pod bytes.
///
/// # Errors
/// Returns an error if SPA pod serialization fails.
pub fn build_f32_stereo_audio_pod() -> Result<Vec<u8>, String> {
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
    .map_err(|e| format!("serialize PipeWire audio format pod: {e:?}"))?
    .0
    .into_inner();
    Ok(pod_bytes)
}

/// Active PipeWire mainloop thread handle that signals quit and joins cleanly on [`Self::stop`]
/// or `Drop`.
pub struct PwAudioThreadHandle {
    quit_tx: pw::channel::Sender<()>,
    join: Option<thread::JoinHandle<()>>,
}

impl PwAudioThreadHandle {
    /// Spawn a PipeWire audio thread, waiting up to `startup_timeout` for `run_loop` to report
    /// readiness (`ready_tx.send(Ok(()))`).
    ///
    /// # Errors
    /// Returns an error if spawning fails, `run_loop` returns `Err`, or startup times out.
    pub fn spawn<F>(
        thread_name: &str,
        startup_timeout: Duration,
        run_loop: F,
    ) -> Result<Self, String>
    where
        F: FnOnce(
                pw::channel::Receiver<()>,
                &mpsc::SyncSender<Result<(), String>>,
            ) -> Result<(), String>
            + Send
            + 'static,
    {
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let name_owned = thread_name.to_owned();

        let join = thread::Builder::new()
            .name(name_owned.clone())
            .spawn(move || {
                pw::init();
                if let Err(err) = run_loop(quit_rx, &ready_tx) {
                    let _ = ready_tx.send(Err(err));
                }
            })
            .map_err(|e| format!("spawn PipeWire thread {name_owned}: {e}"))?;

        match ready_rx.recv_timeout(startup_timeout) {
            Ok(Ok(())) => Ok(Self {
                quit_tx,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = quit_tx.send(());
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = quit_tx.send(());
                let _ = join.join();
                Err(format!("timed out starting PipeWire thread {name_owned}"))
            }
        }
    }

    /// Signal the PipeWire mainloop to quit and join the thread synchronously.
    pub fn stop(mut self) {
        let _ = self.quit_tx.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for PwAudioThreadHandle {
    fn drop(&mut self) {
        let _ = self.quit_tx.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Attach `quit_rx` to `mainloop` so sending `()` exits `mainloop.run()` cleanly.
#[must_use]
pub fn attach_quit_handler(
    mainloop: &pw::main_loop::MainLoopRc,
    quit_rx: pw::channel::Receiver<()>,
) -> pw::channel::AttachedReceiver<'_, ()> {
    let loop_weak = mainloop.downgrade();
    quit_rx.attach(mainloop.loop_(), move |()| {
        if let Some(ml) = loop_weak.upgrade() {
            ml.quit();
        }
    })
}
