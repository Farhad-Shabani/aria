use std::sync::{Arc, Mutex};

use super::*;

fn streamed<T>(recognizer: T) -> Transcription<T, Streaming> {
    Transcription::agreement(Cadence::from_millis(100, 2_000), recognizer)
}

/// A test recognizer. It names a word for each level it knows when that
/// level's first run ends inside the window, timed where the run sits.
/// It keeps every window it hears.
#[derive(Default)]
struct Levels(Mutex<Vec<Vec<f32>>>);

const SAID: [(f32, &str); 3] = [(0.5, "one"), (0.2, "ghost"), (0.6, "two")];

/// Whether `sample` equals `level`, within what a 16-bit WAV keeps.
fn is_level(sample: f32, level: f32) -> bool {
    (sample - level).abs() < 0.001
}

impl Levels {
    fn heard_noise(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .any(|window| window.iter().any(|&sample| is_level(sample, 0.2)))
    }
}

impl Recognizer for Levels {
    fn validate_language(
        &self,
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        self.0.lock().unwrap().push(samples.to_vec());
        let mut words = Vec::new();
        let mut timings = Vec::new();
        for (level, word) in SAID {
            let Some(start) = samples.iter().position(|&sample| is_level(sample, level)) else {
                continue;
            };
            let length = samples[start..]
                .iter()
                .take_while(|&&sample| is_level(sample, level))
                .count();
            // Only a run that ends inside the window.
            if start + length < samples.len() {
                words.push(word);
                let seconds = |at: usize| at as f32 / 16_000.0;
                timings.push(TimedWord {
                    start: seconds(start),
                    end: seconds(start + length),
                });
            }
        }
        Ok(Hypothesis::with_words(words.join(" "), timings))
    }
}

fn speech_noise_speech() -> RecordingReader {
    RecordingReader::from_samples(&speech_noise_speech_audio())
}

fn speech_noise_speech_audio() -> Vec<f32> {
    let mut samples = vec![0.0; 1_600];
    samples.extend([0.5; 4_800]);
    samples.extend([0.0; 1_600]);
    samples.extend([0.2; 16_000]);
    samples.extend([0.0; 1_600]);
    samples.extend([0.6; 4_800]);
    samples.extend([0.0; 8_000]);
    samples
}

/// Where the first word's speech, and the silence after it, end.
const FIRST_ENDS: u64 = 8_000;
const SECOND_STARTS: u64 = 25_600;

/// The finalized texts, provisional ones in parentheses, and a `|`
/// where a pull stopped at the horizon, until the operation ends or
/// stops at one.
fn pulled_within<T: Recognizer, L: Layer>(
    operation: &mut Operation<'_, T, L>,
    recording: &mut RecordingReader,
    previews: bool,
    horizon: Horizon,
) -> Vec<String> {
    let mut pulled = Vec::new();
    loop {
        match operation.next_within(recording, previews, horizon).unwrap() {
            Some(Pulled::Update(TranscriptUpdate::Finalized(segment))) => {
                pulled.push(segment.into_text());
            }
            Some(Pulled::Update(TranscriptUpdate::Provisional { text, .. })) => {
                pulled.push(format!("({text})"));
            }
            Some(Pulled::AtHorizon) => {
                pulled.push("|".to_owned());
                return pulled;
            }
            None => return pulled,
        }
    }
}

#[test]
fn a_pull_ending_at_a_horizon_sends_out_its_words_and_reads_nothing_past_it() {
    let recognizer = Arc::new(Levels::default());
    let transcription = streamed(Arc::clone(&recognizer));
    let mut recording = speech_noise_speech();
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let first = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::EndsAt(FIRST_ENDS),
    );
    assert!(
        operation
            .skip_before(&mut recording, SECOND_STARTS)
            .unwrap()
    );
    let second = pulled_within(&mut operation, &mut recording, false, Horizon::Unbounded);
    let transcript = operation.finish(&mut recording).unwrap();

    assert_eq!(first, ["one", "|"]);
    assert_eq!(second, ["two"]);
    assert_eq!(transcript.as_str(), "one two");
    assert!(!recognizer.heard_noise());
}

