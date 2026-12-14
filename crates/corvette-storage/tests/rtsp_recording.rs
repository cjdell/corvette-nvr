//! Loopback RTSP camera; no camera, external executable or network access required.
#![allow(clippy::expect_used)]

use std::fs;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use base64::{Engine, engine::general_purpose::STANDARD};
use corvette_domain::{CameraId, StreamRole};
use corvette_media::{
    BackpressurePolicy, EncodedPacket, MediaCodec, PacketBus, VideoDimensions,
    ingest::run_video_session,
};
use corvette_storage::{RecorderConfig, SegmentRecorder};
use retina::client::{Session, SessionOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

// Two frames of synthetic black video, libx264 constrained baseline at 2 fps.
// SPS, PPS and slices are carried individually per RFC 6184, without Annex B prefixes.
const SPS: &str = "Z0LACtkJbARAAAADAEAAAAMBA8SJkg==";
const PPS: &str = "aMuDyyA=";
const IDR: &str = "ZYiEBTyYoAA/vyddeA==";
const P: &str = "QZo4CXlg";
const START: u32 = u32::MAX - 20_000;

async fn reply(io: &mut BufReader<TcpStream>, method: &str, headers: &str, body: &str) {
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(io.read_line(&mut request).await.expect("request"), 0);
    }
    assert!(request.starts_with(method), "{request}");
    let seq = request
        .lines()
        .find_map(|l| l.strip_prefix("CSeq: "))
        .expect("CSeq");
    let response = format!(
        "RTSP/1.0 200 OK\r\nCSeq: {seq}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    io.write_all(response.as_bytes()).await.expect("reply");
}

// Change resolution from 32x32 to 64x32 at the fourth GOP.
const AVC: &[(u32, &str, bool)] = &[
    (0, IDR, true),
    (1, P, true),
    (2, IDR, true),
    (3, P, true),
    (4, IDR, true),
    (5, P, true),
    (6, "Z0LACtkEWwEQAAADABAAAAMAQPEiZIA=", false),
    (6, PPS, false),
    (6, "ZYiEBTyYoAA/vycnJ11114A=", true),
    (7, "QZo4CXiY", true),
];

// Synthetic black frames, libx265 at 2 fps, no B-frames.
const HEVC: &[(u32, &str, bool)] = &[
    (0, "KAGvePhedf/+UYD7NWZ2vA==", true),
    (1, "AgHQCX4QxvD0UnE=", true),
];

async fn camera(listener: TcpListener, format: String, units: &[(u32, &str, bool)]) {
    let (socket, _) = listener.accept().await.expect("accept camera connection");
    let mut io = BufReader::new(socket);
    let sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\na=control:*\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 {format}\r\na=control:track1\r\n"
    );
    reply(
        &mut io,
        "DESCRIBE",
        "Content-Type: application/sdp\r\n",
        &sdp,
    )
    .await;
    reply(
        &mut io,
        "SETUP",
        "Session: test\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
        "",
    )
    .await;
    reply(&mut io, "PLAY", "Session: test\r\n", "").await;

    for (seq, (frame, encoded, marker)) in units.iter().copied().enumerate() {
        let nal = STANDARD.decode(encoded).expect("fixture NAL");
        let mut bytes = vec![b'$', 0];
        bytes.extend_from_slice(&(12 + nal.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&[0x80, if marker { 0xe0 } else { 0x60 }]);
        bytes.extend_from_slice(&(seq as u16 + 1).to_be_bytes());
        bytes.extend_from_slice(&START.wrapping_add(frame * 45_000).to_be_bytes());
        bytes.extend_from_slice(&42_u32.to_be_bytes());
        bytes.extend_from_slice(&nal);
        io.write_all(&bytes).await.expect("interleaved RTP");
    }
    io.shutdown().await.expect("end of video");
}

async fn receive(bus: &PacketBus) -> Vec<Arc<EncodedPacket>> {
    receive_format(
        bus,
        format!("H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets={SPS},{PPS}"),
        AVC,
    )
    .await
}

async fn receive_format(
    bus: &PacketBus,
    format: String,
    units: &'static [(u32, &'static str, bool)],
) -> Vec<Arc<EncodedPacket>> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind camera");
    let url = format!("rtsp://{}/video/", listener.local_addr().expect("address"));
    let server = tokio::spawn(camera(listener, format, units));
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

// @REQ-ING-001 @REQ-ING-004 @REQ-REC-001
#[tokio::test]
async fn real_rtsp_frames_rotate_on_keyframes_and_reconfigure_on_sps_change() {
    let cam = CameraId::new("fixture").expect("id");
    let bus = PacketBus::new(cam.clone());
    let before = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock");
    let packets = tokio::time::timeout(Duration::from_secs(5), receive(&bus))
        .await
        .expect("camera timeout");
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
