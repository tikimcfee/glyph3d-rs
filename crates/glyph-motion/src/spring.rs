//! Closed-form analytical damped harmonic oscillator across all damping regimes.
//!
//! A [`Segment`] represents one stretch of motion leaving `(x0, v0)` toward `target`. [`pose`] is
//! a pure function of elapsed time `t`, so frames never accumulate integrator drift and any `t`
//! can be sampled in any order. Mid-flight changes call [`retarget_at`] (or [`Value::retarget`]),
//! conserving exact position and velocity across the transition.
//!
//! Across `(SETTLE_TAPER_START, MAX_SETTLE)` (`3.0..4.0` s), a C2 quintic envelope tapers residual
//! motion smoothly to `(target, 0.0)` with zero position, slope, and curvature discontinuity, so
//! even `bounce = 0.999` springs land cleanly at `MAX_SETTLE` without a visible snap.

/// Full circle in radians (`2π`), matching the `omega = TAU / duration` spring convention.
pub const TAU: f32 = std::f32::consts::TAU;

/// Maximum accepted spring duration in seconds.
const MAX_DURATION: f32 = 1.0e6;

/// Start of the C2 quintic settle taper window (`3.0..4.0` s) before [`MAX_SETTLE`].
const SETTLE_TAPER_START: f32 = 3.0;

/// Longest time any [`Segment`] may take to settle, in seconds.
///
/// Extreme bounce/damping settings and tiny residual tolerances taper smoothly to rest by this
/// horizon instead of ringing indefinitely or popping discontinuously.
pub const MAX_SETTLE: f32 = 4.0;

/// `1 - 2^-24`: conservative lower scale accounting for `f32` round-down of `w * u`.
const W_LO_SCALE: f64 = 0.999_999_940_395_355_2;
/// `1 + 2^-20`: conservative upper pad accounting for `f32` `exp` and `f64` rounding.
const EXP_UPPER_PAD: f64 = 1.000_000_953_674_316_4;
/// `2^-148` (2 subnormal `f32` ULPs) for additive subnormal exponential error.
const SUB_EXP_PAD: f64 = 2.802_596_928_649_634e-45;
/// `exp(-105) < 0.18 * 2^-149` flushes cleanly to `0.0` in `f32`.
const EXP_ZERO_CUTOFF: f64 = 105.0;

/// Designer-parameterized spring: settles in roughly `duration` seconds; `bounce == 0.0` is
/// critically damped (no overshoot), `bounce > 0.0` is underdamped, `bounce < 0.0` is overdamped.
///
/// `duration` is clamped to `[0.01, 1.0e6]` by [`omega`] (non-finite maps to `0.01` there, while
/// [`segment`] and [`sample`] treat non-finite `duration` as an immediate snap to [`Form::Rest`]).
/// `bounce` is clamped to `[-0.999, 0.999]` (NaN maps to `0.0`), `omega = 2π / duration`, and
/// `zeta = 1 - bounce` for `bounce >= 0` or `1 / (1 + bounce)` for `bounce < 0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub duration: f32,
    pub bounce: f32,
}

impl Spring {
    /// Construct a spring from `duration` (seconds) and `bounce` (`-0.999..=0.999`).
    #[must_use]
    pub const fn new(duration: f32, bounce: f32) -> Self {
        Self { duration, bounce }
    }

    /// Natural angular frequency `ω = 2π / clamped_duration`.
    #[inline]
    #[must_use]
    pub fn omega(self) -> f32 {
        omega(self)
    }

    /// Damping ratio `ζ`.
    #[inline]
    #[must_use]
    pub fn zeta(self) -> f32 {
        zeta(self)
    }

    /// Same duration with zero bounce (critically damped).
    #[inline]
    #[must_use]
    pub const fn flat(self) -> Self {
        flat(self)
    }

    /// Build a closed-form [`Segment`] leaving `(x0, v0)` toward `target`.
    #[inline]
    #[must_use]
    pub fn segment(self, x0: f32, v0: f32, target: f32) -> Segment {
        segment(self, x0, v0, target)
    }

    /// Evaluate the exact [`Pose`] `t` seconds after leaving `(x0, v0)` toward `target`.
    #[inline]
    #[must_use]
    pub fn sample(self, x0: f32, v0: f32, target: f32, t: f32) -> Pose {
        sample(self, x0, v0, target, t)
    }

    /// Envelope upper bound (seconds) for a unit step `0 -> 1` from rest to stay within `eps`
    /// in position and `10 * eps` in speed.
    #[inline]
    #[must_use]
    pub fn settling(self, eps: f32) -> f32 {
        settling(self, eps)
    }
}

