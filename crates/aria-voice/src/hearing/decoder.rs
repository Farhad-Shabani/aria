//! The decoder on a thread of its own, posting each update to the board as
//! it comes so the caller's thread can decide on it whenever anything moves.
//!
//! When a walk hears the recording, a stream decoded by agreement hears only
//! its utterances: a recognizer handed audio that holds no speech names words
//! in it. The stream skips what comes before speech and the long gaps between
//! utterances, and ends each utterance where the silence that closes it does.
//! A native stream skips only what comes before the first speech. A local
//! whole-recording decode keeps short openings and skips leading silence of at
//! least `SKIPPED_GAP`; a server decode skips nothing.

use std::sync::Arc;
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Duration;

use aria_kit::audio::{RecordingReader, canonical_samples};
use aria_kit::transcription::{
    HeardUpdate, Horizon, Pulled, next_heard_update, next_heard_update_within,
};
use aria_kit::voice_activity::SpeechMap;

use super::board::{Board, Decoded, Ending};
use super::{LeadingSilence, Phrase, SKIPPED_GAP, phrases, resumptions, start_with_lead_in};
use crate::stt::{Operation, Recognizer, Transcript, TranscriptionError};

/// How much silence the decoder lets go of at a time while it waits for
/// speech, so a long quiet start is not kept.
const SILENCE_HELD: u64 = canonical_samples(Duration::from_secs(1));

pub(super) struct DecodeThread<'scope> {
    board: Arc<Board>,
    worker: Option<ScopedJoinHandle<'scope, Result<Transcript, TranscriptionError>>>,
}

impl<'scope> DecodeThread<'scope> {
    /// Decodes `recording` to its end. Every update goes on `board`, and the
    /// decoder's end follows the last, however the decoder ends.
    ///
    /// With `lead_in`, a walk hears the recording, and a stream that skips
    /// silence starts that many samples before the speech after it. Without
    /// it, the decoder reads the whole recording.
    pub(super) fn spawn<'env, T: Recognizer>(
        scope: &'scope Scope<'scope, 'env>,
        mut operation: Operation<'scope, T>,
        recording: &'scope mut RecordingReader,
        previews: bool,
        lead_in: Option<u64>,
        leading: LeadingSilence,
        board: Arc<Board>,
    ) -> std::io::Result<Self> {
        let worker = std::thread::Builder::new()
            .name("aria-hearing-decoder".into())
            .spawn_scoped(scope, {
                let board = Arc::clone(&board);
                // A new thread starts outside the press's span.
                let press = tracing::Span::current();
                move || {
                    let _press = press.entered();
                    let _done = Done(&board);
                    decode(
                        &mut operation,
                        recording,
                        previews,
                        lead_in,
                        leading,
                        &board,
                    )
                }
            })?;
        Ok(Self {
            board,
            worker: Some(worker),
        })
    }

    /// Joins the decoder. `None` when it panicked.
    pub(super) fn finish(mut self) -> Option<Result<Transcript, TranscriptionError>> {
        let worker = self.worker.take().expect("the decoder is joined only once");
        worker.join().ok()
    }
}

/// A decoder dropped unfinished is stopped, then joined.
impl Drop for DecodeThread<'_> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.board.abandon();
            if worker.join().is_err() {
                tracing::error!("the decoder panicked");
            }
        }
    }
}

/// Marks the decoder done however it ends, a panic included.
struct Done<'a>(&'a Board);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.decoder_done();
    }
}

