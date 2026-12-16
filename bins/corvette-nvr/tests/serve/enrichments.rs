use super::*;
use std::io::{BufRead, BufReader};

// @REQ-FND-004
#[test]
fn enabled_enrichment_requires_both_models_before_startup() {
    let dir = tempfile::tempdir().expect("root");
    let path = dir.path().join("config.yml");
    fs::write(
        &path,
        "face_recognition: {enabled: true}\ncameras: {front: {enabled: false}}\n",
    )
    .expect("config");
    let mut err = Vec::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let code = corvette_nvr::run_serve_with_cancel(&path, cancel, &mut Vec::new(), &mut err, None);
    assert_eq!(code, std::process::ExitCode::FAILURE);
    assert!(String::from_utf8_lossy(&err).contains("Cannot load face weights"));
}

fn model(size: usize, byte: u8) -> Vec<u8> {
    use safetensors::{Dtype, serialize, tensor::TensorView};
    let bytes = vec![byte; size];
    let tensor = TensorView::new(Dtype::U8, vec![size], &bytes).expect("tensor");
    serialize([("weight", tensor)], None).expect("model")
}

// @REQ-FND-004
#[tokio::test]
async fn reload_publishes_only_a_complete_pair_without_restarting_recording() {
    reload_trial(2).await;
}

// @REQ-FND-004
#[tokio::test]
#[ignore = "release-mode weight residency via just recording-gate"]
async fn release_resident_weights_on_disable() {
    let (before, loaded, after) = reload_trial(24 * 1024 * 1024).await;
    println!("RSS bytes: initial {before}, loaded {loaded}, disabled {after}");
    assert!(loaded > before + 40_000_000);
    assert!(after < before + 10_000_000);
}

async fn reload_trial(size: usize) -> (u64, u64, u64) {
    let dir = tempfile::tempdir().expect("root");
    let config = dir.path().join("config.yml");
    let socket = listener().await;
    let addr = socket.local_addr().expect("camera");
    let yaml = format!(
        "storage: {{segment_seconds: 2}}\ncameras:\n  front:\n    record: {{enabled: true, continuous_days: 1}}\n    streams: [{{url: 'rtsp://user:${{FRIGATE_TEST_PASS}}@{addr}/video/', roles: [record]}}]\n"
    );
    fs::write(&config, &yaml).expect("yaml");
    let mut server = Server::start(&config);
    let child = server.0.as_mut().expect("child");
    let pid = Pid::from_child(child);
    let mut system = sysinfo::System::new().expect("process sampler");
    let process = sysinfo::Pid::from_u32(child.id());
    let mut rss = || recording_gate::rss(&mut system, process);
    let stdout = child.stdout.take().expect("stdout");
    let (send, recv) = std::sync::mpsc::channel();
    let logs = std::thread::spawn(move || {
        let mut log = String::new();
        for line in BufReader::new(stdout).lines() {
            let line = line.expect("log");
            if line.contains("resident face weights") || line.contains("reload rejected") {
                send.send(line.clone()).expect("forward");
            }
            log.push_str(&line);
        }
        log
    });
    let check = |expected: &str| {
        let status = recv.recv_timeout(Duration::from_secs(3)).expect("status");
        assert!(status.contains(expected), "{status}");
    };
    let reload = |candidate: &str, expected: &str| {
        fs::write(&config, candidate).expect("candidate");
        kill_process(pid, Signal::HUP).expect("reload");
        check(expected);
    };
    let _source = timeout(
        Duration::from_secs(4),
        rtsp::camera(&socket, rtsp::h264(), rtsp::AVC),
    )
    .await
    .expect("camera");
    let media = dir.path().join("recordings");
    recorded(&media, "front", 2).await;
    let zero = "resident face weights: 0 bytes";
    check(zero);
    let enabled = format!("{yaml}face_recognition: {{enabled: true}}\n");
    let models = dir.path().join("models");
    fs::create_dir(&models).expect("models");
    let detector = model(size, 1);
    let recognizer = model(size + 1, 2);
    fs::write(models.join("face-detector.safetensors"), &detector).expect("detector");
    reload(&enabled, "reload rejected");
    fs::write(models.join("face-recognizer.safetensors"), &recognizer).expect("recognizer");
    let loaded = format!(
        "resident face weights: {} bytes",
        detector.len() + recognizer.len()
    );
    let initial = rss();
    reload(&enabled, &loaded);
    let active = rss();
    fs::remove_dir_all(models).expect("remove source files");
    reload(
        &yaml.replace("segment_seconds: 2", "segment_seconds: 3"),
        "reload rejected",
    );
    reload("face_recognition: [${FRIGATE_TEST_PASS}", "reload rejected");
    reload(&enabled, &loaded);
    reload(&yaml, zero);
    let disabled = rss();
    reload(&enabled, "reload rejected");
    let log = server
        .stop_with_log(Signal::TERM, true, || logs.join().expect("reader"))
        .await;
    assert!(log.contains("1 cameras, 0 restarts"), "{log}");
    recorded(&media, "front", 3).await;
    (initial, active, disabled)
}
