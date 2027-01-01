//! Composition of a dictation capability: engine selection, the model's
//! load, and the coordinator the runtime executes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockWriteGuard};
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_kit::primitives::slot::Slot;
use aria_kit::voice_activity::{LeveledVad, SileroVad};

use super::super::capture::{CaptureBackend, PreparedCapture};
use super::super::hosted::Hosting;
use super::super::inference::client::RemoteRecognizer;
use super::DictationSetup;
use aria_indexer::Runtime as VocabularyRuntime;
use aria_indexer::{Lookup, PressVocabulary, Readiness};
use aria_kit::audio::{CaptureError, RecordingReader, WakeWordControl, WakeWordMonitor};
use aria_kit::transcription::FavoredWords;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_platform::delivery::{DeliveryError, DeliveryFactory, Destination, PlatformTextDelivery};
use aria_settings::Directory;
use aria_settings::config::ConfigError;
use aria_settings::rpc::RpcErrorCode;
use aria_voice::config::{DictationConfig, PairingId, SpeakerConfig, SttBackend, SttConfig};
use aria_voice::dictation::{
    Cleanup, Cursor, DictationCoordinator, DictationError, DictationEventEmitter,
    DictationExecutor, DictationPipeline, DictationPolicy, DictationPolicyError, DictationSettings,
    Executed, ExecutionControl, PressAudio, PressNames, ProjectLookup, Rewrites, SoundMuting,
    Transcribed, VocabularyLookup, VocabularyOutcome, VocabularyReadiness,
};
use aria_voice::stt::{
    Language, Mode, Recognizer, Stream, Streaming, Transcription, TranscriptionError, Whole,
    behind_speech_gate,
};

use super::super::history::History;
use super::super::records::Records;
use super::super::stats::StatsRecorder;
use super::model_load::{LoadOutcome, LoadState, ModelLoad, ModelLoader, UnloadOutcome};

use aria_segmentation::pyannote::Pyannote;
use aria_speaker::wespeaker::WeSpeaker;
use aria_stt::EngineConfig;

use aria_voice::microphone::{Claim, Gate};
use aria_voice::speaker;
use aria_voice::stats::Usage;

pub(super) type RuntimeExecutor = Box<dyn DictationExecutor>;

type Pipeline<T, M> = DictationPipeline<
    Arc<CaptureBackend>,
    LeveledVad<SileroVad>,
    WeSpeaker,
    Pyannote,
    T,
    M,
    (),
    Cursor<PlatformTextDelivery>,
    History,
>;

struct EngineExecution<T: Recognizer, M: Mode> {
    engine: &'static str,
    pipeline: Pipeline<T, M>,
    wake: Option<WakeWordControl>,
    /// Read before every press: a voice enrolled since the daemon started
    /// must be recognized without restarting it.
    speaker: SpeakerConfig,
    vocabulary: Arc<VocabularyRuntime>,
    stats: StatsRecorder,
}

impl<T, M> EngineExecution<T, M>
where
    T: Recognizer,
    M: Mode,
{
    fn suspended<R>(
        &self,
        work: impl FnOnce() -> Result<R, DictationError>,
    ) -> Result<R, DictationError> {
        let _wake_suspension = self
            .wake
            .as_ref()
            .map(WakeWordControl::suspend)
            .transpose()
            .map_err(DictationError::Capture)?;
        self.pipeline
            .refresh_enrolled(speaker::enrolled(&self.speaker));
        work()
    }
}

struct IndexedNames(PressVocabulary);

impl PressNames for IndexedNames {
    fn find(&mut self, destination: Option<Destination>) {
        self.0.find(destination);
    }

    fn names(&mut self) -> Arc<VocabularyMatcher> {
        self.0.names()
    }

    fn favored(&self) -> FavoredWords {
        self.0.favored()
    }

    fn readiness(&self) -> Option<VocabularyReadiness> {
        self.0.readiness().map(vocabulary_readiness)
    }

    fn finish(&mut self) -> VocabularyOutcome {
        let outcome = self.0.finish();
        let lookup = match outcome.lookup {
            Lookup::Off => VocabularyLookup::Off,
            Lookup::Preset => VocabularyLookup::Preset,
            Lookup::NotStarted => VocabularyLookup::NotStarted,
            Lookup::Pending => VocabularyLookup::Pending,
            Lookup::Found(elapsed) => VocabularyLookup::Found(elapsed),
            Lookup::Fallback(elapsed) => VocabularyLookup::Fallback(elapsed),
            Lookup::NoProject(elapsed) => VocabularyLookup::NoProject(elapsed),
            Lookup::TimedOut(elapsed) => VocabularyLookup::TimedOut(elapsed),
            Lookup::Cancelled(elapsed) => VocabularyLookup::Cancelled(elapsed),
            Lookup::Superseded => VocabularyLookup::Superseded,
            Lookup::Failed(elapsed) => VocabularyLookup::Failed(elapsed),
        };
        VocabularyOutcome {
            project: outcome.project,
            lookup,
            readiness: outcome.readiness.map(vocabulary_readiness),
        }
    }
}

fn vocabulary_readiness(readiness: Readiness) -> VocabularyReadiness {
    match readiness {
        Readiness::Loading => VocabularyReadiness::Loading,
        Readiness::Ready => VocabularyReadiness::Ready,
        Readiness::Empty => VocabularyReadiness::Empty,
    }
}

impl<T, M> DictationExecutor for EngineExecution<T, M>
where
    T: Recognizer,
    M: Mode,
{
    fn execute(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        let runtime = Arc::clone(&self.vocabulary);
        let mut names = IndexedNames(match settings.project.clone() {
            ProjectLookup::InFront { fallback } => PressVocabulary::in_front(runtime, fallback),
            ProjectLookup::Folder(folder) => PressVocabulary::in_folder(runtime, folder),
            ProjectLookup::Off => PressVocabulary::off(runtime),
        });
        let counts = settings.stats_enabled && settings.route.saves();
        self.suspended(|| {
            self.pipeline
                .execute_with(settings, audio, control, events, &mut names, |tally| {
                    if counts {
                        self.stats
                            .record(Usage::dictation(tally.words, tally.recorded));
                    }
                })
        })
    }

    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&Directory>,
        cleanup: &Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        let (vocabulary, favored) = self.vocabulary.folder_vocabulary(project, cancel);
        self.suspended(|| {
            self.pipeline.transcribe(
                recording,
                language,
                own_voice_only,
                Some(&vocabulary),
                &favored,
                cleanup,
                self.engine,
                cancel,
            )
        })
    }

    fn preload_voices(&self) {
        self.pipeline.preload_voices();
    }

    fn unload_voices(&self) {
        self.pipeline.unload_voices();
    }
}

