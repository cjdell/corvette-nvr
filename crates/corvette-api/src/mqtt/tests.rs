#![allow(clippy::expect_used)]
use super::*;
use corvette_media::StreamStatus::{PrivacyUnknown, Private};
use rumqttc::v5::mqttbytes::v5::{ConnAck, SubAck};
use serde_json::json;
use tokio::{
    net::TcpListener,
    time::{advance, sleep},
};
use tokio_rustls::{TlsAcceptor, server::TlsStream as Peer};

const TOPIC: &str = "corvette/privacy/v1/a";
const BUDGET: Duration = Duration::from_secs(4);
type Broker = Framed<Peer<TcpStream>, Codec>;

struct Fixture {
    listener: TcpListener,
    tls: TlsAcceptor,
    source: MqttSource,
    gate: Arc<Privacy>,
    catalog: crate::Catalog,
}
async fn fixture() -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let dir = tempfile::tempdir().expect("dir");
    let (tls, pem) = crate::test_tls("127.0.0.1");
    let config:MqttPrivacy=serde_json::from_value(json!({
        "ip":"127.0.0.1","port":listener.local_addr().expect("addr").port(),"ca":"broker.pem",
        "username":"reader","password":"test-only-credential","bindings":{"door":{"key":"a","auto_resume":true},"yard":{"key":"b"}}
    })).expect("config");
    assert!(MqttSource::new(config.clone(), dir.path()).is_err());
    std::fs::write(dir.path().join("broker.pem"), pem).expect("cert");
    let mut source = MqttSource::new(config.clone(), dir.path()).expect("client");
    let cfg = corvette_config::CorvetteConfig::from_yaml_str(crate::TEST_CAMERAS).expect("config");
    let mut catalog = crate::Catalog::default();
    for (id, binding) in &config.bindings {
        let gate = Privacy::load_policy(dir.path(), id, true, false, true).expect("gate");
        let cam = cfg.effective_camera_state(id).expect("cam");
        let feed = catalog.register(cfg.https.as_ref().expect("https"), &cam, gate.clone());
        source.bind(binding, gate, feed);
    }
    let gate = source.bindings[TOPIC].privacy.clone();
    Fixture {
        listener,
        tls,
        source,
        gate,
        catalog,
    }
}

fn report(stamp: u64, state: &str) -> Publish {
    Publish::new(
        TOPIC,
        QoS::AtMostOnce,
        json!({"observed_ms":stamp,"state":state}).to_string(),
        None,
    )
}

// @REQ-INT-006 @REQ-ING-006
#[tokio::test(start_paused = true)]
async fn source_age_drives_independent_expiry_and_approval() {
    let Fixture {
        mut source,
        gate,
        catalog,
        ..
    } = fixture().await;
    assert!(catalog.live_view().is_empty());
    let door = source.bindings.get_mut(TOPIC).expect("door");
    door.receive(&report(10_001, "off"), 20_000);
    let lease = gate.acquire().expect("fresh");
    let yard = source
        .bindings
        .get_mut("corvette/privacy/v1/b")
        .expect("yard");
    let sibling = yard.privacy.clone();
    yard.receive(&report(20_000, "off"), 20_000);
    assert_eq!(sibling.status(), Some(Private));
    assert!(sibling.approve());
    assert_eq!(catalog.live_view().len(), 2);
    let ping = Instant::now() + INTERVAL;
    assert_eq!(
        source.deadline(ping),
        Instant::now() + Duration::from_millis(1)
    );
    source.expire(20_000);
    assert!(!lease.revoked.is_cancelled());
    advance(Duration::from_millis(1)).await;
    source.expire(20_001);
    assert!(lease.revoked.is_cancelled());
    assert_eq!(gate.status(), Some(PrivacyUnknown));
    assert_eq!(source.deadline(ping), ping);
    assert_eq!(catalog.live_view().len(), 1);
    let yard = source
        .bindings
        .get_mut("corvette/privacy/v1/b")
        .expect("yard");
    yard.receive(&report(25_000, "off"), 25_000);
    assert_eq!(sibling.generation(), Some(1));
    yard.receive(&report(25_001, "unavailable"), 25_001);
    assert_eq!(sibling.status(), Some(PrivacyUnknown));
    yard.receive(&report(25_002, "off"), 25_002);
    assert!(sibling.approve());
    tokio::task::yield_now().await;
    assert_eq!(sibling.generation(), Some(2));
    drop(source);
    assert!(catalog.live_view().is_empty());
}

