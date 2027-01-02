use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use aria_bench::speech::cache::{Cache, CachePolicy, CachePreview};
use aria_bench::speech::compare::{self, CompareError, Comparison, Gate};
use aria_bench::speech::corpus::Corpus;
use aria_bench::speech::corpus::builders::{self, BuildError, Kind};
use aria_bench::speech::matrix::{Depths, Matrix, Shared};
use aria_bench::speech::model::{self, ModelError};
use aria_bench::speech::results::{Results, ResultsError};
use aria_bench::speech::run::{self, Event, JobOutcome, Rescored, RunDir, RunError, Summary};
use aria_bench_driver::{Delivery, DepthKind, Outcome};
use aria_kit::primitives::user_home;
use aria_settings::config::{backend, model_folder};
use aria_testkit::artifact::Provenance;
use aria_testkit::stats::Decision;
use clap::{Args, Subcommand, ValueEnum};

use crate::cli::{
    CORPORA, DRIVERS, DeliveryArg, DeviceArg, Exit, Failure, absolute, arm_interrupt,
    corpus_folder, failed, named_corpus_folder, open_driver, usage, workspace_root,
};
use crate::flag_path::LIBRISPEECH;

const CACHE: &str = "build/bench/cache";
const RUNS: &str = "build/bench/runs";
const NOISE: &str = "build/noise";
const MODELS: &str = "build/models";
const MAX_REPORTED_FAILURES: usize = 20;
const MAX_REASON_CHARS: usize = 200;

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Transcribe a matrix, score it, and print the table.
    Run(RunCli),
    /// Score a run's readouts again with the current scorer, with no driver.
    Score(ScoreCli),
    /// Print tables from runs or results files.
    Compare(CompareCli),
    /// Check a results file against a baseline or its written references.
    Check(CheckCli),
    /// Build the corpora that runs read.
    #[command(subcommand)]
    Corpus(CorpusCommand),
    /// Fetch the models that runs name with `--model`.
    #[command(subcommand)]
    Model(ModelCommand),
}

#[derive(Subcommand)]
pub(crate) enum ModelCommand {
    /// Fetch a backend's pinned default model into build/models, and print
    /// its folder. Files already there with their pins are kept.
    Fetch {
        #[arg(value_enum)]
        backend: ModelArg,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ModelArg {
    Parakeet,
}

#[derive(Subcommand)]
pub(crate) enum CorpusCommand {
    /// Build a corpus into build/corpora/NAME. A source that isn't there is
    /// downloaded first: LibriSpeech into build/corpus/librispeech, DEMAND
    /// noise into build/noise.
    Build(BuildCli),
}

#[derive(Args)]
pub(crate) struct BuildCli {
    #[command(subcommand)]
    kind: KindArg,

    /// The folder name under build/corpora, in place of the kind's own.
    #[arg(long, global = true)]
    name: Option<String>,

    /// Write the corpus to this folder instead of build/corpora/NAME.
    #[arg(long, global = true, conflicts_with = "name")]
    out: Option<PathBuf>,
}

#[derive(Subcommand)]
enum KindArg {
    /// The pinned LibriSpeech test-clean utterances the accuracy check runs.
    Librispeech,
    /// A small LibriSpeech sample that includes short phrases.
    LibrispeechSmall,
    /// A spoken slash for testing Notes formatting.
    Prose,
    /// Dictation clips with written references and vocabulary.
    Dictation,
    /// Another corpus under DEMAND room noise, named noisy-DBdb.
    Noisy {
        /// The corpus to copy. A name means build/corpora/NAME. A value
        /// holding `/` is the corpus folder.
        #[arg(long)]
        from: String,

        /// Speech power over noise power, in decibels. 20 is a quiet office,
        /// and 0 is noise as loud as the speech.
        #[arg(long, allow_negative_numbers = true)]
        snr: f64,
    },
    #[command(
        name = "lead3s",
        about = "Prepend three seconds of Gaussian noise to each recording."
    )]
    LeadIn {
        #[arg(long, help = "Source corpus name or folder")]
        from: String,
    },
    /// Test-clean utterances of five words or fewer.
    Short,
    /// Test-clean utterances joined into 90 to 115 second recordings.
    Long,
    /// As `long`, with three seconds of silence between utterances.
    Pause,
}

#[derive(Args)]
pub(crate) struct RunCli {
    /// Builds to run. A name means build/drivers/NAME/aria-bench-driver. A
    /// value holding `/` is the driver binary itself.
    #[arg(long, value_delimiter = ',', required = true)]
    driver: Vec<String>,

    #[arg(long, value_delimiter = ',', required = true)]
    depth: Vec<DepthArg>,

    /// Corpora to run. A name means build/corpora/NAME. A value holding `/`
    /// is the corpus folder.
    #[arg(long, value_delimiter = ',', required = true)]
    corpus: Vec<String>,

    /// Speech engines, as `stt.backend` names them.
    #[arg(long, value_delimiter = ',', default_value = backend::PARAKEET)]
    backend: Vec<String>,

    /// The model, with exactly one backend. Each driver's own default
    /// otherwise.
    #[arg(long)]
    model: Option<String>,

    /// Set the prediction interval and required matches for models that stream by agreement.
    #[arg(long, value_name = "MSxCOUNT")]
    agreement: Option<aria_bench_driver::AgreementProfile>,

