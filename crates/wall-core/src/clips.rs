//! Clips (edges v2, 2026-12-04): a wall object a person places to hold wires
//! together, like a tie on the cables of a network switch. The wires a clip
//! holds run through it side by side at a fixed spacing, a ribbon, and between
//! two clips they share, tie marks are drawn along the run. A clip overrides
//! the bundling ([`crate::bundle`]) for the wires it holds; the rest are
//! bundled as before.
//!
//! A wire is an unordered pair of graph nodes ([`Pair`]): every kind of edge
//! between the two (the spawn, a link, the message history, each message in
//! flight) rides the same cable. A clip's strands are its pairs in slot order.
//! Everything here is plain data in world units: what a clip is, how a held
//! wire is routed through its clips, and where the tie marks and clip bars go.
//! It draws nothing, and it holds no clock.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::bundle::EdgeEnds;
use crate::geom::Point;

/// A wire: two graph nodes (`name@host`, or a terminal id), in either order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Pair {
    /// The lesser of the two.
    pub a: String,
    /// The greater.
    pub b: String,
}

impl Pair {
    /// The wire between `x` and `y`, whichever way round they are given.
    pub fn new(x: &str, y: &str) -> Self {
        let (a, b) = if x <= y { (x, y) } else { (y, x) };
        Self {
            a: a.to_string(),
            b: b.to_string(),
        }
    }

    /// `a b`, as the verbs print it.
    pub fn label(&self) -> String {
        format!("{} {}", self.a, self.b)
    }
}

/// A clip as the wall keeps it (and the store persists it).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    /// Its centre, world units.
    pub x: f64,
    pub y: f64,
    /// Which way the wires run through it, degrees counter-clockwise from +x.
    pub angle: f64,
    /// A pinned clip stays when its last strand goes, drawn ghosted.
    #[serde(default)]
    pub pinned: bool,
    /// The wires it holds, in slot order across it.
    #[serde(default)]
    pub strands: Vec<Pair>,
}

impl Clip {
    /// A clip at `at`, wires running at `angle` degrees, holding nothing.
    pub fn new(at: Point, angle: f64) -> Self {
        Self {
            x: at.x,
            y: at.y,
            angle: snap_angle(angle, 1.0),
            pinned: false,
            strands: Vec::new(),
        }
    }

    pub fn at(&self) -> Point {
        Point::new(self.x, self.y)
    }

    /// Whether its place and angle are finite numbers (a store may hold
    /// anything).
    pub fn is_sound(&self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.angle.is_finite()
    }

    /// The unit vector the wires run along.
    pub fn along(&self) -> Point {
        let r = self.angle.to_radians();
        Point::new(r.cos(), r.sin())
    }

    /// The unit vector across it, the way its slots are laid out.
    pub fn across(&self) -> Point {
        let r = self.angle.to_radians();
        Point::new(-r.sin(), r.cos())
    }

    /// Whether it holds `pair`.
    pub fn holds(&self, pair: &Pair) -> bool {
        self.strands.contains(pair)
    }

    /// How far across the middle of the clip `pair`'s slot is, `spacing` apart.
    pub fn slot_offset(&self, pair: &Pair, spacing: f64) -> Option<f64> {
        let i = self.strands.iter().position(|p| p == pair)?;
        Some((i as f64 - (self.strands.len() as f64 - 1.0) * 0.5) * spacing)
    }
}

/// `angle` in `[0, 360)`, to the nearest multiple of `step` degrees.
pub fn snap_angle(angle: f64, step: f64) -> f64 {
    let a = if step > 0.0 {
        (angle / step).round() * step
    } else {
        angle
    };
    let a = a.rem_euclid(360.0);
    if (a - 360.0).abs() < 1e-9 {
        0.0
    } else {
        a
    }
}

/// Order `clip`'s strands so they cross as little as they can: by where the
/// end of each wire on the clip's back side lies across it. `ends` gives each
/// pair's two ends (their windows' centres); a strand with none keeps its place
/// at the end. `others` are the wall's other clips: when every strand of `clip`
/// is held by one of them, that clip's order is kept instead, so a ribbon does
/// not twist from one clip to the next.
pub fn order_strands(clip: &mut Clip, ends: &BTreeMap<Pair, (Point, Point)>, others: &[&Clip]) {
    if let Some(model) = others
        .iter()
        .find(|o| clip.strands.len() > 1 && clip.strands.iter().all(|p| o.holds(p)))
    {
        let rank = |p: &Pair| model.strands.iter().position(|q| q == p);
        clip.strands.sort_by_key(|p| rank(p));
        return;
    }
    let (at, d, n) = (clip.at(), clip.along(), clip.across());
    let key = |p: &Pair| -> f64 {
        let Some((e1, e2)) = ends.get(p) else {
            return f64::INFINITY;
        };
        // The end behind the clip (against the way the wires run).
        let back = if dot(sub(*e1, at), d) <= dot(sub(*e2, at), d) {
            *e1
        } else {
            *e2
        };
        dot(sub(back, at), n)
    };
    clip.strands.sort_by(|p, q| key(p).total_cmp(&key(q)));
}

fn sub(a: Point, b: Point) -> Point {
    Point::new(a.x - b.x, a.y - b.y)
}

fn add(a: Point, b: Point) -> Point {
    Point::new(a.x + b.x, a.y + b.y)
}

fn scale(a: Point, s: f64) -> Point {
    Point::new(a.x * s, a.y * s)
}