/// Names "ghost" in the first window whose noise ends inside it, and
/// nothing in any later one.
#[derive(Default)]
struct OnceInNoise(Mutex<bool>);

impl Recognizer for OnceInNoise {
    fn validate_language(
        &self,
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        let whole = samples
            .iter()
            .rposition(|&sample| sample > 0.1)
            .is_some_and(|last| last + 1 < samples.len());
        let mut named = self.0.lock().unwrap();
        if !whole || *named {
            return Ok(Hypothesis::new(""));
        }
        *named = true;
        Ok(Hypothesis::with_words(
            "ghost",
            vec![TimedWord {
                start: 0.1,
                end: 0.2,
            }],
        ))
    }
}

/// `samples` replayed in lockstep, so each decode hears the same audio
/// however fast the test runs.
fn replayed_in_lockstep(samples: Vec<f32>) -> (tempfile::TempDir, RecordingReader) {
    use crate::audio::AudioCapture as _;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replayed.wav");
    crate::audio::write_wav(&path, &crate::audio::Clip::new(16_000, samples).unwrap()).unwrap();
    let recording = crate::audio::WavReplayCapture::new(
        std::time::Duration::from_secs(10),
        &path,
        crate::audio::ReplayPace::Lockstep,
    )
    .unwrap()
    .start(
        crate::audio::RecordingMode::UntilStopped,
        crate::audio::Source::Microphone(crate::audio::Inputs::Local),
        crate::audio::StopSignal::never(),
    )
    .unwrap();
    (directory, recording)
}

#[test]
fn words_a_later_decode_left_out_stay_out_where_the_speech_ends() {
    let transcription = streamed(OnceInNoise::default());
    let mut samples = vec![0.0; 1_600];
    samples.extend([0.2; 1_600]);
    samples.extend([0.0; 16_000]);
    let (_directory, mut recording) = replayed_in_lockstep(samples);
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let pulled = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::EndsAt(9_600),
    );

    assert_eq!(pulled, ["|"]);
}

#[test]
fn a_word_held_past_a_possible_end_goes_out_where_the_speech_ends() {
    let transcription = streamed(Levels::default());
    let mut samples = vec![0.0; 1_600];
    samples.extend([0.5; 4_800]);
    samples.extend([0.0; 16_000]);
    samples.extend([0.6; 4_800]);
    samples.extend([0.0; 24_000]);
    let (_directory, mut recording) = replayed_in_lockstep(samples);
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let undecided = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::MayEndAt(17_600),
    );
    let ended = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::EndsAt(38_400),
    );

    assert_eq!(undecided, ["one", "|"]);
    assert_eq!(ended, ["two", "|"]);
}

#[test]
fn an_unbounded_pull_after_the_speech_ended_reads_on() {
    let transcription = streamed(Levels::default());
    let mut recording = speech_noise_speech();
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let first = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::EndsAt(FIRST_ENDS),
    );
    let rest = pulled_within(&mut operation, &mut recording, false, Horizon::Unbounded);

    assert_eq!(first, ["one", "|"]);
    assert!(!rest.contains(&"|".to_owned()), "{rest:?}");
    assert!(rest.iter().any(|text| text.contains("two")), "{rest:?}");
}

#[test]
fn a_bounded_pull_after_the_speech_ended_reads_on() {
    let transcription = streamed(Levels::default());
    let mut recording = speech_noise_speech();
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::EndsAt(FIRST_ENDS),
    );
    let again = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::EndsAt(FIRST_ENDS),
    );
    let on = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::Before(40_000),
    );

    assert_eq!(again, ["|"]);
    assert!(on.iter().any(|text| text.contains("two")), "{on:?}");
}

