//! What dictation does to its words once the gate lets them out.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::layer::{
    Backtrack, Layer, Layered, RemoveHesitations, without_fillers,
};
use aria_kit::transcription::{
    Attachment, DroppedWords, TranscriptSegment, Writing, check_cancelled, unspaced_script,
};
use aria_settings::LlmCleanupTarget;

use super::{LlmCleanup, LlmCleanupError, llm};
use crate::stt::{Language, Transcript, TranscriptionError};
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;

/// The cleanups one dictation runs, read as it was admitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleanup {
    /// Off, no cleanup runs.
    pub enabled: bool,
    /// Drops hesitations and words repeated by accident.
    pub fillers: bool,
    /// Applies "scratch that" and the like, which need the whole text.
    pub backtrack: bool,
    /// Runs the local model, when one is configured.
    pub llm: bool,
    pub target: Option<LlmCleanupTarget>,
}

impl Cleanup {
    pub(crate) fn drops_fillers(&self) -> bool {
        self.enabled && self.fillers
    }
}

/// The passes dictation runs on its text. Each released segment only loses
/// its hesitations here, and `SegmentCorrector` drops its repeats. A
/// transcript delivered whole gets every pass, but spliced text keeps its
/// repeats.
/// What each press runs and its vocabulary come with the press.
#[derive(Default)]
pub struct Rewrites<L = ()> {
    /// Test-only layer run before `model`.
    llm: L,
    model: CleanupModel,
}

impl Rewrites {
    /// Runs no model, whatever a press names.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_home(home: &Path) -> Self {
        Self {
            llm: (),
            model: CleanupModel {
                home: Some(home.to_owned()),
                ..CleanupModel::default()
            },
        }
    }
}

impl<L: Layer> Rewrites<L> {
    #[cfg(test)]
    pub(crate) fn with<N: Layer>(self, layer: N) -> Rewrites<Layered<N, L>> {
        Rewrites {
            llm: Layered::new(self.llm, layer),
            model: self.model,
        }
    }

    /// Loads the cleanup model while the user speaks, for a press whose
    /// transcript will reach it.
    pub(crate) fn prepare(&self, cleanup: &Cleanup) {
        if !reaches_model(cleanup) {
            return;
        }
        // `finish` builds the model again and reports why it can't.
        if let Ok(model) = self.model.get(cleanup.target.as_ref()) {
            Layered::new(&self.llm, model.as_deref()).prepare();
        }
    }

    /// Drops "um" and "uh" from `text`. Calls the layer directly rather than
    /// through `Layered`, whose 64 KiB bound would stop deterministic cleanup
    /// on a long transcript.
    pub(crate) fn drop_hesitations(
        &self,
        text: &mut String,
        cleanup: &Cleanup,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        check_cancelled(cancel)?;
        if cleanup.drops_fillers() {
            RemoveHesitations.apply_in(text, language, cancel)?;
        }
        Ok(())
    }

