//! Application wiring: one recorder subscription per effective recording source.
use crate::recording::{Archive, Recording};
use corvette_config::{CorvetteConfig, EffectiveCameraConfig};
use corvette_domain::{CameraId, StreamRole};
use corvette_media::{
    BackpressurePolicy, MAX_PACKET_PAYLOAD_BYTES, PacketBus, PacketSubscription, RtspIngestConfig,
    StreamStatus, StreamWatchdog, run_rtsp_ingest, validate_rtsp_endpoint,
};
use corvette_runtime::{CameraWorker, FlushHook, RuntimeError, supervisor::BoxFuture};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Input {
    config: RtspIngestConfig,
    capacity: usize,
    recording: Recording,
    feed: Option<corvette_api::HealthFeed>,
}

pub(crate) struct Cameras {
    pub(crate) catalog: Arc<corvette_api::Catalog>,
    inputs: BTreeMap<CameraId, Option<Input>>,
}

fn source(cam: &EffectiveCameraConfig) -> Result<Option<RtspIngestConfig>, &'static str> {
    if !cam.record.enabled || cam.record.continuous_days == 0 {
        return Ok(None);
    }
    let mut sources = cam
        .streams
        .iter()
        .filter(|s| s.roles.contains(&StreamRole::Record));
    let input = sources
        .next()
        .ok_or("continuous recording requires a record input")?;
    if sources.any(|s| s.url != input.url) {
        return Err("multiple distinct record inputs for one camera");
    }
    let endpoint = validate_rtsp_endpoint(&input.url).map_err(|_| "invalid recording endpoint")?;
    if endpoint.scheme() != "rtsp" {
        return Err("recording requires RTSP; TLS transport is unavailable");
    }
    Ok(Some(RtspIngestConfig {
        camera_id: cam.id.clone(),
        role: StreamRole::Record,
        url: input.url.clone(),
        max_payload_bytes: MAX_PACKET_PAYLOAD_BYTES,
    }))
}

impl Cameras {
    pub(crate) fn prepare(cfg: &CorvetteConfig, base: &Path) -> Result<Self, &'static str> {
        let mut catalog = corvette_api::Catalog::default();
        let mut plans = Vec::new();
        for name in cfg.cameras.keys() {
            let id = CameraId::new(name).map_err(|_| "invalid camera")?;
            let cam = cfg.effective_camera_state(&id).ok_or("missing camera")?;
            let feed = cfg
                .https
                .as_ref()
                .and_then(|https| catalog.register(https, &cam));
            if cam.enabled {
                plans.push((source(&cam)?, cam, feed));
            }
        }
        // Resolve every source before touching the filesystem. An idle NVR needs no archive.
        let archive = plans
            .iter()
            .any(|(plan, ..)| plan.is_some())
            .then(|| Archive::open(base, &cfg.storage))
            .transpose()
            .map_err(|_| "cannot open recording storage")?;
        if let Some(store) = &archive {
            catalog.attach_recordings(store.db.clone());
        }
        let mut inputs = BTreeMap::new();
        for (plan, cam, feed) in plans {
            let input = match (plan, &archive) {
                (Some(config), Some(store)) => {
                    let recording = Recording::recover(
                        Arc::clone(store),
                        cam.id.clone(),
                        &cam.record,
                        &cfg.storage,
                    )
                    .map_err(|_| "cannot recover recording index")?;
                    Some(Input {
                        config,
                        capacity: cfg.storage.queue_packets,
                        recording,
                        feed,
                    })
                }
                _ => None,
            };
            inputs.insert(cam.id, input);
        }
        Ok(Self {
            inputs,
            catalog: Arc::new(catalog),
        })
    }

    pub(crate) fn ids(&self) -> Vec<CameraId> {
        self.inputs.keys().cloned().collect()
    }

    pub(crate) fn hooks(&self) -> Vec<Arc<dyn FlushHook>> {
        self.inputs
            .values()
            .flatten()
            .map(|i| Arc::new(i.recording.clone()) as Arc<dyn FlushHook>)
            .collect()
    }
}