    /// Where the engine runs. `auto` picks what a persistent daemon picks.
    #[arg(long, value_enum, default_value_t = DeviceArg::Auto)]
    device: DeviceArg,

    /// The language spoken, such as fa. Each driver's own default otherwise.
    #[arg(long)]
    language: Option<String>,

    /// Format text for an app by bundle ID, such as com.apple.Notes.
    #[arg(long)]
    application: Option<String>,

    /// How the pipeline depths deliver text.
    #[arg(long, value_delimiter = ',', default_value = "streaming")]
    delivery: Vec<DeliveryArg>,

    /// Python interpreter for parakeet-mlx only. Install a version that
    /// loads local checkpoints. Put the checkpoint in ~/.aria/models/parakeet-mlx
    /// or pass its folder with --model.
    #[arg(long)]
    python: Option<String>,

    /// The run folder. build/bench/runs/RUN_ID otherwise, the run ID its
    /// results files record.
    #[arg(long)]
    out: Option<PathBuf>,

    /// Prefix progress lines without changing result filenames.
    #[arg(long)]
    progress_label: Option<String>,

    /// Run every driver, and replace the cached readouts.
    #[arg(long)]
    no_cache: bool,

    /// Check the corpora and show which jobs would reuse cached readouts.
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Args)]
pub(crate) struct ScoreCli {
    /// The run folder whose readouts to score.
    run: PathBuf,

    /// Score only these corpora, by name or folder. By default, score every
    /// corpus in the run using build/corpora/NAME.
    #[arg(long, value_delimiter = ',')]
    corpus: Vec<String>,

    /// The new run folder. A new folder under build/bench/runs otherwise.
    /// Its results files keep the provenance of the run they score again.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct CompareCli {
    /// Run folders or results files.
    #[arg(required = true)]
    results: Vec<PathBuf>,

    /// Add one line per tag under each row.
    #[arg(long)]
    by_tag: bool,

    /// Print the tables as JSON.
    #[arg(long)]
    json: bool,

    /// Show scores and timings for one driver and backend in Markdown.
    #[arg(long, conflicts_with_all = ["json", "by_tag"])]
    markdown: bool,
}

#[derive(Args)]
pub(crate) struct CheckCli {
    /// The results file to gate.
    results: PathBuf,

    #[arg(long, required_unless_present = "exact_written")]
    baseline: Option<PathBuf>,

    /// Require every transcript to match its written reference exactly.
    #[arg(long, conflicts_with_all = ["baseline", "check_written", "max_wer_increase", "update"])]
    exact_written: bool,

    /// The spoken WER increase allowed, as a fraction from 0 to below 1:
    /// 0.005 is half a point.
    #[arg(long, default_value_t = 0.0)]
    max_wer_increase: f64,

    #[arg(
        long,
        conflicts_with_all = ["update", "max_wer_increase"],
        help = "Check written word errors, sentence endings, capitalization and exact name matches"
    )]
    check_written: bool,

    #[arg(
        long,
        conflicts_with = "update",
        help = "Omit individual transcript changes"
    )]
    summary: bool,

    /// Replace the baseline with the results instead, naming no host.
    #[arg(long)]
    update: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DepthArg {
    Model,
    Stream,
    Pipeline,
    Vocabulary,
    Cleaned,
    All,
}

#[derive(Debug)]
struct Ended {
    result: Result<Exit, Failure>,
    folder: Option<PathBuf>,
}

impl From<Result<Exit, Failure>> for Ended {
    fn from(result: Result<Exit, Failure>) -> Self {
        Self {
            result,
            folder: None,
        }
    }
}

/// Scripts read the run folder from the last line of stderr.
pub(crate) fn run(command: &Command) -> ExitCode {
    let ended = match command {
        Command::Run(cli) => prepare_run(cli).unwrap_or_else(|error| Err(error).into()),
        Command::Score(cli) => score_run(cli).unwrap_or_else(|error| Err(error).into()),
        Command::Compare(cli) => compare_results(cli).into(),
        Command::Check(cli) => check(cli).into(),
        Command::Corpus(CorpusCommand::Build(cli)) => build_corpus(cli).into(),
        Command::Model(ModelCommand::Fetch { backend }) => fetch_model(*backend).into(),
    };
    let exit = ended.result.unwrap_or_else(|failure| {
        crate::print_error(&failure.error);
        failure.exit
    });
    if let Some(folder) = ended.folder {
        eprintln!("{}", folder.display());
    }
    exit.into()
}

