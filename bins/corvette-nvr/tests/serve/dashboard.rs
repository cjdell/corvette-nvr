use super::*;

// @REQ-UI-003 @REQ-SEC-006
#[tokio::test]
async fn favorites_survive_login_but_never_cross_camera_or_account_boundaries() {
    let root = tempfile::tempdir().expect("root");
    let (client, _camera, path) = camera_fixture(root.path(), "viewers: {guest: [door]}").await;
    bootstrap(&path, PASSWORD, true);
    provision(&path, Some("guest"), VIEWER, true);
    let server = client.start(&path).await;
    let mut api = client.rest().await;
    let shell = api.send("GET", "/", "", "text/html").await;
    assert_eq!(shell.status(), 200);
    assert_eq!(shell.headers()["x-frame-options"], "DENY");
    assert_eq!(shell.headers()["x-content-type-options"], "nosniff");
    let html = shell.into_body().collect().await.expect("html").to_bytes();
    assert!(
        std::str::from_utf8(&html)
            .expect("utf8")
            .contains("/live.js")
    );
    for path in [
        "/index.html",
        "/live.js.gz",
        "/private",
        "/api/live/door/mse",
    ] {
        assert_eq!(api.send("GET", path, "", "*/*").await.status(), 401);
    }
    api.get("favorites", "", 401).await;
    async fn presence(api: &mut Rest, cookie: &str) -> Bytes {
        let reply = api
            .send("GET", "/session", cookie, "application/json")
            .await;
        assert_eq!(reply.headers()["cache-control"], "no-store");
        reply
            .into_body()
            .collect()
            .await
            .expect("session")
            .to_bytes()
    }
    assert_eq!(presence(&mut api, "").await, "false");
    let guest = client.sign_in("guest", VIEWER).await;
    assert_eq!(presence(&mut api, &guest).await, "true");
    let save = r#"{"username":"guest","cameras":["door"]}"#;
    for (body, status) in [
        (save, 204),
        (r#"{"username":"admin","cameras":[]}"#, 403),
        (r#"{"username":"guest","cameras":["door","yard"]}"#, 403),
        (r#"{"username":"guest","cameras":["../"]}"#, 422),
    ] {
        client.request("favorites", &guest, body, status).await;
    }
    client.request("logout", &guest, "", 204).await;
    assert_eq!(presence(&mut api, &guest).await, "false");
    client.request("favorites", &guest, save, 401).await;
    let other = client.session().await;
    assert_eq!(api.get("favorites", &other, 200).await, json!([]));
    let guest = client.sign_in("guest", VIEWER).await;
    assert_eq!(api.get("favorites", &guest, 200).await, json!(["door"]));
    server.stop(Signal::TERM, true).await;
}

// @REQ-UI-003: Playwright owns stdin. Reuse the same two-frame GOP as the recorder tests.
#[tokio::test]
#[ignore = "driven by web/tests/live.spec.ts"]
async fn browser_fixture() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let door = listener().await;
    let yard = listener().await;
    let client = fixture(dir, |port| format!(
        "https: {{port: {port}, certificate: chain.pem, private_key: key.pem, viewers: {{guest: [door, yard]}}}}\ncameras:\n  door: {{streams: [{{url: 'rtsp://{}/door/', roles: [live]}}]}}\n  yard: {{streams: [{{url: 'rtsp://{}/yard/', roles: [live]}}]}}\n  private: {{enabled: false}}\n",
        door.local_addr().expect("door"), yard.local_addr().expect("yard")
    )).await;
    let path = dir.join("config.yml");
    bootstrap(&path, PASSWORD, true);
    provision(&path, Some("guest"), VIEWER, true);
    let server = client.start(&path).await;
    // Independent tasks allow a held source to disconnect and later reconnect.
    async fn stream(camera: TcpListener) {
        use tokio::io::AsyncWriteExt;
        loop {
            // A hold may outlast the handshake helper's four-second accept deadline.
            let mut socket = rtsp::negotiate(
                camera.accept().await.expect("accept").0,
                &rtsp::h264(),
                false,
            )
            .await
            .into_inner();
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            for n in 0_u16..240 {
                tick.tick().await;
                let nal = STANDARD
                    .decode(rtsp::AVC[usize::from(n % 2)].1)
                    .expect("frame");
                let mut packet = Vec::new();
                rtsp::append_rtp(&mut packet, n + 1, u32::from(n) * 45000, true, &nal);
                if socket.write_all(&packet).await.is_err() {
                    break;
                }
            }
        }
    }
    let tasks = [door, yard].map(|camera| tokio::spawn(stream(camera)));
    let cert = STANDARD.encode(fs::read(dir.join("chain.pem")).expect("certificate"));
    println!("BROWSER https://{} {cert}", client.addr);
    tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()))
        .await
        .expect("stdin task")
        .expect("stdin");
    for task in tasks {
        task.abort();
        assert!(task.await.expect_err("still serving").is_cancelled());
    }
    server.stop(Signal::TERM, true).await;
}