fn dot(a: Point, b: Point) -> f64 {
    a.x * b.x + a.y * b.y
}

fn dist(a: Point, b: Point) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

/// One stretch of a held wire between two of its clips.
#[derive(Clone, Debug, PartialEq)]
pub struct Hop {
    /// The clips at its ends, the lesser id first.
    pub from: String,
    pub to: String,
    /// The wire's points along it, from `from` to `to`.
    pub points: Vec<Point>,
}

/// A held wire's route: its curve and the stretches between its clips.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipRoute {
    pub points: Vec<Point>,
    pub hops: Vec<Hop>,
}

/// How many points each curved stretch of a held wire is drawn with.
const STRETCH_SAMPLES: usize = 12;

fn cubic(p0: Point, p1: Point, p2: Point, p3: Point, out: &mut Vec<Point>) {
    for i in 1..=STRETCH_SAMPLES {
        let t = i as f64 / STRETCH_SAMPLES as f64;
        let u = 1.0 - t;
        out.push(add(
            add(scale(p0, u * u * u), scale(p1, 3.0 * u * u * t)),
            add(scale(p2, 3.0 * u * t * t), scale(p3, t * t * t)),
        ));
    }
}

/// Where a wire leaves `r` for a clip at `toward` that it runs through along
/// `d`: by the side facing along `d`, when the clip lies that way of it (a
/// ribbon gathers wires leaving their windows side by side); else by the side
/// facing the clip.
fn leave(r: crate::geom::Rect, toward: Point, d: Point) -> (Point, Point) {
    let axis = if d.x.abs() >= d.y.abs() {
        Point::new(d.x.signum(), 0.0)
    } else {
        Point::new(0.0, d.y.signum())
    };
    let c = r.centre();
    let reach = if axis.x != 0.0 { r.width() } else { r.height() } * 0.5;
    if dot(sub(toward, c), axis) > reach {
        let p = add(c, scale(axis, reach));
        (p, axis)
    } else {
        crate::bundle::anchor(r, toward)
    }
}

/// Route the wire `pair` through the clips holding it, or `None` when none
/// does. It visits them nearest first from its source, runs straight through
/// each in its slot (`spacing` apart, along the clip's angle, whichever way it
/// travels), and curves between them and out to the windows, leaving each
/// window by the side facing its first (or last) clip.
pub fn route(
    edge: &EdgeEnds<'_>,
    pair: &Pair,
    clips: &[(&str, &Clip)],
    spacing: f64,
) -> Option<ClipRoute> {
    let mut holding: Vec<(&str, &Clip)> = clips
        .iter()
        .copied()
        .filter(|(_, c)| c.holds(pair))
        .collect();
    if holding.is_empty() {
        return None;
    }
    // Nearest first, from the source.
    let src = edge.from_rect.centre();
    let dst = edge.to_rect.centre();
    let mut order: Vec<(&str, &Clip)> = Vec::with_capacity(holding.len());
    let mut at = src;
    while !holding.is_empty() {
        let i = (0..holding.len())
            .min_by(|&x, &y| {
                dist(at, holding[x].1.at())
                    .total_cmp(&dist(at, holding[y].1.at()))
                    .then_with(|| holding[x].0.cmp(holding[y].0))
            })
            .unwrap_or(0);
        let c = holding.remove(i);
        at = c.1.at();
        order.push(c);
    }
    // Each clip: where the wire enters and leaves it, and which way it runs.
    let half = spacing * 1.5;
    let passes: Vec<(Point, Point, Point)> = (0..order.len())
        .map(|i| {
            let c = order[i].1;
            let prev = if i == 0 { src } else { order[i - 1].1.at() };
            let next = order.get(i + 1).map_or(dst, |(_, n)| n.at());
            let d = c.along();
            let d = if dot(sub(next, prev), d) < 0.0 {
                scale(d, -1.0)
            } else {
                d
            };
            let slot = c.slot_offset(pair, spacing).unwrap_or(0.0);
            let mid = add(c.at(), scale(c.across(), slot));
            (sub(mid, scale(d, half)), add(mid, scale(d, half)), d)
        })
        .collect();

    let (first_in, _, first_d) = passes[0];
    let (_, last_out, last_d) = passes[passes.len() - 1];
    let (a, na) = leave(edge.from_rect, first_in, first_d);
    let (b, nb) = leave(edge.to_rect, last_out, scale(last_d, -1.0));
    let reach = |p: Point, q: Point| (dist(p, q) / 3.0).max(1e-3);
    let mut points = vec![a];
    let r = reach(a, first_in);
    cubic(
        a,
        add(a, scale(na, r)),
        sub(first_in, scale(first_d, r)),
        first_in,
        &mut points,
    );
    let mut hops = Vec::new();
    for (i, (_, out, d)) in passes.iter().enumerate() {
        points.push(*out);
        let Some((next_in, _, next_d)) = passes.get(i + 1) else {
            continue;
        };
        let start = points.len() - 1;
        let r = reach(*out, *next_in);
        cubic(
            *out,
            add(*out, scale(*d, r)),
            sub(*next_in, scale(*next_d, r)),
            *next_in,
            &mut points,
        );
        let mut stretch = points[start..].to_vec();
        let (mut from, mut to) = (order[i].0, order[i + 1].0);
        if from > to {
            std::mem::swap(&mut from, &mut to);
            stretch.reverse();
        }
        hops.push(Hop {
            from: from.to_string(),
            to: to.to_string(),
            points: stretch,
        });
    }
    let r = reach(last_out, b);
    cubic(
        last_out,
        add(last_out, scale(last_d, r)),
        add(b, scale(nb, r)),
        b,
        &mut points,
    );
    Some(ClipRoute { points, hops })
}

