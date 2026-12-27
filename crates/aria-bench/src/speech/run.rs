use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use aria_bench_driver::{Engine, ReadoutError, read_readout_for};
use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::error_chain;
use aria_kit::primitives::private_fs;
use aria_kit::primitives::private_fs::{PrivateDirectoryError, prepare_directory};
use aria_testkit::artifact::{ArtifactError, Provenance, fingerprint};

use super::cache::{Cache, CacheError, CachePolicy, Lookup};
use super::corpus::{Corpus, CorpusError};
use super::driver::DriverError;
use super::matrix::{Cell, Matrix, Selection};
use super::results::{Header, Results, ResultsError};
use super::score;

const READOUTS: &str = "readouts";
const LOGS: &str = "logs";

pub struct RunDir {
    path: PathBuf,
}

impl RunDir {
    /// The run folder must not exist.
    pub fn create(path: &Path) -> Result<Self, RunError> {
        super::create_run_directory(path).map_err(|source| match source {
            PrivateDirectoryError::Create(source) => RunError::Io {
                path: path.to_owned(),
                source,
            },
            source => RunError::Folder {
                path: path.to_owned(),
                source,
            },
        })?;
        for folder in [path.join(READOUTS), path.join(LOGS)] {
            prepare_directory(&folder).map_err(|source| RunError::Folder {
                path: folder,
                source,
            })?;
        }
        Ok(Self {
            path: path.to_owned(),
        })
    }

    fn keep(
        &self,
        file: impl AsRef<Path>,
        results: &Results,
        readout: &Path,
    ) -> Result<PathBuf, RunError> {
        let path = self.path.join(&file);
        results.write(&path)?;
        // Editing a saved readout must leave the cache intact.
        let kept = kept_readout(&self.path, file);
        fs::copy(readout, &kept).map_err(|source| RunError::Io { path: kept, source })?;
        Ok(path)
    }

    fn log(&self, name: &str) -> PathBuf {
        self.path.join(LOGS).join(format!("{name}.log"))
    }
}

fn kept_readout(run: &Path, file: impl AsRef<Path>) -> PathBuf {
    run.join(READOUTS).join(file)
}

#[derive(Debug)]
pub enum Event<'a> {
    /// The cache lookup follows this event.
    Started { cell: &'a Cell<'a> },
    /// Only driver runs report individual entries.
    Entry { cell: &'a Cell<'a>, id: &'a str },
    /// The outcome is final even if the job produced no files.
    Finished {
        cell: &'a Cell<'a>,
        outcome: &'a JobOutcome,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Scored {
        results: PathBuf,
        failures: usize,
        hit: bool,
    },
    Unsupported(String),
    Failed(String),
}

#[derive(Debug)]
pub struct JobSummary {
    pub name: String,
    pub selection: Selection,
    pub engine: (String, Engine),
    pub outcome: JobOutcome,
}

#[derive(Debug)]
pub struct Summary {
    pub jobs: Vec<JobSummary>,
}

impl Summary {
    /// With all depths selected, the same engine must still score at least one depth.
    pub fn all_jobs_completed(&self) -> bool {
        let scored = |job: &JobSummary| matches!(job.outcome, JobOutcome::Scored { .. });
        self.jobs.iter().all(|job| match &job.outcome {
            JobOutcome::Scored { .. } => true,
            JobOutcome::Unsupported(_) => {
                job.selection == Selection::All
                    && self
                        .jobs
                        .iter()
                        .any(|other| scored(other) && other.engine == job.engine)
            }
            JobOutcome::Failed(_) => false,
        })
    }

    pub fn is_clean(&self) -> bool {
        self.all_jobs_completed()
            && self.jobs.iter().all(
                |job| !matches!(job.outcome, JobOutcome::Scored { failures, .. } if failures > 0),
            )
    }
}

