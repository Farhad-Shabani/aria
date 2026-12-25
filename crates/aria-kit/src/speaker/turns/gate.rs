//! Which decoded words a session lets out, decided against the timeline.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use super::{Tally, Timeline};
use crate::audio::canonical_samples;
#[cfg(feature = "latency-bench")]
use crate::marks;
use crate::speaker::Label;
use crate::transcription::{DroppedWords, Heard, HeardBoundary};
use crate::voice_activity::SpeechMap;

/// Under [`Admission::Spoken`], a segment with less speech than this, whose
/// segment before it had less too, is music or noise. Unless its utterance
/// holds this much: a short word said on its own decode is still speech.
/// Until its utterance closes, it waits for the utterance to reach this.
const MIN_SPEECH_SAMPLES: u64 = canonical_samples(Duration::from_millis(200));

/// Which words a session lets out. The tracker reads it to know what to
/// judge, and the gate reads it to know what to release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Only words in turns judged the owner's, or too short to judge.
    OwnerOnly,
    /// Every word, named when an enrolled voice was heard in it.
    Everyone,
    /// Every word spoken: a segment with no speech under it is dropped.
    Spoken,
}

/// Holds decoded segments until the timeline decides them.
pub struct Gate {
    admission: Admission,
    /// Where the recording starts in the stream.
    from: u64,
    held: VecDeque<Heard>,
    provisional: Option<Provisional>,
    /// Speech under the last segment judged by its speech. A segment short
    /// of speech still passes when this was enough: decode windows lag the
    /// words at a boundary.
    previous_speech: u64,
    /// A whole segment was dropped since the last release, so the next
    /// one's reading describes words that never went out.
    dropped_since_release: bool,
    /// The last release lost its last words, so a mark the next one's
    /// reading carries is on a word that never went out.
    tail_dropped: bool,
}

/// The decoder's latest provisional text.
struct Provisional {
    text: String,
    source_window: Option<Range<u64>>,
    decoded_to: u64,
}

/// A segment let out, and the voice it was heard in.
pub struct Released {
    pub heard: Heard,
    pub speaker: Option<Label>,
    /// The unit-norm embedding of its audio, when the tracker numbers voices.
    pub embedding: Option<Vec<f32>>,
}

impl Released {
    fn new(heard: Heard, timeline: &Timeline) -> Self {
        Self {
            speaker: timeline.label(&heard.window).cloned(),
            embedding: timeline.embedding(&heard.window),
            heard,
        }
    }
}

/// What may go out now. Segments still undecided stay held.
#[derive(Default)]
pub struct Decision {
    pub released: Vec<Released>,
    /// Whole segments kept out: in another voice, or with no speech.
    pub dropped: Vec<Heard>,
    /// The provisional text to show, empty to hide it. `None` while the
    /// decoder has none since its last finalized segment.
    pub preview: Option<String>,
}

impl Gate {
    /// `from` is where the recording starts in the stream.
    pub fn new(admission: Admission, from: u64) -> Self {
        Self {
            admission,
            from,
            held: VecDeque::new(),
            provisional: None,
            previous_speech: 0,
            dropped_since_release: false,
            tail_dropped: false,
        }
    }

    pub fn admission(&self) -> Admission {
        self.admission
    }

    /// Where the oldest held segment's audio starts, while one is held.
    pub fn undecided_from(&self) -> Option<u64> {
        self.held.front().map(|heard| heard.window.start)
    }

    /// Whether the decoder wrote words the gate hasn't let out: a held
    /// segment, or provisional text, shown or not.
    pub fn has_undecided_words(&self) -> bool {
        let provisional = self
            .provisional
            .as_ref()
            .is_some_and(|provisional| !provisional.text.trim().is_empty());
        provisional || !self.held.is_empty()
    }

    /// A finalized segment joins the queue. It replaces the provisional text it came from.
    pub fn hold(&mut self, heard: Heard) {
        self.provisional = None;
        self.held.push_back(heard);
    }

    /// The decoder's latest provisional text replaces the last.
    pub fn propose(&mut self, text: String, source_window: Option<Range<u64>>, decoded_to: u64) {
        self.provisional = Some(Provisional {
            text,
            source_window,
            decoded_to,
        });
    }

