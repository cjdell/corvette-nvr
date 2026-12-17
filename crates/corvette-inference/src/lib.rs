//! Bounded crop planning, dispatch and model output decoding. Optional offline CPU inference.
mod decode;
pub use decode::{Decoder, Detection, Output};
mod batch;
#[cfg(unix)]
pub mod legacy;
#[cfg(unix)]
mod model;
#[cfg(unix)]
pub use model::{DetectorBackend, Model, ModelError};
#[cfg(all(unix, feature = "onnx"))]
pub mod onnx;
pub use batch::{BatchPolicy, Batches, Input};
use corvette_tracking::{MAX_DETECTIONS, Rect, Schedule, Tracker, valid_size};

type Size = (usize, usize);

/// Feedback for one stream generation. Motion-only sessions have no tracker.
/// Tick the tracker once per detector result (including empty frames) before
/// planning the next frame. Tentative objects also need another look.
pub struct Feedback {
    pub schedule: Schedule,
    pub tracker: Option<Tracker>,
}
impl Feedback {
    pub fn decode(&mut self, pts: i64, keyframe: bool) -> bool {
        let demand = self
            .tracker
            .as_ref()
            .is_some_and(|t| !t.active().is_empty());
        self.schedule.decode(pts, keyframe, demand)
    }
    pub fn regions(&self, frame: Size, model: Size, motion: &[Rect]) -> Vec<Rect> {
        let tracks = self.tracker.iter().flat_map(Tracker::active).map(|track| {
            let [l, t, r, b] = track.bbox().edges();
            let (left, right) = pixels(l, r, frame.0);
            let (top, bottom) = pixels(t, b, frame.1);
            Rect {
                left,
                right,
                top,
                bottom,
            }
        });
        plan(frame, model, motion, tracks)
    }
}
// Half-open normalised extent to inclusive pixels, rounded outwards.
fn pixels(start: f32, end: f32, size: usize) -> (usize, usize) {
    let scale = |x| f64::from(x) * size as f64;
    (
        scale(start).floor() as usize,
        scale(end).ceil() as usize - 1,
    )
}

/// Inclusive pixel rectangles. Shift edge crops inward; when the required
/// extent exceeds the source, leave any letterboxing to model preprocessing.
/// Bound each input independently so noisy motion cannot displace tracks.
pub fn regions(frame: Size, model: Size, motion: &[Rect], tracks: &[Rect]) -> Vec<Rect> {
    plan(frame, model, motion, tracks.iter().copied())
}
fn plan(
    frame: Size,
    model: Size,
    motion: &[Rect],
    tracks: impl Iterator<Item = Rect>,
) -> Vec<Rect> {
    if !valid_size(frame) || !valid_size(model) {
        return Vec::new();
    }
    let mut groups: Vec<(Rect, Rect)> = Vec::new();
    for rect in motion
        .iter()
        .copied()
        .take(256)
        .chain(tracks.take(MAX_DETECTIONS))
    {
        let Some(mut raw) = clip(rect, frame) else {
            continue;
        };
        let mut crop = pad(raw, frame, model);
        // Enlarging a crop may create another overlap. Merge the original
        // extents, never the previous padding, to avoid progressive inflation.
        while let Some(i) = groups.iter().position(|&(_, other)| overlap(crop, other)) {
            raw = union(raw, groups.swap_remove(i).0);
            crop = pad(raw, frame, model);
        }
        groups.push((raw, crop));
    }
    groups.sort_unstable_by_key(|(_, r)| (r.top, r.left));
    groups.into_iter().map(|(_, crop)| crop).collect()
}
fn clip(mut r: Rect, (w, h): Size) -> Option<Rect> {
    r.right = r.right.min(w - 1);
    r.bottom = r.bottom.min(h - 1);
    (r.left <= r.right && r.top <= r.bottom).then_some(r)
}
fn overlap(a: Rect, b: Rect) -> bool {
    a.left <= b.right && b.left <= a.right && a.top <= b.bottom && b.top <= a.bottom
}
fn union(a: Rect, b: Rect) -> Rect {
    Rect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}
fn pad(r: Rect, (width, height): Size, (mw, mh): Size) -> Rect {
    let w = r.right - r.left + 1;
    let h = r.bottom - r.top + 1;
    let (left, right) = axis(r.left, w, (h * mw).div_ceil(mh), width);
    let (top, bottom) = axis(r.top, h, (w * mh).div_ceil(mw), height);
    Rect {
        left,
        top,
        right,
        bottom,
    }
}
fn axis(start: usize, len: usize, wanted: usize, bound: usize) -> (usize, usize) {
    let size = len.max(wanted).min(bound);
    let low = start.saturating_sub((size - len) / 2).min(bound - size);
    (low, low + size - 1)
}
