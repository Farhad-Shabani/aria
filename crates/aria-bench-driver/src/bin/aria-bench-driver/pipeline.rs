use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use aria_bench_driver::{Delivery, Depth, Outcome, VocabularyFiles, Writing};
use aria_kit::audio::{
    AudioCapture, Inputs, PACED_CHUNK, ReplayPace, SilenceDuration, WavReplayCapture,
};
use aria_kit::primitives::error_chain;
use aria_kit::transcription::Writing as ProductWriting;
use aria_kit::voice_activity::{SileroVad, VoiceActivityError};
use aria_platform::delivery::{
    Application, DeliveryError, DeliveryOutcome, Finished, OutputMode, TargetPolicy, TextDelivery,
};
use aria_settings::DeliveryMode;
use aria_settings::config::DEFAULT_OVERALL_TIMEOUT;
use aria_voice::dictation::{
    Cleanup, Cursor, DictationError, DictationEventEmitter, DictationPipeline, DictationPolicy,
    DictationSettings, ExecutionControl, FixedNames, PressAudio, PressNames, ProjectLookup,
    StopMode, TranscriptRoute,
};
use aria_voice::history::HistorySource;
use aria_voice::stt::{Language, Mode, Recognizer, Stream, Transcription};

use crate::vocabulary::Vocabulary;
use aria_bench_driver::LONGEST_ENTRY as LONGEST;

pub(crate) const CLEANED: Cleanup = Cleanup {
    enabled: true,
    fillers: true,
    backtrack: true,
    llm: false,
    target: None,
};

/// What a depth that presses asks of the press.
pub(crate) struct PressPlan<'j> {
    pub(crate) delivery: Delivery,
    pub(crate) names: Option<&'j VocabularyFiles>,
    pub(crate) cleanup: Cleanup,
}

impl<'j> PressPlan<'j> {
    /// `None` for the depths that decode without a press.
    pub(crate) fn from_depth(depth: &'j Depth) -> Option<Self> {
        let (delivery, names, cleanup) = match depth {
            Depth::Model | Depth::Stream => return None,
            Depth::Pipeline { delivery, .. } => (delivery, None, Cleanup::default()),
            Depth::Vocabulary {
                delivery, names, ..
            } => (delivery, Some(names), Cleanup::default()),
            Depth::Cleaned {
                delivery, names, ..
            } => (delivery, Some(names), CLEANED),
        };
        Some(Self {
            delivery: *delivery,
            names,
            cleanup,
        })
    }
}

pub(crate) enum NameSource {
    None,
    Indexed(Box<Vocabulary>),
}

impl NameSource {
    pub(crate) fn indexed(vocabulary: Vocabulary) -> Self {
        Self::Indexed(Box::new(vocabulary))
    }
}

pub(crate) struct Presser {
    recognizer: Arc<dyn Recognizer>,
    stream: Option<Stream>,
    settings: DictationSettings,
    vad: SileroVad,
    names: NameSource,
}

impl Presser {
    pub(crate) fn load(
        recognizer: Box<dyn Recognizer>,
        stream: Option<Stream>,
        language: Language,
        delivery: Delivery,
        cleanup: Cleanup,
        names: NameSource,
        application: Option<&str>,
    ) -> Result<Self, VoiceActivityError> {
        Ok(Self {
            recognizer: Arc::from(recognizer),
            stream,
            settings: settings(language, delivery, cleanup, application),
            vad: SileroVad::load()?,
            names,
        })
    }

    /// Delivers each press in `mode`, as a person's setting would.
    #[cfg(feature = "latency-bench")]
    pub(crate) fn with_output(mut self, mode: OutputMode) -> Self {
        self.settings.output_mode = mode;
        self
    }

    pub(crate) fn writing(&self) -> Writing {
        match self.settings.writing() {
            ProductWriting::Commands => Writing::Commands,
            ProductWriting::Prose => Writing::Prose,
        }
    }

