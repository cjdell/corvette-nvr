//! MQTT 5. Privacy mode is subscribe-only; only isolated compatibility mode may publish.
mod compat;
use crate::{
    HealthFeed, Privacy,
    home::{INTERVAL, connector, retry_policy},
    privacy::External,
};
pub use compat::MqttCamera;
use corvette_config::{MqttBinding, MqttPrivacy};
use corvette_domain::CameraId;
use corvette_security::SecretValue;
use futures_util::{SinkExt, StreamExt};
use rumqttc::v5::mqttbytes::{
    QoS,
    v5::{
        Codec, Connect, ConnectProperties, ConnectReturnCode, Filter, Login, Packet, PingReq,
        Publish, RetainForwardRule, Subscribe, SubscribeReasonCode,
    },
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpStream,
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_rustls::{TlsConnector, client::TlsStream, rustls::pki_types::ServerName};
use tokio_util::codec::Framed;

type Socket = Framed<TlsStream<TcpStream>, Codec>;
const MAX_PACKET: u32 = 16384;
const TTL: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    observed_ms: u64,
    state: State,
}
#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum State {
    On,
    Off,
    Unavailable,
}

struct Binding {
    privacy: Arc<Privacy>,
    feed: Option<HealthFeed>,
    auto_resume: bool,
    advisory: bool,
    floor: u64,
    active: Option<(State, Instant)>,
}

impl Binding {
    fn hold(&mut self, now: u64) {
        self.floor = self.floor.max(now);
        self.active = None;
        if self.advisory {
            self.privacy.hide_tile(false);
        } else {
            self.privacy.external(External::Unknown, self.feed.as_ref());
        }
    }

    // HA may repeat a cached switch value for presentation, never for admission.
    fn visibility(&mut self, packet: &Publish) {
        let hidden = !packet.retain && !packet.dup && packet.payload.as_ref() == b"on";
        self.privacy.hide_tile(hidden);
        self.active = hidden.then(|| (State::On, Instant::now() + Duration::from_secs(90)));
    }

    fn receive(&mut self, packet: &Publish, now: u64) {
        if self.advisory {
            return self.visibility(packet);
        }
        if packet.retain || packet.dup {
            return self.hold(now);
        }
        let Ok(report) = serde_json::from_slice::<Observation>(&packet.payload) else {
            return self.hold(now);
        };
        let stamp = report.observed_ms;
        if stamp == self.floor && self.active.is_some_and(|(state, _)| state == report.state) {
            return;
        }
        let age = Duration::from_millis(now.saturating_sub(stamp));
        if stamp <= self.floor || stamp > now || age >= TTL {
            // Never admit a previously rejected future observation on replay.
            return self.hold(now.max(stamp));
        }
        let value = match report.state {
            State::Unavailable => return self.hold(now),
            State::On => External::On,
            State::Off if self.auto_resume => External::Clear,
            State::Off => External::Pending,
        };
        // A new physical observation of unchanged OFF renews the deadline, not
        // the pending-approval decision. A gap invalidates that approval.
        if !self.active.is_some_and(|(state, _)| state == report.state) {
            self.privacy.external(value, self.feed.as_ref());
        }
        self.floor = stamp;
        self.active = Some((report.state, Instant::now() + (TTL - age)));
    }
}

fn wall_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn codec() -> Codec {
    Codec {
        max_incoming_size: Some(MAX_PACKET),
        max_outgoing_size: Some(MAX_PACKET),
    }
}

struct Heartbeat {
    next: Instant,
    waiting: bool,
}

impl Heartbeat {
    fn new() -> Self {
        Self {
            next: Instant::now() + INTERVAL,
            waiting: false,
        }
    }

    // An observation expiry can wake us earlier than the next broker ping.
    fn due(&mut self) -> Option<bool> {
        let now = Instant::now();
        if now < self.next {
            return Some(false);
        }
        if self.waiting {
            return None;
        }
        self.next = now + INTERVAL;
        self.waiting = true;
        Some(true)
    }
}

