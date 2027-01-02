#![allow(clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use bytes::Bytes;
use corvette_domain::{CameraId, StreamRole};
use corvette_media::{MediaCodec, VideoDimensions, parse_top_level_boxes};
use corvette_storage::{
    GopRingBuffer, NewRecordingSegment, RecorderConfig, RetentionConfig, SegmentRecorder,
    StorageDb, reap_all_segments_with_report, reap_segments, reap_segments_with_report,
};

fn video_pkt(cam: &CameraId, pts_s: i64, is_keyframe: bool) -> Arc<corvette_media::EncodedPacket> {
    video_pkt_us(cam, pts_s * 1_000_000, is_keyframe)
}

fn video_pkt_us(
    cam: &CameraId,
    pts_us: i64,
    is_keyframe: bool,
) -> Arc<corvette_media::EncodedPacket> {
    Arc::new(corvette_media::EncodedPacket {
        video: None,
        camera_id: cam.clone(),
        role: StreamRole::Record,
        codec: MediaCodec::H264,
        pts_us,
        dts_us: pts_us,
        is_keyframe,
        payload: Bytes::from_static(b"compressed-h264-sample"),
    })
}

// @REQ-REC-001
#[test]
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

    let mut recorder =
        SegmentRecorder::new(test_recorder_config(&rec_root, &cam)).expect("valid recorder");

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
    assert_eq!(completed[0].end_time_s, 110);
    // Last sample starts at 122s and inherits the previous one-second duration.
    assert_eq!(
        (completed[2].start_time_s, completed[2].end_time_s),
        (120, 123)
    );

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
        db.commit_recordings(&rec_root, &completed)
            .expect("batch insert"),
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

fn retention_config() -> RetentionConfig {
    RetentionConfig {
        continuous_days: 3,
        motion_days: 7,
        detections_days: 14,
        alerts_days: 30,
        emergency_free_min_bytes: 5_000,
        emergency_high_water_bytes: 6_000,
    }
}

// @REQ-REC-002
#[test]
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

    let cfg = retention_config();

    // Tiered expiry only: 4-day continuous segment expires; exact 3d boundary, 4d motion, 10d detection, 20d alert, and protected remain
    let rep1 = reap_segments(&db, &rec_root, &cam, &cfg, now_s, 10_000).expect("reap 1");
    assert_eq!(rep1.expired_deleted, 1);
    assert_eq!(rep1.emergency_deleted, 0);
    assert_eq!(rep1.emergency_bytes_reclaimed, 0);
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
    assert_eq!(rep_boundary.emergency_bytes_reclaimed, 0);

    // Emergency low-disk reap: free=2500 (< 5000) -> deletes oldest non-protected until >= 6000 (4000 bytes -> 4 segments)
    // Protected 40d export must still survive!
    let rep2 = reap_segments(&db, &rec_root, &cam, &cfg, now_s, 2_500).expect("reap 2");
    assert_eq!(rep2.expired_deleted, 0);
    assert_eq!(rep2.emergency_deleted, 4);
    assert_eq!(rep2.bytes_reclaimed, 4000);
    assert_eq!(rep2.emergency_bytes_reclaimed, 4000);
    assert!(Path::new(&rec_root.join("driveway/export_40d.mp4")).exists());
    assert_eq!(
        db.list_segments_for_camera(&cam).expect("remaining").len(),
        1
    );

    let _ = fs::remove_dir_all(&base);
}

// @REQ-REC-002
#[test]
fn emergency_reap_selects_oldest_across_cameras() {
    let root = tempfile::tempdir().expect("root");
    let a = CameraId::new("a").expect("camera a");
    let b = CameraId::new("b").expect("camera b");
    fs::create_dir_all(root.path().join(a.as_str())).expect("camera a dir");
    fs::create_dir_all(root.path().join(b.as_str())).expect("camera b dir");
    let rows = [
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/recent.mp4".into(),
            start_time_s: 100,
            end_time_s: 101,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: b.clone(),
            relative_path: "b/oldest.mp4".into(),
            start_time_s: 1,
            end_time_s: 2,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: b.clone(),
            relative_path: "b/older.mp4".into(),
            start_time_s: 2,
            end_time_s: 3,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: b.clone(),
            relative_path: "b/old.mp4".into(),
            start_time_s: 3,
            end_time_s: 4,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 4);
    let policies = BTreeMap::from([
        (a.clone(), retention_config()),
        (b.clone(), retention_config()),
    ]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 3000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 3);
    assert_eq!(report.emergency_bytes_reclaimed, 3000);
    assert!(root.path().join("a/recent.mp4").exists());
    for path in ["b/oldest.mp4", "b/older.mp4", "b/old.mp4"] {
        assert!(!root.path().join(path).exists());
    }
    assert_eq!(db.list_segments_for_camera(&a).expect("a rows").len(), 1);
    assert_eq!(db.list_segments_for_camera(&b).expect("b rows").len(), 0);
}

// @REQ-REC-002
#[test]
fn emergency_reap_preserves_protected_continued_chains() {
    let root = tempfile::tempdir().expect("root");
    let a = CameraId::new("a").expect("camera a");
    let b = CameraId::new("b").expect("camera b");
    fs::create_dir_all(root.path().join(a.as_str())).expect("camera a dir");
    fs::create_dir_all(root.path().join(b.as_str())).expect("camera b dir");
    let rows = [
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/cv1_0_10_1000_0000000000000000.mp4".into(),
            start_time_s: 0,
            end_time_s: 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/cv1c_10_20_1000_0000000000000001.mp4".into(),
            start_time_s: 10,
            end_time_s: 20,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/cv1c_20_30_1000_0000000000000002.mp4".into(),
            start_time_s: 20,
            end_time_s: 30,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: true,
        },
        NewRecordingSegment {
            camera_id: b.clone(),
            relative_path: "b/old.mp4".into(),
            start_time_s: 1,
            end_time_s: 2,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 4);
    let policies = BTreeMap::from([
        (a.clone(), retention_config()),
        (b.clone(), retention_config()),
    ]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 1);
    assert_eq!(report.emergency_bytes_reclaimed, 1000);
    for row in &rows[..3] {
        assert!(root.path().join(&row.relative_path).exists());
    }
    assert!(!root.path().join("b/old.mp4").exists());
    assert_eq!(db.list_segments_for_camera(&a).expect("a rows").len(), 3);
    assert_eq!(db.list_segments_for_camera(&b).expect("b rows").len(), 0);
}

