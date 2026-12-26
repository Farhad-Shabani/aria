use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use aria_bench::speech::cache::{Cache, CachePolicy, CachePreview};
use aria_bench::speech::compare::{self, CompareError, Comparison, Gate};
use aria_bench::speech::corpus::Corpus;
use aria_bench::speech::corpus::builders::{self, BuildError, Kind};
use aria_bench::speech::matrix::{Depths, Matrix, Shared};
use aria_bench::speech::model::{self, ModelError};
use aria_bench::speech::results::Results;
use aria_bench::speech::run::{self, Event, JobOutcome, Rescored, RunDir, RunError, Summary};
use aria_bench::speech::trace::{self, TraceError};
use aria_bench_driver::{Delivery, DepthKind};
use aria_kit::primitives::user_home;
use aria_kit::transcription::{Engine as _, StreamingEngine as _, TranscriptionError};
use aria_settings::config::{backend, model_folder};
use aria_stt::parakeet::{Device as ParakeetDevice, Parakeet, ParakeetConfig};
use aria_testkit::artifact::Provenance;
use aria_testkit::stats::Decision;
use aria_voice::stt::Language;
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
    /// Record per-stride ASR hypotheses and VAD contours for offline replay tests.
    Trace(TraceCli),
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

#[derive(Args)]
pub(crate) struct TraceCli {
    /// WAV files to trace, in output order.
    #[arg(long = "wav", required = true)]
    wavs: Vec<String>,

    /// Parakeet model folder. Defaults to build/models/parakeet/parakeet-ultra-w8.
    #[arg(long)]
    model: Option<String>,

    /// Where Parakeet runs. Defaults to cpu for deterministic traces.
    #[arg(long, value_enum, default_value_t = DeviceArg::Cpu)]
    device: DeviceArg,

    /// Language code passed to Parakeet.
    #[arg(long, default_value = "en")]
    language: String,

