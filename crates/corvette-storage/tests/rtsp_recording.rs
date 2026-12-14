//! Loopback RTSP camera; no camera, external executable or network access required.
#![allow(clippy::expect_used)]

use std::fs;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use corvette_domain::{CameraId, StreamRole};
use corvette_media::{
    BackpressurePolicy, EncodedPacket, MediaCodec, PacketBus, VideoDimensions,
    ingest::run_video_session,
};
use corvette_storage::{RecorderConfig, SegmentRecorder};
use retina::client::{Session, SessionOptions};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[path = "support/rtsp.rs"]
mod rtsp;

// Synthetic black frames, libx265 at 2 fps, no B-frames.
const HEVC: &[(u32, &str, bool)] = &[
    (0, "KAGvePhedf/+UYD7NWZ2vA==", true),
    (1, "AgHQCX4QxvD0UnE=", true),
];

async fn receive(bus: &PacketBus) -> Vec<Arc<EncodedPacket>> {
    receive_format(bus, rtsp::h264(), rtsp::AVC).await
}

async fn receive_format(
    bus: &PacketBus,
    format: String,
    units: &'static [(u32, &'static str, bool)],
) -> Vec<Arc<EncodedPacket>> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind camera");
    let url = format!("rtsp://{}/video/", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        drop(rtsp::camera(&listener, format, units).await);
    });
    // Inject the described session rather than relaxing the NVR's loopback policy.
    let session = Session::describe(url.parse().expect("URL"), SessionOptions::default())
        .await
        .expect("describe");
    let sub = bus
        .subscribe(16, BackpressurePolicy::DisconnectSlow)
        .expect("subscribe");
    let stats = run_video_session(
        session,
        StreamRole::Record,
        1024,
        bus,
        &CancellationToken::new(),
    )
    .await
    .expect("ingest");
    server.await.expect("camera");
    let packets: Vec<_> = std::iter::from_fn(|| sub.try_recv()).collect();
    assert_eq!(stats.packets_published, packets.len() as u64);
    assert_eq!(packets.len(), units.iter().filter(|u| u.2).count());
    assert_eq!(
        stats.bytes_ingested,
        packets.iter().map(|p| p.payload.len() as u64).sum::<u64>()
    );
    packets
}

fn new_recorder(packet: &EncodedPacket) -> (std::path::PathBuf, SegmentRecorder) {
    let first = packet.video.as_ref().expect("parameters");
    let root = std::env::temp_dir().join(format!(
        "corvette-rtsp-{}-{}-{}",
        std::process::id(),
        packet.camera_id.as_str(),
        first.start_unix_us
    ));
    let recorder = SegmentRecorder::new(RecorderConfig {
        camera_id: packet.camera_id.clone(),
        recordings_root: root.clone(),
        segment_duration_us: 2_000_000,
        codec: first.descriptor.codec,
        dimensions: first.descriptor.dimensions.expect("dimensions"),
        timescale: first.descriptor.clock_rate,
        extradata: first.descriptor.extradata.clone(),
    })
    .expect("recorder");
    (root, recorder)
}

// @REQ-ING-004 @REQ-REC-001
#[tokio::test]
async fn reconnect_resets_media_time_and_separates_identical_formats() {
    let bus = PacketBus::new(CameraId::new("reconnect").expect("id"));
    let (initial, restarted) = tokio::time::timeout(Duration::from_secs(5), async {
        (receive(&bus).await, receive(&bus).await)
    })
    .await
    .expect("camera timeout");
    let (root, mut recorder) = new_recorder(&initial[0]);
    for packet in &initial[..2] {
        assert!(recorder.push_packet(packet).expect("record").is_none());
    }
    assert_eq!(restarted[0].pts_us, 0);
    let first = recorder
        .push_packet(&restarted[0])
        .expect("record")
        .expect("rotate on reconnect");
    let second = recorder.flush().expect("flush").expect("new segment");
    assert_ne!(first.relative_path, second.relative_path);
    assert!(root.join(first.relative_path).is_file());
    assert!(root.join(second.relative_path).is_file());
    fs::remove_dir_all(root).expect("clean up segments");
}

