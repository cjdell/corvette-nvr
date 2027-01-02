#![allow(clippy::expect_used)]
use corvette_domain::CameraId;
use corvette_storage::{StorageDb, events::EventWindow};

// @REQ-TRK-004
#[test]
fn server_deadlines_and_retention_are_bounded_even_without_an_end_request()
-> Result<(), Box<dyn std::error::Error>> {
    let db = StorageDb::open_in_memory()?;
    let cam = CameraId::new("gate")?;
    let grants = [cam.to_string()];
    assert!(EventWindow::bounded(None, 0, 0).is_none());
    let create = |duration| {
        db.create_event(
            &cam,
            "pickup",
            EventWindow::bounded(duration, 0, u16::MAX).expect("policy"),
            100,
        )
    };
    let id = create(Some(1))?.expect("short");
    let created_generation = db.recording_generation();
    assert!(!db.end_event(&id, &grants, 99)?);
    assert_eq!(db.recording_generation(), created_generation);
    let other = [CameraId::new("yard")?.to_string()];
    assert!(!db.end_event(&id, &other, 101)?);
    assert_eq!(db.recording_generation(), created_generation);
    assert_eq!(db.events(&grants, 1, 100)?[0].end_time, None);
    assert_eq!(db.events(&grants, 1, 101)?[0].end_time, Some(101));
    assert_eq!(db.recording_generation(), created_generation);
    assert!(!db.end_event(&id, &grants, 102)?);
    assert_eq!(db.recording_generation(), created_generation);
    let open = create(None)?.expect("open");
    let deadline = 100 + 86400;
    assert_eq!(db.events(&grants, 1, deadline - 1)?[0].end_time, None);
    assert_eq!(db.events(&grants, 1, deadline)?[0].end_time, Some(deadline));
    let expiry = deadline + 30 * 86400;
    assert_eq!(db.events(&grants, 1, expiry - 1)?[0].id, open);
    assert!(db.events(&grants, 1, expiry)?.is_empty());
    Ok(())
}

// @REQ-TRK-004
#[test]
fn end_event_generation_tracks_only_successful_camera_scoped_close()
-> Result<(), Box<dyn std::error::Error>> {
    let db = StorageDb::open_in_memory()?;
    let gate = CameraId::new("gate")?;
    let yard = CameraId::new("yard")?;
    let grants = [gate.to_string()];
    let id = db
        .create_event(
            &gate,
            "pickup",
            EventWindow::bounded(None, 0, 1).expect("policy"),
            100,
        )?
        .expect("event");
    let initial = db.recording_generation();
    assert!(!db.end_event(&id, &[yard.to_string()], 101)?);
    assert_eq!(db.recording_generation(), initial);
    assert!(db.end_event(&id, &grants, 101)?);
    assert_eq!(db.recording_generation(), initial + 1);
    assert!(!db.end_event(&id, &grants, 102)?);
    assert_eq!(db.recording_generation(), initial + 1);
    Ok(())
}

// @REQ-TRK-004
#[test]
fn retained_quota_is_per_camera_and_expires() -> Result<(), Box<dyn std::error::Error>> {
    let db = StorageDb::open_in_memory()?;
    let create = |cam: &CameraId, now| {
        db.create_event(
            cam,
            "pickup",
            EventWindow::bounded(Some(1), 0, 1).expect("policy"),
            now,
        )
    };
    let gate = CameraId::new("gate")?;
    for _ in 0..4096 {
        assert!(create(&gate, 0)?.is_some());
    }
    assert!(create(&gate, 0)?.is_none());
    assert!(create(&CameraId::new("yard")?, 0)?.is_some());
    assert!(create(&gate, 86401)?.is_some());
    Ok(())
}