    /// Corrects the whole transcript once the press ends.
    pub(crate) fn finish(
        &self,
        kept: impl Into<KeptText>,
        correction: CorrectionSettings<'_>,
        cancel: &CancelToken,
    ) -> Result<CorrectedTranscript, TranscriptionError> {
        let CorrectionSettings {
            cleanup,
            vocabulary,
            writing,
            language,
        } = correction;
        let kept = kept.into();
        let mut text = if cleanup.drops_fillers() && language.is_english() {
            kept.into_text_without_fillers()
        } else {
            kept.into_text()
        };
        if cleanup.enabled && cleanup.backtrack {
            Backtrack.apply_in(&mut text, language, cancel)?;
        }
        let mut attachment = Attachment::default();
        if let Some(corrected) = spoken(vocabulary).correct_spoken_in(&text, writing, language) {
            text = corrected.text;
            attachment = corrected.attachment;
        }
        check_cancelled(cancel)?;
        // Cleanup can leave nothing, and then this fails as `NoSpeech`.
        let transcript = Transcript::new(text)?;
        if !reaches_model(cleanup) {
            return Ok(CorrectedTranscript {
                transcript,
                attachment,
            });
        }
        let started = Instant::now();
        let mut text = transcript.as_str().to_owned();
        let result = match self.model.get(cleanup.target.as_ref()) {
            Ok(model) => {
                let layers = Layered::new(&self.llm, model.as_deref());
                if !layers.enabled() {
                    return Ok(CorrectedTranscript {
                        transcript,
                        attachment,
                    });
                }
                layers.apply_in(&mut text, language, cancel)
            }
            Err(error) => Err(error.into()),
        };
        check_cancelled(cancel)?;
        let failure = result.as_ref().err().and_then(llm::failure_category);
        if let Some(category) = failure {
            tracing::warn!(
                category,
                elapsed_ms = started.elapsed().as_millis(),
                "dictation cleanup failed; delivering deterministic text"
            );
            return Ok(CorrectedTranscript {
                transcript,
                attachment,
            });
        }
        result?;
        tracing::info!(
            changed = text != transcript.as_str(),
            elapsed_ms = started.elapsed().as_millis(),
            "dictation cleanup model applied"
        );
        // `.env` stays apart only while the model's text still opens on `.`.
        let symbol: String = transcript
            .as_str()
            .trim_start()
            .chars()
            .take_while(|c| !c.is_alphanumeric() && !c.is_whitespace())
            .collect();
        if !text.trim_start().starts_with(&symbol) {
            attachment = Attachment::default();
        }
        Ok(CorrectedTranscript {
            transcript: Transcript::new(text)?,
            attachment,
        })
    }
}

/// The text a press keeps from a whole decode. Each piece says where words were
/// dropped around it.
pub(crate) struct KeptText(Vec<(DroppedWords, String)>);

impl From<Transcript> for KeptText {
    fn from(transcript: Transcript) -> Self {
        std::iter::once(transcript).collect()
    }
}

impl FromIterator<Transcript> for KeptText {
    fn from_iter<T: IntoIterator<Item = Transcript>>(transcripts: T) -> Self {
        let pieces = transcripts.into_iter().enumerate().map(|(i, transcript)| {
            let before = if i == 0 {
                DroppedWords::Nowhere
            } else {
                DroppedWords::Before
            };
            (before, transcript.into_text())
        });
        Self(pieces.collect())
    }
}

impl KeptText {
    pub(crate) fn from_segments<'a>(
        segments: impl IntoIterator<Item = &'a TranscriptSegment>,
    ) -> Self {
        let pieces = segments
            .into_iter()
            .map(|segment| (segment.dropped_words(), segment.as_str().to_owned()));
        Self(pieces.collect())
    }

    /// The `words` at the `kept` indices. Any left out before one count as
    /// dropped there.
    pub(super) fn from_words(words: &[(&str, Range<u64>)], kept: &[usize]) -> Self {
        let runs = kept.chunk_by(|word, next| word + 1 == *next);
        let pieces = runs.map(|run| {
            let dropped_words = match run.first() {
                Some(0) | None => DroppedWords::Nowhere,
                Some(_) => DroppedWords::Before,
            };
            let mut text = String::new();
            for word in run {
                append(&mut text, words[*word].0);
            }
            (dropped_words, text)
        });
        Self(pieces.collect())
    }

    pub(crate) fn into_text(self) -> String {
        let mut pieces = self.0.into_iter().map(|(_, text)| text);
        let mut text = pieces.next().unwrap_or_default();
        for piece in pieces {
            append(&mut text, &piece);
        }
        text
    }

    fn into_text_without_fillers(self) -> String {
        without_fillers(
            self.0
                .iter()
                .map(|(dropped_words, text)| (*dropped_words, text.as_str())),
        )
    }
}

/// Adds `next` after a space, unless either side is a script written without
/// spaces.
fn append(text: &mut String, next: &str) {
    if let (Some(last), Some(first)) = (text.chars().next_back(), next.chars().next())
        && !unspaced_script(last)
        && !unspaced_script(first)
    {
        text.push(' ');
    }
    text.push_str(next);
}

