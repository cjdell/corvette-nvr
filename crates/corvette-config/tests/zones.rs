#![allow(clippy::expect_used)]
use corvette_config::{ConfigError, CorvetteConfig, EffectiveCameraConfig};
use corvette_domain::CameraId;

fn camera(fields: &str) -> Result<EffectiveCameraConfig, ConfigError> {
    let c =
        CorvetteConfig::from_yaml_str(&format!("cameras: {{door: {{enabled: false, {fields}}}}}"))?;
    Ok(
        c.effective_camera_state(&CameraId::new("door").expect("id"))
            .expect("door"),
    )
}
const WALK: &str =
    "walk: {points: [[0,0],[1,0],[1,1],[0,1]], inertia: 3, objects: [person], metres: [2,5]}";
// @REQ-MOT-003
#[test]
fn rejects_bad_names_geometry_and_calibration() {
    let valid = |zone: &str| camera(&format!("zones: {{{zone}}}")).is_ok();
    assert!(valid(WALK));
    for (from, to) in [
        ("walk", "bad/+"),
        ("3, objects", "0, objects"),
        ("person", "' '"),
        ("person", &"a".repeat(129)),
        ("[2,5]", "[.nan,1]"),
        ("[2,5]", "[1,.inf]"),
        ("[2,5]", "[0,1]"),
        ("[2,5]", "[2,-1]"),
        ("[2,5]", "[2,10001]"),
        ("[1,1]", "[0.2,0.2]"),
        ("[1,1]", "[1,0]"),
        ("[1,1]", "[.nan,1]"),
        ("[1,1]", "[2,1]"),
        ("[1,1],", ""),
        ("[1,1]", "[1,1],[0.5,0.7]"),
    ] {
        assert!(!valid(&WALK.replace(from, to)), "{to}");
    }
    for points in [
        "[0,0],[1,1],[0,1],[0.5,0]",
        "[0,0],[1,0],[0.5,0],[1,1],[0,1]",
        "[0,0],[1,0],[1,1],[0.5,0],[0,1]",
    ] {
        assert!(!valid(&format!("bad: {{points: [{points}]}}")));
    }
    let many = |n| {
        (0..n)
            .map(|i| WALK.replace("walk", &format!("z{i}")))
            .collect::<Vec<_>>()
            .join(",")
    };
    assert!(valid(&many(32)));
    assert!(!valid(&many(33)));
}
// @REQ-TRK-003
#[test]
fn stationary_limits_are_positive_and_bounded() {
    let valid = |t, i, m| {
        camera(&format!(
            "stationary: {{threshold: {t}, interval: {i}, max_frames: {m}}}"
        ))
        .is_ok()
    };
    assert!(valid(1, 1, 65535));
    assert!(!valid(0, 1, 2));
    assert!(!valid(1, 0, 2));
    assert!(!valid(1, 1, 0));
    assert!(!valid(1, 1, 65536));
}

// @REQ-MOT-003
#[test]
fn allow_concave_notches_but_not_collapsed_perspective() {
    let valid = |points: &str, options: &str| {
        camera(&format!("zones: {{yard: {{points: [{points}]{options}}}}}")).is_ok()
    };
    assert!(valid(
        "[0,0],[1,0],[1,1],[0.75,1],[0.75,0.5],[0.25,0.5],[0.25,1],[0,1]",
        ""
    ));
    for points in ["[0,0],[0,1],[1,1],[1,0]", "[0,0],[1,0],[1,1],[0,1]"] {
        assert!(valid(points, ", metres: [1,2]"));
        assert!(!valid(
            &points.replace(",1]", ",0.0000001]"),
            ", metres: [1,2]"
        ));
    }
    for n in [64, 65] {
        let labels = vec!["car"; n].join(",");
        assert_eq!(
            valid("[0,0],[0,1],[1,0]", &format!(", objects: [{labels}]")),
            n == 64
        );
    }
}
