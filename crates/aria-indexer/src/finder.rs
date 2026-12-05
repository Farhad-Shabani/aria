use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aria_kit::cancel::{CancelToken, Deadline};
use aria_platform::delivery::Destination;
use aria_primitives::error_chain;
use aria_settings::Directory;

use crate::project::{Project, ProjectResolver};

/// How long a press's whole lookup may take: the folder finder, root
/// resolution and the fallback (F2).
pub const LOOKUP_BUDGET: Duration = Duration::from_millis(150);

type Lookup = Box<dyn Fn(Option<&Destination>, Instant, &CancelToken) -> Option<PathBuf> + Send>;

/// Hands each press's lookup to the thread that finds its project, so no
/// press waits on a folder lookup or a slow mount.
#[derive(Clone, Default)]
pub(crate) struct ProjectFinder {
    shared: Arc<Shared>,
}

/// The finder's thread. Dropping it stops the thread and waits for it.
pub struct FinderThread {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
}

#[derive(Default)]
struct Slot {
    /// One press at a time asks. A newer one replaces it, and the dropped
    /// reply tells the older press it has none.
    queued: Option<Job>,
    /// The job running now, so a stop can cut it short.
    running: Option<CancelToken>,
    stopping: bool,
}

/// What one press asks the finder for.
pub(crate) struct Job {
    pub(crate) wanted: Wanted,
    pub(crate) destination: Option<Destination>,
    /// F2's deadline, from press start.
    pub(crate) deadline: Instant,
    pub(crate) cancel: CancelToken,
    pub(crate) reply: mpsc::Sender<Option<Project>>,
}

pub(crate) enum Wanted {
    /// The project of the folder the destination works in, else
    /// `fallback`'s (F6).
    InFront {
        fallback: Option<Directory>,
    },
    Folder(Directory),
}

impl ProjectFinder {
    pub(crate) fn spawn(&self, resolver: ProjectResolver) -> std::io::Result<FinderThread> {
        self.spawn_with(
            resolver,
            Box::new(|destination, deadline, cancel| destination?.working_folder(deadline, cancel)),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_lookup(
        runtime: &Arc<crate::registry::Runtime>,
        lookup: impl Fn(Option<&Destination>, Instant, &CancelToken) -> Option<PathBuf> + Send + 'static,
    ) -> FinderThread {
        runtime.spawn_finder_with(lookup)
    }

    pub(crate) fn spawn_with(
        &self,
        resolver: ProjectResolver,
        lookup: Lookup,
    ) -> std::io::Result<FinderThread> {
        let shared = Arc::clone(&self.shared);
        let thread = std::thread::Builder::new()
            .name("aria-project-finder".into())
            .spawn(move || shared.run(&resolver, &lookup))?;
        Ok(FinderThread {
            shared: Arc::clone(&self.shared),
            thread: Some(thread),
        })
    }

    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.shared.slot().running.is_some()
    }

    /// Queues `job` in place of any job still queued. A stopped finder drops
    /// it, so its press has none.
    pub(crate) fn submit(&self, job: Job) {
        let mut slot = self.shared.slot();
        if slot.stopping {
            return;
        }
        slot.queued = Some(job);
        drop(slot);
        self.shared.wake.notify_one();
    }
}

impl Drop for FinderThread {
    fn drop(&mut self) {
        {
            let mut slot = self.shared.slot();
            slot.stopping = true;
            slot.queued = None;
            if let Some(running) = &slot.running {
                running.cancel();
            }
        }
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("project finder terminated unexpectedly");
        }
    }
}

impl Shared {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, resolver: &ProjectResolver, lookup: &Lookup) {
        while let Some(job) = self.next() {
            let found = catch_unwind(AssertUnwindSafe(|| find(resolver, lookup, &job)))
                .unwrap_or_else(|_| {
                    tracing::error!("project lookup panicked");
                    None
                });
            self.slot().running = None;
            // A press that ended or was cancelled dropped its receiver (F2b).
            let _ = job.reply.send(found);
        }
    }

    fn next(&self) -> Option<Job> {
        let mut slot = self.slot();
        loop {
            if slot.stopping {
                return None;
            }
            if let Some(job) = slot.queued.take() {
                slot.running = Some(job.cancel.clone());
                return Some(job);
            }
            slot = self.wake.wait(slot).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// The press's project, if it resolves by its deadline (F2). The fallback
/// stands in only when no folder was found (F6).
fn find(resolver: &ProjectResolver, lookup: &Lookup, job: &Job) -> Option<Project> {
    let wanted = || !job.cancel.is_cancelled() && Instant::now() < job.deadline;
    if !wanted() {
        return None;
    }
    let resolve = |folder: &Path| {
        let left = job.deadline.checked_duration_since(Instant::now())?;
        resolver
            .resolve(folder, Deadline::after(left), &job.cancel)
            .inspect_err(|error| {
                tracing::debug!(error = %error_chain(error), "press project not resolved");
            })
            .ok()
            .flatten()
    };
    let project = match &job.wanted {
        Wanted::InFront { fallback } => {
            match lookup(job.destination.as_ref(), job.deadline, &job.cancel) {
                Some(folder) => resolve(&folder),
                None => fallback
                    .as_ref()
                    .and_then(|fallback| resolve(fallback.as_path())),
            }
        }
        Wanted::Folder(folder) => resolve(folder.as_path()),
    };
    project.filter(|_| wanted())
}