fn decode<T: Recognizer>(
    operation: &mut Operation<'_, T>,
    recording: &mut RecordingReader,
    previews: bool,
    lead_in: Option<u64>,
    leading: LeadingSilence,
    board: &Arc<Board>,
) -> Result<Transcript, TranscriptionError> {
    let Some(lead_in) = lead_in else {
        while let Some(update) = next_heard_update(operation, recording, previews)? {
            post(board, operation, Some(update))?;
        }
        return operation.finish(recording);
    };
    let mut heard_from = recording.held_from();
    if !skip_to_speech(operation, recording, heard_from, lead_in, leading, board)? {
        tracing::info!("no speech detected in the recording; nothing is decoded");
        return Err(TranscriptionError::NoSpeech);
    }
    let scored_through = |speech: &SpeechMap, end| {
        speech.is_broken() || speech.is_finished() || speech.reached() >= end
    };
    loop {
        let mut speech = heard(recording, board);
        if let Some(wait) = board.pause
            && let Some(end) = operation.next_native_chunk_end()
        {
            if !scored_through(&speech, end) {
                wait_for_walk(recording, board, move |speech| scored_through(speech, end))?;
                speech = board.snapshot().speech;
            }
            for at in resumptions(&speech, operation.decoded_to()..end, wait) {
                operation.separate_native_at(at);
            }
        }
        let scored = speech.reached();
        let horizon = horizon(&speech, heard_from);
        operation.set_speech_map(speech);
        match next_heard_update_within(operation, recording, previews, horizon)? {
            Some(Pulled::Update(update)) => {
                // Agreement can run ahead by a frame and a delegated stream
                // has no horizon. A release needs every gap in its source.
                let end = operation.decoded_to();
                if board.pause.is_some()
                    && scored < end
                    && matches!(update, HeardUpdate::Finalized(_))
                {
                    wait_for_walk(recording, board, move |speech| scored_through(speech, end))?;
                }
                post(board, operation, Some(update))?;
            }
            Some(Pulled::AtHorizon) => match horizon {
                Horizon::EndsAt(end) => {
                    heard_from = end;
                    if !skip_to_speech(
                        operation,
                        recording,
                        end,
                        lead_in,
                        LeadingSilence::Skip,
                        board,
                    )? {
                        // No more speech: the rest of the recording is skipped.
                        let rest = recording.held_to();
                        operation.skip_before(recording, rest)?;
                    }
                    post(board, operation, None)?;
                }
                Horizon::Before(_) | Horizon::MayEndAt(_) => {
                    wait_for_walk(recording, board, move |speech| {
                        speech.is_broken() || speech.is_finished() || speech.reached() > scored
                    })?;
                }
                Horizon::Unbounded => {}
            },
            None => break,
        }
    }
    operation.finish(recording)
}

fn post<T: Recognizer>(
    board: &Board,
    operation: &Operation<'_, T>,
    update: Option<HeardUpdate>,
) -> Result<(), TranscriptionError> {
    let decoded = Decoded {
        update,
        decoded_to: operation.decoded_to(),
        pending: operation.has_pending_words(),
        retained_from: operation.retained_from(),
    };
    // An abandoned board means nobody will read another update.
    board
        .push_decoded(decoded)
        .map_err(|_| TranscriptionError::Cancelled)
}

/// How far the operation may read the utterance after `heard_from`:
///
/// - An utterance still open: to the soonest it can end. A stride that ends
///   inside a frame the walk has not scored yet need not wait for more
///   capture.
/// - A closed utterance: to where its closing silence ends. When the next
///   one opens within [`SKIPPED_GAP`], the two join.
/// - A gap not yet that long: through the utterance's end, short of a
///   stride if need be, until the map shows whether the speech went on. A
///   decode past it would hear audio the next utterance may still need.
///
/// A broken map bounds nothing.
fn horizon(speech: &SpeechMap, heard_from: u64) -> Horizon {
    if speech.is_broken() {
        return Horizon::Unbounded;
    }
    match phrases(speech, heard_from).next() {
        Some(Phrase { end: Some(end), .. }) => {
            if !speech.is_finished() && speech.reached() - end < SKIPPED_GAP {
                Horizon::MayEndAt(end)
            } else {
                Horizon::EndsAt(end)
            }
        }
        _ if speech.is_finished() => Horizon::Unbounded,
        Some(_) => Horizon::Before(speech.earliest_end()),
        None => Horizon::Before(speech.reached()),
    }
}