pub fn run(
    matrix: &Matrix,
    cache: &Cache,
    policy: CachePolicy,
    dir: &RunDir,
    provenance: Provenance,
    mut progress: impl FnMut(&Event<'_>) + Send,
    cancel: &CancelToken,
) -> Result<Summary, RunError> {
    let runner = Runner {
        cache,
        policy,
        dir,
        provenance,
        scorer_sha256: score::fingerprint().map_err(RunError::Scorer)?,
    };
    let mut jobs = Vec::new();
    for cell in matrix.cells() {
        if cancel.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        progress(&Event::Started { cell: &cell });
        let outcome = runner.run(&cell, &mut progress, cancel)?;
        progress(&Event::Finished {
            cell: &cell,
            outcome: &outcome,
        });
        jobs.push(JobSummary {
            name: cell.name(),
            selection: cell.selection(),
            engine: (cell.driver().label().to_owned(), cell.engine().clone()),
            outcome,
        });
    }
    if cancel.is_cancelled() {
        return Err(RunError::Cancelled);
    }
    Ok(Summary { jobs })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rescored {
    pub results: PathBuf,
    pub failures: usize,
}

/// Rescoring checks every input before creating the output folder.
pub fn rescore(
    from: &Path,
    root: &Path,
    selected: Vec<Corpus>,
    to: &Path,
) -> Result<Vec<Rescored>, RunError> {
    let scorer_sha256 = score::fingerprint().map_err(RunError::Scorer)?;
    let all = selected.is_empty();
    let mut corpora = BTreeMap::new();
    for corpus in selected {
        if let Some(previous) = corpora.insert(corpus.name().to_owned(), corpus) {
            return Err(RunError::DuplicateCorpus(previous.name().to_owned()));
        }
    }
    let mut scored = Vec::new();
    for path in results_files(from)? {
        let name = path.file_name().unwrap_or_default().to_owned();
        let mut header = Results::load(&path)?.header().clone();
        let corpus = match corpora.entry(header.corpus.clone()) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(_) if !all => continue,
            Entry::Vacant(missing) => {
                let name = missing.key();
                let loaded = Corpus::load(&root.join(name)).map_err(|source| RunError::Corpus {
                    name: name.clone(),
                    source,
                })?;
                missing.insert(loaded)
            }
        };
        if corpus.sha256() != header.corpus_sha256 {
            return Err(RunError::CorpusChanged {
                name: header.corpus.clone(),
            });
        }
        let readout_path = kept_readout(from, &name);
        let sha256 = fingerprint(&readout_path).map_err(|source| RunError::Hash {
            path: readout_path.clone(),
            source,
        })?;
        if sha256 != header.readout_sha256 {
            return Err(RunError::ReadoutChanged { path: readout_path });
        }
        let ids = corpus.entries().iter().map(|entry| entry.id.as_str());
        let readout = read_readout_for(&readout_path, ids).map_err(|source| RunError::Readout {
            path: readout_path.clone(),
            source,
        })?;
        if !header.records(&readout.header) {
            return Err(RunError::ReadoutChanged { path: readout_path });
        }
        header.scorer_sha256.clone_from(&scorer_sha256);
        scored.push((
            name,
            Results::score(header, corpus, &readout)?,
            readout_path,
        ));
    }
    for name in corpora.keys() {
        if !scored
            .iter()
            .any(|(_, results, _)| results.header().corpus == *name)
        {
            return Err(RunError::MissingCorpus(name.clone()));
        }
    }
    let dir = RunDir::create(to)?;
    let mut written = Vec::new();
    for (name, results, readout_path) in scored {
        written.push(Rescored {
            results: dir.keep(&name, &results, &readout_path)?,
            failures: results.failures(),
        });
    }
    Ok(written)
}

pub fn results_files(folder: &Path) -> Result<Vec<PathBuf>, RunError> {
    let scan = |source| RunError::Scan {
        path: folder.to_owned(),
        source,
    };
    let mut paths = Vec::new();
    for entry in fs::read_dir(folder).map_err(scan)? {
        let path = entry.map_err(scan)?.path();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
        {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Err(RunError::NoResults {
            path: folder.to_owned(),
        });
    }
    paths.sort();
    Ok(paths)
}

struct Runner<'r> {
    cache: &'r Cache,
    policy: CachePolicy,
    dir: &'r RunDir,
    provenance: Provenance,
    scorer_sha256: String,
}

impl Runner<'_> {
    fn run(
        &self,
        cell: &Cell<'_>,
        progress: &mut (impl FnMut(&Event<'_>) + Send),
        cancel: &CancelToken,
    ) -> Result<JobOutcome, RunError> {
        let Self {
            cache,
            policy,
            dir,
            provenance,
            scorer_sha256,
        } = self;
        let name = cell.name();
        let cached = match cache.lookup(cell, *policy)? {
            Lookup::Hit(cached) => cached,
            Lookup::Miss(pending) => {
                let log = dir.log(&name);
                let execution = cell.driver().transcribe(
                    pending.job(),
                    |id| progress(&Event::Entry { cell, id }),
                    cancel,
                );
                match execution {
                    Ok(transcribed) => {
                        write_log(&log, &transcribed.stderr_tails)?;
                        pending.finish(transcribed)?
                    }
                    Err(DriverError::Cancelled) => return Err(RunError::Cancelled),
                    Err(DriverError::Unsupported { stderr_tail }) => {
                        return Ok(JobOutcome::Unsupported(stderr_tail.trim().to_owned()));
                    }
                    Err(error) => {
                        if let DriverError::Failed { stderr_tails, .. } = &error {
                            write_log(&log, stderr_tails)?;
                        }
                        return Ok(JobOutcome::Failed(error_chain(&error)));
                    }
                }
            }
        };
        let header = Header::new(
            cell,
            &cached.readout.header,
            cached.sha256.clone(),
            provenance.clone(),
            scorer_sha256.clone(),
            cached.wall,
        );
        let results = Results::score(header, cell.corpus(), &cached.readout)?;
        Ok(JobOutcome::Scored {
            results: dir.keep(format!("{name}.jsonl"), &results, &cached.path)?,
            failures: results.failures(),
            hit: cached.hit,
        })
    }
}

fn write_log(path: &Path, stderr_tails: &[String]) -> Result<(), RunError> {
    if stderr_tails.iter().all(String::is_empty) {
        return Ok(());
    }
    let log: String = stderr_tails
        .iter()
        .enumerate()
        .map(|(index, tail)| format!("== attempt {} ==\n{tail}", index + 1))
        .collect();
    private_fs::write_new(path, log.as_bytes()).map_err(|source| RunError::Io {
        path: path.to_owned(),
        source,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("the run was cancelled")]
    Cancelled,
    #[error("run path {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to hash {}", path.display())]
    Hash {
        path: PathBuf,
        #[source]
        source: ArtifactError,
    },
    #[error("failed to fingerprint the scorer")]
    Scorer(#[source] ArtifactError),
    #[error("run folder {}", path.display())]
    Folder {
        path: PathBuf,
        #[source]
        source: PrivateDirectoryError,
    },
    #[error("run folder {} can't be listed", path.display())]
    Scan {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{} holds no results files", path.display())]
    NoResults { path: PathBuf },
    #[error("corpus {name}")]
    Corpus {
        name: String,
        #[source]
        source: CorpusError,
    },
    #[error("corpus {0} is named twice")]
    DuplicateCorpus(String),
    #[error("run contains no results for corpus {0}")]
    MissingCorpus(String),
    #[error("corpus {name} changed since the run scored it")]
    CorpusChanged { name: String },
    #[error("readout {} is not the one its results file scored", path.display())]
    ReadoutChanged { path: PathBuf },
    #[error("readout {} can't be read", path.display())]
    Readout {
        path: PathBuf,
        #[source]
        source: ReadoutError,
    },
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error(transparent)]
    Results(#[from] ResultsError),
}

#[cfg(test)]
mod tests {
    use aria_bench_driver::{Delivery, Outcome};

    use super::*;
    use crate::speech::matrix::{self, Depths, Shared};
    use crate::speech::{corpus, driver};
    use aria_bench_driver::DepthKind;

    struct Harness {
        directory: tempfile::TempDir,
        cache: Cache,
    }

    impl Harness {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            fs::create_dir(directory.path().join("model")).unwrap();
            Self {
                cache: Cache::open(&directory.path().join("cache")).unwrap(),
                directory,
            }
        }

        fn matrix(&self, depths: Depths, backend: &str, ids: &[&str]) -> Matrix {
            matrix::fixture(
                self.directory.path(),
                depths,
                backend,
                ids,
                Some(self.directory.path().join("model")),
            )
        }

        fn run(
            &self,
            matrix: &Matrix,
            name: &str,
            progress: impl FnMut(&Event<'_>) + Send,
            cancel: &CancelToken,
        ) -> Result<Summary, RunError> {
            let dir = RunDir::create(&self.directory.path().join("runs").join(name)).unwrap();
            run(
                matrix,
                &self.cache,
                CachePolicy::Use,
                &dir,
                Provenance::capture().unwrap(),
                progress,
                cancel,
            )
        }
    }

    #[test]
    fn a_run_scores_each_job_and_a_repeat_reads_the_cache() {
        let harness = Harness::new();
        let matrix = harness.matrix(
            Depths::Named(vec![DepthKind::Model]),
            "whisper",
            &["a", "crash-b"],
        );
        let mut entries = Vec::new();
        let mut record = |event: &Event<'_>| {
            if let Event::Entry { id, .. } = event {
                entries.push((*id).to_owned());
            }
        };

        let first = harness
            .run(&matrix, "first", &mut record, &CancelToken::never())
            .unwrap();
        let second = harness
            .run(&matrix, "second", &mut record, &CancelToken::never())
            .unwrap();

        assert_eq!(entries, ["a"], "the driver ran once");
        let JobOutcome::Scored {
            results,
            failures,
            hit,
        } = &first.jobs[0].outcome
        else {
            panic!("the job was scored: {first:?}");
        };
        assert_eq!((*failures, *hit), (1, false));
        assert!(first.all_jobs_completed());
        assert!(!first.is_clean());
        assert!(matches!(
            second.jobs[0].outcome,
            JobOutcome::Scored { hit: true, .. }
        ));
        let scored = Results::load(results).unwrap();
        assert_eq!(scored.rows()[0].spoken_errors.words.total(), 0);
        assert!(matches!(scored.rows()[1].outcome, Outcome::Failed(_)));
        assert_eq!(scored.header().corpus, "short");
        let run = harness.directory.path().join("runs/first");
        assert!(run.join("HEAD-model-short-whisper.jsonl").exists());
        assert!(run.join("readouts/HEAD-model-short-whisper.jsonl").exists());
        assert!(
            fs::read_to_string(run.join("logs/HEAD-model-short-whisper.log"))
                .unwrap()
                .contains("panicked at crash-b")
        );
    }

    #[test]
    fn a_lacking_depth_passes_only_under_all_and_a_lacking_engine_never() {
        let harness = Harness::new();
        let run = |depths, backend, name| {
            let matrix = harness.matrix(depths, backend, &["a"]);
            harness
                .run(&matrix, name, |_| {}, &CancelToken::never())
                .unwrap()
        };

        let named = run(
            Depths::Named(vec![DepthKind::Stream]),
            "model-only",
            "named",
        );
        let depths = run(Depths::All, "model-only", "depths");
        let engine = run(Depths::All, "unsupported", "engine");

        assert!(
            matches!(&named.jobs[0].outcome, JobOutcome::Unsupported(reason) if reason == "no such depth")
        );
        assert!(!named.all_jobs_completed());
        assert!(!named.is_clean());
        assert_eq!(depths.jobs.len(), 5);
        assert!(depths.is_clean());
        assert!(
            matches!(&engine.jobs[0].outcome, JobOutcome::Unsupported(reason) if reason == "no such backend")
        );
        assert!(!engine.all_jobs_completed());
        assert!(!engine.is_clean());
    }

    #[test]
    fn a_failed_job_keeps_its_log_and_the_next_job_runs() {
        let harness = Harness::new();
        let matrix = harness.matrix(
            Depths::Named(vec![DepthKind::Model, DepthKind::Stream]),
            "failing",
            &["a"],
        );

        let summary = harness
            .run(&matrix, "failing", |_| {}, &CancelToken::never())
            .unwrap();

        assert_eq!(summary.jobs.len(), 2);
        assert!(
            summary
                .jobs
                .iter()
                .all(|job| matches!(job.outcome, JobOutcome::Failed(_)))
        );
        let log = harness
            .directory
            .path()
            .join("runs/failing/logs/HEAD-model-short-failing.log");
        assert!(
            fs::read_to_string(log)
                .unwrap()
                .contains("model failed to load")
        );
    }

    #[test]
    fn a_job_failed_after_restarts_logs_every_attempt() {
        let harness = Harness::new();
        let matrix = harness.matrix(
            Depths::Named(vec![DepthKind::Model]),
            "whisper",
            &["crash-a", "crash-b", "crash-c", "crash-d", "e"],
        );

        let summary = harness
            .run(&matrix, "restarts", |_| {}, &CancelToken::never())
            .unwrap();

        assert!(matches!(summary.jobs[0].outcome, JobOutcome::Failed(_)));
        let log = fs::read_to_string(
            harness
                .directory
                .path()
                .join("runs/restarts/logs/HEAD-model-short-whisper.log"),
        )
        .unwrap();
        for (attempt, id) in ["crash-a", "crash-b", "crash-c", "crash-d"]
            .iter()
            .enumerate()
        {
            assert!(
                log.contains(&format!(
                    "== attempt {} ==\npanicked at {id}\n",
                    attempt + 1
                )),
                "{log}"
            );
        }
    }

    #[test]
    fn rescoring_a_run_needs_no_driver_and_the_corpus_it_scored() {
        let harness = Harness::new();
        let matrix = harness.matrix(
            Depths::Named(vec![DepthKind::Model]),
            "whisper",
            &["a", "b"],
        );
        harness
            .run(&matrix, "first", |_| {}, &CancelToken::never())
            .unwrap();
        let runs = harness.directory.path().join("runs");
        let first = runs.join("first");
        let written = rescore(
            &first,
            harness.directory.path(),
            vec![],
            &runs.join("again"),
        )
        .unwrap();
        let unknown = rescore(&first, &runs, vec![], &runs.join("unknown"));

        let name = "HEAD-model-short-whisper.jsonl";
        assert_eq!(
            written,
            [Rescored {
                results: runs.join("again").join(name),
                failures: 0
            }]
        );
        assert_eq!(
            Results::load(&written[0].results).unwrap().rows(),
            Results::load(&first.join(name)).unwrap().rows()
        );
        assert!(runs.join("again/readouts").join(name).exists());
        assert!(
            matches!(unknown, Err(RunError::Corpus { .. })),
            "{unknown:?}"
        );
        assert!(!runs.join("unknown").exists());
    }

    #[test]
    fn a_job_holding_a_refused_entry_neither_reads_nor_fills_the_cache() {
        let harness = Harness::new();
        let matrix = harness.matrix(Depths::Named(vec![DepthKind::Model]), "whisper", &["a"]);
        let audio = matrix.cells().next().unwrap().corpus().entries()[0]
            .path
            .clone();
        let mode = |mode| {
            fs::set_permissions(&audio, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap();
        };
        let hit = |summary: &Summary| match summary.jobs[0].outcome {
            JobOutcome::Scored { hit, .. } => hit,
            ref other => panic!("the job was scored: {other:?}"),
        };
        let first = harness
            .run(&matrix, "first", |_| {}, &CancelToken::never())
            .unwrap();

        mode(0o666);
        let refused = harness
            .run(&matrix, "refused", |_| {}, &CancelToken::never())
            .unwrap();
        mode(0o644);
        let fixed = harness
            .run(&matrix, "fixed", |_| {}, &CancelToken::never())
            .unwrap();

        assert_eq!(
            (hit(&first), hit(&refused), hit(&fixed)),
            (false, false, true)
        );
    }

    #[test]
    fn an_edited_readout_refuses_the_rescore_and_leaves_the_cache_alone() {
        let harness = Harness::new();
        let matrix = harness.matrix(Depths::Named(vec![DepthKind::Model]), "whisper", &["a"]);
        harness
            .run(&matrix, "first", |_| {}, &CancelToken::never())
            .unwrap();
        let runs = harness.directory.path().join("runs");
        let readout = runs.join("first/readouts/HEAD-model-short-whisper.jsonl");
        let original = fs::read_to_string(&readout).unwrap();
        let edited = original.replace("words of a", "the reference");
        assert_ne!(edited, original);
        fs::write(&readout, edited).unwrap();

        let refused = rescore(
            &runs.join("first"),
            harness.directory.path(),
            vec![],
            &runs.join("again"),
        );
        let repeat = harness
            .run(&matrix, "second", |_| {}, &CancelToken::never())
            .unwrap();

        assert!(
            matches!(refused, Err(RunError::ReadoutChanged { .. })),
            "{refused:?}"
        );
        assert_eq!(
            fs::read_to_string(runs.join("second/readouts/HEAD-model-short-whisper.jsonl"))
                .unwrap(),
            original
        );
        assert!(matches!(
            repeat.jobs[0].outcome,
            JobOutcome::Scored { hit: true, .. }
        ));
    }

    #[test]
    fn a_changed_corpus_refuses_the_rescore_before_anything_is_written() {
        let harness = Harness::new();
        let root = harness.directory.path();
        let corpus_at = |name: &str, ids: &[&str]| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            corpus::fixture(&dir, ids)
        };
        let matrix = Matrix::new(
            vec![driver::fake(&root.join("HEAD"))],
            Depths::Named(vec![DepthKind::Model]),
            vec![corpus_at("long", &["a"]), corpus_at("short", &["a"])],
            vec!["whisper".to_owned()],
            vec![Delivery::Streaming],
            Shared {
                model: Some(root.join("model")),
                ..Shared::default()
            },
        )
        .unwrap();
        harness
            .run(&matrix, "first", |_| {}, &CancelToken::never())
            .unwrap();
        let to = root.join("runs/again");

        let first = root.join("runs/first");
        let long = corpus_at("long", &["a"]);
        let changed = corpus_at("short", &["a", "b"]);
        let only = rescore(&first, root, vec![long.clone()], &root.join("runs/only")).unwrap();
        assert_eq!(only.len(), 1);
        assert!(matches!(
            rescore(&first, root, vec![long.clone(), long], &to),
            Err(RunError::DuplicateCorpus(_))
        ));
        assert!(matches!(
            rescore(&first, root, vec![corpus_at("other", &["a"])], &to),
            Err(RunError::MissingCorpus(_))
        ));
        let refused = rescore(&first, root, vec![changed], &to);

        assert!(
            matches!(&refused, Err(RunError::CorpusChanged { name }) if name == "short"),
            "{refused:?}"
        );
        assert!(!to.exists());
    }

    #[test]
    fn mismatched_results_are_refused_even_when_the_readout_digest_matches() {
        let harness = Harness::new();
        let matrix = harness.matrix(Depths::Named(vec![DepthKind::Model]), "whisper", &["a"]);
        harness
            .run(&matrix, "first", |_| {}, &CancelToken::never())
            .unwrap();
        let first = harness.directory.path().join("runs/first");
        let results = first.join("HEAD-model-short-whisper.jsonl");
        let scored = Results::load(&results).unwrap();
        let mut header = scored.header().clone();
        header.readout.load_ms += 1;
        Results::new(header, scored.rows().to_vec())
            .unwrap()
            .replace(&results)
            .unwrap();
        let to = harness.directory.path().join("runs/again");

        let refused = rescore(&first, harness.directory.path(), vec![], &to);

        assert!(
            matches!(refused, Err(RunError::ReadoutChanged { .. })),
            "{refused:?}"
        );
        assert!(!to.exists());
    }

    #[test]
    fn a_folder_without_results_files_is_no_run_folder() {
        let directory = tempfile::tempdir().unwrap();
        let empty = directory.path().join("empty");
        fs::create_dir_all(empty.join(READOUTS)).unwrap();
        let to = directory.path().join("again");

        let listed = results_files(&empty);
        let rescored = rescore(&empty, &empty, vec![], &to);

        assert!(
            matches!(listed, Err(RunError::NoResults { .. })),
            "{listed:?}"
        );
        assert!(
            matches!(rescored, Err(RunError::NoResults { .. })),
            "{rescored:?}"
        );
        assert!(!to.exists());
    }

    #[test]
    fn a_run_folder_is_new_and_private() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runs/first");

        RunDir::create(&path).unwrap();
        let again = RunDir::create(&path);

        for folder in [path.clone(), path.join(READOUTS), path.join(LOGS)] {
            let mode = fs::metadata(&folder).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", folder.display());
        }
        assert!(matches!(again, Err(RunError::Io { .. })));
    }

    #[test]
    fn a_cancelled_run_stops_and_caches_nothing() {
        let harness = Harness::new();
        let matrix = harness.matrix(
            Depths::Named(vec![DepthKind::Model]),
            "whisper",
            &["a", "stall-b"],
        );
        let cancel = CancelToken::new();

        let cancelled = harness.run(
            &matrix,
            "cancelled",
            |event| {
                if matches!(event, Event::Entry { .. }) {
                    cancel.cancel();
                }
            },
            &cancel,
        );

        assert!(
            matches!(cancelled, Err(RunError::Cancelled)),
            "{cancelled:?}"
        );
        let cell = matrix.cells().next().unwrap();
        assert!(!harness.cache.will_reuse(&cell, CachePolicy::Use).unwrap());
    }

    #[test]
    fn a_cancel_during_the_last_job_cancels_the_run() {
        let harness = Harness::new();
        let matrix = harness.matrix(Depths::Named(vec![DepthKind::Model]), "whisper", &["a"]);
        harness
            .run(&matrix, "first", |_| {}, &CancelToken::never())
            .unwrap();
        let cancel = CancelToken::new();

        let cancelled = harness.run(
            &matrix,
            "cancelled",
            |event| {
                if matches!(event, Event::Started { .. }) {
                    cancel.cancel();
                }
            },
            &cancel,
        );

        assert!(
            matches!(cancelled, Err(RunError::Cancelled)),
            "{cancelled:?}"
        );
    }
}
