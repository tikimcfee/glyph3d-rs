//! Analytic easing curves returning both value and exact first derivative `d value / d u`,
//! so a spring taking over mid-ease inherits the exact velocity.

/// Maximum slope reported where a curve's tangent is vertical (`CircOut` at 0, `CircInOut` at
/// 0.5, or a `Bezier` handle with `x == 0`).
pub const EASE_SLOPE_MAX: f32 = 64.0;

/// [`Ease::BackOut`] overshoot tension (`1.25` peaks ~5.7% past target).
pub const BACK_OVERSHOOT: f32 = 1.25;

/// `10 ln 2`.
const EXPO_RATE: f32 = 6.931_472;
/// `1 / (1 - 2^-10)` stretching `2^(-10 u)` to land exactly on 0 and 1.
const EXPO_NORM: f32 = 1.000_977_5;
/// `2^-10`.
const EXPO_FLOOR: f32 = 0.000_976_562_5;

/// Analytic easing curve whose value and first derivative are exact in closed form.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ease {
    Linear,
    Smoothstep,
    CubicIn,
    CubicOut,
    CubicInOut,
    ExpoOut,
    QuadOut,
    QuadInOut,
    QuartOut,
    QuartInOut,
    QuintOut,
    QuintInOut,
    ExpoIn,
    ExpoInOut,
    CircOut,
    CircInOut,
    BackOut,
    /// CSS / After Effects `cubic-bezier(x1, y1, x2, y2)`.
    Bezier {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
}

impl Ease {
    /// Default arrival (`cubic-bezier(0.16, 1, 0.3, 1)`): instant launch, velvet landing.
    #[inline]
    #[must_use]
    pub const fn snap() -> Self {
        Self::Bezier {
            x1: 0.16,
            y1: 1.0,
            x2: 0.30,
            y2: 1.0,
        }
    }

    /// Default rest-to-rest move (`cubic-bezier(0.83, 0, 0.17, 1)`): 85% / 85% speed graph.
    #[inline]
    #[must_use]
    pub const fn whip() -> Self {
        Self::Bezier {
            x1: 0.83,
            y1: 0.0,
            x2: 0.17,
            y2: 1.0,
        }
    }

    /// Gentler arrival than [`Self::snap`] (`QuintOut`).
    #[inline]
    #[must_use]
    pub const fn glide() -> Self {
        Self::QuintOut
    }

    /// Hardest launch and longest settle (`CircOut`).
    #[inline]
    #[must_use]
    pub const fn crisp() -> Self {
        Self::CircOut
    }

    /// Default departure (`cubic-bezier(0.7, 0, 0.84, 0)`): accelerates away without braking.
    #[inline]
    #[must_use]
    pub const fn exit() -> Self {
        Self::Bezier {
            x1: 0.70,
            y1: 0.0,
            x2: 0.84,
            y2: 0.0,
        }
    }

    /// Evaluate `(value, d_value / du)` at normalized `u in [0, 1]`.
    #[inline]
    #[must_use]
    pub fn eval(self, u: f32) -> (f32, f32) {
        ease_eval(self, u)
    }

    /// Evaluate value at normalized `u in [0, 1]`.
    #[inline]
    #[must_use]
    pub fn at(self, u: f32) -> f32 {
        ease_at(self, u)
    }
}

#[inline]
fn clamp01(x: f32) -> f32 {
    if x.is_nan() || x <= 0.0 {
        0.0
    } else if x >= 1.0 {
        1.0
    } else {
        x
    }
}

#[inline]
fn ease_ratio(num: f64, den: f64) -> f32 {
    let cap = f64::from(EASE_SLOPE_MAX);
    if den * cap <= num.abs() {
        if num < 0.0 {
            -EASE_SLOPE_MAX
        } else {
            EASE_SLOPE_MAX
        }
    } else {
        (num / den) as f32
    }
}

#[inline]
fn bezier_coord(t: f64, p1: f64, p2: f64) -> f64 {
    let c = 3.0 * p1;
    let b = 3.0 * (p2 - p1) - c;
    let a = 1.0 - c - b;
    ((a * t + b) * t + c) * t
}