/// A tie mark: a short bar across the wires sharing a run between two clips.
#[derive(Clone, Debug, PartialEq)]
pub struct TieMark {
    pub a: Point,
    pub b: Point,
    /// The clips the run is between, the lesser id first.
    pub from: String,
    pub to: String,
}

/// The tie marks along every run two or more wires share between the same two
/// clips: as many as fit `every` world units apart, spaced evenly along the run
/// (`count` marks cut it into `count + 1` equal stretches), each reaching
/// `spacing / 2` past the outermost wires.
pub fn tie_marks(routes: &[&ClipRoute], every: f64, spacing: f64) -> Vec<TieMark> {
    let mut runs: BTreeMap<(&str, &str), Vec<&[Point]>> = BTreeMap::new();
    for r in routes {
        for h in &r.hops {
            runs.entry((h.from.as_str(), h.to.as_str()))
                .or_default()
                .push(&h.points);
        }
    }
    let mut marks = Vec::new();
    for ((from, to), wires) in &runs {
        if wires.len() < 2 || every <= 0.0 {
            continue;
        }
        let len = wires.iter().map(|w| crate::bundle::length(w)).sum::<f64>() / wires.len() as f64;
        let count = (len / every).floor() as usize;
        for k in 1..=count {
            let frac = k as f64 / (count + 1) as f64;
            let at: Vec<Point> = wires
                .iter()
                .filter_map(|w| crate::bundle::along(w, frac))
                .collect();
            // Across the run: perpendicular to where the wires head here.
            let ahead: Vec<Point> = wires
                .iter()
                .filter_map(|w| crate::bundle::along(w, (frac + 0.01).min(1.0)))
                .collect();
            let dir = at
                .iter()
                .zip(&ahead)
                .fold(Point::new(0.0, 0.0), |acc, (p, q)| add(acc, sub(*q, *p)));
            let l = dir.x.hypot(dir.y);
            if l <= 0.0 || at.is_empty() {
                continue;
            }
            let n = Point::new(-dir.y / l, dir.x / l);
            let centre = scale(
                at.iter().fold(Point::new(0.0, 0.0), |acc, p| add(acc, *p)),
                1.0 / at.len() as f64,
            );
            let (lo, hi) = at.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
                let t = dot(sub(*p, centre), n);
                (lo.min(t), hi.max(t))
            });
            marks.push(TieMark {
                a: add(centre, scale(n, lo - spacing * 0.5)),
                b: add(centre, scale(n, hi + spacing * 0.5)),
                from: (*from).to_string(),
                to: (*to).to_string(),
            });
        }
    }
    marks
}

/// A clip as drawn: a bar across its wires.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipBar {
    pub id: String,
    /// The bar's two ends, across the wires.
    pub a: Point,
    pub b: Point,
    pub pinned: bool,
    /// No wire runs through it this frame: drawn ghosted.
    pub ghosted: bool,
}

/// Each clip's bar, as wide as its slots plus a slot's room on each side;
/// `drawn` names the clips some wire runs through this frame.
pub fn bars(clips: &[(&str, &Clip)], drawn: &[&str], spacing: f64) -> Vec<ClipBar> {
    clips
        .iter()
        .map(|(id, c)| {
            let w = (c.strands.len().max(1) as f64 + 1.0) * spacing;
            let n = c.across();
            ClipBar {
                id: (*id).to_string(),
                a: sub(c.at(), scale(n, w * 0.5)),
                b: add(c.at(), scale(n, w * 0.5)),
                pinned: c.pinned,
                ghosted: !drawn.contains(id),
            }
        })
        .collect()
}

/// What a clip verb asks (`wall.clip.*`); nodes are already resolved to the
/// graph's node ids.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipOp {
    /// Place a clip at `at`, wires running at `angle` degrees, holding `wires`.
    Add {
        at: Point,
        angle: f64,
        wires: Vec<Pair>,
    },
    /// Put a wire in a clip.
    Tie {
        id: String,
        wire: Pair,
    },
    /// Take a wire out of a clip (an unpinned clip left empty goes).
    Untie {
        id: String,
        wire: Pair,
    },
    Move {
        id: String,
        at: Point,
    },
    /// Turn a clip to `angle` degrees, or by it when `by`.
    Rotate {
        id: String,
        angle: f64,
        by: bool,
    },
    Pin {
        id: String,
        on: bool,
    },
    Remove {
        id: String,
    },
    /// A tie line drawn from `from` to `to` (world units): across a clip it
    /// removes that clip; ending on a clip it ties the wires it crossed into
    /// that one; otherwise it places a clip where it crossed them.
    Cut {
        from: Point,
        to: Point,
    },
    /// Tie into a clip the wires its bar lies across (a clip dropped on a
    /// crossing of wires gathers them).
    Gather {
        id: String,
    },
}

/// What a tie line would do if let go now ([`preview`]).
#[derive(Clone, Debug, PartialEq)]
pub enum CutPreview {
    /// It crosses this clip: the clip goes.
    Remove(String),
    /// It ends on this clip: the wires it crossed go into it.
    Into(String, Vec<Pair>),
    /// A clip is placed holding the wires it crossed, at `at`, wires running at `angle`.
    Place {
        wires: Vec<Pair>,
        at: Point,
        angle: f64,
    },
    /// It crosses no wire and no clip.
    Nothing,
}