// @REQ-INT-006
#[tokio::test(start_paused = true)]
async fn duplicates_never_extend_a_grant_or_turn_conflicting_data_into_authority() {
    let Fixture {
        mut source, gate, ..
    } = fixture().await;
    source.revoke(10_000);
    let b = source.bindings.get_mut(TOPIC).expect("binding");
    for (stamp, now) in [
        (10_000, 10_001),
        (10_001, 20_001),
        (20_003, 20_002),
        (20_003, 20_004),
    ] {
        b.receive(&report(stamp, "off"), now);
        assert_eq!(gate.status(), Some(PrivacyUnknown));
    }
    b.receive(&report(21_000, "off"), 21_000);
    assert_eq!(gate.generation(), Some(1));
    let deadline = b.active.expect("valid").1;
    advance(Duration::from_secs(2)).await;
    b.receive(&report(21_000, "off"), 23_000);
    assert_eq!(b.active.expect("unchanged").1, deadline);
    assert_eq!(gate.generation(), Some(1));
    b.receive(&report(21_000, "on"), 23_000);
    assert_eq!(gate.status(), Some(PrivacyUnknown));
    tokio::task::yield_now().await;
    b.receive(&report(23_001, "on"), 23_001);
    assert_eq!(gate.status(), Some(Private));
    b.receive(&report(23_000, "off"), 23_002);
    assert_eq!(gate.status(), Some(PrivacyUnknown));
}

// @REQ-INT-006
#[tokio::test(start_paused = true)]
async fn invalid_data_revokes_admission_and_blocks_old_reports() {
    let Fixture {
        mut source, gate, ..
    } = fixture().await;
    let b = source.bindings.get_mut(TOPIC).expect("binding");
    for (i, state) in ["off", "off", "unknown", "malformed", "unavailable"]
        .iter()
        .enumerate()
    {
        let now = 24_000 + i as u64 * 10;
        b.receive(&report(now, "off"), now);
        let lease = gate.acquire().expect("new lease");
        let mut bad = report(now + 1, state);
        bad.retain = i == 0;
        bad.dup = i == 1;
        if *state == "malformed" {
            bad.payload = "{invalid".into();
        }
        b.receive(&bad, now + 2);
        assert!(lease.revoked.is_cancelled());
        assert_eq!(gate.status(), Some(PrivacyUnknown));
        b.receive(&report(now + 1, "off"), now + 3);
        assert!(b.active.is_none());
        drop(lease);
        tokio::task::yield_now().await;
    }
}

async fn handshake(listener: &TcpListener, tls: &TlsAcceptor, session_present: bool) -> Broker {
    let tcp = listener.accept().await.expect("accept").0;
    let mut peer = Framed::new(tls.accept(tcp).await.expect("TLS"), codec());
    let Some(Ok(Packet::Connect(c, None, Some(auth)))) = peer.next().await else {
        panic!("expected MQTT CONNECT")
    };
    assert!(c.clean_start && c.client_id.is_empty());
    assert_eq!(c.properties.expect("limits").max_packet_size, Some(16384));
    assert_eq!(auth, Login::new("reader", "test-only-credential"));
    peer.send(Packet::ConnAck(ConnAck {
        session_present,
        code: ConnectReturnCode::Success,
        properties: None,
    }))
    .await
    .expect("CONNACK");
    if !session_present {
        check_filters(&mut peer).await;
    }
    peer
}
async fn check_filters(peer: &mut Broker) {
    let Some(Ok(Packet::Subscribe(req))) = peer.next().await else {
        panic!("expected MQTT SUBSCRIBE")
    };
    assert_eq!(req.pkid, 1);
    assert_eq!(req.filters.len(), 2);
    for (f, path) in req.filters.iter().zip([TOPIC, "corvette/privacy/v1/b"]) {
        assert_eq!(f.path, path);
        assert!(f.nolocal && f.preserve_retain);
        assert_eq!(f.retain_forward_rule, RetainForwardRule::Never);
        assert_eq!(f.qos, QoS::AtMostOnce);
    }
}