impl CameraWorker for Cameras {
    fn run(
        &self,
        id: CameraId,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<(), RuntimeError>> {
        let input = self.inputs.get(&id).cloned().flatten();
        Box::pin(async move {
            if let Some(input) = input {
                input.run(cancel).await
            } else {
                // No consumer for a detect-only or zero-retention stream in M1.
                cancel.cancelled().await;
                Ok(())
            }
        })
    }
}

fn stream_error() -> RuntimeError {
    RuntimeError::WorkerFailed("recording input interrupted".into())
}

fn check_transition(
    change: Option<corvette_media::watchdog::StreamStatusChange>,
) -> Result<(), RuntimeError> {
    if let Some(change) = change {
        tracing::info!(camera = %change.camera_id, status = ?change.current, "recording stream status");
        if change.current == StreamStatus::Offline {
            return Err(stream_error());
        }
    }
    Ok(())
}

impl Input {
    async fn run(self, cancel: CancellationToken) -> Result<(), RuntimeError> {
        self.recording.finish().await?;
        let bus = Arc::new(PacketBus::new(self.config.camera_id.clone()));
        let sub = bus
            .subscribe(self.capacity, BackpressurePolicy::DisconnectSlow)
            .map_err(|_| stream_error())?;
        let mut session = JoinSet::new();
        session.spawn(run_rtsp_ingest(
            self.config.clone(),
            bus,
            cancel.child_token(),
        ));
        let result = self.pump(&mut session, &sub, &cancel).await;
        if let Some(feed) = &self.feed {
            feed.disconnect();
        }
        // Stop the producer before draining; DESCRIBE/SETUP may still be pending.
        session.shutdown().await;
        self.drain(&sub).await?;
        self.recording.finish().await?;
        result
    }

    async fn drain(&self, sub: &PacketSubscription) -> Result<(), RuntimeError> {
        while let Some(first) = sub.try_recv() {
            self.batch(first, sub).await?;
        }
        Ok(())
    }

    async fn batch(
        &self,
        first: Arc<corvette_media::EncodedPacket>,
        sub: &PacketSubscription,
    ) -> Result<(u64, i64), RuntimeError> {
        let packets: Vec<_> = std::iter::once(first)
            .chain(std::iter::from_fn(|| sub.try_recv()))
            .take(self.capacity)
            .collect();
        let count = packets.len() as u64;
        let last_pts = packets.last().ok_or_else(stream_error)?.pts_us;
        self.recording.write(packets).await?;
        Ok((count, last_pts))
    }

