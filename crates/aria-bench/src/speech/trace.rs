use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use aria_bench_driver::LONGEST_ENTRY;
use aria_kit::audio::{
    AudioCapture, CaptureError, Inputs, RecordingMode, RecordingReader, RecordingWaker, ReplayPace,
    Source, StopSignal, WavReplayCapture, canonical_duration, canonical_samples,
};
use aria_kit::cancel::CancelToken;
use aria_kit::speaker::{Ahead, TurnFeed, VoiceprintTracker};
use aria_kit::transcription::{
    Horizon, Hypothesis, Language, Operation, Pulled, Recognizer, Stream, TranscriptUpdate,
    Transcription, TranscriptionError, WindowOpening,
};
use aria_kit::voice_activity::{
    LEAD_IN_FRAMES, LeveledVad, SPEECH_THRESHOLD, SileroVad, SpeechDetector, SpeechMap,
    VoiceActivityDetector, VoiceActivityError,
};
use aria_speaker::wespeaker::WeSpeaker;
use serde::{Deserialize, Serialize};

type UnusedTracker<'a> = VoiceprintTracker<'a, WeSpeaker>;

/// 128 samples (8 ms) divides every window and lookback alignment in `Agreement`.
/// Constant-RMS frames then reproduce `Loudness` and `lookback_in` without smearing.
const RMS_FRAME_SAMPLES: usize = 128;
const SPEECH_END_THRESHOLD: f32 = 0.35;
const SKIPPED_GAP: u64 = canonical_samples(Duration::from_secs(3));
const SILENCE_HELD: u64 = canonical_samples(Duration::from_secs(1));

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClipTrace {
    pub id: String,
    pub samples: usize,
    pub stride_ms: usize,
    pub max_buffer_ms: usize,
    pub first_word_tolerance_ms: u64,
    pub rms_frame_samples: usize,
    pub frame_rms: Vec<u16>,
    pub vad: String,
    pub decodes: Vec<RecordedDecode>,
    pub segments: Vec<String>,
    pub transcript: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RecordedDecode {
    pub samples: usize,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<[f32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional_from: Option<usize>,
}

#[derive(Debug, thiserror::Error)]
pub enum TraceError {
    #[error("invalid audio fixture {path}: {source}")]
    Audio {
        path: String,
        #[source]
        source: CaptureError,
    },
    #[error("tracing requires an agreement stream with OnLeadIn window opening")]
    UnsupportedStream,
    #[error("speech-detection thread panicked while tracing")]
    WalkPanicked,
    #[error(transparent)]
    Vad(#[from] VoiceActivityError),
    #[error(transparent)]
    Transcription(#[from] TranscriptionError),
}

pub fn wav<R: Recognizer + Send + Sync + 'static>(
    id: String,
    wav_path: &Path,
    recognizer: Arc<R>,
    stream: Stream,
    language: &Language,
    cancel: &CancelToken,
) -> Result<ClipTrace, TraceError> {
    let mut vad = LeveledVad::new(SileroVad::load()?);
    wav_with(id, wav_path, recognizer, &mut vad, stream, language, cancel)
}

pub fn wav_with<R, V>(
    id: String,
    wav_path: &Path,
    recognizer: Arc<R>,
    vad: &mut V,
    stream: Stream,
    language: &Language,
    cancel: &CancelToken,
) -> Result<ClipTrace, TraceError>
where
    R: Recognizer + Send + Sync + 'static,
    V: VoiceActivityDetector + Send,
{
    let Stream::Agreement {
        cadence,
        opening: WindowOpening::OnLeadIn {
            first_word_tolerance,
        },
        ..
    } = stream
    else {
        return Err(TraceError::UnsupportedStream);
    };

    // One descriptor-owned open checks trust, format, and LONGEST_ENTRY.
    let capture =
        WavReplayCapture::new(LONGEST_ENTRY, wav_path, ReplayPace::Lockstep).map_err(|source| {
            TraceError::Audio {
                path: wav_path.display().to_string(),
                source,
            }
        })?;

    let abandoned = Arc::new(AtomicBool::new(false));
    let stop = {
        let cancel = cancel.clone();
        let abandoned = Arc::clone(&abandoned);
        StopSignal::from_fn(move || cancel.is_cancelled() || abandoned.load(Ordering::Acquire))
    };
    let mut recording = capture
        .start(
            RecordingMode::UntilStopped,
            Source::Microphone(Inputs::Local),
            stop,
        )
        .map_err(|source| TraceError::Audio {
            path: wav_path.display().to_string(),
            source,
        })?;

    let recorder = Arc::new(TracingRecognizer::new(recognizer));
    let transcription = Transcription::stream(stream, Arc::clone(&recorder));
    let mut operation = transcription.start_with(language, cancel)?;

    let mut whole = recording.fork_window();

    let vad_states = Arc::new(Mutex::new(String::new()));
    let recording_vad = RecordingVad {
        inner: vad,
        states: Arc::clone(&vad_states),
        cancel: cancel.clone(),
    };
    let feed = TurnFeed::start(
        &mut recording,
        SpeechDetector::new(recording_vad, 0),
        None::<UnusedTracker<'_>>,
    );
    let lead_in = (LEAD_IN_FRAMES * V::FRAME_SAMPLES) as u64;
    let mut segments = Vec::new();
    let transcript = run_lockstep(
        &mut operation,
        recording,
        feed,
        lead_in,
        cancel,
        &abandoned,
        &mut segments,
    )?;

    whole.fill().map_err(|source| TraceError::Audio {
        path: wav_path.display().to_string(),
        source,
    })?;
    let samples = whole.samples();
    let sample_count = samples.len();
    let frame_rms = samples
        .chunks(RMS_FRAME_SAMPLES)
        .map(quantize_rms)
        .collect();

    let vad_output =
        std::mem::take(&mut *vad_states.lock().unwrap_or_else(PoisonError::into_inner));

    Ok(ClipTrace {
        id,
        samples: sample_count,
        stride_ms: usize::try_from(canonical_duration(cadence.stride_samples() as u64).as_millis())
            .unwrap_or(usize::MAX),
        max_buffer_ms: usize::try_from(
            canonical_duration(cadence.max_buffer_samples() as u64).as_millis(),
        )
        .unwrap_or(usize::MAX),
        first_word_tolerance_ms: u64::try_from(first_word_tolerance.as_millis())
            .unwrap_or(u64::MAX),
        rms_frame_samples: RMS_FRAME_SAMPLES,
        frame_rms,
        vad: vad_output,
        decodes: recorder.take_decodes(),
        segments,
        transcript,
    })
}

struct RecordingVad<'a, V> {
    inner: &'a mut V,
    states: Arc<Mutex<String>>,
    cancel: CancelToken,
}

impl<V: VoiceActivityDetector> VoiceActivityDetector for RecordingVad<'_, V> {
    const FRAME_SAMPLES: usize = V::FRAME_SAMPLES;

    fn reset(&mut self) {
        self.inner.reset();
        self.states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn probability(&mut self, samples: &[i16]) -> Result<f32, VoiceActivityError> {
        if self.cancel.is_cancelled() {
            return Ok(0.0);
        }
        let probability = self.inner.probability(samples)?;
        let code = if probability >= SPEECH_THRESHOLD {
            '2'
        } else if probability <= SPEECH_END_THRESHOLD {
            '0'
        } else {
            '1'
        };
        self.states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(code);
        Ok(probability)
    }
}

fn quantize_rms(frame: &[f32]) -> u16 {
    let mean_sq = frame.iter().map(|&sample| sample * sample).sum::<f32>() / frame.len() as f32;
    (mean_sq.sqrt() * 32_768.0).round().clamp(0.0, 32_768.0) as u16
}

struct TracingRecognizer<R> {
    inner: R,
    decodes: Mutex<Vec<RecordedDecode>>,
}

impl<R> TracingRecognizer<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            decodes: Mutex::new(Vec::new()),
        }
    }

    fn take_decodes(&self) -> Vec<RecordedDecode> {
        std::mem::take(&mut *self.decodes.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl<R: Recognizer> Recognizer for TracingRecognizer<R> {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        self.inner.validate_language(language, cancel)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        let hypothesis = self.inner.recognize_with(samples, language, cancel)?;
        let words = hypothesis
            .words()
            .iter()
            .map(|word| [word.start, word.end])
            .collect();
        self.decodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedDecode {
                samples: samples.len(),
                text: hypothesis.as_str().to_owned(),
                words,
                provisional_from: hypothesis.provisional_from(),
            });
        Ok(hypothesis)
    }
}