async fn ack(peer: &mut Broker, pkid: u16, code: SubscribeReasonCode) {
    peer.send(Packet::SubAck(SubAck {
        pkid,
        return_codes: vec![SubscribeReasonCode::Success(QoS::AtMostOnce), code],
        properties: None,
    }))
    .await
    .expect("SUBACK");
}

// @REQ-INT-006
#[tokio::test]
async fn require_clean_session_and_full_grant() {
    let Fixture {
        source,
        listener,
        tls,
        ..
    } = fixture().await;
    timeout(BUDGET, async {
        for (present, pkid, code) in [
            (true, 1, SubscribeReasonCode::Failure),
            (false, 1, SubscribeReasonCode::NotAuthorized),
            (false, 2, SubscribeReasonCode::Success(QoS::AtMostOnce)),
        ] {
            let server = async {
                let mut peer = handshake(&listener, &tls, present).await;
                if !present {
                    ack(&mut peer, pkid, code).await;
                }
                assert!(!matches!(peer.next().await, Some(Ok(_))));
            };
            tokio::join!(server, async {
                assert!(source.subscribe().await.is_none());
            });
        }
    })
    .await
    .expect("bounded");
}

// @REQ-INT-006 @REQ-ING-006 @REQ-UI-009
#[tokio::test]
async fn reconnect_requires_post_subscription_proof_and_revokes_live() {
    let Fixture {
        source,
        gate,
        listener,
        tls,
        catalog,
    } = fixture().await;
    assert_eq!(codec().max_incoming_size, Some(16384));
    assert_eq!(codec().max_outgoing_size, Some(16384));
    let run = tokio::spawn(source.serve());
    timeout(BUDGET, async {
        let old = wall_ms().expect("clock");
        assert!(old > 1_700_000_000_000);
        for generation in [1, 2] {
            let mut peer = handshake(&listener, &tls, false).await;
            ack(&mut peer, 1, SubscribeReasonCode::Success(QoS::AtMostOnce)).await;
            sleep(Duration::from_millis(25)).await;
            peer.send(Packet::Publish(report(old, "off")))
                .await
                .expect("old");
            sleep(Duration::from_millis(30)).await;
            assert!(catalog.live_view().is_empty());
            peer.send(Packet::Publish(report(wall_ms().expect("now"), "off")))
                .await
                .expect("off");
            let lease = gate.admitted().await;
            // No unsolicited ping, publish or command before the first heartbeat.
            assert!(
                timeout(Duration::from_millis(10), peer.next())
                    .await
                    .is_err()
            );
            assert_eq!(catalog.live_view().get("door"), Some(&generation));
            assert_eq!(catalog.live_view().len(), 1);
            if generation == 2 {
                sleep(Duration::from_millis(2)).await;
                peer.send(Packet::Publish(report(wall_ms().expect("now"), "on")))
                    .await
                    .expect("on");
                lease.revoked.cancelled().await;
                assert_eq!(gate.status(), Some(Private));
            }
            drop(peer);
            lease.revoked.cancelled().await;
            assert!(catalog.live_view().is_empty());
        }
    })
    .await
    .expect("bounded");
    run.abort();
}

// @REQ-INT-006
#[tokio::test(start_paused = true)]
async fn retry_delay_is_bounded_and_grows_after_failures() {
    let mut attempt = 0;
    let policy = retry_policy().expect("retry");
    for delay in [1, 2, 4, 8, 16, 30, 30] {
        let start = Instant::now();
        crate::home::retry_after_loss(policy, &mut attempt).await;
        assert_eq!(start.elapsed(), Duration::from_secs(delay));
    }
}