// @REQ-ING-001 @REQ-ING-004 @REQ-REC-001 @REQ-FND-003 @REQ-STR-001
#[tokio::test]
async fn real_rtsp_rotates_and_reconfigures_despite_stalled_subscribers() {
    let cam = CameraId::new("fixture").expect("id");
    let bus = PacketBus::new(cam.clone());
    // Leave all ten queues unread through the complete camera session.
    let viewers: Vec<_> = (0..10)
        .map(|_| {
            bus.subscribe(1, BackpressurePolicy::DropOldest)
                .expect("viewer")
        })
        .collect();
    let stalled = bus
        .subscribe(1, BackpressurePolicy::DisconnectSlow)
        .expect("stalled");
    let before = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock");
    let packets = tokio::time::timeout(Duration::from_secs(5), receive(&bus))
        .await
        .expect("camera timeout");
    assert!(stalled.is_closed());
    for viewer in viewers {
        assert_eq!(viewer.dropped_count(), packets.len() as u64 - 1);
        let newest = viewer.try_recv().expect("latest only");
        assert!(Arc::ptr_eq(&newest, packets.last().expect("recorded")));
        assert!(viewer.try_recv().is_none());
    }
    let first = packets[0].video.as_ref().expect("parameters");
    assert!(first.start_unix_us >= before.as_micros() as i64);
    assert_eq!(first.descriptor.clock_rate, 90_000);
    assert_eq!(first.descriptor.extradata[0], 1);
    for (i, packet) in packets.iter().enumerate() {
        let video = packet.video.as_ref().expect("video");
        assert_eq!(packet.camera_id, cam);
        assert_eq!(packet.role, StreamRole::Record);
        assert_eq!(packet.codec, MediaCodec::H264);
        assert_eq!(packet.pts_us, i as i64 * 500_000);
        assert_eq!(packet.dts_us, packet.pts_us);
        assert_eq!(packet.is_keyframe, i % 2 == 0);
        assert_eq!(video.start_unix_us, first.start_unix_us);
        assert_eq!(Arc::ptr_eq(first, video), i < 6);
        assert_eq!(
            video.descriptor.dimensions,
            Some(VideoDimensions {
                width: if i < 6 { 32 } else { 64 },
                height: 32
            })
        );
    }
    let (root, mut recorder) = new_recorder(&packets[0]);
    let mut completed = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        let rotated = recorder.push_packet(packet).expect("record");
        assert_eq!(rotated.is_some(), matches!(i, 4 | 6));
        completed.extend(rotated);
    }
    completed.extend(recorder.flush().expect("flush"));
    assert_eq!(completed.len(), 3);
    for (seg, index) in completed.iter().zip([0, 4, 6]) {
        let pkt = &packets[index];
        assert_eq!(
            seg.start_time_s,
            (first.start_unix_us + pkt.pts_us) / 1_000_000
        );
        let data = fs::read(root.join(&seg.relative_path)).expect("recording");
        let extra = &pkt.video.as_ref().expect("video").descriptor.extradata;
        assert!(data.windows(extra.len()).any(|bytes| bytes == extra));
        let tfdt = data.windows(4).position(|w| w == b"tfdt").expect("tfdt");
        let decode_time =
            u64::from_be_bytes(data[tfdt + 8..tfdt + 16].try_into().expect("decode time"));
        assert_eq!(decode_time, index as u64 * 45_000);
        let mdat = data.windows(4).position(|w| w == b"mdat").expect("mdat");
        let end = if index == 0 { 4 } else { index + 2 };
        let expected: Vec<u8> = packets[index..end]
            .iter()
            .flat_map(|p| p.payload.iter().copied())
            .collect();
        assert_eq!(data[mdat + 4..], expected);
    }
    fs::remove_dir_all(root).expect("clean up segments");
}

// @REQ-ING-001 @REQ-ING-004 @REQ-REC-001
#[tokio::test]
async fn hevc_session_provides_decoder_config_and_rejects_missing_parameters() {
    let bus = PacketBus::new(CameraId::new("hevc").expect("id"));
    let format = "H265/90000\r\na=fmtp:96 sprop-vps=QAEMAf//AWAAAAMAkAAAAwAAAwAekoCQ;sprop-sps=QgEBAWAAAAMAkAAAAwAAAwAeoCCDFlkq5MrwFoCAAAADAIAAAAMBBA==;sprop-pps=RAHBc9CJ";
    let packets = tokio::time::timeout(
        Duration::from_secs(5),
        receive_format(&bus, format.into(), HEVC),
    )
    .await
    .expect("camera timeout");
    let desc = &packets[0]
        .video
        .as_ref()
        .expect("HEVC parameters")
        .descriptor;
    assert_eq!(desc.codec, MediaCodec::H265);
    assert_eq!(
        desc.dimensions,
        Some(VideoDimensions {
            width: 64,
            height: 48
        })
    );
    assert!(packets[0].is_keyframe);
    assert!(!packets[1].is_keyframe);
    let (root, mut recorder) = new_recorder(&packets[0]);
    recorder.push_packet(&packets[0]).expect("record");
    let mut missing = packets[1].clone();
    Arc::make_mut(&mut missing).video = None;
    assert!(recorder.push_packet(&missing).is_err());
    recorder.push_packet(&packets[1]).expect("record");
    let segment = recorder.flush().expect("flush").expect("segment");
    let data = fs::read(root.join(segment.relative_path)).expect("recording");
    assert!(data.windows(4).any(|b| b == b"hvcC"));
    assert!(
        data.windows(desc.extradata.len())
            .any(|b| b == desc.extradata)
    );
    fs::remove_dir_all(root).expect("clean up segments");
}