struct WalkState {
    speech: Arc<SpeechMap>,
    ended: bool,
}

struct WalkBoard {
    state: Mutex<WalkState>,
    changed: Condvar,
}

impl WalkBoard {
    fn new(initial: SpeechMap) -> Self {
        Self {
            state: Mutex::new(WalkState {
                speech: Arc::new(initial),
                ended: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn publish(&self, speech: SpeechMap, ended: bool) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.speech = Arc::new(speech);
        guard.ended = ended;
        self.changed.notify_all();
    }

    fn mark_broken(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut speech = (*guard.speech).clone();
        speech.break_off();
        guard.speech = Arc::new(speech);
        guard.ended = true;
        self.changed.notify_all();
    }

    fn snapshot(&self) -> (Arc<SpeechMap>, bool) {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (Arc::clone(&guard.speech), guard.ended)
    }

    fn wait_for(&self, until: impl Fn(&SpeechMap) -> bool) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !guard.ended && !until(&guard.speech) {
            guard = self
                .changed
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn is_done(&self, until: impl Fn(&SpeechMap) -> bool) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.ended || until(&guard.speech)
    }
}

struct WalkGuard<'a> {
    board: &'a WalkBoard,
    finished: bool,
}

impl Drop for WalkGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.board.mark_broken();
        }
    }
}

