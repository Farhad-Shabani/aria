//! Dictation initialization state and request execution owned by the daemon.

use super::super::context::Context;
use super::super::history::HistoryStore;
use super::super::records::Records;
use super::super::subscriptions::Subscriptions;
use super::assembly::{
    BuiltDictation, DictationInitializationError, EngineSlot, ModelFiles, RetryTarget,
    RuntimeExecutor, build_dictation, transcribe_retry,
};
use super::follower::EngineFollower;
use crate::daemon::DaemonLifetime;
use crate::daemon::config::{WakeConfig, auto_device};
use crate::daemon::inference::pairing_id;
use aria_indexer::Runtime as VocabularyRuntime;
use aria_kit::audio::{PushedFeed, RecordingReader, WakeWordMonitor};
use aria_kit::cancel::{CancelToken, Deadline};
use aria_platform::delivery::DeliveryFactory;
use aria_platform::volume::Mounts;
use aria_primitives::lazy::Lazy;
use aria_settings::config::{ConfigError, backend};
use aria_settings::event::EventEmitter;
use aria_settings::rpc::{Categorized, RpcErrorCode};
use aria_settings::{
    CaptureChoice, MAX_DICTATION_TIMEOUT, SettingsCache, SettingsStore, StoreError,
};
use aria_voice::config::{DictationConfig, SpeakerConfig, SttBackend};
use aria_voice::dictation::{
    ActiveDictation, DictationCoordinator, DictationError, DictationEvent, DictationEventEmitter,
    DictationOutcome, DictationRequest, DictationSettings, DictationStage, EscapeRule, Executed,
    ProjectLookup, RecordingDevice, RecordingId, StopMode, Transcribed,
    subscribers::DictationSubscribers,
};
use aria_voice::history::{HistoryEntry, HistoryError, HistorySource, RetryOptions};
use aria_voice::microphone::Gate;
use aria_voice::stt::Language;
use aria_voice::system_transcription::ReservedAudio;
use std::path::Path;
use std::sync::Arc;
use tokio_util::task::TaskTracker;
use tonic_health::server::HealthReporter;

const CALL_EVENT_THREAD: &str = "aria-dictation-call";

pub(in crate::daemon) type CallProgress = Arc<EventEmitter<DictationStage>>;

/// The engine a deferred runtime names before settings are read. A retry
/// that asks for it runs on the configured backend.
const DEFERRED_ENGINE: &str = "local";

/// What one dictation runtime is built from. Read together at startup, so
/// they travel together.
pub(in crate::daemon) struct DictationSetup {
    pub(in crate::daemon) dictation: DictationConfig,
    pub(in crate::daemon) wake: WakeConfig,
    pub(in crate::daemon) speaker: SpeakerConfig,
    pub(in crate::daemon) vocabulary: Arc<VocabularyRuntime>,
    pub(in crate::daemon) delivery: DeliveryFactory,
    /// `dictation.microphone`, which the capture reads at each press.
    pub(in crate::daemon) preference: tokio::sync::watch::Receiver<aria_settings::Microphone>,
    /// `dictation.hold_microphone`, which the capture follows between
    /// recordings.
    pub(in crate::daemon) hold_microphone: tokio::sync::watch::Receiver<bool>,
    /// `None` for a daemon that serves no phone.
    pub(in crate::daemon) phones: Option<Arc<crate::daemon::phone::PhoneMicrophone>>,
    pub(in crate::daemon) hosting: crate::daemon::hosted::Hosting,
    /// Keeps what the capture hears out of a session's recording.
    pub(in crate::daemon) reserved: ReservedAudio,
}

/// The microphone parts every other recording operation borrows: the one
/// capture backend, and the wake word's attention to suspend.
pub(in crate::daemon) struct Recorder {
    pub(in crate::daemon) capture: Arc<crate::daemon::capture::CaptureBackend>,
    pub(in crate::daemon) wake: Option<aria_kit::audio::WakeWordControl>,
}

/// Whether the stored auto-stop may end a manual recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::daemon) enum AutoStopRule {
    Setting,
    /// A hold: its release is the stop.
    Off,
}

/// What a relayed recording reads at admission, from one settings snapshot.
pub(in crate::daemon) struct RelaySettings {
    pub(in crate::daemon) dictation: DictationSettings,
    pub(in crate::daemon) phone_submits: bool,
}

pub(in crate::daemon) struct DictationRuntime {
    emitter: EventEmitter<DictationEvent>,
    settings: Arc<SettingsStore>,
    coordinator: CoordinatorState,
    history: Arc<HistoryStore>,
    microphone: Arc<Gate>,
    retry: Lazy<RetrySetup, ConfigError>,
    undo_removals: TaskTracker,
}

pub(super) struct RetrySetup {
    pub(super) dictation: DictationConfig,
    pub(super) speaker: SpeakerConfig,
    pub(super) vocabulary: Arc<VocabularyRuntime>,
    pub(super) home: std::path::PathBuf,
}

struct ReadyDictation {
    coordinator: DictationCoordinator<RuntimeExecutor>,
    slot: EngineSlot,
    /// A capture that serves no phone takes no pushed audio.
    takes_pushed: bool,
}

/// A coordinator the daemon already holds, or how to build one when the first
/// press asks for it.
enum CoordinatorState {
    Ready(ReadyDictation),
    /// Boxed: the empty slot inside is as wide as the coordinator it will
    /// hold, and a ready runtime should not pay for that.
    Deferred(Box<DeferredCoordinator>),
}

type DeferredCoordinator = Lazy<ReadyDictation, DictationInitializationError>;

impl DictationRuntime {
    /// The emitter exists from daemon construction, not from the first press.
    /// Building the local subscribers clears a stale status file at startup,
    /// and a press that fails before the pipeline exists still has somewhere
    /// to announce it.
    ///
    /// Settings and the model are read when the coordinator is built, so
    /// a fault in either reaches the press that triggered it and is announced.
    pub(in crate::daemon) fn deferred(
        context: &Context<'_>,
        subscriptions: Arc<Subscriptions>,
        settings: Arc<SettingsStore>,
        cache: Arc<SettingsCache>,
        records: Records,
        microphone: Arc<Gate>,
        vocabulary: Arc<VocabularyRuntime>,
    ) -> Self {
        let delivery = context.delivery.clone();
        let hosting = context.hosting.clone();
        let home = context.home.clone();
        let sound_muting = context.sound_muting();
        let retry_home = home.clone();
        let retry_vocabulary = Arc::clone(&vocabulary);
        let retry_cache = Arc::clone(&cache);
        Self {
            retry: Lazy::new(move || {
                let settings = retry_cache.effective();
                Ok(RetrySetup {
                    dictation: DictationConfig::load(
                        &settings,
                        &retry_home,
                        pairing_id(&retry_home),
                        auto_device(DaemonLifetime::OnDemand),
                    ),
                    speaker: SpeakerConfig::load(&settings.speaker, &retry_home),
                    vocabulary: Arc::clone(&retry_vocabulary),
                    home: retry_home.clone(),
                })
            }),
            emitter: event_emitter(context, &cache, subscriptions),
            history: Arc::clone(&records.history),
            microphone: Arc::clone(&microphone),
            settings,
            coordinator: CoordinatorState::Deferred(Box::new(DeferredCoordinator::new(
                move || {
                    let settings = cache.effective();
                    let config = DictationConfig::load(
                        &settings,
                        &home,
                        pairing_id(&home),
                        auto_device(DaemonLifetime::OnDemand),
                    );
                    let speaker = SpeakerConfig::load(&settings.speaker, &home);
                    // Only a daemon that deferred its build reaches here, and
                    // one of those lives for a single press. A wake-word monitor
                    // would have nothing to serve, so none is built whatever
                    // the settings say.
                    build_dictation(
                        DictationSetup {
                            dictation: config,
                            wake: WakeConfig::Disabled,
                            speaker,
                            vocabulary: Arc::clone(&vocabulary),
                            delivery: delivery.clone(),
                            preference: cache.microphone(),
                            hold_microphone: cache.hold_microphone(),
                            // A daemon that defers its build serves one press and no relay.
                            phones: None,
                            hosting: hosting.clone(),
                            // Nor a session, whose recording would leave it out.
                            reserved: ReservedAudio::default(),
                        },
                        &home,
                        records.clone(),
                        ModelFiles::Unchecked,
                        Arc::clone(&microphone),
                        sound_muting,
                    )
                    .map(|built| ReadyDictation {
                        coordinator: built.coordinator,
                        slot: built.slot,
                        takes_pushed: built.capture.takes_pushed(),
                    })
                },
            ))),
            undo_removals: TaskTracker::new(),
        }
    }

