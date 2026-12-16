//! Application wiring: one recorder subscription per effective recording source.
use crate::recording::{Archive, Recording};
use corvette_api::restream::{Mounts, Publisher};
use corvette_config::{CorvetteConfig, EffectiveCameraConfig};
use corvette_domain::{CameraId, StreamRole};
use corvette_media::{
    MAX_PACKET_PAYLOAD_BYTES, PacketBus, PacketSubscription, RtspIngestConfig, StreamStatus,
    StreamWatchdog, run_rtsp_ingest, validate_rtsp_endpoint,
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
    privacy: Arc<corvette_api::Privacy>,
    config: RtspIngestConfig,
    audio: bool,
    capacity: usize,
    recording: Option<Recording>,
    publisher: Option<Publisher>,
    feed: Option<corvette_api::HealthFeed>,
}

pub(crate) struct Cameras {
    pub(crate) mounts: Arc<Mounts>,
    pub(crate) catalog: Arc<corvette_api::Catalog>,
    inputs: BTreeMap<CameraId, Option<Input>>,
}

fn source(
    cam: &EffectiveCameraConfig,
    live: bool,
) -> Result<Option<RtspIngestConfig>, &'static str> {
    let record = cam.record.enabled && cam.record.continuous_days != 0;
    let has_role = |role| cam.streams.iter().any(|s| s.roles.contains(&role));
    if record && !has_role(StreamRole::Record) {
        return Err("continuous recording requires a record input");
    }
    let mut sources = cam.streams.iter().filter(|s| {
        (record && s.roles.contains(&StreamRole::Record))
            || (live && s.roles.contains(&StreamRole::Live))
    });
    let Some(input) = sources.next() else {
        return Ok(None);
    };
    if sources.any(|s| s.url != input.url) {
        return Err("record and live require a shared RTSP source");
    }
    let endpoint = validate_rtsp_endpoint(&input.url).map_err(|_| "invalid recording endpoint")?;
    if endpoint.scheme() != "rtsp" {
        return Err("recording requires RTSP; TLS transport is unavailable");
    }
    Ok(Some(RtspIngestConfig {
        camera_id: cam.id.clone(),
        role: if record {
            StreamRole::Record
        } else {
            StreamRole::Live
        },
        url: input.url.clone(),
        max_payload_bytes: MAX_PACKET_PAYLOAD_BYTES,
    }))
}

impl Cameras {
    pub(crate) fn prepare(cfg: &CorvetteConfig, base: &Path) -> Result<Self, &'static str> {
        let mut catalog = corvette_api::Catalog::default();
        let mut mounts = Mounts::default();
        let mut plans = Vec::new();
        for name in cfg.cameras.keys() {
            let id = CameraId::new(name).map_err(|_| "invalid camera")?;
            let cam = cfg.effective_camera_state(&id).ok_or("missing camera")?;
            let privacy = corvette_api::Privacy::load(base, &id, cam.enabled, cam.privacy_hold)
                .map_err(|_| "cannot load camera privacy policy")?;
            let feed = cfg
                .https
                .as_ref()
                .and_then(|https| catalog.register(https, &cam, privacy.clone()));
            if cam.enabled {
                let publisher = cfg
                    .restream
                    .as_ref()
                    .and_then(|service| service.streams.get(&id))
                    .map(|secret| mounts.register(&id, secret, privacy.clone()));
                let plan = source(&cam, feed.is_some() || publisher.is_some())?;
                if publisher.is_some() && plan.is_none() {
                    return Err("restream requires a live or active recording source");
                }
                plans.push((plan, cam, feed, publisher, privacy));
            }
        }
        // Resolve every source before touching the filesystem. An idle NVR needs no archive.
        let archive = plans
            .iter()
            .any(|(plan, ..)| plan.as_ref().is_some_and(|p| p.role == StreamRole::Record))
            .then(|| Archive::open(base, &cfg.storage))
            .transpose()
            .map_err(|_| "cannot open recording storage")?;
        if let Some(store) = &archive {
            catalog.attach_recordings(store.db.clone());
        }
        let mut inputs = BTreeMap::new();
        for (plan, cam, feed, publisher, privacy) in plans {
            let input = if let Some(config) = plan {
                let recording = archive
                    .as_ref()
                    .filter(|_| config.role == StreamRole::Record)
                    .map(|store| {
                        Recording::recover(
                            Arc::clone(store),
                            cam.id.clone(),
                            &cam.record,
                            &cfg.storage,
                        )
                    })
                    .transpose()
                    .map_err(|_| "cannot recover recording index")?;
                Some(Input {
                    privacy,
                    audio: cam
                        .streams
                        .iter()
                        .any(|s| s.roles.contains(&StreamRole::Audio) && s.url == config.url),
                    config,
                    capacity: cfg.storage.queue_packets,
                    recording,
                    publisher,
                    feed,
                })
            } else {
                None
            };
            inputs.insert(cam.id, input);
        }
        Ok(Self {
            inputs,
            mounts: Arc::new(mounts),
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
            .filter_map(|i| i.recording.clone())
            .map(|recording| Arc::new(recording) as Arc<dyn FlushHook>)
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
        loop {
            let lease = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                lease = self.privacy.admitted() => lease,
            };
            let result = self.session(&cancel, &lease.revoked).await;
            if !lease.revoked.is_cancelled() {
                return result;
            }
            // A policy stop is not a failed stream. Park here, outside the retry loop.
        }
    }

