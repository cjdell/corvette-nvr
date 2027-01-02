//! Synchronous recording operations, always called at startup or on blocking workers.
mod activity;
mod gallery;
pub(crate) use activity::{Activity, Observation, Reporter};
pub(crate) use gallery::{Capture, Gallery, Image, Improvement, Snapshots};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use corvette_config::{RecordDefaults, StorageConfig};
use corvette_domain::CameraId;
use corvette_media::EncodedPacket;
use corvette_runtime::{FlushHook, RuntimeError, supervisor::BoxFuture};
use corvette_security::confine_relative_path;
use corvette_storage::{
    NewRecordingSegment, ReapReport, RecorderConfig, RetentionConfig, SegmentRecorder, StorageDb,
    StorageError, reap_all_segments_with_report,
};

const LOW_DISK_BYTES: u64 = 268_435_456;
const EMERGENCY_WARNING_INTERVAL: Duration = Duration::from_secs(300);

pub(crate) struct Archive {
    pub(crate) root: PathBuf,
    pub(crate) db: Arc<StorageDb>,
    pub(crate) gallery: Gallery,
    pub(crate) policies: BTreeMap<CameraId, RetentionConfig>,
    // Recovery may remove partial files. Exclude a second writer until the last I/O completes.
    _lock: File,
}

fn child(root: &Path, name: &Path) -> Result<PathBuf, StorageError> {
    let path = confine_relative_path(root, name)?;
    if path.is_symlink() {
        return Err(StorageError::InvalidConfig("linked storage path".into()));
    }
    Ok(path)
}

impl Archive {
    #[cfg(test)]
    pub(crate) fn open(
        base: &Path,
        cfg: &StorageConfig,
        snapshot_bytes: usize,
    ) -> Result<Arc<Self>, StorageError> {
        Self::open_with_policies(base, cfg, snapshot_bytes, BTreeMap::new())
    }

