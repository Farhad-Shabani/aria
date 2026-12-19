use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use aria_bench::latency::Spread;
use aria_bench::latency::align::{self, Aligner};
use aria_bench::latency::compare::{
    DaemonSplit, Diagnostics, Gate, Invalidity, Margins, Measure, Overall, Reading, Sides,
    StageSplit,
};
use aria_bench::latency::run::{
    self, Compared, LatencyRunError, Plan, Progress, Settings, TrialText,
};
use aria_bench::latency::stats::{Harm, Rank, Verdict};
use aria_bench::latency::target::{Target, TargetError};
use aria_bench::speech::corpus::Corpus;
use aria_bench::speech::driver::DriverError;
use aria_bench::speech::matrix;
use aria_bench_driver::{DepthKind, Origin, Output, OwnVoice, RunnerKind};
use aria_kit::primitives::user_home;
use clap::{Args, Subcommand, ValueEnum};

use crate::cli::{
    self, DRIVERS, DeliveryArg, DeviceArg, Exit, Failure, arm_interrupt, failed, usage,
};

const NANOS_PER_MS: f64 = 1e6;

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Time spoken words with Montreal Forced Aligner. Skip existing
    /// alignments.
    Align(AlignCli),
    /// Compare two drivers on the same recordings. Use `--retain-text` to
    /// rescore the run later.
    Run(Box<RunCli>),
    /// Rescore a run saved with `--retain-text`. A verdict requires all
    /// applicable margins.
    Compare(CompareCli),
}

#[derive(Args)]
pub(crate) struct AlignCli {
    /// Corpus name under `build/corpora` or a directory path containing `/`.
    #[arg(long)]
    corpus: String,

    /// Path to the Montreal Forced Aligner executable.
    #[arg(long, default_value = "mfa")]
    mfa: PathBuf,

    /// Pronunciation dictionary name or path.
    #[arg(long, default_value = "english_us_arpa")]
    dictionary: String,

    /// Acoustic model name or path.
    #[arg(long, default_value = "english_us_arpa")]
    acoustic_model: String,
}

#[derive(Args)]
pub(crate) struct RunCli {
    /// Aligned corpus under `build/corpora` or a directory path containing `/`.
    #[arg(long)]
    corpus: String,

    /// Driver name under `build/drivers` or an executable path containing `/`.
    #[arg(long)]
    baseline: String,

    /// Driver name or executable path, as for `--baseline`.
    #[arg(long)]
    candidate: String,

    /// Speech engine name from `stt.backend`.
    #[arg(long)]
    backend: String,

    /// Each driver uses its own default model unless you specify one.
    #[arg(long)]
    model: Option<String>,

    /// Set the prediction interval and required matches for both drivers.
    /// Requires streaming delivery with `--runner pipeline`.
    #[arg(long, value_name = "MSxCOUNT")]
    agreement: Option<aria_bench_driver::AgreementProfile>,

    #[arg(long, value_enum, default_value_t = DeviceArg::Auto)]
    device: DeviceArg,

    /// Defaults to the language in settings.
    #[arg(long)]
    language: Option<String>,

    #[arg(long, value_enum)]
    depth: DepthArg,

    /// The daemon requires pipeline depth, a model, an explicit device and
    /// field or clipboard output.
    #[arg(long, value_enum, default_value_t = RunnerArg::Pipeline)]
    runner: RunnerArg,

    /// Use the daemon owner filter. Short turns can pass without
    /// identification. Supply `--speaker-model`, `--segmentation-model` and
    /// `--profiles-dir`.
    #[arg(long)]
    own_voice_only: bool,

    /// Path to the model from `speaker.model`.
    #[arg(long, requires = "own_voice_only")]
    speaker_model: Option<String>,

    /// Path to the model from `speaker.segmentation_model`.
    #[arg(long, requires = "own_voice_only")]
    segmentation_model: Option<String>,

    /// Enrolled profiles directory, including the owner.
    #[arg(long, requires = "own_voice_only")]
    profiles_dir: Option<String>,

