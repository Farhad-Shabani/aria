use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aria_kit::cancel::{CancelToken, Deadline};
use aria_platform::delivery::Destination;
use aria_primitives::error_chain;
use aria_settings::Directory;

use crate::project::{Error, Project, ProjectResolver};

/// How long a press's whole lookup may take: the folder finder, root
/// resolution and the fallback.
pub(crate) const LOOKUP_BUDGET: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    Off,
    Preset,
    NotStarted,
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

impl Job {
    fn remaining(&self) -> Result<Duration, Error> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(Error::OutOfTime)
    }

    fn resolve(
        &self,
        resolver: &ProjectResolver,
        lookup: &Finder,
    ) -> Result<Option<(Project, bool)>, Error> {
        self.remaining()?;
        let found;
        let (folder, from_fallback) = match &self.wanted {
            Wanted::InFront { fallback } => {
                found = lookup(self.destination.as_ref(), self.deadline, &self.cancel);
                match found.as_deref() {
                    Some(folder) => (Some(folder), false),
                    None => (fallback.as_ref().map(Directory::as_path), true),
                }
            }
            Wanted::Folder(folder) => (Some(folder.as_path()), false),
        };
        let left = self.remaining()?;
        let Some(folder) = folder else {
            return Ok(None);
        };
        let result = resolver.resolve(folder, Deadline::after(left), &self.cancel);
        self.remaining()?;
        Ok(result?.map(|project| (project, from_fallback)))
    }
}

fn find(resolver: &ProjectResolver, lookup: &Finder, job: &Job) -> Reply {
    let result = job.resolve(resolver, lookup);
    let elapsed = job.captured.elapsed();
    let lookup = match result {
        Ok(Some((project, from_fallback))) => {
            return Reply {
                project: Some(project),
                lookup: if from_fallback {
                    Lookup::Fallback(elapsed)
                } else {
                    Lookup::Found(elapsed)
                },
            };
        }
        Ok(None) => Lookup::NoProject(elapsed),
        Err(Error::Cancelled) => Lookup::Cancelled(elapsed),
        Err(Error::OutOfTime) => Lookup::TimedOut(elapsed),
        Err(error) => {
            tracing::debug!(error = %error_chain(&error), "press project not resolved");
            Lookup::Failed(elapsed)
        }
    };
    Reply {
        project: None,
        lookup,
    }
}
