//! Reports and resets share the write queue so neither can overtake an earlier write.

use std::path::PathBuf;
use std::sync::Arc;

use aria_kit::cancel::CancelToken;
use aria_primitives::error_chain;
use aria_settings::SettingsStore;
use aria_voice::stats::{DB_FILE, StatsError, StatsReport, Store, Usage};
use time::{Date, OffsetDateTime};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;

use super::operation::{self, CallError, cancellable_call, join_failure};
use super::storage::StorageKey;
use super::tasks::Supervised;

const QUEUED_COMMANDS: usize = 64;

type Reply<T> = operation::Reply<T, StatsError>;

enum StatsCommand {
    Record {
        date: Date,
        usage: Usage,
    },
    Report {
        cancel: CancelToken,
        reply: Reply<StatsReport>,
    },
    Reset {
        cancel: CancelToken,
        reply: Reply<()>,
    },
}

/// Drop usage rather than block delivery when the queue fills.
#[derive(Clone)]
pub(super) struct StatsRecorder {
    commands: mpsc::Sender<StatsCommand>,
}

impl StatsRecorder {
    pub(super) fn record(&self, usage: Usage) {
        // Date the work before queuing it in case the write runs after midnight.
        let recorded = today().map(|date| StatsCommand::Record { date, usage });
        let reason = match recorded.map(|command| self.commands.try_send(command)) {
            Ok(Ok(())) => return,
            Ok(Err(TrySendError::Full(_))) => "the queue is full",
            Ok(Err(TrySendError::Closed(_))) => "the daemon is stopping",
            Err(_) => "the local date is unknown",
        };
        tracing::warn!(reason, "usage was not counted");
    }

    #[cfg(test)]
    pub(super) fn recorded() -> (Self, Recorded) {
        let (commands, received) = mpsc::channel(QUEUED_COMMANDS);
        (Self { commands }, Recorded(received))
    }

    #[cfg(test)]
    pub(super) fn detached() -> Self {
        Self {
            commands: mpsc::channel(1).0,
        }
    }
}

pub(super) struct StatsHandle {
    commands: mpsc::Sender<StatsCommand>,
}

impl StatsHandle {
    pub(super) async fn report(&self) -> Result<StatsReport, CallError<StatsError>> {
        let (command, pending) =
            cancellable_call(|cancel, reply| StatsCommand::Report { cancel, reply });
        self.submit(command)?;
        pending.wait().await
    }

    pub(super) async fn reset(&self) -> Result<(), CallError<StatsError>> {
        let (command, pending) =
            cancellable_call(|cancel, reply| StatsCommand::Reset { cancel, reply });
        self.submit(command)?;
        pending.wait().await
    }

    fn submit(&self, command: StatsCommand) -> Result<(), CallError<StatsError>> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Full(_) => CallError::Runtime(StatsError::Busy),
                TrySendError::Closed(_) => CallError::Unavailable,
            })
    }
}

pub(super) fn channel(
    directory: PathBuf,
    key: Arc<StorageKey>,
    settings: Arc<SettingsStore>,
) -> (StatsRecorder, StatsHandle, StatsActor) {
    let (commands, received) = mpsc::channel(QUEUED_COMMANDS);
    let actor = StatsActor {
        commands: received,
        location: Arc::new(Location { directory, key }),
        settings,
        store: None,
    };
    let recorder = StatsRecorder {
        commands: commands.clone(),
    };
    (recorder, StatsHandle { commands }, actor)
}

fn today() -> Result<Date, StatsError> {
    OffsetDateTime::now_local()
        .map(OffsetDateTime::date)
        .map_err(|_| StatsError::NoLocalDate)
}

struct Location {
    directory: PathBuf,
    key: Arc<StorageKey>,
}

impl Location {
    fn open<'a>(
        &self,
        store: &'a mut Option<Store>,
        cancel: &CancelToken,
    ) -> Result<&'a mut Store, StatsError> {
        match store {
            Some(store) => Ok(store),
            None => {
                let opened = Store::open(&self.directory, &*self.key.load()?, cancel)?;
                Ok(store.insert(opened))
            }
        }
    }

    /// Reading stats before the first write must not create a file or request a key.
    fn open_existing<'a>(
        &self,
        store: &'a mut Option<Store>,
        cancel: &CancelToken,
    ) -> Result<Option<&'a mut Store>, StatsError> {
        if store.is_none() && matches!(self.directory.join(DB_FILE).try_exists(), Ok(false)) {
            return Ok(None);
        }
        self.open(store, cancel).map(Some)
    }
}

pub(super) struct StatsActor {
    commands: mpsc::Receiver<StatsCommand>,
    location: Arc<Location>,
    settings: Arc<SettingsStore>,
    store: Option<Store>,
}

