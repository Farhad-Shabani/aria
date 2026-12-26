use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use aria_bench_driver::{LONGEST_ENTRY, check_entry};
use aria_kit::audio::{
    AudioCapture, CaptureError, Inputs, RecordingMode, RecordingReader, ReplayPace, Source,
    StopSignal, WavReplayCapture, canonical_duration, canonical_samples, f32_from_pcm16,
};
use aria_kit::cancel::CancelToken;
use aria_kit::speaker::{Ahead, TurnFeed, VoiceprintTracker};
use aria_kit::transcription::{
    Horizon, Hypothesis, Language, Operation, Pulled, Recognizer, Stream, StreamingEngine,
    TranscriptUpdate, Transcription, TranscriptionError, WindowOpening,
};
use aria_kit::voice_activity::{
    LEAD_IN_FRAMES, LeveledVad, SPEECH_THRESHOLD, SileroVad, SpeechDetector, SpeechMap,
    VoiceActivityDetector, VoiceActivityError,
};
use aria_speaker::wespeaker::WeSpeaker;
use aria_stt::parakeet::{Device as ParakeetDevice, Parakeet, ParakeetConfig};
use serde::{Deserialize, Serialize};

type UnusedTracker<'a> = VoiceprintTracker<'a, WeSpeaker>;

/// 128 samples (8 ms) divides every window and lookback alignment in
/// Agreement (512, 1280, 2048, 3200, 3840, 48000, 96000) so constant-RMS
/// frames reproduce Loudness and lookback_in without boundary smearing.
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
    #[error("reading WAV samples from {path}: {source}")]
    Wav {
        path: String,
        #[source]
        source: hound::Error,
    },
    #[error(transparent)]
    Vad(#[from] VoiceActivityError),
    #[error(transparent)]
    Transcription(#[from] TranscriptionError),
}

pub fn load_parakeet(
    model_directory: &Path,
    device: ParakeetDevice,
    cancel: &CancelToken,
) -> Result<Parakeet, TranscriptionError> {
    use aria_kit::transcription::Engine as _;
    Parakeet::load_from(ParakeetConfig::new(model_directory, device), cancel)
}

pub fn trace_wav<R: Recognizer + Send + Sync + 'static>(
    id: String,
    wav_path: &Path,
    recognizer: Arc<R>,
    stream: Stream,
    language: &Language,
    cancel: &CancelToken,
) -> Result<ClipTrace, TraceError> {
    let mut vad = LeveledVad::new(SileroVad::load()?);
    trace_wav_with(id, wav_path, recognizer, &mut vad, stream, language, cancel)
}

pub fn trace_wav_with<R, V>(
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
    check_entry(wav_path).map_err(|source| TraceError::Audio {
        path: wav_path.display().to_string(),
        source,
    })?;
    let Stream::Agreement {
        cadence, opening, ..
    } = stream
    else {
        unreachable!("trace requires an agreement stream");
    };
    let (sample_count, frame_rms, vad_states) = measure_audio(wav_path, vad)?;

    vad.reset();
    let capture =
        WavReplayCapture::new(LONGEST_ENTRY, wav_path, ReplayPace::Lockstep).map_err(|source| {
            TraceError::Audio {
                path: wav_path.display().to_string(),
                source,
            }
        })?;
    let mut recording = capture
        .start(
            RecordingMode::UntilStopped,
            Source::Microphone(Inputs::Local),
            StopSignal::never(),
        )
        .map_err(|source| TraceError::Audio {
            path: wav_path.display().to_string(),
            source,
        })?;

    let recorder = Arc::new(TracingRecognizer::new(recognizer));
    let transcription = Transcription::stream(stream, Arc::clone(&recorder));
    let mut operation = transcription.start_with(language, cancel)?;

    let feed = TurnFeed::start(
        &mut recording,
        SpeechDetector::new(vad, 0),
        None::<UnusedTracker<'_>>,
    );
    let lead_in = (LEAD_IN_FRAMES * V::FRAME_SAMPLES) as u64;
    let mut segments = Vec::new();
    let transcript = run_lockstep(
        &mut operation,
        &mut recording,
        feed,
        lead_in,
        cancel,
        &mut segments,
    )?;

    let first_word_tolerance_ms = match opening {
        WindowOpening::Anywhere => 0,
        WindowOpening::OnLeadIn {
            first_word_tolerance,
        } => u64::try_from(first_word_tolerance.as_millis()).unwrap_or(u64::MAX),
    };

    Ok(ClipTrace {
        id,
        samples: sample_count,
        stride_ms: usize::try_from(canonical_duration(cadence.stride_samples() as u64).as_millis())
            .unwrap_or(usize::MAX),
        max_buffer_ms: usize::try_from(
            canonical_duration(cadence.max_buffer_samples() as u64).as_millis(),
        )
        .unwrap_or(usize::MAX),
        first_word_tolerance_ms,
        rms_frame_samples: RMS_FRAME_SAMPLES,
        frame_rms,
        vad: vad_states,
        decodes: recorder.take_decodes(),
        segments,
        transcript,
    })
}

pub fn default_stream() -> Stream {
    Parakeet::STREAM
}

