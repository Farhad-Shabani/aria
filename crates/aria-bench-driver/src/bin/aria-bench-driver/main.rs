mod build;
#[cfg(feature = "latency-bench")]
mod daemon;
mod decode;
#[cfg(feature = "latency-bench")]
mod delivery;
mod engine;
#[cfg(feature = "latency-bench")]
mod latency;
#[cfg(feature = "latency-bench")]
mod marks;
mod pipeline;
#[cfg(feature = "latency-bench")]
mod replay;
mod run;
#[cfg(test)]
mod scripted;
mod vocabulary;

use std::path::Path;
use std::process::ExitCode;

use aria_bench_driver::{DriverExit, JobError, JobKind, read_job_kind};

#[derive(Debug, thiserror::Error)]
#[error("unsupported: {0}")]
pub(crate) struct Unsupported(pub(crate) String);

#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error("{0:#}")]
    Usage(anyhow::Error),
    #[error(transparent)]
    Unsupported(#[from] Unsupported),
    #[error("{0:#}")]
    Failed(anyhow::Error),
}

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    let (Some(job), None) = (arguments.next(), arguments.next()) else {
        eprintln!("usage: aria-bench-driver JOB");
        return DriverExit::Usage.into();
    };
    // A hosted daemon asks a fresh copy of its own executable whether macOS
    // trusts it to type, as the `aria` binary answers.
    if job == aria_platform::accessibility::CHECK_SUBCOMMAND {
        std::process::exit(aria_platform::accessibility::Trust::in_process().exit_code());
    }
    // The bench reads stderr as the reason a job failed or was refused.
    aria_stt::whisper::install_logging_hooks();
    let home = match aria_kit::primitives::user_home::resolve() {
        Ok(home) => home,
        Err(error) => {
            eprintln!("aria-bench-driver: home: {error}");
            return DriverExit::Failed.into();
        }
    };
    let ended = match run_job(Path::new(&job), &home) {
        Ok(()) => DriverExit::Complete,
        Err(failure) => {
            eprintln!("aria-bench-driver: {failure}");
            match failure {
                Failure::Usage(_) => DriverExit::Usage,
                Failure::Unsupported(_) => DriverExit::Unsupported,
                Failure::Failed(_) => DriverExit::Failed,
            }
        }
    };
    ended.into()
}

fn run_job(job: &Path, home: &Path) -> Result<(), Failure> {
    match read_job_kind(job).map_err(job_failure)? {
        JobKind::Accuracy => run::run(job, home),
        #[cfg(feature = "latency-bench")]
        JobKind::Latency => latency::run(job, home),
        #[cfg(not(feature = "latency-bench"))]
        JobKind::Latency => Err(Unsupported(
            "this driver was built without latency-bench, so it runs no latency job".to_owned(),
        )
        .into()),
    }
}

pub(crate) fn job_failure(error: JobError) -> Failure {
    match error {
        JobError::Unsupported { .. } | JobError::Unreadable { .. } => {
            Failure::Unsupported(Unsupported(error.to_string()))
        }
        JobError::Io { .. } | JobError::Encode { .. } => Failure::Failed(error.into()),
        JobError::Malformed { .. } | JobError::Invalid(_) => Failure::Usage(error.into()),
    }
}

#[cfg(test)]
fn write_entry(path: &std::path::Path, bytes: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}