struct AbandonGuard<'a> {
    abandoned: &'a AtomicBool,
    feed_waker: RecordingWaker,
}

impl Drop for AbandonGuard<'_> {
    fn drop(&mut self) {
        self.abandoned.store(true, Ordering::Release);
        self.feed_waker.wake();
    }
}

fn run_lockstep<R, V>(
    operation: &mut Operation<'_, R>,
    mut recording: RecordingReader,
    mut feed: TurnFeed<V, UnusedTracker<'_>>,
    lead_in: u64,
    cancel: &CancelToken,
    abandoned: &Arc<AtomicBool>,
    segments: &mut Vec<String>,
) -> Result<String, TraceError>
where
    R: Recognizer,
    V: VoiceActivityDetector + Send,
{
    let board = Arc::new(WalkBoard::new(feed.speech().clone()));
    let feed_waker = feed.waker();
    std::thread::scope(|scope| {
        let walk_board = Arc::clone(&board);
        let walk_abandoned = Arc::clone(abandoned);
        let walk = scope.spawn(move || {
            let mut guard = WalkGuard {
                board: &walk_board,
                finished: false,
            };
            loop {
                let ahead = feed.hear_speech_ahead();
                let stopped = walk_abandoned.load(Ordering::Acquire) || cancel.is_cancelled();
                let ended = ahead == Ahead::Ended || stopped;
                walk_board.publish(feed.speech().clone(), ended);
                if ended {
                    break;
                }
                if ahead == Ahead::Idle {
                    feed.wait_for_audio(Duration::from_millis(50), || {
                        walk_abandoned.load(Ordering::Acquire) || cancel.is_cancelled()
                    });
                }
            }
            guard.finished = true;
        });

        let result = {
            let _abandon = AbandonGuard {
                abandoned,
                feed_waker,
            };
            let outcome = decode_loop(operation, &mut recording, lead_in, &board, segments);
            // Release this reader before joining `walk` so lockstep capture never stalls.
            drop(recording);
            outcome
        };

        walk.join().map_err(|_| TraceError::WalkPanicked)?;
        Ok(result?)
    })
}