// @REQ-REC-002
#[test]
fn global_reap_keeps_normal_per_camera_policies() {
    let root = tempfile::tempdir().expect("root");
    let a = CameraId::new("a").expect("camera a");
    let b = CameraId::new("b").expect("camera b");
    fs::create_dir_all(root.path().join(a.as_str())).expect("camera a dir");
    fs::create_dir_all(root.path().join(b.as_str())).expect("camera b dir");
    let rows = [
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/old.mp4".into(),
            start_time_s: 0,
            end_time_s: 1,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: b.clone(),
            relative_path: "b/old.mp4".into(),
            start_time_s: 0,
            end_time_s: 1,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 2);
    let policies = BTreeMap::from([
        (
            a.clone(),
            RetentionConfig {
                continuous_days: 0,
                ..retention_config()
            },
        ),
        (
            b.clone(),
            RetentionConfig {
                continuous_days: 30,
                ..retention_config()
            },
        ),
    ]);
    let (report, result) = reap_all_segments_with_report(
        &db,
        root.path(),
        &policies,
        &retention_config(),
        10 * 86_400,
        || Ok(u64::MAX),
    );
    assert!(result.is_ok());
    assert_eq!(report.expired_deleted, 1);
    assert_eq!(report.emergency_deleted, 0);
    assert!(!root.path().join("a/old.mp4").exists());
    assert!(root.path().join("b/old.mp4").exists());
    assert_eq!(db.list_segments_for_camera(&a).expect("a rows").len(), 0);
    assert_eq!(db.list_segments_for_camera(&b).expect("b rows").len(), 1);
}

// @REQ-REC-002
#[test]
fn global_reap_finishes_deleted_camera_chain_after_another_camera_head() {
    let root = tempfile::tempdir().expect("root");
    let a = CameraId::new("a").expect("camera a");
    let b = CameraId::new("b").expect("camera b");
    fs::create_dir_all(root.path().join(a.as_str())).expect("camera a dir");
    fs::create_dir_all(root.path().join(b.as_str())).expect("camera b dir");
    let rows = [
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/cv1_0_10_1000_0000000000000000.mp4".into(),
            start_time_s: 0,
            end_time_s: 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: b.clone(),
            relative_path: "b/cv2_5_15_1000_0000000000000001.mp4".into(),
            start_time_s: 5,
            end_time_s: 15,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/cv1c_10_20_1000_0000000000000002.mp4".into(),
            start_time_s: 10,
            end_time_s: 20,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 3);
    let policies = BTreeMap::from([
        (a.clone(), retention_config()),
        (b.clone(), retention_config()),
    ]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 2);
    assert_eq!(report.emergency_bytes_reclaimed, 2000);
    assert!(!root.path().join(&rows[0].relative_path).exists());
    assert!(!root.path().join(&rows[2].relative_path).exists());
    assert!(root.path().join(&rows[1].relative_path).exists());
    assert_eq!(db.list_segments_for_camera(&a).expect("a rows").len(), 0);
    assert_eq!(db.list_segments_for_camera(&b).expect("b rows").len(), 1);
}

// @REQ-REC-002
#[test]
fn global_reap_does_not_expire_unknown_camera_with_callers_policy() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("removed").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let row = NewRecordingSegment {
        camera_id: camera.clone(),
        relative_path: "removed/old.mp4".into(),
        start_time_s: 0,
        end_time_s: 1,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    };
    fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&[row]).expect("insert"), 1);
    let (report, result) = reap_all_segments_with_report(
        &db,
        root.path(),
        &BTreeMap::new(),
        &retention_config(),
        10 * 86_400,
        || Ok(u64::MAX),
    );
    assert!(result.is_ok());
    assert_eq!(report.expired_deleted, 0);
    assert_eq!(report.emergency_deleted, 0);
    assert!(root.path().join("removed/old.mp4").exists());
    assert_eq!(db.list_segments_for_camera(&camera).expect("rows").len(), 1);
}

// @REQ-REC-002
#[test]
fn global_reap_does_not_start_at_exact_pressure_threshold() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let row = NewRecordingSegment {
        camera_id: camera.clone(),
        relative_path: "camera/old.mp4".into(),
        start_time_s: 0,
        end_time_s: 1,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    };
    fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&[row]).expect("insert"), 1);
    let policies = BTreeMap::from([(camera, retention_config())]);
    let pressure = RetentionConfig {
        emergency_free_min_bytes: 1000,
        emergency_high_water_bytes: 2000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(1000));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 0);
    assert!(root.path().join("camera/old.mp4").exists());
}

// @REQ-REC-002
#[test]
fn global_reap_does_not_start_above_pressure_threshold() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let row = NewRecordingSegment {
        camera_id: camera.clone(),
        relative_path: "camera/old.mp4".into(),
        start_time_s: 0,
        end_time_s: 1,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    };
    fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&[row]).expect("insert"), 1);
    let policies = BTreeMap::from([(camera, retention_config())]);
    let pressure = RetentionConfig {
        emergency_free_min_bytes: 1000,
        emergency_high_water_bytes: 2000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(1001));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 0);
    assert!(root.path().join("camera/old.mp4").exists());
}

// @REQ-REC-002
#[test]
fn global_reap_keeps_a_new_keyframe_after_the_target() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1_0_10_1000_0000000000000000.mp4".into(),
            start_time_s: 0,
            end_time_s: 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1_10_20_1000_0000000000000001.mp4".into(),
            start_time_s: 10,
            end_time_s: 20,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1c_20_30_1000_0000000000000002.mp4".into(),
            start_time_s: 20,
            end_time_s: 30,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 3);
    let policies = BTreeMap::from([(camera, retention_config())]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 1);
    assert!(!root.path().join(&rows[0].relative_path).exists());
    assert!(root.path().join(&rows[1].relative_path).exists());
    assert!(root.path().join(&rows[2].relative_path).exists());
}

// @REQ-REC-002
#[test]
fn global_reap_deletes_a_continuation_without_a_head() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1c_0_10_1000_0000000000000000.mp4".into(),
            start_time_s: 0,
            end_time_s: 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1c_10_20_1000_0000000000000001.mp4".into(),
            start_time_s: 10,
            end_time_s: 20,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 2);
    let policies = BTreeMap::from([(camera, retention_config())]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 2);
    assert!(!root.path().join(&rows[0].relative_path).exists());
    assert!(!root.path().join(&rows[1].relative_path).exists());
}

// @REQ-REC-002
#[test]
fn global_reap_deletes_a_chain_beyond_the_dependency_limit() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1_0_10_1000_0000000000000000.mp4".into(),
            start_time_s: 0,
            end_time_s: 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1_3601_3611_1000_0000000000000001.mp4".into(),
            start_time_s: 3601,
            end_time_s: 3611,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1c_3611_3621_1000_0000000000000002.mp4".into(),
            start_time_s: 3611,
            end_time_s: 3621,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 3);
    let policies = BTreeMap::from([(camera, retention_config())]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 2000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 3);
    for row in &rows {
        assert!(!root.path().join(&row.relative_path).exists());
    }
}

