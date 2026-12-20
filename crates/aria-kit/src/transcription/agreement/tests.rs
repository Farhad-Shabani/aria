use std::collections::VecDeque;

use super::window::{
    CLOSING_PAD_SAMPLES, LEAD_IN_SAMPLES, LOOKBACK_MAX_SAMPLES, LOOKBACK_MIN_SAMPLES,
};
use super::*;
use crate::audio::CANONICAL_SAMPLE_RATE;
use crate::audio::testing::{Pace, paced, recorded};
use crate::transcription::TimedWord;

const STRIDE_MS: usize = 100;
const STRIDE: usize = STRIDE_MS * CANONICAL_SAMPLE_RATE as usize / 1000;

fn cadence(max_buffer_ms: usize) -> Cadence {
    Cadence::from_millis(STRIDE_MS, max_buffer_ms)
}

fn loud_batch() -> Vec<i16> {
    vec![8_192; STRIDE]
}

fn quiet_batch() -> Vec<i16> {
    vec![0; STRIDE]
}

/// Faint room noise just under SILENCE_FLOOR: a pause that is not the
/// trivial all-zero one.
fn faint_batch() -> Vec<i16> {
    vec![225; STRIDE]
}

/// One run's observable behavior: the segments in delivery order, the
/// final transcript, the window every decode was handed, and how many
/// steps it took.
struct Run {
    segments: Vec<String>,
    /// Each segment's reading of the boundary before it.
    ended_before: Vec<HeardBoundary>,
    final_transcript: Option<String>,
    windows: Vec<usize>,
    steps: usize,
}

impl Run {
    fn transcript(&self) -> &str {
        self.final_transcript
            .as_deref()
            .expect("the run finishes with a transcript")
    }
}

/// A horizon no pull reaches, so a bounded stream reads to its end.
const BOUNDED: Horizon = Horizon::Before(u64::MAX);

/// Drives `state` over `recording` to completion. With a pace, each
/// decode releases the next batch, so a step's window is exactly one
/// stride further than the last. `inspect` sees the state after every
/// step, for invariants that hold between steps.
fn run(
    state: AgreementState,
    recording: &mut RecordingReader,
    pace: Option<&Pace>,
    decode: impl FnMut(&[f32]) -> Hypothesis,
    inspect: impl FnMut(&AgreementState),
) -> Run {
    run_within(Horizon::Unbounded, state, recording, pace, decode, inspect)
}

fn run_within(
    horizon: Horizon,
    mut state: AgreementState,
    recording: &mut RecordingReader,
    pace: Option<&Pace>,
    mut decode: impl FnMut(&[f32]) -> Hypothesis,
    mut inspect: impl FnMut(&AgreementState),
) -> Run {
    let cancel = CancelToken::new();
    let mut run = Run {
        segments: Vec::new(),
        ended_before: Vec::new(),
        final_transcript: None,
        windows: Vec::new(),
        steps: 0,
    };
    let mut ordinals = Ordinals::default();
    loop {
        let mut heard = |window: &[f32]| {
            run.windows.push(window.len());
            if let Some(pace) = pace {
                pace.advance();
            }
            Ok(decode(window))
        };
        let pull = Pull {
            previews: false,
            horizon,
        };
        let step = state
            .next_within(recording, &mut ordinals, &cancel, pull, &mut heard)
            .expect("every step succeeds");
        inspect(&state);
        let Some(Pulled::Update(step)) = step else {
            break;
        };
        run.steps += 1;
        if let Some(TranscriptUpdate::Finalized(segment)) = step.update {
            if let Some((span, window)) = segment.span().zip(segment.source_window()) {
                assert!(
                    window.start <= span.start && span.end <= window.end,
                    "segment {span:?} lies outside its source window {window:?}"
                );
            }
            run.ended_before.push(segment.boundary_before().clone());
            run.segments.push(segment.into_text());
        }
        // A trailing pending-tail step carries no transcript; like
        // Operation, keep the last one delivered rather than erase it.
        if let Some(transcript) = step.transcript {
            run.final_transcript = Some(transcript.into_text());
        }
    }
    run
}

#[test]
fn previews_preserve_the_decode_window_after_a_buffer_cut() {
    let (mut recording, pace) = paced(vec![loud_batch(); 4]);
    let mut state = AgreementState::new(cadence(200), WindowOpening::Anywhere);
    let mut decode = scripted(&["guest", "guest", "owner", "owner"]);
    let mut previews = Vec::new();
    while let Some(step) = state
        .next_with(&mut recording, &CancelToken::never(), true, |samples| {
            pace.advance();
            Ok(decode(samples))
        })
        .unwrap()
    {
        if let Some(TranscriptUpdate::Provisional {
            text,
            source_window,
        }) = step.update
            && !text.is_empty()
        {
            previews.push((text, source_window));
        }
    }
    assert_eq!(
        previews,
        [
            ("guest".into(), Some(0..STRIDE as u64)),
            ("owner".into(), Some(2 * STRIDE as u64..3 * STRIDE as u64)),
        ]
    );
}

#[test]
fn previews_replace_the_accepted_tail_and_drain_after_final_segments() {
    let answers = ["turn lift", "turn left now", "", "turn left now"];
    let (mut recording, pace) = paced(vec![loud_batch(); answers.len()]);
    let mut state = AgreementState::new(cadence(20_000), WindowOpening::Anywhere);
    let mut decode = scripted(&answers);
    let mut events = Vec::new();
    while let Some(step) = state
        .next_with(&mut recording, &CancelToken::never(), true, |samples| {
            pace.advance();
            Ok(decode(samples))
        })
        .expect("script succeeds")
    {
        match step.update {
            Some(TranscriptUpdate::Finalized(segment)) => {
                events.push(format!("final:{}", segment.as_str()));
            }
            Some(TranscriptUpdate::Provisional { text: preview, .. }) => {
                assert!(state.pending_segments.is_empty());
                events.push(format!("preview:{preview}"));
            }
            None => {}
        }
    }
    // The third decode changes nothing, and its preview still goes out.
    assert_eq!(
        events,
        [
            "preview:turn lift",
            "final:turn",
            "preview:left now",
            "preview:left now",
            "final:left now",
            "preview:",
        ]
    );
}

