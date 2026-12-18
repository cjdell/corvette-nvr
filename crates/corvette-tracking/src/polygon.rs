use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub(super) type Point = [f64; 2];
pub(super) fn valid_label(label: &str) -> bool {
    matches!(label.trim().len(), 1..=super::MAX_LABEL_BYTES)
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<Point>")]
pub(super) struct Polygon(pub Vec<Point>);
impl TryFrom<Vec<Point>> for Polygon {
    type Error = &'static str;
    fn try_from(points: Vec<Point>) -> Result<Self, Self::Error> {
        let polygon = Self(points);
        if !matches!(polygon.0.len(), 3..=64)
            || !polygon.0.iter().flatten().all(|x| (0.0..=1.0).contains(x))
        {
            return Err("polygon needs 3..=64 normalised vertices");
        }
        let area: f64 = polygon.edges().map(|([x, y], [u, v])| x * v - y * u).sum();
        if area == 0.0 {
            return Err("zero area polygon");
        }
        Ok(polygon)
    }
}
impl Polygon {
    pub fn contains(&self, (x, y): (f32, f32)) -> bool {
        let mut inside = false;
        self.spans(f64::from(y).min(1.0f64.next_down()), |l, r| {
            inside |= (l..r).contains(&f64::from(x))
        });
        inside
    }
    pub fn edges(&self) -> impl Iterator<Item = (Point, Point)> {
        self.0
            .iter()
            .copied()
            .zip(self.0.iter().copied().cycle().skip(1))
    }

    // Half-open scanlines count a vertex only once. Even-odd fill also
    // handles concave outlines. No per-row heap allocation.
    pub fn spans(&self, y: f64, mut visit: impl FnMut(f64, f64)) {
        let mut crossings = [0.; 64];
        let mut n = 0;
        for ([x, a], [u, b]) in self.edges() {
            if (a > y) != (b > y) {
                crossings[n] = (u - x).mul_add((y - a) / (b - a), x);
                n += 1;
            }
        }
        crossings[..n].sort_unstable_by(f64::total_cmp);
        for &[left, right] in crossings[..n].as_chunks::<2>().0 {
            visit(left, right);
        }
    }
}
