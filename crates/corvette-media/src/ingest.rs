//! Native Rust RTSP/RTP (`retina`) and offline stream ingestion into [`PacketBus`].

use std::sync::Arc;

use bytes::Bytes;
use corvette_domain::{CameraId, StreamRole};
use corvette_security::{RedactedUrl, SsrfPolicy, validate_outbound_host};
use futures_core::Stream;
use retina::client::{Credentials, Session, SessionOptions, SetupOptions};
use retina::codec::CodecItem;
use tokio_util::sync::CancellationToken;

use crate::{EncodedPacket, MAX_PACKET_PAYLOAD_BYTES, MediaCodec, MediaError, PacketBus};

/// Summary of packets and bytes published during an ingestion run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IngestStats {
    /// Total valid packets published to [`PacketBus`].
    pub packets_published: u64,
    /// Total compressed payload bytes published.
    pub bytes_ingested: u64,
}

/// Configuration for native RTSP/RTP ingestion via `retina`.
#[derive(Debug, Clone)]
pub struct RtspIngestConfig {
    /// Camera identifier.
    pub camera_id: CameraId,
    /// Stream role (`detect`, `record`, `audio`, `live`).
    pub role: StreamRole,
    /// Redacted RTSP/RTSPS endpoint URL.
    pub url: RedactedUrl,
    /// Maximum permitted packet payload size in bytes.
    pub max_payload_bytes: usize,
}

/// Validates an incoming compressed packet against size and emptiness invariants.
pub fn validate_incoming_packet(
    _codec: MediaCodec,
    payload: &[u8],
    max_bytes: usize,
) -> Result<(), MediaError> {
    if payload.is_empty() {
        return Err(MediaError::InvalidPacket(
            "packet payload must not be empty".to_owned(),
        ));
    }
    if payload.len() > max_bytes {
        return Err(MediaError::InvalidPacket(format!(
            "packet payload {} bytes exceeds limit {} bytes",
            payload.len(),
            max_bytes
        )));
    }
    Ok(())
}

