//! Satin columns between two rails.
//!
//! Every satin, however it was drawn, becomes a pair of rails sewn with zigzag
//! stitches between them:
//! - a single stroke: rails are its centerline offset by ± width/2;
//! - an Ink/Stitch-style satin column: a path with two rails (and optional
//!   rungs that keep the rails in step);
//! - a filled shape ("auto satin"): a ring with a hole uses outer and inner
//!   outlines as rails; a single ring is split at its two tips.
//!
//! The column is sewn as one continuous path: underlay passes (center walk,
//! contour, zigzag) followed by the top satin, with pull compensation and
//! short stitches on the inside of tight curves.

use crate::geom::{FillRule, P, Polyline, cross, point_inside, polyline_length};
use crate::params::underlay;
use super::fill::{Texture, noise};
use super::near::{self, Boxes};

#[derive(Clone, Debug)]
pub struct Rails {
    pub a: Polyline,
    pub b: Polyline,
    /// Rails are closed loops (e.g. a ring); first and last points coincide.
    pub closed: bool,
    /// Rung positions as (arc length on a, arc length on b), increasing.
    pub sync: Vec<(f64, f64)>,
}

impl Rails {
    /// Position along each edge of an open column at a point on one
    /// rail, as fractions of their lengths. The Scissors cut along the
    /// same row that the stitch planner finds between the rungs.
    pub(crate) fn row_fractions(&self, fraction: f64, on_b: bool) -> Option<(f64, f64)> {
        let along = Along::new(self)?;
        let (la, lb) = (along.a.len(), along.b.len());
        if self.closed || la <= 0. || lb <= 0. {
            return None;
        }
        let (a, b) = along.center_of(fraction * la, fraction * lb);
        let (sa, sb) = along.arcs(if on_b { b } else { a });
        Some((sa / la, sb / lb))
    }

    /// What the column covers, as rings: a closed one's two rails; an
    /// open one's rails joined at their ends, one ring.
    pub fn outline(&self) -> Vec<Polyline> {
        if self.closed {
            vec![self.a.clone(), self.b.clone()]
        } else {
            let mut ring = self.a.clone();
            ring.extend(self.b.iter().rev());
            vec![ring]
        }
    }
}

#[derive(Clone, Debug)]
pub struct SatinParams {
    /// Distance between zigzag peaks along the column, units.
    pub spacing: f64,
    /// Extra width per side, units.
    pub pull: f64,
    /// Underlay passes (`params::underlay` flags).
    pub underlay: u8,
    /// How far inside the rails the contour and zigzag underlay run, units.
    pub underlay_inset: f64,
    /// Distance between zigzag underlay peaks, in design units.
    pub underlay_spacing: f64,
    /// Underlay stitch length, units.
    pub run_len: f64,
    /// Shorten alternate stitches where needle points on a rail crowd together.
    pub short_stitches: bool,
    /// Split top stitches longer than this, units (auto-split for wide columns).
    pub split: Option<f64>,
    /// How far those splits (and the needle points of `rows`) stray from
    /// their regular stagger, 0 to 1.
    pub split_random: f64,
    /// Maximum variation of the top stitches on each rail, as fractions of width.
    pub edges: [f64; 2],
    /// How the top stitches cross the column.
    pub style: SatinStyle,
    /// How far the top stitches lean from square across the column,
    /// radians (0: straight across). Positive leans the far rail's end of
    /// each stitch on along the column.
    pub lean: f64,
    /// Share each step along the column evenly between the stitch over
    /// and the stitch back (a true zigzag). Otherwise one goes straight
    /// across and the other takes the whole step.
    pub even: bool,
    /// Sewn in turning rows, for a column too wide for a stitch straight
    /// across it (see [`super::turning`]): every stitch across is broken into
    /// stitches this long (units), their needle points staggered from row
    /// to row as a fill's are, so the rows still turn with the column and
    /// none is long enough to snag. `spacing` is then two rows' worth: the
    /// stitch over and the stitch back are a row each.
    pub rows: Option<f64>,
}

/// The pattern a satin column's top stitches make (Ink/Stitch's satin,
/// S-stitch and zigzag satin).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SatinStyle {
    /// Plain satin: each stitch straight across.
    #[default]
    Plain,
    /// S-stitch: every stitch across is split into a shallow S (three
    /// stitches, the middle one offset), a curvy, less shiny texture.
    SStitch,
    /// Zigzag: a lighter, open column, as a zigzag stitch rather than a
    /// solid satin: the spacing is multiplied up and nothing is split.
    Zigzag,
}

impl SatinStyle {
    pub fn name(self) -> &'static str {
        match self {
            SatinStyle::Plain => "satin",
            SatinStyle::SStitch => "s",
            SatinStyle::Zigzag => "zigzag",
        }
    }
    pub fn parse(s: &str) -> Option<SatinStyle> {
        match s {
            "satin" | "plain" => Some(SatinStyle::Plain),
            "s" | "sstitch" | "s-stitch" => Some(SatinStyle::SStitch),
            "zigzag" | "zz" => Some(SatinStyle::Zigzag),
            _ => None,
        }
    }
}

/// The most of a column's width a short stitch stops short by: where its
/// rail doesn't advance at all (the stitches fan from a corner), the
/// stitches either side of it are a full step apart half way across.
const SHORT_MOST: f64 = 0.5;
/// Underlay sits this far inside the rails (units) unless `underlay_inset`
/// says; never more than a quarter of the width.
pub const UNDERLAY_INSET: f64 = 4.0;
/// Zigzag underlay peak spacing, units.
pub const ZIGZAG_UNDERLAY_SPACING: f64 = crate::params::defaults::ZIGZAG_SPACING_MM * 10.0;

pub(crate) struct Arc<'a> {
    pts: &'a [P],
    cum: Vec<f64>,
    /// The boxes its edges are within, [`RAY_RUN`] to each: made when a
    /// first ray is cast at it.
    boxes: std::cell::OnceCell<Boxes>,
}

/// How many of a rail's edges a ray passes over together.
const RAY_RUN: usize = 8;

impl<'a> Arc<'a> {
    pub(crate) fn new(pts: &'a [P]) -> Self {
        let mut cum = Vec::with_capacity(pts.len());
        let mut s = 0.0;
        for (i, p) in pts.iter().enumerate() {
            if i > 0 {
                s += pts[i - 1].dist(*p);
            }
            cum.push(s);
        }
        Arc { pts, cum, boxes: std::cell::OnceCell::new() }
    }
    fn len(&self) -> f64 {
        *self.cum.last().unwrap_or(&0.0)
    }
    /// Distance along a ray and along this rail to the nearest hit.
    /// Reuse the cumulative lengths across all the rays for a column.
    pub(super) fn ray(&self, from: P, dir: P) -> Option<(f64, f64)> {
        let edges = self.pts.len().saturating_sub(1);
        let boxes = self.boxes.get_or_init(|| {
            let runs = (0..edges).step_by(RAY_RUN).map(|i| i..=(i + RAY_RUN).min(edges));
            Boxes::new(runs.map(|run| near::within(&self.pts[run])).collect())
        });
        let mut best: Option<(f64, f64)> = None;
        // (Only as far as it's met so far: further than any design is
        // across, to begin with.)
        let far = std::cell::Cell::new(1e7);
        boxes.each(
            |b| near::passes(b, from, from + dir * far.get()),
            |run| {
                let i = run * RAY_RUN;
                for (i, w) in self.pts[i..=(i + RAY_RUN).min(edges)].windows(2).enumerate().map(|(k, w)| (i + k, w)) {
                    let e = w[1] - w[0];
                    let den = cross(dir, e);
                    if den.abs() > 1e-12 {
                        let d = w[0] - from;
                        let s = cross(d, e) / den;
                        let t = cross(d, dir) / den;
                        if s > 1e-6 && (0.0..=1.0).contains(&t) && best.is_none_or(|(bs, _)| s < bs) {
                            best = Some((s, self.cum[i] + t * e.len()));
                            far.set(s);
                        }
                    }
                }
            },
        );
        best
    }

    pub(crate) fn at(&self, s: f64) -> P {
        let n = self.pts.len();
        if n == 1 {
            return self.pts[0];
        }
        let s = s.clamp(0.0, self.len());
        let i = self.cum.partition_point(|&c| c <= s).clamp(1, n - 1);
        let seg = self.cum[i] - self.cum[i - 1];
        let t = if seg > 1e-12 {
            (s - self.cum[i - 1]) / seg
        } else {
            0.0
        };
        self.pts[i - 1].lerp(self.pts[i], t)
    }
}

/// A column's length along its center, and where on each rail a distance
/// along it falls. Between sync points (rungs, or the offsets of a
/// centerline) each rail is followed in proportion, so stitches stay square
/// to the column even where one rail is much longer than the other (round
/// a bend).
pub(super) struct Along<'a> {
    a: Arc<'a>,
    b: Arc<'a>,
    /// Sync points as arc lengths on (a, b), first to last.
    syncs: Vec<(f64, f64)>,
    /// The center distance at each sync point.
    at: Vec<f64>,
    /// The distance along the longer rail at each sync point: of each
    /// stretch between sync points, whichever rail is longer there.
    long: Vec<f64>,
    pub(super) closed: bool,
}