/// A named motion token pairing an entry spring with a typically brisker exit spring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Token {
    pub enter: Spring,
    pub exit: Spring,
}

impl Token {
    /// Construct a motion token from `enter` and `exit` springs.
    #[must_use]
    pub const fn new(enter: Spring, exit: Spring) -> Self {
        Self { enter, exit }
    }
}

/// Position `x` and velocity `v` (units per second) along a spring trajectory.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub x: f32,
    pub v: f32,
}

/// Closed-form offset solution of a [`Segment`] in elapsed seconds `t`, one variant per regime.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Form {
    /// Already at the target with zero velocity.
    Rest,
    /// Underdamped: `e^(-decay * t) * (x_cos cos(omega t) + x_sin sin(omega t))`.
    Under {
        decay: f32,
        omega: f32,
        x_cos: f32,
        x_sin: f32,
        v_cos: f32,
        v_sin: f32,
    },
    /// Critically damped: `(x_const + x_lin * t) * e^(-decay * t)`.
    Critical {
        decay: f32,
        x_const: f32,
        x_lin: f32,
        v_const: f32,
        v_lin: f32,
    },
    /// Overdamped: `x_slow * e^(slow * t) + x_fast * e^(fast * t)` with `fast < slow < 0`.
    Over {
        slow: f32,
        fast: f32,
        x_slow: f32,
        x_fast: f32,
    },
}

/// One pre-solved spring segment leaving `(x0, v0)` toward `target`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Segment {
    pub target: f32,
    pub x0: f32,
    pub v0: f32,
    pub form: Form,
}

impl Segment {
    /// Sample exact position and velocity `t` seconds into this segment.
    #[inline]
    #[must_use]
    pub fn pose(self, t: f32) -> Pose {
        pose(self, t)
    }

    /// Create a new segment toward `target` from this segment's exact pose at `t`.
    #[inline]
    #[must_use]
    pub fn retarget_at(self, spring: Spring, t: f32, target: f32) -> Self {
        retarget_at(spring, self, t, target)
    }

    /// Envelope upper bound (seconds) after which `|x - target| <= ep` and `|v| <= ev` forever.
    #[inline]
    #[must_use]
    pub fn settle_within(self, ep: f32, ev: f32) -> f32 {
        settle_within(self, ep, ev)
    }

    /// [`Self::settle_within`] with `ep = eps` and `ev = 10.0 * eps`.
    #[inline]
    #[must_use]
    pub fn settle_after(self, eps: f32) -> f32 {
        settle_after(self, eps)
    }
}

/// Stateful sprung scalar holding drawn position `x`, velocity `v`, and target `to`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Value {
    pub x: f32,
    pub v: f32,
    pub to: f32,
}

impl Value {
    /// Create a value at rest at `x` (non-finite inputs map to `0.0`).
    #[inline]
    #[must_use]
    pub fn rest(x: f32) -> Self {
        rest(x)
    }

    /// Retarget toward `to` while preserving current `(x, v)` exactly.
    #[inline]
    pub fn retarget(&mut self, to: f32) {
        retarget(self, to);
    }

    /// Whether the value is away from `to` or still carries non-zero velocity.
    #[inline]
    #[must_use]
    pub fn is_moving(self) -> bool {
        moving(self)
    }

    /// Advance exactly by `dt` seconds along `spring`, snapping when within `eps` and `eps * ω`.
    /// Returns `true` if still moving after the step.
    #[inline]
    pub fn advance(&mut self, spring: Spring, dt: f32, eps: f32) -> bool {
        advance(self, spring, dt, eps)
    }
}

/// Natural angular frequency `ω = 2π / duration` with `duration` clamped to `[0.01, 1.0e6]`.
#[inline]
#[must_use]
pub fn omega(s: Spring) -> f32 {
    let d = if !s.duration.is_finite() || s.duration <= 0.01 {
        0.01
    } else if s.duration > MAX_DURATION {
        MAX_DURATION
    } else {
        s.duration
    };
    TAU / d
}

/// Damping ratio `ζ` mapped from `bounce` (`-0.999..=0.999`; NaN maps to `0.0`).
#[inline]
#[must_use]
pub fn zeta(s: Spring) -> f32 {
    let b = if s.bounce.is_nan() {
        0.0
    } else {
        s.bounce.clamp(-0.999, 0.999)
    };
    if b >= 0.0 {
        1.0 - b
    } else {
        1.0 / (1.0 + b)
    }
}

