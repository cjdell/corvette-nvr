//! @REQ-FND-005 — offline motion stage only; full-pipeline budgets follow separately.
use corvette_tracking::{Detector, Motion};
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
criterion_group!(benches, motion);
criterion_main!(benches);