impl<'a> Along<'a> {
    pub(super) fn new(r: &'a Rails) -> Option<Along<'a>> {
        if r.a.len() < 2 || r.b.len() < 2 {
            return None;
        }
        let (a, b) = (Arc::new(&r.a), Arc::new(&r.b));
        let mut syncs = vec![(0.0, 0.0)];
        for &(sa, sb) in &r.sync {
            let (pa, pb) = *syncs.last().unwrap();
            if sa > pa && sb > pb && sa < a.len() && sb < b.len() {
                syncs.push((sa, sb));
            }
        }
        syncs.push((a.len(), b.len()));
        let (mut at, mut long) = (vec![0.0], vec![0.0]);
        for w in syncs.windows(2) {
            let (da, db) = (w[1].0 - w[0].0, w[1].1 - w[0].1);
            at.push(at.last().unwrap() + (da + db) * 0.5);
            long.push(long.last().unwrap() + da.max(db));
        }
        Some(Along {
            a,
            b,
            syncs,
            at,
            long,
            closed: r.closed,
        })
    }

    pub(super) fn total(&self) -> f64 {
        *self.at.last().unwrap()
    }

    /// The column's length along its longer rail.
    fn longest(&self) -> f64 {
        *self.long.last().unwrap()
    }

    /// The center distance where the longer rail is `u` along: equal steps
    /// of `u` put needle points no further apart than the step on either
    /// rail, and exactly the step apart on the outside of a bend. (Before
    /// the column's start and past its end, one for one.)
    fn at_long(&self, u: f64) -> f64 {
        let longest = self.longest();
        if u <= 0.0 {
            return u;
        }
        if u >= longest {
            return self.total() + (u - longest);
        }
        let i = self
            .long
            .partition_point(|&c| c <= u)
            .clamp(1, self.long.len() - 1);
        let span = self.long[i] - self.long[i - 1];
        let t = if span > 1e-12 {
            (u - self.long[i - 1]) / span
        } else {
            0.0
        };
        self.at[i - 1] + t * (self.at[i] - self.at[i - 1])
    }

    /// The arc lengths on the rails at center distance `s` (past either
    /// end: the end, or on round a closed column).
    fn arcs(&self, s: f64) -> (f64, f64) {
        let total = self.total();
        let s = if self.closed && total > 0.0 {
            s.rem_euclid(total)
        } else {
            s.clamp(0.0, total)
        };
        let i = self
            .at
            .partition_point(|&c| c <= s)
            .clamp(1, self.at.len() - 1);
        let span = self.at[i] - self.at[i - 1];
        let t = if span > 1e-12 {
            (s - self.at[i - 1]) / span
        } else {
            0.0
        };
        let ((a0, b0), (a1, b1)) = (self.syncs[i - 1], self.syncs[i]);
        (a0 + t * (a1 - a0), b0 + t * (b1 - b0))
    }

    /// The center distance at each sync point, first to last.
    pub(super) fn places(&self) -> &[f64] {
        &self.at
    }

    /// The center distances `sa` along rail a and `sb` along rail b are at.
    pub(super) fn center_of(&self, sa: f64, sb: f64) -> (f64, f64) {
        let find = |s: f64, of: &dyn Fn(&(f64, f64)) -> f64| {
            let n = self.syncs.len();
            let i = self.syncs.partition_point(|x| of(x) <= s).clamp(1, n - 1);
            let (s0, s1) = (of(&self.syncs[i - 1]), of(&self.syncs[i]));
            let t = if s1 - s0 > 1e-12 { ((s - s0) / (s1 - s0)).clamp(0.0, 1.0) } else { 0.0 };
            self.at[i - 1] + t * (self.at[i] - self.at[i - 1])
        };
        (find(sa, &|x| x.0), find(sb, &|x| x.1))
    }

    /// [`Along::arcs`], counting on past a closed column's start: a way
    /// round and a bit is more than its length.
    pub(super) fn arcs_round(&self, s: f64) -> (f64, f64) {
        let total = self.total();
        let (a, b) = self.arcs(s);
        if !self.closed || total <= 0.0 {
            return (a, b);
        }
        let times = (s / total).floor();
        (a + times * self.a.len(), b + times * self.b.len())
    }

    /// The matched points on the rails at center distance `s`.
    fn pair(&self, s: f64) -> (P, P) {
        let (sa, sb) = self.arcs(s);
        (self.a.at(sa), self.b.at(sb))
    }

    /// [`Along::arcs`], where the end of a closed column is its end, not
    /// its start again.
    fn arcs_to(&self, s: f64) -> (f64, f64) {
        if s >= self.total() { (self.a.len(), self.b.len()) } else { self.arcs(s) }
    }

    /// [`Along::pair`], by [`Along::arcs_to`].
    fn pair_to(&self, s: f64) -> (P, P) {
        let (sa, sb) = self.arcs_to(s);
        (self.a.at(sa), self.b.at(sb))
    }
}

/// A column run the other way: from its end to its start.
pub fn reversed(r: &Rails) -> Rails {
    let (la, lb) = (polyline_length(&r.a), polyline_length(&r.b));
    Rails {
        a: r.a.iter().rev().copied().collect(),
        b: r.b.iter().rev().copied().collect(),
        closed: r.closed,
        sync: r
            .sync
            .iter()
            .rev()
            .map(|&(sa, sb)| (la - sa, lb - sb))
            .collect(),
    }
}

/// Matched points on both rails, evenly about `step` apart along the column
/// center.
pub fn pairs(r: &Rails, step: f64) -> Vec<(P, P)> {
    let Some(al) = Along::new(r) else {
        return Vec::new();
    };
    let total = al.total();
    let n = (total / step).ceil().max(1.0) as usize;
    let step = total / n as f64;
    let mut out: Vec<(P, P)> = (0..n).map(|k| al.pair(k as f64 * step)).collect();
    out.push((al.a.at(al.a.len()), al.b.at(al.b.len())));
    out
}

/// A column's flat end is a run of its outline from its tip to a corner
/// that turns at least [`FACE_TURN`] (radians, within [`FACE_CORNER`]
/// units), bending no more than [`FACE_BEND`] in all on the way, from 0.6
/// to 1.7 times as long as the column is wide there, and within 55° of
/// square to it ([`FACE_SHEAR`]: the cosine of the angle from the column's
/// own direction).
const FACE_BEND: f64 = 0.7;
const FACE_TURN: f64 = 0.5;
const FACE_CORNER: f64 = 2.0;
const FACE_LONG: (f64, f64) = (0.6, 1.7);
const FACE_SHEAR: f64 = 0.82;
/// How far the column's other side may curve in toward a flat end, of
/// the column's width.
const FACE_SAG: f64 = 0.12;
/// The stitches turn to lie along a flat end over this many times its
/// length.
pub(crate) const FACE_TURNING: f64 = 1.5;

/// `r`, a column made from a shape's own outline, with its ends where the
/// shape's are: `None` if they already are.
///
/// A stroke cut off at a slant (the foot of an e, level where the stroke
/// is still climbing; the arm of a k; the top of a v) has a sharp corner
/// and a blunt one, and what finds the column's ends takes the sharp one
/// for its tip: the cut then lies along one side, and the stitches fan in
/// to the point. The end is the cut. It's taken off the rail it was left
/// on, so the last stitch lies along it, and the stitches turn to meet it
/// over the last of the column instead of all at once: the same for every
/// column, however it was made.
pub fn flat_ends(r: &Rails, comp: &[Polyline]) -> Option<Rails> {
    if r.closed {
        return None;
    }
    let start = flat_start(r, comp);
    let back = reversed(start.as_ref().unwrap_or(r));
    let end = flat_start(&back, comp);
    (start.is_some() || end.is_some()).then(|| reversed(end.as_ref().unwrap_or(&back)))
}

/// A tip sampled partway along a flat end (the top of a J, for
/// example). Both rails run back along the same edge before turning
/// down the stroke. Start them at those corners, retaining any rungs
/// beyond the end. A real point or a rounded cap has no such edge.
fn split_face(r: &Rails, al: &Along) -> Option<Rails> {
    let across = (r.a[1] - r.a[0]).norm();
    let corner = |rail: &Arc, dir: P| {
        let k = rail.pts.windows(2).position(|w| {
            let v = w[1] - w[0];
            v.dot(dir) <= 0.0 || cross(dir, v).abs() > 1e-6
        })?;
        (k > 0).then_some(k)
    };
    let (i, j) = (corner(&al.a, across)?, corner(&al.b, -across)?);
    let (da, db) = (al.a.cum[i], al.b.cum[j]);
    let width = da + db;
    if !(1.0..=AUTO_MAX_WIDTH).contains(&width) {
        return None;
    }
    let side = |rail: &Arc, s: f64| (rail.at(s + 0.5 * width) - rail.at(s)).norm();
    let (a, b) = (side(&al.a, da), side(&al.b, db));
    if a.dot(b) < 0.9 || across.dot(a).abs().max(across.dot(b).abs()) > 0.3 {
        return None;
    }
    Some(Rails {
        a: r.a[i..].to_vec(),
        b: r.b[j..].to_vec(),
        closed: false,
        sync: r
            .sync
            .iter()
            .map(|&(a, b)| (a - da, b - db))
            .filter(|&(a, b)| a > 0.0 && b > 0.0)
            .collect(),
    })
}

/// [`flat_ends`], for the end a column starts at.
fn flat_start(r: &Rails, comp: &[Polyline]) -> Option<Rails> {
    let al = Along::new(r)?;
    let turn = |a: P, b: P| cross(a, b).atan2(a.dot(b));
    let tip = r.a[0].dist(r.b[0]);
    // How far `p` is from the segment from `a` to `b`.
    let off = |a: P, b: P, p: P| {
        let e = b - a;
        let len2 = e.dot(e);
        let t = if len2 > 0.0 {
            ((p - a).dot(e) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        a.lerp(b, t).dist(p)
    };
    // Only an end on the shape's own outline: one that's a cut across
    // the shape, where the column butts into another, stays where it is.
    let mid = r.a[0].lerp(r.b[0], 0.5);
    let on_outline = comp
        .iter()
        .flat_map(|ring| (0..ring.len()).map(move |i| (ring[i], ring[(i + 1) % ring.len()])))
        .any(|(a, b)| off(a, b, mid) < 0.3);
    if tip >= 1.0 && !on_outline {
        return None;
    }
    // The way a rail runs on from `from` along it, over half a width.
    let side = |x: &Arc, from: f64, width: f64| (x.at(from + 0.5 * width) - x.at(from)).norm();
    // A flat end left along rail `x`: how many of its points it runs to,
    // how long it is, and how wide the column is there.
    let face = |x: &Arc, y: &Arc| -> Option<(usize, f64, f64)> {
        let n = x.pts.len();
        // From the tip to the first corner the rail turns, however it
        // bends on the way (a piece of a round outline is an end too).
        let mut k = (1..n).find(|&i| x.cum[i] > 1e-6)?;
        let mut came = (x.pts[k] - x.pts[0]).norm();
        let mut bend = 0.0;
        loop {
            if k + 1 >= n {
                return None;
            }
            let leaves = (x.at(x.cum[k] + FACE_CORNER) - x.pts[k]).norm();
            if turn(came, leaves).abs() >= FACE_TURN {
                break;
            }
            if x.cum[k + 1] - x.cum[k] > 1e-6 {
                let on = (x.pts[k + 1] - x.pts[k]).norm();
                bend += turn(came, on).abs();
                if bend > FACE_BEND {
                    return None;
                }
                came = on;
            }
            k += 1;
        }
        let corner = x.pts[k];
        let long = x.pts[0].dist(corner);
        let width = y
            .pts
            .windows(2)
            .map(|w| off(w[0], w[1], corner))
            .fold(f64::INFINITY, f64::min);
        if width < 1.0
            || tip > 0.5 * long.min(width)
            || long < FACE_LONG.0 * width
            || long > (FACE_LONG.1 * width).min(AUTO_MAX_WIDTH)
        {
            return None;
        }
        // Its other side runs straight on to the tip, or bows out: one
        // that curves in toward the cut, as a serif's bracket does, is
        // the stroke flowing into a serif, whose own end is the column's.
        let far = y.at(long.min(y.len()));
        if far.dist(y.pts[0]) > 1e-6 {
            let along = (far - y.pts[0]).norm();
            let toward = cross(along, corner - y.pts[0]).signum();
            let sag = (1..8)
                .map(|i| cross(along, y.at(long * f64::from(i) / 8.0) - y.pts[0]) * toward)
                .fold(0.0, f64::max);
            if sag > FACE_SAG * width {
                return None;
            }
        }
        let sides = [side(x, x.cum[k], width), side(y, 0.0, width)];
        // (The corner by the way the rail leaves it; the column's
        // direction by the way its sides run over half its width.)
        let leaving = (x.at(x.cum[k] + (0.15 * width).max(1.5)) - corner).norm();
        let across = (corner - x.pts[0]).norm();
        if across.dot(leaving) > FACE_TURN.cos() || sides[0].dot(sides[1]) < 0.3 {
            return None;
        }
        let axis = (sides[0] + sides[1]).norm();
        (across.dot(axis).abs() <= FACE_SHEAR).then_some((k, long, width))
    };
    // (A column that comes to a point between two such runs alike is
    // pointed: neither is its end.)
    let (on_a, (k, long, width)) = match (face(&al.a, &al.b), face(&al.b, &al.a)) {
        (Some(a), Some(b)) if a.1 > 1.5 * b.1 => (true, a),
        (Some(a), Some(b)) if b.1 > 1.5 * a.1 => (false, b),
        (Some(a), None) => (true, a),
        (None, Some(b)) => (false, b),
        _ if tip < 1e-6 && on_outline => return split_face(r, &al),
        _ => return None,
    };
    // The rail the cut was on, from the cut's far corner; and the other
    // on to the cut's near one, past whatever short end the column had
    // there (a corner of it taken off).
    let (x, y) = if on_a { (&r.a, &r.b) } else { (&r.b, &r.a) };
    let on = x[k..].to_vec();
    let mut other = y.clone();
    if tip > 1e-6 {
        other.insert(0, x[0]);
    }
    let cut = if on_a { al.a.cum[k] } else { al.b.cum[k] };
    let (a, b, cut) = if on_a {
        (on, other, (cut, -tip))
    } else {
        (other, on, (-tip, cut))
    };
    let long = long.max(width);
    // The stitches square across from where the turn is over (a rung
    // there, from one rail to the nearest of the other), as they were
    // beyond it, and in proportion along each rail up to it.
    let margin = FACE_TURNING * long;
    let moved = |(sa, sb): (f64, f64)| (sa - cut.0, sb - cut.1);
    let (na, nb) = (Arc::new(&a), Arc::new(&b));
    let reach = 2.0 * (long + width);
    let nearest = |arc: &Arc, p: P, around: f64| -> f64 {
        let mut best = (f64::INFINITY, 0.0);
        for (i, w) in arc.pts.windows(2).enumerate() {
            // (Not a part of the rail far along it: a column that bends
            // back on itself has it near, but it isn't across.)
            if arc.cum[i + 1] < around - reach || arc.cum[i] > around + reach {
                continue;
            }
            let e = w[1] - w[0];
            let len2 = e.dot(e);
            let t = if len2 > 0.0 {
                ((p - w[0]).dot(e) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let d = w[0].lerp(w[1], t).dist(p);
            if d < best.0 {
                best = (d, arc.cum[i] + t * (arc.cum[i + 1] - arc.cum[i]));
            }
        }
        best.1
    };
    let steps = (na.len() / 2.0).ceil().max(1.0) as usize;
    let from = (1..steps)
        .map(|i| {
            let sa = na.len() * i as f64 / steps as f64;
            (sa, nearest(&nb, na.at(sa), sa))
        })
        .find(|&(sa, sb)| sa > 1.0 && sb > 1.0 && sb < nb.len() - 1.0 && (sa + sb) * 0.5 >= margin);
    let mut sync: Vec<(f64, f64)> = from.into_iter().collect();
    if let Some((fa, fb)) = from {
        sync.extend(
            r.sync
                .iter()
                .map(|&s| moved(s))
                .filter(|&(sa, sb)| sa > fa + 0.5 && sb > fb + 0.5),
        );
    }
    Some(Rails {
        a,
        b,
        closed: false,
        sync,
    })
}

/// How far columns' stitches are from square across them, on average,
/// degrees: 0 when each crosses its column at right angles. (A column
/// runs, at a stitch, the way the middles of the stitches either side of
/// it do.) Rails followed in proportion to their lengths drift out of step
/// where one turns a corner the other doesn't, and every stitch between
/// the corners leans.
pub fn lean(columns: &[Rails]) -> f64 {
    let (mut sum, mut count) = (0.0, 0usize);
    for r in columns {
        let ps = pairs(r, 8.0);
        let n = ps.len();
        if n < 3 {
            continue;
        }
        let mid = |k: usize| ps[k].0.lerp(ps[k].1, 0.5);
        for (k, &(a, b)) in ps.iter().enumerate() {
            let (before, after) = if r.closed {
                ((k + n - 1) % n, (k + 1) % n)
            } else if k == 0 || k == n - 1 {
                // (An open column's end stitches lie along its ends.)
                continue;
            } else {
                (k - 1, k + 1)
            };
            let along = mid(after) - mid(before);
            let across = b - a;
            if along.len() < 1e-6 || across.len() < 1.0 {
                continue;
            }
            let cos = (along.x * across.x + along.y * across.y) / (along.len() * across.len());
            sum += cos.abs().min(1.0).asin().to_degrees();
            count += 1;
        }
    }
    if count == 0 { 0.0 } else { sum / count as f64 }
}

/// A column with the fold taken out of its end. A ring opened at a seam
/// (a bowl, cut across where it's joined) may come as a column that
/// closes up on its own first stitch: each rail runs round to where it
/// began, and on from there along the seam to meet the other in a point
/// at the middle of it. There's nothing between them along the seam to
/// sew, and every stitch into the point lies along it, one on another: a
/// ridge of thread on a line. The column ends where each rail comes back
/// to its start instead, flat across the seam as it began.
pub fn unfolded(r: &Rails) -> Rails {
    let mut r = r.clone();
    if r.closed {
        return r;
    }
    // How many points back from a rail's end (`last`, or on from its
    // start) the rail passes the place its other end is, if it runs
    // straight from there into this end; and which way.
    let fold = |line: &[P], last: bool| -> Option<(usize, P)> {
        let n = line.len();
        let at = |k: usize| if last { line[n - 1 - k] } else { line[k] };
        let k = (1..n.saturating_sub(1)).find(|&k| at(k).dist(at(n - 1)) < 1.0)?;
        let out = at(k) - at(0);
        if out.len() < 1e-6 {
            return None;
        }
        let out = out.norm();
        (1..k)
            .all(|i| (at(i) - at(0)).dot(out.perp()).abs() < 0.5)
            .then_some((k, out))
    };
    for last in [true, false] {
        let (na, nb) = (r.a.len(), r.b.len());
        if na < 3 || nb < 3 {
            break;
        }
        let (ea, eb) = if last {
            (r.a[na - 1], r.b[nb - 1])
        } else {
            (r.a[0], r.b[0])
        };
        if ea.dist(eb) >= 1.0 {
            continue;
        }
        let (Some((ka, da)), Some((kb, db))) = (fold(&r.a, last), fold(&r.b, last)) else {
            continue;
        };
        // (From opposite sides: the two halves of the seam.)
        if da.dot(db) > -0.98 {
            continue;
        }
        if last {
            r.a.truncate(na - ka);
            r.b.truncate(nb - kb);
            let (la, lb) = (polyline_length(&r.a), polyline_length(&r.b));
            r.sync.retain(|&(sa, sb)| sa < la && sb < lb);
        } else {
            let (cut_a, cut_b) = (polyline_length(&r.a[..=ka]), polyline_length(&r.b[..=kb]));
            r.a.drain(..ka);
            r.b.drain(..kb);
            r.sync = r
                .sync
                .iter()
                .map(|&(sa, sb)| (sa - cut_a, sb - cut_b))
                .filter(|&(sa, sb)| sa > 0.0 && sb > 0.0)
                .collect();
        }
    }
    r
}

/// A column's end that's a cut further than this from square across it
/// (degrees) is a point instead: see [`pointed`]. (Up to here its last
/// stitches turn to lie along the cut, none of them further from square
/// than a stitch may lean; past it they'd have to.)
pub const POINT_SHEAR: f64 = 35.0;

/// An open column whose ends cut on a steep slant are points instead:
/// where its last stitch would lie more than `shear` degrees from square
/// across it (a stroke that ends against the side of another at a sharp
/// angle: the diagonals of a W, the arm of a k), the rail that stops
/// short runs on along the cut to the other's end. The column covers
/// what it did, but the cut is its side now, not its end: its stitches
/// stay square to it and shorten into the point, where they'd have swung
/// round to lie along the cut.
///
/// Only an end that's a cut through the shape (`cut` says, of the line
/// between the rails' ends): one that lies along the shape's own outline
/// is the stroke's end, and its stitches lie along it.
pub fn pointed(r: &Rails, shear: f64, cut: impl Fn(P, P) -> bool) -> Rails {
    let mut r = r.clone();
    if r.closed || r.a.len() < 2 || r.b.len() < 2 {
        return r;
    }
    // The way a rail runs into its end (`last`, or its start): from as far
    // back along it as the end is wide.
    let into = |line: &[P], last: bool, back: f64| -> P {
        let n = line.len();
        let at = |k: usize| if last { line[n - 1 - k] } else { line[k] };
        let (mut gone, mut k) = (0.0, 0);
        while k + 1 < n && gone + at(k).dist(at(k + 1)) < back {
            gone += at(k).dist(at(k + 1));
            k += 1;
        }
        let far = if k + 1 < n {
            let d = at(k).dist(at(k + 1));
            at(k).lerp(at(k + 1), if d > 1e-9 { (back - gone) / d } else { 0.0 })
        } else {
            at(k)
        };
        (at(0) - far).norm()
    };
    let limit = shear.to_radians().sin();
    for last in [true, false] {
        let (a, b) = if last {
            (r.a[r.a.len() - 1], r.b[r.b.len() - 1])
        } else {
            (r.a[0], r.b[0])
        };
        let width = a.dist(b);
        if width < 1.0 || !cut(a, b) {
            continue;
        }
        let out = into(&r.a, last, width) + into(&r.b, last, width);
        if out.len() < 1e-6 {
            continue;
        }
        // (How far rail b's end is ahead of rail a's, as a share of the
        // end's width: the sine of how far the end is from square.)
        let ahead = (b - a).dot(out.norm()) / width;
        if ahead.abs() <= limit {
            continue;
        }
        match (last, ahead > 0.0) {
            (true, true) => r.a.push(b),
            (true, false) => r.b.push(a),
            (false, true) => {
                // (Rail b's start is further out: it's the one that's
                // ahead, looking out of this end.)
                r.a.insert(0, b);
                r.sync.iter_mut().for_each(|s| s.0 += width);
            }
            (false, false) => {
                r.b.insert(0, a);
                r.sync.iter_mut().for_each(|s| s.1 += width);
            }
        }
    }
    r
}

/// How far apart along a rail [`square_rungs`] looks for a rung, and how
/// far either side of a point a rail's direction there is taken over
/// (units).
pub(super) const SQUARE_STEP: f64 = 5.0;
const SQUARE_TANGENT: f64 = 2.0;

/// Rungs that keep a column's stitches square to it, whatever its shape:
/// each crosses from one rail to the other at the same angle to both (the
/// chord of the circle that fits between them there), so on a straight it
/// is square across, on a taper or a swelling it splits the difference,
/// and round a corner the rungs fan. From every [`SQUARE_STEP`] along each
/// rail; those that are in step along both; and none nearer an open
/// column's end than the rails are out of step there, or than the column
/// is wide (its ends lie as the shape's do: square, and the rungs run
/// right up to it; on a slant, and the stitches come round to it over as
/// far as it sets one rail ahead).
pub fn square_rungs(r: &Rails) -> Vec<(f64, f64)> {
    square_rungs_bent(r, SQUARE_BEND_WEIGHT)
}

/// [`square_rungs`], with a bend of a radian in a rail counting `bent`
/// against its direction.
fn square_rungs_bent(r: &Rails, bent: f64) -> Vec<(f64, f64)> {
    if r.a.len() < 2 || r.b.len() < 2 {
        return Vec::new();
    }
    let (a, b) = (Arc::new(&r.a), Arc::new(&r.b));
    let tangent = |line: &Arc, s: f64| {
        let l = line.len();
        let at = |s: f64| line.at(if r.closed { s.rem_euclid(l) } else { s });
        (at(s + SQUARE_TANGENT) - at(s - SQUARE_TANGENT)).norm()
    };
    // How straight a rail runs at `s`: 1 for a straight one, less the more
    // it turns over [`SQUARE_BEND`] either side.
    let straight = |line: &Arc, s: f64| -> f64 {
        let l = line.len();
        let at = |s: f64| {
            line.at(if r.closed {
                s.rem_euclid(l)
            } else {
                s.clamp(0.0, l)
            })
        };
        let (u, v) = (
            (at(s) - at(s - SQUARE_BEND)).norm(),
            (at(s + SQUARE_BEND) - at(s)).norm(),
        );
        let turn = cross(u, v).atan2(u.dot(v)).abs();
        1.0 / (1.0 + bent * turn)
    };
    // Whether the column comes to a point at its start, and at its end.
    let point = (
        r.a[0].dist(r.b[0]) < 1.0,
        r.a[r.a.len() - 1].dist(r.b[r.b.len() - 1]) < 1.0,
    );
    let mut found: Vec<(f64, f64)> = Vec::new();
    for (near, far, swap) in [(&a, &b, false), (&b, &a, true)] {
        let (ln, lf) = (near.len(), far.len());
        let n = (ln / SQUARE_STEP).floor() as usize;
        for k in 1..n {
            let s = k as f64 * ln / n as f64;
            let (p, tn) = (near.at(s), tangent(near, s));
            // Square across from this rail first: which side the other
            // rail is, and about where.
            let Some((_, across, mut t)) = [tn.perp(), -tn.perp()]
                .into_iter()
                .filter_map(|d| {
                    far.ray(p, d).map(|(len, t)| (len, d, t))
                })
                .min_by(|x, y| x.0.total_cmp(&y.0))
            else {
                continue;
            };
            // Then at the same angle to both rails.
            let mut len = f64::INFINITY;
            for _ in 0..3 {
                let along = tn * straight(near, s) + tangent(far, t) * straight(far, t);
                if along.len() < 0.5 {
                    len = f64::INFINITY;
                    break;
                }
                let d = along.norm().perp();
                let d = if d.dot(across) < 0.0 { -d } else { d };
                match far.ray(p, d) {
                    Some((l, at)) => (len, t) = (l, at),
                    None => {
                        len = f64::INFINITY;
                        break;
                    }
                }
            }
            if len > AUTO_MAX_WIDTH * 1.2 {
                continue;
            }
            // No nearer an end than the rails are out of step there: the
            // stitches come round to a slanted end over as far as the
            // slant sets one rail ahead of the other (and right up to a
            // square one), or over the column's width if that's less (an
            // end cut so steep it runs along the column for a way).
            // (Nor does that hold at an end that's a point: there's no
            // last stitch there to come round to, and left to follow the
            // rails in proportion the stitches into it lie along it, a
            // hair apart, where square across it they shorten into it.)
            let (before, after) = ((s - t).abs(), ((ln - s) - (lf - t)).abs());
            if !r.closed
                && ((!point.0 && s.min(t) < before.min(len))
                    || (!point.1 && (ln - s).min(lf - t) < after.min(len)))
            {
                continue;
            }
            found.push(if swap { (t, s) } else { (s, t) });
        }
    }
    // The most of them that are in step along both rails.
    found.sort_by(|x, y| x.0.total_cmp(&y.0));
    let n = found.len();
    let mut best = vec![1usize; n];
    let mut from = vec![usize::MAX; n];
    for i in 0..n {
        for j in 0..i {
            if found[j].0 + 0.5 < found[i].0
                && found[j].1 + 0.5 < found[i].1
                && best[j] + 1 > best[i]
            {
                best[i] = best[j] + 1;
                from[i] = j;
            }
        }
    }
    let mut out = Vec::new();
    let mut at = (0..n).max_by_key(|&i| best[i]).unwrap_or(usize::MAX);
    while at != usize::MAX {
        out.push(found[at]);
        at = from[at];
    }
    out.reverse();
    out
}

/// How far either side of a point a rail's bend is measured (units), and
/// how much a bend of a radian there counts against it, for weighting the
/// two rails' directions in [`square_rungs`]: stitches cross a stroke
/// square to the side of it that runs straight, where the other bulges.
const SQUARE_BEND: f64 = 8.0;
const SQUARE_BEND_WEIGHT: f64 = 4.0;

/// A column needs no rung nearer than this (units along either rail) to
/// one it has.
const SQUARE_GAP: f64 = 10.0;

/// A column with [`square_rungs`] wherever it has none of its own: the
/// rungs it came with are kept (whatever found the column knew where its
/// strokes fork and end), and between them, where the rails would only be
/// followed in proportion, each square rung that's in step with them.
pub fn squared(r: &Rails) -> Rails {
    let mut sync = r.sync.clone();
    for (sa, sb) in square_rungs(r) {
        let clear = r
            .sync
            .iter()
            .all(|o| (o.0 - sa).abs() >= SQUARE_GAP && (o.1 - sb).abs() >= SQUARE_GAP);
        let i = sync.partition_point(|x| x.0 < sa);
        let after = i == 0 || (sync[i - 1].0 + 0.5 < sa && sync[i - 1].1 + 0.5 < sb);
        let before = i == sync.len() || (sa + 0.5 < sync[i].0 && sb + 0.5 < sync[i].1);
        if clear && after && before {
            sync.insert(i, (sa, sb));
        }
    }
    Rails {
        a: r.a.clone(),
        b: r.b.clone(),
        closed: r.closed,
        sync,
    }
}

/// A ring (a shape and its hole, sewn round between the two outlines)
/// whose stitches lean more than this on average, degrees, is cut into
/// columns instead, if those are squarer: a triangle with a triangle cut
/// out of it, a D. (An O's lean a few degrees where its stroke thickens.)
pub const RING_LEAN: f64 = 15.0;

/// Where a column's top stitches go: matched points on both rails, about
/// `step` apart along whichever rail is the longer there, so the outside
/// of a bend is covered as closely as a straight run is (and the inside
/// more closely: see the short stitches). Each stitch leans `lean` radians
/// from square across: its end on rail b is further along the column than
/// its end on rail a by the column's width there times tan(lean). At an
/// open column's ends the stitches fan from the corner, so the lean leaves
/// no gap.
pub fn pairs_leaning(r: &Rails, step: f64, lean: f64) -> Vec<(P, P)> {
    let t = lean.tan();
    let Some(al) = Along::new(r) else {
        return Vec::new();
    };
    let total = al.total();
    let longest = al.longest();
    if t.abs() < 1e-6 {
        let n = (longest / step).ceil().max(1.0) as usize;
        let mut out: Vec<(P, P)> = (0..n)
            .map(|k| al.pair(al.at_long(k as f64 * longest / n as f64)))
            .collect();
        out.push((al.a.at(al.a.len()), al.b.at(al.b.len())));
        return out;
    }
    // How far apart along the column a stitch's two ends are, where the
    // column is `s` along.
    let shift = |s: f64| {
        let (a, b) = al.pair(s);
        a.dist(b) * t
    };
    let widest = pairs(r, (total / 24.0).max(step))
        .iter()
        .map(|(a, b)| a.dist(*b))
        .fold(0.0, f64::max);
    // (A closed column has no ends to fan at.)
    let over = if al.closed {
        0.0
    } else {
        widest * t.abs() * 0.5
    };
    let span = longest + 2.0 * over;
    let n = (span / step).ceil().max(1.0) as usize;
    let step = span / n as f64;
    (0..=n)
        .map(|k| {
            let s = al.at_long(-over + k as f64 * step);
            let d = shift(s) * 0.5;
            (al.a.at(al.arcs(s - d).0), al.b.at(al.arcs(s + d).1))
        })
        .collect()
}

/// [`pairs_leaning`] for a column sewn in rows (see [`SatinParams::rows`]),
/// straight across: `step` apart measured square to the rows, at
/// whichever end of them moves on further, not along the rails. Into a
/// round end the rails come round to run along the rows, and stitches
/// `step` apart along them would lie closer and closer; these stay as far
/// apart there as anywhere.
fn pairs_rows(r: &Rails, step: f64) -> Vec<(P, P)> {
    let Some(al) = Along::new(r) else {
        return Vec::new();
    };
    let total = al.total();
    let m = (total / 3.0).ceil().max(1.0) as usize;
    let fine = total / m as f64;
    let last = (al.a.at(al.a.len()), al.b.at(al.b.len()));
    let at = |j: usize| if j == m { last } else { al.pair(j as f64 * fine) };
    // How far the rows have moved on, square to themselves, by each of
    // those.
    let mut cum = Vec::with_capacity(m + 1);
    cum.push(0.0);
    for j in 0..m {
        let ((a0, b0), (a1, b1)) = (at(j), at(j + 1));
        let d = ((b0 - a0).norm() + (b1 - a1).norm()).norm();
        let on = cross(d, a1 - a0).abs().max(cross(d, b1 - b0).abs());
        cum.push(cum[j] + on);
    }
    let across = cum[m];
    let n = (across / step).ceil().max(1.0) as usize;
    let mut out: Vec<(P, P)> = (0..n)
        .map(|k| {
            let u = k as f64 * across / n as f64;
            let j = cum.partition_point(|&c| c <= u).clamp(1, m);
            let span = cum[j] - cum[j - 1];
            let t = if span > 1e-12 { (u - cum[j - 1]) / span } else { 0.0 };
            al.pair((j as f64 - 1.0 + t) * fine)
        })
        .collect();
    out.push(last);
    out
}

/// Sew a column: underlay passes, then the top satin, as one continuous path.
pub fn column(r: &Rails, p: &SatinParams) -> Polyline {
    column_lapped(r, p, &NO_LAPS)
}

/// Where a column's stitches run on past its start and past its end: a
/// row of them there, from rail a's side to rail b's. (Under the column
/// it ends against: see `laps` in the planner.)
pub type Laps = [Option<(P, P)>; 2];
/// A column sewn from one of its ends to the other and no further.
pub const NO_LAPS: Laps = [None, None];

/// Underlay passes (tracking which end the needle finishes at) and unlapped,
/// unsplit top stitches for `column_lapped` and `column_with_laps`.
fn underlay_and_top(r: &Rails, p: &SatinParams) -> (Polyline, bool, Top) {
    let mut out: Polyline = Vec::new();
    // Where the needle is: start (false) or end (true) of the column.
    let mut at_end = false;
    let inset = |a: P, b: P| {
        let w = a.dist(b);
        // A quarter of the width at most: past it the two sides would meet
        // or cross in the middle and the pass would stop being an outline.
        let d = p.underlay_inset.min(w * 0.25);
        (a + (b - a).norm() * d, b + (a - b).norm() * d)
    };

    // Preserve direct rail sampling at or below the stock 2.5 mm length so
    // satin lettering column evaluation stays unchanged; for longer lengths,
    // sample finely and follow curves with `stitch_along` so tight curves
    // never cut across holes.
    let follow_curves = p.run_len > crate::params::defaults::SATIN_UNDERLAY_LEN_MM * 10.0;
    let underlay_step = if follow_curves { 3.0 } else { p.run_len };
    let stitch_pass = |pts: Polyline| {
        if follow_curves {
            crate::geom::stitch_along(&pts, p.run_len, crate::stitch::stroke::RUN_TOLERANCE)
        } else {
            pts
        }
    };
    if p.underlay & underlay::CENTER != 0 {
        let curve: Polyline = pairs(r, underlay_step)
            .into_iter()
            .map(|(a, b)| a.lerp(b, 0.5))
            .collect();
        let mut pass = stitch_pass(curve);
        if at_end {
            pass.reverse();
        }
        out.extend(pass);
        at_end = !at_end;
    }
    if p.underlay & underlay::CONTOUR != 0 {
        let ps: Vec<(P, P)> = pairs(r, underlay_step)
            .into_iter()
            .map(|(a, b)| inset(a, b))
            .collect();
        let side_a = stitch_pass(ps.iter().map(|q| q.0).collect());
        let side_b = stitch_pass(ps.iter().map(|q| q.1).collect());
        // Out along one side and back along the other: ends where it started.
        if at_end {
            out.extend(side_a.iter().rev());
            out.extend(side_b.iter());
        } else {
            out.extend(side_a.iter());
            out.extend(side_b.iter().rev());
        }
    }
    if p.underlay & underlay::ZIGZAG != 0 {
        let mut pass: Polyline = Vec::new();
        for (i, (a, b)) in pairs(r, p.underlay_spacing)
            .into_iter()
            .map(|(a, b)| inset(a, b))
            .enumerate()
        {
            pass.push(if i % 2 == 0 { a } else { b });
        }
        if at_end {
            pass.reverse();
        }
        out.extend(pass);
        at_end = !at_end;
    }

    // Top stitching.
    if let Some(len) = p.rows {
        // (Across a column sewn in rows, an underlay stitch from one side
        // to the other is as long as a top one would be: split as those
        // are.)
        out = split_long(&out, len);
        let mut full = Vec::new();
        let pts = top_even(r, p.spacing, p, Some(&mut full));
        return (out, at_end, Top { pts, full });
    }
    // A zigzag underlay stitch, or an edge run's crossing from one side to
    // the other, is nearly as long as the column is wide: split as the top
    // stitches are, and never left longer than a machine sews as one.
    out = split_long(&out, underlay_split(p));
    let spacing = match p.style {
        SatinStyle::Zigzag => p.spacing * 3.0,
        _ => p.spacing,
    };
    let pts = if p.even {
        top_even(r, spacing, p, None)
    } else {
        top_square(r, spacing, p)
    };
    (out, at_end, Top { pts, full: Vec::new() })
}

/// A column's top stitches before they're split: its needle points, and
/// for one sewn in rows (see [`SatinParams::rows`]) where each would be
/// had none been cut short on the inside of a bend (`full`, point for
/// point; empty otherwise), which is what its rows are measured from.
#[derive(Clone)]
struct Top {
    pts: Polyline,
    full: Polyline,
}

impl Top {
    fn lapped(mut self, r: &Rails, p: &SatinParams, laps: &Laps) -> Top {
        lap_rows(&mut self.pts, r, p, laps);
        if !self.full.is_empty() {
            lap_rows(&mut self.full, r, p, laps);
        }
        self
    }
}

fn finish_top(top: Top, p: &SatinParams, at_end: bool) -> Polyline {
    let Top { pts: mut top, full } = top;
    if let Some(len) = p.rows {
        top = rows_split(&top, &full, len, p.split_random);
    } else {
        match p.style {
            SatinStyle::Plain => {
                if let Some(max) = p.split.filter(|m| *m > 0.0) {
                    top = split_top(&top, max, p.split_random);
                }
            }
            SatinStyle::SStitch => top = s_stitch(&top),
            SatinStyle::Zigzag => {}
        }
    }
    if at_end {
        top.reverse();
    }
    top
}

/// [`column`], its top stitches run on past its ends where `laps` says.
pub fn column_lapped(r: &Rails, p: &SatinParams, laps: &Laps) -> Polyline {
    let (out, at_end, top) = underlay_and_top(r, p);
    joined(out, finish_top(top.lapped(r, p, laps), p, at_end), p)
}

/// A column's underlay and then its top stitches, with the stitch from the
/// one to the other split if it crosses the column: as rows are (see
/// [`SatinParams::rows`]), or as the underlay is.
fn joined(mut underlay: Polyline, top: Polyline, p: &SatinParams) -> Polyline {
    let len = p.rows.unwrap_or_else(|| underlay_split(p));
    if let (Some(&from), Some(&to)) = (underlay.last(), top.first()) {
        let n = (from.dist(to) / len).ceil() as usize;
        underlay.extend((1..n).map(|j| from.lerp(to, j as f64 / n as f64)));
    }
    underlay.extend(top);
    underlay
}

/// Sew a column both plain and (when `laps != NO_LAPS`) with laps, sharing
/// underlay and base top stitch computation. Bit-identical to
/// `(column(r, p), (*laps != NO_LAPS).then(|| column_lapped(r, p, laps)))`.
pub fn column_with_laps(
    r: &Rails,
    p: &SatinParams,
    laps: &Laps,
) -> (Polyline, Option<Polyline>) {
    let (plain, lapped, _) = column_marked(r, p, laps);
    (plain, lapped)
}

/// [`column_with_laps`], and how many of the points each begins with are
/// its underlay (with the way from that to its first top stitch): the
/// same of both.
pub fn column_marked(
    r: &Rails,
    p: &SatinParams,
    laps: &Laps,
) -> (Polyline, Option<Polyline>, usize) {
    let (underlay_pts, at_end, base_top) = underlay_and_top(r, p);
    let lapped = if *laps != NO_LAPS {
        let top = base_top.clone().lapped(r, p, laps);
        Some(joined(underlay_pts.clone(), finish_top(top, p, at_end), p))
    } else {
        None
    };
    let top = finish_top(base_top, p, at_end);
    let sewn_on_top = top.len();
    let plain = joined(underlay_pts, top, p);
    let under = plain.len() - sewn_on_top;
    (plain, lapped, under)
}

/// Stretches of a column under something sewn later, as distances along
/// its center (from, to), in order and apart. One that goes on past the
/// start of a closed column is two: up to its end, and from its start.
pub type Stretches = Vec<(f64, f64)>;

/// How closely a column is looked along for where it's hidden, units.
const HIDDEN_STEP: f64 = 2.0;
/// A stretch hidden for less than this along the column (units) is sewn as
/// the rest is: a run there would save nothing.
const HIDDEN_LEAST: f64 = 10.0;
/// The least left showing between two hidden stretches (or at an open
/// column's end), units: less, and the satin is sewn on under what hides
/// it, as a stitch or two alone would be a knot.
const SHOWN_LEAST: f64 = 5.0;
/// Nearer than this to an end of a column is at it, units (turned round,
/// its length can come out a rounding error different).
const AT_END: f64 = 1e-6;
/// Stitch length of the run that stands in for a hidden stretch, units.
const HIDDEN_RUN: f64 = 25.0;

/// Where a column is hidden: where `hidden` says so of the stitch straight
/// across it, given its ends on rail a and rail b (all of that stitch, or
/// only its middle, is up to `hidden`).
pub fn hidden_stretches(r: &Rails, hidden: impl Fn(P, P) -> bool) -> Stretches {
    let Some(al) = Along::new(r) else {
        return Vec::new();
    };
    let total = al.total();
    if total <= 0.0 {
        return Vec::new();
    }
    let at = |s: f64| {
        let (a, b) = al.pair_to(s);
        hidden(a, b)
    };
    // (Between a place that's hidden and one that isn't: the last hidden.)
    let edge = |mut inside: f64, mut outside: f64| {
        for _ in 0..5 {
            let mid = (inside + outside) * 0.5;
            if at(mid) { inside = mid } else { outside = mid }
        }
        inside
    };
    let n = (total / HIDDEN_STEP).ceil().max(1.0) as usize;
    let place = |k: usize| total * k as f64 / n as f64;
    let mut out: Stretches = Vec::new();
    let mut from: Option<f64> = None;
    for k in 0..=n {
        match (at(place(k)), from) {
            (true, None) => from = Some(if k == 0 { 0.0 } else { edge(place(k), place(k - 1)) }),
            (false, Some(f)) => {
                out.push((f, edge(place(k - 1), place(k))));
                from = None;
            }
            _ => {}
        }
    }
    if let Some(f) = from {
        out.push((f, total));
    }
    let count = out.len();
    // (What a closed column shows either side of its start is one stretch.)
    let seam = match (out.first(), out.last()) {
        (Some(f), Some(l)) => f.0 + total - l.1,
        _ => return out,
    };
    let mut kept: Stretches = Vec::with_capacity(count);
    for (k, (mut f, mut t)) in out.iter().copied().enumerate() {
        let before = match k {
            0 if r.closed => seam,
            0 => f,
            _ => f - out[k - 1].1,
        };
        let after = match out.get(k + 1) {
            Some(next) => next.0 - t,
            None if r.closed => seam,
            None => total - t,
        };
        if before > 0.0 && before < SHOWN_LEAST {
            f += SHOWN_LEAST - before;
        }
        if after > 0.0 && after < SHOWN_LEAST {
            t -= SHOWN_LEAST - after;
        }
        if t > f {
            kept.push((f, t));
        }
    }
    // (One going on past a closed column's start is as long as both parts.)
    let wraps = r.closed
        && kept.len() > 1
        && kept[0].0 <= 0.0
        && kept[kept.len() - 1].1 >= total;
    let ends = if wraps { kept[0].1 + total - kept[kept.len() - 1].0 } else { 0.0 };
    let last = kept.len().saturating_sub(1);
    let mut k = 0;
    kept.retain(|(f, t)| {
        let long = if wraps && (k == 0 || k == last) { ends } else { t - f };
        k += 1;
        long >= HIDDEN_LEAST || (*f <= 0.0 && *t >= total)
    });
    kept
}

/// Whether `hidden` (from [`hidden_stretches`]) is all of column `r`.
pub fn wholly_hidden(r: &Rails, hidden: &Stretches) -> bool {
    matches!(hidden[..], [(f, t)] if f <= AT_END && Along::new(r).is_some_and(|al| t >= al.total() - AT_END))
}

/// `hidden` as it is along [`reversed`] `r`.
pub fn hidden_reversed(r: &Rails, hidden: &Stretches) -> Stretches {
    let total = Along::new(r).map_or(0.0, |al| al.total());
    hidden.iter().rev().map(|&(f, t)| (total - t, total - f)).collect()
}

/// The part of a column between center distances `s0` and `s1`, as an open
/// column of its own.
fn part_of(r: &Rails, al: &Along, s0: f64, s1: f64) -> Rails {
    let ((a0, b0), (a1, b1)) = (al.arcs_to(s0), al.arcs_to(s1));
    let cut = |arc: &Arc, from: f64, to: f64| -> Polyline {
        let mut out = vec![arc.at(from)];
        let i = arc.cum.partition_point(|&c| c <= from + 1e-6);
        let j = arc.cum.partition_point(|&c| c < to - 1e-6);
        out.extend(arc.pts.get(i..j).unwrap_or(&[]));
        // (Always two points, even where a rail stands still in a corner.)
        out.push(arc.at(to));
        out
    };
    Rails {
        a: cut(&al.a, a0, a1),
        b: cut(&al.b, b0, b1),
        closed: false,
        sync: r
            .sync
            .iter()
            .filter(|&&(a, b)| a > a0 && b > b0 && a < a1 && b < b1)
            .map(|&(a, b)| (a - a0, b - b0))
            .collect(),
    }
}

/// The last stitch of `pts`: its two ends.
fn last_stitch(pts: &[P]) -> Polyline {
    pts[pts.len().saturating_sub(2)..].to_vec()
}

/// A stretch of a column that's partly hidden (see [`column_under`]).
enum Part {
    /// The run along its center.
    Hidden(Polyline),
    Shown { underlay: Polyline, center: Polyline, top: Top, rails: Rails },
}

/// A partly hidden column's `parts` as one path: the underlay all along
/// them, then the top stitches, back from the end if the underlay of each
/// leaves off there (`at_end`). `begins` and `ends`: what's sewn before
/// them and after. As [`column_marked`] gives it.
fn sew_parts(
    parts: &[Part],
    at_end: bool,
    p: &SatinParams,
    laps: &Laps,
    begins: Polyline,
    ends: &[P],
) -> (Polyline, Option<Polyline>, usize) {
    let turned = |mut line: Polyline| {
        line.reverse();
        line
    };
    // The underlay, from the start to the end; back along the center too,
    // if the top stitches go on from the start.
    let mut under: Polyline = Vec::new();
    if p.underlay != 0 {
        for part in parts {
            match part {
                Part::Hidden(run) => under = joined(under, run.clone(), p),
                Part::Shown { underlay, center, .. } => {
                    under = joined(under, underlay.clone(), p);
                    if !at_end {
                        under = joined(under, center.clone(), p);
                    }
                }
            }
        }
        if !at_end {
            for part in parts.iter().rev() {
                let (Part::Hidden(run) | Part::Shown { center: run, .. }) = part;
                under = joined(under, turned(run.clone()), p);
            }
        }
    }
    if !under.is_empty() {
        under = joined(begins.clone(), under, p);
    }
    let bare = under.is_empty();
    let top = |laps: &Laps| -> Polyline {
        let mut out: Polyline = if bare { begins.clone() } else { Vec::new() };
        let last = parts.len() - 1;
        let mut sew = |k: usize| {
            let stitches = match &parts[k] {
                Part::Hidden(run) if at_end => turned(run.clone()),
                Part::Hidden(run) => run.clone(),
                Part::Shown { top, rails, .. } => {
                    let own = [laps[0].filter(|_| k == 0), laps[1].filter(|_| k == last)];
                    finish_top(top.clone().lapped(rails, p, &own), p, at_end)
                }
            };
            out = joined(std::mem::take(&mut out), stitches, p);
        };
        if at_end { (0..=last).rev().for_each(&mut sew) } else { (0..=last).for_each(&mut sew) }
        if ends.is_empty() { out } else { joined(out, ends.to_vec(), p) }
    };
    let plain_top = top(&NO_LAPS);
    let sewn_on_top = plain_top.len();
    let lapped = (*laps != NO_LAPS).then(|| joined(under.clone(), top(laps), p));
    let plain = joined(under, plain_top, p);
    let under = plain.len() - sewn_on_top;
    (plain, lapped, under)
}

/// The satin round closed line `ring` (its first point not repeated), as
/// [`rails_from_centerline_at`] and [`column`] sew it, but a run along the
/// line itself wherever `hidden` says that of the line. One path, which
/// begins where it would were none of it hidden, and there's none if it's
/// all hidden.
///
/// Unlike [`column_under`], it asks of the line, not of the middle of the
/// column: that's off the line where the column is, and where the line
/// turns into a notch narrower than the column, which its rails go past.
/// What shows is a column of its own, made without what's hidden, so that
/// a notch there bends none of its stitches.
pub fn ring_under(ring: &[P], width: f64, position: f64, p: &SatinParams, hidden: impl Fn(P) -> bool) -> Polyline {
    let whole = || column(&rails_from_centerline_at(ring, true, width, position), p);
    if ring.len() < 3 {
        return whole();
    }
    let mut line = ring.to_vec();
    line.push(ring[0]);
    // (A column of no width: its center is the line.)
    let line = Rails { a: line.clone(), b: line, closed: true, sync: Vec::new() };
    let stretches = hidden_stretches(&line, |q, _| hidden(q));
    let Some(al) = Along::new(&line).filter(|_| !stretches.is_empty()) else {
        return whole();
    };
    if wholly_hidden(&line, &stretches) {
        return Vec::new();
    }
    let total = al.total();
    let cut = |s0: f64, s1: f64| -> Polyline { part_of(&line, &al, s0, s1).a };
    // (An open line's position is by its left, a closed one's by its inside.)
    let inside_left = left_is_inside(ring);
    let position = if inside_left { position } else { 1.0 - position };
    let deepest = deepest_in(&crate::geom::resample_keep_corners(&line.a, 5.0), !inside_left, width);
    let column_of = |line: &[P]| offset_rails(line, false, width, position, SatinBrush::Round, 0.0, (!inside_left, deepest));
    let mut at_end = false;
    let mut show = |rails: Rails| {
        let center = pairs(&rails, 3.0).into_iter().map(|(a, b)| a.lerp(b, 0.5)).collect::<Polyline>();
        let center = crate::geom::stitch_along(&center, HIDDEN_RUN, crate::stitch::stroke::RUN_TOLERANCE);
        let (underlay, ends, top) = underlay_and_top(&rails, p);
        at_end = ends;
        Part::Shown { underlay, center, top, rails }
    };
    let (first, last) = (stretches[0].0, stretches[stretches.len() - 1].1);
    // What shows either side of the line's start is one column, cut there.
    let (mut head, mut tail) = (None, None);
    match (first > AT_END, total - last > AT_END) {
        (true, true) => {
            let mut round = cut(last, total);
            round.extend(cut(0.0, first).into_iter().skip(1));
            let rails = column_of(&round);
            if let Some(al) = Along::new(&rails) {
                let at = al.total() * (total - last) / (total - last + first);
                tail = Some(part_of(&rails, &al, 0.0, at));
                head = Some(part_of(&rails, &al, at, al.total()));
            }
        }
        (true, false) => head = Some(column_of(&cut(0.0, first))),
        (false, true) => tail = Some(column_of(&cut(last, total))),
        (false, false) => {}
    }
    let mut parts: Vec<Part> = head.map(&mut show).into_iter().collect();
    for (k, &(f, t)) in stretches.iter().enumerate() {
        if k > 0 {
            parts.push(show(column_of(&cut(stretches[k - 1].1, f))));
        }
        let run = crate::geom::stitch_along(&cut(f, t), HIDDEN_RUN, crate::stitch::stroke::RUN_TOLERANCE);
        parts.push(Part::Hidden(run));
    }
    parts.extend(tail.map(&mut show));
    sew_parts(&parts, at_end, p, &NO_LAPS, Vec::new(), &[]).0
}

/// [`column_marked`] for a column that's under something sewn later along
/// `hidden` (see [`hidden_stretches`]): a run along its center there, in
/// place of its underlay and top stitches, the thread going on from the
/// satin before it to the satin after it. Still one path. An open column
/// hidden at an end just begins or ends where it goes under, as there's no
/// more satin for a run to lead to, unless `meets` says another column
/// meets it at that end (its start, its end). Then the run goes on to
/// there, to begin at the point and end with the stitch the whole column
/// would have: which columns the thread can go on to is told by those.
/// (Nothing is sewn of one that's all hidden and meets none.) The underlay is sewn first all along it, as it is for a whole
/// column, so with underlay the run is sewn once for that and once for the
/// top stitches.
pub fn column_under(
    r: &Rails,
    p: &SatinParams,
    laps: &Laps,
    hidden: &Stretches,
    meets: [bool; 2],
) -> (Polyline, Option<Polyline>, usize) {
    let Some(al) = Along::new(r).filter(|_| !hidden.is_empty()) else {
        return column_marked(r, p, laps);
    };
    let total = al.total();
    let center = |s0: f64, s1: f64| -> Polyline {
        let n = ((s1 - s0) / 3.0).ceil().max(1.0) as usize;
        let line: Polyline = (0..=n)
            .map(|k| {
                let (a, b) = al.pair_to(s0 + (s1 - s0) * k as f64 / n as f64);
                a.lerp(b, 0.5)
            })
            .collect();
        crate::geom::stitch_along(&line, HIDDEN_RUN, crate::stitch::stroke::RUN_TOLERANCE)
    };
    if wholly_hidden(r, hidden) {
        if meets == [false; 2] {
            return (Vec::new(), None, 0);
        }
        let whole = column(r, p);
        let mut run: Polyline = whole.first().copied().into_iter().collect();
        // (One that's left where it's begun has no way to go.)
        if !r.closed && !underlay_and_top(r, p).1 {
            run = joined(run, center(0.0, total), p);
        }
        return (joined(run, last_stitch(&whole), p), None, 0);
    }
    let mut parts: Vec<Part> = Vec::new();
    let mut at_end = false;
    let mut show = |parts: &mut Vec<Part>, s0: f64, s1: f64| {
        if s1 - s0 > AT_END {
            let rails = part_of(r, &al, s0, s1);
            let (underlay, ends, top) = underlay_and_top(&rails, p);
            at_end = ends;
            parts.push(Part::Shown { underlay, center: center(s0, s1), top, rails });
        }
    };
    let mut upto = 0.0;
    for &(f, t) in hidden {
        show(&mut parts, upto, f);
        if r.closed || ((f > AT_END || meets[0]) && (t < total - AT_END || meets[1])) {
            parts.push(Part::Hidden(center(f, t)));
        }
        upto = t;
    }
    show(&mut parts, upto, total);
    // (Where another column meets a hidden end: see `meets`.)
    let shown = |s: f64| !hidden.iter().any(|&(f, t)| f <= s + AT_END && s <= t + AT_END);
    let joins = [meets[0] && !r.closed && !shown(0.0), meets[1] && !r.closed && !shown(total)];
    let whole = if joins == [false; 2] { Vec::new() } else { column(r, p) };
    let begins: Polyline = whole.first().copied().filter(|_| joins[0]).into_iter().collect();
    let ends = if joins[usize::from(!at_end)] { last_stitch(&whole) } else { Vec::new() };
    // (Laps run on past an end only where the satin gets that far.)
    let laps: Laps = [laps[0].filter(|_| shown(0.0)), laps[1].filter(|_| shown(total))];
    sew_parts(&parts, at_end, p, &laps, begins, &ends)
}

/// Run a column's top stitches on past its ends where `laps` says: after
/// the first stitch, out to a row across there and back; and the same
/// before the last. The column's first and last stitches are the ones it
/// had, so what's sewn before and after it is as it was (which side it's
/// left from is chosen by its last stitch), and the row lies under the
/// column it ends against.
fn lap_rows(top: &mut Polyline, r: &Rails, p: &SatinParams, laps: &Laps) {
    if r.closed || top.len() < 4 || r.a.is_empty() || r.b.is_empty() {
        return;
    }
    let pulled = |(a, b): (P, P)| pulled_out(a, b, p.pull);
    // (A stitch crosses the column each time: the row starts on the side
    // the needle isn't on.)
    if let Some(row) = laps[1] {
        let (a, b) = pulled(row);
        let n = top.len();
        let on_a = top[n - 1].dist(r.a[r.a.len() - 1]) <= top[n - 1].dist(r.b[r.b.len() - 1]);
        top.splice(n - 2..n - 2, if on_a { [b, a] } else { [a, b] });
    }
    if let Some(row) = laps[0] {
        let (a, b) = pulled(row);
        let on_a = top[0].dist(r.a[0]) <= top[0].dist(r.b[0]);
        top.splice(2..2, if on_a { [a, b] } else { [b, a] });
    }
}

/// The most a stitch is lengthened at each end to make up for the fabric
/// pulling in (pull compensation), as a share of its own length: the pull
/// is the thread's along the stitch, so a narrow column pulls in less. On
/// a satin a few millimetres wide the setting's pull is less than this; on
/// a hairline, a serif or a script letter's thin stroke half a millimetre
/// across, the full pull would sew it nearly twice its width.
const PULL_SHARE: f64 = 0.1;

/// A stitch from `a` to `b` lengthened by `pull` at each end, but by no
/// more than [`PULL_SHARE`] of its length.
fn pulled_out(a: P, b: P, pull: f64) -> (P, P) {
    let dir = (a - b).norm();
    let pull = pull.min(PULL_SHARE * a.dist(b));
    (a + dir * pull, b - dir * pull)
}

/// How far across the column (as a fraction of its width) a stitch
/// stops short of a rail where the needle points on it crowd: `near` is
/// how far apart they are there, `far` how far apart on the other rail,
/// and `every` which stitches go further than this one (every 2nd, 4th or
/// 8th). It stops where those are as far apart as stitches are on the far
/// rail: short of there they'd leave a gap, and beyond it the thread only
/// piles up. (Nothing, until the near rail's points are that many times
/// closer than the far rail's.)
fn short(near: f64, far: f64, every: f64) -> f64 {
    if far <= 1e-9 || near >= far / every {
        return 0.0;
    }
    ((far / every - near) / (far - near)).clamp(0.0, SHORT_MOST)
}

/// How far apart the needle points on each rail are about the `k`th of
/// `ps` (`stride` apart are on one rail): on average over the steps up to
/// [`SPACING_OVER`] either side, not the one step, as how crowded they are
/// is the curve's, and a column's rungs can put one step a little short
/// and the next a little long (a stitch cut short at one of those, and
/// not its neighbours, is a notch in the edge).
fn needle_gaps(ps: &[(P, P)], k: usize, stride: usize) -> (f64, f64) {
    let lo = k.saturating_sub(SPACING_OVER * stride).max(stride);
    let hi = (k + SPACING_OVER * stride).min(ps.len() - 1);
    let (mut da, mut db, mut n) = (0.0, 0.0, 0.0);
    let mut i = lo;
    while i <= hi {
        da += ps[i].0.dist(ps[i - stride].0);
        db += ps[i].1.dist(ps[i - stride].1);
        n += 1.0;
        i += stride;
    }
    if n == 0.0 {
        return (
            ps[k].0.dist(ps[k - stride].0),
            ps[k].1.dist(ps[k - stride].1),
        );
    }
    (da / n, db / n)
}

/// How many steps either side of a stitch its rails' spacing is averaged
/// over, for short stitches (see [`needle_gaps`]).
const SPACING_OVER: usize = 2;

/// Which stitches go further than the `j`th along a rail, where its
/// needle points crowd: every other stitch stops shortest (the stitches
/// either side of it go on), every other of the rest stops less short,
/// and so on; every eighth runs the whole way, to the rail itself.
fn short_every(j: usize) -> Option<f64> {
    match j % 8 {
        0 => None,
        4 => Some(8.0),
        2 | 6 => Some(4.0),
        _ => Some(2.0),
    }
}

/// The top stitches with one straight across the column and the next
/// taking the whole step along it: every needle point on rail a is square
/// across from one on rail b.
fn top_square(r: &Rails, spacing: f64, p: &SatinParams) -> Polyline {
    let ps = pairs_leaning(r, spacing, p.lean);
    let mut top: Polyline = Vec::with_capacity(ps.len() * 2);
    for (k, &(a, b)) in ps.iter().enumerate() {
        let (mut a2, mut b2) = pulled_out(a, b, p.pull);
        if let (true, true, Some(every)) = (p.short_stitches, k > 0, short_every(k)) {
            let (da, db) = needle_gaps(&ps, k, 1);
            let (fa, fb) = (short(da, db, every), short(db, da, every));
            (a2, b2) = (a2.lerp(b2, fa), b2.lerp(a2, fb));
        }
        top.push(vary_edge(a2, b2, p.edges[0], k, 0));
        top.push(vary_edge(b2, a2, p.edges[1], k, 1));
    }
    top
}

// A stable offset along the stitch, applied before auto-splitting. Limit
// travel on very wide columns and keep the underlay on the original rails.
fn vary_edge(q: P, other: P, amount: f64, k: usize, side: u64) -> P {
    if amount <= 0.0 { return q; }
    let delta = (2.0 * noise(k as i64, 100 + side) - 1.0) * amount;
    let bound = 20.0 / q.dist(other).max(1.0);
    q.lerp(other, delta.clamp(-bound, bound))
}

/// The top stitches as a true zigzag: the needle points on rail b fall
/// halfway between those on rail a, so the stitch over and the stitch
/// back each take half the step and slant the same amount, one each way.
/// (Straight across and a full step back, on a narrow column, shows as
/// one clean stitch and one slanting one, and a ragged edge.) An open
/// column begins and ends with a stitch straight across, so its ends are
/// square.
/// (`full`: filled with the same points, none of them pulled in.)
fn top_even(
    r: &Rails,
    spacing: f64,
    p: &SatinParams,
    mut full: Option<&mut Polyline>,
) -> Polyline {
    // Matched points every half step: rail a's needle points are the even
    // ones, rail b's the odd.
    let ps = if p.rows.is_some() {
        pairs_rows(r, spacing * 0.5)
    } else {
        pairs_leaning(r, spacing * 0.5, p.lean)
    };
    let pulled = |k: usize| pulled_out(ps[k].0, ps[k].1, p.pull);
    let mut top: Polyline = Vec::with_capacity(ps.len() + 2);
    for k in 0..ps.len() {
        let (a2, b2) = pulled(k);
        let on_a = k % 2 == 0;
        let (mut q, other) = if on_a { (a2, b2) } else { (b2, a2) };
        let whole = q;
        // Needle points on a rail are pulled in where they crowd (the
        // inside of a tight curve).
        if let (true, true, Some(every)) = (p.short_stitches, k >= 2, short_every(k / 2)) {
            let (da, db) = needle_gaps(&ps, k, 2);
            let (near, far) = if on_a { (da, db) } else { (db, da) };
            q = q.lerp(other, short(near, far, every));
        }
        let (first, last) = (k == 0 && !r.closed, k + 1 == ps.len() && !r.closed);
        if first {
            top.push(other);
        }
        let side = usize::from(!on_a);
        top.push(vary_edge(q, other, p.edges[side], k, side as u64));
        if last {
            top.push(other);
        }
        if let Some(full) = full.as_deref_mut() {
            if first {
                full.push(other);
            }
            full.push(whole);
            if last {
                full.push(other);
            }
        }
    }
    top
}

/// S-stitch: each stitch across the column becomes three, the middle
/// point pushed sideways (alternating sides), so the column reads as a
/// run of shallow S curves.
fn s_stitch(pts: &[P]) -> Polyline {
    let mut out = Vec::with_capacity(pts.len() * 3);
    for (k, w) in pts.windows(2).enumerate() {
        if k == 0 {
            out.push(w[0]);
        }
        let d = w[1] - w[0];
        let len = d.len();
        if len > 6.0 {
            let n = d.norm();
            let side = P::new(-n.y, n.x) * (len * 0.18).min(8.0);
            let sign = if k % 2 == 0 { 1.0 } else { -1.0 };
            out.push(w[0].lerp(w[1], 0.3) + side * sign);
            out.push(w[0].lerp(w[1], 0.7) - side * sign);
        }
        out.push(w[1]);
    }
    if pts.len() == 1 {
        out.push(pts[0]);
    }
    out
}

/// Break an underlay's stitches longer than `max` into shorter ones,
/// staggering the split points from stitch to stitch.
fn split_long(pts: &[P], max: f64) -> Polyline {
    if !max.is_finite() || max <= 0.0 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(pts.len() * 2);
    for (k, w) in pts.windows(2).enumerate() {
        if k == 0 {
            out.push(w[0]);
        }
        let len = w[0].dist(w[1]);
        let n = (len / max).ceil() as usize;
        if n > 1 {
            // Keep staggered end segments <= max: shifting splits by `shift`
            // makes the longer end segment (1/n + |shift|) * len.
            let max_shift = (max / len - 1.0 / n as f64).max(0.0);
            let shift = ([0.0, 0.33, -0.33][k % 3] / n as f64).clamp(-max_shift, max_shift);
            for j in 1..n {
                out.push(w[0].lerp(w[1], j as f64 / n as f64 + shift));
            }
        }
        out.push(w[1]);
    }
    if pts.len() == 1 {
        out.push(pts[0]);
    }
    out
}

/// The least room, units, the top stitches' split points are given to move
/// either way: less, and they line up into a groove down the column.
const SPLIT_ROOM: f64 = 5.0;

/// Auto-split: break top stitches longer than `max` into shorter ones, none
/// longer than that, staggering the split points from stitch to stitch so
/// they don't line up into a groove. One just under a whole number of
/// `max`s long, with no room for that, is broken into one piece more.
///
/// `random` (0 to 1) varies where they fall: up to a quarter, it takes the
/// place of the stagger, whose repeat can show as a moiré; and the pieces'
/// lengths vary by that share, one from the next.
fn split_top(pts: &[P], max: f64, random: f64) -> Polyline {
    if !max.is_finite() || max <= 0.0 {
        return pts.to_vec();
    }
    let random = random.clamp(0.0, 1.0);
    let room = (max * 0.4 * random).max(SPLIT_ROOM.min(max * 0.15));
    let mut out = Vec::with_capacity(pts.len() * 2);
    let mut pieces: Vec<f64> = Vec::new();
    for (k, w) in pts.windows(2).enumerate() {
        if k == 0 {
            out.push(w[0]);
        }
        let len = w[0].dist(w[1]);
        if len > max {
            let n = (len / (max - room)).ceil().max(2.0) as usize;
            let share = len / n as f64;
            let stagger = [0.0, 0.33, -0.33][k % 3];
            if random <= 0.0 {
                // (The longer end piece is (1/n + |shift|) * len.)
                let most = (max / len - 1.0 / n as f64).max(0.0);
                let shift = (stagger / n as f64).clamp(-most, most);
                for j in 1..n {
                    out.push(w[0].lerp(w[1], j as f64 / n as f64 + shift));
                }
            } else {
                let vary = |slot: u64| 2.0 * noise(k as i64, slot) - 1.0;
                let by = (random * 4.0).min(1.0);
                let shift = stagger * (1.0 - by) + (0.33 + 0.17 * random) * by * vary(0);
                let at = |j: usize| match j {
                    0 => 0.0,
                    _ if j == n => len,
                    _ => share * (j as f64 + shift + 0.5 * random * vary(j as u64)),
                };
                pieces.clear();
                pieces.extend((1..=n).map(|j| at(j) - at(j - 1)));
                fit_pieces(&mut pieces, SHORTEST_PIECE.min(share), max);
                let mut x = 0.0;
                for piece in &pieces[..n - 1] {
                    x += piece;
                    out.push(w[0].lerp(w[1], x / len));
                }
            }
        }
        out.push(w[1]);
    }
    if pts.len() == 1 {
        out.push(pts[0]);
    }
    out
}

/// The shortest piece a top stitch is split into at random, units.
const SHORTEST_PIECE: f64 = 10.0;

/// Bring every one of `pieces` to between `least` and `most`, sharing what
/// that takes or gives among the rest, so they still add up to the same.
/// (Their mean is between the two.)
fn fit_pieces(pieces: &mut [f64], least: f64, most: f64) {
    let total: f64 = pieces.iter().sum();
    for x in pieces.iter_mut() {
        *x = x.clamp(least, most);
    }
    let over = pieces.iter().sum::<f64>() - total;
    let edge = if over > 0.0 { least } else { most };
    let spare: f64 = pieces.iter().map(|x| (x - edge).abs()).sum();
    if spare > 1e-9 {
        // (In proportion to what each can give, so none goes past.)
        let part = (over.abs() / spare).min(1.0);
        for x in pieces.iter_mut() {
            *x += (edge - *x) * part;
        }
    }
}

/// The longest an underlay stitch is left, units: the satin's split length
/// (the top stitches' own) where it splits, and never more than the
/// longest stitch a machine sews as one, even where it doesn't.
fn underlay_split(p: &SatinParams) -> f64 {
    let most = crate::limits::LONGEST_STITCH_MM * 10.0;
    p.split.filter(|m| *m > 0.0).map_or(most, |m| m.min(most))
}

/// Rows in the stagger of a column sewn in rows: as a fill's.
const ROWS_STAGGER: u32 = 4;

/// A column's top stitches as rows (see [`SatinParams::rows`]): each
/// stitch across, `pts`, broken into stitches `len` long, as a fill's rows
/// are. Their needle points are measured along the row from the middle of
/// the column (of `full`, the stitch as it would be had it not been cut
/// short: so they lie on lines down the column, however its rows fan or
/// stop short on the inside of a bend), each row's a quarter of a stitch
/// on from the last one's, so they never line up into a groove across it.
/// None nearer a row's end than a fill's are. `random` (0 to 1) varies them
/// as a fill's are.
fn rows_split(pts: &[P], full: &[P], len: f64, random: f64) -> Polyline {
    if len <= 0.0 || full.len() != pts.len() {
        return pts.to_vec();
    }
    let min_end = (len * 0.25).min(5.0);
    let texture = Texture { stagger: ROWS_STAGGER, randomness: random * 100.0, ..Texture::STANDARD };
    let mut out = Vec::with_capacity(pts.len() * 3);
    for k in 0..pts.len().saturating_sub(1) {
        if k == 0 {
            out.push(pts[0]);
        }
        let (p0, p1) = (pts[k], pts[k + 1]);
        let (f0, f1) = (full[k], full[k + 1]);
        if f0.dist(f1) > 1e-9 {
            // (One way across for every row: the stitch over and the
            // stitch back run opposite ways.)
            let d = (f1 - f0).norm() * if k % 2 == 0 { 1.0 } else { -1.0 };
            let c = f0.lerp(f1, 0.5);
            let (x0, x1) = ((p0 - c).dot(d), (p1 - c).dot(d));
            let (lo, hi) = (x0.min(x1) + min_end, x0.max(x1) - min_end);
            if hi > lo {
                let needles = texture.needles(k as i64, lo, hi, len, min_end);
                let at = |x: f64| p0.lerp(p1, (x - x0) / (x1 - x0));
                if x1 > x0 {
                    out.extend(needles.into_iter().map(at));
                } else {
                    out.extend(needles.into_iter().rev().map(at));
                }
            }
        }
        out.push(p1);
    }
    if pts.len() == 1 {
        out.push(pts[0]);
    }
    out
}

/// A column cut in two across itself, at the stitch nearest `p`: the part
/// up to there and the part from there on, each running the way the whole
/// did. `None` for a ring, or where either part would be shorter than
/// `least` along its middle.
pub fn split_at(r: &Rails, p: P, least: f64) -> Option<(Rails, Rails)> {
    if r.closed {
        return None;
    }
    let al = Along::new(r)?;
    let total = al.total();
    let steps = (total / 2.0).ceil().max(1.0) as usize;
    let (mut best, mut best_d) = (0.0, f64::INFINITY);
    for k in 0..=steps {
        let s = total * k as f64 / steps as f64;
        let (sa, sb) = al.arcs(s);
        let d = al.a.at(sa).lerp(al.b.at(sb), 0.5).dist(p);
        if d < best_d {
            (best, best_d) = (s, d);
        }
    }
    if best < least || total - best < least {
        return None;
    }
    let (sa, sb) = al.arcs(best);
    let cut = |arc: &Arc, s: f64| -> (Polyline, Polyline) {
        let at = arc.at(s);
        let i = arc.cum.partition_point(|&c| c < s);
        let mut head: Polyline = arc.pts[..i].to_vec();
        if head.last().is_none_or(|l| l.dist(at) > 1e-6) {
            head.push(at);
        }
        let mut tail: Polyline = vec![at];
        tail.extend(arc.pts[i..].iter().filter(|q| q.dist(at) > 1e-6));
        (head, tail)
    };
    let ((a0, a1), (b0, b1)) = (cut(&al.a, sa), cut(&al.b, sb));
    if a0.len() < 2 || a1.len() < 2 || b0.len() < 2 || b1.len() < 2 {
        return None;
    }
    let before = r
        .sync
        .iter()
        .copied()
        .filter(|&(a, b)| a < sa && b < sb)
        .collect();
    let after = r
        .sync
        .iter()
        .filter(|&&(a, b)| a > sa && b > sb)
        .map(|&(a, b)| (a - sa, b - sb))
        .collect();
    Some((
        Rails {
            a: a0,
            b: b0,
            closed: false,
            sync: before,
        },
        Rails {
            a: a1,
            b: b1,
            closed: false,
            sync: after,
        },
    ))
}

/// The strip of a column between fractions `t0` and `t1` of its width
/// (rail a at 0, rail b at 1), as rails of its own: the rungs are kept,
/// so the strip's zigzags line up with the whole column's.
pub fn strip(r: &Rails, t0: f64, t1: f64) -> Rails {
    // Matched points along both rails, finely.
    let ps = pairs(r, 5.0);
    let a: Polyline = ps.iter().map(|(a, b)| a.lerp(*b, t0)).collect();
    let b: Polyline = ps.iter().map(|(a, b)| a.lerp(*b, t1)).collect();
    Rails {
        a,
        b,
        closed: r.closed,
        sync: Vec::new(),
    }
}

/// Whether left of the way a closed line runs is its inside (y down: it
/// runs anticlockwise on screen). Where [`rails_from_centerline_at`] puts a
/// closed line's position 1, whichever way it runs, so an edit that closes
/// an open line can keep its satin on the side it was (see
/// `Document::keep_satin_side`).
pub fn left_is_inside(ring: &[P]) -> bool {
    let (Some(&first), Some(&last)) = (ring.first(), ring.last()) else {
        return true;
    };
    ring.windows(2).map(|w| crate::geom::cross(w[0], w[1])).sum::<f64>() + crate::geom::cross(last, first)
        <= 0.0
}

/// Cross section of a satin brush. Width is the widest part of the stroke.
/// The default is the same parallel-sided column as any satin line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SatinBrush {
    #[default]
    Round,
    Flat,
    Oval,
    Tapered,
}

impl SatinBrush {
    pub const ALL: [Self; 4] = [Self::Round, Self::Flat, Self::Oval, Self::Tapered];

    pub fn name(self) -> &'static str {
        match self {
            Self::Round => "round",
            Self::Flat => "flat",
            Self::Oval => "oval",
            Self::Tapered => "tapered",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.name() == s)
    }

    /// The way the wide side of the nib lies as it's held, degrees (y down);
    /// none for a brush that's the same whichever way it's drawn.
    pub fn axis(self) -> Option<f64> {
        match self {
            Self::Round | Self::Tapered => None,
            Self::Flat => Some(45.0),
            Self::Oval => Some(90.0),
        }
    }

    /// The angle a flat or an oval brush's edge is held at, degrees, as a
    /// calligraphy pen's is said: 0 lying flat, 90 upright, anticlockwise
    /// as it's seen (an italic pen's 45 leans like a `/`), from 0 up to
    /// 180. None for a brush that has no edge. `turn`: how far it's turned
    /// from the way it's held ([`Self::axis`]).
    pub fn angle(self, turn: f64) -> Option<f64> {
        // (The edge lies square to the way a stroke is widest; y is down.)
        let a = (90.0 - self.axis()? - turn).rem_euclid(180.0);
        Some(if a > 180.0 - 1e-6 { 0.0 } else { a })
    }

    /// The turn that holds the brush's edge at `angle` (see [`Self::angle`]),
    /// from -90 up to 90 as a turned stroke's is kept.
    pub fn turn_for(self, angle: f64) -> Option<f64> {
        let turn = (90.0 - self.axis()? - angle).rem_euclid(180.0);
        Some(if turn > 90.0 { turn - 180.0 } else { turn })
    }

    /// [`Self::width_factor`] of a brush turned by `turn` degrees.
    pub fn turned_width_factor(self, t: P, along: f64, turn: f64) -> f64 {
        if turn == 0.0 || self.axis().is_none() {
            return self.width_factor(t, along);
        }
        let (s, c) = turn.to_radians().sin_cos();
        self.width_factor(P::new(t.x * c + t.y * s, t.y * c - t.x * s), along)
    }

    /// Unit tangent in design space and distance along the stroke as a fraction.
    /// Keep thread at the tips so the two sides never collapse into one.
    pub fn width_factor(self, t: P, along: f64) -> f64 {
        // Project an elliptical nib across the line. Its axis is fixed, so
        // drawing the same curve in reverse gives the same widths.
        let nib = |across: f64, thin: f64| {
            (thin * thin + (1.0 - thin * thin) * across * across)
                .sqrt()
                .min(1.0)
        };
        match self {
            Self::Round => 1.0,
            Self::Flat => nib((t.x + t.y) * std::f64::consts::FRAC_1_SQRT_2, 0.5),
            Self::Oval => nib(t.y, 0.68),
            Self::Tapered => 0.3 + 0.7 * (std::f64::consts::PI * along.clamp(0.0, 1.0)).sin(),
        }
    }
}

/// Rails for a satin of `width` along a single centerline.
pub fn rails_from_centerline(line: &[P], closed: bool, width: f64) -> Rails {
    rails_from_centerline_at(line, closed, width, 0.5)
}

/// [`rails_from_centerline`], the column moved off the line: `position` 0
/// puts it all on one side, 0.5 centered, 1 all on the other. A closed
/// line's 1 is inside, whichever way it runs; an open line's is left of
/// the way it runs (y down: up, for a line drawn left to right).
pub fn rails_from_centerline_at(line: &[P], closed: bool, width: f64, position: f64) -> Rails {
    brush_rails(line, closed, width, position, SatinBrush::Round, 0.0)
}

/// Make the two rails from the editable centerline, retaining their
/// correspondence as the brush widens and narrows.
pub(crate) fn brush_rails(
    line: &[P],
    closed: bool,
    width: f64,
    position: f64,
    brush: SatinBrush,
    turn: f64,
) -> Rails {
    let mut hold = (false, f64::INFINITY);
    if closed && line.len() > 2 {
        let mut c = line.to_vec();
        c.push(c[0]);
        let c = crate::geom::resample_keep_corners(&c, 5.0);
        if c.len() > 1 {
            let flip = !left_is_inside(&c);
            hold = (flip, deepest_in(&c, flip, width));
        }
    }
    offset_rails(line, closed, width, position, brush, turn, hold)
}

/// The way line `c` goes at its point `i`.
fn way_at(c: &[P], closed: bool, i: usize) -> P {
    let n = c.len();
    let prev = if i > 0 {
        c[i] - c[i - 1]
    } else if closed && n > 2 {
        c[0] - c[n - 2]
    } else {
        c[1] - c[0]
    };
    let next = if i + 1 < n {
        c[i + 1] - c[i]
    } else if closed && n > 2 {
        c[1] - c[0]
    } else {
        c[n - 1] - c[n - 2]
    };
    let (tp, tn) = (prev.norm(), next.norm());
    let avg = (tp + tn).norm();
    if avg.len() < 1e-9 { tn } else { avg }
}

/// How far into closed line `c` (its first point again at the end) a column
/// `width` wide goes: one wider than the shape is deep no further than just
/// short of its middle (see [`inradius`]), so that its inside rail comes to
/// a small ring there and its stitches meet in the middle, as they do when
/// it is only just narrow enough. `flip`: its inside is on its right.
fn deepest_in(c: &[P], flip: bool, width: f64) -> f64 {
    let inward = if flip { 1.0 } else { -1.0 };
    inradius(c, |i| way_at(c, true, i).perp() * inward, width)
        .map_or(f64::INFINITY, |r| (r - 1.0).max(r * 0.9))
}

/// [`brush_rails`], given which way is into the shape (whether that's on the
/// line's right) and how far in either rail may go (see [`deepest_in`]): of
/// the closed line it is, or is part of.
fn offset_rails(
    line: &[P],
    closed: bool,
    width: f64,
    position: f64,
    brush: SatinBrush,
    turn: f64,
    (right, deepest): (bool, f64),
) -> Rails {
    let mut base: Polyline = line.to_vec();
    let closed = closed && base.len() > 2;
    if closed {
        base.push(base[0]);
    }
    // Resample finely so offset rails follow curves smoothly.
    let c = crate::geom::resample_keep_corners(&base, 5.0);
    let n = c.len();
    if n < 2 {
        // No length (a single point, or points all in one place): no column.
        return Rails {
            a: Vec::new(),
            b: Vec::new(),
            closed,
            sync: Vec::new(),
        };
    }
    let length = if brush == SatinBrush::Tapered {
        polyline_length(&c)
    } else {
        0.0
    };
    let mut distance = 0.0;
    let flip = closed && right;
    let tangent = |i: usize| way_at(&c, closed, i);
    let mut a: Polyline = Vec::with_capacity(n);
    let mut b: Polyline = Vec::with_capacity(n);
    let mut widest: f64 = 0.0;
    // The way in: -perp, or perp where that's on the right.
    let inward = if right { 1.0 } else { -1.0 };
    for i in 0..n {
        let t = tangent(i);
        if length > 0.0 && i > 0 {
            distance += c[i - 1].dist(c[i]);
        }
        let along = if length > 0.0 { distance / length } else { 0.0 };
        let width = width * brush.turned_width_factor(t, along, turn);
        let half = width * 0.5;
        // Move both rails in proportion to the local width.
        let left = (position - 0.5) * width * if flip { -1.0 } else { 1.0 };
        let seg = if i + 1 < n {
            (c[i + 1] - c[i]).norm()
        } else {
            (c[i] - c[i.saturating_sub(1)]).norm()
        };
        let miter = (1.0 / t.dot(seg).abs().max(0.5)).min(2.0);
        widest = widest.max(width);
        // How far each rail is off the line, along perp.
        let held = |off: f64| if off * inward > deepest { deepest * inward } else { off };
        a.push(c[i] + t.perp() * (held(half - left) * miter));
        b.push(c[i] + t.perp() * (held(-(half + left)) * miter));
    }
    // On the inside of a corner (or of a bend tighter than the rail's
    // distance from the line) the offsets of the points either side of it
    // overshoot one another, and the rail runs back on itself in a little
    // loop: the stitches there pile up. Each rail instead turns where its
    // two sides meet, as the line itself does when it is a rail (position
    // 0 or 100), wherever the column sits on it.
    let reach = widest * UNTANGLE_REACH;
    untangle_rail(&mut a, &c, closed, reach);
    untangle_rail(&mut b, &c, closed, reach);
    // Each point's two offsets belong together: a sync at every one keeps the
    // stitches square to the centerline round bends, where the inner rail is
    // shorter than the outer.
    let mut sync = Vec::with_capacity(n);
    let (mut la, mut lb) = (0.0, 0.0);
    for i in 1..n {
        la += a[i].dist(a[i - 1]);
        lb += b[i].dist(b[i - 1]);
        if i + 1 < n {
            sync.push((la, lb));
        }
    }
    Rails { a, b, closed, sync }
}

/// The radius of the largest circle inside closed line `c` (its first
/// point again at the end), `inward` giving the way in at each point; or
/// `None` if that's at least `enough`. Each point's is the largest circle
/// that touches the line there and has none of its other points inside.
fn inradius(c: &[P], inward: impl Fn(usize) -> P, enough: f64) -> Option<f64> {
    let m = c.len().saturating_sub(1);
    let mut deepest: f64 = 0.0;
    for i in 0..m {
        let (p, n) = (c[i], inward(i));
        let mut r = f64::INFINITY;
        for &v in &c[..m] {
            let w = v - p;
            let k = w.dot(n);
            if k > 1e-9 {
                r = r.min(w.dot(w) / (2.0 * k));
            }
        }
        deepest = deepest.max(r);
        if deepest >= enough {
            return None;
        }
    }
    (deepest > 0.0).then_some(deepest)
}

/// How far along the line, in column widths, a rail's loop round the inside
/// of a corner is looked for: enough for a turn of 160° (whose loop runs
/// 2.8 widths each side of it), and short of where a line that crosses
/// itself has rails that rightly cross too.
const UNTANGLE_REACH: f64 = 6.0;

/// Take out the loops a rail offset from line `c` (one point for each of
/// its points) makes where it runs back on itself, within `reach` along the
/// line: the points of each loop all go to where it crosses itself, so the
/// rail keeps its count of points and each its partner on the other rail.
/// A closed rail's (first point again at the end) loop may run over its
/// start.
fn untangle_rail(r: &mut [P], c: &[P], closed: bool, reach: f64) {
    let n = r.len();
    if n < 4 || reach <= 0.0 {
        return;
    }
    // Points on a closed rail, its last (the first again) not counted.
    let m = if closed { n - 1 } else { n };
    let segs = if closed { m } else { n - 1 };
    let at = |k: usize| k % m;
    // (Round a closed line, a crossing more than half way on is the rail
    // coming round to meet itself: a small ring's inside, not a loop.)
    let reach = if closed {
        reach.min(polyline_length(c) * 0.5)
    } else {
        reach
    };
    // Where the rail runs back against the way the line goes: the loops to
    // take out all do, somewhere; a rail on a line that crosses itself
    // (and a line that is a rail) goes on with the line throughout.
    let back: Vec<bool> = (0..segs)
        .map(|k| (r[at(k + 1)] - r[at(k)]).dot(c[at(k + 1)] - c[at(k)]) < 0.0)
        .collect();
    let mut i = 0;
    while i < segs {
        // The furthest segment within reach that crosses this one: past it,
        // the rail goes on the way it was going.
        let mut found: Option<(usize, P)> = None;
        let mut along = 0.0;
        let mut j = i + 2;
        while j < i + segs - 1 && (closed || j < segs) {
            along += c[at(j - 1)].dist(c[at(j)]);
            if along > reach {
                break;
            }
            let (p, p2) = (r[at(i)], r[at(i + 1)]);
            let (q, q2) = (r[at(j)], r[at(j + 1)]);
            if let Some(t) = seg_intersect(p, p2, q, q2)
                && (i..=j).any(|k| back[k % segs])
            {
                found = Some((j, p.lerp(p2, t)));
            }
            j += 1;
        }
        match found {
            Some((j, x)) => {
                for k in i + 1..=j {
                    r[at(k)] = x;
                }
                i = j;
            }
            None => i += 1,
        }
    }
    if closed {
        r[n - 1] = r[0];
    }
}

/// How a satin line or border is sewn round a sharp corner of its line (a
/// turn of [`CORNER_TURN`] or more): the corner styles of Pulse and Tajima
/// DG/ML by Pulse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SatinCorner {
    /// Auto Corner: one column all the way round, its stitches fanning
    /// round the inside of the turn.
    #[default]
    Auto,
    /// Hand Sewn Corner: the column into the corner runs on, square, to
    /// the far side of the column out of it, which starts square against
    /// its side, as a hand embroiderer turns a corner.
    HandSewn,
    /// Mitered Corner: the columns either side end on the line from the
    /// inside of the corner to its outside point, the stitches meeting
    /// along it.
    Mitered,
    /// Capped Corner: the columns either side end square where they meet
    /// on the inside, and a cap of its own covers the corner, its stitches
    /// across the corner's bisector and its point cut off.
    Capped,
}

impl SatinCorner {
    pub const ALL: [Self; 4] = [Self::Auto, Self::HandSewn, Self::Mitered, Self::Capped];

    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::HandSewn => "hand",
            Self::Mitered => "mitre",
            Self::Capped => "cap",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hand" | "handsewn" => Some(Self::HandSewn),
            "mitre" | "miter" | "mitered" | "mitred" => Some(Self::Mitered),
            "cap" | "capped" => Some(Self::Capped),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// A turn of a satin line's own line this sharp or sharper (degrees) is a
/// corner, for [`SatinCorner`]; one sharper than [`CORNER_TURN_MOST`] is
/// a hairpin, whose mitre would run far out of it: that's turned as
/// [`SatinCorner::Auto`] does, whatever the style.
pub const CORNER_TURN: f64 = 45.0;
pub const CORNER_TURN_MOST: f64 = 150.0;

/// How far along a cap from its inside corner to its outside point its
/// point is cut off.
const CAP_CUT: f64 = 0.5;

/// Points of a line nearer than this (units) are one, for finding its
/// corners.
const CORNER_GAP: f64 = 0.5;

/// A satin line's columns, each its own, with `corner`'s way round each
/// of its corners (see [`SatinCorner`]): in the order they're sewn, a cap
/// between the columns it covers the corner of. `None` if it has no
/// corner to turn that way, or a corner too near another or an end for
/// it: then it's the one column [`brush_rails`] makes.
pub(crate) fn cornered_rails(
    line: &[P],
    closed: bool,
    width: f64,
    position: f64,
    brush: SatinBrush,
    turn: f64,
    corner: SatinCorner,
) -> Option<Vec<Rails>> {
    // (A tapered brush thins to its ends: the line's, not each column's.)
    if corner == SatinCorner::Auto || brush == SatinBrush::Tapered || width <= 0.0 {
        return None;
    }
    let mut pts: Polyline = Vec::with_capacity(line.len());
    for &q in line {
        if pts.last().is_none_or(|l: &P| l.dist(q) > CORNER_GAP) {
            pts.push(q);
        }
    }
    let closed = closed && pts.len() > 2;
    if closed && pts[0].dist(pts[pts.len() - 1]) <= CORNER_GAP {
        pts.pop();
    }
    let n = pts.len();
    if n < 3 {
        return None;
    }
    let is_corner = |i: usize| -> bool {
        let (prev, next) = if closed {
            (pts[(i + n - 1) % n], pts[(i + 1) % n])
        } else if i == 0 || i + 1 == n {
            return false;
        } else {
            (pts[i - 1], pts[i + 1])
        };
        let (u, v) = ((pts[i] - prev).norm(), (next - pts[i]).norm());
        let deg = cross(u, v).atan2(u.dot(v)).abs().to_degrees();
        (CORNER_TURN..=CORNER_TURN_MOST).contains(&deg)
    };
    let corners: Vec<usize> = (0..n).filter(|&i| is_corner(i)).collect();
    if corners.is_empty() {
        return None;
    }
    // The line in pieces from corner to corner (a closed one's from its
    // first corner round to it again).
    let mut pieces: Vec<Polyline> = Vec::new();
    if closed {
        for (k, &i) in corners.iter().enumerate() {
            let j = corners[(k + 1) % corners.len()];
            let mut piece = vec![pts[i]];
            let mut m = i;
            loop {
                m = (m + 1) % n;
                piece.push(pts[m]);
                if m == j {
                    break;
                }
            }
            pieces.push(piece);
        }
    } else {
        let mut from = 0;
        for &i in corners.iter().chain(std::iter::once(&(n - 1))) {
            pieces.push(pts[from..=i].to_vec());
            from = i;
        }
    }
    // (A closed line's position is round its inside: each piece is told
    // which side that is.)
    let position = if closed {
        let mut ring = pts.clone();
        ring.push(pts[0]);
        if left_is_inside(&ring) { position } else { 1.0 - position }
    } else {
        position
    };
    let mut columns: Vec<Rails> = pieces
        .iter()
        .map(|p| brush_rails(p, false, width, position, brush, turn))
        .collect();
    if columns.iter().any(|r| r.a.len() < 2 || r.b.len() < 2) {
        return None;
    }
    // The way each piece runs out of its end and into its start.
    let out_of = |p: &Polyline| (p[p.len() - 1] - p[p.len() - 2]).norm();
    let into = |p: &Polyline| (p[1] - p[0]).norm();
    let joins = if closed { pieces.len() } else { pieces.len() - 1 };
    // What each end of each piece is cut to: how far on along the way it
    // runs (or back, less than 0) its rails a and b end or start.
    let mut ends = vec![(0.0, 0.0); pieces.len()];
    let mut starts = vec![(0.0, 0.0); pieces.len()];
    let mut caps: Vec<Option<Rails>> = vec![None; pieces.len()];
    // Where a mitre's point is, at each end.
    let mut tip_end: Vec<Option<P>> = vec![None; pieces.len()];
    let mut tip_start: Vec<Option<P>> = vec![None; pieces.len()];
    for k in 0..joins {
        let next = (k + 1) % pieces.len();
        let (d1, d2) = (out_of(&pieces[k]), into(&pieces[next]));
        let (r1, r2) = (&columns[k], &columns[next]);
        let (a1, b1) = (r1.a[r1.a.len() - 1], r1.b[r1.b.len() - 1]);
        let (a2, b2) = (r2.a[0], r2.b[0]);
        let ma = meet(a1, d1, a2, d2)?;
        let mb = meet(b1, d1, b2, d2)?;
        // (The outside of the corner is the rail whose two sides meet on
        // past where it ends.)
        let a_out = ma.0 > mb.0;
        let (o1, o2, mo, i1, mi) =
            if a_out { (a1, a2, ma, b1, mb) } else { (b1, b2, mb, a1, ma) };
        if mo.0.abs().max(mo.1.abs()) > width * 3.0 {
            return None;
        }
        match corner {
            SatinCorner::Auto => unreachable!(),
            SatinCorner::Mitered => {
                // (Each column's inside rail runs on along the mitre to
                // its outside point: the stitches stay square across
                // the column, shortening into the point.)
                ends[k] = (ma.0, mb.0);
                starts[next] = (ma.1, mb.1);
                let point = o1 + d1 * mo.0;
                tip_end[k] = Some(point);
                tip_start[next] = Some(point);
            }
            SatinCorner::HandSewn => {
                // On, square, to the far side of the next; which starts,
                // square, at this one's inside.
                let on = (meet(o1, d1, o2, d2)?.0 + meet(i1, d1, o2, d2)?.0) * 0.5;
                // (From where the first of its rails reaches that edge:
                // past a corner that isn't square, the other side then
                // starts a little over it, and none of it is left bare.)
                let (ai, bi) = (meet(i1, d1, a2, d2)?.1, meet(i1, d1, b2, d2)?.1);
                let from = ai.min(bi);
                ends[k] = (on, on);
                starts[next] = (from, from);
            }
            SatinCorner::Capped => {
                ends[k] = (mi.0, mi.0);
                starts[next] = (mi.1, mi.1);
                let inner = i1 + d1 * mi.0;
                let (p1, p2) = (o1 + d1 * mi.0, o2 + d2 * mi.1);
                let point = o1 + d1 * mo.0;
                let (c1, c2) = (p1.lerp(point, CAP_CUT), p2.lerp(point, CAP_CUT));
                // (From the inside corner out along each column's
                // outside edge, to the cut across the point.)
                let (ra, rb) = (vec![inner, p1, c1], vec![inner, p2, c2]);
                let sync = vec![(ra[0].dist(ra[1]), rb[0].dist(rb[1]))];
                caps[k] = Some(Rails { a: ra, b: rb, closed: false, sync });
            }
        }
    }
    for (k, r) in columns.iter_mut().enumerate() {
        let d1 = out_of(&pieces[k]);
        let d0 = into(&pieces[k]);
        let cut = cut_end(r, ends[k], d1, tip_end[k])?;
        let back = reversed(&cut);
        let cut = cut_end(&back, (-starts[k].0, -starts[k].1), -d0, tip_start[k])?;
        *r = reversed(&cut);
    }
    let mut out = Vec::with_capacity(pieces.len() * 2);
    for (r, cap) in columns.into_iter().zip(caps) {
        out.push(r);
        out.extend(cap);
    }
    Some(out)
}

/// How far a satin line's stitches reach from the line itself, units, where
/// [`cornered_rails`] turns its corners: a mitre's point, or a hand sewn
/// corner's column run on past it, sticks out further than half the column's
/// width. `None` if it turns no corner that way (then half the width, moved
/// by the position, is as far as it reaches).
pub(crate) fn cornered_reach(
    line: &[P],
    closed: bool,
    width: f64,
    position: f64,
    brush: SatinBrush,
    turn: f64,
    corner: SatinCorner,
) -> Option<f64> {
    let columns = cornered_rails(line, closed, width, position, brush, turn, corner)?;
    let mut ring: Polyline = line.to_vec();
    if closed && let Some(&first) = line.first() {
        ring.push(first);
    }
    // Bound contiguous spans of the line. Visit the nearer span first,
    // then skip any whose box is farther than the nearest segment so far.
    // This avoids a full scan for every tip on a path with many corners.
    use crate::geom::Bounds;
    const LEAF: usize = 8;
    let base = (ring.len() - 1).div_ceil(LEAF).next_power_of_two();
    let mut boxes = vec![Bounds::empty(); 2 * base];
    for (i, pair) in ring.windows(2).enumerate() {
        let b = &mut boxes[base + i / LEAF];
        b.add(pair[0]);
        b.add(pair[1]);
    }
    for i in (1..base).rev() {
        for child in [boxes[2 * i], boxes[2 * i + 1]] {
            if !child.is_empty() {
                boxes[i].add(child.min);
                boxes[i].add(child.max);
            }
        }
    }
    fn nearest(q: P, line: &[P], boxes: &[Bounds], i: usize, mut best: f64) -> f64 {
        let base = boxes.len() / 2;
        if i >= base {
            let start = (i - base) * LEAF;
            for w in line[start..].windows(2).take(LEAF) {
                let ab = w[1] - w[0];
                let l2 = ab.dot(ab);
                let t = if l2 > 1e-12 { ((q - w[0]).dot(ab) / l2).clamp(0.0, 1.0) } else { 0.0 };
                let d = q - (w[0] + ab * t);
                best = best.min(d.dot(d));
            }
            return best;
        }
        let bound = |j: usize| {
            let b = boxes[j];
            let x = (b.min.x - q.x).max(q.x - b.max.x).max(0.0);
            let y = (b.min.y - q.y).max(q.y - b.max.y).max(0.0);
            (x * x + y * y, j)
        };
        let (a, b) = (bound(i * 2), bound(i * 2 + 1));
        for (dist, j) in if a.0 < b.0 { [a, b] } else { [b, a] } {
            if dist < best {
                best = nearest(q, line, boxes, j, best);
            }
        }
        best
    }
    let from_line = |q| nearest(q, &ring, &boxes, 1, f64::INFINITY).sqrt();
    // (Only a column's ends are turned: within, it's as wide as ever.)
    let ends = |rail: &Polyline| -> Vec<P> {
        let n = rail.len();
        if n <= 6 { rail.clone() } else { rail[..3].iter().chain(&rail[n - 3..]).copied().collect() }
    };
    let far = columns
        .iter()
        .flat_map(|r| ends(&r.a).into_iter().chain(ends(&r.b)))
        .map(from_line)
        .fold(0.0, f64::max);
    far.is_finite().then_some(far)
}

/// Where lines `p + d s` and `q + e t` cross: `(s, t)`, if they do.
fn meet(p: P, d: P, q: P, e: P) -> Option<(f64, f64)> {
    let den = cross(d, e);
    if den.abs() < 1e-9 {
        return None;
    }
    Some((cross(q - p, e) / den, cross(q - p, d) / den))
}

/// Column `r` with its rails a and b ending `by.0` and `by.1` on (or back,
/// less than 0) along `d`, the way it runs out of its end, from where they
/// end: run on in a straight line, or cut short. With a `tip`, the rail cut
/// shorter runs on from there to it, where the other ends (a mitre's
/// point), and a rung across where it turns keeps the stitches square up
/// to there. `None` if a rail would be cut back to nothing.
fn cut_end(r: &Rails, by: (f64, f64), d: P, tip: Option<P>) -> Option<Rails> {
    let cut = |rail: &[P], by: f64| -> Option<(Polyline, usize)> {
        let end = rail[rail.len() - 1];
        let to = end + d * by;
        let mut kept = rail.len();
        if by < 0.0 {
            while kept > 0 && (rail[kept - 1] - end).dot(d) > by - 1e-6 {
                kept -= 1;
            }
        }
        if kept == 0 {
            return None;
        }
        let mut out = rail[..kept].to_vec();
        if out[kept - 1].dist(to) > 1e-6 {
            out.push(to);
        }
        (out.len() > 1).then_some((out, kept))
    };
    let (mut a, ka) = cut(&r.a, by.0)?;
    let (mut b, kb) = cut(&r.b, by.1)?;
    // (Rungs on what both rails kept, as they were.)
    let (ka, kb) = (polyline_length(&r.a[..ka]), polyline_length(&r.b[..kb]));
    let mut sync: Vec<(f64, f64)> =
        r.sync.iter().copied().filter(|s| s.0 < ka && s.1 < kb).collect();
    if let Some(tip) = tip {
        // The inside rail turns at its end, the outside one goes on past
        // it: a rung from the turn square across.
        let (la, lb) = (polyline_length(&a), polyline_length(&b));
        let (a_in, inner) = if by.0 < by.1 { (true, by.0) } else { (false, by.1) };
        let (lo, li, outer) = if a_in { (lb, la, by.1) } else { (la, lb, by.0) };
        let across = lo - (outer - inner);
        let rung = if a_in { (li, across) } else { (across, li) };
        if across > 0.0 && sync.last().is_none_or(|s| s.0 < rung.0 && s.1 < rung.1) {
            sync.push(rung);
        }
        let rail = if a_in { &mut a } else { &mut b };
        if rail[rail.len() - 1].dist(tip) > 1e-6 {
            rail.push(tip);
        }
    }
    let (la, lb) = (polyline_length(&a), polyline_length(&b));
    if la < 1.0 || lb < 1.0 {
        return None;
    }
    sync.retain(|s| s.0 < la && s.1 < lb);
    Some(Rails { a, b, closed: false, sync })
}

/// Subpath ends nearer than this (units) are one point: a loop drawn
/// without being closed.
const LOOP_GAP: f64 = 0.5;

/// Two-rail satin from a stroke path with several subpaths (Ink/Stitch
/// style): two of them are the rails and the rest are rungs, which say
/// where on each rail a stitch across begins and ends. `marked` names the
/// rails (indices into `lines`), for a path that says which they are;
/// otherwise they're told apart by what crosses what (see [`pick_rails`]).
/// Returns `None` if the subpaths don't look like a pair of rails.
pub fn rails_from_subpaths(
    lines: &[(Polyline, bool)],
    marked: Option<(usize, usize)>,
) -> Option<Rails> {
    if lines.len() < 2 {
        return None;
    }
    let marked = marked.filter(|&(i, j)| i != j && i < lines.len() && j < lines.len());
    let (ia, ib) = marked.unwrap_or_else(|| pick_rails(lines));
    if lines[ia].0.len() < 2 || lines[ib].0.len() < 2 {
        return None;
    }
    let (la, lb) = (polyline_length(&lines[ia].0), polyline_length(&lines[ib].0));
    // (Rails that are told which they are needn't look alike.)
    if marked.is_none() && lb.min(la) < la.max(lb) * 0.4 {
        return None;
    }
    // A loop is one whether the path closes it or just ends where it began.
    let is_loop = |(l, closed): &(Polyline, bool)| {
        *closed || (l.len() > 3 && l[0].dist(*l.last().unwrap()) < LOOP_GAP)
    };
    let closed = is_loop(&lines[ia]) && is_loop(&lines[ib]);
    // (A closed rail: its first point again at the end.)
    let close = |l: &Polyline| {
        let mut l = l.clone();
        if closed && l.len() > 2 {
            if l[0].dist(*l.last().unwrap()) < LOOP_GAP {
                l.pop();
            }
            l.push(l[0]);
        }
        l
    };
    let mut a = close(&lines[ia].0);
    let mut b = close(&lines[ib].0);
    let rungs: Vec<&Polyline> = (0..lines.len())
        .filter(|&k| k != ia && k != ib)
        .map(|k| &lines[k].0)
        .collect();
    let mut sync: Vec<(f64, f64)> = Vec::new();
    if !closed {
        let same = a[0].dist(b[0]) + a.last().unwrap().dist(*b.last().unwrap());
        let flipped = a[0].dist(*b.last().unwrap()) + a.last().unwrap().dist(b[0]);
        let read = |b: &Polyline| -> Vec<(f64, f64)> {
            in_step(rungs.iter().flat_map(|r| rung_marks(&a, b, r)).collect()).0
        };
        // Rail b runs the way that puts its ends nearest rail a's, unless
        // the rungs say otherwise: a wide column bent nearly right round
        // begins as near where the other rail ends.
        let mut turned = b.clone();
        turned.reverse();
        if flipped < same {
            std::mem::swap(&mut b, &mut turned);
        }
        sync = read(&b);
        if sync.len() < rungs.len() {
            let other = read(&turned);
            if other.len() > sync.len() {
                (b, sync) = (turned, other);
            }
        }
    } else {
        turn_alike(&a, &mut b);
        match in_step_round(&a, &b, &rungs) {
            // Both rails begin at the first rung, so the rest are measured
            // from a stitch that's known to be one. (Measured from wherever
            // each rail happened to begin, a rung just before one start and
            // just after the other pairs the whole of one rail with a
            // sliver of the other.)
            Some(((a0, b0), rest)) => {
                a = rotate_loop(&a, a0);
                b = rotate_loop(&b, b0);
                sync = rest;
            }
            // No rungs: rail b begins at its point nearest rail a's start.
            None => {
                let at = nearest_arc(&b, a[0]);
                b = rotate_loop(&b, at);
            }
        }
    }
    // Rails must be close relative to their length to be one column.
    if marked.is_none() {
        let mid_a = Arc::new(&a).at(polyline_length(&a) * 0.5);
        let mid_b = Arc::new(&b).at(polyline_length(&b) * 0.5);
        if mid_a.dist(mid_b) > 150.0 {
            return None;
        }
    }
    Some(Rails { a, b, closed, sync })
}

/// Which two of `lines` [`rails_from_subpaths`] takes for the rails (the
/// rest are rungs), if they make a column.
pub fn rails_of_subpaths(
    lines: &[(Polyline, bool)],
    marked: Option<(usize, usize)>,
) -> Option<(usize, usize)> {
    rails_from_subpaths(lines, marked)?;
    let marked = marked.filter(|&(i, j)| i != j && i < lines.len() && j < lines.len());
    Some(marked.unwrap_or_else(|| pick_rails(lines)))
}

/// Which two of a satin path's subpaths are its rails. A rung crosses both
/// rails, and the rails don't cross each other: so the rails are the pair
/// that every other subpath crosses. Where that fits more than one pair
/// (two rails and two rungs make a # either way up) the first two subpaths
/// are the rails if they're such a pair, as Ink/Stitch has it, and
/// otherwise the longest pair; where it fits none (rungs that stop short
/// of a rail), the two longest subpaths.
fn pick_rails(lines: &[(Polyline, bool)]) -> (usize, usize) {
    let n = lines.len();
    let len: Vec<f64> = lines.iter().map(|(l, _)| polyline_length(l)).collect();
    let mut by_len: Vec<usize> = (0..n).collect();
    by_len.sort_by(|&i, &j| len[j].total_cmp(&len[i]));
    let longest = (by_len[0], by_len[1]);
    if n == 2 {
        return longest;
    }
    let boxes: Vec<crate::geom::Bounds> = lines
        .iter()
        .map(|(l, _)| {
            let mut b = crate::geom::Bounds::empty();
            l.iter().for_each(|&p| b.add(p));
            b
        })
        .collect();
    let crosses = |i: usize, j: usize| -> bool {
        let (bi, bj) = (&boxes[i], &boxes[j]);
        if bi.is_empty()
            || bj.is_empty()
            || bi.min.x > bj.max.x
            || bj.min.x > bi.max.x
            || bi.min.y > bj.max.y
            || bj.min.y > bi.max.y
        {
            return false;
        }
        let segs = |k: usize| {
            let (l, closed) = &lines[k];
            let wrap = (*closed && l.len() > 2).then(|| (l[l.len() - 1], l[0]));
            l.windows(2).map(|w| (w[0], w[1])).chain(wrap)
        };
        // (Two open lines that meet at an end of each, a leaf's rails at
        // its tip, touch there and don't cross: only rungs go across.)
        let ends = |k: usize| {
            let (l, closed) = &lines[k];
            (!*closed && l.len() >= 2).then(|| [l[0], l[l.len() - 1]])
        };
        let at_ends = |x: P| {
            let near = |k: usize| ends(k).is_some_and(|e| e.iter().any(|&q| q.dist(x) < LOOP_GAP));
            near(i) && near(j)
        };
        segs(i).any(|(p, p2)| {
            segs(j).any(|(q, q2)| {
                seg_intersect(p, p2, q, q2).is_some_and(|t| !at_ends(p + (p2 - p) * t))
            })
        })
    };
    let mut cross = vec![false; n * n];
    for i in 0..n {
        for j in i + 1..n {
            let c = crosses(i, j);
            cross[i * n + j] = c;
            cross[j * n + i] = c;
        }
    }
    let rails = |i: usize, j: usize| {
        !cross[i * n + j]
            && (0..n).all(|k| k == i || k == j || (cross[k * n + i] && cross[k * n + j]))
    };
    let mut fits: Vec<(usize, usize)> = Vec::new();
    for i in 0..n {
        for j in i + 1..n {
            if rails(i, j) {
                fits.push((i, j));
            }
        }
    }
    // (The longer rail first, as the two longest are.)
    let longer_first = |(i, j): (usize, usize)| if len[j] > len[i] { (j, i) } else { (i, j) };
    match fits.len() {
        0 => longest,
        1 => longer_first(fits[0]),
        _ if fits.contains(&(0, 1)) => longer_first((0, 1)),
        _ => fits
            .into_iter()
            .max_by(|x, y| (len[x.0] + len[x.1]).total_cmp(&(len[y.0] + len[y.1])))
            .map(longer_first)
            .unwrap_or(longest),
    }
}

/// Where `rung` crosses `rail`: (arc length along the rail, the point).
fn hits(rail: &[P], rung: &[P]) -> Vec<(f64, P)> {
    let mut out = Vec::new();
    let mut s = 0.0;
    for w in rail.windows(2) {
        let d = w[0].dist(w[1]);
        for r in rung.windows(2) {
            if let Some(t) = seg_intersect(w[0], w[1], r[0], r[1]) {
                out.push((s + t * d, w[0].lerp(w[1], t)));
            }
        }
        s += d;
    }
    out
}

/// A stitch a rung could mark: where it crosses rail a, where it crosses
/// rail b (arc lengths), and how far apart those are.
type Mark = (f64, f64, f64);

/// Every stitch `rung` could mark on rails `a` and `b`: each place it
/// crosses the one with each place it crosses the other. (Usually there's
/// one of each. A rung that reaches past a rail can cross another part of
/// the column too, where the column bends back beside itself.)
pub(crate) fn rung_marks(a: &[P], b: &[P], rung: &[P]) -> Vec<Mark> {
    let on_b = hits(b, rung);
    hits(a, rung)
        .iter()
        .flat_map(|x| on_b.iter().map(|y| (x.0, y.0, x.1.dist(y.1))))
        .collect()
}

/// The stitches the rungs mark: of all they could (`marks`), the most that
/// go forward along both rails together, as a column's stitches do, and of
/// as many as that, the shortest. Which crossing of a rail is the rung's
/// own can't be told from the rung alone (the nearest pair can be the end
/// of one stretch of the column and the side of the next), only from the
/// rungs either side of it; and one that's out of step with the rest is
/// left out, whichever comes first. With how long they are in all.
fn in_step(mut marks: Vec<Mark>) -> (Vec<(f64, f64)>, f64) {
    marks.retain(|m| m.0.is_finite() && m.1.is_finite());
    // (At one place on rail a, the furthest along rail b first: none of
    // them goes on from another.)
    marks.sort_by(|x, y| x.0.total_cmp(&y.0).then(y.1.total_cmp(&x.1)));
    let mut along_b: Vec<f64> = marks.iter().map(|m| m.1).collect();
    along_b.sort_by(f64::total_cmp);
    along_b.dedup();
    // The best run of stitches ending at each mark: how many, how long and
    // the mark before; and, in `best`, the best that ends within a stretch
    // of rail b (a Fenwick tree over the places on it, so that a rung
    // scribbled to and fro over the column is read as quickly).
    let mut runs: Vec<(usize, f64, Option<usize>)> = Vec::with_capacity(marks.len());
    let mut best: Vec<Option<usize>> = vec![None; along_b.len() + 1];
    let better = |runs: &[(usize, f64, Option<usize>)], x: usize, y: Option<usize>| {
        y.is_none_or(|y| runs[x].0 > runs[y].0 || (runs[x].0 == runs[y].0 && runs[x].1 < runs[y].1 - 1e-9))
    };
    for (i, m) in marks.iter().enumerate() {
        let at = along_b.partition_point(|&s| s < m.1);
        let (mut before, mut k) = (None, at);
        while k > 0 {
            if let Some(x) = best[k]
                && better(&runs, x, before)
            {
                before = Some(x);
            }
            k &= k - 1;
        }
        let (count, long) = before.map_or((0, 0.0), |x: usize| (runs[x].0, runs[x].1));
        runs.push((count + 1, long + m.2, before));
        k = at + 1;
        while k < best.len() {
            if better(&runs, i, best[k]) {
                best[k] = Some(i);
            }
            k += k & k.wrapping_neg();
        }
    }
    let mut end = None;
    for i in 0..runs.len() {
        if better(&runs, i, end) {
            end = Some(i);
        }
    }
    let long = end.map_or(0.0, |i| runs[i].1);
    let mut kept = Vec::new();
    while let Some(i) = end {
        kept.push((marks[i].0, marks[i].1));
        end = runs[i].2;
    }
    kept.reverse();
    (kept, long)
}

/// [`in_step`] round a ring, two closed rails: the stitch the rails are
/// begun at, and the rest measured from it.
fn in_step_round(a: &[P], b: &[P], rungs: &[&Polyline]) -> Option<((f64, f64), Vec<(f64, f64)>)> {
    let (la, lb) = (polyline_length(a), polyline_length(b));
    let same = |x: f64, y: f64| (x - y).abs() < 1e-9;
    // Each place a rung crosses rail a, with the stitches it could mark
    // there, and how many the rung could mark in all.
    let mut places: Vec<(f64, usize, Vec<Mark>)> = Vec::new();
    let mut could: Vec<(usize, usize)> = Vec::new();
    let mut marks: Vec<Mark> = Vec::new();
    for (k, rung) in rungs.iter().enumerate() {
        let of = rung_marks(a, b, rung);
        let first = places.len();
        for &m in &of {
            match places[first..].iter_mut().find(|p| same(p.0, m.0)) {
                Some(p) => p.2.push(m),
                None => places.push((m.0, k, vec![m])),
            }
        }
        let mut on_b: Vec<f64> = of.iter().map(|m| m.1).collect();
        on_b.sort_by(f64::total_cmp);
        on_b.dedup_by(|x, y| same(*x, *y));
        could.push((places.len() - first, on_b.len()));
        marks.extend(of);
    }
    places.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut best: Option<((f64, f64), Vec<(f64, f64)>, f64)> = None;
    for (_, rung, starts) in places {
        // Every run through the places tried already has been seen: one
        // that goes through none of them can't be as long as this.
        let most: usize = could.iter().map(|&(x, y)| x.min(y)).sum();
        if best.as_ref().is_some_and(|b| b.1.len() + 1 > most) {
            break;
        }
        could[rung].0 -= 1;
        for (a0, b0, across) in starts {
            let from = marks
                .iter()
                .map(|&(x, y, d)| ((x - a0).rem_euclid(la), (y - b0).rem_euclid(lb), d))
                .filter(|m| m.0 > 1e-9 && m.1 > 1e-9 && m.0 < la - 1e-9 && m.1 < lb - 1e-9)
                .collect();
            let (rest, long) = in_step(from);
            let long = long + across;
            if best.as_ref().is_none_or(|b| {
                rest.len() > b.1.len() || (rest.len() == b.1.len() && long < b.2 - 1e-6)
            }) {
                best = Some(((a0, b0), rest, long));
            }
        }
    }
    best.map(|(start, rest, _)| (start, rest))
}

/// The arc length along `line` of its point nearest `p`.
fn nearest_arc(line: &[P], p: P) -> f64 {
    let (mut best, mut best_d, mut s) = (0.0, f64::INFINITY, 0.0);
    for w in line.windows(2) {
        let d = w[0].dist(w[1]);
        let t = if d > 0.0 {
            ((p - w[0]).dot(w[1] - w[0]) / (d * d)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let dist = w[0].lerp(w[1], t).dist(p);
        if dist < best_d {
            (best, best_d) = (s + t * d, dist);
        }
        s += d;
    }
    best
}

/// A closed loop (its first point again at the end) begun instead at arc
/// length `s` along it.
fn rotate_loop(ring: &[P], s: f64) -> Polyline {
    let n = ring.len();
    if n < 3 {
        return ring.to_vec();
    }
    let arc = Arc::new(ring);
    let s = s.rem_euclid(arc.len().max(1e-9));
    let start = arc.at(s);
    // The first vertex past `s`.
    let i = arc.cum.partition_point(|&c| c <= s).clamp(1, n - 1);
    let mut out = Vec::with_capacity(n + 1);
    out.push(start);
    // On round to the end (which is the first point), then from the second
    // point up to where it began.
    out.extend(ring[i..n].iter().copied());
    out.extend(ring[1..i].iter().copied());
    out.push(start);
    out.dedup_by(|q, p| q.dist(*p) < 1e-9);
    if out.len() > 1 && out[0].dist(*out.last().unwrap()) > 1e-9 {
        out.push(start);
    }
    out
}

fn seg_intersect(p: P, p2: P, q: P, q2: P) -> Option<f64> {
    let (r, s) = (p2 - p, q2 - q);
    let d = cross(r, s);
    if d.abs() < 1e-12 {
        return None;
    }
    let t = cross(q - p, s) / d;
    let u = cross(q - p, r) / d;
    ((0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)).then_some(t)
}

fn signed_area(r: &[P]) -> f64 {
    let n = r.len();
    (0..n).map(|i| cross(r[i], r[(i + 1) % n])).sum::<f64>() * 0.5
}

/// Make closed rail `b` (its first point again at the end) run the same
/// way round as `a`.
fn turn_alike(a: &[P], b: &mut Polyline) {
    let open = |r: &[P]| -> Polyline {
        let mut v = r.to_vec();
        if v.len() > 1 && v[0].dist(*v.last().unwrap()) < 1e-9 {
            v.pop();
        }
        v
    };
    if signed_area(&open(a)).signum() != signed_area(&open(b)).signum() {
        b.reverse();
    }
}

/// Make closed rail `b` run the same way round as `a`, starting nearest `a[0]`.
fn align_loop(a: &[P], b: &mut Polyline) {
    let open = |r: &[P]| -> Polyline {
        let mut v = r.to_vec();
        if v.len() > 1 && v[0].dist(*v.last().unwrap()) < 1e-9 {
            v.pop();
        }
        v
    };
    let a0 = open(a);
    let mut b0 = open(b);
    if signed_area(&a0).signum() != signed_area(&b0).signum() {
        b0.reverse();
    }
    let start = (0..b0.len())
        .min_by(|&i, &j| b0[i].dist(a0[0]).total_cmp(&b0[j].dist(a0[0])))
        .unwrap_or(0);
    b0.rotate_left(start);
    b0.push(b0[0]);
    *b = b0;
}

/// Why a filled shape couldn't become a satin column.
#[derive(Clone, Debug, PartialEq)]
pub enum AutoSatinError {
    TooManyHoles,
    TooComplex,
    TooWide(f64),
}

impl std::fmt::Display for AutoSatinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AutoSatinError::TooManyHoles => write!(
                f,
                "has more than one hole, too many for one satin column"
            ),
            AutoSatinError::TooComplex => {
                write!(
                    f,
                    "branches or bends too much for satin; split it into simple strokes, or use Fill"
                )
            }
            AutoSatinError::TooWide(w) => write!(
                f,
                "is {:.1} mm {TOO_WIDE} {:.0} mm snag. Narrow it, or use Fill",
                w / 10.0,
                AUTO_MAX_WIDTH / 10.0
            ),
        }
    }
}

/// What [`AutoSatinError::TooWide`] says of a part, after its width.
const TOO_WIDE: &str = "wide; satin stitches over";

/// Whether why a part isn't a satin column (an [`AutoSatinError`], as
/// it's said) is that it's too wide for one.
pub fn says_too_wide(why: &str) -> bool {
    why.contains(TOO_WIDE)
}

/// Widest stitch allowed in an automatic satin, units.
pub const AUTO_MAX_WIDTH: f64 = 80.0;

/// Group rings into components: each outer ring with the rings directly inside it.
pub fn components(rings: &[Polyline], rule: FillRule) -> Vec<Vec<Polyline>> {
    let n = rings.len();
    // A point outside a ring's box is outside the ring: most pairs are
    // settled without walking the ring (lettering has hundreds).
    let boxes: Vec<crate::geom::Bounds> = rings
        .iter()
        .map(|r| {
            let mut b = crate::geom::Bounds::empty();
            r.iter().for_each(|&p| b.add(p));
            b
        })
        .collect();
    let in_box = |j: usize, p: P| {
        let b = &boxes[j];
        p.x >= b.min.x && p.x <= b.max.x && p.y >= b.min.y && p.y <= b.max.y
    };
    let inside = |j: usize, p: P| in_box(j, p) && point_inside(&rings[j..=j], FillRule::NonZero, p);
    let depth: Vec<usize> = (0..n)
        .map(|i| {
            if rings[i].len() < 3 {
                return 0;
            }
            (0..n)
                .filter(|&j| j != i && rings[j].len() >= 3 && inside(j, rings[i][0]))
                .count()
        })
        .collect();
    let mut comps: Vec<Vec<Polyline>> = Vec::new();
    for i in 0..n {
        if rings[i].len() >= 3 && depth[i].is_multiple_of(2) {
            let mut comp = vec![rings[i].clone()];
            for j in 0..n {
                if rings[j].len() >= 3 && depth[j] == depth[i] + 1 && inside(i, rings[j][0]) {
                    comp.push(rings[j].clone());
                }
            }
            comps.push(comp);
        }
    }
    let _ = rule;
    comps
}

/// A rectangular stem or dot already gives us both rails. Splitting its
/// resampled outline at the middle of each end would instead sew a fan
/// into each tip, sometimes stacking several stitches along the end.
pub(crate) fn rectangular_column(ring: &[P]) -> Option<Rails> {
    let &[a, b, c, d] = ring else { return None };
    let (u, v) = (b - a, d - a);
    let width = u.len().min(v.len());
    // Allow for rounding in transformed font outlines. A slanted end
    // still needs the usual rung placement, as does a tapered stroke.
    if !(1.0..=AUTO_MAX_WIDTH).contains(&width)
        || (a + u + v).dist(c) > 1e-4
        || u.dot(v).abs() > 1e-6 * u.len() * v.len()
    {
        return None;
    }
    let (a, b) = if u.dot(u) >= v.dot(v) {
        (vec![a, b], vec![d, c])
    } else {
        (vec![b, c], vec![a, d])
    };
    Some(Rails {
        a,
        b,
        closed: false,
        sync: Vec::new(),
    })
}

/// Rails for one filled component (outer ring + holes).
pub fn auto_rails(comp: &[Polyline]) -> Result<Rails, AutoSatinError> {
    let rails = whole_rails(comp)?;
    let (widest, astray) = across(comp, &rails);
    if widest > AUTO_MAX_WIDTH {
        return Err(AutoSatinError::TooWide(widest));
    }
    if astray {
        return Err(AutoSatinError::TooComplex);
    }
    Ok(rails)
}

/// Whether a column's stitches are longer than a satin's may be: it's
/// sewn in rows (see [`SatinParams::rows`]).
pub fn is_wide(r: &Rails) -> bool {
    pairs(r, 10.0).iter().any(|(a, b)| a.dist(*b) > AUTO_MAX_WIDTH)
}

/// How long the longest stitch across a part's one column is, and whether
/// too many of them leave the part for it to be one.
fn across(comp: &[Polyline], rails: &Rails) -> (f64, bool) {
    let ps = pairs(rails, 10.0);
    let mut bad = 0;
    let mut widest: f64 = 0.0;
    for &(a, b) in &ps {
        let w = a.dist(b);
        widest = widest.max(w);
        if w > 1.0 && !point_inside(comp, FillRule::EvenOdd, a.lerp(b, 0.5)) {
            bad += 1;
        }
    }
    (widest, bad as f64 > ps.len() as f64 * 0.08)
}

/// A part as one column, whatever its width: between its two tips, or
/// round its hole.
fn whole_rails(comp: &[Polyline]) -> Result<Rails, AutoSatinError> {
    let rails = match comp.len() {
        1 => tips_of(&comp[0], true).ok_or(AutoSatinError::TooComplex)?,
        2 => {
            let mut a = comp[0].clone();
            a.push(a[0]);
            let mut b = comp[1].clone();
            align_loop(&a, &mut b);
            Rails {
                a,
                b,
                closed: true,
                sync: Vec::new(),
            }
        }
        _ => return Err(AutoSatinError::TooManyHoles),
    };
    Ok(rails)
}

/// Resample a closed ring to roughly even spacing.
fn resample_ring(ring: &[P], step: f64) -> Polyline {
    let mut closed = ring.to_vec();
    closed.push(ring[0]);
    let mut out = crate::geom::resample_keep_corners(&closed, step);
    out.pop();
    out
}

/// Split a single ring at its two tips into rails running tip to tip.
pub(crate) fn split_at_tips(ring: &[P]) -> Option<Rails> {
    tips_of(ring, false)
}

/// [`split_at_tips`], of a ring that's a whole part of a shape
/// (`whole`), not a piece cut off one.
fn tips_of(ring: &[P], whole: bool) -> Option<Rails> {
    if ring.len() < 3 {
        return None;
    }
    let total = polyline_length(&[ring, &ring[..1]].concat());
    let r = resample_ring(ring, (total / 240.0).max(2.0));
    let n = r.len();
    if n < 6 {
        return None;
    }
    let mut cum = vec![0.0; n + 1];
    for i in 0..n {
        cum[i + 1] = cum[i] + r[i].dist(r[(i + 1) % n]);
    }
    let per = cum[n];
    let rails_for = |i: usize, j: usize| -> Rails {
        let a: Polyline = (i..=j).map(|k| r[k]).collect();
        let b: Polyline = (0..=(n - j + i)).map(|k| r[(i + n - k) % n]).collect();
        Rails {
            a,
            b,
            closed: false,
            sync: Vec::new(),
        }
    };
    // A convex part (a dot, a plain bar) has no strokes to end: its
    // column runs the length of the narrowest strip it lies in, and the
    // stitches across it the short way (a square dot side to side, not
    // corner to corner). Not a piece cut off a letter, which ends at its
    // cuts.
    if whole && let Some((i, j)) = narrowest_way(ring, &r) {
        return Some(rails_for(i.min(j), i.max(j)));
    }
    // Candidate tips: far apart, splitting the outline into similar halves.
    let stride = (n / 120).max(1);
    let mut cands: Vec<(f64, usize, usize)> = Vec::new();
    for i in (0..n).step_by(stride) {
        for j in (i + 1..n).step_by(stride) {
            let arc = cum[j] - cum[i];
            let bal = arc.min(per - arc) / arc.max(per - arc);
            cands.push((r[i].dist(r[j]) * bal, i, j));
        }
    }
    let best = cands.iter().map(|c| c.0).fold(0.0, f64::max);
    if best <= 0.0 {
        return None;
    }
    // Among near-best candidates, prefer the one giving the narrowest stitches
    // (e.g. a bar splits at its short ends, not its corners).
    let mean_width = |rails: &Rails| -> f64 {
        let step = polyline_length(&rails.a).max(polyline_length(&rails.b)) / 24.0;
        let ps = pairs(rails, step.max(1.0));
        ps.iter().map(|(a, b)| a.dist(*b)).sum::<f64>() / ps.len().max(1) as f64
    };
    // Each candidate's width worked out once (not twice per comparison).
    cands
        .iter()
        .filter(|c| c.0 >= best * 0.85)
        .map(|&(_, i, j)| {
            let rails = rails_for(i, j);
            (mean_width(&rails), rails)
        })
        .min_by(|x, y| x.0.total_cmp(&y.0))
        .map(|(_, rails)| rails)
}

/// Of a convex outline (`ring`; `None` if it isn't one), the points of
/// its resampling `r` at the ends of the narrowest strip it lies in: the
/// strip along one of its edges (the narrowest always is: rotating
/// calipers find it in one pass; a dot's few edges are each tried here),
/// the ends where the strip's middle line leaves the outline.
fn narrowest_way(ring: &[P], r: &[P]) -> Option<(usize, usize)> {
    let n = ring.len();
    let edge = |i: usize| ring[(i + 1) % n] - ring[i];
    // Convex: every corner turns the same way (or not at all).
    let turns: Vec<f64> = (0..n).map(|i| cross(edge(i), edge((i + 1) % n))).collect();
    let most = turns.iter().fold(0.0f64, |m, t| m.max(t.abs()));
    if most <= 0.0
        || !(turns.iter().all(|&t| t >= -1e-9 * most) || turns.iter().all(|&t| t <= 1e-9 * most))
    {
        return None;
    }
    // The edge the outline is narrowest across: its direction, and how
    // far across.
    let (along, across) = (0..n)
        .filter(|&i| edge(i).len() > 1e-9)
        .map(|i| {
            let u = edge(i).norm();
            let wide = ring
                .iter()
                .map(|&p| cross(u, p - ring[i]).abs())
                .fold(0.0, f64::max);
            (u, wide)
        })
        .min_by(|x, y| x.1.total_cmp(&y.1))?;
    // The strip's middle line, where it leaves the outline each way, and
    // the samples nearest there.
    let normal = along.perp();
    let lo = ring
        .iter()
        .map(|&p| p.dot(normal))
        .fold(f64::INFINITY, f64::min);
    let middle = lo + across * 0.5;
    let crossings: Vec<f64> = (0..n)
        .filter_map(|i| {
            let (p, q) = (ring[i], ring[(i + 1) % n]);
            let (dp, dq) = (p.dot(normal) - middle, q.dot(normal) - middle);
            (dp * dq <= 0.0 && (dp - dq).abs() > 1e-12)
                .then(|| p.lerp(q, dp / (dp - dq)).dot(along))
        })
        .collect();
    let at = |t: f64| -> Option<usize> {
        let target = along * t + normal * middle;
        (0..r.len()).min_by(|&x, &y| r[x].dist(target).total_cmp(&r[y].dist(target)))
    };
    let end = |sign: f64| {
        let t = crossings
            .iter()
            .copied()
            .max_by(|x, y| (sign * x).total_cmp(&(sign * y)))?;
        at(t)
    };
    let (i, j) = (end(1.0)?, end(-1.0)?);
    (i != j).then_some((i, j))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 14 mm stroke satin, as drawn with nothing but `_satin` (its split
    /// on, at 7 mm) and with each underlay: none of its stitches is longer
    /// than a machine sews as one (zigzag underlay crosses nearly the whole
    /// width, and the edge run crosses it once). With the split turned off
    /// the underlay is still never over the longest stitch.
    #[test]
    fn a_wide_satins_underlay_is_split_with_any_underlay() {
        let most = crate::limits::LONGEST_STITCH_MM * 10.0;
        let longest = |id: &str| {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="40mm" height="24mm" viewBox="0 0 40 24"><path id="{id}" d="M4 12 C14 4 26 20 36 12" fill="none" stroke="#c8352b" stroke-width="14"/></svg>"##
            );
            let shapes = crate::svg::load(svg.as_bytes()).unwrap();
            let d = crate::design::plan("t", &shapes, &Default::default());
            d.blocks
                .iter()
                .flat_map(|b| &b.runs)
                .flat_map(|r| r.pts.windows(2).map(|w| w[0].dist(w[1])))
                .fold(0.0, f64::max)
        };
        for id in [
            "band_satin",
            "band_satin_ul=center",
            "band_satin_ul=edge",
            "band_satin_ul=zigzag",
            "band_satin_ul=edge+zigzag",
            "band_satin_ul=center+edge+zigzag",
        ] {
            let l = longest(id);
            assert!(l <= most, "{id}: a stitch {:.1} mm long", l / 10.0);
        }

        // Split off: the top stitches are as long as the column is wide
        // (as asked), but its underlay is split at the longest stitch.
        let r = rails_from_centerline(&[P::new(0.0, 0.0), P::new(300.0, 0.0)], false, 140.0);
        for ul in [underlay::CONTOUR, underlay::ZIGZAG, underlay::CONTOUR | underlay::ZIGZAG] {
            let (sewn, _, under) = column_marked(&r, &params(ul), &NO_LAPS);
            let l = sewn[..under].windows(2).map(|w| w[0].dist(w[1])).fold(0.0, f64::max);
            assert!(l <= most, "underlay {ul}: a stitch {:.1} mm long", l / 10.0);
        }
    }

    fn params(underlay: u8) -> SatinParams {
        SatinParams {
            spacing: 4.0,
            pull: 0.0,
            underlay,
            underlay_inset: UNDERLAY_INSET,
            underlay_spacing: ZIGZAG_UNDERLAY_SPACING,
            run_len: 25.0,
            short_stitches: true,
            split: None,
            split_random: 0.0,
            edges: [0.; 2],
            style: Default::default(),
            lean: 0.0,
            even: false,
            rows: None,
        }
    }

    #[test]
    fn zigzag_spacing_changes_only_the_zigzag() {
        let rails = Rails {
            a: vec![P::new(0., 0.), P::new(400., 0.)],
            b: vec![P::new(0., 60.), P::new(400., 60.)],
            closed: false,
            sync: vec![(0., 0.), (400., 400.)],
        };
        let count = |pass, spacing| {
            let p = SatinParams { underlay_spacing: spacing, ..params(pass) };
            column_marked(&rails, &p, &NO_LAPS).2
        };
        assert!(count(underlay::ZIGZAG, 10.) > count(underlay::ZIGZAG, 30.));
        assert_eq!(count(underlay::CONTOUR, 10.), count(underlay::CONTOUR, 30.));
    }

    #[test]
    fn contour_underlay_sits_the_set_inset_inside_the_rails_capped_on_narrow_columns() {
        let straight = |w: f64| Rails {
            a: vec![P::new(0.0, 0.0), P::new(100.0, 0.0)],
            b: vec![P::new(0.0, w), P::new(100.0, w)],
            closed: false,
            sync: vec![(0.0, 0.0), (100.0, 100.0)],
        };
        // The contour pass alone: its points are all under the underlay's
        // distance from a rail (top stitches lie on the rails).
        let inner = |w: f64, inset: f64| {
            let p = SatinParams { underlay_inset: inset, ..params(underlay::CONTOUR) };
            let pts = underlay_and_top(&straight(w), &p).0;
            assert!(!pts.is_empty());
            pts.iter().map(|q| q.y.min(w - q.y)).fold(f64::MAX, f64::min)
        };
        assert!((inner(40.0, 8.0) - 8.0).abs() < 1e-9);
        assert!((inner(40.0, 0.0) - 0.0).abs() < 1e-9);
        // 12 wide: a quarter is 3, not 8.
        assert!((inner(12.0, 8.0) - 3.0).abs() < 1e-9);
        // None (the stock inset) is what it always was.
        assert!((inner(40.0, UNDERLAY_INSET) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn a_flat_end_split_between_both_rails_sews_corner_to_corner() {
        // A resampled tip off centre on the end of a stem. Keep the
        // rung down the stroke in place, dropping one on the end itself.
        let tip = P::new(6.0, 0.0);
        let r = Rails {
            a: vec![tip, P::new(3.0, 0.0), P::new(0.0, 0.0), P::new(0.0, 60.0)],
            b: vec![tip, P::new(20.0, 0.0), P::new(20.0, 60.0)],
            sync: vec![(3.0, 7.0), (36.0, 44.0)],
            closed: false,
        };
        let outline = r.outline();
        for rails in [r.clone(), reversed(&r)] {
            let flat = flat_ends(&rails, &outline).unwrap();
            assert_eq!(flat.sync, [(30.0, 30.0)]);
            assert!(
                pairs(&flat, 4.0)
                    .iter()
                    .all(|(a, b)| (a.dist(*b) - 20.0).abs() < 1e-8)
            );
            assert!(
                column(&flat, &params(0))
                    .windows(2)
                    .all(|w| w[0].dist(w[1]) >= 20.0)
            );
        }
        // The same line inside a larger shape is a join, not a free end.
        let bigger = vec![
            P::new(-10.0, -10.0),
            P::new(30.0, -10.0),
            P::new(30.0, 70.0),
            P::new(-10.0, 70.0),
        ];
        assert!(flat_ends(&r, &[bigger]).is_none());
    }

    #[test]
    fn rectangular_stems_work_in_any_orientation_but_exclude_slanted_ends() {
        let bar = [
            P::new(0.0, 0.0),
            P::new(12.0, 16.0),
            P::new(92.0, -44.0),
            P::new(80.0, -60.0),
        ];
        let mut ring = bar;
        for _ in 0..4 {
            let rails = rectangular_column(&ring).unwrap();
            assert_eq!(rails.a[0].dist(rails.a[1]), 100.0);
            assert_eq!(rails.a[0].dist(rails.b[0]), 20.0);
            ring.rotate_left(1);
        }
        ring[0].x += 1.0;
        assert!(rectangular_column(&ring).is_none());
        ring[3].x += 1.0;
        assert!(rectangular_column(&ring).is_none());
    }

    #[test]
    fn a_square_dot_is_sewn_side_to_side_not_corner_to_corner() {
        // The dot of an i, a little taller than wide: its stitches run
        // straight across it, as the stem's do, not at 45° to its sides.
        let dot = vec![
            P::new(0.0, 0.0),
            P::new(18.0, 0.0),
            P::new(18.0, 21.0),
            P::new(0.0, 21.0),
        ];
        let r = auto_rails(&[dot]).expect("a column");
        // (From the middle of one end to the middle of the other: the
        // ends are squared later, see `flat_ends`.)
        let mut tips = [r.a[0], r.a[r.a.len() - 1]];
        tips.sort_by(|p, q| p.y.total_cmp(&q.y));
        assert!(tips[0].dist(P::new(9.0, 0.0)) < 2.0, "{tips:?}");
        assert!(tips[1].dist(P::new(9.0, 21.0)) < 2.0, "{tips:?}");
        // A piece cut off a letter is left to end at its cuts.
        let ring = [
            P::new(0.0, 0.0),
            P::new(18.0, 0.0),
            P::new(18.0, 21.0),
            P::new(0.0, 21.0),
        ];
        assert!(tips_of(&ring, false).is_some());
    }

    fn circle(r: f64) -> Vec<P> {
        (0..64)
            .map(|k| {
                let t = k as f64 / 64.0 * std::f64::consts::TAU;
                P::new(100.0 + r * t.cos(), 100.0 + r * t.sin())
            })
            .collect()
    }

    /// A flat or an oval brush's angle is its edge's, as a calligraphy
    /// pen's is said: a line along the edge sews thin, one across it wide,
    /// whatever the angle, and the angle and the turn kept say the same.
    #[test]
    fn a_brush_held_at_an_angle_sews_thin_along_its_edge_and_wide_across_it() {
        let width = |r: &Rails| r.a[0].dist(r.b[0]);
        // (As they're held to begin with: an italic pen's 45°, and flat.)
        assert_eq!(SatinBrush::Flat.angle(0.0), Some(45.0));
        assert_eq!(SatinBrush::Oval.angle(0.0), Some(0.0));
        assert_eq!(SatinBrush::Round.angle(0.0), None);
        assert_eq!(SatinBrush::Tapered.turn_for(30.0), None);
        for (brush, thin) in [(SatinBrush::Flat, 10.0), (SatinBrush::Oval, 13.6)] {
            for angle in [0.0, 20.0, 45.0, 60.0, 90.0, 135.0, 179.0] {
                let turn = brush.turn_for(angle).unwrap();
                assert!(turn > -90.0 - 1e-9 && turn <= 90.0, "{turn}");
                assert!((brush.angle(turn).unwrap() - angle).abs() < 1e-9, "{brush:?} {angle}");
                // Up the screen is y down: the edge at `angle`, anticlockwise.
                let (s, c) = angle.to_radians().sin_cos();
                let along = P::new(80.0 * c, -80.0 * s);
                let across = P::new(80.0 * s, 80.0 * c);
                let sewn = |end: P| brush_rails(&[P::new(0., 0.), end], false, 20., 0.5, brush, turn);
                assert!((width(&sewn(along)) - thin).abs() < 1e-6, "{brush:?} {angle}: {}", width(&sewn(along)));
                assert!((width(&sewn(across)) - 20.0).abs() < 1e-6, "{brush:?} {angle}");
            }
        }
        // (A half turn on is the same edge.)
        assert_eq!(SatinBrush::Flat.turn_for(225.0), SatinBrush::Flat.turn_for(45.0));
        assert_eq!(SatinBrush::Flat.angle(-135.0 + 180.0 * 3.0), SatinBrush::Flat.angle(45.0));
    }

    #[test]
    fn brush_width_depends_on_the_direction_or_distance_along_the_line() {
        let width = |r: &Rails, i: usize| r.a[i].dist(r.b[i]);
        let start = P::new(0., 0.);
        let across = [start, P::new(80., 0.)];
        let stroke = |end: P, brush| brush_rails(&[start, end], false, 20., 0.5, brush, 0.);
        let wide = stroke(P::new(60., 60.), SatinBrush::Flat);
        let thin = stroke(P::new(-60., 60.), SatinBrush::Flat);
        assert!((width(&wide, 0) - 20.).abs() < 1e-6);
        assert!((width(&thin, 0) - 10.).abs() < 1e-6);
        let up = stroke(P::new(0., -80.), SatinBrush::Oval);
        let right = stroke(across[1], SatinBrush::Oval);
        assert!(width(&up, 0) > width(&right, 0));
        // Uneven samples still put the widest part at half the length.
        let r = brush_rails(
            &[start, P::new(5., 0.), across[1]],
            false,
            20.,
            1.,
            SatinBrush::Tapered,
            0.,
        );
        assert_eq!(width(&r, 8), 20.);
        assert!((width(&r, 0) - width(&r, 16)).abs() < 1e-6);
        assert!(width(&r, 0) > 0. && width(&r, 0) < 10.);
        assert!(r.a.iter().all(|p| p.y.abs() < 1e-9));
        for brush in SatinBrush::ALL {
            let ring = brush_rails(&[start, across[1], P::new(40., 40.)], true, 20., 0.5, brush, 0.);
            for side in [ring.a, ring.b] {
                assert!(side[0].dist(*side.last().unwrap()) < 1e-6);
            }
        }
    }

    #[test]
    fn centered_position_is_todays_rails() {
        let line = [P::new(0.0, 0.0), P::new(80.0, 30.0), P::new(200.0, 0.0)];
        let a = rails_from_centerline(&line, false, 30.0);
        let b = rails_from_centerline_at(&line, false, 30.0, 0.5);
        assert_eq!((a.a, a.b, a.sync), (b.a, b.b, b.sync));
        let ring = circle(60.0);
        let a = rails_from_centerline(&ring, true, 20.0);
        let b = rails_from_centerline_at(&ring, true, 20.0, 0.5);
        assert_eq!((a.a, a.b, a.sync), (b.a, b.b, b.sync));
    }

    #[test]
    fn satin_underlay_stays_inside_tight_curves_with_long_run_len() {
        // 2 mm radius circle with a 2 mm satin stroke (hole radius 1 mm = 10 units)
        // and a 7 mm underlay stitch length: both Center and Contour must follow
        // the ring instead of cutting across the hole.
        let ring = circle(20.0);
        let r = rails_from_centerline(&ring, true, 20.0);
        for pass in [underlay::CENTER, underlay::CONTOUR] {
            let p = SatinParams { run_len: 70.0, even: true, ..params(pass) };
            let (under, _, _) = underlay_and_top(&r, &p);
            assert!(under.len() > 6, "pass {pass} too coarse: {} pts", under.len());
            for w in under.windows(2) {
                let mid = w[0].lerp(w[1], 0.5);
                let dist = mid.dist(P::new(0.0, 0.0));
                assert!(
                    dist > 10.0,
                    "pass {pass} crossed the hole: {:?} -> {:?} (mid dist {dist:.2})",
                    w[0],
                    w[1]
                );
            }
        }
    }

    /// Whether a polyline crosses itself (segments that aren't neighbours).
    fn crosses_itself(r: &[P]) -> bool {
        let n = r.len();
        (0..n.saturating_sub(1)).any(|i| {
            (i + 2..n - 1).any(|j| {
                r[i].dist(r[i + 1]) > 1e-9
                    && r[j].dist(r[j + 1]) > 1e-9
                    && seg_intersect(r[i], r[i + 1], r[j], r[j + 1])
                        .is_some_and(|t| t > 1e-6 && t < 1.0 - 1e-6)
            })
        })
    }

    #[test]
    fn rails_turn_the_inside_of_a_corner_without_looping_wherever_the_column_sits() {
        // A sharp V (about 110° of turn) and a hairpin-ish one (150°), each
        // way round, a 4 mm column centered, off to one side and the other.
        for tip in [P::new(100.0, 0.0), P::new(100.0, 150.0)] {
            for back in [P::new(40.0, 60.0), P::new(150.0, 40.0)] {
                for flip in [false, true] {
                    let mut line = vec![P::new(0.0, 60.0), tip, back];
                    if flip {
                        line.reverse();
                    }
                    for pos in [0.0, 0.25, 0.5, 0.75, 1.0] {
                        let r = rails_from_centerline_at(&line, false, 40.0, pos);
                        assert!(!crosses_itself(&r.a), "a loops at {pos} {line:?}");
                        assert!(!crosses_itself(&r.b), "b loops at {pos} {line:?}");
                        assert_eq!(r.a.len(), r.b.len());
                    }
                }
            }
        }
        // A closed square, its corners (one where it starts) all turned.
        let square = [
            P::new(0.0, 0.0),
            P::new(200.0, 0.0),
            P::new(200.0, 200.0),
            P::new(0.0, 200.0),
        ];
        for pos in [0.0, 0.5, 1.0] {
            let r = rails_from_centerline_at(&square, true, 40.0, pos);
            assert!(!crosses_itself(&r.a) && !crosses_itself(&r.b), "{pos}");
            assert!(r.a[0].dist(*r.a.last().unwrap()) < 1e-9);
        }
    }

    fn ring_area(r: &[P]) -> f64 {
        signed_area(r).abs()
    }

    #[test]
    fn a_small_square_border_keeps_its_opening() {
        // A 5 mm square with a 3 mm border: centered, its inside rail is a
        // 2 mm square; all on the inside or the outside, none or 8 mm.
        let square = [
            P::new(0.0, 0.0),
            P::new(50.0, 0.0),
            P::new(50.0, 50.0),
            P::new(0.0, 50.0),
        ];
        for (pos, inner) in [(0.5, 20.0), (0.25, 35.0), (0.0, 50.0)] {
            for ring in [square.to_vec(), square.iter().rev().copied().collect()] {
                let r = rails_from_centerline_at(&ring, true, 30.0, pos);
                let (small, _) = if ring_area(&r.a) < ring_area(&r.b) { (&r.a, &r.b) } else { (&r.b, &r.a) };
                let want = inner * inner;
                assert!((ring_area(small) - want).abs() < want * 0.05 + 1.0, "{pos}: {} {small:?}", ring_area(small));
            }
        }
    }

    #[test]
    fn a_border_wider_than_its_shape_meets_in_the_middle() {
        // A 5 mm square with a border too wide for it (more than its 2.5 mm
        // inradius on the inside): the inside rail comes to the middle,
        // whichever way round the square runs, not off to one side.
        let square = [
            P::new(0.0, 0.0),
            P::new(50.0, 0.0),
            P::new(50.0, 50.0),
            P::new(0.0, 50.0),
        ];
        let mid = P::new(25.0, 25.0);
        for (w, pos) in [(50.0, 0.5), (61.0, 0.5), (86.0, 0.5), (100.0, 0.5), (40.0, 1.0), (80.0, 0.75)] {
            for ring in [square.to_vec(), square.iter().rev().copied().collect()] {
                let r = rails_from_centerline_at(&ring, true, w, pos);
                let (inner, outer) = if ring_area(&r.a) < ring_area(&r.b) { (&r.a, &r.b) } else { (&r.b, &r.a) };
                assert!(inner.iter().all(|q| q.dist(mid) < 2.0), "{w} {pos}: {inner:?}");
                // (The outside goes as far out as asked.)
                let out = (w * (1.0 - pos)).max(0.0);
                assert!(outer.iter().any(|q| (q.x + out).abs() < 1e-6), "{w} {pos}");
            }
        }
    }

    #[test]
    fn a_line_that_crosses_itself_keeps_its_loop() {
        // A line with a small curl in it, 4 mm across, that crosses itself;
        // a 3 mm column on it. At 100% one rail is the line itself: it must
        // be the line still, curl and all.
        let mut line = vec![P::new(0.0, 0.0), P::new(100.0, 0.0)];
        for k in 0..=32 {
            let t = k as f64 / 32.0 * std::f64::consts::TAU;
            line.push(P::new(100.0 + 20.0 * t.sin(), -20.0 + 20.0 * t.cos()));
        }
        line.push(P::new(200.0, 0.0));
        line.dedup_by(|a, b| a.dist(*b) < 1e-9);
        for pos in [0.0, 1.0] {
            let r = rails_from_centerline_at(&line, false, 30.0, pos);
            let on = if pos == 1.0 { &r.a } else { &r.b };
            let c = crate::geom::resample_keep_corners(&line, 5.0);
            assert_eq!(on.len(), c.len());
            for (q, p) in on.iter().zip(&c) {
                assert!(q.dist(*p) < 1e-6, "{pos}: {q:?} vs {p:?}");
            }
        }
    }

    #[test]
    fn untangled_inside_of_a_corner_meets_where_its_sides_cross() {
        // An L turned 90° left (y down: from going right to going up), the
        // column centered: the inside rail (a, left of travel) turns at
        // (85, -15), 1.5 mm in from the corner each way.
        let line = [P::new(0.0, 0.0), P::new(100.0, 0.0), P::new(100.0, -100.0)];
        let r = rails_from_centerline_at(&line, false, 30.0, 0.5);
        let inner = P::new(85.0, -15.0);
        let (inside, outside) = if r.a[0].y < 0.0 { (&r.a, &r.b) } else { (&r.b, &r.a) };
        assert!(inside.iter().any(|q| q.dist(inner) < 1e-6), "{inside:?}");
        assert!(inside.iter().all(|q| q.x <= 85.0 + 1e-6), "{inside:?}");
        assert!(!crosses_itself(outside));
    }

    #[test]
    fn corner_styles_turn_an_l_as_pulse_does() {
        // An L, y down: right 100, then down 100 (a right turn), a 3 mm
        // column centered on it, so the inside of the corner is at
        // (85, 15) and its outside point at (115, -15).
        let line = [P::new(0.0, 0.0), P::new(100.0, 0.0), P::new(100.0, 100.0)];
        let at = |corner| {
            cornered_rails(&line, false, 30.0, 0.5, SatinBrush::Round, 0.0, corner)
        };
        assert!(at(SatinCorner::Auto).is_none());
        let ends = |r: &Rails| [r.a[r.a.len() - 1], r.b[r.b.len() - 1]];
        let starts = |r: &Rails| [r.a[0], r.b[0]];
        let near = |ps: [P; 2], want: [P; 2]| {
            want.iter().all(|w| ps.iter().any(|q| q.dist(*w) < 1e-6))
        };
        let (inside, point) = (P::new(85.0, 15.0), P::new(115.0, -15.0));

        // Mitered: two columns, both ending at the point, the inside
        // rail turning at the inside corner and running along the mitre.
        let m = at(SatinCorner::Mitered).unwrap();
        assert_eq!(m.len(), 2);
        assert!(ends(&m[0]).iter().all(|q| q.dist(point) < 1e-6), "{:?}", ends(&m[0]));
        assert!(starts(&m[1]).iter().all(|q| q.dist(point) < 1e-6));
        for r in &m {
            assert!(r.a.iter().chain(&r.b).any(|q| q.dist(inside) < 1e-6));
        }

        // Hand sewn: the first runs on, square, to the far side of the
        // second, which starts square against the first's inside edge.
        let h = at(SatinCorner::HandSewn).unwrap();
        assert_eq!(h.len(), 2);
        assert!(near(ends(&h[0]), [P::new(115.0, -15.0), P::new(115.0, 15.0)]), "{:?}", ends(&h[0]));
        assert!(near(starts(&h[1]), [P::new(85.0, 15.0), P::new(115.0, 15.0)]), "{:?}", starts(&h[1]));

        // Capped: both end square at the inside corner, and a cap
        // between them from it to a cut across the point.
        let c = at(SatinCorner::Capped).unwrap();
        assert_eq!(c.len(), 3);
        assert!(near(ends(&c[0]), [P::new(85.0, -15.0), inside]), "{:?}", ends(&c[0]));
        assert!(near(starts(&c[2]), [inside, P::new(115.0, 15.0)]), "{:?}", starts(&c[2]));
        let cap = &c[1];
        assert!(cap.a[0].dist(inside) < 1e-6 && cap.b[0].dist(inside) < 1e-6);
        // (Its stitches lie across the corner's bisector.)
        let across = (cap.a[1] - cap.b[1]).norm();
        assert!(across.dot((point - inside).norm()).abs() < 1e-6);
        assert!(near(ends(cap), [P::new(100.0, -15.0), P::new(115.0, 0.0)]), "{:?}", ends(cap));
    }

    #[test]
    fn corner_styles_turn_every_corner_of_a_closed_line_and_only_corners() {
        let square = [
            P::new(0.0, 0.0),
            P::new(200.0, 0.0),
            P::new(200.0, 200.0),
            P::new(0.0, 200.0),
        ];
        for (corner, n) in [
            (SatinCorner::HandSewn, 4),
            (SatinCorner::Mitered, 4),
            (SatinCorner::Capped, 8),
        ] {
            for pos in [0.0, 0.5, 1.0] {
                let r = cornered_rails(&square, true, 40.0, pos, SatinBrush::Round, 0.0, corner)
                    .unwrap();
                assert_eq!(r.len(), n, "{corner:?} {pos}");
                assert!(r.iter().all(|c| !c.closed && c.a.len() > 1 && c.b.len() > 1));
            }
        }
        // A gentle bend (30°), a hairpin (170°) and a tapered brush are
        // turned as Auto turns them.
        let bend = [P::new(0.0, 0.0), P::new(100.0, 0.0), P::new(186.6, 50.0)];
        let hairpin = [P::new(0.0, 0.0), P::new(200.0, 0.0), P::new(0.0, 17.6)];
        for line in [&bend[..], &hairpin[..]] {
            assert!(cornered_rails(line, false, 30.0, 0.5, SatinBrush::Round, 0.0, SatinCorner::Mitered).is_none());
        }
        assert!(cornered_rails(&square, true, 40.0, 0.5, SatinBrush::Tapered, 0.0, SatinCorner::Capped).is_none());
    }

    #[test]
    fn satin_corner_names_round_trip() {
        for c in SatinCorner::ALL {
            assert_eq!(SatinCorner::parse(c.name()), Some(c));
        }
        assert_eq!(SatinCorner::parse("miter"), Some(SatinCorner::Mitered));
        assert_eq!(SatinCorner::parse("x"), None);
    }

    #[test]
    fn open_line_position_goes_left_of_travel() {
        // Drawn left to right, y down: left of travel is up (smaller y).
        let line = [P::new(0.0, 50.0), P::new(200.0, 50.0)];
        let ys = |r: &Rails| r.a.iter().chain(&r.b).map(|q| q.y).collect::<Vec<_>>();
        let up = ys(&rails_from_centerline_at(&line, false, 30.0, 1.0));
        assert!(up.iter().all(|&y| (20.0 - 1e-6..=50.0 + 1e-6).contains(&y)), "{up:?}");
        let down = ys(&rails_from_centerline_at(&line, false, 30.0, 0.0));
        assert!(down.iter().all(|&y| (50.0 - 1e-6..=80.0 + 1e-6).contains(&y)), "{down:?}");
        let back: Vec<P> = line.iter().rev().copied().collect();
        let flipped = ys(&rails_from_centerline_at(&back, false, 30.0, 1.0));
        assert!(flipped.iter().all(|&y| y >= 50.0 - 1e-6), "{flipped:?}");
    }

    #[test]
    fn ring_position_is_inside_whichever_way_it_is_drawn() {
        let ring = circle(60.0);
        let back: Vec<P> = ring.iter().rev().copied().collect();
        let c = P::new(100.0, 100.0);
        for r in [&ring, &back] {
            let inside = rails_from_centerline_at(r, true, 20.0, 1.0);
            assert!(inside.a.iter().chain(&inside.b).all(|q| q.dist(c) <= 60.0 + 0.5));
            assert!(inside.a.iter().chain(&inside.b).any(|q| q.dist(c) < 45.0));
            let outside = rails_from_centerline_at(r, true, 20.0, 0.0);
            assert!(outside.a.iter().chain(&outside.b).all(|q| q.dist(c) >= 60.0 - 0.5));
        }
    }

    #[test]
    fn leaning_stitches_slant_across_the_column_and_fan_at_its_ends() {
        // A straight column 3 mm wide, rail a along y = 15, b along y = −15
        // (or the other way round: the lean is measured from a to b).
        let r = rails_from_centerline(&[P::new(0.0, 0.0), P::new(200.0, 0.0)], false, 30.0);
        let square = pairs(&r, 4.0);
        assert!(square.iter().all(|(a, b)| (a.x - b.x).abs() < 1e-6));
        assert_eq!(pairs_leaning(&r, 4.0, 0.0).len(), square.len());
        for deg in [8.0f64, 30.0, -30.0] {
            let lean = deg.to_radians();
            let ps = pairs_leaning(&r, 4.0, lean);
            // In the body of the column every stitch slants by the angle:
            // its b end 30·tan further along than its a end.
            let want = 30.0 * lean.tan();
            let body: Vec<&(P, P)> = ps
                .iter()
                .filter(|(a, b)| a.x.min(b.x) > 1.0 && a.x.max(b.x) < 199.0)
                .collect();
            assert!(body.len() > 30, "{deg}");
            for (a, b) in &body {
                assert!(((b.x - a.x) - want).abs() < 1e-6, "{deg}: {a:?} {b:?}");
                assert!((a.dist(*b) - 30.0 / lean.cos()).abs() < 1e-6);
            }
            // At each end they fan from the corner: both rails are sewn
            // right to their ends, and nothing goes past them.
            let (first, last) = (ps[0], *ps.last().unwrap());
            assert!(
                first.0.x.abs() < 1e-6 && first.1.x.abs() < 1e-6,
                "{deg}: {first:?}"
            );
            assert!((last.0.x - 200.0).abs() < 1e-6 && (last.1.x - 200.0).abs() < 1e-6);
            assert!(ps.iter().all(|(a, b)| a.x >= -1e-6 && b.x <= 200.0 + 1e-6));
            // Needle points no further apart along either rail than asked.
            assert!(ps.windows(2).all(|w| w[0].0.dist(w[1].0) <= 4.0 + 1e-6
                && w[0].1.dist(w[1].1) <= 4.0 + 1e-6));
        }
        // The column sews with it, and a ring's stitches lean all the way
        // round with no ends to fan at.
        let mut p = params(0);
        p.lean = 20f64.to_radians();
        let col = column(&r, &p);
        assert!(col.windows(2).any(|w| (w[0].x - w[1].x).abs() > 8.0));
        let ring = Rails {
            a: (0..=40)
                .map(|k| {
                    let t = k as f64 / 40.0 * std::f64::consts::TAU;
                    P::new(60.0 * t.cos(), 60.0 * t.sin())
                })
                .collect(),
            b: (0..=40)
                .map(|k| {
                    let t = k as f64 / 40.0 * std::f64::consts::TAU;
                    P::new(40.0 * t.cos(), 40.0 * t.sin())
                })
                .collect(),
            closed: true,
            sync: Vec::new(),
        };
        let ps = pairs_leaning(&ring, 4.0, 20f64.to_radians());
        assert!(ps.iter().all(|(a, b)| a.dist(*b) > 20.5), "all lean");
    }

    #[test]
    fn centerline_satin_zigzags_across_width() {
        let r = rails_from_centerline(&[P::new(0.0, 0.0), P::new(100.0, 0.0)], false, 30.0);
        let s = column(&r, &params(0));
        assert!(s.len() > 40);
        for q in &s {
            assert!((q.y.abs() - 15.0).abs() < 1e-6, "{q:?}");
        }
        assert!(s.windows(2).all(|w| (w[0].y > 0.0) != (w[1].y > 0.0)));
    }

    #[test]
    fn underlay_is_sewn_first_and_path_is_continuous() {
        let r = rails_from_centerline(&[P::new(0.0, 0.0), P::new(200.0, 0.0)], false, 40.0);
        let all = underlay::CENTER | underlay::CONTOUR | underlay::ZIGZAG;
        let s = column(&r, &params(all));
        // Center walk first: points on the centerline.
        assert!(s[..5].iter().all(|q| q.y.abs() < 1e-6));
        // No jumps longer than the zigzag underlay diagonal.
        assert!(s.windows(2).all(|w| w[0].dist(w[1]) < 55.0));
        // Underlay stays inside the rails.
        let top_start = s.len() - pairs(&r, 4.0).len() * 2;
        assert!(s[..top_start].iter().all(|q| q.y.abs() <= 16.0 + 1e-6));
    }

    #[test]
    fn two_rails_with_reversed_second_rail() {
        let a = vec![P::new(0.0, 0.0), P::new(100.0, 0.0)];
        let b = vec![P::new(100.0, 20.0), P::new(0.0, 20.0)];
        let rung = vec![P::new(50.0, -5.0), P::new(50.0, 25.0)];
        let r = rails_from_subpaths(&[(a, false), (b, false), (rung, false)], None).unwrap();
        assert_eq!(r.b[0], P::new(0.0, 20.0));
        assert_eq!(r.sync.len(), 1);
        assert!((r.sync[0].0 - 50.0).abs() < 1e-9 && (r.sync[0].1 - 50.0).abs() < 1e-9);
        for (pa, pb) in pairs(&r, 4.0) {
            assert!((pa.x - pb.x).abs() < 1e-6, "stitches stay perpendicular");
        }
    }

    #[test]
    fn a_stroke_cut_at_a_slant_ends_along_the_cut() {
        // A bar whose right end is cut at 45°, found as a column that
        // comes to a point at the sharp corner: the cut is its end, not
        // the last of its top side.
        let p = |x: f64, y: f64| P::new(x, y);
        let shape = vec![vec![
            p(0.0, 0.0),
            p(100.0, 0.0),
            p(120.0, 20.0),
            p(0.0, 20.0),
        ]];
        let pointed = Rails {
            a: vec![p(0.0, 0.0), p(100.0, 0.0), p(120.0, 20.0)],
            b: vec![p(0.0, 20.0), p(120.0, 20.0)],
            closed: false,
            sync: Vec::new(),
        };
        let flat = flat_ends(&pointed, &shape).expect("the cut is its end");
        assert_eq!(flat.a, vec![p(0.0, 0.0), p(100.0, 0.0)]);
        assert_eq!(flat.b, pointed.b);
        // Its last stitch lies along the cut, and the stitches a way back
        // from it are square across as they were.
        let ps = pairs(&flat, 4.0);
        assert_eq!(*ps.last().unwrap(), (p(100.0, 0.0), p(120.0, 20.0)));
        let square = ps.iter().filter(|(a, b)| (a.x - b.x).abs() < 0.5).count();
        assert!(square * 2 > ps.len(), "{square} of {} square", ps.len());
        // The same whichever end it is, and whichever rail the cut was on.
        let turned = Rails {
            a: pointed.b.iter().rev().copied().collect(),
            b: pointed.a.iter().rev().copied().collect(),
            closed: false,
            sync: Vec::new(),
        };
        let flat = flat_ends(&turned, &shape).expect("the cut is its end");
        assert_eq!(flat.b, vec![p(100.0, 0.0), p(0.0, 0.0)]);
        // A column that's flat-ended already is left alone…
        assert!(flat_ends(&flat, &shape).is_none());
        // …and so is one that comes to a point between two sides alike.
        let arrow = vec![vec![
            p(0.0, 0.0),
            p(100.0, 0.0),
            p(110.0, 10.0),
            p(100.0, 20.0),
            p(0.0, 20.0),
        ]];
        let point = Rails {
            a: vec![p(0.0, 0.0), p(100.0, 0.0), p(110.0, 10.0)],
            b: vec![p(0.0, 20.0), p(100.0, 20.0), p(110.0, 10.0)],
            closed: false,
            sync: Vec::new(),
        };
        assert!(flat_ends(&point, &arrow).is_none());
    }

    #[test]
    fn the_top_of_a_serif_is_not_a_cut() {
        // A stroke that runs down to the right from under a serif, the
        // serif's thin end the column's own: the top of the serif and the
        // stroke together is as long as a slanted cut would be, but under
        // most of it there's only the serif, its bracket curving in. The
        // stitches go on from the serif round into the stroke.
        let p = |x: f64, y: f64| P::new(x, y);
        let rails = Rails {
            a: vec![p(0.0, 0.0), p(60.0, 0.0), p(90.0, 60.0)],
            b: vec![
                p(0.0, 4.0),
                p(25.0, 4.0),
                p(32.0, 10.0),
                p(36.0, 20.0),
                p(66.0, 80.0),
            ],
            closed: false,
            sync: Vec::new(),
        };
        let mut ring = rails.a.clone();
        ring.extend(rails.b.iter().rev());
        assert!(flat_ends(&rails, &[ring]).is_none());
    }

    #[test]
    fn an_end_that_butts_into_another_column_stays_where_it_is() {
        // The same rails, their short end a cut across a bigger shape (a
        // stroke butting into another) and not the shape's own outline.
        let p = |x: f64, y: f64| P::new(x, y);
        let rails = Rails {
            a: vec![p(0.0, 0.0), p(100.0, 0.0), p(120.0, 20.0)],
            b: vec![p(0.0, 20.0), p(112.0, 20.0)],
            closed: false,
            sync: Vec::new(),
        };
        let own = vec![vec![
            p(0.0, 0.0),
            p(100.0, 0.0),
            p(120.0, 20.0),
            p(0.0, 20.0),
        ]];
        assert!(flat_ends(&rails, &own).is_some());
        let bigger = vec![vec![
            p(-50.0, -50.0),
            p(300.0, -50.0),
            p(300.0, 100.0),
            p(-50.0, 100.0),
        ]];
        assert!(flat_ends(&rails, &bigger).is_none());
    }

    #[test]
    fn a_column_is_cut_in_two_across_itself() {
        // A column 100 long and 14 wide, with a rung a third of the way.
        let r = Rails {
            a: vec![P::new(0.0, 0.0), P::new(100.0, 0.0)],
            b: vec![P::new(0.0, 14.0), P::new(100.0, 14.0)],
            closed: false,
            sync: vec![(30.0, 30.0)],
        };
        let (head, tail) = split_at(&r, P::new(60.0, 20.0), 12.0).expect("cut");
        // Square across at the stitch nearest the point, both parts
        // running the way the whole did.
        assert_eq!(head.a.first(), r.a.first());
        assert_eq!(tail.b.last(), r.b.last());
        for (end, start) in [
            (head.a.last(), tail.a.first()),
            (head.b.last(), tail.b.first()),
        ] {
            let (end, start) = (*end.unwrap(), *start.unwrap());
            assert!(
                end.dist(start) < 1e-9 && (end.x - 60.0).abs() < 1e-6,
                "{end:?}"
            );
        }
        // The rung stays with the part it's on.
        assert_eq!(head.sync, vec![(30.0, 30.0)]);
        assert!(tail.sync.is_empty());
        // Not where a part would be a stub, and not a ring.
        assert!(split_at(&r, P::new(5.0, 7.0), 12.0).is_none());
        assert!(split_at(&r, P::new(95.0, 7.0), 12.0).is_none());
        let ring = Rails { closed: true, ..r };
        assert!(split_at(&ring, P::new(60.0, 7.0), 12.0).is_none());
    }

    #[test]
    fn an_even_zigzag_shares_the_step_between_both_stitches() {
        // A straight stem 1.2 mm wide, zigzags 0.4 mm apart.
        let r = rails_from_centerline(&[P::new(0.0, 0.0), P::new(100.0, 0.0)], false, 12.0);
        let mut p = params(0);
        let along =
            |s: &Polyline| -> Vec<f64> { s.windows(2).map(|w| (w[1].x - w[0].x).abs()).collect() };
        // Square: one stitch straight across, the next the whole step.
        let square = column(&r, &p);
        let steps = along(&square);
        assert!(steps.iter().step_by(2).all(|d| *d < 1e-6), "{steps:?}");
        assert!(
            steps
                .iter()
                .skip(1)
                .step_by(2)
                .all(|d| (d - 4.0).abs() < 1e-6)
        );
        // Even: every stitch takes half the step, so each slants the same
        // (one each way), between square ends.
        p.even = true;
        let even = column(&r, &p);
        let steps = along(&even);
        let n = steps.len();
        assert!(
            steps[0] < 1e-6 && steps[n - 1] < 1e-6,
            "square ends: {steps:?}"
        );
        assert!(
            steps[1..n - 1].iter().all(|d| (d - 2.0).abs() < 1e-6),
            "{steps:?}"
        );
        // Still needle points on alternate rails, each rail's a step apart,
        // from one end of the column to the other.
        assert!(even.windows(2).all(|w| (w[0].y > 0.0) != (w[1].y > 0.0)));
        assert!(even.iter().all(|q| (q.y.abs() - 6.0).abs() < 1e-6));
        let on_a: Vec<f64> = even.iter().filter(|q| q.y > 0.0).map(|q| q.x).collect();
        assert!(
            on_a.windows(2)
                .all(|w| (w[1] - w[0] - 4.0).abs() < 1e-6 || w[1] - w[0] < 4.0)
        );
        let xs: Vec<f64> = even.iter().map(|q| q.x).collect();
        assert!(xs.iter().cloned().fold(f64::INFINITY, f64::min).abs() < 1e-6);
        assert!((xs.iter().cloned().fold(0.0, f64::max) - 100.0).abs() < 1e-6);
        // As many stitches as before, give or take the ends.
        assert!(even.len().abs_diff(square.len()) <= 2);
        // A ring has no ends to square off, and closes on itself.
        let ring = Rails {
            a: (0..=80)
                .map(|k| {
                    let t = k as f64 / 80.0 * std::f64::consts::TAU;
                    P::new(60.0 * t.cos(), 60.0 * t.sin())
                })
                .collect(),
            b: (0..=80)
                .map(|k| {
                    let t = k as f64 / 80.0 * std::f64::consts::TAU;
                    P::new(40.0 * t.cos(), 40.0 * t.sin())
                })
                .collect(),
            closed: true,
            sync: Vec::new(),
        };
        let round = column(&ring, &p);
        assert!(
            round
                .windows(2)
                .all(|w| (w[0].len() > 50.0) != (w[1].len() > 50.0))
        );
        assert!(round.windows(2).all(|w| w[0].dist(w[1]) < 21.5));
    }

    fn ellipse(rx: f64, ry: f64, from: f64, clockwise: bool) -> Polyline {
        (0..96)
            .map(|k| {
                let t = k as f64 / 96.0 * std::f64::consts::TAU;
                let t = if clockwise { from - t } else { from + t };
                P::new(rx * t.cos(), ry * t.sin())
            })
            .collect()
    }

    #[test]
    fn rungs_longer_than_the_rails_are_still_rungs() {
        // A serif: a column 3 mm wide and 1 mm long, its edges the two
        // short lines, with a rung along its length sticking out both ends.
        let top = vec![P::new(0.0, 0.0), P::new(10.0, 0.0)];
        let bottom = vec![P::new(0.0, 30.0), P::new(10.0, 30.0)];
        let rung = vec![P::new(5.0, -4.0), P::new(5.0, 34.0)];
        let across = |r: &Rails| {
            let ps = pairs(r, 2.0);
            ps.iter().map(|(a, b)| a.dist(*b)).sum::<f64>() / ps.len() as f64
        };
        // One rung: it's the one that crosses both of the others.
        for order in [[0, 1, 2], [2, 0, 1], [1, 2, 0]] {
            let all = [top.clone(), bottom.clone(), rung.clone()];
            let lines: Vec<(Polyline, bool)> =
                order.iter().map(|&k| (all[k].clone(), false)).collect();
            let r = rails_from_subpaths(&lines, None).unwrap();
            assert!(
                (across(&r) - 30.0).abs() < 1e-6,
                "{order:?}: {}",
                across(&r)
            );
            assert_eq!(r.sync.len(), 1);
        }
        // Two rungs make a # that reads either way: the first two subpaths
        // are the rails, as Ink/Stitch has it.
        let rung2 = vec![P::new(8.0, -4.0), P::new(8.0, 34.0)];
        let rung1 = vec![P::new(2.0, -4.0), P::new(2.0, 34.0)];
        let hash = |ls: [&Polyline; 4]| -> Vec<(Polyline, bool)> {
            ls.iter().map(|l| ((*l).clone(), false)).collect()
        };
        let r = rails_from_subpaths(&hash([&top, &bottom, &rung1, &rung2]), None).unwrap();
        assert!((across(&r) - 30.0).abs() < 1e-6);
        // Written rungs first, it's the longest pair (the rungs): unless
        // the path says which its rails are.
        let wrong = rails_from_subpaths(&hash([&rung1, &rung2, &top, &bottom]), None).unwrap();
        assert!((across(&wrong) - 6.0).abs() < 1e-6);
        let r = rails_from_subpaths(&hash([&rung1, &rung2, &top, &bottom]), Some((2, 3))).unwrap();
        assert!((across(&r) - 30.0).abs() < 1e-6);
        assert_eq!(r.sync.len(), 2);
        // Three rungs and more leave no doubt, in any order.
        let rung3 = vec![P::new(5.0, -4.0), P::new(5.0, 34.0)];
        let lines: Vec<(Polyline, bool)> = [&rung1, &rung2, &rung3, &top, &bottom]
            .iter()
            .map(|l| ((*l).clone(), false))
            .collect();
        let r = rails_from_subpaths(&lines, None).unwrap();
        assert!((across(&r) - 30.0).abs() < 1e-6);
        assert_eq!(r.sync.len(), 3);
        // Marked rails that aren't there are worked out instead.
        let r = rails_from_subpaths(&lines, Some((7, 9))).unwrap();
        assert!((across(&r) - 30.0).abs() < 1e-6);
    }

    #[test]
    fn a_rung_that_reaches_the_columns_own_start_marks_the_stitch_its_beside() {
        // A 6: a column 1 mm wide that begins against its own side, goes
        // round and comes down past where it began. The fifth rung crosses
        // the last stretch there and reaches 0.15 mm past it, over the
        // corner the column begins at: nearer to the inner rail than the
        // outer rail across the column is.
        let line = |ps: &[(f64, f64)]| -> (Polyline, bool) {
            (ps.iter().map(|&(x, y)| P::new(x, y)).collect(), false)
        };
        let outer = line(&[(0., -5.), (40., -5.), (40., 40.), (-10., 40.), (-10., -40.)]);
        let inner = line(&[(0., 5.), (30., 5.), (30., 30.), (0., 30.), (0., -40.)]);
        let mut lines = vec![
            outer,
            inner,
            line(&[(20., -6.5), (20., 6.5)]),
            line(&[(28.5, 17.), (41.5, 17.)]),
            line(&[(15., 28.5), (15., 41.5)]),
            line(&[(1.5, 15.), (-11.5, 15.)]),
            line(&[(1.5, -4.9), (-11.5, -6.2)]),
            line(&[(1.5, -30.), (-11.5, -30.)]),
        ];
        for turn in 0..6 {
            lines[2..].rotate_left(1);
            let r = rails_from_subpaths(&lines, Some((0, 1))).unwrap();
            assert_eq!(r.sync.len(), 6, "every rung is a stitch ({turn})");
            // None across the middle: the corners' are the longest.
            for (a, b) in pairs(&r, 2.0) {
                assert!(a.dist(b) < 15.0, "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn rungs_say_which_way_the_second_rail_runs() {
        // An a, its stroke 5 mm wide round a hole of 2 mm: the column goes
        // right round and up past where it began, and its outer rail
        // begins where its inner one ends.
        let line = |ps: &[(f64, f64)]| -> (Polyline, bool) {
            (ps.iter().map(|&(x, y)| P::new(x, y)).collect(), false)
        };
        let mut lines = vec![
            line(&[(10., 60.), (-60., 60.), (-60., -60.), (60., -60.), (60., 60.)]),
            line(&[(10., 10.), (-10., 10.), (-10., -10.), (10., -10.), (10., 60.)]),
            line(&[(0., 5.), (0., 65.)]),
            line(&[(-5., 0.), (-65., 0.)]),
            line(&[(0., -5.), (0., -65.)]),
            line(&[(5., 0.), (65., 0.)]),
            line(&[(5., 30.), (65., 30.)]),
        ];
        for way in ["on", "back"] {
            let r = rails_from_subpaths(&lines, Some((0, 1))).unwrap();
            assert_eq!(r.sync.len(), 5, "{way}");
            // No stitch goes over the hole.
            for (a, b) in pairs(&r, 2.0) {
                let m = a.lerp(b, 0.5);
                assert!(m.x.abs().max(m.y.abs()) > 10.0, "{a:?} {b:?}");
            }
            lines[1].0.reverse();
        }
    }

    #[test]
    fn a_rung_out_of_step_with_the_rest_is_the_one_left_out() {
        let side = |y: f64| vec![P::new(0.0, y), P::new(200.0, y)];
        let rung = |from: f64, to: f64| (vec![P::new(from, 0.0), P::new(to, 20.0)], false);
        let mut lines = vec![(side(0.0), false), (side(20.0), false), rung(5.0, 150.0)];
        lines.extend([20.0, 60.0, 100.0, 140.0].map(|x| rung(x, x)));
        let r = rails_from_subpaths(&lines, None).unwrap();
        assert_eq!(r.sync, [20.0, 60.0, 100.0, 140.0].map(|x| (x, x)));
    }

    #[test]
    fn a_ring_given_as_two_closed_rails_is_sewn_round() {
        // The bowl of an o: an outer and an inner outline, drawn (as a
        // font's are) opposite ways round and from different places, with
        // rungs across the stroke.
        let outer = ellipse(40.0, 50.0, 0.3, false);
        let inner = ellipse(26.0, 38.0, 4.0, true);
        let rung = |t: f64| -> Polyline {
            vec![
                P::new(22.0 * t.cos(), 33.0 * t.sin()),
                P::new(46.0 * t.cos(), 57.0 * t.sin()),
            ]
        };
        let square = |r: &Rails| {
            assert!(r.closed);
            let ps = pairs(r, 4.0);
            assert!(ps.len() > 40);
            // Every stitch crosses the stroke, none the bowl.
            for (a, b) in &ps {
                assert!(a.dist(*b) < 16.5, "{a:?} {b:?} {}", a.dist(*b));
            }
            assert!(
                lean(std::slice::from_ref(r)) < 8.0,
                "{}",
                lean(std::slice::from_ref(r))
            );
        };
        // With no rungs.
        let r = rails_from_subpaths(&[(outer.clone(), true), (inner.clone(), true)], None).unwrap();
        square(&r);
        // With rungs, wherever on the rails they fall: the first is just
        // past the outer rail's start and well before the inner's.
        for count in [1usize, 2, 4, 7] {
            let mut lines = vec![(outer.clone(), true), (inner.clone(), true)];
            for k in 0..count {
                lines.push((
                    rung(0.35 + k as f64 / count as f64 * std::f64::consts::TAU),
                    false,
                ));
            }
            let r = rails_from_subpaths(&lines, None).unwrap();
            square(&r);
            assert_eq!(r.sync.len(), count - 1, "{count} rungs");
            // Each rung is a stitch: the rails' matched points pass
            // through both its crossings.
            let al = Along::new(&r).unwrap();
            for &(sa, sb) in &r.sync {
                let s = al.at[al.syncs.iter().position(|x| *x == (sa, sb)).unwrap()];
                let (pa, pb) = al.pair(s);
                assert!((pa.y.atan2(pa.x * 1.25) - pb.y.atan2(pb.x * 1.25)).abs() < 0.5);
            }
        }
        // Wherever the rails begin and whichever way round they run, with
        // a rung at or beside the outer rail's start (where a digitizer's
        // first stitch is, and where measuring from each rail's own start
        // once paired the whole of one rail with a sliver of the other).
        for from in 0..8 {
            let inner = ellipse(26.0, 38.0, 0.3 + from as f64 * 0.8, from % 2 == 0);
            for off in [-0.2, -0.05, -0.01, 0.0, 0.01, 0.02, 0.05, 0.2] {
                for count in [1usize, 4] {
                    let mut lines = vec![(outer.clone(), true), (inner.clone(), true)];
                    for k in 0..count {
                        let t = 0.3 + off + k as f64 / count as f64 * std::f64::consts::TAU;
                        lines.push((rung(t), false));
                    }
                    let r = rails_from_subpaths(&lines, None).unwrap();
                    square(&r);
                    assert_eq!(r.sync.len(), count - 1, "{from} {off} {count}");
                }
            }
        }
        // A rung right across the bowl marks a stitch each side of it.
        let across = vec![P::new(-50.0, 2.0), P::new(50.0, 2.0)];
        let r = rails_from_subpaths(
            &[
                (outer.clone(), true),
                (inner.clone(), true),
                (across, false),
            ],
            None,
        )
        .unwrap();
        square(&r);
        assert_eq!(r.sync.len(), 1);
        // Among other rungs too, though it could be read as either side.
        let mut lines = vec![(outer.clone(), true), (inner.clone(), true)];
        lines.push((vec![P::new(-50.0, 2.0), P::new(50.0, 2.0)], false));
        lines.extend([0.8, 2.0, 4.0, 5.0].map(|t| (rung(t), false)));
        let r = rails_from_subpaths(&lines, None).unwrap();
        square(&r);
        assert_eq!(r.sync.len(), 5);
        // Loops that end where they began without being closed are loops.
        let shut = |l: &Polyline| {
            let mut l = l.clone();
            l.push(l[0]);
            l
        };
        let r = rails_from_subpaths(
            &[
                (shut(&outer), false),
                (shut(&inner), false),
                (rung(1.0), false),
            ],
            None,
        )
        .unwrap();
        square(&r);
        // And it sews: a zigzag round the stroke, no stitch across the bowl.
        let mut p = params(underlay::CENTER);
        p.even = true;
        let s = column(&r, &p);
        assert!(s.len() > 100);
        assert!(s.windows(2).all(|w| w[0].dist(w[1]) < 30.0));
    }

    #[test]
    fn textured_edges_are_repeatable_independent_and_bounded() {
        let rails = rails_from_centerline(&[P::new(0., 0.), P::new(200., 0.)], false, 100.);
        let mut p = params(0);
        let clean = top_even(&rails, 4., &p, None);
        p.edges = [0.4, 0.];
        let varied = top_even(&rails, 4., &p, None);
        assert_eq!(varied, top_even(&rails, 4., &p, None));
        assert_ne!(clean, varied);
        assert_eq!(clean.len(), varied.len());
        let mut sides = [false; 2];
        for (&a, &b) in clean.iter().zip(&varied) {
            assert!(a.dist(b) <= 20.0001);
            if a != b { sides[(a.y > 0.) as usize] = true; }
        }
        assert_ne!(sides[0], sides[1]);
        p.edges = [0., 0.4];
        let other = top_even(&rails, 4., &p, None);
        assert_ne!(other, clean);
        for ((a, b), c) in clean.iter().zip(&varied).zip(&other) {
            assert!(a == b || a == c);
        }
    }

    #[test]
    fn a_narrow_columns_stitches_are_pulled_out_less() {
        // 3 units of pull a side: all of it on a stitch 4 mm long, but only
        // a tenth of a hairline's 0.5 mm, which would otherwise sew nearly
        // twice as wide.
        let (a, b) = pulled_out(P::new(0.0, 40.0), P::new(0.0, 0.0), 3.0);
        assert!((a.dist(b) - 46.0).abs() < 1e-9);
        let (a, b) = pulled_out(P::new(0.0, 5.0), P::new(0.0, 0.0), 3.0);
        assert!((a.dist(b) - 6.0).abs() < 1e-9);
    }

    #[test]
    fn short_stitches_pull_in_on_tight_inner_curve() {
        // Tight arc: inner rail radius 15, outer 45.
        let line: Polyline = (0..=40)
            .map(|i| {
                let t = i as f64 / 40.0 * std::f64::consts::PI;
                P::new(30.0 * t.cos(), 30.0 * t.sin())
            })
            .collect();
        let r = rails_from_centerline(&line, false, 30.0);
        let mut p = params(0);
        let with = column(&r, &p);
        p.short_stitches = false;
        let without = column(&r, &p);
        let inner_mean = |s: &Polyline| {
            let v: Vec<f64> = s.iter().map(|q| q.len()).filter(|&l| l < 30.0).collect();
            v.iter().sum::<f64>() / v.len() as f64
        };
        assert!(
            inner_mean(&with) > inner_mean(&without) + 1.5,
            "alternate inner stitches inset"
        );
        // The outer rail has room, so it's untouched.
        let outer_max = |s: &Polyline| s.iter().map(|q| q.len()).fold(0.0, f64::max);
        assert!((outer_max(&with) - outer_max(&without)).abs() < 1e-6);
    }

    #[test]
    fn a_column_with_no_rungs_is_sewn_square_across() {
        // A bar 3 mm wide with one end cut on a steep slant, and nothing
        // to say how its stitches cross it: the rails followed in
        // proportion, every stitch leans, the whole way along.
        let bar = Rails {
            a: vec![P::new(0.0, 0.0), P::new(200.0, 0.0)],
            b: vec![P::new(60.0, 30.0), P::new(200.0, 30.0)],
            closed: false,
            sync: Vec::new(),
        };
        let slant = |r: &Rails| {
            pairs(r, 4.0)
                .iter()
                .filter(|(a, _)| a.x > 130.0 && a.x < 195.0)
                .map(|(a, b)| (a.x - b.x).abs())
                .fold(0.0, f64::max)
        };
        assert!(slant(&bar) > 10.0, "{}", slant(&bar));
        // With square rungs they're straight across, from clear of the
        // slanted end right up to the square one; and its ends are where
        // they were.
        let square = squared(&bar);
        assert!(slant(&square) < 0.5, "{}", slant(&square));
        assert!(square.sync.len() > 10);
        let (was, now) = (pairs(&bar, 4.0), pairs(&square, 4.0));
        assert_eq!(was[0], now[0]);
        assert_eq!(was.last(), now.last());
        // None within the bar's width of the slanted end (which sets rail
        // a further ahead of rail b than that: 6 mm): the stitches come
        // round to it over that far. And up to within a stitch or two of
        // the square end.
        assert!(square.sync.iter().all(|&(_, sb)| sb >= 30.0));
        assert!(square.sync.iter().any(|&(_, sb)| sb < 40.0));
        assert!(square.sync.iter().any(|&(sa, _)| sa > 190.0));

        // A column's own rungs are kept, however they lie, and where it
        // has them it gets no others.
        let own = Rails {
            a: vec![P::new(0.0, 0.0), P::new(200.0, 0.0)],
            b: vec![P::new(0.0, 30.0), P::new(200.0, 30.0)],
            closed: false,
            sync: (1..24)
                .map(|k| (k as f64 * 8.0, k as f64 * 8.0 + 3.0))
                .collect(),
        };
        assert_eq!(squared(&own).sync, own.sync);
        // And in a stretch it has none, square ones in step with its own.
        let some = Rails {
            sync: vec![(40.0, 43.0), (160.0, 163.0)],
            ..own.clone()
        };
        let filled = squared(&some).sync;
        assert!(filled.contains(&(40.0, 43.0)) && filled.contains(&(160.0, 163.0)));
        assert!(filled.len() > 15);
        assert!(
            filled
                .windows(2)
                .all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1)
        );
    }

    #[test]
    fn a_ring_closed_up_on_its_own_first_stitch_ends_flat_across_its_seam() {
        // A square ring 3 mm deep, opened at a seam across its bottom
        // side: each rail runs round to where it began and on along the
        // seam to the middle of it, where they meet in a point.
        let round = |r: f64, seam: f64| -> Polyline {
            vec![
                P::new(0.0, seam),
                P::new(-r, r),
                P::new(-r, -r),
                P::new(r, -r),
                P::new(r, r),
                P::new(0.0, seam),
                P::new(0.0, 85.0),
            ]
        };
        let (mut a, mut b) = (round(70.0, 70.0), round(100.0, 100.0));
        // (The seam in a few steps, as rails come.)
        a.insert(6, P::new(0.0, 78.0));
        b.insert(6, P::new(0.0, 92.0));
        let ring = Rails {
            a,
            b,
            closed: false,
            sync: vec![(100.0, 140.0), (580.0, 830.0)],
        };
        // Sewn as it comes, the last stitches lie along the seam, one on
        // another: every one of them up and down the line x = 0.
        let stacked = |r: &Rails| {
            pairs(r, 4.0)
                .iter()
                .filter(|(p, q)| p.x.abs() < 0.5 && q.x.abs() < 0.5 && p.dist(*q) > 1.0)
                .count()
        };
        assert!(stacked(&ring) > 3, "{}", stacked(&ring));
        // Unfolded, each rail ends where it began: one stitch along the
        // seam at the start and one at the end, and none between.
        let flat = unfolded(&ring);
        assert_eq!(flat.a.last(), Some(&P::new(0.0, 70.0)));
        assert_eq!(flat.b.last(), Some(&P::new(0.0, 100.0)));
        assert_eq!((flat.a.len(), flat.b.len()), (6, 6));
        assert_eq!(stacked(&flat), 2);
        // (And its rungs are where they were: the one past its new end is
        // gone.)
        assert_eq!(flat.sync, [(100.0, 140.0)]);
        // A column that comes to a point any other way is left alone: a
        // wedge, and a stem whose side runs straight on into its point.
        let wedge = Rails {
            a: vec![P::new(0.0, 0.0), P::new(100.0, 0.0), P::new(200.0, 0.0)],
            b: vec![P::new(0.0, 30.0), P::new(100.0, 30.0), P::new(200.0, 0.0)],
            closed: false,
            sync: Vec::new(),
        };
        assert_eq!(unfolded(&wedge).b, wedge.b);
        let stem = Rails {
            a: vec![P::new(30.0, 0.0), P::new(30.0, 50.0), P::new(30.0, 98.0)],
            b: vec![
                P::new(0.0, 0.0),
                P::new(0.0, 100.0),
                P::new(30.0, 100.0),
                P::new(30.0, 98.0),
            ],
            closed: false,
            sync: Vec::new(),
        };
        assert_eq!(unfolded(&stem).a, stem.a);
        assert_eq!(unfolded(&stem).b, stem.b);
    }

    #[test]
    fn rungs_run_right_into_an_end_thats_a_point() {
        // A bar 3 mm wide cut off steeply (72° from square), its far rail
        // run on along the cut to a point: 1 mm of rail a faces 3.2 mm of
        // cut.
        let point = Rails {
            a: vec![P::new(0.0, 0.0), P::new(200.0, 0.0)],
            b: vec![P::new(0.0, 30.0), P::new(190.0, 30.0), P::new(200.0, 0.0)],
            closed: false,
            sync: Vec::new(),
        };
        // It has rungs right into the point. Its stitches are square to
        // it up to the cut; and into the point they cross from rail a to
        // the cut at the same angle to both, half as far from square as
        // the cut is: none lies along the cut.
        let rungs = square_rungs(&point);
        assert!(rungs.iter().any(|&(sa, _)| sa > 190.0), "{rungs:?}");
        let sq = squared(&point);
        let stitches = pairs(&sq, 2.0);
        for (a, b) in stitches.iter().filter(|(a, _)| a.x > 150.0 && a.x < 180.0) {
            assert!((a.x - b.x).abs() < 1.0, "{a:?} {b:?}");
        }
        let into: Vec<&(P, P)> = stitches
            .iter()
            .filter(|(a, b)| a.x > 191.0 && a.dist(*b) > 3.0)
            .collect();
        assert!(into.len() >= 2, "{}", into.len());
        for (a, b) in into {
            assert!((a.x - b.x).abs() <= 0.8 * (a.y - b.y).abs(), "{a:?} {b:?}");
        }
        // The same bar ending in a stitch from one rail's end to the
        // other's (rail b 1 mm short) has none within that millimetre of
        // rail b's end: its stitches come round to the end over it.
        let flat = Rails {
            b: vec![P::new(0.0, 30.0), P::new(190.0, 30.0)],
            ..point.clone()
        };
        let rungs = square_rungs(&flat);
        assert!(rungs.iter().all(|&(_, sb)| sb <= 180.5), "{rungs:?}");
        assert!(rungs.iter().any(|&(_, sb)| sb > 170.0), "{rungs:?}");
    }

    #[test]
    fn stitches_cross_square_to_the_side_that_runs_straight() {
        // A stem 3 mm wide whose right side curves 0.6 mm into it and back
        // over 4 mm (a bowl's counter running into it), the left side
        // straight.
        let stem = Rails {
            a: vec![P::new(0.0, 0.0), P::new(0.0, 200.0)],
            b: std::iter::once(P::new(30.0, 0.0))
                .chain((0..=20).map(|k| {
                    let y = 80.0 + k as f64 * 2.0;
                    let u = (y - 100.0) / 20.0;
                    P::new(30.0 - 6.0 * (1.0 - u * u), y)
                }))
                .chain(std::iter::once(P::new(30.0, 200.0)))
                .collect(),
            closed: false,
            sync: Vec::new(),
        };
        // Its stitches beside the bulge cross it squarer to the straight
        // side than at the same angle to both sides: tilted no more than
        // three quarters as far.
        let tilt = |sync: Vec<(f64, f64)>| {
            let r = Rails {
                sync,
                ..stem.clone()
            };
            pairs(&r, 2.0)
                .into_iter()
                .filter(|(a, _)| a.y > 88.0 && a.y < 112.0)
                .map(|(a, b)| (a.y - b.y).abs())
                .fold(0.0, f64::max)
        };
        let (even, weighted) = (
            tilt(square_rungs_bent(&stem, 0.0)),
            tilt(square_rungs(&stem)),
        );
        assert!(even > 2.5, "{even}");
        assert!(weighted < even * 0.75, "{weighted} against {even}");
    }

    #[test]
    fn a_column_cut_off_on_a_steep_slant_comes_to_a_point() {
        let always = |_: P, _: P| true;
        // A bar 3 mm wide cut off at 45°: rail b stops 3 mm short of
        // rail a.
        let bar = Rails {
            a: vec![P::new(0.0, 0.0), P::new(200.0, 0.0)],
            b: vec![P::new(0.0, 30.0), P::new(170.0, 30.0)],
            closed: false,
            sync: vec![(50.0, 50.0)],
        };
        // The cut is its side: rail b runs on along it to rail a's end,
        // and nothing else moves.
        let point = pointed(&bar, POINT_SHEAR, always);
        assert_eq!(point.a, bar.a);
        assert_eq!(point.b, [bar.b[0], bar.b[1], P::new(200.0, 0.0)]);
        assert_eq!(point.sync, bar.sync);
        // Its stitches are square to it up to the cut, and into the point
        // lean less than half as far as the cut does: none lies along it,
        // as its last would have, with the ones before fanned round.
        let stitches = pairs(&squared(&point), 4.0);
        assert!(
            stitches
                .iter()
                .filter(|(a, _)| a.x > 5.0 && a.x < 165.0)
                .all(|(a, b)| (a.x - b.x).abs() < 0.5)
        );
        let into: Vec<&(P, P)> = stitches
            .iter()
            .filter(|(a, b)| a.x > 172.0 && a.dist(*b) > 3.0)
            .collect();
        assert!(into.len() >= 4, "{}", into.len());
        for (a, b) in into {
            assert!((b.x + b.y - 200.0).abs() < 0.5, "on the cut: {b:?}");
            assert!((a.x - b.x).abs() <= (a.y - b.y).abs() * 0.47, "{a:?} {b:?}");
        }
        // The same at its start, with its rungs where they were: here
        // rail b starts 3 mm on from rail a, and a rung square across at
        // x = 100.
        let bar = Rails {
            a: vec![P::new(0.0, 0.0), P::new(200.0, 0.0)],
            b: vec![P::new(30.0, 30.0), P::new(200.0, 30.0)],
            closed: false,
            sync: vec![(100.0, 70.0)],
        };
        let point = pointed(&bar, POINT_SHEAR, always);
        assert_eq!(point.b, [bar.a[0], bar.b[0], bar.b[1]]);
        let (sa, sb) = point.sync[0];
        let (a, b) = (Arc::new(&point.a), Arc::new(&point.b));
        assert!(a.at(sa).dist(P::new(100.0, 0.0)) < 1e-6);
        assert!(b.at(sb).dist(P::new(100.0, 30.0)) < 1e-6);
        // An end cut square, or 20° off it, is an end still; so is one
        // that isn't a cut at all, but the shape's own outline, however
        // it slants.
        for stop in [200.0, 189.0] {
            let bar = Rails {
                a: vec![P::new(0.0, 0.0), P::new(200.0, 0.0)],
                b: vec![P::new(0.0, 30.0), P::new(stop, 30.0)],
                closed: false,
                sync: Vec::new(),
            };
            assert_eq!(pointed(&bar, POINT_SHEAR, always).b, bar.b);
        }
        let never = |_: P, _: P| false;
        assert_eq!(pointed(&bar, POINT_SHEAR, never).b, bar.b);
    }

    #[test]
    fn the_outside_of_a_bend_is_sewn_as_closely_as_a_straight_run() {
        // The same tight arc (inner radius 15, outer 45), sewn both ways
        // of stepping along it, and a straight column as wide.
        let arc: Polyline = (0..=40)
            .map(|i| {
                let t = i as f64 / 40.0 * std::f64::consts::PI;
                P::new(30.0 * t.cos(), 30.0 * t.sin())
            })
            .collect();
        let bend = rails_from_centerline(&arc, false, 30.0);
        let straight = rails_from_centerline(&[P::new(0.0, 0.0), P::new(200.0, 0.0)], false, 30.0);
        for even in [false, true] {
            let mut p = params(0);
            p.even = even;
            // The needle points on the outer rail, in the order sewn: no
            // two further apart than the spacing. (Spaced along the
            // column's middle they'd be half as far apart again.)
            let outer: Polyline = column(&bend, &p)
                .into_iter()
                .filter(|q| q.len() > 44.0)
                .collect();
            let widest = outer
                .windows(2)
                .map(|w| w[0].dist(w[1]))
                .fold(0.0, f64::max);
            assert!(
                outer.len() > 30 && widest <= p.spacing + 1e-6,
                "{even}: {widest}"
            );
            // A straight column is sewn as it always was: its length over
            // the spacing, there and back.
            let n = column(&straight, &p).len();
            assert!((100..=103).contains(&n), "{even}: {n}");
        }
        // Where a rail's needle points crowd, every other stitch stops
        // short of it: nowhere until they're under half as far apart as
        // the other rail's, and never by more than half the width.
        assert_eq!(short(2.0, 4.0, 2.0), 0.0);
        assert_eq!(short(3.0, 4.0, 2.0), 0.0);
        assert!((short(1.0, 4.0, 2.0) - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(short(0.0, 4.0, 2.0), 0.5);
        assert_eq!(short(0.0, 0.0, 2.0), 0.0);
        // Every other of the rest stops a quarter of the way across at
        // most, and only where the points are four times closer; one in
        // eight runs the whole way.
        assert_eq!(short(1.0, 4.0, 4.0), 0.0);
        assert_eq!(short(0.0, 4.0, 4.0), 0.25);
        assert_eq!(short(0.0, 4.0, 8.0), 0.125);
        assert_eq!(
            (0..9).map(short_every).collect::<Vec<_>>(),
            [
                None,
                Some(2.0),
                Some(4.0),
                Some(2.0),
                Some(8.0),
                Some(2.0),
                Some(4.0),
                Some(2.0),
                None
            ]
        );
        // Stitches fanned from one point (the inside of a sharp corner):
        // an eighth of them reach it.
        let fan = Rails {
            a: vec![P::new(0.0, 0.0), P::new(0.1, 0.0)],
            b: (0..=40)
                .map(|i| {
                    let t = i as f64 / 40.0 * std::f64::consts::FRAC_PI_2;
                    P::new(60.0 * t.cos(), 60.0 * t.sin())
                })
                .collect(),
            closed: false,
            sync: Vec::new(),
        };
        let sewn = column(&fan, &params(0));
        let at_corner = sewn.iter().filter(|q| q.len() < 1.0).count();
        let outside = sewn.iter().filter(|q| q.len() > 59.0).count();
        assert!(
            outside >= 24 && at_corner * 6 <= outside,
            "{at_corner} of {outside}"
        );
    }

    #[test]
    fn auto_satin_splits_a_bar_at_its_short_ends() {
        let bar = vec![
            P::new(0.0, 0.0),
            P::new(200.0, 0.0),
            P::new(200.0, 30.0),
            P::new(0.0, 30.0),
        ];
        let r = auto_rails(&[bar]).unwrap();
        let ps = pairs(&r, 10.0);
        let mid = &ps[ps.len() / 2];
        assert!(
            (mid.0.dist(mid.1) - 30.0).abs() < 3.0,
            "stitches cross the bar's width: {mid:?}"
        );
    }

    #[test]
    fn auto_satin_ring_uses_inner_and_outer_outline() {
        let circle = |r: f64| -> Polyline {
            (0..64)
                .map(|i| {
                    let t = i as f64 / 64.0 * std::f64::consts::TAU;
                    P::new(r * t.cos(), r * t.sin())
                })
                .collect()
        };
        let comps = components(&[circle(60.0), circle(40.0)], FillRule::EvenOdd);
        assert_eq!(comps.len(), 1);
        let r = auto_rails(&comps[0]).unwrap();
        assert!(r.closed);
        for (a, b) in pairs(&r, 10.0) {
            assert!((a.dist(b) - 20.0).abs() < 2.0);
        }
    }

    #[test]
    fn auto_satin_refuses_wide_and_branched_shapes() {
        let square = vec![
            P::new(0.0, 0.0),
            P::new(300.0, 0.0),
            P::new(300.0, 300.0),
            P::new(0.0, 300.0),
        ];
        assert!(auto_rails(&[square]).is_err());
        // A plus sign: four arms can't be one column.
        let plus = vec![
            P::new(40.0, 0.0),
            P::new(60.0, 0.0),
            P::new(60.0, 40.0),
            P::new(100.0, 40.0),
            P::new(100.0, 60.0),
            P::new(60.0, 60.0),
            P::new(60.0, 100.0),
            P::new(40.0, 100.0),
            P::new(40.0, 60.0),
            P::new(0.0, 60.0),
            P::new(0.0, 40.0),
            P::new(40.0, 40.0),
        ];
        assert!(
            auto_rails(&[plus]).is_err(),
            "a 10 mm wide cross can't be one satin"
        );
    }

    #[test]
    fn rails_that_meet_at_a_tip_are_still_the_rails() {
        // A leaf: two rails from one point, bowing apart and meeting again,
        // and two rungs. The rails touch (they don't cross), and are the
        // rails, unless the path lists the rungs first (when four lines
        // that make a # are read as Ink/Stitch reads them).
        let bow = |up: f64| -> Polyline {
            (0..=20)
                .map(|k| {
                    let t = k as f64 / 20.0;
                    P::new(t * 200.0, up * 30.0 * (std::f64::consts::PI * t).sin())
                })
                .collect()
        };
        let (top, bottom) = (bow(-1.0), bow(1.0));
        let rung = |x: f64| -> Polyline { vec![P::new(x, -40.0), P::new(x, 40.0)] };
        for order in [[0usize, 1, 2, 3], [1, 0, 3, 2], [2, 0, 3, 1]] {
            let all = [top.clone(), bottom.clone(), rung(70.0), rung(130.0)];
            let lines: Vec<(Polyline, bool)> =
                order.iter().map(|&k| (all[k].clone(), false)).collect();
            let r = rails_from_subpaths(&lines, None).expect("a column");
            assert!(
                polyline_length(&r.a) > 190.0 && polyline_length(&r.b) > 190.0,
                "{order:?}: the rungs taken for rails"
            );
            assert_eq!(r.sync.len(), 2, "{order:?}");
        }
    }

    #[test]
    fn components_skips_empty_and_degenerate_rings_without_panicking() {
        let sq = vec![
            P::new(0.0, 0.0),
            P::new(100.0, 0.0),
            P::new(100.0, 100.0),
            P::new(0.0, 100.0),
        ];
        let hole = vec![
            P::new(25.0, 25.0),
            P::new(75.0, 25.0),
            P::new(75.0, 75.0),
            P::new(25.0, 75.0),
        ];
        let comps = components(
            &[vec![], vec![P::new(10.0, 10.0)], sq.clone(), hole.clone()],
            FillRule::EvenOdd,
        );
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0], vec![sq, hole]);
    }

    #[test]
    fn column_with_laps_is_bit_identical_to_column_and_column_lapped() {
        let r = rails_from_centerline(
            &[P::new(0.0, 0.0), P::new(60.0, 10.0), P::new(120.0, 0.0)],
            false,
            40.0,
        );
        let lap0 = Some((P::new(-4.0, 20.0), P::new(-4.0, -20.0)));
        let lap1 = Some((P::new(124.0, 20.0), P::new(124.0, -20.0)));
        let assert_bits_eq = |a: &[P], b: &[P]| {
            assert_eq!(a.len(), b.len());
            for (pa, pb) in a.iter().zip(b) {
                assert_eq!(pa.x.to_bits(), pb.x.to_bits());
                assert_eq!(pa.y.to_bits(), pb.y.to_bits());
            }
        };
        for style in [SatinStyle::Plain, SatinStyle::SStitch, SatinStyle::Zigzag] {
            for even in [false, true] {
                for ul in [
                    0,
                    underlay::CENTER,
                    underlay::CENTER | underlay::CONTOUR,
                    underlay::CENTER | underlay::ZIGZAG,
                ] {
                    for split in [None, Some(25.0)] {
                        let p = SatinParams {
                            spacing: 4.0,
                            pull: 1.5,
                            underlay: ul,
                            underlay_inset: UNDERLAY_INSET,
                            underlay_spacing: ZIGZAG_UNDERLAY_SPACING,
                            run_len: 20.0,
                            short_stitches: true,
                            split,
                            split_random: 0.4,
                            edges: [0.; 2],
                            style,
                            lean: 0.1,
                            even,
                            rows: None,
                        };
                        for laps in [NO_LAPS, [lap0, None], [None, lap1], [lap0, lap1]] {
                            let (plain, lapped) = column_with_laps(&r, &p, &laps);
                            assert_bits_eq(&plain, &column(&r, &p));
                            if laps == NO_LAPS {
                                assert!(lapped.is_none());
                            } else {
                                assert_bits_eq(
                                    lapped.as_ref().unwrap(),
                                    &column_lapped(&r, &p, &laps),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// A column `len` wide, sewn back and forth over `rows` stitches.
    fn back_and_forth(len: f64, rows: usize) -> Vec<P> {
        (0..=rows).map(|k| P::new(if k % 2 == 0 { 0.0 } else { len }, k as f64 * 4.0)).collect()
    }

    /// The needle points between the sides of a column `len` wide.
    fn inside(pts: &[P], len: f64) -> Vec<f64> {
        pts.iter().map(|p| p.x).filter(|x| *x > 1e-6 && *x < len - 1e-6).collect()
    }

    /// Auto-split never leaves a stitch longer than it was asked to, however
    /// its splits are staggered or varied (2.9 pieces came out with one of
    /// 1.3), and leaves the column's own needle points where they were.
    #[test]
    fn split_stitches_are_never_longer_than_asked() {
        for max in [30.0, 40.0, 70.0, 120.0] {
            for random in [0.0, 0.01, 0.1, 0.25, 0.6, 1.0] {
                for len in (1..140).map(|k| k as f64 * 5.1) {
                    let pts = back_and_forth(len, 60);
                    let split = split_top(&pts, max, random);
                    let whole = pts.windows(2).all(|w| w[0].dist(w[1]) <= max);
                    assert_eq!(split.len() == pts.len(), whole, "{len} at {max}: split only where it's too long");
                    let mut left = pts.iter().peekable();
                    for p in &split {
                        left.next_if(|q| **q == *p);
                    }
                    assert!(left.next().is_none(), "{len} at {max}, {random}: a needle point was lost");
                    for w in split.windows(2) {
                        let d = w[0].dist(w[1]);
                        assert!(d <= max + 1e-6, "{len} at {max}, {random}: a stitch of {d:.2}");
                        // (And none back on itself, or too short to sew.)
                        assert!(d >= SHORTEST_PIECE - 1e-6 || whole, "{len} at {max}, {random}: one of {d:.2}");
                    }
                }
            }
        }
    }

    /// A column just under a whole number of split lengths wide had no room
    /// to stagger: a 7.9 mm one split at 4 mm had every split in its middle.
    #[test]
    fn splits_never_line_up_down_the_column() {
        for max in [30.0, 40.0, 70.0] {
            for len in (1..60).map(|k| max + k as f64 * 2.5) {
                for random in [0.0, 0.25] {
                    // (Straight across, for the widths to be exact.)
                    let pts: Vec<P> =
                        (0..=120).map(|k| P::new(if k % 2 == 0 { 0.0 } else { len }, 0.0)).collect();
                    let xs = inside(&split_top(&pts, max, random), len);
                    // How many of the rows' needles fall in any 0.4 mm
                    // (a thread's width) down the column.
                    let busiest = xs
                        .iter()
                        .map(|x| xs.iter().filter(|y| (*y - x).abs() <= 2.0).count())
                        .max()
                        .unwrap();
                    assert!(busiest as f64 <= 0.65 * 120.0, "{len} at {max}, {random}: {busiest} of 120 in a line");
                }
            }
        }
    }

    /// Varied, the splits have no repeat left to make a moiré; the same ones
    /// come out every time.
    #[test]
    fn random_splits_do_not_repeat() {
        let pts: Vec<P> = (0..=600).map(|k| P::new(if k % 2 == 0 { 0.0 } else { 100.0 }, 0.0)).collect();
        // How alike the rows are to the rows `lag` on, 1 for the same.
        let alike = |random: f64, lag: usize| {
            let split = split_top(&pts, 70.0, random);
            let all = inside(&split, 100.0);
            assert_eq!(all.len() % 600, 0, "as many in every row");
            // (Each row's split nearest the one side.)
            let xs: Vec<f64> = all
                .chunks(all.len() / 600)
                .map(|row| row.iter().copied().fold(f64::INFINITY, f64::min))
                .collect();
            let mean = xs.iter().sum::<f64>() / xs.len() as f64;
            let var: f64 = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / xs.len() as f64;
            let n = xs.len() - lag;
            (0..n).map(|k| (xs[k] - mean) * (xs[k + lag] - mean)).sum::<f64>() / n as f64 / var
        };
        assert!(alike(0.0, 6) > 0.99, "staggered: every six rows");
        for random in [0.25, 0.5, 1.0] {
            for lag in 1..40 {
                let a = alike(random, lag);
                assert!(a.abs() < 0.2, "{random}: {a:.2} alike, {lag} rows on");
            }
        }
        assert_eq!(split_top(&pts, 70.0, 0.25), split_top(&pts, 70.0, 0.25));
    }

    /// A column too wide for a stitch across it, sewn in rows, has its
    /// needle points varied as a fill's are; unvaried, they're as they were.
    #[test]
    fn rows_vary_too() {
        let pts = back_and_forth(200.0, 80);
        let plain = rows_split(&pts, &pts, 35.0, 0.0);
        let varied = rows_split(&pts, &pts, 35.0, 0.5);
        let places = |pts: &[P]| {
            let mut xs: Vec<i64> = inside(pts, 200.0).iter().map(|x| (x * 10.0).round() as i64).collect();
            xs.sort();
            xs.dedup();
            xs.len()
        };
        assert!(places(&plain) < 30, "{}", places(&plain));
        assert!(places(&varied) > 200, "{}", places(&varied));
        for w in varied.windows(2) {
            // (An end's a little longer than the rest at most, as a fill's.)
            assert!(w[0].dist(w[1]) <= 35.0 * 1.25 + 1e-6);
        }
    }
}
