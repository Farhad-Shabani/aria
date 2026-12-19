use std::collections::HashMap;
use std::ops::Range;

use aria_bench_driver::{
    AttemptOutcome, ChunkSend, MarkKind, TimelineAttempt, TimelineMark, TimelineTrial,
};

use super::alignment::{SAMPLE_NANOS, signed};
use super::stats::{Rank, percentile};

#[derive(Debug, Clone, Copy, Default)]
pub struct Trace<'t> {
    pub marks: &'t [TimelineMark],
    pub marks_dropped: u64,
    pub chunk_sends: &'t [ChunkSend],
    pub attempts: &'t [TimelineAttempt],
}

impl<'t> From<&'t TimelineTrial> for Trace<'t> {
    fn from(trial: &'t TimelineTrial) -> Self {
        Self {
            marks: &trial.marks,
            marks_dropped: trial.marks_dropped,
            chunk_sends: &trial.chunk_sends,
            attempts: &trial.attempts,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Replay,
    CaptureTransfer,
    Recognition,
    Handoff,
    Gate,
    PipelineWait,
    Correction,
    Deferred,
    Ready,
    /// From the sink to the attempt that typed the word's last byte, so an
    /// unpaced piece's wait for the field lands here too.
    Pacing,
    Dispatch,
    Landing,
}

impl Stage {
    const COUNT: usize = Self::Landing as usize + 1;

    pub const ALL: [Self; Self::COUNT] = [
        Self::Replay,
        Self::CaptureTransfer,
        Self::Recognition,
        Self::Handoff,
        Self::Gate,
        Self::PipelineWait,
        Self::Correction,
        Self::Deferred,
        Self::Ready,
        Self::Pacing,
        Self::Dispatch,
        Self::Landing,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Replay => "replay",
            Self::CaptureTransfer => "capture transfer",
            Self::Recognition => "recognition",
            Self::Handoff => "handoff",
            Self::Gate => "gate",
            Self::PipelineWait => "pipeline wait",
            Self::Correction => "correction",
            Self::Deferred => "deferred",
            Self::Ready => "ready",
            Self::Pacing => "pacing",
            Self::Dispatch => "dispatch",
            Self::Landing => "landing",
        }
    }
}

/// Stage durations use nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stages {
    spans: [i64; Stage::COUNT],
    unattributed: i64,
}

impl Stages {
    pub const fn get(&self, stage: Stage) -> i64 {
        self.spans[stage as usize]
    }

    pub const fn unattributed(&self) -> i64 {
        self.unattributed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attribution {
    Split(Stages),
    /// Each boundary uses the latest time across the group's source words.
    Merged(Stages),
    /// The word still counts toward latency.
    Unsplit,
}

pub(super) struct Paths<'t> {
    text: &'t str,
    sends: &'t [ChunkSend],
    available: Vec<(u64, u64)>,
    finalized: HashMap<u32, (u64, u64)>,
    dequeued: HashMap<u64, u64>,
    released: HashMap<u32, u64>,
    passes: Vec<Pass<'t>>,
    deferred: Vec<(&'t [u32], u64)>,
    sinks: HashMap<u64, Piece<'t>>,
    typed: Vec<PieceAttempt>,
}

struct Pass<'t> {
    start_ns: u64,
    end_ns: u64,
    words: &'t [u32],
}

struct Piece<'t> {
    sources: &'t [u32],
    per_word: bool,
    at_ns: u64,
}

/// One attempt's part of one piece. A paced piece types across several.
struct PieceAttempt {
    piece: u64,
    /// This attempt's bytes within the whole text.
    bytes: Range<usize>,
    /// The whole piece's bytes, joined across the attempts that typed it.
    piece_bytes: Range<usize>,
    started_ns: u64,
    ended_ns: u64,
}

struct Reached {
    ordinals: Vec<u32>,
    per_word: bool,
    sink_ns: u64,
    started_ns: u64,
    ended_ns: u64,
}

