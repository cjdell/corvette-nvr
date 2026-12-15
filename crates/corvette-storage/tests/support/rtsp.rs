//! Shared synthetic camera for storage and binary-level tests.
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub fn h264() -> String {
    format!("H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets={SPS},{PPS}")
}

// Two frames of synthetic black video, libx264 constrained baseline at 2 fps.
// SPS, PPS and slices are carried individually per RFC 6184, without Annex B prefixes.
const SPS: &str = "Z0LACtkJbARAAAADAEAAAAMBA8SJkg==";
const PPS: &str = "aMuDyyA=";
const IDR: &str = "ZYiEBTyYoAA/vyddeA==";
const P: &str = "QZo4CXlg";
const START: u32 = u32::MAX - 20_000;

pub async fn reply(io: &mut BufReader<TcpStream>, method: &str, headers: &str, body: &str) {
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(io.read_line(&mut request).await.expect("request"), 0);
    }
    assert!(request.starts_with(method));
    assert!(!request.contains('@'));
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
pub const AVC: &[(u32, &str, bool)] = &[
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

pub async fn open(listener: &TcpListener, format: &str) -> BufReader<TcpStream> {
    let (socket, peer) = listener.accept().await.expect("accept camera connection");
    assert_eq!(peer.ip(), listener.local_addr().expect("address").ip());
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

    io
}

pub fn append_rtp(bytes: &mut Vec<u8>, seq: u16, ticks: u32, marker: bool, nal: &[u8]) {
    bytes.extend_from_slice(&[b'$', 0]);
    bytes.extend_from_slice(
        &u16::try_from(12 + nal.len())
            .expect("RTP length")
            .to_be_bytes(),
    );
    bytes.extend_from_slice(&[0x80, if marker { 0xe0 } else { 0x60 }]);
    bytes.extend_from_slice(&seq.to_be_bytes());
    bytes.extend_from_slice(&START.wrapping_add(ticks).to_be_bytes());
    bytes.extend_from_slice(&42_u32.to_be_bytes());
    bytes.extend_from_slice(nal);
}

pub async fn camera(
    listener: &TcpListener,
    format: String,
    units: &[(u32, &str, bool)],
) -> TcpStream {
    let mut socket = open(listener, &format).await.into_inner();
    send_units(&mut socket, units, 1).await;
    socket
}

pub async fn send_units(socket: &mut TcpStream, units: &[(u32, &str, bool)], first: u16) {
    for (seq, (frame, encoded, marker)) in units.iter().copied().enumerate() {
        let nal = STANDARD.decode(encoded).expect("fixture NAL");
        let mut bytes = Vec::new();
        append_rtp(&mut bytes, first + seq as u16, frame * 45_000, marker, &nal);
        socket.write_all(&bytes).await.expect("interleaved RTP");
    }
}
