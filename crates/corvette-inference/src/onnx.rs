//! Optional ONNX Runtime CPU sessions for reviewed, self-contained FP32 models.
use super::{
    Detection, DetectorBackend, Model, ModelError,
    model::{Head, check_head, read, validate_rgb},
};
use ort::{
    session::Session,
    value::{Outlet, TensorElementType, TensorRef},
};
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Cpu,
    Cuda,
    TensorRt,
    CoreMl,
    OpenVino,
    Rocm,
}

// This build registers CPU only. Never silently turn a hardware request
// into a CPU session, even if the system library contains other providers.
fn select(requested: Provider, fallback: bool) -> Result<Provider, ModelError> {
    if requested != Provider::Cpu {
        tracing::warn!(
            ?requested,
            fallback,
            "ONNX provider unavailable in CPU build"
        );
        if !fallback {
            return Err(ModelError::Unavailable(requested));
        }
    }
    Ok(Provider::Cpu)
}

pub struct Onnx<'a> {
    session: Session,
    provider: Provider,
    shape: [usize; 4],
    head: Head<'a>,
    last_latency: Option<Duration>,
}

// ort allows one environment per process, even after a session is dropped.
static ENVIRONMENT: LazyLock<Option<ort::environment::Environment>> = LazyLock::new(|| {
    // Trusted process setting, never a model path. Avoid ort's implicit
    // library search and panic when the library isn't installed.
    let path = PathBuf::from(std::env::var_os("ORT_DYLIB_PATH")?);
    if !path.is_absolute() {
        return None;
    }
    ort::init_from(path)
        .ok()?
        .with_telemetry(false)
        .build()
        .ok()
});

fn cpu_session(bytes: &[u8]) -> Result<Session, ModelError> {
    let env = ENVIRONMENT.as_ref().ok_or(ModelError::Runtime)?;
    Session::builder(env)
        .map_err(|_| ModelError::Runtime)?
        .with_intra_threads(1)
        .map_err(|_| ModelError::Runtime)?
        .commit_from_memory(bytes)
        .map_err(|_| ModelError::Graph)
}

fn dimensions<const N: usize>(ports: &[Outlet]) -> Option<[usize; N]> {
    let [port] = ports else { return None };
    let ty = port.dtype();
    if ty.tensor_type() != Some(TensorElementType::Float32) {
        return None;
    }
    let shape: &[i64; N] = ty.tensor_shape()?.as_ref().try_into().ok()?;
    // Reject symbolic dimensions (-1) and sizes that don't fit this host.
    let mut dims = [0; N];
    for (dim, &value) in dims.iter_mut().zip(shape) {
        *dim = usize::try_from(value).ok()?;
    }
    Some(dims)
}

impl<'a> Onnx<'a> {
    /// One NCHW image and one [1,4+C,N] pixel CXCYWH and class score head.
    pub fn load(
        root: &Path,
        model: Model<'a>,
        requested: Provider,
        fallback: bool,
    ) -> Result<Self, ModelError> {
        let provider = select(requested, fallback)?;
        let session = cpu_session(&read(root, &model)?)?;
        let shape = dimensions(session.inputs()).ok_or(ModelError::Shape)?;
        let [batch, c, h, w] = shape;
        let nhwc = validate_rgb([batch, h, w, c])?;
        let Some([1, channels, rows]) = dimensions(session.outputs()) else {
            return Err(ModelError::Output);
        };
        let rows = check_head(channels, rows, model.labels.len())?;
        let head = Head::new(nhwc, model.labels, rows)?;
        Ok(Self {
            session,
            shape,
            head,
            provider,
            last_latency: None,
        })
    }
    pub fn provider(&self) -> Provider {
        self.provider
    }
    /// Duration of the last native run, excluding preprocessing and NMS.
    pub fn last_latency(&self) -> Option<Duration> {
        self.last_latency
    }
}

impl<'a> DetectorBackend<'a> for Onnx<'a> {
    type Sample = f32;
    fn infer(&mut self, rgb: &[f32]) -> Result<&[Detection<'a>], ModelError> {
        let input =
            TensorRef::from_array_view((self.shape, rgb)).map_err(|_| ModelError::Length)?;
        let start = Instant::now();
        let run = self.session.run(ort::inputs![input]);
        self.last_latency = Some(start.elapsed());
        let result = run.map_err(|_| ModelError::Run)?;
        let (_, data) = result[0]
            .try_extract_tensor::<f32>()
            .map_err(|_| ModelError::Output)?;
        self.head.decode(data)
    }
}
