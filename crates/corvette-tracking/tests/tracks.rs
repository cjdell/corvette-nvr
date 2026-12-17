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
