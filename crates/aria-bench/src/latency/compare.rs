//! Keep a row for every scheduled trial. Dropping missing trials could reward a
//! build for losing its slowest results.

use std::borrow::Cow;
use std::collections::BTreeMap;

use aria_bench_driver::{
    Admission, AttemptOutcome, Delivery, Depth, Device, MarkKind, Origin, Output, RunnerKind,
    TimelineAttempt, TimelineHeader, TimelineTrial, TrialOutcome, Writing, fingerprint_files,
};
use serde::Serialize;

use super::record::{BlockRecord, Ended, FieldRecord, TrialRecord, block_ids};
use super::run::{LatencyRunError, Settings, WARM_UP};
use super::schedule::Side;
use super::score::{Delivered, Reference, score_trial};
use super::stages::StageReport;
use super::stats::{
    Counts, Harm, Metric, PairedCounts, PairedEntry, Rank, Verdict, error_rate_harm, harm,
    landed_percent, percentile,
};
use super::{Trace, TrialScore};
use crate::speech::corpus::Corpus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    Scored(Box<TrialScore>),
    ProductFailure,
    Invalid(Invalidity),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invalidity {
    Unrun,
    FieldUntrusted,
    DriverRefused,
    BarrierBroken,
    Unrecorded,
    FieldSealedNothing,
    AudioRejected,
    AdmissionUnrecorded,
    CaptureNeverReady,
    ReplayLate,
    PaddingMismatch,
    EditsUnreplayable,
}

impl Invalidity {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unrun => "unrun",
            Self::FieldUntrusted => "field untrusted",
            Self::DriverRefused => "driver refused",
            Self::BarrierBroken => "barrier broken",
            Self::Unrecorded => "unrecorded",
            Self::FieldSealedNothing => "field sealed nothing",
            Self::AudioRejected => "audio rejected",
            Self::AdmissionUnrecorded => "admission unrecorded",
            Self::CaptureNeverReady => "capture never ready",
            Self::ReplayLate => "replay late",
            Self::PaddingMismatch => "padding mismatch",
            Self::EditsUnreplayable => "edits unreplayable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub entry: usize,
    pub repeat: u32,
    pub padding: u64,
    pub observed: Observed,
}

pub(super) struct Evidence<'a> {
    pub(super) trial: &'a TrialRecord,
    pub(super) block: &'a BlockRecord,
    pub(super) recorded: &'a [TimelineTrial],
    pub(super) text: TextSource<'a>,
    pub(super) reference: Reference<'a>,
}

pub(super) enum TextSource<'a> {
    Timeline,
    Field(Option<&'a FieldRecord>),
}

pub(super) fn judge(evidence: Evidence<'_>, settings: &Settings) -> Observed {
    let Evidence {
        trial,
        block,
        recorded,
        text,
        reference,
    } = evidence;
    if block.ended == Ended::Unrun {
        return Observed::Invalid(Invalidity::Unrun);
    }
    if block_fails(block, recorded, trial.trial) {
        return Observed::ProductFailure;
    }
    if matches!(block.ended, Ended::Untrusted { trial: stopped, .. } if stopped == trial.trial) {
        return Observed::Invalid(Invalidity::FieldUntrusted);
    }
    let Some(line) = recorded.iter().find(|line| line.trial == trial.trial) else {
        return Observed::Invalid(unrecorded(&block.ended));
    };
    let field = match text {
        TextSource::Timeline => None,
        TextSource::Field(Some(field)) => Some(field),
        TextSource::Field(None) => return Observed::Invalid(Invalidity::FieldSealedNothing),
    };
    match line.outcome {
        TrialOutcome::Failed(_) => return Observed::ProductFailure,
        TrialOutcome::Rejected(_) => return Observed::Invalid(Invalidity::AudioRejected),
        TrialOutcome::Heard | TrialOutcome::NoSpeech => {}
    }
    match admitted(line) {
        Some(admission) if admission != settings.admission() => {
            return Observed::ProductFailure;
        }
        None if settings.own_voice.is_some() => {
            return Observed::Invalid(Invalidity::AdmissionUnrecorded);
        }
        Some(_) | None => {}
    }
    let Some(ready_ns) = line.ready_ns else {
        return Observed::Invalid(Invalidity::CaptureNeverReady);
    };
    if line.late_ns > settings.max_late_ms.saturating_mul(1_000_000) {
        return Observed::Invalid(Invalidity::ReplayLate);
    }
    if line.padding_samples != trial.padding {
        return Observed::Invalid(Invalidity::PaddingMismatch);
    }
    let trace = Trace::from(line);
    let (edits, final_text) = match field {
        None => (
            &line.edits,
            Cow::Owned(settings.output.final_text(&line.attempts)),
        ),
        Some(_) if has_unrecovered_refusal(&trace) => return Observed::ProductFailure,
        Some(field) => (&field.edits, Cow::Borrowed(field.final_text.as_str())),
    };
    let delivered = Delivered {
        edits,
        final_text: &final_text,
        origin_ns: line.origin_ns,
        padding: trial.padding,
        runner: settings.runner,
        press_ns: (settings.origin == Origin::Press).then_some(line.origin_ns),
        ready_ns,
        release_ns: line.release_ns,
        returned_ns: line.ended_ns,
        trace: &trace,
    };
    match score_trial(reference, delivered) {
        Ok(score) => Observed::Scored(Box::new(score)),
        Err(_) => Observed::Invalid(Invalidity::EditsUnreplayable),
    }
}

fn unrecorded(ended: &Ended) -> Invalidity {
    match ended {
        Ended::Untrusted { .. } => Invalidity::FieldUntrusted,
        Ended::Refused { .. } => Invalidity::DriverRefused,
        Ended::Broken { .. } => Invalidity::BarrierBroken,
        Ended::Complete
        | Ended::Failed { .. }
        | Ended::Crashed { .. }
        | Ended::Unreceived { .. }
        | Ended::Unrun => Invalidity::Unrecorded,
    }
}