impl<'t> Paths<'t> {
    pub(super) fn from_trace(trace: &Trace<'t>, text: &'t str) -> Option<Self> {
        if trace.marks_dropped > 0 {
            return None;
        }
        let mut paths = Self {
            text,
            sends: trace.chunk_sends,
            available: Vec::new(),
            finalized: HashMap::new(),
            dequeued: HashMap::new(),
            released: HashMap::new(),
            passes: Vec::new(),
            deferred: Vec::new(),
            sinks: HashMap::new(),
            typed: Vec::new(),
        };
        let mut open: Option<(u64, &[u32])> = None;
        for mark in trace.marks {
            let at_ns = mark.at_ns;
            match &mark.kind {
                MarkKind::Requested
                | MarkKind::Dispatched
                | MarkKind::Running
                | MarkKind::Claimed
                | MarkKind::Admitting { .. }
                | MarkKind::PhaseTimed { .. }
                | MarkKind::ExecutionTimed { .. } => {}
                MarkKind::Available { end } => paths.available.push((*end, at_ns)),
                MarkKind::Finalized { segment, words } => {
                    for &word in words {
                        paths.finalized.entry(word).or_insert((*segment, at_ns));
                    }
                }
                MarkKind::Dequeued { segment } => {
                    paths.dequeued.entry(*segment).or_insert(at_ns);
                }
                MarkKind::Released { words } => {
                    for &word in words {
                        paths.released.entry(word).or_insert(at_ns);
                    }
                }
                MarkKind::CorrectionStarted { words } => {
                    if open.replace((at_ns, words)).is_some() {
                        return None;
                    }
                }
                MarkKind::CorrectionEnded { words } => {
                    let (start_ns, started) = open.take()?;
                    if started != words {
                        return None;
                    }
                    paths.passes.push(Pass {
                        start_ns,
                        end_ns: at_ns,
                        words,
                    });
                }
                MarkKind::Held { words } => paths.deferred.push((words, at_ns)),
                MarkKind::Sink {
                    piece,
                    words,
                    per_word,
                } => {
                    let sink = Piece {
                        sources: words,
                        per_word: *per_word,
                        at_ns,
                    };
                    if paths.sinks.insert(*piece, sink).is_some() {
                        return None;
                    }
                }
            }
        }
        if open.is_some() {
            return None;
        }
        let mut built = 0;
        for attempt in trace.attempts {
            if attempt.outcome != AttemptOutcome::Inserted {
                continue;
            }
            let bytes = built..built + attempt.text.len();
            if text.get(bytes.clone()) != Some(attempt.text.as_str()) {
                return None;
            }
            let layout = attempt.layout.as_deref().unwrap_or_default();
            if layout.iter().any(|placed| {
                placed.bytes.start > placed.bytes.end || placed.bytes.end > attempt.text.len()
            }) {
                return None;
            }
            paths.typed.extend(layout.iter().map(|placed| {
                let bytes = bytes.start + placed.bytes.start..bytes.start + placed.bytes.end;
                PieceAttempt {
                    piece: placed.piece,
                    piece_bytes: bytes.clone(),
                    bytes,
                    started_ns: attempt.start_ns,
                    ended_ns: attempt.end_ns,
                }
            }));
            built = bytes.end;
        }
        if built != text.len() {
            return None;
        }
        paths.join_pieces();
        Some(paths)
    }

    fn join_pieces(&mut self) {
        for piece in self.typed.chunk_by_mut(|last, next| {
            last.piece == next.piece && last.bytes.end == next.bytes.start
        }) {
            let whole = piece[0].bytes.start..piece[piece.len() - 1].bytes.end;
            for typed in piece {
                typed.piece_bytes = whole.clone();
            }
        }
    }

    pub(super) fn group(
        &self,
        origin_ns: u64,
        tokens: &[Range<usize>],
        ends: &[u64],
        receipt_ns: u64,
    ) -> Vec<Attribution> {
        self.attribute(origin_ns, tokens, ends, receipt_ns)
            .unwrap_or_else(|| vec![Attribution::Unsplit; ends.len()])
    }

