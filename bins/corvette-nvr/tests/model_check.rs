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
