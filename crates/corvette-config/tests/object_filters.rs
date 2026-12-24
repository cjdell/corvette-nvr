#![allow(clippy::expect_used)]
use corvette_config::{
    ConfigError, CorvetteConfig, DiagnosticSeverity, EffectiveCameraConfig, import_frigate_yaml,
};
use corvette_domain::{BoundingBox, CameraId, HardwareTier};
use corvette_tracking::{Detection, Tracker};

fn effective(yaml: &str) -> Result<EffectiveCameraConfig, ConfigError> {
    let c = CorvetteConfig::from_yaml_str(yaml)?;
    Ok(
        c.effective_camera_state(&CameraId::new("door").expect("id"))
            .expect("door"),
    )
}

fn person(x: f32, score: f32, half: f32) -> Detection<'static> {
    Detection {
        bbox: BoundingBox::new(x - half, 0.5 - half, x + half, 0.5 + half).expect("box"),
        class_id: 0,
        label: "person",
        confidence: score,
    }
}

const STREAM: &str = "streams: [{url: 'rtsp://10.0.0.1:554/main', roles: [record]}]";

// @REQ-TRK-002
#[test]
fn global_and_camera_object_filters_merge_field_by_field_and_filter_detections() {
    let yaml = "objects: {filters: {person: {min_score: 0.7}}}\ncameras:\n  door: {enabled: false, objects: {filters: {person: {min_area: 0.00276}}}, streams: [{url: 'rtsp://10.0.0.1:554/main', roles: [record]}]}\n";
    let cam = effective(yaml).expect("valid config");
    let filter = cam.tracker_filter("person").expect("filter");
    let mut t = Tracker::new(3, 2, filter).expect("tracker");
    // Box area 0.0025 is below the camera min_area merged over the global set.
    t.tick(&[person(0.5, 0.9, 0.025)]);
    assert!(
        t.active().is_empty(),
        "sub-area detections are filtered out"
    );
    // Global min_score 0.7 gates promotion, not track creation.
    t.tick(&[person(0.5, 0.5, 0.05)]);
    assert_eq!(
        t.active().len(),
        1,
        "within-bounds detections start tentative"
    );
    assert!(!t.active()[0].confirmed());
    t.tick(&[person(0.5, 0.9, 0.05)]);
    assert!(t.active()[0].confirmed(), "median score reaches the floor");
}
// @REQ-TRK-002
#[test]
fn labels_without_entries_track_unfiltered() {
    let yaml = "objects: {filters: {person: {min_area: 0.5}}}\ncameras:\n  door: {enabled: false, streams: [{url: 'rtsp://10.0.0.1:554/main', roles: [record]}]}\n";
    let cam = effective(yaml).expect("valid config");
    let filter = cam.tracker_filter("car").expect("filter");
    let mut t = Tracker::new(3, 2, filter).expect("tracker");
    t.tick(&[person(0.5, 0.9, 0.025)]);
    assert_eq!(t.active().len(), 1, "unlisted labels are unfiltered");
}
// @REQ-TRK-002
#[test]
fn rejects_non_finite_out_of_range_and_inverted_filter_bounds() {
    let bad = [
        "objects: {filters: {person: {min_area: 1.5}}}",
        "objects: {filters: {person: {min_area: .nan}}}",
        "objects: {filters: {person: {min_area: .inf}}}",
        "objects: {filters: {person: {min_score: -0.1}}}",
        "objects: {filters: {person: {min_ratio: .nan}}}",
    ];
    for fragment in bad {
        let yaml = format!("{fragment}\ncameras:\n  door: {{enabled: false, {STREAM}}}\n");
        let err = effective(&yaml).err();
        assert!(
            matches!(err, Some(ConfigError::InvalidObjectFilter { .. })),
            "bad bound must be rejected: {fragment}"
        );
    }
    // Camera max below global min is inverted after the merge.
    let err = effective(
        "objects: {filters: {person: {min_area: 0.9}}}\ncameras:\n  door: {enabled: false, objects: {filters: {person: {max_area: 0.5}}}, streams: [{url: 'rtsp://10.0.0.1:554/main', roles: [record]}]}\n",
    )
    .err();
    assert!(
        matches!(err, Some(ConfigError::InvalidObjectFilter { .. })),
        "inverted merged bounds must be rejected"
    );
}
// @REQ-TRK-002
#[test]
fn frigate_import_maps_objects_and_normalises_pixel_areas() {
    let yaml = "version: 0.18\nobjects:\n  filters:\n    person:\n      min_score: 0.7\ncameras:\n  main:\n    enabled: true\n    detect: {width: 3840, height: 2160, fps: 5}\n    objects:\n      filters:\n        person:\n          min_area: 22932\n    ffmpeg:\n      inputs:\n        - path: rtsp://10.0.0.1:554/main\n          roles: [record]\n";
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let camera = report.config.cameras.get("main").expect("camera");
    let min_area = camera
        .objects
        .filters
        .get("person")
        .expect("filter")
        .min_area;
    assert!(
        min_area.is_some_and(|v| (v - 22_932. / (3840. * 2160.)).abs() < 1e-6),
        "pixel min_area normalises against the detect frame"
    );
    // Camera min_area merges over the global min_score without touching it.
    let effective = report
        .config
        .effective_camera_state(&CameraId::new("main").expect("id"))
        .expect("state");
    assert_eq!(
        effective
            .objects
            .filters
            .get("person")
            .expect("filter")
            .min_score,
        Some(0.7)
    );
    // min_score set directly must not report a threshold mapping.
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|d| d.path.ends_with(".threshold")),
        "min_score without threshold emits no threshold diagnostic"
    );
}
// @REQ-TRK-002
#[test]
fn pixel_area_of_exactly_one_is_pixels_not_a_fraction() {
    let yaml = "cameras:\n  main:\n    enabled: true\n    detect: {width: 1280, height: 720}\n    objects:\n      filters:\n        person:\n          min_area: 1\n          max_area: 921600\n    ffmpeg:\n      inputs:\n        - path: rtsp://10.0.0.1:554/main\n          roles: [record]\n";
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let filter = report
        .config
        .cameras
        .get("main")
        .expect("camera")
        .objects
        .filters
        .get("person")
        .expect("filter");
    assert!(
        filter
            .min_area
            .is_some_and(|v| (v - 1. / (1280. * 720.)).abs() < 1e-9),
        "min_area of 1 means one pixel, not the whole frame"
    );
    assert!(
        filter.max_area.is_some_and(|v| (v - 1.0).abs() < 1e-9),
        "the full frame normalises to 1.0"
    );
}
// @REQ-TRK-002
#[test]
fn frigate_import_maps_threshold_to_min_score_and_warns_on_unnormalisable_pixels() {
    let yaml = "cameras:\n  main:\n    enabled: true\n    objects:\n      filters:\n        person:\n          threshold: 0.65\n          min_area: 20000\n    ffmpeg:\n      inputs:\n        - path: rtsp://10.0.0.1:554/main\n          roles: [record]\n";
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let filter = report
        .config
        .cameras
        .get("main")
        .expect("camera")
        .objects
        .filters
        .get("person")
        .expect("filter");
    assert_eq!(
        filter.min_score,
        Some(0.65),
        "threshold becomes the score floor"
    );
    assert!(
        filter.min_area.is_none(),
        "pixel bounds without detect dimensions are dropped"
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.path.ends_with("min_area"))
    );
}
// @REQ-TRK-002
#[test]
fn native_config_unknown_filter_keys_are_rejected_not_ignored() {
    for fragment in [
        "objects: {filters: {person: {min_height: 20}}}",
        "objects: {filters: {person: {threshold: 0.5}}}",
    ] {
        let yaml = format!("{fragment}\ncameras:\n  door: {{enabled: false, {STREAM}}}\n");
        assert!(
            effective(&yaml).is_err(),
            "unknown native filter fields must fail: {fragment}"
        );
    }
}

