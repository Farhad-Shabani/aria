use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::*;
use crate::audio::{PACED_CHUNK, Recording, canonical_samples};
use crate::voice_activity::{
    LEAD_IN_FRAMES, SpeechDetector, SpeechMap, VoiceActivityDetector, VoiceActivityError,
};

const CHUNK_SAMPLES: usize = canonical_samples(PACED_CHUNK) as usize;
const SKIPPED_GAP: u64 = canonical_samples(Duration::from_secs(3));
const SILENCE_HELD: u64 = canonical_samples(Duration::from_secs(1));
const LEAD_IN: u64 = (LEAD_IN_FRAMES * TRIM_FRAME_SAMPLES) as u64;

const PARAKEET_TRACES: &str = include_str!("fixtures/parakeet_traces.jsonl");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordedTrace {
    id: String,
    samples: usize,
    stride_ms: usize,
    max_buffer_ms: usize,
    first_word_tolerance_ms: u64,
    rms_frame_samples: usize,
    frame_rms: Vec<u16>,
    vad: String,
    decodes: Vec<RecordedDecode>,
    segments: Vec<String>,
    transcript: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordedDecode {
    samples: usize,
    text: String,
    #[serde(default)]
    words: Vec<[f32; 2]>,
    #[serde(default)]
    provisional_from: Option<usize>,
}

struct RecordedVad {
    states: Vec<u8>,
    next: usize,
}

impl RecordedVad {
    fn new(states: &str) -> Self {
        Self {
            states: states.as_bytes().to_vec(),
            next: 0,
        }
    }
}

impl VoiceActivityDetector for RecordedVad {
    const FRAME_SAMPLES: usize = TRIM_FRAME_SAMPLES;

    fn reset(&mut self) {
        self.next = 0;
    }

    fn probability(&mut self, _samples: &[i16]) -> Result<f32, VoiceActivityError> {
        let state = self.states.get(self.next).copied().unwrap_or(b'0');
        self.next += 1;
        Ok(match state {
            b'2' => 1.0,
            b'1' => 0.4,
            _ => 0.0,
        })
    }
}

struct Replayed {
    segments: Vec<String>,
    transcript: String,
    decodes: usize,
    pause_cuts: usize,
    cap_cuts: usize,
    timing_recoveries: usize,
    conflicts_opened: usize,
    conflicts_resolved: usize,
}

struct LockstepFeed {
    audio: Vec<f32>,
    pushed: usize,
    writer: Option<crate::audio::RecordingWriter>,
    detector: SpeechDetector<RecordedVad>,
}

impl LockstepFeed {
    fn new(trace: &RecordedTrace) -> (RecordingReader, Self) {
        let mut audio = Vec::with_capacity(trace.samples);
        for &rms in &trace.frame_rms {
            let level = f32::from(rms) / 32_768.0;
            audio.extend(std::iter::repeat_n(level, trace.rms_frame_samples));
        }
        audio.truncate(trace.samples);
        audio.resize(trace.samples, 0.0);

        let (recording, writer) = Recording::open();
        let detector = SpeechDetector::new(RecordedVad::new(&trace.vad), 0);
        (
            recording,
            Self {
                audio,
                pushed: 0,
                writer: Some(writer),
                detector,
            },
        )
    }

    fn finish(&mut self) {
        if let Some(writer) = self.writer.take() {
            writer.finish();
        }
        self.detector.finish();
    }

    fn push_chunk(&mut self) -> bool {
        let Some(writer) = self.writer.as_mut() else {
            return false;
        };
        if self.pushed < self.audio.len() {
            let end = (self.pushed + CHUNK_SAMPLES).min(self.audio.len());
            let chunk = &self.audio[self.pushed..end];
            writer.push(chunk);
            self.detector
                .hear(chunk)
                .expect("recorded VAD states never fail");
            self.pushed = end;
            if self.pushed == self.audio.len() {
                self.finish();
            }
            return true;
        }
        self.finish();
        false
    }

    fn push_through(&mut self, target: u64) {
        let target = usize::try_from(target).unwrap_or(usize::MAX);
        while self.pushed < target && self.push_chunk() {}
    }

    fn push_rest(&mut self) {
        while self.push_chunk() {}
    }
}

fn replay(trace: &RecordedTrace) -> Replayed {
    let cadence = Cadence::from_millis(trace.stride_ms, trace.max_buffer_ms);
    let opening = WindowOpening::OnLeadIn {
        first_word_tolerance: Duration::from_millis(trace.first_word_tolerance_ms),
    };
    let (mut recording, mut feed) = LockstepFeed::new(trace);
    let mut state = AgreementState::new(cadence, opening);
    let mut ordinals = Ordinals::default();
    let cancel = CancelToken::new();

    // Lockstep capture pushes the first 100 ms chunk before readers wake.
    feed.push_chunk();

    let mut segments = Vec::new();
    let mut final_transcript = None;
    let mut decode_index = 0usize;
    let mut pause_cuts = 0usize;
    let mut cap_cuts = 0usize;
    let mut timing_recoveries = 0usize;
    let mut conflicts_opened = 0usize;
    let mut conflicts_resolved = 0usize;

    let mut heard_from = recording.held_from();
    if !skip_to_speech(&mut state, &mut recording, &mut feed, heard_from) {
        return Replayed {
            segments,
            transcript: String::new(),
            decodes: 0,
            pause_cuts: 0,
            cap_cuts: 0,
            timing_recoveries: 0,
            conflicts_opened: 0,
            conflicts_resolved: 0,
        };
    }

    let max_buffer_samples = cadence.max_buffer_samples() as u64;

    loop {
        let speech = Arc::new(feed.detector.map().clone());
        let scored = speech.reached();
        let h = horizon(&speech, heard_from);
        state.speech = Some(speech);

        if state.pending_segments.is_empty()
            && state.pending_preview.is_none()
            && !state.finished
            && let Some(target) = fill_target(&state, cadence, opening, h)
        {
            feed.push_through(target);
        }

        let prev_buffer_start = state.buffer.start();
        let prev_conflict = state.buffer.agreement.conflict().is_some();
        let prev_timing_recovery = state.buffer.agreement.timing_recovery;
        let pull = Pull {
            previews: true,
            horizon: h,
        };
        let pulled = state
            .next_within(&mut recording, &mut ordinals, &cancel, pull, |window| {
                let recorded = trace.decodes.get(decode_index).unwrap_or_else(|| {
                    panic!(
                        "clip {} ran extra decode #{} ({} samples)",
                        trace.id,
                        decode_index,
                        window.len()
                    )
                });
                assert_eq!(
                    window.len(),
                    recorded.samples,
                    "clip {} decode #{decode_index} window length diverged",
                    trace.id
                );
                decode_index += 1;
                let words = recorded
                    .words
                    .iter()
                    .map(|&[start, end]| TimedWord { start, end })
                    .collect();
                let mut hypothesis = Hypothesis::with_words(recorded.text.clone(), words);
                if let Some(from) = recorded.provisional_from {
                    hypothesis = hypothesis.with_provisional_from(from);
                }
                Ok(hypothesis)
            })
            .unwrap_or_else(|error| panic!("clip {} failed: {error}", trace.id));

        let now_conflict = state.buffer.agreement.conflict().is_some();
        if !prev_conflict && now_conflict {
            conflicts_opened += 1;
        } else if prev_conflict && !now_conflict {
            conflicts_resolved += 1;
        }
        if !prev_timing_recovery && state.buffer.agreement.timing_recovery {
            timing_recoveries += 1;
        }
        if state.buffer.start() > prev_buffer_start && !matches!(h, Horizon::EndsAt(_)) {
            if state.buffer.pause_level.is_some() {
                pause_cuts += 1;
            } else if state.decoded_to() - prev_buffer_start >= max_buffer_samples {
                cap_cuts += 1;
            }
        }

        match pulled {
            Some(Pulled::Update(step)) => {
                if let Some(TranscriptUpdate::Finalized(segment)) = step.update {
                    segments.push(segment.into_text());
                }
                if let Some(transcript) = step.transcript {
                    final_transcript = Some(transcript.into_text());
                }
                recording.release_before(state.retained_from());
            }
            Some(Pulled::AtHorizon) => match h {
                Horizon::EndsAt(end) => {
                    heard_from = end;
                    if !skip_to_speech(&mut state, &mut recording, &mut feed, end) {
                        let rest = recording.held_to();
                        skip_before(&mut state, &mut recording, &mut feed, rest);
                    }
                }
                Horizon::Before(_) | Horizon::MayEndAt(_) => {
                    while !feed.detector.map().is_broken()
                        && !feed.detector.map().is_finished()
                        && feed.detector.map().reached() <= scored
                    {
                        if !feed.push_chunk() {
                            break;
                        }
                    }
                }
                Horizon::Unbounded => {}
            },
            None => break,
        }
    }

    assert_eq!(
        decode_index,
        trace.decodes.len(),
        "clip {} consumed {decode_index}/{} recorded decodes",
        trace.id,
        trace.decodes.len()
    );

    Replayed {
        segments,
        transcript: final_transcript.unwrap_or_default(),
        decodes: decode_index,
        pause_cuts,
        cap_cuts,
        timing_recoveries,
        conflicts_opened,
        conflicts_resolved,
    }
}

fn fill_target(
    state: &AgreementState,
    cadence: Cadence,
    opening: WindowOpening,
    horizon: Horizon,
) -> Option<u64> {
    let decoded_end = state.decoded_to();
    if horizon == Horizon::EndsAt(decoded_end)
        && opening.closing_pad() > 0
        && state
            .buffer
            .last_window
            .is_some_and(|last| last.silence == 0)
    {
        return None;
    }
    let stride_end = decoded_end + cadence.stride_samples() as u64;
    match horizon {
        Horizon::Before(at) if stride_end > at => None,
        Horizon::MayEndAt(at) | Horizon::EndsAt(at) if decoded_end >= at => None,
        Horizon::Unbounded | Horizon::Before(_) => Some(stride_end),
        Horizon::MayEndAt(at) | Horizon::EndsAt(at) => Some(stride_end.min(at)),
    }
}

fn skip_before(
    state: &mut AgreementState,
    recording: &mut RecordingReader,
    feed: &mut LockstepFeed,
    at: u64,
) -> bool {
    if !state.skips() {
        return false;
    }
    feed.push_through(at);
    recording.fill_through(at).unwrap();
    let clamped = at.clamp(
        recording.held_from().max(state.decoded_to()),
        recording.held_to(),
    );
    state.skip_before(clamped);
    recording.release_before(clamped);
    true
}

fn skip_to_speech(
    state: &mut AgreementState,
    recording: &mut RecordingReader,
    feed: &mut LockstepFeed,
    at: u64,
) -> bool {
    loop {
        let speech = feed.detector.map();
        if speech.is_broken() {
            skip_before(state, recording, feed, at);
            return true;
        }
        let opens = speech
            .utterance_after(at)
            .map(|utterance| utterance.start());
        let silent_to = speech.reached();
        let finished = speech.is_finished();
        let start = opens.unwrap_or(silent_to).saturating_sub(LEAD_IN).max(at);
        let decode_now = !skip_before(state, recording, feed, start);
        if opens.is_some() || decode_now {
            return true;
        }
        if finished {
            feed.push_rest();
            recording.fill().unwrap();
            return false;
        }
        while !feed.detector.map().is_broken()
            && !feed.detector.map().is_finished()
            && feed.detector.map().utterance_after(at).is_none()
            && feed.detector.map().reached() < silent_to + SILENCE_HELD
        {
            if !feed.push_chunk() {
                break;
            }
        }
    }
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

#[test]
fn real_parakeet_traces_replay_with_exact_window_and_transcript_parity() {
    let traces: Vec<RecordedTrace> = PARAKEET_TRACES
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid trace JSONL"))
        .collect();
    assert!(!traces.is_empty(), "fixture must hold at least one trace");

    let mut total_decodes = 0usize;
    let mut total_timing_recoveries = 0usize;
    let mut total_conflicts = 0usize;
    let mut total_cap_cuts = 0usize;
    let mut total_pause_cuts = 0usize;

    for trace in &traces {
        let replayed = replay(trace);
        assert_eq!(
            replayed.segments, trace.segments,
            "clip {} segments diverged",
            trace.id
        );
        assert_eq!(
            replayed.transcript, trace.transcript,
            "clip {} transcript diverged",
            trace.id
        );
        assert_eq!(
            replayed.conflicts_opened, replayed.conflicts_resolved,
            "clip {} left an unresolved conflict ({} opened, {} resolved)",
            trace.id, replayed.conflicts_opened, replayed.conflicts_resolved
        );
        total_decodes += replayed.decodes;
        total_timing_recoveries += replayed.timing_recoveries;
        total_conflicts += replayed.conflicts_opened;
        total_cap_cuts += replayed.cap_cuts;
        total_pause_cuts += replayed.pause_cuts;
    }

    assert!(
        total_cap_cuts > 0,
        "recorded suite must exercise cap-forced buffer cuts"
    );
    assert!(
        total_pause_cuts > 0,
        "recorded suite must exercise pause-driven buffer cuts"
    );
    assert!(
        total_timing_recoveries * 10 <= total_decodes,
        "timing-recovery buffers ({total_timing_recoveries}) exceeded 10% of total decodes ({total_decodes})"
    );
    assert!(
        total_conflicts <= traces.len(),
        "conflict count ({total_conflicts}) exceeded clip count ({})",
        traces.len()
    );
}
