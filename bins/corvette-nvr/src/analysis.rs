//! Per-camera, per-admission analysis. No CPU work runs on the RTSP pump.
#[cfg(unix)]
pub(crate) mod live;
use crate::recording::{Observation, Reporter};
use corvette_api::DecodeStats;
use corvette_config::EffectiveCameraConfig;
use corvette_domain::{DecodeBackend, HardwareTier};
use corvette_inference::{Feedback, OwnedDetection};
use corvette_media::{
    EncodedPacket, PacketSubscription, VideoStream,
    decode::{Luma, VideoDecoder},
};
use corvette_tracking::{Detector, Masks, Motion, Schedule};
use std::{sync::Arc, time::Instant};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

const LIVE_MAX_ACTIVE_TRACKS: usize = 16;
const LIVE_MAX_DISAPPEARED: u8 = 2;

#[derive(Clone)]
pub(crate) struct Plan {
    stats: watch::Sender<DecodeStats>,
    slots: Arc<Semaphore>,
    motion: Motion,
    masks: Masks,
    #[cfg(unix)]
    pub(crate) model: Option<live::Model>,
    pub(crate) reporter: Reporter,
    pub(crate) controls: Option<corvette_api::MqttCamera>,
    tracker: Option<corvette_tracking::TrackerPolicy>,
    eco: bool,
    fps: u8,
    hwaccel: DecodeBackend,
}
impl Plan {
    pub(crate) fn new(
        cam: &EffectiveCameraConfig,
        tier: HardwareTier,
        stats: watch::Sender<DecodeStats>,
        slots: Arc<Semaphore>,
    ) -> Result<Self, corvette_config::ConfigError> {
        let tracker = if cam.mobilenet {
            Some(cam.tracker_policy(LIVE_MAX_ACTIVE_TRACKS, LIVE_MAX_DISAPPEARED)?)
        } else {
            None
        };
        Ok(Self {
            stats,
            slots,
            motion: cam.motion,
            masks: cam.masks.clone(),
            #[cfg(unix)]
            model: None,
            reporter: Default::default(),
            controls: None,
            tracker,
            eco: tier == HardwareTier::EcoLegacy || cam.eco_keyframe_idle,
            fps: cam.detect_fps,
            hwaccel: cam.hwaccel,
        })
    }

    fn session(&self) -> Session {
        let tracker = self.tracker.as_ref().map(|policy| policy.build());
        Session {
            decoder: VideoDecoder::new(self.hwaccel),
            feedback: Feedback {
                schedule: Schedule::new(self.eco, self.fps),
                tracker,
            },
            previous: None,
            source: None,
            jobs: JoinSet::new(),
            detector: Detector::default().with_masks(self.masks.clone()),
            reporter: self.reporter.clone(),
            controls: self.controls.clone(),
        }
    }

    pub(crate) async fn run(self, sub: PacketSubscription) {
        let mut state = self.session();
        let mut stats = DecodeStats {
            requested: Some(self.hwaccel),
            pending: true,
            ..DecodeStats::default()
        };
        #[cfg(unix)]
        if let Some(model) = &self.model {
            stats.model_load_us = model.load_us;
        }
        loop {
            self.stats.send_replace(stats);
            let Some((packet, dropped)) = state.next(&sub, &self.stats, &mut stats).await else {
                return;
            };
            if dropped != stats.dropped || state.changed(&packet) {
                let mut next = self.session();
                next.decoder = state.decoder.after_loss(packet.video.as_ref());
                state = next;
                stats.dropped = dropped;
                stats.pending = true;
            }
            state.source.clone_from(&packet.video);
            if !state.feedback.decode(packet.pts_us, packet.is_keyframe) {
                stats.skipped += 1;
                continue;
            }
            let queued = Instant::now();
            let Ok(permit) = self.slots.clone().acquire_owned().await else {
                return;
            };
            let policy = self.motion;
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                stats.decode_wait_us = elapsed(queued);
                match state.decode(&packet, policy, &mut stats) {
                    Ok(crops) => Ok((state, stats, crops)),
                    Err(_) => Err(stats.evidence),
                }
            })
            .await;
            match result {
                Ok(Ok((next, counters, crops))) => {
                    state = next;
                    stats = counters;
                    #[cfg(unix)]
                    if let Some(model) = &self.model {
                        for crop in crops {
                            state.submit(model, crop, &self.masks, &mut stats);
                        }
                    }
                    #[cfg(not(unix))]
                    let _ = crops;
                }
                failed => {
                    // Keep hardware events even if the fallback picture was invalid.
                    if let Ok(Err(evidence)) = failed {
                        stats.evidence = evidence;
                    }
                    state = self.session();
                    stats.errors += 1;
                    stats.pending = true;
                }
            }
        }
    }
}