// Frigate normalises a pixel floor against each camera's own detect frame, so an
// inherited global floor means different pixels on a smaller camera. A camera that
// overrides only fps still inherits the global dimensions.
// @REQ-TRK-002
#[test]
fn inherited_pixel_bounds_are_resolved_against_each_camera_frame() {
    let yaml = r#"
detect: {width: 1280, height: 720}
objects:
  filters:
    person: {min_area: 9216, max_area: 18432}
cameras:
  main: {enabled: false}
  door: {enabled: false, detect: {width: 640, height: 360}}
  yard: {enabled: false, detect: {fps: 10}}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let floor = |cam: &str| {
        report
            .config
            .effective_camera_state(&CameraId::new(cam).expect("id"))
            .expect("camera")
            .objects
            .filters
            .get("person")
            .expect("filter")
            .min_area
            .expect("floor")
    };
    assert!((floor("main") - 0.01).abs() < 1e-9);
    assert!((floor("door") - 0.04).abs() < 1e-9);
    assert!((floor("yard") - 0.01).abs() < 1e-9);
    assert!(
        report
            .diagnostics
            .iter()
            .all(|d| d.severity != DiagnosticSeverity::Warning),
        "every camera here can resolve a frame, so nothing should warn"
    );
}

// @REQ-TRK-002
#[test]
fn a_camera_frame_alone_resolves_an_inherited_pixel_floor() {
    let yaml = r#"
objects:
  filters:
    person: {min_area: 9216}
cameras:
  main: {enabled: false, detect: {width: 1920, height: 1080}}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let floor = report
        .config
        .effective_camera_state(&CameraId::new("main").expect("id"))
        .expect("camera")
        .objects
        .filters
        .get("person")
        .expect("filter")
        .min_area
        .expect("floor");
    assert!((floor - 9216.0 / (1920.0 * 1080.0)).abs() < 1e-9);
}

