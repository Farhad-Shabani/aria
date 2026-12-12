use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use aria_bench_driver::{Delivery, Outcome, Writing};
use aria_kit::audio::{Inputs, PACED_CHUNK, ReplayPace, SilenceDuration, WavReplayCapture};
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
};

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
    ) -> Result<Self, VoiceActivityError> {
        Ok(Self {
            recognizer: Arc::from(recognizer),
            stream,
            settings: settings(language, delivery, cleanup),
            vad: SileroVad::load()?,
            names,
        })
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
        let press = Press {
            capture,
            cursor: Cursor::new(Typing {
                typed: Arc::clone(&typed),
            }),
            settings: &self.settings,
            vad: &mut self.vad,
        };
        let recognizer = Arc::clone(&self.recognizer);
        let executed = match &mut self.names {
            NameSource::None => press.run(recognizer, self.stream, &mut FixedNames(Arc::default())),
            NameSource::Indexed(vocabulary) => {
                press.run(recognizer, self.stream, vocabulary.as_mut())
            }
        };
        let typed = std::mem::take(&mut *typed.lock().unwrap_or_else(PoisonError::into_inner));
        match executed {
            Ok(()) => (typed, Outcome::Heard),
            Err(DictationError::NoSpeech) => (typed, Outcome::NoSpeech),
            Err(error) => (typed, Outcome::Failed(error_chain(&error))),
        }
    }
}

struct Press<'p> {
    capture: WavReplayCapture,
    cursor: Cursor<Typing>,
    settings: &'p DictationSettings,
    vad: &'p mut SileroVad,
}

impl Press<'_> {
    fn run<N: PressNames>(
        self,
        recognizer: Arc<dyn Recognizer>,
        stream: Option<Stream>,
        names: &mut N,
    ) -> Result<(), DictationError> {
        match stream {
            Some(stream) => self.run_with(Transcription::stream(stream, recognizer), names),
            None => self.run_with(Transcription::complete(recognizer), names),
        }
    }

    fn run_with<M: Mode, N: PressNames>(
        self,
        transcription: Transcription<Arc<dyn Recognizer>, M>,
        names: &mut N,
    ) -> Result<(), DictationError> {
        let pipeline = DictationPipeline::new(self.capture, transcription, self.cursor)
            .hearing_speech(Some(self.vad));
        let policy = DictationPolicy::new(DEFAULT_OVERALL_TIMEOUT)
            .expect("the product's default timeout is a valid limit");
        pipeline
            .execute(
                self.settings.clone(),
                PressAudio::Captured,
                &ExecutionControl::unattended(StopMode::Manual, policy),
                &DictationEventEmitter::unsubscribed(),
                names,
            )
            .map(drop)
    }
}

pub(crate) fn stride_ms() -> u32 {
    u32::try_from(PACED_CHUNK.as_millis()).unwrap_or(u32::MAX)
}

/// The daemon resolves project names before a press. The benchmark supplies them
/// directly.
fn settings(language: Language, delivery: Delivery, cleanup: Cleanup) -> DictationSettings {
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
        application: None,
        target: TargetPolicy::default(),
        source: HistorySource::Local,
    }
}

struct Typing {
    typed: Arc<Mutex<String>>,
}

impl TextDelivery for Typing {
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
        self.typed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_str(text);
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
            let mut presser = presser(
                Scripted::hearing(NAMED),
                delivery,
                Cleanup::default(),
                NameSource::None,
            );

            let heard = presser.press(&audio);
            let unheard = presser.press(&silence);

            assert_eq!(heard, (NAMED.to_owned(), Outcome::Heard), "{delivery:?}");
            assert_eq!(unheard, (String::new(), Outcome::NoSpeech), "{delivery:?}");
        }
    }

    #[test]
    fn an_engine_that_decodes_only_whole_recordings_presses_by_either_delivery() {
        let directory = tempfile::tempdir().unwrap();
        let audio = speech(directory.path());

        for delivery in [Delivery::Streaming, Delivery::Complete] {
            let mut presser = Presser::load(
                Scripted::hearing(NAMED),
                None,
                Language::Automatic,
                delivery,
                Cleanup::default(),
                NameSource::None,
            )
            .unwrap();

            let heard = presser.press(&audio);

            assert_eq!(heard, (NAMED.to_owned(), Outcome::Heard), "{delivery:?}");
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