    /// A runtime nobody listens to and no press can build; every call fails
    /// before it records.
    #[cfg(test)]
    pub(in crate::daemon) fn detached(settings: Arc<SettingsStore>) -> Self {
        Self {
            emitter: EventEmitter::unsubscribed(),
            history: Arc::new(HistoryStore::new()),
            microphone: Gate::new(),
            retry: Lazy::new(|| Err(ConfigError::WakeRequiresMicrophone)),
            settings,
            coordinator: CoordinatorState::Deferred(Box::new(DeferredCoordinator::new(|| {
                Err(DictationInitializationError::Capture(
                    aria_kit::audio::CaptureError::SourceGone,
                ))
            }))),
            undo_removals: TaskTracker::new(),
        }
    }

    #[cfg(test)]
    pub(in crate::daemon) fn execute_with(&mut self, executor: RuntimeExecutor) {
        let policy = aria_voice::dictation::DictationPolicy::new(MAX_DICTATION_TIMEOUT)
            .expect("the longest timeout is a valid policy");
        let slot = EngineSlot::of(DEFERRED_ENGINE, executor);
        let execution: RuntimeExecutor = Box::new(slot.clone());
        self.coordinator = CoordinatorState::Ready(ReadyDictation {
            coordinator: DictationCoordinator::new(policy, execution, Arc::clone(&self.microphone)),
            slot,
            takes_pushed: false,
        });
    }

    #[cfg(test)]
    pub(in crate::daemon) fn execute_pushed_with(&mut self, executor: RuntimeExecutor) {
        self.execute_with(executor);
        if let CoordinatorState::Ready(ready) = &mut self.coordinator {
            ready.takes_pushed = true;
        }
    }

    /// See [`DictationCoordinator::spare_call`]. A daemon that defers its build
    /// runs no session.
    pub(in crate::daemon) fn spare_call(
        &self,
        app: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) {
        if let CoordinatorState::Ready(ready) = &self.coordinator {
            ready.coordinator.spare_call(app);
        }
    }

    /// Startup checks the model's files here, so a daemon that cannot recognize
    /// speech says so before it accepts a press. The caller runs the returned
    /// monitor and engine follower, which loads the model. A runtime dictates
    /// but watches neither the wake word nor settings.
    pub(in crate::daemon) fn eager(
        context: &Context<'_>,
        subscriptions: Arc<Subscriptions>,
        health: HealthReporter,
        cache: Arc<SettingsCache>,
        records: Records,
        setup: DictationSetup,
        microphone: Arc<Gate>,
    ) -> Result<
        (Self, Option<WakeWordMonitor>, Recorder, EngineFollower),
        DictationInitializationError,
    > {
        let retry_dictation = setup.dictation.clone();
        let retry_speaker = setup.speaker.clone();
        let retry_vocabulary = Arc::clone(&setup.vocabulary);
        let retry_home = context.home.to_path_buf();
        let BuiltDictation {
            slot,
            parts,
            coordinator,
            wake: monitor,
            capture,
            wake_control,
        } = build_dictation(
            setup,
            &context.home,
            records.clone(),
            ModelFiles::Checked,
            Arc::clone(&microphone),
            context.sound_muting(),
        )?;
        let runtime = Self {
            emitter: event_emitter(context, &cache, subscriptions),
            settings: Arc::new(SettingsStore::new(Arc::clone(&cache))),
            coordinator: CoordinatorState::Ready(ReadyDictation {
                coordinator,
                slot: slot.clone(),
                takes_pushed: capture.takes_pushed(),
            }),
            retry: Lazy::new(move || {
                Ok(RetrySetup {
                    dictation: retry_dictation.clone(),
                    speaker: retry_speaker.clone(),
                    vocabulary: Arc::clone(&retry_vocabulary),
                    home: retry_home.clone(),
                })
            }),
            history: records.history,
            microphone: Arc::clone(&microphone),
            undo_removals: TaskTracker::new(),
        };
        let follower =
            EngineFollower::new(slot, parts, microphone, cache, context.home.clone(), health);
        Ok((
            runtime,
            monitor,
            Recorder {
                capture,
                wake: wake_control,
            },
            follower,
        ))
    }

    /// The dictation holding the microphone, as a key sees it.
    pub(in crate::daemon) fn active_dictation(&self) -> Option<ActiveDictation> {
        self.microphone.active_dictation()
    }

    fn active_undo(&self) -> Option<Arc<aria_voice::dictation::Undo>> {
        self.ready()?.coordinator.active_undo()
    }

    pub(in crate::daemon) fn request_undo(&self) {
        if let Some(undo) = self.active_undo()
            && let Some(removal) = undo.request_undo()
        {
            self.undo_removals.spawn_blocking(move || removal.run());
        }
    }

    pub(in crate::daemon) fn discard_undo(&self) {
        if let Some(undo) = self.active_undo() {
            undo.discard();
        }
    }

    pub(in crate::daemon) fn edited_during_undo(&self) {
        if let Some(undo) = self.active_undo() {
            undo.edited();
        }
    }

    pub(in crate::daemon) fn input_passing(&self) {
        if let Some(undo) = self.active_undo() {
            undo.before_passing();
        }
    }

    pub(in crate::daemon) fn interrupt_undo(&self) {
        if let Some(undo) = self.active_undo() {
            undo.interrupt();
        }
    }

    pub(in crate::daemon) async fn drain_undo(&self) {
        self.undo_removals.close();
        self.undo_removals.wait().await;
        let deselect = self
            .ready()
            .and_then(|ready| ready.coordinator.take_deselect());
        if let Some(deselect) = deselect
            && let Err(error) = tokio::task::spawn_blocking(move || {
                let _ended = deselect;
            })
            .await
        {
            tracing::warn!(
                reason = super::super::operation::join_failure(&error),
                "could not stop the undo selection wait"
            );
        }
    }

    /// Ends the named recording and lets it finish transcribing. Returns false
    /// if it is not running, without loading a deferred coordinator.
    pub(in crate::daemon) fn stop_recording(&self, recording: RecordingId) -> bool {
        self.ready()
            .is_some_and(|ready| ready.coordinator.stop_recording(recording))
    }

    pub(in crate::daemon) fn emitter_for_call(
        &self,
        sink: impl Fn(DictationStage) + Send + 'static,
    ) -> CallProgress {
        Arc::new(EventEmitter::subscribed_by(CALL_EVENT_THREAD, sink))
    }

