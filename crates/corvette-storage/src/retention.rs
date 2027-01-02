//! Tiered retention policy engine (`continuous`, `motion`, `detections`, `alerts`) and emergency reaper.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

use corvette_domain::CameraId;
use corvette_security::confine_relative_path;

use crate::{
    RecordingSegment, StorageDb, StorageError,
    segment_file::{LONGEST_CHAIN_S, continues},
};

pub(crate) const SECONDS_PER_DAY: i64 = 86_400;

/// Tiered retention configuration and emergency disk space thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionConfig {
    /// Days to retain plain continuous segments.
    pub continuous_days: u16,
    /// Days to retain segments with motion.
    pub motion_days: u16,
    /// Days to retain segments with tracked detections.
    pub detections_days: u16,
    /// Days to retain segments with alerts.
    pub alerts_days: u16,
    /// Trigger emergency reaper when free space drops below this byte threshold.
    pub emergency_free_min_bytes: u64,
    /// Reclaim oldest non-protected segments until free space reaches this high-water mark.
    pub emergency_high_water_bytes: u64,
}

impl RetentionConfig {
    /// A snapshot is detection evidence: keep it as long as a quiet segment
    /// carrying a detection. Zero means snapshots are not retained at all.
    #[must_use]
    pub fn snapshot_days(&self) -> u16 {
        self.continuous_days.max(self.detections_days)
    }
}

/// Summary of segments removed during a retention/emergency reap pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReapReport {
    /// Number of segments deleted due to tier expiry.
    pub expired_deleted: usize,
    /// Number of segments deleted due to emergency low-disk pressure.
    pub emergency_deleted: usize,
    /// Total bytes reclaimed from disk.
    pub bytes_reclaimed: u64,
    /// Bytes reclaimed by emergency low-disk cleanup.
    pub emergency_bytes_reclaimed: u64,
}

/// Computes the highest applicable retention days for `seg` under `cfg`.
#[must_use]
pub fn effective_retention_days(seg: &RecordingSegment, cfg: &RetentionConfig) -> u16 {
    let mut days = cfg.continuous_days;
    if seg.motion_count > 0 {
        days = days.max(cfg.motion_days);
    }
    if seg.has_detection {
        days = days.max(cfg.detections_days);
    }
    if seg.has_alert {
        days = days.max(cfg.alerts_days);
    }
    days
}

/// Enforces tiered retention expiry and emergency low-disk reaping for `camera_id`.
///
/// Protected segments (`seg.protected == true`) and files outside `recordings_root` are never deleted.
pub fn reap_segments(
    db: &StorageDb,
    recordings_root: &Path,
    camera_id: &CameraId,
    cfg: &RetentionConfig,
    now_unix_s: i64,
    current_free_bytes: u64,
) -> Result<ReapReport, StorageError> {
    let (report, result) = reap_segments_with_report(
        db,
        recordings_root,
        camera_id,
        cfg,
        now_unix_s,
        current_free_bytes,
    );
    result.map(|()| report)
}

/// Returns the completed deletion report even when a later storage operation fails.
pub fn reap_segments_with_report(
    db: &StorageDb,
    recordings_root: &Path,
    camera_id: &CameraId,
    cfg: &RetentionConfig,
    now_unix_s: i64,
    current_free_bytes: u64,
) -> (ReapReport, Result<(), StorageError>) {
    let _cleanup = db
        .cleanup
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut report = ReapReport::default();
    let context = ReapContext {
        camera_id,
        cfg,
        now_unix_s,
        current_free_bytes,
    };
    let result = reap_segments_impl(db, recordings_root, &context, true, &mut report);
    (report, result)
}

struct ReapContext<'a> {
    camera_id: &'a CameraId,
    cfg: &'a RetentionConfig,
    now_unix_s: i64,
    current_free_bytes: u64,
}