    pub(crate) fn open_with_policies(
        base: &Path,
        cfg: &StorageConfig,
        snapshot_bytes: usize,
        policies: BTreeMap<CameraId, RetentionConfig>,
    ) -> Result<Arc<Self>, StorageError> {
        let root = child(base, &cfg.directory)?;
        fs::create_dir_all(&root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(child(&root, Path::new(".writer.lock"))?)?;
        lock.try_lock()
            .map_err(|_| StorageError::InvalidConfig("recording directory busy".into()))?;
        for name in [
            "index.sqlite-wal",
            "index.sqlite-shm",
            "index.sqlite-journal",
        ] {
            child(&root, Path::new(name))?;
        }
        let db = StorageDb::open(&child(&root, Path::new("index.sqlite"))?)?;
        Ok(Arc::new(Self {
            root,
            db: Arc::new(db),
            gallery: Gallery::new(snapshot_bytes),
            policies,
            _lock: lock,
        }))
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub(crate) fn retention(policy: &RecordDefaults) -> RetentionConfig {
    RetentionConfig {
        continuous_days: policy.continuous_days,
        motion_days: policy.motion_days,
        alerts_days: policy.alerts_days,
        detections_days: policy.detections_days,
        emergency_free_min_bytes: LOW_DISK_BYTES,
        emergency_high_water_bytes: 536_870_912,
    }
}

#[derive(Default)]
struct EmergencyWarning {
    last: Option<Instant>,
    pending_segments: usize,
    pending_bytes: u64,
}

impl EmergencyWarning {
    fn emit(&mut self, report: &ReapReport, now: Instant) {
        self.pending_segments = self
            .pending_segments
            .saturating_add(report.emergency_deleted);
        self.pending_bytes = self
            .pending_bytes
            .saturating_add(report.emergency_bytes_reclaimed);
        if self.pending_segments == 0 {
            return;
        }
        let elapsed = match self.last {
            Some(last) => now.checked_duration_since(last).unwrap_or(Duration::ZERO),
            None => EMERGENCY_WARNING_INTERVAL,
        };
        if elapsed < EMERGENCY_WARNING_INTERVAL {
            return;
        }
        self.last = Some(now);
        self.log_pending();
    }

    fn log_pending(&mut self) {
        if self.pending_segments == 0 {
            return;
        }
        let segments = std::mem::take(&mut self.pending_segments);
        let bytes = std::mem::take(&mut self.pending_bytes);
        tracing::warn!(segments, bytes, "emergency cleanup removed recordings");
    }
}

impl Drop for EmergencyWarning {
    fn drop(&mut self) {
        // A writer can disappear before the next reaper pass. Do not lose
        // removals that were suppressed by the normal rate limit.
        self.log_pending();
    }
}

fn extend_absolute_end(absolute: &mut std::ops::Range<i64>, end: i64) -> bool {
    if absolute.start < end {
        absolute.end = end;
        true
    } else {
        false
    }
}

fn available(root: &Path) -> std::io::Result<u64> {
    #[cfg(unix)]
    {
        let info = rustix::fs::statvfs(root)?;
        Ok(info.f_bavail.saturating_mul(info.f_frsize))
    }
    #[cfg(not(unix))]
    {
        // Age-based retention only where we cannot probe the volume.
        let _ = root;
        Ok(u64::MAX)
    }
}

struct Writer {
    archive: Arc<Archive>,
    camera: CameraId,
    policy: RetentionConfig,
    segment_us: i64,
    recorder: Option<SegmentRecorder>,
    pending: Vec<NewRecordingSegment>,
    activity: Option<Activity>,
    emergency_warning: EmergencyWarning,
}

impl Writer {
    fn reap(&mut self) -> Result<(), StorageError> {
        let root = &self.archive.root;
        let (report, result) = reap_all_segments_with_report(
            &self.archive.db,
            root,
            &self.archive.policies,
            &self.policy,
            unix_now(),
            || available(root),
        );
        self.finish_reap(report, result)
    }

    fn finish_reap(
        &mut self,
        report: ReapReport,
        result: Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.emergency_warning.emit(&report, Instant::now());
        result?;
        // Never let an image that cannot be removed fail a recording retry.
        if let Err(error) = self.archive.db.reap_snapshots(
            &self.archive.root,
            &self.camera,
            &self.policy,
            unix_now(),
        ) {
            tracing::warn!(camera = %self.camera, %error, "snapshot expiry failed");
        }
        Ok(())
    }

    fn push(&mut self, packet: &Arc<EncodedPacket>) -> Result<(), StorageError> {
        let recorder = match &mut self.recorder {
            Some(recorder) => recorder,
            None => {
                let desc = &packet
                    .video
                    .as_ref()
                    .ok_or_else(|| StorageError::InvalidConfig("missing video".into()))?
                    .descriptor;
                self.recorder.insert(SegmentRecorder::new(RecorderConfig {
                    camera_id: self.camera.clone(),
                    recordings_root: self.archive.root.clone(),
                    segment_duration_us: self.segment_us,
                    codec: desc.codec,
                    dimensions: desc
                        .dimensions
                        .ok_or_else(|| StorageError::InvalidConfig("missing dimensions".into()))?,
                    timescale: desc.clock_rate,
                    extradata: desc.extradata.clone(),
                })?)
            }
        };
        let db = Arc::clone(&self.archive.db);
        let camera_lock = db.recording_lock(&self.camera);
        let _camera = camera_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = Self::capture(
            &mut self.activity,
            &mut self.pending,
            recorder,
            Some(packet),
            |recorder| recorder.push_packet(packet),
        );
        self.sync_pin();
        result
    }

    fn sync_pin(&mut self) {
        let mut heads = BTreeSet::new();
        if let Some(recorder) = &self.recorder
            && let Some(head) = recorder.retention_head()
        {
            heads.insert(head);
        }
        heads.extend(self.pending.iter().map(|row| row.start_time_s));
        if heads.is_empty() {
            self.archive.db.clear_recording_pins(&self.camera);
        } else {
            self.archive.db.set_recording_pins(&self.camera, heads);
        }
    }

    // Rotation (including a change of stream parameters) can replace the open
    // samples, so take the same pre-operation snapshot for push and final flush.
    fn capture(
        activity: &mut Option<Activity>,
        pending: &mut Vec<NewRecordingSegment>,
        recorder: &mut SegmentRecorder,
        packet: Option<&Arc<EncodedPacket>>,
        op: impl FnOnce(&mut SegmentRecorder) -> Result<Option<NewRecordingSegment>, StorageError>,
    ) -> Result<(), StorageError> {
        let span = activity.as_ref().and_then(|_| recorder.sample_span());
        if let Some(mut row) = op(recorder)? {
            if let Some(activity) = activity.as_mut() {
                let mut span = span
                    .ok_or_else(|| StorageError::InvalidConfig("missing recording span".into()))?;
                let rotation_end = packet.and_then(|packet| recorder.rotation_end(packet, &span));
                if let (Some(absolute), Some(end)) = (span.absolute.as_mut(), rotation_end)
                    && !extend_absolute_end(absolute, end)
                {
                    span.absolute = None;
                }
                row = activity.close(span, row);
            }
            pending.push(row);
        }
        if let (Some(activity), Some(video)) = (
            activity.as_mut(),
            packet.and_then(|packet| packet.video.as_ref()),
        ) {
            activity.follow(video);
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<(), StorageError> {
        let db = Arc::clone(&self.archive.db);
        let camera_lock = db.recording_lock(&self.camera);
        let _camera = camera_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        db.commit_recordings_locked(&self.archive.root, &self.pending)?;
        self.pending.clear();
        self.sync_pin();
        if let Some(activity) = &mut self.activity {
            activity.persist(&self.archive.db)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), StorageError> {
        if self.recorder.is_some() {
            let db = Arc::clone(&self.archive.db);
            let camera_lock = db.recording_lock(&self.camera);
            let _camera = camera_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = if let Some(recorder) = &mut self.recorder {
                Self::capture(
                    &mut self.activity,
                    &mut self.pending,
                    recorder,
                    None,
                    SegmentRecorder::flush,
                )
            } else {
                Ok(())
            };
            self.sync_pin();
            result?;
            self.recorder = None;
        }
        self.commit()?;
        if let Some(activity) = &mut self.activity {
            activity.reset();
        }
        Ok(())
    }
}

// Preserve the recorder and uncommitted rows across supervisor restarts. Only one
// batch can be in flight per camera. Never retry an already consumed packet.
#[derive(Clone)]
pub(crate) struct Recording(Arc<Mutex<Writer>>);

impl Recording {
    pub(crate) fn recover(
        archive: Arc<Archive>,
        camera: CameraId,
        policy: &RecordDefaults,
        config: &StorageConfig,
        activity: Option<Activity>,
    ) -> Result<Self, StorageError> {
        let camera_lock = archive.db.recording_lock(&camera);
        let _camera = camera_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        archive
            .db
            .recover_recordings_locked(&archive.root, &camera)?;
        let mut writer = Writer {
            activity,
            archive,
            camera,
            policy: retention(policy),
            segment_us: i64::from(config.segment_seconds) * 1_000_000,
            recorder: None,
            pending: Vec::new(),
            emergency_warning: EmergencyWarning::default(),
        };
        writer.sync_pin();
        Ok(Self(Arc::new(Mutex::new(writer))))
    }

    async fn disk(
        &self,
        op: impl FnOnce(&mut Writer) -> Result<(), StorageError> + Send + 'static,
    ) -> Result<(), RuntimeError> {
        let state = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut writer = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            op(&mut writer).map_err(|_| {
                RuntimeError::WorkerFailed(format!("recording I/O failed for {}", writer.camera))
            })
        })
        .await
        .map_err(|_| RuntimeError::WorkerFailed("recording task failed".into()))?
    }

    pub(crate) fn admit(&self, generation: u64) {
        let mut writer = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(activity) = &mut writer.activity {
            activity.admit(generation);
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut writer = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(activity) = &mut writer.activity {
            activity.invalidate();
        }
    }

    pub(crate) async fn write(&self, packets: Vec<Arc<EncodedPacket>>) -> Result<(), RuntimeError> {
        self.disk(move |writer| {
            for packet in packets {
                match writer.push(&packet) {
                    Err(StorageError::Io(_)) => {
                        writer.reap()?;
                        writer.push(&packet)?;
                    }
                    result => result?,
                }
            }
            writer.commit()
        })
        .await
    }

    pub(crate) async fn reap(&self) -> Result<(), RuntimeError> {
        let (archive, policy) = {
            let writer = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (writer.archive.clone(), writer.policy)
        };
        let root = archive.root.clone();
        let (report, result) = tokio::task::spawn_blocking(move || {
            reap_all_segments_with_report(
                &archive.db,
                &root,
                &archive.policies,
                &policy,
                unix_now(),
                || available(&root),
            )
        })
        .await
        .map_err(|_| RuntimeError::WorkerFailed("recording retention task failed".into()))?;
        self.disk(move |writer| writer.finish_reap(report, result))
            .await
    }

    pub(crate) async fn finish(&self) -> Result<(), RuntimeError> {
        self.disk(Writer::finish).await
    }
}

impl FlushHook for Recording {
    fn name(&self) -> &'static str {
        "recording"
    }

    fn flush(&self) -> BoxFuture<'static, Result<(), RuntimeError>> {
        let state = self.clone();
        Box::pin(async move { state.finish().await })
    }
}

#[cfg(all(test, unix))]
#[test]
#[allow(clippy::expect_used)]
// @REQ-REC-002
fn missing_volume_is_an_error_not_a_low_disk_signal() {
    let dir = tempfile::tempdir().expect("root");
    assert!(available(dir.path()).expect("volume statistics") > 1);
    assert!(available(&dir.path().join("absent")).is_err());
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;
    use corvette_media::{MediaCodec, StreamDescriptor, VideoDimensions, VideoStream};
    use corvette_storage::reap_segments_with_report;
    use corvette_storage::recorder::SampleSpan;

    fn packet_for(camera: &CameraId, video: &Arc<VideoStream>, pts_us: i64) -> Arc<EncodedPacket> {
        Arc::new(EncodedPacket {
            camera_id: camera.clone(),
            role: corvette_domain::StreamRole::Record,
            codec: MediaCodec::H264,
            video: Some(video.clone()),
            pts_us,
            dts_us: pts_us,
            is_keyframe: true,
            payload: vec![1].into(),
        })
    }

    fn packet(video: &Arc<VideoStream>, pts_us: i64) -> Arc<EncodedPacket> {
        packet_for(&CameraId::new("door").expect("camera"), video, pts_us)
    }

    fn test_stream(start_unix_us: i64) -> Arc<VideoStream> {
        Arc::new(VideoStream {
            parameters: None,
            start_unix_us,
            descriptor: StreamDescriptor {
                codec: MediaCodec::H264,
                dimensions: Some(VideoDimensions::new(32, 32).expect("dimensions")),
                clock_rate: 90_000,
                extradata: vec![1, 66, 0, 10].into(),
            },
        })
    }

    fn test_recording(dir: &Path, camera: CameraId) -> (Arc<Archive>, Recording) {
        let config = StorageConfig {
            directory: "recordings".into(),
            queue_packets: 32,
            segment_seconds: 1,
        };
        let archive =
            Archive::open_with_policies(dir, &config, 0, BTreeMap::new()).expect("archive");
        let recording = Recording::recover(
            archive.clone(),
            camera,
            &RecordDefaults::default(),
            &config,
            None,
        )
        .expect("recording");
        (archive, recording)
    }

    fn emergency_reap(archive: &Archive) -> ReapReport {
        let mut pressure = retention(&RecordDefaults::default());
        pressure.emergency_free_min_bytes = 1;
        pressure.emergency_high_water_bytes = u64::MAX;
        let (report, result) = reap_all_segments_with_report(
            &archive.db,
            &archive.root,
            &BTreeMap::new(),
            &pressure,
            0,
            || Ok(0),
        );
        assert!(result.is_ok());
        report
    }

    // @REQ-REC-002
    #[test]
    fn empty_rotation_boundary_is_not_extended() {
        let mut absolute = 1_000_000..1_000_000;
        assert!(!extend_absolute_end(&mut absolute, 1_000_000));
        assert_eq!(absolute, 1_000_000..1_000_000);
    }

    // @REQ-REC-002
    #[test]
    fn emergency_warning_logs_counts_and_throttles_repeats() {
        let log = tempfile::NamedTempFile::new().expect("log");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(log.reopen().expect("writer"))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let start = Instant::now();
        let mut warning = EmergencyWarning::default();
        let mut report = ReapReport::default();
        warning.emit(&report, start);
        report.expired_deleted = 1;
        report.bytes_reclaimed = 100;
        warning.emit(&report, start);
        report.emergency_deleted = 2;
        report.emergency_bytes_reclaimed = 200;
        warning.emit(&report, start);
        report.emergency_deleted = 1;
        report.emergency_bytes_reclaimed = 50;
        warning.emit(&report, start + Duration::from_secs(1));
        report.emergency_deleted = 2;
        report.emergency_bytes_reclaimed = 75;
        warning.emit(&report, start + Duration::from_secs(2));
        warning.emit(&ReapReport::default(), start + Duration::from_secs(300));
        let messages = std::fs::read_to_string(log.path()).expect("messages");
        assert_eq!(
            messages
                .matches("emergency cleanup removed recordings")
                .count(),
            2
        );
        assert!(messages.contains("WARN"), "{messages}");
        assert!(messages.contains("segments=2"), "{messages}");
        assert!(messages.contains("bytes=200"), "{messages}");
        assert!(messages.contains("segments=3"), "{messages}");
        assert!(messages.contains("bytes=125"), "{messages}");
        assert!(!messages.contains("bytes=100"), "{messages}");
        assert!(!messages.contains("bytes=50"), "{messages}");
    }

    // @REQ-REC-002
    #[test]
    fn emergency_warning_flushes_pending_counts_when_writer_drops() {
        let log = tempfile::NamedTempFile::new().expect("log");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(log.reopen().expect("writer"))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let start = Instant::now();
        {
            let mut warning = EmergencyWarning::default();
            let mut report = ReapReport {
                emergency_deleted: 2,
                emergency_bytes_reclaimed: 200,
                ..ReapReport::default()
            };
            warning.emit(&report, start);
            report.emergency_deleted = 1;
            report.emergency_bytes_reclaimed = 50;
            warning.emit(&report, start + Duration::from_secs(1));
        }
        let messages = std::fs::read_to_string(log.path()).expect("messages");
        assert_eq!(
            messages
                .matches("emergency cleanup removed recordings")
                .count(),
            2
        );
        assert!(messages.contains("segments=2"), "{messages}");
        assert!(messages.contains("bytes=200"), "{messages}");
        assert!(messages.contains("segments=1"), "{messages}");
        assert!(messages.contains("bytes=50"), "{messages}");
    }

    // @REQ-REC-002
    #[test]
    fn rotation_uses_an_exclusive_absolute_boundary() {
        for (rotation_pts, detect_pts, expected) in [
            (1_000_000, 1_000_000, 1),
            (1_000_000, 1_500_000, 0),
            (60_000_000, 30_000_000, 0),
        ] {
            let dir = tempfile::tempdir().expect("root");
            let camera = CameraId::new("door").expect("camera");
            let record = Arc::new(VideoStream {
                parameters: None,
                start_unix_us: 1_000_000,
                descriptor: StreamDescriptor {
                    codec: MediaCodec::H264,
                    dimensions: Some(VideoDimensions::new(32, 32).expect("dimensions")),
                    clock_rate: 90_000,
                    extradata: vec![1, 66, 0, 10].into(),
                },
            });
            let detect = Arc::new(VideoStream {
                parameters: None,
                start_unix_us: 500_000,
                descriptor: record.descriptor.clone(),
            });
            let mut reporter = Reporter::default();
            let mut activity = reporter.subscribe(2, true);
            activity.admit(1);
            reporter.observe(Some(&detect), 1);
            reporter.report(Some(&detect), detect_pts, 1, Observation::Motion);
            let mut recorder = SegmentRecorder::new(RecorderConfig {
                camera_id: camera,
                recordings_root: dir.path().to_path_buf(),
                segment_duration_us: 1_000_000,
                codec: MediaCodec::H264,
                dimensions: VideoDimensions::new(32, 32).expect("dimensions"),
                timescale: 90_000,
                extradata: vec![1, 66, 0, 10].into(),
            })
            .expect("recorder");
            let mut pending = Vec::new();
            let mut activity = Some(activity);
            Writer::capture(
                &mut activity,
                &mut pending,
                &mut recorder,
                Some(&packet(&record, 0)),
                |recorder| recorder.push_packet(&packet(&record, 0)),
            )
            .expect("first packet");
            Writer::capture(
                &mut activity,
                &mut pending,
                &mut recorder,
                Some(&packet(&record, rotation_pts)),
                |recorder| recorder.push_packet(&packet(&record, rotation_pts)),
            )
            .expect("rotation");
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].motion_count, expected);
        }
    }

    // @REQ-REC-002
    #[test]
    fn rotation_end_rejects_gaps_and_other_streams() {
        let dir = tempfile::tempdir().expect("root");
        let record = Arc::new(VideoStream {
            parameters: None,
            start_unix_us: 1_000_000,
            descriptor: StreamDescriptor {
                codec: MediaCodec::H264,
                dimensions: Some(VideoDimensions::new(32, 32).expect("dimensions")),
                clock_rate: 90_000,
                extradata: vec![1, 66, 0, 10].into(),
            },
        });
        let recorder = SegmentRecorder::new(RecorderConfig {
            camera_id: CameraId::new("door").expect("camera"),
            recordings_root: dir.path().to_path_buf(),
            segment_duration_us: 1_000_000,
            codec: MediaCodec::H264,
            dimensions: VideoDimensions::new(32, 32).expect("dimensions"),
            timescale: 90_000,
            extradata: vec![1, 66, 0, 10].into(),
        })
        .expect("recorder");
        let span = SampleSpan {
            video: Arc::downgrade(&record),
            pts: 0..=0,
            absolute: None,
        };
        assert_eq!(
            recorder.rotation_end(&packet(&record, 10_000_000), &span),
            Some(11_000_000)
        );
        assert_eq!(
            recorder.rotation_end(&packet(&record, 1_000_000), &span),
            Some(2_000_000)
        );
        assert_eq!(
            recorder.rotation_end(&packet(&record, 10_000_001), &span),
            None
        );
        let other = Arc::new((*record).clone());
        assert_eq!(
            recorder.rotation_end(&packet(&other, 1_000_000), &span),
            None
        );
        // A dependent frame continues the same footage, however late it is.
        let mut non_keyframe = packet(&record, 10_000_001);
        Arc::get_mut(&mut non_keyframe)
            .expect("unique packet")
            .is_keyframe = false;
        assert_eq!(
            recorder.rotation_end(&non_keyframe, &span),
            Some(11_000_001)
        );
        let offset_span = SampleSpan {
            video: Arc::downgrade(&record),
            pts: 1_000_000..=1_000_000,
            absolute: None,
        };
        assert_eq!(
            recorder.rotation_end(&packet(&record, 2_000_000), &offset_span),
            Some(3_000_000)
        );
    }

    // @REQ-REC-001 @REQ-REC-002
    #[test]
    fn recording_invalidate_clears_independent_pending_evidence() {
        let dir = tempfile::tempdir().expect("root");
        let config = StorageConfig::default();
        let archive = Archive::open(dir.path(), &config, 0).expect("archive");
        let camera = CameraId::new("door").expect("camera");
        let segment = |name: &str| NewRecordingSegment {
            camera_id: camera.clone(),
            relative_path: format!("door/{name}.mp4"),
            start_time_s: 1,
            end_time_s: 2,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            protected: false,
            segment_size_bytes: 1,
        };
        let stream = |start_unix_us| {
            Arc::new(VideoStream {
                parameters: None,
                start_unix_us,
                descriptor: StreamDescriptor {
                    codec: MediaCodec::H264,
                    dimensions: Some(VideoDimensions::new(32, 32).expect("dimensions")),
                    clock_rate: 90_000,
                    extradata: vec![1, 66, 0, 10].into(),
                },
            })
        };
        let record = stream(1_000_000);
        let next_record = stream(10_000_000);
        let detect = stream(2_000_000);
        let mut reporter = Reporter::default();
        let activity = reporter.subscribe(2, true);
        let recording = Recording::recover(
            archive,
            camera.clone(),
            &RecordDefaults::default(),
            &config,
            Some(activity),
        )
        .expect("recording");
        recording.admit(1);
        reporter.observe(Some(&detect), 1);
        let _ = recording
            .0
            .lock()
            .expect("writer")
            .activity
            .as_mut()
            .expect("activity")
            .close(
                SampleSpan {
                    video: Arc::downgrade(&record),
                    pts: 0..=1_000_000,
                    absolute: None,
                },
                segment("sync"),
            );
        reporter.report(Some(&detect), 500_000, 1, Observation::Motion);
        let first = recording
            .0
            .lock()
            .expect("writer")
            .activity
            .as_mut()
            .expect("activity")
            .close(
                SampleSpan {
                    video: Arc::downgrade(&record),
                    pts: 0..=1_000_000,
                    absolute: Some(1_000_000..3_000_000),
                },
                segment("first"),
            );
        assert_eq!(first.motion_count, 1);
        reporter.report(Some(&detect), 9_000_000, 1, Observation::Motion);
        recording.invalidate();
        let row = recording
            .0
            .lock()
            .expect("writer")
            .activity
            .as_mut()
            .expect("activity")
            .close(
                SampleSpan {
                    video: Arc::downgrade(&next_record),
                    pts: 0..=1_000_000,
                    absolute: Some(10_000_000..12_000_000),
                },
                segment("second"),
            );
        assert_eq!(row.motion_count, 0);
    }

    // @REQ-REC-002 @REQ-ING-006
    #[test]
    fn first_segment_after_a_recording_gap_keeps_its_own_evidence() {
        for independent in [true, false] {
            let dir = tempfile::tempdir().expect("root");
            let stream = |start_unix_us| {
                Arc::new(VideoStream {
                    parameters: None,
                    start_unix_us,
                    descriptor: StreamDescriptor {
                        codec: MediaCodec::H264,
                        dimensions: Some(VideoDimensions::new(32, 32).expect("dimensions")),
                        clock_rate: 90_000,
                        extradata: vec![1, 66, 0, 10].into(),
                    },
                })
            };
            let (first, second) = (stream(1_000_000), stream(10_000_000));
            let detect = if independent {
                stream(1_000_000)
            } else {
                second.clone()
            };
            let mut reporter = Reporter::default();
            let mut activity = reporter.subscribe(2, independent);
            activity.admit(1);
            let mut recorder = SegmentRecorder::new(RecorderConfig {
                camera_id: CameraId::new("door").expect("camera"),
                recordings_root: dir.path().to_path_buf(),
                segment_duration_us: 1_000_000,
                codec: MediaCodec::H264,
                dimensions: VideoDimensions::new(32, 32).expect("dimensions"),
                timescale: 90_000,
                extradata: vec![1, 66, 0, 10].into(),
            })
            .expect("recorder");
            let (mut activity, mut pending) = (Some(activity), Vec::new());
            let mut push = |next: Arc<EncodedPacket>| {
                Writer::capture(
                    &mut activity,
                    &mut pending,
                    &mut recorder,
                    Some(&next),
                    |recorder| recorder.push_packet(&next),
                )
                .expect("push");
                pending.len()
            };
            assert_eq!(push(packet(&first, 0)), 0);
            // The new stream closes the old segment and opens its own.
            assert_eq!(push(packet(&second, 0)), 1);
            reporter.observe(Some(&detect), 1);
            let pts = if independent { 9_500_000 } else { 0 };
            reporter.report(Some(&detect), pts, 1, Observation::Motion);
            assert_eq!(push(packet(&second, 1_000_000)), 2);
            assert_eq!(pending[1].motion_count, 1, "independent={independent}");
        }
    }

    // @REQ-REC-002
    #[test]
    fn writer_pins_active_and_pending_chains_until_finish() {
        let dir = tempfile::tempdir().expect("root");
        let camera = CameraId::new("door").expect("camera");
        let (archive, recording) = test_recording(dir.path(), camera.clone());
        let stream = test_stream(5_123_456);
        {
            let mut writer = recording.0.lock().expect("writer");
            writer.push(&packet(&stream, 2_345_678)).expect("first");
            assert_eq!(
                writer.recorder.as_ref().expect("recorder").retention_head(),
                Some(7)
            );
            writer.push(&packet(&stream, 3_456_789)).expect("rotate");
            assert_eq!(
                writer.recorder.as_ref().expect("recorder").retention_head(),
                Some(8)
            );
            assert_eq!(writer.pending.len(), 1);
            assert_eq!(writer.pending[0].start_time_s, 7);
            writer.commit().expect("commit");
        }
        let report = emergency_reap(&archive);
        assert_eq!(report.emergency_deleted, 0);
        assert_eq!(
            archive
                .db
                .list_segments_for_camera(&CameraId::new("door").expect("camera"))
                .expect("rows")
                .len(),
            1
        );
        recording
            .0
            .lock()
            .expect("writer")
            .finish()
            .expect("finish");
        let report = emergency_reap(&archive);
        assert!(report.emergency_deleted >= 1);
        assert!(
            archive
                .db
                .list_segments_for_camera(&CameraId::new("door").expect("camera"))
                .expect("rows")
                .is_empty()
        );
    }

    // @REQ-REC-002
    #[test]
    fn writer_keeps_pins_after_a_failed_index_commit() {
        let dir = tempfile::tempdir().expect("root");
        let camera = CameraId::new("door").expect("camera");
        let (archive, recording) = test_recording(dir.path(), camera.clone());
        let stream = test_stream(5_123_456);
        let (relative_path, contents) = {
            let mut writer = recording.0.lock().expect("writer");
            writer.push(&packet(&stream, 2_345_678)).expect("first");
            assert_eq!(
                writer.recorder.as_ref().expect("recorder").retention_head(),
                Some(7)
            );
            writer.push(&packet(&stream, 3_456_789)).expect("rotate");
            assert_eq!(
                writer.recorder.as_ref().expect("recorder").retention_head(),
                Some(8)
            );
            writer.commit().expect("first commit");
            writer
                .push(&packet(&stream, 4_567_890))
                .expect("second rotate");
            assert_eq!(
                writer.recorder.as_ref().expect("recorder").retention_head(),
                Some(9)
            );
            let row = writer.pending[0].clone();
            let path = archive.root.join(&row.relative_path);
            let contents = fs::read(&path).expect("published contents");
            fs::remove_file(path).expect("remove published file");
            assert!(writer.commit().is_err());
            (row.relative_path, contents)
        };
        let report = emergency_reap(&archive);
        assert_eq!(report.emergency_deleted, 0);
        assert_eq!(
            archive
                .db
                .list_segments_for_camera(&camera)
                .expect("rows")
                .len(),
            1
        );
        fs::write(archive.root.join(relative_path), contents).expect("restore");
        recording
            .0
            .lock()
            .expect("writer")
            .commit()
            .expect("commit");
        recording
            .0
            .lock()
            .expect("writer")
            .finish()
            .expect("finish");
        let report = emergency_reap(&archive);
        assert!(report.emergency_deleted >= 1);
    }

    // @REQ-REC-002
    #[test]
    fn per_camera_publication_lock_does_not_stall_other_cameras() {
        let dir = tempfile::tempdir().expect("root");
        let config = StorageConfig {
            directory: "recordings".into(),
            queue_packets: 32,
            segment_seconds: 1,
        };
        let archive =
            Archive::open_with_policies(dir.path(), &config, 0, BTreeMap::new()).expect("archive");
        let a = CameraId::new("a").expect("camera a");
        let b = CameraId::new("b").expect("camera b");
        let recording_a = Recording::recover(
            archive.clone(),
            a.clone(),
            &RecordDefaults::default(),
            &config,
            None,
        )
        .expect("recording a");
        let recording_b = Recording::recover(
            archive.clone(),
            b.clone(),
            &RecordDefaults::default(),
            &config,
            None,
        )
        .expect("recording b");
        let stream_a = test_stream(5_123_456);
        let stream_b = test_stream(9_876_543);
        let a_lock = archive.db.recording_lock(&a);
        let a_guard = a_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (a_tx, a_rx) = std::sync::mpsc::channel();
        let a_handle = std::thread::spawn({
            let recording = recording_a.clone();
            let packet = packet_for(&a, &stream_a, 2_345_678);
            move || {
                let mut writer = recording.0.lock().expect("writer a");
                writer.push(&packet).expect("push a");
                a_tx.send(()).expect("signal a");
            }
        });
        let (b_tx, b_rx) = std::sync::mpsc::channel();
        let b_handle = std::thread::spawn({
            let recording = recording_b.clone();
            let archive = archive.clone();
            let b = b.clone();
            move || {
                let mut writer = recording.0.lock().expect("writer b");
                writer
                    .push(&packet_for(&b, &stream_b, 2_345_678))
                    .expect("first b");
                assert_eq!(
                    writer.recorder.as_ref().expect("recorder").retention_head(),
                    Some(12)
                );
                writer
                    .push(&packet_for(&b, &stream_b, 3_456_789))
                    .expect("rotate b");
                writer.commit().expect("commit b");
                let (report, result) = reap_segments_with_report(
                    &archive.db,
                    &archive.root,
                    &b,
                    &retention(&RecordDefaults::default()),
                    0,
                    0,
                );
                assert!(result.is_ok());
                assert_eq!(report.emergency_deleted, 0);
                assert_eq!(
                    archive.db.list_segments_for_camera(&b).expect("rows").len(),
                    1
                );
                b_tx.send(()).expect("signal b");
            }
        });
        b_rx.recv_timeout(Duration::from_secs(2))
            .expect("camera b continued while camera a was blocked");
        assert!(a_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(a_guard);
        a_rx.recv_timeout(Duration::from_secs(2))
            .expect("camera a continued after its lock was released");
        a_handle.join().expect("join a");
        b_handle.join().expect("join b");
    }

    // @REQ-REC-002
    #[test]
    fn writer_reap_recovers_snapshot_cleanup() {
        let dir = tempfile::tempdir().expect("root");
        let camera = CameraId::new("door").expect("camera");
        let (archive, recording) = test_recording(dir.path(), camera.clone());
        let object = CameraId::new("person").expect("object");
        let mut best =
            corvette_storage::snapshot::BestSnapshot::new(camera.clone(), object.clone(), 100)
                .expect("snapshot");
        let info = corvette_storage::snapshot::FrameInfo {
            time_us: 0,
            score: 0.75,
            bbox: corvette_domain::BoundingBox::new(0.1, 0.2, 0.7, 0.9).expect("box"),
        };
        best.consider(info, (1, 1), [1, 2, 3].into())
            .expect("frame");
        archive
            .db
            .publish_snapshot(&archive.root, &best)
            .expect("publish");
        recording.0.lock().expect("writer").reap().expect("reap");
        assert!(
            archive
                .db
                .snapshot(&camera, &object)
                .expect("snapshot")
                .is_none()
        );
    }

    // @REQ-REC-002
    #[tokio::test]
    async fn timer_reap_leaves_writer_available() {
        let dir = tempfile::tempdir().expect("root");
        let camera = CameraId::new("door").expect("camera");
        let (archive, recording) = test_recording(dir.path(), camera);
        let stream = test_stream(5_123_456);
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let cleanup_archive = archive.clone();
        let cleanup_thread = std::thread::spawn(move || {
            let _cleanup = cleanup_archive.db.cleanup_lock();
            acquired_tx.send(()).expect("cleanup acquired");
            release_rx.recv().expect("cleanup release");
        });
        acquired_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cleanup acquisition");
        let reap_recording = recording.clone();
        let reap = tokio::spawn(async move { reap_recording.reap().await });
        tokio::task::yield_now().await;
        let write_recording = recording.clone();
        let packet = packet(&stream, 2_345_678);
        let write = tokio::spawn(async move { write_recording.write(vec![packet]).await });
        let write_result = tokio::time::timeout(Duration::from_secs(2), write)
            .await
            .expect("write timeout")
            .expect("write join");
        assert!(write_result.is_ok());
        release_tx.send(()).expect("release cleanup");
        cleanup_thread.join().expect("join cleanup");
        let reap_result = tokio::time::timeout(Duration::from_secs(2), reap)
            .await
            .expect("reap timeout")
            .expect("reap join");
        assert!(reap_result.is_ok());
    }
}
