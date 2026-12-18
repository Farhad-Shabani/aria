//! One trial of an entry, scored against the entry's alignment and written
//! reference.

use aria_bench_driver::{MarkKind, OutputEdit, Phase, TimelineMark};

use super::alignment::{Alignment, SAMPLE_NANOS, signed};
use super::edits::EditError;
use super::stages::{Attribution, Paths, Trace};
use super::{Receipt, receipts};
use crate::speech::corpus::VocabularyInputs;
use crate::speech::results::{NameScore, WrittenScore};
use crate::speech::score::score_written;
use crate::word_errors::{word_errors, words as normalized_words};

/// One trial of an entry, scored against what the entry should write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialScore {
    /// Every counted word in reference order: nanoseconds from its spoken end
    /// to its receipt, or `None` when it was missed or ambiguous.
    pub words: Vec<Option<i64>>,
    /// Nanoseconds from the end of the entry's intended speech, words cleanup
    /// removes included, to the receipt of the last counted word. `None` when
    /// that word was missed or ambiguous: an earlier word never stands in.
    pub finish: Option<i64>,
    /// Nanoseconds from that same end of speech to the last edit the
    /// output showed. `None` without edits.
    pub final_edit: Option<i64>,
    /// Nanoseconds from the press to the daemon decoding its Start, for a
    /// press-origin trial of a daemon block.
    pub request: Option<i64>,
    /// Nanoseconds from the daemon decoding the Start to the press's job
    /// running, in a daemon block.
    pub queue: Option<i64>,
    /// Nanoseconds from the press's job running to its microphone claim, in
    /// a daemon block.
    pub claim: Option<i64>,
    /// Nanoseconds to capture ready: from the microphone claim in a daemon
    /// block, and from the press for a press-origin trial of a pipeline
    /// block.
    pub startup: Option<i64>,
    /// Nanoseconds from the press to the first edit and to the last edit,
    /// for a press-origin trial. `None` without edits.
    pub press_to_first_text: Option<i64>,
    pub press_to_last_text: Option<i64>,
    /// Nanoseconds from the release to the last edit. `None` without edits,
    /// or when capture ended before release.
    pub release_to_last_text: Option<i64>,
    /// Nanoseconds from capture ready to the first finalized mark. `None`
    /// without one.
    pub ready_to_first_finalized: Option<i64>,
    /// Nanoseconds from the press to the driver's call returning, for a
    /// press-origin trial: the daemon's reply to its Start, or the
    /// pipeline's return.
    pub press_to_return: Option<i64>,
    /// What the pipeline timed of the press itself.
    pub phases: Phases,
    /// How each word of `words` splits into stages, `None` where it has no
    /// latency.
    pub stages: Vec<Option<Attribution>>,
    /// Counted groups whose receipt is ambiguous.
    pub ambiguous: usize,
    /// Groups that do not count, such as another speaker's, that the field
    /// wrote.
    pub leaked: usize,
    /// Groups that do not count whose output might belong to a counted group.
    pub unclear: usize,
    /// Word errors of the final text against the counted words, as spoken,
    /// and how many words that reference holds. Both are normalized, so `25`
    /// matches `twenty five`.
    pub errors: usize,
    pub reference_words: usize,
    /// The written checks of the final text, when the entry has a written
    /// reference.
    pub written: Option<WrittenScore>,
    /// Expected names the final text holds, when the entry has a written
    /// reference and the corpus has vocabulary files.
    pub names: Option<NameScore>,
}

/// What the pipeline timed of a press itself, in nanoseconds, as it logs
/// them. `None` where it timed nothing: streaming times no delivery phase,
/// and only a daemon times the whole execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Phases {
    pub recording: Option<i64>,
    pub transcription: Option<i64>,
    pub delivery: Option<i64>,
    pub execution: Option<i64>,
    /// The recording's end to the end of the last phase that timed it.
    pub after_recording: Option<i64>,
}

impl Phases {
    fn from_marks(marks: &[TimelineMark]) -> Self {
        let nanos = |ms: u64| i64::try_from(ms.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
        let mut phases = Self::default();
        for mark in marks {
            match mark.kind {
                MarkKind::PhaseTimed {
                    phase,
                    elapsed_ms,
                    after_recording_ms,
                } => {
                    let elapsed = Some(nanos(elapsed_ms));
                    match phase {
                        Phase::Recording => phases.recording = elapsed,
                        Phase::Transcription => phases.transcription = elapsed,
                        Phase::Delivery => phases.delivery = elapsed,
                    }
                    if let Some(after) = after_recording_ms {
                        phases.after_recording = Some(nanos(after));
                    }
                }
                MarkKind::ExecutionTimed { elapsed_ms } => {
                    phases.execution = Some(nanos(elapsed_ms));
                }
                _ => {}
            }
        }
        phases
    }
}

/// What one entry's trials are scored against.
#[derive(Clone, Copy)]
pub(super) struct Reference<'a> {
    pub(super) alignment: &'a Alignment,
    pub(super) written: Option<&'a str>,
    pub(super) vocabulary: &'a VocabularyInputs,
}

