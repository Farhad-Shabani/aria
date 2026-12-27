use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::audio::testing::recorded;
use crate::audio::{Recording, RecordingReader, RecordingWriter};
use crate::transcription::{
    Cadence, ChunkStream, Emitted, Hypothesis, Language, Operation, Recognizer, Session, Stream,
    TimedWord, Transcription,
};

struct Scripted(Mutex<VecDeque<Hypothesis>>);

impl Scripted {
    fn new(answers: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self(Mutex::new(
            answers.into_iter().map(Hypothesis::new).collect(),
        ))
    }
}

impl Recognizer for Scripted {
    fn validate_language(&self, _: &Language, _: &CancelToken) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn recognize_with(
        &self,
        _: &[f32],
        _: &Language,
        _: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        Ok(self
            .0
            .lock()
            .expect("script lock")
            .pop_front()
            .expect("script covers decodes"))
    }
}

fn first_stride<T: Recognizer, L: Layer>(
    operation: &mut Operation<'_, T, L>,
    recording: &mut RecordingReader,
    capture: &mut RecordingWriter,
) -> Option<TranscriptUpdate> {
    capture.push(&[0.5; 1600]);
    operation.next_update(recording).unwrap()
}

fn last_stride(recording: &mut RecordingReader, mut capture: RecordingWriter) {
    capture.push(&[0.5; 1600]);
    capture.finish();
    recording.fill().unwrap();
}

struct Replace(&'static str, &'static str);

impl Layer for Replace {
    fn apply(&self, text: &mut String, _: &CancelToken) -> Result<(), TranscriptionError> {
        *text = text.replace(self.0, self.1);
        Ok(())
    }
}

#[test]
fn layers_apply_in_declaration_order() {
    let mut recording = recorded(&[1, 2]);
    let transcription = Transcription::complete(Scripted::new(["one"]))
        .with(Replace("one", "two"))
        .with(Replace("two", "three"));

    assert_eq!(
        transcription
            .transcribe(&mut recording, &Language::ENGLISH)
            .unwrap()
            .as_str(),
        "three"
    );
}

#[test]
fn a_language_list_matches_base_codes_and_exact_regions_per_operation() {
    let cases = [
        ("en", "two"),
        ("en-GB", "two"),
        ("de-AT", "two"),
        ("de-DE", "three"),
        ("de-DE-1996", "two"),
        ("fr-ca", "two"),
        ("fr", "one"),
        ("fr-FR", "one"),
        ("eng", "one"),
        ("auto", "one"),
    ];
    let transcription = Transcription::complete(Scripted::new(cases.iter().map(|_| "one")))
        .with(Replace("one", "two").only(["en", "de", "fr-CA"]))
        .with(Replace("two", "three").only(["de-DE"]));
    for (code, expected) in cases {
        let language = code.parse().unwrap();
        let transcript = transcription
            .transcribe(&mut recorded(&[1, 2]), &language)
            .unwrap();
        assert_eq!(transcript.as_str(), expected, "{code}");
    }
}

#[test]
fn a_language_list_narrows_each_layer_in_a_streamed_stack() {
    let stack = Layered::new(
        RemoveHesitations,
        Replace("one", "two").only(["auto", "de", "nl"]),
    );
    let transcription = Transcription::agreement(
        Cadence::from_millis(100, 20_000),
        Scripted::new(["um one"; 4]),
    )
    .with(stack.only(["en", "de", "auto"]));
    for (code, expected) in [
        ("en", "one"),
        ("de", "um two"),
        ("auto", "um two"),
        ("nl", "um one"),
    ] {
        let language = code.parse().unwrap();
        let recording = recorded(&[1; 1600]);
        let mut session = Session::over(&transcription, &language, recording).unwrap();
        assert_eq!(
            session.next_finalized().unwrap().unwrap().as_str(),
            expected,
            "{code}"
        );
        assert_eq!(session.finish().unwrap().as_str(), expected, "{code}");
    }
}

