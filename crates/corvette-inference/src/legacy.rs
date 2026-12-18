//! CPU-only INT8 TFLite. Only reviewed model digests are trusted; tract is not
//! a sandbox for user-supplied graphs. No network or camera access here.
#![deny(unsafe_code)]
use super::{Detection, I420, crop::UnitRgb};
use corvette_tracking::{Masks, Rect};
use std::{path::Path, sync::Arc};
use tract_tflite::prelude::*;

use super::model::{Head, check_head, read, validate_rgb};
pub use super::{Model, ModelError};

pub const MARKER: Model<'static> = Model {
    file: "marker.tflite",
    sha256: "ecd676adfb35109f3f999336b0cbf453ab50ebed8460def0577f6edf804530d7",
    labels: &["marker"],
};

pub struct Legacy<'a> {
    input: Vec<i8>,
    table: UnitRgb,
    plan: Arc<TypedRunnableModel>,
    shape: [usize; 4],
    input_type: DatumType,
    head: Head<'a>,
}

fn input_shape(root: tract_tflite::tflite::Model<'_>) -> Result<[usize; 4], ModelError> {
    let graphs = root.subgraphs().ok_or(ModelError::Graph)?;
    if graphs.len() != 1 {
        return Err(ModelError::Graph);
    }
    let graph = graphs.get(0);
    let inputs = graph.inputs().ok_or(ModelError::Shape)?;
    let tensors = graph.tensors().ok_or(ModelError::Graph)?;
    if inputs.len() != 1 {
        return Err(ModelError::Shape);
    }
    let tensor = tensors
        .iter()
        .nth(inputs.get(0) as usize)
        .ok_or(ModelError::Shape)?;
    let dims = tensor.shape().ok_or(ModelError::Shape)?;
    if dims.len() != 4 {
        return Err(ModelError::Shape);
    }
    let shape = std::array::from_fn(|i| dims.get(i) as usize);
    validate_rgb(shape)
}

fn signed(dt: DatumType) -> Result<DatumType, ModelError> {
    if !matches!(dt, DatumType::QI8(_)) {
        return Err(ModelError::Quantization);
    }
    let (zero, scale) = dt.zp_scale();
    if i8::try_from(zero).is_err() || !scale.is_normal() || scale.is_sign_negative() {
        return Err(ModelError::Quantization);
    }
    Ok(dt)
}

impl<'a> Legacy<'a> {
    /// Load a pinned, single-image model with a channel-first CXCYWH + score head.
    pub fn load(root: &Path, model: Model<'a>) -> Result<Self, ModelError> {
        let bytes = read(root, &model)?;
        let format = tract_tflite::tflite();
        let proto = format
            .proto_model_for_read(&mut bytes.as_slice())
            .map_err(|_| ModelError::Graph)?;
        let shape = input_shape(proto.root())?;
        let graph = format
            .model_for_proto_model(&proto)
            .map_err(|_| ModelError::Graph)?;
        let input_type = signed(
            graph
                .input_fact(0)
                .map_err(|_| ModelError::Shape)?
                .datum_type,
        )?;
        let rows = output_rows(&graph, model.labels.len())?;
        let head = Head::new(shape, model.labels, rows)?;
        let plan = graph
            .into_optimized()
            .and_then(|g| g.into_runnable())
            .map_err(|_| ModelError::Graph)?;
        Ok(Self {
            input: Vec::new(),
            table: UnitRgb::quantized(input_type.zp_scale()),
            plan,
            shape,
            input_type,
            head,
        })
    }

    /// Caller supplies the model's quantized RGB samples, row-major NHWC.
    pub fn infer(&mut self, rgb: &[i8]) -> Result<&[Detection<'a>], ModelError> {
        if rgb.len() != self.shape.iter().product::<usize>() {
            return Err(ModelError::Length);
        }
        self.decode_result(self.execute(rgb))
    }