fn elapsed(start: Instant) -> u64 {
    (start.elapsed().as_micros() as u64).max(1)
}

struct Inference {
    rows: Vec<OwnedDetection>,
    elapsed_us: u64,
    pts_us: i64,
}

// Loss can occur while the decoder is running. Do not publish an old
// completion just because it won the select before the next dequeue.
fn complete(stats: &mut DecodeStats, dropped: u64, result: Option<Inference>) -> Option<Inference> {
    if dropped != stats.dropped {
        return None;
    }
    if let Some(run) = &result {
        stats.inference_runs += 1;
        stats.detections += run.rows.len() as u64;
        stats.inference_us = run.elapsed_us;
    } else {
        stats.inference_errors += 1;
    }
    result
}

struct Crop {
    frame: Arc<Luma>,
    chroma: Option<[Vec<u8>; 2]>,
    area: corvette_tracking::Rect,
}

struct Session {
    decoder: VideoDecoder,
    feedback: Feedback,
    previous: Option<Arc<Luma>>,
    source: Option<Arc<VideoStream>>,
    jobs: JoinSet<Option<Inference>>,
    reporter: Reporter,
    detector: Detector,
    controls: Option<corvette_api::MqttCamera>,
}
impl Session {
    #[cfg(unix)]
    fn submit(&mut self, model: &live::Model, crop: Crop, masks: &Masks, stats: &mut DecodeStats) {
        if !self.jobs.is_empty() {
            stats.inference_busy += 1;
            return;
        }
        model.submit(&mut self.jobs, crop, masks, stats);
    }

    fn changed(&self, packet: &EncodedPacket) -> bool {
        matches!((&self.source, &packet.video), (Some(a), Some(b)) if !Arc::ptr_eq(a, b))
    }

    fn apply_completion(
        &mut self,
        stats: &mut DecodeStats,
        dropped: u64,
        result: Option<Inference>,
    ) {
        if let Some(run) = complete(stats, dropped, result) {
            let count = run.rows.len();
            if let Some(tracker) = self.feedback.tracker.as_mut() {
                let rows = run
                    .rows
                    .iter()
                    .map(OwnedDetection::as_detection)
                    .collect::<Vec<_>>();
                tracker.tick_at(run.pts_us, &rows);
            }
            self.reporter
                .report(self.source.as_ref(), run.pts_us, Observation::Boxes(count));
        }
    }

    // Only the current decoder session can apply a completion. A gap, hold or
    // reconnect drops its JoinSet, even when the CPU call cannot be interrupted.
    async fn next(
        &mut self,
        sub: &PacketSubscription,
        tx: &watch::Sender<DecodeStats>,
        stats: &mut DecodeStats,
    ) -> Option<(Arc<EncodedPacket>, u64)> {
        loop {
            tokio::select! {
                biased;
                Some(result) = self.jobs.join_next(), if !self.jobs.is_empty() => {
                    self.apply_completion(stats, sub.dropped_count(), result.ok().flatten());
                    tx.send_replace(*stats);
                }
                packet = sub.recv_with_loss() => return packet,
            }
        }
    }