    /// Decides what the timeline and the speech map allow out now. The
    /// preview is judged before the release, against the segments held when
    /// it was asked for. Without a speech map, every recording counts as
    /// speech.
    pub fn decide(&mut self, timeline: &Timeline, speech: Option<&SpeechMap>) -> Decision {
        let mut decision = Decision {
            preview: self.preview(timeline),
            ..Decision::default()
        };
        match self.admission {
            Admission::Everyone => decision.released.extend(
                self.held
                    .drain(..)
                    .map(|heard| Released::new(heard, timeline)),
            ),
            Admission::OwnerOnly => self.release_owner(timeline, &mut decision),
            Admission::Spoken => self.release_spoken(timeline, speech, &mut decision),
        }
        #[cfg(feature = "latency-bench")]
        for released in &decision.released {
            marks::released(released.heard.segment.word_ordinals());
        }
        decision
    }

    /// Releases segments with speech under them, in order, once the speech
    /// map has scored their audio.
    fn release_spoken(
        &mut self,
        timeline: &Timeline,
        speech: Option<&SpeechMap>,
        decision: &mut Decision,
    ) {
        while let Some(heard) = self.held.pop_front() {
            // A map that could not be judged counts as speech.
            let spoken = match speech.filter(|speech| !speech.is_broken()) {
                None => true,
                Some(speech) => {
                    if heard.window.end > speech.reached() && !speech.is_finished() {
                        self.held.push_front(heard);
                        break;
                    }
                    let heard_speech = speech.speech(&heard.window);
                    let utterance = (heard_speech > 0)
                        .then(|| utterance_speech(speech, &heard.window))
                        .flatten();
                    let enough = heard_speech.max(self.previous_speech) >= MIN_SPEECH_SAMPLES
                        || utterance.is_some_and(|(held, _)| held >= MIN_SPEECH_SAMPLES);
                    if !enough && utterance.is_some_and(|(_, open)| open) {
                        self.held.push_front(heard);
                        break;
                    }
                    self.previous_speech = heard_speech;
                    enough
                }
            };
            if spoken {
                let mut heard = heard;
                if std::mem::take(&mut self.dropped_since_release) {
                    heard.segment = heard
                        .segment
                        .with_boundary_before(HeardBoundary::Unknown)
                        .with_dropped_words(DroppedWords::Before);
                }
                decision.released.push(Released::new(heard, timeline));
            } else {
                tracing::debug!("a segment with no speech under it was dropped");
                decision.dropped.push(heard);
                self.dropped_since_release = true;
            }
        }
    }

    /// Releases admitted words in order; broken tracking discards the queue.
    fn release_owner(&mut self, timeline: &Timeline, decision: &mut Decision) {
        while let Some(heard) = self.held.pop_front() {
            if timeline.is_broken() {
                tracing::debug!("segment not delivered: nothing can be judged");
                decision.dropped.push(heard);
                self.dropped_since_release = true;
                continue;
            }
            let Some(keep) = word_admissions(timeline, &heard, self.from) else {
                self.held.push_front(heard);
                break;
            };
            let runs = kept_runs(&keep);
            if runs.is_empty() {
                tracing::debug!("segment in another voice not delivered");
                decision.dropped.push(heard);
                self.dropped_since_release = true;
                continue;
            }
            for run in runs {
                let kept: Vec<bool> = (0..keep.len()).map(|word| run.contains(&word)).collect();
                let Some(mut segment) = heard.segment.keeping(&kept) else {
                    continue;
                };
                let segment_dropped = std::mem::take(&mut self.dropped_since_release);
                let tail_dropped = std::mem::take(&mut self.tail_dropped);
                if segment_dropped {
                    segment = segment.with_boundary_before(HeardBoundary::Unknown);
                } else if tail_dropped {
                    let before = segment.boundary_before().clone().unmarked();
                    segment = segment.with_boundary_before(before);
                }
                if segment_dropped || tail_dropped || run.start > 0 {
                    segment = segment.with_dropped_words(DroppedWords::Before);
                }
                let (span, window) = if segment.word_spans().is_some() {
                    let span = segment.span();
                    let window = span.clone().unwrap_or_else(|| heard.window.clone());
                    (span, window)
                } else {
                    (heard.span.clone(), heard.window.clone())
                };
                let released = Heard {
                    segment,
                    span,
                    window,
                };
                decision.released.push(Released::new(released, timeline));
            }
            self.tail_dropped = heard.segment.word_spans().is_some() && keep.last() == Some(&false);
        }
    }