impl Supervised for StatsActor {
    async fn run(mut self, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                command = self.commands.recv() => match command {
                    Some(command) => self.execute(command).await,
                    None => return,
                },
            }
        }
        self.commands.close();
        while let Some(command) = self.commands.recv().await {
            self.execute(command).await;
        }
    }
}

impl StatsActor {
    async fn execute(&mut self, command: StatsCommand) {
        let location = Arc::clone(&self.location);
        let settings = Arc::clone(&self.settings);
        let store = self.store.take();
        let job =
            tokio::task::spawn_blocking(move || execute(command, store, &location, &settings));
        self.store = job.await.unwrap_or_else(|error| {
            tracing::error!(reason = join_failure(&error), "a stats job ended early");
            None
        });
    }
}

fn execute(
    command: StatsCommand,
    mut store: Option<Store>,
    location: &Location,
    settings: &SettingsStore,
) -> Option<Store> {
    match command {
        StatsCommand::Record { date, usage } => {
            if let Err(error) = record(&mut store, location, settings, date, usage) {
                tracing::warn!(error = %error_chain(&error), "usage was not counted");
            }
        }
        StatsCommand::Report { cancel, reply } => {
            answer(reply, "stats report", &mut store, &cancel, |store| {
                report(store, location, settings, &cancel)
            });
        }
        StatsCommand::Reset { cancel, reply } => {
            answer(reply, "stats reset", &mut store, &cancel, |store| {
                reset(store, location, &cancel)
            });
        }
    }
    store
}

/// `reply.run` catches panics. Take the connection out first so a panic drops it.
fn answer<T: Send + 'static>(
    reply: Reply<T>,
    job: &'static str,
    slot: &mut Option<Store>,
    cancel: &CancelToken,
    work: impl FnOnce(&mut Option<Store>) -> Result<T, StatsError>,
) {
    reply.run(job, || {
        if cancel.is_cancelled() {
            return Err(StatsError::Cancelled);
        }
        let mut store = slot.take();
        let result = work(&mut store);
        *slot = store;
        result
    });
}

/// The user can turn stats off while a write waits in the queue.
fn record(
    store: &mut Option<Store>,
    location: &Location,
    settings: &SettingsStore,
    date: Date,
    usage: Usage,
) -> Result<(), StatsError> {
    if !settings.snapshot()?.settings.is_stats_enabled() {
        return Ok(());
    }
    location
        .open(store, &CancelToken::never())?
        .add(date, usage)
}

/// An unreadable encrypted file can prevent other databases from getting a new key.
fn reset(
    store: &mut Option<Store>,
    location: &Location,
    cancel: &CancelToken,
) -> Result<(), StatsError> {
    let emptied = location
        .open_existing(store, cancel)
        .and_then(|store| store.map_or(Ok(()), |store| store.reset(cancel)));
    match emptied {
        Err(error) if error.is_beyond_reading() => {
            tracing::warn!(error = %error_chain(&error), "deleting stats nobody can read");
            *store = None;
            Store::delete(&location.directory)
        }
        emptied => emptied,
    }
}

fn report(
    store: &mut Option<Store>,
    location: &Location,
    settings: &SettingsStore,
    cancel: &CancelToken,
) -> Result<StatsReport, StatsError> {
    let is_on = settings.snapshot()?.settings.is_stats_enabled();
    let store = location.open_existing(store, cancel)?;
    if !is_on {
        let has_totals = store.map_or(Ok(false), |store| store.has_totals())?;
        return Ok(StatsReport::Off { has_totals });
    }
    let summary = match store {
        Some(store) => store.summary(today()?, cancel)?,
        None => None,
    };
    Ok(summary.map_or(StatsReport::Empty, StatsReport::Available))
}

#[cfg(test)]
pub(super) struct Recorded(mpsc::Receiver<StatsCommand>);

