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
/// resolution and the fallback.
pub(crate) const LOOKUP_BUDGET: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    Off,
    Preset,
    Pending,
    Found(Duration),
    Fallback(Duration),
    NoProject(Duration),
    TimedOut(Duration),
    Cancelled(Duration),
    Superseded,
    Failed(Duration),
}

pub(crate) struct Reply {
    pub(crate) project: Option<Project>,
    pub(crate) lookup: Lookup,
}

type Finder = Box<dyn Fn(Option<&Destination>, Instant, &CancelToken) -> Option<PathBuf> + Send>;

/// Hands each press's lookup to the thread that finds its project, so no
/// press waits on a folder lookup or a slow mount.
#[derive(Default)]
pub(crate) struct ProjectFinder {
    shared: Arc<Shared>,
}

/// Dropping it stops the thread and waits for it.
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
    /// The one job waiting to run. A newer press's job replaces it, and the
    /// dropped reply tells the older press it has no project.
    queued: Option<Job>,
    /// The job running now, so a stop can cut it short.
    running: Option<CancelToken>,
    stopping: bool,
}

pub(crate) struct Job {
    pub(crate) wanted: Wanted,
    pub(crate) destination: Option<Destination>,
    pub(crate) captured: Instant,
    pub(crate) deadline: Instant,
    pub(crate) cancel: CancelToken,
    pub(crate) reply: mpsc::Sender<Reply>,
}

pub(crate) enum Wanted {
    /// The project of the folder the destination works in, else
    /// `fallback`'s.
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

    pub(crate) fn spawn_with(
        &self,
        resolver: ProjectResolver,
        lookup: Finder,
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
    /// it, so its press gets no project.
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

    fn run(&self, resolver: &ProjectResolver, lookup: &Finder) {
        while let Some(job) = self.next() {
            let found = catch_unwind(AssertUnwindSafe(|| find(resolver, lookup, &job)))
                .unwrap_or_else(|_| {
                    tracing::error!("project lookup panicked");
                    Reply {
                        project: None,
                        lookup: Lookup::Failed(job.captured.elapsed()),
                    }
                });
            self.slot().running = None;
            // A press that ended or was cancelled dropped its receiver.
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

/// The press's project, if it resolves by its deadline. The fallback
/// stands in only when no folder was found.
fn find(resolver: &ProjectResolver, lookup: &Finder, job: &Job) -> Reply {
    let check_stop = || {
        if job.cancel.is_cancelled() {
            Some(Lookup::Cancelled(job.captured.elapsed()))
        } else if Instant::now() >= job.deadline {
            Some(Lookup::TimedOut(job.captured.elapsed()))
        } else {
            None
        }
    };
    if let Some(stopped) = check_stop() {
        return Reply {
            project: None,
            lookup: stopped,
        };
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
    let (project, from_fallback) = match &job.wanted {
        Wanted::InFront { fallback } => {
            match lookup(job.destination.as_ref(), job.deadline, &job.cancel) {
                Some(folder) => (resolve(&folder), false),
                None => {
                    if let Some(stopped) = check_stop() {
                        return Reply {
                            project: None,
                            lookup: stopped,
                        };
                    }
                    let project = fallback
                        .as_ref()
                        .and_then(|fallback| resolve(fallback.as_path()));
                    (project, true)
                }
            }
        }
        Wanted::Folder(folder) => (resolve(folder.as_path()), false),
    };
    if let Some(stopped) = check_stop() {
        return Reply {
            project: None,
            lookup: stopped,
        };
    }
    let elapsed = job.captured.elapsed();
    match project {
        Some(project) => Reply {
            project: Some(project),
            lookup: if from_fallback {
                Lookup::Fallback(elapsed)
            } else {
                Lookup::Found(elapsed)
            },
        },
        None => Reply {
            project: None,
            lookup: Lookup::NoProject(elapsed),
        },
    }
}