#[test]
fn a_language_list_cannot_enable_unsupported_languages() {
    let transcription = Transcription::complete(Scripted::new(["um eins"; 2]))
        .with(RemoveHesitations.only(["de"]))
        .with(Replace("eins", "zwei").only([]));
    for language in [Language::ENGLISH, "de".parse().unwrap()] {
        let transcript = transcription
            .transcribe(&mut recorded(&[1, 2]), &language)
            .unwrap();
        assert_eq!(transcript.as_str(), "um eins");
    }
}

#[test]
fn applying_a_restricted_layer_without_a_language_requires_auto() {
    let mut text = "one".to_owned();
    let cancel = CancelToken::never();
    Replace("one", "two")
        .only(["en"])
        .apply(&mut text, &cancel)
        .unwrap();
    Replace("one", "three")
        .only(["auto"])
        .apply(&mut text, &cancel)
        .unwrap();
    assert_eq!(text, "three");
}

#[test]
fn an_absent_layer_leaves_the_text_raw() {
    for enabled in [false, true] {
        let mut recording = recorded(&[1, 2]);
        let transcription = Transcription::complete(Scripted::new(["Um, hello."]))
            .with(enabled.then_some(RemoveHesitations));
        assert_eq!(
            transcription
                .transcribe(&mut recording, &Language::ENGLISH)
                .unwrap()
                .as_str(),
            if enabled { "Hello." } else { "Um, hello." }
        );
    }
}

#[test]
fn large_raw_segments_pass_through_layers_within_the_growth_bound() {
    let text = "x".repeat(MAX_GROWTH_BYTES + 1);
    let vocabulary = VocabularyMatcher::new(["Cargo.toml"]).unwrap();
    let stack = Layered::new(Some(&RemoveHesitations), &vocabulary);
    for language in [
        Language::Automatic,
        "de".parse().unwrap(),
        Language::ENGLISH,
    ] {
        let transcription = Transcription::complete(Scripted::new([&text])).with(&stack);
        let mut recording = recorded(&[1, 2]);
        assert_eq!(
            transcription
                .transcribe(&mut recording, &language)
                .unwrap()
                .as_str(),
            text
        );
    }
}

#[test]
fn direct_application_bounds_growth_for_active_layers_only() {
    let german = "de".parse().unwrap();
    let cancel = CancelToken::never();
    let mut text = "x".to_owned();
    let restricted = Layered::new(
        Some(Append(MAX_GROWTH_BYTES + 1).only(["en"])),
        RemoveHesitations,
    );
    restricted.apply_in(&mut text, &german, &cancel).unwrap();
    assert_eq!(text, "x");
    assert!(matches!(
        restricted.apply_in(&mut text, &Language::ENGLISH, &cancel),
        Err(TranscriptionError::Processing(Error::TooLarge))
    ));
}

#[test]
fn automatic_runs_the_applicable_part_of_a_mixed_stack() {
    let transcription = Transcription::complete(Scripted::new(["um one"]))
        .with(Some(&RemoveHesitations))
        .with(Replace("one", "two"));
    let transcript = transcription
        .transcribe(&mut recorded(&[1, 2]), &Language::Automatic)
        .unwrap();
    assert_eq!(transcript.as_str(), "um two");
}

