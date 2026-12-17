use corvette_domain::BoundingBox;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stationary {
    pub threshold: NonZeroU16,
    pub interval: NonZeroU16,
    pub max_frames: NonZeroU16,
}

#[derive(Default)]
pub(super) struct StationaryClassifier {
    reference: Option<BoundingBox>,
    streak: u16,
    pub parked: bool,
    pub entered: bool,
    pub skip: u16,
    remaining: u16,
}
impl StationaryClassifier {
    pub fn observe(&mut self, bbox: BoundingBox, policy: Stationary, pending: bool) {
        // Compare to the first box, not the previous one: slow drift is motion.
        if self.reference.is_none_or(|b| b.iou(&bbox) < 0.8) {
            self.reference = Some(bbox);
            self.streak = 0;
            self.parked = false;
        }
        (self.parked, self.entered) =
            super::advance_streak(&mut self.streak, policy.threshold, self.parked);
        self.remaining = policy.max_frames.get();
        self.skip = if self.parked && !pending {
            policy.interval.get().min(self.remaining) - 1
        } else {
            0
        };
    }
    /// Only actual crop misses count against disappearance grace. The hard
    /// retention deadline still counts *every* frame since the last sighting.
    pub fn absent(&mut self) -> bool {
        self.entered = false;
        if !self.parked {
            *self = Self::default();
            return false;
        }
        self.remaining -= 1;
        self.skip = self.skip.saturating_sub(1);
        self.remaining == 0
    }
}