    fn decode(
        &mut self,
        packet: &EncodedPacket,
        policy: Motion,
        stats: &mut DecodeStats,
    ) -> Result<Vec<Crop>, corvette_media::MediaError> {
        let before = stats.frames;
        let (pictures, decode_us) = self.decoder.push_observed(
            packet,
            |pts, key| {
                stats.frames += 1;
                if key {
                    stats.keyframe_frames += 1;
                } else {
                    stats.inter_frames += 1;
                }
                self.feedback.schedule.sample(pts)
            },
            &mut stats.evidence,
        )?;
        if packet.is_keyframe {
            stats.pending = false;
        }
        if stats.frames == before {
            return Ok(Vec::new());
        }
        stats.decode_us = decode_us;
        if !packet.is_keyframe {
            stats.inter_decode_us = decode_us;
        }
        let mut crops = Vec::new();
        for picture in pictures {
            if let Some(area) = self.observe(picture.luma, policy, stats)
                && let Some(frame) = &self.previous
            {
                crops.push(Crop {
                    frame: frame.clone(),
                    chroma: picture.chroma,
                    area,
                });
            }
        }
        Ok(crops)
    }

    fn observe(
        &mut self,
        frame: Luma,
        policy: Motion,
        stats: &mut DecodeStats,
    ) -> Option<corvette_tracking::Rect> {
        stats.samples += 1;
        if let Some(controls) = &mut self.controls {
            controls.apply(&mut self.detector);
        }
        let area = if let Some(prev) = &self.previous
            && Arc::ptr_eq(&prev.generation, &frame.generation)
        {
            let start = Instant::now();
            let area = self
                .detector
                .compare(&prev.y, &frame.y, frame.stride, frame.height, policy)
                .map(|boxes| {
                    if !boxes.is_empty() {
                        self.feedback.schedule.motion(frame.pts_us);
                        stats.motion += 1;
                        self.reporter.report(
                            self.source.as_ref(),
                            frame.pts_us,
                            Observation::Motion,
                        );
                    }
                    let regions =
                        self.feedback
                            .regions((frame.stride, frame.height), (1, 1), boxes);
                    // A quiet frame has no completion to advance parked tracks.
                    if regions.is_empty()
                        && let Some(tracker) = self.feedback.tracker.as_mut()
                    {
                        tracker.tick_at(frame.pts_us, &[]);
                    }
                    stats.regions += regions.len() as u64;
                    // One CPU pass per motion sample, covering every planned region.
                    regions.into_iter().reduce(corvette_tracking::Rect::union)
                })
                .unwrap_or(None);
            stats.motion_us = elapsed(start);
            area
        } else {
            None
        };
        self.previous = Some(Arc::new(frame));
        area
    }
}

/// Offline diagnostic. Only the reviewed fixture can be opened by this command.
#[cfg(unix)]
pub(crate) fn model_check(
    root: &std::path::Path,
) -> Result<String, corvette_inference::legacy::ModelError> {
    use corvette_inference::legacy::{Legacy, MARKER, ModelError};
    let mut detector = Legacy::load(root, MARKER)?;
    let mut image = [0_i8; 192];
    // Red 2x2 marker at (1,4) in a black 8x8 NHWC image.
    for pixel in [33, 34, 41, 42] {
        image[pixel * 3] = 64;
    }
    let [hit] = detector.infer(&image)? else {
        return Err(ModelError::Run);
    };
    let bbox = serde_json::to_string(&hit.bbox).map_err(|_| ModelError::Output)?;
    let report = format!(
        "tract INT8 {}: {bbox} confidence={}",
        hit.label, hit.confidence
    );
    if !detector.infer(&[0; 192])?.is_empty() {
        return Err(ModelError::Run);
    }
    Ok(format!("{report} blank=0"))
}

