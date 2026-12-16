//! Offline, pull-driven replay of one native recording. No production bus or writer.
use crate::{SegmentLimits, StorageError};
use bytes::{Buf, Bytes};
use corvette_domain::{CameraId, StreamRole};
use corvette_media::{
    EncodedPacket, FragmentSample, MediaCodec, StreamDescriptor, VideoDimensions, VideoStream,
    build_init_segment, build_media_fragment,
    decode::{CpuDecoder, Luma},
};
use std::{
    io::{self, Read},
    path::Path,
    sync::Arc,
};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub struct Replay {
    samples: std::vec::IntoIter<EncodedPacket>,
    decoder: CpuDecoder,
}

impl Replay {
    /// For trusted local callers only. A future remote entry point must verify
    /// administrator and camera grants before looking up a segment.
    #[cfg(unix)]
    pub fn open(root: &Path, relative: &Path) -> Result<Self, StorageError> {
        let clip = read_clip(root, relative)?;
        let samples = parse(clip).ok_or_else(invalid)?;
        Ok(Self {
            samples: samples.into_iter(),
            decoder: CpuDecoder::default(),
        })
    }

    /// Each call advances the virtual clock by one picture; never sleep on wall time.
    pub fn next_frame(&mut self) -> Result<Option<Luma>, StorageError> {
        let Some(sample) = self.samples.next() else {
            return Ok(None);
        };
        let frame = self.decoder.push(&sample)?.ok_or_else(invalid)?;
        Ok(Some(frame))
    }
}

#[cfg(unix)]
fn read_clip(root: &Path, relative: &Path) -> Result<Bytes, StorageError> {
    use rustix::fs::{Mode, OFlags, open, openat};
    corvette_security::confine_relative_path(root, relative)?;
    let path = relative.to_str().ok_or_else(invalid)?;
    let (id, name) = path.split_once('/').ok_or_else(invalid)?;
    let camera = CameraId::new(id).map_err(|_| invalid())?;
    let segment = crate::segment_file::parse_name(&camera, name).ok_or_else(invalid)?;
    let flags = OFlags::RDONLY
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW);
    let dirflags = flags.union(OFlags::DIRECTORY);
    let base = open(root, dirflags, Mode::empty()).map_err(io::Error::from)?;
    let dir = openat(base, id, dirflags, Mode::empty()).map_err(io::Error::from)?;
    let file = std::fs::File::from(
        openat(dir, name, flags.union(OFlags::NONBLOCK), Mode::empty()).map_err(io::Error::from)?,
    );
    let meta = file.metadata()?;
    // Recorder payload budget plus bounded box headers and parameter sets.
    validate_file(meta.is_file(), meta.len(), segment.segment_size_bytes)?;
    let mut bytes = vec![0; meta.len() as usize];
    (&file).read_exact(&mut bytes)?;
    Ok(bytes.into())
}

fn validate_file(regular: bool, len: u64, expected: u64) -> io::Result<()> {
    if !regular || len != expected || !matches!(len, 1..=9_437_184) {
        return Err(invalid());
    }
    Ok(())
}

// Only descend the fixed native video path, never scan media data for FourCCs.
fn take<'a>(input: &mut &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let len = input.try_get_u32().ok()?.checked_sub(8)?;
    input.split_off(..4)?.eq(kind).then_some(())?;
    input.split_off(..len as usize)
}

fn descriptor(mut moov: &[u8]) -> Option<StreamDescriptor> {
    take(&mut moov, b"mvhd")?;
    let mut trak = take(&mut moov, b"trak")?;
    take(&mut trak, b"tkhd")?;
    let mut mdia = take(&mut trak, b"mdia")?;
    let clock_rate = take(&mut mdia, b"mdhd")?.get(12..)?.try_get_u32().ok()?;
    take(&mut mdia, b"hdlr")?;
    let mut minf = take(&mut mdia, b"minf")?;
    take(&mut minf, b"vmhd")?;
    take(&mut minf, b"dinf")?;
    let mut stbl = take(&mut minf, b"stbl")?;
    sample_description(take(&mut stbl, b"stsd")?.get(8..)?, clock_rate)
}

fn sample_description(mut entry: &[u8], clock_rate: u32) -> Option<StreamDescriptor> {
    let (kind, codec, config) = match entry.get(4..8)? {
        b"avc1" => (b"avc1", MediaCodec::H264, b"avcC"),
        b"hvc1" => (b"hvc1", MediaCodec::H265, b"hvcC"),
        _ => return None,
    };
    let mut sample = take(&mut entry, kind)?.get(24..)?;
    let w = sample.try_get_u16().ok()?;
    let h = sample.try_get_u16().ok()?;
    let dimensions = Some(VideoDimensions::new(w.into(), h.into()).ok()?);
    let extra = take(&mut sample.get(50..)?, config)?;
    Some(StreamDescriptor {
        codec,
        dimensions,
        clock_rate,
        extradata: Bytes::copy_from_slice(extra),
    })
}

