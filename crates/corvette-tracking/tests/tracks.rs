#![allow(clippy::expect_used)]
use corvette_domain::BoundingBox;
use corvette_tracking::{Detection, Filter, Tracker};

fn person(x: f32, score: f32) -> Detection<'static> {
    Detection {
        bbox: BoundingBox::new(x, 0.25, x + 0.125, 0.5).expect("box"),
        class_id: 0,
        label: "person",
        confidence: score,
    }
}
fn tracker(limit: usize) -> Tracker {
    let filter = Filter::new(0.01..=0.5, 0.3..=2.5, 0.7).expect("bounds");
    Tracker::new(limit, 2, filter).expect("capacity")
}
// @REQ-TRK-001
#[test]
fn prediction_bridges_two_misses_then_emits_one_gone() {
    let mut t = tracker(1);
    for x in [0., 0.125, 0.25] {
        t.tick(&[person(x, 1.)]);
    }
    for _ in 0..2 {
        assert!(t.tick(&[]).is_empty());
    }
    t.tick(&[person(0.625, 1.)]);
    let track = &t.active()[0];
    assert_eq!(track.id(), 1);
    assert_eq!(
        track.path().collect::<Vec<_>>(),
        [
            (0.0625, 0.5),
            (0.15625, 0.5),
            (0.2890625, 0.5),
            (0.669_921_9, 0.5)
        ]
    );
    for _ in 0..2 {
        assert!(t.tick(&[]).is_empty());
    }
    let gone = t.tick(&[]);
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].id(), 1);
    assert!(t.active().is_empty());
    assert!(t.tick(&[]).is_empty());
}
// @REQ-TRK-001
#[test]
fn same_class_crossing_ignores_input_order() {
    let mut t = tracker(3);
    for (a, b) in [
        (0.125, 0.75),
        (0.25, 0.625),
        (0.375, 0.5),
        (0.5, 0.375),
        (0.625, 0.25),
    ] {
        let (a, b) = (person(a, 1.), person(b, 1.));
        t.tick(&if a.bbox.bottom_centre().0 < 0.5 {
            [a, b]
        } else {
            [b, a]
        });
        assert_eq!(t.active().len(), 2);
        assert_eq!(t.active()[0].bbox(), a.bbox);
        assert_eq!(t.active()[1].bbox(), b.bbox);
    }
}
// @REQ-TRK-002
#[test]
fn tentative_until_median_reaches_floor() {
    let mut t = tracker(2);
    for (s, median, confirmed) in [
        (0.3, 0.3, false),
        (0.9, 0.6, false),
        (0.7, 0.7, true),
        (0.1, 0.5, true),
        (0.2, 0.3, true),
        (1., 0.7, true),
    ] {
        t.tick(&[person(0., s)]);
        let a = &t.active()[0];
        assert_eq!(a.id(), 1);
        assert_eq!(a.score(), median);
        assert_eq!(a.confirmed(), confirmed);
    }
}

