//! Spawn the actual NVR, negotiate RTSP, interrupt it and reopen the recording index.
#![cfg(unix)]
#![allow(clippy::expect_used)]

#[path = "../../../crates/corvette-storage/tests/support/rtsp.rs"]
mod rtsp;
use corvette_domain::CameraId;
use corvette_storage::{RecordingSegment, StorageDb};
use rustix::process::{Pid, Signal, kill_process};
use std::fs;
use std::future::Future;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_corvette-nvr"))
}

fn server_command(path: &Path) -> Command {
    let mut command = binary();
    command.arg("serve").arg(path);
    command
}

#[derive(Clone, Copy)]
struct FixturePorts {
    https: Option<u16>,
    restream: Option<u16>,
}
impl FixturePorts {
    fn https(port: u16) -> Self {
        Self {
            https: Some(port),
            restream: None,
        }
    }
    fn restream(port: u16) -> Self {
        Self {
            https: None,
            restream: Some(port),
        }
    }
}

struct Server(Option<Child>, Arc<Mutex<Vec<u8>>>, Option<JoinHandle<()>>);
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Server {
    fn start(path: &Path) -> Self {
        Self::start_command(server_command(path))
    }
    fn start_command(mut command: Command) -> Self {
        let mut child = command
            .env("RUST_LOG", "info")
            .env("FRIGATE_TEST_PASS", "camera-secret")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start NVR");
        let mut stderr = child.stderr.take().expect("stderr pipe");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let reader = captured.clone();
        let handle = std::thread::spawn(move || {
            let mut chunk = [0; 8192];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => reader
                        .lock()
                        .expect("stderr buffer")
                        .extend_from_slice(&chunk[..read]),
                }
            }
        });
        Self(Some(child), captured, Some(handle))
    }
    async fn exit_log(&mut self) -> Option<String> {
        self.0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("status")?;
        let output = self
            .0
            .take()
            .expect("child")
            .wait_with_output()
            .expect("logs");
        if let Some(handle) = self.2.take() {
            handle.join().expect("stderr reader");
        }
        let stderr = self.1.lock().expect("stderr buffer").clone();
        Some(format!(
            "{}{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&stderr)
        ))
    }
    async fn start_with_retry<F, Fut>(
        path: &Path,
        ports: FixturePorts,
        ready: F,
    ) -> (Self, FixturePorts)
    where
        F: FnMut(FixturePorts) -> Fut,
        Fut: Future<Output = bool>,
    {
        Self::start_with_retry_using(path, ports, ready, Self::start).await
    }
    async fn start_with_retry_using<F, Fut, S>(
        path: &Path,
        mut ports: FixturePorts,
        mut ready: F,
        start: S,
    ) -> (Self, FixturePorts)
    where
        F: FnMut(FixturePorts) -> Fut,
        Fut: Future<Output = bool>,
        S: Fn(&Path) -> Self,
    {
        let mut text = fs::read_to_string(path).expect("config");
        let mut retry = None;
        for attempt in 0..8 {
            if let Some(restream) = retry {
                let old = if restream {
                    ports.restream.expect("restream port")
                } else {
                    ports.https.expect("HTTPS port")
                };
                let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .expect("port");
                let next = listener.local_addr().expect("address").port();
                drop(listener);
                let needle = format!("port: {old}");
                assert_eq!(text.matches(&needle).count(), 1, "port row");
                text = text.replace(&needle, &format!("port: {next}"));
                fs::write(path, &text).expect("config");
                if restream {
                    ports.restream = Some(next);
                } else {
                    ports.https = Some(next);
                }
            }
            let mut server = start(path);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(log) = server.exit_log().await {
                    let bind_failure = log.contains("loopback bind failed")
                        || log.contains("Cannot start loopback RTSP listener");
                    if bind_failure && attempt < 7 {
                        retry = Some(log.contains("Cannot start loopback RTSP listener"));
                        break;
                    }
                    panic!("server exited during startup: {log}");
                }
                let is_ready = timeout(Duration::from_millis(250), ready(ports))
                    .await
                    .unwrap_or(false);
                if is_ready {
                    return (server, ports);
                }
                assert!(Instant::now() < deadline, "server readiness deadline");
                sleep(Duration::from_millis(10)).await;
            }
        }
        unreachable!()
    }
    async fn stop(self, signal: Signal, success: bool) -> String {
        self.stop_with_log(signal, success, String::new).await
    }
    async fn stop_with_log(
        mut self,
        signal: Signal,
        success: bool,
        captured: impl FnOnce() -> String,
    ) -> String {
        let child = self.0.as_mut().expect("child");
        kill_process(Pid::from_child(child), signal).expect("send signal");
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().expect("status").is_none() {
            assert!(Instant::now() < deadline, "shutdown deadline");
            sleep(Duration::from_millis(10)).await;
        }
        let output = self
            .0
            .take()
            .expect("child")
            .wait_with_output()
            .expect("logs");
        if let Some(handle) = self.2.take() {
            handle.join().expect("stderr reader");
        }
        let stderr = self.1.lock().expect("stderr buffer").clone();
        let log = format!(
            "{}{}{}",
            captured(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&stderr)
        );
        assert!(!log.contains("camera-secret"));
        assert_eq!(output.status.success(), success, "{log}");
        assert!(log.contains("timed_out=false"), "{log}");
        log
    }
}