fn decode_loop<R: Recognizer>(
    operation: &mut Operation<'_, R>,
    recording: &mut RecordingReader,
    lead_in: u64,
    board: &Arc<WalkBoard>,
    segments: &mut Vec<String>,
) -> Result<String, TranscriptionError> {
    let mut heard_from = recording.held_from();
    if !skip_to_speech(operation, recording, heard_from, lead_in, board)? {
        return Ok(String::new());
    }
    loop {
        let (speech, _) = wait_snapshot(recording, board);
        let scored = speech.reached();
        let h = horizon(&speech, heard_from);
        operation.set_speech_map(speech);
        match operation.next_within(recording, true, h)? {
            Some(Pulled::Update(TranscriptUpdate::Finalized(segment))) => {
                segments.push(segment.into_text());
            }
            Some(Pulled::Update(TranscriptUpdate::Provisional { .. })) => {}
            Some(Pulled::AtHorizon) => match h {
                Horizon::EndsAt(end) => {
                    heard_from = end;
                    if !skip_to_speech(operation, recording, end, lead_in, board)? {
                        let rest = recording.held_to();
                        operation.skip_before(recording, rest)?;
                    }
                }
                Horizon::Before(_) | Horizon::MayEndAt(_) => {
                    wait_for_walk(recording, board, move |speech| {
                        speech.is_broken() || speech.is_finished() || speech.reached() > scored
                    });
                }
                Horizon::Unbounded => {}
            },
            None => break,
        }
    }
    match operation.finish(recording) {
        Ok(transcript) => Ok(transcript.into_text()),
        Err(TranscriptionError::NoSpeech) => Ok(String::new()),
        Err(error) => Err(error),
    }
}

fn wait_snapshot(recording: &RecordingReader, board: &WalkBoard) -> (Arc<SpeechMap>, bool) {
    recording.wait_until_caught_up();
    if recording.ended_at().is_some() {
        board.wait_for(|speech| speech.is_finished() || speech.is_broken());
    }
    board.snapshot()
}

fn skip_to_speech<R: Recognizer>(
    operation: &mut Operation<'_, R>,
    recording: &mut RecordingReader,
    at: u64,
    lead_in: u64,
    board: &Arc<WalkBoard>,
) -> Result<bool, TranscriptionError> {
    loop {
        let (speech, ended) = wait_snapshot(recording, board);
        if speech.is_broken() {
            operation.skip_before(recording, at)?;
            return Ok(true);
        }
        let opens = speech
            .utterance_after(at)
            .map(|utterance| utterance.start());
        let silent_to = speech.reached();
        let start = opens.unwrap_or(silent_to).saturating_sub(lead_in).max(at);
        let decode_now = !operation.skip_before(recording, start)?;
        if opens.is_some() || decode_now {
            return Ok(true);
        }
        if ended {
            recording.fill().map_err(TranscriptionError::Capture)?;
            return Ok(false);
        }
        wait_for_walk(recording, board, move |speech| {
            speech.is_broken()
                || speech.utterance_after(at).is_some()
                || speech.reached() >= silent_to + SILENCE_HELD
        });
    }
}

fn wait_for_walk(
    recording: &RecordingReader,
    board: &Arc<WalkBoard>,
    until: impl Fn(&SpeechMap) -> bool + Copy + Send + Sync + 'static,
) {
    let check_board = Arc::clone(board);
    recording.wait_elsewhere(Box::new(move || check_board.is_done(until)), || {
        board.wait_for(until);
    });
}

fn horizon(speech: &SpeechMap, heard_from: u64) -> Horizon {
    if speech.is_broken() {
        return Horizon::Unbounded;
    }
    let mut utterances = speech.utterances_after(heard_from).peekable();
    let first = match utterances.next() {
        Some(first) => first,
        None if speech.is_finished() => return Horizon::Unbounded,
        None => return Horizon::Before(speech.reached()),
    };
    let mut end = first.end();
    while let Some(at) = end
        && let Some(next) = utterances.next_if(|next| next.start() - at < SKIPPED_GAP)
    {
        end = next.end();
    }
    match end {
        Some(end) if !speech.is_finished() && speech.reached() - end < SKIPPED_GAP => {
            Horizon::MayEndAt(end)
        }
        Some(end) => Horizon::EndsAt(end),
        None if speech.is_finished() => Horizon::Unbounded,
        None => Horizon::Before(speech.earliest_end()),
    }
}

#[cfg(test)]
mod tests {
    use aria_kit::audio::{Clip, write_wav};
    use aria_kit::transcription::{Cadence, StreamingEngine, TimedWord};
    use aria_stt::parakeet::Parakeet;

    use super::*;

    const VAD_FRAME_SAMPLES: usize = 512;

    struct EnergyVad;

    impl VoiceActivityDetector for EnergyVad {
        const FRAME_SAMPLES: usize = VAD_FRAME_SAMPLES;