// @REQ-TRK-001
#[test]
fn class_isolation_reuse_and_history_bounds() {
    let mut t = tracker(2);
    let a = person(0., 0.9);
    let b = Detection {
        class_id: 42,
        label: "car",
        ..a
    };
    t.tick(&[a, b, person(0.75, 0.8)]);
    assert_eq!(t.active().len(), 2);
    for _ in 0..2 {
        t.tick(&[b]);
    }
    let gone = t.tick(&[b, person(0.75, 0.8)]);
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].id(), 1);
    assert_eq!(t.active()[0].class_id(), 42);
    assert_eq!(t.active()[0].id(), 2);
    assert_eq!(t.active()[1].id(), 3);
    for _ in 0..33 {
        t.tick(&[b]);
    }
    let path = t.active()[0].path().collect::<Vec<_>>();
    assert_eq!(path, [(0.0625, 0.5); 32]);
}
// @REQ-TRK-001
#[test]
fn prediction_gate_is_inclusive_and_overlap_breaks_distance_tie() {
    let mut t = tracker(4);
    let a = person(0.25, 1.);
    t.tick(&[a]);
    let wide = Detection {
        bbox: BoundingBox::new(0.1875, 0.25, 0.4375, 0.5).expect("wide"),
        ..a
    };
    t.tick(&[wide, a]);
    assert_eq!(t.active().len(), 2);
    assert_eq!(t.active()[0].bbox(), a.bbox);
    assert_eq!(t.active()[1].bbox(), wide.bbox);
    for (x, n) in [(0.4375, 1), (0.4376, 2)] {
        let mut t = tracker(2);
        t.tick(&[a]);
        t.tick(&[person(x, 1.)]);
        assert_eq!(t.active().len(), n);
    }
    let mut t = tracker(2);
    t.tick(&[a]);
    let down = Detection {
        bbox: BoundingBox::new(0.25, 0.625, 0.375, 0.875).expect("down"),
        ..a
    };
    t.tick(&[down]);
    assert_eq!(t.active().len(), 1);
    assert_eq!(t.active()[0].path().last(), Some((0.3125, 0.78125)));
}
// @REQ-TRK-002
#[test]
fn geometry_and_confidence_are_checked_before_association() {
    let mut t = tracker(8);
    let a = person(0., 0.8);
    for (w, h) in [(0.08, 0.08), (0.75, 0.75), (0.125, 0.5), (0.75, 0.25)] {
        t.tick(&[Detection {
            bbox: BoundingBox::new(0., 0., w, h).expect("box"),
            ..a
        }]);
        assert!(t.active().is_empty());
    }
    for score in [-0.1, 1.01, f32::NAN, f32::INFINITY] {
        t.tick(&[person(0., score)]);
        assert!(t.active().is_empty());
    }
    t.tick(&[a]);
    assert!(t.active()[0].confirmed());
    for _ in 0..3 {
        t.tick(&[person(0., f32::NAN)]);
    }
    assert!(t.active().is_empty());
}
// @REQ-TRK-002
#[test]
fn invalid_bounds_are_rejected_at_construction() {
    let unit = 0.0..=1.;
    for f in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 1.01] {
        assert!(Filter::new(unit.clone(), unit.clone(), f).is_err());
        assert!(Filter::new(f..=f, unit.clone(), 1.).is_err());
    }
    for r in [
        f32::NAN..=1.,
        0.0..=f32::NAN,
        0.0..=f32::INFINITY,
        -0.01..=0.1,
        2.5..=0.1,
    ] {
        assert!(Filter::new(unit.clone(), r, 0.).is_err());
    }
    for limit in [0, 1, 256, 257, usize::MAX] {
        let f = Filter::new(unit.clone(), 0.0..=f32::MAX, 0.).expect("inclusive");
        assert_eq!(Tracker::new(limit, 0, f).is_ok(), matches!(limit, 1 | 256));
    }
}
// @REQ-TRK-002
#[test]
fn deserialization_cannot_bypass_geometry_validation() {
    for left in [-0.1, 0.125, 0.5] {
        let raw = serde_json::json!({"left":left,"top":0.,"right":0.5,"bottom":0.5});
        assert_eq!(
            serde_json::from_value::<BoundingBox>(raw).is_ok(),
            left == 0.125
        );
    }
}