#[test]
fn consuming_previews_preserves_decodes_segments_and_completion_through_trims() {
    for (cap, batches, answers) in [
        (
            20_000,
            vec![loud_batch(); 3],
            vec!["one two", "one two three", "one two three four"],
        ),
        (
            200,
            vec![loud_batch(); 4],
            vec!["one two", "one two three", "three four", "three four five"],
        ),
        (
            20_000,
            vec![quiet_batch(); 7],
            vec![
                "one two", "one two", "one two", "one two", "one two", "one two", "one two",
            ],
        ),
        (
            20_000,
            vec![loud_batch(); 4],
            vec!["one two three", "one two", "", "one two four"],
        ),
    ] {
        let baseline = drive(cap, batches.clone(), &answers);
        let (mut recording, pace) = paced(batches);
        let mut state = AgreementState::new(cadence(cap), WindowOpening::Anywhere);
        let mut decode = scripted(&answers);
        let mut segments = Vec::new();
        let mut windows = Vec::new();
        let mut completed = None;
        while let Some(step) = state
            .next_with(&mut recording, &CancelToken::never(), true, |samples| {
                windows.push(samples.len());
                pace.advance();
                Ok(decode(samples))
            })
            .expect("script succeeds")
        {
            if matches!(step.update, Some(TranscriptUpdate::Provisional { .. })) {
                assert!(state.pending_segments.is_empty());
            }
            if let Some(TranscriptUpdate::Finalized(segment)) = step.update {
                segments.push(segment.into_text());
            }
            if let Some(transcript) = step.transcript {
                completed = Some(transcript.into_text());
            }
        }
        assert_eq!(segments, baseline.segments);
        assert_eq!(windows, baseline.windows);
        assert_eq!(completed, baseline.final_transcript);
    }
}

#[test]
fn a_repeated_word_tail_is_republished_after_commitment() {
    let (mut recording, pace) = paced(vec![loud_batch(); 3]);
    let mut state = AgreementState::new(cadence(20_000), WindowOpening::Anywhere);
    let mut decode = scripted(&["go", "go go", "go go home"]);
    let mut updates = Vec::new();
    for _ in 0..3 {
        let step = state
            .next_with(&mut recording, &CancelToken::never(), true, |samples| {
                pace.advance();
                Ok(decode(samples))
            })
            .expect("reads")
            .expect("update");
        updates.push(match step.update {
            Some(TranscriptUpdate::Finalized(segment)) => (Some(segment.into_text()), None),
            Some(TranscriptUpdate::Provisional { text: preview, .. }) => (None, Some(preview)),
            None => (None, None),
        });
    }
    assert_eq!(
        updates,
        [
            (None, Some("go".to_owned())),
            (Some("go".to_owned()), None),
            (None, Some("go".to_owned())),
        ]
    );
}

#[test]
fn cancellation_does_not_deliver_a_queued_preview() {
    let (mut recording, pace) = paced(vec![loud_batch(); 3]);
    let mut state = AgreementState::new(cadence(20_000), WindowOpening::Anywhere);
    let cancel = CancelToken::new();
    let mut decode = scripted(&["alpha beta", "alpha beta gamma", "alpha beta gamma"]);
    for _ in 0..2 {
        state
            .next_with(&mut recording, &cancel, true, |samples| {
                pace.advance();
                Ok(decode(samples))
            })
            .expect("script succeeds");
    }
    assert!(state.pending_preview.is_some());
    cancel.cancel();
    assert!(matches!(
        state.next_with(&mut recording, &cancel, true, |_| {
            panic!("cancelled operation cannot decode")
        }),
        Err(TranscriptionError::Cancelled)
    ));
}

/// A decoder that answers from a script, one answer per decode.
fn scripted(answers: &[&str]) -> impl FnMut(&[f32]) -> Hypothesis {
    let mut script: VecDeque<String> = answers.iter().map(|answer| answer.to_string()).collect();
    move |_| Hypothesis::new(script.pop_front().expect("the script covers every decode"))
}

/// A paced run: each decode releases the next batch.
fn drive(max_buffer_ms: usize, batches: Vec<Vec<i16>>, answers: &[&str]) -> Run {
    let (mut recording, pace) = paced(batches);
    run(
        AgreementState::new(cadence(max_buffer_ms), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        scripted(answers),
        |_| {},
    )
}

/// A run over a recording closed before the first read: every sample is
/// available at once, which is what a decode slower than its producer
/// sees.
fn drive_whole(samples: usize, max_buffer_ms: usize, answers: &[&str]) -> Run {
    let mut recording = recorded(&vec![0; samples]);
    run(
        AgreementState::new(cadence(max_buffer_ms), WindowOpening::Anywhere),
        &mut recording,
        None,
        scripted(answers),
        |_| {},
    )
}

mod agreement;

mod state;

mod trimming;

/// A decoder that reads its answer out of the audio itself, driven over
/// seeded random speech. The scripted tests above pin single behaviors;
/// these hunt what no script anticipates — duplication, reordering,
/// unbounded loss — across many trim and corruption patterns.
mod simulated;
