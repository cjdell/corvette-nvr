#![allow(clippy::expect_used)]
use super::*;
use corvette_api::{ObjectWriter, Privacy};
use corvette_config::CorvetteConfig;
use corvette_domain::{BoundingBox, DomainEvent, Transition};
use corvette_storage::StorageDb;
use std::sync::Arc;
use tokio::sync::{Semaphore, watch};

fn plan(id: &CameraId) -> Plan {
    let cfg = CorvetteConfig::from_yaml_str(
        "cameras: {door: {enabled: false, decode: true, mobilenet: true}}",
    )
    .expect("config");
    let cam = cfg.effective_camera_state(id).expect("camera");
    Plan::new(
        &cam,
        HardwareTier::EcoLegacy,
        watch::channel(DecodeStats::default()).0,
        Arc::new(Semaphore::new(1)),
    )
    .expect("plan")
}

fn tracker() -> corvette_tracking::Tracker {
    corvette_tracking::Tracker::new(
        4,
        2,
        corvette_tracking::Filter::new(0.0..=1., 0.0..=f32::MAX, 0.5).expect("filter"),
    )
    .expect("tracker")
}

fn row() -> corvette_tracking::Detection<'static> {
    corvette_tracking::Detection {
        bbox: BoundingBox::new(0.1, 0.1, 0.5, 0.5).expect("box"),
        class_id: 5,
        label: "person",
        confidence: 1.,
    }
}

fn session_with_lifecycle(plan: &Plan, id: &CameraId, start_us: i64) -> Session {
    let mut session = plan.session();
    session.feedback.tracker = Some(tracker());
    session.lifecycle = Some(Lifecycle::new(id.clone(), start_us).expect("lifecycle"));
    session
}

fn event(id: CameraId) -> DomainEvent {
    DomainEvent {
        camera: id.clone(),
        id: CameraId::new("car_1").expect("object"),
        label: "car".into(),
        score: 0.75,
        time_us: 1,
        transition: Transition::Visible,
    }
}

// @REQ-TRK-004
#[test]
fn reconnect_closes_active_object_with_gone() {
    let id = CameraId::new("door").expect("id");
    let plan = plan(&id);
    let mut session = session_with_lifecycle(&plan, &id, 1_000);
    let visible = session.tick(1, &[row()]);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].transition, Transition::Visible);
    assert_eq!(visible[0].time_us, 1_001);
    let gone = session.finish_lifecycle(2);
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].transition, Transition::Gone);
    assert_eq!(gone[0].time_us, 1_002);
    assert!(session.lifecycle.is_none());
}

// @REQ-TRK-004
#[tokio::test]
async fn session_commit_writes_through_the_session_lease() {
    let root = tempfile::tempdir().expect("root");
    let id = CameraId::new("door").expect("id");
    let plan = plan(&id);
    let gate = Privacy::load_policy(root.path(), &id, true, false, false).expect("policy");
    let lease = gate.admitted().await;
    let db = Arc::new(StorageDb::open_in_memory().expect("db"));
    let mut session = plan.session();
    session.object_writer = Some(ObjectWriter::new(lease, db.clone(), None));
    let event = event(id.clone());
    session.commit(std::slice::from_ref(&event));
    let timeline = db.timeline(&id, &event.id).expect("timeline");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].transition, Transition::Visible);
}

// @REQ-TRK-004 @REQ-ING-006
#[tokio::test]
async fn revoked_writer_cannot_commit_after_a_fresh_admission() {
    let root = tempfile::tempdir().expect("root");
    let id = CameraId::new("door").expect("id");
    let db = Arc::new(StorageDb::open_in_memory().expect("db"));
    let old_gate = Privacy::load_policy(root.path(), &id, true, false, false).expect("policy");
    let old_lease = old_gate.admitted().await;
    let old_writer = ObjectWriter::new(old_lease.clone(), db.clone(), None);
    let event = event(id.clone());
    old_lease.revoked.cancel();
    assert!(old_writer.commit(std::slice::from_ref(&event)).is_err());
    assert!(db.timeline(&id, &event.id).expect("timeline").is_empty());

    let new_gate = Privacy::load_policy(root.path(), &id, true, false, false).expect("policy");
    let new_lease = new_gate.admitted().await;
    let new_writer = ObjectWriter::new(new_lease, db.clone(), None);
    new_writer
        .commit(std::slice::from_ref(&event))
        .expect("commit");
    assert_eq!(db.timeline(&id, &event.id).expect("timeline").len(), 1);
}

// @REQ-TRK-004
#[tokio::test]
async fn abort_finishes_the_old_generation_once_and_reconnect_gets_a_new_id() {
    let root = tempfile::tempdir().expect("root");
    let id = CameraId::new("door").expect("id");
    let plan = plan(&id);
    let gate = Privacy::load_policy(root.path(), &id, true, false, false).expect("policy");
    let lease = gate.admitted().await;
    let db = Arc::new(StorageDb::open_in_memory().expect("db"));
    let mut session = session_with_lifecycle(&plan, &id, 1_000);
    session.object_writer = Some(ObjectWriter::new(lease, db.clone(), None));
    let visible = session.tick(1, &[row()]);
    assert_eq!(visible.len(), 1);
    let object_id = visible[0].id.clone();
    session.commit(&visible);
    session.last_pts_us = Some(2);
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        started.send(()).expect("started");
        std::future::pending::<()>().await;
        drop(session);
    });
    started_rx.await.expect("session started");
    task.abort();
    let _ = task.await;

    let timeline = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let rows = db.timeline(&id, &object_id).expect("timeline");
            if rows.len() == 2 {
                break rows;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("drop commit");
    assert_eq!(timeline[0].transition, Transition::Visible);
    assert_eq!(timeline[1].transition, Transition::Gone);
    assert_eq!(timeline[0].time_us, 1_001);
    assert_eq!(timeline[1].time_us, 1_002);

    let mut next = session_with_lifecycle(&plan, &id, 2_000);
    let fresh = next.tick(1, &[row()]);
    assert_eq!(fresh.len(), 1);
    assert_ne!(fresh[0].id, object_id);
}
