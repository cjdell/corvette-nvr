#![cfg(unix)]
use corvette_nvr::run;
use std::process::ExitCode;

// @REQ-DET-003
#[test]
fn offline_model_check_reports_reference_and_propagates_load_errors() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        run(
            [
                "model-check".into(),
                "../../crates/corvette-inference/fixtures".into()
            ],
            &mut out,
            &mut err
        ),
        ExitCode::SUCCESS
    );
    assert_eq!(out,b"tract INT8 marker: {\"left\":0.125,\"top\":0.5,\"right\":0.375,\"bottom\":0.75} confidence=1 blank=0\n");
    assert!(err.is_empty());
    assert_eq!(
        run(["model-check".into(), "missing".into()], &mut out, &mut err),
        ExitCode::FAILURE
    );
    assert_eq!(
        err,
        b"Model check failed: model file unavailable or not confined\n"
    );
}

// @REQ-TRK-004
#[test]
#[allow(clippy::expect_used)]
fn offline_int8_marker_reaches_the_journal_once_per_transition() {
    use corvette_domain::{CameraId, Transition};
    use corvette_inference::legacy::{Legacy, MARKER};
    use corvette_storage::StorageDb;
    use corvette_tracking::{Filter, Lifecycle, Tracker};
    let mut model = Legacy::load(
        std::path::Path::new("../../crates/corvette-inference/fixtures"),
        MARKER,
    )
    .expect("marker");
    let mut input = [0; 192];
    for red in [0, 3, 24, 27] {
        input[red] = 64;
    }
    let cam = CameraId::new("offline").expect("camera");
    let mut life = Lifecycle::new(cam.clone(), 100).expect("generation");
    let filter = Filter::new(0.0..=1., 0.5..=2., 0.7).expect("filter");
    let mut tracker = Tracker::new(1, 0, filter).expect("tracker");
    let db = StorageDb::open_in_memory().expect("db");
    let mut events = Vec::new();
    for (pts, image) in [(1, input), (2, input), (3, [0; 192])] {
        let batch = life.tick(&mut tracker, pts, model.infer(&image).expect("inference"));
        db.append_timeline(&batch).expect("commit");
        events.extend(batch);
    }
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].label, "marker");
    assert_eq!(events[0].transition, Transition::Visible);
    assert_eq!(events[1].transition, Transition::Gone);
    assert_eq!(db.timeline(&cam, &events[0].id).expect("read"), events);
}
