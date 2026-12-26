//! Which decoded words a session lets out, decided against the timeline.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use super::{Tally, Timeline};
use crate::audio::canonical_samples;
#[cfg(feature = "latency-bench")]
use crate::marks;
use crate::speaker::Label;
use crate::transcription::{DroppedWords, Heard, HeardBoundary, WordTiming};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum GateOutcome {
    Complete,
    MixedOnly,
    MixedWithReleased,
    Unresolved,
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
    unresolved_sources: bool,
    dropped_mixed_untimed_words: bool,
    released_words: bool,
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
            unresolved_sources: false,
            dropped_mixed_untimed_words: false,
            released_words: false,
        }
    }

    pub fn admission(&self) -> Admission {
        self.admission
    }

    pub fn finish(self) -> GateOutcome {
        // Only finalized words can leave a hole. A preview may be withdrawn at EOF.
        if self.admission == Admission::OwnerOnly
            && (self.unresolved_sources || !self.held.is_empty())
        {
            return GateOutcome::Unresolved;
        }
        match (self.dropped_mixed_untimed_words, self.released_words) {
            (false, _) => GateOutcome::Complete,
            (true, false) => GateOutcome::MixedOnly,
            (true, true) => GateOutcome::MixedWithReleased,
        }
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
            let Some(admissions) = word_admissions(timeline, &heard, self.from) else {
                self.held.push_front(heard);
                break;
            };
            self.unresolved_sources |= admissions.contains(&WordAdmission::Unresolved);
            let runs = kept_runs(&admissions);
            if runs.is_empty() {
                self.dropped_mixed_untimed_words |= admissions.contains(&WordAdmission::Mixed);
                tracing::debug!("segment not admitted");
                decision.dropped.push(heard);
                self.dropped_since_release = true;
                continue;
            }
            for run in runs {
                let kept: Vec<bool> = (0..admissions.len())
                    .map(|word| run.contains(&word))
                    .collect();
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
                let span = segment.span().or_else(|| heard.span.clone());
                let window = span.clone().unwrap_or_else(|| heard.window.clone());
                let released = Heard {
                    segment,
                    span,
                    window,
                };
                decision.released.push(Released::new(released, timeline));
            }
            self.tail_dropped =
                heard.segment.has_word_timings() && admissions.last() != Some(&WordAdmission::Keep);
        }
        self.released_words |= !decision.released.is_empty();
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
        let held_owner = self.held.iter().all(|heard| {
            if !heard.segment.has_word_timings() && heard.segment.has_inferred_sources() {
                return group_admission(timeline, heard, self.from) == Some(WordAdmission::Keep);
            }
            let window = heard.segment.source_window();
            timeline.admitted_so_far(&heard.window)
                && heard.segment.inferred_sources().all(|(_, source)| {
                    inferred_admission(timeline, source, window.as_ref(), self.from)
                        == Some(WordAdmission::Keep)
                })
        });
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordAdmission {
    Keep,
    Drop,
    Mixed,
    Unresolved,
}

impl WordAdmission {
    fn decided(admitted: bool) -> Self {
        if admitted { Self::Keep } else { Self::Drop }
    }
}

fn word_admissions(timeline: &Timeline, heard: &Heard, from: u64) -> Option<Vec<WordAdmission>> {
    let Some(timings) = heard.segment.word_timings() else {
        return Some(vec![group_admission(timeline, heard, from)?]);
    };
    let source = heard.segment.source_window();
    timings
        .map(|timing| match timing {
            WordTiming::Measured(word) => {
                word_admission(timeline, word, source.as_ref(), from).map(WordAdmission::decided)
            }
            WordTiming::Inferred(span) => inferred_admission(timeline, span, source.as_ref(), from),
        })
        .collect()
}

fn group_admission(timeline: &Timeline, heard: &Heard, from: u64) -> Option<WordAdmission> {
    let window = heard.segment.source_window();
    if !heard.segment.has_inferred_sources() {
        let tally = source_tally(timeline, &heard.window, window.as_ref(), from)?;
        return Some(if tally.is_mixed() {
            WordAdmission::Mixed
        } else {
            WordAdmission::decided(tally.wholly_admitted())
        });
    }
    let span = heard.segment.span();
    let check = |source| inferred_admission(timeline, source, window.as_ref(), from);
    let mut admission = check(span.as_ref().unwrap_or(&heard.window))?;
    for source in heard.segment.shared_sources() {
        if check(source)? != admission {
            admission = WordAdmission::Unresolved;
        }
    }
    Some(admission)
}