fn reap_segments_impl(
    db: &StorageDb,
    recordings_root: &Path,
    context: &ReapContext<'_>,
    emergency: bool,
    report: &mut ReapReport,
) -> Result<(), StorageError> {
    let camera_lock = db.recording_lock(context.camera_id);
    let _camera = camera_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (segments, pinned, current) = {
        let _snapshot = db
            .retention
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let segments = db.list_segments_for_camera(context.camera_id)?;
        let (pinned, current) = retention_sets(
            db,
            context.camera_id,
            &segments,
            context.cfg,
            context.now_unix_s,
        )?;
        (segments, pinned, current)
    };
    let mut delete_ids = Vec::new();
    let mut surviving = Vec::new();

    for seg in segments {
        if pinned.contains(&seg.id) {
            continue;
        }
        if !current.contains(&seg.id) {
            let removed = remove_confined_file(recordings_root, &seg.relative_path)?;
            delete_ids.push(seg.id);
            if removed {
                report.expired_deleted += 1;
                report.bytes_reclaimed = report
                    .bytes_reclaimed
                    .saturating_add(seg.segment_size_bytes);
            }
        } else {
            surviving.push(seg);
        }
    }

    if emergency
        && context
            .current_free_bytes
            .saturating_add(report.bytes_reclaimed)
            < context.cfg.emergency_free_min_bytes
    {
        let mut head = None;
        for seg in surviving {
            // Do not stop halfway: the rest of a long GOP could not be decoded.
            let depends = continues(&seg.relative_path);
            let orphaned =
                depends && head.is_some_and(|start| seg.start_time_s - start <= LONGEST_CHAIN_S);
            if context
                .current_free_bytes
                .saturating_add(report.bytes_reclaimed)
                >= context.cfg.emergency_high_water_bytes
                && !orphaned
            {
                break;
            }
            if !depends || head.is_none() {
                head = Some(seg.start_time_s);
            }
            let removed = remove_confined_file(recordings_root, &seg.relative_path)?;
            delete_ids.push(seg.id);
            if removed {
                report.emergency_deleted += 1;
                report.bytes_reclaimed = report
                    .bytes_reclaimed
                    .saturating_add(seg.segment_size_bytes);
                report.emergency_bytes_reclaimed = report
                    .emergency_bytes_reclaimed
                    .saturating_add(seg.segment_size_bytes);
            }
        }
    }

    if !delete_ids.is_empty() {
        let _exclusive = db
            .retention
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = db.delete_segments_by_ids(&delete_ids)?;
    }
    Ok(())
}

/// Returns the completed deletion report for all cameras, including partial failures.
struct CameraRetention {
    segments: Vec<RecordingSegment>,
    pinned: HashSet<i64>,
    current: HashSet<i64>,
    generation: u64,
}

fn load_camera_retention(
    db: &StorageDb,
    camera_id: &CameraId,
    cfg: &RetentionConfig,
    now_unix_s: i64,
) -> Result<CameraRetention, StorageError> {
    let segments = db.list_segments_for_camera(camera_id)?;
    let (pinned, current) = retention_sets(db, camera_id, &segments, cfg, now_unix_s)?;
    let generation = db.recording_generation();
    Ok(CameraRetention {
        segments,
        pinned,
        current,
        generation,
    })
}

