#![allow(clippy::expect_used)]
use corvette_config::{ConfigError, CorvetteConfig};
use corvette_domain::{BoundingBox, CameraId};
use corvette_tracking::{Detector, Masks, Motion, Rect};

fn load(map: &str) -> Result<Masks, ConfigError> {
    let c = CorvetteConfig::from_yaml_str(&format!(
        "cameras: {{door: {{enabled: false, masks: {{{map}}}}}}}"
    ))?;
    Ok(
        c.effective_camera_state(&CameraId::new("door").expect("id"))
            .expect("door")
            .masks,
    )
}
const TREE: &str = "tree: {friendly_name: Pine, points: [[0,0],[0.5,0],[0.5,1],[0,1]]}";
// @REQ-MOT-002
#[test]
fn motion_toggle_resize_and_object_anchor_are_independent() {
    let masks = load(&format!(
        "{TREE}, bay: {{object_label: car, points: [[0.5,0.5],[1,0.5],[1,1],[0.5,1]]}}"
    ))
    .expect("masks");
    let car = BoundingBox::new(0.4, 0., 0.8, 0.6).expect("car");
    assert!(masks.rejects("car", car));
    assert!(!masks.rejects("person", car));
    assert!(!masks.rejects("car", BoundingBox::new(0., 0., 0.6, 0.9).expect("outside")));
    let policy = Motion {
        contour_area: 1,
        ..Motion::default()
    };
    for mut d in [Detector::default(), Detector::scalar()] {
        d = d.with_masks(masks.clone());
        let mut frame = [0; 66];
        frame[0] = 255;
        frame[65] = 255;
        let expected = Rect {
            left: 32,
            top: 1,
            right: 32,
            bottom: 1,
        };
        assert_eq!(
            d.compare(&[0; 66], &frame, 33, 2, policy),
            Some(&[expected][..])
        );
        assert!(!d.set_motion_mask("bay", false));
        assert!(!d.set_motion_mask("unknown", false));
        assert!(d.set_motion_mask("tree", false));
        assert_eq!(
            d.compare(&[0; 66], &frame, 33, 2, policy)
                .expect("compare")
                .len(),
            2
        );
        assert!(d.set_motion_mask("tree", true));
        assert_eq!(
            d.compare(&[0; 66], &frame, 33, 2, policy),
            Some(&[expected][..])
        );
        frame[65] = 0;
        frame[2] = 255;
        assert_eq!(d.compare(&[0; 66], &frame, 2, 33, policy), Some(&[][..]));
    }
}
// @REQ-MOT-002
#[test]
fn invalid_polygons_never_reach_analysis() {
    for points in [
        "[]",
        "[[0,0],[1,1]]",
        "[[0,0],[1,1],[0.5,0.5]]",
        "[[0,0],[0,1],[1.01,1]]",
        "[[0,0],[1,1],[0,-0.01]]",
        "[[0,0],[1,1],[0,.nan]]",
    ] {
        assert!(
            load(&format!("x: {{enabled: false, points: {points}}}")).is_err(),
            "{points}"
        );
    }
    assert!(load(&TREE.replace("tree", "bad/+")).is_err());
    assert!(load(&TREE.replace("friendly_name: Pine", "object_label: ' '")).is_err());
}

// @REQ-MOT-002
#[test]
fn named_masks_are_bounded_even_when_disabled() {
    let many = |n| {
        (0..n)
            .map(|i| TREE.replace("tree", &format!("m{i}")))
            .collect::<Vec<_>>()
            .join(",")
    };
    assert!(load(&many(32)).is_ok());
    assert!(load(&many(33)).is_err());
    let vertices = |n: usize| {
        format!(
            "disabled: {{enabled: false, points: [[0,0],[1,0],{}[0,1]]}}",
            "[1,1],".repeat(n - 3)
        )
    };
    assert!(load(&vertices(64)).is_ok());
    assert!(load(&vertices(65)).is_err());
}
// @REQ-MOT-002
#[test]
fn sloped_mask_uses_pixel_centres_and_half_open_edges_before_flash_check() {
    let masks=load("slope: {points: [[0.125,0.25],[0.875,0.25],[0.125,0.75]]}, other: {enabled: false, points: [[0,0],[1,0],[1,1],[0,1]]}").expect("triangle");
    let mut d = Detector::default().with_masks(masks);
    let policy = Motion {
        threshold: 0,
        contour_area: 1,
        lightning_threshold: 100,
    };
    // 8 x 2: centres at y=.25 (included) and .75 (excluded).
    for (width, height) in [(8, 2), (16, 8), (7, 7)] {
        let before = vec![0; width * height];
        for i in 0..before.len() {
            let x = ((i % width) as f64 + 0.5) / width as f64;
            let y = ((i / width) as f64 + 0.5) / height as f64;
            let masked = (0.25..0.75).contains(&y) && (0.125..(1.25 - 1.5 * y)).contains(&x);
            let mut after = before.clone();
            after[i] = 30;
            assert_eq!(
                d.compare(&before, &after, width, height, policy)
                    .expect("frame")
                    .is_empty(),
                masked,
                "{x},{y}"
            );
        }
    }
    let mut d = Detector::default().with_masks(load(TREE).expect("half"));
    assert_eq!(
        d.compare(
            &[0; 18],
            &[255; 18],
            9,
            2,
            Motion {
                contour_area: 1,
                ..Motion::default()
            }
        ),
        Some(
            &[Rect {
                left: 4,
                top: 0,
                right: 8,
                bottom: 1
            }][..]
        )
    );
}

