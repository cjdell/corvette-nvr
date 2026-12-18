//! Per-camera, per-admission analysis. No CPU work runs on the RTSP pump.
#[cfg(unix)]
pub(crate) mod live;
use corvette_api::DecodeStats;
use corvette_config::EffectiveCameraConfig;
use corvette_domain::HardwareTier;
use corvette_inference::Feedback;
use corvette_media::{
    PacketSubscription,
    decode::{CpuDecoder, Luma},
};
use corvette_tracking::{Detector, Masks, Motion, Schedule};
use std::sync::Arc;
use tokio::sync::{Semaphore, watch};

#[derive(Clone)]
pub(crate) struct Plan {
    stats: watch::Sender<DecodeStats>,
    slots: Arc<Semaphore>,
    motion: Motion,
    masks: Masks,
    #[cfg(unix)]
    pub(crate) model: Option<live::Model>,
    pub(crate) controls: Option<corvette_api::MqttCamera>,
    eco: bool,
    fps: u8,
}
impl Plan {
    pub(crate) fn new(
        cam: &EffectiveCameraConfig,
        tier: HardwareTier,
        stats: watch::Sender<DecodeStats>,
        slots: Arc<Semaphore>,
    ) -> Self {
        Self {
            stats,
            slots,
            motion: cam.motion,
            masks: cam.masks.clone(),
            #[cfg(unix)]
            model: None,
            controls: None,
            eco: tier == HardwareTier::EcoLegacy || cam.eco_keyframe_idle,
            fps: cam.detect_fps,
        }
    }

    fn session(&self) -> Session {
        Session {
            decoder: CpuDecoder::default(),
            feedback: Feedback {
                schedule: Schedule::new(self.eco, self.fps),
                tracker: None,
            },
            previous: None,
            detector: Detector::default().with_masks(self.masks.clone()),
            controls: self.controls.clone(),
            #[cfg(unix)]
            live: self.model.as_ref().map(|model| live::Live {
                model: model.clone(),
                masks: self.masks.clone(),
            }),
        }
    }

    pub(crate) async fn run(self, sub: PacketSubscription) {
        let mut state = self.session();
        let mut stats = DecodeStats::default();
        self.stats.send_replace(stats);
        while let Some((packet, dropped)) = sub.recv_with_loss().await {
            if dropped != stats.dropped {
                state = self.session();
                stats.dropped = dropped;
            }
            if !state.feedback.decode(packet.pts_us, packet.is_keyframe) {
                stats.skipped += 1;
                self.stats.send_replace(stats);
                continue;
            }
            let Ok(permit) = self.slots.clone().acquire_owned().await else {
                return;
            };
            let policy = self.motion;
            let result = tokio::task::spawn_blocking(move || {
                if let Some(picture) = state.decoder.push_picture(&packet)? {
                    stats.frames += 1;
                    let area = state.observe(picture.luma, policy, &mut stats);
                    drop(permit);
                    #[cfg(not(unix))]
                    let _ = area;
                    #[cfg(unix)]
                    if let (Some(live), Some(area), Some(frame)) =
                        (&state.live, area, &state.previous)
                    {
                        live.infer(frame, picture.chroma, area, &mut stats);
                    }
                }
                Ok::<_, corvette_media::MediaError>((state, stats))
            })
            .await;
            match result {
                Ok(Ok((next, counters))) => {
                    state = next;
                    stats = counters;
                }
                _ => {
                    state = self.session();
                    stats.errors += 1;
                }
            }
            self.stats.send_replace(stats);
        }
    }
}

struct Session {
    decoder: CpuDecoder,
    feedback: Feedback,
    previous: Option<Luma>,
    detector: Detector,
    controls: Option<corvette_api::MqttCamera>,
    #[cfg(unix)]
    live: Option<live::Live>,
}
impl Session {
    fn observe(
        &mut self,
        frame: Luma,
        policy: Motion,
        stats: &mut DecodeStats,
    ) -> Option<corvette_tracking::Rect> {
        if !self.feedback.schedule.sample(frame.pts_us) {
            return None;
        }
        stats.samples += 1;
        if let Some(controls) = &mut self.controls {
            controls.apply(&mut self.detector);
        }
        let area = if let Some(prev) = &self.previous
            && Arc::ptr_eq(&prev.generation, &frame.generation)
            && let Some(boxes) =
                self.detector
                    .compare(&prev.y, &frame.y, frame.stride, frame.height, policy)
        {
            if !boxes.is_empty() {
                self.feedback.schedule.motion(frame.pts_us);
                stats.motion += 1;
            }
            let regions = self
                .feedback
                .regions((frame.stride, frame.height), (1, 1), boxes);
            stats.regions += regions.len() as u64;
            // One CPU pass per motion sample, covering every planned region.
            regions.into_iter().reduce(corvette_tracking::Rect::union)
        } else {
            None
        };
        self.previous = Some(frame);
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
        Arc, CpuDecoder, DecodeStats, Detector, Feedback, HardwareTier, Luma, Motion, Plan,
        Schedule, Semaphore, Session, watch,
    };
    use corvette_config::CorvetteConfig;
    use corvette_domain::CameraId;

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
            );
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
            decoder: CpuDecoder::default(),
            feedback: Feedback {
                schedule: Schedule::new(true, 5),
                tracker: None,
            },
            previous: None,
            detector: Detector::default(),
            #[cfg(unix)]
            live: None,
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
            session.observe(frame, Motion::default(), &mut stats);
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
        );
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
    }
}
