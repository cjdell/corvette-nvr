//! Projection for the single local administrator. Never store raw configuration or URLs.
use corvette_config::{EffectiveCameraConfig, HttpsConfig};
use corvette_domain::CameraId;
use corvette_media::{StreamHealthSnapshot, StreamStatus};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Instant};
use tokio::sync::{broadcast, watch};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Sample {
    health: StreamHealthSnapshot,
    fps: f64,
}

// PTS starts at zero on every connection. Count the intervals between frames,
// not the number of packets or wakeups within an arbitrary recorder batch.
fn stream_fps(frames: u64, pts_us: i64) -> f64 {
    if pts_us == 0 {
        return 0.0;
    }
    frames.saturating_sub(1) as f64
        / std::time::Duration::from_micros(pts_us.unsigned_abs()).as_secs_f64()
}

struct Camera {
    enabled: bool,
    record: bool,
    snapshots: bool,
    fps: u8,
    health: watch::Receiver<Option<Sample>>,
}

impl Camera {
    fn status(&self) -> StreamStatus {
        self.health
            .borrow()
            .as_ref()
            .map_or(StreamStatus::Offline, |s| s.health.status)
    }

    fn stats(&self) -> Value {
        let sample = self.health.borrow();
        let current = sample.as_ref();
        json!({
            "status": current.map_or(StreamStatus::Offline, |s| s.health.status),
            "packets_received": current.map_or(0, |s| s.health.packets_received),
            "packets_dropped": current.map_or(0, |s| s.health.packets_dropped),
            "quality_score": current.map_or(0, |s| s.health.quality_score),
            "camera_fps": current.map_or(0.0, |s| s.fps),
            "detection_fps": 0.0, "process_fps": 0.0, "skipped_fps": 0.0
        })
    }
}

/// A writer for one authorized camera. Overwrite the last sample, never queue video.
#[derive(Clone)]
pub struct HealthFeed(watch::Sender<Option<Sample>>);

impl HealthFeed {
    pub fn publish(&self, health: StreamHealthSnapshot, pts_us: i64) {
        let fps = stream_fps(health.packets_received, pts_us);
        self.0.send_replace(Some(Sample { health, fps }));
    }
    pub fn disconnect(&self) {
        self.0.send_modify(|last| {
            if let Some(sample) = last {
                sample.fps = 0.0;
                sample.health.status = StreamStatus::Offline;
                sample.health.quality_score = 0;
            }
        });
    }
}

/// Only granted camera IDs enter this map. Both HTTP and WS use the same projection.
pub struct Catalog {
    cameras: BTreeMap<String, Camera>,
    started: Instant,
    reviews: broadcast::Sender<String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            cameras: BTreeMap::new(),
            started: Instant::now(),
            reviews: broadcast::channel(32).0,
        }
    }
}

impl Catalog {
    pub fn register(
        &mut self,
        https: &HttpsConfig,
        cam: &EffectiveCameraConfig,
    ) -> Option<HealthFeed> {
        if let Some(grants) = &https.allowed_cameras
            && !grants.contains(&cam.id)
        {
            return None;
        }
        let (tx, health) = watch::channel(None);
        self.cameras.insert(
            cam.id.to_string(),
            Camera {
                enabled: cam.enabled,
                record: cam.record.enabled,
                snapshots: cam.snapshots.enabled,
                fps: cam.detect_fps,
                health,
            },
        );
        Some(HealthFeed(tx))
    }

    /// Typed server-side event, never a client-supplied topic or arbitrary payload.
    /// The review aggregator will produce these in M3.
    pub fn review_started(&self, camera: &CameraId, id: &str, start_time: u64) {
        if self.cameras.contains_key(camera.as_str()) {
            let data = json!({"type":"new","before":null,"after":{
                "camera":camera,"id":id,"start_time":start_time
            }});
            let _ = self.reviews.send(data.to_string());
        }
    }

    pub(crate) fn reviews(&self) -> broadcast::Receiver<String> {
        self.reviews.subscribe()
    }

    pub(crate) fn status(&self, id: &str) -> Option<StreamStatus> {
        self.cameras.get(id).map(Camera::status)
    }

    fn project(&self, render: impl Fn(&str, &Camera) -> Value) -> Value {
        Value::Object(
            self.cameras
                .iter()
                .map(|(id, cam)| (id.clone(), render(id, cam)))
                .collect(),
        )
    }

    pub(crate) fn config(&self) -> Value {
        let cameras = self.project(|id, cam| {
            json!({
                "name":id,"enabled":cam.enabled,"detect":{"enabled":false,"fps":cam.fps},
                "snapshots":{"enabled":cam.snapshots},"record":{"enabled":cam.record},"zones":{}
            })
        });
        json!({"cameras":cameras,"detectors":{},"mqtt":{"enabled":false},"auth":{"enabled":true}})
    }

    pub(crate) fn stats(&self) -> Value {
        let cameras = self.project(|_, cam| cam.stats());
        json!({"cameras":cameras,"service":{"version":VERSION,"uptime":self.started.elapsed().as_secs()},"detectors":{},"detection_fps":0.0})
    }

    pub(crate) fn activity(&self) -> Value {
        self.project(|_, cam| json!({
            "status":cam.status(),"motion":false,"objects":[],
            "config":{"enabled":cam.enabled,"detect":false,"snapshots":cam.snapshots,"record":cam.record}
        }))
    }
}
