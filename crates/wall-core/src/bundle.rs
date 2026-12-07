//! Edge bundling for the wall's graph (`wall.graph`, edges v2, 2026-12-04): each
//! edge between two terminals as a curve routed through the wall's group tree,
//! after Holten's hierarchical edge bundling (2006).
//!
//! An edge's control points climb from its source through each group frame
//! that holds the source and not the target, and come back down through each
//! that holds the target and not the source. The lowest group holding both
//! (Holten's lowest common ancestor) is left out, as he advises, so two
//! terminals in one group are joined directly. A group's control point is the
//! middle of its frame's side facing the far end, so every edge leaving a group
//! towards the same place leaves by the same point, and the lines into a group
//! share one trunk. The polygon is pulled towards the straight line by
//! `1 - strength` (Holten's beta: `0` straight, `1` through every point) and
//! drawn as a clamped cubic B-spline, which starts and ends on the windows.
//!
//! A terminal in no group hangs off the root, which has no frame and no point:
//! an edge between two such terminals has no group to pass through and keeps
//! the single bowed cubic the graph drew before bundling, so a spawn, a link
//! and the message history between the same two windows stay apart. Force-
//! directed bundling (Holten and van Wijk, 2009) could gather those too, but it
//! iterates over every pair of edges and its result moves whenever any window
//! does, so dragging one terminal would re-flow lines elsewhere; the loose
//! terminals of a wall are few once agent teams group the rest.
//!
//! Everything here is plain data in world units: groups, rects and edges in,
//! curves out. It draws nothing.

use std::collections::HashMap;

use crate::geom::{Point, Rect};

/// Holten's default bundling strength.
pub const STRENGTH_DEFAULT: f64 = 0.85;

/// How many points a curve is drawn with.
pub const SAMPLES: usize = 32;

/// How deep a chain of groups is followed (a guard against a cycle).
const MAX_DEPTH: usize = 64;

/// The wall's group tree as bundling needs it: each group's parent and frame
/// (title header included), and the innermost group each terminal is in. Every
/// group is in the tree, framed or not: a group with no frame drawn (a freeform
/// one whose own members are all hidden) still holds what is nested in it, and
/// so still decides which groups an edge's two ends share.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroupTree {
    groups: HashMap<String, (Option<String>, Option<Rect>)>,
    homes: HashMap<String, String>,
}

impl GroupTree {
    /// An empty tree: every terminal hangs off the root.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add group `id`, nested in `parent` (if any), framed by `rect` (if drawn).
    pub fn group(&mut self, id: &str, parent: Option<&str>, rect: Option<Rect>) -> &mut Self {
        self.groups
            .insert(id.to_string(), (parent.map(str::to_string), rect));
        self
    }

    /// Say terminal `terminal` is a member of group `gid`.
    pub fn member(&mut self, terminal: &str, gid: &str) -> &mut Self {
        self.homes.insert(terminal.to_string(), gid.to_string());
        self
    }

    /// The groups holding `terminal`, innermost first, framed or not.
    pub fn chain(&self, terminal: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut at = self.homes.get(terminal).map(String::as_str);
        while let Some(gid) = at {
            let Some((parent, _)) = self.groups.get(gid) else {
                break;
            };
            if out.len() >= MAX_DEPTH || out.contains(&gid) {
                break;
            }
            out.push(gid);
            at = parent.as_deref();
        }
        out
    }

    fn rect(&self, gid: &str) -> Option<Rect> {
        self.groups.get(gid).and_then(|(_, r)| *r)
    }
}

/// Which way an edge bows when it passes through no group: kinds between the
/// same two windows then lie apart. `0.0` is straight.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bow(pub f64);

/// One edge to route: its two terminals and their windows (title bars included).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdgeEnds<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub from_rect: Rect,
    pub to_rect: Rect,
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

fn len(a: Point) -> f64 {
    a.x.hypot(a.y)
}

/// Where `r` is left to meet `toward`: the middle of the side facing it, and
/// that side's outward normal. A wide rect is left by its side only when the
/// other is truly beside it (the comparison is against its own shape).
pub fn anchor(r: Rect, toward: Point) -> (Point, Point) {
    let c = r.centre();
    let d = sub(toward, c);
    let (hw, hh) = ((r.width() * 0.5).max(1e-3), (r.height() * 0.5).max(1e-3));
    if (d.x / hw).abs() >= (d.y / hh).abs() {
        let s = if d.x < 0.0 { -1.0 } else { 1.0 };
        (Point::new(c.x + s * hw, c.y), Point::new(s, 0.0))
    } else {
        let s = if d.y < 0.0 { -1.0 } else { 1.0 };
        (Point::new(c.x, c.y + s * hh), Point::new(0.0, s))
    }
}