    fn attribute(
        &self,
        origin_ns: u64,
        tokens: &[Range<usize>],
        ends: &[u64],
        receipt_ns: u64,
    ) -> Option<Vec<Attribution>> {
        let reached: Vec<Reached> = tokens
            .iter()
            .map(|token| self.reached(token))
            .collect::<Option<_>>()?;
        let mut ordinals: Vec<u32> = Vec::new();
        for &ordinal in reached.iter().flat_map(|token| &token.ordinals) {
            if !ordinals.contains(&ordinal) {
                ordinals.push(ordinal);
            }
        }
        if ordinals.is_empty() {
            return None;
        }
        let same_attempt = reached.first().is_some_and(|first| {
            reached.iter().all(|token| {
                token.started_ns == first.started_ns && token.ended_ns == first.ended_ns
            })
        });
        let paired = same_attempt
            && reached.iter().all(|token| token.per_word)
            && ordinals.len() == ends.len();
        Some(
            ends.iter()
                .enumerate()
                .map(|(index, &end)| {
                    let sources = if paired {
                        &ordinals[index..=index]
                    } else {
                        &ordinals[..]
                    };
                    match self.stages(origin_ns, end, sources, &reached, receipt_ns) {
                        Some(stages) if paired => Attribution::Split(stages),
                        Some(stages) => Attribution::Merged(stages),
                        None => Attribution::Unsplit,
                    }
                })
                .collect(),
        )
    }

    /// A word arrives with its last byte, which a paced piece may type
    /// attempts after its first.
    fn reached(&self, token: &Range<usize>) -> Option<Reached> {
        if token.is_empty() {
            return None;
        }
        let last = token.end.checked_sub(1)?;
        let placed = self
            .typed
            .iter()
            .find(|typed| typed.bytes.contains(&last))?;
        let bytes = &placed.piece_bytes;
        if token.start < bytes.start {
            return None;
        }
        let sink = self.sinks.get(&placed.piece)?;
        let starts = word_starts(self.text.get(bytes.clone())?);
        let index = starts
            .iter()
            .rposition(|&start| start <= token.start - bytes.start)?;
        let ordinals = if sink.per_word && starts.len() == sink.sources.len() {
            vec![sink.sources[index]]
        } else {
            sink.sources.to_vec()
        };
        Some(Reached {
            ordinals,
            per_word: sink.per_word,
            sink_ns: sink.at_ns,
            started_ns: placed.started_ns,
            ended_ns: placed.ended_ns,
        })
    }

    fn stages(
        &self,
        origin_ns: u64,
        end: u64,
        sources: &[u32],
        reached: &[Reached],
        receipt_ns: u64,
    ) -> Option<Stages> {
        let holds = |words: &[u32]| words.iter().any(|word| sources.contains(word));
        let spoken_ns = origin_ns + end * SAMPLE_NANOS;
        let sent_ns = self.sends.iter().find(|send| send.end >= end)?.sent_ns;
        let available_ns = self.available.iter().find(|(at, _)| *at >= end)?.1;
        let finalized_ns = latest(sources, |word| self.finalized.get(&word).map(|&(_, at)| at))?;
        let dequeued_ns = latest(sources, |word| {
            self.dequeued.get(&self.finalized.get(&word)?.0).copied()
        })?;
        let released_ns = latest(sources, |word| self.released.get(&word).copied())?;
        let written = reached.iter().filter(|token| holds(&token.ordinals));
        let sink_ns = written.clone().map(|token| token.sink_ns).max()?;
        let typed = written.max_by_key(|token| (token.started_ns, token.ended_ns))?;
        if typed.started_ns > typed.ended_ns {
            return None;
        }
        let dispatched_ns = typed.ended_ns.min(receipt_ns);
        let correcting_ns = latest(sources, |word| {
            self.passes
                .iter()
                .find(|pass| pass.words.contains(&word))
                .map(|pass| pass.start_ns)
        })?;
        let corrected_ns = latest(sources, |word| {
            self.passes
                .iter()
                .rev()
                .find(|pass| pass.words.contains(&word) && pass.end_ns <= sink_ns)
                .map(|pass| pass.end_ns)
        })?;

        let corrections = self.passes.iter().filter(|pass| {
            holds(pass.words) && correcting_ns <= pass.start_ns && pass.end_ns <= corrected_ns
        });
        let correction: u64 = corrections.map(|pass| pass.end_ns - pass.start_ns).sum();
        let mut waits: Vec<(u64, u64)> = self
            .deferred
            .iter()
            .filter(|(words, at)| holds(words) && (correcting_ns..corrected_ns).contains(at))
            .map(|&(_, at)| {
                let next = self
                    .passes
                    .iter()
                    .find(|pass| pass.start_ns >= at && holds(pass.words))?;
                Some((at, next.start_ns))
            })
            .collect::<Option<_>>()?;
        waits.sort_unstable();
        let mut deferred = 0;
        let mut covered = 0;
        for (start, end) in waits {
            deferred += end.saturating_sub(start.max(covered));
            covered = covered.max(end);
        }

        let boundaries = [
            spoken_ns,
            sent_ns,
            available_ns,
            finalized_ns,
            dequeued_ns,
            released_ns,
            correcting_ns,
            corrected_ns,
            sink_ns,
            typed.started_ns,
            dispatched_ns,
            receipt_ns,
        ];
        if !boundaries.is_sorted() || correction + deferred > corrected_ns - correcting_ns {
            return None;
        }
        let span = |index: usize| signed(boundaries[index + 1]) - signed(boundaries[index]);
        let spans = [
            span(0),
            span(1),
            span(2),
            span(3),
            span(4),
            span(5),
            signed(correction),
            signed(deferred),
            span(7),
            span(8),
            span(9),
            span(10),
        ];
        Some(Stages {
            spans,
            unattributed: signed(receipt_ns) - signed(spoken_ns) - spans.iter().sum::<i64>(),
        })
    }
}