    pub(crate) fn press(&mut self, audio: &Path) -> (String, Outcome) {
        let capture = match WavReplayCapture::new(LONGEST, audio, ReplayPace::Lockstep) {
            Ok(capture) => capture,
            Err(error) => return (String::new(), Outcome::Failed(error_chain(&error))),
        };
        let typed = Arc::new(Mutex::new(String::new()));
        let typing = {
            let typed = Arc::clone(&typed);
            Typing(move |text: &str| {
                typed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_str(text);
            })
        };
        let ((), executed) =
            self.execute(capture, Cursor::new(typing), PressAudio::Captured, || ());
        let typed = std::mem::take(&mut *typed.lock().unwrap_or_else(PoisonError::into_inner));
        (typed, outcome(executed))
    }

    /// Runs one press from `capture` into `cursor`, calling `starting` just
    /// before the pipeline starts and handing back what it returned.
    pub(crate) fn execute<C, D, R>(
        &mut self,
        capture: C,
        cursor: Cursor<D>,
        audio: PressAudio,
        starting: impl FnOnce() -> R,
    ) -> (R, Result<(), DictationError>)
    where
        C: AudioCapture,
        D: TextDelivery,
    {
        let press = Press {
            capture,
            cursor,
            audio,
            settings: &self.settings,
            vad: &mut self.vad,
        };
        let recognizer = Arc::clone(&self.recognizer);
        match &mut self.names {
            NameSource::None => press.run(
                recognizer,
                self.stream,
                &mut FixedNames(Arc::default()),
                starting,
            ),
            NameSource::Indexed(vocabulary) => {
                press.run(recognizer, self.stream, vocabulary.as_mut(), starting)
            }
        }
    }
}

pub(crate) fn outcome(executed: Result<(), DictationError>) -> Outcome {
    match executed {
        Ok(()) => Outcome::Heard,
        Err(DictationError::NoSpeech) => Outcome::NoSpeech,
        Err(error) => Outcome::Failed(error_chain(&error)),
    }
}

struct Press<'p, C, D: TextDelivery> {
    capture: C,
    cursor: Cursor<D>,
    audio: PressAudio,
    settings: &'p DictationSettings,
    vad: &'p mut SileroVad,
}

impl<C, D> Press<'_, C, D>
where
    C: AudioCapture,
    D: TextDelivery,
{
    fn run<N: PressNames, R>(
        self,
        recognizer: Arc<dyn Recognizer>,
        stream: Option<Stream>,
        names: &mut N,
        starting: impl FnOnce() -> R,
    ) -> (R, Result<(), DictationError>) {
        match stream {
            Some(stream) => {
                self.run_with(Transcription::stream(stream, recognizer), names, starting)
            }
            None => self.run_with(Transcription::complete(recognizer), names, starting),
        }
    }

    fn run_with<M: Mode, N: PressNames, R>(
        self,
        transcription: Transcription<Arc<dyn Recognizer>, M>,
        names: &mut N,
        starting: impl FnOnce() -> R,
    ) -> (R, Result<(), DictationError>) {
        let pipeline = DictationPipeline::new(self.capture, transcription, self.cursor)
            .hearing_speech(Some(self.vad));
        let policy = DictationPolicy::new(DEFAULT_OVERALL_TIMEOUT)
            .expect("the product's default timeout is a valid limit");
        let control = ExecutionControl::unattended(StopMode::Manual, policy);
        let events = DictationEventEmitter::unsubscribed();
        let settings = self.settings.clone();
        let started = starting();
        let executed = pipeline
            .execute(settings, self.audio, &control, &events, names)
            .map(drop);
        (started, executed)
    }
}

pub(crate) fn stride_ms() -> u32 {
    u32::try_from(PACED_CHUNK.as_millis()).unwrap_or(u32::MAX)
}

/// The daemon resolves project names before a press. The benchmark supplies them
/// directly.
fn settings(
    language: Language,
    delivery: Delivery,
    cleanup: Cleanup,
    application: Option<&str>,
) -> DictationSettings {
    DictationSettings {
        history_enabled: false,
        history_keep_audio: false,
        mute_sound: false,
        return_sends: false,
        stt_language: language,
        output_mode: OutputMode::Insert,
        delivery_mode: match delivery {
            Delivery::Streaming => DeliveryMode::Streaming,
            Delivery::Complete => DeliveryMode::Complete,
        },
        stop_mode: StopMode::Manual,
        inputs: Inputs::Any,
        silence_duration: SilenceDuration::default(),
        auto_stop: None,
        own_voice_only: false,
        cleanup,
        route: TranscriptRoute::Deliver,
        project: ProjectLookup::Off,
        application: application.map(|bundle_id| Application {
            name: bundle_id.to_owned(),
            bundle_id: Some(bundle_id.to_owned()),
        }),
        target: TargetPolicy::default(),
        source: HistorySource::Local,
    }
}

