//! Pure-Rust ISO-BMFF / fragmented MP4 (`ftyp`/`moov`, `moof`/`mdat`) segment writer.

use bytes::{BufMut, Bytes, BytesMut};

use crate::{MediaCodec, MediaError, VideoDimensions};

/// Single media sample written into an fMP4 `moof`+`mdat` fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentSample {
    /// Sample duration in track `timescale` units.
    pub duration: u32,
    /// Whether this sample is a sync/keyframe (`IDR`).
    pub is_keyframe: bool,
    /// Compressed sample payload bytes.
    pub payload: Bytes,
}

pub fn ticks(us: i64, timescale: u32) -> u64 {
    // Round absolute timestamps before subtracting; 33,366 us at 90 kHz is 3003 ticks.
    let scaled = u128::from(us as u64) * u128::from(timescale);
    u64::try_from((scaled + 500_000) / 1_000_000).unwrap_or(u64::MAX)
}

pub fn sample_duration(from: i64, to: i64, timescale: u32) -> u32 {
    u32::try_from(ticks(to, timescale).saturating_sub(ticks(from, timescale)))
        .unwrap_or(u32::MAX)
        .max(1)
}

/// Builds a valid ISO-BMFF fMP4 initialisation segment (`ftyp` + `moov`).
pub fn build_init_segment(
    track_id: u32,
    codec: MediaCodec,
    dims: VideoDimensions,
    timescale: u32,
    extradata: &[u8],
) -> Result<Bytes, MediaError> {
    init_segment(track_id, codec, dims, timescale, extradata, None)
}

#[derive(Debug)]
pub(crate) struct Aac {
    pub timescale: u32,
    pub frame_ticks: u32,
    pub entry: Vec<u8>,
}

pub(crate) fn init_segment(
    track_id: u32,
    codec: MediaCodec,
    dims: VideoDimensions,
    timescale: u32,
    extradata: &[u8],
    audio: Option<&Aac>,
) -> Result<Bytes, MediaError> {
    if track_id == 0 || timescale == 0 {
        return Err(MediaError::MalformedStream(
            "track_id and timescale must be > 0".to_owned(),
        ));
    }
    let mut out = BytesMut::new();
    write_ftyp(&mut out);
    let last_id = if audio.is_some() { 2 } else { track_id };
    let next_id = last_id
        .checked_add(1)
        .ok_or_else(|| MediaError::MalformedStream("invalid track ID".to_owned()))?;
    write_box(&mut out, b"moov", |buf| {
        write_mvhd(buf, timescale, next_id);
        write_trak(buf, track_id, codec, dims, timescale, extradata);
        if let Some(a) = audio {
            write_trak(
                buf,
                2,
                MediaCodec::Aac,
                VideoDimensions {
                    width: 0,
                    height: 0,
                },
                a.timescale,
                &a.entry,
            );
        }
        write_box(buf, b"mvex", |b| {
            write_trex(b, track_id);
            if audio.is_some() {
                write_trex(b, 2);
            }
        });
    });
    Ok(out.freeze())
}

/// Builds a valid ISO-BMFF media fragment (`moof` + `mdat`) for `samples`.
pub fn build_media_fragment(
    sequence_number: u32,
    track_id: u32,
    base_decode_time: u64,
    samples: &[FragmentSample],
) -> Result<Bytes, MediaError> {
    fragment(
        sequence_number,
        &[single_run(track_id, base_decode_time, samples)?],
    )
}

/// `moof` and `mdat` header only. Write each original sample in order after it
/// to avoid allocating a second segment-sized buffer at recording rotation.
pub fn media_fragment_header(
    sequence_number: u32,
    track_id: u32,
    base_decode_time: u64,
    samples: &[FragmentSample],
) -> Result<Bytes, MediaError> {
    let run = single_run(track_id, base_decode_time, samples)?;
    let (header, _) = fragment_header(sequence_number, &[run])?;
    Ok(header.freeze())
}