impl CutPreview {
    /// The wires it would tie, lit while the line is drawn.
    pub fn wires(&self) -> &[Pair] {
        match self {
            Self::Into(_, w) | Self::Place { wires: w, .. } => w,
            Self::Remove(_) | Self::Nothing => &[],
        }
    }
}

/// What a tie line from `from` to `to` would do to `clips`, given the wires
/// drawn ([`ClipContext`]).
pub fn preview(
    clips: &BTreeMap<String, Clip>,
    cx: &ClipContext,
    from: Point,
    to: Point,
) -> CutPreview {
    let ends_on = clip_at(clips, to, cx.spacing);
    let hit = clips.iter().find_map(|(id, c)| {
        let (a, b) = bar_of(c, cx.spacing);
        let (d, n) = (c.along(), cx.spacing * 1.5);
        // The bar's whole footprint: a box around it, along the wires.
        let corners = [
            sub(a, scale(d, n)),
            sub(b, scale(d, n)),
            add(b, scale(d, n)),
            add(a, scale(d, n)),
        ];
        let crosses =
            (0..4).any(|i| crossing(from, to, corners[i], corners[(i + 1) % 4]).is_some());
        (crosses && Some(id) != ends_on.as_ref()).then(|| id.clone())
    });
    if let Some(id) = hit {
        return CutPreview::Remove(id);
    }
    let crossed = crossed(&cx.drawn, from, to);
    if crossed.is_empty() {
        return CutPreview::Nothing;
    }
    if let Some(id) = ends_on {
        return CutPreview::Into(id, crossed.into_iter().map(|(w, _)| w).collect());
    }
    let at = scale(
        crossed
            .iter()
            .fold(Point::new(0.0, 0.0), |acc, (_, p)| add(acc, *p)),
        1.0 / crossed.len() as f64,
    );
    let line = sub(to, from);
    CutPreview::Place {
        wires: crossed.into_iter().map(|(w, _)| w).collect(),
        at,
        // The wires run across the line drawn over them.
        angle: snap_angle(line.y.atan2(line.x).to_degrees() + 90.0, 15.0),
    }
}

/// What a clip op reads of the wall: each wire's two ends (window centres),
/// to order strands; the wires drawn last frame, for a tie line to cross; and
/// the strand spacing in world units, for how big a clip is to hit.
#[derive(Clone, Debug, Default)]
pub struct ClipContext {
    pub ends: BTreeMap<Pair, (Point, Point)>,
    pub drawn: Vec<(Pair, Vec<Point>)>,
    pub spacing: f64,
}

/// Where segments `p1-p2` and `q1-q2` cross, if they do.
pub fn crossing(p1: Point, p2: Point, q1: Point, q2: Point) -> Option<Point> {
    let r = sub(p2, p1);
    let s = sub(q2, q1);
    let den = r.x * s.y - r.y * s.x;
    if den.abs() < 1e-12 {
        return None;
    }
    let qp = sub(q1, p1);
    let t = (qp.x * s.y - qp.y * s.x) / den;
    let u = (qp.x * r.y - qp.y * r.x) / den;
    ((0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)).then(|| add(p1, scale(r, t)))
}

/// The wires a tie line from `from` to `to` crosses, each once, with where.
pub fn crossed(drawn: &[(Pair, Vec<Point>)], from: Point, to: Point) -> Vec<(Pair, Point)> {
    let mut out: Vec<(Pair, Point)> = Vec::new();
    for (pair, pts) in drawn {
        if out.iter().any(|(p, _)| p == pair) {
            continue;
        }
        if let Some(at) = pts.windows(2).find_map(|w| crossing(from, to, w[0], w[1])) {
            out.push((pair.clone(), at));
        }
    }
    out
}

fn bar_of(c: &Clip, spacing: f64) -> (Point, Point) {
    let w = (c.strands.len().max(1) as f64 + 1.0) * spacing;
    let n = c.across();
    (
        sub(c.at(), scale(n, w * 0.5)),
        add(c.at(), scale(n, w * 0.5)),
    )
}

/// The clip a point is on (within a slot of its bar), if any.
pub fn clip_at(clips: &BTreeMap<String, Clip>, at: Point, spacing: f64) -> Option<String> {
    clips
        .iter()
        .map(|(id, c)| {
            let (a, b) = bar_of(c, spacing);
            let ab = sub(b, a);
            let t = (dot(sub(at, a), ab) / dot(ab, ab).max(1e-12)).clamp(0.0, 1.0);
            (id, dist(at, add(a, scale(ab, t))))
        })
        .filter(|(_, d)| *d <= spacing.max(1e-9) * 1.5)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(id, _)| id.clone())
}

fn get<'a>(clips: &'a mut BTreeMap<String, Clip>, id: &str) -> Result<&'a mut Clip, String> {
    clips.get_mut(id).ok_or_else(|| format!("no clip '{id}'"))
}

fn reorder(clips: &mut BTreeMap<String, Clip>, id: &str, ends: &BTreeMap<Pair, (Point, Point)>) {
    let Some(mut c) = clips.remove(id) else {
        return;
    };
    let others: Vec<&Clip> = clips.values().collect();
    order_strands(&mut c, ends, &others);
    clips.insert(id.to_string(), c);
}