// @REQ-REC-002
#[test]
fn global_reap_chain_dependency_boundary_is_inclusive() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let make = |start, path: &str| NewRecordingSegment {
        camera_id: camera.clone(),
        relative_path: path.into(),
        start_time_s: start,
        end_time_s: start + 10,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    };
    let rows = [
        make(0, "camera/cv1_0_10_1000_0000000000000000.mp4"),
        make(3600, "camera/cv1c_3600_3610_1000_0000000000000001.mp4"),
        make(3601, "camera/cv1c_3601_3611_1000_0000000000000002.mp4"),
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 3);
    let policies = BTreeMap::from([(camera, retention_config())]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 0, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 2);
    assert!(!root.path().join(&rows[0].relative_path).exists());
    assert!(!root.path().join(&rows[1].relative_path).exists());
    assert!(root.path().join(&rows[2].relative_path).exists());
}

// @REQ-REC-002
#[test]
fn global_reap_updates_head_for_a_new_keyframe_before_dependency_limit() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1_0_10_1000_0000000000000000.mp4".into(),
            start_time_s: 0,
            end_time_s: 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1_3000_3010_1000_0000000000000001.mp4".into(),
            start_time_s: 3000,
            end_time_s: 3010,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/cv1c_4000_4010_1000_0000000000000002.mp4".into(),
            start_time_s: 4000,
            end_time_s: 4010,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 3);
    let policies = BTreeMap::from([(camera, retention_config())]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 2000,
        ..retention_config()
    };
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 3);
    for row in &rows {
        assert!(!root.path().join(&row.relative_path).exists());
    }
}

// @REQ-REC-002
#[test]
fn global_reap_preserves_active_chain_until_its_pin_is_released() {
    let root = tempfile::tempdir().expect("root");
    let a = CameraId::new("a").expect("camera a");
    let b = CameraId::new("b").expect("camera b");
    fs::create_dir_all(root.path().join(a.as_str())).expect("camera a dir");
    fs::create_dir_all(root.path().join(b.as_str())).expect("camera b dir");
    let rows = [
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/cv1_0_10_1000_0000000000000000.mp4".into(),
            start_time_s: 0,
            end_time_s: 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: "a/cv1c_10_20_1000_0000000000000001.mp4".into(),
            start_time_s: 10,
            end_time_s: 20,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: b.clone(),
            relative_path: "b/cv2_5_15_1000_0000000000000002.mp4".into(),
            start_time_s: 5,
            end_time_s: 15,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 3);
    let policies = BTreeMap::from([
        (a.clone(), retention_config()),
        (b.clone(), retention_config()),
    ]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    db.set_recording_pins(&a, BTreeSet::from([0]));
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 1);
    assert!(root.path().join(&rows[0].relative_path).exists());
    assert!(root.path().join(&rows[1].relative_path).exists());
    assert!(!root.path().join(&rows[2].relative_path).exists());
    db.clear_recording_pins(&a);
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 2);
    assert!(!root.path().join(&rows[0].relative_path).exists());
    assert!(!root.path().join(&rows[1].relative_path).exists());
}

// @REQ-REC-002
#[test]
fn global_reap_preserves_pending_chain_until_index_commit() {
    let root = tempfile::tempdir().expect("root");
    let a = CameraId::new("a").expect("camera a");
    let b = CameraId::new("b").expect("camera b");
    fs::create_dir_all(root.path().join(a.as_str())).expect("camera a dir");
    fs::create_dir_all(root.path().join(b.as_str())).expect("camera b dir");
    let head = NewRecordingSegment {
        camera_id: a.clone(),
        relative_path: "a/cv1_0_10_1000_0000000000000000.mp4".into(),
        start_time_s: 0,
        end_time_s: 10,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    };
    let continuation = NewRecordingSegment {
        camera_id: a.clone(),
        relative_path: "a/cv1c_10_20_1000_0000000000000001.mp4".into(),
        start_time_s: 10,
        end_time_s: 20,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    };
    let other = NewRecordingSegment {
        camera_id: b.clone(),
        relative_path: "b/cv2_5_15_1000_0000000000000002.mp4".into(),
        start_time_s: 5,
        end_time_s: 15,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    };
    for row in [&head, &continuation, &other] {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(
        db.insert_segments_batch(&[head.clone(), other.clone()])
            .expect("insert"),
        2
    );
    let policies = BTreeMap::from([
        (a.clone(), retention_config()),
        (b.clone(), retention_config()),
    ]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    db.set_recording_pins(&a, BTreeSet::from([continuation.start_time_s]));
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 1);
    assert!(root.path().join(&head.relative_path).exists());
    assert!(!root.path().join(&other.relative_path).exists());
    let mut invalid = continuation.clone();
    invalid.segment_size_bytes = 999;
    assert!(db.commit_recordings(root.path(), &[invalid]).is_err());
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 10, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 0);
    assert!(root.path().join(&head.relative_path).exists());
    assert_eq!(
        db.commit_recordings(root.path(), &[continuation])
            .expect("commit"),
        1
    );
    db.clear_recording_pins(&a);
    assert_eq!(db.list_segments_for_camera(&a).expect("rows").len(), 2);
}

// @REQ-REC-002
#[test]
fn global_reap_bounds_a_large_candidate_pass() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let rows = (0..300)
        .map(|index| NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: format!("camera/segment_{index}.mp4"),
            start_time_s: index,
            end_time_s: index + 1,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        })
        .collect::<Vec<_>>();
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 300);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: u64::MAX,
        ..retention_config()
    };
    let (report, result) = reap_all_segments_with_report(
        &db,
        root.path(),
        &BTreeMap::from([(camera.clone(), retention_config())]),
        &pressure,
        0,
        || Ok(0),
    );
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 128);
    assert_eq!(
        db.list_segments_for_camera(&camera).expect("rows").len(),
        172
    );
}

// @REQ-REC-002
#[test]
fn global_reap_keeps_a_chain_that_crosses_the_pass_bound() {
    let root = tempfile::tempdir().expect("root");
    let a = CameraId::new("a").expect("camera a");
    let b = CameraId::new("b").expect("camera b");
    let c = CameraId::new("c").expect("camera c");
    fs::create_dir_all(root.path().join(a.as_str())).expect("camera a dir");
    fs::create_dir_all(root.path().join(b.as_str())).expect("camera b dir");
    let mut rows = (0..4100)
        .map(|index| NewRecordingSegment {
            camera_id: a.clone(),
            relative_path: if index == 0 {
                "a/cv1_0_1_1000_0.mp4".into()
            } else {
                format!("a/cv1c_{index}_{}_1000_{index}.mp4", index + 1)
            },
            start_time_s: index,
            end_time_s: index + 1,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        })
        .collect::<Vec<_>>();
    rows.push(NewRecordingSegment {
        camera_id: b.clone(),
        relative_path: "b/cv1_10000_10001_10000_0.mp4".into(),
        start_time_s: 10000,
        end_time_s: 10001,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1000,
        protected: false,
    });
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 4101);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: u64::MAX,
        ..retention_config()
    };
    let policies = BTreeMap::from([
        (a.clone(), retention_config()),
        (b.clone(), retention_config()),
    ]);
    let (report, result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 0, || Ok(0));
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 0);
    assert_eq!(db.list_segments_for_camera(&a).expect("rows").len(), 4100);
    assert_eq!(db.list_segments_for_camera(&b).expect("rows").len(), 1);
    db.set_recording_pins(&c, BTreeSet::from([0]));
    for row in rows.iter().filter(|row| row.camera_id == a) {
        assert!(root.path().join(&row.relative_path).exists());
    }
    let (second_report, second_result) =
        reap_all_segments_with_report(&db, root.path(), &policies, &pressure, 0, || Ok(0));
    assert!(second_result.is_ok());
    assert_eq!(second_report.emergency_deleted, 1);
    assert_eq!(db.list_segments_for_camera(&a).expect("rows").len(), 4100);
    assert!(db.list_segments_for_camera(&b).expect("rows").is_empty());
}