const COMPAT: &str = "cameras:
  door:
    decode: true
    streams: [{url: 'rtsp://192.0.2.1/video', roles: [detect]}]
    masks:
      tree: {enabled: false, points: [[0,0],[1,0],[1,1]]}
      bay: {object_label: car, points: [[0,0],[1,0],[1,1]]}
frigate_mqtt:
  ip: 10.2.1.1
  port: 8883
  ca: broker.pem
  username: controller_test
  password: '0123456789abcdef'
  bindings: {door: {motion_masks: [tree], events: true}}
";

// @REQ-MOT-002 @REQ-INT-001
#[test]
fn compatibility_requires_explicit_confined_motion_grants() {
    for (old, new) in [
        ("[tree]", "[bay]"),
        ("[tree]", "[other]"),
        ("[tree]", "['+']"),
        ("[tree], events: true", "[], events: false"),
        ("decode: true", "decode: false"),
        ("{door: {motion_masks", "{unknown: {motion_masks"),
        ("broker.pem", "../outside"),
        ("10.2.1.1", "8.8.8.8"),
        ("events:", "commands:"),
        ("0123456789abcdef", "short"),
    ] {
        assert!(
            CorvetteConfig::from_yaml_str(&COMPAT.replace(old, new)).is_err(),
            "{new}"
        );
    }
    let conflict = format!(
        "{COMPAT}mqtt_privacy:{}",
        COMPAT
            .split_once("frigate_mqtt:")
            .expect("split")
            .1
            .replace("motion_masks: [tree], events: true", "key: opaque")
    );
    assert!(CorvetteConfig::from_yaml_str(&conflict).is_err());
    let cfg = CorvetteConfig::from_yaml_str(COMPAT).expect("valid grant");
    for text in [
        format!("{cfg:?}"),
        serde_json::to_string(&cfg).expect("json"),
    ] {
        assert!(text.contains("frigate_mqtt"));
        assert!(!text.contains("controller_test") && !text.contains("0123456789abcdef"));
    }
}

// @REQ-MOT-002 @REQ-INT-001
#[test]
fn one_subscribe_packet_has_a_global_grant_limit() {
    let mut cameras = String::new();
    let mut bindings = String::new();
    for n in 1..=65 {
        cameras.push_str(&format!("  c{n}:\n    decode: true\n    streams: [{{url: 'rtsp://192.0.2.1/video', roles: [detect]}}]\n    masks: {{{TREE}}}\n"));
        bindings.push_str(&format!("    c{n}: {{motion_masks: [tree]}}\n"));
        if n >= 64 {
            let broker = COMPAT
                .split_once("frigate_mqtt:")
                .expect("broker")
                .1
                .split_once("bindings:")
                .expect("bindings")
                .0;
            let yaml = format!("cameras:\n{cameras}frigate_mqtt:{broker}bindings:\n{bindings}");
            assert_eq!(CorvetteConfig::from_yaml_str(&yaml).is_ok(), n == 64);
            if n == 64 {
                let extra = yaml
                    .replace(
                        "masks: {tree:",
                        "masks: {second: {points: [[0,0],[1,0],[1,1]]}, tree:",
                    )
                    .replacen("[tree]", "[tree, second]", 1);
                assert!(CorvetteConfig::from_yaml_str(&extra).is_err());
            }
        }
    }
}

// @REQ-INT-001
#[test]
fn event_only_export_needs_no_command_grant_but_empty_binding_is_denied() {
    let yaml = COMPAT.replace("motion_masks: [tree], ", "");
    let cfg = CorvetteConfig::from_yaml_str(&yaml).expect("publish only");
    let mqtt = cfg.frigate_mqtt.expect("broker");
    let binding = mqtt.bindings.values().next().expect("camera");
    assert!(binding.events && binding.motion_masks.is_empty());
    assert!(CorvetteConfig::from_yaml_str(&yaml.replace("events: true", "events: false")).is_err());
    assert!(CorvetteConfig::from_yaml_str(&yaml.replace("decode: true", "decode: false")).is_err());
}