/// What one trial delivered, and when.
pub(super) struct Delivered<'a> {
    /// The edits the trial's output reported, and the text they left.
    pub(super) edits: &'a [OutputEdit],
    pub(super) final_text: &'a str,
    /// Where the replay placed sample zero.
    pub(super) origin_ns: u64,
    /// Samples of silence the replay added before the entry.
    pub(super) padding: u64,
    /// The press, for a press-origin trial.
    pub(super) press_ns: Option<u64>,
    pub(super) ready_ns: u64,
    /// `None` when capture ended before release.
    pub(super) release_ns: Option<u64>,
    /// When the driver's call returned.
    pub(super) returned_ns: u64,
    pub(super) trace: &'a Trace<'a>,
}

/// Scores one trial, splitting each landed word's latency along its trace.
pub(super) fn score_trial(
    reference: Reference<'_>,
    delivered: Delivered<'_>,
) -> Result<TrialScore, EditError> {
    let alignment = reference.alignment;
    let Delivered {
        edits,
        final_text,
        origin_ns,
        padding,
        press_ns,
        ready_ns,
        release_ns,
        returned_ns,
        trace,
    } = delivered;
    let groups: Vec<_> = alignment
        .groups()
        .filter(|group| group.written().is_some())
        .collect();
    let forms: Vec<&str> = groups.iter().filter_map(|group| group.written()).collect();
    let received = receipts(edits, final_text, &forms, alignment.comparison())?;
    let paths = Paths::from_trace(trace, final_text);

    let spoken: Vec<&str> = alignment
        .groups()
        .filter(|group| group.counts())
        .flat_map(|group| group.spoken())
        .collect();
    let spoken = spoken.join(" ");
    let errors = word_errors(&spoken, final_text);
    let (written, names) = reference
        .written
        .map(|written| score_written(written, reference.vocabulary, final_text))
        .unzip();
    let between = |from: Option<u64>, to: Option<u64>| {
        from.zip(to).map(|(from, to)| signed(to) - signed(from))
    };
    let speech_end = alignment
        .speech_end()
        .map(|end| origin_ns + (padding + end) * SAMPLE_NANOS);
    let first_text = edits.iter().map(|edit| edit.at_ns).min();
    let last_text = edits.iter().map(|edit| edit.at_ns).max();
    let marked = |found: fn(&MarkKind) -> bool| {
        trace
            .marks
            .iter()
            .find(|mark| found(&mark.kind))
            .map(|mark| mark.at_ns)
    };
    let finalized = marked(|kind| matches!(kind, MarkKind::Finalized { .. }));
    let requested = marked(|kind| *kind == MarkKind::Requested);
    let running = marked(|kind| *kind == MarkKind::Running);
    let claimed = marked(|kind| *kind == MarkKind::Claimed);
    let mut score = TrialScore {
        words: Vec::new(),
        finish: None,
        final_edit: between(speech_end, last_text),
        request: between(press_ns, requested),
        queue: between(requested, running),
        claim: between(running, claimed),
        startup: between(claimed.or(press_ns), Some(ready_ns)),
        press_to_first_text: between(press_ns, first_text),
        press_to_last_text: between(press_ns, last_text),
        release_to_last_text: between(release_ns, last_text),
        ready_to_first_finalized: between(Some(ready_ns), finalized),
        press_to_return: between(press_ns, Some(returned_ns)),
        phases: Phases::from_marks(trace.marks),
        stages: Vec::new(),
        ambiguous: 0,
        leaked: 0,
        unclear: 0,
        errors: errors.substitutions + errors.deletions + errors.insertions,
        reference_words: normalized_words(&spoken).len(),
        written: written.map(Into::into),
        names: names.flatten().map(Into::into),
    };
    let mut last = None;
    for (group, received) in groups.into_iter().zip(received) {
        if !group.counts() {
            match received.receipt {
                Receipt::Landed(_) => score.leaked += 1,
                Receipt::Ambiguous => score.unclear += 1,
                Receipt::Missed => {}
            }
            continue;
        }
        last = Some(received.receipt);
        let ends: Vec<u64> = group.ends().map(|end| padding + end).collect();
        let Receipt::Landed(at_ns) = received.receipt else {
            if received.receipt == Receipt::Ambiguous {
                score.ambiguous += 1;
            }
            score.words.extend(ends.iter().map(|_| None));
            score.stages.extend(ends.iter().map(|_| None));
            continue;
        };
        score.words.extend(ends.iter().map(|&end| {
            let spoken_end = origin_ns + end * SAMPLE_NANOS;
            Some(signed(at_ns) - signed(spoken_end))
        }));
        let attributed = match &paths {
            Some(paths) => paths.group(origin_ns, &received.words, &ends, at_ns),
            None => vec![Attribution::Unsplit; ends.len()],
        };
        score.stages.extend(attributed.into_iter().map(Some));
    }
    if let Some(Receipt::Landed(at_ns)) = last {
        score.finish = between(speech_end, Some(at_ns));
    }
    Ok(score)
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use serde_json::json;

    use super::*;
    use crate::latency::alignment::fixture::{parse, twenty_five};

    fn edit(at_ms: u64, replaced: Range<usize>, inserted: &str) -> OutputEdit {
        OutputEdit {
            at_ns: at_ms * 1_000_000,
            replaced,
            inserted: inserted.to_owned(),
        }
    }

    fn typed<'a>(
        edits: &'a [OutputEdit],
        final_text: &'a str,
        trace: &'a Trace<'a>,
    ) -> Delivered<'a> {
        Delivered {
            edits,
            final_text,
            origin_ns: 0,
            padding: 0,
            press_ns: None,
            ready_ns: 0,
            release_ns: None,
            returned_ns: 0,
            trace,
        }
    }

    fn score_against(alignment: &Alignment, delivered: Delivered<'_>) -> TrialScore {
        let reference = Reference {
            alignment,
            written: None,
            vocabulary: &VocabularyInputs::default(),
        };
        score_trial(reference, delivered).unwrap()
    }

    #[test]
    fn each_word_counts_from_its_own_spoken_end() {
        let alignment = parse(&twenty_five()).unwrap();
        let edits = [edit(450, 0..0, "25"), edit(640, 2..2, ".")];
        let trace = Trace::default();
        let score = score_against(&alignment, typed(&edits, "25.", &trace));
        assert_eq!(score.words, [Some(345_000_000), Some(145_000_000)]);
        assert_eq!(score.stages, [Some(Attribution::Unsplit); 2]);

        // Added silence and a later origin move the spoken end with them.
        let later = score_against(
            &alignment,
            Delivered {
                origin_ns: 20_000_000,
                padding: 1_600,
                ..typed(&edits, "25.", &trace)
            },
        );
        assert_eq!(later.words, [Some(225_000_000), Some(25_000_000)]);
    }

    #[test]
    fn a_daemon_trial_splits_the_press_to_ready_at_each_daemon_mark() {
        let alignment = parse(&twenty_five()).unwrap();
        let edits = [edit(450, 0..0, "25.")];
        let mark = |at_ns, kind| aria_bench_driver::TimelineMark { at_ns, kind };
        let marks = [
            mark(1_000, MarkKind::Requested),
            mark(1_500, MarkKind::Dispatched),
            mark(3_000, MarkKind::Running),
            mark(7_000, MarkKind::Claimed),
        ];
        let daemon = Trace {
            marks: &marks,
            ..Trace::default()
        };
        let pipeline = Trace::default();
        let pressed = |delivered: Delivered<'_>| {
            score_against(
                &alignment,
                Delivered {
                    press_ns: Some(400),
                    ready_ns: 10_000,
                    ..delivered
                },
            )
        };

        let hosted = pressed(typed(&edits, "25.", &daemon));
        let built = pressed(typed(&edits, "25.", &pipeline));

        let splits = |score: &TrialScore| [score.request, score.queue, score.claim, score.startup];
        assert_eq!(
            splits(&hosted),
            [Some(600), Some(2_000), Some(4_000), Some(3_000)]
        );
        assert_eq!(splits(&built), [None, None, None, Some(9_600)]);
    }

    #[test]
    fn the_pipelines_own_timings_come_from_its_marks() {
        let alignment = parse(&twenty_five()).unwrap();
        let edits = [edit(450, 0..0, "25.")];
        let mark = |at_ns, kind| TimelineMark { at_ns, kind };
        let timed = |phase, elapsed_ms, after_recording_ms| MarkKind::PhaseTimed {
            phase,
            elapsed_ms,
            after_recording_ms,
        };
        let marks = [
            mark(1_000, timed(Phase::Recording, 9_000, None)),
            mark(2_000, timed(Phase::Transcription, 9_300, Some(300))),
            mark(3_000, timed(Phase::Delivery, 40, Some(340))),
            mark(4_000, MarkKind::ExecutionTimed { elapsed_ms: 9_350 }),
        ];
        let trace = Trace {
            marks: &marks,
            ..Trace::default()
        };

        let score = score_against(
            &alignment,
            Delivered {
                press_ns: Some(400),
                returned_ns: 5_400,
                ..typed(&edits, "25.", &trace)
            },
        );

        let ms = |ms: i64| Some(ms * 1_000_000);
        assert_eq!(
            score.phases,
            Phases {
                recording: ms(9_000),
                transcription: ms(9_300),
                delivery: ms(40),
                execution: ms(9_350),
                // Complete delivery ends on its delivery phase.
                after_recording: ms(340),
            }
        );
        assert_eq!(score.press_to_return, Some(5_000));
    }

    #[test]
    fn finish_counts_from_the_end_of_speech_cleanup_removes() {
        let mut value = twenty_five();
        value["words"] = json!([
            { "spoken": "go", "speaker": "owner", "start": 0, "end": 800 },
            { "spoken": "um", "speaker": "owner", "start": 1000, "end": 1600 },
            { "spoken": "hey", "speaker": "guest", "start": 1700, "end": 2400 }
        ]);
        value["groups"] = json!([
            { "words": 1, "written": "go", "counts": true },
            { "words": 1, "written": null, "counts": false },
            { "words": 1, "written": "hey", "counts": false }
        ]);
        let score = score_against(
            &parse(&value).unwrap(),
            typed(&[edit(500, 0..0, "go")], "go", &Trace::default()),
        );

        assert_eq!(score.words, [Some(450_000_000)]);
        assert_eq!(score.finish, Some(400_000_000));
    }

    #[test]
    fn a_missed_last_word_leaves_no_finish() {
        let mut value = twenty_five();
        value["groups"] = json!([
            { "words": 1, "written": "twenty", "counts": true },
            { "words": 1, "written": "five", "counts": true }
        ]);
        let score = score_against(
            &parse(&value).unwrap(),
            typed(&[edit(450, 0..0, "twenty")], "twenty", &Trace::default()),
        );

        assert_eq!(score.words, [Some(345_000_000), None]);
        assert_eq!(score.finish, None);
    }

    #[test]
    fn the_worked_trial_splits_each_word_of_25_along_its_own_path() {
        use crate::latency::stages::worked::{FIVE, TWENTY, recorded, split};

        let alignment = parse(&twenty_five()).unwrap();
        let edits = [edit(450, 0..0, "25"), edit(640, 2..2, ".")];
        let recorded = recorded();

        let score = score_against(&alignment, typed(&edits, "25.", &recorded.trace()));

        assert_eq!(score.words, [Some(345_000_000), Some(145_000_000)]);
        assert_eq!(score.stages, [Some(split(TWENTY)), Some(split(FIVE))]);
    }

    #[test]
    fn a_guest_word_that_matches_the_owners_withholds_its_receipt() {
        let mut value = twenty_five();
        value["words"] = json!([
            { "spoken": "go", "speaker": "owner", "start": 0, "end": 800 },
            { "spoken": "go", "speaker": "guest", "start": 400, "end": 1600 }
        ]);
        value["groups"] = json!([
            { "words": 1, "written": "go", "counts": true },
            { "words": 1, "written": "go", "counts": false }
        ]);
        let score = score_against(
            &parse(&value).unwrap(),
            typed(&[edit(500, 0..0, "go")], "go", &Trace::default()),
        );
        assert_eq!(
            score,
            TrialScore {
                words: vec![None],
                finish: None,
                final_edit: Some(450_000_000),
                request: None,
                queue: None,
                claim: None,
                startup: None,
                press_to_first_text: None,
                press_to_last_text: None,
                release_to_last_text: None,
                ready_to_first_finalized: None,
                press_to_return: None,
                phases: Phases::default(),
                stages: vec![None],
                ambiguous: 1,
                leaked: 0,
                unclear: 1,
                errors: 0,
                reference_words: 1,
                written: None,
                names: None,
            }
        );
    }
}
