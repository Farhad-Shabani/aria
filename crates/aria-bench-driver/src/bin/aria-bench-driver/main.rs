mod build;
mod decode;
mod engine;
mod pipeline;
mod run;
#[cfg(test)]
mod scripted;
mod vocabulary;

use std::path::Path;
use std::process::ExitCode;

use aria_bench_driver::DriverExit;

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
    // The bench reads stderr as the reason a job failed or was refused.
    aria_stt::whisper::install_logging_hooks();
    let home = match aria_kit::primitives::user_home::resolve() {
        Ok(home) => home,
        Err(error) => {
            eprintln!("aria-bench-driver: home: {error}");
            return DriverExit::Failed.into();
        }
    };
    let ended = match run::run(Path::new(&job), &home) {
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

#[cfg(test)]
fn write_entry(path: &std::path::Path, bytes: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}
