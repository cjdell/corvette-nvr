//! @REQ-FND-005 — offline motion and tracking; full-pipeline budgets follow separately.
use corvette_domain::BoundingBox;
use corvette_tracking::{Detection, Detector, Filter, Motion, Tracker};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;

fn motion(c: &mut Criterion) {
    let reference = vec![16; 640 * 360];
    let mut moving = reference.clone();
    moving[25_600..25_664].fill(200);
    for (name, mut detector) in [
        ("scalar", Detector::scalar()),
        ("native", Detector::default()),
    ] {
        c.bench_function(&format!("motion/{name}/640x360"), |b| {
            b.iter(|| {
                let boxes = detector.compare(
                    black_box(&reference),
                    black_box(&moving),
                    640,
                    360,
                    Motion::default(),
                );
                assert_eq!(black_box(boxes).map(<[_]>::len), Some(1));
            })
        });
    }
}
#[allow(clippy::expect_used)]
fn tracking(c: &mut Criterion) {
    let detections: [_; 16] = std::array::from_fn(|i| {
        let x = (i % 4) as f32 / 4.;
        let y = (i / 4) as f32 / 4.;
        Detection {
            class_id: 0,
            label: "person",
            confidence: 0.9,
            bbox: BoundingBox::new(x, y, x + 0.2, y + 0.2).expect("tile"),
        }
    });
    let filter = Filter::new(0.01..=0.5, 0.3..=2.5, 0.7).expect("filter");
    let mut tracker = Tracker::new(16, 2, filter).expect("capacity");
    tracker.tick(&detections);
    c.bench_function("tracking/16x16", |b| {
        b.iter(|| {
            assert!(tracker.tick(black_box(&detections)).is_empty());
            assert_eq!(black_box(tracker.active()).len(), 16);
        })
    });
}
criterion_group!(benches, motion, tracking);
criterion_main!(benches);