fn build_corpus(cli: &BuildCli) -> Result<Exit, Failure> {
    let root = workspace_root().map_err(usage)?;
    let archive = root.join(LIBRISPEECH);
    let fixtures = root.join("crates/aria-bench/corpus/dictation");
    let kind = match &cli.kind {
        KindArg::Librispeech => Kind::Librispeech { archive },
        KindArg::LibrispeechSmall => Kind::LibrispeechSmall {
            archive,
            full: root.join(CORPORA).join("librispeech"),
        },
        KindArg::Prose => Kind::Prose { fixtures },
        KindArg::Dictation => Kind::Dictation { fixtures },
        KindArg::Noisy { from, snr } => {
            if !snr.is_finite() {
                return Err(usage(anyhow::anyhow!(
                    "--snr {snr} is not a number of decibels"
                )));
            }
            let from = load_corpus(from, &root).map_err(usage)?;
            Kind::Noisy {
                from,
                noise: root.join(NOISE),
                snr_db: *snr,
            }
        }
        KindArg::LeadIn { from } => Kind::LeadIn {
            from: load_corpus(from, &root).map_err(usage)?,
        },
        KindArg::Short => Kind::Short { archive },
        KindArg::Long => Kind::Long { archive },
        KindArg::Pause => Kind::Pause { archive },
    };
    let folder = match &cli.out {
        Some(path) => path.clone(),
        None => {
            let name = cli.name.clone().unwrap_or_else(|| kind.name());
            named_corpus_folder(&root, &name).map_err(usage)?
        }
    };
    let interrupt = arm_interrupt()?;
    let corpus = builders::build(&kind, &folder, &interrupt.token()).map_err(build_failure)?;
    let audio: std::time::Duration = corpus.entries().iter().map(|entry| entry.duration).sum();
    println!(
        "{} entries, {:.1} minutes of audio -> {}",
        corpus.entries().len(),
        audio.as_secs_f64() / 60.0,
        folder.display()
    );
    Ok(Exit::Clean)
}

fn fetch_model(backend: ModelArg) -> Result<Exit, Failure> {
    let (files, folder) = match backend {
        ModelArg::Parakeet => (aria_stt::parakeet::MODEL.files, model_folder::PARAKEET),
    };
    let folder = workspace_root().map_err(usage)?.join(MODELS).join(folder);
    let interrupt = arm_interrupt()?;
    model::fetch(files, &folder, &interrupt.token()).map_err(|error| match error {
        ModelError::Cancelled => Failure {
            exit: Exit::Interrupted,
            error: anyhow::Error::new(error).context("interrupted"),
        },
        error => failed(error),
    })?;
    println!("{}", folder.display());
    Ok(Exit::Clean)
}

fn build_failure(error: BuildError) -> Failure {
    match error {
        BuildError::Cancelled => Failure {
            exit: Exit::Interrupted,
            error: anyhow::Error::new(error).context("interrupted"),
        },
        BuildError::Exists { .. } | BuildError::Destination(_) => usage(error),
        _ => failed(error),
    }
}

fn prepare_run(cli: &RunCli) -> Result<Ended, Failure> {
    let depths = depths(&cli.depth).map_err(usage)?;
    let root = workspace_root().map_err(usage)?;
    let home = user_home::resolve().map_err(usage)?;
    let drivers = cli
        .driver
        .iter()
        .map(|value| open_driver(value, &root.join(DRIVERS), &home))
        .collect::<anyhow::Result<Vec<_>>>()
        .map_err(usage)?;
    let corpora = load_corpora(&cli.corpus, &root).map_err(usage)?;
    let shared = Shared {
        application: cli.application.clone(),
        agreement: cli.agreement,
        model: cli
            .model
            .as_deref()
            .map(absolute)
            .transpose()
            .map_err(usage)?,
        device: cli.device.device(),
        language: cli.language.clone(),
        python: cli
            .python
            .as_deref()
            .map(absolute)
            .transpose()
            .map_err(usage)?,
    };
    let deliveries = cli.delivery.iter().copied().map(Delivery::from).collect();
    let matrix = Matrix::new(
        drivers,
        depths,
        corpora,
        cli.backend.clone(),
        deliveries,
        shared,
    )
    .map_err(usage)?;
    let policy = if cli.no_cache {
        CachePolicy::Refresh
    } else {
        CachePolicy::Use
    };
    let cache_dir = root.join(CACHE);
    if cli.dry_run {
        let preview = CachePreview::open(&cache_dir).map_err(failed)?;
        return Ok(dry_run(&matrix, &preview, policy).into());
    }
    let cache = Cache::open(&cache_dir).map_err(failed)?;
    let provenance = capture_provenance()?;
    let folder = run_folder(cli.out.as_deref(), &root, &provenance.run_id);
    let dir = RunDir::create(&folder).map_err(run_failure)?;
    Ok(Ended {
        folder: Some(folder),
        result: run_jobs(
            &matrix,
            &cache,
            policy,
            &dir,
            provenance,
            cli.progress_label.as_deref(),
        ),
    })
}

fn run_jobs(
    matrix: &Matrix,
    cache: &Cache,
    policy: CachePolicy,
    dir: &RunDir,
    provenance: Provenance,
    progress_label: Option<&str>,
) -> Result<Exit, Failure> {
    let interrupt = arm_interrupt()?;
    let summary = run::run(
        matrix,
        cache,
        policy,
        dir,
        provenance,
        |event| eprintln!("{}", progress(event, progress_label)),
        &interrupt.token(),
    )
    .map_err(run_failure)?;
    Ok(report(&summary))
}

fn report(summary: &Summary) -> Exit {
    let mut stdout = io::stdout().lock();
    report_to(summary, &mut stdout)
}