// @REQ-INT-006
#[tokio::test(start_paused = true)]
async fn only_solicited_pong_resets_retry_and_missing_pong_ends_session() {
    use rumqttc::v5::mqttbytes::v5::PingResp;
    let Fixture { mut source, .. } = fixture().await;
    let mut attempt = 4;
    let mut beat = Heartbeat::new();
    let pong = || Packet::PingResp(PingResp);
    assert_eq!(source.dispatch(pong(), &mut beat, &mut attempt), None);
    assert_eq!(attempt, 4);
    assert_eq!(beat.due(), Some(false));
    advance(INTERVAL).await;
    assert_eq!(beat.due(), Some(true));
    assert_eq!(source.dispatch(pong(), &mut beat, &mut attempt), Some(()));
    assert_eq!(attempt, 0);
    assert_eq!(beat.due(), Some(false));
    advance(INTERVAL).await;
    assert_eq!(beat.due(), Some(true));
    let mut message = report(wall_ms().expect("clock"), "off");
    assert_eq!(
        source.dispatch(Packet::Publish(message.clone()), &mut beat, &mut attempt),
        Some(())
    );
    message.qos = QoS::AtLeastOnce;
    assert_eq!(
        source.dispatch(Packet::Publish(message), &mut beat, &mut attempt),
        None
    );
    advance(INTERVAL).await;
    assert_eq!(beat.due(), None);
}

// @REQ-INT-006 @REQ-UI-009 @REQ-ING-006
#[tokio::test(start_paused = true)]
async fn advisory_visibility_never_controls_media_or_overrides_local_holds() {
    let Fixture {
        mut source,
        mut catalog,
        gate,
        ..
    } = fixture().await;
    let dir = tempfile::tempdir().expect("root");
    let id = corvette_domain::CameraId::new("yard").expect("id");
    let cfg = corvette_config::CorvetteConfig::from_yaml_str(crate::TEST_CAMERAS).expect("cfg");
    let origin = Privacy::load(dir.path(), &id, true, false).expect("gate");
    let feed = catalog.register(
        cfg.https.as_ref().expect("https"),
        &cfg.effective_camera_state(&id).expect("camera"),
        origin.clone(),
    );
    let hint: MqttBinding =
        serde_json::from_value(json!({"key":"screen", "advisory":true})).expect("binding");
    source.bindings.remove("corvette/privacy/v1/b");
    source.bind(&hint, origin.clone(), feed);
    let topic = "corvette/visibility/v1/screen";
    let send = |source: &mut MqttSource, value: &'static str, retain, dup| {
        let mut msg = Publish::new(topic, QoS::AtMostOnce, value, None);
        msg.retain = retain;
        msg.dup = dup;
        assert_eq!(
            source.dispatch(Packet::Publish(msg), &mut Heartbeat::new(), &mut 0),
            Some(())
        );
    };
    source.revoke(0);
    assert_eq!(gate.status(), Some(PrivacyUnknown));
    let lease = origin.acquire().expect("admitted before any report");
    assert_eq!(catalog.live_view()["yard"], 1);
    let restricted = catalog.restrict(std::slice::from_ref(&id));
    let mut generation = 1;
    for (value, retained, duplicate) in [
        ("off", false, false),
        ("unavailable", false, false),
        ("invalid", false, false),
        ("on", true, false),
        ("on", false, true),
    ] {
        send(&mut source, "on", false, false);
        assert!(restricted.live_view().is_empty());
        assert!(catalog.live(&id).is_ok());
        assert_eq!(origin.status(), None);
        send(&mut source, value, retained, duplicate);
        generation += 1;
        assert_eq!(catalog.live_view()["yard"], generation);
        send(&mut source, "off", false, false);
        assert_eq!(restricted.live_view()["yard"], generation);
        assert!(!lease.revoked.is_cancelled());
    }
    send(&mut source, "on", false, false);
    advance(Duration::from_secs(60)).await;
    send(&mut source, "on", false, false);
    advance(Duration::from_secs(89)).await;
    source.expire(0);
    assert!(catalog.live_view().is_empty());
    advance(Duration::from_secs(1)).await;
    source.expire(0);
    assert_eq!(catalog.live_view()["yard"], generation + 1);
    send(&mut source, "on", false, false);
    source.revoke(0);
    assert_eq!(catalog.live_view()["yard"], generation + 2);
    assert!(!lease.revoked.is_cancelled());
    drop(lease);
    origin.set(true, || {}).await.expect("hold");
    send(&mut source, "off", false, false);
    assert!(catalog.live_view().is_empty());
    assert!(catalog.live(&id).is_err());
    assert_eq!(origin.status(), Some(Private));
}