    #[arg(long, value_enum)]
    delivery: DeliveryArg,

    /// Start the timeline at the press or when capture is ready.
    #[arg(long, value_enum, default_value_t = OriginArg::Press)]
    origin: OriginArg,

    /// Use an even number of repeats per entry per build. A verdict requires at
    /// least 10.
    #[arg(long, default_value_t = 10)]
    repeats: u32,

    /// Seed for the leading silence in each repeat.
    #[arg(long, default_value_t = 0)]
    seed: u64,

    /// Exclusive upper bound on leading silence, in samples.
    #[arg(long, default_value_t = 1_280)]
    stride_samples: u64,

    #[arg(long, default_value_t = 320)]
    chunk_samples: u32,

    /// Delay from the end of the audio to release.
    #[arg(long, default_value_t = 300)]
    release_delay_ms: u32,

    /// Invalidate trials that exceed this replay delay.
    #[arg(long, default_value_t = 10)]
    max_late_ms: u64,

    /// Clipboard output requires complete delivery.
    #[arg(long, value_enum, default_value_t = OutputArg::Memory)]
    output: OutputArg,

    /// Allow field trials to take focus and type into the focused app.
    #[arg(long)]
    allow_typing: bool,

    /// Allow clipboard trials to replace and clear the system clipboard.
    #[arg(long)]
    allow_clipboard: bool,

    /// How long to wait for the field to show the posted text.
    #[arg(long, default_value_t = 5_000)]
    receipt_ms: u64,

    /// The run directory must not already exist.
    #[arg(long)]
    out: PathBuf,

    /// Keep trial text in timelines and field files for `latency compare`.
    #[arg(long)]
    retain_text: bool,

    #[command(flatten)]
    margins: MarginArgs,
}

#[derive(Args)]
pub(crate) struct CompareCli {
    /// Run directory from `latency run --retain-text`.
    #[arg(long)]
    run: PathBuf,

    #[command(flatten)]
    margins: MarginArgs,
}

#[derive(Args)]
struct MarginArgs {
    #[arg(long)]
    margin_word_p50_ms: Option<f64>,

    #[arg(long)]
    margin_word_p90_ms: Option<f64>,

    #[arg(long)]
    margin_finish_p50_ms: Option<f64>,

    /// Maximum drop in the share of delivered words, in percentage points.
    #[arg(long)]
    margin_landed_points: Option<f64>,

