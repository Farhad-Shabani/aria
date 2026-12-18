//! `report.json`: what a comparison of a run's builds concluded.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use aria_bench_driver::{TimelineTrial, TrialOutcome};
use serde::Serialize;

use super::compare::{DaemonSplit, Margins, Measure, PhaseReadings, Reading, Sides, StageSplit};
use super::record::{SCORING, SideRecord, VERSION};
use super::run::{Compared, LatencyRunError, WARM_UP};
use super::stats::{Harm, Rank, Verdict};
use super::{Spread, StageReport};

pub(super) const REPORT_FILE: &str = "report.json";
const NANOS_PER_MS: f64 = 1e6;

#[derive(Serialize)]
struct ReportFile<'r> {
    version: u32,
    scoring: u32,
    output: &'static str,
    condition: &'static str,
    margins: MarginsFile,
    invalid: Sides<usize>,
    /// How many of each build's invalid trials each reason accounts for.
    invalid_reasons: Sides<BTreeMap<&'static str, usize>>,
    product_failures: Sides<usize>,
    schedule: &'static str,
    identity: &'static str,
    product: &'static str,
    leakage: &'static str,
    /// Why each gate that didn't pass didn't, by gate.
    reasons: BTreeMap<&'static str, &'r str>,
    checks: Vec<CheckFile>,
    overall: &'static str,
    /// Why the comparison only measures, whatever its margins.
    measure_only: Option<&'r str>,
    /// How receipts were matched against the alignments.
    comparisons: Vec<&'static str>,
    /// Diagnostics only: no check reads them.
    stages: StagesFile,
    diagnostics: DiagnosticsFile,
}

/// Readings no check reads.
#[derive(Serialize)]
struct DiagnosticsFile {
    /// How each block's warm-up ended, in schedule order.
    warm_ups: Vec<WarmUpFile>,
    first_word_p50: Sides<ReadingFile>,
    final_edit_p50: Sides<ReadingFile>,
    /// From the microphone claim in a daemon run, from the press in a
    /// pipeline run.
    startup_p50: Sides<ReadingFile>,
    daemon: DaemonFile,
    press_to_first_text_p50: Sides<ReadingFile>,
    press_to_last_text_p50: Sides<ReadingFile>,
    press_to_return_p50: Sides<ReadingFile>,
    release_to_last_text_p50: Sides<ReadingFile>,
    ready_to_first_finalized_p50: Sides<ReadingFile>,
    /// What the pipeline timed of each press itself, as it logs them.
    phases: PhasesFile,
    /// The trials both builds scored, which the p50s cover.
    pairs: usize,
    negative_latencies: Sides<usize>,
    ambiguous: Sides<usize>,
    /// Trials of blocks left unrun, which `invalid` counts too.
    unrun: Sides<usize>,
    invalid_percent: Sides<Option<f64>>,
    invalid_difference_points: Option<f64>,
}

#[derive(Debug, Serialize)]
pub(super) struct WarmUpFile {
    pub(super) side: SideRecord,
    pub(super) outcome: &'static str,
}

pub(super) fn warm_up_outcome(recorded: &[TimelineTrial]) -> &'static str {
    match recorded
        .iter()
        .find(|line| line.trial == WARM_UP)
        .map(|line| &line.outcome)
    {
        None => "unrecorded",
        Some(TrialOutcome::Heard) => "heard",
        Some(TrialOutcome::NoSpeech) => "no_speech",
        Some(TrialOutcome::Failed(_)) => "failed",
        Some(TrialOutcome::Rejected(_)) => "rejected",
    }
}

/// What a hosted daemon added before the microphone claim.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum DaemonFile {
    Split {
        request_p50: Sides<ReadingFile>,
        queue_p50: Sides<ReadingFile>,
        claim_p50: Sides<ReadingFile>,
    },
    NotApplicable,
}

#[derive(Serialize)]
struct PhasesFile {
    recording_p50: Sides<ReadingFile>,
    transcription_p50: Sides<ReadingFile>,
    delivery_p50: Sides<ReadingFile>,
    execution_p50: Sides<ReadingFile>,
    after_recording_p50: Sides<ReadingFile>,
}

