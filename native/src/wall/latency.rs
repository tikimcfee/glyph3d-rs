//! Keypress-to-glyph latency, as the window sees it (`app.latency`, 2026-11-28).
//!
//! Every key the wall sends to a terminal starts a probe on that terminal:
//! the time it was sent and the terminal's screen generation then. The pump
//! that first takes in a newer screen for it is the echo; the frame drawn
//! after that, and its present, end the probe. One sample has four parts:
//!
//! - `echo`: key sent → the echo's screen taken in by the window (the daemon's
//!   round trip, the program's reply, the session thread's parse and publish,
//!   the wake);
//! - `wait`: echo taken in → the frame that shows it starts drawing;
//! - `draw`: that frame's CPU work, the drawable's acquire included;
//! - `total`: key sent → that frame handed to the compositor.
//!
//! and `stale`, the frames presented between the key and the echo's frame
//! (each one a vsync the echo did not make). What it cannot see is the
//! compositor: a frame handed over at `total` reaches the glass at the next
//! vsync the swap chain gives it, up to one refresh later under `Fifo`.

use std::time::{Duration, Instant};

/// How many samples are kept (the oldest goes first).
const KEEP: usize = 512;

/// A key past this without an echo is dropped: the program did not answer it.
const ECHO_GIVE_UP: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    echo: Duration,
    wait: Duration,
    draw: Duration,
    total: Duration,
    stale: u32,
}

#[derive(Clone, Debug)]
struct Probe {
    id: String,
    generation: u64,
    sent: Instant,
    echoed: Option<Instant>,
    stale: u32,
}

/// The parts of a presented frame [`KeyLatency::phases`] times, in order.
pub const PHASES: [&str; 8] = [
    "frame", "prep", "acquire", "chrome", "render", "ui", "submit", "present",
];

/// The probe and its samples.
#[derive(Debug, Default)]
pub struct KeyLatency {
    /// Per presented frame, each of [`PHASES`] in ms (the last `KEEP`).
    phase_ms: Vec<[f32; 8]>,
    /// Consecutive presented frame intervals (< 100 ms, so idle pauses don't skew it).
    dt_ms: Vec<f32>,
    last_present: Option<Instant>,
    jank_20ms: u64,
    /// Frames that painted the kept egui frame again, and frames that ran it.
    ui_reused: u64,
    ui_ran: u64,
    probe: Option<Probe>,
    drawing: Option<Instant>,
    samples: Vec<Sample>,
    counts: Counts,
}

/// What the probe saw, for a run with no samples to say why.
#[derive(Debug, Default)]
struct Counts {
    keys: u64,
    echoes: u64,
    given_up: u64,
    offscreen: u64,
    presented: u64,
    since: Option<Instant>,
}

impl KeyLatency {
    /// A key was sent to terminal `id` whose screen is at `generation`. A probe
    /// already running keeps going (a burst is measured from its first key).
    pub fn key_sent(&mut self, id: &str, generation: u64, now: Instant) {
        if let Some(p) = &self.probe {
            if now.duration_since(p.sent) < ECHO_GIVE_UP {
                return;
            }
        }
        self.counts.keys += 1;
        self.probe = Some(Probe {
            id: id.to_owned(),
            generation,
            sent: now,
            echoed: None,
            stale: 0,
        });
    }

    /// The window took in what the sessions published; `generation_of` is a
    /// terminal's screen generation now.
    pub fn pumped(&mut self, now: Instant, generation_of: impl Fn(&str) -> Option<u64>) {
        let Some(p) = &mut self.probe else { return };
        if p.echoed.is_some() {
            return;
        }
        if generation_of(&p.id).is_some_and(|g| g != p.generation) {
            p.echoed = Some(now);
            self.counts.echoes += 1;
        } else if now.duration_since(p.sent) >= ECHO_GIVE_UP {
            self.probe = None;
            self.counts.given_up += 1;
        }
    }

    /// A frame starts drawing (after its pump).
    pub fn frame_started(&mut self, now: Instant) {
        self.drawing = Some(now);
    }

    /// The frame that started last was handed to the compositor (`presented`)
    /// or drawn offscreen.
    pub fn frame_done(&mut self, now: Instant, presented: bool) {
        let started = self.drawing.take();
        self.counts.presented += u64::from(presented);
        self.counts.since.get_or_insert(now);
        if !presented {
            self.counts.offscreen += u64::from(self.probe.is_some());
            return;
        }
        if let Some(prev) = self.last_present.replace(now) {
            let dt = now.saturating_duration_since(prev).as_secs_f32() * 1e3;
            if dt < 100.0 {
                if self.dt_ms.len() == KEEP {
                    self.dt_ms.remove(0);
                }
                self.dt_ms.push(dt);
                if dt > 20.0 {
                    self.jank_20ms += 1;
                }
            }
        }
        let Some(p) = &mut self.probe else { return };
        let (Some(echoed), Some(started)) = (p.echoed, started) else {
            p.stale += 1;
            return;
        };
        if started < echoed {
            // Began before the echo was in: this frame cannot show it.
            p.stale += 1;
            return;
        }
        let sample = Sample {
            echo: echoed.duration_since(p.sent),
            wait: started.duration_since(echoed),
            draw: now.duration_since(started),
            total: now.duration_since(p.sent),
            stale: p.stale,
        };
        self.probe = None;
        if self.samples.len() == KEEP {
            self.samples.remove(0);
        }
        self.samples.push(sample);
    }