fn configured(zones: &str, stationary: &str) -> Tracker {
    let filter = Filter::new(0.0..=1., 0.0..=5., 0.7).expect("bounds");
    Tracker::configured(
        4,
        2,
        filter,
        serde_json::from_str(zones).expect("zones"),
        serde_json::from_str(stationary).expect("policy"),
    )
    .expect("tracker")
}
// @REQ-MOT-003
#[test]
fn only_consecutive_confirmed_bottom_centres_enter_once_per_visit() {
    let mut t = configured(
        r#"{"front_walkway":{"points":[[0.125,0.5],[0.25,0.5],[0.25,1],[0.125,1]],"objects":["person"],"inertia":3},"garage":{"points":[[0,0],[1,0],[1,1],[0,1]],"objects":["car"]}}"#,
        "null",
    );
    let inside = person(0.0625, 1.);
    let edge = person(0.1875, 1.);
    for (row, entered, in_zone) in [
        (Some(inside), false, false),
        (Some(inside), false, false),
        (Some(edge), false, false),
        (Some(inside), false, false),
        (None, false, false),
        (Some(inside), false, false),
        (Some(inside), false, false),
        (Some(inside), true, true),
        (Some(inside), false, true),
        (Some(edge), false, false),
        (Some(inside), false, false),
        (Some(inside), false, false),
        (Some(inside), true, true),
    ] {
        t.tick(row.as_slice());
        let track = &t.active()[0];
        assert_eq!(track.id(), 1);
        let mut visits = t.visits(track);
        let (name, v) = visits.next().expect("walk");
        assert_eq!(name, "front_walkway");
        assert_eq!((v.entered, v.inside, v.kmh), (entered, in_zone, None));
        let (_, v) = visits.next().expect("garage");
        assert!(!v.inside);
    }
}
// @REQ-MOT-003
#[test]
fn trapezoid_maps_to_metres_and_uses_media_time() {
    let mut t = configured(
        r#"{"road":{"points":[[0.25,0],[0.75,0],[1,1],[0,1]],"metres":[9,12]}}"#,
        "null",
    );
    // At y=.5 the width is .75. Moving .125 covers 1.5 metres.
    for (pts, x, speed) in [
        (100, 0.375, None),
        (250100, 0.5, Some(21.6)),
        (250100, 0.5, None),
        (1, 0.375, None),
        (500001, 0.5, Some(10.8)),
    ] {
        t.tick_at(
            pts,
            &[Detection {
                label: "car",
                ..person(x, 1.)
            }],
        );
        let (_, v) = t.visits(&t.active()[0]).next().expect("road");
        assert!(v.inside);
        assert_eq!(
            v.kmh.map(|x| (x * 1e6).round()),
            speed.map(|x: f64| (x * 1e6).round())
        );
    }
}
const PARK: &str = r#"{"threshold":3,"interval":3,"max_frames":4}"#;
// @REQ-TRK-003
#[test]
fn parked_tracks_skip_crops_without_retriggering_and_expire_on_missed_checks() {
    let mut t = configured("{}", PARK);
    let car = Detection {
        label: "car",
        ..person(0.125, 1.)
    };
    for i in 1..=3 {
        t.tick(&[car]);
        let a = &t.active()[0];
        assert_eq!(a.stationary(), i == 3);
        assert_eq!(a.became_stationary(), i == 3);
    }
    for _ in 0..2 {
        assert!(t.tick(&[]).is_empty());
        let a = &t.active()[0];
        assert!(a.stationary());
        assert!(!a.became_stationary());
    }
    t.tick(&[car]);
    assert!(!t.active()[0].became_stationary());
    for _ in 0..3 {
        assert!(t.tick(&[]).is_empty());
    }
    assert_eq!(t.tick(&[])[0].id(), 1);
    assert!(t.tick(&[]).is_empty());
}