/// Validates an RTSP/RTSPS URL scheme and checks its host against [`SsrfPolicy::lan_camera`].
pub fn validate_rtsp_endpoint(url: &RedactedUrl) -> Result<url::Url, MediaError> {
    let parsed = url::Url::parse(url.expose_unredacted())
        .map_err(|e| MediaError::InvalidEndpoint(format!("invalid url: {e}")))?;
    if !matches!(parsed.scheme(), "rtsp" | "rtsps") {
        return Err(MediaError::InvalidEndpoint(format!(
            "unsupported scheme '{}' (expected rtsp or rtsps)",
            parsed.scheme()
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| MediaError::InvalidEndpoint("missing RTSP host".to_owned()))?;
    validate_outbound_host(host, SsrfPolicy::lan_camera())
        .map_err(|e| MediaError::InvalidEndpoint(e.to_string()))?;
    Ok(parsed)
}

/// Extracts optional `retina` credentials from a validated RTSP URL without logging secrets.
#[must_use]
pub fn extract_retina_credentials(url: &url::Url) -> Option<Credentials> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    Some(Credentials {
        username: url.username().to_owned(),
        password: url.password().unwrap_or_default().to_owned(),
    })
}

/// Deterministic offline stream source publishing pre-framed packets into [`PacketBus`].
#[derive(Debug, Clone)]
pub struct FileStreamSource {
    max_payload_bytes: usize,
    packets: Vec<EncodedPacket>,
}

impl FileStreamSource {
    /// Creates a [`FileStreamSource`] enforcing `max_payload_bytes`.
    #[must_use]
    pub fn new(packets: Vec<EncodedPacket>, max_payload_bytes: usize) -> Self {
        Self {
            max_payload_bytes,
            packets,
        }
    }

    /// Validates and publishes every packet onto `bus`, rejecting malformed/oversized frames.
    pub fn pump_into(&self, bus: &PacketBus) -> Result<IngestStats, MediaError> {
        let mut stats = IngestStats::default();
        for pkt in &self.packets {
            validate_incoming_packet(pkt.codec, &pkt.payload, self.max_payload_bytes)?;
            let len = pkt.payload.len() as u64;
            let _ = bus.publish(Arc::new(pkt.clone()));
            stats.packets_published = stats.packets_published.saturating_add(1);
            stats.bytes_ingested = stats.bytes_ingested.saturating_add(len);
        }
        Ok(stats)
    }
}

/// Connects to an RTSP/RTSPS camera via `retina` and publishes demuxed frames to `bus` until cancelled.
pub async fn run_rtsp_ingest(
    cfg: RtspIngestConfig,
    bus: Arc<PacketBus>,
    cancel: CancellationToken,
) -> Result<IngestStats, MediaError> {
    let mut demuxed = open_rtsp_demuxed(&cfg.url).await?;
    let mut stats = IngestStats::default();
    let max_bytes = effective_max_bytes(cfg.max_payload_bytes);

    while let Some(item) = next_or_cancel(&mut demuxed, &cancel).await {
        let codec_item = item.map_err(|e| MediaError::IngestIo(e.to_string()))?;
        if let Some(pkt) = map_retina_item(&cfg, codec_item, max_bytes)? {
            let len = pkt.payload.len() as u64;
            let _ = bus.publish(Arc::new(pkt));
            stats.packets_published = stats.packets_published.saturating_add(1);
            stats.bytes_ingested = stats.bytes_ingested.saturating_add(len);
        }
    }
    Ok(stats)
}

async fn next_or_cancel(
    demuxed: &mut retina::client::Demuxed,
    cancel: &CancellationToken,
) -> Option<Result<CodecItem, retina::Error>> {
    tokio::select! {
        () = cancel.cancelled() => None,
        item = futures_util_next(demuxed) => item,
    }
}

fn effective_max_bytes(configured: usize) -> usize {
    if configured == 0 {
        MAX_PACKET_PAYLOAD_BYTES
    } else {
        configured
    }
}

async fn open_rtsp_demuxed(url: &RedactedUrl) -> Result<retina::client::Demuxed, MediaError> {
    let parsed = validate_rtsp_endpoint(url)?;
    let mut session = describe_rtsp_session(parsed).await?;
    setup_video_stream(&mut session).await?;
    play_and_demux(session).await
}

async fn describe_rtsp_session(
    parsed: url::Url,
) -> Result<Session<retina::client::Described>, MediaError> {
    let creds = extract_retina_credentials(&parsed);
    let session_group = Arc::new(retina::client::SessionGroup::default());
    let options = SessionOptions::default()
        .creds(creds)
        .session_group(session_group);
    Session::describe(parsed, options)
        .await
        .map_err(|e| MediaError::IngestIo(format!("RTSP DESCRIBE failed: {e}")))
}

async fn setup_video_stream(
    session: &mut Session<retina::client::Described>,
) -> Result<(), MediaError> {
    let Some(video_idx) = session.streams().iter().position(|s| s.media() == "video") else {
        return Ok(());
    };
    session
        .setup(video_idx, SetupOptions::default())
        .await
        .map_err(|e| MediaError::IngestIo(format!("RTSP SETUP failed: {e}")))
}

async fn play_and_demux(
    session: Session<retina::client::Described>,
) -> Result<retina::client::Demuxed, MediaError> {
    session
        .play(retina::client::PlayOptions::default())
        .await
        .map_err(|e| MediaError::IngestIo(format!("RTSP PLAY failed: {e}")))?
        .demuxed()
        .map_err(|e| MediaError::IngestIo(format!("RTSP demux init failed: {e}")))
}

async fn futures_util_next(
    demuxed: &mut retina::client::Demuxed,
) -> Option<Result<CodecItem, retina::Error>> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *demuxed).poll_next(cx)).await
}

fn build_ingested_packet(
    cfg: &RtspIngestConfig,
    codec: MediaCodec,
    is_keyframe: bool,
    payload: Bytes,
    max_bytes: usize,
) -> Result<EncodedPacket, MediaError> {
    validate_incoming_packet(codec, &payload, max_bytes)?;
    Ok(EncodedPacket {
        camera_id: cfg.camera_id.clone(),
        role: cfg.role,
        codec,
        pts_us: 0,
        dts_us: 0,
        is_keyframe,
        payload,
    })
}