pub fn reap_all_segments_with_report(
    db: &StorageDb,
    recordings_root: &Path,
    policies: &BTreeMap<CameraId, RetentionConfig>,
    pressure: &RetentionConfig,
    now_unix_s: i64,
    current_free_bytes: impl FnOnce() -> std::io::Result<u64>,
) -> (ReapReport, Result<(), StorageError>) {
    let _cleanup = db
        .cleanup
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut report = ReapReport::default();
    let result = (|| -> Result<(), StorageError> {
        let current_free_bytes = current_free_bytes()?;
        let camera_ids = {
            let _snapshot = db
                .retention
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            db.list_segments()?
                .into_iter()
                .map(|segment| segment.camera_id)
                .collect::<BTreeSet<_>>()
        };
        for camera in &camera_ids {
            let cfg = policies
                .get(camera)
                .copied()
                .unwrap_or_else(|| unknown_camera_policy(pressure));
            let context = ReapContext {
                camera_id: camera,
                cfg: &cfg,
                now_unix_s,
                current_free_bytes,
            };
            reap_segments_impl(db, recordings_root, &context, false, &mut report)?;
        }

        let mut states = BTreeMap::new();
        for camera in &camera_ids {
            let cfg = policies
                .get(camera)
                .copied()
                .unwrap_or_else(|| unknown_camera_policy(pressure));
            let camera_lock = db.recording_lock(camera);
            let _camera = camera_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _snapshot = db
                .retention
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            states.insert(
                camera.clone(),
                load_camera_retention(db, camera, &cfg, now_unix_s)?,
            );
        }
        let mut candidates = states
            .values()
            .flat_map(|state| {
                state
                    .segments
                    .iter()
                    .filter(|segment| {
                        !state.pinned.contains(&segment.id) && state.current.contains(&segment.id)
                    })
                    .cloned()
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|segment| (segment.start_time_s, segment.end_time_s, segment.id));

        if current_free_bytes.saturating_add(report.bytes_reclaimed)
            < pressure.emergency_free_min_bytes
        {
            reap_emergency(EmergencyContext {
                db,
                root: recordings_root,
                policies,
                pressure,
                now: now_unix_s,
                free: current_free_bytes,
                report: &mut report,
                states: &mut states,
                candidates,
            })?;
        }
        Ok(())
    })();
    (report, result)
}

const MAX_EMERGENCY_SCAN_PER_PASS: usize = 4096;
const MAX_EMERGENCY_DELETIONS_PER_PASS: usize = 128;

#[derive(Clone, Copy)]
enum ChainHead {
    Deleted(i64),
    Kept,
}

struct EmergencyContext<'a> {
    db: &'a StorageDb,
    root: &'a Path,
    policies: &'a BTreeMap<CameraId, RetentionConfig>,
    pressure: &'a RetentionConfig,
    now: i64,
    free: u64,
    report: &'a mut ReapReport,
    states: &'a mut BTreeMap<CameraId, CameraRetention>,
    candidates: Vec<RecordingSegment>,
}

fn candidate_key(segment: &RecordingSegment) -> (i64, i64, i64) {
    (segment.start_time_s, segment.end_time_s, segment.id)
}

fn chain_info(state: &CameraRetention, segment: &RecordingSegment) -> (usize, bool) {
    let Some(start) = state.segments.iter().position(|row| row.id == segment.id) else {
        return (0, false);
    };
    let mut length = 0;
    let mut complete = true;
    for row in state.segments.iter().skip(start).take_while(|row| {
        row.start_time_s - segment.start_time_s <= LONGEST_CHAIN_S
            && (row.id == segment.id || continues(&row.relative_path))
    }) {
        length += 1;
        complete &= !state.pinned.contains(&row.id) && state.current.contains(&row.id);
    }
    (length, complete)
}

fn has_preceding_keyframe(segments: &[RecordingSegment], segment: &RecordingSegment) -> bool {
    segments
        .iter()
        .rev()
        .any(|row| row.start_time_s < segment.start_time_s && !continues(&row.relative_path))
}

fn emergency_candidates(
    db: &StorageDb,
    all_candidates: &[RecordingSegment],
) -> Vec<RecordingSegment> {
    let cameras = all_candidates
        .iter()
        .map(|segment| segment.camera_id.clone())
        .collect::<BTreeSet<_>>();
    let mut cursors = db
        .cleanup_cursors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for camera in &cameras {
        let cursor = cursors.get(camera).copied();
        let has_after = all_candidates.iter().any(|segment| {
            &segment.camera_id == camera && cursor.is_none_or(|key| candidate_key(segment) > key)
        });
        if !has_after {
            cursors.remove(camera);
        }
    }
    let candidates = all_candidates
        .iter()
        .filter(|segment| {
            cursors
                .get(&segment.camera_id)
                .copied()
                .is_none_or(|key| candidate_key(segment) > key)
        })
        .cloned()
        .collect::<Vec<_>>();
    drop(cursors);
    candidates
}