impl From<&DictationInitializationError> for RpcErrorCode {
    fn from(error: &DictationInitializationError) -> Self {
        match error {
            DictationInitializationError::Config(_)
            | DictationInitializationError::Policy(_)
            | DictationInitializationError::WakeConfiguration(_)
            | DictationInitializationError::WakeModel(_) => Self::Internal,
            DictationInitializationError::Capture(_) => Self::CaptureFailed,
            DictationInitializationError::Transcription(_) => Self::TranscriptionFailed,
            DictationInitializationError::Delivery(_) => Self::DeliveryFailed,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DictationInitializationError {
    #[error("failed to resolve the dictation settings")]
    Config(#[source] ConfigError),

    #[error("failed to initialize audio capture")]
    Capture(#[source] CaptureError),

    #[error("failed to configure wake-word detection")]
    WakeConfiguration(#[source] aria_wake::ConfigError),

    #[error("failed to load the wake-word model")]
    WakeModel(#[source] aria_wake::Error),

    #[error("failed to initialize speech recognition")]
    Transcription(#[source] TranscriptionError),

    #[error("failed to initialize text delivery")]
    Delivery(#[source] DeliveryError),

    #[error("failed to initialize the dictation policy")]
    Policy(#[source] DictationPolicyError),
}

/// Whether an engine's model files are checked as it is built. The model
/// itself always loads later, so the Aria key works while it loads.
#[derive(Clone, Copy)]
pub(super) enum ModelFiles {
    /// Checked, so a persistent daemon with no model says so at startup
    /// instead of failing every press.
    Checked,
    /// Left to the load, which reports them missing.
    Unchecked,
}

impl ModelFiles {
    /// Defers the model's load, after checking its files when asked to.
    fn defer(self, engine: EngineConfig) -> Result<ModelLoad, TranscriptionError> {
        if matches!(self, Self::Checked) {
            engine.check()?;
        }
        Ok(ModelLoad::new(move |cancel| {
            load_engine(engine.clone(), cancel)
        }))
    }
}

fn load_engine(
    engine: EngineConfig,
    cancel: &CancelToken,
) -> Result<Box<dyn Recognizer>, TranscriptionError> {
    let name = engine.name();
    let started = Instant::now();
    let recognizer = engine.load(cancel)?;
    tracing::info!(
        engine = name,
        load_ms = started.elapsed().as_millis(),
        "speech model loaded"
    );
    Ok(recognizer)
}

/// Type-erased so capture can open between selecting the engine and building
/// its pipeline.
struct SelectedEngine {
    name: &'static str,
    model: Option<ModelLoader>,
    build: Box<dyn FnOnce(ExecutionParts) -> RuntimeExecutor>,
}

impl SelectedEngine {
    fn new<T: Recognizer, M: Mode>(
        name: &'static str,
        transcription: Transcription<T, M>,
        speech_gate: Option<SileroVad>,
        model: Option<ModelLoader>,
    ) -> Self {
        Self {
            name,
            model,
            build: Box::new(move |parts: ExecutionParts| {
                parts.finish(name, transcription, speech_gate)
            }),
        }
    }
}

fn select_engine(
    backend: SttBackend,
    files: ModelFiles,
    home: &Path,
) -> Result<SelectedEngine, TranscriptionError> {
    match backend {
        SttBackend::Local(config) => select_local(config, files),
        SttBackend::Server(pairing) => select_remote(home, pairing.as_ref()),
    }
}

/// Each operation names the engine the server ran, so the executor's own
/// name only labels a dictation whose engine was never reported.
fn select_remote(
    home: &Path,
    pairing: Option<&PairingId>,
) -> Result<SelectedEngine, TranscriptionError> {
    let remote = RemoteRecognizer::open_matching(home, pairing)?;
    Ok(SelectedEngine::new(
        aria_settings::config::backend::SERVER,
        Transcription::<_, Streaming>::delegated(remote),
        speaker::speech_gate(),
        None,
    ))
}

fn select_local(
    config: SttConfig,
    files: ModelFiles,
) -> Result<SelectedEngine, TranscriptionError> {
    let speech_gate = speaker::speech_gate();
    let engine = gated_engine(config, speech_gate.as_ref())?;
    let name = engine.name();
    let stream = engine.stream();
    let model = files.defer(engine)?;
    let loader = Some(model.loader());
    Ok(match stream {
        Some(stream) => SelectedEngine::new(
            name,
            Transcription::stream(stream, model),
            speech_gate,
            loader,
        ),
        None => SelectedEngine::new(name, Transcription::complete(model), speech_gate, loader),
    })
}

fn gated_engine(
    config: SttConfig,
    speech_gate: Option<&SileroVad>,
) -> Result<EngineConfig, TranscriptionError> {
    let engine = EngineConfig::try_from(config)?;
    Ok(match speech_gate {
        Some(_) => behind_speech_gate(engine),
        None => engine,
    })
}

/// Everything a dictation pipeline needs except the engine.
struct ExecutionParts {
    capture: Arc<CaptureBackend>,
    delivery: PlatformTextDelivery,
    hosting: Hosting,
    records: Records,
    wake: Option<WakeWordControl>,
    speaker: SpeakerConfig,
    voices_loaded: Arc<AtomicBool>,
    vocabulary: Arc<VocabularyRuntime>,
    rewrites: Rewrites,
}

impl ExecutionParts {
    /// The one place the concrete pipeline becomes a boxed executor, so the
    /// engine, its mode, and its cadence stay static until here.
    fn finish<T, M>(
        self,
        engine: &'static str,
        transcription: Transcription<T, M>,
        speech_gate: Option<SileroVad>,
    ) -> RuntimeExecutor
    where
        T: Recognizer,
        M: Mode,
    {
        let (diarizer_config, segmenter_config) = (self.speaker.clone(), self.speaker.clone());
        let diarizer_loaded = Arc::clone(&self.voices_loaded);
        let segmenter_loaded = self.voices_loaded;
        let cursor = self.hosting.watched(Cursor::new(self.delivery));
        Box::new(EngineExecution::<T, M> {
            engine,
            pipeline: DictationPipeline::new(self.capture, transcription, cursor)
                .saving_history(History::new(self.records.history, engine))
                .hearing_speech(speech_gate.map(LeveledVad::new))
                .tracking_voices_on_first_use(
                    move || {
                        let loaded = speaker::tracking_diarizer(&diarizer_config);
                        if loaded.is_some() {
                            diarizer_loaded.store(true, Ordering::SeqCst);
                        }
                        loaded
                    },
                    move || {
                        let loaded = speaker::tracking_segmenter(&segmenter_config);
                        if loaded.is_some() {
                            segmenter_loaded.store(true, Ordering::SeqCst);
                        }
                        loaded
                    },
                )
                .rewriting(self.rewrites),
            wake: self.wake,
            speaker: self.speaker,
            vocabulary: self.vocabulary,
            stats: self.records.stats,
        })
    }
}

/// One engine and where its model stands. Admission, the follower, and
/// health all read that from here.
pub(super) struct DictationEngine {
    pub(super) backend: SttBackend,
    state: EngineState,
    activity: Activity,
}

enum EngineState {
    Built(Built),
    /// The build failed. A press, or the follower's next pass, builds it
    /// again, so a transient failure costs one press.
    Unbuilt(Unbuilt),
}

/// An engine's pipeline and the model it loads.
pub(super) struct Built {
    name: &'static str,
    executor: RuntimeExecutor,
    /// `None` for a server engine, which loads nothing here.
    model: Option<ModelLoader>,
    voices_loaded: Arc<AtomicBool>,
}

/// Keeps the first build that succeeds, so a working engine isn't rebuilt
/// each press.
struct Unbuilt {
    build: BuildEngine,
    built: Slot<Built>,
}

struct Activity {
    state: Mutex<ActivityState>,
}

struct ActivityState {
    active: usize,
    last_finished: Instant,
}

struct ActivityGuard<'a> {
    activity: &'a Activity,
    reset: bool,
}

impl Activity {
    fn new() -> Self {
        Self {
            state: Mutex::new(ActivityState {
                active: 0,
                last_finished: Instant::now(),
            }),
        }
    }

    fn begin(&self) -> ActivityGuard<'_> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active += 1;
        ActivityGuard {
            activity: self,
            reset: true,
        }
    }

    fn idle_duration(&self, now: Instant) -> Option<Duration> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.active > 0 {
            return None;
        }
        Some(now.saturating_duration_since(state.last_finished))
    }
}

impl ActivityGuard<'_> {
    fn keep_idle_since(&mut self) {
        self.reset = false;
    }
}

impl Drop for ActivityGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .activity
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.active = state.active.saturating_sub(1);
        if self.reset {
            state.last_finished = Instant::now();
        }
    }
}

/// Where the current engine's model stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelState {
    /// Not loaded yet: the follower or the next press loads it.
    Loading,
    Ready,
    /// Unloaded after idle; reloads on the next press or retry.
    Standby,
    /// The engine couldn't be built. A press builds it again.
    Unbuilt,
    /// Its last load failed. The next press is refused, which lets it load
    /// again.
    Failed,
}

/// Each call reads the running pair once and keeps it for its whole run.
#[derive(Clone)]
pub(super) struct EngineSlot {
    running: Arc<RwLock<Running>>,
}

/// An engine and the language the settings name with it. A press takes both
/// from here, because it reads its settings before it holds the microphone and
/// a swap can land in between.
#[derive(Clone)]
struct Running {
    engine: Arc<DictationEngine>,
    language: Language,
}

impl EngineSlot {
    pub(super) fn new(engine: DictationEngine, language: Language) -> Self {
        Self {
            running: Arc::new(RwLock::new(Running {
                engine: Arc::new(engine),
                language,
            })),
        }
    }

    pub(super) fn current(&self) -> Arc<DictationEngine> {
        self.running().engine
    }

    fn running(&self) -> Running {
        self.running
            .read()
            .unwrap_or_else(|poisoned| {
                tracing::error!("the engine lock was poisoned; recovering");
                poisoned.into_inner()
            })
            .clone()
    }

    fn running_mut(&self) -> RwLockWriteGuard<'_, Running> {
        self.running.write().unwrap_or_else(|poisoned| {
            tracing::error!("the engine lock was poisoned; recovering");
            poisoned.into_inner()
        })
    }

    /// The claim proves the microphone is held, so no call still runs on the
    /// old engine. The old engine drops here.
    pub(super) fn replace(&self, engine: DictationEngine, language: Language, _held: &Claim) {
        let next = Running {
            engine: Arc::new(engine),
            language,
        };
        let previous = std::mem::replace(&mut *self.running_mut(), next);
        drop(previous);
    }

    /// Gives the running engine `language` if `backend` is that engine. Writes
    /// nothing and returns false once `is_latest` says the settings moved on,
    /// so of two calls at once the older one can't win.
    pub(super) fn follow_language(
        &self,
        backend: &SttBackend,
        language: Language,
        is_latest: impl FnOnce() -> bool,
    ) -> bool {
        let mut running = self.running_mut();
        if !is_latest() {
            return false;
        }
        if running.engine.backend == *backend {
            running.language = language;
        }
        true
    }

    #[cfg(test)]
    pub(super) fn holding(engine: DictationEngine) -> Self {
        Self::new(engine, Language::ENGLISH)
    }

    #[cfg(test)]
    pub(super) fn of(name: &'static str, executor: RuntimeExecutor) -> Self {
        let backend = SttBackend::Local(SttConfig::Moonshine {
            model_directory: PathBuf::from("/models"),
        });
        Self::holding(DictationEngine::built(name, backend, executor))
    }
}

#[cfg(test)]
impl Built {
    pub(super) fn of(name: &'static str, executor: RuntimeExecutor) -> Self {
        Self {
            name,
            executor,
            model: None,
            voices_loaded: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn with_loader(self, loader: ModelLoader) -> Self {
        Self {
            model: Some(loader),
            ..self
        }
    }

    pub(super) fn with_voices_loaded(self, voices_loaded: Arc<AtomicBool>) -> Self {
        Self {
            voices_loaded,
            ..self
        }
    }
}

#[cfg(test)]
impl DictationEngine {
    pub(super) fn built(
        name: &'static str,
        backend: SttBackend,
        executor: RuntimeExecutor,
    ) -> Self {
        Self::new(backend, Built::of(name, executor))
    }

    pub(super) fn with_loader(self, loader: ModelLoader) -> Self {
        let EngineState::Built(built) = self.state else {
            panic!("only a built engine takes a loader");
        };
        Self::new(self.backend, built.with_loader(loader))
    }
}

impl DictationExecutor for EngineSlot {
    fn execute(
        &self,
        mut settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        let Running { engine, language } = self.running();
        settings.stt_language = language;
        engine.execute(settings, audio, control, events)
    }

    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&Directory>,
        cleanup: &Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.current().transcribe(
            recording,
            language,
            own_voice_only,
            project,
            cleanup,
            cancel,
        )
    }

    fn preload_voices(&self) {
        self.current().preload_voices();
    }

    fn accept_press(&self) -> Result<(), DictationError> {
        self.current().accept_press()
    }
}

/// Shared, so an engine that can't be built tries again on each press.
pub(super) type BuildEngine =
    Arc<dyn Fn(&SttBackend) -> Result<Built, DictationError> + Send + Sync>;

impl DictationEngine {
    pub(super) fn new(backend: SttBackend, built: Built) -> Self {
        Self {
            backend,
            state: EngineState::Built(built),
            activity: Activity::new(),
        }
    }

    /// Stands in for an engine that can't be built, so the slot never keeps
    /// an engine the settings no longer name, such as a server turned off.
    pub(super) fn unbuilt(backend: SttBackend, build: BuildEngine) -> Self {
        Self {
            backend,
            state: EngineState::Unbuilt(Unbuilt {
                build,
                built: Slot::empty(),
            }),
            activity: Activity::new(),
        }
    }

    pub(super) fn name(&self) -> &'static str {
        self.built_yet()
            .map_or_else(|| self.backend.backend_name(), |built| built.name)
    }

    pub(super) fn model_state(&self) -> ModelState {
        let Some(built) = self.built_yet() else {
            return ModelState::Unbuilt;
        };
        match built.model.as_ref().map(ModelLoader::state) {
            None | Some(LoadState::Loaded) => ModelState::Ready,
            Some(LoadState::Standby) => ModelState::Standby,
            Some(LoadState::Unloaded | LoadState::Loading) => ModelState::Loading,
            Some(LoadState::Failed) => ModelState::Failed,
        }
    }

    /// Whether the model waits for a load nobody has started.
    pub(super) fn needs_load(&self) -> bool {
        self.loader().is_some_and(ModelLoader::needs_load)
    }

    pub(super) fn idle_duration(&self, now: Instant) -> Option<Duration> {
        let speech_loaded = self.loader().map(ModelLoader::state) == Some(LoadState::Loaded);
        let voices_loaded = self
            .built_yet()
            .is_some_and(|built| built.voices_loaded.load(Ordering::SeqCst));
        if !speech_loaded && !voices_loaded {
            return None;
        }
        self.activity.idle_duration(now)
    }

    fn execute(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        let _active = self.activity.begin();
        self.built_now()?
            .executor
            .execute(settings, audio, control, events)
    }

    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&Directory>,
        cleanup: &Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        let _active = self.activity.begin();
        self.built_now()?.executor.transcribe(
            recording,
            language,
            own_voice_only,
            project,
            cleanup,
            cancel,
        )
    }

    /// Transcribes kept audio on this engine, the snapshot the caller holds,
    /// so a swap meanwhile can't run it on an engine the caller didn't check.
    pub(super) fn transcribe_kept(
        &self,
        recording: &mut RecordingReader,
        settings: &DictationSettings,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.transcribe(
            recording,
            &settings.stt_language,
            settings.own_voice_only,
            settings.project.folder(),
            &settings.cleanup,
            cancel,
        )
    }

    /// Builds the engine if it isn't, then loads its model ahead of use. A
    /// failed model stays failed until a press is refused. A stop leaves
    /// nothing half loaded.
    pub(super) fn load_model(&self, stop: &CancelToken) -> Result<(), DictationError> {
        let built = self.built_now()?;
        let Some(loader) = built.model.as_ref() else {
            return Ok(());
        };
        let mut active = self.activity.begin();
        match loader.load(stop) {
            Ok(LoadOutcome::Loaded) => Ok(()),
            Ok(LoadOutcome::Unchanged) => {
                active.keep_idle_since();
                Ok(())
            }
            Err(error) => {
                active.keep_idle_since();
                Err(DictationError::from(error))
            }
        }
    }

    /// Refuses a press once the model's last load failed, which leaves it
    /// unloaded, so the next press can work. An engine not built yet accepts
    /// the press, which builds it.
    pub(super) fn accept_press(&self) -> Result<(), DictationError> {
        self.loader()
            .map_or(Ok(()), ModelLoader::check_usable)
            .map_err(DictationError::from)
    }

    pub(super) fn preload_voices(&self) {
        if let Some(built) = self.built_yet() {
            built.executor.preload_voices();
        }
    }

    /// The claim proves the microphone is held, so no press runs while the
    /// speech and voice models drop.
    pub(super) fn unload_models(&self, _held: &Claim) -> UnloadOutcome {
        let Some(built) = self.built_yet() else {
            return UnloadOutcome::Unchanged;
        };
        let speech_unloaded = built
            .model
            .as_ref()
            .is_some_and(|loader| loader.unload() == UnloadOutcome::Unloaded);
        let voices_unloaded = built.voices_loaded.swap(false, Ordering::SeqCst);
        if speech_unloaded || voices_unloaded {
            built.executor.unload_voices();
            UnloadOutcome::Unloaded
        } else {
            UnloadOutcome::Unchanged
        }
    }

    /// The built engine, building it first when the last build failed.
    fn built_now(&self) -> Result<&Built, DictationError> {
        match &self.state {
            EngineState::Built(built) => Ok(built),
            EngineState::Unbuilt(unbuilt) => unbuilt
                .built
                .get_or_try_init(|| (unbuilt.build)(&self.backend)),
        }
    }

    fn built_yet(&self) -> Option<&Built> {
        match &self.state {
            EngineState::Built(built) => Some(built),
            EngineState::Unbuilt(unbuilt) => unbuilt.built.get(),
        }
    }

    fn loader(&self) -> Option<&ModelLoader> {
        self.built_yet().and_then(|built| built.model.as_ref())
    }
}

/// Each new engine reuses these, including the open capture.
pub(super) struct EngineParts {
    capture: Arc<CaptureBackend>,
    delivery: DeliveryFactory,
    hosting: Hosting,
    delivery_timeout: Duration,
    records: Records,
    wake: Option<WakeWordControl>,
    speaker: SpeakerConfig,
    vocabulary: Arc<VocabularyRuntime>,
    home: PathBuf,
}

impl EngineParts {
    pub(super) fn engine(&self, backend: &SttBackend) -> Result<Built, DictationError> {
        let selected = select_engine(backend.clone(), ModelFiles::Unchecked, &self.home)
            .map_err(DictationError::Transcription)?;
        let voices_loaded = Arc::new(AtomicBool::new(false));
        let parts = ExecutionParts {
            capture: Arc::clone(&self.capture),
            delivery: self.delivery.create(self.delivery_timeout)?,
            hosting: self.hosting.clone(),
            records: self.records.clone(),
            wake: self.wake.clone(),
            speaker: self.speaker.clone(),
            voices_loaded: Arc::clone(&voices_loaded),
            vocabulary: Arc::clone(&self.vocabulary),
            rewrites: Rewrites::from_home(&self.home),
        };
        Ok(Built {
            name: selected.name,
            executor: (selected.build)(parts),
            model: selected.model,
            voices_loaded,
        })
    }
}

pub(super) struct BuiltDictation {
    pub(super) slot: EngineSlot,
    pub(super) parts: EngineParts,
    pub(super) coordinator: DictationCoordinator<RuntimeExecutor>,
    pub(super) wake: Option<WakeWordMonitor>,
    /// The one capture backend, for the other operations that record.
    pub(super) capture: Arc<CaptureBackend>,
    pub(super) wake_control: Option<WakeWordControl>,
}

/// Every other fallible step runs before the model's files are checked.
/// Capture opens last, so a missing model never opens the input device.
pub(super) fn build_dictation(
    setup: DictationSetup,
    home: &Path,
    records: Records,
    files: ModelFiles,
    microphone: Arc<Gate>,
    sound_muting: SoundMuting,
) -> Result<BuiltDictation, DictationInitializationError> {
    let rewrites = Rewrites::from_home(home);
    let DictationSetup {
        dictation:
            DictationConfig {
                capture,
                stt,
                stt_language,
                dictation_timeouts: timeouts,
            },
        wake,
        speaker,
        vocabulary,
        delivery: factory,
        preference,
        hold_microphone,
        phones,
        hosting,
        reserved,
    } = setup;
    let delivery = factory
        .create(timeouts.delivery())
        .map_err(DictationInitializationError::Delivery)?;
    let policy =
        DictationPolicy::new(timeouts.overall()).map_err(DictationInitializationError::Policy)?;
    let capture = PreparedCapture::load(
        capture,
        &hosting,
        wake,
        preference,
        hold_microphone,
        phones,
        timeouts.recording(),
    )?;
    let backend = aria_voice::stt::resolve_backend_fallback(stt, home);
    let engine = select_engine(backend.clone(), files, home)
        .map_err(DictationInitializationError::Transcription)?;
    let (capture, wake) = capture
        .open(reserved)
        .map_err(DictationInitializationError::Capture)?;
    let capture = Arc::new(capture);
    let wake_control = wake.as_ref().map(WakeWordMonitor::control);
    let parts = EngineParts {
        capture: Arc::clone(&capture),
        delivery: factory,
        hosting,
        delivery_timeout: timeouts.delivery(),
        records: records.clone(),
        wake: wake_control.clone(),
        speaker: speaker.clone(),
        vocabulary: Arc::clone(&vocabulary),
        home: home.to_path_buf(),
    };
    let voices_loaded = Arc::new(AtomicBool::new(false));
    let slot = EngineSlot::new(
        DictationEngine::new(
            backend,
            Built {
                name: engine.name,
                executor: (engine.build)(ExecutionParts {
                    capture: Arc::clone(&capture),
                    delivery,
                    hosting: parts.hosting.clone(),
                    records,
                    wake: wake_control.clone(),
                    speaker,
                    voices_loaded: Arc::clone(&voices_loaded),
                    vocabulary,
                    rewrites,
                }),
                model: engine.model,
                voices_loaded,
            },
        ),
        stt_language,
    );
    let execution: RuntimeExecutor = Box::new(slot.clone());
    Ok(BuiltDictation {
        coordinator: DictationCoordinator::new(policy, execution, microphone)
            .with_sound_muting(sound_muting),
        slot,
        parts,
        wake,
        capture,
        wake_control,
    })
}

/// What a history retry runs on. A named server `engine` must match what the
/// server runs.
pub(super) enum RetryTarget<'a> {
    Local(SttConfig),
    Server { engine: Option<&'a str> },
}

pub(super) fn transcribe_retry(
    setup: &super::runtime::RetrySetup,
    target: RetryTarget<'_>,
    recording: &mut RecordingReader,
    settings: &DictationSettings,
    cancel: &CancelToken,
) -> Result<Transcribed, DictationError> {
    let retry = Retry {
        setup,
        recording,
        settings,
        cancel,
        speech_gate: speaker::speech_gate(),
    };
    match target {
        RetryTarget::Server { engine } => {
            let mut remote = RemoteRecognizer::open(&setup.home)?;
            if let Some(engine) = engine {
                remote = remote.require_engine(engine)?;
            }
            retry.run(
                aria_settings::config::backend::SERVER,
                Transcription::<_, Whole>::delegated(Box::new(remote)),
            )
        }
        RetryTarget::Local(config) => {
            let config = aria_voice::stt::resolve_parakeet_fallback(config, &setup.home);
            let name = config.backend_name();
            let engine = gated_engine(config, retry.speech_gate.as_ref())?;
            retry.local(name, engine.stream(), engine.load(cancel)?)
        }
    }
}

struct Retry<'a> {
    setup: &'a super::runtime::RetrySetup,
    recording: &'a mut RecordingReader,
    settings: &'a DictationSettings,
    cancel: &'a CancelToken,
    speech_gate: Option<SileroVad>,
}

