use super::storage::StorageKey;
use super::tasks::Supervised;
use aria_assistant::memory::{self, learned_pairs};
use aria_indexer::collection::Collector;
use aria_indexer::dictionary::Dictionary;
use aria_indexer::project::Project;
use aria_indexer::{PersonalSources, Runtime};
use aria_kit::cancel::{CancelToken, Deadline};
use aria_platform::sqlite::{AtRest, AtRestError};
use aria_primitives::error_chain;
use aria_settings::Directory;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(super) fn storage_key(
    key: &Arc<StorageKey>,
) -> impl Fn() -> Result<Arc<AtRest>, AtRestError> + Send + 'static {
    let key = Arc::clone(key);
    move || key.load()
}

/// Your dictionary, and the pairs memory learned in `memory`.
pub(super) fn personal_sources(dictionary: Arc<Dictionary>, memory: PathBuf) -> PersonalSources {
    PersonalSources::new(
        dictionary,
        memory::stored_files(&memory).into(),
        move |at_rest, cancel| Ok(learned_pairs(&memory, at_rest, cancel)?),
    )
}

/// Your dictionary and memory's pairs, both in `directory`.
#[cfg(test)]
pub(super) fn personal_sources_in(directory: &Path) -> PersonalSources {
    personal_sources(
        Arc::new(Dictionary::new(directory.join("dictionary.txt"))),
        directory.to_owned(),
    )
}

// Nothing waits on a lookup, so one that fails goes on without the project's
// names.
pub(super) fn folder_project(
    runtime: &Runtime,
    folder: &Directory,
    cancel: &CancelToken,
) -> Option<Project> {
    let deadline = Deadline::after(aria_indexer::LOOKUP_BUDGET);
    runtime
        .resolve(folder, deadline, cancel)
        .unwrap_or_else(|error| {
            tracing::warn!(
                error = %error_chain(&error),
                "vocabulary project lookup failed; its names are left out"
            );
            None
        })
}

pub(super) struct Worker<C: Collector> {
    runtime: Arc<Runtime>,
    worker: aria_indexer::Worker<C>,
    /// The settings' project folder, `None` while project vocabulary is off.
    project: watch::Receiver<Option<Directory>>,
}

impl<C: Collector> Worker<C> {
    pub(super) fn new(
        runtime: Arc<Runtime>,
        worker: aria_indexer::Worker<C>,
        project: watch::Receiver<Option<Directory>>,
    ) -> Self {
        Self {
            runtime,
            worker,
            project,
        }
    }
}

impl<C: Collector> Supervised for Worker<C> {
    async fn run(self, shutdown: CancellationToken) {
        let Self {
            runtime,
            worker,
            project,
        } = self;
        let thread = match worker.spawn() {
            Ok(thread) => thread,
            Err(error) => {
                tracing::error!(%error, "vocabulary worker did not start");
                return;
            }
        };
        // Without it, every press corrects with personal words.
        let finder = runtime
            .spawn_finder()
            .inspect_err(|error| tracing::error!(%error, "project finder did not start"))
            .ok();
        tokio::select! {
            () = shutdown.cancelled() => {}
            () = follow(project, Arc::clone(&runtime)) => {}
        }
        // Stopping first releases requests that wait on the worker. One of
        // them may hold the blocking thread the join below needs.
        runtime.stop();
        // Joining blocks, so it runs off the async runtime.
        if tokio::task::spawn_blocking(move || drop((finder, thread)))
            .await
            .is_err()
        {
            tracing::error!("vocabulary worker did not stop cleanly");
        }
    }
}