/// The middle of `r`'s side whose outward normal is `n` (an axis), and `n`.
fn side_of(r: Rect, n: Point) -> (Point, Point) {
    let c = r.centre();
    let p = if n.x != 0.0 {
        Point::new(if n.x < 0.0 { r.min_x } else { r.max_x }, c.y)
    } else {
        Point::new(c.x, if n.y < 0.0 { r.min_y } else { r.max_y })
    };
    (p, n)
}

/// The edge's control polygon: its window anchors, a lead out of each window
/// square to its side, and between them one point on each group frame it
/// passes through (none when it passes through no group, where `bow` bends
/// the leads to one side instead). A terminal in a group leaves by the side
/// its group's port is on, and the outermost port on each side is lifted
/// clear of its frame, so the edges between two groups share one straight run.
pub fn control_polygon(tree: &GroupTree, edge: &EdgeEnds<'_>, bow: Bow) -> Vec<Point> {
    let up = tree.chain(edge.from);
    let down = tree.chain(edge.to);
    // Strip the groups holding both: the lowest of them is the common ancestor.
    let shared = up
        .iter()
        .rev()
        .zip(down.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let up: Vec<Rect> = up[..up.len() - shared]
        .iter()
        .filter_map(|g| tree.rect(g))
        .collect();
    let down: Vec<Rect> = down[..down.len() - shared]
        .iter()
        .filter_map(|g| tree.rect(g))
        .collect();

    // Each side's points face the outermost box of the other side below the
    // ancestor: every edge between the same two groups uses the same two ports.
    let far_from = down.last().copied().unwrap_or(edge.to_rect).centre();
    let far_to = up.last().copied().unwrap_or(edge.from_rect).centre();
    let up_ports: Vec<(Point, Point)> = up.iter().map(|r| anchor(*r, far_from)).collect();
    let down_ports: Vec<(Point, Point)> = down.iter().map(|r| anchor(*r, far_to)).collect();
    let (a, na) = match up_ports.first() {
        Some((_, n)) => side_of(edge.from_rect, *n),
        None => anchor(edge.from_rect, far_from),
    };
    let (b, nb) = match down_ports.first() {
        Some((_, n)) => side_of(edge.to_rect, *n),
        None => anchor(edge.to_rect, far_to),
    };
    let span = len(sub(b, a)).max(1e-3);
    let size = edge
        .from_rect
        .width()
        .min(edge.from_rect.height())
        .min(edge.to_rect.width().min(edge.to_rect.height()));
    // Windows side by side leave a gap far narrower than they are: the leads
    // then reach into room sized by the windows, not by the gap.
    let room = (size * 0.25).max(span);

    let mut pts = vec![a];
    if up.is_empty() && down.is_empty() {
        let reach = room * 0.35;
        let dir = sub(b, a);
        let side = scale(Point::new(-dir.y, dir.x), bow.0 * room / span);
        pts.push(add(add(a, scale(na, reach)), side));
        pts.push(add(add(b, scale(nb, reach)), side));
    } else {
        // A shorter lead: the group ports carry the curve the rest of the way.
        let reach = (size * 0.25).min(span * 0.2);
        // The run between the outermost ports, lifted a fifth of the way along it.
        let out_from = up_ports.last().map_or(a, |p| p.0);
        let out_to = down_ports.last().map_or(b, |p| p.0);
        let lift = len(sub(out_to, out_from)) * 0.2;
        pts.push(add(a, scale(na, reach)));
        for (p, _) in &up_ports {
            pts.push(*p);
        }
        if let Some((p, n)) = up_ports.last() {
            pts.push(add(*p, scale(*n, lift)));
        }
        if let Some((p, n)) = down_ports.last() {
            pts.push(add(*p, scale(*n, lift)));
        }
        for (p, _) in down_ports.iter().rev() {
            pts.push(*p);
        }
        pts.push(add(b, scale(nb, reach)));
    }
    pts.push(b);
    pts
}

/// Pull `polygon` towards the straight line between its ends: `strength` `1`
/// keeps it, `0` lays every point on the line (Holten's straightening).
pub fn straighten(polygon: &[Point], strength: f64) -> Vec<Point> {
    let n = polygon.len();
    if n < 3 {
        return polygon.to_vec();
    }
    let beta = strength.clamp(0.0, 1.0);
    let (p0, pn) = (polygon[0], polygon[n - 1]);
    polygon
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let t = i as f64 / (n - 1) as f64;
            let line = add(p0, scale(sub(pn, p0), t));
            add(scale(*p, beta), scale(line, 1.0 - beta))
        })
        .collect()
}

