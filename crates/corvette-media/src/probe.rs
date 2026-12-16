//! Pure-Rust H.264 SPS / SDP codec & resolution probing and RTP timestamp alignment.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;

use crate::{MediaCodec, MediaError};

/// Maximum permitted frame width or height in pixels (`16384x16384`).
pub const MAX_FRAME_DIMENSION: u32 = 16_384;
/// Default maximum compressed packet payload size (`8 MiB`).
pub const MAX_PACKET_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

/// Validated non-zero video frame dimensions bounded by [`MAX_FRAME_DIMENSION`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoDimensions {
    /// Frame width in pixels (`1..=16384`).
    pub width: u32,
    /// Frame height in pixels (`1..=16384`).
    pub height: u32,
}

impl VideoDimensions {
    /// Validates non-zero video dimensions within `[1, 16384]`.
    pub fn new(width: u32, height: u32) -> Result<Self, MediaError> {
        if width == 0 || height == 0 || width > MAX_FRAME_DIMENSION || height > MAX_FRAME_DIMENSION
        {
            return Err(MediaError::InvalidDimensions(format!(
                "{width}x{height} must be within 1..={MAX_FRAME_DIMENSION}"
            )));
        }
        Ok(Self { width, height })
    }
}

/// Probed video stream metadata extracted from SDP or elementary bitstreams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDescriptor {
    /// Video codec.
    pub codec: MediaCodec,
    /// Resolved frame dimensions, if present in SDP/SPS.
    pub dimensions: Option<VideoDimensions>,
    /// RTP clock rate in Hz (typically `90_000` for video).
    pub clock_rate: u32,
    /// Codec-specific extradata (e.g. SPS/PPS).
    pub extradata: Bytes,
}

/// Convert an unwrapped absolute media timestamp without accumulating rounding error.
pub fn ticks_to_us(ticks: i128, clock_rate: u32) -> Option<i64> {
    i64::try_from(
        ticks
            .checked_mul(1_000_000)?
            .checked_div(i128::from(clock_rate))?,
    )
    .ok()
}

/// Converts 32-bit RTP timestamps (with wraparound) into monotonic microsecond timestamps.
#[derive(Debug, Clone)]
pub struct TimestampAligner {
    clock_rate: u32,
    last_rtp: Option<u32>,
    accumulated_ticks: u64,
}

impl TimestampAligner {
    /// Creates an aligner for a given non-zero RTP `clock_rate` (Hz).
    pub fn new(clock_rate: u32) -> Result<Self, MediaError> {
        if clock_rate == 0 {
            return Err(MediaError::MalformedStream(
                "clock_rate must be > 0".to_owned(),
            ));
        }
        Ok(Self {
            clock_rate,
            last_rtp: None,
            accumulated_ticks: 0,
        })
    }

    /// Advances the aligner with the next 32-bit RTP timestamp and returns microseconds.
    pub fn next_pts_us(&mut self, rtp_ts: u32) -> i64 {
        match self.last_rtp {
            None => {
                self.last_rtp = Some(rtp_ts);
                0
            }
            Some(prev) => {
                let delta = rtp_ts.wrapping_sub(prev);
                self.last_rtp = Some(rtp_ts);
                self.accumulated_ticks = self.accumulated_ticks.saturating_add(u64::from(delta));
                ticks_to_us(i128::from(self.accumulated_ticks), self.clock_rate).unwrap_or(i64::MAX)
            }
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Result<u32, MediaError> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return Err(MediaError::MalformedStream(
                "truncated H.264 SPS".to_owned(),
            ));
        }
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Ok(u32::from((self.data[byte_idx] >> shift) & 1))
    }

    fn read_bits(&mut self, count: usize) -> Result<u32, MediaError> {
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) + self.read_bit()?;
        }
        Ok(val)
    }

    fn read_ue(&mut self) -> Result<u32, MediaError> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 30 {
                return Err(MediaError::MalformedStream(
                    "invalid Exp-Golomb code in SPS".to_owned(),
                ));
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(zeros)?;
        Ok(((1u32 << zeros) - 1).saturating_add(suffix))
    }

    fn skip_se(&mut self) -> Result<(), MediaError> {
        let _ = self.read_ue()?;
        Ok(())
    }
}

fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u8;
    for &byte in nal {
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0x00 { (zeros + 1).min(2) } else { 0 };
    }
    out
}

