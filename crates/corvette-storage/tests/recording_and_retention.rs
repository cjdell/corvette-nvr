use std::fs;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use corvette_domain::{CameraId, StreamRole};
use corvette_media::{MediaCodec, VideoDimensions, parse_top_level_boxes};
use corvette_storage::{
    GopRingBuffer, NewRecordingSegment, RecorderConfig, RetentionConfig, SegmentRecorder,
    StorageDb, reap_segments,
};

fn video_pkt(cam: &CameraId, pts_s: i64, is_keyframe: bool) -> Arc<corvette_media::EncodedPacket> {
    Arc::new(corvette_media::EncodedPacket {
        video: None,
        camera_id: cam.clone(),
        role: StreamRole::Record,
        codec: MediaCodec::H264,
        pts_us: pts_s * 1_000_000,
        dts_us: pts_s * 1_000_000,
        is_keyframe,
        payload: Bytes::from_static(b"compressed-h264-sample"),
    })
}

// @REQ-REC-001
#[test]
#[allow(clippy::expect_used)]
fn records_precapture_gop_direct_fmp4_segments_and_commits_sqlite_wal() {
    let base = std::env::temp_dir().join(format!("corvette_rec_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let rec_root = base.join("recordings");
    let db_path = base.join("corvette.db");
    fs::create_dir_all(&rec_root).expect("create rec root");

    let cam = CameraId::new("front_door").expect("valid");
    let mut ring = GopRingBuffer::new(5_000_000, 64).expect("valid ring");
    for t in 100..=112 {
        ring.push(video_pkt(&cam, t, t % 2 == 0));
    }
    let precapture = ring.snapshot_packets();
    assert!(precapture[0].is_keyframe);
    assert!(ring.buffered_duration_us() >= 5_000_000);

    let mut recorder = SegmentRecorder::new(RecorderConfig {
        camera_id: cam.clone(),
        recordings_root: rec_root.clone(),
        segment_duration_us: 10_000_000,
        codec: MediaCodec::H264,
        dimensions: VideoDimensions::new(1920, 1080).expect("valid"),
        timescale: 90_000,
        extradata: Bytes::new(),
    })
    .expect("valid recorder");

    let mut completed = Vec::new();
    for t in 100..=122 {
        let pkt = video_pkt(&cam, t, t % 5 == 0);
        if let Some(seg) = recorder.push_packet(&pkt).expect("push") {
            completed.push(seg);
        }
    }
    if let Some(last) = recorder.flush().expect("flush") {
        completed.push(last);
    }
    assert_eq!(completed.len(), 3);

    for seg in &completed {
        let file_bytes = fs::read(rec_root.join(&seg.relative_path)).expect("read fmp4 segment");
        let boxes = parse_top_level_boxes(&file_bytes).expect("valid fmp4 boxes");
        assert_eq!(&boxes[0].0, b"ftyp");
        assert_eq!(&boxes[1].0, b"moov");
        assert_eq!(&boxes[2].0, b"moof");
        assert_eq!(&boxes[3].0, b"mdat");
        assert_eq!(seg.segment_size_bytes as usize, file_bytes.len());
    }

    assert_eq!(completed[0].start_time_s, 100);
    assert_eq!(completed[0].end_time_s, 109);

    let first_bytes = fs::read(rec_root.join(&completed[0].relative_path)).expect("read first");
    let tfdt_idx = first_bytes
        .windows(4)
        .position(|w| w == b"tfdt")
        .expect("tfdt");
    let base_decode_time = u64::from_be_bytes([
        first_bytes[tfdt_idx + 8],
        first_bytes[tfdt_idx + 9],
        first_bytes[tfdt_idx + 10],
        first_bytes[tfdt_idx + 11],
        first_bytes[tfdt_idx + 12],
        first_bytes[tfdt_idx + 13],
        first_bytes[tfdt_idx + 14],
        first_bytes[tfdt_idx + 15],
    ]);
    assert_eq!(base_decode_time, 100 * 90_000);

    let trun_idx = first_bytes
        .windows(4)
        .position(|w| w == b"trun")
        .expect("trun");
    let sample0_dur = u32::from_be_bytes([
        first_bytes[trun_idx + 16],
        first_bytes[trun_idx + 17],
        first_bytes[trun_idx + 18],
        first_bytes[trun_idx + 19],
    ]);
    let sample1_dur = u32::from_be_bytes([
        first_bytes[trun_idx + 28],
        first_bytes[trun_idx + 29],
        first_bytes[trun_idx + 30],
        first_bytes[trun_idx + 31],
    ]);
    assert_eq!(sample0_dur, 90_000);
    assert_eq!(sample1_dur, 90_000);

    assert!(
        recorder
            .push_packet(&video_pkt(&cam, 500, true))
            .expect("push single")
            .is_none()
    );
    let single = recorder.flush().expect("flush single").expect("single seg");
    assert_eq!(single.start_time_s, 500);
    assert_eq!(single.end_time_s, 501);

    let db = StorageDb::open(&db_path).expect("open wal db");
    assert_eq!(db.journal_mode().expect("journal mode"), "wal");
    assert_eq!(
        db.insert_segments_batch(&completed).expect("batch insert"),
        3
    );
    let listed = db.list_segments_for_camera(&cam).expect("list");
    assert_eq!(listed.len(), 3);
    assert_eq!(db.delete_segments_by_ids(&[]).expect("delete empty"), 0);
    assert_eq!(
        db.delete_segments_by_ids(&[listed[0].id, listed[1].id])
            .expect("delete two"),
        2
    );
    assert_eq!(
        db.list_segments_for_camera(&cam).expect("remaining").len(),
        1
    );

    let _ = fs::remove_dir_all(&base);
}

// @REQ-REC-002
#[test]
#[allow(clippy::expect_used)]
fn enforces_tiered_retention_emergency_reap_and_protected_segments() {
    let base = std::env::temp_dir().join(format!("corvette_ret_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let rec_root = base.join("recordings");
    let cam = CameraId::new("driveway").expect("valid");
    fs::create_dir_all(rec_root.join(cam.as_str())).expect("create cam dir");

    let now_s: i64 = 100 * 86_400;
    let day = 86_400;
    let specs = [
        (
            "driveway/old_cont.mp4",
            now_s - 4 * day,
            0,
            false,
            false,
            false,
        ),
        (
            "driveway/exact_3d.mp4",
            now_s - 3 * day,
            0,
            false,
            false,
            false,
        ),
        (
            "driveway/motion_4d.mp4",
            now_s - 4 * day,
            5,
            false,
            false,
            false,
        ),
        (
            "driveway/detect_10d.mp4",
            now_s - 10 * day,
            2,
            true,
            false,
            false,
        ),
        (
            "driveway/alert_20d.mp4",
            now_s - 20 * day,
            1,
            false,
            true,
            false,
        ),
        (
            "driveway/export_40d.mp4",
            now_s - 40 * day,
            0,
            false,
            false,
            true,
        ),
    ];

    let mut rows = Vec::new();
    for (rel, end_s, motion, det, alert, prot) in specs {
        fs::write(rec_root.join(rel), vec![1u8; 1000]).expect("write seg file");
        rows.push(NewRecordingSegment {
            camera_id: cam.clone(),
            relative_path: rel.to_owned(),
            start_time_s: end_s - 10,
            end_time_s: end_s,
            motion_count: motion,
            object_count: u32::from(det || alert),
            has_alert: alert,
            has_detection: det,
            segment_size_bytes: 1000,
            protected: prot,
        });
    }

    let db = StorageDb::open_in_memory().expect("in-memory db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 6);

    let cfg = RetentionConfig {
        continuous_days: 3,
        motion_days: 7,
        detections_days: 14,
        alerts_days: 30,
        emergency_free_min_bytes: 5_000,
        emergency_high_water_bytes: 6_000,
    };

    // Tiered expiry only: 4-day continuous segment expires; exact 3d boundary, 4d motion, 10d detection, 20d alert, and protected remain
    let rep1 = reap_segments(&db, &rec_root, &cam, &cfg, now_s, 10_000).expect("reap 1");
    assert_eq!(rep1.expired_deleted, 1);
    assert_eq!(rep1.emergency_deleted, 0);
    assert!(!rec_root.join("driveway/old_cont.mp4").exists());
    assert!(rec_root.join("driveway/exact_3d.mp4").exists());
    assert!(rec_root.join("driveway/motion_4d.mp4").exists());
    assert!(rec_root.join("driveway/detect_10d.mp4").exists());
    assert!(rec_root.join("driveway/alert_20d.mp4").exists());
    assert!(rec_root.join("driveway/export_40d.mp4").exists());

    // Boundary check at current_free_bytes == emergency_free_min_bytes: no emergency deletion
    let rep_boundary =
        reap_segments(&db, &rec_root, &cam, &cfg, now_s, 5_000).expect("reap boundary");
    assert_eq!(rep_boundary.expired_deleted, 0);
    assert_eq!(rep_boundary.emergency_deleted, 0);

    // Emergency low-disk reap: free=2500 (< 5000) -> deletes oldest non-protected until >= 6000 (4000 bytes -> 4 segments)
    // Protected 40d export must still survive!
    let rep2 = reap_segments(&db, &rec_root, &cam, &cfg, now_s, 2_500).expect("reap 2");
    assert_eq!(rep2.expired_deleted, 0);
    assert_eq!(rep2.emergency_deleted, 4);
    assert_eq!(rep2.bytes_reclaimed, 4000);
    assert!(Path::new(&rec_root.join("driveway/export_40d.mp4")).exists());
    assert_eq!(
        db.list_segments_for_camera(&cam).expect("remaining").len(),
        1
    );

    let _ = fs::remove_dir_all(&base);
}
