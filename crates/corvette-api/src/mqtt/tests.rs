#![allow(clippy::expect_used)]
use super::*;
use crate::objects::Delivery;
use corvette_domain::{DomainEvent, Transition};
use corvette_media::StreamStatus::{PrivacyUnknown, Private};
use corvette_storage::StorageDb;
use rumqttc::v5::mqttbytes::v5::{ConnAck, SubAck};
use serde_json::json;
use tokio::{
    net::TcpListener,
    time::{advance, sleep},
};
use tokio_rustls::{TlsAcceptor, server::TlsStream as Peer};

const TOPIC: &str = "corvette/privacy/v1/a";
const SIBLING: &str = "corvette/privacy/v1/b";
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
    let yard = source.bindings.get_mut(SIBLING).expect("yard");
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
    let yard = source.bindings.get_mut(SIBLING).expect("yard");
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
    welcome(listener, tls, session_present, [TOPIC, SIBLING]).await
}
async fn welcome(
    listener: &TcpListener,
    tls: &TlsAcceptor,
    session_present: bool,
    topics: [&str; 2],
) -> Broker {
    let mut peer = login(listener, tls, session_present).await;
    if !session_present {
        check_filters(&mut peer, topics).await;
    }
    peer
}
async fn login(listener: &TcpListener, tls: &TlsAcceptor, session_present: bool) -> Broker {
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
    peer
}
async fn check_filters(peer: &mut Broker, topics: [&str; 2]) {
    let Some(Ok(Packet::Subscribe(req))) = peer.next().await else {
        panic!("expected MQTT SUBSCRIBE")
    };
    assert_eq!(req.pkid, 1);
    assert_eq!(req.filters.len(), 2);
    for (f, path) in req.filters.iter().zip(topics) {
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
    let sibling = source.bindings[SIBLING].privacy.clone();
    let run = tokio::spawn(source.serve());
    timeout(BUDGET, async {
        let old = wall_ms().expect("clock");
        assert!(old > 1_700_000_000_000);
        for generation in [1, 2] {
            let mut peer = handshake(&listener, &tls, false).await;
            ack(&mut peer, 1, SubscribeReasonCode::Success(QoS::AtMostOnce)).await;
            peer.send(Packet::Publish(report(old, "off")))
                .await
                .expect("old");
            // Frames on this connection are dispatched in order. Wait for
            // a fresh sibling observation instead of guessing when the old
            // report was consumed (its rejection advances the replay floor).
            while sibling.status() != Some(Private) {
                let mut marker = report(wall_ms().expect("clock"), "on");
                marker.topic = SIBLING.into();
                peer.send(Packet::Publish(marker)).await.expect("marker");
                sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(gate.status(), Some(PrivacyUnknown));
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
    source.bindings.remove(SIBLING);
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

const TREE: &str = "frigate/door/motion_mask/tree/set";
const YARD: &str = "frigate/yard/motion_mask/tree/set";
fn control(listener: &TcpListener, cert: &str) -> MqttSource {
    isolated(
        listener,
        cert,
        json!({"door":{"motion_masks":["tree"],"events":true},"yard":{"motion_masks":["tree"]}}),
    )
}
fn isolated(listener: &TcpListener, cert: &str, bindings: serde_json::Value) -> MqttSource {
    let base = tempfile::tempdir().expect("dir");
    std::fs::write(base.path().join("broker.pem"), cert).expect("ca");
    let config = serde_json::from_value(json!({
        "ip":"127.0.0.1","port":listener.local_addr().expect("addr").port(),"ca":"broker.pem",
        "username":"reader","password":"test-only-credential",
        "bindings":bindings
    }))
    .expect("broker");
    MqttSource::frigate(&config, base.path()).expect("client")
}

fn command(topic: &str, value: &'static str) -> Publish {
    Publish::new(topic, QoS::AtMostOnce, value, None)
}

// @REQ-MOT-002 @REQ-INT-001
#[tokio::test]
async fn only_explicit_fresh_commands_change_a_single_mask() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let (_, cert) = crate::test_tls("127.0.0.1");
    let mut client = control(&listener, &cert);
    let mut door = client
        .camera(&CameraId::new("door").expect("door"))
        .expect("door");
    let yard = client
        .camera(&CameraId::new("yard").expect("yard"))
        .expect("yard");
    assert!(
        client
            .camera(&CameraId::new("other").expect("other"))
            .is_none()
    );
    let mut send =
        |packet: Publish| client.dispatch(Packet::Publish(packet), &mut Heartbeat::new(), &mut 0);
    for (i, mut packet) in [
        command(TREE, "off"),
        command(TREE, "OFF\n"),
        command(TREE, "OFF"),
        command(TREE, "OFF"),
        command("frigate/door/motion_mask/other/set", "OFF"),
        command(TOPIC, "OFF"),
    ]
    .into_iter()
    .enumerate()
    {
        packet.retain = i == 2;
        packet.dup = i == 3;
        send(packet);
        assert!(!door.pending() && !yard.pending());
    }
    let mut wrong = command(TREE, "OFF");
    wrong.qos = QoS::AtLeastOnce;
    assert_eq!(send(wrong), None);
    assert!(!door.pending());
    let masks = serde_json::from_value(json!({"tree":{"points":[[0,0],[1,0],[1,1],[0,1]]}}))
        .expect("masks");
    let mut d = corvette_tracking::Detector::default().with_masks(masks);
    for (value, expected) in [("OFF", 1), ("ON", 0)] {
        assert_eq!(send(command(TREE, value)), Some(()));
        assert!(door.pending() && !yard.pending());
        door.apply(&mut d);
        assert_eq!(
            d.compare(
                &[0; 32],
                &[vec![128; 10], vec![0; 22]].concat(),
                8,
                4,
                Default::default()
            )
            .expect("boxes")
            .len(),
            expected
        );
        assert_eq!(send(command(TREE, value)), Some(()));
        assert!(!door.pending());
    }
}

fn decoded() -> corvette_tracking::Detection<'static> {
    use corvette_inference::{Decoder, Output};
    let mut decoder =
        Decoder::new((200, 80), &["car"], &[(0, "delivery \"van\"")], 0.4, 0.5).expect("decoder");
    decoder
        .decode(Output::YoloNas(&[[0., 50., 10., 150., 50., 0.75, 0.]]))
        .expect("output")[0]
}
fn confirmed_detection() -> corvette_tracking::Detection<'static> {
    use corvette_tracking::{Filter, Masks, Tracker};
    let detection = decoded();
    let points = json!([[0, 0], [1, 0], [1, 1], [0, 1]]);
    let masked = |label| {
        let masks: Masks =
            serde_json::from_value(json!({"bay":{"object_label":label,"points":points}}))
                .expect("masks");
        masks.rejects(detection.label, detection.bbox)
    };
    assert!(masked("delivery \"van\""));
    assert!(!masked("car"));
    let zones = serde_json::from_value(
        json!({"loading":{"objects":["delivery \"van\""],"points":points,"inertia":1}}),
    )
    .expect("zone");
    let filter = Filter::new(0.0..=1., 0.0..=5., 0.7).expect("filter");
    let mut tracker = Tracker::configured(1, 0, filter, zones, None).expect("tracker");
    for _ in 0..3 {
        tracker.tick(&[detection]);
    }
    let track = &tracker.active()[0];
    assert!(track.confirmed());
    assert!(tracker.visits(track).next().expect("visit").1.inside);
    detection
}
fn id(name: &str) -> CameraId {
    CameraId::new(name).expect("valid id")
}
fn admission() -> crate::Lease {
    let root = tempfile::tempdir().expect("fixture");
    Privacy::load(root.path(), &id("door"), true, false)
        .expect("gate")
        .acquire()
        .expect("lease")
}

fn delivery(lease: &crate::Lease, name: &str, d: corvette_tracking::Detection<'_>) -> Delivery {
    Delivery {
        revoked: lease.revoked.clone(),
        event: Arc::new(DomainEvent {
            camera: id("door"),
            id: id(name),
            label: d.label.into(),
            score: d.confidence,
            time_us: 123,
            transition: Transition::Visible,
        }),
    }
}

// @REQ-MOT-002 @REQ-INT-001 @REQ-DET-004
#[tokio::test]
async fn isolated_broker_requires_full_grant_and_forwards_the_resolved_label() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let (tls, cert) = crate::test_tls("127.0.0.1");
    let mut source = control(&listener, &cert);
    let mut door = source.camera(&id("door")).expect("control");
    let yard = source.camera(&id("yard")).expect("other");
    let lease = admission();
    let detection = confirmed_detection();
    let publish = |cam: &MqttCamera| cam.publish(&delivery(&lease, "evt_7", detection));
    let grant = SubscribeReasonCode::Success(QoS::AtMostOnce);
    let exercise = async {
        for (code, value) in [
            (SubscribeReasonCode::NotAuthorized, "OFF"),
            (grant, "OFF"),
            (grant, "ON"),
        ] {
            assert!(!publish(&door));
            let mut fresh = source.camera(&id("door")).expect("reset");
            let server = async {
                let mut peer = welcome(&listener, &tls, false, [TREE, YARD]).await;
                ack(&mut peer, 1, code).await;
                if code == SubscribeReasonCode::NotAuthorized {
                    assert!(!matches!(peer.next().await, Some(Ok(_))));
                    assert!(!door.pending());
                    return;
                }

                peer.send(Packet::Publish(command(TREE, value)))
                    .await
                    .expect("set");
                while !door.pending() {
                    sleep(Duration::from_millis(1)).await;
                }
                assert!(!yard.pending());
                door.apply(&mut corvette_tracking::Detector::default());
                assert!(fresh.pending());
                fresh.apply(&mut corvette_tracking::Detector::default());
                assert!(!publish(&yard));
                assert!(publish(&door));
                assert_eq!(
                    received(&mut peer).await,
                    json!({"type":"new","before":{},"after":{"id":"evt_7","camera":"door","label":"delivery \"van\"","score":0.75,"time_us":123,"type":"visible"}})
                );
            };
            let mut attempt = 0;
            tokio::join!(server, source.run_once(&mut attempt));
        }
    };
    timeout(BUDGET, exercise).await.expect("bounded");
}

// @REQ-INT-001 @REQ-ING-006
#[tokio::test]
async fn stalled_queue_drops_oldest_and_revoked_without_replaying_after_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let (_, cert) = crate::test_tls("127.0.0.1");
    let source = control(&listener, &cert);
    let door = source.camera(&id("door")).expect("control");
    let mut receiver = source.compat.as_ref().map(compat::Compat::subscribe);
    let hold = admission();
    let live = admission();
    let mut d = decoded();
    let db = StorageDb::open_in_memory().expect("db");
    let label = "a".repeat(129);
    for invalid in ["", "bad\nlabel", &label] {
        d.label = invalid;
        assert!(
            live.commit_objects(
                &db,
                std::slice::from_ref(delivery(&live, "invalid", d).event.as_ref()),
                Some(&door)
            )
            .is_err()
        );
    }
    d.label = &label[..128];
    for _ in 0..32 {
        assert!(door.publish(&delivery(&live, "stale", d)));
    }
    for _ in 0..31 {
        assert!(door.publish(&delivery(&hold, "held", d)));
    }
    hold.revoked.cancel();
    assert!(!door.publish(&delivery(&hold, "revoked", d)));
    assert!(door.publish(&delivery(&live, "latest", d)));
    let received = timeout(BUDGET, compat::outgoing(&mut receiver))
        .await
        .expect("progress");
    let Packet::Publish(p) = compat::packet(&received.event) else {
        panic!("packet")
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&p.payload).expect("event")["after"]["id"],
        "latest"
    );
    assert!(door.publish(&delivery(&live, "not_replayed", d)));
    drop(receiver);
    assert!(!door.publish(&delivery(&live, "offline", d)));
    let mut fresh = source.compat.as_ref().expect("mode").subscribe();
    assert!(fresh.try_recv().is_err());
}