fn measure_audio<V: VoiceActivityDetector>(
    wav_path: &Path,
    vad: &mut V,
) -> Result<(usize, Vec<u16>, String), TraceError> {
    let mut reader = hound::WavReader::open(wav_path).map_err(|source| TraceError::Wav {
        path: wav_path.display().to_string(),
        source,
    })?;
    let samples: Vec<i16> =
        reader
            .samples::<i16>()
            .collect::<Result<_, _>>()
            .map_err(|source| TraceError::Wav {
                path: wav_path.display().to_string(),
                source,
            })?;

    let frame_rms = samples
        .chunks_exact(RMS_FRAME_SAMPLES)
        .map(|frame| {
            let mean_sq = frame
                .iter()
                .map(|&sample| {
                    let value = f32_from_pcm16(sample);
                    value * value
                })
                .sum::<f32>()
                / RMS_FRAME_SAMPLES as f32;
            (mean_sq.sqrt() * 32_768.0).round().clamp(0.0, 32_768.0) as u16
        })
        .collect();

    vad.reset();
    let mut vad_states = String::with_capacity(samples.len() / V::FRAME_SAMPLES);
    for frame in samples.chunks_exact(V::FRAME_SAMPLES) {
        let probability = vad.probability(frame)?;
        let code = if probability >= SPEECH_THRESHOLD {
            '2'
        } else if probability <= SPEECH_END_THRESHOLD {
            '0'
        } else {
            '1'
        };
        vad_states.push(code);
    }

    Ok((samples.len(), frame_rms, vad_states))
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

    fn done_check(&self, until: impl Fn(&SpeechMap) -> bool) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.ended || until(&guard.speech)
    }
}

fn run_lockstep<R, V>(
    operation: &mut Operation<'_, R>,
    recording: &mut RecordingReader,
    mut feed: TurnFeed<V, UnusedTracker<'_>>,
    lead_in: u64,
    cancel: &CancelToken,
    segments: &mut Vec<String>,
) -> Result<String, TranscriptionError>
where
    R: Recognizer,
    V: VoiceActivityDetector + Send,
{
    let board = Arc::new(WalkBoard::new(feed.speech().clone()));
    std::thread::scope(|scope| {
        let walk_board = Arc::clone(&board);
        let walk = scope.spawn(move || {
            loop {
                let ahead = feed.hear_speech_ahead();
                let ended = ahead == Ahead::Ended;
                walk_board.publish(feed.speech().clone(), ended);
                if ended || cancel.is_cancelled() {
                    if !ended {
                        walk_board.publish(feed.speech().clone(), true);
                    }
                    break;
                }
                if ahead == Ahead::Idle {
                    feed.wait_for_audio(Duration::from_millis(50), || cancel.is_cancelled());
                }
            }
        });

        let result = decode_loop(operation, recording, lead_in, &board, segments);
        let _ = walk.join();
        result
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
        recording.wait_until_caught_up();
        let (speech, _) = board.snapshot();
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

fn skip_to_speech<R: Recognizer>(
    operation: &mut Operation<'_, R>,
    recording: &mut RecordingReader,
    at: u64,
    lead_in: u64,
    board: &Arc<WalkBoard>,
) -> Result<bool, TranscriptionError> {
    loop {
        recording.wait_until_caught_up();
        let (speech, ended) = board.snapshot();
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
    recording.wait_elsewhere(Box::new(move || check_board.done_check(until)), || {
        board.wait_for(until);
    });
}

fn horizon(speech: &SpeechMap, heard_from: u64) -> Horizon {
    if speech.is_broken() {
        return Horizon::Unbounded;
    }
    match phrases(speech, heard_from).next() {
        Some(Phrase { end: Some(end) }) => {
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

struct Phrase {
    end: Option<u64>,
}

fn phrases(speech: &SpeechMap, from: u64) -> impl Iterator<Item = Phrase> {
    let mut utterances = speech.utterances_after(from).peekable();
    std::iter::from_fn(move || {
        let first = utterances.next()?;
        let mut end = first.end();
        while let Some(at) = end
            && let Some(next) = utterances.next_if(|next| next.start() - at < SKIPPED_GAP)
        {
            end = next.end();
        }
        Some(Phrase { end })
    })
}

#[cfg(test)]
mod tests {
    use aria_kit::audio::{Clip, write_wav};
    use aria_kit::transcription::{Cadence, TimedWord};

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

    #[test]
    fn refuses_missing_wav_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let err = trace_wav_with(
            "missing".to_owned(),
            &dir.path().join("absent.wav"),
            Arc::new(FixedRecognizer),
            &mut EnergyVad,
            default_stream(),
            &Language::ENGLISH,
            &CancelToken::never(),
        )
        .unwrap_err();
        assert!(matches!(err, TraceError::Audio { .. }));
    }

    #[test]
    fn captures_and_roundtrips_trace_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("clip.wav");
        let mut audio = vec![0.0_f32; 4_096];
        audio.extend(vec![0.4_f32; 24_000]);
        audio.extend(vec![0.0_f32; 8_192]);
        write_wav(&wav, &Clip::new(16_000, audio).unwrap()).unwrap();

        let stream = Stream::Agreement {
            cadence: Cadence::from_millis(500, 20_000),
            opening: WindowOpening::OnLeadIn {
                first_word_tolerance: Duration::from_millis(200),
            },
            decodes_any_length: true,
        };
        let trace = trace_wav_with(
            "clip".to_owned(),
            &wav,
            Arc::new(FixedRecognizer),
            &mut EnergyVad,
            stream,
            &Language::ENGLISH,
            &CancelToken::never(),
        )
        .unwrap();

        assert_eq!(trace.id, "clip");
        assert_eq!(trace.samples, 36_288);
        assert_eq!(trace.rms_frame_samples, RMS_FRAME_SAMPLES);
        assert_eq!(trace.frame_rms.len(), 36_288 / RMS_FRAME_SAMPLES);
        assert_eq!(trace.vad.len(), 36_288 / VAD_FRAME_SAMPLES);
        assert!(!trace.decodes.is_empty());
        assert_eq!(trace.transcript, "hello world");

        let line = serde_json::to_string(&trace).unwrap();
        let parsed: ClipTrace = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, trace);
    }
}
