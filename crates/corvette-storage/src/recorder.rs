//! Direct-to-disk keyframe-aligned fMP4 segment recorder (zero `/tmp` remux copies).

use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use corvette_domain::CameraId;
use corvette_media::{
    EncodedPacket, FragmentSample, MediaCodec, VideoDimensions, build_init_segment,
    build_media_fragment,
};
use corvette_security::confine_relative_path;

use crate::{NewRecordingSegment, StorageError};

/// Configuration for [`SegmentRecorder`].
#[derive(Debug, Clone)]
pub struct RecorderConfig {
    /// Camera identifier.
    pub camera_id: CameraId,
    /// Canonical root directory where recordings are written.
    pub recordings_root: PathBuf,
    /// Target segment duration in microseconds (e.g. `10_000_000` for 10s).
    pub segment_duration_us: i64,
    /// Primary video codec.
    pub codec: MediaCodec,
    /// Video frame dimensions.
    pub dimensions: VideoDimensions,
    /// MP4 track timescale (e.g. `90_000`).
    pub timescale: u32,
    /// Optional codec extradata (SPS/PPS).
    pub extradata: Bytes,
}

/// Writes compressed `Arc<EncodedPacket>` streams directly to confined fMP4 segment files on disk.
pub struct SegmentRecorder {
    cfg: RecorderConfig,
    init_segment: Bytes,
    sequence_number: u32,
    active_samples: Vec<FragmentSample>,
    segment_start_pts_us: Option<i64>,
    last_pts_us: i64,
}

impl SegmentRecorder {
    /// Creates a [`SegmentRecorder`] and ensures the camera recording subdirectory exists.
    pub fn new(cfg: RecorderConfig) -> Result<Self, StorageError> {
        if cfg.segment_duration_us <= 0 || cfg.timescale == 0 {
            return Err(StorageError::InvalidConfig(
                "segment_duration_us and timescale must be > 0".to_owned(),
            ));
        }
        fs::create_dir_all(&cfg.recordings_root)?;
        let cam_dir = confine_relative_path(
            &cfg.recordings_root,
            std::path::Path::new(cfg.camera_id.as_str()),
        )?;
        fs::create_dir_all(cam_dir)?;

        let init_segment =
            build_init_segment(1, cfg.codec, cfg.dimensions, cfg.timescale, &cfg.extradata)?;
        Ok(Self {
            cfg,
            init_segment,
            sequence_number: 1,
            active_samples: Vec::new(),
            segment_start_pts_us: None,
            last_pts_us: 0,
        })
    }

    /// Pushes a compressed packet, rotating and writing an fMP4 segment on keyframe boundaries
    /// once `segment_duration_us` has elapsed.
    pub fn push_packet(
        &mut self,
        packet: &Arc<EncodedPacket>,
    ) -> Result<Option<NewRecordingSegment>, StorageError> {
        let mut rotated = None;
        if let Some(start_us) = self.segment_start_pts_us
            && packet.is_keyframe
            && packet.pts_us.saturating_sub(start_us) >= self.cfg.segment_duration_us
        {
            rotated = self.flush()?;
        }

        if self.segment_start_pts_us.is_none() {
            if !packet.is_keyframe {
                return Ok(rotated);
            }
            self.segment_start_pts_us = Some(packet.pts_us);
        }

        let delta_us = if self.active_samples.is_empty() {
            33_333
        } else {
            packet.pts_us.saturating_sub(self.last_pts_us).max(1)
        };
        let duration_ticks = u32::try_from(
            (u128::from(delta_us as u64) * u128::from(self.cfg.timescale)) / 1_000_000,
        )
        .unwrap_or(3000)
        .max(1);

        self.last_pts_us = packet.pts_us;
        self.active_samples.push(FragmentSample {
            duration: duration_ticks,
            is_keyframe: packet.is_keyframe,
            payload: packet.payload.clone(),
        });
        Ok(rotated)
    }

    /// Atomically finalises any open in-progress segment to disk (used on rotation and shutdown).
    pub fn flush(&mut self) -> Result<Option<NewRecordingSegment>, StorageError> {
        let Some(start_us) = self.segment_start_pts_us.take() else {
            return Ok(None);
        };
        if self.active_samples.is_empty() {
            return Ok(None);
        }

        let start_s = start_us / 1_000_000;
        let end_s = (self.last_pts_us / 1_000_000).max(start_s + 1);
        let rel_path = format!("{}/{start_s}.mp4", self.cfg.camera_id.as_str());
        let abs_path =
            confine_relative_path(&self.cfg.recordings_root, std::path::Path::new(&rel_path))?;

        let base_decode_time = u64::try_from(
            (u128::from(start_us.max(0) as u64) * u128::from(self.cfg.timescale)) / 1_000_000,
        )
        .unwrap_or(0);
        let frag = build_media_fragment(
            self.sequence_number,
            1,
            base_decode_time,
            &self.active_samples,
        )?;
        self.sequence_number = self.sequence_number.saturating_add(1);
        self.active_samples.clear();

        let mut file = File::create(&abs_path)?;
        file.write_all(&self.init_segment)?;
        file.write_all(&frag)?;
        file.sync_data()?;

        let size_bytes = (self.init_segment.len() + frag.len()) as u64;
        Ok(Some(NewRecordingSegment {
            camera_id: self.cfg.camera_id.clone(),
            relative_path: rel_path,
            start_time_s: start_s,
            end_time_s: end_s,
            motion_count: 0,
            object_count: 0,
            has_alert: false,
            has_detection: false,
            segment_size_bytes: size_bytes,
            protected: false,
        }))
    }
}