fn single_run(
    track_id: u32,
    base_decode_time: u64,
    samples: &[FragmentSample],
) -> Result<Run<'_>, MediaError> {
    if track_id == 0 {
        return Err(MediaError::MalformedStream(
            "track_id must be > 0".to_owned(),
        ));
    }
    if samples.is_empty() {
        return Err(MediaError::MalformedStream(
            "media fragment requires at least one sample".to_owned(),
        ));
    }

    Ok(Run {
        track_id,
        base_decode_time,
        samples,
    })
}

pub(crate) struct Run<'a> {
    pub track_id: u32,
    pub base_decode_time: u64,
    pub samples: &'a [FragmentSample],
}

pub(crate) fn fragment(number: u32, runs: &[Run<'_>]) -> Result<Bytes, MediaError> {
    let (mut out, length) = fragment_header(number, runs)?;
    out.reserve(length);
    for sample in runs.iter().flat_map(|run| run.samples) {
        out.extend_from_slice(&sample.payload);
    }
    Ok(out.freeze())
}

/// All offsets refer to the beginning of this moof. Save each patch site at
/// write time rather than searching arbitrary sample fields for a FourCC.
fn fragment_header(number: u32, runs: &[Run<'_>]) -> Result<(BytesMut, usize), MediaError> {
    let mut out = BytesMut::new();
    let mut patches = Vec::with_capacity(runs.len());
    write_box(&mut out, b"moof", |buf| {
        write_full_box(buf, b"mfhd", 0, 0, |b| b.put_u32(number));
        for run in runs {
            patches.push(write_traf(buf, run));
        }
    });
    let mut length = 0_usize;
    for (run, patch) in runs.iter().zip(patches) {
        let offset = out
            .len()
            .checked_add(8)
            .and_then(|start| start.checked_add(length))
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| MediaError::MalformedStream("offset too large".into()))?;
        (&mut out[patch..]).put_i32(offset);
        for sample in run.samples {
            length = length
                .checked_add(sample.payload.len())
                .ok_or_else(|| MediaError::MalformedStream("payload overflow".into()))?;
        }
    }
    let total = u32::try_from(length)
        .ok()
        .and_then(|n| n.checked_add(8))
        .ok_or_else(|| MediaError::MalformedStream("mdat too large".into()))?;
    out.put_u32(total);
    out.extend_from_slice(b"mdat");
    Ok((out, length))
}

/// Parses top-level ISO-BMFF box FourCCs and byte lengths to validate container framing.
pub fn parse_top_level_boxes(bytes: &[u8]) -> Result<Vec<([u8; 4], usize)>, MediaError> {
    let mut rest = bytes;
    let mut boxes = Vec::new();
    while !rest.is_empty() {
        if rest.len() < 8 {
            return Err(MediaError::MalformedStream(
                "truncated ISO-BMFF box header".to_owned(),
            ));
        }
        let size = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        if size < 8 || size > rest.len() {
            return Err(MediaError::MalformedStream(
                "invalid ISO-BMFF box size".to_owned(),
            ));
        }
        let fourcc = [rest[4], rest[5], rest[6], rest[7]];
        boxes.push((fourcc, size));
        rest = &rest[size..];
    }
    Ok(boxes)
}

fn write_box(out: &mut BytesMut, fourcc: &[u8; 4], build: impl FnOnce(&mut BytesMut)) {
    let start = out.len();
    out.put_u32(0);
    out.extend_from_slice(fourcc);
    build(out);
    let len = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&len.to_be_bytes());
}

fn write_full_box(
    out: &mut BytesMut,
    fourcc: &[u8; 4],
    version: u8,
    flags: u32,
    build: impl FnOnce(&mut BytesMut),
) {
    write_box(out, fourcc, |buf| {
        buf.put_u8(version);
        let flag_bytes = flags.to_be_bytes();
        buf.extend_from_slice(&flag_bytes[1..4]);
        build(buf);
    });
}

fn write_ftyp(out: &mut BytesMut) {
    write_box(out, b"ftyp", |buf| {
        buf.extend_from_slice(b"isom");
        buf.put_u32(512);
        buf.extend_from_slice(b"isom");
        buf.extend_from_slice(b"iso5");
        buf.extend_from_slice(b"mp41");
    });
}