    fn preview(&self, timeline: &Timeline) -> Option<String> {
        let provisional = self.provisional.as_ref()?;
        Some(match self.admission {
            Admission::Everyone | Admission::Spoken => provisional.text.clone(),
            Admission::OwnerOnly => self
                .owner_preview(timeline, provisional)
                .unwrap_or_default(),
        })
    }

    /// The held words and the provisional text after them, while every one of them
    /// sits in the owner's speech so far.
    fn owner_preview(&self, timeline: &Timeline, provisional: &Provisional) -> Option<String> {
        let decoded_to = provisional.decoded_to;
        if timeline.is_broken() || timeline.reached < decoded_to {
            return None;
        }
        let fallback = self.from..decoded_to;
        let source = provisional.source_window.as_ref().unwrap_or(&fallback);
        if source.start < self.from || source.start > source.end || source.end > decoded_to {
            return None;
        }
        let provisional_owner = provisional.text.is_empty() || timeline.admitted_so_far(source);
        let held_owner = self
            .held
            .iter()
            .all(|heard| timeline.admitted_so_far(&heard.window));
        if !provisional_owner || !held_owner {
            return None;
        }
        let words: Vec<&str> = self
            .held
            .iter()
            .map(|heard| heard.segment.as_str())
            .chain([provisional.text.as_str()])
            .filter(|text| !text.is_empty())
            .collect();
        Some(words.join(" "))
    }
}

/// The most speech so far in an utterance with speech under `window`, and
/// whether one of those utterances may still go on. An utterance whose
/// closing silence alone the window overlaps lent the window none of its
/// speech.
fn utterance_speech(speech: &SpeechMap, window: &Range<u64>) -> Option<(u64, bool)> {
    let mut found: Option<(u64, bool)> = None;
    let mut at = window.start;
    while let Some(utterance) = speech
        .utterance_after(at)
        .filter(|utterance| utterance.start() < window.end)
    {
        let end = utterance.end();
        let spoken = utterance.start()..end.unwrap_or(speech.reached());
        let under = window.start.max(spoken.start)..window.end.min(spoken.end);
        if speech.speech(&under) > 0 {
            let held = speech.speech(&spoken);
            let open = end.is_none() && !speech.is_finished();
            found = Some(found.map_or((held, open), |(most, any_open)| {
                (most.max(held), any_open || open)
            }));
        }
        let Some(end) = end else { break };
        at = end;
    }
    found
}

fn word_admissions(timeline: &Timeline, heard: &Heard, from: u64) -> Option<Vec<bool>> {
    let source = heard.segment.source_window();
    match heard.segment.word_spans() {
        Some(words) => words
            .iter()
            .map(|word| word_admission(timeline, word, source.as_ref(), from))
            .collect(),
        None => timeline
            .wholly_admitted(&heard.window)
            .map(|owner| vec![owner]),
    }
}

fn kept_runs(keep: &[bool]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for word in (0..keep.len()).filter(|word| keep[*word]) {
        match runs.last_mut().filter(|run| run.end == word) {
            Some(run) => run.end += 1,
            None => runs.push(word..word + 1),
        }
    }
    runs
}

fn word_admission(
    timeline: &Timeline,
    word: &Range<u64>,
    source: Option<&Range<u64>>,
    from: u64,
) -> Option<bool> {
    let admitted = timeline.admission(word)?;
    if admitted
        || word.start >= timeline.reached
        || word.end > timeline.reached
        || !timeline.tally(word).is_some_and(Tally::is_empty)
    {
        return Some(admitted);
    }
    let Some(source) = source.filter(|source| source.start >= from && covers(source, word)) else {
        return Some(false);
    };
    // A coarse word timestamp can miss speech that its decode window contains.
    timeline.wholly_admitted(source)
}

fn covers(source: &Range<u64>, word: &Range<u64>) -> bool {
    source.start <= word.start && word.start < source.end && word.end <= source.end
}

#[cfg(test)]
mod tests {
    use super::super::{Judgment, Turn};
    use super::*;
    use crate::speaker::turns::testing::*;
    use crate::voice_activity::{Progress, SpeechDetector};

