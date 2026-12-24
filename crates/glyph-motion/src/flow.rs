//! Arc-length measured cubic spline paths ([`Reach`]) and invertible time/distance clocks
//! ([`Pulse`]).

use std::fmt;

/// Error returned when constructing a degenerate or non-finite [`Reach`] or [`Pulse`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowError {
    /// Invalid or degenerate start mark, guide knot, distance, or pulse timing.
    Timeline,
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeline => f.write_str("invalid or degenerate motion timeline"),
        }
    }
}

impl std::error::Error for FlowError {}

/// A spatial control point along a [`Reach`].
///
/// `drag` multiplies traversal distance (`1.0` = ordinary arc length, `2.0` = twice as slow).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Knot {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub drag: f32,
}

impl Knot {
    /// Create a knot with default `drag = 1.0`.
    #[must_use]
    pub const fn new(x: f32, y: f32, radius: f32) -> Self {
        Self {
            x,
            y,
            radius,
            drag: 1.0,
        }
    }

    /// Create a knot with explicit `drag`.
    #[must_use]
    pub const fn with_drag(x: f32, y: f32, radius: f32, drag: f32) -> Self {
        Self { x, y, radius, drag }
    }

    /// Start a route at `self` with distance `0.0`.
    #[must_use]
    pub const fn start(self) -> Mark {
        Mark {
            site: self,
            distance: 0.0,
        }
    }
}

/// A sampled place along a [`Reach`] paired with its cumulative weighted distance from start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    pub site: Knot,
    pub distance: f32,
}

impl Mark {
    /// Fork a branch at the same position and clock distance with a new `radius`.
    #[must_use]
    pub const fn fork(self, radius: f32) -> Self {
        Self {
            site: Knot {
                radius,
                ..self.site
            },
            distance: self.distance,
        }
    }

    /// Build a measured [`Reach`] starting at `self` and passing through `guides`.
    pub fn through(self, guides: &[Knot]) -> Result<Reach, FlowError> {
        Reach::build(self, guides)
    }
}

/// Nonempty measured spline path supporting O(log n) allocation-free distance queries.
#[derive(Clone, Debug, PartialEq)]
pub struct Reach {
    path: Vec<Mark>,
}

fn valid_knot(k: Knot) -> bool {
    k.x.is_finite()
        && k.y.is_finite()
        && k.radius > 0.0
        && k.radius.is_finite()
        && k.drag > 0.0
        && k.drag.is_finite()
}

fn span_f64(a: Knot, b: Knot) -> f64 {
    (f64::from(b.x) - f64::from(a.x)).hypot(f64::from(b.y) - f64::from(a.y))
}

fn between(a: Knot, b: Knot, t: f64) -> Knot {
    let om = 1.0 - t;
    Knot {
        x: (f64::from(a.x) * om + f64::from(b.x) * t) as f32,
        y: (f64::from(a.y) * om + f64::from(b.y) * t) as f32,
        radius: (f64::from(a.radius) * om + f64::from(b.radius) * t) as f32,
        drag: (f64::from(a.drag) * om + f64::from(b.drag) * t) as f32,
    }
}

/// Cubic through `(b, c)` with chord-length Catmull-Rom tangents from neighbors `(a, d)`.
fn curve(a: Knot, b: Knot, c: Knot, d: Knot, u: f32) -> Knot {
    let p = between(b, c, f64::from(u));
    let uf = f64::from(u);
    let vf = 1.0 - uf;
    let h = span_f64(b, c);
    let k = uf * vf * (vf - uf);
    let m = uf * vf * vf * h / (span_f64(a, b) + h);
    let n = uf * uf * vf * h / (span_f64(c, d) + h);
    let bx = f64::from(b.x);
    let by = f64::from(b.y);
    let cx = f64::from(c.x);
    let cy = f64::from(c.y);
    let x =
        bx + (cx - bx) * uf - k * (cx - bx) + m * (cx - f64::from(a.x)) - n * (f64::from(d.x) - bx);
    let y =
        by + (cy - by) * uf - k * (cy - by) + m * (cy - f64::from(a.y)) - n * (f64::from(d.y) - by);
    Knot {
        x: x as f32,
        y: y as f32,
        ..p
    }
}

impl Reach {
    fn build(start: Mark, guides: &[Knot]) -> Result<Self, FlowError> {
        if guides.is_empty() || !valid_knot(start.site) || !start.distance.is_finite() {
            return Err(FlowError::Timeline);
        }
        let steps_per_seg: usize = if guides.len() == 1 { 1 } else { 8 };
        let mut path = Vec::with_capacity(1 + guides.len() * steps_per_seg);
        path.push(start);
        let mut a = start.site;
        let mut b = a;
        let mut prev = start;
        for (i, &c) in guides.iter().enumerate() {
            let seg_len = span_f64(b, c);
            if !valid_knot(c) || !seg_len.is_finite() || seg_len <= 0.0 {
                return Err(FlowError::Timeline);
            }
            let d = if i + 1 < guides.len() {
                guides[i + 1]
            } else {
                c
            };
            for j in 1..=steps_per_seg {
                let site = if j == steps_per_seg {
                    c
                } else {
                    curve(a, b, c, d, j as f32 / steps_per_seg as f32)
                };
                let distance = (f64::from(prev.distance)
                    + span_f64(prev.site, site)
                        * 0.5
                        * (f64::from(prev.site.drag) + f64::from(site.drag)))
                    as f32;
                if !distance.is_finite() || distance <= prev.distance {
                    return Err(FlowError::Timeline);
                }
                prev = Mark { site, distance };
                path.push(prev);
            }
            a = b;
            b = c;
        }
        Ok(Self { path })
    }

