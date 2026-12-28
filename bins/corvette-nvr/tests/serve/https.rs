use super::*;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::{
    TlsConnector,
    client::TlsStream,
    rustls::{ClientConfig, ProtocolVersion, RootCertStore, version},
};

fn identity() -> rcgen::CertifiedKey<rcgen::KeyPair> {
    rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("fixture identity")
}

fn https(port: u16) -> String {
    format!("https: {{port: {port}, certificate: chain.pem, private_key: key.pem}}\n")
}

// @REQ-SEC-002
#[test]
fn invalid_identity_or_occupied_port_fails_startup_without_disclosing_pem() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let path = dir.join("config.yml");
    let occupied = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("socket");
    fs::write(&path, https(occupied.local_addr().expect("address").port())).expect("config");
    let pair = identity();
    fs::write(dir.join("chain.pem"), pair.cert.pem()).expect("cert");
    let fails = |reason: &str| {
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let mut err = Vec::new();
        let code =
            corvette_nvr::run_serve_with_cancel(&path, cancel, &mut Vec::new(), &mut err, None);
        assert_eq!(code, std::process::ExitCode::FAILURE);
        assert_eq!(
            String::from_utf8_lossy(&err),
            format!("Cannot start HTTPS: {reason}\n")
        );
    };
    let key = dir.join("key.pem");
    for invalid in ["never-print".into(), identity().signing_key.serialize_pem()] {
        fs::write(&key, invalid).expect("key");
        fails("invalid TLS identity");
    }
    let outside = tempfile::NamedTempFile::new().expect("outside");
    let pem = pair.signing_key.serialize_pem();
    fs::write(outside.path(), &pem).expect("external key");
    fs::remove_file(&key).expect("remove");
    std::os::unix::fs::symlink(outside.path(), &key).expect("escape");
    fails("invalid TLS identity");
    fs::remove_file(&key).expect("unlink");
    // A complete key at the front must not disguise oversized or truncated input.
    let mut padded = pem.into_bytes();
    padded.resize(1_048_576, b' ');
    fs::write(&key, &padded).expect("oversized key");
    fails("invalid TLS identity");
    padded.pop();
    fs::write(&key, padded).expect("matching key");
    fails("loopback bind failed");
}

async fn connect(
    addr: SocketAddr,
    roots: &RootCertStore,
    version: &'static tokio_rustls::rustls::SupportedProtocolVersion,
) -> TlsStream<TcpStream> {
    connect_alpn(addr, roots, version, b"http/1.1").await
}

async fn try_connect_alpn(
    addr: SocketAddr,
    roots: &RootCertStore,
    version: &'static tokio_rustls::rustls::SupportedProtocolVersion,
    protocol: &[u8],
) -> Result<TlsStream<TcpStream>, String> {
    // Fresh client config for a full authenticated handshake, not a resumed session.
    let mut config = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[version])
    .expect("client versions")
    .with_root_certificates(roots.clone())
    .with_no_client_auth();
    config.alpn_protocols = vec![protocol.to_vec()];
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|error| error.to_string())?;
    let tls = TlsConnector::from(Arc::new(config))
        .connect("localhost".try_into().expect("DNS name"), tcp)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(protocol));
    Ok(tls)
}

async fn connect_alpn(
    addr: SocketAddr,
    roots: &RootCertStore,
    version: &'static tokio_rustls::rustls::SupportedProtocolVersion,
    protocol: &[u8],
) -> TlsStream<TcpStream> {
    try_connect_alpn(addr, roots, version, protocol)
        .await
        .expect("local HTTPS listener or TLS handshake")
}

pub(super) async fn ready(addr: SocketAddr, roots: &RootCertStore) -> bool {
    try_connect_alpn(addr, roots, &version::TLS13, b"http/1.1")
        .await
        .is_ok()
}

