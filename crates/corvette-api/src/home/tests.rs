#![allow(clippy::expect_used)]
use super::*;
use corvette_domain::CameraId;
use corvette_media::StreamStatus::{PrivacyUnknown, Private};
use tokio::net::TcpListener;
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer},
};

const ENTITY: &str = "switch.door_privacy_2";
const SECRET: &str = "fake-test-credential";
const BUDGET: Duration = Duration::from_secs(3);

struct Fixture {
    listener: TcpListener,
    tls: TlsAcceptor,
    gate: Arc<Privacy>,
    home: HomeAssistant,
}

async fn fixture() -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let root = tempfile::tempdir().expect("dir");
    let pair = rcgen::generate_simple_self_signed(vec!["ha.example.org".into()]).expect("cert");
    let key = PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der());
    let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![pair.cert.der().clone()], key.into())
        .expect("identity");
    let config: HaPrivacy = serde_json::from_value(json!({
        "ip":"127.0.0.1","name":"ha.example.org","port":listener.local_addr().expect("addr").port(),
        "ca":"server.pem","token":SECRET,"bindings":{"door":{"entity":ENTITY,"auto_resume":true}}
    }))
    .expect("config");
    assert!(HomeAssistant::new(config.clone(), root.path()).is_err());
    std::fs::write(root.path().join("server.pem"), pair.cert.pem()).expect("cert");
    let id = CameraId::new("door").expect("id");
    let gate = Privacy::load_policy(root.path(), &id, true, false, true).expect("policy");
    let mut home = HomeAssistant::new(config.clone(), root.path()).expect("client");
    home.bind(&config.bindings[&id], gate.clone(), None);
    Fixture {
        listener,
        tls: TlsAcceptor::from(Arc::new(server)),
        gate,
        home,
    }
}

fn envelope(id: u64, event: Value) -> Value {
    json!({"id":id,"type":"event","event":event})
}
fn snapshot(state: &str, stamp: f64) -> Value {
    json!({"a":{(ENTITY):{"s":state,"lc":stamp}}})
}

// @REQ-INT-006
#[test]
fn bounded_authority_and_exact_ack() {
    assert_eq!(LIMIT, 262144);
    for (stamp, valid) in [
        (0., false),
        (89., false),
        (90., true),
        (105., true),
        (106., false),
    ] {
        assert_eq!(current(stamp, 100., false), valid);
    }
    assert!(current(1., 100., true));
    assert!(!current(0., 100., true));
    for (field, value) in [
        ("id", json!(8)),
        ("type", json!("event")),
        ("success", json!(false)),
    ] {
        let mut ack = json!({"type":"result","id":7,"success":true});
        assert!(acknowledged(&ack, 7));
        ack[field] = value;
        assert!(!acknowledged(&ack, 7));
    }
}

// @REQ-INT-006
#[tokio::test]
async fn ordered_switches_never_replay_off() {
    let Fixture { mut home, gate, .. } = fixture().await;
    let target = &mut home.targets[0];
    let update = |s: &str, t: f64| json!({"s":s,"lc":t});
    target.update(&update("off", 89.), false, 100.);
    assert_eq!(gate.status(), Some(PrivacyUnknown));
    target.update(&update("off", 90.), false, 100.);
    assert_eq!(gate.generation(), Some(1));
    for event in [
        json!({"c":{(ENTITY):{"+":{"lu":100}}}}),
        json!({"r":["other"]}),
        json!({"a":{"other":{"s":"on","lc":99}}}),
    ] {
        target.delta(&event, 100.);
        assert_eq!(gate.generation(), Some(1));
    }
    target.delta(&json!({"c":{(ENTITY):{"+":update("on",93.)}}}), 100.);
    target.delta(
        &json!({"a":{"switch.door_privacy":update("off",94.)}}),
        100.,
    );
    assert_eq!(gate.status(), Some(Private));
    tokio::task::yield_now().await;
    for (s, t) in [
        ("off", 92.),
        ("off", 93.),
        ("unavailable", 94.),
        ("unknown", 95.),
    ] {
        target.update(&update(s, t), false, 100.);
        assert_eq!(gate.status(), Some(PrivacyUnknown));
    }
    target.binding.auto_resume = false;
    target.update(&update("off", 96.), false, 100.);
    assert_eq!(gate.status(), Some(Private));
    assert!(gate.approve());
    target.update(&update("off", 96.), false, 100.);
    assert_eq!(gate.generation(), Some(2));
    target.delta(&json!({"r":[ENTITY]}), 100.);
    assert_eq!(gate.status(), Some(PrivacyUnknown));
    target.update(&update("off", 96.), false, 100.);
    assert!(!gate.approve());
    target.update(&update("off", 96.), true, 100.);
    assert!(gate.approve());
    tokio::task::yield_now().await;
    assert!(gate.acquire().is_some());
    for patch in [Value::Null, json!({"s":"off"}), json!({"lc":97})] {
        target.update(&update("on", 96.5), false, 100.);
        assert_eq!(gate.status(), Some(Private));
        target.delta(&json!({"c":{(ENTITY):{"+":patch}}}), 100.);
        assert_eq!(gate.status(), Some(PrivacyUnknown));
        target.last = None;
    }
}