    fn operation_emitter(&self, sink: Option<&CallProgress>) -> DictationEventEmitter {
        let daemon = self.emitter.clone();
        let Some(sink) = sink else { return daemon };
        // A caret read can outlive the press. It must not hold the call's stream open.
        let sink = Arc::downgrade(sink);
        DictationEventEmitter::forwarded_by(move |event: DictationEvent| {
            let DictationEvent::Stage(stage) = event else {
                return daemon.emit(event);
            };
            // Some callers reject unknown progress stages or stop reading
            // at the terminal stage. Only subscribers get overlay updates.
            if !matches!(
                stage,
                DictationStage::SpeakerChanged(_)
                    | DictationStage::Capturing { .. }
                    | DictationStage::Vocabulary { .. }
                    | DictationStage::Loudness { .. }
                    | DictationStage::SegmentQueued
                    | DictationStage::ReturnDropped
                    | DictationStage::Undone { .. }
                    | DictationStage::UndoRefused { .. }
            ) && let Some(sink) = sink.upgrade()
            {
                daemon.emit(stage.clone());
                sink.emit(stage);
            } else {
                daemon.emit(stage);
            }
        })
    }

    /// A retry transcribes a stored recording again, so no app is in front.
    pub(in crate::daemon) fn history_settings(
        &self,
    ) -> Result<DictationSettings, DictationRuntimeError> {
        Ok(resolved(self.snapshot()?, None, HistorySource::Local))
    }

    /// A phone's dictation lands in whatever app is in front on this Mac.
    pub(in crate::daemon) fn relay_settings(&self) -> Result<RelaySettings, DictationRuntimeError> {
        let settings = self.snapshot()?;
        Ok(RelaySettings {
            phone_submits: settings.phone_submits,
            dictation: resolved(
                settings,
                aria_platform::delivery::frontmost_application(),
                HistorySource::Relay,
            ),
        })
    }

    fn snapshot(&self) -> Result<aria_settings::Settings, DictationRuntimeError> {
        let snapshot = self
            .settings
            .snapshot()
            .map_err(DictationRuntimeError::Settings)?;
        Ok(snapshot.settings)
    }

    /// Runs a press on the audio `feed` brings as a phone or watch records,
    /// from `device`. Escape or a manual press on the Mac stops it.
    /// `after_text` runs before the press frees the microphone.
    pub(in crate::daemon) fn dictate_pushed<T>(
        &self,
        feed: PushedFeed,
        device: Option<RecordingDevice>,
        settings: DictationSettings,
        cancel: CancelToken,
        after_text: impl FnOnce(Executed) -> Result<T, DictationError>,
    ) -> Result<T, DictationRuntimeError> {
        if cancel.is_cancelled() {
            return Err(DictationError::Cancelled.into());
        }
        let events = self.operation_emitter(None);
        let ready = match self.loaded() {
            Ok(ready) => ready,
            Err(error) => {
                events.emit(DictationStage::Failed((&error).into()));
                return Err(error.into());
            }
        };
        if !ready.takes_pushed {
            return Err(DictationRuntimeError::PushedUnsupported);
        }
        ready
            .coordinator
            .execute_pushed(feed, device, settings, cancel, &events, after_text)
            .map_err(DictationRuntimeError::Execution)
    }

    pub(in crate::daemon) fn retry_history(
        &self,
        id: u64,
        options: RetryOptions,
        cancel: CancelToken,
    ) -> Result<HistoryEntry, HistoryError> {
        let deadline = Deadline::after(MAX_DICTATION_TIMEOUT);
        check_retry(&cancel, deadline)?;
        self.history.ensure_open()?;
        let _admission = self
            .microphone
            .admit_history_retry()
            .ok_or(HistoryError::Busy)?;
        let mut lease = self.history.begin_retry(id)?;
        let requested = options.engine.unwrap_or_else(|| {
            lease
                .entry
                .dictation()
                .map(|dictation| dictation.engine.clone())
                .unwrap_or_default()
        });
        let attempt = (|| {
            let settings = self.history_settings().map_err(transcription)?;
            let settings = retry_settings(&lease.entry, settings, options.language)?;
            check_retry(&cancel, deadline)?;
            let request = cancel.clone();
            let operation =
                CancelToken::from_fn(move || request.is_cancelled() || deadline.expired());
            let retried = self.retry_on(&requested, &mut lease.recording, &settings, &operation);
            check_retry(&cancel, deadline)?;
            Ok((retried?, settings))
        })();
        match attempt {
            Ok((retried, settings)) => {
                let mut recovered = self.history.recover(
                    id,
                    retried.transcript.as_str(),
                    retried.engine,
                    settings.stt_language.as_str(),
                    settings.history_keep_audio,
                )?;
                drop(lease);
                if let Some(dictation) = recovered.dictation_mut() {
                    dictation.retrying = false;
                }
                Ok(recovered)
            }
            Err(error) => {
                self.history.attempt_failed(id, &error)?;
                Err(error)
            }
        }
    }

    /// The live coordinator serves a retry for its own engine, for a label
    /// that names no engine, or for any engine its server runs. Anything else
    /// builds a one-off pipeline, so a retry never initializes capture.
    fn retry_on(
        &self,
        requested: &str,
        recording: &mut RecordingReader,
        settings: &DictationSettings,
        cancel: &CancelToken,
    ) -> Result<Transcribed, HistoryError> {
        let running = self.ready().map(|ready| ready.slot.current());
        if let Some(engine) = running.as_ref().filter(|engine| {
            engine.name() == requested
                || engine.name() == backend::SERVER
                || !names_an_engine(requested)
        }) {
            let transcribed = engine
                .transcribe_kept(recording, settings, cancel)
                .map_err(transcription)?;
            if names_an_engine(requested) && transcribed.engine != requested {
                return Err(HistoryError::transcription(
                    RpcErrorCode::TranscriptionFailed,
                    EngineMismatch {
                        requested: requested.to_owned(),
                        ran: transcribed.engine,
                    },
                ));
            }
            return Ok(transcribed);
        }
        let setup = self.retry.get().map_err(|error| {
            HistoryError::transcription(RpcErrorCode::TranscriptionFailed, error)
        })?;
        // A swap may have changed the engine since the retry setup was read.
        let backend = running.map_or_else(
            || setup.dictation.stt.clone(),
            |engine| engine.backend.clone(),
        );
        let target = retry_target(&backend, &setup.home, requested)?;
        transcribe_retry(setup, target, recording, settings, cancel).map_err(transcription)
    }

    pub(in crate::daemon) fn execute(
        &self,
        request: DictationRequest,
        auto_stop: AutoStopRule,
        escape: EscapeRule,
        cancellation: CancelToken,
        events: Option<&CallProgress>,
    ) -> Result<DictationOutcome, DictationRuntimeError> {
        #[cfg(feature = "latency-bench")]
        aria_kit::marks::running();
        if cancellation.is_cancelled() {
            return Err(DictationRuntimeError::Execution(DictationError::Cancelled));
        }
        let snapshot = self
            .settings
            .snapshot()
            .map_err(DictationRuntimeError::Settings)?;
        let events = self.operation_emitter(events);
        let ready = match self.loaded() {
            Ok(ready) => ready,
            Err(_) if cancellation.is_cancelled() => {
                return Err(DictationRuntimeError::Execution(DictationError::Cancelled));
            }
            Err(error) => {
                events.emit(DictationStage::Failed((&error).into()));
                return Err(error.into());
            }
        };
        // Read once the coordinator is built, which may load a model, so the
        // app judged is the one in front as recording starts.
        let mut settings = DictationSettings::resolve(
            snapshot.settings,
            request,
            aria_platform::delivery::frontmost_application(),
        );
        match auto_stop {
            AutoStopRule::Setting => {}
            AutoStopRule::Off => settings.auto_stop = None,
        }
        ready
            .coordinator
            .execute(settings, escape, cancellation, &events)
            .map_err(DictationRuntimeError::Execution)
    }