#[test]
fn complete_and_streaming_sessions_apply_real_layers() {
    let vocabulary = VocabularyMatcher::new(["Cargo.toml"]).unwrap();
    let mut recording = recorded(&[1, 2]);
    let transcription = Transcription::complete(Scripted::new([
        "Um, open cargo dot toml. They had had enough.",
    ]))
    .with(RemoveHesitations)
    .with(&vocabulary);
    assert_eq!(
        transcription
            .transcribe(&mut recording, &Language::ENGLISH)
            .unwrap()
            .as_str(),
        "Open Cargo.toml. They had had enough."
    );

    let recording = recorded(&[1; 1600]);
    let transcription = Transcription::agreement(
        Cadence::from_millis(100, 20_000),
        Scripted::new(["Um, open cargo dot toml."]),
    )
    .with(RemoveHesitations)
    .with(vocabulary);
    let mut session = Session::over(&transcription, &Language::ENGLISH, recording).unwrap();
    let segment = session.next_finalized().unwrap().unwrap();
    assert_eq!(segment.as_str(), "Open Cargo.toml.");
    assert!(session.next_finalized().unwrap().is_none());
    assert_eq!(session.finish().unwrap().as_str(), segment.as_str());
}

struct NativeScripted;

impl Recognizer for NativeScripted {
    fn validate_language(&self, _: &Language, _: &CancelToken) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn recognize_with(
        &self,
        _: &[f32],
        _: &Language,
        _: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        panic!("native transcription must use the chunk stream")
    }

    fn open_stream(
        &self,
        _: &Language,
        _: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        Ok(Some(Box::new(ScriptedStream(VecDeque::from([
            ("um car", false),
            ("go dot toml done", true),
            ("uh", false),
        ])))))
    }
}