/// Return `s` with bounce stripped (`bounce = 0.0`, critically damped).
#[inline]
#[must_use]
pub const fn flat(s: Spring) -> Spring {
    Spring {
        duration: s.duration,
        bounce: 0.0,
    }
}

/// Construct a [`Value`] at rest at `x` (non-finite inputs become `0.0`).
#[inline]
#[must_use]
pub fn rest(x: f32) -> Value {
    let rx = if x.is_finite() { x } else { 0.0 };
    Value {
        x: rx,
        v: 0.0,
        to: rx,
    }
}

/// Retarget `m` toward `to` while preserving its exact position and velocity.
#[inline]
pub fn retarget(m: &mut Value, to: f32) {
    if to.is_finite() {
        m.to = to;
    }
}

/// Returns `true` while `m` has not landed at `m.to` with zero velocity.
#[inline]
#[must_use]
pub fn moving(m: Value) -> bool {
    m.x != m.to || m.v != 0.0
}

/// Advance `m` exactly `dt` seconds along spring `s` (no substeps), snapping to `(to, 0.0)` once
/// `|x - to| < eps` and `|v| < eps * omega(s)` (or when `dt > 0` makes no floating-point
/// progress at `f32` precision, preventing infinite stall when `eps <= 0.0`). Returns `true` if
/// still moving.
#[inline]
pub fn advance(m: &mut Value, s: Spring, dt: f32, eps: f32) -> bool {
    if !m.to.is_finite() {
        m.to = if m.x.is_finite() { m.x } else { 0.0 };
    }
    if !moving(*m) {
        return false;
    }
    let prev_x = m.x;
    let prev_v = m.v;
    let p = sample(s, prev_x, prev_v, m.to, dt);
    m.x = p.x;
    m.v = p.v;
    let w = omega(s);
    let stalled = dt.is_finite()
        && dt > 0.0
        && ((m.x == prev_x && m.v == prev_v)
            || (m.x == prev_x
                && (m.x - m.to).abs() <= 4.0 * f32::EPSILON * m.to.abs().max(1.0)
                && m.v.abs() <= 4.0 * f32::EPSILON * m.to.abs().max(1.0) * w));
    if stalled || (eps > 0.0 && (m.x - m.to).abs() < eps && m.v.abs() < eps * w) {
        m.x = m.to;
        m.v = 0.0;
    }
    moving(*m)
}

#[inline]
fn rest_segment(at: f32) -> Segment {
    let x = if at.is_finite() { at } else { 0.0 };
    Segment {
        target: x,
        x0: x,
        v0: 0.0,
        form: Form::Rest,
    }
}

#[inline]
fn finite_pose(x: f32, v: f32, fallback: f32) -> Pose {
    if x.is_finite() && v.is_finite() {
        Pose { x, v }
    } else {
        Pose {
            x: fallback,
            v: 0.0,
        }
    }
}

/// Clamped C2 quintic taper weight `(1 - u)^3 (1 + 3u + 6u^2)` for `u in [0, 1)`.
#[inline]
fn taper_weight(u: f32) -> f32 {
    let om = 1.0 - u;
    let s_raw = om * om * om * (1.0 + u * (3.0 + 6.0 * u));
    s_raw.min(1.0)
}

/// C2 quintic settle taper over `(SETTLE_TAPER_START, MAX_SETTLE)`.
#[inline]
fn taper_pose(dx: f32, v: f32, target: f32, t: f32) -> Pose {
    if t.is_nan() || t <= SETTLE_TAPER_START {
        finite_pose(target + dx, v, target)
    } else {
        let span = MAX_SETTLE - SETTLE_TAPER_START;
        let u = (t - SETTLE_TAPER_START) / span;
        if u.is_nan() || u >= 1.0 {
            Pose { x: target, v: 0.0 }
        } else {
            let u2 = u * u;
            let om = 1.0 - u;
            let s = taper_weight(u);
            let ds = -(30.0 * u2 * om * om) / span;
            finite_pose(target + s * dx, s * v + ds * dx, target)
        }
    }
}