    /// A presented frame's boundaries: its start, the wall's frame built
    /// (tick and describe), the drawable asked for and had, the chrome laid
    /// out (shapes and labels), the renderer's prepare and record, egui, the
    /// encoder finished and submitted, and the present (or, drawing offscreen
    /// under `GLYPH_WALL_PERF`, the wait for the GPU) done. Feeds [`Self::phases_report`].
    pub fn phases(&mut self, at: &[Instant; 9]) {
        let mut ms = [0.0f32; 8];
        for (i, m) in ms.iter_mut().enumerate() {
            *m = at[i + 1].saturating_duration_since(at[i]).as_secs_f32() * 1e3;
        }
        self.phases_ms(ms);
    }

    /// Record explicit per-phase durations in milliseconds matching [`PHASES`].
    pub fn phases_ms(&mut self, ms: [f32; 8]) {
        if self.phase_ms.len() == KEEP {
            self.phase_ms.remove(0);
        }
        self.phase_ms.push(ms);
    }

    /// Count a frame's egui: painted again from the kept frame, or run.
    pub fn ui(&mut self, reused: bool) {
        if reused {
            self.ui_reused += 1;
        } else {
            self.ui_ran += 1;
        }
    }

    /// `phases n=N frame=p50/p95/max prep=… …` in ms over the kept frames.
    pub fn phases_report(&self) -> String {
        let n = self.phase_ms.len();
        if n == 0 {
            return "phases n=0".to_string();
        }
        let mut out = format!(
            "phases n={n} ui_reused={} ui_ran={} (ms p50/p95/max)",
            self.ui_reused, self.ui_ran
        );
        for (i, name) in PHASES.iter().enumerate() {
            let mut v: Vec<f32> = self.phase_ms.iter().map(|p| p[i]).collect();
            v.sort_by(f32::total_cmp);
            let at = |q: f32| v[((v.len() - 1) as f32 * q).round() as usize];
            out.push_str(&format!(
                " {name}={:.2}/{:.2}/{:.2}",
                at(0.5),
                at(0.95),
                v[n - 1]
            ));
        }
        if !self.dt_ms.is_empty() {
            let mut dt = self.dt_ms.clone();
            dt.sort_by(f32::total_cmp);
            let dn = dt.len();
            let at = |q: f32| dt[((dn - 1) as f32 * q).round() as usize];
            out.push_str(&format!(
                " dt={:.2}/{:.2}/{:.2} jank20={}",
                at(0.5),
                at(0.95),
                dt[dn - 1],
                self.jank_20ms
            ));
        }
        out
    }

    /// Forget every sample.
    pub fn reset(&mut self) {
        self.phase_ms.clear();
        self.dt_ms.clear();
        self.last_present = None;
        self.jank_20ms = 0;
        self.ui_reused = 0;
        self.ui_ran = 0;
        self.samples.clear();
        self.probe = None;
        self.counts = Counts::default();
    }

    /// `latency n=N echo=p50/p95 wait=… draw=… total=… stale=…` in ms, or
    /// `latency n=0` before any key has come back.
    pub fn report(&self) -> String {
        let n = self.samples.len();
        let c = &self.counts;
        let rate = c.since.map_or(0.0, |t| {
            c.presented as f64 / t.elapsed().as_secs_f64().max(1e-3)
        });
        if n == 0 {
            return format!(
                "latency n=0 keys={} echoes={} given_up={} offscreen_frames={} presented={} ({rate:.1}/s)",
                c.keys, c.echoes, c.given_up, c.offscreen, c.presented
            );
        }
        let part = |f: fn(&Sample) -> Duration| {
            let mut v: Vec<f64> = self
                .samples
                .iter()
                .map(|s| f(s).as_secs_f64() * 1e3)
                .collect();
            v.sort_by(f64::total_cmp);
            let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
            format!("{:.2}/{:.2}/{:.2}", at(0.5), at(0.95), v[v.len() - 1])
        };
        let mut stale: Vec<u32> = self.samples.iter().map(|s| s.stale).collect();
        stale.sort_unstable();
        format!(
            "latency n={n} (ms p50/p95/max) echo={} wait={} draw={} total={} stale_frames p50={} max={} presented={} ({rate:.1}/s)",
            part(|s| s.echo),
            part(|s| s.wait),
            part(|s| s.draw),
            part(|s| s.total),
            stale[(n - 1) / 2],
            stale[n - 1],
            c.presented,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_timed_to_the_first_frame_drawn_after_its_echo() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut lat = KeyLatency::default();
        lat.key_sent("t1", 7, t0);
        // A frame drawn at once, before the echo: stale.
        lat.frame_started(ms(1));
        lat.pumped(ms(1), |_| Some(7));
        lat.frame_done(ms(2), true);
        // The echo arrives; the next frame shows it.
        lat.pumped(ms(3), |_| Some(8));
        lat.frame_started(ms(5));
        lat.frame_done(ms(6), true);
        let said = lat.report();
        assert!(
            said.starts_with(
                "latency n=1 (ms p50/p95/max) echo=3.00/3.00/3.00 wait=2.00/2.00/2.00 draw=1.00/1.00/1.00 \
                 total=6.00/6.00/6.00 stale_frames p50=1 max=1 presented=2 "
            ),
            "{said}"
        );
        lat.reset();
        assert!(lat
            .report()
            .starts_with("latency n=0 keys=0 echoes=0 given_up=0 offscreen_frames=0 presented=0 "));
    }

    #[test]
    fn an_unanswered_key_is_given_up() {
        let t0 = Instant::now();
        let mut lat = KeyLatency::default();
        lat.key_sent("t1", 1, t0);
        lat.pumped(t0 + ECHO_GIVE_UP, |_| Some(1));
        lat.frame_started(t0 + ECHO_GIVE_UP);
        lat.frame_done(t0 + ECHO_GIVE_UP, true);
        assert!(lat
            .report()
            .starts_with("latency n=0 keys=1 echoes=0 given_up=1 offscreen_frames=0 presented=1 "));
    }
}