fn admitted(line: &TimelineTrial) -> Option<Admission> {
    line.marks.iter().find_map(|mark| match mark.kind {
        MarkKind::Admitting { admission } => Some(admission),
        _ => None,
    })
}

fn block_fails(block: &BlockRecord, recorded: &[TimelineTrial], trial: u64) -> bool {
    let first = block.trials.first().map(|trial| trial.trial);
    let stopped_on = match &block.ended {
        Ended::Failed { .. } | Ended::Crashed { .. } => {
            block_ids(&block.trials).take(recorded.len() + 1).last()
        }
        Ended::Unreceived { trial } => Some(*trial),
        Ended::Complete
        | Ended::Refused { .. }
        | Ended::Untrusted { .. }
        | Ended::Broken { .. }
        | Ended::Unrun => None,
    };
    let stopped_on = match stopped_on {
        Some(WARM_UP) => first,
        stopped_on => stopped_on,
    };
    let warm_up_failed = recorded
        .iter()
        .any(|line| line.trial == WARM_UP && matches!(line.outcome, TrialOutcome::Failed(_)));
    stopped_on == Some(trial) || (warm_up_failed && first == Some(trial))
}

/// Retries can combine pieces or deliver them separately. Without piece IDs,
/// only an exact text match proves recovery.
fn has_unrecovered_refusal(trace: &Trace<'_>) -> bool {
    let attempts = trace.attempts;
    let inserted_after = |index: usize| {
        attempts[index + 1..]
            .iter()
            .filter(|later| later.outcome == AttemptOutcome::Inserted)
    };
    let places = |attempt: &TimelineAttempt, piece: u64| {
        attempt
            .layout
            .iter()
            .flatten()
            .any(|placed| placed.piece == piece)
    };
    let recovered = |index: usize, refused: &TimelineAttempt| match refused.layout.as_deref() {
        None | Some([]) => inserted_after(index).any(|later| later.text == refused.text),
        Some(pieces) => pieces
            .iter()
            .all(|placed| inserted_after(index).any(|later| places(later, placed.piece))),
    };
    attempts.iter().enumerate().any(|(index, attempt)| {
        attempt.outcome != AttemptOutcome::Inserted && !recovered(index, attempt)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    Streaming,
    Complete,
}

impl Condition {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Complete => "complete",
        }
    }
}

impl From<Delivery> for Condition {
    fn from(delivery: Delivery) -> Self {
        match delivery {
            Delivery::Streaming => Self::Streaming,
            Delivery::Complete => Self::Complete,
        }
    }
}

/// Use nanoseconds for latency and percentage points for rates. A missing
/// required margin disables verdicts for all checks.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Margins {
    pub word_p50: Option<f64>,
    pub word_p90: Option<f64>,
    pub finish_p50: Option<f64>,
    pub landed: Option<f64>,
    pub spoken_errors: Option<f64>,
}

pub(super) const GATED_REPEATS: u32 = 10;

pub(super) struct Policy {
    condition: Condition,
    runner: RunnerKind,
    measure_only: Option<String>,
    margins: Margins,
}

impl Policy {
    pub(super) fn new(
        settings: &Settings,
        corpus: &Corpus,
        margins: Margins,
    ) -> Result<Self, LatencyRunError> {
        let condition = settings.condition()?;
        let measure_only = measure_only(settings, corpus);
        let margins = if measure_only.is_none() {
            margins
        } else {
            Margins::default()
        };
        Ok(Self {
            condition,
            runner: settings.runner,
            measure_only,
            margins,
        })
    }

    pub(super) const fn condition(&self) -> Condition {
        self.condition
    }

    pub(super) fn measure_only(&self) -> Option<&str> {
        self.measure_only.as_deref()
    }

    pub(super) const fn margins(&self) -> Margins {
        self.margins
    }

    pub(super) fn compare(
        &self,
        rows: &Sides<Vec<Row>>,
        identities: &[Option<Identity>],
    ) -> Report {
        compare(
            &rows.baseline,
            &rows.candidate,
            identity_gate(identities),
            self.condition,
            self.runner,
            self.margins,
        )
    }
}

fn identity_gate(identities: &[Option<Identity>]) -> Gate {
    let mut present = identities.iter().flatten();
    let Some(first) = present.next() else {
        return Gate::inconclusive("no block recorded its driver's settings".to_owned());
    };
    let mut differing: Vec<&str> = Vec::new();
    for other in present {
        for name in first.differences(other) {
            if !differing.contains(&name) {
                differing.push(name);
            }
        }
    }
    let missing = identities
        .iter()
        .filter(|identity| identity.is_none())
        .count();
    let mut reasons = Vec::new();
    if missing > 0 {
        reasons.push(format!(
            "{missing} of {} blocks recorded no driver settings",
            identities.len()
        ));
    }
    if !differing.is_empty() {
        reasons.push(format!("blocks differ in {}", differing.join(", ")));
    }
    if reasons.is_empty() {
        Gate::PASS
    } else {
        Gate::inconclusive(reasons.join("; "))
    }
}

fn measure_only(settings: &Settings, corpus: &Corpus) -> Option<String> {
    if settings.output == Output::Memory {
        return Some("a memory run times insertion calls, not field receipt".to_owned());
    }
    if settings.output == Output::Clipboard {
        return Some(
            "a clipboard run times the pasteboard write, not what an app receives".to_owned(),
        );
    }
    if unwritten(&settings.depth, corpus).next().is_some() {
        return Some("some entries lack the written reference cleanup is judged by".to_owned());
    }
    (settings.repeats < GATED_REPEATS).then(|| {
        format!(
            "{} repeats of each entry are fewer than the {GATED_REPEATS} a verdict needs",
            settings.repeats
        )
    })
}

pub(super) fn unwritten<'c>(depth: &Depth, corpus: &'c Corpus) -> impl Iterator<Item = &'c str> {
    let cleaned = matches!(depth, Depth::Cleaned { .. });
    corpus
        .entries()
        .iter()
        .filter(move |entry| cleaned && entry.written.is_none())
        .map(|entry| entry.id.as_str())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Identity {
    profile: String,
    runner: RunnerKind,
    model: String,
    device: Device,
    language: String,
    writing: Option<Writing>,
    strategy: String,
    stride_ms: Option<u32>,
    own_voice: Option<[String; 3]>,
}