/// Pre-solve the closed-form [`Segment`] of spring `s` leaving `(x0, v0)` toward `target`.
///
/// Uses the critically-damped form when `|zeta - 1| < 1e-4`. Non-finite inputs snap to
/// [`Form::Rest`].
#[must_use]
pub fn segment(s: Spring, x0: f32, v0: f32, target: f32) -> Segment {
    let safe_target = if target.is_finite() {
        target
    } else if x0.is_finite() {
        x0
    } else {
        0.0
    };
    if !s.duration.is_finite() || !x0.is_finite() || !v0.is_finite() || !target.is_finite() {
        return rest_segment(safe_target);
    }
    let a = x0 - target;
    let w = omega(s);
    let z = zeta(s);
    if !a.is_finite() || !w.is_finite() || w <= 0.0 || !z.is_finite() || z <= 0.0 {
        return rest_segment(safe_target);
    }
    let form = if a == 0.0 && v0 == 0.0 {
        Form::Rest
    } else if (z - 1.0).abs() < 1e-4 {
        let b = v0 + w * a;
        let vc = b - w * a;
        let vl = -(w * b);
        if b.is_finite() && vc.is_finite() && vl.is_finite() {
            Form::Critical {
                decay: w,
                x_const: a,
                x_lin: b,
                v_const: vc,
                v_lin: vl,
            }
        } else {
            return rest_segment(safe_target);
        }
    } else if z < 1.0 {
        let sigma = z * w;
        let wd = w * (1.0 - z * z).sqrt();
        if !sigma.is_finite() || sigma <= 0.0 || !wd.is_finite() || wd <= 0.0 {
            return rest_segment(safe_target);
        }
        let b = (v0 + sigma * a) / wd;
        let vc = b * wd - sigma * a;
        let vs = -(a * wd) - sigma * b;
        if b.is_finite() && vc.is_finite() && vs.is_finite() {
            Form::Under {
                decay: sigma,
                omega: wd,
                x_cos: a,
                x_sin: b,
                v_cos: vc,
                v_sin: vs,
            }
        } else {
            return rest_segment(safe_target);
        }
    } else {
        let root = (z * z - 1.0).sqrt();
        let sum = z + root;
        // Rationalized form avoids catastrophic cancellation in `z - sqrt(z^2 - 1)` at high zeta.
        let slow = -w / sum;
        let fast = -(w * sum);
        let gap = slow - fast;
        if !slow.is_finite() || slow >= 0.0 || !gap.is_finite() || gap <= 0.0 || !fast.is_finite() {
            return rest_segment(safe_target);
        }
        let x_slow = (v0 - fast * a) / gap;
        // Direct formula avoids catastrophic cancellation in `a - x_slow` at high zeta.
        let x_fast = (slow * a - v0) / gap;
        if x_slow.is_finite()
            && x_fast.is_finite()
            && (x_slow * slow).is_finite()
            && (x_fast * fast).is_finite()
        {
            Form::Over {
                slow,
                fast,
                x_slow,
                x_fast,
            }
        } else {
            return rest_segment(safe_target);
        }
    };
    Segment {
        target,
        x0,
        v0,
        form,
    }
}

/// Evaluate exact `(x, v)` `t` seconds into `seg`.
///
/// At `t <= 0` or `NaN` returns `(x0, v0)`; across `(3.0, 4.0)` s applies the C2 quintic settle
/// taper; at `t >= MAX_SETTLE` (including `+Inf`) or exponential underflow returns `(target, 0.0)`.
#[must_use]
pub fn pose(seg: Segment, t: f32) -> Pose {
    let safe_target = if seg.target.is_finite() {
        seg.target
    } else {
        0.0
    };
    if t.is_nan() || t <= 0.0 {
        finite_pose(seg.x0, seg.v0, safe_target)
    } else if t >= MAX_SETTLE {
        Pose {
            x: safe_target,
            v: 0.0,
        }
    } else {
        match seg.form {
            Form::Rest => Pose {
                x: safe_target,
                v: 0.0,
            },
            Form::Under {
                decay,
                omega,
                x_cos,
                x_sin,
                v_cos,
                v_sin,
            } => {
                let e = (-(decay * t)).exp();
                if !e.is_finite() || e <= 0.0 {
                    Pose {
                        x: safe_target,
                        v: 0.0,
                    }
                } else {
                    let (s, c) = (omega * t).sin_cos();
                    taper_pose(
                        scaled_osc(x_cos, c, x_sin, s, e),
                        scaled_osc(v_cos, c, v_sin, s, e),
                        safe_target,
                        t,
                    )
                }
            }
            Form::Critical {
                decay,
                x_const,
                x_lin,
                v_const,
                v_lin,
            } => {
                let e = (-(decay * t)).exp();
                if !e.is_finite() || e <= 0.0 {
                    Pose {
                        x: safe_target,
                        v: 0.0,
                    }
                } else {
                    taper_pose(
                        scaled_lin(x_const, x_lin, t, e),
                        scaled_lin(v_const, v_lin, t, e),
                        safe_target,
                        t,
                    )
                }
            }
            Form::Over {
                slow,
                fast,
                x_slow,
                x_fast,
            } => {
                let e1 = (slow * t).exp();
                let e2 = (fast * t).exp();
                let dx1 = if e1 > 0.0 && e1.is_finite() {
                    x_slow * e1
                } else {
                    0.0
                };
                let dx2 = if e2 > 0.0 && e2.is_finite() {
                    x_fast * e2
                } else {
                    0.0
                };
                let dv1 = dx1 * slow;
                let dv2 = dx2 * fast;
                taper_pose(dx1 + dx2, dv1 + dv2, safe_target, t)
            }
        }
    }
}

