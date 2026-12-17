#![allow(clippy::expect_used)]
use corvette_domain::{CameraId, HardwareTier};
use corvette_inference::{BatchPolicy, regions};
use corvette_tracking::Rect;
use tokio::time::{Duration, Instant, advance};
fn rect(left: usize, top: usize, right: usize, bottom: usize) -> Rect {
    Rect {
        left,
        top,
        right,
        bottom,
    }
}
// @REQ-DET-001
#[test]
fn uhd_track_overlap_and_edge_padding() {
    let crops = regions(
        (3840, 2160),
        (1, 1),
        &[rect(0, 0, 9, 19), rect(3838, 2159, usize::MAX, usize::MAX)],
        &[rect(5, 10, 24, 15)],
    );
    assert_eq!(crops, [rect(0, 0, 24, 24), rect(3838, 2158, 3839, 2159)]);
    assert_eq!(
        regions((40, 30), (2, 1), &[], &[rect(20, 8, 21, 12)]),
        [rect(16, 8, 25, 12)]
    );
}
// @REQ-DET-001
#[tokio::test(start_paused = true)]
async fn full_deadline_and_immediate_dispatch() {
    let a = CameraId::new("a").expect("a");
    let b = CameraId::new("b").expect("b");
    for tier in [
        HardwareTier::EcoLegacy,
        HardwareTier::Balanced,
        HardwareTier::HighThroughput,
    ] {
        let cfg = BatchPolicy {
            max_batch_size: 2,
            max_wait_ms: 10,
        };
        let (tx, mut batches) = cfg.queues(tier, [a.clone(), b.clone()]).expect("config");
        let start = Instant::now();
        tx[&a].try_send(1).expect("one");
        tx[&b].try_send(2).expect("two");
        let mut first = read(&mut batches).await;
        if tier != HardwareTier::HighThroughput {
            assert_eq!(first.len(), 1);
            first.extend(read(&mut batches).await);
        }
        first.sort();
        assert_eq!(first, [(a.clone(), 1), (b.clone(), 2)]);
        assert_eq!(Instant::now(), start);
        tx[&a].try_send(3).expect("three");
        advance(Duration::from_millis(3)).await;
        assert_eq!(read(&mut batches).await, [(a.clone(), 3)]);
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(if tier == HardwareTier::HighThroughput {
                10
            } else {
                3
            })
        );
        drop(tx);
        assert!(read(&mut batches).await.is_empty());
    }
}

// @REQ-DET-001
#[test]
fn invalid_boxes_are_dropped_not_shifted_to_the_edge() {
    let point = rect(3, 4, 3, 4);
    for size in [(0, 1), (1, 0), (usize::MAX, 2304), (1, 2305)] {
        assert!(regions(size, (1, 1), &[point], &[]).is_empty());
        assert!(regions((12, 12), size, &[point], &[]).is_empty());
    }
    let invalid = [
        rect(10, 0, 20, 5),
        rect(0, 8, 9, 8),
        rect(5, 1, 4, 2),
        rect(3, 3, 9, 2),
    ];
    assert_eq!(
        regions((10, 8), (3, 2), &invalid, &[point]),
        [rect(3, 4, 4, 4)]
    );
    assert_eq!(
        regions((20, 18), (1, 2), &[rect(4, 5, 7, 7)], &[]),
        [rect(4, 3, 7, 10)]
    );
    assert_eq!(
        regions((20, 18), (1, 1), &[rect(0, 5, usize::MAX, 7)], &[]),
        [rect(0, 0, 19, 17)]
    );
}
// @REQ-DET-001
#[test]
fn single_axis_overlap_is_not_an_intersection_and_padding_can_bridge_groups() {
    let boxes = [rect(0, 0, 3, 3), rect(4, 0, 7, 3), rect(0, 4, 3, 7)];
    assert_eq!(regions((10, 10), (1, 1), &boxes, &[]), boxes);
    assert_eq!(
        regions((10, 10), (1, 1), &boxes, &[rect(3, 3, 4, 4)]),
        [rect(0, 0, 7, 7)]
    );
    assert_eq!(
        regions((10, 10), (1, 1), &boxes[1..2], &[rect(3, 0, 3, 3)]),
        [rect(3, 0, 7, 4)]
    );
}
// @REQ-DET-001
#[tokio::test(start_paused = true)]
async fn congested_camera_cannot_take_other_slots_or_extend_expired_wait() {
    let a = CameraId::new("hot").expect("a");
    let b = CameraId::new("cold").expect("b");
    for (max_batch_size, max_wait_ms) in [(0, 1), (65, 0), (1, 1001)] {
        assert!(
            BatchPolicy {
                max_batch_size,
                max_wait_ms
            }
            .queues::<u8>(HardwareTier::HighThroughput, [])
            .is_none()
        );
    }
    let cfg = BatchPolicy {
        max_batch_size: 2,
        max_wait_ms: 5,
    };
    let (tx, mut batches) = cfg
        .queues(HardwareTier::HighThroughput, [a.clone(), b.clone()])
        .expect("config");
    let (hot, cold) = tokio::join!(
        async {
            tx[&a].try_send(1).expect("first");
            tx[&a].try_send(2).expect("second");
            tx[&a].try_send(3)
        },
        async { tx[&b].try_send(4) }
    );
    assert_eq!(hot, Err(3));
    assert_eq!(cold, Ok(()));
    let mut batch = read(&mut batches).await;
    batch.sort();
    assert_eq!(batch, [(b, 4), (a.clone(), 1)]);
    tx[&a].try_send(5).expect("slot freed");
    advance(Duration::from_millis(5)).await;
    assert_eq!(read(&mut batches).await, [(a.clone(), 2)]);
    assert_eq!(read(&mut batches).await, [(a, 5)]);
}
async fn read(batches: &mut corvette_inference::Batches<i32>) -> Vec<(CameraId, i32)> {
    tokio::time::timeout(Duration::from_secs(1), batches.next_batch())
        .await
        .expect("dispatch deadline")
}

// @REQ-DET-001
#[test]
fn noisy_motion_is_bounded_without_starving_tracks() {
    let noise: Vec<_> = (0..300).map(|i| rect(i, 0, i, 0)).collect();
    let track = rect(4095, 2303, 4095, 2303);
    let crops = regions((4096, 2304), (640, 640), &noise, &[track]);
    assert_eq!(crops.len(), 257);
    assert_eq!(&crops[..256], &noise[..256]);
    assert_eq!(crops.last(), Some(&track));
}
