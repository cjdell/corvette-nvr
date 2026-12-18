//! A single shared CPU model. Never wait for the model while another camera
//! is using it, and never pass a frame or results to a background queue.
use super::{Arc, DecodeStats, Luma, Masks};
use corvette_inference::{I420, ModelError, legacy::MobileNet};
use corvette_tracking::Rect;
use std::{
    path::Path,
    sync::{Mutex, TryLockError},
    time::Instant,
};

pub(crate) type Model = Arc<Mutex<MobileNet<'static>>>;

pub(crate) fn load(base: &Path) -> Result<Model, &'static str> {
    let model = MobileNet::load(base, &[]).map_err(|_| "cannot load pinned mobilenet.tflite")?;
    Ok(Arc::new(Mutex::new(model)))
}

pub(super) struct Live {
    pub model: Model,
    pub masks: Masks,
}
impl Live {
    pub fn infer(
        &self,
        frame: &Luma,
        chroma: Option<[Vec<u8>; 2]>,
        area: Rect,
        stats: &mut DecodeStats,
    ) {
        let start = Instant::now();
        match self.count(frame, chroma, area) {
            Ok(Some(count)) => {
                stats.inference_runs += 1;
                stats.detections += count as u64;
                stats.inference_us = start.elapsed().as_micros() as u64;
            }
            Ok(None) => stats.inference_busy += 1,
            Err(_) => stats.inference_errors += 1,
        }
    }

    // None means the worker is occupied, not a successful empty result.
    fn count(
        &self,
        frame: &Luma,
        chroma: Option<[Vec<u8>; 2]>,
        area: Rect,
    ) -> Result<Option<usize>, ModelError> {
        let mut model = match self.model.try_lock() {
            Ok(model) => model,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => return Err(ModelError::Run),
        };
        let [u, v] = chroma.ok_or(ModelError::Channels)?;
        let picture = I420::from_planes((frame.stride, frame.height), [&frame.y, &u, &v])?;
        Ok(Some(model.detect(&picture, area, &self.masks)?.count()))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;
    use corvette_domain::CameraId;

    // @REQ-DET-001 @REQ-DET-003
    #[test]
    fn contention_drops_immediately_and_bad_planes_do_not_count_as_inference() {
        let worker = Live {
            model: load(Path::new("../../crates/corvette-inference/fixtures/coral"))
                .expect("model"),
            masks: Masks::default(),
        };
        let mut stats = DecodeStats::default();
        let frame = Luma {
            camera_id: CameraId::new("door").expect("id"),
            generation: Arc::new(()),
            start_unix_us: 0,
            pts_us: 0,
            stride: 2,
            height: 2,
            y: vec![16; 4],
        };
        let area = Rect {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        let guard = worker.model.lock().expect("other camera");
        worker.infer(&frame, Some([vec![128], vec![128]]), area, &mut stats);
        drop(guard);
        assert_eq!((stats.inference_busy, stats.inference_errors), (1, 0));
        assert_eq!(worker.count(&frame, None, area), Err(ModelError::Channels));
        worker.infer(&frame, Some([vec![], vec![128]]), area, &mut stats);
        assert_eq!((stats.inference_busy, stats.inference_errors), (1, 1));
        assert_eq!(
            (
                stats.inference_runs,
                stats.detections,
                stats.inference_us,
                stats.errors
            ),
            (0, 0, 0, 0)
        );
    }
}