fn inferred_admission(
    timeline: &Timeline,
    source: &Range<u64>,
    window: Option<&Range<u64>>,
    from: u64,
) -> Option<WordAdmission> {
    if source.start < from || source.start > source.end {
        return Some(WordAdmission::Unresolved);
    }
    let tally = source_tally(timeline, source, window, from)?;
    Some(if tally.wholly_owner() {
        WordAdmission::Keep
    } else if tally.wholly_other() {
        WordAdmission::Drop
    } else {
        WordAdmission::Unresolved
    })
}

fn source_tally(
    timeline: &Timeline,
    source: &Range<u64>,
    window: Option<&Range<u64>>,
    from: u64,
) -> Option<Tally> {
    if source.start > source.end {
        return None;
    }
    let tally = timeline.tally(source)?;
    // A coarse timestamp can miss speech, but a wider window must never
    // overrule a voice heard under the timestamp itself.
    if tally.is_empty()
        && source.start < timeline.reached
        && source.end <= timeline.reached
        && let Some(window) = window
        && window != source
        && window.start >= from
        && covers(window, source)
    {
        return timeline.tally(window);
    }
    Some(tally)
}

fn kept_runs(admissions: &[WordAdmission]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (word, admission) in admissions.iter().enumerate() {
        if *admission != WordAdmission::Keep {
            continue;
        }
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
    if timeline.admission(word)? {
        return Some(true);
    }
    source_tally(timeline, word, source, from).map(Tally::wholly_admitted)
}

fn covers(source: &Range<u64>, word: &Range<u64>) -> bool {
    source.start <= word.start && word.start < source.end && word.end <= source.end
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::{Judgment, Turn};
    use super::*;
    use crate::audio::testing::{Pace, paced};
    use crate::cancel::CancelToken;
    use crate::speaker::turns::testing::*;
    use crate::transcription::{
        Cadence, Hypothesis, Language, Recognizer, TimedWord, Transcription, TranscriptionError,
        next_heard,
    };
    use crate::voice_activity::{Progress, SpeechDetector};

    struct Script {
        pace: Pace,
        updates: Mutex<std::vec::IntoIter<Hypothesis>>,
    }

    impl Recognizer for Script {
        fn validate_language(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _: &[f32],
            _: &Language,
            _: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            let update = self.updates.lock().unwrap().next().unwrap();
            self.pace.advance();
            Ok(update)
        }
    }

    fn timed(text: &str, spans: &[(f32, f32)]) -> Hypothesis {
        Hypothesis::with_words(
            text,
            spans
                .iter()
                .map(|&(start, end)| TimedWord { start, end })
                .collect(),
        )
    }

    fn owner_words(updates: Vec<Hypothesis>, stride_ms: usize, timeline: &Timeline) -> String {
        let cadence = Cadence::from_millis(stride_ms, 3000);
        let mut batches = vec![vec![8192; cadence.stride_samples()]; updates.len() - 1];
        batches.push(vec![8192; SECOND / 4]);
        let (mut recording, pace) = paced(batches);
        let script = Script {
            pace,
            updates: Mutex::new(updates.into_iter()),
        };
        let transcription = Transcription::agreement(cadence, script);
        let mut operation = transcription.start(&Language::Automatic).unwrap();
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        while let Some(heard) = next_heard(&mut operation, &mut recording).unwrap() {
            gate.hold(heard);
        }
        release(&mut gate, timeline)
            .iter()
            .map(|heard| heard.segment.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn only_unchanged_letters_keep_their_individual_speakers_after_a_join() {
        for split in [0.5, 0.75] {
            let first = || timed("P Q R", &[(0.0, 0.25), (0.25, split), (split, 1.0)]);
            let revised = || timed("P-R-S", &[(0.0, 1.125)]);
            for (owner_end, expected, unchanged) in
                [(split, "P", "P Q"), (1.25, "P R S", "P Q R"), (0.0, "", "")]
            {
                let timeline = finished_timeline(
                    &[
                        (seconds(0.0, owner_end), Judgment::Owner),
                        (seconds(owner_end, 1.25), Judgment::Other),
                    ],
                    20_000,
                );
                let words = |initial, update| owner_words(vec![initial, update], 1000, &timeline);
                let apart = timed("P R S", &[(0.0, 0.25), (split, 1.0), (1.0, 1.125)]);
                assert_eq!(words(first(), apart), expected);
                assert_eq!(words(first(), revised()), expected);
                assert_eq!(words(timed("P", &[(0.0, 0.25)]), revised()), expected);
                assert_eq!(words(first(), timed("P-Q-R", &[(0.0, 1.125)])), unchanged);
            }
        }
    }

    #[test]
    fn a_repeated_letter_cannot_borrow_an_ambiguous_owner_timestamp() {
        let timeline = finished_timeline(
            &[
                (0..16_000, Judgment::Owner),
                (16_000..20_000, Judgment::Other),
            ],
            20_000,
        );
        let updates = vec![
            timed("P Q", &[(0., 0.25), (0.25, 1.)]),
            timed("P-Q-Q", &[(0., 1.25)]),
        ];
        assert_eq!(owner_words(updates, 1000, &timeline), "P");
    }

    #[test]
    fn only_measured_and_untimed_words_preview_on_unverified_speech() {
        for judgment in [Judgment::Unverified, Judgment::Owner] {
            let mut spoken = finished_timeline(&[(0..800, judgment)], 800);
            spoken.open = judgment == Judgment::Owner;
            let untimed = Heard {
                segment: crate::transcription::TranscriptSegment::new("word", None).unwrap(),
                span: None,
                window: 0..800,
            };
            let mut inferred = timed_heard(0..800, None);
            inferred.segment = inferred.segment.with_inferred_sources([(0, 0..800)]);
            for (held, shown) in [
                (timed_heard(0..800, None), Some("word next")),
                (untimed, Some("word next")),
                (inferred, None),
            ] {
                let mut gate = Gate::new(Admission::OwnerOnly, 0);
                gate.hold(held);
                assert_eq!(
                    preview(&mut gate, &spoken, 800, "next", None).as_deref(),
                    shown
                );
            }
        }
    }

    #[test]
    fn grouped_words_wait_for_stable_owner_evidence_before_preview_and_release() {
        let mut timeline = Timeline {
            turns: vec![Turn {
                span: 0..800,
                judgment: Judgment::Owner,
            }],
            open: true,
            reached: 800,
            stable_to: 600,
            ..Timeline::default()
        };
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        gate.hold(heard_text("Q R", 0..800));
        gate.propose("next".to_owned(), None, 800);
        let held = gate.decide(&timeline, None);
        assert_eq!(held.preview.as_deref(), Some(""));
        assert!(held.released.is_empty());
        assert!(!gate.unresolved_sources);

        timeline.stable_to = 800;
        let admitted = gate.decide(&timeline, None);
        assert_eq!(admitted.preview.as_deref(), Some("Q R next"));
        assert_eq!(admitted.released[0].heard.segment.as_str(), "Q R");
        assert_eq!(gate.finish(), GateOutcome::Complete);
    }

    #[test]
    fn group_timing_without_individual_words_requires_owner_evidence() {
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        gate.hold(heard_text("Q R", 0..800));
        gate.propose(String::new(), None, 800);
        let timeline = finished_timeline(
            &[(0..600, Judgment::Owner), (600..800, Judgment::Unverified)],
            800,
        );
        let decision = gate.decide(&timeline, None);
        assert!(decision.released.is_empty());
        assert_eq!(decision.dropped.len(), 1);
        assert_eq!(decision.preview.as_deref(), Some(""));
        assert_eq!(gate.finish(), GateOutcome::Unresolved);
    }

    #[test]
    fn a_group_without_a_decode_window_is_released_on_its_verified_source() {
        use crate::transcription::TranscriptSegment;

        let timeline = finished_timeline(
            &[(0..600, Judgment::Other), (600..800, Judgment::Owner)],
            800,
        );
        let segment = TranscriptSegment::new("first second", Some(600..800)).unwrap();
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        for part in segment.split_by_source(|_, _| true) {
            gate.hold(Heard {
                segment: part,
                span: None,
                window: 0..800,
            });
        }
        let kept = release(&mut gate, &timeline);
        assert_eq!(kept.len(), 2);
        for part in kept {
            assert_eq!(part.window, 600..800);
            assert_eq!(part.span, Some(600..800));
            assert!(part.segment.has_inferred_sources());
            assert!(part.segment.word_spans().is_none());
        }
    }

    #[test]
    fn a_revised_suffix_needs_owner_evidence_for_its_source_not_the_neighboring_word() {
        let prefix = || timed("code log", &[(0.0, 0.2), (0.2, 0.4)]);
        let revised = |end| timed("code log-in now", &[(0.0, 0.2), (0.2, 0.8), (0.8, end)]);
        for (voice, expected) in [
            (Judgment::Owner, "code log in now"),
            (Judgment::Other, "code log now"),
        ] {
            let timeline = finished_timeline(
                &[
                    (seconds(0.0, 0.75), Judgment::Owner),
                    (seconds(0.75, 0.8), voice),
                    (seconds(0.8, 1.85), Judgment::Owner),
                ],
                seconds(0.0, 1.85).end,
            );
            let pending = timed("code log out", &[(0.0, 0.2), (0.2, 0.4), (0.4, 0.8)]);
            let updates = vec![prefix(), prefix(), pending, revised(1.6), revised(1.85)];
            assert_eq!(owner_words(updates, 400, &timeline), expected);
        }
    }

    #[test]
    fn only_a_known_other_voice_can_be_omitted_without_leaving_a_command_incomplete() {
        for (voice, source, expected) in [
            (Judgment::Other, 400..800, GateOutcome::Complete),
            (Judgment::Other, 200..800, GateOutcome::Unresolved),
            (Judgment::Unverified, 400..800, GateOutcome::Unresolved),
            (Judgment::Unverified, 200..800, GateOutcome::Unresolved),
        ] {
            let timeline = finished_timeline(
                &[
                    (0..400, Judgment::Owner),
                    (400..800, voice),
                    (800..1000, Judgment::Owner),
                ],
                1000,
            );
            let segment =
                crate::transcription::TranscriptSegment::new("code four nine", Some(0..800))
                    .unwrap()
                    .with_word_spans(vec![0..200, 200..400, 400..800])
                    .unwrap()
                    .with_inferred_sources([(2, source)]);
            let mut gate = Gate::new(Admission::OwnerOnly, 0);
            gate.hold(Heard {
                span: segment.span(),
                window: 0..800,
                segment,
            });
            let words = release(&mut gate, &timeline);
            assert_eq!(words[0].segment.as_str(), "code four");
            gate.hold(heard_text("now", 800..1000));
            assert_eq!(release(&mut gate, &timeline)[0].segment.as_str(), "now");
            assert_eq!(gate.finish(), expected);
        }
    }

    #[test]
    fn a_later_owner_release_does_not_resolve_a_mixed_opening() {
        let timeline = finished_timeline(
            &[(0..400, Judgment::Other), (400..1000, Judgment::Owner)],
            1000,
        );
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        gate.hold(Heard {
            segment: crate::transcription::TranscriptSegment::new("do not", None).unwrap(),
            span: None,
            window: 0..800,
        });
        assert!(release(&mut gate, &timeline).is_empty());
        gate.hold(heard_text("send", 800..1000));
        assert_eq!(release(&mut gate, &timeline)[0].segment.as_str(), "send");
        assert_eq!(gate.finish(), GateOutcome::MixedWithReleased);
    }

    #[test]
    fn only_finalized_owner_words_need_a_judgment_at_the_end() {
        for admission in [Admission::OwnerOnly, Admission::Everyone, Admission::Spoken] {
            let mut gate = Gate::new(admission, 0);
            gate.propose("later".to_owned(), None, 800);
            assert_eq!(gate.finish(), GateOutcome::Complete);
        }
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        gate.hold(heard_text("later", 0..800));
        assert!(release(&mut gate, &Timeline::default()).is_empty());
        assert_eq!(gate.finish(), GateOutcome::Unresolved);
    }

    #[test]
    fn kept_inferred_sources_are_decided_separately_and_follow_their_words() {
        use crate::transcription::TranscriptSegment;

        let segment = TranscriptSegment::new("R S now T B", Some(0..1500))
            .unwrap()
            .with_word_spans(vec![0..200, 200..400, 800..1000, 1000..1300, 1300..1500])
            .unwrap()
            .with_inferred_sources([(0, 0..800), (1, 0..800), (3, 1000..1700), (4, 1000..1700)])
            .bounded(1600)
            .unwrap();
        assert!(segment.word_spans().is_none());
        assert_eq!(segment.span(), Some(0..1600));
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        gate.hold(Heard {
            span: segment.span(),
            window: segment.span().unwrap(),
            segment,
        });
        let mut timeline = finished_timeline(
            &[
                (0..600, Judgment::Owner),
                (600..800, Judgment::Other),
                (800..1500, Judgment::Owner),
                (1500..1600, Judgment::Pending),
            ],
            1600,
        );
        assert!(release(&mut gate, &timeline).is_empty());
        assert!(gate.has_undecided_words());
        assert!(!gate.unresolved_sources);

        timeline.turns[3].judgment = Judgment::Owner;
        let kept = release(&mut gate, &timeline);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].segment.as_str(), "now T B");
        assert_eq!(kept[0].window, 800..1600);
        assert!(kept[0].segment.word_spans().is_none());
        assert!(gate.unresolved_sources);

        timeline.turns[3].judgment = Judgment::Unverified;
        gate.hold(kept.into_iter().next().unwrap());
        let kept = release(&mut gate, &timeline);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].segment.as_str(), "now");
        assert_eq!(
            kept[0].segment.word_spans(),
            Some(std::slice::from_ref(&(800..1000)))
        );
    }

    #[test]
    fn a_layer_keeps_measured_admission_and_live_preview_even_at_an_instant() {
        for end in [0.0, 0.2] {
            let (mut recording, pace) = paced(vec![vec![8192; SECOND / 4]]);
            let update = timed("um hello", &[(0., 0.), (0., end)]);
            let transcription = Transcription::complete(Script {
                pace,
                updates: Mutex::new(vec![update].into_iter()),
            })
            .with(crate::transcription::RemoveHesitations);
            let mut operation = transcription.start(&Language::ENGLISH).unwrap();
            let heard = next_heard(&mut operation, &mut recording).unwrap().unwrap();
            let mut gate = Gate::new(Admission::OwnerOnly, 0);
            gate.hold(heard);
            let mut live = finished_timeline(&[(0..4000, Judgment::Owner)], 4000);
            live.open = true;
            assert_eq!(
                preview(&mut gate, &live, 4000, "there", None).as_deref(),
                Some("hello there")
            );
            assert!(gate.undecided_from().is_some());
            let short = finished_timeline(&[(0..4000, Judgment::Unverified)], 4000);
            let released = release(&mut gate, &short);
            assert_eq!(released[0].segment.as_str(), "hello");
            assert_eq!(gate.finish(), GateOutcome::Complete);
        }
    }

    #[test]
    fn a_rewrite_uses_the_whole_decode_only_for_a_silent_measured_span() {
        for (turns, keep, mixed) in [
            (vec![(400..800, Judgment::Owner)], true, false),
            (vec![(400..800, Judgment::Unverified)], true, false),
            (vec![], false, false),
            (vec![(400..800, Judgment::Other)], false, false),
            (
                vec![(400..600, Judgment::Owner), (600..800, Judgment::Other)],
                false,
                true,
            ),
            (
                vec![(0..150, Judgment::Owner), (150..200, Judgment::Other)],
                false,
                true,
            ),
            (
                vec![(0..200, Judgment::Other), (400..800, Judgment::Owner)],
                false,
                false,
            ),
            (
                vec![(0..200, Judgment::Owner), (400..800, Judgment::Other)],
                true,
                false,
            ),
        ] {
            let timeline = finished_timeline(&turns, 800);
            let mut heard = timed_heard(0..200, Some(0..800));
            heard.segment.rewrite("two words".to_owned());
            let mut gate = Gate::new(Admission::OwnerOnly, 0);
            gate.hold(heard);
            let decision = gate.decide(&timeline, None);
            assert_eq!(decision.released.len(), usize::from(keep), "{turns:?}");
            assert_eq!(decision.dropped.len(), usize::from(!keep));
            let expected = if mixed {
                GateOutcome::MixedOnly
            } else {
                GateOutcome::Complete
            };
            assert_eq!(gate.finish(), expected, "{turns:?}");
        }
    }

    #[test]
    fn a_split_after_a_rewrite_keeps_the_whole_spelling_under_review() {
        use crate::transcription::TranscriptSegment;

        let mut segment = TranscriptSegment::new("one two three four", Some(0..800))
            .unwrap()
            .with_word_spans(vec![0..100, 100..200, 200..300, 300..800])
            .unwrap()
            .with_inferred_sources([(3, 300..800)])
            .with_source_window(0..1000)
            .unwrap();
        segment.rewrite("one two three".to_owned());
        let timeline = finished_timeline(
            &[(0..600, Judgment::Owner), (600..1000, Judgment::Unverified)],
            1000,
        );
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        for part in segment.split_by_source(|_, _| true) {
            gate.hold(Heard {
                span: part.span(),
                window: part.span().unwrap_or(0..1000),
                segment: part,
            });
        }
        gate.propose(String::new(), None, 1000);
        let decision = gate.decide(&timeline, None);
        assert_eq!(decision.preview.as_deref(), Some(""));
        assert!(decision.released.is_empty());
        assert_eq!(gate.finish(), GateOutcome::Unresolved);
    }

    #[test]
    fn a_silent_inferred_source_needs_a_verified_decode_window() {
        for (judgment, released, expected) in [
            (Judgment::Owner, true, GateOutcome::Complete),
            (Judgment::Other, false, GateOutcome::Complete),
            (Judgment::Unverified, false, GateOutcome::Unresolved),
        ] {
            let timeline = finished_timeline(&[(400..800, judgment)], 800);
            let mut heard = timed_heard(0..200, Some(0..800));
            heard.segment = heard.segment.with_inferred_sources([(0, 0..200)]);
            let mut gate = Gate::new(Admission::OwnerOnly, 0);
            gate.hold(heard);
            assert_eq!(release(&mut gate, &timeline).len(), usize::from(released));
            assert_eq!(gate.finish(), expected);
        }
    }

    #[test]
    fn an_untimed_group_waits_for_all_its_sources_before_reporting_uncertainty() {
        use crate::transcription::TranscriptSegment;

        let mut timeline = finished_timeline(
            &[
                (0..400, Judgment::Pending),
                (400..800, Judgment::Unverified),
            ],
            800,
        );
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        gate.hold(Heard {
            segment: TranscriptSegment::new("first second", None)
                .unwrap()
                .with_inferred_sources([(0, 400..800), (1, 0..400)]),
            span: None,
            window: 400..800,
        });
        assert!(release(&mut gate, &timeline).is_empty());
        assert!(gate.has_undecided_words());
        assert!(!gate.unresolved_sources);
        timeline.turns[0].judgment = Judgment::Owner;
        assert!(release(&mut gate, &timeline).is_empty());
        assert!(!gate.has_undecided_words());
        assert_eq!(gate.finish(), GateOutcome::Unresolved);
    }

    #[test]
    fn rewriting_a_spelling_does_not_clear_its_owner_check_or_expose_it_in_a_preview() {
        let timeline = finished_timeline(
            &[(0..600, Judgment::Owner), (600..800, Judgment::Unverified)],
            800,
        );
        let mut heard = timed_heard(200..400, Some(0..800));
        heard.segment = heard.segment.with_inferred_sources([(0, 100..800)]);
        heard.segment.rewrite("T B".to_owned());
        heard.span = heard.segment.span();
        heard.window = heard.span.clone().unwrap();
        let mut gate = Gate::new(Admission::OwnerOnly, 0);
        gate.hold(heard);
        gate.propose(String::new(), None, 800);
        let decision = gate.decide(&timeline, None);
        assert_eq!(decision.preview.as_deref(), Some(""));
        assert!(decision.released.is_empty());
        assert_eq!(decision.dropped.len(), 1);
    }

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
        let pending = Timeline {
            turns: vec![Turn {
                span: 6_144..24_064,
                judgment: Judgment::Pending,
            }],
            reached: 25_600,
            open: true,
            stable_to: 5_120,
            ..Timeline::default()
        };
        let mut rewritten = timed_heard(5_120..5_120, Some(0..25_600));
        rewritten.segment.rewrite("rewritten".to_owned());
        let short = finished_timeline(&[(6_144..24_064, Judgment::Unverified)], 25_600);
        for heard in [timed_heard(2_560..5_120, Some(0..25_600)), rewritten] {
            let mut held = Gate::new(Admission::OwnerOnly, 0);
            held.hold(heard);
            assert!(release(&mut held, &pending).is_empty());
            assert!(held.undecided_from().is_some());
            assert_eq!(release(&mut held, &short).len(), 1);
        }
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
