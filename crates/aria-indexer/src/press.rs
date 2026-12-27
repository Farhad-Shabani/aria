use std::cell::{Cell, OnceCell};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::FavoredWords;
use aria_platform::delivery::Destination;
use aria_settings::Directory;

use crate::finder::{Job, LOOKUP_BUDGET, Lookup, Reply, Wanted};
use crate::project::Project;
use crate::registry::{PressState, Runtime};
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;

/// Settled project vocabulary state at the end of a press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressOutcome {
    pub project: Option<PathBuf>,
    pub lookup: Lookup,
    pub readiness: Option<Readiness>,
}

/// One press's project and the names it corrects with. Nothing here waits:
/// a press reads personal words until its project's names are ready.
pub struct PressVocabulary {
    runtime: Arc<Runtime>,
    /// What `find` asks for, and the time it has, until it asks.
    request: Option<(Wanted, Duration)>,
    answer: Answer,
    state: PressState,
    cancel: CancelToken,
}

#[derive(Default)]
struct Answer {
    reply: Option<mpsc::Receiver<Reply>>,
    settled: OnceCell<Reply>,
    queued: Cell<bool>,
}

impl Answer {
    fn poll(&self) -> Option<&Reply> {
        if let Some(reply) = self.settled.get() {
            return Some(reply);
        }
        let reply = match self.reply.as_ref()?.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Disconnected) => Reply {
                project: None,
                lookup: Lookup::Superseded,
            },
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        Some(self.settled.get_or_init(|| reply))
    }

    /// A dropped reply means no project. A project's due scans queue the
    /// moment it is known, so its names load while the press is still
    /// silent.
    fn project(&self, runtime: &Runtime) -> Option<&Project> {
        let project = self.poll()?.project.as_ref()?;
        if !self.queued.replace(true) {
            runtime.queue_due(project);
        }
        Some(project)
    }
}

impl PressVocabulary {
    /// The project of the app in front, else `fallback`'s, found within
    /// `LOOKUP_BUDGET` of the destination's capture, or of `find` without one.
    pub fn in_front(runtime: Arc<Runtime>, fallback: Option<Directory>) -> Self {
        Self::in_front_within(runtime, fallback, LOOKUP_BUDGET)
    }

    pub(crate) fn in_front_within(
        runtime: Arc<Runtime>,
        fallback: Option<Directory>,
        budget: Duration,
    ) -> Self {
        Self::asking(runtime, Some((Wanted::InFront { fallback }, budget)))
    }

    /// `folder`'s project, resolved within `LOOKUP_BUDGET` from now.
    pub fn in_folder(runtime: Arc<Runtime>, folder: Directory) -> Self {
        Self::in_folder_within(runtime, folder, LOOKUP_BUDGET)
    }

    pub(crate) fn in_folder_within(
        runtime: Arc<Runtime>,
        folder: Directory,
        budget: Duration,
    ) -> Self {
        let mut press = Self::asking(runtime, Some((Wanted::Folder(folder), budget)));
        press.find(None);
        press
    }

    pub fn for_project(runtime: Arc<Runtime>, project: Project) -> Self {
        runtime.queue_due(&project);
        let mut press = Self::asking(runtime, None);
        press.answer.queued.set(true);
        press.answer.settled = OnceCell::from(Reply {
            project: Some(project),
            lookup: Lookup::Preset,
        });
        press
    }

    /// Personal words only, with no project.
    pub fn off(runtime: Arc<Runtime>) -> Self {
        let mut press = Self::asking(runtime, None);
        press.answer.settled = OnceCell::from(Reply {
            project: None,
            lookup: Lookup::Off,
        });
        press
    }

    fn asking(runtime: Arc<Runtime>, request: Option<(Wanted, Duration)>) -> Self {
        Self {
            runtime,
            request,
            answer: Answer::default(),
            state: PressState::default(),
            cancel: CancelToken::new(),
        }
    }

    /// Asks the finder for the project. Returns at once. A second call asks
    /// nothing more.
    pub fn find(&mut self, destination: Option<Destination>) {
        let Some((wanted, budget)) = self.request.take() else {
            return;
        };
        // Delivery rechecks focus and reads the caret after it captures the
        // destination, so the time runs from the capture.
        let captured = destination
            .as_ref()
            .map_or_else(Instant::now, Destination::captured_at);
        let deadline = captured + budget;
        let (reply, answer) = mpsc::channel();
        self.answer.reply = Some(answer);
        self.runtime.finder.submit(Job {
            wanted,
            destination,
            captured,
            deadline,
            cancel: self.cancel.clone(),
            reply,
        });
    }

