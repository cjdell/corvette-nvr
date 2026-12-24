//! Motion, track association and media-time Eco policy.
#![deny(unsafe_code)]
mod lifecycle;
pub use lifecycle::Lifecycle;
mod tracks;
pub use tracks::{Detection, Filter, MAX_DETECTIONS, Track, Tracker, TrackerPolicy};
mod difference;
mod polygon;
/// Wire and model limits are in UTF-8 bytes, not character counts.
pub const MAX_LABEL_BYTES: usize = 128;

pub fn valid_class_name(label: &str) -> bool {
    matches!(label.len(), 1..=MAX_LABEL_BYTES) && !label.contains(char::is_control)
}

mod zones;
pub use zones::{Visit, Zones};
mod stationary;
pub use stationary::Stationary;
mod masks;
pub use masks::Masks;
mod schedule;
pub use schedule::Schedule;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Motion {
    /// Absolute luma delta must exceed this value.
    pub threshold: u8,
    /// Minimum number of connected pixels.
    pub contour_area: u32,
    /// Suppress changes covering at least this percentage of the image.
    pub lightning_threshold: u8,
}
impl Default for Motion {
    fn default() -> Self {
        Self {
            threshold: 25,
            contour_area: 10,
            lightning_threshold: 80,
        }
    }
}

/// Inclusive coordinates in visible pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: usize,
    pub top: usize,
    pub right: usize,
    pub bottom: usize,
}

impl Rect {
    /// Smallest inclusive rectangle containing both inputs.
    pub fn union(self, b: Rect) -> Rect {
        Rect {
            left: self.left.min(b.left),
            top: self.top.min(b.top),
            right: self.right.max(b.right),
            bottom: self.bottom.max(b.bottom),
        }
    }
}

pub fn valid_size(size: (usize, usize)) -> bool {
    matches!(size, (1..=4096, 1..=2304))
}

#[derive(Default)]
pub struct Detector {
    raster: masks::Raster,
    baseline: bool,
    lanes: usize,
    delta: Vec<u8>,
    pending: Vec<u32>,
    boxes: Vec<Rect>,
}
impl Detector {
    pub fn with_masks(mut self, masks: Masks) -> Self {
        self.raster = masks::Raster::new(masks);
        self
    }
    /// Local control only; the transport must authenticate the caller.
    pub fn set_motion_mask(&mut self, name: &str, on: bool) -> bool {
        self.raster.set(name, on)
    }

    pub fn scalar() -> Self {
        Self {
            baseline: true,
            ..Self::default()
        }
    }

    /// Number of luma bytes per vector used in the last comparison.
    pub fn lanes(&self) -> usize {
        self.lanes
    }

    /// Both planes must be tightly packed. No allocation until dimensions agree.
    pub fn compare(
        &mut self,
        before: &[u8],
        after: &[u8],
        width: usize,
        height: usize,
        policy: Motion,
    ) -> Option<&[Rect]> {
        if !valid_size((width, height))
            || width * height != before.len()
            || before.len() != after.len()
        {
            return None;
        }
        self.delta.resize(before.len(), 0);
        self.boxes.clear();
        self.lanes = difference::write(before, after, &mut self.delta, self.baseline);
        difference::mask(
            &mut self.delta,
            self.raster.plane(width, height),
            self.baseline,
        );
        let mut changed = 0usize;
        for pixel in &mut self.delta {
            *pixel = u8::from(*pixel > policy.threshold);
            changed += usize::from(*pixel);
        }
        if (1..before.len() * usize::from(policy.lightning_threshold)).contains(&(changed * 100)) {
            self.contours(width, policy);
        }
        Some(&self.boxes)
    }

    fn contours(&mut self, width: usize, policy: Motion) {
        for seed in 0..self.delta.len() {
            if self.delta[seed] == 0 {
                continue;
            }
            let (area, rect) = self.component(seed, width);
            if area >= policy.contour_area {
                self.boxes.push(rect);
                // Bound output even on a badly speckled input.
                if self.boxes.len() == 256 {
                    break;
                }
            }
        }
    }

    // Four-connected flood fill. Mark at enqueue time so each pixel enters at most once.
    fn component(&mut self, seed: usize, width: usize) -> (u32, Rect) {
        let mut rect = Rect {
            left: usize::MAX,
            top: usize::MAX,
            right: 0,
            bottom: 0,
        };
        let mut area = 0;
        self.enqueue(seed);
        while let Some(index) = self.pending.pop() {
            let i = index as usize;
            let (x, y) = (i % width, i / width);
            rect.left = rect.left.min(x);
            rect.top = rect.top.min(y);
            rect.right = rect.right.max(x);
            rect.bottom = rect.bottom.max(y);
            area += 1;
            if x != 0 {
                self.enqueue(i - 1);
            }
            if x + 1 != width {
                self.enqueue(i + 1);
            }
            if let Some(above) = i.checked_sub(width) {
                self.enqueue(above);
            }
            self.enqueue(i + width);
        }
        (area, rect)
    }

    fn enqueue(&mut self, i: usize) {
        if let Some(value @ 1) = self.delta.get_mut(i) {
            *value = 0;
            self.pending.push(i as u32);
        }
    }
}

/// Both zone admission and stationary classification require consecutive
/// observations. Saturation must not re-emit a transition at u16::MAX.
fn advance_streak(
    count: &mut u16,
    threshold: std::num::NonZeroU16,
    was_ready: bool,
) -> (bool, bool) {
    *count = count.saturating_add(1);
    let ready = *count >= threshold.get();
    (ready, ready && !was_ready)
}