// @REQ-MOT-003 @REQ-TRK-003
#[test]
fn stationary_does_not_interrupt_pending_inertia_or_replay_entry_on_quiet_frames() {
    let mut t = configured(
        r#"{"lane":{"points":[[0,0],[1,0],[1,1],[0,1]],"metres":[1,1],"inertia":3}}"#,
        r#"{"threshold":1,"interval":4,"max_frames":2}"#,
    );
    let d = person(0.25, 1.);
    for i in 1..=3 {
        t.tick_at(i, &[d]);
        assert!(t.active()[0].stationary());
        assert_eq!(
            t.visits(&t.active()[0]).next().expect("lane").1.entered,
            i == 3
        );
        assert_eq!(t.requested(|_| false).count(), usize::from(i != 3));
    }
    t.tick_at(4, &[]);
    let (_, v) = t.visits(&t.active()[0]).next().expect("lane");
    assert_eq!((v.entered, v.inside, v.kmh), (false, true, None));
    assert_eq!(t.requested(|_| false).count(), 1);
    assert_eq!(t.tick_at(5, &[]).len(), 1);
}
// @REQ-TRK-003
#[test]
fn misses_and_cumulative_drift_break_streak_but_exact_eighty_percent_overlap_counts() {
    let mut t = configured("{}", PARK);
    let at = |l: f32| Detection {
        bbox: BoundingBox::new(l, 0., l + 9. / 32., 0.5).expect("box"),
        ..person(0., 1.)
    };
    let a = at(0.);
    let b = at(1. / 32.);
    let c = at(2. / 32.);
    assert_eq!(a.bbox.iou(&b.bbox), 0.8);
    t.tick(&[a]);
    t.tick(&[a]);
    t.tick(&[]);
    for (d, parked) in [
        (a, false),
        (b, false),
        (b, true),
        (c, false),
        (c, false),
        (c, true),
    ] {
        t.tick(&[d]);
        assert_eq!(t.active()[0].stationary(), parked);
        assert_eq!(t.active()[0].id(), 1);
    }
}
// @REQ-MOT-003
#[test]
fn speed_accounts_for_perspective_depth() {
    let mut t = configured(
        r#"{"road":{"points":[[0.25,0],[0.75,0],[1,1],[0,1]],"metres":[9,12]}}"#,
        "null",
    );
    // Along centre line: y=.25 maps to 4.8 m; y=.5 maps to 8 m.
    for (i, y) in [0.25, 0.5].into_iter().enumerate() {
        let d = Detection {
            bbox: BoundingBox::new(0.25, 0., 0.75, y).expect("box"),
            ..person(0., 1.)
        };
        t.tick_at(i as i64 * 1_000_000, &[d]);
    }
    let speed = t
        .visits(&t.active()[0])
        .next()
        .expect("road")
        .1
        .kmh
        .expect("speed");
    assert!((speed - 11.52).abs() < 1e-8);
}

fn session() -> corvette_tracking::Lifecycle {
    corvette_tracking::Lifecycle::new(corvette_domain::CameraId::new("door").expect("camera"), 10)
        .expect("session")
}

// @REQ-TRK-004
#[test]
fn only_confirmed_tracks_emit_and_stationary_is_a_pulse() {
    use corvette_domain::Transition::*;
    let mut life = session();
    let mut t = configured(r#"{"yard":{"points":[[0,0],[1,0],[1,1],[0,1]]}}"#, PARK);
    for (pts, score) in [(1, 0.3), (2, 0.9)] {
        assert!(life.tick(&mut t, pts, &[person(0., score)]).is_empty());
    }
    let first = life.tick(&mut t, 3, &[person(0., 0.8)]);
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].transition, Visible);
    assert_eq!(
        first[1].transition,
        EnteredZone {
            zone: "yard".into()
        }
    );
    assert_eq!(first[0].score, 0.8);
    assert!(life.tick(&mut t, 4, &[person(0., 1.)]).is_empty());
    let parked = life.tick(&mut t, 5, &[person(0., 1.)]);
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].transition, Stationary);
    assert_eq!(parked[0].time_us, 15);
    assert_eq!(parked[0].id, first[0].id);
    assert!(life.tick(&mut t, 6, &[]).is_empty());
    let end = life.finish(99);
    assert_eq!(end.len(), 1);
    assert_eq!(end[0].transition, Gone);
    assert_eq!(end[0].time_us, 99);
    assert_eq!(end[0].score, 0.9);
}

// @REQ-TRK-004
#[test]
fn enrichment_follows_the_right_object_and_rejects_late_or_repeated_labels() {
    use corvette_domain::Transition::*;
    let mut life = session();
    let mut t = tracker(2);
    let a = person(0., 1.);
    let car = Detection {
        class_id: 1,
        label: "blue car",
        confidence: 0.8,
        ..a
    };
    let first = life.tick(&mut t, 0, &[a, car]);
    let id = &first[1].id;
    assert_ne!(first[0].id, *id);
    assert_eq!(first[1].label, "blue car");
    for invalid in ["", "\n", &"x".repeat(129)] {
        assert!(life.attribute(id, 20, invalid).is_none());
    }
    for name in ["one", "two"] {
        let e = life.attribute(id, 20, name).expect("change");
        assert_eq!(
            e.transition,
            Attribute {
                sub_label: name.into()
            }
        );
        assert_eq!(e.id, *id);
        assert_eq!(e.score, 0.8);
        assert!(life.attribute(id, 21, name).is_none());
    }
    for pts in 12..14 {
        assert!(life.tick(&mut t, pts, &[a]).is_empty());
    }
    let replacement = life.tick(&mut t, 14, &[a, person(0.75, 1.)]);
    assert_eq!(replacement.len(), 2);
    assert_eq!(replacement[0].transition, Gone);
    assert_eq!(replacement[0].id, *id);
    assert_eq!(replacement[1].transition, Visible);
    assert_ne!(replacement[1].id, *id);
    assert!(life.attribute(id, 25, "late").is_none());
    let mut restarted = session();
    let fresh = restarted.tick(&mut tracker(2), 0, &[a, car]);
    assert_ne!(fresh[1].id, *id);
    assert!(restarted.attribute(id, 26, "old").is_none());
}