async fn denied(mut tls: TlsStream<TcpStream>) {
    tls.write_all(b"GET /api/config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("GET");
    let mut status = [0; 12];
    tls.read_exact(&mut status).await.expect("status");
    assert_eq!(&status, b"HTTP/1.1 401");
}

// @REQ-SEC-002
#[tokio::test]
async fn tls_rotation_preserves_connections_and_the_same_recording_session() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let api = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("port");
    let mut addr = api.local_addr().expect("https address");
    let camera = listener().await;
    let rtsp = camera.local_addr().expect("camera address");
    let config = dir.join("config.yml");
    fs::write(&config, format!("{}storage: {{segment_seconds: 2}}\ncameras:\n  front:\n    record: {{enabled: true, continuous_days: 1}}\n    streams: [{{url: 'rtsp://{rtsp}/video/', roles: [record]}}]\n", https(addr.port()))).expect("config");
    let (old, new) = (identity(), identity());
    let mut roots = RootCertStore::empty();
    for pair in [&old, &new] {
        roots.add(pair.cert.der().clone()).expect("trust fixture");
    }
    let (chain, key) = (dir.join("chain.pem"), dir.join("key.pem"));
    fs::write(&chain, old.cert.pem()).expect("initial cert");
    fs::write(&key, old.signing_key.serialize_pem()).expect("initial key");
    drop(api);
    timeout(Duration::from_secs(8), async {
        let roots_for_retry = roots.clone();
        let (server, ports) =
            Server::start_with_retry(&config, FixturePorts::https(addr.port()), move |ports| {
                let roots = roots_for_retry.clone();
                async move {
                    ready(
                        SocketAddr::new(addr.ip(), ports.https.expect("HTTPS port")),
                        &roots,
                    )
                    .await
                }
            })
            .await;
        addr.set_port(ports.https.expect("HTTPS port"));
        let mut camera_stream = rtsp::camera(&camera, rtsp::h264(), &rtsp::AVC[..6]).await;
        let media = dir.join("recordings");
        recorded(&media, "front", 1).await;
        assert!(TcpStream::connect((rtsp.ip(), addr.port())).await.is_err());
        let mut clear = TcpStream::connect(addr).await.expect("tcp");
        clear
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("plaintext");
        let mut buf = [0; 4];
        let _ = clear.read(&mut buf).await;
        assert_ne!(&buf, b"HTTP");
        let _stalled = TcpStream::connect(addr).await.expect("stalled handshake");
        let first = connect(addr, &roots, &version::TLS13).await;
        let session = first.get_ref().1;
        assert_eq!(session.protocol_version(), Some(ProtocolVersion::TLSv1_3));
        assert_eq!(
            session.peer_certificates().expect("original chain"),
            [old.cert.der().clone()]
        );
        fs::write(&chain, new.cert.pem()).expect("cert before key");
        sleep(Duration::from_millis(600)).await;
        let during = connect(addr, &roots, &version::TLS12).await;
        assert_eq!(
            during.get_ref().1.peer_certificates().expect("last good")[0],
            *old.cert.der()
        );
        denied(during).await;
        let tmp = dir.join("key.next");
        fs::write(&tmp, new.signing_key.serialize_pem()).expect("stage key");
        fs::rename(tmp, key).expect("rotate");
        loop {
            let next = connect(addr, &roots, &version::TLS13).await;
            if next.get_ref().1.peer_certificates().expect("new chain")[0] == *new.cert.der() {
                denied(next).await;
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
        denied(first).await;
        rtsp::send_units(&mut camera_stream, &rtsp::AVC[6..], 7).await;
        recorded(&media, "front", 2).await;
        let log = server.stop(Signal::TERM, true).await;
        assert!(log.contains("1 cameras, 0 restarts"), "{log}");
        assert!(!log.contains("PRIVATE KEY"));
        assert!(log.contains("keeping previous TLS identity"), "{log}");
        assert_eq!(
            log.matches("HTTPS certificate reloaded").count(),
            1,
            "{log}"
        );
        recorded(&media, "front", 3).await;
        assert!(TcpStream::connect(addr).await.is_err());
    })
    .await
    .expect("TLS rotation and recording deadline");
}

mod auth;