// Frigate ratios are pixel width over pixel height; Corvette ratios are the two
// independently normalised axes, so a Frigate square is 0.5625 on a 1280x720 frame.
// @REQ-TRK-002
#[test]
fn imported_ratio_bounds_are_converted_to_normalised_axes() {
    let yaml = r#"
detect: {width: 1280, height: 720}
objects:
  filters:
    person: {min_ratio: 0.9, max_ratio: 1.1}
cameras:
  main: {enabled: false}
  tall: {enabled: false, detect: {width: 720, height: 1280}}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let bounds = |cam: &str| {
        let state = report
            .config
            .effective_camera_state(&CameraId::new(cam).expect("id"))
            .expect("camera");
        let f = state.objects.filters.get("person").expect("filter");
        (f.min_ratio, f.max_ratio)
    };
    let (lo, hi) = bounds("main");
    assert!((lo.expect("min ratio") - 0.9 * 720.0 / 1280.0).abs() < 1e-9);
    assert!((hi.expect("max ratio") - 1.1 * 720.0 / 1280.0).abs() < 1e-9);
    let (lo, hi) = bounds("tall");
    assert!((lo.expect("min ratio") - 0.9 * 1280.0 / 720.0).abs() < 1e-9);
    assert!((hi.expect("max ratio") - 1.1 * 1280.0 / 720.0).abs() < 1e-9);

    let bound = report
        .config
        .effective_camera_state(&CameraId::new("main").expect("id"))
        .expect("camera")
        .tracker_filter("person")
        .expect("bound");
    // A 100x100 pixel box on a 1280x720 frame is 0.078 wide and 0.139 tall in
    // normalised axes, so its ratio here is 0.5625, not Frigate's 1.0.
    let square_in_pixels = Detection {
        bbox: BoundingBox::new(0.1, 0.1, 0.178125, 0.238889).expect("bbox"),
        class_id: 0,
        label: "person",
        confidence: 0.9,
    };
    let square_in_axes = Detection {
        bbox: BoundingBox::new(0.1, 0.1, 0.2, 0.2).expect("bbox"),
        class_id: 0,
        label: "person",
        confidence: 0.9,
    };
    let mut tracker = Tracker::new(3, 2, bound).expect("tracker");
    tracker.tick(&[square_in_pixels, square_in_axes]);
    assert_eq!(
        tracker.active().len(),
        1,
        "the Frigate square is admitted, the axis-square is not"
    );
}

