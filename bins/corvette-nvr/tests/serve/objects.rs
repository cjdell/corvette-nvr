use super::*;
use corvette_api::{Catalog, Https, Privacy};
use corvette_domain::{CameraId, DomainEvent, Transition};
use corvette_storage::StorageDb;

fn event(camera: &str, transition: Transition) -> DomainEvent {
    DomainEvent {
        camera: CameraId::new(camera).expect("camera"),
        id: CameraId::new("car_1").expect("id"),
        score: 0.75,
        time_us: 123456,
        label: "car".into(),
        transition,
    }
}

// @REQ-TRK-004 @REQ-INT-002 @REQ-SEC-006
#[tokio::test]
async fn scoped_socket_streams_committed_events_and_unsubscribes() {
    timeout(Duration::from_secs(12), sockets())
        .await
        .expect("WS deadline");
}

async fn sockets() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let (client, _camera, path) = camera_fixture(dir, "viewers: {guest: [door]}").await;
    bootstrap(&path, PASSWORD, true);
    provision(&path, Some("guest"), VIEWER, true);
    let yaml = fs::read_to_string(path).expect("yaml");
    let config = corvette_config::CorvetteConfig::from_yaml_str(&yaml).expect("config");
    let mut view = Catalog::default();
    let mut register = |name| {
        let id = CameraId::new(name).expect("id");
        let gate = Privacy::load(dir, &id, true, false).expect("gate");
        view.register(
            config.https.as_ref().expect("https"),
            &config.effective_camera_state(&id).expect("camera"),
            gate.clone(),
        )
        .expect("feed");
        gate
    };
    let door = register("door");
    let yard = register("yard");
    let db = StorageDb::open_in_memory().expect("db");
    let server = Https::bind(dir, config.https.expect("https"), Arc::new(view))
        .await
        .expect("https");
    let task = tokio::spawn(server.serve());
    let guest = client.sign_in("guest", VIEWER).await;
    let admin = client.session().await;
    let mut viewer = client.socket(&guest, ORIGIN).await.expect("viewer");
    let mut narrow = client
        .upgrade(&admin, ORIGIN, "/ws?camera=door")
        .await
        .expect("narrow");
    let lease = door.admitted().await;
    let batch = [
        event("door", Transition::Visible),
        event("door", Transition::EnteredZone { zone: "bay".into() }),
        event("door", Transition::Gone),
    ];
    lease
        .commit_objects(&db, &[event("door", Transition::Stationary)], None)
        .expect("old");
    for ws in [&mut viewer, &mut narrow] {
        send(
            ws,
            json!({"topic":"subscribe","payload":["events","camera_activity"]}),
        )
        .await;
        next(ws, "camera_activity").await;
    }
    yard.admitted()
        .await
        .commit_objects(&db, &vec![event("yard", Transition::Visible); 64], None)
        .expect("sibling");
    lease.commit_objects(&db, &batch, None).expect("commit");
    for ws in [&mut viewer, &mut narrow] {
        for e in &batch {
            assert_eq!(
                timeout(Duration::from_secs(2), next(ws, "events"))
                    .await
                    .expect("event"),
                json!(e)
            );
        }
        send(
            ws,
            json!({"topic":"subscribe","payload":["camera_activity"]}),
        )
        .await;
        next(ws, "camera_activity").await;
    }
    lease
        .commit_objects(&db, &batch, None)
        .expect("unsubscribed");
    send(
        &mut viewer,
        json!({"topic":"subscribe","payload":["stats"]}),
    )
    .await;
    next(&mut viewer, "stats").await;
    task.abort();
}