fn latest(sources: &[u32], boundary: impl Fn(u32) -> Option<u64>) -> Option<u64> {
    sources
        .iter()
        .try_fold(0, |latest, &word| Some(latest.max(boundary(word)?)))
}

fn word_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut in_word = false;
    for (offset, character) in text.char_indices() {
        let spaced = character.is_whitespace();
        if !spaced && !in_word {
            starts.push(offset);
        }
        in_word = !spaced;
    }
    starts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spread {
    /// Nanoseconds. No value without split or merged words.
    pub p50: Option<i64>,
    pub p90: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageReport {
    pub split: usize,
    pub merged: usize,
    pub unsplit: usize,
    /// Stage percentiles include split and merged words only.
    pub stages: Vec<(Stage, Spread)>,
    pub unattributed: Spread,
}

impl StageReport {
    pub fn from_attributions<'a>(words: impl IntoIterator<Item = &'a Attribution>) -> Self {
        let (mut split, mut merged, mut unsplit) = (0, 0, 0);
        let mut timed: Vec<Stages> = Vec::new();
        for word in words {
            match word {
                Attribution::Split(stages) => {
                    split += 1;
                    timed.push(*stages);
                }
                Attribution::Merged(stages) => {
                    merged += 1;
                    timed.push(*stages);
                }
                Attribution::Unsplit => unsplit += 1,
            }
        }
        Self {
            split,
            merged,
            unsplit,
            stages: Stage::ALL
                .iter()
                .map(|&stage| (stage, spread(timed.iter().map(|stages| stages.get(stage)))))
                .collect(),
            unattributed: spread(timed.iter().map(Stages::unattributed)),
        }
    }
}

fn spread(nanos: impl Iterator<Item = i64>) -> Spread {
    let values: Vec<Option<i64>> = nanos.map(Some).collect();
    let at = |percent| match percentile(&values, percent) {
        Some(Rank::Reached(nanos)) => Some(nanos),
        Some(Rank::NotReached) | None => None,
    };
    Spread {
        p50: at(50),
        p90: at(90),
    }
}

#[cfg(test)]
pub(super) mod worked {
    use super::*;
    use aria_bench_driver::PlacedPiece;

    pub(in crate::latency) const MS: u64 = 1_000_000;

    pub(in crate::latency) struct Recorded {
        pub(in crate::latency) marks: Vec<TimelineMark>,
        pub(in crate::latency) marks_dropped: u64,
        pub(in crate::latency) chunk_sends: Vec<ChunkSend>,
        pub(in crate::latency) attempts: Vec<TimelineAttempt>,
    }