fn write_mvhd(out: &mut BytesMut, timescale: u32, next_track_id: u32) {
    write_full_box(out, b"mvhd", 0, 0, |buf| {
        buf.put_u32(0);
        buf.put_u32(0);
        buf.put_u32(timescale);
        buf.put_u32(0);
        buf.put_u32(0x0001_0000);
        buf.put_u16(0x0100);
        buf.put_bytes(0, 10);
        write_identity_matrix(buf);
        buf.put_bytes(0, 24);
        buf.put_u32(next_track_id);
    });
}

fn write_trak(
    out: &mut BytesMut,
    track_id: u32,
    codec: MediaCodec,
    dims: VideoDimensions,
    timescale: u32,
    extradata: &[u8],
) {
    write_box(out, b"trak", |buf| {
        write_full_box(buf, b"tkhd", 0, 0x0003, |b| {
            b.put_u32(0);
            b.put_u32(0);
            b.put_u32(track_id);
            b.put_u32(0);
            b.put_u32(0);
            b.put_bytes(0, 8);
            b.put_u16(0);
            b.put_u16(0);
            b.put_u16(if codec == MediaCodec::Aac { 0x100 } else { 0 });
            b.put_u16(0);
            write_identity_matrix(b);
            b.put_u32(dims.width << 16);
            b.put_u32(dims.height << 16);
        });
        write_mdia(buf, codec, dims, timescale, extradata);
    });
}

fn write_mdia(
    out: &mut BytesMut,
    codec: MediaCodec,
    dims: VideoDimensions,
    timescale: u32,
    extradata: &[u8],
) {
    write_box(out, b"mdia", |buf| {
        write_full_box(buf, b"mdhd", 0, 0, |b| {
            b.put_u32(0);
            b.put_u32(0);
            b.put_u32(timescale);
            b.put_u32(0);
            b.put_u16(0x55C4);
            b.put_u16(0);
        });
        write_full_box(buf, b"hdlr", 0, 0, |b| {
            b.put_u32(0);
            b.extend_from_slice(if codec == MediaCodec::Aac {
                b"soun"
            } else {
                b"vide"
            });
            b.put_bytes(0, 12);
            b.extend_from_slice(if codec == MediaCodec::Aac {
                b"SoundHandler\0"
            } else {
                b"VideoHandler\0"
            });
        });
        write_minf(buf, codec, dims, extradata);
    });
}

fn write_minf(out: &mut BytesMut, codec: MediaCodec, dims: VideoDimensions, extradata: &[u8]) {
    write_box(out, b"minf", |buf| {
        if codec == MediaCodec::Aac {
            write_full_box(buf, b"smhd", 0, 0, |b| b.put_u32(0));
        } else {
            write_full_box(buf, b"vmhd", 0, 1, |b| b.put_u64(0));
        }
        write_box(buf, b"dinf", |b| {
            write_full_box(b, b"dref", 0, 0, |d| {
                d.put_u32(1);
                write_full_box(d, b"url ", 0, 1, |_| {});
            });
        });
        write_stbl(buf, codec, dims, extradata);
    });
}

fn write_stbl(out: &mut BytesMut, codec: MediaCodec, dims: VideoDimensions, extradata: &[u8]) {
    let (sample_entry_cc, config_cc) = match codec {
        MediaCodec::H265 => (b"hvc1", b"hvcC"),
        _ => (b"avc1", b"avcC"),
    };
    write_box(out, b"stbl", |buf| {
        write_full_box(buf, b"stsd", 0, 0, |b| {
            b.put_u32(1);
            if codec == MediaCodec::Aac {
                b.extend_from_slice(extradata);
                return;
            }
            write_box(b, sample_entry_cc, |s| {
                s.put_bytes(0, 6);
                s.put_u16(1);
                s.put_bytes(0, 16);
                s.put_u16(dims.width as u16);
                s.put_u16(dims.height as u16);
                s.put_u32(0x0048_0000);
                s.put_u32(0x0048_0000);
                s.put_u32(0);
                s.put_u16(1);
                s.put_bytes(0, 32);
                s.put_u16(0x0018);
                s.put_i16(-1);
                write_box(s, config_cc, |c| {
                    if extradata.is_empty() {
                        c.extend_from_slice(&[1, 0x64, 0x00, 0x28, 0xFF, 0xE0, 0x00]);
                    } else {
                        c.extend_from_slice(extradata);
                    }
                });
            });
        });
        for empty_box in [b"stts", b"stsc", b"stsz", b"stco"] {
            write_full_box(buf, empty_box, 0, 0, |b| {
                if empty_box == b"stsz" {
                    b.put_u32(0);
                }
                b.put_u32(0);
            });
        }
    });
}