fn skip_one_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Result<(), MediaError> {
    let mut last = 8i32;
    let mut next = 8i32;
    for _ in 0..size {
        if next != 0 {
            let delta = i32::try_from(reader.read_ue()?).unwrap_or(0);
            let signed = if delta % 2 == 0 {
                -(delta / 2)
            } else {
                (delta + 1) / 2
            };
            next = (last + signed).rem_euclid(256);
        }
        last = if next == 0 { last } else { next };
    }
    Ok(())
}

fn skip_scaling_lists(
    reader: &mut BitReader<'_>,
    chroma_format_idc: u32,
) -> Result<(), MediaError> {
    let count = if chroma_format_idc != 3 { 8 } else { 12 };
    for idx in 0..count {
        if reader.read_bit()? == 1 {
            let size = if idx < 6 { 16 } else { 64 };
            skip_one_scaling_list(reader, size)?;
        }
    }
    Ok(())
}

fn skip_high_profile_chroma(
    reader: &mut BitReader<'_>,
    profile_idc: u32,
) -> Result<u32, MediaError> {
    if !matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138
    ) {
        return Ok(1);
    }
    let chroma_format_idc = reader.read_ue()?;
    if chroma_format_idc == 3 {
        let _ = reader.read_bit()?;
    }
    let _ = reader.read_ue()?;
    let _ = reader.read_ue()?;
    let _ = reader.read_bit()?;
    if reader.read_bit()? == 1 {
        skip_scaling_lists(reader, chroma_format_idc)?;
    }
    Ok(chroma_format_idc)
}

fn skip_pic_order_cnt(reader: &mut BitReader<'_>) -> Result<(), MediaError> {
    let pic_order_cnt_type = reader.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc = reader.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_flag = reader.read_bit()?;
        reader.skip_se()?;
        reader.skip_se()?;
        let num_ref = reader.read_ue()?;
        for _ in 0..num_ref {
            reader.skip_se()?;
        }
    }
    Ok(())
}

fn apply_frame_cropping(
    reader: &mut BitReader<'_>,
    chroma_format_idc: u32,
    frame_mbs_only_flag: u32,
    width: u32,
    height: u32,
) -> Result<(u32, u32), MediaError> {
    if reader.read_bit()? == 0 {
        return Ok((width, height));
    }
    let left = reader.read_ue()?;
    let right = reader.read_ue()?;
    let top = reader.read_ue()?;
    let bottom = reader.read_ue()?;
    let crop_unit_x = if chroma_format_idc == 0 { 1 } else { 2 };
    let crop_unit_y = crop_unit_x * (2 - frame_mbs_only_flag);
    Ok((
        width.saturating_sub((left + right).saturating_mul(crop_unit_x)),
        height.saturating_sub((top + bottom).saturating_mul(crop_unit_y)),
    ))
}

/// Probes pixel dimensions from a raw H.264 SPS NAL unit (without Annex-B start code).
pub fn probe_h264_sps(sps_nal: &[u8]) -> Result<VideoDimensions, MediaError> {
    let (&header, body) = sps_nal.split_first().ok_or_else(|| {
        MediaError::MalformedStream("expected H.264 SPS NAL unit (type 7)".to_owned())
    })?;
    if (header & 0x1F) != 7 {
        return Err(MediaError::MalformedStream(
            "expected H.264 SPS NAL unit (type 7)".to_owned(),
        ));
    }
    let rbsp = unescape_rbsp(body);
    let mut reader = BitReader::new(&rbsp);

    let profile_idc = reader.read_bits(8)?;
    let _constraint_and_reserved = reader.read_bits(8)?;
    let _level_idc = reader.read_bits(8)?;
    let _seq_param_set_id = reader.read_ue()?;

    let chroma_format_idc = skip_high_profile_chroma(&mut reader, profile_idc)?;
    let _log2_max_frame_num_minus4 = reader.read_ue()?;
    skip_pic_order_cnt(&mut reader)?;

    let _max_num_ref_frames = reader.read_ue()?;
    let _gaps = reader.read_bit()?;
    let pic_width_in_mbs_minus1 = reader.read_ue()?;
    let pic_height_in_map_units_minus1 = reader.read_ue()?;
    let frame_mbs_only_flag = reader.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive = reader.read_bit()?;
    }
    let _direct_8x8 = reader.read_bit()?;

    let raw_w = (pic_width_in_mbs_minus1 + 1).saturating_mul(16);
    let raw_h = (pic_height_in_map_units_minus1 + 1)
        .saturating_mul(2 - frame_mbs_only_flag)
        .saturating_mul(16);

    let (width, height) = apply_frame_cropping(
        &mut reader,
        chroma_format_idc,
        frame_mbs_only_flag,
        raw_w,
        raw_h,
    )?;

    VideoDimensions::new(width, height)
}