    impl Recorded {
        pub(in crate::latency) fn trace(&self) -> Trace<'_> {
            Trace {
                marks: &self.marks,
                marks_dropped: self.marks_dropped,
                chunk_sends: &self.chunk_sends,
                attempts: &self.attempts,
            }
        }
    }

    pub(super) fn mark(at_ms: u64, kind: MarkKind) -> TimelineMark {
        TimelineMark {
            at_ns: at_ms * MS,
            kind,
        }
    }

    fn attempt(
        start_ms: u64,
        end_ms: u64,
        text: &str,
        piece: u64,
        outcome: AttemptOutcome,
    ) -> TimelineAttempt {
        TimelineAttempt {
            start_ns: start_ms * MS,
            end_ns: end_ms * MS,
            text: text.to_owned(),
            layout: Some(vec![PlacedPiece {
                piece,
                bytes: 0..text.len(),
            }]),
            outcome,
        }
    }

    pub(in crate::latency) fn recorded() -> Recorded {
        Recorded {
            marks: vec![
                mark(125, MarkKind::Available { end: 1_920 }),
                mark(
                    180,
                    MarkKind::Finalized {
                        segment: 0,
                        words: vec![0],
                    },
                ),
                mark(190, MarkKind::Dequeued { segment: 0 }),
                mark(195, MarkKind::Released { words: vec![0] }),
                mark(200, MarkKind::CorrectionStarted { words: vec![0] }),
                mark(210, MarkKind::CorrectionEnded { words: vec![0] }),
                mark(210, MarkKind::Held { words: vec![0] }),
                mark(325, MarkKind::Available { end: 5_120 }),
                mark(
                    365,
                    MarkKind::Finalized {
                        segment: 1,
                        words: vec![1],
                    },
                ),
                mark(370, MarkKind::Dequeued { segment: 1 }),
                mark(375, MarkKind::Released { words: vec![1] }),
                mark(380, MarkKind::CorrectionStarted { words: vec![0, 1] }),
                mark(390, MarkKind::CorrectionEnded { words: vec![0, 1] }),
                mark(
                    395,
                    MarkKind::Sink {
                        piece: 0,
                        words: vec![0, 1],
                        per_word: true,
                    },
                ),
                mark(
                    605,
                    MarkKind::Sink {
                        piece: 1,
                        words: Vec::new(),
                        per_word: false,
                    },
                ),
            ],
            marks_dropped: 0,
            chunk_sends: vec![
                ChunkSend {
                    end: 1_920,
                    sent_ns: 120 * MS,
                },
                ChunkSend {
                    end: 5_120,
                    sent_ns: 320 * MS,
                },
                ChunkSend {
                    end: 6_400,
                    sent_ns: 400 * MS,
                },
            ],
            attempts: vec![
                attempt(
                    400,
                    405,
                    "25",
                    0,
                    AttemptOutcome::Refused("moved".to_owned()),
                ),
                attempt(410, 435, "25", 0, AttemptOutcome::Inserted),
                attempt(620, 630, ".", 1, AttemptOutcome::Inserted),
            ],
        }
    }

    pub(in crate::latency) fn split(spans_ms: [i64; Stage::COUNT]) -> Attribution {
        Attribution::Split(stages(spans_ms))
    }

    pub(in crate::latency) fn stages(spans_ms: [i64; Stage::COUNT]) -> Stages {
        Stages {
            spans: spans_ms.map(|ms| ms * MS as i64),
            unattributed: 0,
        }
    }

    pub(in crate::latency) const TWENTY: [i64; Stage::COUNT] =
        [15, 5, 55, 10, 5, 5, 20, 170, 5, 15, 25, 15];
    pub(in crate::latency) const FIVE: [i64; Stage::COUNT] =
        [15, 5, 40, 5, 5, 5, 10, 0, 5, 15, 25, 15];
}

#[cfg(test)]
mod tests {
    use super::worked::{FIVE, MS, Recorded, TWENTY, mark, recorded, split, stages};
    use super::*;
    use aria_bench_driver::PlacedPiece;