    fn loaded(&self) -> Result<&ReadyDictation, DictationInitializationError> {
        match &self.coordinator {
            CoordinatorState::Ready(ready) => Ok(ready),
            CoordinatorState::Deferred(deferred) => deferred.get(),
        }
    }

    /// The coordinator once it exists, without building a deferred one.
    fn ready(&self) -> Option<&ReadyDictation> {
        match &self.coordinator {
            CoordinatorState::Ready(ready) => Some(ready),
            CoordinatorState::Deferred(deferred) => deferred.built(),
        }
    }
}

fn resolved(
    settings: aria_settings::Settings,
    application: Option<aria_platform::delivery::Application>,
    source: HistorySource,
) -> DictationSettings {
    let mut settings = DictationSettings::resolve(
        settings,
        DictationRequest::new(StopMode::OnSilence),
        application,
    );
    settings.source = source;
    settings
}

/// `DEFERRED_ENGINE` and `backend::SERVER` label a dictation, not an engine,
/// so a retry of either runs on whatever is configured.
fn names_an_engine(label: &str) -> bool {
    label != DEFERRED_ENGINE && label != backend::SERVER
}

fn retry_target<'a>(
    backend: &SttBackend,
    home: &std::path::Path,
    requested: &'a str,
) -> Result<RetryTarget<'a>, HistoryError> {
    let named = names_an_engine(requested).then_some(requested);
    match (backend, named) {
        (SttBackend::Server(_), engine) => Ok(RetryTarget::Server { engine }),
        (SttBackend::Local(local), None) => Ok(RetryTarget::Local(local.clone())),
        (SttBackend::Local(local), Some(engine)) => local
            .for_backend(engine, home)
            .map(RetryTarget::Local)
            .map_err(|error| HistoryError::transcription(RpcErrorCode::TranscriptionFailed, error)),
    }
}

fn transcription<E>(error: E) -> HistoryError
where
    E: Categorized + Send + Sync + 'static,
{
    HistoryError::transcription(error.category(), error)
}

#[derive(Debug, thiserror::Error)]
#[error("the retry ran on {ran}, not the requested {requested}")]
struct EngineMismatch {
    requested: String,
    ran: &'static str,
}

fn check_retry(cancel: &CancelToken, deadline: Deadline) -> Result<(), HistoryError> {
    if cancel.is_cancelled() {
        return Err(HistoryError::Cancelled);
    }
    if deadline.expired() {
        return Err(HistoryError::Timeout);
    }
    Ok(())
}

fn retry_settings(
    entry: &HistoryEntry,
    mut settings: DictationSettings,
    language: Option<Language>,
) -> Result<DictationSettings, HistoryError> {
    settings.stt_language = if let Some(language) = language {
        language
    } else {
        entry
            .dictation()
            .map_or("", |dictation| dictation.language.as_str())
            .parse()
            .map_err(|_| HistoryError::InvalidRequest)?
    };
    settings.own_voice_only |= entry
        .dictation()
        .is_some_and(|dictation| dictation.own_voice_only);
    // Off means vocabulary is off now, so the entry's project stays unused.
    if settings.project == ProjectLookup::Off {
        return Ok(settings);
    }
    settings.project = entry
        .project
        .as_ref()
        .map(|path| {
            let mounts = Mounts::load().map_err(|_| HistoryError::ProjectUnavailable)?;
            retry_project(path, &mounts)
        })
        .transpose()?
        .map_or(ProjectLookup::Off, ProjectLookup::Folder);
    Ok(settings)
}

