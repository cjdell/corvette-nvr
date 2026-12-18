#![allow(clippy::expect_used)]
use corvette_domain::{BoundingBox, CameraId, DomainEvent, Transition};
use corvette_storage::StorageDb;
use corvette_tracking::{Detection, Filter, Lifecycle, Tracker};

fn camera(name: &str) -> CameraId {
    CameraId::new(name).expect("camera")
}

fn tracker() -> Tracker {
    Tracker::configured(
        2,
        1,
        Filter::new(0.0..=1., 0.0..=10., 0.7).expect("filter"),
        serde_json::from_str(r#"{"door":{"points":[[0,0],[1,0],[1,1],[0,1]],"inertia":2}}"#)
            .expect("zones"),
        None,
    )
    .expect("tracker")
}

fn person(confidence: f32) -> Detection<'static> {
    Detection {
        bbox: BoundingBox::checked([0., 0., 0.5, 0.5]).expect("box"),
        class_id: 5,
        label: "person",
        confidence,
    }
}

// @REQ-TRK-004
#[test]
fn confirmed_person_timeline_survives_reopen_in_commit_order() {
    let temp = tempfile::tempdir().expect("temp");
    let path = temp.path().join("index.sqlite");
    let db = StorageDb::open(&path).expect("db");
    let cam = camera("drive");
    let mut life = Lifecycle::new(cam.clone(), 1000).expect("session");
    let mut tracker = tracker();
    let first = life.tick(&mut tracker, 11, &[person(1.)]);
    let id = first[0].id.clone();
    db.append_timeline(&first).expect("new");
    let mut zone = life.tick(&mut tracker, 15, &[person(0.5)]);
    zone.push(life.attribute(&id, 1015, "courier").expect("attribute"));
    assert_eq!(
        serde_json::to_value(&zone).expect("wire"),
        serde_json::json!([
            {"camera":"drive","id":id,"label":"person","time_us":1015,"score":0.75,"type":"entered_zone","zone":"door"},
            {"camera":"drive","id":id,"label":"person","time_us":1015,"score":0.75,"type":"attribute","sub_label":"courier"}
        ])
    );
    db.append_timeline(&zone).expect("update");
    assert!(life.tick(&mut tracker, 16, &[]).is_empty());
    db.append_timeline(&life.tick(&mut tracker, 17, &[]))
        .expect("end");
    drop(db);
    let db = StorageDb::open(&path).expect("reopen");
    let entry = |time_us, score, transition| DomainEvent {
        camera: cam.clone(),
        id: id.clone(),
        label: "person".into(),
        time_us,
        score,
        transition,
    };
    assert_eq!(
        db.timeline(&cam, &id).expect("timeline"),
        [
            entry(1011, 1., Transition::Visible),
            entry(
                1015,
                0.75,
                Transition::EnteredZone {
                    zone: "door".into()
                }
            ),
            entry(
                1015,
                0.75,
                Transition::Attribute {
                    sub_label: "courier".into()
                }
            ),
            entry(1017, 0.75, Transition::Gone),
        ]
    );
    assert!(
        db.timeline(&camera("other"), &id)
            .expect("camera")
            .is_empty()
    );
    assert!(
        db.timeline(&cam, &camera("other"))
            .expect("object")
            .is_empty()
    );
}

// @REQ-TRK-004
#[test]
fn invalid_batch_rolls_back_and_journal_evicts_only_the_busy_camera() {
    let db = StorageDb::open_in_memory().expect("db");
    db.append_timeline(&[]).expect("idle");
    let cam = camera("busy");
    let first = DomainEvent {
        camera: cam.clone(),
        id: camera("first"),
        label: "car".into(),
        time_us: 100,
        score: 0.,
        transition: Transition::Visible,
    };
    for score in [f32::NAN, -0.1, 1.1] {
        let bad = DomainEvent {
            score,
            ..first.clone()
        };
        assert!(db.append_timeline(&[first.clone(), bad]).is_err());
    }
    let oversized = DomainEvent {
        label: "é".repeat(1024),
        ..first.clone()
    };
    assert!(db.append_timeline(&[first.clone(), oversized]).is_err());
    assert!(db.timeline(&cam, &first.id).expect("rollback").is_empty());
    let quiet = DomainEvent {
        camera: camera("quiet"),
        ..first.clone()
    };
    db.append_timeline(&[quiet.clone(), first.clone()])
        .expect("two cameras");
    let next = DomainEvent {
        id: camera("next"),
        transition: Transition::Stationary,
        ..first.clone()
    };
    db.append_timeline(&vec![next.clone(); 16383])
        .expect("fill");
    assert_eq!(
        db.timeline(&cam, &first.id).expect("at cap"),
        std::slice::from_ref(&first)
    );
    db.append_timeline(&[next]).expect("roll");
    assert!(db.timeline(&cam, &first.id).expect("over cap").is_empty());
    assert_eq!(
        db.timeline(&quiet.camera, &quiet.id).expect("quiet"),
        [quiet]
    );
}
