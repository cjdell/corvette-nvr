//! A single live mux per source. Readers retain only the bytes currently being written.
use crate::{
    EncodedPacket, FragmentSample, MAX_PACKET_PAYLOAD_BYTES, MediaCodec, PacketSubscription,
    VideoStream,
    fmp4::{Aac, Run, fragment, init_segment, sample_duration, ticks},
};
use bytes::Bytes;
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;

/// Fixed across all requests, including changes of parameter sets.
pub const TARGET: Duration = Duration::from_secs(4);
const DISPLAY: Duration = Duration::from_secs(12);
const RETAIN: Duration = Duration::from_secs(32);
const WINDOW_BYTES: usize = 16 * 1024 * 1024;
const WINDOW_COUNT: usize = 128;
const MAX_SAMPLES: usize = 1024;

/// Reconnects and codec changes require new initialization bytes and a timeline boundary.
#[derive(Clone)]
pub struct Init {
    pub epoch: u64,
    pub first: u64,
    pub bytes: Bytes,
}
#[derive(Clone)]
pub struct Segment {
    pub init: Init,
    pub sequence: u64,
    pub duration: Duration,
    pub bytes: Bytes,
}

#[derive(Default)]
pub struct Window {
    next: u64,
    epoch: u64,
    current: Option<Init>,
    history: VecDeque<Segment>,
}
impl Window {
    pub fn current(&self) -> Option<&Init> {
        self.current.as_ref()
    }
    pub fn retained(&self) -> &VecDeque<Segment> {
        &self.history
    }
    /// Keep old media available for clients still using an earlier playlist.
    pub fn playlist(&self) -> impl Iterator<Item = &Segment> {
        let mut remaining = DISPLAY;
        let mut start = self.history.len();
        for (i, seg) in self.history.iter().enumerate().rev() {
            start = i;
            remaining = remaining.saturating_sub(seg.duration);
            if remaining.is_zero() {
                break;
            }
        }
        self.history.range(start..)
    }
    fn begin(&mut self, bytes: Bytes) {
        self.epoch += 1;
        self.current = Some(Init {
            epoch: self.epoch,
            first: self.next + 1,
            bytes,
        });
    }
    fn push(&mut self, duration: Duration, bytes: Bytes) {
        let Some(init) = self.current.clone() else {
            return;
        };
        self.next += 1;
        self.history.push_back(Segment {
            sequence: self.next,
            init,
            duration,
            bytes,
        });
        let mut size = 0;
        let mut total = Duration::ZERO;
        let keep = self
            .history
            .iter()
            .rev()
            .take(WINDOW_COUNT)
            .take_while(|seg| {
                size += seg.bytes.len() + seg.init.bytes.len();
                total += seg.duration;
                size <= WINDOW_BYTES && total <= RETAIN
            })
            .count();
        self.history.drain(..self.history.len() - keep);
    }
}

/// Single writer, shared between successive sessions of the same camera.
#[derive(Clone)]
pub struct Feed {
    window: watch::Sender<Window>,
    hls: watch::Sender<Option<Instant>>,
}
impl Default for Feed {
    fn default() -> Self {
        Self {
            window: watch::channel(Window::default()).0,
            hls: watch::channel(None).0,
        }
    }
}
impl Feed {
    pub fn subscribe(&self) -> watch::Receiver<Window> {
        self.window.subscribe()
    }
    /// HLS readers do not hold a subscription between HTTP requests.
    pub fn poll_hls(&self) -> watch::Receiver<Window> {
        self.hls.send_replace(Some(Instant::now()));
        self.subscribe()
    }
    fn demanded(&self, now: Instant) -> bool {
        self.window.receiver_count() != 0
            || self
                .hls
                .borrow()
                .is_some_and(|last| now.duration_since(last) < RETAIN)
    }
    fn idle(&self) {
        self.window.send_modify(|w| {
            w.current = None;
            w.history.clear();
        });
    }
    /// Revoke old URLs without reusing their sequence or initialization numbers.
    pub fn purge(&self) {
        self.hls.send_replace(None);
        self.idle();
    }
    pub fn disconnect(&self) {
        self.window.send_modify(|w| w.current = None);
    }
    pub async fn relay(self, sub: PacketSubscription) {
        let mut active = None;
        let mut dropped = 0;
        while let Some(p) = sub.recv().await {
            if !self.demanded(Instant::now()) {
                if active.take().is_some() {
                    self.idle();
                }
                continue;
            }
            let mux = active.get_or_insert_with(Mux::default);
            let lost = sub.dropped_count();
            if dropped != lost {
                mux.reset(&self);
                dropped = lost;
            }
            mux.accept(&self, &p, sub.audio.get());
        }
    }
}