/// One synthetic keyframe pair; suitable for a smoke check, not timing or benchmarking.
pub(crate) fn diagnostic(out: &mut impl std::io::Write) {
    let reference = vec![16; 640 * 360];
    let mut changed = reference.clone();
    for row in changed.as_chunks_mut::<640>().0.iter_mut().skip(8).take(8) {
        row[12..20].fill(235);
    }
    for (name, mut detector) in [
        ("baseline", Detector::scalar()),
        ("native", Detector::default()),
    ] {
        let mut schedule = Schedule::new(true, 5);
        let idle = schedule.decode(0, false, false);
        let boxes = detector
            .compare(&reference, &changed, 640, 360, Motion::default())
            .unwrap_or_default();
        if !boxes.is_empty() {
            schedule.motion(1_000_000);
        }
        let burst = schedule.decode(1_100_000, false, false);
        let cooled = schedule.decode(6_000_000, false, false);
        let _ = writeln!(
            out,
            "{name}: {boxes:?} inter_decode={idle}/{burst}/{cooled}"
        );
        let _ = writeln!(out, "lanes={}", detector.lanes());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::{
        Arc, DecodeBackend, DecodeStats, Detector, Feedback, HardwareTier, JoinSet, Luma, Motion,
        Plan, Schedule, Semaphore, Session, VideoDecoder, watch,
    };
    use corvette_config::CorvetteConfig;
    use corvette_domain::CameraId;

    // @REQ-DET-003 @REQ-ING-006
    #[test]
    fn completions_are_cumulative_until_a_gap_invalidates_the_worker() {
        let mut stats = DecodeStats::default();
        let run = |boxes, elapsed_us| {
            let rows = (0..boxes)
                .map(|_| corvette_inference::OwnedDetection {
                    bbox: corvette_domain::BoundingBox::new(0., 0., 0.1, 0.1).expect("box"),
                    class_id: 0,
                    label: "person".to_owned(),
                    confidence: 1.,
                })
                .collect();
            Some(super::Inference {
                rows,
                elapsed_us,
                pts_us: 42,
            })
        };
        for result in [run(2, 123), None, run(3, 456)] {
            super::complete(&mut stats, 0, result);
        }
        assert!(super::complete(&mut stats, 1, run(99, 789)).is_none());
        super::complete(&mut stats, 1, None);
        assert_eq!(
            (
                stats.inference_runs,
                stats.detections,
                stats.inference_us,
                stats.inference_errors
            ),
            (2, 5, 456, 1)
        );
    }

    // @REQ-ING-002
    #[test]
    fn legacy_forces_idle_and_other_tiers_follow_camera() {
        let id = CameraId::new("door").expect("id");
        let cfg = CorvetteConfig::from_yaml_str("cameras: {door: {enabled: false, detect_fps: 2}}")
            .expect("config");
        let mut cam = cfg.effective_camera_state(&id).expect("policy");
        for (tier, configured, eco) in [
            (HardwareTier::EcoLegacy, false, true),
            (HardwareTier::Balanced, true, true),
            (HardwareTier::HighThroughput, false, false),
        ] {
            cam.eco_keyframe_idle = configured;
            let plan = Plan::new(
                &cam,
                tier,
                watch::channel(DecodeStats::default()).0,
                Arc::new(Semaphore::new(1)),
            )
            .expect("plan");
            let mut session = plan.session();
            assert_eq!(session.feedback.decode(0, false), !eco);
            assert!(session.feedback.schedule.sample(0));
            assert!(!session.feedback.schedule.sample(499_999));
            assert!(session.feedback.schedule.sample(500_000));
        }
    }

    // @REQ-ING-002 @REQ-MOT-001
    #[test]
    fn first_frame_after_gap_is_a_fresh_reference() {
        let mut session = Session {
            decoder: VideoDecoder::new(DecodeBackend::Cpu),
            feedback: Feedback {
                schedule: Schedule::new(true, 5),
                tracker: None,
            },
            previous: None,
            source: None,
            jobs: JoinSet::new(),
            detector: Detector::default(),
            reporter: Default::default(),
            controls: None,
        };
        let mut stats = DecodeStats::default();
        let source = Arc::new(());
        let mut observe = |generation, pts_us, level| {
            let mut y = vec![0; 32];
            y[..10].fill(level);
            let frame = Luma {
                camera_id: CameraId::new("door").expect("id"),
                generation,
                start_unix_us: 0,
                pts_us,
                stride: 8,
                height: 4,
                y,
            };
            if session.feedback.schedule.sample(pts_us) {
                session.observe(frame, Motion::default(), &mut stats);
            }
        };
        observe(Arc::new(()), 0, 0);
        observe(source.clone(), 200_000, 150);
        observe(source.clone(), 210_000, 0);
        observe(source.clone(), 400_000, 150);
        observe(source, 600_000, 0);
        assert_eq!(stats.samples, 4);
        assert_eq!(stats.motion, 1);
        assert_eq!(stats.regions, 1);
        assert!(session.feedback.decode(600_001, false));
    }

    // @REQ-ING-003 @REQ-SEC-009
    #[tokio::test]
    async fn evicted_frames_are_not_counted_as_decoder_errors() {
        use corvette_media::{EncodedPacket, MediaCodec, PacketBus};
        let id = CameraId::new("door").expect("id");
        let bus = PacketBus::new(id.clone());
        let sub = bus.subscribe_decode().expect("queue");
        let cfg =
            CorvetteConfig::from_yaml_str("cameras: {door: {enabled: false}}").expect("config");
        let (tx, mut rx) = watch::channel(DecodeStats::default());
        let plan = Plan::new(
            &cfg.effective_camera_state(&id).expect("camera"),
            HardwareTier::EcoLegacy,
            tx,
            Arc::new(Semaphore::new(1)),
        )
        .expect("plan");
        for pts_us in 0..6 {
            // Missing video parameters: every retained keyframe must fail independently.
            let packet = EncodedPacket {
                camera_id: id.clone(),
                role: corvette_domain::StreamRole::Detect,
                codec: MediaCodec::H264,
                video: None,
                pts_us,
                dts_us: pts_us,
                is_keyframe: true,
                payload: Default::default(),
            };
            assert_eq!(bus.publish(Arc::new(packet)).delivered, 1);
        }
        let worker = tokio::spawn(plan.run(sub));
        let final_stats = *tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rx.wait_for(|s| s.errors == 4),
        )
        .await
        .expect("decoder deadline")
        .expect("worker");
        worker.abort();
        assert_eq!(
            (final_stats.dropped, final_stats.frames, final_stats.skipped),
            (2, 0, 0)
        );
        assert_eq!(final_stats.evidence.backend, None);
    }

    // @REQ-ING-003 @REQ-FND-003 @REQ-ING-002
    #[tokio::test]
    async fn inter_frame_queue_eviction_reports_drops_and_resets_references() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use corvette_media::{
            EncodedPacket, MediaCodec, PacketBus, StreamDescriptor, VideoDimensions, VideoStream,
        };

        let id = CameraId::new("door").expect("id");
        let bus = PacketBus::new(id.clone());
        let sub = bus.subscribe_decode().expect("queue");
        let cfg = CorvetteConfig::from_yaml_str(
            "cameras: {door: {enabled: false, eco_keyframe_idle: false}}",
        )
        .expect("config");
        let (tx, mut rx) = watch::channel(DecodeStats::default());
        let plan = Plan::new(
            &cfg.effective_camera_state(&id).expect("camera"),
            HardwareTier::HighThroughput,
            tx,
            Arc::new(Semaphore::new(1)),
        )
        .expect("plan");

        let sps = STANDARD
            .decode("Z0LACtkJbARAAAADAEAAAAMBA8SJkg==")
            .expect("sps");
        let pps = STANDARD.decode("aMuDyyA=").expect("pps");
        let mut extradata = vec![1, 66, 192, 10, 255, 225, 0, sps.len() as u8];
        extradata.extend(sps);
        extradata.extend([1, 0, pps.len() as u8]);
        extradata.extend(pps);
        let video = Arc::new(VideoStream {
            parameters: None,
            start_unix_us: 0,
            descriptor: StreamDescriptor {
                codec: MediaCodec::H264,
                dimensions: Some(VideoDimensions::new(32, 32).expect("dims")),
                clock_rate: 90_000,
                extradata: extradata.into(),
            },
        });
        let idr = STANDARD.decode("ZYiEBTyYoAA/vyddeA==").expect("idr");
        let p = STANDARD.decode("QZo4CXlg").expect("p");
        let frame_payload = |nal: &[u8]| {
            let mut out = (nal.len() as u32).to_be_bytes().to_vec();
            out.extend_from_slice(nal);
            out.into()
        };

        let packet = |idx: i64, is_keyframe, nal: &[u8]| {
            Arc::new(EncodedPacket {
                camera_id: id.clone(),
                role: corvette_domain::StreamRole::Detect,
                codec: MediaCodec::H264,
                video: Some(video.clone()),
                pts_us: idx * 200_000,
                dts_us: idx * 200_000,
                is_keyframe,
                payload: frame_payload(nal),
            })
        };
        // 6 packets into capacity-4 queue: evicts 2 packets (IDR0 + P1), leaving P2, P3, IDR4, P5.
        // P2 and P3 must be discarded cleanly without errors until IDR4 establishes a fresh reference.
        for (idx, is_keyframe, nal) in [
            (0_i64, true, idr.as_slice()),
            (1, false, p.as_slice()),
            (2, false, p.as_slice()),
            (3, false, p.as_slice()),
            (4, true, idr.as_slice()),
            (5, false, p.as_slice()),
        ] {
            bus.publish(packet(idx, is_keyframe, nal));
        }

        let worker = tokio::spawn(plan.run(sub));
        let final_stats = *tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rx.wait_for(|s| s.frames == 2),
        )
        .await
        .expect("decoder deadline")
        .expect("worker");
        assert_eq!(final_stats.dropped, 2);
        assert_eq!(final_stats.errors, 0);
        assert_eq!(final_stats.evidence.backend, Some(DecodeBackend::Cpu));
        assert!(!final_stats.evidence.fallback);
        assert_eq!(final_stats.keyframe_frames, 1);
        assert_eq!(final_stats.inter_frames, 1);
        assert!(final_stats.evidence.keyframe_decode_us > 0);
        assert!(final_stats.inter_decode_us > 0);
        assert!(!final_stats.pending);

        // No await: the current-thread runtime cannot drain these before eviction.
        for idx in 6..11 {
            bus.publish(packet(idx, false, &p));
        }
        let gap = *tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rx.wait_for(|s| s.dropped == 3),
        )
        .await
        .expect("next gap")
        .expect("worker");
        worker.abort();
        assert!(gap.pending);
        assert_eq!(gap.frames, 2);
        assert_eq!(gap.evidence, final_stats.evidence);
    }

    // @REQ-ING-003
    #[tokio::test]
    async fn plan_reports_request_without_claiming_a_backend_before_the_first_packet() {
        use corvette_media::PacketBus;
        let id = CameraId::new("door").expect("id");
        let bus = PacketBus::new(id.clone());
        let sub = bus.subscribe_decode().expect("queue");
        let cfg =
            CorvetteConfig::from_yaml_str("cameras: {door: {enabled: false}}").expect("config");
        let (tx, mut rx) = watch::channel(DecodeStats::default());
        let plan = Plan::new(
            &cfg.effective_camera_state(&id).expect("camera"),
            HardwareTier::EcoLegacy,
            tx,
            Arc::new(Semaphore::new(1)),
        )
        .expect("plan");
        let worker = tokio::spawn(plan.run(sub));
        let initial = *tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rx.wait_for(|s| s.requested.is_some()),
        )
        .await
        .expect("initial stats deadline")
        .expect("worker");
        worker.abort();
        assert_eq!(initial.requested, Some(DecodeBackend::Cpu));
        assert!(initial.pending);
        assert_eq!(initial.evidence, Default::default());
    }

    // @REQ-TRK-002
    #[test]
    fn live_completions_apply_label_bounds_and_start_fresh_generations() {
        let id = CameraId::new("door").expect("id");
        let cfg = CorvetteConfig::from_yaml_str(
            "objects: {filters: {person: {min_area: 0.5, min_score: 0.8}}}\ncameras: {door: {enabled: false, decode: true, mobilenet: true, objects: {filters: {person: {min_area: 0.1}}}}, other: {enabled: false, decode: true, mobilenet: true}}\n",
        )
        .expect("config");
        let cam = cfg.effective_camera_state(&id).expect("camera");
        let plan = Plan::new(
            &cam,
            HardwareTier::EcoLegacy,
            watch::channel(DecodeStats::default()).0,
            Arc::new(Semaphore::new(1)),
        )
        .expect("plan");
        let mut session = plan.session();
        let mut stats = DecodeStats::default();
        let row = |label: &'static str, class_id: usize, half: f32, score: f32| {
            corvette_inference::OwnedDetection {
                bbox: corvette_domain::BoundingBox::new(
                    0.5 - half,
                    0.5 - half,
                    0.5 + half,
                    0.5 + half,
                )
                .expect("box"),
                class_id,
                label: label.to_owned(),
                confidence: score,
            }
        };
        let completion = |rows, pts_us| super::Inference {
            rows,
            elapsed_us: 1,
            pts_us,
        };
        session.apply_completion(
            &mut stats,
            0,
            Some(completion(
                vec![
                    row("person", 0, 0.025, 0.9),
                    row("person", 0, 0.25, 0.3),
                    row("car", 1, 0.25, 0.9),
                ],
                0,
            )),
        );
        let (person_id, confirmed, score) = {
            let tracker = session.feedback.tracker.as_ref().expect("tracker");
            assert_eq!(tracker.active().len(), 2, "the small box is rejected");
            let track = tracker
                .active()
                .iter()
                .find(|track| track.class_id() == 0)
                .expect("person track");
            (track.id(), track.confirmed(), track.score())
        };
        assert!(!confirmed);
        assert_eq!(score, 0.3);

        let other_id = CameraId::new("other").expect("other id");
        let other_cam = cfg.effective_camera_state(&other_id).expect("other camera");
        let other_plan = Plan::new(
            &other_cam,
            HardwareTier::EcoLegacy,
            watch::channel(DecodeStats::default()).0,
            Arc::new(Semaphore::new(1)),
        )
        .expect("other plan");
        let mut other_session = other_plan.session();
        let mut other_stats = DecodeStats::default();
        other_session.apply_completion(
            &mut other_stats,
            0,
            Some(completion(
                vec![row("person", 0, 0.25, 0.9), row("car", 1, 0.25, 0.9)],
                0,
            )),
        );
        let other_tracker = other_session
            .feedback
            .tracker
            .as_ref()
            .expect("other tracker");
        assert_eq!(other_tracker.active().len(), 1);
        assert_eq!(other_tracker.active()[0].class_id(), 1);

        session.apply_completion(
            &mut stats,
            0,
            Some(completion(vec![row("person", 0, 0.25, 0.9)], 1)),
        );
        let track = session
            .feedback
            .tracker
            .as_ref()
            .expect("tracker")
            .active()
            .iter()
            .find(|track| track.id() == person_id)
            .expect("same track");
        assert!(!track.confirmed(), "the median is below the label floor");
        session.apply_completion(
            &mut stats,
            0,
            Some(completion(vec![row("person", 0, 0.25, 0.9)], 2)),
        );
        let track = session
            .feedback
            .tracker
            .as_ref()
            .expect("tracker")
            .active()
            .iter()
            .find(|track| track.id() == person_id)
            .expect("same track");
        assert!(track.confirmed());

        let fresh = plan.session();
        assert!(
            fresh
                .feedback
                .tracker
                .as_ref()
                .expect("fresh tracker")
                .active()
                .is_empty()
        );
        let before = stats.detections;
        session.apply_completion(&mut stats, 1, Some(completion(Vec::new(), 3)));
        assert_eq!(stats.detections, before, "a stale generation is ignored");
        session.apply_completion(&mut stats, 0, Some(completion(Vec::new(), 4)));
        assert_eq!(stats.detections, before, "an empty result adds no boxes");
        assert_eq!(
            session
                .feedback
                .tracker
                .as_ref()
                .expect("tracker")
                .active()
                .len(),
            1,
            "the empty sample advances, but does not erase, the person track"
        );
    }

    // @REQ-TRK-003
    #[test]
    fn quiet_frames_recheck_parked_tracks_on_deadline() {
        for (yaml, crop_sample) in [
            (
                "cameras: {door: {enabled: false, decode: true, mobilenet: true, stationary: {threshold: 1, interval: 3, max_frames: 5}}}",
                3,
            ),
            (
                "cameras: {door: {enabled: false, decode: true, mobilenet: true, stationary: {threshold: 1, interval: 5, max_frames: 2}}}",
                2,
            ),
        ] {
            let id = CameraId::new("door").expect("id");
            let cfg = CorvetteConfig::from_yaml_str(yaml).expect("config");
            let cam = cfg.effective_camera_state(&id).expect("camera");
            let plan = Plan::new(
                &cam,
                HardwareTier::EcoLegacy,
                watch::channel(DecodeStats::default()).0,
                Arc::new(Semaphore::new(1)),
            )
            .expect("plan");
            let mut session = plan.session();
            let mut stats = DecodeStats::default();
            let generation = Arc::new(());
            let frame = |pts_us| Luma {
                camera_id: id.clone(),
                generation: generation.clone(),
                start_unix_us: 0,
                pts_us,
                stride: 8,
                height: 4,
                y: vec![0; 32],
            };
            session.observe(frame(0), Motion::default(), &mut stats);
            let row = corvette_inference::OwnedDetection {
                bbox: corvette_domain::BoundingBox::new(0.25, 0.25, 0.75, 0.75).expect("box"),
                class_id: 0,
                label: "person".to_owned(),
                confidence: 1.,
            };
            session.apply_completion(
                &mut stats,
                0,
                Some(super::Inference {
                    rows: vec![row],
                    elapsed_us: 1,
                    pts_us: 0,
                }),
            );
            assert!(session.feedback.tracker.as_ref().expect("tracker").active()[0].stationary());
            let detections = stats.detections;
            let inference_runs = stats.inference_runs;
            for sample in 1..=crop_sample {
                let area = session.observe(frame(sample as i64), Motion::default(), &mut stats);
                if sample == crop_sample {
                    assert!(area.is_some(), "the parked track needs a fresh crop");
                    assert_eq!(stats.regions, 1);
                } else {
                    assert!(area.is_none(), "the parked track is still parked");
                    assert_eq!(stats.regions, 0);
                }
            }
            assert_eq!(stats.inference_runs, inference_runs);
            assert_eq!(stats.detections, detections);
        }
    }

    // @REQ-TRK-002
    #[test]
    fn motion_only_sessions_have_no_tracker() {
        let id = CameraId::new("door").expect("id");
        let cfg =
            CorvetteConfig::from_yaml_str("cameras: {door: {enabled: false}}").expect("config");
        let plan = Plan::new(
            &cfg.effective_camera_state(&id).expect("camera"),
            HardwareTier::EcoLegacy,
            watch::channel(DecodeStats::default()).0,
            Arc::new(Semaphore::new(1)),
        )
        .expect("plan");
        assert!(plan.session().feedback.tracker.is_none());
    }
}
