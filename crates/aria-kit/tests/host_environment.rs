//! Its own test binary, so ONNX Runtime starts fresh: the host's environment
//! is the process's only one.

#![cfg(not(target_family = "wasm"))]

use aria_kit::backend::onnx::{environment, session_builder, set_environment};
use aria_kit::voice_activity::SileroVad;
use ort::value::Tensor;

// MatMul, Add and Relu on fixed shapes, all of which CoreML takes.
const MATMUL: &[u8] = include_bytes!("fixtures/matmul.onnx");

#[test]
fn engines_load_in_a_host_environment_without_its_providers() {
    let host = ort::init();
    #[cfg(target_os = "macos")]
    let host = host.with_execution_providers([ort::ep::CoreML::default().build()]);
    let host = host.build().expect("the host builds the first environment");
    set_environment(host).expect("aria holds no environment yet");

    SileroVad::load().expect("silero loads in the host's environment");
    assert!(set_environment(environment().unwrap()).is_err());

    let profile = tempfile::tempdir().unwrap();
    let mut session = session_builder()
        .and_then(|builder| {
            builder
                .with_profiling(profile.path().join("run"))
                .map_err(ort::Error::from)
        })
        .and_then(|mut builder| builder.commit_from_memory(MATMUL))
        .unwrap();
    let input = Tensor::from_array(([1_usize, 4], vec![1.0_f32; 4])).unwrap();
    session.run(ort::inputs!["x" => input]).unwrap();
    let report = std::fs::read_to_string(session.end_profiling().unwrap()).unwrap();

    assert!(report.contains("CPUExecutionProvider"), "{report}");
    assert!(!report.contains("CoreMLExecutionProvider"), "{report}");
}