/// Evaluate exact [`Pose`] `t` seconds after leaving `(x0, v0)` toward `target` along spring `s`.
/// Allocation-free; build [`segment`] once when sampling the same segment across many frames.
#[inline]
#[must_use]
pub fn sample(s: Spring, x0: f32, v0: f32, target: f32, t: f32) -> Pose {
    pose(segment(s, x0, v0, target), t)
}

/// Start a new [`Segment`] toward `target` from `seg`'s exact pose at `t`, conserving `(x, v)`.
#[inline]
#[must_use]
pub fn retarget_at(s: Spring, seg: Segment, t: f32, target: f32) -> Segment {
    let p = pose(seg, t);
    segment(s, p.x, p.v, target)
}

#[inline]
fn scaled_lin(a: f32, b: f32, u: f32, e: f32) -> f32 {
    ((f64::from(a) + f64::from(b) * f64::from(u)) * f64::from(e)) as f32
}

#[inline]
fn scaled_hypot(a: f32, b: f32, e: f32) -> f32 {
    (f64::from(a).hypot(f64::from(b)) * f64::from(e)) as f32
}

#[inline]
fn scaled_osc(a: f32, c: f32, b: f32, s: f32, e: f32) -> f32 {
    let sum = a * c + b * s;
    if sum.is_finite() {
        e * sum
    } else {
        (a * e) * c + (b * e) * s
    }
}

#[inline]
fn fmax_nan_f64(x: f64, y: f64) -> f64 {
    if x.is_nan() {
        x
    } else if y.is_nan() || y > x {
        y
    } else {
        x
    }
}

/// Round a non-negative `f64` upward to `f32`.
#[inline]
fn f64_to_f32_up(x: f64) -> f32 {
    let r = x as f32;
    if r.is_finite() && f64::from(r) < x {
        f32::from_bits(r.to_bits() + 1)
    } else {
        r
    }
}

fn critical_mag_f64(a: f32, b: f32, w_lo: f64, u: f64) -> f64 {
    let e = (-(w_lo * u)).exp();
    if e.is_nan() || e <= 0.0 {
        return 0.0;
    }
    ((f64::from(a) + f64::from(b) * u).abs() * e) * EXP_UPPER_PAD
}

/// Certified upper bound on `|scaled_lin(a, b, u, e)|` for all finite `u >= t >= 0`.
fn critical_tail(a: f32, b: f32, w: f32, t: f32) -> f32 {
    if w.is_nan() || w <= 0.0 {
        return if a == 0.0 && b == 0.0 {
            0.0
        } else {
            f32::INFINITY
        };
    }
    if !w.is_finite() {
        return if t > 0.0 {
            0.0
        } else if a.is_finite() {
            a.abs()
        } else {
            f32::INFINITY
        };
    }
    let w_lo = f64::from(w) * W_LO_SCALE;
    let tf = f64::from(t);
    let prod = w_lo * tf;
    if prod.is_nan() || prod > EXP_ZERO_CUTOFF {
        return 0.0;
    }
    let t1_at_t = critical_mag_f64(a, b, w_lo, tf);
    let ext = if b == 0.0 {
        -1.0
    } else {
        1.0 / w_lo - f64::from(a) / f64::from(b)
    };
    let t1_at_ext = if ext.is_finite() && ext > tf {
        critical_mag_f64(a, b, w_lo, ext)
    } else {
        0.0
    };
    let t1 = fmax_nan_f64(t1_at_t, t1_at_ext);
    let u_max = (EXP_ZERO_CUTOFF / w_lo) * EXP_UPPER_PAD;
    let lin_t = (f64::from(a) + f64::from(b) * tf).abs();
    let lin_end = (f64::from(a) + f64::from(b) * u_max).abs();
    let t2 = fmax_nan_f64(lin_t, lin_end) * SUB_EXP_PAD;
    f64_to_f32_up((t1 + t2) * EXP_UPPER_PAD)
}