/// Probes video codec, clock rate, and dimensions from an RTSP SDP description.
pub fn probe_sdp_video_track(sdp: &str) -> Result<StreamDescriptor, MediaError> {
    let mut in_video = false;
    let mut codec = None;
    let mut clock_rate = 90_000u32;
    let mut dimensions = None;
    let mut extradata = Bytes::new();

    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        if line.starts_with("m=") {
            in_video = line.starts_with("m=video ");
            continue;
        }
        if !in_video {
            continue;
        }
        if let Some(rtpmap) = line.strip_prefix("a=rtpmap:")
            && let Some((c, rate)) = parse_rtpmap(rtpmap)
        {
            codec = Some(c);
            clock_rate = rate;
        } else if let Some(fmtp) = line.strip_prefix("a=fmtp:")
            && let Some((dims, extra)) = parse_sprop_sps(fmtp)?
        {
            dimensions = Some(dims);
            extradata = extra;
        } else if dimensions.is_none()
            && let Some(framesize) = line.strip_prefix("a=framesize:")
        {
            dimensions = Some(parse_framesize(framesize)?);
        }
    }

    let codec = codec.ok_or_else(|| {
        MediaError::MalformedStream("SDP missing H.264/H.265 video track".to_owned())
    })?;
    Ok(StreamDescriptor {
        codec,
        dimensions,
        clock_rate,
        extradata,
    })
}

fn parse_rtpmap(rtpmap: &str) -> Option<(MediaCodec, u32)> {
    let encoding = rtpmap.split_whitespace().nth(1)?;
    let (name, rate_str) = encoding.split_once('/')?;
    let rate = rate_str.parse::<u32>().ok()?;
    let codec = match name.to_ascii_uppercase().as_str() {
        "H264" => MediaCodec::H264,
        "H265" | "HEVC" => MediaCodec::H265,
        _ => return None,
    };
    Some((codec, rate))
}

fn parse_sprop_sps(fmtp: &str) -> Result<Option<(VideoDimensions, Bytes)>, MediaError> {
    let Some(idx) = fmtp.find("sprop-parameter-sets=") else {
        return Ok(None);
    };
    let rest = &fmtp[idx + "sprop-parameter-sets=".len()..];
    let list = rest.split([';', ' ']).next().unwrap_or("");
    let sps_b64 = list.split(',').next().unwrap_or("");
    if sps_b64.is_empty() {
        return Ok(None);
    }
    let sps = STANDARD
        .decode(sps_b64)
        .map_err(|e| MediaError::MalformedStream(format!("invalid base64 SPS: {e}")))?;
    let dims = probe_h264_sps(&sps)?;
    Ok(Some((dims, Bytes::from(sps))))
}

