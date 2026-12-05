//! Composition of a dictation capability: engine selection, model-loading
//! policy, and the coordinator the runtime executes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_kit::primitives::slot::Slot;
use aria_kit::voice_activity::SileroVad;

use super::super::capture::{CaptureBackend, PreparedCapture};
use super::super::inference::client::RemoteRecognizer;
use super::super::vocabulary::folder_project;
use super::DictationSetup;
use aria_indexer::Runtime as VocabularyRuntime;
use aria_indexer::{PressVocabulary, VocabularyMatcher};
use aria_kit::audio::{CaptureError, RecordingReader, WakeWordControl, WakeWordMonitor};
use aria_platform::delivery::{DeliveryError, DeliveryFactory, Destination, PlatformTextDelivery};
use aria_settings::Directory;
use aria_settings::config::ConfigError;
use aria_settings::rpc::RpcErrorCode;
use aria_voice::config::{DictationConfig, PairingId, SpeakerConfig, SttBackend, SttConfig};
use aria_voice::dictation::{
    Cleanup, ConfiguredLayers, Cursor, DictationCoordinator, DictationError, DictationEventEmitter,
    DictationExecutor, DictationPipeline, DictationPolicy, DictationPolicyError, DictationSettings,
    Executed, ExecutionControl, LlmCleanupError, PressAudio, PressNames, ProjectLookup, Rewrites,
    SoundMuting, Transcribed,
};
use aria_voice::stt::{
    Language, Mode, Recognizer, Streaming, Transcription, TranscriptionError, Whole,
};

use super::super::history::{History, HistoryStore};
use super::model_load::{ModelLoad, Preload};

use aria_segmentation::pyannote::Pyannote;
use aria_speaker::wespeaker::WeSpeaker;
use aria_stt::EngineConfig;

use aria_voice::microphone::{Claim, Gate};
use aria_voice::speaker;

pub(super) type RuntimeExecutor = Box<dyn DictationExecutor>;

/// The sinks a dictation publishes to, in order: history, then the cursor,
/// so a transcript the app refuses is still on record.
type Sinks = (History, Cursor<PlatformTextDelivery>);

struct EngineExecution<T: Recognizer, M: Mode> {
    engine: &'static str,
    pipeline: DictationPipeline<
        Arc<CaptureBackend>,
        SileroVad,
        WeSpeaker,
        Pyannote,
        T,
        M,
        ConfiguredLayers,
        Sinks,
    >,
    wake: Option<WakeWordControl>,
    /// Read before every press: a voice enrolled since the daemon started
    /// must be recognized without restarting it.
    speaker: SpeakerConfig,
    vocabulary: Arc<VocabularyRuntime>,
}

impl<T, M> EngineExecution<T, M>
where
    T: Recognizer,
    M: Mode,
{
    /// Runs `work` against the folder's vocabulary and enrolled voices, with
    /// the wake word suspended until it returns.
    fn prepared<R>(
        &self,
        project: Option<&Directory>,
        cancel: &CancelToken,
        work: impl FnOnce(Arc<VocabularyMatcher>) -> Result<R, DictationError>,
    ) -> Result<R, DictationError> {
        let project = project.and_then(|folder| folder_project(&self.vocabulary, folder, cancel));
        let names = self.vocabulary.names(project.as_ref());
        self.suspended(|| work(names))
    }

    /// Runs `work` against the enrolled voices, with the wake word
    /// suspended until it returns.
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

/// A press's names as the indexer finds them.
struct IndexedNames(PressVocabulary);

impl PressNames for IndexedNames {
    fn find(&mut self, destination: Option<Destination>) {
        self.0.find(destination);
    }

    fn personal(&self) -> Arc<VocabularyMatcher> {
        self.0.personal()
    }

    fn names(&mut self) -> Option<Arc<VocabularyMatcher>> {
        self.0.names()
    }

    fn project(&self) -> Option<PathBuf> {
        self.0.project()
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
            ProjectLookup::InFront { fallback } => {
                PressVocabulary::in_front(runtime, fallback, aria_indexer::LOOKUP_BUDGET)
            }
            ProjectLookup::Folder(folder) => {
                PressVocabulary::in_folder(runtime, folder, aria_indexer::LOOKUP_BUDGET)
            }
            ProjectLookup::Off => PressVocabulary::off(runtime),
        });
        self.suspended(|| {
            self.pipeline
                .execute(settings, audio, control, events, &mut names)
        })
    }

    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&Directory>,
        cleanup: Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.prepared(project, cancel, |vocabulary| {
            self.pipeline.transcribe(
                recording,
                language,
                own_voice_only,
                Some(&vocabulary),
                cleanup,
                self.engine,
                cancel,
            )
        })
    }

    fn preload_voices(&self) {
        self.pipeline.preload_voices();
    }
}