    /// Write JSONL output to this file instead of stdout.
    #[arg(long)]
    out: Option<PathBuf>,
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
        Command::Trace(cli) => trace_clips(cli).into(),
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
        ModelArg::Parakeet => (aria_stt::parakeet::MODEL, model_folder::PARAKEET),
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

fn trace_clips(cli: &TraceCli) -> Result<Exit, Failure> {
    let root = workspace_root().map_err(usage)?;
    let model = match &cli.model {
        Some(path) => absolute(path).map_err(usage)?,
        None => root.join(MODELS).join(model_folder::PARAKEET),
    };
    let device = match cli.device {
        DeviceArg::Cpu => ParakeetDevice::Cpu,
        DeviceArg::Gpu => ParakeetDevice::Gpu,
        DeviceArg::Auto => {
            if ParakeetDevice::Gpu.is_supported() {
                ParakeetDevice::Gpu
            } else {
                ParakeetDevice::Cpu
            }
        }
    };
    let language: Language = cli
        .language
        .parse()
        .map_err(|_| usage(anyhow::anyhow!("invalid language {}", cli.language)))?;
    let interrupt = arm_interrupt()?;
    let cancel = interrupt.token();
    let wavs: Vec<PathBuf> = cli
        .wavs
        .iter()
        .map(|path| absolute(path))
        .collect::<anyhow::Result<_>>()
        .map_err(usage)?;
    let parakeet = std::sync::Arc::new(
        Parakeet::load_from(ParakeetConfig::new(&model, device), &cancel).map_err(|error| {
            match error {
                TranscriptionError::Cancelled => Failure {
                    exit: Exit::Interrupted,
                    error: anyhow::Error::new(error).context("interrupted"),
                },
                error => failed(error),
            }
        })?,
    );

    let mut lines = String::new();
    for wav in &wavs {
        let id = wav
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .ok_or_else(|| usage(anyhow::anyhow!("{} has no UTF-8 file stem", wav.display())))?
            .to_owned();
        let traced = trace::wav(
            id,
            wav,
            std::sync::Arc::clone(&parakeet),
            Parakeet::STREAM,
            &language,
            &cancel,
        )
        .map_err(|error| match error {
            TraceError::Audio { .. } => usage(error),
            TraceError::Transcription(TranscriptionError::Cancelled) => Failure {
                exit: Exit::Interrupted,
                error: anyhow::Error::new(error).context("interrupted"),
            },
            error => failed(error),
        })?;
        let line = serde_json::to_string(&traced)
            .context("serializing trace JSONL")
            .map_err(failed)?;
        lines.push_str(&line);
        lines.push('\n');
    }

    if let Some(out) = &cli.out {
        write_private_file(out, lines.as_bytes()).map_err(failed)?;
        eprintln!("wrote {} trace(s) to {}", wavs.len(), out.display());
    } else {
        print!("{lines}");
    }
    Ok(Exit::Clean)
}

fn write_private_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temporary file in {}", parent.display()))?;
    temp.write_all(contents)
        .with_context(|| format!("writing {}", path.display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("syncing {}", path.display()))?;
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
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
    let scored: Vec<PathBuf> = summary
        .jobs
        .iter()
        .filter_map(|job| match &job.outcome {
            JobOutcome::Scored { results, .. } => Some(results.clone()),
            JobOutcome::Unsupported(_) | JobOutcome::Failed(_) => None,
        })
        .collect();
    show_tables(&scored);
    for job in &summary.jobs {
        match &job.outcome {
            JobOutcome::Scored { .. } => {}
            JobOutcome::Unsupported(reason) => println!("{} unsupported: {reason}", job.name),
            JobOutcome::Failed(reason) => println!("{} failed: {reason}", job.name),
        }
    }
    run_exit(summary)
}

fn run_exit(summary: &Summary) -> Exit {
    if summary.is_clean() {
        Exit::Clean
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
    let results: Vec<PathBuf> = rescored.iter().map(|file| file.results.clone()).collect();
    show_tables(&results);
    Ok(Ended {
        folder: Some(to),
        result: Ok(score_exit(&rescored)),
    })
}

fn score_exit(rescored: &[Rescored]) -> Exit {
    if rescored.iter().all(|file| file.failures == 0) {
        Exit::Clean
    } else {
        Exit::Failed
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
        print_tables(&results, cli.by_tag, cli.json)?;
    }
    Ok(Exit::Clean)
}

fn show_tables(paths: &[PathBuf]) {
    if let Err(failure) =
        load_results(paths).and_then(|results| print_tables(&results, false, false))
    {
        eprintln!("warning: no table: {:?}", failure.error);
    }
}

fn load_results(paths: &[PathBuf]) -> Result<Vec<Results>, Failure> {
    paths
        .iter()
        .map(|path| Results::load(path).map_err(usage))
        .collect()
}

fn print_tables(results: &[Results], by_tag: bool, json: bool) -> Result<(), Failure> {
    let tables = compare::tables(results, by_tag).map_err(compare_failure)?;
    if json {
        let text = serde_json::to_string_pretty(&tables)
            .context("failed to print the tables")
            .map_err(failed)?;
        println!("{text}");
        return Ok(());
    }
    for table in &tables {
        println!("{table}");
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
            Exit::Failed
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
        assert_eq!(score_exit(&[rescored(0), rescored(2)]), Exit::Failed);
        let codes: Vec<u8> = [Exit::Clean, Exit::Failed, Exit::Usage, Exit::Interrupted]
            .into_iter()
            .map(Exit::code)
            .collect();
        assert_eq!(codes, [0, 1, 2, 130]);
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

    #[test]
    fn trace_cli_parses_multiple_wavs_and_defaults() {
        use clap::Parser as _;

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            command: Command,
        }

        let parsed = Wrapper::try_parse_from([
            "stt",
            "trace",
            "--wav",
            "a.wav",
            "--wav",
            "b.wav",
            "--out",
            "build/bench/trace.jsonl",
        ])
        .unwrap();
        let Command::Trace(cli) = parsed.command else {
            panic!("expected Trace subcommand");
        };
        assert_eq!(cli.wavs, ["a.wav", "b.wav"]);
        assert_eq!(cli.device, DeviceArg::Cpu);
        assert_eq!(cli.language, "en");
        assert!(cli.model.is_none());
        assert_eq!(cli.out, Some(PathBuf::from("build/bench/trace.jsonl")));
    }
}