    #[test]
    fn spoken_admission_drops_segments_without_speech_under_them() {
        let mut speech = SpeechDetector::new(Loud, 0);
        speech
            .hear(&audio(&[(OWN_LEVEL, 1.0), (0.0, 2.0)]))
            .unwrap();
        let mut gate = Gate::new(Admission::Spoken, 0);
        gate.hold(heard_text("hello", seconds(0.0, 1.0)));
        // Silent, but the segment before it held speech.
        gate.hold(heard_text("tail", seconds(1.0, 1.5)));
        gate.hold(heard_text("noise", seconds(1.5, 2.5)));
        // Past what the detector has scored.
        gate.hold(heard_text("later", seconds(2.5, 3.5)));

        let decision = gate.decide(&Timeline::default(), Some(speech.map()));
        let texts = |segments: Vec<&Heard>| -> Vec<String> {
            segments
                .into_iter()
                .map(|heard| heard.segment.as_str().to_owned())
                .collect()
        };

        assert_eq!(
            texts(
                decision
                    .released
                    .iter()
                    .map(|released| &released.heard)
                    .collect()
            ),
            ["hello", "tail"]
        );
        assert_eq!(texts(decision.dropped.iter().collect()), ["noise"]);
        assert!(gate.undecided_from().is_some());
    }

    #[test]
    fn a_spoken_segment_after_a_dropped_one_loses_its_reading_of_the_dropped_words() {
        let mut speech = SpeechDetector::new(Loud, 0);
        speech
            .hear(&audio(&[(OWN_LEVEL, 1.0), (0.0, 2.0), (OWN_LEVEL, 1.0)]))
            .unwrap();
        speech.finish();
        let mut gate = Gate::new(Admission::Spoken, 0);
        let went_on = |text, window| {
            let mut heard = heard_text(text, window);
            heard.segment = heard.segment.with_boundary_before(HeardBoundary::GoesOn);
            heard
        };
        gate.hold(heard_text("It ended.", seconds(0.0, 1.0)));
        gate.hold(went_on("tail", seconds(1.0, 1.5)));
        gate.hold(heard_text("noise", seconds(1.5, 2.5)));
        // Read against "noise", which never goes out.
        gate.hold(went_on("next thing", seconds(3.0, 4.0)));

        let decision = gate.decide(&Timeline::default(), Some(speech.map()));
        let readings: Vec<_> = decision
            .released
            .iter()
            .map(|released| {
                (
                    released.heard.segment.as_str(),
                    released.heard.segment.sentence_ended_before(),
                )
            })
            .collect();

        assert_eq!(
            readings,
            [
                ("It ended.", None),
                ("tail", Some(false)),
                ("next thing", None)
            ]
        );
    }

    #[test]
    fn spoken_admission_keeps_short_words_said_inside_an_utterance() {
        let mut speech = SpeechDetector::new(Loud, 0);
        speech
            .hear(&audio(&[(OWN_LEVEL, 2.0), (0.0, 1.0)]))
            .unwrap();
        let mut gate = Gate::new(Admission::Spoken, 0);
        // Words confirmed one decode apart, each shorter than the minimum.
        gate.hold(heard_text("but", seconds(1.0, 1.1)));
        gate.hold(heard_text("not", seconds(1.1, 1.2)));

        let decision = gate.decide(&Timeline::default(), Some(speech.map()));

        let released: Vec<_> = decision
            .released
            .iter()
            .map(|released| released.heard.segment.as_str())
            .collect();
        assert_eq!(released, ["but", "not"]);
        assert!(decision.dropped.is_empty());
    }

    #[test]
    fn spoken_admission_judges_a_short_word_by_its_whole_utterance() {
        let mut speech = SpeechDetector::new(Loud, 0);
        speech
            .hear(&audio(&[(0.0, 1.0), (OWN_LEVEL, 0.1), (0.0, 0.3)]))
            .unwrap();
        let mut gate = Gate::new(Admission::Spoken, 0);
        gate.hold(heard_text("so", seconds(1.0, 1.1)));

        // Decided in the pause, before the utterance goes on.
        let paused = gate.decide(&Timeline::default(), Some(speech.map()));
        speech
            .hear(&audio(&[(0.0, 0.2), (OWN_LEVEL, 0.2), (0.0, 1.0)]))
            .unwrap();
        let resumed = gate.decide(&Timeline::default(), Some(speech.map()));

        assert!(paused.dropped.is_empty() && resumed.dropped.is_empty());
        let released: Vec<_> = [paused, resumed]
            .iter()
            .flat_map(|decision| &decision.released)
            .map(|released| released.heard.segment.as_str().to_owned())
            .collect();
        assert_eq!(released, ["so"]);
    }