struct ScriptedStream(VecDeque<(&'static str, bool)>);

impl ChunkStream for ScriptedStream {
    fn chunk_samples(&self) -> usize {
        1600
    }

    fn feed(&mut self, chunk: &[f32]) -> Result<Emitted, TranscriptionError> {
        assert_eq!(chunk.len(), self.chunk_samples());
        let (text, joins_previous) = self.0.pop_front().expect("script covers chunks and flush");
        Ok(Emitted {
            words: Hypothesis::new(text),
            joins_previous,
        })
    }
}

#[test]
fn native_layers_process_joined_words_and_flush_with_independent_opt_outs() {
    for (hesitations, vocabulary, expected) in [
        (false, false, vec!["um", "cargo dot toml", "done uh"]),
        (true, false, vec!["cargo dot toml", "done"]),
        (false, true, vec!["um", "Cargo.toml", "done uh"]),
        (true, true, vec!["Cargo.toml", "done"]),
    ] {
        for drain_tail in [false, true] {
            let mut recording = recorded(&[1; 3200]);
            let transcription = Transcription::stream(Stream::Native, NativeScripted)
                .with(hesitations.then_some(RemoveHesitations))
                .with(vocabulary.then(|| VocabularyMatcher::new(["Cargo.toml"]).unwrap()));
            let mut operation = transcription.start(&Language::ENGLISH).unwrap();
            for text in expected
                .iter()
                .take(if drain_tail { expected.len() } else { 1 })
            {
                let segment = operation.next_finalized(&mut recording).unwrap().unwrap();
                assert_eq!(segment.as_str(), *text);
                recording.release_before(operation.retained_from());
            }
            if drain_tail {
                assert!(operation.next_finalized(&mut recording).unwrap().is_none());
                assert_eq!(operation.completed().unwrap().as_str(), expected.join(" "));
            }
            assert_eq!(
                operation.finish(&mut recording).unwrap().as_str(),
                expected.join(" ")
            );
        }
    }
}

#[test]
fn vocabulary_does_not_rewrite_across_finalized_segments() {
    let (mut recording, mut capture) = Recording::open();
    let transcription = Transcription::agreement(
        Cadence::from_millis(100, 20_000),
        Scripted::new(["cargo", "cargo dot toml"]),
    )
    .with(VocabularyMatcher::new(["Cargo.toml"]).unwrap());
    let mut operation = transcription.start(&Language::ENGLISH).unwrap();
    first_stride(&mut operation, &mut recording, &mut capture);
    last_stride(&mut recording, capture);
    let first = operation.next_finalized(&mut recording).unwrap().unwrap();
    let tail = operation.next_finalized(&mut recording).unwrap().unwrap();
    assert_eq!(first.as_str(), "cargo");
    assert_eq!(tail.as_str(), "dot toml");
    assert_eq!(
        operation.finish(&mut recording).unwrap().as_str(),
        "cargo dot toml"
    );
}

#[test]
fn removing_every_word_finishes_without_redecoding() {
    let mut recording = recorded(&[1, 2]);
    let transcription =
        Transcription::complete(Scripted::new(["Um, uh, hmm."])).with(RemoveHesitations);
    let mut operation = transcription.start(&Language::ENGLISH).unwrap();
    assert!(operation.next_finalized(&mut recording).unwrap().is_none());
    assert!(operation.completed().is_none());
    assert!(matches!(
        operation.finish(&mut recording),
        Err(TranscriptionError::NoSpeech)
    ));
}

#[test]
fn a_suppressed_streaming_segment_does_not_end_the_stream() {
    let (mut recording, mut capture) = Recording::open();
    let transcription = Transcription::agreement(
        Cadence::from_millis(100, 20_000),
        Scripted::new(["um", "um hello"]),
    )
    .with(RemoveHesitations);
    let mut operation = transcription.start(&Language::ENGLISH).unwrap();
    assert!(matches!(
        first_stride(&mut operation, &mut recording, &mut capture),
        Some(TranscriptUpdate::Provisional { text, .. }) if text == "um"
    ));
    last_stride(&mut recording, capture);
    assert_eq!(
        operation
            .next_finalized(&mut recording)
            .unwrap()
            .unwrap()
            .as_str(),
        "hello"
    );
    assert_eq!(operation.completed().unwrap().as_str(), "hello");
    assert!(operation.next_finalized(&mut recording).unwrap().is_none());
}

#[test]
fn completion_without_a_final_segment_keeps_processed_text() {
    let (mut recording, mut capture) = Recording::open();
    let transcription = Transcription::agreement(
        Cadence::from_millis(100, 20_000),
        Scripted::new(["um hello", "um hello", "um hello"]),
    )
    .with(RemoveHesitations);
    let mut operation = transcription.start(&Language::ENGLISH).unwrap();
    capture.push(&[0.5; 1600]);
    operation.next_update(&mut recording).unwrap();
    capture.push(&[0.5; 1600]);
    assert_eq!(
        operation
            .next_finalized(&mut recording)
            .unwrap()
            .unwrap()
            .as_str(),
        "hello"
    );
    capture.finish();
    assert_eq!(operation.finish(&mut recording).unwrap().as_str(), "hello");
}

struct CountPreparations(AtomicUsize);

impl Layer for CountPreparations {
    fn apply(&self, _: &mut String, _: &CancelToken) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn prepare(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn preparing_a_stack_prepares_every_layer_in_it() {
    let inner = CountPreparations(AtomicUsize::new(0));
    let outer = CountPreparations(AtomicUsize::new(0));
    let absent: Option<CountPreparations> = None;
    Layered::new(Layered::new(&inner, absent), Some(&outer).only(["en"])).prepare();
    assert_eq!(inner.0.load(Ordering::Relaxed), 1);
    assert_eq!(outer.0.load(Ordering::Relaxed), 1);
}

struct CountApplications(AtomicUsize);

impl Layer for CountApplications {
    fn apply(&self, text: &mut String, _: &CancelToken) -> Result<(), TranscriptionError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        text.push('!');
        Ok(())
    }
}

#[test]
fn completion_includes_the_processed_tail_without_reapplying_layers() {
    for drain_tail in [false, true] {
        let calls = CountApplications(AtomicUsize::new(0));
        let (mut recording, mut capture) = Recording::open();
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Scripted::new(["alpha beta", "alpha beta gamma"]),
        )
        .with(&calls);
        let mut operation = transcription.start(&Language::ENGLISH).unwrap();
        assert!(matches!(
            first_stride(&mut operation, &mut recording, &mut capture),
            Some(TranscriptUpdate::Provisional { text, .. }) if text == "alpha beta"
        ));
        last_stride(&mut recording, capture);
        let first = operation.next_finalized(&mut recording).unwrap().unwrap();
        assert_eq!(first.as_str(), "alpha beta!");
        assert_eq!(
            operation.completed().unwrap().as_str(),
            "alpha beta! gamma!"
        );
        assert!(!operation.words_settled());
        if drain_tail {
            let tail = operation.next_finalized(&mut recording).unwrap().unwrap();
            assert_eq!(tail.as_str(), "gamma!");
            assert!(operation.words_settled());
            assert_eq!(
                [first.as_str(), tail.as_str()].join(" "),
                operation.completed().unwrap().as_str()
            );
        }
        assert_eq!(
            operation.finish(&mut recording).unwrap().as_str(),
            "alpha beta! gamma!"
        );
        assert_eq!(calls.0.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn processed_segments_keep_their_audio_spans_when_recording_is_released() {
    let timings = vec![
        TimedWord {
            start: 0.0,
            end: 0.025,
        },
        TimedWord {
            start: 0.025,
            end: 0.05,
        },
        TimedWord {
            start: 0.05,
            end: 0.075,
        },
    ];
    let scripted = Scripted(Mutex::new(VecDeque::from([
        Hypothesis::with_words("um alpha", timings[..2].to_vec()),
        Hypothesis::with_words("um alpha beta", timings),
    ])));
    let (mut recording, mut capture) = Recording::open();
    let transcription = Transcription::agreement(Cadence::from_millis(100, 20_000), scripted)
        .with(RemoveHesitations);
    let mut operation = transcription.start(&Language::ENGLISH).unwrap();
    first_stride(&mut operation, &mut recording, &mut capture);
    last_stride(&mut recording, capture);
    let first = operation.next_finalized(&mut recording).unwrap().unwrap();
    assert_eq!(first.as_str(), "alpha");
    assert_eq!(first.span, Some(0..800));
    let retained = operation.retained_from();
    recording.release_before(retained);
    let tail = operation.next_finalized(&mut recording).unwrap().unwrap();
    assert_eq!(tail.as_str(), "beta");
    assert_eq!(tail.span, Some(800..1200));
    let span = tail.span.unwrap();
    assert!(retained <= span.start);
    assert_eq!(recording.span(span).len(), 400);
}

struct StopOnTail(bool);

impl Layer for StopOnTail {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        if text == "gamma" {
            if self.0 {
                cancel.cancel();
            } else {
                return Err(TranscriptionError::Processing(Error::Failed(Box::new(
                    std::io::Error::other("rejected"),
                ))));
            }
        }
        Ok(())
    }
}

#[test]
fn cancellation_or_failure_in_the_tail_never_exposes_raw_completion() {
    for cancel_on_tail in [false, true] {
        let (mut recording, mut capture) = Recording::open();
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Scripted::new(["alpha beta", "alpha beta gamma"]),
        )
        .with(StopOnTail(cancel_on_tail));
        let cancel = CancelToken::new();
        let mut operation = transcription
            .start_with(&Language::ENGLISH, &cancel)
            .unwrap();
        first_stride(&mut operation, &mut recording, &mut capture);
        last_stride(&mut recording, capture);
        let error = operation.next_finalized(&mut recording).unwrap_err();
        if cancel_on_tail {
            assert!(matches!(error, TranscriptionError::Cancelled));
        } else {
            assert!(matches!(
                error,
                TranscriptionError::Processing(Error::Failed(_))
            ));
        }
        assert!(operation.completed().is_none());
        assert!(operation.finish(&mut recording).is_err());
        assert!(operation.completed().is_none());
    }
}

#[test]
fn vocabulary_layer_rejects_personal_expansion_before_replacing_text() {
    let rules = vocabulary::PersonalRules::new(
        Vec::new(),
        vec![("x".to_owned(), "y".repeat(MAX_GROWTH_BYTES + 2))],
    );
    let vocabulary = VocabularyMatcher::compile(&[], rules).unwrap();
    let mut text = "x".to_owned();
    assert!(matches!(
        vocabulary.apply(&mut text, &CancelToken::never()),
        Err(TranscriptionError::Processing(Error::TooLarge))
    ));
    assert_eq!(text, "x");
}

struct Expand(usize);

impl Layer for Expand {
    fn apply(&self, text: &mut String, _: &CancelToken) -> Result<(), TranscriptionError> {
        *text = "x".repeat(self.0);
        Ok(())
    }
}

struct Append(usize);

impl Layer for Append {
    fn apply(&self, text: &mut String, _: &CancelToken) -> Result<(), TranscriptionError> {
        text.extend(std::iter::repeat_n('x', self.0));
        Ok(())
    }
}

#[test]
fn growth_bounds_cover_each_layer_and_the_whole_stack() {
    for (input_bytes, output_bytes, allowed) in [
        (MAX_GROWTH_BYTES + 1, MAX_GROWTH_BYTES + 1, true),
        (MAX_GROWTH_BYTES + 1, 1, true),
        (1, MAX_GROWTH_BYTES + 1, true),
        (1, MAX_GROWTH_BYTES + 2, false),
        (MAX_GROWTH_BYTES + 1, 2 * MAX_GROWTH_BYTES + 1, true),
        (MAX_GROWTH_BYTES + 1, 2 * MAX_GROWTH_BYTES + 2, false),
    ] {
        let mut recording = recorded(&[1, 2]);
        let transcription = Transcription::complete(Scripted::new(["x".repeat(input_bytes)]))
            .with(Expand(output_bytes));
        let result = transcription.transcribe(&mut recording, &Language::ENGLISH);
        if allowed {
            assert_eq!(
                result.unwrap().as_str().len(),
                output_bytes,
                "({input_bytes}, {output_bytes})"
            );
        } else {
            assert!(
                matches!(result, Err(TranscriptionError::Processing(Error::TooLarge))),
                "({input_bytes}, {output_bytes})"
            );
        }
    }

    let half_plus = MAX_GROWTH_BYTES / 2 + 1;
    let stacked = Transcription::complete(Scripted::new(["a"]))
        .with(Append(half_plus))
        .with(Append(half_plus));
    assert!(matches!(
        stacked.transcribe(&mut recorded(&[1, 2]), &Language::ENGLISH),
        Err(TranscriptionError::Processing(Error::TooLarge))
    ));

    let cancel = CancelToken::never();
    let direct = Layered::new(Append(half_plus), Append(half_plus));
    let mut text = "a".to_owned();
    assert!(matches!(
        direct.apply(&mut text, &cancel),
        Err(TranscriptionError::Processing(Error::TooLarge))
    ));
    let mut text = "a".to_owned();
    assert!(matches!(
        direct.apply_in(&mut text, &Language::ENGLISH, &cancel),
        Err(TranscriptionError::Processing(Error::TooLarge))
    ));
}

#[test]
fn a_session_accumulates_past_the_segment_bound() {
    let (mut recording, mut capture) = Recording::open();
    let transcription = Transcription::agreement(
        Cadence::from_millis(100, 20_000),
        Scripted::new(["alpha", "alpha beta"]),
    )
    .with(Expand(MAX_GROWTH_BYTES / 2));
    let mut operation = transcription.start(&Language::ENGLISH).unwrap();
    first_stride(&mut operation, &mut recording, &mut capture);
    last_stride(&mut recording, capture);
    while operation.next_finalized(&mut recording).unwrap().is_some() {}
    assert_eq!(
        operation.completed().unwrap().as_str().len(),
        MAX_GROWTH_BYTES + 1
    );
}