impl Retry<'_> {
    fn local(
        self,
        name: &'static str,
        stream: Option<Stream>,
        model: Box<dyn Recognizer>,
    ) -> Result<Transcribed, DictationError> {
        match stream {
            Some(stream) => self.run(name, Transcription::stream(stream, model)),
            None => self.run(name, Transcription::complete(model)),
        }
    }

    fn run<M: Mode>(
        self,
        engine: &'static str,
        transcription: Transcription<Box<dyn Recognizer>, M>,
    ) -> Result<Transcribed, DictationError> {
        let (names, favored) = self
            .setup
            .vocabulary
            .folder_vocabulary(self.settings.project.folder(), self.cancel);
        let (diarizer, segmenter) = if self.settings.own_voice_only {
            speaker::tracking_models(&self.setup.speaker)
        } else {
            (None, None)
        };
        DictationPipeline::new((), transcription, ())
            .hearing_speech(self.speech_gate.map(LeveledVad::new))
            .tracking_voices(diarizer, segmenter)
            .rewriting(Rewrites::from_home(&self.setup.home))
            .transcribe(
                self.recording,
                &self.settings.stt_language,
                self.settings.own_voice_only,
                Some(&names),
                &favored,
                &self.settings.cleanup,
                engine,
                self.cancel,
            )
    }
}

