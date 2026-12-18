use super::CameraId;
use serde::{Deserialize, Serialize};

/// One confirmed object transition. The opaque object ID spans the whole
/// lifecycle and is safe to use as a single topic or path component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainEvent {
    pub camera: CameraId,
    pub id: CameraId,
    pub label: String,
    /// Unix microseconds. Multiple transitions may share a sample time.
    pub time_us: i64,
    /// Rolling detection score at the transition (last observation on expiry).
    pub score: f32,
    #[serde(flatten)]
    pub transition: Transition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Transition {
    Visible,
    EnteredZone { zone: String },
    Stationary,
    Attribute { sub_label: String },
    Gone,
}