fn reap_emergency(context: EmergencyContext<'_>) -> Result<(), StorageError> {
    let candidates = emergency_candidates(context.db, &context.candidates);
    let mut heads = BTreeMap::<CameraId, ChainHead>::new();
    let mut work = 0;
    let mut last_keys = BTreeMap::<CameraId, (i64, i64, i64)>::new();
    for (index, candidate) in candidates.into_iter().enumerate() {
        if index >= MAX_EMERGENCY_SCAN_PER_PASS || work >= MAX_EMERGENCY_DELETIONS_PER_PASS {
            break;
        }
        last_keys.insert(candidate.camera_id.clone(), candidate_key(&candidate));
        let camera_lock = context.db.recording_lock(&candidate.camera_id);
        let _camera = camera_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(state) = context.states.get_mut(&candidate.camera_id) else {
            continue;
        };
        if context.db.recording_generation() != state.generation {
            let cfg = context
                .policies
                .get(&candidate.camera_id)
                .copied()
                .unwrap_or_else(|| unknown_camera_policy(context.pressure));
            let _snapshot = context
                .db
                .retention
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *state = load_camera_retention(context.db, &candidate.camera_id, &cfg, context.now)?;
        }
        let Some(segment) = state
            .segments
            .iter()
            .find(|segment| segment.id == candidate.id)
            .cloned()
        else {
            continue;
        };
        if state.pinned.contains(&segment.id) || !state.current.contains(&segment.id) {
            continue;
        }

        let depends = continues(&segment.relative_path);
        let head = heads.get(&segment.camera_id).copied();
        if depends && matches!(head, Some(ChainHead::Kept)) {
            continue;
        }
        if !depends {
            let (chain_len, complete) = chain_info(state, &segment);
            if !complete || chain_len > MAX_EMERGENCY_DELETIONS_PER_PASS - work {
                heads.insert(segment.camera_id.clone(), ChainHead::Kept);
                continue;
            }
        } else if head.is_none() && has_preceding_keyframe(&state.segments, &segment) {
            heads.insert(segment.camera_id.clone(), ChainHead::Kept);
            continue;
        }
        let orphaned = depends
            && matches!(head, Some(ChainHead::Deleted(start)) if segment.start_time_s - start <= LONGEST_CHAIN_S);
        let target_reached = context.free.saturating_add(context.report.bytes_reclaimed)
            >= context.pressure.emergency_high_water_bytes;
        if target_reached && !orphaned {
            heads.insert(segment.camera_id.clone(), ChainHead::Kept);
            continue;
        }
        if !depends
            || head.is_none()
            || matches!(head, Some(ChainHead::Deleted(start)) if segment.start_time_s - start > LONGEST_CHAIN_S)
        {
            heads.insert(
                segment.camera_id.clone(),
                ChainHead::Deleted(segment.start_time_s),
            );
        }
        let removed = remove_confined_file(context.root, &segment.relative_path)?;
        work += 1;
        if removed {
            context.report.emergency_deleted += 1;
            context.report.bytes_reclaimed = context
                .report
                .bytes_reclaimed
                .saturating_add(segment.segment_size_bytes);
            context.report.emergency_bytes_reclaimed = context
                .report
                .emergency_bytes_reclaimed
                .saturating_add(segment.segment_size_bytes);
        }
        let _exclusive = context
            .db
            .retention
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = context.db.delete_segments_by_ids(&[segment.id])?;
        state.segments.retain(|row| row.id != segment.id);
        state.pinned.remove(&segment.id);
        state.current.remove(&segment.id);
        state.generation = context.db.recording_generation();
    }
    let mut cursors = context
        .db
        .cleanup_cursors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (camera, key) in last_keys {
        cursors.insert(camera, key);
    }
    Ok(())
}

