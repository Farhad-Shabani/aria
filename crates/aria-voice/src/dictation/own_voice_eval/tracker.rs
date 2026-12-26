use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use aria_kit::audio::{CANONICAL_SAMPLE_RATE, canonical_duration, canonical_samples};
use aria_kit::speaker::{Speaker, TurnFeed};
use aria_kit::voice_activity::SileroVad;
use serde::Serialize;
use serde_json::{Value, json};

use super::{Truth, source_regions};
use crate::config::SpeakerConfig;
use crate::speaker::VoiceprintTracker;
use aria_kit::audio::{
    AudioCapture, Inputs, RecordingMode, ReplayPace, Source, StopSignal, WavReplayCapture,
};

/// The judgment of the latest turn, as the tracker shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Judgment {
    Pending,
    Unverified,
    Owner,
    Other,
}

/// How much of the source audio the tracker let through, summed over turns.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub(super) struct Admitted {
    pub(super) owner_ms: f64,
    pub(super) owner_admitted_ms: f64,
    /// Another voice's audio where the owner is not speaking over it.
    pub(super) other_exclusive_ms: f64,
    pub(super) other_exclusive_admitted_ms: f64,
    pub(super) live_matching_ms: f64,
    pub(super) live_total_ms: f64,
    pub(super) owner_turns: usize,
    pub(super) owner_missed: usize,
    pub(super) other_turns: usize,
    pub(super) other_missed: usize,
}

#[derive(Debug, Default, Clone)]
pub(super) struct Timing {
    pub(super) owner_onset_ms: Vec<f64>,
    pub(super) other_detect_ms: Vec<f64>,
}

impl Timing {
    pub(super) fn add(&mut self, other: &Self) {
        self.owner_onset_ms.extend_from_slice(&other.owner_onset_ms);
        self.other_detect_ms
            .extend_from_slice(&other.other_detect_ms);
    }

    pub(super) fn owner_onset_p50(&self) -> String {
        median_ms(&self.owner_onset_ms)
    }

    pub(super) fn other_detect_p50(&self) -> String {
        median_ms(&self.other_detect_ms)
    }

    pub(super) fn quantile(values: &[f64], q: f64) -> Option<f64> {
        if values.is_empty() {
            return None;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let index = ((sorted.len() - 1) as f64 * q).round() as usize;
        Some(sorted[index])
    }
}

impl Admitted {
    pub(super) fn add(&mut self, other: &Self) {
        self.owner_ms += other.owner_ms;
        self.owner_admitted_ms += other.owner_admitted_ms;
        self.other_exclusive_ms += other.other_exclusive_ms;
        self.other_exclusive_admitted_ms += other.other_exclusive_admitted_ms;
        self.live_matching_ms += other.live_matching_ms;
        self.live_total_ms += other.live_total_ms;
        self.owner_turns += other.owner_turns;
        self.owner_missed += other.owner_missed;
        self.other_turns += other.other_turns;
        self.other_missed += other.other_missed;
    }

    pub(super) fn owner_kept(&self) -> String {
        percent(self.owner_admitted_ms, self.owner_ms)
    }

    pub(super) fn other_admitted(&self) -> String {
        percent(self.other_exclusive_admitted_ms, self.other_exclusive_ms)
    }