impl From<&DictationInitializationError> for RpcErrorCode {
    fn from(error: &DictationInitializationError) -> Self {
        match error {
            DictationInitializationError::Config(_)
            | DictationInitializationError::Cleanup(_)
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

    #[error("failed to prepare dictation cleanup")]
    Cleanup(#[source] LlmCleanupError),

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

/// Whether startup blocks on the model, so a daemon that cannot recognize speech
/// says so before it accepts a press instead of failing the press itself.
#[derive(Clone, Copy)]
pub(super) enum ModelLoading {
    Eager,
    OnFirstUse,
}

impl ModelLoading {
    fn load(
        self,
        engine: EngineConfig,
    ) -> Result<ModelLoad<Box<dyn Recognizer>>, TranscriptionError> {
        match self {
            Self::Eager => Ok(ModelLoad::loaded(load_engine(
                engine,
                &CancelToken::never(),
            )?)),
            Self::OnFirstUse => Ok(ModelLoad::deferred(move |cancel| {
                load_engine(engine.clone(), cancel)
            })),
        }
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
    preload: Option<Preload>,
    build: Box<dyn FnOnce(ExecutionParts) -> RuntimeExecutor>,
}

impl SelectedEngine {
    fn new<T: Recognizer, M: Mode>(
        name: &'static str,
        transcription: Transcription<T, M>,
        preload: Option<Preload>,
    ) -> Self {
        Self {
            name,
            preload,
            build: Box::new(move |parts: ExecutionParts| parts.finish(name, transcription)),
        }
    }
}

fn select_engine(
    backend: SttBackend,
    loading: ModelLoading,
    home: &Path,
) -> Result<SelectedEngine, TranscriptionError> {
    match backend {
        SttBackend::Local(config) => select_local(config, loading),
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
        None,
    ))
}

fn select_local(
    config: SttConfig,
    loading: ModelLoading,
) -> Result<SelectedEngine, TranscriptionError> {
    let engine = EngineConfig::try_from(config)?;
    let name = engine.name();
    let stream = engine.stream();
    let model = loading.load(engine)?;
    let preload = model.preload();
    Ok(match stream {
        Some(stream) => SelectedEngine::new(name, Transcription::stream(stream, model), preload),
        None => SelectedEngine::new(name, Transcription::complete(model), preload),
    })
}

/// Everything a dictation pipeline needs except the engine.
struct ExecutionParts {
    capture: Arc<CaptureBackend>,
    delivery: PlatformTextDelivery,
    transcripts: Arc<HistoryStore>,
    wake: Option<WakeWordControl>,
    speaker: SpeakerConfig,
    vocabulary: Arc<VocabularyRuntime>,
    rewrites: Rewrites<ConfiguredLayers>,
}

impl ExecutionParts {
    /// The one place the concrete pipeline becomes a boxed executor, so the
    /// engine, its mode, and its cadence stay static until here.
    fn finish<T, M>(
        self,
        engine: &'static str,
        transcription: Transcription<T, M>,
    ) -> RuntimeExecutor
    where
        T: Recognizer,
        M: Mode,
    {
        let (diarizer_config, segmenter_config) = (self.speaker.clone(), self.speaker.clone());
        Box::new(EngineExecution::<T, M> {
            engine,
            pipeline: DictationPipeline::new(
                self.capture,
                transcription,
                (
                    History::new(self.transcripts, engine),
                    Cursor::new(self.delivery),
                ),
            )
            .hearing_speech(speaker::speech_gate())
            .tracking_voices_on_first_use(
                move || speaker::tracking_diarizer(&diarizer_config),
                move || speaker::tracking_segmenter(&segmenter_config),
            )
            .rewriting(self.rewrites),
            wake: self.wake,
            speaker: self.speaker,
            vocabulary: self.vocabulary,
        })
    }
}

pub(super) struct DictationEngine {
    pub(super) name: &'static str,
    pub(super) backend: SttBackend,
    executor: RuntimeExecutor,
    preload: Option<Preload>,
}

/// Each call reads the current engine once and keeps it for its whole run.
#[derive(Clone)]
pub(super) struct EngineSlot {
    current: Arc<RwLock<Arc<DictationEngine>>>,
}

impl EngineSlot {
    pub(super) fn new(engine: DictationEngine) -> Self {
        Self {
            current: Arc::new(RwLock::new(Arc::new(engine))),
        }
    }

    pub(super) fn current(&self) -> Arc<DictationEngine> {
        Arc::clone(&self.current.read().unwrap_or_else(|poisoned| {
            tracing::error!("the engine lock was poisoned; recovering");
            poisoned.into_inner()
        }))
    }

    /// The claim proves the microphone is held, so no call still runs on the
    /// old engine. The old engine drops here.
    pub(super) fn replace(&self, engine: DictationEngine, _held: &Claim) {
        let mut current = self.current.write().unwrap_or_else(|poisoned| {
            tracing::error!("the engine lock was poisoned; recovering");
            poisoned.into_inner()
        });
        let previous = std::mem::replace(&mut *current, Arc::new(engine));
        drop(current);
        drop(previous);
    }

    #[cfg(test)]
    pub(super) fn of(name: &'static str, executor: RuntimeExecutor) -> Self {
        let backend = SttBackend::Local(SttConfig::Moonshine {
            model_directory: PathBuf::from("/models"),
        });
        Self::new(DictationEngine::built(name, backend, executor))
    }
}

#[cfg(test)]
impl DictationEngine {
    pub(super) fn built(
        name: &'static str,
        backend: SttBackend,
        executor: RuntimeExecutor,
    ) -> Self {
        Self {
            name,
            backend,
            executor,
            preload: None,
        }
    }

    pub(super) fn with_preload(self, preload: Preload) -> Self {
        Self {
            preload: Some(preload),
            ..self
        }
    }
}

impl DictationExecutor for EngineSlot {
    fn execute(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        self.current()
            .executor
            .execute(settings, audio, control, events)
    }

    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&Directory>,
        cleanup: Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.current().executor.transcribe(
            recording,
            language,
            own_voice_only,
            project,
            cleanup,
            cancel,
        )
    }

    fn preload_voices(&self) {
        self.current().executor.preload_voices();
    }
}

/// Shared, so an engine that can't be built tries again on each press.
pub(super) type BuildEngine =
    Arc<dyn Fn(&SttBackend) -> Result<DictationEngine, DictationError> + Send + Sync>;

impl DictationEngine {
    /// Stands in for an engine that can't be built, so the slot never keeps
    /// an engine the settings no longer name, such as a server turned off.
    pub(super) fn unusable(backend: SttBackend, build: BuildEngine) -> Self {
        Self {
            name: backend.backend_name(),
            backend: backend.clone(),
            executor: Box::new(Unusable {
                backend,
                build,
                built: Slot::empty(),
            }),
            preload: None,
        }
    }

    /// Transcribes kept audio on this engine, the snapshot the caller holds,
    /// so a swap meanwhile can't run it on an engine the caller didn't check.
    pub(super) fn transcribe_kept(
        &self,
        recording: &mut RecordingReader,
        settings: &DictationSettings,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.executor.transcribe(
            recording,
            &settings.stt_language,
            settings.own_voice_only,
            settings.project.folder(),
            settings.cleanup,
            cancel,
        )
    }

    /// Loads the model ahead of use. A stop leaves nothing half loaded.
    pub(super) fn preload(&self, stop: &CancelToken) -> Result<(), TranscriptionError> {
        self.preload
            .as_ref()
            .map_or(Ok(()), |preload| preload(stop))
    }

    pub(super) fn preload_voices(&self) {
        self.executor.preload_voices();
    }
}

/// Builds on each press until a build succeeds, then keeps that engine, so a
/// transient failure costs one failed press, and a working engine isn't
/// rebuilt each press.
struct Unusable {
    backend: SttBackend,
    build: BuildEngine,
    built: Slot<DictationEngine>,
}

impl Unusable {
    fn engine(&self) -> Result<&DictationEngine, DictationError> {
        self.built.get_or_try_init(|| (self.build)(&self.backend))
    }
}

impl DictationExecutor for Unusable {
    fn execute(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        self.engine()?
            .executor
            .execute(settings, audio, control, events)
    }

    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&Directory>,
        cleanup: Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.engine()?.executor.transcribe(
            recording,
            language,
            own_voice_only,
            project,
            cleanup,
            cancel,
        )
    }
}

/// Each new engine reuses these, including the open capture.
pub(super) struct EngineParts {
    capture: Arc<CaptureBackend>,
    delivery: DeliveryFactory,
    delivery_timeout: Duration,
    transcripts: Arc<HistoryStore>,
    wake: Option<WakeWordControl>,
    speaker: SpeakerConfig,
    vocabulary: Arc<VocabularyRuntime>,
    /// For cleanup, whose keys wait for a restart.
    dictation: DictationConfig,
    home: PathBuf,
}

impl EngineParts {
    pub(super) fn engine(&self, backend: &SttBackend) -> Result<DictationEngine, DictationError> {
        let selected = select_engine(backend.clone(), ModelLoading::OnFirstUse, &self.home)
            .map_err(DictationError::Transcription)?;
        let parts = ExecutionParts {
            capture: Arc::clone(&self.capture),
            delivery: self.delivery.create(self.delivery_timeout)?,
            transcripts: Arc::clone(&self.transcripts),
            wake: self.wake.clone(),
            speaker: self.speaker.clone(),
            vocabulary: Arc::clone(&self.vocabulary),
            rewrites: Rewrites::load(&self.dictation, &self.home)
                .map_err(|error| DictationError::Transcription(error.into()))?,
        };
        Ok(DictationEngine {
            name: selected.name,
            backend: backend.clone(),
            executor: (selected.build)(parts),
            preload: selected.preload,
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

/// Every other fallible step runs before the engine loads. Capture opens
/// last, so a failed eager load never opens the input device.
pub(super) fn build_dictation(
    setup: DictationSetup,
    home: &Path,
    transcripts: Arc<HistoryStore>,
    loading: ModelLoading,
    microphone: Arc<Gate>,
    sound_muting: SoundMuting,
) -> Result<BuiltDictation, DictationInitializationError> {
    let rewrites =
        Rewrites::load(&setup.dictation, home).map_err(DictationInitializationError::Cleanup)?;
    let dictation = setup.dictation.clone();
    let DictationSetup {
        dictation:
            DictationConfig {
                capture,
                stt,
                dictation_timeouts: timeouts,
                cleanup_llm: _,
            },
        wake,
        speaker,
        vocabulary,
        delivery: factory,
        preference,
        hold_microphone,
        phones,
    } = setup;
    let delivery = factory
        .create(timeouts.delivery())
        .map_err(DictationInitializationError::Delivery)?;
    let policy =
        DictationPolicy::new(timeouts.overall()).map_err(DictationInitializationError::Policy)?;
    let capture = PreparedCapture::load(
        capture,
        wake,
        preference,
        hold_microphone,
        phones,
        timeouts.recording(),
    )?;
    let backend = stt.clone();
    let engine =
        select_engine(stt, loading, home).map_err(DictationInitializationError::Transcription)?;
    let (capture, wake) = capture
        .open()
        .map_err(DictationInitializationError::Capture)?;
    let capture = Arc::new(capture);
    let wake_control = wake.as_ref().map(WakeWordMonitor::control);
    let parts = EngineParts {
        capture: Arc::clone(&capture),
        delivery: factory,
        delivery_timeout: timeouts.delivery(),
        transcripts: Arc::clone(&transcripts),
        wake: wake_control.clone(),
        speaker: speaker.clone(),
        vocabulary: Arc::clone(&vocabulary),
        dictation,
        home: home.to_path_buf(),
    };
    let slot = EngineSlot::new(DictationEngine {
        name: engine.name,
        backend,
        executor: (engine.build)(ExecutionParts {
            capture: Arc::clone(&capture),
            delivery,
            transcripts,
            wake: wake_control.clone(),
            speaker,
            vocabulary,
            rewrites,
        }),
        preload: engine.preload,
    });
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
    let config = &setup.dictation;
    let rewrites = Rewrites::load(config, &setup.home)
        .map_err(|error| DictationError::Transcription(error.into()))?;
    let (transcription, engine) = retry_transcription(&setup.home, target, cancel)?;
    let project = settings
        .project
        .folder()
        .and_then(|folder| folder_project(&setup.vocabulary, folder, cancel));
    let names = setup.vocabulary.names(project.as_ref());
    let (diarizer, segmenter) = if settings.own_voice_only {
        speaker::tracking_models(&setup.speaker)
    } else {
        (None, None)
    };
    let pipeline = DictationPipeline::new((), transcription, ())
        .hearing_speech(speaker::speech_gate())
        .tracking_voices(diarizer, segmenter)
        .rewriting(rewrites);
    pipeline.transcribe(
        recording,
        &settings.stt_language,
        settings.own_voice_only,
        Some(names.as_ref()),
        settings.cleanup,
        engine,
        cancel,
    )
}

/// A retry decodes the stored recording once, so every engine runs whole.
type RetryTranscription = Transcription<Box<dyn Recognizer>, Whole>;

fn retry_transcription(
    home: &Path,
    target: RetryTarget<'_>,
    cancel: &CancelToken,
) -> Result<(RetryTranscription, &'static str), TranscriptionError> {
    match target {
        RetryTarget::Server { engine } => {
            let mut remote = RemoteRecognizer::open(home)?;
            if let Some(engine) = engine {
                remote = remote.require_engine(engine)?;
            }
            let remote: Box<dyn Recognizer> = Box::new(remote);
            Ok((
                Transcription::delegated(remote),
                aria_settings::config::backend::SERVER,
            ))
        }
        RetryTarget::Local(config) => {
            let name = config.backend_name();
            let engine = EngineConfig::try_from(config)?;
            Ok((Transcription::complete(engine.load(cancel)?), name))
        }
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
        DictationOutcome, DictationPolicy, DictationRequest, DictationResult, DictationSettings,
        Executed, ExecutionControl, PressAudio, StopMode, Transcribed,
    };
    use aria_voice::stt::{Language, TranscriptionError};

    use super::*;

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
            _: Cleanup,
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
            _: Cleanup,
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
            &ExecutionControl::for_test(StopMode::OnSilence),
            &DictationEventEmitter::unsubscribed(),
        )
        .map(|executed| executed.result.text)
    }

    /// Only the server pinned at pairing receives audio, and only under the
    /// pairing the engine was chosen for.
    #[test]
    fn the_server_engine_opens_only_the_pairing_it_was_chosen_for() {
        let home = tempfile::tempdir().unwrap();
        let select = |pairing| {
            select_engine(
                SttBackend::Server(pairing),
                ModelLoading::OnFirstUse,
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

    use crate::daemon::config::WakeConfig;
    use aria_kit::audio::ReplayPace;
    use aria_voice::config::{CaptureConfig, SttDevice};

    #[tokio::test]
    async fn one_server_build_dictates_and_fails_only_the_press_the_server_misses() {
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
            let vocabulary = VocabularyRuntime::new(
                false,
                crate::daemon::vocabulary::storage_key(&Arc::new(
                    crate::daemon::storage::StorageKey::for_tests(),
                )),
                crate::daemon::vocabulary::personal_sources_in(&root.join("vocabulary")),
                settings_store(&root),
                root.to_path_buf(),
            );
            let mut dictation = DictationConfig::load(
                &aria_settings::testing::file(""),
                &home_dir,
                None,
                SttDevice::Cpu,
            );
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
                },
                &root,
                Arc::new(HistoryStore::new()),
                ModelLoading::Eager,
                Gate::new(),
                SoundMuting::Never,
            )
            .unwrap();
            (built, vocabulary)
        })
        .await
        .unwrap();
        let engine = built.slot.current();
        assert_eq!(engine.name, aria_settings::config::backend::SERVER);
        let coordinator = Arc::new(built.coordinator);
        let dictate = move || {
            let mut settings = DictationSettings::resolve(
                aria_settings::Settings::default(),
                aria_voice::dictation::DictationRequest {
                    route: aria_voice::dictation::DictationRoute::TranscriptOnly,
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
        let outcome = dictate().await.unwrap().unwrap();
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
        assert!(!home.path().join(".aria/models").exists());
        server.stop().await;
        let missed = dictate().await.unwrap();
        assert!(
            matches!(missed, Err(DictationError::Transcription(_))),
            "{missed:?}"
        );
    }

    #[test]
    fn capture_is_validated_before_the_model_loads() {
        let home = tempfile::tempdir().unwrap();
        let home_dir = home.path().to_owned();
        let mut config = DictationConfig::load(
            &aria_settings::testing::file(""),
            &home_dir,
            None,
            SttDevice::Cpu,
        );
        config.stt = SttBackend::Local(SttConfig::Whisper {
            model: home.path().join("missing-model.bin"),
        });
        config.capture = CaptureConfig::WavFile {
            path: home.path().join("missing-capture.wav"),
            pace: ReplayPace::Immediate,
        };
        let (vocabulary, _worker) = VocabularyRuntime::new(
            false,
            crate::daemon::vocabulary::storage_key(&Arc::new(
                crate::daemon::storage::StorageKey::for_tests(),
            )),
            crate::daemon::vocabulary::personal_sources_in(&home.path().join("vocabulary")),
            settings_store(home.path()),
            home.path().to_path_buf(),
        );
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
        };

        let outcome = build_dictation(
            setup,
            home.path(),
            Arc::new(HistoryStore::new()),
            ModelLoading::Eager,
            Gate::new(),
            SoundMuting::Never,
        );

        assert!(matches!(
            outcome,
            Err(DictationInitializationError::Capture(_))
        ));
    }

    #[test]
    fn a_cancelled_press_looks_up_no_project() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "[dictation.vocabulary]\nenabled = true\n",
        )
        .unwrap();
        let folder = home.path().join("project");
        std::fs::create_dir(&folder).unwrap();
        let folder = Directory::new(folder).unwrap();
        let home_dir = home.path().to_owned();
        let mut config = DictationConfig::load(
            &aria_settings::testing::file(""),
            &home_dir,
            None,
            SttDevice::Cpu,
        );
        config.capture = CaptureConfig::WavFile {
            path: aria_kit::audio::canonical_fixture(home.path()),
            pace: ReplayPace::Immediate,
        };
        let (vocabulary, _worker) = VocabularyRuntime::new(
            false,
            crate::daemon::vocabulary::storage_key(&Arc::new(
                crate::daemon::storage::StorageKey::for_tests(),
            )),
            crate::daemon::vocabulary::personal_sources_in(&home.path().join("vocabulary")),
            settings_store(home.path()),
            home_dir.clone(),
        );
        let built = build_dictation(
            DictationSetup {
                dictation: config,
                wake: WakeConfig::Disabled,
                speaker: SpeakerConfig::load(
                    &aria_settings::SettingsFile::default().speaker,
                    &home_dir,
                ),
                vocabulary: Arc::clone(&vocabulary),
                delivery: aria_platform::delivery::DeliveryFactory::detect(home.path()),
                preference: tokio::sync::watch::channel(aria_settings::Microphone::Automatic).1,
                hold_microphone: tokio::sync::watch::channel(true).1,
                phones: None,
            },
            home.path(),
            Arc::new(HistoryStore::new()),
            ModelLoading::OnFirstUse,
            Gate::new(),
            SoundMuting::Never,
        )
        .unwrap();
        let mut pressed = settings();
        pressed.project = aria_voice::dictation::ProjectLookup::Folder(folder.clone());
        let cancelled = CancelToken::new();
        cancelled.cancel();
        let control = ExecutionControl::for_test_with_cancellation(StopMode::OnSilence, cancelled);

        let executed = built.slot.execute(
            pressed,
            PressAudio::Captured,
            &control,
            &DictationEventEmitter::unsubscribed(),
        );

        assert!(executed.is_err());
        assert!(matches!(
            vocabulary.resolve(
                &folder,
                aria_kit::cancel::Deadline::never(),
                control.caller()
            ),
            Err(aria_indexer::Error::Resolve(
                aria_indexer::project::Error::Cancelled
            ))
        ));
        assert!(matches!(
            vocabulary.status(Some(folder), &CancelToken::never()),
            Ok(aria_indexer::Status::Folder {
                activity: aria_indexer::Activity::Idle,
                ..
            })
        ));
    }

    #[test]
    fn capture_free_retry_validates_cleanup_before_model_loading() {
        let home = tempfile::tempdir().unwrap();
        let prompts = home.path().join(".aria/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(prompts.join("cleanup.md"), [0xff]).unwrap();
        let home_dir = home.path().to_owned();
        let mut config = DictationConfig::load(
            &aria_settings::testing::file(""),
            &home_dir,
            None,
            SttDevice::Cpu,
        );
        config.cleanup_llm = Some(
            aria_settings::LlmCleanupTarget::new(
                aria_settings::LocalProvider::new("http://127.0.0.1:8080/v1/chat/completions")
                    .unwrap(),
                "test",
            )
            .unwrap(),
        );
        let speaker =
            SpeakerConfig::load(&aria_settings::SettingsFile::default().speaker, &home_dir);
        let (vocabulary, _worker) = VocabularyRuntime::new(
            false,
            crate::daemon::vocabulary::storage_key(&Arc::new(
                crate::daemon::storage::StorageKey::for_tests(),
            )),
            crate::daemon::vocabulary::personal_sources_in(&home.path().join("vocabulary")),
            settings_store(home.path()),
            home.path().to_path_buf(),
        );
        let audio = aria_kit::audio::canonical_fixture(home.path());
        let mut recording = RecordingReader::from_wav_file(&audio).unwrap();
        let settings = DictationSettings::resolve(
            aria_settings::Settings::default(),
            aria_voice::dictation::DictationRequest::new(
                aria_voice::dictation::StopMode::OnSilence,
            ),
            None,
        );
        let SttBackend::Local(engine) = config.stt.clone() else {
            panic!("the default backend is local");
        };
        let target = RetryTarget::Local(engine);
        let result = transcribe_retry(
            &super::super::runtime::RetrySetup {
                dictation: config,
                speaker,
                vocabulary,
                home: home.path().to_owned(),
            },
            target,
            &mut recording,
            &settings,
            &CancelToken::never(),
        );
        assert!(matches!(
            result,
            Err(DictationError::Transcription(
                TranscriptionError::Processing(aria_kit::transcription::layer::Error::Failed(error))
            )) if matches!(error.downcast_ref::<LlmCleanupError>(), Some(LlmCleanupError::PromptRead))
        ));
    }

    #[test]
    fn an_unusable_engine_keeps_the_first_build_that_succeeds() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&attempts);
        let build: BuildEngine = Arc::new(move |backend: &SttBackend| {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(DictationError::Transcription(
                    TranscriptionError::NoNativeStream,
                ));
            }
            let (executor, _) = named("recovered");
            Ok(DictationEngine::built(
                "recovered",
                backend.clone(),
                executor,
            ))
        });
        let slot = EngineSlot::new(DictationEngine::unusable(local("/new"), build));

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
        slot.replace(DictationEngine::built("new", local("/new"), new), &claim);
        drop(claim);
        assert_eq!(dictate(), "new");
    }
}
