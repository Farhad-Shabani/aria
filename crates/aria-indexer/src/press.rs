use std::cell::OnceCell;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_platform::delivery::Destination;
use aria_settings::Directory;

use crate::VocabularyMatcher;
use crate::finder::{Job, LOOKUP_BUDGET, Wanted};
use crate::project::Project;
use crate::registry::{PressState, Runtime};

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

/// The finder's answer, once it comes.
#[derive(Default)]
struct Answer {
    reply: Option<mpsc::Receiver<Option<Project>>>,
    project: OnceCell<Option<Project>>,
}

impl Answer {
    /// The project, once the finder answered. A dropped reply means none.
    fn project(&self) -> Option<&Project> {
        if let Some(project) = self.project.get() {
            return project.as_ref();
        }
        let project = match self.reply.as_ref()?.try_recv() {
            Ok(project) => project,
            Err(mpsc::TryRecvError::Disconnected) => None,
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        self.project.get_or_init(|| project).as_ref()
    }
}

impl PressVocabulary {
    /// The project of the app in front, else `fallback`'s, found within
    /// `LOOKUP_BUDGET` of the destination's capture, or of `find` without one.
    pub fn in_front(runtime: Arc<Runtime>, fallback: Option<Directory>) -> Self {
        Self::in_front_within(runtime, fallback, LOOKUP_BUDGET)
    }

    /// As [`Self::in_front`], found within `budget`.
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

    /// As [`Self::in_folder`], resolved within `budget`.
    pub(crate) fn in_folder_within(
        runtime: Arc<Runtime>,
        folder: Directory,
        budget: Duration,
    ) -> Self {
        let mut press = Self::asking(runtime, Some((Wanted::Folder(folder), budget)));
        press.find(None);
        press
    }

    /// Personal words only, with no project.
    pub fn off(runtime: Arc<Runtime>) -> Self {
        Self::asking(runtime, None)
    }

    fn asking(runtime: Arc<Runtime>, request: Option<(Wanted, Duration)>) -> Self {
        let state = match request {
            Some(_) => runtime.press_start(),
            None => runtime.press_without_project(),
        };
        Self {
            runtime,
            request,
            answer: Answer::default(),
            state,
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
            deadline,
            cancel: self.cancel.clone(),
            reply,
        });
    }

    pub fn personal(&self) -> Arc<VocabularyMatcher> {
        Arc::clone(self.state.personal())
    }

    /// The project's names ready now, which stay while a part of the project
    /// is rebuilt. `None` until the project is found and ready. Each call
    /// queues the project's scan when one is due.
    pub fn names(&mut self) -> Option<Arc<VocabularyMatcher>> {
        let project = self.answer.project()?;
        self.runtime.serve(project, &mut self.state)
    }

    pub fn project(&self) -> Option<PathBuf> {
        Some(self.answer.project()?.root().as_path().to_path_buf())
    }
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
    use crate::finder::ProjectFinder;
    use crate::registry::tests::{
        edit_dictionary, local_runtime, project, refresh_once, was_woken,
    };

    const PLENTY: Duration = Duration::from_secs(5);

    /// Waits for the finder's answer, which never takes `PLENTY`.
    fn settled(press: &PressVocabulary) -> Option<PathBuf> {
        let started = Instant::now();
        while press.answer.project.get().is_none() {
            assert!(started.elapsed() < PLENTY, "the finder never answered");
            let _ = press.answer.project();
            std::thread::yield_now();
        }
        press.project()
    }

    fn in_use(press: &mut PressVocabulary) -> Arc<VocabularyMatcher> {
        press.names().unwrap_or_else(|| press.personal())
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
        let thread = ProjectFinder::with_lookup(runtime, found(folder.map(Directory::as_path)));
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
        let _thread = ProjectFinder::with_lookup(&runtime, lookup);
        let mut press = PressVocabulary::in_front_within(Arc::clone(&runtime), None, PLENTY);

        let started = Instant::now();
        press.find(None);
        let before = in_use(&mut press);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(Arc::ptr_eq(&before, &personal));

        open.send(()).unwrap();
        assert_eq!(settled(&press), Some(canonical(&aria)));
        let after = in_use(&mut press);
        assert!(!Arc::ptr_eq(&after, &personal));
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        assert!(Arc::ptr_eq(&in_use(&mut press), &after));
    }

    #[test]
    fn a_word_saved_during_a_press_never_reaches_it() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        let started = in_use(&mut press);

        edit_dictionary(base.path(), &mut worker, "db2\n");
        press.find(None);
        settled(&press);

