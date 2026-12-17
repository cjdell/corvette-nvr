use corvette_domain::{BoundingBox, CameraId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

type Point = [f64; 2];
type Definitions = BTreeMap<CameraId, Mask>;

/// Keys follow the same topic-safe naming rules as camera IDs. Geometry is
/// private: even disabled masks must be safe to activate without revalidation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Definitions")]
pub struct Masks(Definitions);
// Construction rejects non-finite coordinates, so equality is reflexive.
impl Eq for Masks {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Mask {
    points: Vec<Point>,
    #[serde(default = "enabled")]
    enabled: bool,
    friendly_name: Option<String>,
    object_label: Option<String>,
}
fn enabled() -> bool {
    true
}

impl TryFrom<Definitions> for Masks {
    type Error = &'static str;
    fn try_from(defs: Definitions) -> Result<Self, Self::Error> {
        if defs.len() > 32 {
            return Err("at most 32 masks per camera");
        }
        for mask in defs.values() {
            if let Some(label) = &mask.object_label
                && !matches!(label.trim().len(), 1..=128)
            {
                return Err("invalid mask object label");
            }
            if !matches!(mask.points.len(), 3..=64)
                || !mask
                    .points
                    .iter()
                    .flatten()
                    .all(|x| (0.0..=1.0).contains(x))
            {
                return Err("mask needs 3..=64 normalised vertices");
            }
            let area: f64 = mask.edges().map(|([x, y], [u, v])| x * v - y * u).sum();
            if area == 0.0 {
                return Err("zero area mask");
            }
        }
        Ok(Self(defs))
    }
}
impl Mask {
    fn edges(&self) -> impl Iterator<Item = (Point, Point)> {
        self.points
            .iter()
            .copied()
            .zip(self.points.iter().copied().cycle().skip(1))
    }

    // Half-open scanlines count a vertex only once. Even-odd fill also
    // handles concave outlines. No per-row heap allocation.
    fn spans(&self, y: f64, mut visit: impl FnMut(f64, f64)) {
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
    fn motion(&self) -> bool {
        self.enabled && self.object_label.is_none()
    }
}
impl Masks {
    /// Filter normalised camera boxes, never model-relative crop coordinates.
    pub fn rejects(&self, label: &str, bbox: BoundingBox) -> bool {
        let (x, y) = bbox.bottom_centre();
        let mut inside = false;
        for mask in self.0.values() {
            if mask.enabled && mask.object_label.as_deref() == Some(label) {
                mask.spans(f64::from(y).min(1.0f64.next_down()), |l, r| {
                    inside |= (l..r).contains(&f64::from(x))
                });
            }
        }
        inside
    }
    fn raster(&self, width: usize, height: usize) -> Vec<u8> {
        let mut plane = Vec::new();
        let pixel = |edge: f64| ((edge * width as f64 - 0.5).ceil() as usize).min(width);
        for mask in self.0.values().filter(|m| m.motion()) {
            plane.resize(width * height, 255);
            for (row, line) in plane.chunks_exact_mut(width).enumerate() {
                mask.spans((row as f64 + 0.5) / height as f64, |l, r| {
                    line[pixel(l)..pixel(r)].fill(0)
                });
            }
        }
        plane
    }
}

#[derive(Default)]
pub(super) struct Raster {
    masks: Masks,
    size: (usize, usize),
    plane: Vec<u8>,
}
impl Raster {
    pub fn new(masks: Masks) -> Self {
        Self {
            masks,
            ..Self::default()
        }
    }
    pub fn set(&mut self, name: &str, on: bool) -> bool {
        let Some(mask) = self
            .masks
            .0
            .iter_mut()
            .find_map(|(id, m)| (id.as_str() == name && m.object_label.is_none()).then_some(m))
        else {
            return false;
        };
        if mask.enabled != on {
            mask.enabled = on;
            self.size = (0, 0);
        }
        true
    }
    pub fn plane(&mut self, width: usize, height: usize) -> &[u8] {
        if self.size != (width, height) {
            self.plane = self.masks.raster(width, height);
            self.size = (width, height);
        }
        &self.plane
    }
}