fn report_to(summary: &Summary, out: &mut impl Write) -> Exit {
    let loaded: Vec<Result<Results, ResultsError>> = summary
        .jobs
        .iter()
        .filter_map(|job| match &job.outcome {
            JobOutcome::Scored { results, .. } => Some(Results::load(results)),
            JobOutcome::Unsupported(_) | JobOutcome::Failed(_) => None,
        })
        .collect();
    show_loaded_tables(&loaded, out);
    let mut scored = loaded.iter();
    for job in &summary.jobs {
        match &job.outcome {
            JobOutcome::Scored {
                results, failures, ..
            } => {
                let entry = scored.next().expect("every scored job was loaded");
                if *failures > 0 {
                    write_failed_entries(&job.name, results, *failures, entry, out);
                }
            }
            JobOutcome::Unsupported(reason) => {
                let _ = writeln!(out, "{} unsupported: {reason}", job.name);
            }
            JobOutcome::Failed(reason) => {
                let _ = writeln!(out, "{} failed: {reason}", job.name);
            }
        }
    }
    run_exit(summary)
}

fn report_rescored_to(rescored: &[Rescored], out: &mut impl Write) -> Exit {
    let loaded: Vec<Result<Results, ResultsError>> = rescored
        .iter()
        .map(|file| Results::load(&file.results))
        .collect();
    show_loaded_tables(&loaded, out);
    for (file, entry) in rescored.iter().zip(&loaded) {
        if file.failures > 0 {
            let name = file
                .results
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("results");
            write_failed_entries(name, &file.results, file.failures, entry, out);
        }
    }
    score_exit(rescored)
}

fn write_failed_entries(
    name: &str,
    path: &Path,
    failures: usize,
    loaded: &Result<Results, ResultsError>,
    out: &mut impl Write,
) {
    match loaded {
        Ok(results) => {
            let mut shown = 0;
            let mut total = 0;
            for row in results.rows() {
                if let Outcome::Failed(reason) = &row.outcome {
                    total += 1;
                    if shown < MAX_REPORTED_FAILURES {
                        let summary = truncate_reason(reason);
                        let _ = writeln!(out, "{name} {} failed: {summary}", row.id);
                        shown += 1;
                    }
                }
            }
            if total > shown {
                let _ = writeln!(
                    out,
                    "{name}: {} more failed recordings (see {})",
                    total - shown,
                    path.display()
                );
            } else if total == 0 {
                let _ = writeln!(out, "{name} failed: {failures} recordings failed");
            }
        }
        Err(error) => {
            let _ = writeln!(
                out,
                "{name} failed: {failures} recordings failed (could not read {}: {error})",
                path.display()
            );
        }
    }
}

fn truncate_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    let line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(MAX_REASON_CHARS).collect();
    if chars.next().is_some() || trimmed.contains('\n') {
        format!("{head}…")
    } else {
        head
    }
}

fn run_exit(summary: &Summary) -> Exit {
    if summary.is_clean() {
        Exit::Clean
    } else if summary.all_jobs_completed() {
        Exit::Incomplete
    } else {
        Exit::Failed
    }
}

fn run_failure(error: RunError) -> Failure {
    match error {
        RunError::Cancelled => Failure {
            exit: Exit::Interrupted,
            error: anyhow::Error::new(error)
                .context("interrupted; nothing from the job in flight was cached"),
        },
        RunError::Scan { .. }
        | RunError::NoResults { .. }
        | RunError::Corpus { .. }
        | RunError::DuplicateCorpus(_)
        | RunError::MissingCorpus(_)
        | RunError::CorpusChanged { .. }
        | RunError::ReadoutChanged { .. } => usage(error),
        RunError::Io { .. }
        | RunError::Scorer(_)
        | RunError::Hash { .. }
        | RunError::Folder { .. }
        | RunError::Readout { .. }
        | RunError::Cache(_)
        | RunError::Results(_) => failed(error),
    }
}

fn dry_run(matrix: &Matrix, cache: &CachePreview, policy: CachePolicy) -> Result<Exit, Failure> {
    for cell in matrix.cells() {
        let reuse = cache.will_reuse(&cell, policy).map_err(failed)?;
        println!("{} {}", cell.name(), if reuse { "cached" } else { "runs" });
    }
    Ok(Exit::Clean)
}

fn progress(event: &Event<'_>, prefix: Option<&str>) -> String {
    let (cell, status) = match event {
        Event::Started { cell } => (cell, "started".to_owned()),
        Event::Entry { cell, id } => (cell, (*id).to_owned()),
        Event::Finished { cell, outcome } => {
            let status = match outcome {
                JobOutcome::Scored { failures, hit, .. } => {
                    scored_status(cell.corpus().entries().len(), *failures, *hit)
                }
                JobOutcome::Unsupported(reason) => format!("unsupported: {reason}"),
                JobOutcome::Failed(reason) => format!("failed: {reason}"),
            };
            (cell, status)
        }
    };
    let mut backend = cell.engine().backend.clone();
    if let Some(first) = backend.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    let mut label = Vec::new();
    label.extend(prefix);
    label.extend([backend.as_str(), cell.depth().name()]);
    if let Some(delivery) = cell.depth().delivery() {
        label.push(delivery.name());
    }
    let agreement = cell
        .engine()
        .agreement
        .map(|profile| format!("agreement {profile}"));
    label.extend(agreement.as_deref());
    label.push(cell.corpus().name());
    if cell.driver().label() != "HEAD" {
        label.push(cell.driver().label());
    }
    format!("{} — {status}", label.join(" · "))
}