/// Waits for speech after `at` and skips leading silence according to
/// `leading` (`Skip` trims up to `lead_in` before speech; `KeepShort` keeps
/// openings shorter than `SKIPPED_GAP`). Returns `false` when the recording
/// ends without speech.
fn skip_to_speech<T: Recognizer>(
    operation: &mut Operation<'_, T>,
    recording: &mut RecordingReader,
    at: u64,
    lead_in: u64,
    leading: LeadingSilence,
    board: &Arc<Board>,
) -> Result<bool, TranscriptionError> {
    loop {
        recording.wait_until_caught_up();
        // Read before the snapshot: a walk that had ended left its last one.
        let ending = board.walk_ending();
        let speech = board.snapshot().speech;
        if speech.is_broken() {
            operation.skip_before(recording, at)?;
            return Ok(true);
        }
        let opens = speech
            .utterance_after(at)
            .map(|utterance| utterance.start());
        let silent_to = speech.reached();
        let skip_to = match (leading, opens) {
            (LeadingSilence::KeepShort, Some(speech_start))
                if speech_start.saturating_sub(at) < SKIPPED_GAP =>
            {
                None
            }
            (LeadingSilence::KeepShort, None) => silent_to
                .checked_sub(SKIPPED_GAP)
                .filter(|&target| target > at),
            (_, target) => Some(start_with_lead_in(target.unwrap_or(silent_to), lead_in, at)),
        };
        let decode_now = match skip_to {
            Some(start) => !operation.skip_before(recording, start)?,
            None => false,
        };
        if opens.is_some() || decode_now {
            return Ok(true);
        }
        post(board, operation, None)?;
        match ending {
            Some(Ending::Heard) => {
                // The walk heard a failed capture as its end. This reader
                // owns the failure, so it reads to the end to report it.
                recording.fill().map_err(TranscriptionError::Capture)?;
                return Ok(false);
            }
            Some(Ending::Stopped) => return Err(TranscriptionError::Cancelled),
            // A walk that panicked left a broken map, which returned above.
            Some(Ending::Panicked) | None => {}
        }
        wait_for_walk(recording, board, move |speech| {
            speech.is_broken()
                || speech.utterance_after(at).is_some()
                || speech.reached() >= silent_to + SILENCE_HELD
        })?;
    }
}

/// The walk's speech map. Under a lockstep replay, it waits until the walk
/// has heard all the audio written so far. Otherwise it returns the map as
/// far as the walk has got.
fn heard(recording: &RecordingReader, board: &Board) -> Arc<SpeechMap> {
    recording.wait_until_caught_up();
    board.snapshot().speech
}