    #[inline]
    #[must_use]
    pub fn first(&self) -> Mark {
        self.path[0]
    }

    #[inline]
    #[must_use]
    pub fn last(&self) -> Mark {
        self.path[self.path.len() - 1]
    }

    #[inline]
    #[must_use]
    pub fn count(&self) -> usize {
        self.path.len()
    }

    #[inline]
    #[must_use]
    pub fn mark(&self, index: usize) -> Option<Mark> {
        self.path.get(index).copied()
    }

    /// Sample the route at cumulative `distance`, clamping cleanly at both endpoints.
    /// Zero heap allocations.
    #[must_use]
    pub fn at(&self, distance: f32) -> Mark {
        if distance.is_nan() || distance <= self.first().distance {
            return self.first();
        }
        if distance >= self.last().distance {
            return self.last();
        }
        let mut lo = 0usize;
        let mut hi = self.path.len() - 1;
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if self.path[mid].distance <= distance {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let a = self.path[lo];
        let b = self.path[hi];
        let t = (f64::from(distance) - f64::from(a.distance))
            / (f64::from(b.distance) - f64::from(a.distance));
        Mark {
            site: between(a.site, b.site, t),
            distance,
        }
    }

    /// Sample at normalized progress `t in [0, 1]`.
    #[must_use]
    pub fn fraction(&self, t: f32) -> Mark {
        if t.is_nan() || t <= 0.0 {
            return self.first();
        }
        if t >= 1.0 {
            return self.last();
        }
        let first = f64::from(self.first().distance);
        let last = f64::from(self.last().distance);
        self.at((first + (last - first) * f64::from(t)) as f32)
    }
}

/// Invertible linear clock mapping between seconds and [`Reach`] distance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pulse {
    anchor: f32,
    at_s: f64,
    speed: f32,
}

impl Pulse {
    /// Construct a pulse crossing `mark` at `at_s` moving at `speed` distance-units per second.
    pub fn cross(mark: Mark, at_s: f64, speed: f32) -> Result<Self, FlowError> {
        if !at_s.is_finite() || !mark.distance.is_finite() || !speed.is_finite() || speed == 0.0 {
            return Err(FlowError::Timeline);
        }
        Ok(Self {
            anchor: mark.distance,
            at_s,
            speed,
        })
    }

    /// Fit a pulse leaving `from` at `depart_s` and arriving at `to` at `arrive_s`.
    pub fn between(from: Mark, depart_s: f64, to: Mark, arrive_s: f64) -> Result<Self, FlowError> {
        let elapsed = arrive_s - depart_s;
        if !elapsed.is_finite() || elapsed <= 0.0 {
            return Err(FlowError::Timeline);
        }
        Self::cross(
            from,
            depart_s,
            ((f64::from(to.distance) - f64::from(from.distance)) / elapsed) as f32,
        )
    }

    #[inline]
    #[must_use]
    pub const fn speed(self) -> f32 {
        self.speed
    }

    /// Distance coordinate at `seconds` (non-finite `seconds` returns the anchor distance).
    #[inline]
    #[must_use]
    pub fn at(self, seconds: f64) -> f32 {
        if !seconds.is_finite() {
            return self.anchor;
        }
        let d = (f64::from(self.anchor) + (seconds - self.at_s) * f64::from(self.speed)) as f32;
        if d.is_finite() {
            d
        } else {
            self.anchor
        }
    }

    /// Exact instant (seconds) when the pulse crosses `mark` (non-finite `mark.distance` returns
    /// the anchor time).
    #[inline]
    #[must_use]
    pub fn when(self, mark: Mark) -> f64 {
        if !mark.distance.is_finite() {
            return self.at_s;
        }
        let t =
            self.at_s + (f64::from(mark.distance) - f64::from(self.anchor)) / f64::from(self.speed);
        if t.is_finite() {
            t
        } else {
            self.at_s
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reach_and_pulse_invert_cleanly() {
        let start = Knot::new(0.0, 0.0, 2.0).start();
        let reach = start
            .through(&[Knot::new(50.0, 20.0, 4.0), Knot::new(100.0, 0.0, 2.0)])
            .expect("valid reach");
        assert_eq!(reach.first().distance, 0.0);
        assert!(reach.last().distance > 100.0);
        let mid = reach.fraction(0.5);
        assert!((mid.site.x - 50.0).abs() < 5.0);

        let pulse = Pulse::between(reach.first(), 1.0, reach.last(), 3.0).expect("pulse");
        let t_mid = pulse.when(mid);
        assert!((t_mid - 2.0).abs() < 1e-4);
        assert!((pulse.at(t_mid) - mid.distance).abs() < 1e-3);

        // Degenerate inputs fail cleanly.
        assert_eq!(start.through(&[]), Err(FlowError::Timeline));
        assert_eq!(Pulse::cross(start, 0.0, 0.0), Err(FlowError::Timeline));
        // Non-finite query inputs sanitize back to finite anchors.
        assert!(pulse.at(f64::NAN).is_finite());
        assert!(pulse.at(f64::INFINITY).is_finite());
        assert!(pulse
            .when(Mark {
                site: start.site,
                distance: f32::NAN
            })
            .is_finite());
    }
}