        let names = in_use(&mut press);
        assert!(!Arc::ptr_eq(&names, &started));
        assert_eq!(names.correct("d b two"), None);
    }

    #[test]
    fn names_a_rescan_changes_during_a_press_never_reach_it() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        let started = in_use(&mut press);

        std::fs::write(aria.as_path().join("fresh-name.rs"), "").unwrap();
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        press.find(None);
        settled(&press);

        let project = runtime
            .resolve(
                &aria,
                aria_kit::cancel::Deadline::never(),
                &CancelToken::never(),
            )
            .unwrap();
        let names = in_use(&mut press);
        assert_eq!(names.correct("fresh dash name dot rs"), None);
        assert_eq!(
            runtime
                .names(project.as_ref())
                .correct("fresh dash name dot rs")
                .as_deref(),
            Some("fresh-name.rs")
        );
        assert!(!Arc::ptr_eq(&names, &started));
    }

    #[test]
    fn a_cold_projects_first_names_reach_the_press() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        press.find(None);
        settled(&press);
        let personal = in_use(&mut press);

        refresh_once(&runtime, &mut worker, &aria).unwrap();

        assert!(!Arc::ptr_eq(&in_use(&mut press), &personal));
    }

    #[test]
    fn a_rescan_that_finds_the_same_names_still_reaches_the_press() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        let personal = in_use(&mut press);

        refresh_once(&runtime, &mut worker, &aria).unwrap();
        press.find(None);
        settled(&press);

        assert!(!Arc::ptr_eq(&in_use(&mut press), &personal));
    }

    #[test]
    fn a_project_forgotten_and_rebuilt_during_a_press_never_reaches_it() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, mut worker) = local_runtime(base.path());
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));
        let personal = in_use(&mut press);

        runtime
            .forget(Some(aria.clone()), &CancelToken::never())
            .unwrap();
        refresh_once(&runtime, &mut worker, &aria).unwrap();
        press.find(None);
        settled(&press);

        assert!(Arc::ptr_eq(&in_use(&mut press), &personal));
    }

    #[test]
    fn a_dictionary_saved_during_a_press_is_no_switch() {
        let base = tempfile::tempdir().unwrap();
        let (runtime, mut worker) = local_runtime(base.path());
        let (_thread, mut press) = press_in_front_of(&runtime, None);
        press.find(None);
        let first = in_use(&mut press);

        edit_dictionary(base.path(), &mut worker, "db2\n");

        assert!(!Arc::ptr_eq(&runtime.names(None), &first));
        assert!(Arc::ptr_eq(&in_use(&mut press), &first));
    }

    #[test]
    fn a_lookup_past_the_deadline_gives_no_project_not_even_the_fallback() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = ProjectFinder::with_lookup(&runtime, |_, deadline, _| {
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
    }

    #[test]
    fn a_lookup_that_finds_no_folder_gives_the_fallback_project() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = ProjectFinder::with_lookup(&runtime, found(None));
        let mut press =
            PressVocabulary::in_front_within(Arc::clone(&runtime), Some(fallback.clone()), PLENTY);

        press.find(None);

        assert_eq!(settled(&press), Some(canonical(&fallback)));
    }

    #[test]
    fn a_found_folder_with_no_project_never_takes_the_fallback() {
        let base = tempfile::tempdir().unwrap();
        let fallback = project(base.path(), "fallback");
        let (runtime, _worker) = local_runtime(base.path());
        let home = base.path().join("home");
        let _thread = ProjectFinder::with_lookup(&runtime, found(Some(&home)));
        let mut press =
            PressVocabulary::in_front_within(Arc::clone(&runtime), Some(fallback), PLENTY);

        press.find(None);

        assert_eq!(settled(&press), None);
    }

    #[test]
    fn a_press_with_vocabulary_off_never_asks_the_finder() {
        let base = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(base.path());
        let asked = Arc::new(AtomicUsize::new(0));
        let thread = {
            let asked = Arc::clone(&asked);
            ProjectFinder::with_lookup(&runtime, move |_, _, _| {
                asked.fetch_add(1, Ordering::SeqCst);
                None
            })
        };
        let mut press = PressVocabulary::off(Arc::clone(&runtime));

        press.find(None);
        drop(thread);

        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(press.project(), None);
        assert!(Arc::ptr_eq(&in_use(&mut press), &runtime.names(None)));
    }

    #[test]
    fn a_named_folder_resolves_before_delivery_knows_the_destination() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = ProjectFinder::with_lookup(&runtime, found(None));

        let press = PressVocabulary::in_folder_within(Arc::clone(&runtime), aria.clone(), PLENTY);

        assert_eq!(settled(&press), Some(canonical(&aria)));
    }

    #[test]
    fn a_slow_capture_spends_none_of_the_lookups_time() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, _worker) = local_runtime(base.path());
        let _thread = ProjectFinder::with_lookup(&runtime, found(Some(aria.as_path())));
        let budget = Duration::from_millis(150);
        let mut press = PressVocabulary::in_front_within(Arc::clone(&runtime), None, budget);

        std::thread::sleep(budget + Duration::from_millis(50));
        press.find(None);

        assert_eq!(settled(&press), Some(canonical(&aria)));
    }

    #[test]
    fn a_press_with_no_project_never_wakes_the_worker() {
        let base = tempfile::tempdir().unwrap();
        let (runtime, worker) = local_runtime(base.path());
        let mut press = PressVocabulary::off(Arc::clone(&runtime));
        press.find(None);

        for _ in 0..3 {
            drop(in_use(&mut press));
        }

        assert!(!was_woken(&worker));
    }

    #[test]
    fn a_miss_corrects_with_personal_words_and_still_names_its_project() {
        let base = tempfile::tempdir().unwrap();
        let aria = project(base.path(), "aria");
        let (runtime, _worker) = local_runtime(base.path());
        let (_thread, mut press) = press_in_front_of(&runtime, Some(&aria));

        press.find(None);

        assert_eq!(settled(&press), Some(canonical(&aria)));
        assert!(Arc::ptr_eq(&in_use(&mut press), &runtime.names(None)));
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
            ProjectFinder::with_lookup(&runtime, move |_, _, cancel| {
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
        let _thread = ProjectFinder::with_lookup(&runtime, lookup);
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
        open.send(()).unwrap();
        open.send(()).unwrap();
        assert_eq!(settled(&running), Some(canonical(&aria)));
        assert_eq!(settled(&newest), Some(canonical(&aria)));
    }
}