    #[test]
    fn spoken_admission_judges_a_short_word_by_the_utterance_its_speech_is_in() {
        let mut speech = SpeechDetector::new(Loud, 0);
        speech
            .hear(&audio(&[
                (OWN_LEVEL, 0.4),
                (0.0, 0.75),
                (OWN_LEVEL, 0.06),
                (0.0, 1.0),
            ]))
            .unwrap();
        let mut gate = Gate::new(Admission::Spoken, 0);
        // Over the transient, starting inside the first utterance's closing
        // silence.
        gate.hold(heard_text("yes", seconds(1.08, 1.21)));

        let decision = gate.decide(&Timeline::default(), Some(speech.map()));

        assert!(decision.released.is_empty());
        assert_eq!(decision.dropped.len(), 1);
    }

    #[test]
    fn source_admission_does_not_rescue_missing_or_rejected_evidence() {
        let owner = finished_timeline(&[(6_144..24_064, Judgment::Owner)], 25_600);
        let mut mixed = owner.clone();
        mixed.turns.push(Turn {
            span: 24_064..25_600,
            judgment: Judgment::Other,
        });
        let silent = Timeline {
            turns: Vec::new(),
            ..owner.clone()
        };
        let broken = Timeline {
            progress: Progress::Broken,
            ..owner.clone()
        };
        for (timeline, word, source) in [
            (owner.clone(), 2_560..5_120, None),
            (owner.clone(), 25_600..25_600, Some(0..25_600)),
            (owner, 2_560..5_120, Some(0..26_000)),
            (mixed, 2_560..5_120, Some(0..25_600)),
            (silent, 2_560..5_120, Some(0..25_600)),
            (broken, 2_560..5_120, Some(0..25_600)),
        ] {
            let mut held = Gate::new(Admission::OwnerOnly, 0);
            held.hold(timed_heard(word, source));
            let decision = held.decide(&timeline, None);
            assert!(decision.released.is_empty());
            assert_eq!(decision.dropped.len(), 1);
        }
    }

    #[test]
    fn source_admission_does_not_reach_before_the_tracking_origin() {
        let timeline = finished_timeline(&[(20_000..30_000, Judgment::Owner)], 32_000);
        let mut held = Gate::new(Admission::OwnerOnly, 16_000);
        held.hold(timed_heard(2_560..5_120, Some(0..32_000)));

        assert!(release(&mut held, &timeline).is_empty());

        let mut held = Gate::new(Admission::OwnerOnly, 16_000);
        held.hold(timed_heard(17_000..18_000, Some(16_000..32_000)));
        assert_eq!(release(&mut held, &timeline).len(), 1);
    }

    #[test]
    fn source_admission_waits_for_its_pending_turn() {
        let mut timeline = Timeline {
            turns: vec![Turn {
                span: 6_144..24_064,
                judgment: Judgment::Pending,
            }],
            reached: 25_600,
            open: true,
            stable_to: 5_120,
            ..Timeline::default()
        };
        let mut held = Gate::new(Admission::OwnerOnly, 0);
        held.hold(timed_heard(2_560..5_120, Some(0..25_600)));
        assert!(release(&mut held, &timeline).is_empty());
        assert!(held.undecided_from().is_some());

        timeline.turns[0].judgment = Judgment::Unverified;
        timeline.open = false;
        timeline.progress = Progress::Finished;
        assert_eq!(release(&mut held, &timeline).len(), 1);
    }

    #[test]
    fn a_preview_kept_from_view_still_counts_as_undecided_words() {
        let timeline = Timeline {
            turns: vec![Turn {
                span: 0..16_000,
                judgment: Judgment::Pending,
            }],
            reached: 16_000,
            open: true,
            ..Timeline::default()
        };
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        assert!(!gate.has_undecided_words());

        gate.propose("one".to_owned(), Some(0..16_000), 16_000);
        assert_eq!(gate.decide(&timeline, None).preview.as_deref(), Some(""));
        assert!(gate.has_undecided_words());

        gate.propose(String::new(), None, 16_000);
        assert!(!gate.has_undecided_words());
    }

