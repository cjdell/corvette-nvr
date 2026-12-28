//! Release-only workload, separate from the NVR process and its memory budget.
use super::{FixturePorts, Server, listener, recorded_payload, restream, rtsp};
use base64::{Engine, engine::general_purpose::STANDARD};
use corvette_domain::CameraId;
use corvette_storage::StorageDb;
use rustix::process::Signal;
use std::{fs, net::SocketAddr, path::Path, time::Duration};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until, timeout};

const RSS_LIMIT: u64 = 50_000_000;

fn within_budget(samples: &[u64], limit: u64) -> bool {
    !samples.is_empty() && samples.iter().all(|&sample| (1..limit).contains(&sample))
}

// @REQ-FND-005
#[test]
fn budget_requires_valid_samples_and_rejects_even_one_peak_at_limit() {
    assert!(within_budget(&[1, RSS_LIMIT - 1], RSS_LIMIT));
    assert!(!within_budget(&[1, RSS_LIMIT, 1], RSS_LIMIT));
    assert!(!within_budget(&[1, 11, 1], 10));
    assert!(!within_budget(&[0, 1], RSS_LIMIT));
    assert!(!within_budget(&[], RSS_LIMIT));
}

// Synthetic 1280x720 black GOP, libx264 at 10 Hz, one thread, keyint=20,
// bframes=0:ref=1:weightp=0. One base64 slice per line; SPS/PPS sent via SDP.
const FORMAT: &str = "H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets=Z2QAH6y0AoAt2AiAAAADAIAAAAoHjBlQ,aO4PLIs=";
const FPS: u32 = 10;
const GOP: u32 = 20;
const SEGMENT: u32 = 10 * FPS;
const CAMERAS: usize = 4;

// ISO/IEC 14496-10 user_data_unregistered SEI. Give every frame a unique
// camera/ordinal stamp and deterministic padding for ~2 Mbit/s compressed load.
fn frame(camera: usize, ordinal: u32) -> [Vec<u8>; 2] {
    let mut sei = vec![6, 5];
    let len = 24_850;
    sei.extend(std::iter::repeat_n(255, len / 255));
    sei.push((len % 255) as u8);
    let end = sei.len() + len;
    sei.extend_from_slice(b"corvette-fixture");
    sei.extend_from_slice(format!("{camera}:{ordinal:08}").as_bytes());
    sei.resize(end, b'.');
    sei.push(0x80);
    let slice = include_str!("black720p.txt")
        .lines()
        .nth((ordinal % GOP) as usize)
        .expect("slice");
    [sei, STANDARD.decode(slice).expect("H.264")]
}

// Disconnect only camera 0, twice, after the uninterrupted measurement.
// Siblings continue through both backoffs (1 + 2 seconds) and short sessions.
fn sessions(camera: usize, seconds: u32) -> Vec<u32> {
    if camera == 0 {
        vec![seconds * FPS, GOP, GOP]
    } else {
        vec![(seconds + 3) * FPS + 2 * GOP]
    }
}

async fn stream(listener: TcpListener, camera: usize, seconds: u32) -> TcpStream {
    let mut ordinal = 0;
    let mut lengths = sessions(camera, seconds).into_iter().peekable();
    loop {
        let count = lengths.next().expect("session");
        let mut io = rtsp::open(&listener, FORMAT).await;
        let start = Instant::now();
        let mut seq = 1_u16;
        let mut bytes = Vec::new();
        for i in 0..count {
            let due = start + Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));
            tokio::select! {
                () = sleep_until(due) => (),
                request = io.fill_buf() => {
                    assert!(!request.expect("socket").is_empty(), "client closed");
                    rtsp::reply(&mut io, "OPTIONS", "", "").await;
                    sleep_until(due).await;
                }
            }
            bytes.clear();
            for nal in frame(camera, ordinal) {
                rtsp::append_rtp(&mut bytes, seq, i * (90_000 / FPS), nal[0] != 6, &nal);
                seq = seq.wrapping_add(1);
            }
            io.write_all(&bytes).await.expect("send frame");
            ordinal += 1;
        }
        sleep(Duration::from_millis(100)).await;
        if lengths.peek().is_none() {
            return io.into_inner();
        }
    }
}

fn verify_camera(db: &StorageDb, root: &Path, camera: usize, seconds: u32) {
    let id = CameraId::new(&format!("cam{camera}")).expect("id");
    let rows = db.list_segments_for_camera(&id).expect("recordings");
    let mut segments = rows.iter();
    let mut ordinal = 0;
    for count in sessions(camera, seconds) {
        for start in (0..count).step_by(SEGMENT as usize) {
            let row = segments.next().expect("missing segment");
            let payload = recorded_payload(root, &id, row);
            let mut data = payload.as_slice();
            for _ in 0..SEGMENT.min(count - start) {
                for nal in frame(camera, ordinal) {
                    data = data
                        .strip_prefix(&(nal.len() as u32).to_be_bytes())
                        .expect("NAL length");
                    data = data.strip_prefix(nal.as_slice()).unwrap_or_else(|| {
                        panic!("camera {camera}, frame {ordinal} corrupted or out of sequence")
                    });
                }
                ordinal += 1;
            }
            assert!(data.is_empty(), "extra payload");
        }
    }
    assert!(segments.next().is_none(), "extra segment");
    println!("{id}: {ordinal} frames in {} segments", rows.len());
}