// Frigate's `min_score` gates a single frame and `threshold` confirms the track.
// The tracker has one floor, so `threshold` wins and the unused gate is reported.
// @REQ-TRK-002
#[test]
fn threshold_wins_over_min_score_and_the_single_frame_gate_is_reported() {
    let yaml = r#"
detect: {width: 1280, height: 720}
objects:
  filters:
    person: {min_score: 0.5, threshold: 0.8}
cameras:
  main: {enabled: false}
  door:
    enabled: false
    objects:
      filters:
        person: {min_score: 0.9}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let floor = |cam: &str| {
        report
            .config
            .effective_camera_state(&CameraId::new(cam).expect("id"))
            .expect("camera")
            .objects
            .filters
            .get("person")
            .expect("filter")
            .min_score
            .expect("floor")
    };
    assert!((floor("main") - 0.8).abs() < 1e-9);
    assert!(
        (floor("door") - 0.8).abs() < 1e-9,
        "threshold survives the merge"
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning && d.path.ends_with("min_score")),
        "the dropped single-frame gate needs a diagnostic"
    );
}

// @REQ-TRK-002
#[test]
fn a_min_score_alone_is_reported_as_a_promotion_floor_not_a_frame_gate() {
    let yaml = r#"
detect: {width: 1280, height: 720}
objects:
  filters:
    person: {min_score: 0.7}
cameras:
  main: {enabled: false}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning && d.path.ends_with("min_score")),
        "mapping a frame gate onto the tracker floor is a reinterpretation, not a copy"
    );
}

// The global scope keeps only what is frame independent: the score floor and any
// area already given as a fraction. A camera with no filters of its own inherits
// exactly those.
// @REQ-TRK-002
#[test]
fn a_global_fraction_and_score_floor_survive_without_a_frame() {
    let yaml = r#"
objects:
  filters:
    person: {min_area: 0.01, min_score: 0.6}
cameras:
  main: {enabled: false}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let state = report
        .config
        .effective_camera_state(&CameraId::new("main").expect("id"))
        .expect("camera");
    assert!((state.objects.filters["person"].min_area.expect("floor") - 0.01).abs() < 1e-9);
    assert!((state.objects.filters["person"].min_score.expect("floor") - 0.6).abs() < 1e-9);
}

// A ratio bound has no meaning without the frame it was measured on, so an
// unresolvable frame drops it and says so.
// @REQ-TRK-002
#[test]
fn ratio_bounds_without_a_frame_are_dropped_with_a_warning() {
    let yaml = r#"
objects:
  filters:
    person: {min_ratio: 0.9, max_ratio: 1.1}
cameras:
  main: {enabled: false}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning && d.path.ends_with("min_ratio")),
        "an untranslatable ratio bound must be reported, not copied"
    );
    let state = report
        .config
        .effective_camera_state(&CameraId::new("main").expect("id"))
        .expect("camera");
    assert!(state.objects.filters["person"].min_ratio.is_none());
    assert!(state.objects.filters["person"].max_ratio.is_none());
}

