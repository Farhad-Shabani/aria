use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use aria_kit::backend::ModelDownload;
use aria_kit::backend::download::{self, DownloadError, Stop};
use signal_hook::consts::SIGINT;

use super::SetupError;

pub(super) use aria_kit::backend::download::partial;

/// Downloads `file` to `dest` unless it is already there. `meter` lets curl
/// draw its bar on the terminal; `received` gets the byte count on disk so
/// far either way, and an error from it ends the transfer.
pub(super) fn fetch(
    file: &ModelDownload,
    dest: &Path,
    meter: bool,
    received: &mut dyn FnMut(u64) -> Result<(), SetupError>,
) -> Result<(), SetupError> {
    watched(received, |received| {
        download::fetch(file, dest, meter, received, &CtrlC)
    })
}

/// Downloads a bzip2 tarball and extracts one member of it to `dest`.
pub(super) fn fetch_member(
    file: &ModelDownload,
    member: &str,
    dest: &Path,
    meter: bool,
    received: &mut dyn FnMut(u64) -> Result<(), SetupError>,
) -> Result<(), SetupError> {
    watched(received, |received| {
        download::fetch_member(file, member, dest, meter, received, &CtrlC)
    })
}

/// Preserve the callback error when it stops a transfer.
fn watched(
    received: &mut dyn FnMut(u64) -> Result<(), SetupError>,
    transfer: impl FnOnce(&mut dyn FnMut(u64) -> ControlFlow<()>) -> Result<(), DownloadError>,
) -> Result<(), SetupError> {
    let mut unwatched = None;
    let transferred = transfer(&mut |bytes| match received(bytes) {
        Ok(()) => ControlFlow::Continue(()),
        Err(error) => {
            unwatched = Some(error);
            ControlFlow::Break(())
        }
    });
    match (transferred, unwatched) {
        (Err(DownloadError::Interrupted { .. }), Some(error)) => Err(error),
        (transferred, _) => Ok(transferred?),
    }
}

struct CtrlC;

impl Stop for CtrlC {
    fn arm(&self) -> io::Result<impl Fn() -> bool + '_> {
        let interrupt = Interrupt::arm()?;
        Ok(move || interrupt.raised())
    }
}

/// Ctrl-C ends the transfer instead of the program, because the child runs
/// in its own process group and would otherwise keep downloading unparented.
/// signal-hook cannot give SIGINT its default action back once it installs a
/// handler, so the handlers stay for the process and `TERMINATE` decides
/// which one acts: outside a transfer Ctrl-C still ends the program.
struct Interrupt;

/// True whenever no transfer is running, so the default action applies.
static TERMINATE: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static CANCELLED: OnceLock<Arc<AtomicBool>> = OnceLock::new();

impl Interrupt {
    fn arm() -> io::Result<Self> {
        let terminate = match TERMINATE.get() {
            Some(flag) => flag,
            None => {
                let terminate = Arc::new(AtomicBool::new(true));
                let cancelled = Arc::new(AtomicBool::new(false));
                // Registered first so it acts first: a raised `TERMINATE`
                // ends the process before the flag below is ever read.
                signal_hook::flag::register_conditional_default(SIGINT, Arc::clone(&terminate))?;
                signal_hook::flag::register(SIGINT, Arc::clone(&cancelled))?;
                let _ = CANCELLED.set(cancelled);
                TERMINATE.get_or_init(|| terminate)
            }
        };
        Self::cancelled().store(false, Ordering::SeqCst);
        terminate.store(false, Ordering::SeqCst);
        Ok(Self)
    }

    fn raised(&self) -> bool {
        Self::cancelled().load(Ordering::SeqCst)
    }

    fn cancelled() -> &'static Arc<AtomicBool> {
        CANCELLED.get_or_init(|| Arc::new(AtomicBool::new(false)))
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        if let Some(terminate) = TERMINATE.get() {
            terminate.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::ExitStatus;

    use std::os::unix::process::ExitStatusExt;

    use super::*;

    fn breaking(
        ended: DownloadError,
    ) -> impl FnOnce(&mut dyn FnMut(u64) -> ControlFlow<()>) -> Result<(), DownloadError> {
        move |received| {
            assert!(received(1).is_break());
            Err(ended)
        }
    }

    #[test]
    fn a_progress_error_replaces_only_the_stop_it_caused() {
        let mut refuse = |_| Err(SetupError::NotATerminal);
        let stopped = DownloadError::Interrupted {
            part: PathBuf::from("model.onnx.part"),
        };
        let failed = DownloadError::Command {
            command: "curl".to_owned(),
            status: ExitStatus::from_raw(1 << 8),
        };

        let after_stop = watched(&mut refuse, breaking(stopped));
        let after_failure = watched(&mut refuse, breaking(failed));

        assert!(
            matches!(after_stop, Err(SetupError::NotATerminal)),
            "{after_stop:?}"
        );
        assert!(
            matches!(
                after_failure,
                Err(SetupError::Download(DownloadError::Command { .. }))
            ),
            "{after_failure:?}"
        );
    }

    #[test]
    fn a_stopped_download_says_how_to_resume() {
        let error = SetupError::from(DownloadError::Interrupted {
            part: PathBuf::from("model.onnx.part"),
        });

        assert!(
            error.to_string().contains("rerun `aria setup` to resume"),
            "{error}"
        );
    }
}
