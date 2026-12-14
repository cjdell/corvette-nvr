//! Bounded in-memory GOP `pre_capture` ring buffer storing `Arc<EncodedPacket>` frames.

use std::collections::VecDeque;
use std::sync::Arc;

use corvette_media::EncodedPacket;

use crate::StorageError;

#[derive(Debug, Clone)]
struct GopGroup {
    start_pts_us: i64,
    packets: Vec<Arc<EncodedPacket>>,
}

/// Retains complete keyframe-aligned GOPs covering at least `pre_capture_us` within `max_packets`.
#[derive(Debug, Clone)]
pub struct GopRingBuffer {
    pre_capture_us: i64,
    max_packets: usize,
    gops: VecDeque<GopGroup>,
    total_packets: usize,
    last_pts_us: i64,
}

impl GopRingBuffer {
    /// Creates a bounded [`GopRingBuffer`] with positive `pre_capture_us` and `max_packets`.
    pub fn new(pre_capture_us: i64, max_packets: usize) -> Result<Self, StorageError> {
        if pre_capture_us <= 0 || max_packets == 0 {
            return Err(StorageError::InvalidConfig(
                "pre_capture_us and max_packets must be > 0".to_owned(),
            ));
        }
        Ok(Self {
            pre_capture_us,
            max_packets,
            gops: VecDeque::new(),
            total_packets: 0,
            last_pts_us: 0,
        })
    }

    /// Pushes an encoded packet, starting a new GOP on keyframes and evicting expired oldest GOPs.
    pub fn push(&mut self, packet: Arc<EncodedPacket>) {
        let pts = packet.pts_us;
        self.last_pts_us = pts;

        if packet.is_keyframe || self.gops.is_empty() {
            self.gops.push_back(GopGroup {
                start_pts_us: pts,
                packets: vec![packet],
            });
        } else if let Some(tail) = self.gops.back_mut() {
            tail.packets.push(packet);
        }
        self.total_packets += 1;

        self.evict_expired_gops();
    }

    fn evict_expired_gops(&mut self) {
        while self.gops.len() > 1 {
            let over_capacity = self.total_packets > self.max_packets;
            let second_start = self.gops[1].start_pts_us;
            let remaining_span = self.last_pts_us.saturating_sub(second_start);
            if over_capacity || remaining_span >= self.pre_capture_us {
                if let Some(removed) = self.gops.pop_front() {
                    self.total_packets = self.total_packets.saturating_sub(removed.packets.len());
                }
            } else {
                break;
            }
        }
    }

    /// Returns all retained packets starting cleanly on a keyframe boundary.
    #[must_use]
    pub fn snapshot_packets(&self) -> Vec<Arc<EncodedPacket>> {
        let mut out = Vec::with_capacity(self.total_packets);
        let mut started = false;
        for gop in &self.gops {
            for pkt in &gop.packets {
                if !started {
                    if !pkt.is_keyframe {
                        continue;
                    }
                    started = true;
                }
                out.push(Arc::clone(pkt));
            }
        }
        out
    }

    /// Span in microseconds from oldest retained packet to most recent packet.
    #[must_use]
    pub fn buffered_duration_us(&self) -> i64 {
        let Some(first) = self.gops.front() else {
            return 0;
        };
        self.last_pts_us.saturating_sub(first.start_pts_us)
    }

    /// Total number of packets currently buffered.
    #[must_use]
    pub fn packet_count(&self) -> usize {
        self.total_packets
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use corvette_domain::{CameraId, StreamRole};
    use corvette_media::MediaCodec;

    fn pkt(cam: &CameraId, pts_s: i64, key: bool) -> Arc<EncodedPacket> {
        Arc::new(EncodedPacket {
            video: None,
            camera_id: cam.clone(),
            role: StreamRole::Record,
            codec: MediaCodec::H264,
            pts_us: pts_s * 1_000_000,
            dts_us: pts_s * 1_000_000,
            is_keyframe: key,
            payload: Bytes::from_static(b"nal"),
        })
    }

    // @REQ-REC-001
    #[test]
    fn gop_ring_buffer_retains_five_second_precapture_and_enforces_packet_cap() {
        assert!(GopRingBuffer::new(0, 10).is_err());
        assert!(GopRingBuffer::new(1000, 0).is_err());

        let cam = CameraId::new("front").expect("valid");
        let mut ring = GopRingBuffer::new(5_000_000, 100).expect("valid");
        assert_eq!(ring.buffered_duration_us(), 0);

        // Leading non-keyframe is skipped by snapshot_packets
        ring.push(pkt(&cam, 0, false));
        assert!(ring.snapshot_packets().is_empty());

        // Push 2s GOPs at t=1,3,5,7,9 -> at t=10, retaining t=5..=10 covers 5s
        for t in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] {
            ring.push(pkt(&cam, t, t % 2 == 1));
        }
        assert!(ring.buffered_duration_us() >= 5_000_000);
        let snap = ring.snapshot_packets();
        assert!(snap[0].is_keyframe);
        assert_eq!(snap[0].pts_us, 5_000_000);

        // Small max_packets cap evicts oldest GOPs even if span < pre_capture_us
        let mut capped = GopRingBuffer::new(60_000_000, 3).expect("valid");
        capped.push(pkt(&cam, 1, true));
        capped.push(pkt(&cam, 2, false));
        assert_eq!(capped.packet_count(), 2);
        capped.push(pkt(&cam, 3, true));
        assert_eq!(capped.packet_count(), 3);
        capped.push(pkt(&cam, 4, false));
        assert_eq!(capped.packet_count(), 2);
    }
}