    /// Ends lookup for this press and reads its project, lookup outcome, and
    /// readiness atomically without queueing a scan.
    pub fn finish(&mut self) -> PressOutcome {
        // Freeze the reply before cancellation can turn a pending lookup
        // into a different outcome.
        let reply = self.answer.poll().unwrap_or_else(|| {
            self.answer.settled.get_or_init(|| Reply {
                project: None,
                lookup: if self.request.is_some() {
                    Lookup::NotStarted
                } else {
                    Lookup::Pending
                },
            })
        });
        self.cancel.cancel();
        let project = reply.project.as_ref();
        PressOutcome {
            project: project.map(|project| project.root().as_path().to_path_buf()),
            lookup: reply.lookup,
            readiness: project.map(|project| self.runtime.readiness(project, &self.state)),
        }
    }

    pub fn favored(&self) -> FavoredWords {
        self.runtime.favored_for(self.answer.project(&self.runtime))
    }

    /// The project's newest names ready now, else the personal words now.
    /// Project names stay while the table lags new personal rules. Each
    /// call queues the project's scan when one is due.
    pub fn names(&mut self) -> Arc<VocabularyMatcher> {
        match self.answer.project(&self.runtime) {
            Some(project) => self.runtime.serve(project, &mut self.state),
            None => self.runtime.names(None),
        }
    }

    pub fn project(&self) -> Option<PathBuf> {
        Some(
            self.answer
                .project(&self.runtime)?
                .root()
                .as_path()
                .to_path_buf(),
        )
    }

    /// Where the project's names stand for this press, once the project is
    /// known.
    pub fn readiness(&self) -> Option<Readiness> {
        Some(
            self.runtime
                .readiness(self.answer.project(&self.runtime)?, &self.state),
        )
    }
}

/// Where a press's project names stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// A part of the project has no names in the current table yet.
    Loading,
    /// Every part is ready, and at least one kept a name.
    Ready,
    /// Every part is ready, and none kept a name.
    Empty,
}

impl Drop for PressVocabulary {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::finder::FinderThread;
    use crate::registry::tests::{
        edit_dictionary, local_runtime, project, refresh_once, was_woken,
    };
    use aria_kit::cancel::Deadline;

    const PLENTY: Duration = Duration::from_secs(5);

    fn settled(press: &PressVocabulary) -> Option<PathBuf> {
        let started = Instant::now();
        while press.answer.settled.get().is_none() {
            assert!(started.elapsed() < PLENTY, "the finder never answered");
            let _ = press.answer.project(&press.runtime);
            std::thread::yield_now();
        }
        press.project()
    }

    fn canonical(folder: &Directory) -> PathBuf {
        folder.as_path().canonicalize().unwrap()
    }

    fn gated(
        gate: mpsc::Receiver<()>,
        folder: &Directory,
    ) -> impl Fn(Option<&Destination>, Instant, &CancelToken) -> Option<PathBuf> + Send + 'static
    {
        let folder = folder.as_path().to_path_buf();
        move |_, _, _| {
            let _ = gate.recv();
            Some(folder.clone())
        }
    }

    fn found(
        folder: Option<&Path>,
    ) -> impl Fn(Option<&Destination>, Instant, &CancelToken) -> Option<PathBuf> + Send + 'static
    {
        let folder = folder.map(Path::to_path_buf);
        move |_, _, _| folder.clone()
    }

    fn press_in_front_of(
        runtime: &Arc<Runtime>,
        folder: Option<&Directory>,
    ) -> (FinderThread, PressVocabulary) {
        let thread = runtime.spawn_finder_with(found(folder.map(Directory::as_path)));
        let press = PressVocabulary::in_front_within(Arc::clone(runtime), None, PLENTY);
        (thread, press)
    }