impl From<&PhaseReadings> for PhasesFile {
    fn from(phases: &PhaseReadings) -> Self {
        let latency =
            |rank: Option<Rank>| ReadingFile::from(rank.map_or(Reading::Empty, Reading::Latency));
        Self {
            recording_p50: phases.recording.map(latency),
            transcription_p50: phases.transcription.map(latency),
            delivery_p50: phases.delivery.map(latency),
            execution_p50: phases.execution.map(latency),
            after_recording_p50: phases.after_recording.map(latency),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum StagesFile {
    Split(Sides<BuildStagesFile>),
    NotApplicable,
}

impl From<&StageSplit> for StagesFile {
    fn from(split: &StageSplit) -> Self {
        match split {
            StageSplit::Split(reports) => Self::Split(reports.as_ref().map(BuildStagesFile::from)),
            StageSplit::NotApplicable => Self::NotApplicable,
        }
    }
}

/// Percentiles cover split and merged words.
#[derive(Serialize)]
struct BuildStagesFile {
    split: usize,
    merged: usize,
    unsplit: usize,
    stages: Vec<StageFile>,
}

#[derive(Serialize)]
struct StageFile {
    stage: &'static str,
    p50_ms: Option<f64>,
    p90_ms: Option<f64>,
}

impl From<&StageReport> for BuildStagesFile {
    fn from(report: &StageReport) -> Self {
        let stage = |stage, spread: Spread| StageFile {
            stage,
            p50_ms: spread.p50.map(|nanos| nanos as f64 / NANOS_PER_MS),
            p90_ms: spread.p90.map(|nanos| nanos as f64 / NANOS_PER_MS),
        };
        Self {
            split: report.split,
            merged: report.merged,
            unsplit: report.unsplit,
            stages: report
                .stages
                .iter()
                .map(|&(kind, spread)| stage(kind.name(), spread))
                .chain([stage("unattributed", report.unattributed)])
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct MarginsFile {
    word_p50_ms: Option<f64>,
    word_p90_ms: Option<f64>,
    finish_p50_ms: Option<f64>,
    landed_points: Option<f64>,
    spoken_errors_points: Option<f64>,
}

#[derive(Serialize)]
struct CheckFile {
    check: &'static str,
    required: bool,
    baseline: ReadingFile,
    candidate: ReadingFile,
    harm: HarmFile,
    verdict: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ReadingFile {
    Ms(f64),
    NotReached,
    Percent(f64),
    Empty,
}

impl From<Reading> for ReadingFile {
    fn from(reading: Reading) -> Self {
        match reading {
            Reading::Latency(Rank::Reached(nanos)) => Self::Ms(nanos as f64 / NANOS_PER_MS),
            Reading::Latency(Rank::NotReached) => Self::NotReached,
            Reading::Percent(percent) => Self::Percent(percent),
            Reading::Empty => Self::Empty,
        }
    }
}

/// How much worse the candidate is: milliseconds for a latency check,
/// percentage points otherwise.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum HarmFile {
    Measured {
        observed: f64,
        lower: Option<f64>,
        upper: Option<f64>,
    },
    LostPercentile,
    Unmeasured,
}

impl HarmFile {
    fn new(harm: Harm, measure: Measure) -> Self {
        let scale = if measure.is_latency() {
            NANOS_PER_MS
        } else {
            1.0
        };
        match harm {
            Harm::Measured { observed, interval } => Self::Measured {
                observed: observed / scale,
                lower: interval.map(|(lower, _)| lower / scale),
                upper: interval.map(|(_, upper)| upper / scale),
            },
            Harm::LostPercentile => Self::LostPercentile,
            Harm::Unmeasured => Self::Unmeasured,
        }
    }
}

pub(super) fn write_report(
    dir: &Path,
    compared: &Compared,
    warm_ups: Vec<WarmUpFile>,
    margins: Margins,
) -> Result<(), LatencyRunError> {
    let report = &compared.report;
    let latency =
        |rank: Option<Rank>| ReadingFile::from(rank.map_or(Reading::Empty, Reading::Latency));
    let diagnostics = &report.diagnostics;
    let file = ReportFile {
        version: VERSION,
        scoring: SCORING,
        output: compared.output.name(),
        condition: compared.condition.name(),
        margins: MarginsFile {
            word_p50_ms: margins.word_p50.map(|nanos| nanos / NANOS_PER_MS),
            word_p90_ms: margins.word_p90.map(|nanos| nanos / NANOS_PER_MS),
            finish_p50_ms: margins.finish_p50.map(|nanos| nanos / NANOS_PER_MS),
            landed_points: margins.landed,
            spoken_errors_points: margins.spoken_errors,
        },
        invalid: report.invalid,
        invalid_reasons: report.invalid_reasons.as_ref().map(|reasons| {
            reasons
                .iter()
                .map(|(reason, &count)| (reason.name(), count))
                .collect()
        }),
        product_failures: report.product_failures,
        schedule: report.schedule.verdict.name(),
        identity: report.identity.verdict.name(),
        product: report.product.verdict.name(),
        leakage: report.leakage.verdict.name(),
        reasons: [
            ("schedule", &report.schedule),
            ("identity", &report.identity),
            ("product", &report.product),
            ("leakage", &report.leakage),
        ]
        .into_iter()
        .filter_map(|(name, gate)| Some((name, gate.reason.as_deref()?)))
        .collect(),
        checks: report
            .checks
            .iter()
            .map(|check| CheckFile {
                check: check.measure.name(),
                required: check.required,
                baseline: check.baseline.into(),
                candidate: check.candidate.into(),
                harm: HarmFile::new(check.harm, check.measure),
                verdict: check.verdict.map(Verdict::name),
            })
            .collect(),
        overall: report.overall.name(),
        measure_only: compared.measure_only.as_deref(),
        comparisons: compared
            .comparisons
            .iter()
            .map(|comparison| comparison.name())
            .collect(),
        stages: (&report.stages).into(),
        diagnostics: DiagnosticsFile {
            warm_ups,
            first_word_p50: diagnostics.first_word_p50.map(latency),
            final_edit_p50: diagnostics.final_edit_p50.map(latency),
            startup_p50: diagnostics.startup_p50.map(latency),
            daemon: match diagnostics.daemon {
                DaemonSplit::Split {
                    request,
                    queue,
                    claim,
                } => DaemonFile::Split {
                    request_p50: request.map(latency),
                    queue_p50: queue.map(latency),
                    claim_p50: claim.map(latency),
                },
                DaemonSplit::NotApplicable => DaemonFile::NotApplicable,
            },
            press_to_first_text_p50: diagnostics.press_to_first_text_p50.map(latency),
            press_to_last_text_p50: diagnostics.press_to_last_text_p50.map(latency),
            press_to_return_p50: diagnostics.press_to_return_p50.map(latency),
            release_to_last_text_p50: diagnostics.release_to_last_text_p50.map(latency),
            ready_to_first_finalized_p50: diagnostics.ready_to_first_finalized_p50.map(latency),
            phases: (&diagnostics.phases).into(),
            pairs: diagnostics.pairs,
            negative_latencies: diagnostics.negative_latencies,
            ambiguous: diagnostics.ambiguous,
            unrun: diagnostics.unrun,
            invalid_percent: diagnostics.invalid_percent,
            invalid_difference_points: diagnostics.invalid_difference,
        },
    };
    let path = dir.join(REPORT_FILE);
    let record = |source| LatencyRunError::Record {
        path: path.clone(),
        source,
    };
    let bytes = serde_json::to_vec_pretty(&file).map_err(record)?;
    let io = |source| LatencyRunError::Io {
        path: path.clone(),
        source,
    };
    let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
    staged.write_all(&bytes).map_err(io)?;
    staged.persist(&path).map_err(|error| io(error.error))?;
    Ok(())
}