pub(super) fn rss(system: &mut System, pid: Pid) -> u64 {
    let refreshed = system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    assert_eq!(refreshed, 1, "NVR process unavailable");
    system.process(pid).expect("NVR").memory()
}

async fn trial(seconds: u32, viewers: bool) {
    println!("four cameras, RTSP viewer stress: {viewers}");
    let dir = tempfile::tempdir().expect("archive");
    let config = dir.path().join("config.yml");
    let mut yaml = String::from(
        "storage: {segment_seconds: 10, queue_packets: 32}\ndefaults: {record: {enabled: true, continuous_days: 1}}\ncameras:\n",
    );
    let mut sources = JoinSet::new();
    for camera in 0..CAMERAS {
        let socket = listener().await;
        let addr = socket.local_addr().expect("camera");
        yaml.push_str(&format!(
            "  cam{camera}:\n    streams: [{{url: 'rtsp://{addr}/video/', roles: [record]}}]\n"
        ));
        sources.spawn(stream(socket, camera, seconds));
    }
    let mut addr = if viewers {
        let addr = restream::local_addr().await;
        yaml.push_str(&format!(
            "restream: {{port: {}, streams: {{cam1: {}}}}}\n",
            addr.port(),
            restream::PASSWORD
        ));
        Some(addr)
    } else {
        None
    };
    fs::write(&config, yaml).expect("yaml");
    let server = if let Some(address) = addr {
        let (server, ports) = Server::start_with_retry(
            &config,
            FixturePorts::restream(address.port()),
            move |ports| async move {
                restream::ready(
                    SocketAddr::new(address.ip(), ports.restream.expect("restream port")),
                    "cam1",
                )
                .await
            },
        )
        .await;
        addr = Some(SocketAddr::new(
            address.ip(),
            ports.restream.expect("restream port"),
        ));
        server
    } else {
        Server::start(&config)
    };
    let clients = addr.map(|addr| tokio::spawn(restream::exercise_viewers(addr)));
    let pid = Pid::from_u32(server.0.as_ref().expect("child").id());
    let mut system = System::new().expect("process sampler");
    let mut samples = Vec::new();
    let mut sockets = Vec::new();
    let mut steady = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let start = Instant::now();
    tick.tick().await;
    while sockets.len() < CAMERAS {
        tokio::select! {
            result = sources.join_next() => sockets.push(result.expect("source").expect("camera")),
            _ = tick.tick() => {
                let bytes = rss(&mut system, pid);
                if (20..u64::from(seconds)).contains(&start.elapsed().as_secs()) {
                    steady.push(bytes);
                }
                samples.push(bytes);
            },
        }
    }
    if let Some(clients) = clients {
        assert!(clients.is_finished(), "viewer stalled");
        clients.await.expect("viewer exercise");
    }
    let stop = Instant::now();
    let log = server.stop(Signal::TERM, true).await;
    println!("shutdown {:?}", stop.elapsed());
    assert!(log.contains("resident face weights: 0 bytes"), "{log}");
    assert!(log.contains("4 cameras, 2 restarts"), "{log}");
    let root = dir.path().join("recordings");
    let db = StorageDb::open(&root.join("index.sqlite")).expect("db");
    for camera in 0..CAMERAS {
        verify_camera(&db, &root, camera, seconds);
    }
    assert!(
        steady.len() >= (seconds as usize - 20) * 9,
        "insufficient RSS samples"
    );
    steady.sort_unstable();
    println!(
        "RSS samples {}, steady median {} bytes, peak {} bytes",
        samples.len(),
        steady[steady.len() / 2],
        samples.iter().max().expect("peak")
    );
    assert!(
        within_budget(&samples, RSS_LIMIT),
        "invalid RSS or reached {RSS_LIMIT} bytes"
    );
}

// @REQ-FND-001 @REQ-FND-004 @REQ-FND-005 @REQ-REC-001 @REQ-ING-005
#[tokio::test]
#[ignore = "run separately in release mode via just recording-gate"]
async fn four_camera_recording_gate() {
    let seconds =
        std::env::var("CORVETTE_SOAK_SECONDS").map_or(60, |s| s.parse::<u32>().expect("seconds"));
    assert!((60..=3600).contains(&seconds) && seconds.is_multiple_of(10));
    timeout(
        Duration::from_secs(u64::from(seconds) + 30),
        trial(seconds, false),
    )
    .await
    .expect("recording deadline");
}

// @REQ-FND-004
#[tokio::test]
#[ignore = "release-mode slow viewer load via just recording-gate"]
async fn four_camera_viewer_gate() {
    timeout(Duration::from_secs(90), trial(60, true))
        .await
        .expect("viewer deadline");
}