// @REQ-REC-002
#[test]
fn global_reap_serializes_callers_and_uses_fresh_pressure() {
    let root = tempfile::tempdir().expect("root");
    let camera = CameraId::new("camera").expect("camera");
    fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/old.mp4".into(),
            start_time_s: 0,
            end_time_s: 1,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: "camera/new.mp4".into(),
            start_time_s: 10,
            end_time_s: 11,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    for row in &rows {
        fs::write(root.path().join(&row.relative_path), vec![1; 1000]).expect("segment");
    }
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 2);
    let policies = BTreeMap::from([(camera.clone(), retention_config())]);
    let pressure = RetentionConfig {
        emergency_high_water_bytes: 1000,
        ..retention_config()
    };
    let first_reading_flag = Arc::new(AtomicBool::new(false));
    let (first_reading_tx, first_reading_rx) = mpsc::channel();
    let (second_started_tx, second_started_rx) = mpsc::channel();
    thread::scope(|scope| {
        let db_ref = &db;
        let root_path = root.path();
        let policies_ref = &policies;
        let pressure_ref = &pressure;
        let first_reading_for_first = first_reading_flag.clone();
        let first = scope.spawn(move || {
            let (report, result) = reap_all_segments_with_report(
                db_ref,
                root_path,
                policies_ref,
                pressure_ref,
                10,
                || {
                    first_reading_for_first.store(true, Ordering::SeqCst);
                    first_reading_tx.send(()).expect("reading");
                    second_started_rx.recv().expect("second caller");
                    Ok(0)
                },
            );
            assert!(result.is_ok());
            assert_eq!(report.emergency_deleted, 1);
        });
        first_reading_rx.recv().expect("first reading");
        let first_reading_for_second = first_reading_flag.clone();
        let second = scope.spawn(move || {
            second_started_tx.send(()).expect("second caller");
            let (report, result) = reap_all_segments_with_report(
                db_ref,
                root_path,
                policies_ref,
                pressure_ref,
                10,
                || {
                    assert!(first_reading_for_second.load(Ordering::SeqCst));
                    Ok(u64::MAX)
                },
            );
            assert!(result.is_ok());
            assert_eq!(report.emergency_deleted, 0);
        });
        first.join().expect("first caller");
        second.join().expect("second caller");
    });
    assert!(!root.path().join("camera/old.mp4").exists());
    assert!(root.path().join("camera/new.mp4").exists());
    assert_eq!(db.list_segments_for_camera(&camera).expect("rows").len(), 1);
}