    /// Maximum increase in spoken word error rate, in percentage points.
    #[arg(long)]
    margin_spoken_errors_points: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DepthArg {
    Pipeline,
    Vocabulary,
    Cleaned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum RunnerArg {
    Pipeline,
    Daemon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OriginArg {
    Press,
    Capture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputArg {
    Memory,
    Field,
    Clipboard,
}

pub(crate) fn run(command: &Command) -> ExitCode {
    let ended = match command {
        Command::Align(args) => align_corpus(args),
        Command::Run(args) => run_trials(args),
        Command::Compare(args) => {
            margins(&args.margins).and_then(|margins| compare_folder(&args.run, margins))
        }
    };
    ended
        .unwrap_or_else(|failure| {
            crate::print_error(&failure.error);
            failure.exit
        })
        .into()
}

fn align_corpus(args: &AlignCli) -> Result<Exit, Failure> {
    let root = cli::workspace_root().map_err(usage)?;
    let folder = cli::corpus_folder(&args.corpus, &root).map_err(usage)?;
    let corpus = Corpus::load(&folder)
        .with_context(|| format!("corpus {}", args.corpus))
        .map_err(usage)?;
    let aligner = Aligner {
        program: args.mfa.clone(),
        dictionary: args.dictionary.clone(),
        acoustic_model: args.acoustic_model.clone(),
    };
    let interrupt = arm_interrupt()?;
    let aligned = align::align(&corpus, &aligner, &interrupt.token()).map_err(failed)?;
    eprintln!(
        "aligned {}, already aligned {}, failed {}",
        aligned.files.len(),
        aligned.already_aligned,
        aligned.failed.len()
    );
    for (id, unplaced) in &aligned.spoken_forms {
        eprintln!("{id}: keeps spoken forms, because {unplaced}");
    }
    for (id, reason) in &aligned.failed {
        eprintln!("{id}: {reason}");
    }
    Ok(if aligned.failed.is_empty() {
        Exit::Clean
    } else {
        Exit::Failed
    })
}

fn run_trials(args: &RunCli) -> Result<Exit, Failure> {
    let root = cli::workspace_root().map_err(usage)?;
    let home = user_home::resolve().map_err(usage)?;
    let drivers = root.join(DRIVERS);
    let baseline = cli::open_driver(&args.baseline, &drivers, &home).map_err(usage)?;
    let candidate = cli::open_driver(&args.candidate, &drivers, &home).map_err(usage)?;
    let folder = cli::corpus_folder(&args.corpus, &root).map_err(usage)?;
    let corpus = Corpus::load(&folder)
        .with_context(|| format!("corpus {}", args.corpus))
        .map_err(usage)?;
    let kind = match args.depth {
        DepthArg::Pipeline => DepthKind::Pipeline,
        DepthArg::Vocabulary => DepthKind::Vocabulary,
        DepthArg::Cleaned => DepthKind::Cleaned,
    };
    let settings = Settings {
        backend: args.backend.clone(),
        agreement: args.agreement,
        model: args
            .model
            .as_deref()
            .map(cli::absolute)
            .transpose()
            .map_err(usage)?,
        device: args.device.device(),
        language: args.language.clone(),
        depth: matrix::depth(kind, args.delivery.into(), &corpus, None),
        runner: match args.runner {
            RunnerArg::Pipeline => RunnerKind::Pipeline,
            RunnerArg::Daemon => RunnerKind::Daemon,
        },
        own_voice: own_voice(args)?,
        output: output(args)?,
        origin: match args.origin {
            OriginArg::Press => Origin::Press,
            OriginArg::Capture => Origin::Capture,
        },
        repeats: args.repeats,
        seed: args.seed,
        stride_samples: args.stride_samples,
        chunk_samples: args.chunk_samples,
        release_delay_ms: args.release_delay_ms,
        max_late_ms: args.max_late_ms,
        receipt_ms: args.receipt_ms,
    };
    let out = std::path::absolute(&args.out)
        .with_context(|| format!("{} has no absolute form", args.out.display()))
        .map_err(usage)?;
    let plan = Plan {
        corpus: &corpus,
        settings,
        baseline: &baseline,
        candidate: &candidate,
        margins: margins(&args.margins)?,
        text: if args.retain_text {
            TrialText::Retain
        } else {
            TrialText::Delete
        },
    };
    let interrupt = arm_interrupt()?;
    let compared = run::run(
        &plan,
        &out,
        &mut Target::launch,
        &mut |event| eprintln!("{}", progress(&event)),
        &interrupt.token(),
    )
    .map_err(run_failure)?;
    eprintln!("{}", out.display());
    print!("{}", table(&compared));
    Ok(exit(compared.report.overall))
}

fn output(args: &RunCli) -> Result<Output, Failure> {
    match args.output {
        OutputArg::Memory => Ok(Output::Memory),
        OutputArg::Field if args.allow_typing => Ok(Output::Field),
        OutputArg::Field => Err(usage(anyhow::anyhow!(
            "--output field types into the focused app and takes keyboard focus; \
             pass --allow-typing to let it"
        ))),
        OutputArg::Clipboard if args.allow_clipboard => Ok(Output::Clipboard),
        OutputArg::Clipboard => Err(usage(anyhow::anyhow!(
            "--output clipboard replaces the system clipboard; pass --allow-clipboard to \
             let it"
        ))),
    }
}

fn own_voice(args: &RunCli) -> Result<Option<OwnVoice>, Failure> {
    if !args.own_voice_only {
        return Ok(None);
    }
    if args.runner != RunnerArg::Daemon {
        return Err(usage(anyhow::anyhow!(
            "--own-voice-only needs --runner daemon: only a daemon run can pass only the \
             owner's voice"
        )));
    }
    let (Some(speaker_model), Some(segmentation_model), Some(profiles_dir)) = (
        &args.speaker_model,
        &args.segmentation_model,
        &args.profiles_dir,
    ) else {
        return Err(usage(anyhow::anyhow!(
            "--own-voice-only needs --speaker-model, --segmentation-model and --profiles-dir"
        )));
    };
    let absolute = |path: &str| cli::absolute(path).map_err(usage);
    Ok(Some(OwnVoice {
        speaker_model: absolute(speaker_model)?,
        segmentation_model: absolute(segmentation_model)?,
        profiles_dir: absolute(profiles_dir)?,
    }))
}

fn progress(event: &Progress<'_>) -> String {
    match event {
        Progress::Started {
            block,
            blocks,
            side,
            label,
        } => format!("block {}/{blocks}: {} {label}", block + 1, side.name()),
        Progress::Trial {
            block,
            trial,
            trials,
        } => format!("block {}: trial {trial} of {trials}", block + 1),
        Progress::Ended { block, end, stderr } => {
            format!("block {}: {end}; stderr in {}", block + 1, stderr.display())
        }
        Progress::Unrun { block } => {
            format!(
                "block {}: not run; an earlier field block stopped",
                block + 1
            )
        }
    }
}

fn margins(args: &MarginArgs) -> Result<Margins, Failure> {
    let margins = [
        ("--margin-word-p50-ms", args.margin_word_p50_ms),
        ("--margin-word-p90-ms", args.margin_word_p90_ms),
        ("--margin-finish-p50-ms", args.margin_finish_p50_ms),
        ("--margin-landed-points", args.margin_landed_points),
        (
            "--margin-spoken-errors-points",
            args.margin_spoken_errors_points,
        ),
    ];
    if let Some((flag, value)) = margins.iter().find_map(|&(flag, value)| {
        value
            .filter(|value| !value.is_finite() || *value < 0.0)
            .map(|value| (flag, value))
    }) {
        return Err(usage(anyhow::anyhow!(
            "{flag} {value} is not a margin of zero or more"
        )));
    }
    Ok(Margins {
        word_p50: args.margin_word_p50_ms.map(|ms| ms * NANOS_PER_MS),
        word_p90: args.margin_word_p90_ms.map(|ms| ms * NANOS_PER_MS),
        finish_p50: args.margin_finish_p50_ms.map(|ms| ms * NANOS_PER_MS),
        landed: args.margin_landed_points,
        spoken_errors: args.margin_spoken_errors_points,
    })
}

fn compare_folder(dir: &Path, margins: Margins) -> Result<Exit, Failure> {
    let compared = run::compare_run(dir, margins).map_err(run_failure)?;
    print!("{}", table(&compared));
    Ok(exit(compared.report.overall))
}

const fn exit(overall: Overall) -> Exit {
    match overall {
        Overall::Judged(Verdict::Pass) => Exit::Clean,
        Overall::Judged(Verdict::Fail | Verdict::Inconclusive) => Exit::Failed,
        Overall::Measured => Exit::Measured,
    }
}

fn table(compared: &Compared) -> String {
    let report = &compared.report;
    let mut lines = vec![
        format!("latency, output {}", compared.output.name()),
        format!(
            "baseline {}, candidate {}, {} delivery",
            compared.baseline,
            compared.candidate,
            compared.condition.name()
        ),
        format!(
            "receipts matched: {}",
            compared
                .comparisons
                .iter()
                .map(|comparison| comparison.name())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        String::new(),
        format!(
            "{:<14} {:<9} {:>12} {:>12} {:>30}  verdict",
            "check", "required", "baseline", "candidate", "harm [95% range]"
        ),
    ];
    for check in &report.checks {
        lines.push(format!(
            "{:<14} {:<9} {:>12} {:>12} {:>30}  {}",
            check.measure.name(),
            if check.required { "yes" } else { "no" },
            reading(check.baseline),
            reading(check.candidate),
            harm(check.harm, check.measure),
            check.verdict.map_or("measured", Verdict::name),
        ));
    }
    lines.extend(stage_rows(&report.stages));
    lines.extend(startup_rows(&report.diagnostics));
    lines.extend(whole_recording_rows(&report.diagnostics));
    lines.extend(phase_rows(&report.diagnostics));
    let gates: [(&str, &Gate); 4] = [
        ("schedule", &report.schedule),
        ("identity", &report.identity),
        ("product", &report.product),
        ("leakage", &report.leakage),
    ];
    lines.extend([
        String::new(),
        format!(
            "invalid trials: baseline {}, candidate {}",
            invalid(report.invalid.baseline, &report.invalid_reasons.baseline),
            invalid(report.invalid.candidate, &report.invalid_reasons.candidate)
        ),
        format!(
            "product failures: baseline {}, candidate {}",
            report.product_failures.baseline, report.product_failures.candidate
        ),
        gates
            .iter()
            .map(|(name, gate)| format!("{name} {}", gate.verdict.name()))
            .collect::<Vec<_>>()
            .join(", "),
    ]);
    lines.extend(gates.iter().filter_map(|(name, gate)| {
        gate.reason
            .as_ref()
            .map(|reason| format!("{name}: {reason}"))
    }));
    lines.push(format!("overall: {}", report.overall.name()));
    lines.extend(
        compared
            .measure_only
            .as_ref()
            .map(|reason| format!("measured only: {reason}")),
    );
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn invalid(count: usize, reasons: &BTreeMap<Invalidity, usize>) -> String {
    if reasons.is_empty() {
        return count.to_string();
    }
    let reasons: Vec<String> = reasons
        .iter()
        .map(|(reason, trials)| format!("{} {trials}", reason.name()))
        .collect();
    format!("{count} ({})", reasons.join(", "))
}

fn harm(harm: Harm, measure: Measure) -> String {
    let (scale, unit) = if measure.is_latency() {
        (NANOS_PER_MS, "ms")
    } else {
        (1.0, "pt")
    };
    match harm {
        Harm::Measured { observed, interval } => {
            let observed = format!("{:+.1} {unit}", observed / scale);
            match interval {
                Some((lower, upper)) => {
                    format!("{observed} [{:+.1}, {:+.1}]", lower / scale, upper / scale)
                }
                None => observed,
            }
        }
        Harm::LostPercentile => "lost".to_owned(),
        Harm::Unmeasured => "-".to_owned(),
    }
}

fn startup_rows(diagnostics: &Diagnostics) -> Vec<String> {
    let latency = |rank: Option<Rank>| reading(rank.map_or(Reading::Empty, Reading::Latency));
    let mut lines = vec![
        String::new(),
        format!(
            "{:<24} {:>12} {:>12}",
            "startup p50 (report only)", "baseline", "candidate"
        ),
    ];
    let daemon = match diagnostics.daemon {
        DaemonSplit::Split {
            request,
            queue,
            claim,
        } => [("request", request), ("queue", queue), ("claim", claim)]
            .map(|(name, p50)| (name, p50.map(latency))),
        DaemonSplit::NotApplicable => ["request", "queue", "claim"]
            .map(|name| (name, Sides::new("n/a".to_owned(), "n/a".to_owned()))),
    };
    let startup = ("startup", diagnostics.startup_p50.map(latency));
    for (name, p50) in daemon.into_iter().chain([startup]) {
        lines.push(format!(
            "{name:<24} {:>12} {:>12}",
            p50.baseline, p50.candidate
        ));
    }
    lines
}

fn whole_recording_rows(diagnostics: &Diagnostics) -> Vec<String> {
    let latency = |rank: Option<Rank>| reading(rank.map_or(Reading::Empty, Reading::Latency));
    let mut lines = vec![
        String::new(),
        format!(
            "{:<24} {:>12} {:>12}",
            "p50 (report only)", "baseline", "candidate"
        ),
    ];
    for (name, p50) in [
        ("press to first text", diagnostics.press_to_first_text_p50),
        ("press to last text", diagnostics.press_to_last_text_p50),
        ("press to return", diagnostics.press_to_return_p50),
        ("release to last text", diagnostics.release_to_last_text_p50),
        (
            "ready to first finalized",
            diagnostics.ready_to_first_finalized_p50,
        ),
    ] {
        lines.push(format!(
            "{name:<24} {:>12} {:>12}",
            latency(p50.baseline),
            latency(p50.candidate)
        ));
    }
    lines.push(format!("trials both builds scored: {}", diagnostics.pairs));
    lines
}

fn phase_rows(diagnostics: &Diagnostics) -> Vec<String> {
    let latency = |rank: Option<Rank>| reading(rank.map_or(Reading::Empty, Reading::Latency));
    let phases = &diagnostics.phases;
    let mut lines = vec![
        String::new(),
        format!(
            "{:<24} {:>12} {:>12}",
            "phases p50 (report only)", "baseline", "candidate"
        ),
    ];
    for (name, p50) in [
        ("recording", phases.recording),
        ("transcription", phases.transcription),
        ("delivery", phases.delivery),
        ("execution", phases.execution),
        ("after recording", phases.after_recording),
    ] {
        lines.push(format!(
            "{name:<24} {:>12} {:>12}",
            latency(p50.baseline),
            latency(p50.candidate)
        ));
    }
    lines
}

fn stage_rows(stages: &StageSplit) -> Vec<String> {
    let Sides {
        baseline,
        candidate,
    } = match stages {
        StageSplit::Split(reports) => reports,
        StageSplit::NotApplicable => {
            return vec![
                String::new(),
                "stages: not applicable to complete delivery".to_owned(),
            ];
        }
    };
    let mut lines = vec![
        String::new(),
        format!(
            "{:<19} {:>21} {:>21}",
            "stage (report only)", "baseline p50 / p90", "candidate p50 / p90"
        ),
    ];
    let rows = baseline
        .stages
        .iter()
        .zip(&candidate.stages)
        .map(|(&(stage, baseline), &(_, candidate))| (stage.name(), baseline, candidate))
        .chain([(
            "unattributed",
            baseline.unattributed,
            candidate.unattributed,
        )]);
    for (name, baseline, candidate) in rows {
        lines.push(format!(
            "{name:<19} {:>21} {:>21}",
            spread(baseline),
            spread(candidate)
        ));
    }
    lines.push(format!(
        "words split, merged, unsplit: baseline {}, {}, {}; candidate {}, {}, {}",
        baseline.split,
        baseline.merged,
        baseline.unsplit,
        candidate.split,
        candidate.merged,
        candidate.unsplit
    ));
    lines
}

fn spread(spread: Spread) -> String {
    let ms = |nanos: Option<i64>| {
        nanos.map_or_else(
            || "-".to_owned(),
            |nanos| format!("{:.1}", nanos as f64 / NANOS_PER_MS),
        )
    };
    format!("{} / {} ms", ms(spread.p50), ms(spread.p90))
}

fn reading(reading: Reading) -> String {
    match reading {
        Reading::Latency(Rank::Reached(nanos)) => {
            format!("{:.1} ms", nanos as f64 / NANOS_PER_MS)
        }
        Reading::Latency(Rank::NotReached) => "not reached".to_owned(),
        Reading::Percent(percent) => format!("{percent:.1} %"),
        Reading::Empty => "-".to_owned(),
    }
}

fn run_failure(error: LatencyRunError) -> Failure {
    match error {
        LatencyRunError::Driver(DriverError::Cancelled)
        | LatencyRunError::Field(TargetError::Cancelled) => Failure {
            exit: Exit::Interrupted,
            error: anyhow::Error::new(error).context("interrupted; the run folder is incomplete"),
        },
        LatencyRunError::Depth(_)
        | LatencyRunError::MissingAlignments(_)
        | LatencyRunError::Unfit(_)
        | LatencyRunError::Receipt(_)
        | LatencyRunError::OwnVoiceNeedsDaemon
        | LatencyRunError::DaemonNeedsPipeline(_)
        | LatencyRunError::MissingWritten(_)
        | LatencyRunError::InvalidJob(_)
        | LatencyRunError::Alignment(_)
        | LatencyRunError::Corpus(_)
        | LatencyRunError::Schedule(_)
        | LatencyRunError::CorpusChanged(_)
        | LatencyRunError::AlignmentChanged(_)
        | LatencyRunError::Version(_)
        | LatencyRunError::Unrescorable(_)
        | LatencyRunError::Scoring(_)
        | LatencyRunError::Unscored => usage(error),
        LatencyRunError::Job(_)
        | LatencyRunError::Driver(_)
        | LatencyRunError::Timeline(_)
        | LatencyRunError::Field(_)
        | LatencyRunError::Record { .. }
        | LatencyRunError::Folder { .. }
        | LatencyRunError::Io { .. } => failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    #[test]
    fn only_a_pass_exits_clean_and_measurements_exit_apart() {
        assert_eq!(exit(Overall::Judged(Verdict::Pass)), Exit::Clean);
        assert_eq!(exit(Overall::Judged(Verdict::Fail)), Exit::Failed);
        assert_eq!(exit(Overall::Judged(Verdict::Inconclusive)), Exit::Failed);
        assert_eq!(exit(Overall::Measured), Exit::Measured);
    }

    #[test]
    fn a_field_run_needs_leave_to_type() {
        let run = |extra: &[&str]| {
            let arguments = [
                "latency",
                "run",
                "--corpus",
                "short",
                "--baseline",
                "main",
                "--candidate",
                "HEAD",
                "--backend",
                "parakeet",
                "--depth",
                "pipeline",
                "--delivery",
                "streaming",
                "--out",
                "/tmp/run",
            ];
            <Cli as clap::Parser>::try_parse_from(arguments.iter().chain(extra))
        };

        let resolved = |extra: &[&str]| {
            let Command::Run(args) = run(extra).unwrap().command else {
                panic!("a run");
            };
            output(&args).map_err(|failure| failure.exit)
        };

        assert_eq!(resolved(&["--output", "field"]), Err(Exit::Usage));
        assert_eq!(
            resolved(&["--output", "field", "--allow-typing"]),
            Ok(Output::Field)
        );
        assert_eq!(resolved(&[]), Ok(Output::Memory));
        assert_eq!(resolved(&["--output", "clipboard"]), Err(Exit::Usage));
        assert_eq!(
            resolved(&["--output", "clipboard", "--allow-typing"]),
            Err(Exit::Usage)
        );
        assert_eq!(
            resolved(&["--output", "clipboard", "--allow-clipboard"]),
            Ok(Output::Clipboard)
        );
    }

    #[test]
    fn a_comparison_has_no_margin_it_was_not_given() {
        let parsed = |extra: &[&str]| {
            let arguments = ["latency", "compare", "--run", "/tmp/run"];
            let command = <Cli as clap::Parser>::try_parse_from(arguments.iter().chain(extra));
            let Command::Compare(args) = command.unwrap().command else {
                panic!("a comparison");
            };
            margins(&args.margins).map_err(|failure| failure.exit)
        };

        assert_eq!(parsed(&[]), Ok(Margins::default()));
        assert_eq!(
            parsed(&["--margin-word-p90-ms", "20"]),
            Ok(Margins {
                word_p90: Some(20.0 * NANOS_PER_MS),
                ..Margins::default()
            })
        );
        assert_eq!(parsed(&["--margin-landed-points=-1"]), Err(Exit::Usage));
    }
}
