//! In-process, single-threaded CPU decoder for one ordered, length-prefixed RTSP video track.
use crate::{
    EncodedPacket, MAX_PACKET_PAYLOAD_BYTES, MediaCodec, MediaError, VideoDimensions, VideoStream,
};
use bytes::Buf;
use corvette_domain::CameraId;
use rust_h264::{
    decoder::Decoder as Avc,
    nal::{self, NalUnitType},
};
use rust_h265::{Decoder as Hevc, PixelData};
use std::sync::Arc;

/// Owned tightly packed, 8-bit visible luma. Generation identity is local to a decoder session.
#[derive(Debug)]
pub struct Luma {
    pub camera_id: CameraId,
    pub generation: Arc<()>,
    pub start_unix_us: i64,
    pub pts_us: i64,
    pub stride: usize,
    pub height: usize,
    pub y: Vec<u8>,
}

/// The decoder's original owned planes. Only 8-bit 4:2:0 supplies U and V.
/// Other supported luma formats remain usable for motion and replay.
pub struct Picture {
    pub luma: Luma,
    pub chroma: Option<[Vec<u8>; 2]>,
}
struct Planes {
    dimensions: VideoDimensions,
    y: Vec<u8>,
    chroma: Option<[Vec<u8>; 2]>,
}

#[derive(Default)]
pub struct CpuDecoder(Option<Session>);
struct Session {
    video: Arc<VideoStream>,
    generation: Arc<()>,
    backend: Backend,
}
enum Backend {
    Avc(Box<Avc>),
    Hevc(Box<Hevc>),
}

fn invalid() -> MediaError {
    MediaError::MalformedStream("invalid or unsupported CPU video frame".into())
}

impl CpuDecoder {
    /// Never retain references from failed or incomplete pictures. A new parameter
    /// object is also the discontinuity marker on an RTP gap or format change.
    pub fn push(&mut self, packet: &EncodedPacket) -> Result<Option<Luma>, MediaError> {
        Ok(self.push_picture(packet)?.map(|p| p.luma))
    }

    /// Like `push`, but transfer the chroma planes to a colour consumer too.
    pub fn push_picture(&mut self, packet: &EncodedPacket) -> Result<Option<Picture>, MediaError> {
        let previous = self.0.take();
        let video = packet.video.as_ref().ok_or_else(invalid)?;
        let mut session = match previous.filter(|s| Arc::ptr_eq(&s.video, video)) {
            Some(s) => s,
            None if packet.is_keyframe => Session {
                video: video.clone(),
                generation: Arc::new(()),
                backend: Backend::open(video).ok_or_else(invalid)?,
            },
            None => return Ok(None),
        };
        let Planes {
            dimensions,
            y,
            chroma,
        } = session
            .backend
            .picture(&packet.payload)
            .ok_or_else(invalid)?;
        let stride = dimensions.width as usize;
        let height = dimensions.height as usize;
        if Some(dimensions) != video.descriptor.dimensions
            || stride.checked_mul(height) != Some(y.len())
        {
            return Err(invalid());
        }
        let frame = Luma {
            camera_id: packet.camera_id.clone(),
            generation: session.generation.clone(),
            start_unix_us: video.start_unix_us,
            pts_us: packet.pts_us,
            stride,
            height,
            y,
        };
        self.0 = Some(session);
        Ok(Some(Picture {
            luma: frame,
            chroma,
        }))
    }
}

impl Backend {
    fn open(video: &VideoStream) -> Option<Self> {
        let desc = &video.descriptor;
        let VideoDimensions {
            width: 1..=4096,
            height: 1..=2304,
        } = desc.dimensions?
        else {
            return None;
        };
        let data = &desc.extradata;
        if !matches!(data.len(), 1..=262_144) {
            return None;
        }
        match desc.codec {
            MediaCodec::H264 => avc(data).map(Self::Avc),
            MediaCodec::H265 => hevc(data).map(Self::Hevc),
            _ => None,
        }
    }

    fn picture(&mut self, payload: &[u8]) -> Option<Planes> {
        validate_units(payload)?;
        let (w, h, y, chroma) = match self {
            Self::Avc(d) => {
                for unit in nal::parse_avcc(payload, 4) {
                    if matches!(
                        unit.nal_unit_type,
                        NalUnitType::Slice | NalUnitType::SliceIdr
                    ) {
                        d.decode_nal(&unit).ok()?.is_none().then_some(())?;
                    }
                }
                let f = d.flush()?;
                let chroma = matches!(f.chroma_format, rust_h264::decoder::ChromaFormat::Yuv420)
                    .then_some([f.u, f.v]);
                (f.width, f.height, f.y, chroma)
            }
            Self::Hevc(d) => {
                for unit in rust_h265::parse_hvcc(payload, 4) {
                    if unit.nal_unit_type.is_vcl() {
                        d.decode_nal(&unit).ok()?.is_none().then_some(())?;
                    }
                }
                let f = d.flush()?;
                let PixelData::U8(y) = f.y else { return None };
                let chroma = match (f.chroma_format_idc, f.u, f.v) {
                    (1, PixelData::U8(u), PixelData::U8(v)) => Some([u, v]),
                    _ => None,
                };
                (f.width, f.height, y, chroma)
            }
        };
        Some(Planes {
            dimensions: VideoDimensions::new(w, h).ok()?,
            y,
            chroma,
        })
    }
}