/// The clamped uniform B-spline of degree `min(3, n - 1)` over `control`,
/// `samples + 1` points from the first control point to the last.
pub fn bspline(control: &[Point], samples: usize) -> Vec<Point> {
    let n = control.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![control[0]];
    }
    let k = 3.min(n - 1);
    // Clamped knots: k + 1 zeros, the interior ones evenly, k + 1 ones.
    let spans = n - k;
    let mut knots = Vec::with_capacity(n + k + 1);
    knots.extend(std::iter::repeat_n(0.0, k + 1));
    for i in 1..spans {
        knots.push(i as f64 / spans as f64);
    }
    knots.extend(std::iter::repeat_n(1.0, k + 1));
    let m = samples.max(1);
    (0..=m)
        .map(|s| {
            let u = s as f64 / m as f64;
            de_boor(control, &knots, k, u)
        })
        .collect()
}

fn de_boor(control: &[Point], knots: &[f64], k: usize, u: f64) -> Point {
    let n = control.len();
    // The span u falls in, the last one for u = 1.
    let mut span = k;
    while span < n - 1 && u >= knots[span + 1] {
        span += 1;
    }
    let mut d: Vec<Point> = (0..=k).map(|j| control[j + span - k]).collect();
    for r in 1..=k {
        for j in (r..=k).rev() {
            let i = j + span - k;
            let den = knots[i + k + 1 - r] - knots[i];
            let alpha = if den.abs() < 1e-12 {
                0.0
            } else {
                (u - knots[i]) / den
            };
            d[j] = add(scale(d[j - 1], 1.0 - alpha), scale(d[j], alpha));
        }
    }
    d[k]
}

/// What routes the wall's edges: the group tree, how strongly edges bundle
/// through it, and the clips a person placed ([`crate::clips`]), which route
/// the wires they hold instead.
#[derive(Clone, Debug, PartialEq)]
pub struct Routing {
    pub tree: GroupTree,
    /// Holten's beta (`edgeBundling`): `0` straight, `1` through every port.
    pub strength: f64,
    /// The clips by id.
    pub clips: Vec<(String, crate::clips::Clip)>,
    /// World units between two strands in a clip (`clipSpacing` at this zoom).
    pub clip_spacing: f64,
    /// World units between tie marks along a shared run (`clipTieEvery` at this zoom).
    pub tie_every: f64,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            tree: GroupTree::new(),
            strength: STRENGTH_DEFAULT,
            clips: Vec::new(),
            clip_spacing: 6.0,
            tie_every: 120.0,
        }
    }
}

/// One wire to draw: the pair of graph nodes it joins, its windows, and how it
/// bows when nothing routes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Wire<'a> {
    pub pair: crate::clips::Pair,
    pub ends: EdgeEnds<'a>,
    pub bow: Bow,
    /// It runs from `pair.b` to `pair.a` (its `ends` the other way round).
    pub reversed: bool,
}

/// Every wire's curve, the tie marks and the clip bars, for one frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// One per wire, in the order given.
    pub curves: Vec<Vec<Point>>,
    pub ties: Vec<crate::clips::TieMark>,
    pub bars: Vec<crate::clips::ClipBar>,
}

impl Routing {
    /// The edge's curve, `samples + 1` points from the source window to the
    /// target's (bundled; clips are [`Self::layout`]'s).
    pub fn curve(&self, edge: &EdgeEnds<'_>, bow: Bow, samples: usize) -> Vec<Point> {
        curve(&self.tree, edge, bow, self.strength, samples)
    }