// A frame axis of zero scales every bound to zero. The frame is unresolvable,
// not degenerate, so the bounds are dropped and reported.
// @REQ-TRK-002
#[test]
fn a_zero_axis_frame_is_unresolved_not_degenerate() {
    for yaml in [
        r#"
detect: {width: 640, height: 0}
objects:
  filters:
    person: {max_ratio: 2, min_area: 100}
cameras:
  door: {enabled: false}
"#,
        r#"
detect: {width: 1280, height: 720}
objects:
  filters:
    person: {max_ratio: 2, min_area: 100}
cameras:
  door: {enabled: false, detect: {width: 0, height: 720}}
"#,
    ] {
        let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
        let state = report
            .config
            .effective_camera_state(&CameraId::new("door").expect("id"))
            .expect("camera");
        let f = &state.objects.filters["person"];
        assert!(
            f.max_ratio.is_none(),
            "a zero axis cannot scale a ratio bound"
        );
        assert!(
            f.min_area.is_none(),
            "a zero axis cannot scale a pixel area"
        );
        assert!(
            report.diagnostics.iter().any(|d| {
                d.severity == DiagnosticSeverity::Warning && d.path.ends_with("max_ratio")
            }),
            "the unresolvable frame must be reported for this camera"
        );
        let mut tracker =
            Tracker::new(3, 2, state.tracker_filter("person").expect("bound")).expect("tracker");
        tracker.tick(&[person(0.5, 0.9, 0.1)]);
        assert!(
            !tracker.active().is_empty(),
            "an unresolvable bound must not admit nothing"
        );
    }
}

// Frigate's raw merge replaces the global bound with the camera's pixel bound.
// When that pixel bound cannot be normalised, the global fraction must not come
// back through the merge; a sibling camera with no override keeps it.
// @REQ-TRK-002
#[test]
fn a_superseded_unresolvable_bound_does_not_restore_the_global_fraction() {
    let yaml = r#"
objects:
  filters:
    person: {min_area: 0.1}
cameras:
  door:
    enabled: false
    objects:
      filters:
        person: {min_area: 200}
  hall: {enabled: false}
"#;
    let report = import_frigate_yaml(yaml, HardwareTier::Balanced).expect("import");
    let floor = |cam: &str| {
        report
            .config
            .effective_camera_state(&CameraId::new(cam).expect("id"))
            .expect("camera")
            .objects
            .filters
            .get("person")
            .expect("filter")
            .min_area
    };
    assert!(
        floor("door").is_none(),
        "the camera replaced the global fraction with an unresolvable pixel bound"
    );
    assert!(
        (floor("hall").expect("inherited floor") - 0.1).abs() < 1e-9,
        "a camera with no override still inherits the global fraction"
    );
}

// A rejected label is quoted into the CLI, so control characters and very long
// keys must not be echoed raw.
// @REQ-TRK-002
#[test]
fn a_rejected_label_is_rendered_bounded_in_the_error() {
    let long = "x".repeat(129);
    let long_key = format!("objects: {{filters: {{\"{long}\": {{min_area: 0.1}}}}}}");
    // Each arm of the escape match needs its own case: a control character that
    // is not a line break still reaches the terminal unescaped if the general
    // arm is dropped.
    let cases = [
        ("objects: {filters: {\"a\\nb\": {min_area: 0.1}}}", "a\\nb"),
        ("objects: {filters: {\"a\\rb\": {min_area: 0.1}}}", "a\\rb"),
        ("objects: {filters: {\"a\\tb\": {min_area: 0.1}}}", "a\\tb"),
        (
            "objects: {filters: {\"a\\u0001b\": {min_area: 0.1}}}",
            "a\\x01b",
        ),
        (long_key.as_str(), "…"),
    ];
    for (fragment, expected) in cases {
        let yaml = format!("{fragment}\ncameras:\n  door: {{enabled: false, {STREAM}}}\n");
        let err = match effective(&yaml) {
            Ok(_) => panic!("a rejected label must not import"),
            Err(e) => e,
        };
        let rendered = err.to_string();
        assert!(
            !rendered.contains(char::is_control),
            "the rendered error must not carry a raw control character: {rendered}"
        );
        assert!(
            rendered.contains(expected),
            "the rendered error must show the bounded label: {rendered}"
        );
    }
}

// Exactly 32 characters is the boundary, not a reason to add an ellipsis.
// @REQ-TRK-002
#[test]
fn a_label_at_the_bounding_limit_does_not_gain_an_ellipsis() {
    let label = "x".repeat(32);
    let yaml = format!(
        "objects:\n  filters:\n    \"{label}\": {{min_area: 2, max_area: 1}}\ncameras:\n  door: {{enabled: false, {STREAM}}}\n"
    );
    let err = effective(&yaml).expect_err("inverted bounds must be rejected");
    let rendered = err.to_string();
    assert!(
        rendered.contains(&label),
        "the bounded label must remain readable: {rendered}"
    );
    assert!(
        !rendered.contains('…'),
        "a label at the limit must not gain an ellipsis: {rendered}"
    );
}