// Ask the OS which local interface it would use. UDP connect sends no packets.
// The fixture accepts only its own host, never a remote camera or loopback override.
async fn listener() -> TcpListener {
    let route = std::net::UdpSocket::bind("0.0.0.0:0").expect("socket");
    route
        .connect("192.0.2.1:9")
        .expect("non-loopback IPv4 route");
    TcpListener::bind((route.local_addr().expect("local").ip(), 0))
        .await
        .expect("bind")
}

// @REQ-SEC-002
#[tokio::test]
async fn startup_retries_a_port_taken_before_bind() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let pair = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("identity");
    fs::write(dir.join("chain.pem"), pair.cert.pem()).expect("cert");
    fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).expect("key");
    let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("port");
    let occupied_port = occupied.local_addr().expect("address").port();
    let path = dir.join("config.yml");
    fs::write(
        &path,
        format!(
            "https: {{port: {occupied_port}, certificate: chain.pem, private_key: key.pem}}\nstorage: {{directory: recordings}}\ncameras:\n  door: {{enabled: false}}\n"
        ),
    )
    .expect("config");
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(pair.cert.der().clone()).expect("trust fixture");
    let ip = std::net::Ipv4Addr::LOCALHOST;
    let (server, ports) =
        Server::start_with_retry(&path, FixturePorts::https(occupied_port), move |ports| {
            let roots = roots.clone();
            async move {
                https::ready(
                    SocketAddr::from((ip, ports.https.expect("HTTPS port"))),
                    &roots,
                )
                .await
            }
        })
        .await;
    assert_ne!(ports.https, Some(occupied_port));
    let port = ports.https.expect("HTTPS port");
    assert!(
        fs::read_to_string(&path)
            .expect("config")
            .contains(&format!("port: {port}"))
    );
    drop(occupied);
    server.stop(Signal::TERM, true).await;
}

// @REQ-SEC-002
#[tokio::test]
async fn startup_waits_for_a_slow_tls_listener() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let pair = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("identity");
    fs::write(dir.join("chain.pem"), pair.cert.pem()).expect("cert");
    fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).expect("key");
    let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("port");
    let occupied_port = occupied.local_addr().expect("address").port();
    let path = dir.join("config.yml");
    let stdin_config = dir.join("stdin-config.yml");
    std::os::unix::fs::symlink("/dev/stdin", &stdin_config).expect("stdin config");
    fs::write(
        &path,
        format!(
            "https: {{port: {occupied_port}, certificate: chain.pem, private_key: key.pem}}\nstorage: {{directory: recordings}}\ncameras:\n  door: {{enabled: false}}\n"
        ),
    )
    .expect("config");
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(pair.cert.der().clone()).expect("trust fixture");
    let ip = std::net::Ipv4Addr::LOCALHOST;
    let start = |path: &Path| {
        let mut server = Server::start_command(server_command(&stdin_config));
        let mut stdin = server
            .0
            .as_mut()
            .expect("child")
            .stdin
            .take()
            .expect("stdin");
        let config = fs::read(path).expect("config");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            stdin.write_all(&config).expect("config input");
        });
        server
    };
    let (server, ports) = Server::start_with_retry_using(
        &path,
        FixturePorts::https(occupied_port),
        move |ports| {
            let roots = roots.clone();
            async move {
                https::ready(
                    SocketAddr::from((ip, ports.https.expect("HTTPS port"))),
                    &roots,
                )
                .await
            }
        },
        start,
    )
    .await;
    assert_ne!(ports.https, Some(occupied_port));
    drop(occupied);
    server.stop(Signal::TERM, true).await;
}