#[inline]
fn bezier_rate(t: f64, p1: f64, p2: f64) -> f64 {
    let c = 3.0 * p1;
    let b = 3.0 * (p2 - p1) - c;
    let a = 1.0 - c - b;
    (3.0 * a * t + 2.0 * b) * t + c
}

fn bezier_solve(u: f64, x1: f64, x2: f64) -> f64 {
    let mut t = u;
    for _ in 0..8 {
        let rate = bezier_rate(t, x1, x2);
        if rate.abs() < 1.0e-6 {
            break;
        }
        let step = (bezier_coord(t, x1, x2) - u) / rate;
        t -= step;
        if (0.0..=1.0).contains(&t) && step.abs() < 1.0e-10 {
            return t;
        }
    }
    let mut lo = 0.0f64;
    let mut hi = 1.0f64;
    for _ in 0..52 {
        let mid = 0.5 * (lo + hi);
        if bezier_coord(mid, x1, x2) < u {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

fn bezier_end_slope(dx: f64, dy: f64, dx2: f64, dy2: f64) -> f32 {
    if dx > 1.0e-9 || dy.abs() > 1.0e-9 {
        ease_ratio(dy, dx)
    } else if dx2 > 1.0e-9 || dy2.abs() > 1.0e-9 {
        ease_ratio(dy2, dx2)
    } else {
        1.0
    }
}

fn bezier_eval(u: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> (f32, f32) {
    let ax = f64::from(clamp01(x1));
    let bx = f64::from(clamp01(x2));
    let ay = f64::from(if y1.is_finite() { y1 } else { 0.0 });
    let by = f64::from(if y2.is_finite() { y2 } else { 1.0 });
    let t = bezier_solve(f64::from(u), ax, bx);
    let rate_x = bezier_rate(t, ax, bx);
    let rate_y = bezier_rate(t, ay, by);
    let rx = rate_x.max(0.0);
    let slope = if rx == 0.0 && rate_y == 0.0 {
        1.0
    } else {
        ease_ratio(rate_y, rx)
    };
    (bezier_coord(t, ay, by) as f32, slope)
}

#[inline]
fn expo_in(u: f32) -> (f32, f32) {
    let p = 2.0f32.powf(10.0 * u - 10.0);
    ((p - EXPO_FLOOR) * EXPO_NORM, EXPO_RATE * p * EXPO_NORM)
}

#[inline]
fn expo_out(u: f32) -> (f32, f32) {
    let p = 2.0f32.powf(-10.0 * u);
    ((1.0 - p) * EXPO_NORM, EXPO_RATE * p * EXPO_NORM)
}

#[inline]
fn circ_arc(gap: f32) -> (f32, f32) {
    let w = 1.0 - gap;
    let s = (gap * (1.0 + w)).sqrt();
    (s, ease_ratio(f64::from(w), f64::from(s)))
}

fn ease_slope_start(e: Ease) -> f32 {
    match e {
        Ease::Linear => 1.0,
        Ease::Smoothstep
        | Ease::CubicIn
        | Ease::CubicInOut
        | Ease::QuadInOut
        | Ease::QuartInOut
        | Ease::QuintInOut
        | Ease::CircInOut => 0.0,
        Ease::QuadOut => 2.0,
        Ease::CubicOut => 3.0,
        Ease::QuartOut => 4.0,
        Ease::QuintOut => 5.0,
        Ease::ExpoOut => EXPO_RATE * EXPO_NORM,
        Ease::ExpoIn | Ease::ExpoInOut => EXPO_RATE * EXPO_FLOOR * EXPO_NORM,
        Ease::CircOut => EASE_SLOPE_MAX,
        Ease::BackOut => 3.0 + BACK_OVERSHOOT,
        Ease::Bezier { x1, y1, x2, y2 } => bezier_end_slope(
            f64::from(clamp01(x1)),
            f64::from(if y1.is_finite() { y1 } else { 0.0 }),
            f64::from(clamp01(x2)),
            f64::from(if y2.is_finite() { y2 } else { 1.0 }),
        ),
    }
}

fn ease_slope_end(e: Ease) -> f32 {
    match e {
        Ease::Linear => 1.0,
        Ease::Smoothstep
        | Ease::CubicOut
        | Ease::CubicInOut
        | Ease::QuadOut
        | Ease::QuadInOut
        | Ease::QuartOut
        | Ease::QuartInOut
        | Ease::QuintOut
        | Ease::QuintInOut
        | Ease::CircOut
        | Ease::CircInOut
        | Ease::BackOut => 0.0,
        Ease::CubicIn => 3.0,
        Ease::ExpoOut | Ease::ExpoInOut => EXPO_RATE * EXPO_FLOOR * EXPO_NORM,
        Ease::ExpoIn => EXPO_RATE * EXPO_NORM,
        Ease::Bezier { x1, y1, x2, y2 } => bezier_end_slope(
            1.0 - f64::from(clamp01(x2)),
            1.0 - f64::from(if y2.is_finite() { y2 } else { 1.0 }),
            1.0 - f64::from(clamp01(x1)),
            1.0 - f64::from(if y1.is_finite() { y1 } else { 0.0 }),
        ),
    }
}

/// Evaluate `e` at normalized `u in [0, 1]`, returning `(value, d_value / du)`.
/// Outside `[0, 1]` holds the endpoint value and endpoint slope.
#[must_use]
pub fn ease_eval(e: Ease, u: f32) -> (f32, f32) {
    if u.is_nan() || u <= 0.0 {
        return (0.0, ease_slope_start(e));
    }
    if u >= 1.0 {
        return (1.0, ease_slope_end(e));
    }
    let w = 1.0 - u;
    match e {
        Ease::Linear => (u, 1.0),
        Ease::Smoothstep => (u * u * (3.0 - 2.0 * u), 6.0 * u * w),
        Ease::CubicIn => (u * u * u, 3.0 * u * u),
        Ease::CubicOut => (1.0 - w * w * w, 3.0 * w * w),
        Ease::CubicInOut => {
            if u < 0.5 {
                (4.0 * u * u * u, 12.0 * u * u)
            } else {
                let k = 2.0 * w;
                (1.0 - 0.5 * k * k * k, 3.0 * k * k)
            }
        }
        Ease::QuadOut => (1.0 - w * w, 2.0 * w),
        Ease::QuadInOut => {
            if u < 0.5 {
                (2.0 * u * u, 4.0 * u)
            } else {
                let k = 2.0 * w;
                (1.0 - 0.5 * k * k, 2.0 * k)
            }
        }
        Ease::QuartOut => (1.0 - w * w * w * w, 4.0 * w * w * w),
        Ease::QuartInOut => {
            if u < 0.5 {
                (8.0 * u * u * u * u, 32.0 * u * u * u)
            } else {
                let k = 2.0 * w;
                (1.0 - 0.5 * k * k * k * k, 4.0 * k * k * k)
            }
        }
        Ease::QuintOut => (1.0 - w * w * w * w * w, 5.0 * w * w * w * w),
        Ease::QuintInOut => {
            if u < 0.5 {
                (16.0 * u * u * u * u * u, 80.0 * u * u * u * u)
            } else {
                let k = 2.0 * w;
                (1.0 - 0.5 * k * k * k * k * k, 5.0 * k * k * k * k)
            }
        }
        Ease::ExpoOut => expo_out(u),
        Ease::ExpoIn => expo_in(u),
        Ease::ExpoInOut => {
            if u < 0.5 {
                let a = expo_in(2.0 * u);
                (0.5 * a.0, a.1)
            } else {
                let b = expo_out(2.0 * u - 1.0);
                (0.5 + 0.5 * b.0, b.1)
            }
        }
        Ease::CircOut => circ_arc(u),
        Ease::CircInOut => {
            if u < 0.5 {
                let a = circ_arc(1.0 - 2.0 * u);
                (0.5 - 0.5 * a.0, a.1)
            } else {
                let b = circ_arc(2.0 * u - 1.0);
                (0.5 + 0.5 * b.0, b.1)
            }
        }
        Ease::BackOut => {
            let c = BACK_OVERSHOOT + 1.0;
            (
                1.0 - c * w * w * w + BACK_OVERSHOOT * w * w,
                3.0 * c * w * w - 2.0 * BACK_OVERSHOOT * w,
            )
        }
        Ease::Bezier { x1, y1, x2, y2 } => bezier_eval(u, x1, y1, x2, y2),
    }
}

/// Evaluate the scalar value of `e` at normalized `u` (clamped to `[0, 1]`).
#[inline]
#[must_use]
pub fn ease_at(e: Ease, u: f32) -> f32 {
    ease_eval(e, u).0
}

fn ramp(t_ns: u64, start_ns: u64, dur_ns: u64) -> f32 {
    if t_ns <= start_ns {
        0.0
    } else if dur_ns == 0 || t_ns - start_ns >= dur_ns {
        1.0
    } else {
        ((t_ns - start_ns) as f64 / dur_ns as f64) as f32
    }
}

/// Progress of `t_ns` through `[start_ns, start_ns + dur_ns]` along curve `e` (`0` before, `1` after).
#[inline]
#[must_use]
pub fn curve_window(t_ns: u64, start_ns: u64, dur_ns: u64, e: Ease) -> f32 {
    ease_at(e, ramp(t_ns, start_ns, dur_ns))
}

/// [`curve_window`] on [`Ease::snap`].
#[inline]
#[must_use]
pub fn snap_window(t_ns: u64, start_ns: u64, dur_ns: u64) -> f32 {
    curve_window(t_ns, start_ns, dur_ns, Ease::snap())
}

/// [`curve_window`] on [`Ease::whip`].
#[inline]
#[must_use]
pub fn whip_window(t_ns: u64, start_ns: u64, dur_ns: u64) -> f32 {
    curve_window(t_ns, start_ns, dur_ns, Ease::whip())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analytic_derivatives_match_central_finite_differences_across_all_curves() {
        let curves = [
            Ease::Linear,
            Ease::Smoothstep,
            Ease::CubicIn,
            Ease::CubicOut,
            Ease::CubicInOut,
            Ease::ExpoOut,
            Ease::QuadOut,
            Ease::QuadInOut,
            Ease::QuartOut,
            Ease::QuartInOut,
            Ease::QuintOut,
            Ease::QuintInOut,
            Ease::ExpoIn,
            Ease::ExpoInOut,
            Ease::CircOut,
            Ease::CircInOut,
            Ease::BackOut,
            Ease::snap(),
            Ease::whip(),
            Ease::exit(),
        ];
        let h = 1e-4f32;
        for c in curves {
            assert_eq!(ease_at(c, 0.0), 0.0, "{c:?} at 0");
            assert_eq!(ease_at(c, 1.0), 1.0, "{c:?} at 1");
            assert_eq!(ease_at(c, f32::NAN), 0.0, "{c:?} at NaN");
            for u in [0.15f32, 0.35, 0.65, 0.85] {
                let (_, slope) = ease_eval(c, u);
                let num = (ease_at(c, u + h) - ease_at(c, u - h)) / (2.0 * h);
                let tol = 0.02 * (1.0 + slope.abs());
                assert!(
                    (slope - num).abs() <= tol,
                    "{c:?} at u={u}: analytic={slope}, numeric={num}"
                );
            }
        }
    }

    #[test]
    fn windows_handle_u64_max_without_overflow() {
        assert_eq!(snap_window(0, 100, 50), 0.0);
        assert_eq!(snap_window(150, 100, 50), 1.0);
        assert_eq!(
            whip_window(u64::MAX, u64::MAX - 10, 100),
            whip_window(10, 0, 100)
        );
        assert_eq!(curve_window(100, 100, 0, Ease::Linear), 0.0);
        assert_eq!(curve_window(101, 100, 0, Ease::Linear), 1.0);
    }
}
