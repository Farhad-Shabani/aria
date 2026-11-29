//! The process's ONNX Runtime environment, and the builder every Aria session
//! starts from.

use std::sync::{Mutex, PoisonError};

use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::{AutoDevicePolicy, SessionBuilder};

// ort allows one environment per process and never builds a second, even
// after the first drops. So the first stays here for the life of the process.
static ENVIRONMENT: Mutex<Option<Environment>> = Mutex::new(None);

/// The environment to pass to an engine library that builds its own sessions.
/// The first call builds it, unless a host handed one to [`set_environment`].
pub fn environment() -> ort::Result<Environment> {
    let mut slot = ENVIRONMENT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(environment) = slot.as_ref() {
        return Ok(environment.clone());
    }
    let environment = ort::init().build()?;
    *slot = Some(environment.clone());
    Ok(environment)
}

/// Builds every later session in `environment`, for a host that built its own
/// with `ort::init`. Call it before loading any engine, since ort refuses to
/// build a second one. Returns `environment` back when Aria already holds one.
pub fn set_environment(environment: Environment) -> Result<(), Environment> {
    let mut slot = ENVIRONMENT.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.is_some() {
        return Err(environment);
    }
    *slot = Some(environment);
    Ok(())
}

/// A session builder in [`environment`], on the CPU.
pub fn session_builder() -> ort::Result<SessionBuilder> {
    // ort's default policy registers CoreML on macOS, which runs these models
    // slower than the CPU and changes their output. parakeet-rs sets the same.
    Session::builder(&environment()?)?
        .with_auto_device(AutoDevicePolicy::PreferCPU)
        .map_err(ort::Error::from)
        .and_then(without_environment_providers)
}

/// Leaves out the providers a host registered on the environment, so a
/// session runs only on the ones its own builder names.
pub fn without_environment_providers(builder: SessionBuilder) -> ort::Result<SessionBuilder> {
    builder
        .with_no_environment_execution_providers()
        .map_err(ort::Error::from)
}

#[cfg(test)]
mod tests {
    use ort::value::Tensor;

    use super::*;

    // MatMul, Add and Relu on fixed shapes, all of which CoreML takes.
    const MATMUL: &[u8] = include_bytes!("../../tests/fixtures/matmul.onnx");

    #[test]
    fn every_call_returns_the_one_environment() {
        environment().unwrap();
        environment().unwrap();
    }

    #[test]
    fn a_session_runs_on_the_cpu_alone() {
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
}
