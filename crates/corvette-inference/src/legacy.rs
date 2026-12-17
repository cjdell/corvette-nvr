//! CPU-only INT8 TFLite. Only reviewed model digests are trusted; tract is not
//! a sandbox for user-supplied graphs. No network or camera access here.
#![deny(unsafe_code)]
use super::{Decoder, Detection, Output};
use std::{path::Path, sync::Arc};
use tract_tflite::prelude::*;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    #[error("model file unavailable or not confined")]
    File,
    #[error("model exceeds size limit")]
    Size,
    #[error("model digest mismatch")]
    Digest,
    #[error("invalid or unsupported TFLite graph")]
    Graph,
    #[error("expected one bounded NHWC input with batch one")]
    Shape,
    #[error("expected three input channels")]
    Channels,
    #[error("expected signed INT8 quantization")]
    Quantization,
    #[error("invalid output layout or labels")]
    Output,
    #[error("input length does not match the model")]
    Length,
    #[error("CPU inference failed")]
    Run,
}

/// Trust policy belongs to the caller. Never take a digest from the model directory.
pub struct Model<'a> {
    pub file: &'a str,
    pub sha256: &'a str,
    pub labels: &'a [&'a str],
}

pub const MARKER: Model<'static> = Model {
    file: "marker.tflite",
    sha256: "ecd676adfb35109f3f999336b0cbf453ab50ebed8460def0577f6edf804530d7",
    labels: &["marker"],
};

pub struct Legacy<'a> {
    plan: Arc<TypedRunnableModel>,
    shape: [usize; 4],
    input_type: DatumType,
    rows: usize,
    decoder: Decoder<'a>,
}

fn read(root: &Path, model: &Model<'_>) -> Result<Vec<u8>, ModelError> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let file = Path::new(model.file);
    if file.file_name() != Some(file.as_os_str()) {
        return Err(ModelError::File);
    }
    corvette_security::confine_relative_path(root, file).map_err(|_| ModelError::File)?;
    let flags = OFlags::RDONLY
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW);
    let base =
        open(root, flags.union(OFlags::DIRECTORY), Mode::empty()).map_err(|_| ModelError::File)?;
    let fd = openat(base, file, flags.union(OFlags::NONBLOCK), Mode::empty())
        .map_err(|_| ModelError::File)?;
    let source = std::fs::File::from(fd);
    if !source.metadata().is_ok_and(|m| m.is_file()) {
        return Err(ModelError::File);
    }
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    source
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ModelError::File)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(ModelError::Size);
    }
    if format!("{:x}", Sha256::digest(&bytes)) != model.sha256 {
        return Err(ModelError::Digest);
    }
    Ok(bytes)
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
    match shape {
        [1, 1..=1024, 1..=1024, 3] => Ok(shape),
        [1, 1..=1024, 1..=1024, _] => Err(ModelError::Channels),
        _ => Err(ModelError::Shape),
    }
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
        let decoder = Decoder::new((shape[2], shape[1]), model.labels, &[], 0.5, 0.5)
            .map_err(|_| ModelError::Output)?;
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
        let plan = graph
            .into_optimized()
            .and_then(|g| g.into_runnable())
            .map_err(|_| ModelError::Graph)?;
        Ok(Self {
            plan,
            shape,
            input_type,
            rows,
            decoder,
        })
    }

    /// Caller supplies the model's quantized RGB samples, row-major NHWC.
    pub fn infer(&mut self, rgb: &[i8]) -> Result<&[Detection<'a>], ModelError> {
        if rgb.len() != self.shape.iter().product::<usize>() {
            return Err(ModelError::Length);
        }
        let result = self.execute(rgb).map_err(|_| ModelError::Run)?;
        let data = result
            .try_as_plain_ram()
            .and_then(|v| v.as_slice::<f32>())
            .map_err(|_| ModelError::Run)?;
        self.decoder
            .decode(Output::YoloV8V9 {
                rows: self.rows,
                data,
            })
            .map_err(|_| ModelError::Output)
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
    if channels != super::decode::score_channels(classes)
        || !matches!(rows, 1..=super::decode::MAX_ROWS)
    {
        return Err(ModelError::Output);
    }
    Ok(rows)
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