    #[test]
    fn a_word_clipped_to_the_opening_belongs_to_the_turn_starting_there() {
        for (first, second, keep) in [
            (Judgment::Owner, Judgment::Other, false),
            (Judgment::Other, Judgment::Owner, true),
        ] {
            let timeline = finished_timeline(&[(0..8_000, first), (8_000..24_000, second)], 24_000);
            let mut gate = Gate::new(Admission::OwnerOnly, 0);
            gate.hold(timed_heard(8_000..8_000, Some(8_000..24_000)));
            assert_eq!(release(&mut gate, &timeline).len(), usize::from(keep));
        }
    }

    #[test]
    fn sentence_punctuation_does_not_move_an_owner_word_into_a_guest_turn() {
        use crate::transcription::{TimedWord, TranscriptSegment, word_timings};

        let timeline = finished_timeline(
            &[
                (seconds(0.0, 0.3), Judgment::Owner),
                (seconds(0.3, 1.0), Judgment::Other),
            ],
            SECOND as u64,
        );
        let words = word_timings([
            (
                " own",
                TimedWord {
                    start: 0.0,
                    end: 0.2,
                },
            ),
            (
                "er",
                TimedWord {
                    start: 0.2,
                    end: 0.4,
                },
            ),
            (
                ".",
                TimedWord {
                    start: 0.4,
                    end: 0.8,
                },
            ),
            (
                " guest",
                TimedWord {
                    start: 0.8,
                    end: 1.0,
                },
            ),
        ]);
        let segment = TranscriptSegment::new("owner. guest", Some(seconds(0.0, 1.0)))
            .unwrap()
            .with_word_spans(
                words
                    .iter()
                    .map(|word| word.span_from(0).unwrap())
                    .collect(),
            )
            .unwrap();
        let mut held = Gate::new(Admission::OwnerOnly, 0);
        held.hold(Heard {
            span: segment.span(),
            window: seconds(0.0, 1.0),
            segment,
        });
        let released = release(&mut held, &timeline);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].segment.as_str(), "owner.");
    }

    #[test]
    fn a_release_after_a_dropped_segment_forgets_its_sentence_reading() {
        let timeline = finished_timeline(
            &[
                (seconds(0.0, 5.5), Judgment::Other),
                (seconds(5.5, 8.0), Judgment::Owner),
            ],
            8 * SECOND as u64,
        );
        let mut held = Gate::new(Admission::OwnerOnly, 0);
        held.hold(heard_text("before", seconds(5.0, 5.5)));
        let mut owner = heard_text("owner", seconds(6.0, 7.0));
        owner.segment = owner.segment.with_boundary_before(HeardBoundary::GoesOn);
        held.hold(owner);

        let decision = held.decide(&timeline, None);

        let released: Vec<&str> = decision
            .released
            .iter()
            .map(|released| released.heard.segment.as_str())
            .collect();
        let dropped: Vec<&str> = decision
            .dropped
            .iter()
            .map(|heard| heard.segment.as_str())
            .collect();
        assert_eq!(released, ["owner"]);
        assert_eq!(dropped, ["before"]);
        assert_eq!(
            decision.released[0].heard.segment.sentence_ended_before(),
            None
        );
    }

    #[test]
    fn words_around_another_voice_go_out_apart() {
        use crate::transcription::TranscriptSegment;

        let timeline = finished_timeline(
            &[
                (seconds(0.0, 1.0), Judgment::Owner),
                (seconds(1.0, 2.0), Judgment::Other),
                (seconds(2.0, 3.0), Judgment::Owner),
            ],
            3 * SECOND as u64,
        );
        let segment = TranscriptSegment::new("like it really it works", Some(seconds(0.0, 2.8)))
            .unwrap()
            .with_word_spans(vec![
                seconds(0.0, 0.4),
                seconds(0.4, 0.9),
                seconds(1.2, 1.8),
                seconds(2.1, 2.4),
                seconds(2.4, 2.8),
            ])
            .unwrap()
            .with_boundary_before(HeardBoundary::GoesOn);
        let mut held = Gate::new(Admission::OwnerOnly, 0);
        held.hold(Heard {
            span: segment.span(),
            window: seconds(0.0, 3.0),
            segment,
        });

        let released: Vec<_> = release(&mut held, &timeline)
            .iter()
            .map(|heard| {
                let segment = &heard.segment;
                (
                    segment.as_str().to_owned(),
                    segment.boundary_before().clone(),
                    segment.dropped_words(),
                    heard.window.clone(),
                )
            })
            .collect();

        assert_eq!(
            released,
            [
                (
                    "like it".to_owned(),
                    HeardBoundary::GoesOn,
                    DroppedWords::Nowhere,
                    seconds(0.0, 0.9)
                ),
                (
                    "it works".to_owned(),
                    HeardBoundary::Unknown,
                    DroppedWords::Before,
                    seconds(2.1, 2.8)
                ),
            ]
        );
    }

    #[test]
    fn a_release_after_dropped_words_says_so() {
        let timeline = finished_timeline(
            &[
                (seconds(0.0, 2.0), Judgment::Owner),
                (seconds(2.0, 3.0), Judgment::Other),
                (seconds(3.0, 5.0), Judgment::Owner),
            ],
            5 * SECOND as u64,
        );
        let mut held = Gate::new(Admission::OwnerOnly, 0);
        held.hold(heard_text("I like it", seconds(0.0, 1.0)));
        held.hold(heard_text("a lot", seconds(1.0, 1.8)));
        held.hold(heard_text("really", seconds(2.2, 2.8)));
        held.hold(heard_text("it works", seconds(3.2, 4.0)));
        held.hold(heard_text("well", seconds(4.0, 4.8)));

        let released: Vec<_> = release(&mut held, &timeline)
            .iter()
            .map(|heard| {
                let segment = &heard.segment;
                (segment.as_str().to_owned(), segment.dropped_words())
            })
            .collect();

        assert_eq!(
            released,
            [
                ("I like it".to_owned(), DroppedWords::Nowhere),
                ("a lot".to_owned(), DroppedWords::Nowhere),
                ("it works".to_owned(), DroppedWords::Before),
                ("well".to_owned(), DroppedWords::Nowhere),
            ]
        );
    }

    #[test]
    fn a_release_after_a_segment_lost_its_last_words_loses_the_mark_read_on_them() {
        use crate::transcription::{ClosingMark, MarkedWord, TranscriptSegment};

        let timeline = finished_timeline(
            &[
                (seconds(0.0, 1.0), Judgment::Owner),
                (seconds(1.0, 2.0), Judgment::Other),
                (seconds(2.0, 3.0), Judgment::Owner),
            ],
            3 * SECOND as u64,
        );
        let timed = |text: &str, words: Vec<std::ops::Range<u64>>, window: std::ops::Range<u64>| {
            let segment = TranscriptSegment::new(text, Some(window.clone()))
                .unwrap()
                .with_word_spans(words)
                .unwrap();
            Heard {
                span: segment.span(),
                window,
                segment,
            }
        };
        let mut held = Gate::new(Admission::OwnerOnly, 0);
        held.hold(timed(
            "I said no no",
            vec![
                seconds(0.0, 0.3),
                seconds(0.3, 0.6),
                seconds(0.6, 0.9),
                seconds(1.2, 1.8),
            ],
            seconds(0.0, 1.8),
        ));
        // Read against the guest's "no!", which never goes out. The owner's
        // last word is spelled the same, so only the gate can tell them apart.
        let mut left = timed("left", vec![seconds(2.2, 2.8)], seconds(2.2, 2.8));
        left.segment = left
            .segment
            .with_boundary_before(HeardBoundary::Marked(MarkedWord::new(
                "no",
                ClosingMark::Exclamation,
            )));
        held.hold(left);

        let released = release(&mut held, &timeline);

        let texts: Vec<&str> = released
            .iter()
            .map(|heard| heard.segment.as_str())
            .collect();
        assert_eq!(texts, ["I said no", "left"]);
        assert_eq!(released[1].segment.boundary_before(), &HeardBoundary::Ended);
        assert_eq!(released[1].segment.dropped_words(), DroppedWords::Before);
    }
}