/// Raw untapered upper envelopes `(E_x(t), E_v(t))` of `|x_raw(u) - target|` and `|v_raw(u)|`
/// for all `u >= t`.
fn raw_envelopes(seg: Segment, t: f32) -> (f32, f32) {
    match seg.form {
        Form::Rest => (0.0, 0.0),
        Form::Under {
            decay,
            x_cos,
            x_sin,
            v_cos,
            v_sin,
            ..
        } => {
            if decay.is_nan() || decay < 0.0 {
                (f32::INFINITY, f32::INFINITY)
            } else if !decay.is_finite() {
                if t > 0.0 {
                    (0.0, 0.0)
                } else {
                    (
                        scaled_hypot(x_cos, x_sin, 1.0),
                        scaled_hypot(v_cos, v_sin, 1.0),
                    )
                }
            } else {
                let e = (-(decay * t)).exp();
                if e.is_nan() || e <= 0.0 {
                    (0.0, 0.0)
                } else {
                    (scaled_hypot(x_cos, x_sin, e), scaled_hypot(v_cos, v_sin, e))
                }
            }
        }
        Form::Critical {
            decay,
            x_const,
            x_lin,
            v_const,
            v_lin,
        } => (
            critical_tail(x_const, x_lin, decay, t),
            critical_tail(v_const, v_lin, decay, t),
        ),
        Form::Over {
            slow,
            fast,
            x_slow,
            x_fast,
        } => {
            if slow.is_nan() || slow > 0.0 || fast.is_nan() || fast > 0.0 {
                (f32::INFINITY, f32::INFINITY)
            } else {
                let e1 = if !slow.is_finite() {
                    if t > 0.0 {
                        0.0
                    } else {
                        1.0
                    }
                } else {
                    (slow * t).exp()
                };
                let e2 = if !fast.is_finite() {
                    if t > 0.0 {
                        0.0
                    } else {
                        1.0
                    }
                } else {
                    (fast * t).exp()
                };
                let p1 = if e1 > 0.0 { x_slow.abs() * e1 } else { 0.0 };
                let p2 = if e2 > 0.0 { x_fast.abs() * e2 } else { 0.0 };
                let v1 = if p1 == 0.0 { 0.0 } else { p1 * slow.abs() };
                let v2 = if p2 == 0.0 { 0.0 } else { p2 * fast.abs() };
                (p1 + p2, v1 + v2)
            }
        }
    }
}

#[inline]
fn taper_speed_within_env(tau: f32, ex: f32, ev_raw: f32, ev: f32) -> bool {
    if tau.is_nan() || tau >= MAX_SETTLE {
        return true;
    }
    let span = MAX_SETTLE - SETTLE_TAPER_START;
    let u = if tau > SETTLE_TAPER_START {
        (tau - SETTLE_TAPER_START) / span
    } else {
        0.0
    };
    let u2 = u * u;
    let om = 1.0 - u;
    let s = taper_weight(u);
    let ds_max = if u > 0.5 {
        (30.0 * u2 * om * om) / span
    } else {
        1.875 / span
    };
    s * ev_raw + ds_max * ex <= ev
}

fn settled_from_cached(seg: Segment, t: f32, ep: f32, ev: f32, taper_state: &mut u8) -> bool {
    let (ex, ev_raw) = raw_envelopes(seg, t);
    if !(ex <= ep && ev_raw <= ev) {
        return false;
    }
    if t > SETTLE_TAPER_START {
        taper_speed_within_env(t, ex, ev_raw, ev)
    } else {
        if *taper_state == 0 {
            let (ex3, ev3) = raw_envelopes(seg, SETTLE_TAPER_START);
            *taper_state = if taper_speed_within_env(SETTLE_TAPER_START, ex3, ev3, ev) {
                2
            } else {
                1
            };
        }
        *taper_state == 2
    }
}

fn time_scale(form: Form) -> f32 {
    match form {
        Form::Rest => 0.0,
        Form::Under { decay, .. } | Form::Critical { decay, .. } => 1.0 / decay,
        Form::Over { slow, .. } => -1.0 / slow,
    }
}