/// Drop the unpinned clips holding nothing. Which went.
pub fn sweep(clips: &mut BTreeMap<String, Clip>) -> Vec<String> {
    let gone: Vec<String> = clips
        .iter()
        .filter(|(_, c)| !c.pinned && c.strands.is_empty())
        .map(|(id, _)| id.clone())
        .collect();
    for id in &gone {
        clips.remove(id);
    }
    gone
}

/// Take `wire` out of every clip, as when its pair's last edge was removed on
/// purpose (an unlink, `wall.graph.clear`); unpinned clips left empty go.
/// Whether any clip held it.
pub fn forget_wire(clips: &mut BTreeMap<String, Clip>, wire: &Pair) -> bool {
    let mut any = false;
    for c in clips.values_mut() {
        let before = c.strands.len();
        c.strands.retain(|p| p != wire);
        any |= c.strands.len() != before;
    }
    sweep(clips);
    any
}

/// Apply `op` to `clips`, saying what it did.
pub fn apply(
    clips: &mut BTreeMap<String, Clip>,
    op: ClipOp,
    cx: &ClipContext,
) -> Result<String, String> {
    let new_id = |clips: &BTreeMap<String, Clip>| {
        (1u64..)
            .map(|n| format!("c-{n}"))
            .find(|id| !clips.contains_key(id))
            .unwrap_or_default()
    };
    let finite = |p: Point, what: &str| {
        if p.x.is_finite() && p.y.is_finite() {
            Ok(())
        } else {
            Err(format!("{what} must be finite numbers"))
        }
    };
    match op {
        ClipOp::Add { at, angle, wires } => {
            finite(at, "a clip's place")?;
            if !angle.is_finite() {
                return Err("a clip's angle must be a finite number".to_string());
            }
            let id = new_id(clips);
            let mut c = Clip::new(at, angle);
            for w in wires {
                if !c.holds(&w) {
                    c.strands.push(w);
                }
            }
            let n = c.strands.len();
            // Placed holding nothing, it is pinned: an empty clip otherwise
            // goes at the next sweep.
            c.pinned = n == 0;
            clips.insert(id.clone(), c);
            reorder(clips, &id, &cx.ends);
            Ok(if n == 0 {
                format!("placed {id} holding nothing, pinned so it stays")
            } else {
                format!(
                    "placed {id} holding {n} wire{}",
                    if n == 1 { "" } else { "s" }
                )
            })
        }
        ClipOp::Tie { id, wire } => {
            let c = get(clips, &id)?;
            if c.holds(&wire) {
                return Err(format!("{id} already holds {}", wire.label()));
            }
            c.strands.push(wire.clone());
            reorder(clips, &id, &cx.ends);
            Ok(format!("tied {} into {id}", wire.label()))
        }
        ClipOp::Untie { id, wire } => {
            let c = get(clips, &id)?;
            if !c.holds(&wire) {
                return Err(format!("{id} does not hold {}", wire.label()));
            }
            c.strands.retain(|p| *p != wire);
            let gone = sweep(clips);
            Ok(format!(
                "untied {} from {id}{}",
                wire.label(),
                if gone.contains(&id) {
                    " (it held nothing more and went)"
                } else {
                    ""
                }
            ))
        }
        ClipOp::Move { id, at } => {
            finite(at, "a clip's place")?;
            let c = get(clips, &id)?;
            (c.x, c.y) = (at.x, at.y);
            reorder(clips, &id, &cx.ends);
            Ok(format!("moved {id} to {:.1} {:.1}", at.x, at.y))
        }
        ClipOp::Rotate { id, angle, by } => {
            if !angle.is_finite() {
                return Err("a clip's angle must be a finite number".to_string());
            }
            let c = get(clips, &id)?;
            c.angle = snap_angle(if by { c.angle + angle } else { angle }, 0.0);
            let a = c.angle;
            // Turned, its slots run the other way across: order them again.
            reorder(clips, &id, &cx.ends);
            Ok(format!("turned {id} to {a} degrees"))
        }
        ClipOp::Pin { id, on } => {
            get(clips, &id)?.pinned = on;
            if !on {
                sweep(clips);
            }
            Ok(format!("{} {id}", if on { "pinned" } else { "unpinned" }))
        }
        ClipOp::Remove { id } => {
            clips.remove(&id).ok_or_else(|| format!("no clip '{id}'"))?;
            Ok(format!("removed {id}"))
        }
        ClipOp::Cut { from, to } => match preview(clips, cx, from, to) {
            CutPreview::Remove(id) => {
                clips.remove(&id);
                Ok(format!("removed {id}"))
            }
            CutPreview::Nothing => Err("the tie line crosses no wire".to_string()),
            CutPreview::Into(id, wires) => {
                let c = get(clips, &id)?;
                let mut n = 0;
                for w in wires {
                    if !c.holds(&w) {
                        c.strands.push(w);
                        n += 1;
                    }
                }
                reorder(clips, &id, &cx.ends);
                Ok(format!(
                    "tied {n} more wire{} into {id}",
                    if n == 1 { "" } else { "s" }
                ))
            }
            CutPreview::Place { wires, at, angle } => {
                apply(clips, ClipOp::Add { at, angle, wires }, cx)
            }
        },
        ClipOp::Gather { id } => {
            let c = clips.get(&id).ok_or_else(|| format!("no clip '{id}'"))?;
            // Across the bar, reaching a slot past each end.
            let (a, b) = bar_of(c, cx.spacing);
            let n = c.across();
            let (a, b) = (sub(a, scale(n, cx.spacing)), add(b, scale(n, cx.spacing)));
            let new: Vec<Pair> = crossed(&cx.drawn, a, b)
                .into_iter()
                .map(|(w, _)| w)
                .filter(|w| !c.holds(w))
                .collect();
            if new.is_empty() {
                return Err(format!("{id} lies across no wire it does not hold"));
            }
            let k = new.len();
            get(clips, &id)?.strands.extend(new);
            reorder(clips, &id, &cx.ends);
            Ok(format!(
                "gathered {k} wire{} into {id}",
                if k == 1 { "" } else { "s" }
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Rect;

    fn near(a: Point, b: Point, eps: f64) -> bool {
        dist(a, b) < eps
    }

    fn clip(x: f64, y: f64, angle: f64, strands: &[(&str, &str)]) -> Clip {
        let mut c = Clip::new(Point::new(x, y), angle);
        c.strands = strands.iter().map(|(a, b)| Pair::new(a, b)).collect();
        c
    }

    #[test]
    fn a_pair_is_the_same_wire_either_way_round_and_angles_snap() {
        assert_eq!(Pair::new("ui@m2", "lead@m2"), Pair::new("lead@m2", "ui@m2"));
        assert_eq!(Pair::new("b", "a").label(), "a b");
        assert_eq!(snap_angle(97.0, 15.0), 90.0);
        assert_eq!(snap_angle(-15.0, 15.0), 345.0);
        assert_eq!(snap_angle(359.9, 15.0), 0.0);
        assert_eq!(snap_angle(33.3, 0.0), 33.3);
        let c = clip(0.0, 0.0, 0.0, &[("a", "b"), ("c", "d"), ("e", "f")]);
        assert_eq!(c.slot_offset(&Pair::new("a", "b"), 6.0), Some(-6.0));
        assert_eq!(c.slot_offset(&Pair::new("c", "d"), 6.0), Some(0.0));
        assert_eq!(c.slot_offset(&Pair::new("f", "e"), 6.0), Some(6.0));
        assert_eq!(c.slot_offset(&Pair::new("x", "y"), 6.0), None);
    }

    /// Three windows on the left, three on the right, wires crossing over.
    fn windows() -> Vec<(&'static str, Rect)> {
        vec![
            ("l1", Rect::new(0.0, 200.0, 40.0, 230.0)),
            ("l2", Rect::new(0.0, 100.0, 40.0, 130.0)),
            ("l3", Rect::new(0.0, 0.0, 40.0, 30.0)),
            ("r1", Rect::new(400.0, 200.0, 440.0, 230.0)),
            ("r2", Rect::new(400.0, 100.0, 440.0, 130.0)),
            ("r3", Rect::new(400.0, 0.0, 440.0, 30.0)),
        ]
    }

    fn ends_of<'a>(w: &[(&'a str, Rect)], f: &'a str, t: &'a str) -> EdgeEnds<'a> {
        let r = |id: &str| w.iter().find(|(x, _)| *x == id).unwrap().1;
        EdgeEnds {
            from: f,
            to: t,
            from_rect: r(f),
            to_rect: r(t),
        }
    }

    #[test]
    fn a_held_wire_runs_through_its_clips_in_its_slot_and_ends_on_its_windows() {
        let w = windows();
        let c1 = clip(
            150.0,
            115.0,
            0.0,
            &[("l1", "r1"), ("l2", "r2"), ("l3", "r3")],
        );
        let c2 = clip(
            250.0,
            115.0,
            0.0,
            &[("l1", "r1"), ("l2", "r2"), ("l3", "r3")],
        );
        let clips = [("c-1", &c1), ("c-2", &c2)];
        let e = ends_of(&w, "l1", "r1");
        let r = route(&e, &Pair::new("l1", "r1"), &clips, 6.0).unwrap();
        // The clip lies to l1's right, along the way its wires run: l1 leaves
        // by its right side, and r1 is entered by its left.
        assert!(
            near(r.points[0], Point::new(40.0, 215.0), 1e-9),
            "{:?}",
            r.points[0]
        );
        assert!(near(
            *r.points.last().unwrap(),
            Point::new(400.0, 215.0),
            1e-9
        ));
        // Through each clip in slot 0 (6 below the middle), straight along x.
        let through = |x: f64| {
            r.points
                .iter()
                .any(|p| near(*p, Point::new(x, 109.0), 1e-9))
        };
        assert!(through(141.0) && through(159.0) && through(241.0) && through(259.0));
        assert_eq!(r.hops.len(), 1);
        assert_eq!(
            (r.hops[0].from.as_str(), r.hops[0].to.as_str()),
            ("c-1", "c-2")
        );
        // Not held: no route.
        assert!(route(&e, &Pair::new("l1", "r2"), &clips, 6.0).is_none());
        // Back the other way it is the same slot, and the hop still runs c-1 -> c-2.
        let back = ends_of(&w, "r1", "l1");
        let rb = route(&back, &Pair::new("r1", "l1"), &clips, 6.0).unwrap();
        assert!(rb
            .points
            .iter()
            .any(|p| near(*p, Point::new(259.0, 109.0), 1e-9)));
        assert!(near(rb.hops[0].points[0], Point::new(159.0, 109.0), 1e-9));
    }

    #[test]
    fn wires_sharing_a_run_get_tie_marks_across_all_of_them() {
        let w = windows();
        let c1 = clip(
            100.0,
            115.0,
            0.0,
            &[("l1", "r1"), ("l2", "r2"), ("l3", "r3")],
        );
        let c2 = clip(
            340.0,
            115.0,
            0.0,
            &[("l1", "r1"), ("l2", "r2"), ("l3", "r3")],
        );
        let clips = [("c-1", &c1), ("c-2", &c2)];
        let routes: Vec<ClipRoute> = [("l1", "r1"), ("l2", "r2"), ("l3", "r3")]
            .iter()
            .map(|(f, t)| route(&ends_of(&w, f, t), &Pair::new(f, t), &clips, 6.0).unwrap())
            .collect();
        let refs: Vec<&ClipRoute> = routes.iter().collect();
        // A run of ~222 units, a mark every 60: three marks, evenly spaced.
        let marks = tie_marks(&refs, 60.0, 6.0);
        assert_eq!(marks.len(), 3, "{marks:?}");
        assert!(marks
            .iter()
            .all(|m| (m.from.as_str(), m.to.as_str()) == ("c-1", "c-2")));
        for m in &marks {
            // Vertical, across the three wires at 109, 115, 121, a half slot beyond.
            assert!((m.a.x - m.b.x).abs() < 1e-6, "{m:?}");
            let (lo, hi) = (m.a.y.min(m.b.y), m.a.y.max(m.b.y));
            assert!(
                (lo - 106.0).abs() < 1e-6 && (hi - 124.0).abs() < 1e-6,
                "{m:?}"
            );
        }
        // One wire alone on a run gets none.
        assert!(tie_marks(&refs[..1], 60.0, 6.0).is_empty());
    }

    #[test]
    fn strands_order_by_where_their_wires_come_from_or_keep_another_clips_order() {
        let mut c = clip(
            200.0,
            115.0,
            0.0,
            &[("l3", "r3"), ("l1", "r1"), ("l2", "r2")],
        );
        let w = windows();
        let ends: BTreeMap<Pair, (Point, Point)> = [("l1", "r1"), ("l2", "r2"), ("l3", "r3")]
            .iter()
            .map(|(f, t)| {
                let e = ends_of(&w, f, t);
                (Pair::new(f, t), (e.from_rect.centre(), e.to_rect.centre()))
            })
            .collect();
        order_strands(&mut c, &ends, &[]);
        // Across +y: the lowest (l3) first.
        assert_eq!(
            c.strands,
            vec![
                Pair::new("l3", "r3"),
                Pair::new("l2", "r2"),
                Pair::new("l1", "r1")
            ]
        );
        // A clip whose wires are all in another keeps that one's order.
        let model = clip(0.0, 0.0, 0.0, &[("l1", "r1"), ("l3", "r3"), ("l2", "r2")]);
        let mut sub_clip = clip(300.0, 115.0, 0.0, &[("l2", "r2"), ("l1", "r1")]);
        order_strands(&mut sub_clip, &ends, &[&model]);
        assert_eq!(
            sub_clip.strands,
            vec![Pair::new("l1", "r1"), Pair::new("l2", "r2")]
        );
    }

    #[test]
    fn a_clip_bar_spans_its_slots_and_one_no_wire_runs_through_is_ghosted() {
        let a = clip(100.0, 50.0, 90.0, &[("x", "y"), ("u", "v")]);
        let mut b = clip(0.0, 0.0, 0.0, &[]);
        b.pinned = true;
        let got = bars(&[("c-1", &a), ("c-2", &b)], &["c-1"], 6.0);
        // Wires run up (90 degrees): the bar lies along x, three slots wide.
        assert!(
            near(got[0].a, Point::new(109.0, 50.0), 1e-9),
            "{:?}",
            got[0]
        );
        assert!(near(got[0].b, Point::new(91.0, 50.0), 1e-9), "{:?}", got[0]);
        assert!(!got[0].ghosted && got[1].ghosted && got[1].pinned);
    }

    fn ctx() -> ClipContext {
        let w = windows();
        let ends = [("l1", "r1"), ("l2", "r2"), ("l3", "r3")]
            .iter()
            .map(|(f, t)| {
                let e = ends_of(&w, f, t);
                (Pair::new(f, t), (e.from_rect.centre(), e.to_rect.centre()))
            })
            .collect();
        // Three straight wires across, at y 215, 115, 15.
        let drawn = [("l1", "r1", 215.0), ("l2", "r2", 115.0), ("l3", "r3", 15.0)]
            .iter()
            .map(|(f, t, y)| {
                (
                    Pair::new(f, t),
                    vec![Point::new(40.0, *y), Point::new(400.0, *y)],
                )
            })
            .collect();
        ClipContext {
            ends,
            drawn,
            spacing: 6.0,
        }
    }

    #[test]
    fn a_tie_line_places_a_clip_ties_into_one_it_ends_on_and_removes_one_it_crosses() {
        let cx = ctx();
        let mut clips = BTreeMap::new();
        // Down across the lower two wires at x 150: a clip there, wires running along x.
        let said = apply(
            &mut clips,
            ClipOp::Cut {
                from: Point::new(150.0, 140.0),
                to: Point::new(150.0, 0.0),
            },
            &cx,
        )
        .unwrap();
        assert_eq!(said, "placed c-1 holding 2 wires");
        let c = &clips["c-1"];
        assert_eq!((c.x, c.y, c.angle), (150.0, 65.0, 0.0));
        assert_eq!(
            c.strands,
            vec![Pair::new("l3", "r3"), Pair::new("l2", "r2")]
        );
        // A line over the top wire ending on c-1 ties it in.
        let said = apply(
            &mut clips,
            ClipOp::Cut {
                from: Point::new(160.0, 240.0),
                to: Point::new(150.0, 66.0),
            },
            &cx,
        )
        .unwrap();
        assert_eq!(said, "tied 1 more wire into c-1");
        assert_eq!(clips["c-1"].strands.len(), 3);
        // A line across c-1 (and nothing ending on it) removes it.
        let said = apply(
            &mut clips,
            ClipOp::Cut {
                from: Point::new(140.0, 30.0),
                to: Point::new(160.0, 100.0),
            },
            &cx,
        )
        .unwrap();
        assert_eq!(said, "removed c-1");
        assert!(clips.is_empty());
        // Over nothing at all.
        assert!(apply(
            &mut clips,
            ClipOp::Cut {
                from: Point::new(150.0, 300.0),
                to: Point::new(150.0, 250.0),
            },
            &cx,
        )
        .is_err());
    }

    #[test]
    fn untying_the_last_strand_removes_an_unpinned_clip_and_ghosts_a_pinned_one() {
        let cx = ctx();
        let mut clips = BTreeMap::new();
        let w = Pair::new("l1", "r1");
        apply(
            &mut clips,
            ClipOp::Add {
                at: Point::new(200.0, 200.0),
                angle: 0.0,
                wires: vec![w.clone()],
            },
            &cx,
        )
        .unwrap();
        apply(
            &mut clips,
            ClipOp::Rotate {
                id: "c-1".into(),
                angle: -15.0,
                by: true,
            },
            &cx,
        )
        .unwrap();
        assert_eq!(clips["c-1"].angle, 345.0);
        let said = apply(
            &mut clips,
            ClipOp::Untie {
                id: "c-1".into(),
                wire: w.clone(),
            },
            &cx,
        )
        .unwrap();
        assert!(said.ends_with("(it held nothing more and went)"), "{said}");
        assert!(clips.is_empty());
        apply(
            &mut clips,
            ClipOp::Add {
                at: Point::new(0.0, 0.0),
                angle: 90.0,
                wires: vec![w.clone()],
            },
            &cx,
        )
        .unwrap();
        apply(
            &mut clips,
            ClipOp::Pin {
                id: "c-1".into(),
                on: true,
            },
            &cx,
        )
        .unwrap();
        assert!(forget_wire(&mut clips, &w));
        assert!(clips["c-1"].strands.is_empty(), "pinned: it stays, empty");
        apply(
            &mut clips,
            ClipOp::Pin {
                id: "c-1".into(),
                on: false,
            },
            &cx,
        )
        .unwrap();
        assert!(clips.is_empty(), "unpinned and empty: it goes");
        assert!(apply(&mut clips, ClipOp::Remove { id: "c-9".into() }, &cx).is_err());
    }

    #[test]
    fn a_clip_dropped_across_wires_gathers_them_and_a_preview_says_what_a_line_would_do() {
        let cx = ctx();
        let mut clips = BTreeMap::new();
        // Placed holding nothing, between two wires and reaching neither.
        apply(
            &mut clips,
            ClipOp::Add {
                at: Point::new(200.0, 65.0),
                angle: 0.0,
                wires: vec![],
            },
            &cx,
        )
        .unwrap();
        assert!(
            apply(&mut clips, ClipOp::Gather { id: "c-1".into() }, &cx).is_err(),
            "too short to reach a wire"
        );
        apply(
            &mut clips,
            ClipOp::Move {
                id: "c-1".into(),
                at: Point::new(200.0, 115.0),
            },
            &cx,
        )
        .unwrap();
        assert_eq!(
            apply(&mut clips, ClipOp::Gather { id: "c-1".into() }, &cx).unwrap(),
            "gathered 1 wire into c-1"
        );
        let p = preview(
            &clips,
            &cx,
            Point::new(300.0, 240.0),
            Point::new(300.0, 0.0),
        );
        assert!(
            matches!(&p, CutPreview::Place { wires, .. } if wires.len() == 3),
            "{p:?}"
        );
        assert_eq!(p.wires().len(), 3);
        let p = preview(
            &clips,
            &cx,
            Point::new(190.0, 100.0),
            Point::new(210.0, 130.0),
        );
        assert_eq!(p, CutPreview::Remove("c-1".into()));
        assert_eq!(
            preview(
                &clips,
                &cx,
                Point::new(300.0, 300.0),
                Point::new(300.0, 260.0)
            ),
            CutPreview::Nothing
        );
    }

    #[test]
    fn a_clip_turned_round_orders_its_strands_again_so_its_ribbon_does_not_cross() {
        let cx = ctx();
        let mut clips = BTreeMap::new();
        apply(
            &mut clips,
            ClipOp::Add {
                at: Point::new(200.0, 115.0),
                angle: 0.0,
                wires: vec![Pair::new("l1", "r1"), Pair::new("l3", "r3")],
            },
            &cx,
        )
        .unwrap();
        let before = clips["c-1"].strands.clone();
        apply(
            &mut clips,
            ClipOp::Rotate {
                id: "c-1".into(),
                angle: 180.0,
                by: true,
            },
            &cx,
        )
        .unwrap();
        let mut flipped = before.clone();
        flipped.reverse();
        assert_eq!(clips["c-1"].strands, flipped);
    }
}
