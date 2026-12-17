#![cfg(all(unix, feature = "onnx"))]
#![allow(clippy::expect_used)]
use corvette_inference::{
    DetectorBackend, Model, ModelError,
    legacy::{self, Legacy},
    onnx::{Onnx, Provider},
};
use std::path::Path;

const MARKER: Model<'static> = Model {
    file: "marker.onnx",
    sha256: "2f338eedb66d45a2f46d6970878d00d6935b01348ceb2d374e18f85be3564fd8",
    labels: &["marker"],
};

// @REQ-DET-002
#[test]
fn cpu_matches_reference_and_records_latency() {
    let root = Path::new("fixtures");
    let mut cpu = Onnx::load(root, MARKER, Provider::Cpu, false).expect("session");
    let mut baseline = Legacy::load(root, legacy::MARKER).expect("tract");
    assert_eq!(cpu.last_latency(), None);
    for n in [0, 191, 193] {
        assert_eq!(cpu.infer(&vec![0.; n]), Err(ModelError::Length));
    }
    for (x, y) in [(1, 4), (6, 0), (0, 6)] {
        let mut chw = [0.; 192];
        let mut hwc = [0; 192];
        for i in [0, 1, 8, 9] {
            let pixel = y * 8 + x + i;
            chw[pixel] = 1.;
            hwc[pixel * 3] = 64;
        }
        let expected = DetectorBackend::infer(&mut baseline, &hwc).expect("legacy run");
        assert_eq!(expected.len(), 1);
        assert_eq!(cpu.infer(&chw).expect("onnx run"), expected);
        assert!(cpu.last_latency().expect("timed").as_nanos() > 0);
        assert!(cpu.infer(&[0.; 192]).expect("blank").is_empty());
    }
}

// @REQ-DET-002
#[test]
fn accelerator_requests_never_silently_use_cpu() {
    let root = Path::new("fixtures");
    let log = tempfile::NamedTempFile::new().expect("diagnostics");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(log.reopen().expect("writer"))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let providers = [
        Provider::Cuda,
        Provider::TensorRt,
        Provider::CoreMl,
        Provider::OpenVino,
        Provider::Rocm,
    ];
    for provider in providers {
        assert_eq!(
            Onnx::load(root, MARKER, provider, false).err(),
            Some(ModelError::Unavailable(provider))
        );
        let mut cpu = Onnx::load(root, MARKER, provider, true).expect("explicit fallback");
        assert_eq!(cpu.provider(), Provider::Cpu);
        assert!(cpu.infer(&[0.; 192]).expect("run").is_empty());
    }
    let messages = std::fs::read_to_string(log.path()).expect("logs");
    for provider in providers {
        for fallback in [true, false] {
            assert!(
                messages.contains(&format!("requested={provider:?} fallback={fallback}")),
                "{messages}"
            );
        }
    }
}

// @REQ-DET-002
#[test]
fn confinement_digest_and_layout_are_checked_before_inference() {
    use sha2::{Digest, Sha256};
    let root = Path::new("fixtures");
    let reject = |model: Model<'_>| {
        Onnx::load(root, model, Provider::Cpu, true)
            .err()
            .expect("invalid model")
    };
    assert_eq!(
        reject(Model {
            file: "../fixtures/marker.onnx",
            ..MARKER
        }),
        ModelError::File
    );
    assert_eq!(
        reject(Model {
            sha256: "incorrect",
            ..MARKER
        }),
        ModelError::Digest
    );
    assert_eq!(
        reject(Model {
            labels: &["a", "b"],
            ..MARKER
        }),
        ModelError::Output
    );
    for (file, expected) in [
        ("dynamic.onnx", ModelError::Shape),
        ("channels.onnx", ModelError::Channels),
        ("dtype.onnx", ModelError::Shape),
        ("head.onnx", ModelError::Output),
        ("marker.tflite", ModelError::Graph),
    ] {
        let bytes = std::fs::read(root.join(file)).expect("test graph");
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        assert_eq!(
            reject(Model {
                file,
                sha256: &sha256,
                ..MARKER
            }),
            expected
        );
    }
}