fn retention_sets(
    db: &StorageDb,
    camera_id: &CameraId,
    segments: &[RecordingSegment],
    cfg: &RetentionConfig,
    now_unix_s: i64,
) -> Result<(HashSet<i64>, HashSet<i64>), StorageError> {
    let mut free = segments.to_vec();
    db.exclude_event_windows(camera_id, now_unix_s, &mut free)?;
    let free: HashSet<_> = free.iter().filter(|s| !s.protected).map(|s| s.id).collect();
    let mut pinned = with_dependencies(segments, |seg| !free.contains(&seg.id));
    for head in db.recording_pins(camera_id) {
        let active = active_chain(segments, head);
        if active.is_empty() {
            // A published-but-unindexed head has no row yet. Keep the camera
            // intact until its commit publishes that head in the index.
            pinned.extend(with_dependencies(segments, |_| true));
        } else {
            pinned.extend(with_dependencies(segments, |seg| active.contains(&seg.id)));
        }
    }
    let current = with_dependencies(segments, |seg| !is_expired(seg, cfg, now_unix_s));
    Ok((pinned, current))
}

fn active_chain(segments: &[RecordingSegment], head: i64) -> HashSet<i64> {
    let mut ids = HashSet::new();
    let mut active = false;
    for seg in segments {
        if seg.start_time_s == head {
            active = true;
        }
        if active && seg.start_time_s != head && !continues(&seg.relative_path) {
            active = false;
        }
        if active {
            ids.insert(seg.id);
        }
    }
    ids
}

/// IDs of the wanted segments and of the earlier ones they need for decoding.
/// Segments ascend by time.
fn with_dependencies(
    segments: &[RecordingSegment],
    wanted: impl Fn(&RecordingSegment) -> bool,
) -> HashSet<i64> {
    let mut ids = HashSet::new();
    let mut needed_by: Option<i64> = None;
    for seg in segments.iter().rev() {
        if wanted(seg) {
            needed_by = Some(seg.start_time_s);
        }
        needed_by = needed_by.filter(|time| time - seg.start_time_s <= LONGEST_CHAIN_S);
        if needed_by.is_some() {
            ids.insert(seg.id);
        }
        needed_by = needed_by.filter(|_| continues(&seg.relative_path));
    }
    ids
}

fn unknown_camera_policy(pressure: &RetentionConfig) -> RetentionConfig {
    RetentionConfig {
        continuous_days: u16::MAX,
        motion_days: u16::MAX,
        detections_days: u16::MAX,
        alerts_days: u16::MAX,
        emergency_free_min_bytes: pressure.emergency_free_min_bytes,
        emergency_high_water_bytes: pressure.emergency_high_water_bytes,
    }
}

fn is_expired(seg: &RecordingSegment, cfg: &RetentionConfig, now_unix_s: i64) -> bool {
    let retention_secs =
        i64::from(effective_retention_days(seg, cfg)).saturating_mul(SECONDS_PER_DAY);
    now_unix_s.saturating_sub(seg.end_time_s) > retention_secs
}