#[test]
fn a_pull_that_may_end_reads_on_but_holds_the_words_past_its_end() {
    let recognizer = Arc::new(Levels::default());
    let transcription = streamed(Arc::clone(&recognizer));
    let mut recording = speech_noise_speech();
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let undecided = pulled_within(
        &mut operation,
        &mut recording,
        true,
        Horizon::MayEndAt(FIRST_ENDS),
    );
    let ended = pulled_within(
        &mut operation,
        &mut recording,
        true,
        Horizon::EndsAt(FIRST_ENDS),
    );

    assert!(recognizer.heard_noise());
    let typed: Vec<_> = undecided
        .iter()
        .filter(|text| !text.starts_with('('))
        .collect();
    assert_eq!(typed, ["one", "|"]);
    assert!(
        undecided.iter().all(|text| !text.contains("ghost")),
        "{undecided:?}"
    );
    assert_eq!(ended, ["()", "|"]);
}

#[test]
fn words_held_past_a_possible_end_go_out_once_the_speech_goes_on() {
    let transcription = streamed(Levels::default());
    let mut recording = speech_noise_speech();
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::MayEndAt(FIRST_ENDS),
    );
    pulled_within(&mut operation, &mut recording, false, Horizon::Unbounded);
    let transcript = operation.finish(&mut recording).unwrap();

    assert_eq!(transcript.as_str(), "one ghost two");
}

#[test]
fn a_pull_that_may_end_hands_back_before_reading_into_the_next_speech() {
    let recognizer = Arc::new(Levels::default());
    let transcription = streamed(Arc::clone(&recognizer));
    // Paced as capture is, so no decode catches up past the end at once.
    let (_directory, mut recording) = replayed_in_lockstep(speech_noise_speech_audio());
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let pulled = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::MayEndAt(FIRST_ENDS),
    );

    assert_eq!(pulled, ["one", "|"]);
    let heard_next_speech = recognizer
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|window| window.iter().any(|&sample| is_level(sample, 0.6)));
    assert!(!heard_next_speech, "decoded on past a possible end");
}

#[test]
fn a_pull_ending_at_a_horizon_clears_the_preview_after_its_words() {
    let transcription = streamed(Levels::default());
    let mut recording = speech_noise_speech();
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let pulled = pulled_within(
        &mut operation,
        &mut recording,
        true,
        Horizon::EndsAt(FIRST_ENDS),
    );

    let after_words = pulled.iter().skip_while(|text| *text != "one").skip(1);
    assert_eq!(after_words.collect::<Vec<_>>(), ["()", "|"]);
}

#[test]
fn a_skip_counts_as_read() {
    let transcription = streamed(Levels::default());
    let (mut recording, pace) = crate::audio::testing::paced(vec![vec![0; 8_000]; 2]);
    let mut operation = transcription.start(&Language::Automatic).unwrap();
    pace.advance();

    assert!(operation.skip_before(&mut recording, 12_000).unwrap());

    assert_eq!(operation.read_to(), 16_000);
}

#[test]
fn a_pull_before_a_horizon_reads_no_audio_past_it() {
    let recognizer = Arc::new(Levels::default());
    let transcription = streamed(Arc::clone(&recognizer));
    // Paced as capture is, so no decode catches up past the end at once.
    let (_directory, mut recording) = replayed_in_lockstep(speech_noise_speech_audio());
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    let pulled = pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::Before(FIRST_ENDS),
    );

    assert_eq!(pulled.last().map(String::as_str), Some("|"));
    let windows = recognizer.0.lock().unwrap();
    assert!(!windows.is_empty());
    assert!(
        windows
            .iter()
            .all(|window| window.len() as u64 <= FIRST_ENDS)
    );
}

#[test]
fn an_agreement_stream_refuses_a_skip_while_its_words_wait() {
    let transcription = streamed(Levels::default());
    let mut recording = speech_noise_speech();
    let mut operation = transcription.start(&Language::Automatic).unwrap();

    pulled_within(
        &mut operation,
        &mut recording,
        false,
        Horizon::Before(FIRST_ENDS),
    );

    assert!(
        !operation
            .skip_before(&mut recording, SECOND_STARTS)
            .unwrap()
    );
}