/// The saved project folder, while it is still a local folder. One on a
/// network volume is never read, since a hung one would stall the retry
/// past its deadline.
fn retry_project(path: &Path, mounts: &Mounts) -> Result<aria_settings::Directory, HistoryError> {
    if !mounts.canonicalize(path).is_ok_and(|local| local.is_dir()) {
        return Err(HistoryError::ProjectUnavailable);
    }
    aria_settings::Directory::new(path.to_path_buf()).map_err(|_| HistoryError::ProjectUnavailable)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::daemon) enum DictationRuntimeError {
    #[error("failed to read settings")]
    Settings(#[source] StoreError),

    #[error(transparent)]
    Initialization(#[from] DictationInitializationError),

    #[error(transparent)]
    Execution(#[from] DictationError),

    #[error("this Mac's capture takes no pushed audio")]
    PushedUnsupported,
}

impl From<&DictationRuntimeError> for RpcErrorCode {
    fn from(error: &DictationRuntimeError) -> Self {
        match error {
            DictationRuntimeError::Settings(error) => error.into(),
            DictationRuntimeError::Initialization(error) => error.into(),
            DictationRuntimeError::Execution(error) => error.into(),
            DictationRuntimeError::PushedUnsupported => Self::Unsupported,
        }
    }
}

/// Connected clients get events whether or not local feedback plays.
fn event_emitter(
    context: &Context<'_>,
    cache: &SettingsCache,
    subscriptions: Arc<Subscriptions>,
) -> EventEmitter<DictationEvent> {
    // `capture.backend` is a restart key, so one read holds for this daemon.
    let records_microphone = !context.hosting.lends_capture()
        && matches!(
            cache.effective().choices().capture,
            CaptureChoice::Microphone
        );
    let local = plays_local_feedback(context.attended, records_microphone)
        .then(|| DictationSubscribers::new(context.paths.status_path()));
    forward_events(subscriptions, move |event| {
        if let (Some(local), DictationEvent::Stage(stage)) = (&local, &event) {
            local.observe(stage);
        }
    })
}

/// Nobody watches an unattended run, such as a test sandbox, so it plays no
/// sound and writes no banner or status file. A run that records the
/// microphone always does. Any caller running as the user can start a
/// recording. The start cue is how the person learns of it, so the environment
/// must not silence it.
fn plays_local_feedback(attended: bool, records_microphone: bool) -> bool {
    attended || records_microphone
}

fn forward_events(
    subscriptions: Arc<Subscriptions>,
    local: impl Fn(DictationEvent) + Send + 'static,
) -> EventEmitter<DictationEvent> {
    let local = EventEmitter::subscribed_by(aria_voice::dictation::EVENT_THREAD, local);
    EventEmitter::forwarded_by(move |event: DictationEvent| match &event {
        DictationEvent::RecordingCaret { recording, caret } => {
            subscriptions.broadcast_caret(*recording, *caret);
        }
        DictationEvent::Level(_) | DictationEvent::Ghost(_) => {
            subscriptions.broadcast_lossy(event);
        }
        DictationEvent::Stage(_) => {
            subscriptions.broadcast(event.clone());
            local.emit(event);
        }
        DictationEvent::Caption(_) => subscriptions.broadcast(event),
    })
}

#[cfg(test)]
mod event_tests {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    use crate::daemon::subscriptions::EVENT_BUFFER;
    use aria_voice::dictation::testing::PressSpy;

    use super::*;

    /// Local feedback announces itself by writing the idle status file.
    fn subscribes_local_feedback(capture: &str, hosting: crate::daemon::hosted::Hosting) -> bool {
        let directory = tempfile::TempDir::new().unwrap();
        let paths =
            aria_platform::runtime::RuntimePaths::in_directory(directory.path().join("runtime"))
                .prepare()
                .unwrap();
        let context = Context::detect(&paths, DaemonLifetime::OnDemand)
            .unwrap()
            .with_hosting(hosting);
        assert!(!context.attended, "a test run is unattended");
        let path = directory.path().join("settings.toml");
        std::fs::write(&path, capture).unwrap();
        let cache = SettingsCache::open(path, directory.path().to_path_buf()).unwrap();
        let _emitter = event_emitter(&context, &cache, Arc::new(Subscriptions::new()));
        paths.status_path().exists()
    }

    #[test]
    fn an_unattended_microphone_still_plays_its_cue() {
        assert!(subscribes_local_feedback("", Default::default()));
    }

    #[cfg(feature = "latency-bench")]
    #[test]
    fn a_hosted_capture_stays_quiet() {
        let hosting = crate::daemon::hosted::Hosting {
            capture: Some(crate::daemon::HostedCapture::new()),
            watch: None,
        };
        assert!(!subscribes_local_feedback("", hosting));
    }

    #[test]
    fn an_unattended_replay_stays_quiet() {
        let audio = tempfile::NamedTempFile::new().unwrap();
        let settings = format!(
            "[capture]\nbackend = \"wav_file\"\npath = \"{}\"\n",
            audio.path().display()
        );
        assert!(!subscribes_local_feedback(&settings, Default::default()));
    }

    #[tokio::test]
    async fn stage_events_reach_subscribers_while_local_feedback_is_blocked() {
        use tokio_stream::StreamExt;

        let subscriptions = Arc::new(Subscriptions::new());
        let mut stream = subscriptions.subscribe().unwrap();
        let (entered, waiting) = channel();
        let (release, blocked) = channel::<()>();
        let emitter = forward_events(Arc::clone(&subscriptions), move |_| {
            if entered.send(()).is_ok() {
                let _ = blocked.recv();
            }
        });
        emitter.emit(DictationStage::Recording {
            id: RecordingId(1),
            origin: aria_voice::dictation::RecordingOrigin::Local,
            delivery: aria_settings::DeliveryMode::Complete,
            route: aria_voice::dictation::TranscriptRoute::Deliver,
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..EVENT_BUFFER * 2 {
            emitter.emit(DictationEvent::RecordingCaret {
                recording: RecordingId(1),
                caret: None,
            });
        }
        let voice = DictationStage::SpeakerChanged(aria_voice::dictation::HeardSpeaker::KeptOut);
        emitter.emit(voice.clone());
        let observed = tokio::time::timeout(Duration::from_millis(100), async {
            stream.next().await.unwrap().unwrap();
            let stage = stream.next().await.unwrap().unwrap();
            let caret = stream.next().await.unwrap().unwrap();
            (stage, caret)
        })
        .await;
        drop(release);
        let (stage, caret) = observed.unwrap();
        assert_eq!(stage, crate::ipc::wire::Event::from(voice));
        assert_eq!(
            caret,
            crate::ipc::wire::Event::from(DictationEvent::RecordingCaret {
                recording: RecordingId(1),
                caret: None,
            })
        );
    }

    #[tokio::test]
    async fn a_stage_event_closes_a_subscription_full_of_levels() {
        use tokio_stream::StreamExt;

        let subscriptions = Arc::new(Subscriptions::new());
        let mut stream = subscriptions.subscribe().unwrap();
        let emitter = forward_events(Arc::clone(&subscriptions), |_| {});
        for _level in 0..EVENT_BUFFER {
            emitter.emit(aria_voice::dictation::MicLevel {
                recording: RecordingId(1),
                level: 0.5,
            });
        }
        emitter.emit(DictationStage::Transcribing);
        let closed = tokio::time::timeout(Duration::from_millis(100), async {
            while stream.next().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "a full subscription outlived a stage event");
    }

    fn detached_runtime() -> (tempfile::TempDir, DictationRuntime) {
        let directory = tempfile::tempdir().unwrap();
        let settings =
            Arc::new(SettingsStore::open(directory.path().join("settings.toml")).unwrap());
        (directory, DictationRuntime::detached(settings))
    }

    #[test]
    fn caret_updates_neither_fill_call_progress_nor_keep_the_call_open() {
        let (_directory, runtime) = detached_runtime();
        let (call, progress) = channel();
        let (release, blocked) = channel::<()>();
        let sink = runtime.emitter_for_call(move |stage| {
            call.send(stage).unwrap();
            let _ = blocked.recv();
        });
        let operation = runtime.operation_emitter(Some(&sink));
        let timeout = Duration::from_secs(2);
        operation.emit(DictationStage::SegmentDelivered);
        assert_eq!(
            progress.recv_timeout(timeout).unwrap(),
            DictationStage::SegmentDelivered
        );
        for _ in 0..EVENT_BUFFER * 2 {
            operation.emit(DictationEvent::RecordingCaret {
                recording: RecordingId(1),
                caret: None,
            });
        }
        operation.emit(DictationStage::Transcribing);
        drop(sink);
        drop(release);
        assert_eq!(
            progress.recv_timeout(timeout).unwrap(),
            DictationStage::Transcribing
        );
        assert_eq!(
            progress.recv_timeout(timeout),
            Err(RecvTimeoutError::Disconnected)
        );
        drop(operation);
    }

    #[tokio::test]
    async fn overlay_stages_reach_subscribers_without_changing_call_progress() {
        use tokio_stream::StreamExt;

        let (_directory, mut runtime) = detached_runtime();
        let subscriptions = Arc::new(Subscriptions::new());
        let mut stream = subscriptions.subscribe().unwrap();
        runtime.emitter = forward_events(subscriptions, |_| {});
        let id = RecordingId(1);
        let timeout = Duration::from_secs(2);
        for result in [
            DictationStage::Undone { id },
            DictationStage::UndoRefused { id },
        ] {
            let (call, progress) = channel();
            let events = runtime.emitter_for_call(move |stage| call.send(stage).unwrap());
            let operation = runtime.operation_emitter(Some(&events));
            for stage in [
                DictationStage::Capturing {
                    id,
                    microphone: aria_voice::dictation::CapturedMicrophone::Prerecorded,
                },
                DictationStage::Vocabulary {
                    id,
                    readiness: aria_voice::dictation::VocabularyReadiness::Ready,
                },
                DictationStage::SpeakerChanged(aria_voice::dictation::HeardSpeaker::KeptOut),
                DictationStage::SegmentQueued,
                DictationStage::Transcribing,
                DictationStage::Cancelled,
                result,
            ] {
                operation.emit(stage.clone());
                let received = tokio::time::timeout(timeout, stream.next()).await.unwrap();
                assert_eq!(
                    received.unwrap().unwrap(),
                    crate::ipc::wire::Event::from(stage)
                );
            }
            drop(operation);
            drop(events);
            for expected in [DictationStage::Transcribing, DictationStage::Cancelled] {
                assert_eq!(progress.recv_timeout(timeout).unwrap(), expected);
            }
            assert!(matches!(
                progress.recv_timeout(timeout),
                Err(RecvTimeoutError::Disconnected)
            ));
        }
    }

    #[test]
    fn successive_operations_enqueue_before_returning_to_the_caller() {
        let (_directory, mut runtime) = detached_runtime();
        let (sent, received) = channel();
        runtime.emitter = EventEmitter::forwarded_by(move |message| {
            sent.send((std::thread::current().id(), message)).unwrap();
        });
        let first = runtime.operation_emitter(None);
        let second = runtime.operation_emitter(None);
        let delivered = DictationStage::Delivered {
            outcome: None,
            words: 0,
        };
        let recording = DictationStage::Recording {
            id: RecordingId(2),
            origin: aria_voice::dictation::RecordingOrigin::Local,
            delivery: aria_settings::DeliveryMode::Complete,
            route: aria_voice::dictation::TranscriptRoute::Deliver,
        };
        first.emit(delivered.clone());
        second.emit(recording.clone());

        for stage in [delivered, recording] {
            let (thread, event) = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(thread, std::thread::current().id());
            assert_eq!(event, DictationEvent::Stage(stage));
        }
    }

    #[test]
    fn delayed_events_reach_each_sink_once() {
        let (_directory, mut runtime) = detached_runtime();
        let (entered, waiting) = channel();
        let (release, blocked) = channel();
        let (daemon, daemon_events) = channel();
        runtime.emitter = EventEmitter::subscribed_by("aria-test-delayed-events", move |event| {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            daemon.send(event).unwrap();
        });
        let (call, call_events) = channel();
        let events = runtime.emitter_for_call(move |stage| call.send(stage).unwrap());
        assert!(
            runtime
                .execute(
                    DictationRequest::new(StopMode::OnSilence),
                    AutoStopRule::Setting,
                    EscapeRule::Passes,
                    CancelToken::never(),
                    Some(&events)
                )
                .is_err()
        );
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            runtime
                .execute(
                    DictationRequest::new(StopMode::OnSilence),
                    AutoStopRule::Setting,
                    EscapeRule::Passes,
                    CancelToken::never(),
                    Some(&events)
                )
                .is_err()
        );
        runtime.emitter.emit(DictationStage::Delivered {
            outcome: None,
            words: 0,
        });
        drop(events);
        drop(runtime);
        for _ in 0..3 {
            release.send(()).unwrap();
        }
        let mut failures = 0;
        let mut relay = 0;
        for _ in 0..3 {
            match daemon_events.recv_timeout(Duration::from_secs(2)).unwrap() {
                DictationEvent::Stage(DictationStage::Failed(_)) => failures += 1,
                DictationEvent::Stage(DictationStage::Delivered { .. }) => relay += 1,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(failures, 2);
        assert_eq!(relay, 1);
        assert!(matches!(
            daemon_events.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        ));
        for _ in 0..2 {
            assert!(matches!(
                call_events.recv_timeout(Duration::from_secs(2)).unwrap(),
                DictationStage::Failed(_)
            ));
        }
        assert!(matches!(
            call_events.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn a_capture_without_pushed_input_refuses_a_pushed_press() {
        let (_directory, mut runtime) = detached_runtime();
        let spy = PressSpy::default();
        runtime.execute_with(Box::new(spy.clone()));
        let (_samples, rest) = std::sync::mpsc::channel();

        let refused = runtime.dictate_pushed(
            PushedFeed::new(vec![0; 160], rest, Duration::from_secs(1), |_end| {}),
            Some(RecordingDevice::Phone),
            runtime.relay_settings().unwrap().dictation,
            CancelToken::never(),
            |_executed| Ok(()),
        );

        assert!(matches!(
            refused,
            Err(DictationRuntimeError::PushedUnsupported)
        ));
        assert!(spy.runs().is_empty(), "no press starts");
    }

    #[test]
    fn a_hold_runs_without_the_stored_auto_stop() {
        let (_directory, mut runtime) = detached_runtime();
        let spy = PressSpy::default();
        runtime.execute_with(Box::new(spy.clone()));

        for rule in [AutoStopRule::Setting, AutoStopRule::Off] {
            let _no_speech = runtime.execute(
                DictationRequest::new(StopMode::Manual),
                rule,
                EscapeRule::Passes,
                CancelToken::never(),
                None,
            );
        }

        let auto_stops: Vec<_> = spy.runs().iter().map(|(auto_stop, _)| *auto_stop).collect();
        assert_eq!(
            auto_stops,
            [Some(aria_kit::audio::AutoStop::default()), None]
        );
    }

    #[test]
    fn escape_cancels_only_a_press_started_to_allow_it() {
        let (_directory, mut runtime) = detached_runtime();
        let spy = PressSpy::default();
        runtime.execute_with(Box::new(spy.clone()));

        for rule in [EscapeRule::Cancels, EscapeRule::Passes] {
            let _no_speech = runtime.execute(
                DictationRequest::new(StopMode::Manual),
                AutoStopRule::Setting,
                rule,
                CancelToken::never(),
                None,
            );
        }

        let escapes: Vec<_> = spy.runs().iter().map(|(_, escape)| *escape).collect();
        assert_eq!(escapes, [EscapeRule::Cancels, EscapeRule::Passes]);
    }
}

#[cfg(test)]
mod error_tests {
    use aria_settings::Position;
    use aria_settings::rpc::{RpcErrorCode, RpcFailure};

    use super::*;

    /// A settings fault keeps its place however deep it sits in the chain,
    /// so a press refused by an invalid file points at the line.
    #[test]
    fn a_settings_fault_keeps_its_place_through_a_runtime_error() {
        let fault = aria_settings::Loaded::parse(
            "[memory]\nenabled = maybe\n",
            std::path::Path::new("/home"),
        )
        .expect_err("invalid");
        let error = DictationRuntimeError::Settings(aria_settings::StoreError::FileInvalid(fault));

        let failure = RpcFailure::from(&error);

        assert_eq!(failure.code, RpcErrorCode::SettingsInvalid);
        assert_eq!(
            failure.settings_position,
            Some(Position {
                line: 2,
                column: 11
            })
        );
    }
}

#[cfg(test)]
mod history_tests {
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use aria_settings::Settings;
    use aria_voice::dictation::{DictationExecutor, DictationPolicy, Executed, ExecutionControl};
    use aria_voice::history::{AudioAvailability, DictationContent, HistorySource, HistoryStatus};

    use super::*;

    struct RetrySpy {
        seen: Arc<Mutex<Vec<(String, bool)>>>,
        cancel: Option<CancelToken>,
        silent: bool,
    }

    impl DictationExecutor for RetrySpy {
        fn execute(
            &self,
            _: DictationSettings,
            _: aria_voice::dictation::PressAudio,
            _: &Arc<ExecutionControl>,
            _: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            panic!("history retry must not capture or deliver");
        }

        fn transcribe(
            &self,
            recording: &mut RecordingReader,
            language: &Language,
            own_voice_only: bool,
            project: Option<&aria_settings::Directory>,
            _: &aria_voice::dictation::Cleanup,
            _: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            assert!(recording.ended_at().is_some());
            assert!(project.is_none());
            self.seen
                .lock()
                .unwrap()
                .push((language.as_str().to_owned(), own_voice_only));
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
                return Err(DictationError::Cancelled);
            }
            if self.silent {
                return Err(DictationError::NoSpeech);
            }
            Ok(Transcribed {
                transcript: aria_voice::stt::Transcript::new("recovered words").unwrap(),
                engine: "test",
            })
        }
    }

    fn entry() -> HistoryEntry {
        HistoryEntry {
            id: 0,
            title: None,
            content: aria_voice::history::HistoryContent::Dictation(DictationContent {
                language: "fr".into(),
                engine: "test".into(),
                own_voice_only: true,
                audio: AudioAvailability::Unavailable,
                recording_issue: None,
                retrying: false,
            }),
            created_at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
            duration_ms: Some(1_000),
            source: HistorySource::Local,
            application: None,
            project: None,
            text: "partial".into(),
            complete: false,
            result_count: 0,
            status: HistoryStatus::TranscriptionFailed,
            error: None,
            warning: None,
            deletion_pending: false,
        }
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        runtime: DictationRuntime,
        original: HistoryEntry,
        seen: Arc<Mutex<Vec<(String, bool)>>>,
    }

    impl Fixture {
        fn new(cancel: Option<CancelToken>) -> Self {
            Self::build(cancel, false)
        }

        fn silent() -> Self {
            Self::build(None, true)
        }

        fn build(cancel: Option<CancelToken>, silent: bool) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let history = Arc::new(HistoryStore::open(
                &directory.path().join("history"),
                Arc::new(crate::daemon::storage::StorageKey::for_tests()),
            ));
            let original = history
                .storage()
                .unwrap()
                .insert(entry(), Some(&[0.25; 16_000]))
                .unwrap();
            let settings =
                Arc::new(SettingsStore::open(directory.path().join("settings.toml")).unwrap());
            let microphone = Gate::new();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let executor: RuntimeExecutor = Box::new(RetrySpy {
                seen: Arc::clone(&seen),
                cancel,
                silent,
            });
            let slot = EngineSlot::of("test", executor);
            let execution: RuntimeExecutor = Box::new(slot.clone());
            let coordinator = DictationCoordinator::new(
                DictationPolicy::new(MAX_DICTATION_TIMEOUT).unwrap(),
                execution,
                Arc::clone(&microphone),
            );
            Self {
                _directory: directory,
                original,
                seen,
                runtime: DictationRuntime {
                    emitter: EventEmitter::unsubscribed(),
                    settings,
                    coordinator: CoordinatorState::Ready(ReadyDictation {
                        coordinator,
                        slot,
                        takes_pushed: false,
                    }),
                    history,
                    microphone,
                    retry: Lazy::new(|| Err(ConfigError::WakeRequiresMicrophone)),
                    undo_removals: TaskTracker::new(),
                },
            }
        }
    }

    #[test]
    fn retry_recovers_the_same_entry_without_capture_or_delivery() {
        let fixture = Fixture::new(None);
        fixture
            .runtime
            .settings
            .modify(aria_settings::SettingsPatch {
                history_enabled: Some(false),
                ..Default::default()
            })
            .unwrap();
        let entry = fixture
            .runtime
            .retry_history(
                fixture.original.id,
                RetryOptions::default(),
                CancelToken::never(),
            )
            .unwrap();
        assert_eq!(entry.id, fixture.original.id);
        assert_eq!(entry.created_at_ms, fixture.original.created_at_ms);
        assert_eq!(entry.text, "recovered words");
        assert_eq!(entry.status, HistoryStatus::Recovered);
        assert!(entry.complete);
        assert!(!entry.dictation().unwrap().retrying);
        assert!(!matches!(
            entry.audio(),
            AudioAvailability::Available { .. }
        ));
        assert_eq!(*fixture.seen.lock().unwrap(), [("fr".to_owned(), true)]);
        assert!(fixture.runtime.microphone.admit_return_press().is_some());
    }

    #[test]
    fn a_retry_of_a_label_runs_on_the_engine_already_loaded() {
        let fixture = Fixture::new(None);
        fixture
            .runtime
            .settings
            .modify(aria_settings::SettingsPatch {
                history_keep_audio: Some(true),
                ..Default::default()
            })
            .unwrap();
        for label in [DEFERRED_ENGINE, backend::SERVER] {
            let entry = fixture
                .runtime
                .retry_history(
                    fixture.original.id,
                    RetryOptions {
                        engine: Some(label.to_owned()),
                        language: None,
                    },
                    CancelToken::never(),
                )
                .expect("the running engine serves a label");
            assert_eq!(entry.dictation().unwrap().engine, "test");
        }
    }

    #[test]
    fn language_override_is_saved_and_retained_audio_can_regenerate_again() {
        let fixture = Fixture::new(None);
        fixture
            .runtime
            .settings
            .modify(aria_settings::SettingsPatch {
                history_keep_audio: Some(true),
                ..Default::default()
            })
            .unwrap();
        let original_audio = fixture
            .runtime
            .history
            .get(fixture.original.id)
            .unwrap()
            .audio();
        let options = RetryOptions {
            engine: Some("test".to_owned()),
            language: Some(Language::Automatic),
        };
        let updated = fixture
            .runtime
            .retry_history(fixture.original.id, options, CancelToken::never())
            .unwrap();
        assert_eq!(updated.dictation().unwrap().language, "auto");
        assert_eq!(updated.dictation().unwrap().engine, "test");
        assert_eq!(updated.audio(), original_audio);
        let again = fixture
            .runtime
            .retry_history(
                fixture.original.id,
                RetryOptions::default(),
                CancelToken::never(),
            )
            .unwrap();
        assert_eq!(again.audio(), original_audio);
        assert_eq!(
            *fixture.seen.lock().unwrap(),
            [("auto".to_owned(), true), ("auto".to_owned(), true)]
        );
    }

    #[test]
    fn a_retry_that_hears_no_speech_reports_no_speech() {
        let fixture = Fixture::silent();
        let Err(error) = fixture.runtime.retry_history(
            fixture.original.id,
            RetryOptions::default(),
            CancelToken::never(),
        ) else {
            panic!("a silent retry must fail");
        };
        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::NoSpeech);
        let entry = fixture.runtime.history.get(fixture.original.id).unwrap();
        assert_eq!(
            entry.error.map(|failure| failure.code),
            Some(RpcErrorCode::NoSpeech)
        );
    }

    #[test]
    fn failed_engine_override_preserves_original_text_and_metadata() {
        let fixture = Fixture::new(None);
        let options = RetryOptions {
            engine: Some("whisper".to_owned()),
            language: Some(Language::Automatic),
        };
        assert!(matches!(
            fixture
                .runtime
                .retry_history(fixture.original.id, options, CancelToken::never()),
            Err(HistoryError::Transcription { .. })
        ));
        let unchanged = fixture.runtime.history.get(fixture.original.id).unwrap();
        assert_eq!(unchanged.text, fixture.original.text);
        assert_eq!(
            unchanged.dictation().unwrap().engine,
            fixture.original.dictation().unwrap().engine
        );
        assert_eq!(
            unchanged.dictation().unwrap().language,
            fixture.original.dictation().unwrap().language
        );
        assert_eq!(
            unchanged.error,
            Some(aria_settings::rpc::RpcFailure::new(
                RpcErrorCode::TranscriptionFailed,
                "history transcription failed"
            ))
        );
        assert!(matches!(
            unchanged.audio(),
            AudioAvailability::Available { .. }
        ));
        assert!(!unchanged.dictation().unwrap().retrying);
        assert!(fixture.seen.lock().unwrap().is_empty());
        assert!(fixture.runtime.microphone.admit_return_press().is_some());
    }

    #[tokio::test]
    async fn remote_history_retry_records_the_engine_the_server_ran() {
        use std::sync::atomic::Ordering;
        let server = crate::daemon::inference::host::tests::Fixture::start().await;
        let mut fixture = Fixture::new(None);
        let home = fixture._directory.path().to_owned();
        server.pair_home(home.clone()).await;
        let observed = Arc::clone(&server.observed);
        tokio::task::spawn_blocking(move || {
            let audio = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../aria-wake/tests/fixtures/negative.wav");
            let mut speech = RecordingReader::from_wav_file(&audio).unwrap();
            speech.fill().unwrap();
            let project = home.join("original-project");
            std::fs::create_dir(&project).unwrap();
            let mut original = entry();
            original.dictation_mut().unwrap().engine = backend::SERVER.into();
            original.dictation_mut().unwrap().own_voice_only = false;
            original.project = Some(project.clone());
            let original = fixture
                .runtime
                .history
                .storage()
                .unwrap()
                .insert(original, Some(speech.samples()))
                .unwrap();
            fixture
                .runtime
                .settings
                .modify(aria_settings::SettingsPatch {
                    history_keep_audio: Some(true),
                    ..Default::default()
                })
                .unwrap();
            let home_dir = home.clone();
            let mut config = DictationConfig::load(
                &aria_settings::testing::file(""),
                &home_dir,
                None,
                aria_voice::config::SttDevice::Cpu,
            );
            config.stt = SttBackend::Server(crate::daemon::inference::pairing_id(&home_dir));
            config.capture = aria_voice::config::CaptureConfig::WavFile {
                path: audio,
                pace: aria_kit::audio::ReplayPace::Immediate,
            };
            let speaker =
                SpeakerConfig::load(&aria_settings::SettingsFile::default().speaker, &home_dir);
            let (vocabulary, _worker) = VocabularyRuntime::new(
                false,
                crate::daemon::vocabulary::personal_sources_in(&home.join("vocabulary")),
                Arc::clone(&fixture.runtime.settings),
                home.to_path_buf(),
            );
            let built = build_dictation(
                DictationSetup {
                    dictation: config.clone(),
                    speaker: speaker.clone(),
                    vocabulary: Arc::clone(&vocabulary),
                    wake: WakeConfig::Disabled,
                    delivery: DeliveryFactory::detect(&home),
                    preference: tokio::sync::watch::channel(aria_settings::Microphone::Automatic).1,
                    hold_microphone: tokio::sync::watch::channel(true).1,
                    phones: None,
                    hosting: Default::default(),
                    reserved: ReservedAudio::default(),
                },
                &home,
                Records::without_stats(Arc::clone(&fixture.runtime.history)),
                ModelFiles::Checked,
                Arc::clone(&fixture.runtime.microphone),
                aria_voice::dictation::SoundMuting::Never,
            )
            .unwrap();
            assert_eq!(built.slot.current().name(), backend::SERVER);
            fixture.runtime.coordinator = CoordinatorState::Ready(ReadyDictation {
                coordinator: built.coordinator,
                slot: built.slot,
                takes_pushed: false,
            });
            fixture.runtime.retry = Lazy::new(move || {
                Ok(RetrySetup {
                    dictation: config.clone(),
                    speaker: speaker.clone(),
                    vocabulary: Arc::clone(&vocabulary),
                    home: home.clone(),
                })
            });
            for named in [None, Some("whisper")] {
                let result = fixture
                    .runtime
                    .retry_history(
                        original.id,
                        RetryOptions {
                            engine: named.map(Into::into),
                            language: None,
                        },
                        CancelToken::never(),
                    )
                    .unwrap();
                assert_eq!(result.id, original.id);
                assert_eq!(result.created_at_ms, original.created_at_ms);
                assert_eq!(result.dictation().unwrap().engine, "whisper");
                assert_eq!(result.dictation().unwrap().language, "fr");
                assert_eq!(result.project.as_deref(), Some(project.as_path()));
                assert_eq!(result.audio(), original.audio());
                assert_eq!(result.status, HistoryStatus::Recovered);
                assert!(!result.dictation().unwrap().retrying);
                assert!(result.text.starts_with("native words"));
            }
            assert_eq!(observed.native.load(Ordering::SeqCst), 2);
            assert_eq!(observed.calls.load(Ordering::SeqCst), 0);
            assert!(matches!(
                fixture.runtime.retry_history(
                    original.id,
                    RetryOptions {
                        engine: Some("parakeet".into()),
                        language: None,
                    },
                    CancelToken::never(),
                ),
                Err(HistoryError::Transcription { .. })
            ));
        })
        .await
        .unwrap();
        server.stop().await;
    }

    #[test]
    fn cancellation_preserves_partial_text_and_releases_audio_and_gate() {
        let cancel = CancelToken::new();
        let fixture = Fixture::new(Some(cancel.clone()));
        assert!(matches!(
            fixture
                .runtime
                .retry_history(fixture.original.id, RetryOptions::default(), cancel),
            Err(HistoryError::Cancelled)
        ));
        let entry = fixture.runtime.history.get(fixture.original.id).unwrap();
        assert_eq!(entry.text, "partial");
        assert_eq!(entry.error, Some((&HistoryError::Cancelled).into()));
        assert_eq!(entry.status, HistoryStatus::TranscriptionFailed);
        assert!(!entry.dictation().unwrap().retrying);
        assert!(matches!(entry.audio(), AudioAvailability::Available { .. }));
        assert!(fixture.runtime.microphone.admit_return_press().is_some());
        assert!(
            fixture
                .runtime
                .history
                .storage()
                .unwrap()
                .begin_retry(entry.id)
                .is_ok()
        );
    }

    #[test]
    fn admission_failure_never_pins_audio_or_calls_the_engine() {
        let fixture = Fixture::new(None);
        let _claim = fixture.runtime.microphone.admit_enrollment().unwrap();
        assert!(matches!(
            fixture.runtime.retry_history(
                fixture.original.id,
                RetryOptions::default(),
                CancelToken::never()
            ),
            Err(HistoryError::Busy)
        ));
        assert!(
            !fixture
                .runtime
                .history
                .get(fixture.original.id)
                .unwrap()
                .dictation()
                .unwrap()
                .retrying
        );
        assert!(fixture.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_retry_never_reads_a_project_on_a_network_volume() {
        let temp = tempfile::tempdir().unwrap();
        let share = temp.path().canonicalize().unwrap().join("share");
        std::fs::create_dir(&share).unwrap();
        let local = Mounts::load().unwrap();

        assert!(retry_project(&share, &local).is_ok());
        assert!(matches!(
            retry_project(&share, &Mounts::from_network([share.clone()])),
            Err(HistoryError::ProjectUnavailable)
        ));
    }

    #[test]
    fn retry_preserves_original_context_and_never_weakens_voice_restriction() {
        let directory = tempfile::tempdir().unwrap();
        let current = Settings {
            own_voice_only: true,
            vocabulary_enabled: true,
            vocabulary_dir: Some(
                aria_settings::Directory::new(directory.path().to_path_buf()).unwrap(),
            ),
            ..Default::default()
        };
        let mut original = entry();
        original.dictation_mut().unwrap().own_voice_only = false;
        let resolved = retry_settings(
            &original,
            DictationSettings::resolve(
                current.clone(),
                DictationRequest::new(StopMode::OnSilence),
                None,
            ),
            None,
        )
        .unwrap();
        assert!(
            resolved.project == ProjectLookup::Off,
            "explicit original no-project stays disabled"
        );
        assert!(resolved.own_voice_only, "current stronger restriction wins");
        original.project = Some(directory.path().join("missing"));
        assert!(matches!(
            retry_settings(
                &original,
                DictationSettings::resolve(
                    current.clone(),
                    DictationRequest::new(StopMode::OnSilence),
                    None,
                ),
                None,
            ),
            Err(HistoryError::ProjectUnavailable)
        ));
        let off = Settings {
            vocabulary_enabled: false,
            ..current
        };
        original.project = Some(directory.path().to_path_buf());
        assert!(
            retry_settings(
                &original,
                DictationSettings::resolve(off, DictationRequest::new(StopMode::OnSilence), None),
                None,
            )
            .unwrap()
            .project
                == ProjectLookup::Off,
            "vocabulary turned off since keeps the retry off"
        );
        assert!(matches!(
            check_retry(&CancelToken::never(), Deadline::after(Duration::ZERO)),
            Err(HistoryError::Timeout)
        ));
    }

    #[tokio::test]
    async fn drain_undo_waits_for_an_in_flight_removal() {
        let directory = tempfile::TempDir::new().expect("the test directory should be created");
        let runtime = DictationRuntime::detached(Arc::new(
            SettingsStore::open(directory.path().join("settings.toml"))
                .expect("the settings store should open"),
        ));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        runtime.undo_removals.spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("removal should start");

        let mut draining = std::pin::pin!(runtime.drain_undo());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut draining)
                .await
                .is_err(),
            "drain_undo must wait while a removal is still running"
        );
        let _ = release_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), draining)
            .await
            .expect("drain_undo should finish once the removal completes");
    }
}
