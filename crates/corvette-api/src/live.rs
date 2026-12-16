//! Scoped HLS resources and binary MSE. Never use a URL component as a filesystem path.
use crate::{Catalog, auth::Session, rest::NoParams, ws};
use axum::{
    Extension, Router,
    body::Bytes,
    extract::{
        Path, Query,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use corvette_domain::CameraId;
use corvette_media::live::{TARGET, Window};
use std::{fmt::Write, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, watch};

pub(crate) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/live/{camera}/mse", get(upgrade))
        .route("/api/live/{camera}/{file}", get(resource))
}

fn playlist(window: &Window) -> Option<String> {
    let mut segments = window.playlist().peekable();
    let first = segments.peek()?;
    let mut epoch = first.init.epoch;
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{}\n#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
        TARGET.as_secs(),
        first.sequence,
        epoch - 1
    );
    let mut map = true;
    for segment in segments {
        if epoch != segment.init.epoch {
            text.push_str("#EXT-X-DISCONTINUITY\n");
            epoch = segment.init.epoch;
            map = true;
        }
        if map {
            writeln!(text, "#EXT-X-MAP:URI=\"init-{epoch}.mp4\"").ok()?;
            map = false;
        }
        writeln!(
            text,
            "#EXTINF:{:.6},\n{}.m4s",
            segment.duration.as_secs_f64(),
            segment.sequence
        )
        .ok()?;
    }
    Some(text)
}
fn file_bytes(window: &Window, file: &str) -> Option<Bytes> {
    if let Some(name) = file.strip_suffix(".m4s") {
        let id = name.parse::<u64>().ok()?;
        return window
            .retained()
            .iter()
            .find(|seg| seg.sequence == id)
            .map(|s| s.bytes.clone());
    }
    let id = file
        .strip_prefix("init-")?
        .strip_suffix(".mp4")?
        .parse::<u64>()
        .ok()?;
    window
        .retained()
        .iter()
        .map(|s| &s.init)
        .chain(window.current())
        .find(|i| i.epoch == id)
        .map(|i| i.bytes.clone())
}
// A stalled HTTP stream must not retain a lease and block a hold. Check the
// original generation again each time the transport asks for another chunk.
fn hls_body(bytes: Bytes, revoked: tokio_util::sync::CancellationToken) -> axum::body::Body {
    axum::body::Body::from_stream(futures_util::stream::try_unfold(
        (bytes, revoked),
        |(mut bytes, revoked)| async move {
            if revoked.is_cancelled() {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            if bytes.is_empty() {
                return Ok(None);
            }
            let chunk = bytes.split_to(bytes.len().min(16_384));
            Ok(Some((chunk, (bytes, revoked))))
        },
    ))
}

async fn resource(
    Extension(view): Extension<Arc<Catalog>>,
    Path((camera, file)): Path<(CameraId, String)>,
    _: Query<NoParams>,
) -> Result<Response, StatusCode> {
    let (feed, lease) = view.live(&camera)?;
    let reader = feed.poll_hls();
    let window = reader.borrow();
    let (kind, bytes) = if file == "index.m3u8" {
        let text = playlist(&window).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        ("application/vnd.apple.mpegurl", Bytes::from(text))
    } else {
        (
            "video/mp4",
            file_bytes(&window, &file).ok_or(StatusCode::NOT_FOUND)?,
        )
    };
    Ok((
        [(header::CONTENT_TYPE, kind)],
        hls_body(bytes, lease.revoked),
    )
        .into_response())
}
async fn upgrade(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Path(camera): Path<CameraId>,
    _: Query<NoParams>,
    Extension(view): Extension<Arc<Catalog>>,
    Extension(session): Extension<Session>,
    Extension(slots): Extension<Arc<Semaphore>>,
) -> Result<Response, StatusCode> {
    let (feed, lease) = view.live(&camera)?;
    let (ws, slot) = ws::checked_socket(ws, &headers, slots, 10_485_760)?;
    let reader = feed.subscribe();
    let cursor = Cursor::join(&reader.borrow());
    Ok(ws.on_upgrade(move |mut socket| async move {
        let _slot = slot;
        tokio::select! {
            biased;
            () = lease.revoked.cancelled() => (),
            _ = stream(&mut socket, reader, &session, cursor) => (),
        }
        let _ = ws::write(&mut socket, Message::Close(None)).await;
        drop(lease);
    }))
}

struct Cursor {
    epoch: Option<u64>,
    next: u64,
}
impl Cursor {
    // Anchor at upgrade time, not when the first write happens: a burst of
    // frames may arrive while the socket is completing its handshake.
    fn join(w: &Window) -> Self {
        Self {
            epoch: None,
            next: w.retained().back().map_or(1, |s| s.sequence),
        }
    }
    fn next(&mut self, w: &Window) -> Result<Option<Bytes>, ()> {
        let Some(init) = w.current() else {
            return if self.epoch.is_some() {
                Err(())
            } else {
                Ok(None)
            };
        };
        match self.epoch {
            None => {
                self.epoch = Some(init.epoch);
                self.next = self.next.max(init.first);
                return Ok(Some(init.bytes.clone()));
            }
            // Re-open MSE on a new timeline/codec rather than appending incompatible samples.
            Some(epoch) if epoch != init.epoch => return Err(()),
            _ => (),
        }
        let Some(seg) = w.retained().iter().find(|s| s.sequence >= self.next) else {
            return Ok(None);
        };
        if self.next != seg.sequence {
            return Err(());
        }
        self.next += 1;
        Ok(Some(seg.bytes.clone()))
    }
}
async fn stream(
    socket: &mut WebSocket,
    mut reader: watch::Receiver<Window>,
    session: &Session,
    mut cursor: Cursor,
) -> Option<()> {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    while session.valid().await {
        let frame = cursor.next(&reader.borrow_and_update()).ok()?;
        if let Some(bytes) = frame {
            ws::write(socket, Message::Binary(bytes)).await?;
            continue;
        }
        tokio::select! {
            _=interval.tick()=>(),
            ready=reader.changed()=>ready.ok()?,
            message=socket.recv()=>if !matches!(message,Some(Ok(Message::Ping(_)|Message::Pong(_)))){return None;}
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use corvette_domain::StreamRole;
    use corvette_media::{
        EncodedPacket, MediaCodec, PacketBus, StreamDescriptor, VideoDimensions, VideoStream,
        live::Feed,
    };

    // @REQ-ING-006
    #[tokio::test]
    async fn revoked_hls_response_cannot_continue_after_a_stalled_read() {
        use futures_util::StreamExt;
        let stop = tokio_util::sync::CancellationToken::new();
        let bytes = Bytes::from(vec![1; 65536]);
        let mut body = hls_body(bytes.clone(), stop.clone()).into_data_stream();
        let first = body.next().await.expect("first chunk").expect("admitted");
        assert!(!first.is_empty() && first.len() < bytes.len());
        stop.cancel();
        assert!(body.next().await.expect("interrupted").is_err());
        let pending = hls_body(bytes, stop);
        assert!(axum::body::to_bytes(pending, 65536).await.is_err());
    }

    // @REQ-STR-002 @REQ-STR-001
    #[tokio::test]
    async fn stalled_reader_resets_on_eviction_and_coalesced_format_change() {
        let id = CameraId::new("door").expect("camera");
        let bus = PacketBus::new(id.clone());
        let sub = bus.subscribe_live(false).expect("subscription");
        let feed = Feed::default();
        let window = feed.subscribe();
        let task = tokio::spawn(feed.clone().relay(sub));
        let stream = |width| {
            Arc::new(VideoStream {
                parameters: None,
                start_unix_us: 0,
                descriptor: StreamDescriptor {
                    codec: MediaCodec::H264,
                    dimensions: Some(VideoDimensions::new(width, 32).expect("dimensions")),
                    clock_rate: 90_000,
                    extradata: Bytes::from_static(b"avc"),
                },
            })
        };
        let publish = |n, video| {
            bus.publish(Arc::new(EncodedPacket {
                camera_id: id.clone(),
                role: StreamRole::Live,
                codec: MediaCodec::H264,
                video: Some(video),
                pts_us: n,
                dts_us: n,
                is_keyframe: true,
                payload: Bytes::from_static(b"sample"),
            }));
        };
        let original = stream(32);
        let mut slow = Cursor::join(&window.borrow());
        for i in 0..=2 {
            publish(i * 1_000_000, original.clone());
        }
        tokio::task::yield_now().await;
        let mut changed = Cursor::join(&window.borrow());
        {
            let w = window.borrow();
            for cursor in [&mut slow, &mut changed] {
                assert_eq!(cursor.next(&w), Ok(file_bytes(&w, "init-1.mp4")));
            }
            assert_eq!(slow.next(&w), Ok(file_bytes(&w, "1.m4s")));
            assert_eq!(changed.next(&w), Ok(file_bytes(&w, "2.m4s")));
            assert_eq!(changed.next(&w), Ok(None));
        }
        for i in 3..=36 {
            publish(i * 1_000_000, original.clone());
        }
        tokio::task::yield_now().await;
        {
            let w = window.borrow();
            assert!(file_bytes(&w, "2.m4s").is_none());
            assert!(slow.next(&w).is_err());
            changed = Cursor::join(&w);
            assert!(changed.next(&w).expect("init").is_some());
        }
        publish(37_000_000, stream(64));
        tokio::task::yield_now().await;
        assert_eq!(window.borrow().current().expect("replacement").epoch, 2);
        assert!(changed.next(&window.borrow()).is_err());
        task.abort();
    }
}