// @REQ-REC-002
#[test]
fn partial_emergency_reap_returns_completed_report_on_error() {
    let root = tempfile::tempdir().expect("root");
    let cam = CameraId::new("driveway").expect("camera");
    fs::create_dir_all(root.path().join(cam.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: cam.clone(),
            relative_path: format!("{}/first.mp4", cam.as_str()),
            start_time_s: 1,
            end_time_s: 2,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: cam.clone(),
            relative_path: "../outside.mp4".to_owned(),
            start_time_s: 3,
            end_time_s: 4,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    fs::write(root.path().join(&rows[0].relative_path), vec![1; 1000]).expect("first file");
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 2);
    let (report, result) =
        reap_segments_with_report(&db, root.path(), &cam, &retention_config(), 10, 0);
    assert!(result.is_err());
    assert_eq!(report.emergency_deleted, 1);
    assert_eq!(report.emergency_bytes_reclaimed, 1000);
    assert!(!root.path().join(&rows[0].relative_path).exists());

    // A retry sees the already-missing file. It must not count that file again.
    let (retry_report, retry_result) =
        reap_segments_with_report(&db, root.path(), &cam, &retention_config(), 10, 0);
    assert!(retry_result.is_err());
    assert_eq!(retry_report.emergency_deleted, 0);
    assert_eq!(retry_report.emergency_bytes_reclaimed, 0);
}

// @REQ-REC-002
#[test]
fn filesystem_error_after_partial_reap_preserves_completed_report() {
    let root = tempfile::tempdir().expect("root");
    let cam = CameraId::new("driveway").expect("camera");
    fs::create_dir_all(root.path().join(cam.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: cam.clone(),
            relative_path: format!("{}/first.mp4", cam.as_str()),
            start_time_s: 1,
            end_time_s: 2,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: cam.clone(),
            relative_path: format!("{}/second.mp4", cam.as_str()),
            start_time_s: 3,
            end_time_s: 4,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    fs::write(root.path().join(&rows[0].relative_path), vec![1; 1000]).expect("first file");
    // remove_file on a directory is a deterministic non-NotFound error, even as root.
    fs::create_dir(root.path().join(&rows[1].relative_path)).expect("directory at file path");
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 2);
    let (report, result) =
        reap_segments_with_report(&db, root.path(), &cam, &retention_config(), 10, 0);
    assert!(result.is_err());
    assert_eq!(report.emergency_deleted, 1);
    assert_eq!(report.emergency_bytes_reclaimed, 1000);
    assert!(!root.path().join(&rows[0].relative_path).exists());
    assert!(root.path().join(&rows[1].relative_path).is_dir());

    let (retry_report, retry_result) =
        reap_segments_with_report(&db, root.path(), &cam, &retention_config(), 10, 0);
    assert!(retry_result.is_err());
    assert_eq!(retry_report.emergency_deleted, 0);
    assert_eq!(retry_report.emergency_bytes_reclaimed, 0);
}

// @REQ-REC-002
#[test]
fn missing_file_is_index_cleanup_without_reclaimed_bytes() {
    let root = tempfile::tempdir().expect("root");
    let cam = CameraId::new("driveway").expect("camera");
    fs::create_dir_all(root.path().join(cam.as_str())).expect("camera dir");
    let rows = [
        NewRecordingSegment {
            camera_id: cam.clone(),
            relative_path: format!("{}/missing.mp4", cam.as_str()),
            start_time_s: 1,
            end_time_s: 2,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
        NewRecordingSegment {
            camera_id: cam.clone(),
            relative_path: format!("{}/present.mp4", cam.as_str()),
            start_time_s: 3,
            end_time_s: 4,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1000,
            protected: false,
        },
    ];
    fs::write(root.path().join(&rows[1].relative_path), vec![1; 1000]).expect("present file");
    let db = StorageDb::open_in_memory().expect("db");
    assert_eq!(db.insert_segments_batch(&rows).expect("insert"), 2);
    let (report, result) =
        reap_segments_with_report(&db, root.path(), &cam, &retention_config(), 10, 0);
    assert!(result.is_ok());
    assert_eq!(report.emergency_deleted, 1);
    assert_eq!(report.emergency_bytes_reclaimed, 1000);
    assert!(!root.path().join(&rows[1].relative_path).exists());
    assert_eq!(
        db.list_segments_for_camera(&cam).expect("remaining").len(),
        0
    );
}

fn test_recorder_config(root: &Path, cam: &CameraId) -> RecorderConfig {
    RecorderConfig {
        camera_id: cam.clone(),
        recordings_root: root.to_owned(),
        segment_duration_us: 10_000_000,
        codec: MediaCodec::H264,
        dimensions: VideoDimensions::new(1920, 1080).expect("valid"),
        timescale: 90_000,
        extradata: Bytes::new(),
    }
}

fn record_one(cfg: &RecorderConfig, time: i64) -> NewRecordingSegment {
    let mut recorder = SegmentRecorder::new(cfg.clone()).expect("open recorder");
    recorder
        .push_packet(&video_pkt(&cfg.camera_id, time, true))
        .expect("append");
    recorder.flush().expect("flush").expect("recording")
}

// @REQ-REC-001
#[test]
fn same_timestamp_restart_never_replaces_a_recording() {
    let root = tempfile::tempdir().expect("directory");
    let cam = CameraId::new("porch").expect("camera");
    let cfg = test_recorder_config(root.path(), &cam);
    let first = record_one(&cfg, 7);
    let second = record_one(&cfg, 7);
    assert_ne!(first.relative_path, second.relative_path);
    for seg in [first, second] {
        assert_eq!(
            fs::metadata(root.path().join(seg.relative_path))
                .expect("file")
                .len(),
            seg.segment_size_bytes
        );
    }
}

// @REQ-REC-001
#[test]
fn failed_flush_preserves_buffer_until_retry() {
    let root = tempfile::tempdir().expect("directory");
    let cam = CameraId::new("retry").expect("camera");
    let mut recorder =
        SegmentRecorder::new(test_recorder_config(root.path(), &cam)).expect("recorder");
    // The single frame spans the second boundary at 9s (8.990s + 1/30s).
    recorder
        .push_packet(&video_pkt_us(&cam, 8_990_000, true))
        .expect("append");
    let dir = root.path().join(cam.as_str());
    fs::remove_dir(&dir).expect("simulate disk loss");
    assert!(recorder.flush().is_err());
    fs::create_dir(&dir).expect("restore");
    let segment = recorder.flush().expect("retry").expect("retained segment");
    assert_eq!((segment.start_time_s, segment.end_time_s), (8, 10));
    let data = fs::read(root.path().join(segment.relative_path)).expect("recording");
    assert!(data.ends_with(b"compressed-h264-sample"));
    assert!(recorder.flush().expect("already flushed").is_none());
}

// @REQ-REC-001
#[test]
fn incompatible_timing_or_camera_cannot_contaminate_a_segment() {
    let root = tempfile::tempdir().expect("directory");
    let cam = CameraId::new("timing").expect("camera");
    let mut recorder =
        SegmentRecorder::new(test_recorder_config(root.path(), &cam)).expect("recorder");
    assert!(recorder.push_packet(&video_pkt(&cam, -1, true)).is_err());
    recorder
        .push_packet(&video_pkt(&cam, 8, true))
        .expect("append");
    let mut reordered = video_pkt(&cam, 9, false);
    Arc::make_mut(&mut reordered).dts_us = 8_010_000;
    let mut wrong_codec = video_pkt(&cam, 9, false);
    Arc::make_mut(&mut wrong_codec).codec = MediaCodec::H265;
    let other = CameraId::new("other").expect("camera");
    for packet in [
        reordered,
        wrong_codec,
        video_pkt(&cam, 7, false),
        video_pkt(&other, 9, true),
    ] {
        assert!(recorder.push_packet(&packet).is_err());
    }
    let segment = recorder.flush().expect("flush").expect("retained segment");
    assert_eq!(segment.start_time_s, 8);
    assert_eq!(segment.end_time_s, 9);
}

// @REQ-REC-001
#[test]
fn byte_sample_and_time_caps_continue_in_a_file_marked_as_dependent() {
    use corvette_storage::SegmentLimits;
    let root = tempfile::tempdir().expect("directory");
    let cam = CameraId::new("limits").expect("camera");
    let cfg = test_recorder_config(root.path(), &cam);
    let bytes = video_pkt(&cam, 0, true).payload.len();
    for (max_bytes, max_samples, third) in
        [(2 * bytes, 4, 1), (4 * bytes, 2, 1), (4 * bytes, 4, 20)]
    {
        let mut recorder = SegmentRecorder::with_limits(
            cfg.clone(),
            SegmentLimits {
                max_bytes,
                max_samples,
            },
        )
        .expect("recorder");
        for key in [true, false] {
            assert!(
                recorder
                    .push_packet(&video_pkt(&cam, 0, key))
                    .expect("within cap")
                    .is_none()
            );
        }
        let seg = recorder
            .push_packet(&video_pkt(&cam, third, false))
            .expect("at limit")
            .expect("sealed");
        let data = fs::read(root.path().join(seg.relative_path)).expect("read");
        let mdat = parse_top_level_boxes(&data)
            .expect("boxes")
            .pop()
            .expect("mdat");
        assert_eq!(mdat, (*b"mdat", 8 + bytes * 2));
        // The frame that hit the limit opens the next file.
        let next = recorder.flush().expect("flush").expect("continued");
        assert!(next.relative_path.starts_with("limits/cv1c_"));
        assert_eq!(next.start_time_s, third);
        // A finished recording starts again at a keyframe only.
        assert!(
            recorder
                .push_packet(&video_pkt(&cam, 21, false))
                .expect("skip")
                .is_none()
        );
        assert!(recorder.flush().expect("waiting for IDR").is_none());
        recorder
            .push_packet(&video_pkt(&cam, 22, true))
            .expect("resume");
        let fresh = recorder.flush().expect("flush").expect("new segment");
        assert!(fresh.relative_path.starts_with("limits/cv1_"));
        assert_eq!(fresh.start_time_s, 22);
    }
    let mut invalid = cfg.clone();
    invalid.segment_duration_us = 0;
    assert!(SegmentRecorder::new(invalid).is_err());
    assert!(
        SegmentRecorder::with_limits(
            cfg.clone(),
            SegmentLimits {
                max_bytes: 0,
                max_samples: 1
            }
        )
        .is_err()
    );
    assert!(
        SegmentRecorder::with_limits(
            cfg.clone(),
            SegmentLimits {
                max_bytes: bytes,
                max_samples: 0
            }
        )
        .is_err()
    );
    let mut small = SegmentRecorder::with_limits(
        cfg,
        SegmentLimits {
            max_bytes: bytes - 1,
            max_samples: 1,
        },
    )
    .expect("recorder");
    assert!(small.push_packet(&video_pkt(&cam, 0, true)).is_err());
    assert!(small.flush().expect("no packet").is_none());
}

// @REQ-REC-001
#[test]
fn fractional_frame_rate_uses_rounded_ticks_and_next_keyframe_boundary() {
    let root = tempfile::tempdir().expect("directory");
    let cam = CameraId::new("ntsc").expect("camera");
    let mut cfg = test_recorder_config(root.path(), &cam);
    cfg.segment_duration_us = 100_000;
    let mut rec = SegmentRecorder::new(cfg).expect("open");
    let mut completed = None;
    for (pts, key) in [(0, true), (33_366, false), (66_733, false), (150_000, true)] {
        completed = rec
            .push_packet(&video_pkt_us(&cam, pts, key))
            .expect("frame");
    }
    let data =
        fs::read(root.path().join(completed.expect("rotation").relative_path)).expect("recording");
    let trun = data.windows(4).position(|w| w == b"trun").expect("trun");
    let durations = [16, 28, 40].map(|offset| {
        u32::from_be_bytes(
            data[trun + offset..trun + offset + 4]
                .try_into()
                .expect("duration"),
        )
    });
    assert_eq!(durations, [3003, 3003, 7494]);

    assert!(rec.flush().expect("last keyframe").is_some());
}

// @REQ-REC-001 @REQ-REC-002
#[test]
fn failed_camera_batch_rolls_back_and_restart_recovers_only_complete_unindexed_files() {
    let root = tempfile::tempdir().expect("directory");
    let path = root.path().join("recordings.db");
    let a = CameraId::new("door").expect("camera");
    let b = CameraId::new("garage").expect("camera");
    let cfg = test_recorder_config(root.path(), &a);
    let mut saved = record_one(&cfg, 1);
    saved.protected = true;
    saved.has_alert = true;
    saved.motion_count = 39;
    let batch = [
        record_one(&cfg, 2),
        record_one(&test_recorder_config(root.path(), &b), 3),
    ];
    let db = StorageDb::open(&path).expect("db");
    assert_eq!(
        db.commit_recordings(root.path(), &[saved]).expect("save"),
        1
    );
    let fault = rusqlite::Connection::open(&path).expect("trigger");
    fault
        .execute_batch(
            "CREATE TRIGGER fail_second BEFORE INSERT ON recording_segments
                         WHEN NEW.camera_id='garage'
                         BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
        )
        .expect("fault");
    assert!(db.commit_recordings(root.path(), &batch).is_err());
    assert_eq!(db.list_segments_for_camera(&a).expect("rollback").len(), 1);
    assert!(
        db.list_segments_for_camera(&b)
            .expect("rollback")
            .is_empty()
    );
    fault
        .execute_batch("DROP TRIGGER fail_second")
        .expect("recover");
    drop(fault);
    drop(db);
    let dir = root.path().join(a.as_str());
    let part = dir.join(".corvette-0123456789ABCDEF.part");
    fs::write(&part, b"partial").expect("partial");
    let other = dir.join(".corvette-unrelated.part");
    fs::write(&other, b"keep").expect("unrelated");
    let truncated = record_one(&cfg, 5);
    fs::write(root.path().join(&truncated.relative_path), b"broken").expect("truncate");
    let db = StorageDb::open(&path).expect("reopen");
    assert!(db.commit_recordings(root.path(), &[truncated]).is_err());
    let mut mismatch = batch[0].clone();
    mismatch.camera_id = b.clone();
    assert!(db.commit_recordings(root.path(), &[mismatch]).is_err());
    let mut inconsistent = batch[0].clone();
    inconsistent.end_time_s = 12;
    assert!(db.commit_recordings(root.path(), &[inconsistent]).is_err());
    assert_eq!(db.recover_recordings(root.path(), &a).expect("restart"), 1);
    assert!(!part.exists());
    assert!(other.exists());
    assert_eq!(db.recover_recordings(root.path(), &b).expect("restart"), 1);
    assert_eq!(
        db.recover_recordings(root.path(), &a).expect("idempotent"),
        0
    );
    let rows = db.list_segments_for_camera(&a).expect("listed");
    assert_eq!(rows.len(), 2);
    assert!(rows[0].protected && rows[0].has_alert);
    assert_eq!(rows[0].motion_count, 39);
    assert_eq!(rows[1].relative_path, batch[0].relative_path);
    assert_eq!(rows[1].segment_size_bytes, batch[0].segment_size_bytes);
    assert_eq!((rows[1].start_time_s, rows[1].end_time_s), (2, 3));
    assert_eq!(
        db.list_segments_for_camera(&b).expect("other camera")[0].relative_path,
        batch[1].relative_path
    );
    // Under disk pressure only the unprotected, recovered row may be reaped.
    let report = reap_segments(&db, root.path(), &a, &retention_config(), 10, 0).expect("low disk");
    assert_eq!(report.emergency_deleted, 1);
    assert_eq!(report.bytes_reclaimed, batch[0].segment_size_bytes);
    assert!(root.path().join(&rows[0].relative_path).is_file());
    assert!(!root.path().join(&rows[1].relative_path).exists());
    assert_eq!(
        db.recover_recordings(root.path(), &a)
            .expect("after reaping"),
        0
    );
}

// @REQ-SEC-007 @REQ-REC-001
#[cfg(unix)]
#[test]
fn recovery_and_publication_reject_links_even_within_the_media_root() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().expect("directory");
    let db = StorageDb::open_in_memory().expect("db");
    let cam = CameraId::new("front").expect("camera");
    let cfg = test_recorder_config(root.path(), &cam);
    let dir = root.path().join(cam.as_str());
    let other = root.path().join("garage");
    fs::create_dir(&other).expect("other camera");
    symlink(&other, &dir).expect("redirect camera");
    assert!(SegmentRecorder::new(cfg.clone()).is_err());
    assert!(db.recover_recordings(root.path(), &cam).is_err());
    fs::remove_file(&dir).expect("remove link");
    let seg = record_one(&cfg, 5);
    let published = root.path().join(&seg.relative_path);
    let target = other.join("original.mp4");
    fs::rename(&published, &target).expect("move recording");
    symlink(&target, &published).expect("redirect file");
    let part = dir.join(".corvette-0123456789abcdef.part");
    symlink(&target, &part).expect("redirect temp");
    assert!(db.commit_recordings(root.path(), &[seg]).is_err());
    assert_eq!(
        db.recover_recordings(root.path(), &cam).expect("restart"),
        0
    );
    assert!(part.is_symlink() && published.is_symlink() && target.is_file());
}

// @REQ-SEC-006 @REQ-REC-001
#[test]
fn timeline_is_bounded_and_selects_only_the_requested_camera_before_limiting() {
    let db = StorageDb::open_in_memory().expect("db");
    let door = CameraId::new("door").expect("camera");
    let yard = CameraId::new("yard").expect("camera");
    let rows: Vec<_> = (1..=102)
        .map(|t| NewRecordingSegment {
            camera_id: if t == 102 { yard.clone() } else { door.clone() },
            relative_path: format!("test/{t}.mp4"),
            start_time_s: t,
            end_time_s: t + 1,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 55,
            protected: false,
        })
        .collect();
    db.insert_segments_batch(&rows).expect("insert");
    assert_eq!(
        db.recent_recordings(&door).expect("door"),
        (2..=101).rev().map(|n| (n, n + 1)).collect::<Vec<_>>()
    );
    assert_eq!(db.recent_recordings(&yard).expect("yard"), vec![(102, 103)]);
}

// @REQ-TRK-004 @REQ-REC-002
#[test]
fn pins_only_overlapping_gops_including_late_commits_until_expiry()
-> Result<(), Box<dyn std::error::Error>> {
    use corvette_storage::events::EventWindow;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join("index.sqlite");
    let db = StorageDb::open(&path)?;
    let cam = CameraId::new("door")?;
    let mut recorder = SegmentRecorder::new(test_recorder_config(root, &cam))?;
    let mut segments = Vec::new();
    for t in 100..=159 {
        segments.extend(recorder.push_packet(&video_pkt(&cam, t, t % 5 == 0))?);
    }
    segments.extend(recorder.flush()?);
    assert_eq!(segments.len(), 6);
    db.insert_segments_batch(&segments[..2])?;
    let window = EventWindow::bounded(None, 5, 1).expect("bounded");
    let id = db.create_event(&cam, "parcel", window, 115)?.expect("id");
    db.insert_segments_batch(&segments[2..3])?;
    let cfg = retention_config();
    let reap = |db: &StorageDb, now| reap_segments(db, root, &cam, &cfg, now, 0);
    assert_eq!(reap(&db, 130)?.emergency_deleted, 1);
    drop(db);
    let db = StorageDb::open(&path)?;
    let grants = [cam.to_string()];
    assert!(!db.end_event(&id, &["yard".into()], 131)?);
    assert!(db.end_event(&id, &grants, 140)?);
    assert!(!db.end_event(&id, &grants, 145)?);
    db.insert_segments_batch(&segments[3..])?;
    assert_eq!(reap(&db, 150)?.emergency_deleted, 1);
    for (i, seg) in segments.iter().enumerate() {
        assert_eq!(root.join(&seg.relative_path).exists(), (1..=4).contains(&i));
    }
    assert_eq!(reap(&db, 140 + 86399)?.emergency_deleted, 0);
    assert_eq!(db.events(&grants, 100, 140 + 86399)?[0].end_time, Some(140));
    assert_eq!(reap(&db, 140 + 86400)?.emergency_deleted, 4);
    assert!(db.events(&grants, 100, 140 + 86400)?.is_empty());
    Ok(())
}

// @REQ-REC-002
#[test]
fn recording_generation_tracks_metadata_changes() {
    let db = StorageDb::open_in_memory().expect("db");
    let camera = CameraId::new("door").expect("camera");
    let initial = db.recording_generation();
    db.bump_recording_generation();
    assert_eq!(db.recording_generation(), initial + 1);
    db.set_recording_pins(&camera, BTreeSet::from([0]));
    assert_eq!(db.recording_generation(), initial + 2);
    db.clear_recording_pins(&camera);
    assert_eq!(db.recording_generation(), initial + 3);
    let row = NewRecordingSegment {
        camera_id: camera.clone(),
        relative_path: "door/cv1_0_1_1_0000000000000000.mp4".into(),
        start_time_s: 0,
        end_time_s: 1,
        motion_count: 0,
        object_count: 0,
        has_alert: false,
        has_detection: false,
        segment_size_bytes: 1,
        protected: false,
    };
    db.insert_segments_batch(std::slice::from_ref(&row))
        .expect("insert");
    assert_eq!(db.recording_generation(), initial + 4);
    let id = db.list_segments_for_camera(&camera).expect("rows")[0].id;
    db.delete_segments_by_ids(&[id]).expect("delete");
    assert_eq!(db.recording_generation(), initial + 5);
}

// @REQ-REC-002
#[test]
fn late_analysis_is_monotone_camera_scoped_and_never_recreates_expired_rows() {
    let db = StorageDb::open_in_memory().expect("db");
    let cam = CameraId::new("front").expect("camera");
    let mut row = NewRecordingSegment {
        camera_id: cam.clone(),
        relative_path: "front/test.mp4".into(),
        start_time_s: 0,
        end_time_s: 1,
        motion_count: 2,
        object_count: 0,
        has_alert: true,
        has_detection: false,
        protected: true,
        segment_size_bytes: 1,
    };
    db.insert_segments_batch(std::slice::from_ref(&row))
        .expect("insert");
    row.protected = false;
    row.has_alert = false;
    row.motion_count = 1;
    row.object_count = 3;
    row.has_detection = true;
    db.enrich_recording(&row).expect("late");
    db.enrich_recording(&row).expect("retry");
    row.object_count = 0;
    row.has_detection = false;
    db.enrich_recording(&row).expect("older");
    row.camera_id = CameraId::new("other").expect("camera");
    row.motion_count = 99;
    db.enrich_recording(&row).expect("wrong camera");
    let rows = db.list_segments_for_camera(&cam).expect("rows");
    assert_eq!(rows.len(), 1);
    let saved = &rows[0];
    assert_eq!((saved.motion_count, saved.object_count), (2, 3));
    assert!(saved.protected && saved.has_alert && saved.has_detection);
    row.camera_id = cam.clone();
    db.delete_segments_by_ids(&[saved.id]).expect("remove");
    db.enrich_recording(&row).expect("reaped");
    assert!(db.list_segments_for_camera(&cam).expect("gone").is_empty());
}

// Payloads carry their own index, so a lost or repeated frame is visible.
fn indexed_pkt(
    cam: &CameraId,
    index: u32,
    key: bool,
    size: usize,
) -> Arc<corvette_media::EncodedPacket> {
    let mut packet = video_pkt(cam, i64::from(index), key);
    let mut payload = vec![0; size];
    payload[..4].copy_from_slice(&index.to_be_bytes());
    Arc::make_mut(&mut packet).payload = payload.into();
    packet
}

fn recorded_indices(root: &Path, segments: &[NewRecordingSegment], size: usize) -> Vec<u32> {
    let mut indices = Vec::new();
    for segment in segments {
        let data = fs::read(root.join(&segment.relative_path)).expect("recording");
        let (_, len) = parse_top_level_boxes(&data)
            .expect("boxes")
            .pop()
            .expect("mdat");
        for sample in data[data.len() - len + 8..].chunks(size) {
            indices.push(u32::from_be_bytes(sample[..4].try_into().expect("index")));
        }
    }
    indices
}

// @REQ-REC-001
#[test]
fn sparse_keyframes_and_large_frames_never_lose_footage() {
    use corvette_storage::SegmentLimits;
    let cam = CameraId::new("sparse").expect("camera");
    let limits = SegmentLimits::default();
    let small = SegmentLimits {
        max_bytes: 64,
        ..limits
    };
    for (interval, limits) in [(25, limits), (55, limits), (120, limits), (10, small)] {
        let root = tempfile::tempdir().expect("directory");
        let cfg = test_recorder_config(root.path(), &cam);
        let mut recorder = SegmentRecorder::with_limits(cfg, limits).expect("recorder");
        let mut segments = Vec::new();
        for index in 0..600 {
            let packet = indexed_pkt(&cam, index, index % interval == 0, 16);
            segments.extend(recorder.push_packet(&packet).expect("push"));
        }
        segments.extend(recorder.flush().expect("flush"));
        assert_eq!(
            recorded_indices(root.path(), &segments, 16),
            (0..600).collect::<Vec<_>>(),
            "keyframe every {interval} s"
        );
        for pair in segments.windows(2) {
            assert_eq!(pair[0].end_time_s, pair[1].start_time_s);
        }
    }
}

// @REQ-REC-001
#[test]
fn silence_before_a_keyframe_is_not_recorded_as_footage() {
    let root = tempfile::tempdir().expect("directory");
    let cam = CameraId::new("quiet").expect("camera");
    for (resumed, end) in [(12, 12), (13, 3)] {
        let mut recorder =
            SegmentRecorder::new(test_recorder_config(root.path(), &cam)).expect("recorder");
        for (time, key) in [(0, true), (1, false), (2, false)] {
            recorder
                .push_packet(&video_pkt(&cam, time, key))
                .expect("push");
        }
        let first = recorder
            .push_packet(&video_pkt(&cam, resumed, true))
            .expect("push")
            .expect("rotated");
        // Ten seconds between frames is the most a live stream can have.
        assert_eq!((first.start_time_s, first.end_time_s), (0, end));
    }
}

// @REQ-REC-002 @REQ-REC-001
#[test]
fn retention_keeps_the_segments_a_kept_segment_needs_for_decoding() {
    let day = 86_400;
    let now = 100 * day;
    let cam = CameraId::new("chain").expect("camera");
    // Age in days, continues the previous segment, has motion, is protected.
    let layout = [
        (4, false, false, false),
        (4, false, false, false),
        (4, true, false, false),
        (4, true, true, false),
        (4, true, false, false),
        (4, false, false, false),
        (4, true, false, true),
    ];
    let setup = || {
        let root = tempfile::tempdir().expect("directory");
        fs::create_dir(root.path().join("chain")).expect("camera");
        let rows: Vec<_> = (0..)
            .zip(layout)
            .map(|(i, (age, continued, motion, protected))| {
                let start = now - age * day - 1000 + i * 10;
                let kind = if continued { "cv1c" } else { "cv1" };
                let path = format!("chain/{kind}_{start}_{}_9_{i:016}.mp4", start + 10);
                fs::write(root.path().join(&path), vec![0; 1000]).expect("file");
                NewRecordingSegment {
                    camera_id: cam.clone(),
                    relative_path: path,
                    start_time_s: start,
                    end_time_s: start + 10,
                    motion_count: u32::from(motion),
                    object_count: 0,
                    has_alert: false,
                    has_detection: false,
                    segment_size_bytes: 1000,
                    protected,
                }
            })
            .collect();
        let db = StorageDb::open_in_memory().expect("db");
        db.insert_segments_batch(&rows).expect("rows");
        (root, db, rows)
    };
    let left = |root: &Path, rows: &[NewRecordingSegment]| -> Vec<usize> {
        (0..rows.len())
            .filter(|&i| root.join(&rows[i].relative_path).exists())
            .collect()
    };
    let cfg = retention_config();
    let (root, db, rows) = setup();
    reap_segments(&db, root.path(), &cam, &cfg, now, 10_000).expect("expiry");
    assert_eq!(left(root.path(), &rows), [1, 2, 3, 5, 6]);

    // One more segment would be enough, but the rest of its GOP goes with it.
    let (root, db, rows) = setup();
    let report = reap_segments(&db, root.path(), &cam, &cfg, now, 2_900).expect("low disk");
    assert_eq!((report.expired_deleted, report.emergency_deleted), (2, 3));
    assert_eq!(left(root.path(), &rows), [5, 6]);
}

// @REQ-REC-002 @REQ-REC-001
#[test]
fn a_camera_that_never_repeats_its_keyframe_still_expires() {
    let now = 100 * 86_400;
    let cam = CameraId::new("endless").expect("camera");
    let cfg = retention_config();
    let kept = |first: &str, newest_age: i64, free: u64| {
        let root = tempfile::tempdir().expect("directory");
        fs::create_dir(root.path().join("endless")).expect("camera");
        // Eleven half-hourly pieces of a single GOP.
        let rows: Vec<_> = (0..11)
            .map(|i| {
                let start = now - newest_age - (10 - i) * 1800;
                let kind = if i == 0 { first } else { "cv1c" };
                let path = format!("endless/{kind}_{start}_{}_9_{i:016}.mp4", start + 20);
                fs::write(root.path().join(&path), vec![0; 1000]).expect("file");
                NewRecordingSegment {
                    camera_id: cam.clone(),
                    relative_path: path,
                    start_time_s: start,
                    end_time_s: start + 20,
                    motion_count: 0,
                    object_count: 0,
                    has_alert: false,
                    has_detection: false,
                    segment_size_bytes: 1000,
                    protected: false,
                }
            })
            .collect();
        let db = StorageDb::open_in_memory().expect("db");
        db.insert_segments_batch(&rows).expect("rows");
        reap_segments(&db, root.path(), &cam, &cfg, now, free).expect("reap");
        (0..rows.len())
            .filter(|&i| root.path().join(&rows[i].relative_path).exists())
            .collect::<Vec<_>>()
    };
    // The keyframe itself may already have expired.
    for first in ["cv1", "cv1c"] {
        // Only the newest is current. It keeps the hour before it.
        assert_eq!(kept(first, 3 * 86_400, 10_000), [8, 9, 10]);
        // Two deletions suffice. The rest of the first hour goes, not the archive.
        assert_eq!(kept(first, 0, 4_000), (3..11).collect::<Vec<_>>());
    }
}