/// Prepares the folder the settings name at startup, then each one a
/// client's write or a hand edit names. Waits forever once the watch is
/// gone.
async fn follow(mut project: watch::Receiver<Option<Directory>>, runtime: Arc<Runtime>) {
    loop {
        let folder = project.borrow_and_update().clone();
        let runtime = Arc::clone(&runtime);
        // Resolving the folder reads the disk.
        let prepared = tokio::task::spawn_blocking(move || {
            let project =
                folder.and_then(|folder| folder_project(&runtime, &folder, &CancelToken::never()));
            if let Some(project) = project {
                runtime.prepare(&project);
            }
        })
        .await;
        if prepared.is_err() {
            tracing::error!("vocabulary folder preparation panicked");
        }
        if project.changed().await.is_err() {
            break;
        }
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use aria_indexer::Error;
    use aria_indexer::discover::LocalCollector;
    use aria_indexer::extract::{self, Extractor, LocalExtractor, TextInput};
    use aria_indexer::project::ProjectResolver;
    use aria_indexer::{Activity, List, Status, VocabularyMatcher};
    use aria_settings::SettingsStore;
    use std::ops::Range;
    use std::sync::mpsc;
    use std::time::Duration;

    fn settings(home: &Path) -> Arc<SettingsStore> {
        let path = home.join("settings.toml");
        std::fs::write(&path, "[dictation.vocabulary]\nenabled = true\n").unwrap();
        let cache = aria_settings::SettingsCache::open(path, home.to_path_buf()).unwrap();
        Arc::new(SettingsStore::new(Arc::new(cache)))
    }

    /// A worker that follows no project setting.
    fn worker<C: Collector>(runtime: &Arc<Runtime>, worker: aria_indexer::Worker<C>) -> Worker<C> {
        Worker::new(Arc::clone(runtime), worker, watch::channel(None).1)
    }

    fn local_runtime(root: &Path) -> (Arc<Runtime>, Worker<LocalCollector<LocalExtractor>>) {
        let (runtime, inner) = Runtime::new(
            true,
            storage_key(&Arc::new(StorageKey::for_tests())),
            personal_sources_in(root),
            settings(root),
            home(root),
        );
        let worker = worker(&runtime, inner);
        (runtime, worker)
    }

    /// A home folder beside the test's projects.
    fn home(base: &Path) -> PathBuf {
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn found(runtime: &Runtime, folder: &Directory) -> Option<Project> {
        runtime
            .resolve(folder, Deadline::never(), &CancelToken::never())
            .unwrap()
    }

    /// A press's names, taken as dictation takes them.
    fn press(runtime: &Runtime, folder: &Directory) -> Arc<VocabularyMatcher> {
        runtime.names(found(runtime, folder).as_ref())
    }

    fn project(base: &Path, name: &str) -> Directory {
        let path = base.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("notes.txt"), "URLSession vex16").unwrap();
        Directory::new(path).unwrap()
    }

    /// Off the runtime's thread, as the service runs it.
    async fn refresh(runtime: &Arc<Runtime>, directory: &Directory) -> Result<Status, Error> {
        let runtime = Arc::clone(runtime);
        let directory = directory.clone();
        tokio::task::spawn_blocking(move || runtime.refresh(Some(directory), &CancelToken::never()))
            .await
            .unwrap()
    }

    /// A folder whose current list dictation uses.
    fn is_ready(status: &Status) -> bool {
        matches!(
            status,
            Status::Folder { list: Some(list), activity: Activity::Idle, .. } if !list.is_stale
        )
    }

    /// The folder the settings name as the daemon starts gets its scan
    /// without a change to the setting.
    #[tokio::test]
    async fn the_startup_folder_is_prepared() {
        let root = tempfile::tempdir().unwrap();
        let folder = project(root.path(), "aria-stt");
        let (runtime, inner) = Runtime::new(
            true,
            storage_key(&Arc::new(StorageKey::for_tests())),
            personal_sources_in(root.path()),
            settings(root.path()),
            home(root.path()),
        );
        let (_setting, watched) = watch::channel(Some(folder.clone()));
        let shutdown = CancellationToken::new();
        let task =
            tokio::spawn(Worker::new(Arc::clone(&runtime), inner, watched).run(shutdown.clone()));

        let started = std::time::Instant::now();
        while !is_ready(
            &runtime
                .status(Some(folder.clone()), &CancelToken::never())
                .unwrap(),
        ) {
            assert!(started.elapsed() < Duration::from_secs(5), "never prepared");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn one_folders_terms_stay_out_of_anothers_list() {
        let root = tempfile::tempdir().unwrap();
        let a = project(root.path(), "aria-stt");
        let b = project(root.path(), "other-stt");
        let (runtime, worker) = local_runtime(root.path());
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(worker.run(shutdown.clone()));
        assert!(is_ready(&refresh(&runtime, &a).await.unwrap()));
        refresh(&runtime, &b).await.unwrap();

        let names = press(&runtime, &a);

        assert_eq!(names.correct("aria dash stt").as_deref(), Some("aria-stt"));
        assert_eq!(names.correct("other dash stt"), None);
        shutdown.cancel();
        task.await.unwrap();
    }

    /// Project names stay in memory, so the vocabulary folder holds only the
    /// dictionary.
    #[tokio::test]
    async fn a_refresh_writes_nothing_beside_the_dictionary() {
        let root = tempfile::tempdir().unwrap();
        let a = project(root.path(), "aria-stt");
        let vocabulary = root.path().join("vocabulary");
        let dictionary = Arc::new(Dictionary::new(vocabulary.join("dictionary.txt")));
        dictionary.add("Adzviser").unwrap();
        let (runtime, inner) = Runtime::new_with(
            true,
            storage_key(&Arc::new(StorageKey::for_tests())),
            personal_sources(dictionary, root.path().join("memory")),
            settings(root.path()),
            ProjectResolver::new(home(root.path())),
            LocalCollector::new(LocalExtractor, home(root.path())),
        );
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(worker(&runtime, inner).run(shutdown.clone()));

        assert!(is_ready(&refresh(&runtime, &a).await.unwrap()));

        let stored: Vec<_> = std::fs::read_dir(&vocabulary)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(stored, ["dictionary.txt"]);
        shutdown.cancel();
        task.await.unwrap();
    }

    /// A press never holds back `aria vocabulary refresh`.
    #[tokio::test]
    async fn a_refresh_runs_while_a_press_holds_its_names() {
        let root = tempfile::tempdir().unwrap();
        let a = project(root.path(), "aria-stt");
        let (runtime, worker) = local_runtime(root.path());
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(worker.run(shutdown.clone()));
        assert!(is_ready(&refresh(&runtime, &a).await.unwrap()));
        let held = press(&runtime, &a);

        assert!(is_ready(&refresh(&runtime, &a).await.unwrap()));
        assert_eq!(held.correct("aria dash stt").as_deref(), Some("aria-stt"));
        shutdown.cancel();
        task.await.unwrap();
    }

    fn list(status: &Status) -> &List {
        match status {
            Status::Folder {
                list: Some(list), ..
            } => list,
            status => panic!("no list: {status:?}"),
        }
    }

    /// A group with one member ready reports, through the status RPC, that
    /// member's list: the one a press uses.
    #[tokio::test]
    async fn a_groups_status_reports_the_list_a_press_uses() {
        use crate::daemon::service::VocabularyRpc;
        use crate::ipc::wire::{self, vocabulary_service_server::VocabularyService};
        let root = tempfile::tempdir().unwrap();
        let group = project(root.path(), "Fixture-Hub");
        let [ready, _unscanned] = ["aria-kit", "other-stt"].map(|name| {
            let member = project(group.as_path(), name);
            std::fs::create_dir(member.as_path().join(".git")).unwrap();
            member
        });
        let (runtime, worker) = local_runtime(root.path());
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(worker.run(shutdown.clone()));
        let member = refresh(&runtime, &ready).await.unwrap();
        assert!(is_ready(&member));
        let rpc = VocabularyRpc::new(Arc::clone(&runtime));

        let response = rpc
            .get_status(tonic::Request::new(wire::VocabularyRequest {
                directory: Some(group.as_path().to_str().unwrap().to_owned()),
            }))
            .await
            .unwrap();

        let status = Status::try_from(response.into_inner()).unwrap();
        assert_eq!(list(&status), list(&member));
        assert_eq!(list(&status).terms, press(&runtime, &group).term_count());
        shutdown.cancel();
        task.await.unwrap();
    }

    struct BlockingExtractor {
        entered: mpsc::Sender<()>,
        exited: mpsc::Sender<()>,
    }

    impl Extractor for BlockingExtractor {
        type Error = extract::Error;
        fn extract(
            &mut self,
            _: TextInput<'_>,
            _: usize,
            cancel: &CancelToken,
        ) -> Result<Vec<Range<usize>>, Self::Error> {
            self.entered.send(()).unwrap();
            while !cancel.is_cancelled() {
                std::thread::yield_now();
            }
            self.exited.send(()).unwrap();
            Err(extract::Error::Cancelled)
        }
    }

    #[tokio::test]
    async fn admission_does_not_wait_for_injected_extraction_and_shutdown_ends_it() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "aria-kit");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (exited_tx, exited_rx) = mpsc::channel();
        let (runtime, inner) = Runtime::new_with(
            true,
            storage_key(&Arc::new(StorageKey::for_tests())),
            personal_sources_in(root.path()),
            settings(root.path()),
            ProjectResolver::new(home(root.path())),
            LocalCollector::new(
                BlockingExtractor {
                    entered: entered_tx,
                    exited: exited_tx,
                },
                home(root.path()),
            ),
        );
        let worker = worker(&runtime, inner);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(worker.run(shutdown.clone()));
        runtime.prepare(&found(&runtime, &selected).unwrap());
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(3)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(press(&runtime, &selected).term_count(), 0);
        shutdown.cancel();
        tokio::task::spawn_blocking(move || exited_rx.recv_timeout(Duration::from_secs(1)))
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
    }
}