fn parse(clip: Bytes) -> Option<Vec<EncodedPacket>> {
    let mut data = &clip[..];
    take(&mut data, b"ftyp")?;
    let desc = descriptor(take(&mut data, b"moov")?)?;
    // Require byte-for-byte canonical native headers, including timescale, track,
    // sample count, flags, offsets and full box versions. No second dialect.
    let init = build_init_segment(
        1,
        desc.codec,
        desc.dimensions?,
        desc.clock_rate,
        &desc.extradata,
    )
    .ok()?;
    let fragment = clip.strip_prefix(init.as_ref())?;
    let mut moof = take(&mut data, b"moof")?;
    let seq = take(&mut moof, b"mfhd")?.get(4..)?.try_get_u32().ok()?;
    let mut traf = take(&mut moof, b"traf")?;
    take(&mut traf, b"tfhd")?;
    let base = take(&mut traf, b"tfdt")?.get(4..)?.try_get_u64().ok()?;
    let table = take(&mut traf, b"trun")?.get(12..)?;
    let samples = read_samples(&clip, table, take(&mut data, b"mdat")?)?;
    if build_media_fragment(seq, 1, base, &samples).ok()? != fragment {
        return None;
    }
    timeline(desc, base, samples)
}

fn read_samples(clip: &Bytes, mut table: &[u8], mut payload: &[u8]) -> Option<Vec<FragmentSample>> {
    let limits = SegmentLimits::default();
    if table.len() > limits.max_samples * 12 || payload.len() > limits.max_bytes {
        return None;
    }
    let mut samples = Vec::new();
    while !table.is_empty() {
        let duration = std::num::NonZeroU32::new(table.try_get_u32().ok()?)?.get();
        let size = table.try_get_u32().ok()? as usize;
        let is_keyframe = table.try_get_u32().ok()? == 0x0200_0000;
        let payload = clip.slice_ref(payload.split_off(..size)?);
        samples.push(FragmentSample {
            duration,
            is_keyframe,
            payload,
        });
    }
    Some(samples)
}

fn timeline(
    descriptor: StreamDescriptor,
    mut ticks: u64,
    samples: Vec<FragmentSample>,
) -> Option<Vec<EncodedPacket>> {
    let camera_id = CameraId::new("replay").ok()?;
    let codec = descriptor.codec;
    let scale = descriptor.clock_rate;
    let video = Arc::new(VideoStream {
        descriptor,
        parameters: None,
        start_unix_us: 0,
    });
    samples
        .into_iter()
        .map(|s| {
            let pts_us = corvette_media::probe::ticks_to_us(i128::from(ticks), scale)?;
            ticks = ticks.checked_add(u64::from(s.duration))?;
            Some(EncodedPacket {
                camera_id: camera_id.clone(),
                role: StreamRole::Detect,
                codec,
                video: Some(video.clone()),
                pts_us,
                dts_us: pts_us,
                is_keyframe: s.is_keyframe,
                payload: s.payload,
            })
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn clip(count: usize, size: usize) -> Bytes {
        let init = build_init_segment(
            1,
            MediaCodec::H264,
            VideoDimensions::new(32, 32).expect("dims"),
            90_000,
            &[1, 2],
        )
        .expect("init");
        let sample = FragmentSample {
            duration: 3003,
            is_keyframe: true,
            payload: vec![1; size].into(),
        };
        let fragment = build_media_fragment(1, 1, 90_000, &vec![sample; count]).expect("fragment");
        [init, fragment].concat().into()
    }

    // @REQ-SEC-009 @REQ-TRK-005
    #[test]
    fn only_sized_regular_recordings_are_read() {
        assert!(validate_file(true, 9_437_184, 9_437_184).is_ok());
        for (regular, len, expected) in [
            (false, 1, 1),
            (true, 1, 2),
            (true, 0, 0),
            (true, 9_437_185, 9_437_185),
        ] {
            assert_eq!(
                validate_file(regular, len, expected)
                    .expect_err("reject")
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    // @REQ-SEC-009 @REQ-TRK-005
    #[test]
    fn enforce_sample_and_payload_budgets_independently() {
        let limits = SegmentLimits::default();
        let samples = parse(clip(limits.max_samples, 1)).expect("full table");
        assert_eq!(samples.len(), limits.max_samples);
        assert_eq!(samples[1].pts_us, 1_033_366);
        assert!(parse(clip(limits.max_samples + 1, 1)).is_none());
        assert!(parse(clip(1, limits.max_bytes)).is_some());
        assert!(parse(clip(1, limits.max_bytes + 1)).is_none());
        let bytes = clip(2, 3);
        for i in 0..bytes.len() {
            assert!(parse(bytes.slice(..i)).is_none());
        }
        let mut mutated = bytes.to_vec();
        let trun = mutated.windows(4).position(|w| w == b"trun").expect("trun");
        mutated[trun + 15] ^= 1;
        assert!(parse(mutated.into()).is_none(), "mismatched data offset");
    }
}