pub struct MqttSource {
    address: std::net::SocketAddrV4,
    username: SecretValue,
    password: SecretValue,
    compat: Option<compat::Compat>,
    tls: TlsConnector,
    bindings: BTreeMap<String, Binding>,
    backoff: corvette_runtime::BackoffPolicy,
}
impl MqttSource {
    pub fn new(config: MqttPrivacy, base: &Path) -> Result<Self, &'static str> {
        Self::client(&config, base, None)
    }

    pub fn frigate(
        config: &corvette_config::FrigateMqtt,
        base: &Path,
    ) -> Result<Self, &'static str> {
        Self::client(config, base, Some(compat::Compat::new(config)))
    }

    fn client<B>(
        config: &corvette_config::Mqtt<B>,
        base: &Path,
        compat: Option<compat::Compat>,
    ) -> Result<Self, &'static str> {
        let tls = connector(base, &config.ca).ok_or("invalid MQTT authority certificate")?;
        Ok(Self {
            address: std::net::SocketAddrV4::new(config.ip, config.port.get()),
            username: config.username.clone(),
            password: config.password.clone(),
            compat,
            tls,
            bindings: BTreeMap::new(),
            backoff: retry_policy()?,
        })
    }

    pub fn bind(&mut self, binding: &MqttBinding, privacy: Arc<Privacy>, feed: Option<HealthFeed>) {
        let namespace = if binding.advisory {
            "visibility"
        } else {
            "privacy"
        };
        let topic = format!("corvette/{namespace}/v1/{}", binding.key.expose_secret());
        self.bindings.insert(
            topic,
            Binding {
                privacy,
                feed,
                auto_resume: binding.auto_resume,
                advisory: binding.advisory,
                floor: 0,
                active: None,
            },
        );
    }

    async fn connect(&self) -> Option<Socket> {
        let tcp = TcpStream::connect(self.address).await.ok()?;
        let tls = self
            .tls
            .connect(ServerName::IpAddress((*self.address.ip()).into()), tcp)
            .await
            .ok()?;
        let mut socket = Framed::new(tls, codec());
        let mut props = ConnectProperties::new();
        props.max_packet_size = Some(MAX_PACKET);
        // Empty ID requests a unique broker-assigned ID, with zero session expiry.
        let connect = Connect {
            client_id: String::new(),
            keep_alive: 10,
            clean_start: true,
            properties: Some(props),
        };
        let login = Login::new(self.username.expose_secret(), self.password.expose_secret());
        socket
            .send(Packet::Connect(connect, None, Some(login)))
            .await
            .ok()?;
        let Packet::ConnAck(ack) = socket.next().await?.ok()? else {
            return None;
        };
        (ack.code == ConnectReturnCode::Success && !ack.session_present).then_some(socket)
    }

    async fn subscribe(&self) -> Option<Socket> {
        let topics: Vec<_> = match &self.compat {
            Some(compat) => compat.topics().collect(),
            None => self.bindings.keys().collect(),
        };
        if topics.is_empty() {
            self.compat.as_ref()?; // publish-only mode; never issue an empty SUBSCRIBE
            return self.connect().await;
        }
        let mut socket = self.connect().await?;
        let filters = topics.iter().copied().map(|topic| Filter {
            path: topic.clone(),
            qos: QoS::AtMostOnce,
            nolocal: true,
            preserve_retain: true,
            retain_forward_rule: RetainForwardRule::Never,
        });
        let mut request = Subscribe::new_many(filters, None);
        request.pkid = 1;
        socket.send(Packet::Subscribe(request)).await.ok()?;
        let Packet::SubAck(ack) = socket.next().await?.ok()? else {
            return None;
        };
        let expected = vec![SubscribeReasonCode::Success(QoS::AtMostOnce); topics.len()];
        (ack.pkid == 1 && ack.return_codes == expected).then_some(socket)
    }

    fn revoke(&mut self, now: u64) {
        for binding in self.bindings.values_mut() {
            binding.hold(now);
        }
    }

    fn deadline(&self, ping: Instant) -> Instant {
        self.bindings
            .values()
            .filter_map(|b| b.active.map(|(_, expiry)| expiry))
            .fold(ping, Instant::min)
    }

    fn expire(&mut self, now: u64) {
        for b in self.bindings.values_mut() {
            if b.active.is_some_and(|(_, expiry)| expiry <= Instant::now()) {
                b.hold(now);
            }
        }
    }

    async fn session(&mut self, attempt: &mut u32) -> Option<()> {
        let mut socket = timeout(INTERVAL, self.subscribe()).await.ok()??;
        self.revoke(wall_ms()?);
        let mut events = self.compat.as_ref().map(compat::Compat::subscribe);
        let mut heartbeat = Heartbeat::new();
        loop {
            tokio::select! {
                biased;
                _ = sleep_until(self.deadline(heartbeat.next)) => {
                    self.expire(wall_ms()?);
                    if heartbeat.due()? {
                        let send = socket.send(Packet::PingReq(PingReq));
                        timeout_at(self.deadline(heartbeat.next), send).await.ok()?.ok()?;
                    }
                }
                frame = socket.next() => {
                    self.dispatch(frame?.ok()?, &mut heartbeat, attempt)?;
                }
                event = compat::outgoing(&mut events) => {
                    let send = socket.send(compat::packet(&event.event));
                    event.revoked.run_until_cancelled(timeout_at(heartbeat.next,send)).await?.ok()?.ok()?;
                }
            }
        }
    }

    fn dispatch(
        &mut self,
        frame: Packet,
        heartbeat: &mut Heartbeat,
        attempt: &mut u32,
    ) -> Option<()> {
        match frame {
            Packet::PingResp(_) if heartbeat.waiting => {
                heartbeat.waiting = false;
                *attempt = 0;
            }
            Packet::Publish(packet) if packet.qos == QoS::AtMostOnce => {
                let key = std::str::from_utf8(&packet.topic).ok()?;
                if let Some(compat) = &self.compat {
                    return compat.dispatch(key, &packet);
                }
                self.bindings.get_mut(key)?.receive(&packet, wall_ms()?);
            }
            _ => return None,
        }
        Some(())
    }

    async fn run_once(&mut self, attempt: &mut u32) {
        self.session(attempt).await;
        self.revoke(0);
    }

    pub async fn serve(mut self) -> ! {
        let mut attempt = 0;
        loop {
            self.run_once(&mut attempt).await;
            crate::home::retry_after_loss(self.backoff, &mut attempt).await;
        }
    }
}
impl Drop for MqttSource {
    fn drop(&mut self) {
        self.revoke(0);
    }
}
#[cfg(test)]
mod tests;