#[derive(Default)]
struct Mux {
    video: Option<Arc<VideoStream>>,
    start: i64,
    last: i64,
    size: usize,
    samples: Vec<FragmentSample>,
    audio: Vec<FragmentSample>,
    audio_base: u64,
}
impl Mux {
    fn full(&self, count: usize, p: &EncodedPacket) -> bool {
        count == MAX_SAMPLES || self.size + p.payload.len() > MAX_PACKET_PAYLOAD_BYTES
    }
    fn accept(&mut self, feed: &Feed, p: &EncodedPacket, audio: Option<&Aac>) {
        if p.codec == MediaCodec::Aac {
            if let Some(aac) = audio {
                self.push_audio(p, aac);
            }
            return;
        }
        let Some(video) = &p.video else { return };
        let desc = &video.descriptor;
        let changed = !self.video.as_ref().is_some_and(|v| Arc::ptr_eq(v, video));
        if !self.samples.is_empty() {
            let elapsed = Duration::from_micros(p.pts_us.abs_diff(self.start));
            if p.pts_us <= self.last || elapsed > TARGET {
                self.reset(feed);
            } else if let Some(prev) = self.samples.last_mut() {
                prev.duration = sample_duration(self.last, p.pts_us, desc.clock_rate);
                if p.is_keyframe || changed {
                    self.finish(feed, elapsed);
                }
            }
        }
        if changed {
            self.reset(feed);
        }
        if self.full(self.samples.len(), p) {
            self.reset(feed);
        }
        if self.samples.is_empty() {
            if !p.is_keyframe {
                return;
            }
            if self.video.is_none() {
                let Some(dims) = desc.dimensions else { return };
                let Ok(init) =
                    init_segment(1, desc.codec, dims, desc.clock_rate, &desc.extradata, audio)
                else {
                    return;
                };
                feed.window.send_modify(|window| window.begin(init));
                self.video = Some(video.clone());
            }
            self.start = p.pts_us;
        }
        self.last = p.pts_us;
        self.size += p.payload.len();
        self.samples.push(FragmentSample {
            duration: 0,
            is_keyframe: p.is_keyframe,
            payload: p.payload.clone(),
        });
    }
    fn push_audio(&mut self, p: &EncodedPacket, track: &Aac) {
        if p.pts_us < self.start || self.samples.is_empty() {
            return;
        }
        if self.full(self.audio.len(), p) {
            return;
        }
        if self.audio.is_empty() {
            self.audio_base = ticks(p.pts_us, track.timescale);
        }
        self.size += p.payload.len();
        self.audio.push(FragmentSample {
            duration: track.frame_ticks,
            is_keyframe: true,
            payload: p.payload.clone(),
        });
    }
    fn reset(&mut self, feed: &Feed) {
        *self = Self::default();
        feed.disconnect();
    }
    fn finish(&mut self, feed: &Feed, duration: Duration) {
        let Some(video) = &self.video else { return };
        let base = ticks(self.start, video.descriptor.clock_rate);
        let number = feed.window.borrow().next + 1;
        let mut runs = vec![Run {
            track_id: 1,
            base_decode_time: base,
            samples: &self.samples,
        }];
        if !self.audio.is_empty() {
            runs.push(Run {
                track_id: 2,
                base_decode_time: self.audio_base,
                samples: &self.audio,
            });
        }
        if let Ok(bytes) = fragment(number as u32, &runs) {
            feed.window
                .send_modify(|window| window.push(duration, bytes));
        }
        self.samples.clear();
        self.audio.clear();
        self.size = 0;
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{PacketBus, StreamDescriptor, VideoDimensions};
    use corvette_domain::{CameraId, StreamRole};

    fn video() -> EncodedPacket {
        EncodedPacket {
            camera_id: CameraId::new("door").expect("camera"),
            role: StreamRole::Live,
            codec: MediaCodec::H264,
            video: Some(Arc::new(VideoStream {
                parameters: None,
                descriptor: StreamDescriptor {
                    codec: MediaCodec::H264,
                    dimensions: Some(VideoDimensions::new(32, 32).expect("size")),
                    clock_rate: 90_000,
                    extradata: Bytes::from_static(&[1, 66, 0, 10]),
                },
                start_unix_us: 0,
            })),
            pts_us: 0,
            dts_us: 0,
            is_keyframe: true,
            payload: Bytes::from_static(b"KEY"),
        }
    }

    // @REQ-STR-002 @REQ-FND-004
    #[tokio::test]
    async fn live_window_allocates_only_for_active_consumers() {
        let p = video();
        let bus = PacketBus::new(p.camera_id.clone());
        let feed = Feed::default();
        let sub = bus.subscribe_live(false).expect("live");
        let relay = tokio::spawn(feed.clone().relay(sub));
        let send = |n| {
            bus.publish(Arc::new(EncodedPacket {
                pts_us: n,
                dts_us: n,
                ..p.clone()
            }))
        };
        send(0);
        send(1_000_000);
        tokio::task::yield_now().await;
        let reader = feed.subscribe();
        assert!(reader.borrow().current().is_none());
        assert!(reader.borrow().retained().is_empty());
        send(2_000_000);
        send(3_000_000);
        tokio::task::yield_now().await;
        assert_eq!(reader.borrow().retained().len(), 1);
        drop(reader);
        send(4_000_000);
        tokio::task::yield_now().await;
        assert!(feed.subscribe().borrow().retained().is_empty());
        drop(feed.poll_hls());
        send(5_000_000);
        send(6_000_000);
        tokio::task::yield_now().await;
        assert_eq!(feed.subscribe().borrow().retained().len(), 1);
        let last = feed.hls.borrow().expect("poll time");
        assert!(feed.demanded(last + Duration::from_secs(31)));
        assert!(!feed.demanded(last + Duration::from_secs(32)));
        relay.abort();
    }

    // @REQ-STR-002
    #[test]
    fn retained_history_obeys_time_count_and_combined_byte_limits() {
        let mut w = Window::default();
        w.begin(Bytes::from_static(b"init"));
        for _ in 0..33 {
            w.push(Duration::from_secs(1), Bytes::from_static(b"frame"));
        }
        assert_eq!(w.retained().len(), 32);
        assert_eq!(w.playlist().next().expect("first visible").sequence, 22);
        for _ in 0..130 {
            w.push(Duration::from_millis(100), Bytes::from_static(b"small"));
        }
        assert_eq!(w.retained().len(), 128);
        let half = Bytes::from(vec![0; 8_388_604]);
        for _ in 0..2 {
            w.push(Duration::from_secs(1), half.clone());
        }
        assert_eq!(w.retained().len(), 2);
        w.push(Duration::from_secs(1), Bytes::from_static(b"new"));
        assert_eq!(w.retained().len(), 2);
        assert_eq!(w.retained()[0].sequence, 165);
    }

    // @REQ-STR-002
    #[test]
    fn resync_only_at_idr_after_loss_or_excessive_keyframe_gap() {
        let feed = Feed::default();
        let mut mux = Mux::default();
        let mut p = video();
        for (pts, key) in [
            (0, false),
            (1, true),
            (4_000_001, true),
            (8_000_002, false),
            (8_000_003, false),
        ] {
            p.is_keyframe = key;
            p.pts_us = pts;
            mux.accept(&feed, &p, None);
        }
        let rx = feed.subscribe();
        assert!(rx.borrow().current().is_none());
        assert_eq!(rx.borrow().retained().len(), 1);
        let segment = rx.borrow().retained()[0].clone();
        assert_eq!(segment.duration, Duration::from_secs(4));
        assert_eq!(segment.init.first, 1);
        assert!(segment.bytes.ends_with(b"mdatKEY"));
        p.is_keyframe = true;
        for pts in [9_000_000, 10_000_000, 11_000_000] {
            p.pts_us = pts;
            mux.accept(&feed, &p, None);
        }
        p.is_keyframe = false;
        mux.accept(&feed, &p, None); // repeated timestamp
        assert!(rx.borrow().current().is_none());
        let w = rx.borrow();
        assert_eq!(w.retained().len(), 3);
        for (i, s) in w.retained().iter().enumerate() {
            assert_eq!(s.init.epoch, if i == 0 { 1 } else { 2 });
            assert_eq!(&s.bytes[20..24], &(i as u32 + 1).to_be_bytes());
        }
    }

    // @REQ-STR-002
    #[test]
    fn audio_and_video_share_a_bounded_gop_without_preroll() {
        let feed = Feed::default();
        let mut mux = Mux::default();
        let mut frame = video();
        let track = Aac {
            timescale: 48000,
            frame_ticks: 1024,
            entry: vec![],
        };
        let mut audio = EncodedPacket {
            video: None,
            codec: MediaCodec::Aac,
            role: StreamRole::Audio,
            ..frame.clone()
        };
        mux.accept(&feed, &audio, Some(&track));
        assert!(mux.audio.is_empty());
        frame.pts_us = 10;
        mux.accept(&feed, &frame, None);
        mux.accept(&feed, &audio, Some(&track));
        assert!(mux.audio.is_empty());
        audio.pts_us = 10;
        mux.accept(&feed, &audio, Some(&track));
        assert_eq!(mux.size, 6);
        assert_eq!(mux.audio.len(), 1);
        frame.is_keyframe = false;
        frame.pts_us = 20;
        frame.payload = Bytes::from(vec![1; 8_388_602]);
        mux.accept(&feed, &frame, None);
        assert_eq!(mux.size, 8_388_608);
        mux.accept(&feed, &audio, Some(&track));
        assert_eq!(mux.audio.len(), 1);
        frame.pts_us = 30;
        mux.accept(&feed, &frame, None);
        assert!(mux.samples.is_empty());
        assert!(mux.audio.is_empty());
        let mut p = video();
        for n in 0..1025 {
            p.is_keyframe = n == 0;
            p.pts_us = n;
            mux.accept(&feed, &p, None);
        }
        assert!(mux.samples.is_empty());
    }

    // @REQ-STR-001 @REQ-STR-002
    #[test]
    fn audio_is_opt_in_and_never_displaces_video_on_recording_queue() {
        let p = video();
        let bus = PacketBus::new(p.camera_id.clone());
        let sub = bus.subscribe_live(false).expect("video only");
        assert!(!bus.wants_audio());
        let audio = bus.subscribe_live(true).expect("audio");
        assert!(bus.wants_audio());
        let a = Arc::new(EncodedPacket {
            video: None,
            codec: MediaCodec::Aac,
            role: StreamRole::Audio,
            ..p.clone()
        });
        assert_eq!(bus.publish(a.clone()).delivered, 1);
        assert!(sub.try_recv().is_none());
        assert!(Arc::ptr_eq(&audio.try_recv().expect("AAC"), &a));
        assert_eq!(bus.publish(Arc::new(p)).delivered, 2);
        drop(audio);
        assert!(!bus.wants_audio());
    }
}