async fn received(peer: &mut Broker) -> serde_json::Value {
    let Some(Ok(Packet::Publish(packet))) = peer.next().await else {
        panic!("expected event, no SUBSCRIBE")
    };
    assert_eq!(&packet.topic[..], b"frigate/events");
    assert!(!packet.retain && !packet.dup);
    assert_eq!(packet.qos, QoS::AtMostOnce);
    serde_json::from_slice(&packet.payload).expect("payload")
}

// @REQ-TRK-004 @REQ-INT-001
#[tokio::test]
async fn publish_only_broker_gets_ordered_commits_without_any_subscribe() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let (tls, cert) = crate::test_tls("127.0.0.1");
    let mut source = isolated(&listener, &cert, json!({"door":{"events":true}}));
    let target = source.camera(&id("door")).expect("door");
    let lease = admission();
    let row = decoded();
    let server = async {
        let mut peer = login(&listener, &tls, false).await;
        // A fresh receiver exists only after a clean CONNACK.
        while !target.publish(&delivery(&lease, "ready", row)) {
            tokio::task::yield_now().await;
        }
        assert_eq!(received(&mut peer).await["after"]["id"], "ready");
        let db = StorageDb::open_in_memory().expect("db");
        let base = delivery(&lease, "tracked", row);
        let batch = [
            Transition::Visible,
            Transition::EnteredZone { zone: "bay".into() },
            Transition::Stationary,
            Transition::Attribute {
                sub_label: "parcel".into(),
            },
            Transition::Gone,
        ]
        .map(|transition| DomainEvent {
            transition,
            ..(*base.event).clone()
        });
        let bad = DomainEvent {
            score: f32::NAN,
            ..batch[0].clone()
        };
        assert!(
            lease
                .commit_objects(&db, &[batch[0].clone(), bad], Some(&target))
                .is_err()
        );
        assert!(
            db.timeline(&id("door"), &id("tracked"))
                .expect("rollback")
                .is_empty()
        );
        lease
            .commit_objects(&db, &batch, Some(&target))
            .expect("journal");
        assert_eq!(
            db.timeline(&id("door"), &id("tracked")).expect("read"),
            batch
        );
        for (kind, event) in ["new", "update", "update", "update", "end"]
            .into_iter()
            .zip(batch)
        {
            assert_eq!(
                received(&mut peer).await,
                json!({"type":kind,"before":{},"after":event})
            );
        }
    };
    timeout(BUDGET, async {
        let mut attempt = 0;
        tokio::join!(server, source.run_once(&mut attempt));
    })
    .await
    .expect("bounded");
}

// @REQ-TRK-004 @REQ-INT-001
#[tokio::test]
async fn mqtt_cannot_route_a_different_camera_through_an_exported_binding() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let (_, cert) = crate::test_tls("127.0.0.1");
    let source = control(&listener, &cert);
    let mut rx = source.compat.as_ref().expect("mode").subscribe();
    let lease = admission();
    let mut other = delivery(&lease, "other", decoded());
    Arc::make_mut(&mut other.event).camera = id("yard");
    for name in ["door", "yard"] {
        assert!(!source.camera(&id(name)).expect("grant").publish(&other));
    }
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}
