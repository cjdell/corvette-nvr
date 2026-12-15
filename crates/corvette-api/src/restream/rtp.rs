//! RFC 6184 and 7798. Keep the MP4 sample intact; only headers are generated.
use super::transport::Transport;
use corvette_media::{EncodedPacket, MediaCodec, fmp4::ticks};
use std::io::{self, ErrorKind::InvalidData};
use tokio::net::tcp::OwnedWriteHalf;

const PAYLOAD: usize = 1200;

struct Nal<'a> {
    bytes: &'a [u8],
    remaining: &'a [u8],
}
fn next_nal(sample: &[u8]) -> io::Result<Nal<'_>> {
    let (len, tail) = sample.split_first_chunk::<4>().ok_or(InvalidData)?;
    let (nal, rest) = tail
        .split_at_checked(u32::from_be_bytes(*len) as usize)
        .ok_or(InvalidData)?;
    if nal.is_empty() {
        return Err(InvalidData.into());
    }
    Ok(Nal {
        bytes: nal,
        remaining: rest,
    })
}

struct Fragments<'a> {
    prefix: Vec<u8>,
    data: std::slice::Chunks<'a, u8>,
}
impl<'a> Fragments<'a> {
    fn new(codec: MediaCodec, nal: &'a [u8]) -> io::Result<Self> {
        if nal.len() <= PAYLOAD {
            return Ok(Self {
                prefix: Vec::new(),
                data: nal.chunks(PAYLOAD),
            });
        }
        let (prefix, body) = match codec {
            MediaCodec::H264 => (vec![(nal[0] & 0xe0) | 28, (nal[0] & 31) | 0x80], &nal[1..]),
            MediaCodec::H265 => (
                vec![
                    (nal[0] & 0x81) | (49 << 1),
                    nal[1],
                    ((nal[0] >> 1) & 63) | 0x80,
                ],
                &nal[2..],
            ),
            _ => return Err(InvalidData.into()),
        };
        Ok(Self {
            data: body.chunks(PAYLOAD - prefix.len()),
            prefix,
        })
    }
}

pub(super) struct Sender {
    transport: Transport,
    seq: u16,
    offset: u32,
    ssrc: u32,
}
impl Sender {
    pub fn new(transport: Transport) -> io::Result<Self> {
        let random = getrandom::u64().map_err(io::Error::other)?;
        Ok(Self {
            transport,
            seq: getrandom::u32().map_err(io::Error::other)? as u16,
            offset: random as u32,
            ssrc: (random >> 32) as u32,
        })
    }
    pub async fn send(
        &mut self,
        out: &mut OwnedWriteHalf,
        frame: &EncodedPacket,
    ) -> io::Result<()> {
        let ts = self.offset.wrapping_add(ticks(frame.pts_us, 90_000) as u32);
        let mut sample = &frame.payload[..];
        let mut header = Vec::with_capacity(19);
        while !sample.is_empty() {
            let nal = next_nal(sample)?;
            sample = nal.remaining;
            let mut parts = Fragments::new(frame.codec, nal.bytes)?;
            while let Some(payload) = parts.data.next() {
                let last = parts.data.len() == 0;
                let fu = &mut parts.prefix;
                if last && let Some(flags) = fu.last_mut() {
                    *flags |= 0x40;
                }
                header.clear();
                self.transport
                    .interleave(&mut header, 12 + fu.len() + payload.len());
                header.extend([128, if last && sample.is_empty() { 224 } else { 96 }]);
                header.extend(self.seq.to_be_bytes());
                header.extend(ts.to_be_bytes());
                header.extend(self.ssrc.to_be_bytes());
                header.extend_from_slice(fu);
                self.transport.write(out, &header, payload).await?;
                self.seq = self.seq.wrapping_add(1);
                if let Some(flags) = parts.prefix.last_mut() {
                    *flags &= 0x7f;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use corvette_domain::{CameraId, StreamRole};
    use tokio::{
        io::AsyncReadExt,
        net::{TcpListener, TcpStream},
    };
    // @REQ-STR-005
    #[test]
    fn reject_truncated_empty_or_oversized_unit_before_slicing() {
        for sample in [&[0, 0, 0][..], &[0, 0, 0, 0], &[0, 0, 0, 2, 1]] {
            assert!(next_nal(sample).is_err());
        }
    }

    // @REQ-STR-005
    #[test]
    fn exactly_one_mtu_keeps_original_nal_header() {
        for codec in [MediaCodec::H264, MediaCodec::H265] {
            let sample = [0x65; 1201];
            let whole = Fragments::new(codec, &sample[..1200]).expect("single NAL");
            assert!(whole.prefix.is_empty());
            assert_eq!(whole.data.collect::<Vec<_>>(), [&sample[..1200]]);
            let split = Fragments::new(codec, &sample).expect("fragmented");
            assert_eq!(split.data.len(), 2);
            assert_eq!(
                split.data.clone().next().expect("first").len() + split.prefix.len(),
                1200
            );
        }
    }
    async fn fragment(codec: MediaCodec, nal_header: &[u8], prefix: &[u8], nal_type: u8) {
        let socket = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let mut peer = TcpStream::connect(socket.local_addr().expect("addr"))
            .await
            .expect("connect");
        let (_, mut out) = socket.accept().await.expect("accept").0.into_split();
        let mut sender = Sender {
            transport: Transport::Interleaved(6),
            seq: 65534,
            ssrc: 99,
            offset: u32::MAX,
        };
        let body: Vec<_> = (0..2800).map(|x| x as u8).collect();
        let mut sample = vec![0, 0, 0, 2, 9, 10];
        sample.extend(((nal_header.len() + body.len()) as u32).to_be_bytes());
        sample.extend(nal_header);
        sample.extend(&body);
        let frame = EncodedPacket {
            camera_id: CameraId::new("a").expect("id"),
            role: StreamRole::Live,
            video: None,
            codec,
            pts_us: 33_366,
            dts_us: 33_366,
            is_keyframe: true,
            payload: sample.into(),
        };
        sender.send(&mut out, &frame).await.expect("send frame");
        let mut rebuilt = Vec::new();
        for (idx, seq) in [65534, 65535, 0, 1].into_iter().enumerate() {
            assert_eq!(peer.read_u16().await.expect("channel"), 0x2406);
            let len = peer.read_u16().await.expect("length");
            assert!(len <= 1212);
            assert_eq!(
                peer.read_u16().await.expect("marker"),
                if idx == 3 { 0x80e0 } else { 0x8060 }
            );
            assert_eq!(peer.read_u16().await.expect("sequence"), seq);
            assert_eq!(peer.read_u32().await.expect("timestamp"), 3002);
            assert_eq!(peer.read_u32().await.expect("ssrc"), 99);
            let mut payload = vec![0; usize::from(len) - 12];
            peer.read_exact(&mut payload).await.expect("payload");
            if idx == 0 {
                assert_eq!(payload, [9, 10]);
                continue;
            }
            assert!(payload.starts_with(prefix));
            assert_eq!(payload[prefix.len()], nal_type | [0, 128, 0, 64][idx]);
            rebuilt.extend_from_slice(&payload[prefix.len() + 1..]);
        }
        assert_eq!(rebuilt, body);
    }
    // @REQ-STR-005
    #[tokio::test]
    async fn fragmented_slices_preserve_bytes_marker_and_wraparound() {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            fragment(MediaCodec::H264, &[0x65], &[0x7c], 5).await;
            fragment(MediaCodec::H265, &[0x27, 0x11], &[0x63, 0x11], 19).await;
        })
        .await
        .expect("bounded output");
    }
}