#[cfg(test)]
impl Recorded {
    pub(super) fn usage(&mut self) -> Vec<Usage> {
        std::iter::from_fn(|| self.0.try_recv().ok())
            .filter_map(|command| match command {
                StatsCommand::Record { usage, .. } => Some(usage),
                StatsCommand::Report { .. } | StatsCommand::Reset { .. } => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use aria_settings::SettingsPatch;

    use super::*;

    struct Fixture {
        home: tempfile::TempDir,
        settings: Arc<SettingsStore>,
    }

    impl Fixture {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let settings =
                Arc::new(SettingsStore::open(home.path().join("settings.toml")).unwrap());
            Self { home, settings }
        }

        fn directory(&self) -> PathBuf {
            self.home.path().join("stats")
        }

        fn channel(&self) -> (StatsRecorder, StatsHandle, StatsActor) {
            channel(
                self.directory(),
                Arc::new(StorageKey::for_tests()),
                Arc::clone(&self.settings),
            )
        }

        fn start(&self) -> (StatsRecorder, StatsHandle, tokio::task::JoinHandle<()>) {
            let (recorder, handle, actor) = self.channel();
            let running = tokio::spawn(actor.run(CancellationToken::new()));
            (recorder, handle, running)
        }

        fn turn(&self, is_on: bool) {
            let patch = SettingsPatch {
                stats_enabled: Some(is_on),
                ..Default::default()
            };
            self.settings.modify(patch).unwrap();
        }

        async fn report(&self) -> StatsReport {
            let (_, handle, running) = self.start();
            let report = handle.report().await.unwrap();
            drop(handle);
            running.await.unwrap();
            report
        }
    }

    fn asks(report: StatsReport) -> Option<u64> {
        match report {
            StatsReport::Available(summary) => summary.answered_questions,
            StatsReport::Off { .. } | StatsReport::Empty => None,
        }
    }

    #[tokio::test]
    async fn a_full_queue_drops_usage_and_a_stopping_daemon_saves_the_rest() {
        let fixture = Fixture::new();
        let (recorder, handle, actor) = fixture.channel();
        for _ in 0..=QUEUED_COMMANDS {
            recorder.record(Usage::ask());
        }
        let busy = handle.report().await;
        assert!(matches!(busy, Err(CallError::Runtime(StatsError::Busy))));
        let shutdown = CancellationToken::new();
        shutdown.cancel();

        actor.run(shutdown).await;

        assert_eq!(asks(fixture.report().await), Some(QUEUED_COMMANDS as u64));
    }

    #[tokio::test]
    async fn turning_stats_off_hides_the_numbers_and_keeps_the_totals() {
        let fixture = Fixture::new();
        assert_eq!(fixture.report().await, StatsReport::Empty);
        assert!(!fixture.directory().exists(), "reading makes no file");
        let (recorder, handle, running) = fixture.start();

        recorder.record(Usage::ask());
        assert_eq!(asks(handle.report().await.unwrap()), Some(1));
        fixture.turn(false);
        // Work that began before stats went off ends after it.
        recorder.record(Usage::ask());
        assert_eq!(
            handle.report().await.unwrap(),
            StatsReport::Off { has_totals: true }
        );
        fixture.turn(true);
        assert_eq!(asks(handle.report().await.unwrap()), Some(1));

        handle.reset().await.unwrap();
        assert_eq!(handle.report().await.unwrap(), StatsReport::Empty);
        drop((recorder, handle));
        running.await.unwrap();
    }

    #[tokio::test]
    async fn a_reset_deletes_a_file_nobody_can_read_and_counting_starts_again() {
        let fixture = Fixture::new();
        let (recorder, handle, actor) = fixture.channel();
        recorder.record(Usage::ask());
        drop((recorder, handle));
        actor.run(CancellationToken::new()).await;
        std::fs::write(fixture.directory().join(DB_FILE), [0x5A; 8192]).unwrap();

        let (recorder, handle, running) = fixture.start();
        assert!(handle.report().await.is_err());
        handle.reset().await.unwrap();
        assert_eq!(handle.report().await.unwrap(), StatsReport::Empty);
        recorder.record(Usage::ask());

        assert_eq!(asks(handle.report().await.unwrap()), Some(1));
        drop((recorder, handle));
        running.await.unwrap();
    }

    #[tokio::test]
    async fn a_reset_whose_caller_left_while_it_waited_deletes_nothing() {
        let fixture = Fixture::new();
        let (recorder, handle, actor) = fixture.channel();
        recorder.record(Usage::ask());
        let waiting = tokio::time::timeout(Duration::ZERO, handle.reset()).await;
        assert!(waiting.is_err(), "no actor runs yet");
        drop((recorder, handle));

        actor.run(CancellationToken::new()).await;

        assert_eq!(asks(fixture.report().await), Some(1));
    }

    #[tokio::test]
    async fn a_request_that_panics_fails_alone() {
        let fixture = Fixture::new();
        let location = Location {
            directory: fixture.directory(),
            key: Arc::new(StorageKey::for_tests()),
        };
        let never = CancelToken::never();
        let mut store = None;
        location.open(&mut store, &never).unwrap();
        let (reply, pending) = operation::call(|reply| reply);

        answer::<()>(reply, "test", &mut store, &never, |_| panic!("scripted"));

        assert!(matches!(pending.wait().await, Err(CallError::JobFailed)));
        assert!(store.is_none(), "the connection may hold half a change");
        assert_eq!(fixture.report().await, StatsReport::Empty);
    }

    #[tokio::test]
    async fn a_store_that_fails_to_open_is_tried_again_by_the_next_usage() {
        let fixture = Fixture::new();
        std::fs::write(fixture.directory(), "in the way").unwrap();
        let (recorder, handle, running) = fixture.start();

        recorder.record(Usage::ask());
        assert!(handle.report().await.is_err());
        std::fs::remove_file(fixture.directory()).unwrap();
        recorder.record(Usage::ask());

        assert_eq!(asks(handle.report().await.unwrap()), Some(1));
        drop((recorder, handle));
        running.await.unwrap();
    }
}