    /// Route every wire: through its clips when a clip holds its pair, else
    /// bundled through the group tree. Several wires of one pair (a spawn and
    /// a link, say) ride the same strand, and count once for the tie marks.
    pub fn layout(&self, wires: &[Wire<'_>]) -> Layout {
        let clips: Vec<(&str, &crate::clips::Clip)> =
            self.clips.iter().map(|(id, c)| (id.as_str(), c)).collect();
        let mut curves = Vec::with_capacity(wires.len());
        let mut routed: Vec<(crate::clips::Pair, crate::clips::ClipRoute)> = Vec::new();
        for w in wires {
            // A held wire is routed once per pair, from its `a` end, so every
            // kind and both directions between two nodes take the same path
            // through their clips; a reversed wire runs it backwards.
            let canonical = if w.reversed {
                EdgeEnds {
                    from: w.ends.to,
                    to: w.ends.from,
                    from_rect: w.ends.to_rect,
                    to_rect: w.ends.from_rect,
                }
            } else {
                w.ends
            };
            let known = routed
                .iter()
                .find(|(p, _)| *p == w.pair)
                .map(|(_, r)| r.clone());
            let route = known
                .or_else(|| crate::clips::route(&canonical, &w.pair, &clips, self.clip_spacing));
            match route {
                Some(r) => {
                    let mut points = r.points.clone();
                    if w.reversed {
                        points.reverse();
                    }
                    curves.push(points);
                    if !routed.iter().any(|(p, _)| *p == w.pair) {
                        routed.push((w.pair.clone(), r));
                    }
                }
                None => curves.push(self.curve(&w.ends, w.bow, SAMPLES)),
            }
        }
        let drawn: Vec<&str> = clips
            .iter()
            .filter(|(_, c)| routed.iter().any(|(p, _)| c.holds(p)))
            .map(|(id, _)| *id)
            .collect();
        let refs: Vec<&crate::clips::ClipRoute> = routed.iter().map(|(_, r)| r).collect();
        Layout {
            curves,
            ties: crate::clips::tie_marks(&refs, self.tie_every, self.clip_spacing),
            bars: crate::clips::bars(&clips, &drawn, self.clip_spacing),
        }
    }
}

/// The edge's curve, `samples + 1` points from the source window to the target's.
pub fn curve(
    tree: &GroupTree,
    edge: &EdgeEnds<'_>,
    bow: Bow,
    strength: f64,
    samples: usize,
) -> Vec<Point> {
    let polygon = control_polygon(tree, edge, bow);
    // A curve through no group is the bowed cubic itself: straightening it
    // would only flatten the bow that keeps kinds apart.
    let polygon = if polygon.len() > 4 {
        straighten(&polygon, strength)
    } else {
        polygon
    };
    bspline(&polygon, samples)
}

/// How long a curve is.
pub fn length(points: &[Point]) -> f64 {
    points.windows(2).map(|w| len(sub(w[1], w[0]))).sum()
}

/// The point `frac` of the way along `points` by length (`0` its start, `1` its end).
pub fn along(points: &[Point], frac: f64) -> Option<Point> {
    let first = *points.first()?;
    if frac <= 0.0 {
        return Some(first);
    }
    if frac >= 1.0 {
        return points.last().copied();
    }
    let total = length(points);
    if total <= 0.0 {
        return Some(first);
    }
    let mut left = frac * total;
    for w in points.windows(2) {
        let seg = len(sub(w[1], w[0]));
        if left <= seg && seg > 0.0 {
            return Some(add(w[0], scale(sub(w[1], w[0]), left / seg)));
        }
        left -= seg;
    }
    points.last().copied()
}

/// The stretch of `points` between fractions `from` and `to` of its length.
pub fn stretch(points: &[Point], from: f64, to: f64) -> Vec<Point> {
    let (from, to) = (from.clamp(0.0, 1.0), to.clamp(0.0, 1.0));
    if points.len() < 2 || to <= from {
        return Vec::new();
    }
    let total = length(points);
    let (a, b) = (from * total, to * total);
    let mut out = Vec::new();
    out.extend(along(points, from));
    let mut walked = 0.0;
    for w in points.windows(2) {
        walked += len(sub(w[1], w[0]));
        if walked >= b {
            break;
        }
        if walked > a {
            out.push(w[1]);
        }
    }
    out.extend(along(points, to));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: Point, b: Point) -> bool {
        (a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9
    }

    fn ends<'a>(from: &'a str, fr: Rect, to: &'a str, tr: Rect) -> EdgeEnds<'a> {
        EdgeEnds {
            from,
            to,
            from_rect: fr,
            to_rect: tr,
        }
    }

    #[test]
    fn the_spline_starts_and_ends_on_its_end_points_and_a_cubic_is_bezier() {
        let c = [
            Point::new(0.0, 0.0),
            Point::new(1.0, 2.0),
            Point::new(3.0, 2.0),
            Point::new(4.0, 0.0),
        ];
        let p = bspline(&c, 10);
        assert_eq!(p.len(), 11);
        assert!(near(p[0], c[0]) && near(p[10], c[3]));
        // Four points, clamped, degree three: the Bezier's midpoint.
        assert!(near(p[5], Point::new(2.0, 1.5)), "{:?}", p[5]);
        // Two points: the straight line.
        let line = bspline(&[c[0], c[3]], 4);
        assert!(near(line[2], Point::new(2.0, 0.0)));
        // Seven points stay inside their hull and are continuous.
        let many: Vec<Point> = (0..7)
            .map(|i| Point::new(i as f64, if i % 2 == 0 { 0.0 } else { 3.0 }))
            .collect();
        let p = bspline(&many, 60);
        assert!(near(p[0], many[0]) && near(p[60], many[6]));
        assert!(p.iter().all(|q| q.y >= -1e-9 && q.y <= 3.0 + 1e-9));
        let steps: Vec<f64> = p.windows(2).map(|w| len(sub(w[1], w[0]))).collect();
        assert!(steps.iter().all(|s| *s < 1.0), "{steps:?}");
    }

    #[test]
    fn straightening_runs_from_the_polygon_to_the_line_between_its_ends() {
        let poly = [
            Point::new(0.0, 0.0),
            Point::new(5.0, 10.0),
            Point::new(10.0, 0.0),
        ];
        assert_eq!(straighten(&poly, 1.0), poly.to_vec());
        let flat = straighten(&poly, 0.0);
        assert!(near(flat[1], Point::new(5.0, 0.0)));
        let half = straighten(&poly, 0.5);
        assert!(near(half[1], Point::new(5.0, 5.0)));
        assert!(near(half[0], poly[0]) && near(half[2], poly[2]));
    }

    #[test]
    fn a_group_chain_runs_innermost_first_and_survives_a_cycle() {
        let r = Rect::new(0.0, 0.0, 1.0, 1.0);
        let mut t = GroupTree::new();
        t.group("g-1", None, Some(r))
            .group("g-2", Some("g-1"), Some(r))
            .group("g-3", Some("g-2"), Some(r))
            .member("t1", "g-3");
        assert_eq!(t.chain("t1"), ["g-3", "g-2", "g-1"]);
        assert!(t.chain("loose").is_empty());
        let mut c = GroupTree::new();
        c.group("a", Some("b"), Some(r))
            .group("b", Some("a"), Some(r))
            .member("t", "a");
        assert_eq!(c.chain("t"), ["a", "b"]);
    }

    /// Two groups side by side, three terminals in each.
    fn two_groups() -> (GroupTree, Vec<(&'static str, Rect)>) {
        let mut t = GroupTree::new();
        t.group("left", None, Some(Rect::new(0.0, 0.0, 100.0, 300.0)))
            .group("right", None, Some(Rect::new(400.0, 0.0, 500.0, 300.0)));
        let mut wins = Vec::new();
        for (i, id) in ["a1", "a2", "a3"].into_iter().enumerate() {
            let y = 10.0 + 100.0 * i as f64;
            wins.push((id, Rect::new(10.0, y, 90.0, y + 80.0)));
            t.member(id, "left");
        }
        for (i, id) in ["b1", "b2", "b3"].into_iter().enumerate() {
            let y = 10.0 + 100.0 * i as f64;
            wins.push((id, Rect::new(410.0, y, 490.0, y + 80.0)));
            t.member(id, "right");
        }
        (t, wins)
    }

    #[test]
    fn edges_between_two_groups_share_their_ports_and_bundle_into_one_trunk() {
        let (t, wins) = two_groups();
        let rect = |id: &str| wins.iter().find(|(w, _)| *w == id).unwrap().1;
        let pairs = [("a1", "b3"), ("a2", "b1"), ("a3", "b2")];
        let polys: Vec<Vec<Point>> = pairs
            .iter()
            .map(|(f, to)| control_polygon(&t, &ends(f, rect(f), to, rect(to)), Bow(0.0)))
            .collect();
        for p in &polys {
            // anchor, lead, left port, its lift, the right's lift, right port, lead, anchor
            assert_eq!(p.len(), 8, "{p:?}");
            assert!(near(p[2], Point::new(100.0, 150.0)), "left port {:?}", p[2]);
            assert!(near(p[3], Point::new(160.0, 150.0)), "left lift {:?}", p[3]);
            assert!(
                near(p[4], Point::new(340.0, 150.0)),
                "right lift {:?}",
                p[4]
            );
            assert!(
                near(p[5], Point::new(400.0, 150.0)),
                "right port {:?}",
                p[5]
            );
            // Each window leaves by the side its group's port is on.
            assert_eq!(p[0].x, 90.0, "{:?}", p[0]);
            assert_eq!(p[7].x, 410.0, "{:?}", p[7]);
        }
        // Bundled, the three curves gather mid-way between the groups: far
        // closer together there than their windows are.
        let mids: Vec<Point> = pairs
            .iter()
            .map(|(f, to)| {
                let c = curve(&t, &ends(f, rect(f), to, rect(to)), Bow(0.0), 0.85, 64);
                c[32]
            })
            .collect();
        let spread = |ps: &[Point]| {
            let ys: Vec<f64> = ps.iter().map(|p| p.y).collect();
            ys.iter().cloned().fold(f64::MIN, f64::max)
                - ys.iter().cloned().fold(f64::MAX, f64::min)
        };
        assert!(spread(&mids) < 40.0, "{mids:?}");
        // Unbundled (strength 0) they are three straight lines, apart.
        let straight: Vec<Point> = pairs
            .iter()
            .map(|(f, to)| curve(&t, &ends(f, rect(f), to, rect(to)), Bow(0.0), 0.0, 64)[32])
            .collect();
        assert!(
            spread(&straight) > 2.0 * spread(&mids),
            "{straight:?} {mids:?}"
        );
    }

    #[test]
    fn the_common_ancestor_is_left_out_and_nested_groups_each_add_a_port() {
        let mut t = GroupTree::new();
        t.group("outer", None, Some(Rect::new(0.0, 0.0, 1000.0, 400.0)))
            .group(
                "l",
                Some("outer"),
                Some(Rect::new(10.0, 10.0, 300.0, 390.0)),
            )
            .group("ll", Some("l"), Some(Rect::new(20.0, 20.0, 150.0, 380.0)))
            .group(
                "r",
                Some("outer"),
                Some(Rect::new(700.0, 10.0, 990.0, 390.0)),
            )
            .member("x", "ll")
            .member("y", "r")
            .member("z", "outer");
        let x = Rect::new(30.0, 100.0, 140.0, 200.0);
        let y = Rect::new(800.0, 100.0, 900.0, 200.0);
        let z = Rect::new(400.0, 100.0, 600.0, 200.0);
        // x -> y: up through ll and l, down through r; outer is shared.
        let p = control_polygon(&t, &ends("x", x, "y", y), Bow(0.0));
        assert_eq!(p.len(), 9, "{p:?}");
        assert!(near(p[2], Point::new(150.0, 200.0)), "{:?}", p[2]);
        assert!(near(p[3], Point::new(300.0, 200.0)), "{:?}", p[3]);
        assert!(near(p[6], Point::new(700.0, 200.0)), "{:?}", p[6]);
        // y -> z: z sits in outer itself, so only r's port and its lift.
        assert_eq!(
            control_polygon(&t, &ends("y", y, "z", z), Bow(0.0)).len(),
            6
        );
        // A group with no frame drawn still holds what is nested in it: with P
        // frameless, x (in C, in P, in R) and y (in R) still share R.
        let mut gap = t.clone();
        gap.group("p", Some("outer"), None)
            .group("c", Some("p"), Some(Rect::new(20.0, 20.0, 150.0, 380.0)))
            .member("x", "c");
        assert_eq!(gap.chain("x"), ["c", "p", "outer"]);
        let p = control_polygon(&gap, &ends("x", x, "z", z), Bow(0.0));
        // anchor, lead, c's port, its lift, lead, anchor: no outer port.
        assert_eq!(p.len(), 6, "{p:?}");
        assert!(near(p[2], Point::new(150.0, 200.0)), "{:?}", p[2]);
        // Two terminals in one group join directly, as two loose ones do.
        let mut same = GroupTree::new();
        same.group("g", None, Some(Rect::new(0.0, 0.0, 1000.0, 400.0)))
            .member("p", "g")
            .member("q", "g");
        assert_eq!(
            control_polygon(&same, &ends("p", x, "q", y), Bow(0.0)).len(),
            4
        );
    }

    #[test]
    fn an_edge_through_no_group_is_the_bowed_cubic_each_kind_to_its_side() {
        let t = GroupTree::new();
        let left = Rect::new(0.0, 0.0, 40.0, 30.0);
        let right = Rect::new(100.0, 5.0, 140.0, 35.0);
        let below = Rect::new(0.0, -100.0, 40.0, -70.0);
        let p = curve(&t, &ends("l", left, "r", right), Bow(0.0), 0.85, 10);
        assert!(near(p[0], Point::new(40.0, 15.0)) && near(p[10], Point::new(100.0, 20.0)));
        let p = curve(&t, &ends("l", left, "b", below), Bow(0.0), 0.85, 10);
        assert!(near(p[0], Point::new(20.0, 0.0)) && near(p[10], Point::new(20.0, -70.0)));
        let mid = |f, fr, to, tr, bow| curve(&t, &ends(f, fr, to, tr), Bow(bow), 0.85, 10)[5];
        let straight = mid("l", left, "r", right, 0.0);
        let there = mid("l", left, "r", right, 0.14);
        let back = mid("r", right, "l", left, 0.14);
        assert!((there.y - straight.y).abs() > 4.0, "{there:?} {straight:?}");
        assert!((there.y - straight.y).signum() != (back.y - straight.y).signum());
    }

    #[test]
    fn along_and_stretch_walk_a_curve_by_its_length() {
        let pts = [
            Point::new(0.0, 0.0),
            Point::new(10.0, 0.0),
            Point::new(10.0, 30.0),
        ];
        assert_eq!(length(&pts), 40.0);
        assert!(near(along(&pts, 0.0).unwrap(), pts[0]));
        assert!(near(along(&pts, 0.25).unwrap(), Point::new(10.0, 0.0)));
        assert!(near(along(&pts, 0.5).unwrap(), Point::new(10.0, 10.0)));
        assert!(near(along(&pts, 1.0).unwrap(), pts[2]));
        let s = stretch(&pts, 0.125, 0.5);
        assert_eq!(
            s,
            vec![
                Point::new(5.0, 0.0),
                Point::new(10.0, 0.0),
                Point::new(10.0, 10.0)
            ]
        );
        assert!(stretch(&pts, 0.5, 0.5).is_empty());
        assert!(along(&[], 0.5).is_none());
    }

    #[test]
    fn both_ways_between_two_nodes_run_one_route_through_their_clips() {
        use crate::clips::{Clip, Pair};
        let (l, r) = (
            Rect::new(0.0, 0.0, 40.0, 30.0),
            Rect::new(400.0, 0.0, 440.0, 30.0),
        );
        let pair = Pair::new("a", "b");
        // Three clips, placed so nearest-first from each end would visit them
        // in different orders.
        let clips: Vec<(String, Clip)> = [(150.0, 60.0), (220.0, -40.0), (300.0, 70.0)]
            .iter()
            .enumerate()
            .map(|(i, (x, y))| {
                let mut c = Clip::new(Point::new(*x, *y), 0.0);
                c.strands.push(pair.clone());
                (format!("c-{}", i + 1), c)
            })
            .collect();
        let routing = Routing {
            clips,
            ..Routing::default()
        };
        let wire = |from, to, fr, tr, reversed| Wire {
            pair: pair.clone(),
            ends: EdgeEnds {
                from,
                to,
                from_rect: fr,
                to_rect: tr,
            },
            bow: Bow(0.0),
            reversed,
        };
        let out = routing.layout(&[wire("ta", "tb", l, r, false), wire("tb", "ta", r, l, true)]);
        let mut back = out.curves[1].clone();
        back.reverse();
        assert_eq!(out.curves[0], back, "one path, run either way");
        // And the same path when only the reversed one is drawn (the forward
        // edge gone this frame): the route does not hang on which comes first.
        let alone = routing.layout(&[wire("tb", "ta", r, l, true)]);
        assert_eq!(alone.curves[0], out.curves[1]);
    }
}