fn scored_status(total: usize, failures: usize, hit: bool) -> String {
    let mut status = format!("{}/{total} scored", total - failures);
    if failures != 0 {
        status.push_str(&format!(", {failures} failed"));
    }
    if hit {
        status.push_str(" (cached)");
    }
    status
}

fn score_run(cli: &ScoreCli) -> Result<Ended, Failure> {
    let root = workspace_root().map_err(usage)?;
    let given = load_corpora(&cli.corpus, &root).map_err(usage)?;
    let to = run_folder(cli.out.as_deref(), &root, &capture_provenance()?.run_id);
    let rescored = run::rescore(&cli.run, &root.join(CORPORA), given, &to).map_err(run_failure)?;
    let mut stdout = io::stdout().lock();
    let exit = report_rescored_to(&rescored, &mut stdout);
    Ok(Ended {
        folder: Some(to),
        result: Ok(exit),
    })
}

fn score_exit(rescored: &[Rescored]) -> Exit {
    if rescored.iter().all(|file| file.failures == 0) {
        Exit::Clean
    } else {
        Exit::Incomplete
    }
}

fn compare_results(cli: &CompareCli) -> Result<Exit, Failure> {
    let mut paths = Vec::new();
    for path in &cli.results {
        if path.is_dir() {
            paths.extend(run::results_files(path).map_err(run_failure)?);
        } else {
            paths.push(path.clone());
        }
    }
    let results = load_results(&paths)?;
    if cli.markdown {
        print!(
            "{}",
            compare::render_markdown(&results).map_err(compare_failure)?
        );
    } else {
        let mut stdout = io::stdout().lock();
        write_tables(&results, cli.by_tag, cli.json, &mut stdout)?;
    }
    Ok(Exit::Clean)
}

fn show_loaded_tables(loaded: &[Result<Results, ResultsError>], out: &mut impl Write) {
    let mut results = Vec::new();
    for entry in loaded {
        match entry {
            Ok(item) => results.push(item.clone()),
            Err(error) => {
                eprintln!("warning: no table: {error:?}");
                return;
            }
        }
    }
    if let Err(failure) = write_tables(&results, false, false, out) {
        eprintln!("warning: no table: {:?}", failure.error);
    }
}

fn load_results(paths: &[PathBuf]) -> Result<Vec<Results>, Failure> {
    paths
        .iter()
        .map(|path| Results::load(path).map_err(usage))
        .collect()
}

fn write_tables(
    results: &[Results],
    by_tag: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let tables = compare::tables(results, by_tag).map_err(compare_failure)?;
    if json {
        let text = serde_json::to_string_pretty(&tables)
            .context("failed to print the tables")
            .map_err(failed)?;
        let _ = writeln!(out, "{text}");
        return Ok(());
    }
    for table in &tables {
        let _ = writeln!(out, "{table}");
    }
    Ok(())
}

fn check(cli: &CheckCli) -> Result<Exit, Failure> {
    let Some(baseline) = &cli.baseline else {
        let candidate = Results::load(&cli.results).map_err(usage)?;
        let misses = compare::written_mismatches(&candidate).map_err(compare_failure)?;
        if !cli.summary {
            for id in &misses {
                println!("{id} differs from its written reference");
            }
        }
        println!(
            "exact written matches {}/{}",
            candidate.rows().len() - misses.len(),
            candidate.rows().len()
        );
        return Ok(if misses.is_empty() {
            Exit::Clean
        } else {
            Exit::Failed
        });
    };
    if cli.update {
        compare::save_baseline(&cli.results, baseline).map_err(compare_failure)?;
        println!("{} -> {}", cli.results.display(), baseline.display());
        return Ok(Exit::Clean);
    }
    let load = |path: &Path| Results::load(path).map_err(usage);
    let (candidate, baseline) = (load(&cli.results)?, load(baseline)?);
    let gate = if cli.check_written {
        Gate::Written
    } else {
        Gate::Spoken {
            max_wer_increase: cli.max_wer_increase,
        }
    };
    let comparison = compare::check(&baseline, &candidate, gate).map_err(compare_failure)?;
    print_comparison(&comparison, cli.summary);
    Ok(check_exit(comparison.decision))
}

fn check_exit(decision: Decision) -> Exit {
    match decision {
        Decision::Accepted => Exit::Clean,
        Decision::Regressed | Decision::Inconclusive => Exit::Failed,
    }
}

fn print_comparison(comparison: &Comparison, summary: bool) {
    println!("{comparison}");
    if summary {
        return;
    }
    for change in &comparison.changes {
        println!("  {} changed", change.id);
        println!("    reference: {}", change.reference);
        println!("    baseline:  {}", change.baseline);
        println!("    candidate: {}", change.candidate);
    }
}

fn compare_failure(error: CompareError) -> Failure {
    match error {
        CompareError::Failed(_) | CompareError::Scorer(_) => failed(error),
        CompareError::MissingWritten(_)
        | CompareError::Margin(_)
        | CompareError::Incomparable(_)
        | CompareError::StaleScorer
        | CompareError::UnknownModel
        | CompareError::Repeated { .. }
        | CompareError::Results(_) => usage(error),
    }
}