    const TEXT: &str = "25.";
    const ENDS: [u64; 2] = [1_680, 4_880];
    const RECEIPT_NS: u64 = 450 * MS;

    fn attributed(recorded: &Recorded) -> Vec<Attribution> {
        match Paths::from_trace(&recorded.trace(), TEXT) {
            Some(paths) => paths.group(0, std::slice::from_ref(&(0..2)), &ENDS, RECEIPT_NS),
            None => vec![Attribution::Unsplit; ENDS.len()],
        }
    }

    #[test]
    fn calls_that_built_another_text_leave_every_word_unsplit() {
        let mut unjoined = recorded();
        unjoined.attempts.pop();

        assert_eq!(attributed(&unjoined), [Attribution::Unsplit; 2]);
    }

    #[test]
    fn a_call_the_product_named_no_layout_for_leaves_its_words_unsplit() {
        let mut unnamed = recorded();
        unnamed.attempts[1].layout = None;

        assert_eq!(attributed(&unnamed), [Attribution::Unsplit; 2]);
    }

    #[test]
    fn a_dropped_mark_leaves_every_word_unsplit() {
        let mut lossy = recorded();
        lossy.marks_dropped = 1;

        assert_eq!(attributed(&lossy), [Attribution::Unsplit; 2]);
    }

    #[test]
    fn a_missing_boundary_leaves_only_its_word_unsplit() {
        let mut missing = recorded();
        missing
            .marks
            .retain(|mark| mark.kind != MarkKind::Released { words: vec![1] });

        assert_eq!(attributed(&missing), [split(TWENTY), Attribution::Unsplit]);
    }

    #[test]
    fn a_boundary_out_of_order_leaves_its_word_unsplit() {
        let mut reordered = recorded();
        let dequeued = reordered
            .marks
            .iter_mut()
            .find(|mark| matches!(mark.kind, MarkKind::Dequeued { .. }))
            .unwrap();
        dequeued.at_ns = 196 * MS;
        reordered.marks.sort_by_key(|mark| mark.at_ns);

        assert_eq!(attributed(&reordered), [Attribution::Unsplit, split(FIVE)]);
    }

    #[test]
    fn a_source_word_spoken_as_two_merges_them_at_the_latest_boundaries() {
        let mut merged = recorded();
        merged.marks = vec![
            mark(125, MarkKind::Available { end: 1_920 }),
            mark(325, MarkKind::Available { end: 5_120 }),
            mark(
                365,
                MarkKind::Finalized {
                    segment: 0,
                    words: vec![0],
                },
            ),
            mark(370, MarkKind::Dequeued { segment: 0 }),
            mark(375, MarkKind::Released { words: vec![0] }),
            mark(380, MarkKind::CorrectionStarted { words: vec![0] }),
            mark(390, MarkKind::CorrectionEnded { words: vec![0] }),
            mark(
                395,
                MarkKind::Sink {
                    piece: 0,
                    words: vec![0],
                    per_word: false,
                },
            ),
        ];

        assert_eq!(
            attributed(&merged),
            [
                Attribution::Merged(stages([15, 5, 240, 5, 5, 5, 10, 0, 5, 15, 25, 15])),
                Attribution::Merged(stages(FIVE)),
            ]
        );
    }