    #[test]
    fn a_slow_lookup_holds_up_no_correction_and_its_names_switch_in_once() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let personal = runtime.names(None);
        let (open, gate) = mpsc::channel();
        let lookup = gated(gate, &aria);
        let _thread = runtime.spawn_finder_with(lookup);
        let mut press = PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);

        let started = Instant::now();
        press.find(None);
        let before = press.names();
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(Arc::ptr_eq(&before, &personal));

        open.send(()).unwrap();
        assert_eq!(settled(&press), Some(canonical(&aria)));
        let after = press.names();
        assert!(!Arc::ptr_eq(&after, &personal));
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        assert!(Arc::ptr_eq(&press.names(), &after));
        let outcome = press.finish();
        assert_eq!(outcome.project, Some(canonical(&aria)));
        assert!(matches!(outcome.lookup, Lookup::Found(_)));
        assert_eq!(outcome.readiness, Some(Readiness::Ready));
    }

    #[test]
    fn a_word_saved_during_a_press_reaches_its_next_read() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        press.find(None);
        settled(&press);
        let before = press.names();

        edit_dictionary(base.path(), &mut worker, "db2\n");

        let after = press.names();
        assert!(!Arc::ptr_eq(&after, &before));
        assert_eq!(after.correct("d b two").as_deref(), Some("db2"));
        assert!(!Arc::ptr_eq(&after, &runtime.names(None)));
    }

    #[test]
    fn names_a_rescan_changes_during_a_press_reach_its_next_read() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        press.find(None);
        settled(&press);
        let before = press.names();
        assert_eq!(before.correct("fresh dash name dot rs"), None);

        std::fs::write(aria.as_path().join("fresh-name.rs"), "").unwrap();
        refresh_once(&runtime, &mut worker, &aria).unwrap();

        assert_eq!(
            press.names().correct("fresh dash name dot rs").as_deref(),
            Some("fresh-name.rs")
        );
    }

    #[test]
    fn a_cold_projects_first_names_reach_the_press() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        press.find(None);
        assert_eq!(settled(&press), Some(canonical(&aria)));
        let personal = press.names();
        assert!(Arc::ptr_eq(&personal, &runtime.names(None)));

        refresh_once(&runtime, &mut worker, &aria).unwrap();

        assert!(!Arc::ptr_eq(&press.names(), &personal));
    }

    #[test]
    fn a_press_reads_loading_until_its_names_are_ready() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        press.find(None);
        settled(&press);

        assert_eq!(press.readiness(), Some(Readiness::Loading));

        refresh_once(&runtime, &mut worker, &aria).unwrap();

        assert_eq!(press.readiness(), Some(Readiness::Ready));
    }

    #[test]
    fn a_found_project_queues_its_scan_before_any_names_are_read() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, worker) = local_runtime(base.path());
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        press.find(None);
        let _ = was_woken(&worker);

        settled(&press);

        assert!(was_woken(&worker));
    }

    #[test]
    fn a_press_for_a_resolved_project_queues_its_scan_and_follows_its_readiness() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        let resolved = runtime
            .resolve_root(&aria, Deadline::never(), &CancelToken::never())
            .unwrap()
            .unwrap();

        let mut press = PressVocabulary::for_project(Arc::clone(&runtime), resolved);

        assert!(was_woken(&worker));
        assert_eq!(press.project(), Some(canonical(&aria)));
        assert_eq!(press.readiness(), Some(Readiness::Loading));
        assert!(Arc::ptr_eq(&press.names(), &runtime.names(None)));
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        assert_eq!(press.readiness(), Some(Readiness::Ready));
        assert!(!Arc::ptr_eq(&press.names(), &runtime.names(None)));
        assert_eq!(
            press.finish(),
            PressOutcome {
                project: Some(canonical(&aria)),
                lookup: Lookup::Preset,
                readiness: Some(Readiness::Ready),
            }
        );
    }

    #[test]
    fn a_press_without_a_project_has_no_readiness() {
        let base = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(base.path());
        let (_thread, mut press) = press_in_front_of(&runtime, None);
        press.find(None);

        assert_eq!(settled(&press), None);
        assert_eq!(press.readiness(), None);
        assert!(matches!(press.finish().lookup, Lookup::NoProject(_)));
    }

    #[test]
    fn finishing_distinguishes_an_unstarted_lookup_from_one_still_running() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, _worker) = local_runtime(base.path());
        let (open, gate) = mpsc::channel();
        let thread = runtime.spawn_finder_with(gated(gate, &aria));
        let press = || PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);
        assert_eq!(press().finish().lookup, Lookup::NotStarted);

        let mut running = press();
        running.find(None);
        let outcome = running.finish();
        assert_eq!(outcome.lookup, Lookup::Pending);
        open.send(()).unwrap();
        drop(thread);
        assert_eq!(running.finish(), outcome);
    }

    #[test]
    fn a_project_forgotten_and_rebuilt_during_a_press_reaches_it() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        press.find(None);
        settled(&press);
        let held = press.names();

        runtime
            .forget(Some(aria.clone()), &CancelToken::never())
            .unwrap();
        let forgotten = press.names();
        refresh_once(&runtime, &mut worker, &aria).unwrap();

        assert!(Arc::ptr_eq(&forgotten, &runtime.names(None)));
        let rebuilt = press.names();
        assert!(!Arc::ptr_eq(&rebuilt, &forgotten));
        assert!(!Arc::ptr_eq(&rebuilt, &held));
    }

    #[test]
    fn a_lookup_past_the_deadline_gives_no_project_not_even_the_fallback() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(|_, deadline, _| {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            None
        });
        let mut press = PressVocabulary::in_front_within(
            Arc::clone(&runtime),
            Some(fallback),
            Duration::from_millis(50),
        );
        press.find(None);

        assert_eq!(settled(&press), None);
        let outcome = press.finish();
        assert_eq!(outcome.project, None);
        assert!(matches!(outcome.lookup, Lookup::TimedOut(_)));
        assert_eq!(outcome.readiness, None);
    }

    #[test]
    fn a_lookup_that_finds_no_folder_gives_the_fallback_project() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(found(None));
        let mut press =
            PressVocabulary::in_front_within(Arc::clone(&runtime), Some(fallback.clone()), PLENTY);

        press.find(None);

        assert_eq!(settled(&press), Some(canonical(&fallback)));
        let outcome = press.finish();
        assert_eq!(outcome.project, Some(canonical(&fallback)));
        assert!(matches!(outcome.lookup, Lookup::Fallback(_)));
        assert_eq!(outcome.readiness, Some(Readiness::Loading));
    }

    #[test]
    fn a_found_folder_with_no_project_never_takes_the_fallback() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let home = base.path().join("home");
        let _thread = runtime.spawn_finder_with(found(Some(&home)));
        let mut press =
            PressVocabulary::in_front_within(Arc::clone(&runtime), Some(fallback), PLENTY);

        press.find(None);

        assert_eq!(settled(&press), None);
        let outcome = press.finish();
        assert_eq!(outcome.project, None);
        assert!(matches!(outcome.lookup, Lookup::NoProject(_)));
        assert_eq!(outcome.readiness, None);
    }

    #[test]
    fn a_missing_folder_fails_resolution_without_using_the_fallback() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(found(Some(&base.path().join("missing"))));
        let mut press =
            PressVocabulary::in_front_within(Arc::clone(&runtime), Some(fallback), PLENTY);
        press.find(None);

        assert_eq!(settled(&press), None);
        let outcome = press.finish();
        assert!(matches!(outcome.lookup, Lookup::Failed(_)), "{outcome:?}");
        assert_eq!(outcome.readiness, None);
        assert!(Arc::ptr_eq(&press.names(), &runtime.names(None)));
    }

    #[test]
    fn a_cancelled_lookup_never_resolves_the_fallback() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(|_, _, cancel| {
            cancel.cancel();
            None
        });
        let mut press =
            PressVocabulary::in_front_within(Arc::clone(&runtime), Some(fallback), PLENTY);
        press.find(None);

        assert_eq!(settled(&press), None);
        assert!(matches!(press.finish().lookup, Lookup::Cancelled(_)));
    }

    #[test]
    fn a_press_with_vocabulary_off_never_asks_the_finder() {
        let base = tempfile::tempdir().unwrap();
        let (runtime, worker) = local_runtime(base.path());
        let asked = Arc::new(AtomicUsize::new(0));
        let thread = {
            let asked = Arc::clone(&asked);
            runtime.spawn_finder_with(move |_, _, _| {
                asked.fetch_add(1, Ordering::SeqCst);
                None
            })
        };
        let mut press = PressVocabulary::off(Arc::clone(&runtime));

        press.find(None);
        drop(thread);

        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(press.project(), None);
        assert!(Arc::ptr_eq(&press.names(), &runtime.names(None)));
        assert_eq!(
            press.finish(),
            PressOutcome {
                project: None,
                lookup: Lookup::Off,
                readiness: None,
            }
        );
        assert!(!was_woken(&worker));
    }

    #[test]
    fn a_named_folder_resolves_before_delivery_knows_the_destination() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(found(None));

        let mut press =
            PressVocabulary::in_folder_within(Arc::clone(&runtime), aria.clone(), PLENTY);

        assert_eq!(settled(&press), Some(canonical(&aria)));
        let outcome = press.finish();
        assert_eq!(outcome.project, Some(canonical(&aria)));
        assert!(matches!(outcome.lookup, Lookup::Found(_)));
    }

    #[test]
    fn a_slow_capture_spends_none_of_the_lookups_time() {
        let base = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(base.path());
        let (given, deadline) = mpsc::channel();
        let _thread = runtime.spawn_finder_with(move |_, deadline, _| {
            let _ = given.send(deadline);
            None
        });
        let budget = Duration::from_millis(150);
        let mut press = PressVocabulary::in_front_within(Arc::clone(&runtime), None, budget);

        std::thread::sleep(Duration::from_millis(10));
        let asked = Instant::now();
        press.find(None);

        assert!(deadline.recv_timeout(PLENTY).unwrap() >= asked + budget);
    }

    #[test]
    fn a_dropped_press_returns_at_once_and_its_late_answer_reaches_nobody() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, _worker) = local_runtime(base.path());
        let (open, gate) = mpsc::channel::<()>();
        let (entering, entered) = mpsc::channel::<()>();
        let cancelled = Arc::new(Mutex::new(Vec::new()));
        let _thread = {
            let cancelled = Arc::clone(&cancelled);
            let folder = aria.as_path().to_path_buf();
            runtime.spawn_finder_with(move |_, _, cancel| {
                let _ = entering.send(());
                let _ = gate.recv();
                cancelled.lock().unwrap().push(cancel.is_cancelled());
                Some(folder.clone())
            })
        };
        let mut press = PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);
        press.find(None);
        entered.recv().unwrap();

        let started = Instant::now();
        drop(press);
        assert!(started.elapsed() < Duration::from_millis(100));

        open.send(()).unwrap();
        let mut next = PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);
        next.find(None);
        open.send(()).unwrap();
        assert_eq!(settled(&next), Some(canonical(&aria)));
        assert_eq!(*cancelled.lock().unwrap(), [true, false]);
    }

    #[test]
    fn a_newer_press_replaces_one_still_queued_which_gets_none() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, _worker) = local_runtime(base.path());
        let (open, gate) = mpsc::channel();
        let lookup = gated(gate, &aria);
        let _thread = runtime.spawn_finder_with(lookup);
        let press = || PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);
        let mut running = press();
        running.find(None);
        while !runtime.finder.is_running() {
            std::thread::yield_now();
        }
        let mut queued = press();
        queued.find(None);
        let mut newest = press();
        newest.find(None);

        assert_eq!(settled(&queued), None);
        assert_eq!(
            queued.finish(),
            PressOutcome {
                project: None,
                lookup: Lookup::Superseded,
                readiness: None,
            }
        );
        open.send(()).unwrap();
        open.send(()).unwrap();
        assert_eq!(settled(&running), Some(canonical(&aria)));
        assert_eq!(settled(&newest), Some(canonical(&aria)));
    }

    #[test]
    fn favored_includes_project_boost_phrases_once_the_project_is_ready() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        std::fs::write(aria.as_path().join("Cargo.toml"), "name = 'Kokoro'\n").unwrap();
        std::fs::create_dir_all(aria.as_path().join("docs")).unwrap();
        std::fs::write(
            aria.as_path().join("docs/guide.md"),
            "Use `Kokoro` in this project.\n",
        )
        .unwrap();
        let (runtime, mut worker) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(|_, _, _| None);

        let off = PressVocabulary::off(Arc::clone(&runtime));
        assert!(off.favored().project_iter().next().is_none());

        let press = PressVocabulary::in_folder_within(Arc::clone(&runtime), aria.clone(), PLENTY);
        assert_eq!(settled(&press), Some(canonical(&aria)));
        assert!(press.favored().project_iter().next().is_none());

        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let favored = press.favored();
        let phrases: Vec<&str> = favored.project_iter().collect();
        assert!(!phrases.is_empty());
        assert!(phrases.contains(&"cargo dot toml"), "{phrases:?}");
        assert!(phrases.contains(&"kokoro"), "{phrases:?}");
    }

    #[test]
    fn finish_reports_panicked_lookup_as_failed_and_never_queues_a_late_scan() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, worker) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(|_, _, _| panic!("boom"));
        let mut failed = PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);
        failed.find(None);
        assert_eq!(settled(&failed), None);
        let outcome = failed.finish();
        assert_eq!(outcome.project, None);
        assert!(matches!(outcome.lookup, Lookup::Failed(_)), "{outcome:?}");
        assert_eq!(outcome.readiness, None);

        let (runtime, worker_cold) = local_runtime(base.path());
        let _thread = runtime.spawn_finder_with(found(Some(aria.as_path())));
        let mut press = PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);
        press.find(None);
        let _ = was_woken(&worker);
        let _ = was_woken(&worker_cold);
        let started = Instant::now();
        while press.answer.poll().is_none() {
            assert!(started.elapsed() < PLENTY, "the finder never answered");
            std::thread::yield_now();
        }
        let outcome = press.finish();
        assert_eq!(outcome.project, Some(canonical(&aria)));
        assert!(matches!(outcome.lookup, Lookup::Found(_)), "{outcome:?}");
        assert_eq!(outcome.readiness, Some(Readiness::Loading));
        assert!(!was_woken(&worker_cold));
    }
}
