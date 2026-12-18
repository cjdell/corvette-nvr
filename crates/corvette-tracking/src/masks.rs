use corvette_domain::{BoundingBox, CameraId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::polygon::{Polygon, valid_label};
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
    points: Polygon,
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
                && !valid_label(label)
            {
                return Err("invalid mask object label");
            }
        }
        Ok(Self(defs))
    }
}
impl Mask {
    fn is_motion(&self) -> bool {
        self.object_label.is_none()
    }
}
impl Masks {
    /// Include disabled masks: a controller may turn them on.
    pub fn has_motion(&self, id: &CameraId) -> bool {
        self.0.get(id).is_some_and(Mask::is_motion)
    }

    /// Filter normalised camera boxes, never model-relative crop coordinates.
    pub fn rejects(&self, label: &str, bbox: BoundingBox) -> bool {
        let (x, y) = bbox.bottom_centre();
        let mut inside = false;
        for mask in self.0.values() {
            if mask.enabled && mask.object_label.as_deref() == Some(label) {
                inside |= mask.points.contains((x, y));
            }
        }
        inside
    }
    fn raster(&self, width: usize, height: usize) -> Vec<u8> {
        let mut plane = Vec::new();
        let pixel = |edge: f64| ((edge * width as f64 - 0.5).ceil() as usize).min(width);
        for mask in self.0.values().filter(|m| m.enabled && m.is_motion()) {
            plane.resize(width * height, 255);
            for (row, line) in plane.chunks_exact_mut(width).enumerate() {
                mask.points
                    .spans((row as f64 + 0.5) / height as f64, |l, r| {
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
            .find_map(|(id, m)| (id.as_str() == name && m.is_motion()).then_some(m))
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