/// Waits until the walk's speech map holds `until`, or the walk ends. A
/// lockstep replay counts the decoder as caught up meanwhile, so it keeps
/// writing audio for the walk.
fn wait_for_walk(
    recording: &RecordingReader,
    board: &Arc<Board>,
    until: impl Fn(&SpeechMap) -> bool + Copy + Send + Sync + 'static,
) -> Result<(), TranscriptionError> {
    recording
        .wait_elsewhere(
            board.walk_done(move |snapshot| until(&snapshot.speech)),
            || board.wait_walk(|snapshot| until(&snapshot.speech)),
        )
        .map(drop)
        .map_err(|_| TranscriptionError::Cancelled)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aria_kit::audio::Recording;
    use aria_kit::speaker::{TurnFeed, VoiceprintTracker};
    use aria_kit::transcription::{Cadence, Hypothesis, Recognizer, Streaming, TimedWord};
    use aria_kit::voice_activity::{
        LEAD_IN_FRAMES, SpeechDetector, VoiceActivityDetector, VoiceActivityError,
    };

    use super::*;
    use crate::dictation::testing::{Hypotheses, Loud};
    use crate::hearing::board::Wake;
    use crate::hearing::turns::Snapshot;
    use crate::speaker::testing::Voice;
    use crate::stt::{Language, Transcription};

    /// Only a sample over half of full level is speech: quieter sound is
    /// noise.
    struct Voiced;

    impl VoiceActivityDetector for Voiced {
        const FRAME_SAMPLES: usize = 160;

        fn probability(&mut self, frame: &[i16]) -> Result<f32, VoiceActivityError> {
            let voiced = frame.iter().any(|sample| sample.unsigned_abs() > 16_000);
            Ok(if voiced { 1.0 } else { 0.0 })
        }
    }

    const LEAD_IN: u64 = (LEAD_IN_FRAMES * Voiced::FRAME_SAMPLES) as u64;

    const SAID: [(f32, &str); 3] = [(0.9, "one"), (0.1, "ghost"), (0.95, "two")];

    fn speech_noise_speech() -> Vec<f32> {
        let mut audio = vec![0.0; 4_000];
        audio.extend(vec![0.9; 8_000]);
        audio.extend(vec![0.1; 80_000]);
        audio.extend(vec![0.95; 8_000]);
        audio.extend(vec![0.0; 16_000]);
        audio
    }

    /// The map a walk leaves once it has heard all of `audio`.
    fn heard(audio: &[f32]) -> SpeechMap {
        let mut recording = RecordingReader::from_samples(audio);
        let speech = SpeechDetector::new(Voiced, 0);
        let mut feed =
            TurnFeed::start(&mut recording, speech, None::<VoiceprintTracker<'_, Voice>>);
        feed.hear_rest();
        feed.speech().clone()
    }

    /// How much noise the test recognizer needs to name a word: one second.
    /// The noise inside an utterance's lead-in and closing silence is
    /// shorter.
    const NAMED_NOISE: usize = 16_000;

    /// Names a word for each level in [`SAID`]: speech when its first run ends
    /// inside the window, noise when its first run lasts a second or more.
    /// Each word is timed where its run sits. Notes whether noise was named.
    fn named(window: &[f32], noise: &Mutex<bool>) -> Hypothesis {
        let mut words = Vec::new();
        let mut timings = Vec::new();
        for (level, word) in SAID {
            let Some(start) = window.iter().position(|&sample| sample == level) else {
                continue;
            };
            let length = window[start..]
                .iter()
                .take_while(|&&sample| sample == level)
                .count();
            if word == "ghost" && length >= NAMED_NOISE {
                *noise.lock().unwrap() = true;
            }
            let heard = if word == "ghost" {
                length >= NAMED_NOISE
            } else {
                start + length < window.len()
            };
            if heard {
                words.push(word);
                let seconds = |at: usize| at as f32 / 16_000.0;
                timings.push(TimedWord {
                    start: seconds(start),
                    end: seconds(start + length),
                });
            }
        }
        Hypothesis::with_words(words.join(" "), timings)
    }

    /// What the decoder made of `audio` once a walk has heard all of it:
    /// the transcript, whether any decode held a second of noise, and the
    /// positions of the updates it posted without text.
    fn decoded(audio: &[f32]) -> (String, bool, Vec<u64>) {
        let speech = heard(audio);
        let mut recording = RecordingReader::from_samples(audio);
        let board = Board::new();
        board.start_walk(
            recording.waker(),
            Snapshot {
                speech: Arc::new(speech),
                timeline: None,
            },
        );
        board.end_walk(Ending::Heard);
        let noise = Arc::new(Mutex::new(false));
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Hypotheses({
                let noise = Arc::clone(&noise);
                move |window: &[f32]| Ok(named(window, &noise))
            }),
        );
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        let transcript = decode(
            &mut operation,
            &mut recording,
            false,
            Some(LEAD_IN),
            LeadingSilence::Skip,
            &board,
        )
        .unwrap()
        .as_str()
        .to_owned();
        board.decoder_done();
        let mut skips = Vec::new();
        loop {
            match board.next_wake(None) {
                Wake::Decoded(decoded) if decoded.update.is_none() => {
                    skips.push(decoded.decoded_to);
                }
                Wake::Decoded(_) | Wake::Snapshot | Wake::Due => {}
                Wake::DecoderDone => break,
            }
        }
        let noise_heard = *noise.lock().unwrap();
        (transcript, noise_heard, skips)
    }

    #[test]
    fn noise_between_utterances_is_never_decoded() {
        let (transcript, noise_heard, _) = decoded(&speech_noise_speech());

        assert_eq!(transcript, "one two");
        assert!(!noise_heard, "a decode heard the noise past the utterance");
    }

    #[test]
    fn a_recording_that_ends_in_noise_finishes_without_decoding_it() {
        let mut audio = vec![0.0; 4_000];
        audio.extend(vec![0.9; 8_000]);
        audio.extend(vec![0.1; 32_000]);

        let (transcript, noise_heard, _) = decoded(&audio);

        assert_eq!(transcript, "one");
        assert!(!noise_heard);
    }

    #[test]
    fn a_skip_between_utterances_tells_the_hearing_where_the_decoder_read() {
        let (_, _, skips) = decoded(&speech_noise_speech());

        assert!(!skips.is_empty());
    }

    /// The map [`Voiced`] makes of `audio`, before the walk ends.
    fn scored(audio: &[f32]) -> SpeechMap {
        let mut detector = SpeechDetector::new(Voiced, 0);
        detector.hear(audio).unwrap();
        detector.map().clone()
    }

    #[test]
    fn an_open_utterance_reads_into_the_frame_the_walk_scores_next() {
        let audio = speech_noise_speech();
        let map = scored(&audio[..10_000]);
        let next_frame_end = map.reached() + Voiced::FRAME_SAMPLES as u64;

        assert_eq!(horizon(&map, 0), Horizon::Before(next_frame_end));
    }

    #[test]
    fn a_closed_utterance_is_read_to_its_end_until_no_utterance_can_open_within_the_skipped_gap() {
        let audio = speech_noise_speech();
        let whole = heard(&audio);
        let end = whole.utterance_after(0).unwrap().end().unwrap();
        let undecided = scored(&audio[..(end + SKIPPED_GAP - 160) as usize]);
        let settled = scored(&audio[..(end + SKIPPED_GAP + 320) as usize]);

        assert_eq!(horizon(&undecided, 0), Horizon::MayEndAt(end));
        assert_eq!(horizon(&settled, 0), Horizon::EndsAt(end));
    }

    #[test]
    fn utterances_closer_than_the_skipped_gap_read_as_one() {
        // The second word opens a second after the first one's closing
        // silence ends.
        let mut audio = vec![0.0; 4_000];
        audio.extend(vec![0.9; 8_000]);
        audio.extend(vec![0.0; 27_360]);
        audio.extend(vec![0.95; 8_000]);
        audio.extend(vec![0.0; 16_000]);
        let map = heard(&audio);
        let second = map.utterance_after(map.utterance_after(0).unwrap().end().unwrap());
        let second_end = second.and_then(|utterance| utterance.end()).unwrap();

        assert_eq!(horizon(&map, 0), Horizon::EndsAt(second_end));
    }

    #[test]
    fn a_broken_map_reads_on_unbounded() {
        let mut map = heard(&speech_noise_speech());
        map.break_off();

        assert_eq!(horizon(&map, 0), Horizon::Unbounded);
    }

    fn saying_hello() -> Transcription<impl Recognizer + use<>, Streaming> {
        Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Hypotheses(|_: &[f32]| Ok(Hypothesis::new("hello"))),
        )
    }

    /// How `skip_to_speech` answers once a walk that heard no speech in
    /// `recording` has ended as `ending`.
    fn skipped_after(
        mut recording: RecordingReader,
        ending: Ending,
    ) -> Result<bool, TranscriptionError> {
        let board = Board::new();
        board.start_walk(
            recording.waker(),
            Snapshot {
                speech: Arc::new(SpeechDetector::new(Loud, 0).map().clone()),
                timeline: None,
            },
        );
        board.end_walk(ending);
        let transcription = saying_hello();
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        skip_to_speech(
            &mut operation,
            &mut recording,
            0,
            16,
            LeadingSilence::Skip,
            &board,
        )
    }

    #[test]
    fn a_walk_stopped_before_any_speech_ends_the_decoder_cancelled() {
        let recording = RecordingReader::from_samples(&[0.0; 16_000]);

        let skipped = skipped_after(recording, Ending::Stopped);

        assert!(matches!(skipped, Err(TranscriptionError::Cancelled)));
    }

    #[test]
    fn a_decoder_waiting_for_speech_lets_go_of_a_long_silence() {
        let (mut recording, mut writer) = Recording::open();
        let mut detector = SpeechDetector::new(Loud, 0);
        let snapshot = |detector: &SpeechDetector<Loud>| Snapshot {
            speech: Arc::new(detector.map().clone()),
            timeline: None,
        };
        let board = Board::new();
        board.start_walk(recording.waker(), snapshot(&detector));
        let transcription = saying_hello();
        let mut operation = transcription.start(&Language::Automatic).unwrap();
        let silence = [0.0; 24_000];

        let (skipped, held_from) = std::thread::scope(|scope| {
            let decoder = scope.spawn(|| {
                let skipped = skip_to_speech(
                    &mut operation,
                    &mut recording,
                    0,
                    16,
                    LeadingSilence::Skip,
                    &board,
                );
                (skipped, recording.held_from())
            });
            // The decoder reaches its wait before any silence is heard.
            std::thread::sleep(Duration::from_millis(20));
            writer.push(&silence);
            detector.hear(&silence).unwrap();
            board.publish(snapshot(&detector));
            board.end_walk(Ending::Stopped);
            decoder.join().unwrap()
        });

        assert!(matches!(skipped, Err(TranscriptionError::Cancelled)));
        assert_eq!(held_from, silence.len() as u64 - 16);
    }

    #[test]
    fn a_decoder_at_its_horizon_waits_for_the_walk_instead_of_spinning() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use aria_kit::cancel::CancelToken;

        // Capture holds two seconds of speech, and the walk scored one.
        let (mut recording, mut writer) = Recording::open();
        writer.push(&[0.5; 32_000]);
        let mut detector = SpeechDetector::new(Loud, 0);
        detector.hear(&[0.5; 16_000]).unwrap();
        let board = Board::new();
        board.start_walk(
            recording.waker(),
            Snapshot {
                speech: Arc::new(detector.map().clone()),
                timeline: None,
            },
        );
        let checks = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let cancel = CancelToken::from_fn({
            let checks = Arc::clone(&checks);
            let stopped = Arc::clone(&stopped);
            move || {
                checks.fetch_add(1, Ordering::Relaxed);
                stopped.load(Ordering::Relaxed)
            }
        });
        let transcription = saying_hello();
        let mut operation = transcription
            .start_with(&Language::Automatic, &cancel)
            .unwrap();

        let (decoded, waiting) = std::thread::scope(|scope| {
            let decoder = scope.spawn(|| {
                decode(
                    &mut operation,
                    &mut recording,
                    false,
                    Some(16),
                    LeadingSilence::Skip,
                    &board,
                )
            });
            std::thread::sleep(Duration::from_millis(50));
            let waiting = checks.load(Ordering::Relaxed);
            // A spinning decoder never waits for the walk's end, but it
            // checks the token.
            stopped.store(true, Ordering::Relaxed);
            board.end_walk(Ending::Stopped);
            (decoder.join().unwrap(), waiting)
        });

        assert!(matches!(decoded, Err(TranscriptionError::Cancelled)));
        // A decoder that waits checks a few times, once per decode; one
        // that spins checks millions of times.
        assert!(waiting < 200, "{waiting} cancel checks while waiting");
    }

    #[test]
    fn a_capture_that_fails_before_any_speech_is_not_taken_for_silence() {
        let (recording, mut writer) = Recording::open();
        writer.push(&[0.0; 1_000]);
        // Dropped unfinished, as a capture thread that vanished.
        drop(writer);

        let skipped = skipped_after(recording, Ending::Heard);

        assert!(matches!(skipped, Err(TranscriptionError::Capture(_))));
    }
}