// @REQ-INT-006
#[tokio::test]
async fn validate_subscription_before_applying_changes() {
    let Fixture { mut home, gate, .. } = fixture().await;
    let off = snapshot("off", 150.);
    for msg in [
        envelope(6, off.clone()),
        json!({"id":7,"type":"result","event":off}),
        envelope(7, json!({"a":{},"r":[ENTITY]})),
        envelope(7, json!({"c":false})),
    ] {
        assert_eq!(home.event(msg, 7, false), None);
        assert!(gate.acquire().is_none());
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64();
    for event in [
        json!({"c":{"other":{}}}),
        json!({"r":["other"]}),
        snapshot("off", now),
    ] {
        assert_eq!(home.event(envelope(7, event), 7, false), Some(()));
    }
    assert!(gate.acquire().is_some());
    drop(home);
    assert_eq!(gate.status(), Some(PrivacyUnknown));
}

type Peer = WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>;
async fn write(peer: &mut Peer, data: Value) {
    peer.send(Message::text(data.to_string()))
        .await
        .expect("write");
}
async fn request(peer: &mut Peer) -> Value {
    loop {
        let frame = peer.next().await.expect("request").expect("frame");
        if frame.is_text() {
            return serde_json::from_str(frame.to_text().expect("text")).expect("json");
        }
    }
}
async fn handshake(listener: &TcpListener, tls: &TlsAcceptor, id: u64) -> Peer {
    let tcp = listener.accept().await.expect("tcp").0;
    let mut peer = tokio_tungstenite::accept_async(tls.accept(tcp).await.expect("tls"))
        .await
        .expect("ws");
    peer.send(Message::Ping(Default::default()))
        .await
        .expect("ping");
    write(&mut peer, json!({"type":"auth_required"})).await;
    assert_eq!(
        request(&mut peer).await,
        json!({"type":"auth","access_token":SECRET})
    );
    write(&mut peer, json!({"type":"auth_ok"})).await;
    assert_eq!(
        request(&mut peer).await,
        json!({"type":"subscribe_entities","id":id,"entity_ids":[ENTITY]})
    );
    write(&mut peer, json!({"type":"result","id":id,"success":true})).await;
    write(&mut peer, envelope(id, snapshot("off", 100.))).await;
    peer
}

async fn expect_heartbeat(peer: &mut Peer, id: u64) {
    tokio::time::pause();
    tokio::time::advance(INTERVAL + Duration::from_millis(5)).await;
    tokio::time::resume();
    assert_eq!(
        timeout(BUDGET, request(peer)).await.expect("heartbeat"),
        json!({"type":"ping","id":id})
    );
}

// @REQ-INT-006 @REQ-UI-009
#[tokio::test]
async fn authenticated_snapshot_heartbeat_expiry_and_resync() {
    let Fixture {
        listener,
        tls,
        gate,
        home,
    } = fixture().await;
    let run = tokio::spawn(home.serve());
    let mut peer = timeout(BUDGET, handshake(&listener, &tls, 1))
        .await
        .expect("subscription");
    let lease = timeout(BUDGET, gate.admitted()).await.expect("snapshot");
    expect_heartbeat(&mut peer, 2).await;
    write(&mut peer, json!({"type":"pong","id":2})).await;
    write(&mut peer, envelope(1, json!({"r":[ENTITY]}))).await;
    timeout(BUDGET, lease.revoked.cancelled())
        .await
        .expect("remove");
    drop(lease);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64();
    write(&mut peer, envelope(1, snapshot("off", now))).await;
    let lease = timeout(BUDGET, gate.admitted()).await.expect("new switch");
    expect_heartbeat(&mut peer, 3).await;
    tokio::time::pause();
    timeout(
        INTERVAL + Duration::from_millis(10),
        lease.revoked.cancelled(),
    )
    .await
    .expect("expired");
    tokio::time::resume();
    assert_eq!(gate.status(), Some(PrivacyUnknown));
    drop(lease);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    let mut second = timeout(BUDGET, handshake(&listener, &tls, 4))
        .await
        .expect("reconnect");
    write(&mut second, envelope(4, snapshot("off", now + 0.1))).await;
    let new = timeout(BUDGET, gate.admitted())
        .await
        .expect("reauthorized");
    assert_eq!(gate.generation(), Some(3));
    drop(second);
    timeout(BUDGET, new.revoked.cancelled())
        .await
        .expect("disconnect");
    assert_eq!(gate.status(), Some(PrivacyUnknown));
    run.abort();
}

// @REQ-INT-006 @REQ-UI-009
#[tokio::test]
async fn only_authorized_mapped_tiles_change_and_pending_needs_approval() {
    use axum::http::StatusCode;
    let Fixture { mut home, gate, .. } = fixture().await;
    let cfg = corvette_config::CorvetteConfig::from_yaml_str(
        "https: {port: 9443, certificate: chain.pem, private_key: key.pem}
cameras:
  door: {streams: [{url: rtsp://camera.example.org/door, roles: [live]}]}
  yard: {streams: [{url: rtsp://camera.example.org/yard, roles: [live]}]}",
    )
    .expect("cfg");
    assert!(cfg.ha_privacy.is_none());
    let https = cfg.https.as_ref().expect("https");
    let door = CameraId::new("door").expect("id");
    let yard = CameraId::new("yard").expect("id");
    let dir = tempfile::tempdir().expect("dir");
    let sibling = Privacy::load(dir.path(), &yard, true, false).expect("gate");
    let mut catalog = crate::Catalog::default();
    let feed = catalog
        .register(
            https,
            &cfg.effective_camera_state(&door).expect("door"),
            gate,
        )
        .expect("feed");
    home.targets[0].feed = Some(feed.clone());
    home.targets[0].binding.auto_resume = false;
    catalog.register(
        https,
        &cfg.effective_camera_state(&yard).expect("yard"),
        sibling,
    );
    let limited = catalog.restrict(std::slice::from_ref(&yard));
    assert_eq!(
        catalog.stats()["cameras"]["door"]["status"],
        "privacy_unknown"
    );
    assert!(catalog.live(&door).is_err());
    assert_eq!(catalog.approve(&door, "admin"), Err(StatusCode::CONFLICT));
    home.event(envelope(1, snapshot("off", 1.)), 1, true)
        .expect("snapshot");
    assert_eq!(catalog.activity()["door"]["status"], "private");
    assert_eq!(limited.approve(&door, "admin"), Err(StatusCode::FORBIDDEN));
    assert!(limited.activity().get("door").is_none());
    assert_eq!(catalog.approve(&door, "admin"), Ok(StatusCode::NO_CONTENT));
    assert_eq!(catalog.live_view()["door"], 1);
    let lease = catalog.live(&door).expect("authorized").1;
    feed.publish(
        corvette_media::StreamHealthSnapshot {
            camera_id: door.clone(),
            role: corvette_domain::StreamRole::Live,
            status: corvette_media::StreamStatus::Online,
            quality_score: 99,
            packets_received: 18,
            packets_dropped: 0,
            reconnects: 0,
        },
        100,
    );
    assert_eq!(catalog.stats()["cameras"]["door"]["packets_received"], 18);
    home.revoke();
    assert_eq!(catalog.stats()["cameras"]["door"]["packets_received"], 0);
    assert!(lease.revoked.is_cancelled());
    assert_eq!(catalog.live_view(), limited.live_view());
    assert_eq!(catalog.live_view()["yard"], 1);
    drop(lease);
    tokio::task::yield_now().await;
    assert!(feed.health.borrow().is_none());
    assert_eq!(catalog.activity()["door"]["status"], "privacy_unknown");
    assert_eq!(catalog.approve(&door, "admin"), Err(StatusCode::CONFLICT));
}

// @REQ-INT-006
#[tokio::test]
async fn server_identity_must_match_before_authentication() {
    let Fixture {
        listener,
        tls,
        mut home,
        gate,
    } = fixture().await;
    home.config.name = "wrong.example.org".into();
    let server = async {
        let (tcp, _) = listener.accept().await.expect("tcp");
        assert!(tls.accept(tcp).await.is_err());
    };
    timeout(BUDGET, async {
        tokio::join!(server, async {
            assert!(home.connect().await.is_none());
        });
    })
    .await
    .expect("deadline");
    assert_eq!(gate.status(), Some(PrivacyUnknown));
}