// @REQ-STR-005
#[tokio::test]
async fn startup_retries_a_restream_port_taken_before_bind() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("port");
    let occupied_port = occupied.local_addr().expect("address").port();
    let path = dir.join("config.yml");
    fs::write(
        &path,
        format!(
            "restream: {{port: {occupied_port}, streams: {{door: local-fixture credential}}}}\nstorage: {{directory: recordings}}\ncameras:\n  door: {{enabled: false}}\n"
        ),
    )
    .expect("config");
    let ip = std::net::Ipv4Addr::LOCALHOST;
    let (server, ports) = Server::start_with_retry(
        &path,
        FixturePorts::restream(occupied_port),
        move |ports| async move {
            restream::ready(
                SocketAddr::from((ip, ports.restream.expect("restream port"))),
                "door",
            )
            .await
        },
    )
    .await;
    assert_ne!(ports.restream, Some(occupied_port));
    let port = ports.restream.expect("restream port");
    assert!(
        fs::read_to_string(&path)
            .expect("config")
            .contains(&format!("port: {port}"))
    );
    drop(occupied);
    server.stop(Signal::TERM, true).await;
}

fn recorded_payload(dir: &Path, cam: &CameraId, row: &RecordingSegment) -> Vec<u8> {
    assert_eq!(&row.camera_id, cam);
    assert!(row.start_time_s > 1_600_000_000 && row.end_time_s > row.start_time_s);
    let mut media = fs::read(dir.join(&row.relative_path)).expect("recording");
    assert_eq!(media.len() as u64, row.segment_size_bytes);
    let boxes = corvette_media::parse_top_level_boxes(&media).expect("mp4");
    let (kind, len) = *boxes.last().expect("media");
    assert_eq!(&kind, b"mdat");
    media.drain(..media.len() - len + 8);
    media
}