fn depths(values: &[DepthArg]) -> anyhow::Result<Depths> {
    let named: Option<Vec<DepthKind>> = values
        .iter()
        .map(|value| match value {
            DepthArg::Model => Some(DepthKind::Model),
            DepthArg::Stream => Some(DepthKind::Stream),
            DepthArg::Pipeline => Some(DepthKind::Pipeline),
            DepthArg::Vocabulary => Some(DepthKind::Vocabulary),
            DepthArg::Cleaned => Some(DepthKind::Cleaned),
            DepthArg::All => None,
        })
        .collect();
    match named {
        Some(named) => Ok(Depths::Named(named)),
        None if values.len() == 1 => Ok(Depths::All),
        None => anyhow::bail!("--depth all names every depth on its own"),
    }
}

fn load_corpus(value: &str, root: &Path) -> anyhow::Result<Corpus> {
    Corpus::load(&corpus_folder(value, root)?).with_context(|| format!("corpus {value}"))
}

fn load_corpora(values: &[String], root: &Path) -> anyhow::Result<Vec<Corpus>> {
    values
        .iter()
        .map(|value| load_corpus(value, root))
        .collect()
}

fn capture_provenance() -> Result<Provenance, Failure> {
    Provenance::capture()
        .context("failed to record where the run ran")
        .map_err(failed)
}

fn run_folder(out: Option<&Path>, root: &Path, id: &str) -> PathBuf {
    out.map_or_else(|| root.join(RUNS).join(id), Path::to_owned)
}

#[cfg(test)]
mod tests {
    use aria_bench::speech::matrix::Selection;
    use aria_bench::speech::run::JobSummary;
    use clap::Parser;

    use aria_bench_driver::Engine;

    use super::*;

    fn parse(arguments: &[&str]) -> Result<Command, clap::Error> {
        let args = ["aria-bench", "stt"]
            .into_iter()
            .chain(arguments.iter().copied());
        let crate::Cli::Stt(command) = crate::Cli::try_parse_from(args)? else {
            panic!("expected stt");
        };
        Ok(command)
    }

    #[test]
    fn a_run_names_its_matrix_and_takes_lists_by_comma_or_repeat() {
        let cli = match parse(&[
            "run",
            "--driver",
            "v0.13.0,HEAD",
            "--depth",
            "model",
            "--depth",
            "stream",
            "--corpus",
            "short",
        ]) {
            Ok(Command::Run(cli)) => cli,
            Ok(_) => panic!("not a run"),
            Err(error) => panic!("{error}"),
        };

        assert_eq!(cli.driver, ["v0.13.0", "HEAD"]);
        assert_eq!(cli.depth, [DepthArg::Model, DepthArg::Stream]);
        assert_eq!(cli.backend, [backend::PARAKEET]);
        assert_eq!(cli.delivery, [DeliveryArg::Streaming]);
        assert_eq!(cli.device, DeviceArg::Auto);
        for missing in ["--driver", "--depth", "--corpus"] {
            let mut arguments = vec!["run", "--driver", "HEAD", "--depth", "model"];
            arguments.extend(["--corpus", "short"]);
            let at = arguments.iter().position(|a| *a == missing).unwrap();
            arguments.drain(at..at + 2);
            let refused = parse(&arguments).err().expect("a matrix flag is required");
            assert_eq!(refused.exit_code(), 2, "{missing}");
        }
    }