impl From<&TimelineHeader> for Identity {
    fn from(header: &TimelineHeader) -> Self {
        Self {
            profile: header.profile.clone(),
            runner: header.runner,
            model: fingerprint_files(&header.model.files),
            device: header.device,
            language: header.language.clone(),
            writing: header.writing,
            strategy: header.strategy.clone(),
            stride_ms: header.stride_ms,
            own_voice: header.own_voice.as_ref().map(|own_voice| {
                [
                    &own_voice.speaker_model,
                    &own_voice.segmentation_model,
                    &own_voice.profiles,
                ]
                .map(|identity| fingerprint_files(&identity.files))
            }),
        }
    }
}

impl Identity {
    fn differences(&self, other: &Self) -> impl Iterator<Item = &'static str> {
        let Self {
            profile,
            runner,
            model,
            device,
            language,
            writing,
            strategy,
            stride_ms,
            own_voice,
        } = self;
        [
            ("build profile", *profile == other.profile),
            ("runner", *runner == other.runner),
            ("model", *model == other.model),
            ("device", *device == other.device),
            ("language", *language == other.language),
            ("writing", *writing == other.writing),
            ("streaming strategy", *strategy == other.strategy),
            ("stride", *stride_ms == other.stride_ms),
            ("own-voice models", *own_voice == other.own_voice),
        ]
        .into_iter()
        .filter_map(|(name, same)| (!same).then_some(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    WordP50,
    WordP90,
    FinishP50,
    Landed,
    SpokenErrors,
    /// Written checks allow no regression and require a written reference.
    WrittenWords,
    WrittenMarks,
    WrittenCase,
    NameHits,
}

impl Measure {
    pub const fn name(self) -> &'static str {
        match self {
            Self::WordP50 => "word p50",
            Self::WordP90 => "word p90",
            Self::FinishP50 => "finish p50",
            Self::Landed => "landed",
            Self::SpokenErrors => "spoken errors",
            Self::WrittenWords => "written words",
            Self::WrittenMarks => "written marks",
            Self::WrittenCase => "written case",
            Self::NameHits => "name hits",
        }
    }

    pub const fn is_latency(self) -> bool {
        matches!(self, Self::WordP50 | Self::WordP90 | Self::FinishP50)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    Latency(Rank),
    Percent(f64),
    Empty,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub measure: Measure,
    pub required: bool,
    pub baseline: Reading,
    pub candidate: Reading,
    pub harm: Harm,
    pub verdict: Option<Verdict>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    pub verdict: Verdict,
    pub reason: Option<String>,
}

impl Gate {
    pub const PASS: Self = Self {
        verdict: Verdict::Pass,
        reason: None,
    };

    const fn inconclusive(reason: String) -> Self {
        Self {
            verdict: Verdict::Inconclusive,
            reason: Some(reason),
        }
    }

    const fn fail(reason: String) -> Self {
        Self {
            verdict: Verdict::Fail,
            reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overall {
    Judged(Verdict),
    Measured,
}

impl Overall {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Judged(verdict) => verdict.name(),
            Self::Measured => "measured",
        }
    }
}

impl Check {
    fn new(
        measure: Measure,
        required: bool,
        entries: &[PairedEntry<'_>],
        metric: Metric,
        margin: Option<f64>,
    ) -> Self {
        let read = |candidate: bool| {
            let pooled: Vec<Option<i64>> = entries
                .iter()
                .flat_map(|entry| {
                    if candidate {
                        entry.candidate
                    } else {
                        entry.baseline
                    }
                })
                .copied()
                .collect();
            let reading = match metric {
                Metric::Percentile(percent) => percentile(&pooled, percent).map(Reading::Latency),
                Metric::Landed => landed_percent(&pooled).map(Reading::Percent),
            };
            reading.unwrap_or(Reading::Empty)
        };
        let harm = harm(entries, metric);
        Self {
            measure,
            required,
            baseline: read(false),
            candidate: read(true),
            harm,
            verdict: margin.map(|margin| harm.verdict(margin)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Sides<T> {
    pub baseline: T,
    pub candidate: T,
}

impl<T> Sides<T> {
    pub const fn new(baseline: T, candidate: T) -> Self {
        Self {
            baseline,
            candidate,
        }
    }

    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Sides<U> {
        Sides {
            baseline: f(self.baseline),
            candidate: f(self.candidate),
        }
    }

    pub const fn as_ref(&self) -> Sides<&T> {
        Sides {
            baseline: &self.baseline,
            candidate: &self.candidate,
        }
    }

    pub fn side_mut(&mut self, side: Side) -> &mut T {
        match side {
            Side::Baseline => &mut self.baseline,
            Side::Candidate => &mut self.candidate,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub invalid: Sides<usize>,
    pub invalid_reasons: Sides<BTreeMap<Invalidity, usize>>,
    pub product_failures: Sides<usize>,
    pub schedule: Gate,
    pub identity: Gate,
    pub product: Gate,
    pub leakage: Gate,
    pub checks: Vec<Check>,
    pub overall: Overall,
    pub stages: StageSplit,
    pub diagnostics: Diagnostics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageSplit {
    Split(Sides<StageReport>),
    /// Complete delivery does not identify individual source words.
    NotApplicable,
}

pub fn compare(
    baseline: &[Row],
    candidate: &[Row],
    identity: Gate,
    condition: Condition,
    runner: RunnerKind,
    margins: Margins,
) -> Report {
    let rows = Sides::new(baseline, candidate);
    let invalid_reasons = rows.map(|rows| {
        let mut reasons = BTreeMap::new();
        for row in rows {
            if let Observed::Invalid(reason) = &row.observed {
                *reasons.entry(*reason).or_insert(0) += 1;
            }
        }
        reasons
    });
    let invalid = invalid_reasons
        .as_ref()
        .map(|reasons| reasons.values().sum::<usize>());
    let product_failures = rows.map(|rows| {
        rows.iter()
            .filter(|row| row.observed == Observed::ProductFailure)
            .count()
    });

    let keys = |rows: &[Row]| -> Vec<(usize, u32, u64)> {
        let mut keys: Vec<_> = rows
            .iter()
            .map(|row| (row.entry, row.repeat, row.padding))
            .collect();
        keys.sort_unstable();
        keys
    };
    let schedule = if baseline.is_empty() {
        Gate::inconclusive("the schedule holds no trials".to_owned())
    } else if keys(baseline) != keys(candidate) {
        Gate::inconclusive("the builds ran different schedules".to_owned())
    } else if invalid != Sides::new(0, 0) {
        Gate::inconclusive(format!(
            "{} baseline and {} candidate trials are invalid",
            invalid.baseline, invalid.candidate
        ))
    } else {
        Gate::PASS
    };
    let product = match (product_failures.baseline, product_failures.candidate) {
        (_, failures) if failures > 0 => {
            Gate::fail(format!("the candidate failed {failures} trials"))
        }
        (0, 0) => Gate::PASS,
        (failures, _) => Gate::inconclusive(format!("the baseline failed {failures} trials")),
    };
    let scores: Vec<&TrialScore> = candidate
        .iter()
        .filter_map(|row| match &row.observed {
            Observed::Scored(score) => Some(&**score),
            _ => None,
        })
        .collect();
    let leaked: usize = scores.iter().map(|score| score.leaked).sum();
    let unclear: usize = scores.iter().map(|score| score.unclear).sum();
    let leakage = if leaked > 0 {
        Gate::fail(format!(
            "the candidate wrote {leaked} word groups that don't count, such as a guest's"
        ))
    } else if unclear > 0 {
        Gate::inconclusive(format!(
            "unscored word groups with ambiguous matches in the candidate's output: {unclear}"
        ))
    } else {
        Gate::PASS
    };

    let pairs = pairs(baseline, candidate);
    let entries = pooled_pairs(&pairs);
    let words: Vec<PairedEntry<'_>> = entries
        .values()
        .map(|pooled| PairedEntry {
            baseline: &pooled.words.baseline,
            candidate: &pooled.words.candidate,
        })
        .collect();
    let finishes: Vec<PairedEntry<'_>> = entries
        .values()
        .map(|pooled| PairedEntry {
            baseline: &pooled.finishes.baseline,
            candidate: &pooled.finishes.candidate,
        })
        .collect();
    let counts: Vec<PairedCounts> = entries
        .values()
        .map(|pooled| PairedCounts {
            baseline: pooled.counts.baseline,
            candidate: pooled.counts.candidate,
        })
        .collect();
    let error_rate = |side: fn(&PairedCounts) -> Counts| {
        let total = counts.iter().map(side).sum::<Counts>();
        total.percent().map_or(Reading::Empty, Reading::Percent)
    };
    let streaming = condition == Condition::Streaming;
    let written = entries.values().map(|pooled| pooled.written).fold(
        Sides::<WrittenCounts>::default(),
        |total, more| {
            Sides::new(
                total.baseline + more.baseline,
                total.candidate + more.candidate,
            )
        },
    );
    let gated = margins.finish_p50.is_some()
        && margins.landed.is_some()
        && margins.spoken_errors.is_some()
        && (!streaming || (margins.word_p50.is_some() && margins.word_p90.is_some()));
    let margin = |margin: Option<f64>| margin.filter(|_| gated);
    let spoken_errors = error_rate_harm(&counts);
    let checks = vec![
        Check::new(
            Measure::WordP50,
            streaming,
            &words,
            Metric::Percentile(50),
            margin(margins.word_p50),
        ),
        Check::new(
            Measure::WordP90,
            streaming,
            &words,
            Metric::Percentile(90),
            margin(margins.word_p90),
        ),
        Check::new(
            Measure::FinishP50,
            true,
            &finishes,
            Metric::Percentile(50),
            margin(margins.finish_p50),
        ),
        Check::new(
            Measure::Landed,
            true,
            &words,
            Metric::Landed,
            margin(margins.landed),
        ),
        Check {
            measure: Measure::SpokenErrors,
            required: true,
            baseline: error_rate(|entry| entry.baseline),
            candidate: error_rate(|entry| entry.candidate),
            harm: spoken_errors,
            verdict: margin(margins.spoken_errors).map(|margin| spoken_errors.verdict(margin)),
        },
        written_check(
            Measure::WrittenWords,
            written.map(|counts| counts.words),
            gated,
        ),
        written_check(
            Measure::WrittenMarks,
            written.map(|counts| counts.marks),
            gated,
        ),
        written_check(
            Measure::WrittenCase,
            written.map(|counts| counts.case),
            gated,
        ),
        name_check(written.map(|counts| counts.names), gated),
    ];

    let overall = if gated {
        let required = [&schedule, &identity, &product, &leakage]
            .into_iter()
            .map(|gate| gate.verdict)
            .chain(
                checks
                    .iter()
                    .filter(|check| check.required)
                    .filter_map(|check| check.verdict),
            );
        Overall::Judged(
            required.fold(Verdict::Pass, |overall, verdict| match (overall, verdict) {
                (Verdict::Fail, _) | (_, Verdict::Fail) => Verdict::Fail,
                (Verdict::Inconclusive, _) | (_, Verdict::Inconclusive) => Verdict::Inconclusive,
                (Verdict::Pass, Verdict::Pass) => Verdict::Pass,
            }),
        )
    } else {
        Overall::Measured
    };
    let stages = match condition {
        Condition::Streaming => StageSplit::Split(rows.map(|rows| {
            StageReport::from_attributions(
                rows.iter()
                    .filter_map(|row| match &row.observed {
                        Observed::Scored(score) => Some(score),
                        _ => None,
                    })
                    .flat_map(|score| score.stages.iter().flatten()),
            )
        })),
        Condition::Complete => StageSplit::NotApplicable,
    };
    let diagnostics = Diagnostics::new(rows, &pairs, invalid, runner);
    Report {
        invalid,
        invalid_reasons,
        product_failures,
        schedule,
        identity,
        product,
        leakage,
        checks,
        overall,
        stages,
        diagnostics,
    }
}

/// Percentiles use trials both builds scored. Counts use each build's own
/// results. Neither affects the verdict.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Diagnostics {
    pub first_word_p50: Sides<Option<Rank>>,
    pub final_edit_p50: Sides<Option<Rank>>,
    /// The daemon measures startup from the microphone claim until capture is ready.
    /// The pipeline measures it from the press on press-origin trials.
    pub startup_p50: Sides<Option<Rank>>,
    pub daemon: DaemonSplit,
    pub press_to_first_text_p50: Sides<Option<Rank>>,
    pub press_to_last_text_p50: Sides<Option<Rank>>,
    pub press_to_return_p50: Sides<Option<Rank>>,
    pub release_to_last_text_p50: Sides<Option<Rank>>,
    pub ready_to_first_finalized_p50: Sides<Option<Rank>>,
    pub phases: PhaseReadings,
    pub pairs: usize,
    pub negative_latencies: Sides<usize>,
    pub ambiguous: Sides<usize>,
    /// Invalid trials already include these unrun trials.
    pub unrun: Sides<usize>,
    pub invalid_percent: Sides<Option<f64>>,
    /// Candidate minus baseline in percentage points, across all scheduled
    /// trials.
    pub invalid_difference: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DaemonSplit {
    Split {
        /// From the press to decoding Start. Requires a press origin.
        request: Sides<Option<Rank>>,
        /// From decoding Start until the press job starts.
        queue: Sides<Option<Rank>>,
        /// From job start to the microphone claim.
        claim: Sides<Option<Rank>>,
    },
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhaseReadings {
    pub recording: Sides<Option<Rank>>,
    pub transcription: Sides<Option<Rank>>,
    /// Streaming includes delivery in transcription.
    pub delivery: Sides<Option<Rank>>,
    /// Only the daemon times the whole press.
    pub execution: Sides<Option<Rank>>,
    /// From the end of recording to the end of the last timed phase.
    pub after_recording: Sides<Option<Rank>>,
}

impl Diagnostics {
    fn new(
        rows: Sides<&[Row]>,
        pairs: &[(usize, Sides<&TrialScore>)],
        invalid: Sides<usize>,
        runner: RunnerKind,
    ) -> Self {
        let scores = rows.map(|rows| {
            rows.iter()
                .filter_map(|row| match &row.observed {
                    Observed::Scored(score) => Some(&**score),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        let paired = Sides::new(
            pairs
                .iter()
                .map(|(_, scores)| scores.baseline)
                .collect::<Vec<_>>(),
            pairs
                .iter()
                .map(|(_, scores)| scores.candidate)
                .collect::<Vec<_>>(),
        );
        let p50 = |value: fn(&TrialScore) -> Option<Option<i64>>| {
            paired.as_ref().map(|scores| {
                let values: Vec<Option<i64>> = scores.iter().filter_map(|s| value(s)).collect();
                percentile(&values, 50)
            })
        };
        let count = |value: fn(&TrialScore) -> usize| {
            scores
                .as_ref()
                .map(|scores| scores.iter().map(|s| value(s)).sum())
        };
        let invalid_percent = Sides::new(
            (rows.baseline, invalid.baseline),
            (rows.candidate, invalid.candidate),
        )
        .map(|(rows, invalid)| {
            (!rows.is_empty()).then(|| 100.0 * invalid as f64 / rows.len() as f64)
        });
        Self {
            first_word_p50: p50(|score| score.words.first().copied()),
            final_edit_p50: p50(|score| score.final_edit.map(Some)),
            startup_p50: p50(|score| score.startup.map(Some)),
            daemon: match runner {
                RunnerKind::Daemon => DaemonSplit::Split {
                    request: p50(|score| score.request.map(Some)),
                    queue: p50(|score| score.queue.map(Some)),
                    claim: p50(|score| score.claim.map(Some)),
                },
                RunnerKind::Pipeline => DaemonSplit::NotApplicable,
            },
            press_to_first_text_p50: p50(|score| score.press_to_first_text.map(Some)),
            press_to_last_text_p50: p50(|score| score.press_to_last_text.map(Some)),
            press_to_return_p50: p50(|score| score.press_to_return.map(Some)),
            release_to_last_text_p50: p50(|score| score.release_to_last_text.map(Some)),
            ready_to_first_finalized_p50: p50(|score| score.ready_to_first_finalized.map(Some)),
            phases: PhaseReadings {
                recording: p50(|score| score.phases.recording.map(Some)),
                transcription: p50(|score| score.phases.transcription.map(Some)),
                delivery: p50(|score| score.phases.delivery.map(Some)),
                execution: p50(|score| score.phases.execution.map(Some)),
                after_recording: p50(|score| score.phases.after_recording.map(Some)),
            },
            pairs: pairs.len(),
            negative_latencies: count(|score| {
                score
                    .words
                    .iter()
                    .flatten()
                    .filter(|&&latency| latency < 0)
                    .count()
            }),
            ambiguous: count(|score| score.ambiguous),
            unrun: rows.map(|rows| {
                rows.iter()
                    .filter(|row| row.observed == Observed::Invalid(Invalidity::Unrun))
                    .count()
            }),
            invalid_percent,
            invalid_difference: invalid_percent
                .baseline
                .zip(invalid_percent.candidate)
                .map(|(baseline, candidate)| candidate - baseline),
        }
    }
}

fn written_check(measure: Measure, counts: Sides<Counts>, gated: bool) -> Check {
    let applies = counts.baseline.words > 0;
    let read = |counts: Counts| counts.percent().map_or(Reading::Empty, Reading::Percent);
    let harm = match (counts.baseline.percent(), counts.candidate.percent()) {
        (Some(baseline), Some(candidate)) => Harm::Measured {
            observed: candidate - baseline,
            interval: None,
        },
        _ => Harm::Unmeasured,
    };
    Check {
        measure,
        required: applies,
        baseline: read(counts.baseline),
        candidate: read(counts.candidate),
        harm,
        verdict: (gated && applies).then_some(
            if counts.candidate.errors > counts.baseline.errors {
                Verdict::Fail
            } else {
                Verdict::Pass
            },
        ),
    }
}

fn name_check(missed: Sides<Counts>, gated: bool) -> Check {
    let hits = |missed: Reading| match missed {
        Reading::Percent(percent) => Reading::Percent(100.0 - percent),
        other => other,
    };
    let check = written_check(Measure::NameHits, missed, gated);
    Check {
        baseline: hits(check.baseline),
        candidate: hits(check.candidate),
        ..check
    }
}

#[derive(Default)]
struct Pooled {
    words: Sides<Vec<Option<i64>>>,
    finishes: Sides<Vec<Option<i64>>>,
    counts: Sides<Counts>,
    written: Sides<WrittenCounts>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WrittenCounts {
    words: Counts,
    marks: Counts,
    case: Counts,
    names: Counts,
}

impl From<&TrialScore> for WrittenCounts {
    fn from(score: &TrialScore) -> Self {
        let mut counts = Self::default();
        if let Some(written) = score.written {
            counts.words = Counts {
                errors: written.words.total(),
                words: written.reference_words,
            };
            counts.marks = Counts {
                errors: written.punctuation.total(),
                words: written.reference_marks,
            };
            counts.case = Counts {
                errors: written.case,
                words: written.reference_words,
            };
        }
        if let Some(names) = score.names {
            counts.names = Counts {
                errors: names.expected - names.found,
                words: names.expected,
            };
        }
        counts
    }
}

impl std::ops::Add for WrittenCounts {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            words: self.words + other.words,
            marks: self.marks + other.marks,
            case: self.case + other.case,
            names: self.names + other.names,
        }
    }
}

impl Pooled {
    fn push(&mut self, side: Side, score: &TrialScore) {
        self.words.side_mut(side).extend_from_slice(&score.words);
        if !score.words.is_empty() {
            self.finishes.side_mut(side).push(score.finish);
        }
        let counts = self.counts.side_mut(side);
        *counts = *counts
            + Counts {
                errors: score.errors,
                words: score.reference_words,
            };
        let written = self.written.side_mut(side);
        *written = *written + WrittenCounts::from(score);
    }
}

fn scored(rows: &[Row]) -> BTreeMap<(usize, u32, u64), &TrialScore> {
    rows.iter()
        .filter_map(|row| match &row.observed {
            Observed::Scored(score) => Some(((row.entry, row.repeat, row.padding), &**score)),
            _ => None,
        })
        .collect()
}

fn pairs<'r>(baseline: &'r [Row], candidate: &'r [Row]) -> Vec<(usize, Sides<&'r TrialScore>)> {
    let candidate = scored(candidate);
    scored(baseline)
        .into_iter()
        .filter_map(|(key, baseline)| {
            let &candidate = candidate.get(&key)?;
            Some((key.0, Sides::new(baseline, candidate)))
        })
        .collect()
}

fn pooled_pairs(pairs: &[(usize, Sides<&TrialScore>)]) -> BTreeMap<usize, Pooled> {
    let mut entries: BTreeMap<usize, Pooled> = BTreeMap::new();
    for &(entry, scores) in pairs {
        let pooled = entries.entry(entry).or_default();
        pooled.push(Side::Baseline, scores.baseline);
        pooled.push(Side::Candidate, scores.candidate);
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speech::results::{NameScore, WrittenScore};

    const MARGINS: Margins = Margins {
        word_p50: Some(0.0),
        word_p90: Some(0.0),
        finish_p50: Some(0.0),
        landed: Some(0.0),
        spoken_errors: Some(0.0),
    };

    const FAIL: Overall = Overall::Judged(Verdict::Fail);

    fn scored(entry: usize, repeat: u32, words: &[Option<i64>]) -> Row {
        Row {
            entry,
            repeat,
            padding: u64::from(repeat) * 10,
            observed: Observed::Scored(Box::new(TrialScore {
                words: words.to_vec(),
                finish: words.last().copied().flatten(),
                final_edit: None,
                request: None,
                queue: None,
                claim: None,
                startup: None,
                press_to_first_text: None,
                press_to_last_text: None,
                release_to_last_text: None,
                ready_to_first_finalized: None,
                press_to_return: None,
                phases: crate::latency::score::Phases::default(),
                stages: Vec::new(),
                ambiguous: 0,
                leaked: 0,
                unclear: 0,
                errors: 0,
                reference_words: words.len(),
                written: None,
                names: None,
            })),
        }
    }

    fn rows(words: &[Option<i64>]) -> Vec<Row> {
        (0..2)
            .flat_map(|entry| (0..2).map(move |repeat| (entry, repeat)))
            .map(|(entry, repeat)| scored(entry, repeat, words))
            .collect()
    }

    #[test]
    fn more_word_errors_fail_even_when_every_word_lands_on_time() {
        let baseline = rows(&[Some(100), Some(200)]);
        let mut candidate = baseline.clone();
        for row in &mut candidate {
            if let Observed::Scored(score) = &mut row.observed {
                score.errors = 1;
            }
        }
        let report = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );
        let quality = report
            .checks
            .iter()
            .find(|check| check.measure == Measure::SpokenErrors)
            .unwrap();
        assert_eq!(quality.candidate, Reading::Percent(50.0));
        assert_eq!(quality.verdict, Some(Verdict::Fail));
        assert_eq!(report.overall, FAIL);
    }

    fn written(mut rows: Vec<Row>) -> Vec<Row> {
        for row in &mut rows {
            if let Observed::Scored(score) = &mut row.observed {
                let words = if row.entry == 0 { 3 } else { 1 };
                score.written = Some(WrittenScore {
                    reference_words: words,
                    reference_marks: 1,
                    ..WrittenScore::default()
                });
                score.names = Some(NameScore {
                    expected: 2,
                    found: 2,
                });
            }
        }
        rows
    }

    fn check(report: &Report, measure: Measure) -> &Check {
        report
            .checks
            .iter()
            .find(|check| check.measure == measure)
            .unwrap()
    }

    const WRITTEN: [Measure; 4] = [
        Measure::WrittenWords,
        Measure::WrittenMarks,
        Measure::WrittenCase,
        Measure::NameHits,
    ];

    #[test]
    fn identical_builds_pass_every_check() {
        let same = rows(&[Some(100), Some(200)]);
        let report = compare(
            &same,
            &same,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );
        assert_eq!(report.overall, Overall::Judged(Verdict::Pass));
        assert!(
            report
                .checks
                .iter()
                .filter(|check| check.required)
                .all(|check| check.verdict == Some(Verdict::Pass))
        );
    }

    #[test]
    fn unchanged_written_text_passes_on_errors_pooled_before_dividing() {
        let mut baseline = written(rows(&[Some(100)]));
        if let Observed::Scored(score) = &mut baseline[0].observed {
            score.written.as_mut().unwrap().words.substitutions = 1;
        }
        let candidate = baseline.clone();

        let report = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );

        for measure in WRITTEN {
            let check = check(&report, measure);
            assert!(check.required, "{measure:?}");
            assert_eq!(check.verdict, Some(Verdict::Pass), "{measure:?}");
        }
        assert_eq!(
            check(&report, Measure::WrittenWords).baseline,
            Reading::Percent(12.5)
        );
        assert_eq!(
            check(&report, Measure::NameHits).candidate,
            Reading::Percent(100.0)
        );
        assert_eq!(report.overall, Overall::Judged(Verdict::Pass));
    }

    #[test]
    fn any_written_loss_fails_the_candidate() {
        let baseline = written(rows(&[Some(100)]));
        let fails = |measure, change: fn(&mut TrialScore)| {
            let mut candidate = baseline.clone();
            if let Observed::Scored(score) = &mut candidate[3].observed {
                change(score);
            }
            let report = compare(
                &baseline,
                &candidate,
                Gate::PASS,
                Condition::Streaming,
                RunnerKind::Pipeline,
                MARGINS,
            );
            assert_eq!(
                check(&report, measure).verdict,
                Some(Verdict::Fail),
                "{measure:?}"
            );
            assert_eq!(report.overall, FAIL, "{measure:?}");
            report
        };

        fails(Measure::WrittenWords, |score| {
            score.written.as_mut().unwrap().words.insertions += 1;
        });
        fails(Measure::WrittenMarks, |score| {
            score.written.as_mut().unwrap().punctuation.deletions += 1;
        });
        fails(Measure::WrittenCase, |score| {
            score.written.as_mut().unwrap().case += 1;
        });
        let lost_a_name = fails(Measure::NameHits, |score| {
            score.names.as_mut().unwrap().found -= 1;
        });
        assert_eq!(
            check(&lost_a_name, Measure::NameHits).candidate,
            Reading::Percent(87.5)
        );
    }

    #[test]
    fn written_checks_do_not_apply_without_written_references() {
        let same = rows(&[Some(100)]);

        let report = compare(
            &same,
            &same,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );

        for measure in WRITTEN {
            let check = check(&report, measure);
            assert!(!check.required, "{measure:?}");
            assert_eq!(check.verdict, None, "{measure:?}");
            assert_eq!(check.baseline, Reading::Empty, "{measure:?}");
        }
        assert_eq!(report.overall, Overall::Judged(Verdict::Pass));
    }

    #[test]
    fn an_invalid_trial_blocks_a_pass_and_counts_against_the_full_schedule() {
        let baseline = rows(&[Some(100), Some(200)]);
        let mut candidate = baseline.clone();
        candidate[3].observed = Observed::Invalid(Invalidity::ReplayLate);
        let report = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );
        assert_eq!(report.invalid, Sides::new(0, 1));
        assert_eq!(report.schedule.verdict, Verdict::Inconclusive);
        assert_eq!(report.overall, Overall::Judged(Verdict::Inconclusive));
    }

    #[test]
    fn a_product_failure_or_a_guest_word_fails_the_candidate() {
        let baseline = rows(&[Some(100)]);
        let mut failed = baseline.clone();
        failed[0].observed = Observed::ProductFailure;
        assert_eq!(
            compare(
                &baseline,
                &failed,
                Gate::PASS,
                Condition::Streaming,
                RunnerKind::Pipeline,
                MARGINS
            )
            .overall,
            FAIL
        );

        let mut leaked = baseline.clone();
        if let Observed::Scored(score) = &mut leaked[1].observed {
            score.leaked = 1;
        }
        let report = compare(
            &baseline,
            &leaked,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );
        assert_eq!(report.leakage.verdict, Verdict::Fail);
        assert_eq!(report.overall, FAIL);
    }

    #[test]
    fn complete_delivery_gates_on_its_finish_not_its_first_words() {
        let baseline = rows(&[Some(100), Some(50)]);
        let candidate = rows(&[Some(300), Some(50)]);
        let complete = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Complete,
            RunnerKind::Pipeline,
            MARGINS,
        );
        assert_eq!(complete.overall, Overall::Judged(Verdict::Pass));
        let streaming = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );
        assert_eq!(streaming.overall, FAIL);
    }

    #[test]
    fn without_every_required_margin_a_comparison_only_measures() {
        let baseline = rows(&[Some(100), Some(50)]);
        let candidate = rows(&[Some(300), Some(50)]);
        let no_word_margins = Margins {
            word_p50: None,
            word_p90: None,
            ..MARGINS
        };

        for (condition, margins) in [
            (Condition::Streaming, Margins::default()),
            (Condition::Streaming, no_word_margins),
            (
                Condition::Complete,
                Margins {
                    landed: None,
                    ..MARGINS
                },
            ),
        ] {
            let report = compare(
                &baseline,
                &candidate,
                Gate::PASS,
                condition,
                RunnerKind::Pipeline,
                margins,
            );
            assert_eq!(report.overall, Overall::Measured);
            assert!(report.checks.iter().all(|check| check.verdict.is_none()));
            assert_eq!(
                check(&report, Measure::WordP90).harm,
                Harm::Measured {
                    observed: 200.0,
                    interval: Some((200.0, 200.0))
                }
            );
        }
        let complete = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Complete,
            RunnerKind::Pipeline,
            no_word_margins,
        );
        assert_eq!(complete.overall, Overall::Judged(Verdict::Pass));
    }

    #[test]
    fn each_check_judges_by_its_own_margin() {
        let baseline = rows(&[Some(100), Some(200)]);
        let candidate = rows(&[Some(150), Some(250)]);
        let margins = Margins {
            word_p50: Some(60.0),
            word_p90: Some(40.0),
            finish_p50: Some(60.0),
            ..MARGINS
        };

        let report = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            margins,
        );

        assert_eq!(
            check(&report, Measure::WordP50).verdict,
            Some(Verdict::Pass)
        );
        assert_eq!(
            check(&report, Measure::WordP90).verdict,
            Some(Verdict::Fail)
        );
        assert_eq!(
            check(&report, Measure::FinishP50).verdict,
            Some(Verdict::Pass)
        );
        assert_eq!(report.overall, FAIL);
    }

    #[test]
    fn diagnostic_p50s_cover_only_the_trials_both_builds_scored() {
        let first_words = |words: [i64; 4]| -> Vec<Row> {
            (0..4)
                .zip(words)
                .map(|(row, word): (u32, i64)| scored(row as usize / 2, row % 2, &[Some(word)]))
                .collect()
        };
        let mut baseline = first_words([0, 100, 200, 300]);
        baseline[0].observed = Observed::Invalid(Invalidity::ReplayLate);
        let mut candidate = first_words([50, 100, 200, 0]);
        candidate[3].observed = Observed::Invalid(Invalidity::ReplayLate);

        let diagnostics = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        )
        .diagnostics;

        assert_eq!(diagnostics.pairs, 2);
        assert_eq!(
            diagnostics.first_word_p50,
            Sides::new(Some(Rank::Reached(100)), Some(Rank::Reached(100)))
        );
    }

    #[test]
    fn an_unrun_trial_counts_as_invalid_and_apart() {
        let baseline = rows(&[Some(100)]);
        let mut candidate = baseline.clone();
        candidate[2].observed = Observed::Invalid(Invalidity::ReplayLate);
        candidate[3].observed = Observed::Invalid(Invalidity::Unrun);

        let report = compare(
            &baseline,
            &candidate,
            Gate::PASS,
            Condition::Streaming,
            RunnerKind::Pipeline,
            MARGINS,
        );

        assert_eq!(report.invalid, Sides::new(0, 2));
        assert_eq!(report.diagnostics.unrun, Sides::new(0, 1));
        assert_eq!(
            report.invalid_reasons.candidate,
            BTreeMap::from([(Invalidity::Unrun, 1), (Invalidity::ReplayLate, 1)])
        );
        assert_eq!(report.schedule.verdict, Verdict::Inconclusive);
        assert_eq!(
            report.schedule.reason.as_deref(),
            Some("0 baseline and 2 candidate trials are invalid")
        );
    }

    #[test]
    fn a_schedule_the_builds_do_not_share_is_inconclusive() {
        let baseline = rows(&[Some(100)]);
        let candidate = baseline[..3].to_vec();
        assert_eq!(
            compare(
                &baseline,
                &candidate,
                Gate::PASS,
                Condition::Streaming,
                RunnerKind::Pipeline,
                MARGINS
            )
            .schedule
            .verdict,
            Verdict::Inconclusive
        );
    }

    #[test]
    fn text_delivery_gave_up_on_fails_its_trial() {
        use std::ops::Range;

        use aria_bench_driver::PlacedPiece;

        let attempt = |text: &str, outcome| TimelineAttempt {
            start_ns: 0,
            end_ns: 0,
            text: text.to_owned(),
            layout: None,
            outcome,
        };
        let refused = || AttemptOutcome::Refused("the target changed".to_owned());
        let laid_out = |attempts: &[TimelineAttempt; 2], layouts: [&[(u64, Range<usize>)]; 2]| {
            let mut attempts = attempts.clone();
            for (attempt, layout) in attempts.iter_mut().zip(layouts) {
                let placed = layout.iter().cloned();
                attempt.layout = Some(
                    placed
                        .map(|(piece, bytes)| PlacedPiece { piece, bytes })
                        .collect(),
                );
            }
            attempts
        };
        let unrecovered_by = |attempts: &[TimelineAttempt]| {
            has_unrecovered_refusal(&Trace {
                attempts,
                ..Trace::default()
            })
        };

        let retried = [
            attempt("go", refused()),
            attempt("go", AttemptOutcome::Inserted),
        ];
        let abandoned = [
            attempt("go", AttemptOutcome::Inserted),
            attempt("on", refused()),
        ];
        let copied = [attempt("go", AttemptOutcome::Copied)];
        let joined = [
            attempt("go", refused()),
            attempt("go on", AttemptOutcome::Inserted),
        ];
        let replaced = [
            attempt("go", refused()),
            attempt("on", AttemptOutcome::Inserted),
        ];

        assert!(!unrecovered_by(&retried));
        assert!(unrecovered_by(&abandoned));
        assert!(unrecovered_by(&copied));
        assert!(!unrecovered_by(&laid_out(
            &joined,
            [&[(0, 0..2)], &[(0, 0..2), (1, 3..5)]]
        )));
        assert!(unrecovered_by(&laid_out(
            &replaced,
            [&[(0, 0..2)], &[(1, 0..2)]]
        )));
        assert!(unrecovered_by(&joined));
        assert!(unrecovered_by(&laid_out(&joined, [&[], &[(0, 0..5)]])));
    }
}
