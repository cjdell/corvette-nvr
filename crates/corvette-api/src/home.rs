//! One read-only Home Assistant subscription. No raw transport errors leave this module.
use crate::{HealthFeed, Privacy, privacy::External};
use corvette_config::{HaPrivacy, Switch};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsConnector,
    client::TlsStream,
    rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, ServerName, pem::PemObject},
    },
};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<TlsStream<TcpStream>>;
pub(crate) const INTERVAL: Duration = Duration::from_secs(5);
const LIMIT: usize = 262_144;

pub struct HomeAssistant {
    config: HaPrivacy,
    tls: TlsConnector,
    targets: Vec<Target>,
    sequence: u64,
    backoff: corvette_runtime::BackoffPolicy,
}

struct Target {
    binding: Switch,
    privacy: Arc<Privacy>,
    feed: Option<HealthFeed>,
    last: Option<(f64, External)>,
}

impl Target {
    fn entity(&self) -> &str {
        self.binding.entity.expose_secret()
    }

    fn apply(&self, value: External) {
        self.privacy.external(value, self.feed.as_ref());
    }

    // lc is the last *change*, not the age of an authenticated full snapshot.
    // Only a new subscription can reaffirm an unchanged switch after disconnect.
    fn update(&mut self, row: &Value, snapshot: bool, now: f64) {
        let Some(stamp) = row["lc"].as_f64() else {
            return self.apply(External::Unknown);
        };
        let next = match row["s"].as_str() {
            Some("on") => External::On,
            Some("off") if self.binding.auto_resume => External::Clear,
            Some("off") => External::Pending,
            _ => External::Unknown,
        };
        if !current(stamp, now, snapshot) {
            return self.apply(External::Unknown);
        }
        if let Some((previous, value)) = self.last {
            if stamp < previous || (stamp == previous && next != value) {
                return self.apply(External::Unknown);
            }
            if !snapshot && stamp == previous {
                return;
            }
        }
        self.last = Some((stamp, next));
        self.apply(next);
    }

    fn delta(&mut self, event: &Value, now: f64) {
        let id = self.entity();
        if let Some(row) = event["a"].get(id) {
            self.update(row, false, now);
        } else if let Some(diff) = event["c"].get(id) {
            let patch = &diff["+"];
            // Attribute-only changes do not renew or grant admission.
            if !patch.is_object() || patch.get("s").is_some() || patch.get("lc").is_some() {
                self.update(patch, false, now);
            }
        } else if event["r"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|e| e == id))
        {
            self.apply(External::Unknown);
        }
    }
}

fn acknowledged(result: &Value, id: u64) -> bool {
    result["type"] == "result" && result["id"] == id && result["success"] == true
}

fn current(stamp: f64, now: f64, snapshot: bool) -> bool {
    stamp > 0.0 && stamp <= now + 5.0 && (snapshot || stamp >= now - 10.0)
}

pub(crate) fn connector(base: &Path, ca: &Path) -> Option<TlsConnector> {
    let pem = crate::identity::read_pem(&base.canonicalize().ok()?, ca)?;
    let mut trust = RootCertStore::empty();
    trust.add(CertificateDer::from_pem_slice(&pem).ok()?).ok()?;
    let client = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .ok()?
    .with_root_certificates(trust)
    .with_no_client_auth();
    Some(TlsConnector::from(Arc::new(client)))
}

async fn send(ws: &mut Socket, body: Value) -> Option<()> {
    ws.send(Message::text(body.to_string())).await.ok()
}

async fn read(ws: &mut Socket) -> Option<Value> {
    loop {
        match ws.next().await?.ok()? {
            Message::Text(text) => return serde_json::from_str(&text).ok(),
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return None,
        }
    }
}

pub(crate) fn retry_policy() -> Result<corvette_runtime::BackoffPolicy, &'static str> {
    corvette_runtime::BackoffPolicy::new(Duration::from_secs(1), Duration::from_secs(30), 2)
        .map_err(|_| "invalid retry policy")
}

pub(crate) async fn retry_after_loss(backoff: corvette_runtime::BackoffPolicy, attempt: &mut u32) {
    tracing::warn!("privacy source unavailable; mapped cameras held");
    sleep(backoff.delay_for_attempt(*attempt)).await;
    *attempt = attempt.saturating_add(1);
}

