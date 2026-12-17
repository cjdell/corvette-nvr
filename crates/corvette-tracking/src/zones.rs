use super::polygon::{Point, Polygon, valid_label};
use corvette_domain::CameraId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, num::NonZeroU16};

const LIMIT: usize = 32;
type Definitions = BTreeMap<CameraId, Zone>;
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Definitions")]
pub struct Zones(Definitions);
// Coordinates and distances are finite by construction.
impl Eq for Zones {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Zone {
    points: Polygon,
    #[serde(default)]
    objects: Vec<String>,
    inertia: Option<NonZeroU16>,
    metres: Option<Point>,
}

impl TryFrom<Definitions> for Zones {
    type Error = &'static str;
    fn try_from(defs: Definitions) -> Result<Self, Self::Error> {
        if defs.len() > LIMIT {
            return Err("at most 32 zones per camera");
        }
        for zone in defs.values() {
            if zone.objects.len() > 64 || !zone.objects.iter().all(|s| valid_label(s)) {
                return Err("invalid zone labels");
            }
            if !simple(&zone.points) {
                return Err("expected simple polygon without redundant corners");
            }
            if let Some(size) = zone.metres
                && !calibrated(&zone.points, size)
            {
                return Err("expected convex quad and two distances in metres");
            }
        }
        Ok(Self(defs))
    }
}

// Signed double area. Sign distinguishes sides regardless of winding.
fn side([x, y]: Point, [u, v]: Point, [a, b]: Point) -> f64 {
    (u - x) * (b - y) - (v - y) * (a - x)
}
fn simple(poly: &Polygon) -> bool {
    for (i, (a, b)) in poly.edges().enumerate() {
        for (c, d) in poly.edges().skip(i + 1) {
            if b == c || d == a {
                if side(a, b, if b == c { d } else { c }) == 0. {
                    return false;
                }
            } else if straddles(a, b, c, d) && straddles(c, d, a, b) {
                return false;
            }
        }
    }
    true
}
fn straddles(a: Point, b: Point, c: Point, d: Point) -> bool {
    let s = side(a, b, c);
    let t = side(a, b, d);
    // For collinear segments the line test is inconclusive. Compare
    // projections on a nonconstant axis to allow separated notch edges.
    if [s, t] == [0., 0.] {
        let i = usize::from(a[0] == b[0]);
        return a[i].min(b[i]).max(c[i].min(d[i])) <= a[i].max(b[i]).min(c[i].max(d[i]));
    }
    (s.min(t)..=s.max(t)).contains(&0.)
}
fn calibrated(poly: &Polygon, size: Point) -> bool {
    let &[a, b, c, d] = poly.0.as_slice() else {
        return false;
    };
    let turns = [side(a, b, c), side(b, c, d), side(c, d, a), side(d, a, b)];
    size.into_iter().all(|x| (0.001..=10000.).contains(&x))
        && (turns.iter().all(|&x| x >= 1e-6) || turns.iter().all(|&x| x <= -1e-6))
}

/// One transition pulse per visit. Speed is only available for consecutive
/// in-zone measurements on an increasing media clock.
#[derive(Default, Clone, Copy, Debug)]
pub struct Visit {
    pub entered: bool,
    pub inside: bool,
    pub kmh: Option<f64>,
    streak: u16,
}
#[derive(Default)]
pub(super) struct Visits {
    slots: [Visit; LIMIT],
    previous: Option<(i64, (f32, f32))>,
}
impl Visits {
    pub fn named<'a>(&'a self, zones: &'a Zones) -> impl Iterator<Item = (&'a str, &'a Visit)> {
        zones.0.keys().map(CameraId::as_str).zip(&self.slots)
    }
    pub fn observe(&mut self, zones: &Zones, d: crate::Detection<'_>, pts: Option<i64>) -> bool {
        let anchor = d.bbox.bottom_centre();
        let mut pending = false;
        for (v, z) in self.slots.iter_mut().zip(zones.0.values()) {
            if !z.accepts(d.label, anchor) {
                *v = Visit::default();
                continue;
            }
            v.kmh = match (self.previous, pts, z.metres) {
                (Some((last, from)), Some(now), Some(size)) if v.streak != 0 && now > last => {
                    let [x, y] = z.ground(from, size);
                    let [u, w] = z.ground(anchor, size);
                    Some((u - x).hypot(w - y) * 3_600_000. / now.abs_diff(last) as f64)
                }
                _ => None,
            };
            (v.inside, v.entered) = super::advance_streak(
                &mut v.streak,
                z.inertia.unwrap_or(NonZeroU16::MIN),
                v.inside,
            );
            pending |= !v.inside;
        }
        self.previous = pts.map(|time| (time, anchor));
        pending
    }
    pub fn skip(&mut self, zones: &Zones) {
        for v in self.slots.iter_mut().take(zones.0.len()) {
            v.entered = false;
            v.kmh = None;
        }
        self.previous = None;
    }
}
impl Zone {
    fn accepts(&self, label: &str, anchor: (f32, f32)) -> bool {
        (self.objects.is_empty() || self.objects.iter().any(|s| s == label))
            && self.points.contains(anchor)
    }
    // Perspective division in triangle ABD. Normalise each signed area at C
    // so A, B, C, D map to (0,0), (width,0), (width,height), (0,height).
    fn ground(&self, (x, y): (f32, f32), [width, height]: Point) -> Point {
        let &[a, b, c, d] = self.points.0.as_slice() else {
            unreachable!("validated quad")
        };
        let point = [f64::from(x), f64::from(y)];
        let ratio = |p, q| side(p, q, point) / side(p, q, c);
        let u = ratio(d, a);
        let v = ratio(a, b);
        let scale = u + v - ratio(b, d);
        [width * u / scale, height * v / scale]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // @REQ-MOT-003
    #[test]
    fn touching_and_separated_collinear_segments() {
        for axis in [0, 1] {
            let p = |x| {
                let mut a = [0.5; 2];
                a[axis] = x;
                a
            };
            for (x, expected) in [(0.25, true), (0.5, true), (0.75, false)] {
                assert_eq!(straddles(p(0.), p(0.5), p(1.), p(x)), expected);
            }
        }
    }
}