    /// Run a limited-range BT.601 crop on a model trained for RGB in [0,1].
    /// Boxes leave this boundary in camera coordinates, never tensor coordinates.
    pub fn detect(
        &mut self,
        frame: &I420<'_>,
        region: Rect,
        masks: &Masks,
    ) -> Result<impl Iterator<Item = Detection<'a>>, ModelError> {
        let [_, h, w, _] = self.shape;
        let crop = frame.prepare(region, (w, h), &self.table, &mut self.input)?;
        let rows = self.decode_result(self.execute(&self.input))?;
        Ok(rows.iter().copied().filter_map(move |mut row| {
            row.bbox = crop.project(row.bbox)?;
            (!masks.rejects(row.label, row.bbox)).then_some(row)
        }))
    }

    fn decode_result(
        &mut self,
        result: TractResult<Tensor>,
    ) -> Result<&[Detection<'a>], ModelError> {
        let result = result.map_err(|_| ModelError::Run)?;
        let data = result
            .try_as_plain_ram()
            .and_then(|v| v.as_slice::<f32>())
            .map_err(|_| ModelError::Run)?;
        self.head.decode(data)
    }

    fn execute(&self, rgb: &[i8]) -> TractResult<Tensor> {
        let mut input = Tensor::zero_dt(self.input_type, &self.shape)?;
        input
            .try_as_plain_ram_mut()?
            .as_slice_mut::<i8>()?
            .copy_from_slice(rgb);
        let outputs = self.plan.run(tvec!(input.into()))?;
        let [output] = outputs.as_slice() else {
            tract_tflite::internal::bail!("expected single output")
        };
        Ok(output.cast_to::<f32>()?.into_owned())
    }
}

fn output_rows(graph: &TypedModel, classes: usize) -> Result<usize, ModelError> {
    if graph
        .output_outlets()
        .map_err(|_| ModelError::Output)?
        .len()
        != 1
    {
        return Err(ModelError::Output);
    }
    let out = graph.output_fact(0).map_err(|_| ModelError::Output)?;
    signed(out.datum_type)?;
    head_rows(out.shape.as_concrete(), classes)
}

fn head_rows(shape: Option<&[usize]>, classes: usize) -> Result<usize, ModelError> {
    let (channels, rows) = match shape {
        Some(&[1, channels, rows]) => (channels, rows),
        Some(&[1, 1, 1, channels]) => (channels, 1),
        _ => return Err(ModelError::Output),
    };
    check_head(channels, rows, classes)
}

impl<'a> super::DetectorBackend<'a> for Legacy<'a> {
    type Sample = i8;
    fn infer(&mut self, rgb: &[i8]) -> Result<&[Detection<'a>], ModelError> {
        self.infer(rgb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // @REQ-DET-003
    #[test]
    fn signed_tensor_requires_finite_positive_scale_and_valid_zero() {
        assert_eq!(signed(DatumType::I8), Err(ModelError::Quantization));
        for (zero_point, scale) in [
            (128, 1.),
            (-129, 1.),
            (0, -1.),
            (0, 0.),
            (0, f32::NAN),
            (0, f32::INFINITY),
        ] {
            let dt = DatumType::QI8(QParams::ZpScale { zero_point, scale });
            assert_eq!(signed(dt), Err(ModelError::Quantization));
        }
    }

    // @REQ-DET-003
    #[test]
    fn head_must_fit_decoder_before_plan_compilation() {
        assert_eq!(head_rows(Some(&[1, 6, 32768]), 2), Ok(32768));
        for shape in [
            None,
            Some(&[1, 5, 1][..]),
            Some(&[1, 6, 32769]),
            Some(&[1, 6, 0]),
            Some(&[2, 6, 5]),
            Some(&[1, 1, 2, 6]),
        ] {
            assert_eq!(head_rows(shape, 2), Err(ModelError::Output));
        }
    }
}