fn reaches_model(cleanup: &Cleanup) -> bool {
    cleanup.enabled && cleanup.llm
}

#[derive(Default)]
struct CleanupModel {
    home: Option<PathBuf>,
    prompt: Mutex<Option<Arc<str>>>,
    /// Shared across rebuilt models so target changes never stack warm-ups.
    warming: Arc<AtomicBool>,
    last: Mutex<Option<(LlmCleanupTarget, Arc<LlmCleanup>)>>,
}

impl CleanupModel {
    fn get(
        &self,
        target: Option<&LlmCleanupTarget>,
    ) -> Result<Option<Arc<LlmCleanup>>, LlmCleanupError> {
        let (Some(target), Some(home)) = (target, self.home.as_deref()) else {
            return Ok(None);
        };
        if let Some((built_for, model)) = &*locked(&self.last)
            && built_for == target
        {
            return Ok(Some(Arc::clone(model)));
        }
        let prompt = self.prompt(home)?;
        let model = Arc::new(LlmCleanup::with_prompt(
            target,
            prompt,
            Arc::clone(&self.warming),
        ));
        *locked(&self.last) = Some((target.clone(), Arc::clone(&model)));
        Ok(Some(model))
    }

    fn prompt(&self, home: &Path) -> Result<Arc<str>, LlmCleanupError> {
        if let Some(prompt) = &*locked(&self.prompt) {
            return Ok(Arc::clone(prompt));
        }
        // Reads a file, so it runs without the lock.
        let prompt = LlmCleanup::read_prompt(home)?;
        *locked(&self.prompt) = Some(Arc::clone(&prompt));
        Ok(prompt)
    }
}

/// The caches hold no invariant a panic could break.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A corrected whole transcript and its attachment. After `open`, "dot env
/// file" → `open .env file`.
pub(crate) struct CorrectedTranscript {
    pub(crate) transcript: Transcript,
    pub(crate) attachment: Attachment,
}

/// What a press corrects its whole transcript with.
#[derive(Clone, Copy)]
pub(crate) struct CorrectionSettings<'a> {
    pub(crate) cleanup: &'a Cleanup,
    pub(crate) vocabulary: Option<&'a VocabularyMatcher>,
    pub(crate) writing: Writing,
    pub(crate) language: &'a Language,
}