    async fn finalize(&self) -> Result<(), RuntimeError> {
        if let Some(recording) = &self.recording {
            let result = recording.finish().await;
            self.privacy.recording_finalized(result.is_ok());
            result?;
        }
        Ok(())
    }

    async fn session(
        &self,
        cancel: &CancellationToken,
        revoked: &CancellationToken,
    ) -> Result<(), RuntimeError> {
        self.finalize().await?;
        let bus = Arc::new(PacketBus::scoped(
            self.config.camera_id.clone(),
            revoked.clone(),
        ));
        let sub = bus
            .subscribe_video(self.capacity)
            .map_err(|_| stream_error())?;
        let mut relay = JoinSet::new();
        if let Some(feed) = &self.feed {
            let live = bus.subscribe_live(self.audio).map_err(|_| stream_error())?;
            relay.spawn(feed.live.clone().relay(live));
        }
        if let Some(publisher) = &self.publisher {
            publisher.set_source(Some(bus.clone()));
        }
        let mut session = JoinSet::new();
        let ingest = run_rtsp_ingest(self.config.clone(), bus, cancel.child_token());
        let stop = revoked.clone();
        session.spawn(async move {
            tokio::select! {
                biased;
                () = stop.cancelled() => Ok(corvette_media::IngestStats::default()),
                result = ingest => result,
            }
        });
        let result = self.pump(&mut session, &sub, cancel, revoked).await;
        if let Some(publisher) = &self.publisher {
            publisher.set_source(None);
        }
        if let Some(feed) = &self.feed {
            relay.shutdown().await;
            feed.disconnect();
        }
        // Stop the producer before draining; DESCRIBE/SETUP may still be pending.
        session.shutdown().await;
        let drained = self.drain(&sub).await;
        self.finalize().await?;
        drained.and(result)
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
        if let Some(recording) = &self.recording {
            recording.write(packets).await?;
        }
        Ok((count, last_pts))
    }

    async fn pump(
        &self,
        session: &mut JoinSet<Result<corvette_media::IngestStats, corvette_media::MediaError>>,
        sub: &PacketSubscription,
        cancel: &CancellationToken,
        revoked: &CancellationToken,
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
                biased;
                () = revoked.cancelled() => return Ok(()),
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
                    if let Some(recording)=&self.recording && let Err(error) = recording.reap().await {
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
            assert!(cameras.inputs.values().all(Option::is_none));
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

    // @REQ-STR-002 @REQ-STR-001
    #[test]
    fn live_requires_a_permitted_source_and_explicit_audio_from_that_input() {
        let dir = tempfile::tempdir().expect("root");
        let id = CameraId::new("door").expect("cam");
        for (roles, enabled, audio) in [
            ("record", false, false),
            ("detect", false, false),
            ("live", true, false),
            ("live,audio", true, true),
        ] {
            let cfg=CorvetteConfig::from_yaml_str(&format!("https: {{port: 8971, certificate: chain.pem, private_key: key.pem}}\ncameras:\n  door:\n    record: {{enabled: false, continuous_days: 0}}\n    streams: [{{url: 'rtsp://192.0.2.1/video', roles: [{roles}]}},{{url: 'rtsp://192.0.2.2/audio', roles: [audio]}}]\n")).expect("config");
            let cameras = Cameras::prepare(&cfg, dir.path()).expect("prepare");
            assert_eq!(
                cameras.inputs[&id].as_ref().map(|p| p.audio),
                enabled.then_some(audio)
            );
        }
        let mut cfg = config("enabled: true, continuous_days: 1");
        cfg.cameras.get_mut("door").expect("camera").streams.clear();
        assert!(Cameras::prepare(&cfg, dir.path()).is_err());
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
        let sub = bus.subscribe_video(2).expect("queue");
        let video = Arc::new(VideoStream {
            parameters: None,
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
            input.pump(&mut session, &sub, &cancel, &CancellationToken::new()),
        )
        .await
        .expect("watchdog deadline");
        assert!(result.is_err());
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        assert!(!file.exists());
        assert!(db.list_segments_for_camera(&id).expect("reaped").is_empty());
    }
}