/// Delivers into memory: `typed` hears each successful insertion.
pub(crate) struct Typing<F>(pub(crate) F);

impl<F: Fn(&str) + Send + Sync + 'static> TextDelivery for Typing<F> {
    type Prepared = ();
    const DEFAULT_MODE: OutputMode = OutputMode::Insert;
    const OUTLIVES_PROCESS: bool = true;

    fn frontmost(&self) -> Option<Application> {
        None
    }

    fn prepare(
        &self,
        _mode: OutputMode,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn finish(
        &self,
        _prepared: &(),
        _should_cancel: impl Fn() -> bool,
    ) -> Result<Finished, DeliveryError> {
        Ok(Finished::Typed)
    }

    fn press_return(
        &self,
        _prepared: &(),
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        Err(DeliveryError::TargetUnavailable)
    }

    fn deliver_closing_space(
        &self,
        prepared: &(),
        space: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        self.deliver(prepared, space, should_cancel).map(drop)
    }

    fn deliver(
        &self,
        _prepared: &(),
        text: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        (self.0)(text);
        Ok(DeliveryOutcome::Inserted)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use aria_bench_driver::VocabularyFiles;

    use super::*;
    use crate::scripted::{Scripted, plan};

    const SPEECH: &[u8] = include_bytes!("../../../../aria-kit/tests/fixtures/speech.wav");
    const NAMED: &str = "open aria dash kit now";

    fn speech(directory: &Path) -> PathBuf {
        let path = directory.join("speech.wav");
        crate::write_entry(&path, SPEECH);
        path
    }

    fn presser(
        recognizer: Box<dyn Recognizer>,
        delivery: Delivery,
        cleanup: Cleanup,
        names: NameSource,
    ) -> Presser {
        Presser::load(
            recognizer,
            Some(plan().stream),
            Language::Automatic,
            delivery,
            cleanup,
            names,
            None,
        )
        .unwrap()
    }

    fn named(root: &Path, project: &[&str], dictionary: &[&str]) -> NameSource {
        let folder = root.join("project");
        for name in project {
            std::fs::create_dir_all(folder.join(name)).unwrap();
        }
        let words = root.join("dictionary.txt");
        std::fs::write(&words, dictionary.join("\n")).unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        NameSource::indexed(
            Vocabulary::start(
                &VocabularyFiles {
                    project: (!project.is_empty()).then_some(folder),
                    dictionary: Some(words),
                },
                root,
                &home,
            )
            .unwrap(),
        )
    }

    #[test]
    fn a_pipeline_press_types_what_it_heard_by_either_delivery() {
        let directory = tempfile::tempdir().unwrap();
        let audio = speech(directory.path());
        let silence = directory.path().join("silence.wav");
        crate::write_entry(
            &silence,
            include_bytes!("../../../../aria-kit/tests/fixtures/silence.wav"),
        );

        for delivery in [Delivery::Streaming, Delivery::Complete] {
            for stream in [Some(plan().stream), None] {
                let mut presser = Presser::load(
                    Scripted::hearing(NAMED),
                    stream,
                    Language::Automatic,
                    delivery,
                    Cleanup::default(),
                    NameSource::None,
                    None,
                )
                .unwrap();

                let heard = presser.press(&audio);
                assert_eq!(heard, (NAMED.to_owned(), Outcome::Heard), "{delivery:?}");
                if stream.is_some() {
                    let unheard = presser.press(&silence);
                    assert_eq!(unheard, (String::new(), Outcome::NoSpeech), "{delivery:?}");
                }
            }
        }
    }

    #[test]
    fn a_press_that_fails_keeps_what_it_typed_before_failing() {
        let directory = tempfile::tempdir().unwrap();
        let audio = speech(directory.path());
        let failing = || Scripted::failing_from("hello there world", 2);

        let streamed = presser(
            failing(),
            Delivery::Streaming,
            Cleanup::default(),
            NameSource::None,
        )
        .press(&audio);
        let whole = presser(
            failing(),
            Delivery::Complete,
            Cleanup::default(),
            NameSource::None,
        )
        .press(&audio);

        assert_eq!(streamed.0, "hello there world");
        assert!(matches!(streamed.1, Outcome::Failed(_)), "{streamed:?}");
        assert_eq!(whole.0, "");
        assert!(matches!(whole.1, Outcome::Failed(_)), "{whole:?}");
    }

    #[test]
    fn an_entry_that_cannot_be_read_fails_without_text() {
        let directory = tempfile::tempdir().unwrap();
        let unusable = directory.path().join("unusable.wav");
        std::fs::write(&unusable, b"not a recording").unwrap();
        let mut presser = presser(
            Scripted::hearing(NAMED),
            Delivery::Streaming,
            Cleanup::default(),
            NameSource::None,
        );

        let (text, outcome) = presser.press(&unusable);

        assert_eq!(text, "");
        assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    }

    #[test]
    fn vocabulary_corrects_a_project_name() {
        let directory = tempfile::tempdir().unwrap();
        let audio = speech(directory.path());

        for delivery in [Delivery::Streaming, Delivery::Complete] {
            let vocabulary = named(directory.path(), &["aria-kit"], &[]);
            let mut named = presser(
                Scripted::hearing(NAMED),
                delivery,
                Cleanup::default(),
                vocabulary,
            );

            let typed = named.press(&audio);

            assert_eq!(
                typed,
                ("open aria-kit now".to_owned(), Outcome::Heard),
                "{delivery:?}"
            );
        }
    }

    #[test]
    fn the_dictionary_corrects_a_word_it_lists() {
        let directory = tempfile::tempdir().unwrap();
        let audio = speech(directory.path());
        let said = "open zephyrkit now";
        let vocabulary = named(directory.path(), &[], &["ZephyrKit"]);

        let plain = presser(
            Scripted::hearing(said),
            Delivery::Complete,
            Cleanup::default(),
            NameSource::None,
        )
        .press(&audio);
        let listed = presser(
            Scripted::hearing(said),
            Delivery::Complete,
            Cleanup::default(),
            vocabulary,
        )
        .press(&audio);

        assert_eq!(plain, (said.to_owned(), Outcome::Heard));
        assert_eq!(listed, ("open ZephyrKit now".to_owned(), Outcome::Heard));
    }

    #[test]
    fn vocabulary_reads_the_corpus_project_and_not_a_repo_around_it() {
        let directory = tempfile::tempdir().unwrap();
        let audio = speech(directory.path());
        let repo = directory.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("aria-kit")).unwrap();
        let corpus = repo.join("build/corpora/short");
        std::fs::create_dir_all(&corpus).unwrap();
        let vocabulary = named(&corpus, &["zephyr-notes"], &[]);

        let typed = presser(
            Scripted::hearing(NAMED),
            Delivery::Complete,
            Cleanup::default(),
            vocabulary,
        )
        .press(&audio);

        assert_eq!(typed, (NAMED.to_owned(), Outcome::Heard));
    }

    #[test]
    fn cleaned_drops_the_fillers_vocabulary_keeps() {
        let directory = tempfile::tempdir().unwrap();
        let audio = speech(directory.path());
        let said = "um so uh hello hello world";

        for delivery in [Delivery::Streaming, Delivery::Complete] {
            let kept = presser(
                Scripted::hearing(said),
                delivery,
                Cleanup::default(),
                named(directory.path(), &["aria-kit"], &[]),
            )
            .press(&audio);
            let cleaned = presser(
                Scripted::hearing(said),
                delivery,
                CLEANED,
                named(directory.path(), &["aria-kit"], &[]),
            )
            .press(&audio);

            assert_eq!(kept, (said.to_owned(), Outcome::Heard), "{delivery:?}");
            assert_eq!(
                cleaned,
                ("so hello world".to_owned(), Outcome::Heard),
                "{delivery:?}"
            );
        }
    }
}