    #[test]
    fn only_a_piece_marked_per_word_pairs_its_words_by_position() {
        let sends = [ChunkSend {
            end: 1_000,
            sent_ns: 5 * MS,
        }];
        let attempts = [TimelineAttempt {
            start_ns: 26 * MS,
            end_ns: 27 * MS,
            text: "New York now".to_owned(),
            layout: Some(vec![PlacedPiece {
                piece: 3,
                bytes: 0..12,
            }]),
            outcome: AttemptOutcome::Inserted,
        }];
        for per_word in [true, false] {
            let marks = vec![
                mark(10, MarkKind::Available { end: 1_000 }),
                mark(
                    20,
                    MarkKind::Finalized {
                        segment: 0,
                        words: vec![4, 5, 6],
                    },
                ),
                mark(21, MarkKind::Dequeued { segment: 0 }),
                mark(
                    22,
                    MarkKind::Released {
                        words: vec![4, 5, 6],
                    },
                ),
                mark(
                    23,
                    MarkKind::CorrectionStarted {
                        words: vec![4, 5, 6],
                    },
                ),
                mark(
                    24,
                    MarkKind::CorrectionEnded {
                        words: vec![4, 5, 6],
                    },
                ),
                mark(
                    25,
                    MarkKind::Sink {
                        piece: 3,
                        words: vec![4, 5, 6],
                        per_word,
                    },
                ),
            ];
            let trace = Trace {
                marks: &marks,
                marks_dropped: 0,
                chunk_sends: &sends,
                attempts: &attempts,
            };
            let paths = Paths::from_trace(&trace, "New York now").unwrap();

            let two_words = paths.group(0, &[0..3, 4..8], &[16, 48], 30 * MS);
            let whole_piece = paths.group(0, &[0..3, 4..8, 9..12], &[16, 32, 48], 30 * MS);

            for attributed in [two_words, whole_piece] {
                assert!(
                    attributed.iter().all(|word| matches!(
                        (word, per_word),
                        (Attribution::Split(_), true) | (Attribution::Merged(_), false)
                    )),
                    "{per_word}: {attributed:?}"
                );
            }
        }
    }

    #[test]
    fn a_token_spanning_two_adjacent_pieces_stays_unsplit() {
        let mut trace = recorded();
        trace.attempts[1].layout = Some(vec![
            PlacedPiece {
                piece: 2,
                bytes: 0..1,
            },
            PlacedPiece {
                piece: 0,
                bytes: 1..2,
            },
        ]);
        trace.marks.insert(
            trace.marks.len() - 1,
            mark(
                396,
                MarkKind::Sink {
                    piece: 2,
                    words: vec![0],
                    per_word: true,
                },
            ),
        );
        let paths = Paths::from_trace(&trace.trace(), TEXT).unwrap();
        assert_eq!(
            paths.group(0, std::slice::from_ref(&(0..2)), &ENDS, RECEIPT_NS),
            [Attribution::Unsplit; 2]
        );
    }

    #[test]
    fn a_word_paced_across_two_attempts_dispatches_with_its_last_byte() {
        let sends = [ChunkSend {
            end: 1_000,
            sent_ns: 5 * MS,
        }];
        let typed = |start_ms: u64, text: &str| TimelineAttempt {
            start_ns: start_ms * MS,
            end_ns: (start_ms + 2) * MS,
            text: text.to_owned(),
            layout: Some(vec![PlacedPiece {
                piece: 3,
                bytes: 0..text.len(),
            }]),
            outcome: AttemptOutcome::Inserted,
        };
        let attempts = [typed(26, "New Yo"), typed(40, "rk")];
        let marks = [
            mark(10, MarkKind::Available { end: 1_000 }),
            mark(
                20,
                MarkKind::Finalized {
                    segment: 0,
                    words: vec![4, 5],
                },
            ),
            mark(21, MarkKind::Dequeued { segment: 0 }),
            mark(22, MarkKind::Released { words: vec![4, 5] }),
            mark(23, MarkKind::CorrectionStarted { words: vec![4, 5] }),
            mark(24, MarkKind::CorrectionEnded { words: vec![4, 5] }),
            mark(
                25,
                MarkKind::Sink {
                    piece: 3,
                    words: vec![4, 5],
                    per_word: true,
                },
            ),
        ];
        let trace = Trace {
            marks: &marks,
            marks_dropped: 0,
            chunk_sends: &sends,
            attempts: &attempts,
        };
        let paths = Paths::from_trace(&trace, "New York").unwrap();

        let new = paths.group(0, std::slice::from_ref(&(0..3)), &[32], 30 * MS);
        let york = paths.group(0, std::slice::from_ref(&(4..8)), &[48], 50 * MS);

        assert_eq!(new, [split([3, 5, 10, 1, 1, 1, 1, 0, 1, 1, 2, 2])]);
        assert_eq!(york, [split([2, 5, 10, 1, 1, 1, 1, 0, 1, 15, 2, 8])]);
    }