// Filter labels get the same bound the tracker and the zone/mask labels use, so
// a label cannot reach a diagnostic path or the tracker unbounded.
// @REQ-TRK-002
#[test]
fn filter_labels_are_bounded_and_rejected_when_unusable() {
    let long = "x".repeat(129);
    for fragment in [
        "objects: {filters: {'': {min_area: 0.1}}}",
        "objects: {filters: {\"a\\nb\": {min_area: 0.1}}}",
        format!("objects: {{filters: {{\"{long}\": {{min_area: 0.1}}}}}}").as_str(),
    ] {
        let yaml = format!(
            "{fragment}
cameras:
  door: {{enabled: false, {STREAM}}}
"
        );
        let err = effective(&yaml).err();
        assert!(
            matches!(err, Some(ConfigError::InvalidObjectFilter { .. })),
            "an unusable label must be rejected, not tracked: {fragment}"
        );
    }
    let yaml = r#"
objects:
  filters:
    person: {min_area: 0.1}
cameras:
  main: {enabled: false}
"#;
    let err = import_frigate_yaml(yaml, HardwareTier::Balanced).err();
    assert!(err.is_none(), "a bounded label imports normally");
}

// A global filter with no camera to carry it is still a filter the operator
// wrote, so an unusable label must fail at import, not disappear.
// @REQ-TRK-002
#[test]
fn a_global_filter_with_no_camera_is_still_checked() {
    let yaml = "objects: {filters: {\"a\\nb\": {min_area: 0.1}}}\ncameras: {}\n";
    let err = import_frigate_yaml(yaml, HardwareTier::Balanced).err();
    assert!(
        matches!(err, Some(ConfigError::InvalidObjectFilter { .. })),
        "a global-only filter must not be dropped silently: {err:?}"
    );
}

// @REQ-CFG-001 @REQ-TRK-002
#[test]
fn imported_camera_scope_is_validated_before_filter_diagnostics() {
    for yaml_name in [r"bad\nname".to_owned(), "x".repeat(65)] {
        let yaml = format!(
            r#"cameras:
  "{yaml_name}":
    enabled: false
    objects:
      filters:
        "": {{min_area: 0.1}}
"#
        );
        let err = import_frigate_yaml(&yaml, HardwareTier::Balanced).expect_err("invalid id");
        assert!(
            matches!(err, ConfigError::Domain(_)),
            "wrong error: {err:?}"
        );
        assert!(!err.to_string().contains(char::is_control));
    }
}

// @REQ-TRK-002
#[test]
fn effective_tracker_policy_keeps_camera_overrides_separate() {
    let yaml = "objects: {filters: {person: {min_area: 0.5}}}\ncameras:\n  door: {enabled: false, objects: {filters: {person: {min_area: 0.1}}}, streams: [{url: 'rtsp://10.0.0.1:554/main', roles: [record]}]}\n  other: {enabled: false, streams: [{url: 'rtsp://10.0.0.1:554/main', roles: [record]}]}\n";
    let cfg = CorvetteConfig::from_yaml_str(yaml).expect("config");
    let door = cfg
        .effective_camera_state(&CameraId::new("door").expect("door id"))
        .expect("door");
    let other = cfg
        .effective_camera_state(&CameraId::new("other").expect("other id"))
        .expect("other");
    let mut door_tracker = door.tracker_policy(4, 2).expect("door policy").build();
    let mut other_tracker = other.tracker_policy(4, 2).expect("other policy").build();
    let detection = person(0.5, 0.9, 0.25);
    door_tracker.tick(&[detection]);
    other_tracker.tick(&[detection]);
    assert_eq!(door_tracker.active().len(), 1);
    assert!(other_tracker.active().is_empty());
}
