mod tensor;
use super::{Size, valid_size};
use corvette_domain::BoundingBox;
pub use tensor::Output;
#[cfg(unix)]
pub(crate) use tensor::{MAX_ROWS, score_channels};

const LIMIT: usize = 256;

/// Model-input coordinates. Undo crop padding before applying camera masks.
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct Detection<'a> {
    pub bbox: BoundingBox,
    pub class_id: usize,
    pub label: &'a str,
    pub confidence: f32,
}

/// One reusable workspace per worker. Labels borrow the loaded class table.
pub struct Decoder<'a> {
    size: Size,
    labels: Vec<&'a str>,
    min_score: f32,
    max_iou: f32,
    ranked: Vec<(usize, Detection<'a>)>,
    kept: Vec<Detection<'a>>,
}

impl<'a> Decoder<'a> {
    /// Zero-based names and sparse overrides, with inclusive confidence floor
    /// and maximum allowed same-class overlap (both in [0, 1]).
    pub fn new(
        size: Size,
        labels: &[&'a str],
        overrides: &[(usize, &'a str)],
        min_score: f32,
        max_iou: f32,
    ) -> Result<Self, &'static str> {
        if !valid_size(size) || ![min_score, max_iou].into_iter().all(probability) {
            return Err("invalid model size or thresholds");
        }
        if !matches!(labels.len(), 1..=1024) {
            return Err("expected 1..=1024 classes");
        }
        let mut labels = labels.to_vec();
        let mut seen = vec![false; labels.len()];
        for &(id, label) in overrides {
            let slot = labels.get_mut(id).ok_or("unknown class")?;
            if seen[id] {
                return Err("duplicate override");
            }
            seen[id] = true;
            *slot = label;
        }
        for label in &mut labels {
            *label = label.trim();
            if !matches!(label.len(), 1..=128) || label.contains(char::is_control) {
                return Err("invalid class name");
            }
        }
        Ok(Self {
            size,
            labels,
            min_score,
            max_iou,
            ranked: Vec::with_capacity(2 * LIMIT),
            kept: Vec::with_capacity(LIMIT),
        })
    }

    /// Reject inconsistent shapes as a unit. Skip invalid rows individually.
    /// Rank at most two blocks in place, then run NMS on the best 256.
    pub fn decode(&mut self, output: Output<'_>) -> Result<&[Detection<'a>], &'static str> {
        let rows = output.rows(self.labels.len())?;
        self.ranked.clear();
        self.kept.clear();
        let mut valid = (0..rows)
            .filter_map(|i| {
                let (bbox, class_id, confidence) = output.row(i, self.size, self.labels.len())?;
                let label = self.labels.get(class_id)?;
                (self.min_score..=1.).contains(&confidence).then_some((
                    i,
                    Detection {
                        bbox,
                        class_id,
                        label,
                        confidence,
                    },
                ))
            })
            .peekable();
        while valid.peek().is_some() {
            self.ranked.extend(valid.by_ref().take(LIMIT));
            self.ranked.sort_unstable_by(|(i, a), (j, b)| {
                b.confidence.total_cmp(&a.confidence).then(i.cmp(j))
            });
            self.ranked.truncate(LIMIT);
        }
        for &(_, d) in &self.ranked {
            if !self
                .kept
                .iter()
                .any(|k| k.class_id == d.class_id && k.bbox.iou(&d.bbox) > self.max_iou)
            {
                self.kept.push(d);
            }
        }
        Ok(&self.kept)
    }
}

fn probability(value: f32) -> bool {
    (0.0..=1.0).contains(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    // @REQ-DET-004
    #[test]
    fn dense_frames_reuse_both_buffers_from_the_first_decode() -> Result<(), &'static str> {
        let mut decoder = Decoder::new((256, 1), &["person"], &[], 0., 0.)?;
        let buffers = |d: &Decoder<'_>| (d.ranked.capacity(), d.kept.capacity());
        let initial = buffers(&decoder);
        let rows: Vec<_> = (0..1024)
            .map(|i| {
                let x = (i % 256) as f32;
                [0., x, 0., x + 1., 1., 1., 0.]
            })
            .collect();
        for _ in 0..2 {
            assert_eq!(decoder.decode(Output::YoloNas(&rows))?.len(), 256);
            assert_eq!(buffers(&decoder), initial);
        }
        Ok(())
    }
}