    #[test]
    fn a_word_received_before_dispatch_returns_still_splits() {
        let mut in_memory = recorded();
        // Memory delivery records receipt inside write(), before attempt.end_ns.
        in_memory.attempts[1].start_ns = 410 * MS;
        in_memory.attempts[1].end_ns = 420 * MS;
        let paths = Paths::from_trace(&in_memory.trace(), TEXT).unwrap();

        let words = paths.group(0, std::slice::from_ref(&(0..2)), &ENDS, 412 * MS);
        assert_eq!(
            words,
            [
                split([15, 5, 55, 10, 5, 5, 20, 170, 5, 15, 2, 0]),
                split([15, 5, 40, 5, 5, 5, 10, 0, 5, 15, 2, 0]),
            ]
        );
    }

    #[test]
    fn a_multi_token_group_paced_across_attempts_merges_to_the_last_attempt() {
        let sends = [ChunkSend {
            end: 1_000,
            sent_ns: 5 * MS,
        }];
        let typed = |start_ms: u64, text: &str| TimelineAttempt {
            start_ns: start_ms * MS,
            end_ns: (start_ms + 2) * MS,
            text: text.to_owned(),
            layout: Some(vec![PlacedPiece {
                piece: 3,
                bytes: 0..text.len(),
            }]),
            outcome: AttemptOutcome::Inserted,
        };
        let attempts = [typed(26, "New "), typed(40, "York")];
        let marks = [
            mark(10, MarkKind::Available { end: 1_000 }),
            mark(
                20,
                MarkKind::Finalized {
                    segment: 0,
                    words: vec![4, 5],
                },
            ),
            mark(21, MarkKind::Dequeued { segment: 0 }),
            mark(22, MarkKind::Released { words: vec![4, 5] }),
            mark(23, MarkKind::CorrectionStarted { words: vec![4, 5] }),
            mark(24, MarkKind::CorrectionEnded { words: vec![4, 5] }),
            mark(
                25,
                MarkKind::Sink {
                    piece: 3,
                    words: vec![4, 5],
                    per_word: true,
                },
            ),
        ];
        let trace = Trace {
            marks: &marks,
            marks_dropped: 0,
            chunk_sends: &sends,
            attempts: &attempts,
        };
        let paths = Paths::from_trace(&trace, "New York").unwrap();

        let group = paths.group(0, &[0..3, 4..8], &[32, 48], 50 * MS);
        assert_eq!(
            group,
            [
                Attribution::Merged(stages([3, 5, 10, 1, 1, 1, 1, 0, 1, 15, 2, 8])),
                Attribution::Merged(stages([2, 5, 10, 1, 1, 1, 1, 0, 1, 15, 2, 8])),
            ]
        );
    }

    #[test]
    fn an_inverted_placed_range_or_empty_token_leaves_words_unsplit() {
        let mut inverted = recorded();
        inverted.attempts[1].layout = Some(vec![PlacedPiece {
            piece: 0,
            bytes: Range { start: 2, end: 1 },
        }]);
        assert!(Paths::from_trace(&inverted.trace(), TEXT).is_none());

        let valid = recorded();
        let paths = Paths::from_trace(&valid.trace(), TEXT).unwrap();
        assert_eq!(
            paths.group(0, std::slice::from_ref(&(2..2)), &ENDS, RECEIPT_NS),
            [Attribution::Unsplit; 2]
        );
    }

    #[test]
    fn a_report_counts_each_kind_and_spreads_split_and_merged_words() {
        let words = [
            split(TWENTY),
            Attribution::Merged(stages(FIVE)),
            Attribution::Unsplit,
        ];

        let report = StageReport::from_attributions(&words);

        assert_eq!((report.split, report.merged, report.unsplit), (1, 1, 1));
        let (stage, deferred) = report.stages[7];
        assert_eq!(stage, Stage::Deferred);
        assert_eq!(
            deferred,
            Spread {
                p50: Some(0),
                p90: Some(170 * MS as i64),
            }
        );
        assert_eq!(
            StageReport::from_attributions(&[]).unattributed,
            Spread {
                p50: None,
                p90: None
            }
        );
    }
}