fn parse_framesize(framesize: &str) -> Result<VideoDimensions, MediaError> {
    let dims_str = framesize
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| MediaError::MalformedStream("invalid a=framesize line".to_owned()))?;
    let (w_str, h_str) = dims_str
        .split_once('-')
        .ok_or_else(|| MediaError::MalformedStream("invalid a=framesize dimensions".to_owned()))?;
    let w = w_str
        .parse::<u32>()
        .map_err(|_| MediaError::MalformedStream("invalid framesize width".to_owned()))?;
    let h = h_str
        .parse::<u32>()
        .map_err(|_| MediaError::MalformedStream("invalid framesize height".to_owned()))?;
    VideoDimensions::new(w, h)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    // 1920x1080 High-profile H.264 SPS (with bottom crop offset of 4 => 1088 - 8 = 1080)
    const SPS_1080P: &[u8] = &[
        0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27, 0xE5, 0xC0, 0x44, 0x00, 0x00,
        0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x60, 0xC6, 0x58,
    ];

    // 640x480 Baseline H.264 SPS
    const SPS_480P: &[u8] = &[0x67, 0x42, 0xC0, 0x1E, 0xF4, 0x05, 0x01, 0xE8, 0x80];

    // @REQ-ING-004
    #[test]
    fn probes_h264_sps_dimensions_and_rejects_invalid_bounds() {
        assert_eq!(
            probe_h264_sps(SPS_1080P).expect("1080p"),
            VideoDimensions::new(1920, 1080).expect("valid")
        );
        assert_eq!(
            probe_h264_sps(SPS_480P).expect("480p"),
            VideoDimensions::new(640, 480).expect("valid")
        );

        assert!(VideoDimensions::new(0, 480).is_err());
        assert!(VideoDimensions::new(640, 0).is_err());
        assert!(VideoDimensions::new(MAX_FRAME_DIMENSION, MAX_FRAME_DIMENSION).is_ok());
        assert!(VideoDimensions::new(MAX_FRAME_DIMENSION + 1, 1080).is_err());
        assert!(VideoDimensions::new(1920, MAX_FRAME_DIMENSION + 1).is_err());

        assert!(probe_h264_sps(&[]).is_err());
        assert!(probe_h264_sps(&[0x68, 0x00, 0x00, 0x00]).is_err());
        let mut wrong_nal = SPS_480P.to_vec();
        wrong_nal[0] = 0x68;
        assert!(probe_h264_sps(&wrong_nal).is_err());
        assert!(probe_h264_sps(&[0x67, 0x64, 0x00]).is_err());
        assert_eq!(MAX_PACKET_PAYLOAD_BYTES, 8_388_608);

        // Build exact synthetic High-profile (100) SPS with scaling list + poc_type=1 (320x240)
        let mut bits = String::new();
        let ue = |v: u32| -> String {
            let n = v + 1;
            let b = format!("{n:b}");
            format!("{}{b}", "0".repeat(b.len() - 1))
        };
        bits.push_str(&ue(0)); // sps_id = 0
        bits.push_str(&ue(1)); // chroma_format_idc = 1
        bits.push_str(&ue(0)); // bit_depth_luma_minus8
        bits.push_str(&ue(0)); // bit_depth_chroma_minus8
        bits.push('0'); // qpprime_y_zero_transform_bypass_flag
        bits.push('1'); // seq_scaling_matrix_present_flag = 1
        // 8 scaling lists: first list present with 16 zero-deltas (delta=0 -> ue(0)="1", next=8), rest 0
        bits.push('1');
        for _ in 0..16 {
            bits.push_str(&ue(0));
        }
        for _ in 1..8 {
            bits.push('0');
        }
        bits.push_str(&ue(0)); // log2_max_frame_num_minus4
        bits.push_str(&ue(1)); // pic_order_cnt_type = 1
        bits.push('0'); // delta_pic_order_always_zero_flag
        bits.push_str(&ue(0)); // offset_for_non_ref_pic
        bits.push_str(&ue(0)); // offset_for_top_to_bottom_field
        bits.push_str(&ue(1)); // num_ref_frames_in_pic_order_cnt_cycle = 1
        bits.push_str(&ue(0)); // offset_for_ref_frame[0]
        bits.push_str(&ue(1)); // max_num_ref_frames
        bits.push('0'); // gaps_in_frame_num_value_allowed_flag
        bits.push_str(&ue(19)); // pic_width_in_mbs_minus1 = 19 -> 320
        bits.push_str(&ue(14)); // pic_height_in_map_units_minus1 = 14 -> 240
        bits.push('1'); // frame_mbs_only_flag = 1
        bits.push('0'); // direct_8x8_inference_flag
        bits.push('0'); // frame_cropping_flag
        bits.push('1'); // rbsp stop bit
        while !bits.len().is_multiple_of(8) {
            bits.push('0');
        }
        let mut sps_bytes = vec![0x67, 100, 0x00, 0x1E];
        for chunk in bits.as_bytes().chunks(8) {
            let s = std::str::from_utf8(chunk).expect("ascii");
            sps_bytes.push(u8::from_str_radix(s, 2).expect("binary"));
        }
        assert_eq!(
            probe_h264_sps(&sps_bytes).expect("high scaling sps"),
            VideoDimensions::new(320, 240).expect("valid")
        );
    }

    fn pack_bits(bits: &str) -> Vec<u8> {
        let mut padded = bits.to_owned();
        while !padded.len().is_multiple_of(8) {
            padded.push('0');
        }
        padded
            .as_bytes()
            .chunks(8)
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).expect("ascii"), 2).expect("bin"))
            .collect()
    }

    fn encode_ue(v: u32) -> String {
        let n = v + 1;
        let b = format!("{n:b}");
        format!("{}{b}", "0".repeat(b.len() - 1))
    }

    // @REQ-ING-004
    #[test]
    fn tests_bitreader_rbsp_scaling_lists_and_interlaced_cropping_boundaries() {
        // read_ue: 30 leading zeros succeeds; 31 leading zeros errors
        let mut r30 = BitReader::new(&[0, 0, 0, 0x02, 0, 0, 0, 0]);
        assert_eq!(r30.read_ue().expect("30 zeros"), (1u32 << 30) - 1);
        let mut r31 = BitReader::new(&[0, 0, 0, 0x01, 0, 0, 0, 0]);
        assert!(r31.read_ue().is_err());

        // unescape_rbsp edge cases
        assert_eq!(
            unescape_rbsp(&[0x00, 0x00, 0x03, 0x01]),
            vec![0x00, 0x00, 0x01]
        );
        assert_eq!(unescape_rbsp(&[0x00, 0x03, 0x01]), vec![0x00, 0x03, 0x01]);
        assert_eq!(
            unescape_rbsp(&[0x00, 0x00, 0x00, 0x03, 0x00]),
            vec![0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(unescape_rbsp(&[0x00, 0x00, 0x04]), vec![0x00, 0x00, 0x04]);

        // skip_one_scaling_list: odd & even deltas with wrap-around to 0
        let seq1 = format!("{}{}{}1", encode_ue(3), encode_ue(18), encode_ue(2));
        let b1 = pack_bits(&seq1);
        let mut r1 = BitReader::new(&b1);
        skip_one_scaling_list(&mut r1, 16).expect("seq1");
        assert_eq!(r1.read_bit().expect("sentinel 1"), 1);

        let seq2 = format!("{}{}1", encode_ue(18), encode_ue(1));
        let b2 = pack_bits(&seq2);
        let mut r2 = BitReader::new(&b2);
        skip_one_scaling_list(&mut r2, 16).expect("seq2");
        assert_eq!(r2.read_bit().expect("sentinel 2"), 1);

        // skip_scaling_lists: index 6 uses size 64 (not 16)
        let mut sl_bits = "0000001".to_owned(); // flags 0..=5 are 0, flag 6 is 1
        for _ in 0..20 {
            sl_bits.push_str(&encode_ue(0));
        }
        sl_bits.push_str(&encode_ue(16)); // signed = -8 -> next = 0 after 21st entry (> 16)
        sl_bits.push('0'); // flag 7 is 0
        sl_bits.push('1'); // sentinel
        let b3 = pack_bits(&sl_bits);
        let mut r3 = BitReader::new(&b3);
        skip_scaling_lists(&mut r3, 1).expect("scaling lists");
        assert_eq!(r3.read_bit().expect("sentinel 3"), 1);

        // apply_frame_cropping: interlaced (frame_mbs_only_flag = 0) -> crop_unit_y = 4
        let crop_bits = format!(
            "1{}{}{}{}",
            encode_ue(2),
            encode_ue(4),
            encode_ue(1),
            encode_ue(3)
        );
        let b4 = pack_bits(&crop_bits);
        let mut r4 = BitReader::new(&b4);
        assert_eq!(
            apply_frame_cropping(&mut r4, 1, 0, 1920, 1088).expect("crop"),
            (1908, 1072)
        );
    }

    // @REQ-ING-004
    #[test]
    fn probes_sdp_video_track_and_aligns_wrapping_rtp_timestamps() {
        let sps_b64 = STANDARD.encode(SPS_1080P);
        let sdp = format!(
            "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets={sps_b64},aO48sA==\r\n"
        );
        let desc = probe_sdp_video_track(&sdp).expect("valid sdp");
        assert_eq!(desc.codec, MediaCodec::H264);
        assert_eq!(desc.clock_rate, 90_000);
        assert_eq!(
            desc.dimensions,
            Some(VideoDimensions::new(1920, 1080).expect("valid"))
        );

        let hevc_sdp = "v=0\nm=audio 0 RTP/AVP 0\nm=video 0 RTP/AVP 97\na=rtpmap:97 H265/90000\na=framesize:97 3840-2160\n";
        let hevc = probe_sdp_video_track(hevc_sdp).expect("valid hevc sdp");
        assert_eq!(hevc.codec, MediaCodec::H265);
        assert_eq!(
            hevc.dimensions,
            Some(VideoDimensions::new(3840, 2160).expect("valid"))
        );

        assert!(probe_sdp_video_track("v=0\nm=audio 0 RTP/AVP 0\n").is_err());
        assert!(TimestampAligner::new(0).is_err());

        let mut aligner = TimestampAligner::new(90_000).expect("valid");
        assert_eq!(aligner.next_pts_us(u32::MAX - 899), 0);
        // +9000 ticks across u32 wraparound at 90kHz = 100_000 us
        assert_eq!(aligner.next_pts_us(8100), 100_000);
    }
}