// @REQ-TRK-004
#[test]
fn no_orphan_events_for_tentative_or_malformed_detections() {
    for row in [
        person(0., 0.1),
        Detection {
            label: "bad\0",
            ..person(0., 1.)
        },
    ] {
        let mut life = session();
        let mut t = tracker(2);
        assert!(life.tick(&mut t, 0, &[row]).is_empty());
        for pts in 1..=3 {
            assert!(life.tick(&mut t, pts, &[]).is_empty());
        }
        assert!(life.finish(15).is_empty());
    }
}

// @REQ-TRK-002
#[test]
fn per_label_bounds_and_promotion_floors_are_independent() {
    use corvette_tracking::{TrackerPolicy, Zones};
    use std::collections::BTreeMap;

    let default = Filter::new(0.0..=1.0, 0.0..=f32::MAX, 0.5).expect("default");
    let mut filters = BTreeMap::new();
    filters.insert(
        "person".to_owned(),
        Filter::new(0.2..=1.0, 0.0..=f32::MAX, 0.8).expect("person"),
    );
    filters.insert(
        "car".to_owned(),
        Filter::new(0.1..=0.4, 0.0..=f32::MAX, 0.6).expect("car"),
    );
    let policy =
        TrackerPolicy::new(8, 2, default, filters, Zones::default(), None).expect("policy");
    let mut t = policy.build();
    let large = |label: &'static str, class_id: usize, score: f32| -> Detection<'static> {
        Detection {
            bbox: BoundingBox::new(0., 0., 0.5, 0.5).expect("large box"),
            class_id,
            label,
            confidence: score,
        }
    };
    let small_person = person(0., 0.9);
    t.tick(&[small_person, large("car", 1, 0.9), large("person", 0, 0.3)]);
    assert_eq!(t.active().len(), 2, "the rejected box seeds no track");
    let person_track = t
        .active()
        .iter()
        .find(|track| track.class_id() == 0)
        .expect("person track");
    assert!(!person_track.confirmed());
    assert_eq!(person_track.score(), 0.3);
    let id = person_track.id();

    t.tick(&[large("person", 0, 0.9)]);
    let track = t
        .active()
        .iter()
        .find(|track| track.id() == id)
        .expect("same person track");
    assert!(
        !track.confirmed(),
        "the two-score median is below the floor"
    );
    t.tick(&[large("person", 0, 0.9)]);
    let track = t
        .active()
        .iter()
        .find(|track| track.id() == id)
        .expect("same person track");
    assert!(
        track.confirmed(),
        "only the person floor promotes this track"
    );
}

// @REQ-TRK-002
#[test]
fn an_unconfigured_label_uses_the_default_filter() {
    use corvette_tracking::{TrackerPolicy, Zones};
    use std::collections::BTreeMap;

    let default = Filter::new(0.0..=1.0, 0.0..=f32::MAX, 0.5).expect("default");
    let policy =
        TrackerPolicy::new(4, 2, default, BTreeMap::new(), Zones::default(), None).expect("policy");
    let mut t = policy.build();
    let dog = Detection {
        bbox: BoundingBox::new(0., 0., 0.5, 0.5).expect("box"),
        class_id: 2,
        label: "dog",
        confidence: 0.4,
    };
    t.tick(&[dog]);
    assert_eq!(t.active().len(), 1);
    assert!(!t.active()[0].confirmed());
    t.tick(&[Detection {
        confidence: 0.9,
        ..dog
    }]);
    assert!(t.active()[0].confirmed());
}