/// The vocabulary a press corrects with. A press with none still writes
/// numbers and joins spoken symbols.
pub(crate) fn spoken(vocabulary: Option<&VocabularyMatcher>) -> &VocabularyMatcher {
    static NO_TERMS: LazyLock<VocabularyMatcher> = LazyLock::new(VocabularyMatcher::default);
    vocabulary.unwrap_or(&NO_TERMS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation::testing::FinalLayer;

    const BACKTRACK: Cleanup = Cleanup {
        enabled: true,
        fillers: true,
        backtrack: true,
        llm: true,
        target: None,
    };

    fn finished(heard: &str, vocabulary: Option<&VocabularyMatcher>) -> String {
        Rewrites::new()
            .finish(
                Transcript::new(heard).unwrap(),
                CorrectionSettings {
                    cleanup: &Cleanup::default(),
                    vocabulary,
                    writing: Writing::Commands,
                    language: &Language::ENGLISH,
                },
                &CancelToken::never(),
            )
            .unwrap()
            .transcript
            .into_text()
    }

    #[test]
    fn kept_words_join_with_spaces_only_in_scripts_that_use_them() {
        let words =
            ["今日は。", "noise", "明日", "も", "hello", "noise", "world"].map(|word| (word, 0..0));

        let text = |kept| KeptText::from_words(&words, kept).into_text();

        assert_eq!(text(&[0, 2, 3]), "今日は。明日も");
        assert_eq!(text(&[4, 6]), "hello world");
    }

    fn cleaned(rewrites: &Rewrites, heard: &str, cleanup: &Cleanup) -> String {
        rewrites
            .finish(
                Transcript::new(heard).unwrap(),
                CorrectionSettings {
                    cleanup,
                    vocabulary: None,
                    writing: Writing::Commands,
                    language: &Language::ENGLISH,
                },
                &CancelToken::never(),
            )
            .unwrap()
            .transcript
            .into_text()
    }

    fn admitted(endpoint: &str) -> Cleanup {
        use crate::dictation::{DictationRequest, DictationSettings, StopMode};
        let settings = aria_settings::Settings {
            cleanup_enabled: true,
            cleanup_llm_model: Some("local".to_owned()),
            provider_endpoint: Some(aria_settings::LocalProvider::new(endpoint).unwrap()),
            ..aria_settings::Settings::default()
        };
        DictationSettings::resolve(settings, DictationRequest::new(StopMode::OnSilence), None)
            .cleanup
    }

    #[test]
    fn a_press_cleans_up_on_the_server_it_was_admitted_with() {
        use crate::dictation::llm::tests::{completion, read_request, respond, serve};
        let answering = |text: &'static str| {
            serve(move |mut stream| {
                read_request(&mut stream);
                let body = completion(&format!(r#"{{"text":"{text}"}}"#));
                respond(&mut stream, &body.to_string());
            })
        };
        let (first, first_server) = answering("Meet Alice at 3.");
        let (second, second_server) = answering("Meet Alice at 3!");
        let home = tempfile::tempdir().unwrap();
        let rewrites = Rewrites::from_home(home.path());
        let earlier = admitted(&first);
        let later = admitted(&second);

        let heard = "meet alice at 3";
        assert_eq!(cleaned(&rewrites, heard, &later), "Meet Alice at 3!");
        assert_eq!(cleaned(&rewrites, heard, &earlier), "Meet Alice at 3.");
        first_server.join().unwrap();
        second_server.join().unwrap();
    }

    #[test]
    fn presses_never_stack_warm_ups_even_across_a_change_of_server() {
        use std::net::TcpListener;
        use std::time::{Duration, Instant};
        let silent = || {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().unwrap()
            );
            listener.set_nonblocking(true).unwrap();
            (endpoint, listener)
        };
        let (first, first_listener) = silent();
        let (second, _second_listener) = silent();
        let home = tempfile::tempdir().unwrap();
        let rewrites = Rewrites::from_home(home.path());

        rewrites.prepare(&admitted(&first));
        rewrites.prepare(&admitted(&second));
        rewrites.prepare(&admitted(&first));

        let waited = Instant::now() + Duration::from_secs(5);
        let first_warm_up = loop {
            match first_listener.accept() {
                Ok((stream, _)) => break stream,
                Err(_) if Instant::now() < waited => std::thread::sleep(Duration::from_millis(10)),
                Err(error) => panic!("no warm-up reached the first server: {error}"),
            }
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            first_listener.accept().is_err(),
            "a second warm-up reached the first server"
        );
        drop(first_warm_up);
    }

    #[test]
    fn a_cleanup_prompt_that_cannot_be_read_keeps_the_rule_cleaned_text() {
        let home = tempfile::tempdir().unwrap();
        let prompts = home.path().join(".aria/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(prompts.join("cleanup.md"), [0xff]).unwrap();
        let rewrites = Rewrites::from_home(home.path());

        let provider =
            aria_settings::LocalProvider::new("http://127.0.0.1:1/v1/chat/completions").unwrap();
        let cleanup = Cleanup {
            enabled: true,
            fillers: true,
            backtrack: false,
            llm: true,
            target: Some(LlmCleanupTarget::new(provider, "local").unwrap()),
        };
        assert_eq!(
            cleaned(&rewrites, "um meet alice at 3", &cleanup),
            "meet alice at 3"
        );
    }

    #[test]
    fn a_transcript_joins_spoken_symbols_without_a_vocabulary() {
        assert_eq!(finished("call user underscore id.", None), "call user_id.");
    }

    #[test]
    fn a_learned_root_dot_also_closes_its_sentence() {
        let rules = aria_kit::transcription::layer::vocabulary::PersonalRules::new(
            vec!["example.org.".into()],
            vec![
                ("endpoint".into(), "example.org.".into()),
                ("address.".into(), "example.org.".into()),
            ],
        );
        let vocabulary = VocabularyMatcher::compile(&[], rules).unwrap();
        assert_eq!(
            finished(
                "Use endpoint. Visit address. Visit endpoint.",
                Some(&vocabulary)
            ),
            "Use example.org. Visit example.org. Visit example.org."
        );
    }

    #[test]
    fn a_transcript_joins_a_hyphen_after_its_vocabulary() {
        let vocabulary = VocabularyMatcher::new(["aria-stt"]).unwrap();
        assert_eq!(
            finished("aria dash stt hyphen test", Some(&vocabulary)),
            "aria-stt-test"
        );
    }
    /// Each choice comes with each press, and the gate decides for all of
    /// them, a model configured at startup included.
    #[test]
    fn each_press_follows_the_cleanup_it_was_admitted_with() {
        fn finish<L: Layer>(
            rewrites: &Rewrites<L>,
            enabled: bool,
            fillers: bool,
            backtrack: bool,
            llm: bool,
        ) -> String {
            rewrites
                .finish(
                    Transcript::new("um meet at 2 actually 3").unwrap(),
                    CorrectionSettings {
                        cleanup: &Cleanup {
                            enabled,
                            fillers,
                            backtrack,
                            llm,
                            target: None,
                        },
                        vocabulary: None,
                        writing: Writing::Commands,
                        language: &Language::ENGLISH,
                    },
                    &CancelToken::never(),
                )
                .unwrap()
                .transcript
                .into_text()
        }
        let rules = Rewrites::new().with(());
        for (enabled, fillers, backtrack, expected) in [
            (false, true, true, "um meet at 2 actually 3"),
            (true, false, false, "um meet at 2 actually 3"),
            (true, true, false, "meet at 2 actually 3"),
            (true, false, true, "um meet at 3"),
            (true, true, true, "meet at 3"),
        ] {
            assert_eq!(
                finish(&rules, enabled, fillers, backtrack, true),
                expected,
                "enabled {enabled}, fillers {fillers}, backtrack {backtrack}"
            );
        }

        let model = Rewrites::new().with(FinalLayer(|text: &mut String, _: &CancelToken| {
            *text = "from the model".to_owned();
            Ok(())
        }));
        assert_eq!(
            finish(&model, false, true, true, true),
            "um meet at 2 actually 3"
        );
        assert_eq!(finish(&model, true, true, true, false), "meet at 3");
        assert_eq!(finish(&model, true, false, false, true), "from the model");
    }

    #[test]
    fn the_model_keeps_an_apart_opening_only_while_it_keeps_the_symbol() {
        let finish = |model: fn(&mut String)| {
            Rewrites::new()
                .with(FinalLayer(move |text: &mut String, _: &CancelToken| {
                    model(text);
                    Ok(())
                }))
                .finish(
                    Transcript::new("dot env file").unwrap(),
                    CorrectionSettings {
                        cleanup: &Cleanup {
                            enabled: true,
                            fillers: false,
                            backtrack: false,
                            llm: true,
                            target: None,
                        },
                        vocabulary: None,
                        writing: Writing::Commands,
                        language: &Language::ENGLISH,
                    },
                    &CancelToken::never(),
                )
                .unwrap()
                .attachment
        };

        assert_eq!(finish(|text| text.push('.')), Attachment::Spaced);
        assert_eq!(
            finish(|text| *text = ".env, then restart the app".to_owned()),
            Attachment::Spaced
        );
        assert_eq!(
            finish(|text| *text = ", then the env file".to_owned()),
            Attachment::Auto
        );
    }

    #[test]
    fn backtracking_is_local_to_each_completed_transcript() {
        let rewrites = Rewrites::new();
        for text in ["meet at 2", "actually 3", "scratch", "that to Sara"] {
            assert_eq!(
                rewrites
                    .finish(
                        Transcript::new(text).unwrap(),
                        CorrectionSettings {
                            cleanup: &BACKTRACK,
                            vocabulary: None,
                            writing: Writing::Commands,
                            language: &Language::ENGLISH,
                        },
                        &CancelToken::never()
                    )
                    .unwrap()
                    .transcript
                    .as_str(),
                text
            );
        }
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            rewrites.finish(
                Transcript::new("meet at 2 actually 3").unwrap(),
                CorrectionSettings {
                    cleanup: &BACKTRACK,
                    vocabulary: None,
                    writing: Writing::Commands,
                    language: &Language::ENGLISH,
                },
                &cancel
            ),
            Err(TranscriptionError::Cancelled)
        ));
    }

    #[test]
    fn oversized_completion_keeps_text_without_contacting_the_model() {
        let home = tempfile::tempdir().unwrap();
        let cleanup = LlmCleanup::new(
            &aria_settings::LlmCleanupTarget::new(
                aria_settings::LocalProvider::new("http://127.0.0.1:1/v1/chat/completions")
                    .unwrap(),
                "local",
            )
            .unwrap(),
            home.path(),
        )
        .unwrap();
        let rewrites = Rewrites::new().with(Some(cleanup));
        for bytes in [4097, 65537] {
            let prefix = "a".repeat(bytes);
            let text = format!("{prefix} meet at 2 actually 3");
            let transcript = rewrites
                .finish(
                    Transcript::new(&text).unwrap(),
                    CorrectionSettings {
                        cleanup: &BACKTRACK,
                        vocabulary: None,
                        writing: Writing::Commands,
                        language: &Language::ENGLISH,
                    },
                    &CancelToken::never(),
                )
                .unwrap();
            assert_eq!(
                transcript.transcript.as_str(),
                format!("{prefix} meet at 3")
            );
        }
    }

    #[test]
    fn cleaning_drops_hesitations_and_repeats_only_when_on() {
        for (enabled, expected) in [(false, "send the the um report"), (true, "send the report")] {
            let transcript = Rewrites::new()
                .finish(
                    Transcript::new("send the the um report").unwrap(),
                    CorrectionSettings {
                        cleanup: &Cleanup {
                            enabled,
                            fillers: true,
                            backtrack: false,
                            llm: true,
                            target: None,
                        },
                        vocabulary: None,
                        writing: Writing::Commands,
                        language: &Language::ENGLISH,
                    },
                    &CancelToken::never(),
                )
                .unwrap();

            assert_eq!(transcript.transcript.as_str(), expected);
        }
    }

    #[test]
    fn only_english_gets_the_english_cleanups() {
        let heard = "Er sagt, die die kommen um 3, actually 4";
        for (language, expected) in [("de", heard), ("auto", heard), ("en", "Sagt, die kommen 4")] {
            let language: Language = language.parse().unwrap();
            let transcript = Rewrites::new()
                .finish(
                    Transcript::new(heard).unwrap(),
                    CorrectionSettings {
                        cleanup: &BACKTRACK,
                        vocabulary: None,
                        writing: Writing::Commands,
                        language: &language,
                    },
                    &CancelToken::never(),
                )
                .unwrap();
            assert_eq!(transcript.transcript.as_str(), expected, "{language:?}");
        }
    }

    #[test]
    fn a_whole_transcript_of_only_fillers_is_no_speech() {
        let result = Rewrites::new().finish(
            Transcript::new("um").unwrap(),
            CorrectionSettings {
                cleanup: &Cleanup {
                    enabled: true,
                    fillers: true,
                    backtrack: false,
                    llm: true,
                    target: None,
                },
                vocabulary: None,
                writing: Writing::Commands,
                language: &Language::ENGLISH,
            },
            &CancelToken::never(),
        );

        assert!(matches!(result, Err(TranscriptionError::NoSpeech)));
    }
}
