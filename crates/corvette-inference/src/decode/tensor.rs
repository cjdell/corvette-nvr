use super::{BoundingBox, Size, probability};

/// One image, batch axis removed. Pass dequantized, contiguous outputs.
#[derive(Debug, Clone, Copy)]
pub enum Output<'a> {
    /// Normalised YXYX; count excludes padding in all three parallel arrays.
    SsdMobileDet {
        boxes: &'a [[f32; 4]],
        classes: &'a [f32],
        scores: &'a [f32],
        count: usize,
    },
    /// `[N,5+C]`: pixel CXCYWH, objectness, class probabilities.
    YoloV4V7 { rows: usize, data: &'a [f32] },
    /// `[4+C,N]`: pixel CXCYWH and class probabilities, channel first.
    YoloV8V9 { rows: usize, data: &'a [f32] },
    /// `[N,7]`: batch 0, pixel XYXY, probability, class.
    YoloNas(&'a [[f32; 7]]),
    /// Normalised CXCYWH with `[N,1+C]` logits, background at zero.
    RfDetr {
        boxes: &'a [[f32; 4]],
        logits: &'a [f32],
    },
    /// Pixel XYXY with parallel classes and probabilities.
    Dfine {
        classes: &'a [f32],
        boxes: &'a [[f32; 4]],
        scores: &'a [f32],
    },
}

impl Output<'_> {
    pub(super) fn rows(self, classes: usize) -> Result<usize, &'static str> {
        match self {
            Self::SsdMobileDet {
                boxes,
                classes,
                scores,
                count,
            } => {
                if count > boxes.len() {
                    return Err("invalid SSD count");
                }
                parallel(boxes, classes, scores)?;
                Ok(count)
            }
            Self::Dfine {
                boxes,
                classes,
                scores,
            } => parallel(boxes, classes, scores),
            Self::YoloV4V7 { rows, data } => matrix(rows, objectness_stride(classes), data),
            Self::YoloV8V9 { rows, data } => matrix(rows, score_channels(classes), data),
            Self::RfDetr { boxes, logits } => matrix(boxes.len(), logit_stride(classes), logits),
            Self::YoloNas(data) => bounded(data.len()),
        }
    }

    pub(super) fn row(self, i: usize, size: Size, n: usize) -> Option<(BoundingBox, usize, f32)> {
        let (w, h) = (size.0 as f32, size.1 as f32);
        let pixels = |[l, t, r, b]: [f32; 4]| [l / w, t / h, r / w, b / h];
        let (xyxy, id, score) = match self {
            Self::SsdMobileDet {
                boxes,
                classes,
                scores,
                ..
            } => {
                let [t, l, b, r] = boxes[i];
                ([l, t, r, b], class(classes[i])?, scores[i])
            }
            Self::Dfine {
                boxes,
                classes,
                scores,
            } => (pixels(boxes[i]), class(classes[i])?, scores[i]),
            Self::YoloNas(data) => {
                let [batch, l, t, r, b, p, id] = data[i];
                if batch != 0. {
                    return None;
                }
                (pixels([l, t, r, b]), class(id)?, p)
            }
            Self::YoloV4V7 { data, .. } => {
                let row = data.chunks_exact(objectness_stride(n)).nth(i)?;
                let (coords, rest) = row.split_first_chunk::<4>()?;
                let (&objectness, scores) = rest.split_first()?;
                if !probability(objectness) {
                    return None;
                }
                let (id, p) = best(scores.iter().copied())?;
                (pixels(corners(*coords)), id, p * objectness)
            }
            Self::YoloV8V9 { rows, data } => {
                let mut channels = data.chunks_exact(rows).map(|channel| channel[i]);
                let coords = [
                    channels.next()?,
                    channels.next()?,
                    channels.next()?,
                    channels.next()?,
                ];
                let (id, p) = best(channels)?;
                (pixels(corners(coords)), id, p)
            }
            Self::RfDetr { boxes, logits } => {
                let (id, p) = foreground(logits.chunks_exact(logit_stride(n)).nth(i)?)?;
                (corners(boxes[i]), id, p)
            }
        };
        if !xyxy.iter().all(|x| x.is_finite()) {
            return None;
        }
        let bbox = BoundingBox::checked(xyxy.map(|x| x.clamp(0., 1.))).ok()?;
        Some((bbox, id, score))
    }
}

pub(crate) const MAX_ROWS: usize = 32768;
pub(crate) fn score_channels(classes: usize) -> usize {
    4 + classes
}

fn bounded(rows: usize) -> Result<usize, &'static str> {
    (0..=MAX_ROWS)
        .contains(&rows)
        .then_some(rows)
        .ok_or("too many rows")
}
fn parallel(boxes: &[[f32; 4]], classes: &[f32], scores: &[f32]) -> Result<usize, &'static str> {
    if classes.len() != boxes.len() || scores.len() != boxes.len() {
        return Err("inconsistent outputs");
    }
    bounded(boxes.len())
}
fn matrix(rows: usize, width: usize, data: &[f32]) -> Result<usize, &'static str> {
    if rows.checked_mul(width) != Some(data.len()) {
        return Err("invalid matrix");
    }
    bounded(rows)
}
fn objectness_stride(classes: usize) -> usize {
    5 + classes
}
fn logit_stride(classes: usize) -> usize {
    1 + classes
}
fn class(value: f32) -> Option<usize> {
    (value.fract() == 0. && value >= 0.).then_some(value as usize)
}
fn corners([x, y, w, h]: [f32; 4]) -> [f32; 4] {
    [x - w / 2., y - h / 2., x + w / 2., y + h / 2.]
}
fn best(scores: impl Iterator<Item = f32>) -> Option<(usize, f32)> {
    let mut winner = (0, f32::NEG_INFINITY);
    for (id, p) in scores.enumerate() {
        if !probability(p) {
            return None;
        }
        if p > winner.1 {
            winner = (id, p);
        }
    }
    Some(winner)
}
fn foreground(logits: &[f32]) -> Option<(usize, f32)> {
    if !logits.iter().all(|x| x.is_finite()) {
        return None;
    }
    let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let weights = logits.iter().map(|x| (x - max).exp());
    let total: f32 = weights.clone().sum();
    best(weights.skip(1).map(|w| w / total))
}