fn write_trex(buf: &mut BytesMut, track_id: u32) {
    write_full_box(buf, b"trex", 0, 0, |b| {
        b.put_u32(track_id);
        b.put_u32(1);
        b.put_u32(0);
        b.put_u32(0);
        b.put_u32(0);
    });
}

fn write_traf(buf: &mut BytesMut, run: &Run<'_>) -> usize {
    let Run {
        track_id,
        base_decode_time,
        samples,
    } = *run;
    let mut patch = 0;
    write_box(buf, b"traf", |traf| {
        write_full_box(traf, b"tfhd", 0, 0x02_0000, |b| b.put_u32(track_id));
        write_full_box(traf, b"tfdt", 1, 0, |b| b.put_u64(base_decode_time));
        // flags: data-offset-present (0x01) + sample-duration (0x100) + sample-size (0x200) + sample-flags (0x400)
        write_full_box(traf, b"trun", 0, 0x00_0701, |b| {
            b.put_u32(samples.len() as u32);
            patch = b.len();
            b.put_i32(0); // patched with exact data_offset
            for sample in samples {
                b.put_u32(sample.duration);
                b.put_u32(sample.payload.len() as u32);
                let flags = if sample.is_keyframe {
                    0x0200_0000u32
                } else {
                    0x0101_0000u32
                };
                b.put_u32(flags);
            }
        });
    });
    patch
}