// Only the negotiated parameter sets may configure the decoders. Reject oversized
// coded frames even when a crop or the container advertises a tiny display size.
fn avc(data: &[u8]) -> Option<Box<Avc>> {
    let config = nal::parse_avcc_config(data).ok()?;
    let [sps] = config.sps_nals.as_slice() else {
        return None;
    };
    let [pps] = config.pps_nals.as_slice() else {
        return None;
    };
    let (4, NalUnitType::Pps) = (config.length_size, pps.nal_unit_type) else {
        return None;
    };
    let s = nal::parse_sps_info(sps).ok()?;
    if !matches!(
        (
            s.coded_width,
            s.coded_height,
            s.progressive,
            s.bit_depth_luma,
            s.reference_frames
        ),
        (1..=4096, 1..=2304, true, 8, 0..=16)
    ) {
        return None;
    }
    let mut decoder = Box::new(Avc::new());
    decoder.decode_nal(sps).ok()?;
    decoder.decode_nal(pps).ok()?;
    Some(decoder)
}

fn hevc(data: &[u8]) -> Option<Box<Hevc>> {
    let (header, mut arrays) = data.split_first_chunk::<23>()?;
    let mut decoder = Box::new(Hevc::with_limits(rust_h265::DecodeLimits {
        max_picture_pixels: 9_437_184,
        max_picture_memory_bytes: 134_217_728,
    }));
    // Retina's hvcC has exactly one complete VPS, SPS and PPS, in order.
    let (1, 3, 3) = (header[0], header[21] & 3, header[22]) else {
        return None;
    };
    use rust_h265::NalUnitType::{Pps, Sps, Vps};
    for (header, expected) in [(0xa0, Vps), (0xa1, Sps), (0xa2, Pps)] {
        arrays = arrays.strip_prefix(&[header, 0, 1])?;
        let len = arrays.try_get_u16().ok()?;
        let unit = rust_h265::parse_nal(arrays.split_off(..usize::from(len))?)?;
        if unit.nal_unit_type != expected {
            return None;
        }
        decoder.decode_nal(&unit).ok()?;
    }
    arrays.is_empty().then_some(decoder)
}

// Both codec parsers accept truncated trailing NALs. Require a complete sample
// and cap the number of small NALs before their parsers allocate a vector.
fn validate_units(mut data: &[u8]) -> Option<()> {
    if !(1..=MAX_PACKET_PAYLOAD_BYTES).contains(&data.len()) {
        return None;
    }
    for _ in 0..256 {
        let size = data.try_get_u32().ok()?;
        data.split_off(..usize::try_from(std::num::NonZeroU32::new(size)?.get()).ok()?)?;
        if data.is_empty() {
            return Some(());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{MAX_PACKET_PAYLOAD_BYTES, hevc, validate_units};

    // @REQ-SEC-009 @REQ-ING-003
    #[test]
    fn reject_partial_or_oversized_access_units_before_parsing() {
        let unit = [0, 0, 0, 1, 0x65];
        assert!(validate_units(&unit.repeat(256)).is_some());
        assert!(validate_units(&unit.repeat(257)).is_none());
        for bytes in [&[][..], &[0, 0, 0, 0], &[0, 0, 0], &[0, 0, 0, 2, 1]] {
            assert!(validate_units(bytes).is_none());
        }
        let mut bytes = vec![0; MAX_PACKET_PAYLOAD_BYTES];
        bytes[..4].copy_from_slice(&((MAX_PACKET_PAYLOAD_BYTES - 4) as u32).to_be_bytes());
        assert!(validate_units(&bytes).is_some());
        bytes.extend_from_slice(&unit);
        assert!(validate_units(&bytes).is_none());
    }

    // @REQ-SEC-009
    #[test]
    fn hevc_configuration_is_not_a_picture_channel() {
        let mut config = vec![1; 23];
        config[21] = 3;
        config[22] = 3;
        // A prefix SEI passed off as a VPS.
        config.extend_from_slice(&[160, 0, 1, 0, 3, 78, 1, 128]);
        for len in 0..=config.len() {
            assert!(hevc(&config[..len]).is_none());
        }
        config[22] = 0;
        assert!(hevc(&config[..23]).is_none());
    }
}
