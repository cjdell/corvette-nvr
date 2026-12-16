//! Authenticated, read-only subscriptions. One bounded writer per upgraded socket.
use crate::{Catalog, auth::Session};
use axum::{
    Extension,
    extract::{
        Query,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Semaphore, broadcast},
    time::{MissedTickBehavior, interval, timeout},
};

pub(crate) fn same_origin(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = values.next() else {
        return true; // Non-browser client
    };
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    values.next().is_none() && *origin == format!("https://{host}")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    camera: Option<corvette_domain::CameraId>,
}

pub(crate) fn checked_socket(
    ws: WebSocketUpgrade,
    headers: &HeaderMap,
    slots: Arc<Semaphore>,
    max_write: usize,
) -> Result<(WebSocketUpgrade, tokio::sync::OwnedSemaphorePermit), StatusCode> {
    if !same_origin(headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    let slot = slots
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok((
        ws.read_buffer_size(4096)
            .write_buffer_size(4096)
            .max_frame_size(4096)
            .max_message_size(4096)
            .max_write_buffer_size(max_write),
        slot,
    ))
}

pub(crate) async fn upgrade(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Query(scope): Query<Scope>,
    Extension(view): Extension<Arc<Catalog>>,
    Extension(session): Extension<Session>,
    Extension(slots): Extension<Arc<Semaphore>>,
) -> Result<Response, StatusCode> {
    let view = if let Some(camera) = scope.camera {
        view.authorize(&camera)?;
        Arc::new(view.restrict(&[camera]))
    } else {
        view
    };
    let (ws, slot) = checked_socket(ws, &headers, slots, 524288)?;
    Ok(ws.on_upgrade(move |mut socket| async move {
        let _slot = slot;
        let close = serve(&mut socket, &view, &session).await;
        let _ = write(&mut socket, Message::Close(close)).await;
    }))
}

#[derive(Deserialize)]
#[serde(tag = "topic", content = "payload", deny_unknown_fields)]
enum Command {
    #[serde(rename = "subscribe")]
    Subscribe(Vec<String>),
    #[serde(rename = "onConnect")]
    Connect(String),
}

enum Source {
    Stats,
    Activity,
    Record(String),
    Reviews(broadcast::Receiver<(corvette_domain::CameraId, String)>),
}

struct Topic {
    name: String,
    source: Source,
    previous: Option<String>,
}

fn subscribe(view: &Catalog, raw: &str) -> Option<Vec<Topic>> {
    let names = match serde_json::from_str(raw).ok()? {
        Command::Subscribe(names) => names,
        Command::Connect(payload) if payload.is_empty() => vec!["camera_activity".into()],
        _ => return None,
    };
    let mut topics = Vec::new();
    for name in names {
        if topics.iter().any(|t: &Topic| t.name == name) {
            return None;
        }
        let source = match name.as_str() {
            "stats" => Source::Stats,
            "camera_activity" => Source::Activity,
            "reviews" => Source::Reviews(view.reviews()),
            _ => {
                let id = name.strip_suffix("/record/status")?;
                view.status(id)?;
                Source::Record(id.into())
            }
        };
        topics.push(Topic {
            name,
            source,
            previous: None,
        });
    }
    Some(topics)
}

impl Topic {
    fn update(&mut self, view: &Catalog) -> Option<Message> {
        let payload = match &mut self.source {
            Source::Reviews(events) => loop {
                match events.try_recv() {
                    Ok((camera, event)) => {
                        if view.status(camera.as_str()).is_some() {
                            break event;
                        }
                    }
                    Err(broadcast::error::TryRecvError::Empty) => return None,
                    Err(_) => return Some(Message::Close(None)), // Never silently skip reviews.
                }
            },
            Source::Stats => view.stats().to_string(),
            Source::Activity => view.activity().to_string(),
            Source::Record(id) => json!(view.status(id)?).to_string(),
        };
        if matches!(self.source, Source::Activity | Source::Record(_)) {
            if self.previous.as_ref() == Some(&payload) {
                return None;
            }
            self.previous = Some(payload.clone());
        }
        Some(Message::text(
            json!({"topic":self.name,"payload":payload}).to_string(),
        ))
    }
}

pub(crate) async fn write(socket: &mut WebSocket, message: Message) -> Option<()> {
    timeout(Duration::from_secs(2), socket.send(message))
        .await
        .ok()?
        .ok()
}

async fn serve(socket: &mut WebSocket, view: &Catalog, session: &Session) -> Option<CloseFrame> {
    let mut topics = Vec::new();
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {},
            inbound = socket.recv() => match inbound?.ok()? {
                Message::Text(text) => {
                    let Some(replacement) = subscribe(view, &text) else {
                        return Some(CloseFrame { code: 1008, reason: "403 Forbidden".into() });
                    };
                    topics = replacement;
                    tick.reset();
                }
                Message::Ping(_) | Message::Pong(_) => continue,
                _ => return None,
            }
        }
        if !session.valid().await {
            return None;
        }
        for topic in &mut topics {
            if let Some(frame) = topic.update(view) {
                if !session.valid().await {
                    return None;
                }
                write(socket, frame).await?;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use corvette_config::CorvetteConfig;
    use corvette_domain::{CameraId, StreamRole};
    use serde_json::Value;

    fn restricted() -> CorvetteConfig {
        CorvetteConfig::from_yaml_str(
            "https: {port: 8971, certificate: a, private_key: b, allowed_cameras: [door]}\ncameras: {door: {enabled: false}, yard: {enabled: false}}",
        ).expect("config")
    }

    // @REQ-ING-005 @REQ-INT-002
    #[test]
    fn stalled_stream_updates_both_stats_and_activity_without_losing_batch_counts() {
        use std::time::Instant;
        let config = restricted();
        let id = CameraId::new("door").expect("camera");
        let mut view = Catalog::default();
        let feed = view
            .register(
                config.https.as_ref().expect("https"),
                &config.effective_camera_state(&id).expect("enabled feed"),
                crate::Privacy::load(std::path::Path::new("."), &id, true, false).expect("gate"),
            )
            .expect("authorized");
        let now = Instant::now();
        let delay = Duration::from_secs(5);
        let mut watchdog =
            corvette_media::StreamWatchdog::new(id, StreamRole::Record, delay, delay * 2, now)
                .expect("watchdog");
        let mut topics = subscribe(
            &view,
            r#"{"topic":"subscribe","payload":["camera_activity","door/record/status"]}"#,
        )
        .expect("topics");
        feed.publish(watchdog.record_batch(now, 1, 0).0, 0);
        assert_eq!(view.stats()["cameras"]["door"]["camera_fps"], 0.0);
        feed.publish(watchdog.record_batch(now, 5, 1).0, 2_500_000);
        let stats = &view.stats()["cameras"]["door"];
        assert_eq!(stats["camera_fps"], 2.0);
        assert_eq!(stats["packets_received"], 6);
        assert_eq!(stats["packets_dropped"], 1);
        for topic in &mut topics {
            assert!(topic.update(&view).is_some());
            assert!(topic.update(&view).is_none());
        }
        feed.publish(watchdog.evaluate(now + delay).0, 0);
        let stats = &view.stats()["cameras"]["door"];
        assert_eq!(stats["camera_fps"], 0.0);
        assert_eq!(stats["packets_received"], 6);
        for topic in &mut topics {
            assert!(
                topic
                    .update(&view)
                    .expect("transition")
                    .into_text()
                    .expect("text")
                    .contains("stalled")
            );
        }
    }

    // @REQ-INT-002
    #[test]
    fn no_cross_origin_or_ambiguous_origins() {
        let mut headers = HeaderMap::new();
        assert!(same_origin(&headers));
        let origin = HeaderValue::from_static("https://localhost:8971");
        headers.insert(header::ORIGIN, origin.clone());
        assert!(!same_origin(&headers));
        headers.insert(header::HOST, HeaderValue::from_static("localhost:8971"));
        assert!(same_origin(&headers));
        headers.append(header::ORIGIN, origin);
        assert!(!same_origin(&headers));
    }

    // @REQ-INT-002 @REQ-SEC-006
    #[test]
    fn strict_subscription_has_no_implicit_grants_or_commands() {
        let view = Catalog::default();
        for bad in [
            json!({"topic":"subscribe","payload":["stats","stats"]}),
            json!({"topic":"subscribe","payload":["stats"],"role":"admin"}),
            json!({"topic":"subscribe","payload":["door/record/status"]}),
            json!({"topic":"subscribe","payload":["untrusted"]}),
            json!({"topic":"onConnect","payload":"extra"}),
            json!({"topic":"stats","payload":[]}),
        ] {
            assert!(subscribe(&view, &bad.to_string()).is_none(), "{bad}");
        }
        let mut topics =
            subscribe(&view, r#"{"topic":"onConnect","payload":""}"#).expect("upstream connection");
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].name, "camera_activity");
        assert!(topics[0].update(&view).is_some());
        assert!(topics[0].update(&view).is_none());
        let mut stats =
            subscribe(&view, r#"{"topic":"subscribe","payload":["stats"]}"#).expect("stats");
        assert!(stats[0].update(&view).is_some());
        assert!(stats[0].update(&view).is_some());
    }

    // @REQ-INT-002 @REQ-SEC-006
    #[test]
    fn review_delivery_is_scoped_and_never_replays_unsubscribed_updates() {
        let door = CameraId::new("door").expect("camera");
        let yard = CameraId::new("yard").expect("camera");
        let mut config = restricted();
        let mut https = config.https.take().expect("https");
        let build = |https: &corvette_config::HttpsConfig| {
            let mut view = Catalog::default();
            for camera in [&door, &yard] {
                view.register(
                    https,
                    &config.effective_camera_state(camera).expect("configured"),
                    crate::Privacy::load(std::path::Path::new("."), camera, true, false)
                        .expect("gate"),
                );
            }
            view
        };
        https.allowed_cameras = None;
        let source = build(&https);
        let view = source.restrict(std::slice::from_ref(&door));
        let mut sub =
            subscribe(&view, r#"{"topic":"subscribe","payload":["reviews"]}"#).expect("subscribe");
        let mut other = subscribe(
            &view,
            r#"{"topic":"subscribe","payload":["camera_activity"]}"#,
        )
        .expect("activity");
        assert!(other[0].update(&view).is_some());
        source.review_started(&yard, "not-visible", 1);
        assert!(sub[0].update(&view).is_none());
        source.review_started(&yard, "private", 1);
        source.review_started(&door, "review-1", 2);
        assert!(other[0].update(&view).is_none());
        let frame = sub[0]
            .update(&view)
            .expect("review")
            .into_text()
            .expect("text");
        let data: Value = serde_json::from_str(&frame).expect("envelope");
        assert_eq!(data["topic"], "reviews");
        let review: Value =
            serde_json::from_str(data["payload"].as_str().expect("payload")).expect("review");
        assert_eq!(
            review,
            json!({"type":"new","before":null,"after":{"id":"review-1","camera":"door","start_time":2}})
        );
        assert!(sub[0].update(&view).is_none());
        for i in 0..33 {
            view.review_started(&door, "burst", i);
        }
        assert!(matches!(sub[0].update(&view), Some(Message::Close(_))));
        https.allowed_cameras = Some(vec![]);
        assert_eq!(build(&https).config()["cameras"], json!({}));
        https.allowed_cameras = None;
        assert_eq!(
            build(&https).config()["cameras"]
                .as_object()
                .expect("map")
                .len(),
            2
        );
    }
}