async fn recorded(dir: &Path, cam: &str, count: usize) {
    let db = StorageDb::open(&dir.join("index.sqlite")).expect("reopen");
    let cam = CameraId::new(cam).expect("id");
    timeout(Duration::from_secs(3), async {
        loop {
            let rows = db.list_segments_for_camera(&cam).expect("rows");
            if rows.len() >= count {
                assert_eq!(rows.len(), count);
                for row in &rows {
                    assert!(!recorded_payload(dir, &cam, row).is_empty());
                }
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture segment was not indexed");
}

// @REQ-FND-001 @REQ-FND-003 @REQ-STR-001 @REQ-REC-001 @REQ-CFG-003 @REQ-ING-005
#[tokio::test]
async fn serve_records_two_cameras_recovers_and_flushes_on_both_signals() {
    let dir = tempfile::tempdir().expect("root");
    let config = dir.path().join("config.yml");
    let media = dir.path().join("media");
    let front = listener().await;
    let rear = listener().await;
    let front_addr = front.local_addr().expect("front");
    let rear_addr = rear.local_addr().expect("rear");
    let yaml = format!(
        r#"storage: {{ directory: media, segment_seconds: 2 }}
defaults: {{record: {{enabled: true, continuous_days: 1}}}}
profiles: {{ night: {{}} }}
active_profile: night
cameras:
  front:
    streams:
      - url: rtsp://user:${{FRIGATE_TEST_PASS}}@{front_addr}/video/
        roles: [record, detect, live]
      - url: rtsp://user:${{FRIGATE_TEST_PASS}}@{front_addr}/video/
        roles: [record]
  rear:
    ffmpeg:
      inputs: [{{path: 'rtsp://{rear_addr}/video/', roles: [record]}}]
  disabled:
    profile_overrides: {{night: {{enabled: false}}}}
    streams: [{{url: 'rtsp://127.0.0.1/no', roles: [record]}}]
"#
    );
    fs::write(&config, &yaml).expect("yaml");
    timeout(Duration::from_secs(8), async {
        let server = Server::start(&config);
        let (first, healthy) = tokio::join!(
            rtsp::camera(&front, rtsp::h264(), rtsp::AVC),
            rtsp::camera(&rear, rtsp::h264(), rtsp::AVC)
        );
        drop(first);
        let reconnect = rtsp::camera(&front, rtsp::h264(), rtsp::AVC).await;
        recorded(&media, "front", 5).await;
        recorded(&media, "rear", 2).await;
        assert!(
            timeout(Duration::from_millis(40), rear.accept())
                .await
                .is_err()
        );
        let log = server.stop(Signal::TERM, true).await;
        assert!(log.contains("2 cameras, 1 restarts"), "{log}");
        drop((healthy, reconnect));
        recorded(&media, "front", 6).await;
        recorded(&media, "rear", 3).await;
        assert!(!media.join("disabled").exists());
        fs::remove_file(media.join("index.sqlite")).expect("simulate missing index");
        let server = Server::start(&config);
        let (_front, _rear) = tokio::join!(
            rtsp::camera(&front, rtsp::h264(), rtsp::AVC),
            rtsp::camera(&rear, rtsp::h264(), rtsp::AVC)
        );
        recorded(&media, "front", 8).await;
        recorded(&media, "rear", 5).await;
        server.stop(Signal::INT, true).await;
        recorded(&media, "front", 9).await;
        recorded(&media, "rear", 6).await;
        assert_eq!(fs::read_to_string(&config).expect("template"), yaml);
    })
    .await
    .expect("camera or shutdown timeout");
}

// @REQ-SEC-007 @REQ-FND-003 @REQ-CFG-003
#[test]
fn rejected_startup_never_connects_or_leaks_secrets() {
    let dir = tempfile::tempdir().expect("root");
    let path = dir.path().join("config.yaml");
    for (storage, input) in [
        ("directory: ../escape", "rtsp://192.0.2.1/video"),
        ("queue_packets: 0", "rtsp://192.0.2.1/video"),
        ("queue_packets: 129", "rtsp://192.0.2.1/video"),
        ("segment_seconds: 0", "rtsp://192.0.2.1/video"),
        ("segment_seconds: 61", "rtsp://192.0.2.1/video"),
        ("", "rtsp://127.0.0.1/video"),
        ("", "rtsp://169.254.169.254/video"),
        (
            "",
            "rtsp://user:${FRIGATE_MISSING_TEST_SECRET}@192.0.2.1/video",
        ),
        ("", "rtsps://user:never-print@192.0.2.1/video"),
    ] {
        fs::write(&path,format!("storage: {{{storage}}}\ncameras:\n  front:\n    record: {{enabled: true, continuous_days: 1}}\n    streams: [{{url: '{input}', roles: [record]}}]\n")).expect("yaml");
        let mut errors = Vec::new();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let code =
            corvette_nvr::run_serve_with_cancel(&path, cancel, &mut Vec::new(), &mut errors, None);
        assert_eq!(code, std::process::ExitCode::FAILURE, "{storage}");
        assert!(!errors.is_empty() && !String::from_utf8_lossy(&errors).contains("never-print"));
    }
}

// @REQ-FND-001 @REQ-REC-001
#[tokio::test]
async fn final_write_failure_is_not_a_clean_shutdown() {
    let dir = tempfile::tempdir().expect("root");
    let config = dir.path().join("config.yml");
    let media = dir.path().join("recordings");
    let camera = listener().await;
    let addr = camera.local_addr().expect("camera address");
    fs::write(&config, format!("storage: {{segment_seconds: 2}}\ncameras:\n  gate:\n    record: {{enabled: true, continuous_days: 1}}\n    streams: [{{url: 'rtsp://{addr}/video/', roles: [record]}}]\n")).expect("yaml");
    timeout(Duration::from_secs(8), async {
        let server = Server::start(&config);
        let _connection = rtsp::camera(&camera, rtsp::h264(), rtsp::AVC).await;
        recorded(&media, "gate", 2).await;
        fs::rename(media.join("gate"), media.join("saved")).expect("move camera directory");
        fs::write(media.join("gate"), "not a directory").expect("obstruct final write");
        let log = server.stop(Signal::TERM, false).await;
        assert!(
            log.contains("Shutdown incomplete: 1 failed flushes"),
            "{log}"
        );
        assert_eq!(
            fs::read_dir(media.join("saved")).expect("sealed").count(),
            2
        );
    })
    .await
    .expect("bounded failed shutdown");
}

#[path = "serve/recording_gate.rs"]
mod recording_gate;

#[path = "serve/https.rs"]
mod https;

#[path = "serve/restream.rs"]
mod restream;

#[path = "serve/enrichments.rs"]
mod enrichments;