        fn probability(&mut self, samples: &[i16]) -> Result<f32, VoiceActivityError> {
            let loud = samples.iter().any(|&s| s.unsigned_abs() > 1_000);
            Ok(if loud { 1.0 } else { 0.0 })
        }
    }

    struct FixedRecognizer;

    impl Recognizer for FixedRecognizer {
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
            let dur = samples.len() as f32 / 16_000.0;
            Ok(Hypothesis::with_words(
                "hello world",
                vec![
                    TimedWord {
                        start: 0.1,
                        end: (0.25_f32).min(dur),
                    },
                    TimedWord {
                        start: (0.25_f32).min(dur),
                        end: (0.45_f32).min(dur),
                    },
                ],
            ))
        }
    }

    struct FailingRecognizer;

    impl Recognizer for FailingRecognizer {
        fn validate_language(
            &self,
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _samples: &[f32],
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            Err(TranscriptionError::Cancelled)
        }
    }

    #[test]
    fn a_missing_wav_fixture_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let err = wav_with(
            "missing".to_owned(),
            &dir.path().join("absent.wav"),
            Arc::new(FixedRecognizer),
            &mut EnergyVad,
            Parakeet::STREAM,
            &Language::ENGLISH,
            &CancelToken::never(),
        )
        .unwrap_err();
        assert!(matches!(err, TraceError::Audio { .. }));
    }

    #[test]
    fn a_non_lead_in_stream_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.wav");
        write_wav(&path, &Clip::new(16_000, vec![0.0_f32; 16_000]).unwrap()).unwrap();
        for stream in [
            Stream::Native,
            Stream::Agreement {
                cadence: Cadence::from_millis(500, 20_000),
                opening: WindowOpening::Anywhere,
                decodes_any_length: true,
            },
        ] {
            let err = wav_with(
                "clip".to_owned(),
                &path,
                Arc::new(FixedRecognizer),
                &mut EnergyVad,
                stream,
                &Language::ENGLISH,
                &CancelToken::never(),
            )
            .unwrap_err();
            assert!(matches!(err, TraceError::UnsupportedStream));
        }
    }

    #[test]
    fn a_decoder_error_returns_promptly_without_stalling_lockstep() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.wav");
        let mut audio = vec![0.0_f32; 4_096];
        audio.extend(vec![0.4_f32; 32_000]);
        write_wav(&path, &Clip::new(16_000, audio).unwrap()).unwrap();

        let started = std::time::Instant::now();
        let err = wav_with(
            "clip".to_owned(),
            &path,
            Arc::new(FailingRecognizer),
            &mut EnergyVad,
            Parakeet::STREAM,
            &Language::ENGLISH,
            &CancelToken::never(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            TraceError::Transcription(TranscriptionError::Cancelled)
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_traced_clip_roundtrips_through_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.wav");
        let mut audio = vec![0.0_f32; 4_096];
        audio.extend(vec![0.4_f32; 24_000]);
        audio.extend(vec![0.0_f32; 8_240]);
        let expected_samples = audio.len();
        write_wav(&path, &Clip::new(16_000, audio).unwrap()).unwrap();

        let stream = Stream::Agreement {
            cadence: Cadence::from_millis(500, 20_000),
            opening: WindowOpening::OnLeadIn {
                first_word_tolerance: Duration::from_millis(200),
            },
            decodes_any_length: true,
        };
        let trace = wav_with(
            "clip".to_owned(),
            &path,
            Arc::new(FixedRecognizer),
            &mut EnergyVad,
            stream,
            &Language::ENGLISH,
            &CancelToken::never(),
        )
        .unwrap();

        assert_eq!(trace.id, "clip");
        assert_eq!(trace.samples, expected_samples);
        assert_eq!(trace.rms_frame_samples, RMS_FRAME_SAMPLES);
        assert_eq!(
            trace.frame_rms.len(),
            expected_samples.div_ceil(RMS_FRAME_SAMPLES)
        );
        assert_eq!(trace.vad.len(), expected_samples / VAD_FRAME_SAMPLES);
        assert!(!trace.decodes.is_empty());
        assert_eq!(trace.transcript, "hello world");

        let line = serde_json::to_string(&trace).unwrap();
        let parsed: ClipTrace = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, trace);
    }
}
