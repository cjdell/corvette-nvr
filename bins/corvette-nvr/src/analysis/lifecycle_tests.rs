#![allow(clippy::expect_used)]
use super::*;
use corvette_api::{Catalog, Privacy};
use corvette_config::CorvetteConfig;
use corvette_domain::{BoundingBox, StreamRole, Transition};
use corvette_media::{EncodedPacket, MediaCodec};
use corvette_storage::StorageDb;
use std::sync::Arc;
use tokio::sync::{Semaphore, watch};

// @REQ-TRK-004
#[test]
fn reconnect_closes_active_object_with_gone() {
    let id = CameraId::new("door").expect("id");
    let cfg = CorvetteConfig::from_yaml_str(
        "cameras: {door: {enabled: false, decode: true, mobilenet: true}}",
    )
    .expect("config");
    let plan = Plan::new(
        &cfg.effective_camera_state(&id).expect("camera"),
        HardwareTier::EcoLegacy,
        watch::channel(DecodeStats::default()).0,
        Arc::new(Semaphore::new(1)),
    )
    .expect("plan");
    let mut session = plan.session();
    session.feedback.tracker = Some(
        corvette_tracking::Tracker::new(
            4,
            2,
            corvette_tracking::Filter::new(0.0..=1., 0.0..=f32::MAX, 0.5).expect("filter"),
        )
        .expect("tracker"),
    );
    session.lifecycle = Some(Lifecycle::new(id.clone(), 1_000).expect("lifecycle"));
    let row = corvette_tracking::Detection {
        bbox: BoundingBox::new(0.1, 0.1, 0.5, 0.5).expect("box"),
        class_id: 5,
        label: "person",
        confidence: 1.,
    };
    let visible = session.tick(1, &[row]);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].transition, Transition::Visible);
    let packet = EncodedPacket {
        camera_id: id,
        role: StreamRole::Detect,
        codec: MediaCodec::H264,
        video: None,
        pts_us: 2,
        dts_us: 2,
        is_keyframe: true,
        payload: Vec::new().into(),
    };
    let gone = session.finish_lifecycle(&packet);
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].transition, Transition::Gone);
    assert!(session.lifecycle.is_none());
}

// @REQ-TRK-004
#[test]
fn session_commit_writes_through_the_attached_catalog() {
    let root = tempfile::tempdir().expect("root");
    let id = CameraId::new("door").expect("id");
    let cfg = CorvetteConfig::from_yaml_str(
        "https: {port: 9443, certificate: cert.pem, private_key: key.pem}\ncameras: {door: {enabled: false, decode: true, mobilenet: true}}",
    )
    .expect("config");
    let cam = cfg.effective_camera_state(&id).expect("camera");
    let plan = Plan::new(
        &cam,
        HardwareTier::EcoLegacy,
        watch::channel(DecodeStats::default()).0,
        Arc::new(Semaphore::new(1)),
    )
    .expect("plan");
    let mut session = plan.session();
    let mut catalog = Catalog::default();
    let gate = Privacy::load_policy(root.path(), &id, true, false, false).expect("policy");
    catalog
        .register(cfg.https.as_ref().expect("https"), &cam, gate)
        .expect("feed");
    let db = Arc::new(StorageDb::open_in_memory().expect("db"));
    catalog.attach_recordings(db.clone());
    session.object_catalog = Some(Arc::new(catalog));
    let event = corvette_domain::DomainEvent {
        camera: id.clone(),
        id: CameraId::new("car_1").expect("object"),
        label: "car".into(),
        score: 0.75,
        time_us: 1,
        transition: Transition::Visible,
    };
    session.commit(std::slice::from_ref(&event));
    let timeline = db.timeline(&id, &event.id).expect("timeline");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].transition, Transition::Visible);
}