    pub(super) fn live_right(&self) -> String {
        percent(self.live_matching_ms, self.live_total_ms)
    }
}

fn ms(samples: u64) -> f64 {
    canonical_duration(samples).as_secs_f64() * 1_000.0
}

fn median_ms(values: &[f64]) -> String {
    Timing::quantile(values, 0.5).map_or_else(|| "-".into(), |ms| format!("{ms:.0}ms"))
}

fn percent(part: f64, whole: f64) -> String {
    if whole == 0.0 {
        return "-".into();
    }
    format!("{:.1}%", part / whole * 100.0)
}

pub(super) fn evaluate(
    speaker: &SpeakerConfig,
    wav: &Path,
    truth: &Truth,
) -> (Value, Admitted, Timing) {
    let capture = WavReplayCapture::new(Duration::from_secs(120), wav, ReplayPace::Immediate)
        .expect("the fixture is canonical PCM16 audio");
    let mut recording = capture
        .start(
            RecordingMode::UntilStopped,
            Source::Microphone(Inputs::Local),
            StopSignal::from_fn(|| false),
        )
        .expect("the fixture opens");
    let (mut diarizer, segmenter) = super::tracking_models(speaker);
    let from = recording.held_from();
    let speech = aria_kit::voice_activity::SpeechDetector::new(
        SileroVad::load().expect("silero loads"),
        from,
    );
    let tracker = VoiceprintTracker::owner_only(&mut diarizer, segmenter, from)
        .expect("the corpus enrolls an owner");
    let mut feed = TurnFeed::start(&mut recording, speech, Some(tracker));
    recording.fill().expect("the fixture finishes");
    assert_eq!(recording.held_from(), 0);
    let end = recording.held_to();
    assert!(end > 0, "the fixture contains audio");
    let step = canonical_samples(Duration::from_millis(100));
    let mut at = 0;
    let mut previous = None;
    let mut transitions = vec![(0, previous)];
    loop {
        at = (at + step).min(end);
        feed.hear_through(at);
        if at == end {
            feed.hear_rest();
        }
        let timeline = feed.timeline().expect("the tracker runs");
        assert!(!timeline.is_broken(), "speaker tracking failed");
        let state = timeline.speaking().map(|speaker| match speaker {
            Speaker::Owner(_) => Judgment::Owner,
            Speaker::Other(_) => Judgment::Other,
            Speaker::Unverified => Judgment::Unverified,
            Speaker::Pending(_) => Judgment::Pending,
        });
        if state != previous {
            transitions.push((at, state));
            previous = state;
        }
        if at == end {
            break;
        }
    }
    let timeline = feed.timeline().expect("the tracker runs").clone();
    drop(feed);
    assert_eq!(timeline.reached(), end);
    assert!(!matches!(timeline.speaking(), Some(Speaker::Pending(_))));
    let regions: Vec<_> = source_regions(truth)
        .into_iter()
        .map(|(span, owner)| (source_span(span.start, span.end, end), owner))
        .collect();
    let admitted = |span: &Range<u64>| {
        timeline
            .admitted_audio(
                &recording.samples()[span.start as usize..span.end as usize],
                span.start,
            )
            .samples
            .len() as u64
    };
    let mut total = Admitted::default();
    let mut timing = Timing::default();
    let turns: Vec<Value> = truth
        .turns
        .iter()
        .map(|turn| {
            let span = source_span(turn.start, turn.end, end);
            let source_samples = span.end - span.start;
            let admitted_samples = admitted(&span);
            let exclusive = other_exclusive(&span, turn.owner, &regions);
            let exclusive_samples: u64 = exclusive.iter().map(|span| span.end - span.start).sum();
            let exclusive_admitted: u64 = exclusive.iter().map(&admitted).sum();
            let live = live_regions(&span, &regions, &transitions);
            if turn.owner {
                let role_live =
                    live_for_spans(std::slice::from_ref(&span), Judgment::Owner, &transitions);
                total.owner_ms += ms(source_samples);
                total.owner_admitted_ms += ms(admitted_samples);
                total.live_total_ms += ms(source_samples);
                total.live_matching_ms += role_live.matching_role_ms;
                total.owner_turns += 1;
                if let Some(delay) = role_live.first_matching_role_delay_ms {
                    timing.owner_onset_ms.push(delay);
                } else {
                    total.owner_missed += 1;
                }
            } else {
                total.other_exclusive_ms += ms(exclusive_samples);
                total.other_exclusive_admitted_ms += ms(exclusive_admitted);
                if exclusive_samples > 0 {
                    let role_live = live_for_spans(&exclusive, Judgment::Other, &transitions);
                    total.live_total_ms += ms(exclusive_samples);
                    total.live_matching_ms += role_live.matching_role_ms;
                    total.other_turns += 1;
                    if let Some(delay) = role_live.first_matching_role_delay_ms {
                        timing.other_detect_ms.push(delay);
                    } else {
                        total.other_missed += 1;
                    }
                }
            }
            json!({
                "owner": turn.owner,
                "source_ms": ms(source_samples),
                "admitted_ms": ms(admitted_samples),
                "other_exclusive_ms": ms(exclusive_samples),
                "other_exclusive_admitted_ms": ms(exclusive_admitted),
                "owner_overlap_ms": if turn.owner { 0.0 } else {
                    ms(source_samples - exclusive_samples)
                },
                "live": live,
            })
        })
        .collect();
    assert!(
        !turns.is_empty(),
        "the fixture has labeled source intervals"
    );
    let transitions: Vec<Value> = transitions
        .into_iter()
        .map(|(at, state)| {
            json!({
                "at_ms": ms(at),
                "state": state,
            })
        })
        .collect();
    let tracking = json!({
        "metric": "source_intervals_including_silence",
        "attribution": "owner_precedes_other_during_overlap",
        "turns": turns,
        "transitions": transitions,
    });
    (tracking, total, timing)
}

fn other_exclusive(
    span: &Range<u64>,
    owner: bool,
    regions: &[(Range<u64>, bool)],
) -> Vec<Range<u64>> {
    if owner {
        return Vec::new();
    }
    regions
        .iter()
        .filter_map(|(region, owner)| {
            let from = span.start.max(region.start);
            let to = span.end.min(region.end);
            (!owner && from < to).then_some(from..to)
        })
        .collect()
}

struct LiveSummary {
    matching_role_ms: f64,
    first_matching_role_delay_ms: Option<f64>,
}

fn live_for_spans(
    spans: &[Range<u64>],
    expected: Judgment,
    transitions: &[(u64, Option<Judgment>)],
) -> LiveSummary {
    let Some(origin) = spans.first().map(|span| span.start) else {
        return LiveSummary {
            matching_role_ms: 0.0,
            first_matching_role_delay_ms: None,
        };
    };
    let end = spans.last().map_or(origin, |span| span.end);
    let mut matching = 0;
    let mut first = None;
    for (index, &(changed, state)) in transitions.iter().enumerate() {
        let next = transitions.get(index + 1).map_or(end, |&(at, _)| at);
        if state != Some(expected) {
            continue;
        }
        for span in spans {
            let from = changed.max(span.start);
            let to = next.min(span.end);
            if to > from {
                matching += to - from;
                first.get_or_insert(from - origin);
            }
        }
    }
    LiveSummary {
        matching_role_ms: ms(matching),
        first_matching_role_delay_ms: first.map(ms),
    }
}

fn live_regions(
    span: &Range<u64>,
    regions: &[(Range<u64>, bool)],
    transitions: &[(u64, Option<Judgment>)],
) -> Value {
    let mut matching = 0;
    let mut first = None;
    let mut changes = 0;
    for (index, &(changed, state)) in transitions.iter().enumerate() {
        if index > 0 && span.contains(&changed) {
            changes += 1;
        }
        let next = transitions.get(index + 1).map_or(span.end, |&(at, _)| at);
        for (region, owner) in regions {
            let expected = Some(if *owner {
                Judgment::Owner
            } else {
                Judgment::Other
            });
            let from = changed.max(span.start).max(region.start);
            let to = next.min(span.end).min(region.end);
            if to > from && state == expected {
                matching += to - from;
                first.get_or_insert(from - span.start);
            }
        }
    }
    json!({
        "matching_role_ms": ms(matching),
        "first_matching_role_delay_ms": first.map(ms),
        "state_changes": changes,
    })
}

fn source_span(start: f64, end: f64, samples: u64) -> Range<u64> {
    let sample = |seconds: f64| (seconds * f64::from(CANONICAL_SAMPLE_RATE)).round() as u64;
    let span = sample(start)..sample(end);
    assert!(
        span.start < span.end && span.end <= samples,
        "truth fits the fixture"
    );
    span
}

#[test]
fn live_scores_distinguish_a_brief_match_from_never_matching() {
    let sample = |ms| canonical_samples(Duration::from_millis(ms));
    let transitions = [
        (0, None),
        (sample(100), Some(Judgment::Other)),
        (sample(200), Some(Judgment::Owner)),
        (sample(250), Some(Judgment::Other)),
    ];
    assert_eq!(
        live_regions(
            &(sample(100)..sample(400)),
            &[(sample(100)..sample(400), true)],
            &transitions,
        ),
        json!({
            "matching_role_ms": 50.0,
            "first_matching_role_delay_ms": 100.0,
            "state_changes": 3,
        })
    );
    assert_eq!(
        live_regions(
            &(sample(400)..sample(600)),
            &[(sample(400)..sample(600), true)],
            &transitions,
        ),
        json!({
            "matching_role_ms": 0.0,
            "first_matching_role_delay_ms": null,
            "state_changes": 0,
        })
    );
    assert_eq!(
        live_regions(
            &(sample(225)..sample(250)),
            &[(sample(225)..sample(250), true)],
            &transitions,
        ),
        json!({
            "matching_role_ms": 25.0,
            "first_matching_role_delay_ms": 0.0,
            "state_changes": 0,
        })
    );
}

#[test]
fn overlap_is_owner_present_and_only_other_exclusive_time_can_be_typed() {
    let regions = [(0..10, false), (10..20, true), (20..30, false)];
    assert_eq!(
        other_exclusive(&(0..30), false, &regions),
        vec![0..10, 20..30]
    );
    assert_eq!(
        other_exclusive(&(5..25), false, &regions),
        vec![5..10, 20..25]
    );
    assert!(other_exclusive(&(10..20), true, &regions).is_empty());
    let transitions = [
        (0, Some(Judgment::Other)),
        (10, Some(Judgment::Owner)),
        (20, Some(Judgment::Other)),
    ];
    assert_eq!(
        live_regions(&(0..30), &regions, &transitions),
        json!({
            "matching_role_ms": canonical_duration(30).as_secs_f64() * 1_000.0,
            "first_matching_role_delay_ms": 0.0,
            "state_changes": 2,
        })
    );
    let sample = |ms| canonical_samples(Duration::from_millis(ms));
    let other_only = other_exclusive(
        &(sample(0)..sample(300)),
        false,
        &[
            (sample(0)..sample(100), true),
            (sample(100)..sample(300), false),
        ],
    );
    let owner_only_transitions = [(0, Some(Judgment::Owner))];
    let summary = live_for_spans(&other_only, Judgment::Other, &owner_only_transitions);
    assert_eq!(summary.matching_role_ms, 0.0);
    assert_eq!(summary.first_matching_role_delay_ms, None);
}