fn write_identity_matrix(out: &mut BytesMut) {
    for val in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        out.put_u32(val);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    // @REQ-REC-001 @REQ-STR-002
    #[test]
    fn builds_valid_init_segment_and_media_fragment_with_exact_data_offset() {
        let dims = VideoDimensions::new(1920, 1080).expect("valid");
        let init = build_init_segment(1, MediaCodec::H264, dims, 90_000, &[]).expect("init");
        for expected in [b"vide".as_slice(), b"VideoHandler", b"vmhd", b"trex"] {
            assert!(init.windows(expected.len()).any(|s| s == expected));
        }
        let tkhd = init.windows(4).position(|s| s == b"tkhd").expect("track");
        assert_eq!(&init[tkhd + 40..tkhd + 42], &0u16.to_be_bytes()); // muted video
        let mvhd = init.windows(4).position(|s| s == b"mvhd").expect("mvhd");
        assert_eq!(&init[mvhd + 100..mvhd + 104], &2u32.to_be_bytes());
        assert!(
            build_init_segment(
                u32::MAX,
                MediaCodec::H264,
                VideoDimensions::new(32, 32).expect("size"),
                90_000,
                &[]
            )
            .is_err()
        );
        let init_boxes = parse_top_level_boxes(&init).expect("valid boxes");
        assert_eq!(init_boxes.len(), 2);
        assert_eq!(&init_boxes[0].0, b"ftyp");
        assert_eq!(&init_boxes[1].0, b"moov");

        let hevc_init =
            build_init_segment(1, MediaCodec::H265, dims, 90_000, &[1, 2, 3]).expect("hevc init");
        assert!(hevc_init.windows(4).any(|w| w == b"hvc1"));

        assert!(build_init_segment(0, MediaCodec::H264, dims, 90_000, &[]).is_err());
        assert!(build_init_segment(1, MediaCodec::H264, dims, 0, &[]).is_err());

        let samples = vec![
            FragmentSample {
                duration: 3000,
                is_keyframe: true,
                payload: Bytes::from_static(b"KEYFRAME"),
            },
            FragmentSample {
                duration: 3000,
                is_keyframe: false,
                payload: Bytes::from_static(b"DELTA"),
            },
        ];
        let frag = build_media_fragment(1, 1, 90_000, &samples).expect("fragment");
        let frag_boxes = parse_top_level_boxes(&frag).expect("valid frag boxes");
        assert_eq!(frag_boxes.len(), 2);
        assert_eq!(&frag_boxes[0].0, b"moof");
        assert_eq!(&frag_boxes[1].0, b"mdat");

        let trun_idx = frag.windows(4).position(|w| w == b"trun").expect("trun");
        let data_offset = i32::from_be_bytes([
            frag[trun_idx + 12],
            frag[trun_idx + 13],
            frag[trun_idx + 14],
            frag[trun_idx + 15],
        ]) as usize;
        let prefix = media_fragment_header(1, 1, 90_000, &samples).expect("header");
        assert_eq!(&prefix[..], &frag[..data_offset]);
        assert!(media_fragment_header(1, 0, 0, &samples).is_err());
        assert!(media_fragment_header(1, 1, 0, &[]).is_err());
        assert_eq!(&frag[data_offset..data_offset + 8], b"KEYFRAME");
        assert_eq!(&frag[data_offset + 8..data_offset + 13], b"DELTA");

        assert!(build_media_fragment(1, 0, 0, &samples).is_err());
        assert!(build_media_fragment(1, 1, 0, &[]).is_err());
        assert!(parse_top_level_boxes(&[0, 0, 0, 1]).is_err());
        assert!(parse_top_level_boxes(&[0, 0, 0, 4, b'f', b't', b'y', b'p']).is_err());
        assert_eq!(
            parse_top_level_boxes(&[0, 0, 0, 8, b'f', b'r', b'e', b'e']).expect("8-byte box"),
            vec![(*b"free", 8)]
        );
        assert!(
            parse_top_level_boxes(&[0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 8, b'f', b'r', b'e', b'e'])
                .is_err()
        );

        let init2 = build_init_segment(2, MediaCodec::H264, dims, 90_000, &[]).expect("init2");
        let top2 = parse_top_level_boxes(&init2).expect("top2");
        let ftyp_len = top2[0].1;
        let moov_children = parse_top_level_boxes(&init2[ftyp_len + 8..]).expect("moov children");
        assert_eq!(
            moov_children.iter().map(|(cc, _)| cc).collect::<Vec<_>>(),
            vec![b"mvhd", b"trak", b"mvex"]
        );

        let mvhd_start = ftyp_len + 8;
        let mvhd_end = mvhd_start + moov_children[0].1;
        let mvhd_bytes = &init2[mvhd_start..mvhd_end];
        assert_eq!(&mvhd_bytes[mvhd_bytes.len() - 4..], &3u32.to_be_bytes());
        assert!(
            mvhd_bytes
                .windows(4)
                .any(|w| w == 0x4000_0000u32.to_be_bytes())
        );

        let trak_start = mvhd_end;
        let trak_children =
            parse_top_level_boxes(&init2[trak_start + 8..trak_start + moov_children[1].1])
                .expect("trak children");
        let tkhd_end = trak_start + 8 + trak_children[0].1;
        let tkhd_bytes = &init2[trak_start + 8..tkhd_end];
        assert_eq!(
            &tkhd_bytes[tkhd_bytes.len() - 8..tkhd_bytes.len() - 4],
            &(1920u32 << 16).to_be_bytes()
        );
        assert_eq!(
            &tkhd_bytes[tkhd_bytes.len() - 4..],
            &(1080u32 << 16).to_be_bytes()
        );

        let avcc_idx = init2.windows(4).position(|w| w == b"avcC").expect("avcC");
        assert_eq!(&init2[avcc_idx - 6..avcc_idx - 4], &(-1i16).to_be_bytes());

        let stbl_idx = init2.windows(4).position(|w| w == b"stbl").expect("stbl");
        let stbl_size = u32::from_be_bytes([
            init2[stbl_idx - 4],
            init2[stbl_idx - 3],
            init2[stbl_idx - 2],
            init2[stbl_idx - 1],
        ]) as usize;
        let stbl_children = parse_top_level_boxes(&init2[stbl_idx + 4..stbl_idx - 4 + stbl_size])
            .expect("stbl children");
        assert_eq!(
            stbl_children,
            vec![
                (*b"stsd", stbl_children[0].1),
                (*b"stts", 16),
                (*b"stsc", 16),
                (*b"stsz", 20),
                (*b"stco", 16),
            ]
        );
    }
}