    async fn pump(
        &self,
        session: &mut JoinSet<Result<corvette_media::IngestStats, corvette_media::MediaError>>,
        sub: &PacketSubscription,
        cancel: &CancellationToken,
    ) -> Result<(), RuntimeError> {
        let mut health = StreamWatchdog::new(
            self.config.camera_id.clone(),
            self.config.role,
            Duration::from_secs(5),
            Duration::from_secs(10),
            Instant::now().into_std(),
        )
        .map_err(|_| stream_error())?;
        let mut check = tokio::time::interval(Duration::from_secs(1));
        let mut retention = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                _ = session.join_next() => return Err(stream_error()),
                packet = sub.recv() => {
                    let packet = packet.ok_or_else(stream_error)?;
                    let now = Instant::now().into_std();
                    let (count, last_pts) = self.batch(packet, sub).await?;
                    let (snapshot, change) = health.record_batch(now, count, sub.dropped_count());
                    if let Some(feed) = &self.feed {
                        feed.publish(snapshot, last_pts);
                    }
                    check_transition(change)?;
                }
                _ = check.tick() => {
                    let (snapshot, change) = health.evaluate(Instant::now().into_std());
                    if let (Some(feed), Some(_)) = (&self.feed, &change) {
                        feed.publish(snapshot, 0);
                    }
                    check_transition(change)?;
                }
                _ = retention.tick() => {
                    if let Err(error) = self.recording.reap().await {
                        tracing::warn!(%error, "recording retention failed");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use corvette_media::{
        EncodedPacket, MediaCodec, StreamDescriptor, VideoDimensions, VideoStream,
    };
    use corvette_storage::StorageDb;

    fn config(policy: &str) -> CorvetteConfig {
        CorvetteConfig::from_yaml_str(&format!("cameras:\n  door:\n    record: {{{policy}}}\n    streams: [{{url: 'rtsp://192.0.2.1/video', roles: [record]}}]\n")).expect("config")
    }

    // @REQ-CFG-003 @REQ-STR-001
    #[test]
    fn no_writer_without_continuous_recording_and_no_ambiguous_sources() {
        let dir = tempfile::tempdir().expect("root");
        for policy in [
            "enabled: true, continuous_days: 0",
            "enabled: false, continuous_days: 1",
        ] {
            let cameras = Cameras::prepare(&config(policy), dir.path()).expect("idle");
            assert!(cameras.hooks().is_empty());
            assert_eq!(cameras.ids().len(), 1);
        }
        let mut cfg = config("enabled: true, continuous_days: 1");
        let streams = &mut cfg.cameras.get_mut("door").expect("door").streams;
        let mut other = streams[0].clone();
        other.url =
            corvette_security::RedactedUrl::parse("rtsp://192.0.2.2/video").expect("endpoint");
        streams.push(other);
        assert!(Cameras::prepare(&cfg, dir.path()).is_err());
        assert!(!dir.path().join("recordings").exists());
    }

    // @REQ-ING-005 @REQ-STR-001 @REQ-REC-002
    #[tokio::test(start_paused = true)]
    async fn drain_then_flush_queued_packets_and_reap_expired_media_during_stall() {
        let dir = tempfile::tempdir().expect("root");
        let mut cfg = config("enabled: true, continuous_days: 1");
        cfg.storage.segment_seconds = 2;
        let cameras = Cameras::prepare(&cfg, dir.path()).expect("prepare");
        assert!(
            Cameras::prepare(&cfg, dir.path()).is_err(),
            "exclusive writer"
        );
        let id = CameraId::new("door").expect("camera");
        let input = cameras.inputs[&id].as_ref().expect("recording");
        let bus = PacketBus::new(id.clone());
        let sub = bus
            .subscribe(2, BackpressurePolicy::DisconnectSlow)
            .expect("queue");
        let video = Arc::new(VideoStream {
            start_unix_us: 1_000_000,
            descriptor: StreamDescriptor {
                codec: MediaCodec::H264,
                dimensions: Some(VideoDimensions::new(32, 32).expect("dimensions")),
                clock_rate: 90_000,
                extradata: vec![1, 66, 0, 10].into(),
            },
        });
        // A keyframe at 1.5 s must not rotate a two-second segment early.
        for pts in [0, 1_500_000] {
            bus.publish(Arc::new(EncodedPacket {
                camera_id: id.clone(),
                role: StreamRole::Record,
                codec: MediaCodec::H264,
                video: Some(video.clone()),
                pts_us: pts,
                dts_us: pts,
                is_keyframe: true,
                payload: vec![0, 0, 0, 1, 0x65].into(),
            }));
        }
        input.drain(&sub).await.expect("drain");
        assert!(sub.try_recv().is_none());
        let root = dir.path().join("recordings");
        let db = StorageDb::open(&root.join("index.sqlite")).expect("db");
        assert!(
            db.list_segments_for_camera(&id)
                .expect("before target")
                .is_empty()
        );
        let hook = &cameras.hooks()[0];
        assert_eq!(hook.name(), "recording");
        hook.flush().await.expect("flush");
        let rows = db.list_segments_for_camera(&id).expect("segments");
        assert_eq!(rows.len(), 1);
        let file = root.join(&rows[0].relative_path);
        assert!(file.exists());
        let mut session = JoinSet::new();
        session.spawn(std::future::pending());
        let start = Instant::now();
        let cancel = CancellationToken::new();
        let result = tokio::time::timeout(
            Duration::from_secs(12),
            input.pump(&mut session, &sub, &cancel),
        )
        .await
        .expect("watchdog deadline");
        assert!(result.is_err());
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        assert!(!file.exists());
        assert!(db.list_segments_for_camera(&id).expect("reaped").is_empty());
    }
}