impl HomeAssistant {
    pub fn new(config: HaPrivacy, base: &Path) -> Result<Self, &'static str> {
        let tls = connector(base, &config.ca).ok_or("invalid privacy authority certificate")?;
        Ok(Self {
            config,
            tls,
            targets: Vec::new(),
            sequence: 0,
            backoff: retry_policy()?,
        })
    }

    pub fn bind(&mut self, binding: &Switch, privacy: Arc<Privacy>, feed: Option<HealthFeed>) {
        self.targets.push(Target {
            binding: binding.clone(),
            privacy,
            feed,
            last: None,
        });
    }

    async fn connect(&self) -> Option<Socket> {
        let c = &self.config;
        let server = ServerName::try_from(c.name.clone()).ok()?;
        let socket = TcpStream::connect((c.ip, c.port.get())).await.ok()?;
        let tls = self.tls.connect(server, socket).await.ok()?;
        let url = format!("wss://{}:{}/api/websocket", c.name, c.port);
        let limits = WebSocketConfig::default()
            .max_frame_size(Some(LIMIT))
            .max_message_size(Some(LIMIT));
        let (mut ws, _) = client_async_with_config(url, tls, Some(limits))
            .await
            .ok()?;
        if read(&mut ws).await?["type"] != "auth_required" {
            return None;
        }
        send(
            &mut ws,
            json!({"type":"auth","access_token":c.token.expose_secret()}),
        )
        .await?;
        (read(&mut ws).await?["type"] == "auth_ok").then_some(ws)
    }

    fn event(&mut self, msg: Value, id: u64, snapshot: bool) -> Option<()> {
        if msg["type"] != "event" || msg["id"] != id {
            return None;
        }
        let event = &msg["event"];
        let fields = event.as_object()?;
        if fields.len() != 1 {
            return None;
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        if snapshot {
            let states = event["a"].as_object()?;
            for t in &mut self.targets {
                t.update(states.get(t.entity()).unwrap_or(&Value::Null), true, now);
            }
        } else {
            if !(event["a"].is_object() || event["c"].is_object() || event["r"].is_array()) {
                return None;
            }
            for t in &mut self.targets {
                t.delta(event, now);
            }
        }
        Some(())
    }

    async fn subscribe(&mut self, id: u64) -> Option<Socket> {
        let mut ws = self.connect().await?;
        let ids: Vec<_> = self.targets.iter().map(Target::entity).collect();
        // HA interprets an empty entity_ids list as an unfiltered subscription.
        ids.first()?;
        send(
            &mut ws,
            json!({"type":"subscribe_entities","id":id,"entity_ids":ids}),
        )
        .await?;
        let result = read(&mut ws).await?;
        if !acknowledged(&result, id) {
            return None;
        }
        self.event(read(&mut ws).await?, id, true)?;
        Some(ws)
    }

    async fn receive(&mut self, ws: &mut Socket, id: u64, ping: Option<u64>) -> Option<()> {
        if let Some(seq) = ping {
            send(ws, json!({"type":"ping","id":seq})).await?;
        }
        loop {
            let msg = read(ws).await?;
            if msg["type"] == "pong" {
                return ping.filter(|p| msg["id"] == *p).map(|_| ());
            }
            self.event(msg, id, false)?;
        }
    }

    async fn session(&mut self, attempt: &mut u32) -> Option<()> {
        self.sequence += 1;
        let id = self.sequence;
        let mut ws = timeout(INTERVAL, self.subscribe(id)).await.ok()??;
        loop {
            // Ordinary events cannot keep a missing heartbeat alive.
            if timeout(INTERVAL, self.receive(&mut ws, id, None))
                .await
                .is_ok()
            {
                return None;
            }
            self.sequence += 1;
            timeout(INTERVAL, self.receive(&mut ws, id, Some(self.sequence)))
                .await
                .ok()??;
            *attempt = 0;
        }
    }

    fn revoke(&self) {
        for t in &self.targets {
            t.apply(External::Unknown);
        }
    }

    pub async fn serve(mut self) -> ! {
        let mut attempt = 0;
        loop {
            self.session(&mut attempt).await;
            self.revoke();
            crate::home::retry_after_loss(self.backoff, &mut attempt).await;
        }
    }
}

impl Drop for HomeAssistant {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
mod tests;