/// Envelope upper bound (seconds into `seg`) after which `|x(u) - target| <= ep` and
/// `|v(u)| <= ev` for all `u >= returned`, capped at [`MAX_SETTLE`].
///
/// Performs ~70 `exp` evaluations (bracket doubling + 32 bisections); compute once when a segment
/// starts rather than per frame.
#[must_use]
pub fn settle_within(seg: Segment, ep: f32, ev: f32) -> f32 {
    if matches!(seg.form, Form::Rest) {
        return 0.0;
    }
    if ep.is_nan() || ep <= 0.0 || ev.is_nan() || ev <= 0.0 {
        return MAX_SETTLE;
    }
    let mut taper_state: u8 = 0;
    if settled_from_cached(seg, 0.0, ep, ev, &mut taper_state) {
        return 0.0;
    }
    let scale = time_scale(seg.form);
    let start_h = if scale.is_finite() && scale > 0.001 {
        scale.min(MAX_SETTLE)
    } else {
        0.001
    };
    let mut hi = start_h;
    loop {
        if hi >= MAX_SETTLE {
            hi = MAX_SETTLE;
            break;
        }
        if settled_from_cached(seg, hi, ep, ev, &mut taper_state) {
            break;
        }
        hi *= 2.0;
    }
    if hi >= MAX_SETTLE && !settled_from_cached(seg, MAX_SETTLE, ep, ev, &mut taper_state) {
        return MAX_SETTLE;
    }
    let mut lo = 0.0f32;
    let mut h = hi;
    for _ in 0..32 {
        let mid = 0.5 * (lo + h);
        if settled_from_cached(seg, mid, ep, ev, &mut taper_state) {
            h = mid;
        } else {
            lo = mid;
        }
    }
    h
}

/// [`settle_within`] with position threshold `eps` and speed threshold `10.0 * eps`.
#[inline]
#[must_use]
pub fn settle_after(seg: Segment, eps: f32) -> f32 {
    settle_within(seg, eps, eps * 10.0)
}

