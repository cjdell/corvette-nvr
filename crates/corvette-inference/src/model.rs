//! Shared contract for trusted, self-contained, digest-pinned detector graphs.
use super::{Decoder, Detection, Output};
use std::path::Path;

pub trait DetectorBackend<'a> {
    type Sample;
    /// Run one image in model order. Results borrow the worker's scratch space.
    fn infer(&mut self, rgb: &[Self::Sample]) -> Result<&[Detection<'a>], ModelError>;
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    #[error("model file unavailable or not confined")]
    File,
    #[error("model exceeds size limit")]
    Size,
    #[error("model digest mismatch")]
    Digest,
    #[error("invalid or unsupported model graph")]
    Graph,
    #[error("expected one bounded RGB input with batch one")]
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
    #[cfg(feature = "onnx")]
    #[error("ONNX Runtime unavailable; check ORT_DYLIB_PATH and API version")]
    Runtime,
    #[cfg(feature = "onnx")]
    #[error("ONNX provider {0:?} unavailable in CPU build; fallback disabled")]
    Unavailable(super::onnx::Provider),
}

/// Trust policy belongs to the caller. Never take a digest from the model directory.
pub struct Model<'a> {
    pub file: &'a str,
    pub sha256: &'a str,
    pub labels: &'a [&'a str],
}

pub(super) fn read(root: &Path, model: &Model<'_>) -> Result<Vec<u8>, ModelError> {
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

pub(super) fn validate_rgb(shape: [usize; 4]) -> Result<[usize; 4], ModelError> {
    match shape {
        [1, 1..=1024, 1..=1024, 3] => Ok(shape),
        [1, 1..=1024, 1..=1024, _] => Err(ModelError::Channels),
        _ => Err(ModelError::Shape),
    }
}

pub(super) fn check_head(
    channels: usize,
    rows: usize,
    classes: usize,
) -> Result<usize, ModelError> {
    if channels != super::decode::score_channels(classes)
        || !matches!(rows, 1..=super::decode::MAX_ROWS)
    {
        return Err(ModelError::Output);
    }
    Ok(rows)
}

pub(super) struct Head<'a> {
    decoder: Decoder<'a>,
    rows: usize,
}
impl<'a> Head<'a> {
    pub(super) fn new(
        [_, height, width, _]: [usize; 4],
        labels: &[&'a str],
        rows: usize,
    ) -> Result<Self, ModelError> {
        let decoder =
            Decoder::new((width, height), labels, &[], 0.5, 0.5).map_err(|_| ModelError::Output)?;
        Ok(Self { decoder, rows })
    }
    pub(super) fn decode(&mut self, data: &[f32]) -> Result<&[Detection<'a>], ModelError> {
        self.decoder
            .decode(Output::YoloV8V9 {
                rows: self.rows,
                data,
            })
            .map_err(|_| ModelError::Output)
    }
}