#[cfg(test)]
pub(in crate::daemon::dictation) mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use aria_kit::audio::RecordingReader;
    use aria_settings::Settings;
    use aria_voice::dictation::{
        Cleanup, DictationCoordinator, DictationError, DictationEventEmitter, DictationExecutor,
        DictationOutcome, DictationPolicy, DictationRequest, DictationResult, DictationRoute,
        DictationSettings, Executed, ExecutionControl, PressAudio, StopMode, Transcribed,
    };
    use aria_voice::stt::{Language, TranscriptionError};

    use super::*;
    use crate::daemon::history::HistoryStore;
    use aria_voice::system_transcription::ReservedAudio;

    struct Named {
        name: &'static str,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for Named {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl DictationExecutor for Named {
        fn execute(
            &self,
            _: DictationSettings,
            _: PressAudio,
            _: &Arc<ExecutionControl>,
            _: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            Ok(Executed {
                result: DictationResult {
                    text: self.name.to_owned(),
                    own_voice: false,
                },
                return_offer: None,
                delivered: None,
            })
        }

        fn transcribe(
            &self,
            _: &mut RecordingReader,
            _: &Language,
            _: bool,
            _: Option<&aria_settings::Directory>,
            _: &Cleanup,
            _: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            panic!("these tests only press");
        }
    }

    struct VoicePreloads(Arc<std::sync::atomic::AtomicUsize>);

    impl DictationExecutor for VoicePreloads {
        fn execute(
            &self,
            _: DictationSettings,
            _: PressAudio,
            _: &Arc<ExecutionControl>,
            _: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            panic!("these tests only preload");
        }

        fn transcribe(
            &self,
            _: &mut RecordingReader,
            _: &Language,
            _: bool,
            _: Option<&aria_settings::Directory>,
            _: &Cleanup,
            _: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            panic!("these tests only preload");
        }

        fn preload_voices(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(in crate::daemon::dictation) fn voice_preloads()
    -> (RuntimeExecutor, Arc<std::sync::atomic::AtomicUsize>) {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (Box::new(VoicePreloads(Arc::clone(&count))), count)
    }

    pub(in crate::daemon::dictation) fn named(
        name: &'static str,
    ) -> (RuntimeExecutor, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let executor = Box::new(Named {
            name,
            dropped: Arc::clone(&dropped),
        });
        (executor, dropped)
    }

    pub(in crate::daemon::dictation) fn local(directory: &str) -> SttBackend {
        SttBackend::Local(SttConfig::Moonshine {
            model_directory: Path::new(directory).to_path_buf(),
        })
    }

    pub(in crate::daemon::dictation) fn settings() -> DictationSettings {
        DictationSettings::resolve(
            Settings::default(),
            DictationRequest::new(StopMode::OnSilence),
            None,
        )
    }

    pub(in crate::daemon::dictation) fn press(slot: &EngineSlot) -> Result<String, DictationError> {
        slot.execute(
            settings(),
            PressAudio::Captured,
            &ExecutionControl::for_test(),
            &DictationEventEmitter::unsubscribed(),
        )
        .map(|executed| executed.result.text)
    }

    /// Fails its first build, then builds what `built` returns. Counts every
    /// build.
    pub(in crate::daemon::dictation) fn fails_once(
        built: impl Fn() -> Built + Send + Sync + 'static,
    ) -> (BuildEngine, Arc<std::sync::atomic::AtomicUsize>) {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&attempts);
        let build: BuildEngine = Arc::new(move |_: &SttBackend| {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(DictationError::Transcription(
                    TranscriptionError::NoNativeStream,
                ));
            }
            Ok(built())
        });
        (build, attempts)
    }

    #[test]
    fn the_engine_refuses_presses_only_after_its_model_fails_to_load() {
        let model = ModelLoad::from_fn(|_cancel| Err(TranscriptionError::NoNativeStream));
        let (executor, _) = named("current");
        let slot = EngineSlot::holding(
            DictationEngine::built("current", local("/current"), executor)
                .with_loader(model.loader()),
        );
        assert!(
            slot.accept_press().is_ok(),
            "a model not loaded yet is ready"
        );

        assert!(slot.current().load_model(&CancelToken::never()).is_err());

        assert!(matches!(
            slot.accept_press(),
            Err(DictationError::SpeechModelUnavailable)
        ));
    }

    #[test]
    fn a_background_load_refuses_a_missing_model_before_serving() {
        let missing = tempfile::tempdir().unwrap().path().join("moonshine");
        let select = |files| {
            select_local(
                SttConfig::Moonshine {
                    model_directory: missing.clone(),
                },
                files,
            )
        };

        assert!(matches!(
            select(ModelFiles::Checked),
            Err(TranscriptionError::Model { .. })
        ));
        assert!(select(ModelFiles::Unchecked).is_ok());
    }

    #[test]
    fn one_off_retries_skip_long_gaps_and_pad_each_parakeet_utterance() {
        use aria_voice::dictation::testing::Hypotheses;
        use aria_voice::stt::{Hypothesis, StreamingEngine};

        let home = tempfile::tempdir().unwrap();
        let (vocabulary, _worker) = vocabulary_runtime(home.path());
        let setup = super::super::runtime::RetrySetup {
            dictation: dictation_config(home.path()),
            speaker: SpeakerConfig::load(
                &aria_settings::SettingsFile::default().speaker,
                home.path(),
            ),
            vocabulary,
            home: home.path().to_owned(),
        };
        let mut speech = RecordingReader::from_wav_file(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../aria-wake/tests/fixtures/negative.wav"),
        )
        .unwrap();
        speech.fill().unwrap();
        let quiet = vec![0.0; 5 * 16_000];
        let audio = [
            quiet.as_slice(),
            speech.samples(),
            &quiet,
            speech.samples(),
            &quiet,
        ]
        .concat();
        for (stream, padded) in [
            (None, false),
            (Some(aria_stt::whisper::Whisper::STREAM), false),
            (Some(aria_stt::parakeet::Parakeet::STREAM), true),
        ] {
            let model = Hypotheses(move |samples: &[f32]| {
                let leading = samples.iter().take_while(|&&s| s == 0.0).count();
                let text = if samples.len() >= 5 * 16_000 {
                    "heard gap"
                } else if padded && leading < 16_000 {
                    "heard extra"
                } else {
                    "heard"
                };
                Ok(Hypothesis::new(text))
            });
            let result = Retry {
                setup: &setup,
                recording: &mut RecordingReader::from_samples(&audio),
                settings: &settings(),
                cancel: &CancelToken::never(),
                speech_gate: Some(SileroVad::load().unwrap()),
            }
            .local("test", stream, Box::new(model))
            .unwrap();
            assert_eq!(result.transcript.as_str(), "heard heard");
        }
    }

    #[test]
    fn whisper_checks_loudness_only_without_a_speech_gate() {
        use aria_stt::whisper::SpeechCheck;

        let check = |speech_gate| {
            let config = SttConfig::Whisper {
                model: PathBuf::from("/models/whisper.bin"),
            };
            let Ok(EngineConfig::Whisper(config)) = gated_engine(config, speech_gate) else {
                panic!("Whisper settings build Whisper");
            };
            config.speech_check
        };
        let speech_gate = SileroVad::load().expect("the bundled model loads");

        assert_eq!(check(Some(&speech_gate)), SpeechCheck::Caller);
        assert_eq!(check(None), SpeechCheck::Loudness);
    }

    #[test]
    fn a_checked_engine_loads_its_model_when_asked() {
        let directory = tempfile::tempdir().unwrap();
        for download in aria_stt::moonshine::MODEL.files {
            std::fs::write(directory.path().join(download.file_name), b"").unwrap();
        }
        let selected = select_local(
            SttConfig::Moonshine {
                model_directory: directory.path().to_path_buf(),
            },
            ModelFiles::Checked,
        )
        .unwrap();
        let loader = selected.model.expect("a local engine has a model to load");

        assert!(
            loader.load(&CancelToken::never()).is_err(),
            "empty files don't load"
        );
        assert_eq!(loader.state(), LoadState::Failed);
    }

    /// Only the server pinned at pairing receives audio, and only under the
    /// pairing the engine was chosen for.
    #[test]
    fn the_server_engine_opens_only_the_pairing_it_was_chosen_for() {
        let home = tempfile::tempdir().unwrap();
        let select = |pairing| {
            select_engine(
                SttBackend::Server(pairing),
                ModelFiles::Unchecked,
                home.path(),
            )
        };
        let current = || crate::daemon::inference::pairing_id(home.path());

        assert!(select(None).is_err());
        crate::daemon::inference::pair_server_for_tests(home.path(), "https://a.test:9851");
        let chosen = current();
        assert!(select(chosen.clone()).is_ok());
        assert!(select(None).is_err(), "a pairing appeared after the choice");

        crate::daemon::inference::pair_server_for_tests(home.path(), "https://b.test:9851");
        assert!(
            select(chosen).is_err(),
            "the pairing changed after the choice"
        );
        assert!(select(current()).is_ok());
    }

    /// A settings store over `home`, with no file yet.
    fn settings_store(home: &Path) -> Arc<aria_settings::SettingsStore> {
        let cache =
            aria_settings::SettingsCache::open(home.join("settings.toml"), home.to_path_buf())
                .unwrap();
        Arc::new(aria_settings::SettingsStore::new(Arc::new(cache)))
    }

    fn vocabulary_runtime(
        home: &Path,
    ) -> (
        Arc<VocabularyRuntime>,
        aria_indexer::Worker<
            aria_indexer::discover::LocalCollector<aria_indexer::extract::LocalExtractor>,
        >,
    ) {
        VocabularyRuntime::new(
            false,
            crate::daemon::vocabulary::personal_sources_in(&home.join("vocabulary")),
            settings_store(home),
            home.to_path_buf(),
        )
    }

    fn dictation_config(home: &Path) -> DictationConfig {
        DictationConfig::load(
            &aria_settings::testing::file(""),
            home,
            None,
            SttDevice::Cpu,
        )
    }

    use crate::daemon::config::WakeConfig;
    use aria_kit::audio::ReplayPace;
    use aria_voice::config::{CaptureConfig, SttDevice};

    #[tokio::test]
    async fn one_server_build_dictates_and_fails_only_the_press_the_server_misses() {
        let (stats, mut recorded) = StatsRecorder::recorded();
        let server = crate::daemon::inference::host::tests::Fixture::start().await;
        let home = tempfile::tempdir().unwrap();
        server.pair_home(home.path().to_owned()).await;
        let root = home.path().to_owned();
        let (built, _vocabulary) = tokio::task::spawn_blocking(move || {
            let home_dir = root.clone();
            let audio = root.join("speech.wav");
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../aria-wake/tests/fixtures/negative.wav"),
                &audio,
            )
            .unwrap();
            let vocabulary = vocabulary_runtime(&root);
            let mut dictation = dictation_config(&home_dir);
            dictation.stt = SttBackend::Server(crate::daemon::inference::pairing_id(&home_dir));
            dictation.capture = CaptureConfig::WavFile {
                path: audio,
                pace: ReplayPace::Immediate,
            };
            let built = build_dictation(
                DictationSetup {
                    dictation,
                    speaker: SpeakerConfig::load(
                        &aria_settings::SettingsFile::default().speaker,
                        &home_dir,
                    ),
                    vocabulary: Arc::clone(&vocabulary.0),
                    wake: WakeConfig::Disabled,
                    delivery: aria_platform::delivery::DeliveryFactory::detect(&root),
                    preference: tokio::sync::watch::channel(aria_settings::Microphone::Automatic).1,
                    hold_microphone: tokio::sync::watch::channel(true).1,
                    phones: None,
                    hosting: Hosting::default(),
                    reserved: ReservedAudio::default(),
                },
                &root,
                Records {
                    history: Arc::new(HistoryStore::new()),
                    stats,
                },
                ModelFiles::Checked,
                Gate::new(),
                SoundMuting::Never,
            )
            .unwrap();
            (built, vocabulary)
        })
        .await
        .unwrap();
        let engine = built.slot.current();
        assert_eq!(engine.name(), aria_settings::config::backend::SERVER);
        let coordinator = Arc::new(built.coordinator);
        let dictate = move |route| {
            let mut settings = DictationSettings::resolve(
                aria_settings::Settings::default(),
                aria_voice::dictation::DictationRequest {
                    route,
                    ..aria_voice::dictation::DictationRequest::new(
                        aria_voice::dictation::StopMode::Manual,
                    )
                },
                None,
            );
            settings.own_voice_only = false;
            let coordinator = Arc::clone(&coordinator);
            tokio::task::spawn_blocking(move || {
                coordinator.execute(
                    settings,
                    aria_voice::dictation::EscapeRule::Passes,
                    CancelToken::never(),
                    &DictationEventEmitter::unsubscribed(),
                )
            })
        };
        let outcome = dictate(DictationRoute::TranscriptOnly)
            .await
            .unwrap()
            .unwrap();
        let aria_voice::dictation::DictationOutcome::Completed(result) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(result.text.contains("native words"), "{}", result.text);
        assert!(
            result
                .text
                .split_whitespace()
                .all(|word| matches!(word, "native" | "words"))
        );
        assert_eq!(recorded.usage(), [], "nothing keeps this transcript");
        dictate(DictationRoute::HistoryOnly).await.unwrap().unwrap();
        assert_eq!(recorded.usage().len(), 1);
        assert!(!home.path().join(".aria/models").exists());
        server.stop().await;
        let missed = dictate(DictationRoute::HistoryOnly).await.unwrap();
        assert!(
            matches!(missed, Err(DictationError::Transcription(_))),
            "{missed:?}"
        );
        assert_eq!(recorded.usage(), []);
    }

    #[test]
    fn capture_is_validated_before_the_model_loads() {
        let home = tempfile::tempdir().unwrap();
        let home_dir = home.path().to_owned();
        let mut config = dictation_config(&home_dir);
        config.stt = SttBackend::Local(SttConfig::Whisper {
            model: home.path().join("missing-model.bin"),
        });
        config.capture = CaptureConfig::WavFile {
            path: home.path().join("missing-capture.wav"),
            pace: ReplayPace::Immediate,
        };
        let (vocabulary, _worker) = vocabulary_runtime(home.path());
        let setup = DictationSetup {
            dictation: config,
            wake: WakeConfig::Disabled,
            speaker: SpeakerConfig::load(
                &aria_settings::SettingsFile::default().speaker,
                &home_dir,
            ),
            vocabulary,
            delivery: aria_platform::delivery::DeliveryFactory::detect(home.path()),
            preference: tokio::sync::watch::channel(aria_settings::Microphone::Automatic).1,
            hold_microphone: tokio::sync::watch::channel(true).1,
            phones: None,
            hosting: Hosting::default(),
            reserved: ReservedAudio::default(),
        };

        let outcome = build_dictation(
            setup,
            home.path(),
            Records::without_stats(Arc::new(HistoryStore::new())),
            ModelFiles::Checked,
            Gate::new(),
            SoundMuting::Never,
        );

        assert!(matches!(
            outcome,
            Err(DictationInitializationError::Capture(_))
        ));
    }

    #[test]
    fn an_unbuilt_engine_keeps_the_first_build_that_succeeds() {
        let (build, attempts) = fails_once(|| Built::of("recovered", named("recovered").0));
        let slot = EngineSlot::holding(DictationEngine::unbuilt(local("/new"), build));

        assert!(press(&slot).is_err());
        assert_eq!(press(&slot).unwrap(), "recovered");
        assert_eq!(press(&slot).unwrap(), "recovered");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    /// The coordinator outlives the swap, so its recording IDs keep counting.
    #[test]
    fn the_same_coordinator_runs_the_new_engine_after_a_swap() {
        let (old, _) = named("old");
        let (new, _) = named("new");
        let slot = EngineSlot::of("old", old);
        let microphone = Gate::new();
        let execution: RuntimeExecutor = Box::new(slot.clone());
        let coordinator = DictationCoordinator::new(
            DictationPolicy::new(Duration::from_secs(5)).unwrap(),
            execution,
            Arc::clone(&microphone),
        );
        let dictate = || {
            let outcome = coordinator
                .execute(
                    settings(),
                    aria_voice::dictation::EscapeRule::Passes,
                    CancelToken::never(),
                    &DictationEventEmitter::unsubscribed(),
                )
                .unwrap();
            let DictationOutcome::Completed(result) = outcome else {
                panic!("an automatic press completes");
            };
            result.text
        };

        assert_eq!(dictate(), "old");
        let claim = microphone.admit_engine_swap(&CancelToken::never()).unwrap();
        slot.replace(
            DictationEngine::built("new", local("/new"), new),
            Language::ENGLISH,
            &claim,
        );
        drop(claim);
        assert_eq!(dictate(), "new");
    }

    #[test]
    fn engines_unload_lazily_loaded_voices_when_idle_even_without_a_loaded_speech_model() {
        struct VoiceHolder(Arc<AtomicBool>);
        impl DictationExecutor for VoiceHolder {
            fn execute(
                &self,
                _: DictationSettings,
                _: PressAudio,
                _: &Arc<ExecutionControl>,
                _: &DictationEventEmitter,
            ) -> Result<Executed, DictationError> {
                unreachable!()
            }
            fn transcribe(
                &self,
                _: &mut RecordingReader,
                _: &Language,
                _: bool,
                _: Option<&Directory>,
                _: &Cleanup,
                _: &CancelToken,
            ) -> Result<Transcribed, DictationError> {
                unreachable!()
            }
            fn unload_voices(&self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let unloaded = Arc::new(AtomicBool::new(false));
        let voices_loaded = Arc::new(AtomicBool::new(false));
        let remote = DictationEngine::new(
            local("/remote"),
            Built::of("remote", Box::new(VoiceHolder(Arc::clone(&unloaded))))
                .with_voices_loaded(Arc::clone(&voices_loaded)),
        );
        let now = Instant::now();
        assert!(remote.idle_duration(now).is_none());

        voices_loaded.store(true, Ordering::SeqCst);
        assert!(remote.idle_duration(now).is_some());

        let claim = Gate::new()
            .admit_engine_swap(&CancelToken::never())
            .unwrap();
        assert_eq!(remote.unload_models(&claim), UnloadOutcome::Unloaded);
        assert!(unloaded.load(Ordering::SeqCst));
        assert!(remote.idle_duration(now).is_none());
        assert_eq!(remote.unload_models(&claim), UnloadOutcome::Unchanged);

        let unloaded_local = Arc::new(AtomicBool::new(false));
        let local_voices = Arc::new(AtomicBool::new(true));
        let loader = ModelLoad::new(|_| Err(TranscriptionError::ModelUnavailable)).loader();
        let local_engine = DictationEngine::new(
            local("/local"),
            Built::of("local", Box::new(VoiceHolder(Arc::clone(&unloaded_local))))
                .with_loader(loader)
                .with_voices_loaded(Arc::clone(&local_voices)),
        );
        assert!(local_engine.idle_duration(now).is_some());
        assert_eq!(local_engine.unload_models(&claim), UnloadOutcome::Unloaded);
        assert!(unloaded_local.load(Ordering::SeqCst));
        assert!(local_engine.idle_duration(now).is_none());
    }
}