fn remove_confined_file(recordings_root: &Path, relative_path: &str) -> Result<bool, StorageError> {
    let confined = confine_relative_path(recordings_root, Path::new(relative_path))?;
    match fs::remove_file(confined) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    fn segment(id: i64, start: i64, path: &str) -> RecordingSegment {
        RecordingSegment {
            id,
            camera_id: CameraId::new("door").expect("camera"),
            relative_path: path.into(),
            start_time_s: start,
            end_time_s: start + 10,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: 1,
            protected: false,
        }
    }

    #[test]
    fn active_chain_stops_at_each_next_keyframe() {
        let rows = vec![
            segment(1, 10, "door/cv1_10_20_1_0.mp4"),
            segment(2, 20, "door/cv1c_20_30_1_1.mp4"),
            segment(3, 30, "door/cv1_30_40_1_2.mp4"),
            segment(4, 40, "door/cv1c_40_50_1_3.mp4"),
            segment(5, 50, "door/cv1_50_60_1_4.mp4"),
        ];
        let ids = |head| active_chain(&rows, head);
        assert_eq!(ids(10), HashSet::from([1, 2]));
        assert_eq!(ids(20), HashSet::from([2]));
        assert_eq!(ids(30), HashSet::from([3, 4]));
        assert_eq!(ids(40), HashSet::from([4]));
        assert_eq!(ids(50), HashSet::from([5]));
        assert!(ids(99).is_empty());
    }

    fn retention_state(rows: Vec<RecordingSegment>) -> CameraRetention {
        let current = rows.iter().map(|row| row.id).collect();
        CameraRetention {
            segments: rows,
            pinned: HashSet::new(),
            current,
            generation: 0,
        }
    }

    #[test]
    fn chain_info_checks_boundaries_and_protection() {
        let rows = vec![
            segment(1, 0, "door/cv1_0_10_1_0.mp4"),
            segment(2, 3600, "door/cv1c_3600_3610_1_1.mp4"),
            segment(3, 3601, "door/cv1_3601_3611_1_2.mp4"),
        ];
        let mut state = retention_state(rows);
        assert_eq!(chain_info(&state, &state.segments[0]), (2, true));
        let missing = segment(99, 0, "door/cv1_0_10_1_99.mp4");
        assert_eq!(chain_info(&state, &missing), (0, false));
        state.pinned.insert(2);
        assert_eq!(chain_info(&state, &state.segments[0]), (2, false));
        state.pinned.clear();
        state.current.remove(&2);
        assert_eq!(chain_info(&state, &state.segments[0]), (2, false));
    }

    #[test]
    fn preceding_keyframe_requires_an_earlier_uncontinued_row() {
        let rows = vec![
            segment(1, 0, "door/cv1_0_10_1_0.mp4"),
            segment(2, 10, "door/cv1c_10_20_1_1.mp4"),
            segment(3, 20, "door/cv1_20_30_1_2.mp4"),
        ];
        let continuation = segment(4, 10, "door/cv1c_10_20_1_4.mp4");
        assert!(has_preceding_keyframe(&rows, &continuation));
        let later_only = vec![segment(1, 20, "door/cv1_20_30_1_0.mp4")];
        assert!(!has_preceding_keyframe(&later_only, &continuation));
        let same_time = vec![segment(1, 10, "door/cv1_10_20_1_0.mp4")];
        assert!(!has_preceding_keyframe(&same_time, &continuation));
        let continued_only = vec![segment(1, 0, "door/cv1c_0_10_1_0.mp4")];
        assert!(!has_preceding_keyframe(&continued_only, &continuation));
    }

    #[test]
    fn emergency_candidates_use_per_camera_cursor_boundaries() {
        let db = StorageDb::open_in_memory().expect("db");
        let a = CameraId::new("a").expect("camera a");
        let b = CameraId::new("b").expect("camera b");
        let mut first = segment(1, 0, "a/cv1_0_10_1_0.mp4");
        first.camera_id = a.clone();
        let mut second = segment(2, 10, "a/cv1_10_20_1_1.mp4");
        second.camera_id = a.clone();
        let mut other = segment(3, 5, "b/cv1_5_15_1_2.mp4");
        other.camera_id = b.clone();
        let mut later = segment(4, 6, "b/cv1_6_16_1_3.mp4");
        later.camera_id = b.clone();
        let rows = vec![first, second, other, later];
        {
            let mut cursors = db
                .cleanup_cursors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cursors.insert(a.clone(), (0, 10, 1));
            cursors.insert(b.clone(), (5, 15, 3));
        }
        let selected = emergency_candidates(&db, &rows);
        let ids = selected.iter().map(|row| row.id).collect::<HashSet<_>>();
        assert!(!ids.contains(&1));
        assert!(ids.contains(&2));
        assert!(!ids.contains(&3));
        assert!(ids.contains(&4));
        {
            let mut cursors = db
                .cleanup_cursors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cursors.clear();
            cursors.insert(a.clone(), (100, 110, 1));
        }
        let selected = emergency_candidates(&db, &rows);
        let ids = selected.iter().map(|row| row.id).collect::<HashSet<_>>();
        assert!(ids.contains(&1) && ids.contains(&2));
        assert!(
            !db.cleanup_cursors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&a)
        );
    }

    fn emergency_fixture() -> (tempfile::TempDir, StorageDb, CameraId, RecordingSegment) {
        let root = tempfile::tempdir().expect("root");
        let camera = CameraId::new("door").expect("camera");
        fs::create_dir_all(root.path().join(camera.as_str())).expect("camera dir");
        let row = crate::NewRecordingSegment {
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
        fs::write(root.path().join(&row.relative_path), [1]).expect("segment");
        let db = StorageDb::open_in_memory().expect("db");
        db.insert_segments_batch(std::slice::from_ref(&row))
            .expect("insert");
        let segment = db.list_segments_for_camera(&camera).expect("rows")[0].clone();
        (root, db, camera, segment)
    }

    fn emergency_policy() -> RetentionConfig {
        RetentionConfig {
            continuous_days: 3,
            motion_days: 7,
            detections_days: 14,
            alerts_days: 30,
            emergency_free_min_bytes: 0,
            emergency_high_water_bytes: u64::MAX,
        }
    }

    #[test]
    fn emergency_reap_reloads_a_changed_candidate_camera() {
        let (root, db, camera, segment) = emergency_fixture();
        let generation = db.recording_generation();
        let stale = CameraRetention {
            segments: Vec::new(),
            pinned: HashSet::new(),
            current: HashSet::new(),
            generation: generation - 1,
        };
        let mut states = BTreeMap::from([(camera.clone(), stale)]);
        let pressure = emergency_policy();
        let policies = BTreeMap::from([(camera.clone(), pressure)]);
        let mut report = ReapReport::default();
        reap_emergency(EmergencyContext {
            db: &db,
            root: root.path(),
            policies: &policies,
            pressure: &pressure,
            now: 0,
            free: 0,
            report: &mut report,
            states: &mut states,
            candidates: vec![segment.clone()],
        })
        .expect("reap");
        assert!(!root.path().join(&segment.relative_path).exists());
        assert_eq!(report.emergency_deleted, 1);
    }

    #[test]
    fn emergency_reap_skips_a_pinned_candidate() {
        let (root, db, camera, segment) = emergency_fixture();
        let state = CameraRetention {
            segments: vec![segment.clone()],
            pinned: HashSet::from([segment.id]),
            current: HashSet::from([segment.id]),
            generation: db.recording_generation(),
        };
        let mut states = BTreeMap::from([(camera.clone(), state)]);
        let pressure = emergency_policy();
        let policies = BTreeMap::from([(camera.clone(), pressure)]);
        let mut report = ReapReport::default();
        reap_emergency(EmergencyContext {
            db: &db,
            root: root.path(),
            policies: &policies,
            pressure: &pressure,
            now: 0,
            free: 0,
            report: &mut report,
            states: &mut states,
            candidates: vec![segment.clone()],
        })
        .expect("reap");
        assert!(root.path().join(&segment.relative_path).exists());
        assert_eq!(report.emergency_deleted, 0);
    }

    #[test]
    fn chain_info_uses_time_since_a_nonzero_head_and_excludes_late_continuations() {
        let rows = vec![
            segment(1, 10_000, "door/cv1_10000_10010_1_0.mp4"),
            segment(2, 13_600, "door/cv1c_13600_13610_1_1.mp4"),
            segment(3, 13_601, "door/cv1c_13601_13611_1_2.mp4"),
        ];
        let state = retention_state(rows);
        assert_eq!(chain_info(&state, &state.segments[0]), (2, true));
    }

    #[test]
    fn a_cursor_on_the_last_row_wraps_only_its_own_camera() {
        let db = StorageDb::open_in_memory().expect("db");
        let a = CameraId::new("a").expect("camera a");
        let b = CameraId::new("b").expect("camera b");
        let mut first = segment(1, 0, "a/cv1_0_10_1_0.mp4");
        first.camera_id = a.clone();
        let mut last = segment(2, 10, "a/cv1_10_20_1_1.mp4");
        last.camera_id = a.clone();
        let mut other = segment(3, 50, "b/cv1_50_60_1_2.mp4");
        other.camera_id = b;
        let rows = vec![first, last, other];
        db.cleanup_cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(a, (10, 20, 2));
        let ids = emergency_candidates(&db, &rows)
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, [1, 2, 3]);
    }

    fn reap_rows(paths: &[(i64, String)], pinned: &[usize]) -> (Vec<bool>, usize) {
        let root = tempfile::tempdir().expect("root");
        let camera = CameraId::new("door").expect("camera");
        fs::create_dir_all(root.path().join("door")).expect("camera dir");
        let rows = paths
            .iter()
            .map(|(start, path)| crate::NewRecordingSegment {
                camera_id: camera.clone(),
                relative_path: path.clone(),
                start_time_s: *start,
                end_time_s: *start + 1,
                motion_count: 0,
                object_count: 0,
                has_alert: false,
                has_detection: false,
                segment_size_bytes: 1,
                protected: false,
            })
            .collect::<Vec<_>>();
        for row in &rows {
            fs::write(root.path().join(&row.relative_path), [1]).expect("segment");
        }
        let db = StorageDb::open_in_memory().expect("db");
        db.insert_segments_batch(&rows).expect("insert");
        let segments = db.list_segments_for_camera(&camera).expect("rows");
        let state = CameraRetention {
            pinned: pinned.iter().map(|&i| segments[i].id).collect(),
            current: segments.iter().map(|row| row.id).collect(),
            segments: segments.clone(),
            generation: db.recording_generation(),
        };
        let mut states = BTreeMap::from([(camera.clone(), state)]);
        let pressure = emergency_policy();
        let policies = BTreeMap::from([(camera, pressure)]);
        let mut report = ReapReport::default();
        reap_emergency(EmergencyContext {
            db: &db,
            root: root.path(),
            policies: &policies,
            pressure: &pressure,
            now: 0,
            free: 0,
            report: &mut report,
            states: &mut states,
            candidates: segments,
        })
        .expect("reap");
        let kept = paths
            .iter()
            .map(|(_, path)| root.path().join(path).exists())
            .collect();
        (kept, report.emergency_deleted)
    }

    #[test]
    fn emergency_reap_skips_a_pinned_continuation_without_a_head() {
        let rows = [(0, "door/cv1c_0_1_1_0.mp4".to_owned())];
        assert_eq!(reap_rows(&rows, &[0]), (vec![true], 0));
    }

    #[test]
    fn a_chain_that_exceeds_the_remaining_budget_is_kept_whole() {
        let mut rows = (0..100)
            .map(|i| (i, format!("door/cv1_{i}_{}_1_{i}.mp4", i + 1)))
            .collect::<Vec<_>>();
        rows.extend((100..160).map(|i| {
            let kind = if i == 100 { "cv1" } else { "cv1c" };
            (i, format!("door/{kind}_{i}_{}_1_{i}.mp4", i + 1))
        }));
        let (kept, deleted) = reap_rows(&rows, &[]);
        assert_eq!(deleted, 100);
        assert!(kept[100..].iter().all(|kept| *kept));
    }

    #[test]
    fn global_free_space_is_read_after_the_retention_lock() -> Result<(), Box<dyn std::error::Error>>
    {
        let db = StorageDb::open_in_memory()?;
        let root = tempfile::tempdir()?;
        let pressure = RetentionConfig {
            continuous_days: 3,
            motion_days: 7,
            detections_days: 14,
            alerts_days: 30,
            emergency_free_min_bytes: 5_000,
            emergency_high_water_bytes: 6_000,
        };
        let (report, result) =
            reap_all_segments_with_report(&db, root.path(), &BTreeMap::new(), &pressure, 0, || {
                assert!(db.retention.try_write().is_ok());
                Ok(u64::MAX)
            });
        assert!(result.is_ok());
        assert_eq!(report, ReapReport::default());
        Ok(())
    }
}