    #[test]
    fn corpus_build_takes_a_kind_a_negative_snr_and_a_name_anywhere() {
        let Ok(Command::Corpus(CorpusCommand::Build(noisy))) = parse(&[
            "corpus",
            "build",
            "--name",
            "quiet",
            "noisy",
            "--from",
            "librispeech",
            "--snr",
            "-5",
        ]) else {
            panic!("a noisy build parses");
        };
        let Ok(Command::Corpus(CorpusCommand::Build(short))) =
            parse(&["corpus", "build", "short", "--name", "tiny"])
        else {
            panic!("a short build parses");
        };

        assert!(matches!(
            noisy.kind,
            KindArg::Noisy { ref from, snr } if from == "librispeech" && snr == -5.0
        ));
        assert_eq!(noisy.name.as_deref(), Some("quiet"));
        assert_eq!(short.name.as_deref(), Some("tiny"));
        assert!(parse(&["corpus", "build", "noisy", "--snr", "10"]).is_err());
        let root = Path::new("/workspace");
        assert!(named_corpus_folder(root, "noisy--2.5db").is_ok());
        for refused in ["", ".", "..", "a/b", "/tmp/x", "two words", "café"] {
            assert!(named_corpus_folder(root, refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn all_stands_alone_among_depths() {
        assert_eq!(depths(&[DepthArg::All]).unwrap(), Depths::All);
        assert_eq!(
            depths(&[DepthArg::Model, DepthArg::Cleaned]).unwrap(),
            Depths::Named(vec![DepthKind::Model, DepthKind::Cleaned])
        );
        assert!(depths(&[DepthArg::All, DepthArg::Model]).is_err());
    }

    #[test]
    fn check_and_compare_take_their_files_positionally() {
        let Ok(Command::Check(check)) = parse(&[
            "check",
            "run/HEAD-model-librispeech-whisper.jsonl",
            "--baseline",
            "baseline.jsonl",
            "--update",
        ]) else {
            panic!("a check parses");
        };
        let Ok(Command::Compare(compare)) = parse(&["compare", "runs/a", "runs/b", "--json"])
        else {
            panic!("a compare parses");
        };

        assert_eq!(
            check.results,
            Path::new("run/HEAD-model-librispeech-whisper.jsonl")
        );
        assert_eq!(check.baseline.as_deref(), Some(Path::new("baseline.jsonl")));
        assert!(check.update);
        assert_eq!(check.max_wer_increase, 0.0);
        assert_eq!(
            compare.results,
            [PathBuf::from("runs/a"), PathBuf::from("runs/b")]
        );
        assert!(compare.json);
    }

    fn parakeet() -> (String, Engine) {
        let engine = Engine {
            backend: "parakeet".to_owned(),
            model: None,
            device: None,
            language: None,
            python: None,
            agreement: None,
        };
        ("HEAD".to_owned(), engine)
    }

    #[test]
    fn progress_counts_successful_recordings_even_on_cache_hits() {
        assert_eq!(scored_status(14, 0, false), "14/14 scored");
        assert_eq!(
            scored_status(14, 1, true),
            "13/14 scored, 1 failed (cached)"
        );
    }

    #[test]
    fn exits_follow_the_documented_codes() {
        let summary = |outcome, selection| Summary {
            jobs: vec![JobSummary {
                name: "HEAD-model-short-parakeet".to_owned(),
                selection,
                engine: parakeet(),
                outcome,
            }],
        };
        let scored = |failures| JobOutcome::Scored {
            results: PathBuf::from("results.jsonl"),
            failures,
            hit: false,
        };
        let unsupported = || JobOutcome::Unsupported("no stream".to_owned());

        assert_eq!(run_exit(&summary(scored(0), Selection::Named)), Exit::Clean);
        assert_eq!(
            run_exit(&summary(scored(1), Selection::Named)),
            Exit::Incomplete
        );
        assert_eq!(
            run_exit(&Summary {
                jobs: vec![
                    JobSummary {
                        name: "HEAD-model-short-parakeet".to_owned(),
                        selection: Selection::Named,
                        engine: parakeet(),
                        outcome: scored(1),
                    },
                    JobSummary {
                        name: "HEAD-pipeline-short-parakeet".to_owned(),
                        selection: Selection::Named,
                        engine: parakeet(),
                        outcome: JobOutcome::Failed("driver crashed".to_owned()),
                    },
                ],
            }),
            Exit::Failed,
            "a crashed job overrides entry-only failures"
        );
        assert_eq!(
            run_exit(&summary(unsupported(), Selection::All)),
            Exit::Failed,
            "no depth of the engine scored"
        );
        assert_eq!(
            run_exit(&summary(unsupported(), Selection::Named)),
            Exit::Failed
        );
        assert_eq!(check_exit(Decision::Accepted), Exit::Clean);
        assert_eq!(check_exit(Decision::Regressed), Exit::Failed);
        assert_eq!(check_exit(Decision::Inconclusive), Exit::Failed);
        assert_eq!(
            compare_failure(CompareError::UnknownModel).exit,
            Exit::Usage
        );
        assert_eq!(compare_failure(CompareError::Failed(1)).exit, Exit::Failed);
        assert_eq!(run_failure(RunError::Cancelled).exit, Exit::Interrupted);
        for refused in [
            RunError::NoResults {
                path: PathBuf::from("runs/empty"),
            },
            RunError::CorpusChanged {
                name: "short".to_owned(),
            },
        ] {
            assert_eq!(run_failure(refused).exit, Exit::Usage);
        }
        let rescored = |failures| Rescored {
            results: PathBuf::from("results.jsonl"),
            failures,
        };
        assert_eq!(score_exit(&[rescored(0), rescored(0)]), Exit::Clean);
        assert_eq!(score_exit(&[rescored(0), rescored(2)]), Exit::Incomplete);
        let codes: Vec<u8> = [
            Exit::Clean,
            Exit::Failed,
            Exit::Usage,
            Exit::Measured,
            Exit::Incomplete,
            Exit::Interrupted,
        ]
        .into_iter()
        .map(Exit::code)
        .collect();
        assert_eq!(codes, [0, 1, 2, 3, 4, 130]);
    }

    #[test]
    fn a_run_whose_tables_cant_be_drawn_still_exits_by_its_jobs() {
        let summary = Summary {
            jobs: vec![JobSummary {
                name: "HEAD-model-short-parakeet".to_owned(),
                selection: Selection::Named,
                engine: parakeet(),
                outcome: JobOutcome::Scored {
                    results: PathBuf::from("/nonexistent/results.jsonl"),
                    failures: 0,
                    hit: true,
                },
            }],
        };

        assert_eq!(report(&summary), Exit::Clean);
    }

    #[test]
    fn run_and_score_report_failed_entries_cap_reasons_and_exit_incomplete() {
        use aria_bench::speech::results::{
            Edits, Header, Row, ScoredJob, ScoredModel, ScoredReadout, SpokenScore,
        };
        use aria_bench_driver::{Build, Device, ModelFile};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pipeline-long.jsonl");
        let long_reason = format!("{}\nsecond line", "x".repeat(MAX_REASON_CHARS + 20));
        let mut entries = vec![PathBuf::from("ok.wav")];
        let mut rows = vec![Row {
            id: "ok".to_owned(),
            tags: Vec::new(),
            spoken: "hello".to_owned(),
            written: None,
            text: "hello".to_owned(),
            outcome: Outcome::Heard,
            spoken_errors: SpokenScore {
                words: Edits::default(),
                reference_words: 1,
            },
            written_errors: None,
            names: None,
        }];
        for i in 0..=MAX_REPORTED_FAILURES {
            let id = format!("bad-{i:02}");
            let reason = if i == 0 {
                long_reason.clone()
            } else {
                "the transcription contains unresolved speech".to_owned()
            };
            entries.push(PathBuf::from(format!("{id}.wav")));
            rows.push(Row {
                id,
                tags: Vec::new(),
                spoken: "two hundred".to_owned(),
                written: None,
                text: "250".to_owned(),
                outcome: Outcome::Failed(reason),
                spoken_errors: SpokenScore {
                    words: Edits {
                        deletions: 2,
                        ..Edits::default()
                    },
                    reference_words: 2,
                },
                written_errors: None,
                names: None,
            });
        }
        Results::new(
            Header {
                provenance: Provenance::capture().unwrap(),
                job: ScoredJob {
                    depth: DepthKind::Pipeline,
                    delivery: Some(Delivery::Streaming),
                    backend: "parakeet".to_owned(),
                    entries,
                },
                readout: ScoredReadout {
                    build: Build {
                        label: Some("HEAD".to_owned()),
                        commit: Some("abc".to_owned()),
                        dirty: Some(false),
                        version: "0.15.0".to_owned(),
                    },
                    model: ScoredModel {
                        name: PathBuf::from("parakeet"),
                        files: vec![ModelFile {
                            name: PathBuf::from("model.bin"),
                            bytes: 1,
                            sha256: "hash".to_owned(),
                        }],
                    },
                    device: Device::Cpu,
                    language: "en".to_owned(),
                    writing: None,
                    stride_ms: Some(500),
                    load_ms: 100,
                },
                readout_sha256: "readout".to_owned(),
                driver_sha256: "driver".to_owned(),
                corpus: "long".to_owned(),
                corpus_sha256: "corpus".to_owned(),
                scorer_sha256: "scorer".to_owned(),
                driver_wall_ms: 1_000,
                audio_ms: 10_000,
            },
            rows,
        )
        .unwrap()
        .write(&path)
        .unwrap();

        let missing = directory.path().join("missing.jsonl");
        let summary = Summary {
            jobs: vec![
                JobSummary {
                    name: "HEAD-pipeline-missing-parakeet".to_owned(),
                    selection: Selection::Named,
                    engine: parakeet(),
                    outcome: JobOutcome::Scored {
                        results: missing,
                        failures: 1,
                        hit: false,
                    },
                },
                JobSummary {
                    name: "HEAD-pipeline-long-parakeet".to_owned(),
                    selection: Selection::Named,
                    engine: parakeet(),
                    outcome: JobOutcome::Scored {
                        results: path.clone(),
                        failures: MAX_REPORTED_FAILURES + 1,
                        hit: false,
                    },
                },
            ],
        };

        let mut run_out = Vec::new();
        assert_eq!(report_to(&summary, &mut run_out), Exit::Incomplete);
        let run_text = String::from_utf8(run_out).unwrap();
        assert!(run_text.contains(
            "HEAD-pipeline-missing-parakeet failed: 1 recordings failed (could not read"
        ));
        assert!(run_text.contains(&format!(
            "HEAD-pipeline-long-parakeet bad-00 failed: {}…",
            "x".repeat(MAX_REASON_CHARS)
        )));
        assert!(!run_text.contains("second line"));
        assert!(run_text.contains(
            "HEAD-pipeline-long-parakeet bad-01 failed: the transcription contains unresolved speech"
        ));
        assert!(!run_text.contains("bad-20 failed"));
        assert!(run_text.contains(&format!(
            "HEAD-pipeline-long-parakeet: 1 more failed recordings (see {})",
            path.display()
        )));

        let mut score_out = Vec::new();
        let rescored = [Rescored {
            results: path,
            failures: MAX_REPORTED_FAILURES + 1,
        }];
        assert_eq!(
            report_rescored_to(&rescored, &mut score_out),
            Exit::Incomplete
        );
        let score_text = String::from_utf8(score_out).unwrap();
        assert!(
            score_text.contains(
                "pipeline-long bad-01 failed: the transcription contains unresolved speech"
            )
        );
        assert!(score_text.contains("pipeline-long: 1 more failed recordings"));
    }

    #[test]
    fn a_driver_path_names_the_binary_and_only_a_name_gets_the_build_hint() {
        let directory = tempfile::tempdir().unwrap();
        let drivers = directory.path().join("build/drivers");
        let binary = directory.path().join("v0.13.0/aria-bench-driver");
        let text = |value: &str| {
            let refused =
                open_driver(value, &drivers, directory.path()).expect_err("no driver is there");
            format!("{refused:#}")
        };

        let named = text("HEAD");
        let pathed = text(binary.to_str().unwrap());

        assert!(named.contains("`just driver`"), "{named}");
        assert!(
            named.contains(&drivers.join("HEAD/aria-bench-driver").display().to_string()),
            "{named}"
        );
        assert!(!pathed.contains("just driver"), "{pathed}");
        assert!(
            pathed.starts_with(&format!("driver {}:", binary.display())),
            "{pathed}"
        );
        assert!(
            !pathed.contains("aria-bench-driver/aria-bench-driver"),
            "{pathed}"
        );
    }
}