fn map_retina_item(
    cfg: &RtspIngestConfig,
    item: CodecItem,
    max_bytes: usize,
) -> Result<Option<EncodedPacket>, MediaError> {
    match item {
        CodecItem::VideoFrame(frame) => build_ingested_packet(
            cfg,
            MediaCodec::H264,
            false,
            Bytes::from(frame.into_data()),
            max_bytes,
        )
        .map(Some),
        CodecItem::AudioFrame(frame) => build_ingested_packet(
            cfg,
            MediaCodec::Aac,
            true,
            Bytes::copy_from_slice(frame.data()),
            max_bytes,
        )
        .map(Some),
        _ => Ok(None),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::BackpressurePolicy;

    // @REQ-ING-001 @REQ-SEC-007
    #[test]
    fn validates_rtsp_endpoints_credentials_and_packet_size_bounds() {
        let valid_url =
            RedactedUrl::parse("rtsp://admin:pass@192.168.1.50:554/stream1").expect("url");
        let parsed = validate_rtsp_endpoint(&valid_url).expect("valid rtsp");
        let creds = extract_retina_credentials(&parsed).expect("has creds");
        assert_eq!(creds.username, "admin");
        assert_eq!(creds.password, "pass");

        let anon_url = RedactedUrl::parse("rtsps://cam.local/live").expect("url");
        let anon_parsed = validate_rtsp_endpoint(&anon_url).expect("valid rtsps");
        assert!(extract_retina_credentials(&anon_parsed).is_none());

        let user_only_url = RedactedUrl::parse("rtsp://admin@192.168.1.50/live").expect("url");
        let user_only_parsed = validate_rtsp_endpoint(&user_only_url).expect("valid user-only");
        let user_only_creds = extract_retina_credentials(&user_only_parsed).expect("has username");
        assert_eq!(user_only_creds.username, "admin");
        assert_eq!(user_only_creds.password, "");

        let cfg = RtspIngestConfig {
            camera_id: CameraId::new("porch").expect("valid"),
            role: StreamRole::Record,
            url: valid_url,
            max_payload_bytes: 16,
        };
        let built =
            build_ingested_packet(&cfg, MediaCodec::H264, true, Bytes::from_static(b"idr"), 16)
                .expect("built");
        assert_eq!(built.camera_id, cfg.camera_id);
        assert_eq!(built.role, StreamRole::Record);
        assert_eq!(built.codec, MediaCodec::H264);
        assert!(built.is_keyframe);
        assert_eq!(built.payload.as_ref(), b"idr");
        assert!(build_ingested_packet(&cfg, MediaCodec::H264, false, Bytes::new(), 16).is_err());

        let http_url = RedactedUrl::parse("http://192.168.1.50/stream").expect("url");
        assert!(matches!(
            validate_rtsp_endpoint(&http_url),
            Err(MediaError::InvalidEndpoint(_))
        ));

        let ssrf_url = RedactedUrl::parse("rtsp://169.254.169.254/latest").expect("url");
        assert!(matches!(
            validate_rtsp_endpoint(&ssrf_url),
            Err(MediaError::InvalidEndpoint(_))
        ));

        assert!(validate_incoming_packet(MediaCodec::H264, &[], 1024).is_err());
        assert!(validate_incoming_packet(MediaCodec::H264, &[1, 2, 3], 2).is_err());
        assert!(validate_incoming_packet(MediaCodec::H264, &[1, 2], 2).is_ok());
        assert_eq!(effective_max_bytes(0), MAX_PACKET_PAYLOAD_BYTES);
        assert_eq!(effective_max_bytes(512), 512);
    }

    // @REQ-ING-001 @REQ-SEC-007
    #[tokio::test]
    async fn run_rtsp_ingest_rejects_ssrf_endpoint_before_connecting() {
        let cam = CameraId::new("porch").expect("valid");
        let bus = Arc::new(PacketBus::new(cam.clone()));
        let cfg = RtspIngestConfig {
            camera_id: cam,
            role: StreamRole::Record,
            url: RedactedUrl::parse("rtsp://169.254.169.254/live").expect("url"),
            max_payload_bytes: 0,
        };
        let cancel = CancellationToken::new();
        let err = run_rtsp_ingest(cfg, bus, cancel)
            .await
            .expect_err("ssrf rejected");
        assert!(matches!(err, MediaError::InvalidEndpoint(_)));
    }

    // @REQ-ING-001
    #[test]
    fn file_stream_source_publishes_valid_packets_and_rejects_oversized_frames() {
        let cam = CameraId::new("porch").expect("valid");
        let bus = PacketBus::new(cam.clone());
        let sub = bus
            .subscribe(8, BackpressurePolicy::DisconnectSlow)
            .expect("sub");

        let ok_src = FileStreamSource::new(
            vec![
                EncodedPacket {
                    camera_id: cam.clone(),
                    role: StreamRole::Record,
                    codec: MediaCodec::H264,
                    pts_us: 0,
                    dts_us: 0,
                    is_keyframe: true,
                    payload: Bytes::from_static(b"idr"),
                },
                EncodedPacket {
                    camera_id: cam.clone(),
                    role: StreamRole::Audio,
                    codec: MediaCodec::Aac,
                    pts_us: 20_000,
                    dts_us: 20_000,
                    is_keyframe: true,
                    payload: Bytes::from_static(b"aac"),
                },
            ],
            16,
        );
        let stats = ok_src.pump_into(&bus).expect("pumps");
        assert_eq!(stats.packets_published, 2);
        assert_eq!(stats.bytes_ingested, 6);
        assert!(sub.try_recv().is_some());
        assert!(sub.try_recv().is_some());

        let bad_src = FileStreamSource::new(
            vec![EncodedPacket {
                camera_id: cam,
                role: StreamRole::Record,
                codec: MediaCodec::H264,
                pts_us: 0,
                dts_us: 0,
                is_keyframe: true,
                payload: Bytes::from_static(b"oversized"),
            }],
            4,
        );
        assert!(matches!(
            bad_src.pump_into(&bus),
            Err(MediaError::InvalidPacket(_))
        ));
    }
}