/// Envelope upper bound (seconds) until a unit step `0 -> 1` from rest along `s` stays within
/// `eps` in position and `10.0 * eps` in speed.
#[inline]
#[must_use]
pub fn settling(s: Spring, eps: f32) -> f32 {
    settle_after(segment(s, 0.0, 0.0, 1.0), eps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::{GLIDE, POP, SETTLE};

    #[test]
    fn all_three_damping_regimes_converge_and_preserve_initial_pose() {
        let cases = [
            ("underdamped", Spring::new(0.3, 0.35)),
            ("critical", Spring::new(0.3, 0.0)),
            ("overdamped", Spring::new(0.3, -0.5)),
            ("high_zeta_overdamped", Spring::new(0.25, -0.99)),
            ("extreme_bounce", Spring::new(0.2, 0.999)),
        ];
        for (label, sp) in cases {
            let seg = segment(sp, 10.0, 45.0, 210.0);
            let p0 = pose(seg, 0.0);
            assert_eq!(p0.x, 10.0, "{label} t=0 x");
            assert_eq!(p0.v, 45.0, "{label} t=0 v");

            // Negative or NaN time holds initial pose safely.
            assert_eq!(pose(seg, -0.5), p0, "{label} negative t");
            assert_eq!(pose(seg, f32::NAN), p0, "{label} NaN t");

            // At MAX_SETTLE and +Inf, lands cleanly at target with zero velocity.
            let p_end = pose(seg, MAX_SETTLE);
            assert_eq!(p_end, Pose { x: 210.0, v: 0.0 }, "{label} MAX_SETTLE");
            assert_eq!(pose(seg, f32::INFINITY), p_end, "{label} +Inf");
        }
    }

    #[test]
    fn critical_spring_has_no_overshoot_and_underdamped_overshoots() {
        let crit = segment(GLIDE.enter, 0.0, 0.0, 100.0);
        for i in 0..=200 {
            let t = i as f32 * 0.005;
            let p = pose(crit, t);
            assert!(
                p.x >= -1e-4 && p.x <= 100.0 + 1e-4,
                "critical spring overshot at t={t}: x={}",
                p.x
            );
        }

        let bouncy = segment(POP.enter, 0.0, 0.0, 100.0);
        let mut max_x = 0.0f32;
        for i in 0..=200 {
            let p = pose(bouncy, i as f32 * 0.005);
            max_x = max_x.max(p.x);
        }
        assert!(max_x > 100.5, "POP spring should overshoot; max_x={max_x}");
    }

    #[test]
    fn closed_form_stepping_is_frame_rate_independent() {
        for sp in [SETTLE.enter, POP.enter, Spring::new(0.35, -0.4)] {
            let seg = segment(sp, 0.0, 120.0, 400.0);
            let target_t = 0.25f32;
            let direct = pose(seg, target_t);

            // Step 60 times at 240 Hz (60 / 240 = 0.25 s).
            let mut x = 0.0f32;
            let mut v = 120.0f32;
            let dt = target_t / 60.0;
            for _ in 0..60 {
                let p = sample(sp, x, v, 400.0, dt);
                x = p.x;
                v = p.v;
            }
            assert!(
                (x - direct.x).abs() < 5e-3 && (v - direct.v).abs() < 5e-2,
                "240 Hz stepped ({x}, {v}) diverged from direct ({}, {}) for {sp:?}",
                direct.x,
                direct.v
            );
        }
    }

    #[test]
    fn retarget_at_conserves_exact_position_and_velocity() {
        let seg1 = segment(GLIDE.enter, 0.0, 0.0, 500.0);
        let t_mid = 0.08;
        let p_mid = pose(seg1, t_mid);
        assert!(p_mid.v > 100.0, "expected significant velocity mid-flight");

        // Reverse direction back toward 0.0 mid-flight.
        let seg2 = retarget_at(GLIDE.enter, seg1, t_mid, 0.0);
        let p_retarget = pose(seg2, 0.0);
        assert_eq!(p_retarget.x, p_mid.x);
        assert_eq!(p_retarget.v, p_mid.v);

        // Immediately after retarget, momentum carries x slightly past p_mid.x before turning back.
        let p_next = pose(seg2, 0.002);
        assert!(
            p_next.x > p_mid.x,
            "positive velocity must carry smoothly past retarget point before reversing"
        );
    }

    #[test]
    fn settle_within_is_a_sound_upper_bound_across_regimes() {
        let configs = [
            (Spring::new(0.25, 0.0), 0.0, 0.0, 500.0),
            (Spring::new(0.3, 0.45), 0.0, 200.0, 500.0),
            (Spring::new(0.3, -0.6), -100.0, -50.0, 300.0),
            (Spring::new(0.2, 0.999), 0.0, 0.0, 100.0),
        ];
        let ep = 0.5;
        let ev = 5.0;
        for (sp, x0, v0, target) in configs {
            let seg = segment(sp, x0, v0, target);
            let ts = settle_within(seg, ep, ev);
            assert!(ts <= MAX_SETTLE);
            for k in 0..=100 {
                let u = ts + (MAX_SETTLE - ts) * (k as f32 / 100.0);
                let p = pose(seg, u);
                assert!(
                    (p.x - target).abs() <= ep + 1e-3 && p.v.abs() <= ev + 1e-2,
                    "bound violated at u={u} (ts={ts}) for {sp:?}: dx={}, v={}",
                    (p.x - target).abs(),
                    p.v.abs()
                );
            }
        }
    }

    #[test]
    fn c2_taper_has_no_discontinuity_at_taper_start_or_end() {
        let seg = segment(Spring::new(0.25, 0.999), 0.0, 0.0, 100.0);
        let p_before = pose(seg, SETTLE_TAPER_START - 1e-4);
        let p_at = pose(seg, SETTLE_TAPER_START);
        let p_after = pose(seg, SETTLE_TAPER_START + 1e-4);
        assert!((p_at.x - p_before.x).abs() < 0.5);
        assert!((p_after.x - p_at.x).abs() < 0.5);

        let p_near_end = pose(seg, MAX_SETTLE - 1e-3);
        assert!((p_near_end.x - 100.0).abs() < 1e-2);
        assert!(p_near_end.v.abs() < 1e-1);
    }

    #[test]
    fn value_advance_converges_and_sanitizes_non_finite() {
        let mut v = Value::rest(0.0);
        assert!(!v.is_moving());
        v.retarget(200.0);
        assert!(v.is_moving());
        let mut steps = 0;
        while v.advance(GLIDE.enter, 1.0 / 60.0, 0.25) {
            steps += 1;
            assert!(steps < 240, "Value::advance must settle cleanly");
        }
        assert_eq!(v.x, 200.0);
        assert_eq!(v.v, 0.0);

        let mut bad = Value {
            x: f32::NAN,
            v: f32::INFINITY,
            to: f32::NEG_INFINITY,
        };
        let _ = bad.advance(GLIDE.enter, 1.0 / 60.0, 0.25);
        assert!(bad.x.is_finite() && bad.v.is_finite() && bad.to.is_finite());
    }

    #[test]
    fn value_advance_with_zero_eps_terminates_cleanly() {
        for sp in [GLIDE.enter, POP.enter, Spring::new(0.25, -0.4)] {
            let mut v = Value::rest(0.0);
            v.retarget(100.0);
            let mut steps = 0usize;
            while v.advance(sp, 1.0 / 60.0, 0.0) {
                steps += 1;
                assert!(
                    steps < 2_000,
                    "Value::advance with eps=0.0 stalled at x={}, v={} for {sp:?}",
                    v.x,
                    v.v
                );
            }
            assert_eq!(v.x, 100.0);
            assert_eq!(v.v, 0.0);
        }
    }
}
